//! Panic-safe `extern "C"` FFI surface matching `app/src/main/cpp/prf_dng_rs.h`.

use crate::error::EngineError;
use crate::mcraw::{McrawProbeInfo, McrawReader};
use crate::pipeline::{FrameMeta, StripFusedSession};
use crate::video_lut::VideoLutSession;
use std::os::raw::c_char;
use std::ptr;

#[repr(C)]
pub struct PrfRsConfig {
    pub out_w: u32,
    pub out_h: u32,
    pub prores_profile: i32,
    pub dng_quality: i32,
    pub dng_color: i32,
    pub dng_map: i32,
    pub lut_path: *const c_char,
    pub lut_intensity: f32,
    pub threads: u32,
    /// `0` = apply `.mcraw` `lensShadingMap` when present & not disabled by device profile;
    /// non-zero = explicitly disable lens shading correction.
    pub disable_lens_shading: i32,
}

#[repr(C)]
pub struct PrfRsFrameMeta {
    pub raw_w: u32,
    pub raw_h: u32,
    pub out_w: u32,
    pub out_h: u32,
    pub fourcc: [u8; 4],
    pub color_primaries: u8,
    pub color_trc: u8,
    pub color_space: u8,
}

impl From<FrameMeta> for PrfRsFrameMeta {
    fn from(m: FrameMeta) -> Self {
        Self {
            raw_w: m.raw_w,
            raw_h: m.raw_h,
            out_w: m.out_w,
            out_h: m.out_h,
            fourcc: m.fourcc,
            color_primaries: m.color.primaries,
            color_trc: m.color.transfer,
            color_space: m.color.matrix,
        }
    }
}

pub struct PrfRsSession {
    inner: StripFusedSession,
}

#[repr(C)]
pub struct PrfRsMcrawInfo {
    pub width: u32,
    pub height: u32,
    pub nb_frames: u64,
    pub duration_us: i64,
    pub fps_num: u32,
    pub fps_den: u32,
    pub has_audio: i32,
    pub audio_sample_rate: u32,
    pub audio_channels: u16,
    pub audio_is_float: i32,
}

impl From<McrawProbeInfo> for PrfRsMcrawInfo {
    fn from(p: McrawProbeInfo) -> Self {
        Self {
            width: p.width,
            height: p.height,
            nb_frames: p.nb_frames,
            duration_us: p.duration_us,
            fps_num: p.fps_num,
            fps_den: p.fps_den,
            has_audio: if p.has_audio { 1 } else { 0 },
            audio_sample_rate: p.audio_sample_rate,
            audio_channels: p.audio_channels,
            audio_is_float: if p.audio_is_float { 1 } else { 0 },
        }
    }
}

pub struct PrfRsMcraw {
    inner: McrawReader,
}

fn write_err(err_buf: *mut c_char, err_cap: usize, msg: &str) {
    if err_buf.is_null() || err_cap == 0 {
        return;
    }
    let bytes = msg.as_bytes();
    let n = bytes.len().min(err_cap - 1);
    // SAFETY: Caller provided writable `err_buf` of at least `err_cap` bytes.
    unsafe {
        ptr::copy_nonoverlapping(bytes.as_ptr(), err_buf.cast::<u8>(), n);
        *err_buf.add(n) = 0;
    }
}

/// Return `true` if two byte buffers `[a, a+a_len)` and `[b, b+b_len)` overlap (or wrap address space).
/// Prevents constructing aliasing `&mut [u8]` slices across FFI multi-plane outputs.
fn ranges_overlap(a: *const u8, a_len: usize, b: *const u8, b_len: usize) -> bool {
    if a_len == 0 || b_len == 0 {
        return false;
    }
    let a0 = a as usize;
    let b0 = b as usize;
    let Some(a1) = a0.checked_add(a_len) else {
        return true;
    };
    let Some(b1) = b0.checked_add(b_len) else {
        return true;
    };
    a0 < b1 && b0 < a1
}

fn check_disjoint_planes(planes: &[(*const u8, usize)]) -> crate::error::Result<()> {
    for i in 0..planes.len() {
        for j in (i + 1)..planes.len() {
            if ranges_overlap(planes[i].0, planes[i].1, planes[j].0, planes[j].1) {
                return Err(EngineError::invalid(
                    "overlapping output plane buffers passed across FFI",
                ));
            }
        }
    }
    Ok(())
}

pub struct PrfRsLut {
    inner: VideoLutSession,
}

// 子模块按职责拆分(共享类型/助手留在此处;`pub use` 保持 `crate::ffi::*` 路径不变)
mod dng;
mod dngzip;
mod grade;
mod lut;
mod mcraw;
mod prores;

pub use dng::*;
pub use dngzip::*;
pub use grade::*;
pub use lut::*;
pub use mcraw::*;
pub use prores::*;
