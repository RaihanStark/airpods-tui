//! AAC-ELD decoding through the system's `libfdk-aac`, loaded at runtime via `dlopen`.
//!
//! Ported from `superninjv/airpods-helper` (`daemon/src/mic/fdk.rs`),
//! Copyright (c) 2026 Jack Hernandez, licensed under the MIT License
//! (see `THIRD_PARTY_LICENSES.md`).

use std::ffi::{CStr, c_char, c_int, c_uint, c_void};

const LIBRARY_NAMES: &[&CStr] = &[c"libfdk-aac.so.2", c"libfdk-aac.so"];

const TT_MP4_RAW: c_int = 0;
const AAC_DEC_OK: c_int = 0;
const DECODE_BUF_SAMPLES: usize = 4096;

#[repr(C)]
struct StreamInfoHead {
    sample_rate: c_int,
    frame_size: c_int,
    num_channels: c_int,
}

type Handle = *mut c_void;
type OpenFn = unsafe extern "C" fn(transport: c_int, layers: c_uint) -> Handle;
type ConfigRawFn = unsafe extern "C" fn(Handle, *mut *mut u8, *const c_uint) -> c_int;
type FillFn = unsafe extern "C" fn(Handle, *mut *mut u8, *const c_uint, *mut c_uint) -> c_int;
type DecodeFrameFn = unsafe extern "C" fn(Handle, *mut i16, c_int, c_uint) -> c_int;
type GetStreamInfoFn = unsafe extern "C" fn(Handle) -> *const StreamInfoHead;
type CloseFn = unsafe extern "C" fn(Handle);

#[derive(Clone, Copy)]
pub struct Library {
    open: OpenFn,
    config_raw: ConfigRawFn,
    fill: FillFn,
    decode_frame: DecodeFrameFn,
    get_stream_info: GetStreamInfoFn,
    close: CloseFn,
}

fn dlerror() -> String {
    let msg = unsafe { libc::dlerror() };
    if msg.is_null() {
        "unknown error".into()
    } else {
        unsafe { CStr::from_ptr(msg) }.to_string_lossy().into_owned()
    }
}

fn open_library() -> Result<*mut c_void, String> {
    for name in LIBRARY_NAMES {
        let lib = unsafe {
            libc::dlopen(
                name.as_ptr() as *const c_char,
                libc::RTLD_NOW | libc::RTLD_LOCAL,
            )
        };
        if !lib.is_null() {
            return Ok(lib);
        }
    }
    Err(format!(
        "libfdk-aac not found ({}); install it to use the AirPods AAC-ELD microphone (Arch: libfdk-aac)",
        dlerror()
    ))
}

unsafe fn symbol<F: Copy>(lib: *mut c_void, name: &CStr) -> Result<F, String> {
    let ptr = unsafe { libc::dlsym(lib, name.as_ptr()) };
    if ptr.is_null() {
        return Err(format!(
            "libfdk-aac has no {}: {}",
            name.to_string_lossy(),
            dlerror()
        ));
    }
    Ok(unsafe { std::mem::transmute_copy::<*mut c_void, F>(&ptr) })
}

impl Library {
    pub fn load() -> Result<Self, String> {
        let lib = open_library()?;
        unsafe {
            Ok(Self {
                open: symbol(lib, c"aacDecoder_Open")?,
                config_raw: symbol(lib, c"aacDecoder_ConfigRaw")?,
                fill: symbol(lib, c"aacDecoder_Fill")?,
                decode_frame: symbol(lib, c"aacDecoder_DecodeFrame")?,
                get_stream_info: symbol(lib, c"aacDecoder_GetStreamInfo")?,
                close: symbol(lib, c"aacDecoder_Close")?,
            })
        }
    }

    pub fn decoder(&self, asc: &[u8]) -> Result<Decoder, String> {
        let handle = unsafe { (self.open)(TT_MP4_RAW, 1) };
        if handle.is_null() {
            return Err("aacDecoder_Open failed".into());
        }
        let decoder = Decoder {
            lib: *self,
            handle,
            pcm: vec![0; DECODE_BUF_SAMPLES],
        };
        let mut conf = asc.to_vec();
        let mut conf_ptr = conf.as_mut_ptr();
        let conf_len = conf.len() as c_uint;
        let err = unsafe { (self.config_raw)(handle, &mut conf_ptr, &conf_len) };
        if err != AAC_DEC_OK {
            return Err(format!(
                "decoder rejected the AAC-ELD config (fdk error 0x{err:04X})"
            ));
        }
        Ok(decoder)
    }
}

pub struct Decoder {
    lib: Library,
    handle: Handle,
    pcm: Vec<i16>,
}

unsafe impl Send for Decoder {}

impl Decoder {
    pub fn decode(&mut self, au: &[u8]) -> Result<&[i16], String> {
        let mut input = au.to_vec();
        let mut input_ptr = input.as_mut_ptr();
        let input_len = input.len() as c_uint;
        let mut bytes_valid = input_len;
        unsafe {
            let err = (self.lib.fill)(self.handle, &mut input_ptr, &input_len, &mut bytes_valid);
            if err != AAC_DEC_OK {
                return Err(format!("fill failed (fdk error 0x{err:04X})"));
            }
            let err = (self.lib.decode_frame)(
                self.handle,
                self.pcm.as_mut_ptr(),
                self.pcm.len() as c_int,
                0,
            );
            if err != AAC_DEC_OK {
                return Err(format!("decode failed (fdk error 0x{err:04X})"));
            }
            let info = (self.lib.get_stream_info)(self.handle);
            if info.is_null() {
                return Err("decoder returned no stream info".into());
            }
            let frame = (*info).frame_size.max(0) as usize;
            let channels = (*info).num_channels.max(1) as usize;
            let total = (frame * channels).min(self.pcm.len());
            if channels > 1 {
                for i in 0..frame.min(total / channels) {
                    self.pcm[i] = self.pcm[i * channels];
                }
            }
            Ok(&self.pcm[..frame.min(total)])
        }
    }

    pub fn sample_rate(&self) -> Option<u32> {
        let info = unsafe { (self.lib.get_stream_info)(self.handle) };
        (!info.is_null()).then(|| unsafe { (*info).sample_rate } as u32)
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        unsafe { (self.lib.close)(self.handle) }
    }
}
