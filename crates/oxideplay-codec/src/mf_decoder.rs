//! Low-latency Windows Media Foundation H.264 decoder (NV12 output with stride/aperture handling).

use crate::mf_common::{
    create_sample_from_bytes, pack_u64, read_friendly_name, set_codec_u32,
    unlock_async_mft_if_needed, unpack_u64, MfGuard, MftActivateList,
};
use crate::{validate_even_dimensions, CodecError, CodecInfo, DecodedFrame, Nv12Frame, VideoDecoder};
use std::collections::VecDeque;
use std::time::Instant;
use tracing::{debug, info, warn};
use windows::core::Interface;
use windows::Win32::Media::MediaFoundation::{
    CODECAPI_AVDecVideoAcceleration_H264, CODECAPI_AVLowLatencyMode, ICodecAPI, IMFActivate,
    IMFMediaEventGenerator, IMFMediaType, IMFSample, IMFTransform, MFCreateMediaType,
    MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Video, MFTEnumEx, MFVideoArea,
    MFVideoFormat_H264, MFVideoFormat_NV12, MFVideoInterlace_Progressive,
    MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS, METransformHaveOutput, METransformNeedInput,
    MFT_CATEGORY_VIDEO_DECODER, MFT_ENUM_FLAG, MFT_ENUM_FLAG_ASYNCMFT, MFT_ENUM_FLAG_HARDWARE,
    MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT,
    MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_END_OF_STREAM, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
    MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES,
    MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO,
    MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE, MF_MT_DEFAULT_STRIDE,
    MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE,
    MF_MT_MINIMUM_DISPLAY_APERTURE, MF_MT_SUBTYPE,
};

/// Media Foundation H.264 decoder outputting tightly-packed NV12 frames.
pub struct MfH264Decoder {
    info: CodecInfo,
    target_width: u32,
    target_height: u32,
    coded_width: u32,
    coded_height: u32,
    display_width: u32,
    display_height: u32,
    output_stride: usize,
    frame_duration_100ns: i64,
    transform: IMFTransform,
    event_gen: Option<IMFMediaEventGenerator>,
    mft_provides_samples: bool,
    output_buf_size: u32,
    pending_inputs: usize,
    queued_outputs: VecDeque<DecodedFrame>,
    // Must stay last so COM interfaces release before MFShutdown/CoUninitialize.
    _guard: MfGuard,
}

unsafe impl Send for MfH264Decoder {}

#[derive(Debug, Clone, Copy)]
struct OutputLayout {
    coded_width: u32,
    coded_height: u32,
    display_width: u32,
    display_height: u32,
    stride: usize,
    mft_provides_samples: bool,
    output_buf_size: u32,
}

impl MfH264Decoder {
    /// Creates and configures a low-latency Media Foundation H.264 decoder.
    pub fn new(width: u32, height: u32, fps: u32) -> Result<Self, CodecError> {
        validate_even_dimensions(width, height)?;
        if fps == 0 {
            return Err(CodecError::InvalidFps(fps));
        }

        let guard = MfGuard::new()?;

        let input_filter = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_H264,
        };
        let output_filter = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_NV12,
        };

        // Prefer sync MFT first (Microsoft H.264 Decoder MFT supports DXVA acceleration via
        // CODECAPI_AVDecVideoAcceleration_H264 without async event quirks); fall back to hardware/async.
        let sync_flags = MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER;
        let hw_flags = MFT_ENUM_FLAG_HARDWARE
            | MFT_ENUM_FLAG_ASYNCMFT
            | MFT_ENUM_FLAG_SYNCMFT
            | MFT_ENUM_FLAG_SORTANDFILTER;

        let mut last_err: Option<CodecError> = None;

        for (prefer_hw_flag, flags) in [(false, sync_flags), (true, hw_flags)] {
            let list = enum_decoders(flags, &input_filter, &output_filter)?;
            for slot in list.as_slice() {
                let Some(activate) = slot.as_ref() else {
                    continue;
                };
                let name = read_friendly_name(activate);
                match try_init_decoder(activate, &name, prefer_hw_flag, width, height, fps) {
                    Ok(init) => {
                        info!(
                            decoder = %init.info.name,
                            hardware = init.info.is_hardware,
                            async_mft = init.info.is_async,
                            width,
                            height,
                            fps,
                            "Initialized Media Foundation H.264 decoder"
                        );
                        return Ok(Self {
                            info: init.info,
                            target_width: width,
                            target_height: height,
                            coded_width: init.layout.coded_width,
                            coded_height: init.layout.coded_height,
                            display_width: init.layout.display_width,
                            display_height: init.layout.display_height,
                            output_stride: init.layout.stride,
                            frame_duration_100ns: 10_000_000i64 / i64::from(fps),
                            transform: init.transform,
                            event_gen: init.event_gen,
                            mft_provides_samples: init.layout.mft_provides_samples,
                            output_buf_size: init.layout.output_buf_size,
                            pending_inputs: 0,
                            queued_outputs: VecDeque::new(),
                            _guard: guard,
                        });
                    }
                    Err(err) => {
                        warn!(decoder = %name, error = %err, "Failed to initialize decoder candidate");
                        last_err = Some(err);
                    }
                }
            }
        }

        Err(last_err.unwrap_or_else(|| {
            CodecError::NoMftAvailable("No H.264 Media Foundation decoder found".to_string())
        }))
    }

    fn negotiate_output(&mut self) -> Result<(), CodecError> {
        let layout = select_nv12_output_type(&self.transform, self.target_width, self.target_height)?;
        self.coded_width = layout.coded_width;
        self.coded_height = layout.coded_height;
        self.display_width = layout.display_width;
        self.display_height = layout.display_height;
        self.output_stride = layout.stride;
        self.mft_provides_samples = layout.mft_provides_samples;
        self.output_buf_size = layout.output_buf_size;
        debug!(
            coded_w = self.coded_width,
            coded_h = self.coded_height,
            display_w = self.display_width,
            display_h = self.display_height,
            stride = self.output_stride,
            "Decoder negotiated NV12 output layout"
        );
        Ok(())
    }

    fn pull_one_output(&mut self, decode_start: Instant) -> Result<Option<DecodedFrame>, CodecError> {
        loop {
            let allocated_sample: Option<IMFSample> = if self.mft_provides_samples {
                None
            } else {
                let min_bytes = self.output_stride * (self.coded_height as usize) * 3 / 2;
                let buf_size = self.output_buf_size.max(min_bytes as u32).max(64 * 1024);
                let buf = unsafe { MFCreateMemoryBuffer(buf_size) }.map_err(|e| {
                    CodecError::Windows {
                        context: "MFCreateMemoryBuffer(dec_out)",
                        source: e,
                    }
                })?;
                let sample = unsafe { MFCreateSample() }.map_err(|e| CodecError::Windows {
                    context: "MFCreateSample(dec_out)",
                    source: e,
                })?;
                unsafe {
                    sample.AddBuffer(&buf).map_err(|e| CodecError::Windows {
                        context: "IMFSample::AddBuffer(dec_out)",
                        source: e,
                    })?;
                }
                Some(sample)
            };

            let mut out_buf = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: std::mem::ManuallyDrop::new(allocated_sample),
                dwStatus: 0,
                pEvents: std::mem::ManuallyDrop::new(None),
            }];
            let mut status = 0u32;

            let res = unsafe { self.transform.ProcessOutput(0, &mut out_buf, &mut status) };

            let out_sample = unsafe { std::mem::ManuallyDrop::take(&mut out_buf[0].pSample) };
            let _events = unsafe { std::mem::ManuallyDrop::take(&mut out_buf[0].pEvents) };

            if let Err(err) = res {
                if err.code() == MF_E_TRANSFORM_STREAM_CHANGE {
                    self.negotiate_output()?;
                    continue;
                }
                if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT {
                    return Ok(None);
                }
                return Err(CodecError::Windows {
                    context: "IMFTransform::ProcessOutput(dec)",
                    source: err,
                });
            }

            let Some(sample) = out_sample else {
                return Ok(None);
            };

            let buffer = unsafe { sample.ConvertToContiguousBuffer() }.map_err(|e| {
                CodecError::Windows {
                    context: "IMFSample::ConvertToContiguousBuffer(dec)",
                    source: e,
                }
            })?;

            let raw = unsafe {
                let mut ptr: *mut u8 = std::ptr::null_mut();
                let mut cur_len = 0u32;
                buffer
                    .Lock(&mut ptr, None, Some(&mut cur_len))
                    .map_err(|e| CodecError::Windows {
                        context: "IMFMediaBuffer::Lock(dec_out)",
                        source: e,
                    })?;
                let slice = if ptr.is_null() || cur_len == 0 {
                    Vec::new()
                } else {
                    std::slice::from_raw_parts(ptr, cur_len as usize).to_vec()
                };
                buffer.Unlock().map_err(|e| CodecError::Windows {
                    context: "IMFMediaBuffer::Unlock(dec_out)",
                    source: e,
                })?;
                slice
            };

            if raw.is_empty() {
                return Ok(None);
            }

            let nv12 = extract_tight_nv12(
                &raw,
                self.coded_height,
                self.display_width,
                self.display_height,
                self.output_stride,
            )?;
            let pts_100ns = unsafe { sample.GetSampleTime() }.unwrap_or(0);

            return Ok(Some(DecodedFrame {
                nv12,
                pts_100ns,
                decode_time: decode_start.elapsed(),
            }));
        }
    }

    fn decode_sync(
        &mut self,
        sample: &IMFSample,
        start: Instant,
    ) -> Result<Option<DecodedFrame>, CodecError> {
        unsafe { self.transform.ProcessInput(0, sample, 0) }.map_err(|e| CodecError::Windows {
            context: "IMFTransform::ProcessInput(sync_dec)",
            source: e,
        })?;

        let mut latest = None;
        while let Some(frame) = self.pull_one_output(start)? {
            latest = Some(frame);
        }
        Ok(latest)
    }

    fn decode_async(
        &mut self,
        sample: &IMFSample,
        start: Instant,
    ) -> Result<Option<DecodedFrame>, CodecError> {
        let event_gen = self
            .event_gen
            .as_ref()
            .expect("async decoder must have IMFMediaEventGenerator")
            .clone();

        while self.pending_inputs == 0 {
            let event = unsafe { event_gen.GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0)) }
                .map_err(|e| CodecError::Windows {
                context: "IMFMediaEventGenerator::GetEvent(dec_wait_input)",
                source: e,
            })?;
            let ev_type = unsafe { event.GetType() }.map_err(|e| CodecError::Windows {
                context: "IMFMediaEvent::GetType(dec)",
                source: e,
            })?;
            if ev_type == METransformNeedInput.0 as u32 {
                self.pending_inputs += 1;
            } else if ev_type == METransformHaveOutput.0 as u32 {
                if let Some(frame) = self.pull_one_output(start)? {
                    self.queued_outputs.push_back(frame);
                }
            }
        }

        self.pending_inputs -= 1;
        unsafe { self.transform.ProcessInput(0, sample, 0) }.map_err(|e| CodecError::Windows {
            context: "IMFTransform::ProcessInput(async_dec)",
            source: e,
        })?;

        loop {
            let event = unsafe { event_gen.GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0)) }
                .map_err(|e| CodecError::Windows {
                context: "IMFMediaEventGenerator::GetEvent(dec_post_input)",
                source: e,
            })?;
            let ev_type = unsafe { event.GetType() }.map_err(|e| CodecError::Windows {
                context: "IMFMediaEvent::GetType(dec)",
                source: e,
            })?;
            if ev_type == METransformHaveOutput.0 as u32 {
                if let Some(frame) = self.pull_one_output(start)? {
                    self.queued_outputs.push_back(frame);
                }
                if let Some(frame) = self.queued_outputs.pop_front() {
                    return Ok(Some(frame));
                }
            } else if ev_type == METransformNeedInput.0 as u32 {
                self.pending_inputs += 1;
                return Ok(self.queued_outputs.pop_front());
            }
        }
    }
}

impl VideoDecoder for MfH264Decoder {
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

        let start = Instant::now();
        let sample = create_sample_from_bytes(packet, pts_100ns, self.frame_duration_100ns)?;

        if self.event_gen.is_some() {
            self.decode_async(&sample, start)
        } else {
            self.decode_sync(&sample, start)
        }
    }
}

impl Drop for MfH264Decoder {
    fn drop(&mut self) {
        unsafe {
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
        }
    }
}

struct DecoderInit {
    info: CodecInfo,
    transform: IMFTransform,
    event_gen: Option<IMFMediaEventGenerator>,
    layout: OutputLayout,
}

fn enum_decoders(
    flags: MFT_ENUM_FLAG,
    input_filter: &MFT_REGISTER_TYPE_INFO,
    output_filter: &MFT_REGISTER_TYPE_INFO,
) -> Result<MftActivateList, CodecError> {
    let mut ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0u32;
    unsafe {
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_DECODER,
            flags,
            Some(input_filter),
            Some(output_filter),
            &mut ptr,
            &mut count,
        )
    }
    .map_err(|e| CodecError::Windows {
        context: "MFTEnumEx(VIDEO_DECODER)",
        source: e,
    })?;
    Ok(unsafe { MftActivateList::from_raw(ptr, count) })
}

fn try_init_decoder(
    activate: &IMFActivate,
    name: &str,
    is_hardware_enum: bool,
    width: u32,
    height: u32,
    fps: u32,
) -> Result<DecoderInit, CodecError> {
    let transform: IMFTransform =
        unsafe { activate.ActivateObject() }.map_err(|e| CodecError::Windows {
            context: "IMFActivate::ActivateObject(dec)",
            source: e,
        })?;

    let is_async = unlock_async_mft_if_needed(&transform)?;
    let event_gen = if is_async {
        Some(transform.cast::<IMFMediaEventGenerator>().map_err(|e| {
            CodecError::Windows {
                context: "cast<IMFMediaEventGenerator>(dec)",
                source: e,
            }
        })?)
    } else {
        None
    };

    let mut dxva_enabled = false;
    if let Ok(api) = transform.cast::<ICodecAPI>() {
        // Microsoft H.264 decoder expects VT_UI4 for both LowLatencyMode and DXVA acceleration.
        set_codec_u32(&api, &CODECAPI_AVLowLatencyMode, "AVLowLatencyMode(dec)", 1);
        dxva_enabled = set_codec_u32(
            &api,
            &CODECAPI_AVDecVideoAcceleration_H264,
            "AVDecVideoAcceleration_H264",
            1,
        );
    }

    // Decoders require InputType before OutputType.
    let in_mt: IMFMediaType = unsafe { MFCreateMediaType() }.map_err(|e| CodecError::Windows {
        context: "MFCreateMediaType(dec_in)",
        source: e,
    })?;
    unsafe {
        in_mt
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .and_then(|_| in_mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264))
            .and_then(|_| in_mt.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(width, height)))
            .and_then(|_| in_mt.SetUINT64(&MF_MT_FRAME_RATE, pack_u64(fps, 1)))
            .and_then(|_| {
                in_mt.SetUINT32(
                    &MF_MT_INTERLACE_MODE,
                    MFVideoInterlace_Progressive.0 as u32,
                )
            })
            .map_err(|e| CodecError::Windows {
                context: "configure decoder input IMFMediaType",
                source: e,
            })?;
        transform
            .SetInputType(0, &in_mt, 0)
            .map_err(|e| CodecError::Windows {
                context: "IMFTransform::SetInputType(dec)",
                source: e,
            })?;
    }

    let layout = select_nv12_output_type(&transform, width, height)?;

    unsafe {
        transform
            .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
            .map_err(|e| CodecError::Windows {
                context: "MFT_MESSAGE_NOTIFY_BEGIN_STREAMING(dec)",
                source: e,
            })?;
        transform
            .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
            .map_err(|e| CodecError::Windows {
                context: "MFT_MESSAGE_NOTIFY_START_OF_STREAM(dec)",
                source: e,
            })?;
    }

    Ok(DecoderInit {
        info: CodecInfo {
            name: name.to_string(),
            is_hardware: is_hardware_enum || dxva_enabled,
            is_async,
        },
        transform,
        event_gen,
        layout,
    })
}

fn select_nv12_output_type(
    transform: &IMFTransform,
    target_width: u32,
    target_height: u32,
) -> Result<OutputLayout, CodecError> {
    let mut idx = 0u32;
    loop {
        let mt = match unsafe { transform.GetOutputAvailableType(0, idx) } {
            Ok(mt) => mt,
            Err(err) => {
                return Err(CodecError::Windows {
                    context: "IMFTransform::GetOutputAvailableType(NV12)",
                    source: err,
                });
            }
        };
        idx += 1;

        let subtype = unsafe { mt.GetGUID(&MF_MT_SUBTYPE) }.ok();
        if subtype != Some(MFVideoFormat_NV12) {
            continue;
        }

        unsafe {
            transform
                .SetOutputType(0, &mt, 0)
                .map_err(|e| CodecError::Windows {
                    context: "IMFTransform::SetOutputType(NV12)",
                    source: e,
                })?;
        }

        let current_mt = unsafe { transform.GetOutputCurrentType(0) }.unwrap_or(mt);
        let frame_size = unsafe { current_mt.GetUINT64(&MF_MT_FRAME_SIZE) }
            .unwrap_or(pack_u64(target_width, target_height));
        let (coded_width, coded_height) = unpack_u64(frame_size);
        let coded_width = coded_width.max(2);
        let coded_height = coded_height.max(2);

        let stride_raw = unsafe { current_mt.GetUINT32(&MF_MT_DEFAULT_STRIDE) }
            .map(|v| (v as i32).unsigned_abs())
            .unwrap_or(coded_width);
        let stride = (stride_raw.max(coded_width)) as usize;

        // H.264 encodes in 16x16 macroblocks (so 1080p often has coded_height == 1088).
        // Respect MF_MT_MINIMUM_DISPLAY_APERTURE or fall back to target dimensions when smaller.
        let (mut display_width, mut display_height) =
            read_display_aperture(&current_mt).unwrap_or((coded_width, coded_height));
        if display_width > target_width && target_width <= coded_width {
            display_width = target_width;
        }
        if display_height > target_height && target_height <= coded_height {
            display_height = target_height;
        }
        // Ensure even dimensions for NV12 output.
        display_width = (display_width & !1).max(2).min(coded_width & !1);
        display_height = (display_height & !1).max(2).min(coded_height & !1);

        let out_info =
            unsafe { transform.GetOutputStreamInfo(0) }.map_err(|e| CodecError::Windows {
                context: "GetOutputStreamInfo(dec)",
                source: e,
            })?;
        let provides_flags = (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0
            | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32;
        let mft_provides_samples = (out_info.dwFlags & provides_flags) != 0;

        return Ok(OutputLayout {
            coded_width,
            coded_height,
            display_width,
            display_height,
            stride,
            mft_provides_samples,
            output_buf_size: out_info.cbSize,
        });
    }
}

fn read_display_aperture(mt: &IMFMediaType) -> Option<(u32, u32)> {
    let mut area = MFVideoArea::default();
    let area_ptr = (&mut area as *mut MFVideoArea) as *mut u8;
    let area_slice =
        unsafe { std::slice::from_raw_parts_mut(area_ptr, std::mem::size_of::<MFVideoArea>()) };
    let mut cb = 0u32;
    unsafe { mt.GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, area_slice, Some(&mut cb)) }.ok()?;
    if cb as usize != std::mem::size_of::<MFVideoArea>() {
        return None;
    }
    if area.Area.cx > 0 && area.Area.cy > 0 {
        Some((area.Area.cx as u32, area.Area.cy as u32))
    } else {
        None
    }
}

fn extract_tight_nv12(
    raw: &[u8],
    coded_height: u32,
    display_width: u32,
    display_height: u32,
    stride: usize,
) -> Result<Nv12Frame, CodecError> {
    validate_even_dimensions(display_width, display_height)?;
    let dw = display_width as usize;
    let dh = display_height as usize;
    let ch = coded_height as usize;

    let uv_base = stride
        .checked_mul(ch)
        .ok_or(CodecError::InvalidDimensions {
            width: display_width,
            height: coded_height,
        })?;
    let uv_rows = dh / 2;
    let required = uv_base
        .checked_add(stride.saturating_mul(uv_rows.saturating_sub(1)))
        .and_then(|v| v.checked_add(dw))
        .ok_or(CodecError::InvalidDimensions {
            width: display_width,
            height: coded_height,
        })?;

    if raw.len() < required {
        return Err(CodecError::InvalidBufferSize {
            expected: required,
            actual: raw.len(),
        });
    }

    let mut out = Nv12Frame::new(display_width, display_height)?;
    let (y_dst, uv_dst) = out.data.split_at_mut(dw * dh);

    for row in 0..dh {
        let src_off = row * stride;
        let dst_off = row * dw;
        y_dst[dst_off..dst_off + dw].copy_from_slice(&raw[src_off..src_off + dw]);
    }

    for row in 0..uv_rows {
        let src_off = uv_base + row * stride;
        let dst_off = row * dw;
        uv_dst[dst_off..dst_off + dw].copy_from_slice(&raw[src_off..src_off + dw]);
    }

    Ok(out)
}
