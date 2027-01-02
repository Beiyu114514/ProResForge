//! 一级调色、复合 .cube LUT 烘焙与 Studio RGBA16F 解码 FFI
//!
//! 由 ffi.rs 拆分;共享类型与错误处理助手在父模块(super)。

use super::*;
use crate::color::CubeLut3D;
use crate::error::EngineError;
use crate::grade::{format_cube_lut, write_bytes_to_borrowed_fd, ColorGrade, GradeInputSpace};
use crate::pipeline::FrameMeta;
use crate::video_lut::VideoLutSession;
use std::ffi::CStr;
use std::os::raw::{c_char, c_int};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::ptr;

// ===========================================================================
// Primary Color Grading, Composite `.cube` LUT Baker, & Studio RGBA16F Decode
// ===========================================================================

#[repr(C)]
pub struct PrfRsGrade {
    pub exposure_ev: f32,
    pub temperature: f32,
    pub tint: f32,
    pub contrast: f32,
    pub pivot: f32,
    pub highlights: f32,
    pub shadows: f32,
    pub whites: f32,
    pub blacks: f32,
    pub saturation: f32,
    pub vibrance: f32,
}

impl From<ColorGrade> for PrfRsGrade {
    fn from(g: ColorGrade) -> Self {
        Self {
            exposure_ev: g.exposure_ev,
            temperature: g.temperature,
            tint: g.tint,
            contrast: g.contrast,
            pivot: g.pivot,
            highlights: g.highlights,
            shadows: g.shadows,
            whites: g.whites,
            blacks: g.blacks,
            saturation: g.saturation,
            vibrance: g.vibrance,
        }
    }
}

/// Parse a versioned `v1,...` grade spec string into `PrfRsGrade`.
///
/// # Safety
/// `grade_spec` may be NULL (identity); if non-null it must be NUL-terminated UTF-8.
#[no_mangle]
pub unsafe extern "C" fn prf_rs_grade_parse(
    grade_spec: *const c_char,
    out_grade: *mut PrfRsGrade,
    err_buf: *mut c_char,
    err_cap: usize,
) -> c_int {
    let res = catch_unwind(AssertUnwindSafe(|| -> crate::error::Result<ColorGrade> {
        if grade_spec.is_null() {
            return Ok(ColorGrade::default());
        }
        let s = CStr::from_ptr(grade_spec)
            .to_str()
            .map_err(|_| EngineError::invalid("grade_spec is not valid UTF-8"))?;
        ColorGrade::parse_spec(s)
    }));
    match res {
        Ok(Ok(g)) => {
            if !out_grade.is_null() {
                *out_grade = g.into();
            }
            0
        }
        Ok(Err(e)) => {
            write_err(err_buf, err_cap, &e.to_string());
            e.ffi_code()
        }
        Err(_) => {
            write_err(err_buf, err_cap, "panic in prf_rs_grade_parse");
            2
        }
    }
}

/// Attach or clear a `ColorGrade` spec on an existing `PrfRsSession`.
///
/// # Safety
/// `sess` must be exclusively borrowed; `grade_spec` may be NULL or NUL-terminated UTF-8.
#[no_mangle]
pub unsafe extern "C" fn prf_rs_session_set_grade(
    sess: *mut PrfRsSession,
    grade_spec: *const c_char,
    err_buf: *mut c_char,
    err_cap: usize,
) -> c_int {
    let res = catch_unwind(AssertUnwindSafe(|| -> crate::error::Result<()> {
        if sess.is_null() {
            return Err(EngineError::invalid(
                "null sess in prf_rs_session_set_grade",
            ));
        }
        let grade = if grade_spec.is_null() {
            ColorGrade::default()
        } else {
            let s = CStr::from_ptr(grade_spec)
                .to_str()
                .map_err(|_| EngineError::invalid("grade_spec is not valid UTF-8"))?;
            ColorGrade::parse_spec(s)?
        };
        (*sess).inner.set_grade(grade)
    }));
    match res {
        Ok(Ok(())) => 0,
        Ok(Err(e)) => {
            write_err(err_buf, err_cap, &e.to_string());
            e.ffi_code()
        }
        Err(_) => {
            write_err(err_buf, err_cap, "panic in prf_rs_session_set_grade");
            2
        }
    }
}

/// Create a parallel NEON YUV grading session combining `grade_spec` + optional `.cube` LUT.
///
/// # Safety
/// Non-null C strings must be valid NUL-terminated UTF-8.
#[no_mangle]
pub unsafe extern "C" fn prf_rs_lut_create_graded(
    grade_spec: *const c_char,
    base_lut_path: *const c_char,
    lut_intensity: f32,
    input_space: i32,
    threads: u32,
    err_buf: *mut c_char,
    err_cap: usize,
) -> *mut PrfRsLut {
    let res = catch_unwind(AssertUnwindSafe(|| -> crate::error::Result<PrfRsLut> {
        let grade = if grade_spec.is_null() {
            ColorGrade::default()
        } else {
            let s = CStr::from_ptr(grade_spec)
                .to_str()
                .map_err(|_| EngineError::invalid("grade_spec is not valid UTF-8"))?;
            ColorGrade::parse_spec(s)?
        };
        let lut_path = if base_lut_path.is_null() {
            None
        } else {
            let s = CStr::from_ptr(base_lut_path)
                .to_str()
                .map_err(|_| EngineError::invalid("base_lut_path is not valid UTF-8"))?;
            if s.is_empty() {
                None
            } else {
                Some(s)
            }
        };
        let space = GradeInputSpace::from_i32(input_space).ok_or_else(|| {
            EngineError::invalid(format!("Invalid grade input_space: {input_space}"))
        })?;
        let inner =
            VideoLutSession::from_grade(&grade, lut_path, lut_intensity, space, threads as usize)?;
        Ok(PrfRsLut { inner })
    }));
    match res {
        Ok(Ok(lut)) => Box::into_raw(Box::new(lut)),
        Ok(Err(e)) => {
            write_err(err_buf, err_cap, &e.to_string());
            ptr::null_mut()
        }
        Err(_) => {
            write_err(err_buf, err_cap, "panic in prf_rs_lut_create_graded");
            ptr::null_mut()
        }
    }
}

unsafe fn bake_cube_text_inner(
    grade_spec: *const c_char,
    base_lut_path: *const c_char,
    lut_intensity: f32,
    input_space: i32,
    grid_size: u32,
    title: *const c_char,
) -> crate::error::Result<String> {
    let grade = if grade_spec.is_null() {
        ColorGrade::default()
    } else {
        let s = CStr::from_ptr(grade_spec)
            .to_str()
            .map_err(|_| EngineError::invalid("grade_spec is not valid UTF-8"))?;
        ColorGrade::parse_spec(s)?
    };
    let base_lut = if base_lut_path.is_null() {
        None
    } else {
        let s = CStr::from_ptr(base_lut_path)
            .to_str()
            .map_err(|_| EngineError::invalid("base_lut_path is not valid UTF-8"))?;
        if s.is_empty() {
            None
        } else {
            Some(CubeLut3D::from_file_cached(s)?)
        }
    };
    let space = GradeInputSpace::from_i32(input_space)
        .ok_or_else(|| EngineError::invalid(format!("Invalid grade input_space: {input_space}")))?;
    let n = if grid_size == 0 {
        33usize
    } else {
        grid_size as usize
    };
    let title_str = if title.is_null() {
        "ProResForge Grade"
    } else {
        CStr::from_ptr(title)
            .to_str()
            .map_err(|_| EngineError::invalid("title is not valid UTF-8"))?
    };
    let baked = grade.bake_composite_lut(n, space, base_lut.as_deref(), lut_intensity)?;
    Ok(format_cube_lut(&baked, title_str))
}

/// Bake primary grade + optional base `.cube` LUT into a standard Adobe/DaVinci `.cube` file
/// and write directly to borrowed POSIX `out_fd` (does NOT close `out_fd`).
///
/// # Safety
/// Non-null C strings must be valid NUL-terminated UTF-8; `out_fd` must be a valid writable fd.
#[no_mangle]
pub unsafe extern "C" fn prf_rs_bake_cube_lut_to_fd(
    grade_spec: *const c_char,
    base_lut_path: *const c_char,
    lut_intensity: f32,
    input_space: i32,
    grid_size: u32,
    title: *const c_char,
    out_fd: c_int,
    err_buf: *mut c_char,
    err_cap: usize,
) -> c_int {
    let res = catch_unwind(AssertUnwindSafe(|| -> crate::error::Result<()> {
        let text = bake_cube_text_inner(
            grade_spec,
            base_lut_path,
            lut_intensity,
            input_space,
            grid_size,
            title,
        )?;
        write_bytes_to_borrowed_fd(out_fd, text.as_bytes())
    }));
    match res {
        Ok(Ok(())) => 0,
        Ok(Err(e)) => {
            write_err(err_buf, err_cap, &e.to_string());
            e.ffi_code()
        }
        Err(_) => {
            write_err(err_buf, err_cap, "panic in prf_rs_bake_cube_lut_to_fd");
            2
        }
    }
}

/// Bake primary grade + optional base `.cube` LUT into an owned UTF-8 byte buffer.
/// Free `*out_ptr` with [`prf_rs_free_bytes`].
///
/// # Safety
/// Non-null C strings must be valid UTF-8; `out_ptr` and `out_len` must be writable.
#[no_mangle]
pub unsafe extern "C" fn prf_rs_bake_cube_lut_alloc(
    grade_spec: *const c_char,
    base_lut_path: *const c_char,
    lut_intensity: f32,
    input_space: i32,
    grid_size: u32,
    title: *const c_char,
    out_ptr: *mut *mut u8,
    out_len: *mut usize,
    err_buf: *mut c_char,
    err_cap: usize,
) -> c_int {
    if !out_ptr.is_null() {
        *out_ptr = ptr::null_mut();
    }
    if !out_len.is_null() {
        *out_len = 0;
    }
    let res = catch_unwind(AssertUnwindSafe(|| -> crate::error::Result<Box<[u8]>> {
        if out_ptr.is_null() || out_len.is_null() {
            return Err(EngineError::invalid(
                "null out_ptr/out_len in prf_rs_bake_cube_lut_alloc",
            ));
        }
        let text = bake_cube_text_inner(
            grade_spec,
            base_lut_path,
            lut_intensity,
            input_space,
            grid_size,
            title,
        )?;
        Ok(text.into_bytes().into_boxed_slice())
    }));
    match res {
        Ok(Ok(mut boxed)) => {
            let len = boxed.len();
            let ptr_val = boxed.as_mut_ptr();
            let _ = Box::into_raw(boxed);
            *out_ptr = ptr_val;
            *out_len = len;
            0
        }
        Ok(Err(e)) => {
            write_err(err_buf, err_cap, &e.to_string());
            e.ffi_code()
        }
        Err(_) => {
            write_err(err_buf, err_cap, "panic in prf_rs_bake_cube_lut_alloc");
            2
        }
    }
}

/// Decode one raw DNG frame into unclipped target-space linear `RGBA16F` (`8 bytes/px`)
/// for Studio GLES 3.0 live playback and real-time color grading.
///
/// # Safety
/// `sess` must be exclusively borrowed; `dng_bytes[..dng_len]` and `dst_rgba16f[..dst_cap]` valid.
#[no_mangle]
pub unsafe extern "C" fn prf_rs_decode_dng_rgba16f(
    sess: *mut PrfRsSession,
    dng_bytes: *const u8,
    dng_len: usize,
    force_half_size: c_int,
    max_w: u32,
    dst_rgba16f: *mut u8,
    dst_cap: usize,
    out_meta: *mut PrfRsFrameMeta,
    err_buf: *mut c_char,
    err_cap: usize,
) -> c_int {
    let res = catch_unwind(AssertUnwindSafe(|| -> crate::error::Result<FrameMeta> {
        if sess.is_null() || dng_bytes.is_null() || dng_len == 0 || dst_rgba16f.is_null() {
            return Err(EngineError::invalid(
                "null/empty argument to prf_rs_decode_dng_rgba16f",
            ));
        }
        let half = force_half_size != 0;
        let bytes = std::slice::from_raw_parts(dng_bytes, dng_len);
        let probe = (*sess).inner.probe(bytes)?;
        let (ow, oh) = (*sess)
            .inner
            .rgba16f_dims(probe.raw_w, probe.raw_h, half, max_w);
        let stride = (ow as usize)
            .checked_mul(8)
            .ok_or_else(|| EngineError::invalid("RGBA16F stride overflow"))?;
        let need = (oh as usize)
            .checked_mul(stride)
            .ok_or_else(|| EngineError::invalid("RGBA16F size overflow"))?;
        if dst_cap < need {
            return Err(EngineError::nomem(format!(
                "RGBA16F buffer too small: need {need} bytes, got {dst_cap}"
            )));
        }
        let dst = std::slice::from_raw_parts_mut(dst_rgba16f, need);
        (*sess)
            .inner
            .decode_dng_to_rgba16f(bytes, half, max_w, dst, stride)
    }));
    match res {
        Ok(Ok(meta)) => {
            if !out_meta.is_null() {
                *out_meta = meta.into();
            }
            0
        }
        Ok(Err(e)) => {
            write_err(err_buf, err_cap, &e.to_string());
            e.ffi_code()
        }
        Err(_) => {
            write_err(err_buf, err_cap, "panic in prf_rs_decode_dng_rgba16f");
            2
        }
    }
}

/// Decode one MotionCam `.mcraw` frame blob into unclipped target-space linear `RGBA16F`
/// (`8 bytes/px`) for Studio GLES 3.0 live playback and real-time color grading.
///
/// # Safety
/// `sess` must be exclusively borrowed; `mc`, `blob[..blob_len]`, and `dst_rgba16f[..dst_cap]` valid.
#[no_mangle]
pub unsafe extern "C" fn prf_rs_decode_mcraw_rgba16f(
    sess: *mut PrfRsSession,
    mc: *const PrfRsMcraw,
    blob: *const u8,
    blob_len: usize,
    force_half_size: c_int,
    max_w: u32,
    dst_rgba16f: *mut u8,
    dst_cap: usize,
    out_meta: *mut PrfRsFrameMeta,
    err_buf: *mut c_char,
    err_cap: usize,
) -> c_int {
    let res = catch_unwind(AssertUnwindSafe(|| -> crate::error::Result<FrameMeta> {
        if sess.is_null()
            || mc.is_null()
            || blob.is_null()
            || blob_len == 0
            || dst_rgba16f.is_null()
        {
            return Err(EngineError::invalid(
                "null/empty argument to prf_rs_decode_mcraw_rgba16f",
            ));
        }
        let half = force_half_size != 0;
        let bytes = std::slice::from_raw_parts(blob, blob_len);
        let probe = (*sess).inner.probe_mcraw_blob(&(*mc).inner, bytes, half)?;
        let (ow, oh) = (*sess)
            .inner
            .rgba16f_dims(probe.raw_w, probe.raw_h, half, max_w);
        let stride = (ow as usize)
            .checked_mul(8)
            .ok_or_else(|| EngineError::invalid("RGBA16F stride overflow"))?;
        let need = (oh as usize)
            .checked_mul(stride)
            .ok_or_else(|| EngineError::invalid("RGBA16F size overflow"))?;
        if dst_cap < need {
            return Err(EngineError::nomem(format!(
                "RGBA16F buffer too small: need {need} bytes, got {dst_cap}"
            )));
        }
        let dst = std::slice::from_raw_parts_mut(dst_rgba16f, need);
        (*sess)
            .inner
            .decode_mcraw_blob_to_rgba16f(&(*mc).inner, bytes, half, max_w, dst, stride)
    }));
    match res {
        Ok(Ok(meta)) => {
            if !out_meta.is_null() {
                *out_meta = meta.into();
            }
            0
        }
        Ok(Err(e)) => {
            write_err(err_buf, err_cap, &e.to_string());
            e.ffi_code()
        }
        Err(_) => {
            write_err(err_buf, err_cap, "panic in prf_rs_decode_mcraw_rgba16f");
            2
        }
    }
}
