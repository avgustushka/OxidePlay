//! Apple VideoToolbox low-latency hardware H.264 decoder accepting Annex-B packets.

use crate::h264_nal::extract_sps_pps_and_avcc;
use crate::vt_common::{
    cf_number_i32, check_os, kCVPixelBufferIOSurfacePropertiesKey, kCVPixelBufferPixelFormatTypeKey,
    CFDictionarySetValue, CFRelease, CMBlockBufferCreateWithMemoryBlock,
    CMBlockBufferReplaceDataBytes, CMFormatDescriptionRef, CMSampleBufferCreateReady,
    CMSampleBufferRef, CMTime, CMVideoFormatDescriptionCreateFromH264ParameterSets,
    CVImageBufferRef, CVPixelBufferGetBaseAddressOfPlane, CVPixelBufferGetBytesPerRowOfPlane,
    CVPixelBufferGetHeightOfPlane, CVPixelBufferGetWidthOfPlane, CVPixelBufferLockBaseAddress,
    CVPixelBufferUnlockBaseAddress, CfGuard, VTDecompressionOutputCallbackRecord,
    VTDecompressionSessionCreate, VTDecompressionSessionDecodeFrame,
    VTDecompressionSessionInvalidate, VTDecompressionSessionRef,
    VTDecompressionSessionWaitForAsynchronousFrames, K_CM_BLOCK_BUFFER_ASSURE_MEMORY_NOW_FLAG,
    K_CV_PIXEL_BUFFER_LOCK_READ_ONLY, K_CV_PIXEL_FORMAT_420V,
};
use crate::{validate_even_dimensions, CodecError, CodecInfo, DecodedFrame, Nv12Frame, VideoDecoder};
use std::collections::VecDeque;
use std::ffi::c_void;
use std::ptr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tracing::info;

/// Hardware-accelerated Apple VideoToolbox H.264 decoder for macOS.
pub struct VtH264Decoder {
    session: VTDecompressionSessionRef,
    format_desc: CMFormatDescriptionRef,
    sink: Arc<Mutex<VecDeque<Nv12Frame>>>,
    sink_ptr: *mut c_void,
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
    info: CodecInfo,
}

unsafe impl Send for VtH264Decoder {}

impl VtH264Decoder {
    /// Initializes a lazy VideoToolbox H.264 decoder (creates the session on the first SPS/PPS).
    pub fn new(width: u32, height: u32, fps: u32) -> Result<Self, CodecError> {
        validate_even_dimensions(width, height)?;
        if fps == 0 {
            return Err(CodecError::InvalidFps(fps));
        }

        let sink = Arc::new(Mutex::new(VecDeque::with_capacity(4)));
        let sink_ptr = Arc::into_raw(Arc::clone(&sink)).cast::<c_void>();
        let info = CodecInfo {
            name: "Apple VideoToolbox H.264".to_string(),
            is_hardware: true,
            is_async: false,
        };
        info!(
            decoder = %info.name,
            width,
            height,
            fps,
            "Initialized VideoToolbox H.264 decoder"
        );

        Ok(Self {
            session: ptr::null_mut(),
            format_desc: ptr::null_mut(),
            sink,
            sink_ptr,
            sps: None,
            pps: None,
            info,
        })
    }

    fn rebuild_session(&mut self, sps: &[u8], pps: &[u8]) -> Result<(), CodecError> {
        self.destroy_session();

        let param_ptrs = [sps.as_ptr(), pps.as_ptr()];
        let param_sizes = [sps.len(), pps.len()];
        let mut fmt: CMFormatDescriptionRef = ptr::null_mut();
        let status = unsafe {
            CMVideoFormatDescriptionCreateFromH264ParameterSets(
                ptr::null(),
                2,
                param_ptrs.as_ptr(),
                param_sizes.as_ptr(),
                4,
                &mut fmt,
            )
        };
        check_os(status, "CMVideoFormatDescriptionCreateFromH264ParameterSets")?;

        let dst_attrs = unsafe { CfGuard::new_mutable_dict()? };
        let empty_io = unsafe { CfGuard::new_mutable_dict()? };
        let fmt_num = unsafe { cf_number_i32(K_CV_PIXEL_FORMAT_420V as i32)? };
        unsafe {
            CFDictionarySetValue(
                dst_attrs.as_mut_dict(),
                kCVPixelBufferPixelFormatTypeKey,
                fmt_num.0,
            );
            CFDictionarySetValue(
                dst_attrs.as_mut_dict(),
                kCVPixelBufferIOSurfacePropertiesKey,
                empty_io.0,
            );
        }

        let cb_rec = VTDecompressionOutputCallbackRecord {
            decompression_output_callback: vt_decompression_output_cb,
            decompression_output_ref_con: self.sink_ptr,
        };
        let mut session: VTDecompressionSessionRef = ptr::null_mut();
        let sess_status = unsafe {
            VTDecompressionSessionCreate(
                ptr::null(),
                fmt,
                ptr::null(),
                dst_attrs.as_dict(),
                &cb_rec,
                &mut session,
            )
        };
        if let Err(err) = check_os(sess_status, "VTDecompressionSessionCreate") {
            unsafe { CFRelease(fmt) };
            return Err(err);
        }

        self.format_desc = fmt;
        self.session = session;
        Ok(())
    }

    fn destroy_session(&mut self) {
        if !self.session.is_null() {
            unsafe {
                VTDecompressionSessionWaitForAsynchronousFrames(self.session);
                VTDecompressionSessionInvalidate(self.session);
                CFRelease(self.session);
            }
            self.session = ptr::null_mut();
        }
        if !self.format_desc.is_null() {
            unsafe { CFRelease(self.format_desc) };
            self.format_desc = ptr::null_mut();
        }
    }
}

impl VideoDecoder for VtH264Decoder {
    fn info(&self) -> &CodecInfo {
        &self.info
    }

    fn decode(
        &mut self,
        packet: &[u8],
        pts_100ns: i64,
    ) -> Result<Option<DecodedFrame>, CodecError> {
        if packet.is_empty() {
            return Ok(None);
        }

        let t0 = Instant::now();
        let (new_sps, new_pps, avcc) = extract_sps_pps_and_avcc(packet);
        let mut params_changed = false;
        if let Some(sps) = new_sps {
            if self.sps.as_deref() != Some(sps.as_slice()) {
                self.sps = Some(sps);
                params_changed = true;
            }
        }
        if let Some(pps) = new_pps {
            if self.pps.as_deref() != Some(pps.as_slice()) {
                self.pps = Some(pps);
                params_changed = true;
            }
        }

        if params_changed || self.session.is_null() {
            if let (Some(sps), Some(pps)) = (self.sps.clone(), self.pps.clone()) {
                self.rebuild_session(&sps, &pps)?;
            } else {
                return Ok(None);
            }
        }

        if avcc.is_empty() || self.session.is_null() || self.format_desc.is_null() {
            return Ok(None);
        }

        let mut block_buf = ptr::null_mut();
        let blk_status = unsafe {
            CMBlockBufferCreateWithMemoryBlock(
                ptr::null(),
                ptr::null_mut(),
                avcc.len(),
                ptr::null(),
                ptr::null(),
                0,
                avcc.len(),
                K_CM_BLOCK_BUFFER_ASSURE_MEMORY_NOW_FLAG,
                &mut block_buf,
            )
        };
        check_os(blk_status, "CMBlockBufferCreateWithMemoryBlock")?;

        let rep_status = unsafe {
            CMBlockBufferReplaceDataBytes(
                avcc.as_ptr().cast::<c_void>(),
                block_buf,
                0,
                avcc.len(),
            )
        };
        if let Err(err) = check_os(rep_status, "CMBlockBufferReplaceDataBytes") {
            unsafe { CFRelease(block_buf) };
            return Err(err);
        }

        let mut sample_buf: CMSampleBufferRef = ptr::null_mut();
        let sample_size = avcc.len();
        let sb_status = unsafe {
            CMSampleBufferCreateReady(
                ptr::null(),
                block_buf,
                self.format_desc,
                1,
                0,
                ptr::null(),
                1,
                &sample_size,
                &mut sample_buf,
            )
        };
        unsafe { CFRelease(block_buf) };
        check_os(sb_status, "CMSampleBufferCreateReady")?;

        let mut info_flags = 0u32;
        let dec_status = unsafe {
            VTDecompressionSessionDecodeFrame(
                self.session,
                sample_buf,
                0,
                ptr::null_mut(),
                &mut info_flags,
            )
        };
        unsafe {
            let _ = VTDecompressionSessionWaitForAsynchronousFrames(self.session);
            CFRelease(sample_buf);
        }
        check_os(dec_status, "VTDecompressionSessionDecodeFrame")?;

        let nv12 = self.sink.lock().ok().and_then(|mut q| q.pop_front());
        Ok(nv12.map(|frame| DecodedFrame {
            nv12: frame,
            pts_100ns,
            decode_time: Duration::from_nanos(t0.elapsed().as_nanos() as u64),
        }))
    }
}

impl Drop for VtH264Decoder {
    fn drop(&mut self) {
        self.destroy_session();
        if !self.sink_ptr.is_null() {
            unsafe {
                drop(Arc::from_raw(self.sink_ptr.cast::<Mutex<VecDeque<Nv12Frame>>>()));
            }
            self.sink_ptr = ptr::null_mut();
        }
    }
}

extern "C" fn vt_decompression_output_cb(
    decompression_output_ref_con: *mut c_void,
    _source_frame_ref_con: *mut c_void,
    status: i32,
    _info_flags: u32,
    image_buffer: CVImageBufferRef,
    _presentation_time_stamp: CMTime,
    _presentation_duration: CMTime,
) {
    if status != 0 || image_buffer.is_null() || decompression_output_ref_con.is_null() {
        return;
    }

    let lock_res = unsafe { CVPixelBufferLockBaseAddress(image_buffer, K_CV_PIXEL_BUFFER_LOCK_READ_ONLY) };
    if lock_res != 0 {
        return;
    }

    let w = unsafe { CVPixelBufferGetWidthOfPlane(image_buffer, 0) } as u32;
    let h = unsafe { CVPixelBufferGetHeightOfPlane(image_buffer, 0) } as u32;
    if validate_even_dimensions(w, h).is_err() {
        unsafe { CVPixelBufferUnlockBaseAddress(image_buffer, K_CV_PIXEL_BUFFER_LOCK_READ_ONLY) };
        return;
    }

    let w_usize = w as usize;
    let h_usize = h as usize;
    let mut data = vec![0u8; w_usize * h_usize + (w_usize * h_usize) / 2];

    unsafe {
        let y_src = CVPixelBufferGetBaseAddressOfPlane(image_buffer, 0);
        let y_stride = CVPixelBufferGetBytesPerRowOfPlane(image_buffer, 0);
        let uv_src = CVPixelBufferGetBaseAddressOfPlane(image_buffer, 1);
        let uv_stride = CVPixelBufferGetBytesPerRowOfPlane(image_buffer, 1);

        if !y_src.is_null() && !uv_src.is_null() && y_stride >= w_usize && uv_stride >= w_usize {
            for row in 0..h_usize {
                ptr::copy_nonoverlapping(
                    y_src.add(row * y_stride),
                    data.as_mut_ptr().add(row * w_usize),
                    w_usize,
                );
            }
            let uv_offset = w_usize * h_usize;
            for row in 0..(h_usize / 2) {
                ptr::copy_nonoverlapping(
                    uv_src.add(row * uv_stride),
                    data.as_mut_ptr().add(uv_offset + row * w_usize),
                    w_usize,
                );
            }
        }
        CVPixelBufferUnlockBaseAddress(image_buffer, K_CV_PIXEL_BUFFER_LOCK_READ_ONLY);
    }

    let sink = unsafe { &*decompression_output_ref_con.cast::<Mutex<VecDeque<Nv12Frame>>>() };
    if let Ok(mut guard) = sink.lock() {
        guard.push_back(Nv12Frame {
            width: w,
            height: h,
            data,
        });
    }
}
