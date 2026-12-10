//! Shared Media Foundation COM/RAII helpers and attribute utilities.

use crate::CodecError;
use std::ffi::c_void;
use tracing::debug;
use windows::core::{Interface, GUID, HRESULT, VARIANT};
use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
use windows::Win32::Media::MediaFoundation::{
    ICodecAPI, IMFActivate, IMFAttributes, IMFMediaBuffer, IMFSample, IMFTransform,
    MFCreateMemoryBuffer, MFCreateSample, MFShutdown, MFStartup, MFSTARTUP_LITE, MF_VERSION,
    MFT_FRIENDLY_NAME_Attribute,
};
use windows::Win32::System::Com::{
    CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_MULTITHREADED,
};

/// RAII guard for COM + Windows Media Foundation lifetime.
pub struct MfGuard {
    com_initialized: bool,
}

impl MfGuard {
    /// Initializes COM (`COINIT_MULTITHREADED` if not already initialized) and Media Foundation.
    pub fn new() -> Result<Self, CodecError> {
        let hr: HRESULT = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let com_initialized = if hr.is_ok() {
            true
        } else if hr == RPC_E_CHANGED_MODE {
            // Thread already initialized COM in STA/another mode; do not call CoUninitialize on drop.
            false
        } else {
            return Err(CodecError::Windows {
                context: "CoInitializeEx",
                source: windows::core::Error::from(hr),
            });
        };

        if let Err(err) = unsafe { MFStartup(MF_VERSION, MFSTARTUP_LITE) } {
            if com_initialized {
                unsafe { CoUninitialize() };
            }
            return Err(CodecError::Windows {
                context: "MFStartup",
                source: err,
            });
        }

        Ok(Self { com_initialized })
    }
}

impl Drop for MfGuard {
    fn drop(&mut self) {
        let _ = unsafe { MFShutdown() };
        if self.com_initialized {
            unsafe { CoUninitialize() };
        }
    }
}

/// RAII wrapper around the `IMFActivate` array allocated by `MFTEnumEx`.
///
/// Guarantees every COM interface slot is dropped and the outer array is freed via `CoTaskMemFree`.
pub struct MftActivateList {
    ptr: *mut Option<IMFActivate>,
    count: u32,
}

impl MftActivateList {
    /// Wraps a raw array returned by `MFTEnumEx`.
    ///
    /// # Safety
    /// `ptr` must be null or point to `count` contiguous `Option<IMFActivate>` elements
    /// allocated with COM task memory (`CoTaskMemAlloc`).
    pub unsafe fn from_raw(ptr: *mut Option<IMFActivate>, count: u32) -> Self {
        Self { ptr, count }
    }

    pub fn as_slice(&self) -> &[Option<IMFActivate>] {
        if self.ptr.is_null() || self.count == 0 {
            &[]
        } else {
            unsafe { std::slice::from_raw_parts(self.ptr, self.count as usize) }
        }
    }
}

impl Drop for MftActivateList {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            for i in 0..(self.count as usize) {
                unsafe {
                    std::ptr::drop_in_place(self.ptr.add(i));
                }
            }
            unsafe {
                CoTaskMemFree(Some(self.ptr as *const c_void));
            }
            self.ptr = std::ptr::null_mut();
            self.count = 0;
        }
    }
}

/// Packs two `u32` values (e.g., width/height or fps num/den) into a `u64` attribute.
#[inline]
pub const fn pack_u64(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | (lo as u64)
}

/// Unpacks a `u64` attribute into `(hi, lo)`.
#[inline]
pub const fn unpack_u64(val: u64) -> (u32, u32) {
    ((val >> 32) as u32, val as u32)
}

/// Reads `MFT_FRIENDLY_NAME_Attribute` from an `IMFActivate`, or falls back to `"Unknown MFT"`.
pub fn read_friendly_name(activate: &IMFActivate) -> String {
    let attrs: IMFAttributes = match activate.cast() {
        Ok(a) => a,
        Err(_) => return "Unknown MFT".to_string(),
    };
    let mut buf = [0u16; 256];
    let mut len = 0u32;
    let res = unsafe { attrs.GetString(&MFT_FRIENDLY_NAME_Attribute, &mut buf, Some(&mut len)) };
    if res.is_ok() && len > 0 {
        let take = (len as usize).min(buf.len());
        String::from_utf16_lossy(&buf[..take])
    } else {
        "Unknown MFT".to_string()
    }
}

/// Best-effort setter for a boolean `ICodecAPI` property.
pub fn set_codec_bool(codec_api: &ICodecAPI, key: &GUID, label: &str, value: bool) -> bool {
    let var = VARIANT::from(value);
    match unsafe { codec_api.SetValue(key, &var) } {
        Ok(()) => true,
        Err(err) => {
            debug!(property = label, error = %err, "CodecAPI bool property not supported");
            false
        }
    }
}

/// Best-effort setter for a `u32` (`VT_UI4`) `ICodecAPI` property.
pub fn set_codec_u32(codec_api: &ICodecAPI, key: &GUID, label: &str, value: u32) -> bool {
    let var = VARIANT::from(value);
    match unsafe { codec_api.SetValue(key, &var) } {
        Ok(()) => true,
        Err(err) => {
            debug!(property = label, error = %err, "CodecAPI u32 property not supported");
            false
        }
    }
}

/// Creates a Media Foundation `IMFSample` backed by a contiguous memory buffer filled with `data`.
pub fn create_sample_from_bytes(
    data: &[u8],
    pts_100ns: i64,
    duration_100ns: i64,
) -> Result<IMFSample, CodecError> {
    let byte_len = u32::try_from(data.len()).map_err(|_| CodecError::InvalidBufferSize {
        expected: u32::MAX as usize,
        actual: data.len(),
    })?;

    let buffer: IMFMediaBuffer =
        unsafe { MFCreateMemoryBuffer(byte_len) }.map_err(|e| CodecError::Windows {
            context: "MFCreateMemoryBuffer",
            source: e,
        })?;

    unsafe {
        let mut dst_ptr: *mut u8 = std::ptr::null_mut();
        let mut max_len = 0u32;
        buffer
            .Lock(&mut dst_ptr, Some(&mut max_len), None)
            .map_err(|e| CodecError::Windows {
                context: "IMFMediaBuffer::Lock",
                source: e,
            })?;

        if dst_ptr.is_null() || (max_len as usize) < data.len() {
            let _ = buffer.Unlock();
            return Err(CodecError::InvalidBufferSize {
                expected: data.len(),
                actual: max_len as usize,
            });
        }

        std::ptr::copy_nonoverlapping(data.as_ptr(), dst_ptr, data.len());
        buffer.Unlock().map_err(|e| CodecError::Windows {
            context: "IMFMediaBuffer::Unlock",
            source: e,
        })?;
        buffer
            .SetCurrentLength(byte_len)
            .map_err(|e| CodecError::Windows {
                context: "IMFMediaBuffer::SetCurrentLength",
                source: e,
            })?;
    }

    let sample: IMFSample = unsafe { MFCreateSample() }.map_err(|e| CodecError::Windows {
        context: "MFCreateSample",
        source: e,
    })?;
    unsafe {
        sample
            .AddBuffer(&buffer)
            .map_err(|e| CodecError::Windows {
                context: "IMFSample::AddBuffer",
                source: e,
            })?;
        sample
            .SetSampleTime(pts_100ns)
            .map_err(|e| CodecError::Windows {
                context: "IMFSample::SetSampleTime",
                source: e,
            })?;
        if duration_100ns > 0 {
            sample
                .SetSampleDuration(duration_100ns)
                .map_err(|e| CodecError::Windows {
                    context: "IMFSample::SetSampleDuration",
                    source: e,
                })?;
        }
    }

    Ok(sample)
}

/// Checks whether a transform requires asynchronous unlock and unlocks it if so.
pub fn unlock_async_mft_if_needed(transform: &IMFTransform) -> Result<bool, CodecError> {
    let attrs = match unsafe { transform.GetAttributes() } {
        Ok(a) => a,
        Err(_) => return Ok(false),
    };
    let is_async = unsafe {
        attrs.GetUINT32(&windows::Win32::Media::MediaFoundation::MF_TRANSFORM_ASYNC)
    }
    .unwrap_or(0)
        != 0;
    if is_async {
        unsafe {
            attrs.SetUINT32(
                &windows::Win32::Media::MediaFoundation::MF_TRANSFORM_ASYNC_UNLOCK,
                1,
            )
        }
        .map_err(|e| CodecError::Windows {
            context: "MF_TRANSFORM_ASYNC_UNLOCK",
            source: e,
        })?;
    }
    Ok(is_async)
}

/// Scans an H.264 Annex-B byte stream for an IDR slice NAL unit (type 5).
pub fn contains_annexb_idr(data: &[u8]) -> bool {
    let mut i = 0;
    while i + 3 < data.len() {
        if data[i] == 0 && data[i + 1] == 0 {
            let nal_pos = if data[i + 2] == 1 {
                Some(i + 3)
            } else if i + 4 < data.len() && data[i + 2] == 0 && data[i + 3] == 1 {
                Some(i + 4)
            } else {
                None
            };
            if let Some(pos) = nal_pos {
                if pos < data.len() && (data[pos] & 0x1F) == 5 {
                    return true;
                }
                i = pos;
                continue;
            }
        }
        i += 1;
    }
    false
}
