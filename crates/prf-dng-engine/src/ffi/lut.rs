//! 普通视频 NEON .cube 3D LUT 会话 FFI(prf_rs_lut_*)
//!
//! 由 ffi.rs 拆分;共享类型与错误处理助手在父模块(super)。

use super::*;
use crate::error::EngineError;
use crate::pipeline::YuvPixFmt;
use crate::video_lut::{VideoColorSpace, VideoLutSession};
use std::ffi::CStr;
use std::os::raw::{c_char, c_int};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::ptr;

// ===========================================================================
// Standard video (MP4/MOV/MKV/MXF) NEON `.cube` 3D LUT & direct YUV -> ProRes
// ===========================================================================

/// Create a reusable parallel NEON `.cube` 3D LUT video session (backed by the global LUT cache).
///
/// # Safety
/// `lut_path` must be a valid NUL-terminated UTF-8 string.
#[no_mangle]
pub unsafe extern "C" fn prf_rs_lut_create(
    lut_path: *const c_char,
    intensity: f32,
    threads: u32,
    err_buf: *mut c_char,
    err_cap: usize,
) -> *mut PrfRsLut {
    let res = catch_unwind(AssertUnwindSafe(|| -> crate::error::Result<PrfRsLut> {
        if lut_path.is_null() {
            return Err(EngineError::invalid("lut_path is null"));
        }
        let s = CStr::from_ptr(lut_path)
            .to_str()
            .map_err(|_| EngineError::invalid("lut_path is not valid UTF-8"))?;
        if s.is_empty() {
            return Err(EngineError::invalid("lut_path is empty"));
        }
        let inner = VideoLutSession::from_file(s, intensity, threads as usize)?;
        Ok(PrfRsLut { inner })
    }));
    match res {
        Ok(Ok(lut)) => Box::into_raw(Box::new(lut)),
        Ok(Err(e)) => {
            write_err(err_buf, err_cap, &e.to_string());
            ptr::null_mut()
        }
        Err(_) => {
            write_err(err_buf, err_cap, "panic in prf_rs_lut_create");
            ptr::null_mut()
        }
    }
}

/// Destroy a handle created by [`prf_rs_lut_create`]. Passing null is a no-op.
///
/// # Safety
/// `lut` must be null or a live pointer returned by [`prf_rs_lut_create`].
#[no_mangle]
pub unsafe extern "C" fn prf_rs_lut_destroy(lut: *mut PrfRsLut) {
    if !lut.is_null() {
        let _ = catch_unwind(AssertUnwindSafe(|| {
            drop(Box::from_raw(lut));
        }));
    }
}

/// Apply a `.cube` 3D LUT in-place onto caller-owned YUV planes (`YUV420P` / `NV12` /
/// `YUV420P10LE` / `YUV422P10LE` / `YUV444P10LE`) in parallel with AArch64 NEON SIMD.
///
/// # Safety
/// `lut` must be live; plane pointers must be mutually non-overlapping and writable for
/// `height * stride_y` / `chroma_h * stride_{u,v}` bytes.
#[no_mangle]
pub unsafe extern "C" fn prf_rs_lut_apply_yuv(
    lut: *const PrfRsLut,
    pix_fmt: i32,
    width: u32,
    height: u32,
    color_space: i32,
    full_range: c_int,
    plane_y: *mut u8,
    stride_y: usize,
    plane_u: *mut u8,
    stride_u: usize,
    plane_v: *mut u8,
    stride_v: usize,
    err_buf: *mut c_char,
    err_cap: usize,
) -> c_int {
    let res = catch_unwind(AssertUnwindSafe(|| -> crate::error::Result<()> {
        if lut.is_null() || plane_y.is_null() || plane_u.is_null() {
            return Err(EngineError::invalid(
                "null argument to prf_rs_lut_apply_yuv",
            ));
        }
        let fmt = YuvPixFmt::from_i32(pix_fmt).ok_or_else(|| {
            EngineError::unsupported(format!("Unsupported Rust LUT pix_fmt {pix_fmt}"))
        })?;
        if width == 0
            || height == 0
            || width > crate::tiff_dng::MAX_DIM
            || height > crate::tiff_dng::MAX_DIM
        {
            return Err(EngineError::invalid(format!(
                "Invalid dimensions {width}x{height} in prf_rs_lut_apply_yuv"
            )));
        }
        let need_v = fmt != YuvPixFmt::Nv12;
        if need_v && plane_v.is_null() {
            return Err(EngineError::invalid("plane_v is null for 3-plane YUV"));
        }
        let h = height as usize;
        let ch = match fmt {
            YuvPixFmt::Yuv422p10le | YuvPixFmt::Yuv444p10le => h,
            _ => h.div_ceil(2),
        };
        let y_len = h
            .checked_mul(stride_y)
            .ok_or_else(|| EngineError::invalid("Y plane size overflow"))?;
        let u_len = ch
            .checked_mul(stride_u)
            .ok_or_else(|| EngineError::invalid("U plane size overflow"))?;
        let v_len = if need_v {
            ch.checked_mul(stride_v)
                .ok_or_else(|| EngineError::invalid("V plane size overflow"))?
        } else {
            0
        };
        check_disjoint_planes(&[(plane_y, y_len), (plane_u, u_len), (plane_v, v_len)])?;
        let y_slice = std::slice::from_raw_parts_mut(plane_y, y_len);
        let u_slice = std::slice::from_raw_parts_mut(plane_u, u_len);
        let mut empty_v: [u8; 0] = [];
        let v_slice: &mut [u8] = if need_v {
            std::slice::from_raw_parts_mut(plane_v, v_len)
        } else {
            &mut empty_v
        };
        (*lut).inner.apply_yuv_in_place(
            fmt,
            width,
            height,
            VideoColorSpace::from_i32(color_space),
            full_range != 0,
            y_slice,
            stride_y,
            u_slice,
            stride_u,
            v_slice,
            stride_v,
        )
    }));
    match res {
        Ok(Ok(())) => 0,
        Ok(Err(e)) => {
            write_err(err_buf, err_cap, &e.to_string());
            e.ffi_code()
        }
        Err(_) => {
            write_err(err_buf, err_cap, "panic in prf_rs_lut_apply_yuv");
            2
        }
    }
}
