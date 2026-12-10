//! Hardware-accelerated Windows Media Foundation H.264 encoder (Async + Sync MFT).

use crate::mf_common::{
    contains_annexb_idr, create_sample_from_bytes, pack_u64, read_friendly_name, set_codec_bool,
    set_codec_u32, unlock_async_mft_if_needed, MfGuard, MftActivateList,
};
use crate::{validate_even_dimensions, CodecError, CodecInfo, EncodedPacket, Nv12Frame, VideoEncoder};
use oxideplay_proto::{VideoConfig, VIDEO_MAX_BITRATE_BPS, VIDEO_MIN_BITRATE_BPS};
use std::collections::VecDeque;
use std::time::Instant;
use tracing::{debug, info, warn};
use windows::core::Interface;
use windows::Win32::Media::MediaFoundation::{
    eAVEncCommonRateControlMode_CBR, eAVEncH264VProfile_Main, CODECAPI_AVEncCommonMeanBitRate,
    CODECAPI_AVEncCommonRateControlMode, CODECAPI_AVEncMPVDefaultBPictureCount,
    CODECAPI_AVEncMPVGOPSize, CODECAPI_AVEncVideoForceKeyFrame, CODECAPI_AVLowLatencyMode,
    ICodecAPI, IMFActivate, IMFMediaEventGenerator, IMFMediaType, IMFSample, IMFTransform,
    MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Video, MFTEnumEx,
    MFSampleExtension_CleanPoint, MFVideoFormat_H264, MFVideoFormat_NV12,
    MFVideoInterlace_Progressive, MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS, METransformHaveOutput,
    METransformNeedInput, MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG, MFT_ENUM_FLAG_ASYNCMFT,
    MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT, MFT_MESSAGE_COMMAND_FLUSH,
    MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_END_OF_STREAM,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
    MFT_REGISTER_TYPE_INFO, MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE,
    MF_MT_AVG_BITRATE, MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE,
    MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MPEG2_PROFILE, MF_MT_SUBTYPE,
};

/// Media Foundation H.264 video encoder preferring GPU hardware MFTs (AMF/NVENC/QSV).
pub struct MfH264Encoder {
    info: CodecInfo,
    config: VideoConfig,
    frame_duration_100ns: i64,
    transform: IMFTransform,
    codec_api: Option<ICodecAPI>,
    event_gen: Option<IMFMediaEventGenerator>,
    mft_provides_samples: bool,
    output_buf_size: u32,
    pending_inputs: usize,
    queued_outputs: VecDeque<EncodedPacket>,
    // Must stay last so COM interfaces release before MFShutdown/CoUninitialize.
    _guard: MfGuard,
}

unsafe impl Send for MfH264Encoder {}

impl MfH264Encoder {
    /// Creates and configures a low-latency Media Foundation H.264 encoder.
    pub fn new(config: VideoConfig) -> Result<Self, CodecError> {
        validate_even_dimensions(config.width, config.height)?;
        if config.fps == 0 {
            return Err(CodecError::InvalidFps(config.fps));
        }

        let guard = MfGuard::new()?;

        let input_filter = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_NV12,
        };
        let output_filter = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_H264,
        };

        let hw_flags = MFT_ENUM_FLAG_HARDWARE
            | MFT_ENUM_FLAG_ASYNCMFT
            | MFT_ENUM_FLAG_SYNCMFT
            | MFT_ENUM_FLAG_SORTANDFILTER;
        let sw_flags = MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER;

        let mut last_err: Option<CodecError> = None;

        for (is_hardware, flags) in [(true, hw_flags), (false, sw_flags)] {
            let list = enum_encoders(flags, &input_filter, &output_filter)?;
            for slot in list.as_slice() {
                let Some(activate) = slot.as_ref() else {
                    continue;
                };
                let name = read_friendly_name(activate);
                match try_init_encoder(activate, &name, is_hardware, config) {
                    Ok(init) => {
                        info!(
                            encoder = %init.info.name,
                            hardware = init.info.is_hardware,
                            async_mft = init.info.is_async,
                            width = config.width,
                            height = config.height,
                            fps = config.fps,
                            bitrate_bps = config.bitrate_bps,
                            "Initialized Media Foundation H.264 encoder"
                        );
                        return Ok(Self {
                            info: init.info,
                            config,
                            frame_duration_100ns: 10_000_000i64 / i64::from(config.fps),
                            transform: init.transform,
                            codec_api: init.codec_api,
                            event_gen: init.event_gen,
                            mft_provides_samples: init.mft_provides_samples,
                            output_buf_size: init.output_buf_size,
                            pending_inputs: 0,
                            queued_outputs: VecDeque::new(),
                            _guard: guard,
                        });
                    }
                    Err(err) => {
                        warn!(encoder = %name, error = %err, "Failed to initialize encoder candidate");
                        last_err = Some(err);
                    }
                }
            }
        }

        Err(last_err.unwrap_or_else(|| {
            CodecError::NoMftAvailable("No H.264 Media Foundation encoder found".to_string())
        }))
    }

    fn pull_one_output(&self, encode_start: Instant) -> Result<Option<EncodedPacket>, CodecError> {
        let allocated_sample: Option<IMFSample> = if self.mft_provides_samples {
            None
        } else {
            let buf_size = self.output_buf_size.max(512 * 1024);
            let buf = unsafe { MFCreateMemoryBuffer(buf_size) }.map_err(|e| {
                CodecError::Windows {
                    context: "MFCreateMemoryBuffer(enc_out)",
                    source: e,
                }
            })?;
            let sample = unsafe { MFCreateSample() }.map_err(|e| CodecError::Windows {
                context: "MFCreateSample(enc_out)",
                source: e,
            })?;
            unsafe {
                sample.AddBuffer(&buf).map_err(|e| CodecError::Windows {
                    context: "IMFSample::AddBuffer(enc_out)",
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
            if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT {
                return Ok(None);
            }
            if err.code() == MF_E_TRANSFORM_STREAM_CHANGE {
                debug!("Encoder reported MF_E_TRANSFORM_STREAM_CHANGE");
                return Ok(None);
            }
            return Err(CodecError::Windows {
                context: "IMFTransform::ProcessOutput(enc)",
                source: err,
            });
        }

        let Some(sample) = out_sample else {
            return Ok(None);
        };

        let buffer = unsafe { sample.ConvertToContiguousBuffer() }.map_err(|e| {
            CodecError::Windows {
                context: "IMFSample::ConvertToContiguousBuffer(enc)",
                source: e,
            }
        })?;

        let bytes = unsafe {
            let mut ptr: *mut u8 = std::ptr::null_mut();
            let mut cur_len = 0u32;
            buffer
                .Lock(&mut ptr, None, Some(&mut cur_len))
                .map_err(|e| CodecError::Windows {
                    context: "IMFMediaBuffer::Lock(enc_out)",
                    source: e,
                })?;
            let slice = if ptr.is_null() || cur_len == 0 {
                Vec::new()
            } else {
                std::slice::from_raw_parts(ptr, cur_len as usize).to_vec()
            };
            buffer.Unlock().map_err(|e| CodecError::Windows {
                context: "IMFMediaBuffer::Unlock(enc_out)",
                source: e,
            })?;
            slice
        };

        if bytes.is_empty() {
            return Ok(None);
        }

        let clean_point = unsafe { sample.GetUINT32(&MFSampleExtension_CleanPoint) }.unwrap_or(0) != 0;
        let is_keyframe = clean_point || contains_annexb_idr(&bytes);
        let pts_100ns = unsafe { sample.GetSampleTime() }.unwrap_or(0);

        Ok(Some(EncodedPacket {
            data: bytes,
            is_keyframe,
            pts_100ns,
            encode_time: encode_start.elapsed(),
        }))
    }

    fn encode_async(
        &mut self,
        sample: &IMFSample,
        start: Instant,
    ) -> Result<Option<EncodedPacket>, CodecError> {
        let event_gen = self
            .event_gen
            .as_ref()
            .expect("async encoder must have IMFMediaEventGenerator")
            .clone();

        // Wait until the MFT is ready to accept an input sample.
        while self.pending_inputs == 0 {
            let event = unsafe { event_gen.GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0)) }
                .map_err(|e| CodecError::Windows {
                context: "IMFMediaEventGenerator::GetEvent(wait_input)",
                source: e,
            })?;
            let ev_type = unsafe { event.GetType() }.map_err(|e| CodecError::Windows {
                context: "IMFMediaEvent::GetType",
                source: e,
            })?;

            if ev_type == METransformNeedInput.0 as u32 {
                self.pending_inputs += 1;
            } else if ev_type == METransformHaveOutput.0 as u32 {
                if let Some(pkt) = self.pull_one_output(start)? {
                    self.queued_outputs.push_back(pkt);
                }
            }
        }

        self.pending_inputs -= 1;
        unsafe { self.transform.ProcessInput(0, sample, 0) }.map_err(|e| CodecError::Windows {
            context: "IMFTransform::ProcessInput(async_enc)",
            source: e,
        })?;

        // Drain events until we receive an output packet OR the MFT asks for the next input.
        loop {
            let event = unsafe { event_gen.GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0)) }
                .map_err(|e| CodecError::Windows {
                context: "IMFMediaEventGenerator::GetEvent(post_input)",
                source: e,
            })?;
            let ev_type = unsafe { event.GetType() }.map_err(|e| CodecError::Windows {
                context: "IMFMediaEvent::GetType",
                source: e,
            })?;

            if ev_type == METransformHaveOutput.0 as u32 {
                if let Some(pkt) = self.pull_one_output(start)? {
                    self.queued_outputs.push_back(pkt);
                }
                if let Some(pkt) = self.queued_outputs.pop_front() {
                    return Ok(Some(pkt));
                }
            } else if ev_type == METransformNeedInput.0 as u32 {
                self.pending_inputs += 1;
                return Ok(self.queued_outputs.pop_front());
            }
        }
    }

    fn encode_sync(
        &mut self,
        sample: &IMFSample,
        start: Instant,
    ) -> Result<Option<EncodedPacket>, CodecError> {
        unsafe { self.transform.ProcessInput(0, sample, 0) }.map_err(|e| CodecError::Windows {
            context: "IMFTransform::ProcessInput(sync_enc)",
            source: e,
        })?;
        self.pull_one_output(start)
    }
}

impl VideoEncoder for MfH264Encoder {
    fn info(&self) -> &CodecInfo {
        &self.info
    }

    fn encode(
        &mut self,
        frame: &Nv12Frame,
        pts_100ns: i64,
    ) -> Result<Option<EncodedPacket>, CodecError> {
        frame.validate()?;
        if frame.width != self.config.width || frame.height != self.config.height {
            return Err(CodecError::InvalidDimensions {
                width: frame.width,
                height: frame.height,
            });
        }

        let start = Instant::now();
        let sample = create_sample_from_bytes(&frame.data, pts_100ns, self.frame_duration_100ns)?;

        if self.event_gen.is_some() {
            self.encode_async(&sample, start)
        } else {
            self.encode_sync(&sample, start)
        }
    }

    fn force_keyframe(&mut self) -> Result<(), CodecError> {
        if let Some(codec_api) = &self.codec_api {
            if set_codec_u32(
                codec_api,
                &CODECAPI_AVEncVideoForceKeyFrame,
                "AVEncVideoForceKeyFrame",
                1,
            ) {
                return Ok(());
            }
        }
        warn!("Encoder does not support CODECAPI_AVEncVideoForceKeyFrame");
        Ok(())
    }

    fn set_bitrate(&mut self, bitrate_bps: u32) -> Result<(), CodecError> {
        let clamped = bitrate_bps.clamp(VIDEO_MIN_BITRATE_BPS, VIDEO_MAX_BITRATE_BPS);
        if clamped == self.config.bitrate_bps {
            return Ok(());
        }
        if let Some(codec_api) = &self.codec_api {
            if set_codec_u32(
                codec_api,
                &CODECAPI_AVEncCommonMeanBitRate,
                "AVEncCommonMeanBitRate",
                clamped,
            ) {
                self.config.bitrate_bps = clamped;
                info!(
                    bitrate_bps = clamped,
                    encoder = %self.info.name,
                    "Updated H.264 encoder target bitrate dynamically"
                );
                return Ok(());
            }
        }
        warn!(
            bitrate_bps = clamped,
            encoder = %self.info.name,
            "Encoder does not support dynamic CODECAPI_AVEncCommonMeanBitRate updates"
        );
        Ok(())
    }
}

impl Drop for MfH264Encoder {
    fn drop(&mut self) {
        unsafe {
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
        }
    }
}

struct EncoderInit {
    info: CodecInfo,
    transform: IMFTransform,
    codec_api: Option<ICodecAPI>,
    event_gen: Option<IMFMediaEventGenerator>,
    mft_provides_samples: bool,
    output_buf_size: u32,
}

fn enum_encoders(
    flags: MFT_ENUM_FLAG,
    input_filter: &MFT_REGISTER_TYPE_INFO,
    output_filter: &MFT_REGISTER_TYPE_INFO,
) -> Result<MftActivateList, CodecError> {
    let mut ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0u32;
    unsafe {
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            flags,
            Some(input_filter),
            Some(output_filter),
            &mut ptr,
            &mut count,
        )
    }
    .map_err(|e| CodecError::Windows {
        context: "MFTEnumEx(VIDEO_ENCODER)",
        source: e,
    })?;
    Ok(unsafe { MftActivateList::from_raw(ptr, count) })
}

fn try_init_encoder(
    activate: &IMFActivate,
    name: &str,
    is_hardware: bool,
    config: VideoConfig,
) -> Result<EncoderInit, CodecError> {
    let transform: IMFTransform =
        unsafe { activate.ActivateObject() }.map_err(|e| CodecError::Windows {
            context: "IMFActivate::ActivateObject(enc)",
            source: e,
        })?;

    let is_async = unlock_async_mft_if_needed(&transform)?;
    let event_gen = if is_async {
        Some(transform.cast::<IMFMediaEventGenerator>().map_err(|e| {
            CodecError::Windows {
                context: "cast<IMFMediaEventGenerator>(enc)",
                source: e,
            }
        })?)
    } else {
        None
    };

    let codec_api = transform.cast::<ICodecAPI>().ok();
    if let Some(api) = &codec_api {
        set_codec_bool(api, &CODECAPI_AVLowLatencyMode, "AVLowLatencyMode", true);
        set_codec_u32(
            api,
            &CODECAPI_AVEncCommonRateControlMode,
            "AVEncCommonRateControlMode",
            eAVEncCommonRateControlMode_CBR.0 as u32,
        );
        set_codec_u32(
            api,
            &CODECAPI_AVEncCommonMeanBitRate,
            "AVEncCommonMeanBitRate",
            config.bitrate_bps,
        );
        set_codec_u32(
            api,
            &CODECAPI_AVEncMPVDefaultBPictureCount,
            "AVEncMPVDefaultBPictureCount",
            0,
        );
        set_codec_u32(
            api,
            &CODECAPI_AVEncMPVGOPSize,
            "AVEncMPVGOPSize",
            config.keyframe_interval_frames.max(1),
        );
    }

    // Encoders require OutputType before InputType.
    set_encoder_output_type(&transform, config)?;
    set_encoder_input_type(&transform, config)?;

    unsafe {
        transform
            .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
            .map_err(|e| CodecError::Windows {
                context: "MFT_MESSAGE_NOTIFY_BEGIN_STREAMING(enc)",
                source: e,
            })?;
        transform
            .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
            .map_err(|e| CodecError::Windows {
                context: "MFT_MESSAGE_NOTIFY_START_OF_STREAM(enc)",
                source: e,
            })?;
    }

    let out_info = unsafe { transform.GetOutputStreamInfo(0) }.map_err(|e| CodecError::Windows {
        context: "GetOutputStreamInfo(enc)",
        source: e,
    })?;
    let provides_flags = (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0
        | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32;
    let mft_provides_samples = (out_info.dwFlags & provides_flags) != 0;

    Ok(EncoderInit {
        info: CodecInfo {
            name: name.to_string(),
            is_hardware,
            is_async,
        },
        transform,
        codec_api,
        event_gen,
        mft_provides_samples,
        output_buf_size: out_info.cbSize,
    })
}

fn set_encoder_output_type(transform: &IMFTransform, config: VideoConfig) -> Result<(), CodecError> {
    let build_mt = |with_profile: bool| -> Result<IMFMediaType, CodecError> {
        let mt: IMFMediaType = unsafe { MFCreateMediaType() }.map_err(|e| CodecError::Windows {
            context: "MFCreateMediaType(enc_out)",
            source: e,
        })?;
        unsafe {
            mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .and_then(|_| mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264))
                .and_then(|_| {
                    mt.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(config.width, config.height))
                })
                .and_then(|_| mt.SetUINT64(&MF_MT_FRAME_RATE, pack_u64(config.fps, 1)))
                .and_then(|_| mt.SetUINT32(&MF_MT_AVG_BITRATE, config.bitrate_bps))
                .and_then(|_| {
                    mt.SetUINT32(
                        &MF_MT_INTERLACE_MODE,
                        MFVideoInterlace_Progressive.0 as u32,
                    )
                })
                .map_err(|e| CodecError::Windows {
                    context: "configure encoder output IMFMediaType",
                    source: e,
                })?;
            if with_profile {
                let _ = mt.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_Main.0 as u32);
            }
        }
        Ok(mt)
    };

    let mt = build_mt(true)?;
    if unsafe { transform.SetOutputType(0, &mt, 0) }.is_ok() {
        return Ok(());
    }

    let mt_fallback = build_mt(false)?;
    unsafe { transform.SetOutputType(0, &mt_fallback, 0) }.map_err(|e| CodecError::Windows {
        context: "IMFTransform::SetOutputType(enc)",
        source: e,
    })
}

fn set_encoder_input_type(transform: &IMFTransform, config: VideoConfig) -> Result<(), CodecError> {
    let mt: IMFMediaType = unsafe { MFCreateMediaType() }.map_err(|e| CodecError::Windows {
        context: "MFCreateMediaType(enc_in)",
        source: e,
    })?;
    unsafe {
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .and_then(|_| mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12))
            .and_then(|_| mt.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(config.width, config.height)))
            .and_then(|_| mt.SetUINT64(&MF_MT_FRAME_RATE, pack_u64(config.fps, 1)))
            .and_then(|_| {
                mt.SetUINT32(
                    &MF_MT_INTERLACE_MODE,
                    MFVideoInterlace_Progressive.0 as u32,
                )
            })
            .and_then(|_| mt.SetUINT32(&MF_MT_DEFAULT_STRIDE, config.width))
            .map_err(|e| CodecError::Windows {
                context: "configure encoder input IMFMediaType",
                source: e,
            })?;
        transform.SetInputType(0, &mt, 0).map_err(|e| CodecError::Windows {
            context: "IMFTransform::SetInputType(enc)",
            source: e,
        })?;
    }
    Ok(())
}
