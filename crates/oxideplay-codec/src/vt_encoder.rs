//! Apple VideoToolbox low-latency hardware H.264 encoder outputting Annex-B packets.

use crate::h264_nal::avcc_to_annex_b;
use crate::vt_common::{
    cf_number_f64, cf_number_i32, check_os, kCFBooleanFalse, kCFBooleanTrue,
    kCMSampleAttachmentKey_NotSync, kVTCompressionPropertyKey_AllowFrameReordering,
    kVTCompressionPropertyKey_AverageBitRate, kVTCompressionPropertyKey_ExpectedFrameRate,
    kVTCompressionPropertyKey_MaxKeyFrameInterval, kVTCompressionPropertyKey_ProfileLevel,
    kVTCompressionPropertyKey_RealTime, kVTEncodeFrameOptionKey_ForceKeyFrame,
    kVTProfileLevel_H264_Main_AutoLevel,
    kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder, CFArrayGetCount,
    CFArrayGetValueAtIndex, CFDictionaryGetValue, CFDictionarySetValue, CFRelease,
    CMBlockBufferCopyDataBytes, CMBlockBufferGetDataLength, CMSampleBufferGetDataBuffer,
    CMSampleBufferGetFormatDescription, CMSampleBufferGetSampleAttachmentsArray,
    CMVideoFormatDescriptionGetH264ParameterSetAtIndex, CMTime, CVPixelBufferCreate,
    CVPixelBufferGetBaseAddressOfPlane, CVPixelBufferGetBytesPerRowOfPlane,
    CVPixelBufferLockBaseAddress, CVPixelBufferRef, CVPixelBufferUnlockBaseAddress, CfGuard,
    VTCompressionSessionCompleteFrames, VTCompressionSessionCreate,
    VTCompressionSessionEncodeFrame, VTCompressionSessionInvalidate,
    VTCompressionSessionPrepareToEncodeFrames, VTSessionSetProperty, K_CM_VIDEO_CODEC_TYPE_H264,
    K_CV_PIXEL_FORMAT_420V,
};
use crate::{
    validate_even_dimensions, CodecError, CodecInfo, EncodedPacket, Nv12Frame, VideoEncoder,
};
use oxideplay_proto::VideoConfig;
use std::collections::VecDeque;
use std::ffi::c_void;
use std::ptr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tracing::{debug, info};

struct VtEncodedSlot {
    data: Vec<u8>,
    is_keyframe: bool,
}

/// Hardware-accelerated Apple VideoToolbox H.264 encoder for macOS.
pub struct VtH264Encoder {
    session: *mut c_void,
    sink: Arc<Mutex<VecDeque<VtEncodedSlot>>>,
    sink_ptr: *mut c_void,
    info: CodecInfo,
    width: u32,
    height: u32,
    fps: u32,
    pending_keyframe: bool,
}

unsafe impl Send for VtH264Encoder {}

impl VtH264Encoder {
    /// Initializes a low-latency Apple VideoToolbox H.264 encoder (`Main` profile, no B-frames).
    pub fn new(config: VideoConfig) -> Result<Self, CodecError> {
        validate_even_dimensions(config.width, config.height)?;
        if config.fps == 0 {
            return Err(CodecError::InvalidFps(config.fps));
        }

        let sink = Arc::new(Mutex::new(VecDeque::with_capacity(4)));
        let sink_ptr = Arc::into_raw(Arc::clone(&sink)).cast::<c_void>();

        let enc_spec = unsafe { CfGuard::new_mutable_dict()? };
        unsafe {
            CFDictionarySetValue(
                enc_spec.as_mut_dict(),
                kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder,
                kCFBooleanTrue,
            );
        }

        let mut session: *mut c_void = ptr::null_mut();
        let status = unsafe {
            VTCompressionSessionCreate(
                ptr::null(),
                config.width as i32,
                config.height as i32,
                K_CM_VIDEO_CODEC_TYPE_H264,
                enc_spec.as_dict(),
                ptr::null(),
                ptr::null(),
                vt_compression_output_cb,
                sink_ptr,
                &mut session,
            )
        };
        if let Err(err) = check_os(status, "VTCompressionSessionCreate") {
            unsafe { drop(Arc::from_raw(sink_ptr.cast::<Mutex<VecDeque<VtEncodedSlot>>>())) };
            return Err(err);
        }

        let init_res = (|| -> Result<(), CodecError> {
            unsafe {
                check_os(
                    VTSessionSetProperty(
                        session,
                        kVTCompressionPropertyKey_RealTime,
                        kCFBooleanTrue,
                    ),
                    "VTSessionSetProperty(RealTime)",
                )?;
                check_os(
                    VTSessionSetProperty(
                        session,
                        kVTCompressionPropertyKey_AllowFrameReordering,
                        kCFBooleanFalse,
                    ),
                    "VTSessionSetProperty(AllowFrameReordering)",
                )?;
                let _ = VTSessionSetProperty(
                    session,
                    kVTCompressionPropertyKey_ProfileLevel,
                    kVTProfileLevel_H264_Main_AutoLevel,
                );
                let br_num = cf_number_i32(config.bitrate_bps.clamp(250_000, 100_000_000) as i32)?;
                check_os(
                    VTSessionSetProperty(
                        session,
                        kVTCompressionPropertyKey_AverageBitRate,
                        br_num.0,
                    ),
                    "VTSessionSetProperty(AverageBitRate)",
                )?;
                let fps_num = cf_number_f64(f64::from(config.fps))?;
                check_os(
                    VTSessionSetProperty(
                        session,
                        kVTCompressionPropertyKey_ExpectedFrameRate,
                        fps_num.0,
                    ),
                    "VTSessionSetProperty(ExpectedFrameRate)",
                )?;
                let gop_num = cf_number_i32(config.keyframe_interval_frames.max(1) as i32)?;
                check_os(
                    VTSessionSetProperty(
                        session,
                        kVTCompressionPropertyKey_MaxKeyFrameInterval,
                        gop_num.0,
                    ),
                    "VTSessionSetProperty(MaxKeyFrameInterval)",
                )?;
                check_os(
                    VTCompressionSessionPrepareToEncodeFrames(session),
                    "VTCompressionSessionPrepareToEncodeFrames",
                )?;
            }
            Ok(())
        })();

        if let Err(err) = init_res {
            unsafe {
                VTCompressionSessionInvalidate(session);
                CFRelease(session);
                drop(Arc::from_raw(sink_ptr.cast::<Mutex<VecDeque<VtEncodedSlot>>>()));
            }
            return Err(err);
        }

        let info = CodecInfo {
            name: "Apple VideoToolbox H.264".to_string(),
            is_hardware: true,
            is_async: false,
        };
        info!(
            encoder = %info.name,
            width = config.width,
            height = config.height,
            fps = config.fps,
            bitrate_bps = config.bitrate_bps,
            "Initialized VideoToolbox H.264 encoder"
        );

        Ok(Self {
            session,
            sink,
            sink_ptr,
            info,
            width: config.width,
            height: config.height,
            fps: config.fps,
            pending_keyframe: false,
        })
    }

    fn fill_nv12_pixel_buffer(&self, frame: &Nv12Frame) -> Result<CVPixelBufferRef, CodecError> {
        let mut pb: CVPixelBufferRef = ptr::null_mut();
        let status = unsafe {
            CVPixelBufferCreate(
                ptr::null(),
                self.width as usize,
                self.height as usize,
                K_CV_PIXEL_FORMAT_420V,
                ptr::null(),
                &mut pb,
            )
        };
        check_os(status, "CVPixelBufferCreate")?;

        let lock_res = unsafe { CVPixelBufferLockBaseAddress(pb, 0) };
        if let Err(err) = check_os(lock_res, "CVPixelBufferLockBaseAddress") {
            unsafe { CFRelease(pb) };
            return Err(err);
        }

        let (y_src, uv_src) = frame.planes()?;
        let w = self.width as usize;
        let h = self.height as usize;

        unsafe {
            let y_dst = CVPixelBufferGetBaseAddressOfPlane(pb, 0);
            let y_stride = CVPixelBufferGetBytesPerRowOfPlane(pb, 0);
            for row in 0..h {
                ptr::copy_nonoverlapping(
                    y_src.as_ptr().add(row * w),
                    y_dst.add(row * y_stride),
                    w,
                );
            }

            let uv_dst = CVPixelBufferGetBaseAddressOfPlane(pb, 1);
            let uv_stride = CVPixelBufferGetBytesPerRowOfPlane(pb, 1);
            for row in 0..(h / 2) {
                ptr::copy_nonoverlapping(
                    uv_src.as_ptr().add(row * w),
                    uv_dst.add(row * uv_stride),
                    w,
                );
            }

            CVPixelBufferUnlockBaseAddress(pb, 0);
        }

        Ok(pb)
    }
}

impl VideoEncoder for VtH264Encoder {
    fn info(&self) -> &CodecInfo {
        &self.info
    }

    fn encode(
        &mut self,
        frame: &Nv12Frame,
        pts_100ns: i64,
    ) -> Result<Option<EncodedPacket>, CodecError> {
        if frame.width != self.width || frame.height != self.height {
            return Err(CodecError::InvalidDimensions {
                width: frame.width,
                height: frame.height,
            });
        }
        frame.validate()?;

        let t0 = Instant::now();
        let pb = self.fill_nv12_pixel_buffer(frame)?;

        let frame_props = if self.pending_keyframe {
            self.pending_keyframe = false;
            let dict = unsafe { CfGuard::new_mutable_dict()? };
            unsafe {
                CFDictionarySetValue(
                    dict.as_mut_dict(),
                    kVTEncodeFrameOptionKey_ForceKeyFrame,
                    kCFBooleanTrue,
                );
            }
            Some(dict)
        } else {
            None
        };

        let pts = CMTime::new(pts_100ns, 10_000_000);
        let duration = CMTime::new(10_000_000 / i64::from(self.fps.max(1)), 10_000_000);
        let mut info_flags = 0u32;

        let enc_status = unsafe {
            VTCompressionSessionEncodeFrame(
                self.session,
                pb,
                pts,
                duration,
                frame_props.as_ref().map_or(ptr::null(), CfGuard::as_dict),
                ptr::null_mut(),
                &mut info_flags,
            )
        };
        unsafe { CFRelease(pb) };
        drop(frame_props);
        check_os(enc_status, "VTCompressionSessionEncodeFrame")?;

        let complete_status =
            unsafe { VTCompressionSessionCompleteFrames(self.session, CMTime::INVALID) };
        check_os(complete_status, "VTCompressionSessionCompleteFrames")?;

        let slot = self.sink.lock().ok().and_then(|mut q| q.pop_front());
        Ok(slot.map(|pkt| EncodedPacket {
            data: pkt.data,
            is_keyframe: pkt.is_keyframe,
            pts_100ns,
            encode_time: Duration::from_nanos(t0.elapsed().as_nanos() as u64),
        }))
    }

    fn force_keyframe(&mut self) -> Result<(), CodecError> {
        self.pending_keyframe = true;
        Ok(())
    }

    fn set_bitrate(&mut self, bitrate_bps: u32) -> Result<(), CodecError> {
        let clamped = bitrate_bps.clamp(250_000, 100_000_000);
        unsafe {
            let br_num = cf_number_i32(clamped as i32)?;
            check_os(
                VTSessionSetProperty(
                    self.session,
                    kVTCompressionPropertyKey_AverageBitRate,
                    br_num.0,
                ),
                "VTSessionSetProperty(AverageBitRate)",
            )?;
        }
        debug!(bitrate_bps = clamped, "Updated VideoToolbox H.264 target bitrate");
        Ok(())
    }
}

impl Drop for VtH264Encoder {
    fn drop(&mut self) {
        if !self.session.is_null() {
            unsafe {
                VTCompressionSessionInvalidate(self.session);
                CFRelease(self.session);
            }
            self.session = ptr::null_mut();
        }
        if !self.sink_ptr.is_null() {
            unsafe {
                drop(Arc::from_raw(
                    self.sink_ptr.cast::<Mutex<VecDeque<VtEncodedSlot>>>(),
                ));
            }
            self.sink_ptr = ptr::null_mut();
        }
    }
}

extern "C" fn vt_compression_output_cb(
    output_callback_ref_con: *mut c_void,
    _source_frame_ref_con: *mut c_void,
    status: i32,
    _info_flags: u32,
    sample_buffer: *mut c_void,
) {
    if status != 0 || sample_buffer.is_null() || output_callback_ref_con.is_null() {
        return;
    }

    let sink = unsafe { &*output_callback_ref_con.cast::<Mutex<VecDeque<VtEncodedSlot>>>() };
    let is_keyframe = unsafe { sample_is_keyframe(sample_buffer) };

    let mut sps: Option<Vec<u8>> = None;
    let mut pps: Option<Vec<u8>> = None;
    let mut nal_len_size: usize = 4;

    if is_keyframe {
        unsafe {
            let fmt = CMSampleBufferGetFormatDescription(sample_buffer);
            if !fmt.is_null() {
                let mut ptr_out: *const u8 = ptr::null();
                let mut size_out: usize = 0;
                let mut count_out: usize = 0;
                let mut hdr_len: i32 = 4;
                if CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                    fmt,
                    0,
                    &mut ptr_out,
                    &mut size_out,
                    &mut count_out,
                    &mut hdr_len,
                ) == 0
                    && !ptr_out.is_null()
                    && size_out > 0
                {
                    sps = Some(std::slice::from_raw_parts(ptr_out, size_out).to_vec());
                    nal_len_size = hdr_len.clamp(1, 4) as usize;
                }
                if count_out > 1 {
                    let mut ptr_out2: *const u8 = ptr::null();
                    let mut size_out2: usize = 0;
                    if CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                        fmt,
                        1,
                        &mut ptr_out2,
                        &mut size_out2,
                        ptr::null_mut(),
                        ptr::null_mut(),
                    ) == 0
                        && !ptr_out2.is_null()
                        && size_out2 > 0
                    {
                        pps = Some(std::slice::from_raw_parts(ptr_out2, size_out2).to_vec());
                    }
                }
            }
        }
    }

    let block_buf = unsafe { CMSampleBufferGetDataBuffer(sample_buffer) };
    if block_buf.is_null() {
        return;
    }
    let total_len = unsafe { CMBlockBufferGetDataLength(block_buf) };
    if total_len == 0 {
        return;
    }
    let mut avcc = vec![0u8; total_len];
    let copy_res = unsafe {
        CMBlockBufferCopyDataBytes(block_buf, 0, total_len, avcc.as_mut_ptr().cast::<c_void>())
    };
    if copy_res != 0 {
        return;
    }

    let annex_b = avcc_to_annex_b(&avcc, sps.as_deref(), pps.as_deref(), nal_len_size);
    if !annex_b.is_empty() {
        if let Ok(mut guard) = sink.lock() {
            guard.push_back(VtEncodedSlot {
                data: annex_b,
                is_keyframe,
            });
        }
    }
}

unsafe fn sample_is_keyframe(sample_buffer: *mut c_void) -> bool {
    let attachments = unsafe { CMSampleBufferGetSampleAttachmentsArray(sample_buffer, 0) };
    if attachments.is_null() || unsafe { CFArrayGetCount(attachments) } == 0 {
        return true;
    }
    let dict = unsafe { CFArrayGetValueAtIndex(attachments, 0) };
    if dict.is_null() {
        return true;
    }
    let not_sync = unsafe { CFDictionaryGetValue(dict, kCMSampleAttachmentKey_NotSync) };
    not_sync.is_null() || not_sync != unsafe { kCFBooleanTrue }
}
