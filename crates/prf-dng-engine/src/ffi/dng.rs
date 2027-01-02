//! DNG 会话、探测、解码与编码 FFI(prf_rs_session_* / probe_dng* / encode_dng / decode_dng_*)
//!
//! 由 ffi.rs 拆分;共享类型与错误处理助手在父模块(super)。

use super::*;
use crate::color::{CubeLut3D, DngColorMode, DngMap};
use crate::demosaic::DngQuality;
use crate::error::EngineError;
use crate::pipeline::{FrameMeta, PipelineConfig, StripFusedSession, YuvPixFmt};
use crate::prores::ProresProfile;
use crate::tiff_dng::{parse_dng, validate_dng_payload};
use std::ffi::CStr;
use std::os::raw::{c_char, c_int};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::ptr;

#[no_mangle]
pub extern "C" fn prf_rs_version() -> *const c_char {
    #[cfg(target_arch = "aarch64")]
    {
        b"prf-dng-engine 0.1.0 (aarch64-neon full-simd strip-fused)\0"
            .as_ptr()
            .cast::<c_char>()
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        b"prf-dng-engine 0.1.0 (portable strip-fused)\0"
            .as_ptr()
            .cast::<c_char>()
    }
}

/// Create a reusable strip-fused DNG -> ProRes 422 session.
///
/// # Safety
/// `cfg` must be a valid pointer to `PrfRsConfig` (and if `cfg.lut_path` is non-null, it must
/// point to a NUL-terminated UTF-8 string). If `err_buf` is non-null, it must point to at least
/// `err_cap` writable bytes.
#[no_mangle]
pub unsafe extern "C" fn prf_rs_session_create(
    cfg: *const PrfRsConfig,
    err_buf: *mut c_char,
    err_cap: usize,
) -> *mut PrfRsSession {
    let res = catch_unwind(AssertUnwindSafe(
        || -> crate::error::Result<PrfRsSession> {
            if cfg.is_null() {
                return Err(EngineError::invalid("cfg pointer is null"));
            }
            let c = &*cfg;
            let prores_profile = ProresProfile::from_i32(c.prores_profile).ok_or_else(|| {
                EngineError::unsupported(
                    "Unsupported ProRes profile (only 422 Proxy/LT/Standard/HQ and 4444)",
                )
            })?;
            let dng_quality = match c.dng_quality {
                0 => DngQuality::Fast,
                1 => DngQuality::Balanced,
                2 => DngQuality::Fine,
                _ => DngQuality::Balanced,
            };
            let dng_color = match c.dng_color {
                0 => DngColorMode::Camera,
                1 => DngColorMode::Auto,
                2 => DngColorMode::D65,
                _ => DngColorMode::Camera,
            };
            let dng_map = match c.dng_map {
                0 => DngMap::None,
                1 => DngMap::AppleLog,
                _ => DngMap::None,
            };
            let lut = if !c.lut_path.is_null() {
                let s = CStr::from_ptr(c.lut_path)
                    .to_str()
                    .map_err(|_| EngineError::invalid("lut_path is not valid UTF-8"))?;
                if s.is_empty() {
                    None
                } else {
                    Some(CubeLut3D::from_file_cached(s)?)
                }
            } else {
                None
            };

            let pcfg = PipelineConfig {
                out_w: c.out_w,
                out_h: c.out_h,
                prores_profile,
                dng_quality,
                dng_color,
                dng_map,
                lut,
                lut_intensity: c.lut_intensity.clamp(0.0, 1.0),
                threads: c.threads as usize,
                apply_lens_shading: c.disable_lens_shading == 0,
            };
            Ok(PrfRsSession {
                inner: StripFusedSession::new(pcfg)?,
            })
        },
    ));

    match res {
        Ok(Ok(sess)) => Box::into_raw(Box::new(sess)),
        Ok(Err(e)) => {
            write_err(err_buf, err_cap, &e.to_string());
            ptr::null_mut()
        }
        Err(_) => {
            write_err(err_buf, err_cap, "panic in prf_rs_session_create");
            ptr::null_mut()
        }
    }
}

/// Destroy a session created by [`prf_rs_session_create`]. Passing null is a no-op.
///
/// # Safety
/// `sess` must either be null or a pointer previously returned by [`prf_rs_session_create`]
/// that has not yet been destroyed.
#[no_mangle]
pub unsafe extern "C" fn prf_rs_session_destroy(sess: *mut PrfRsSession) {
    if !sess.is_null() {
        let _ = catch_unwind(AssertUnwindSafe(|| {
            drop(Box::from_raw(sess));
        }));
    }
}

/// Lightweight session-free DNG header & payload-bounds probe (for `nativeInfo`).
///
/// Validates TIFF/IFD geometry and strip/tile byte ranges without spawning a rayon thread
/// pool or unpacking pixels. Returns `PRF_RS_OK` with active `(raw_w, raw_h)`,
/// `PRF_RS_UNSUPPORTED` for unsupported DNG variants (e.g. JPEG XL / baseline JPEG / non-2x2 CFA),
/// or `PRF_RS_INVALID` for truncated/corrupt frames.
///
/// # Safety
/// `dng_bytes` must be valid for `dng_len` readable bytes; non-null output pointers must be writable.
#[no_mangle]
pub unsafe extern "C" fn prf_rs_probe_dng_header(
    dng_bytes: *const u8,
    dng_len: usize,
    out_raw_w: *mut u32,
    out_raw_h: *mut u32,
    err_buf: *mut c_char,
    err_cap: usize,
) -> c_int {
    let res = catch_unwind(AssertUnwindSafe(|| -> crate::error::Result<(u32, u32)> {
        if dng_bytes.is_null() || dng_len == 0 {
            return Err(EngineError::invalid(
                "null/empty argument to prf_rs_probe_dng_header",
            ));
        }
        let bytes = std::slice::from_raw_parts(dng_bytes, dng_len);
        let meta = parse_dng(bytes)?;
        validate_dng_payload(bytes, &meta)?;
        Ok((meta.crop_w, meta.crop_h))
    }));

    match res {
        Ok(Ok((rw, rh))) => {
            if !out_raw_w.is_null() {
                *out_raw_w = rw;
            }
            if !out_raw_h.is_null() {
                *out_raw_h = rh;
            }
            0
        }
        Ok(Err(e)) => {
            write_err(err_buf, err_cap, &e.to_string());
            e.ffi_code()
        }
        Err(_) => {
            write_err(err_buf, err_cap, "panic in prf_rs_probe_dng_header");
            2
        }
    }
}

/// Probe a raw DNG buffer for fast-path compatibility and frame geometry.
///
/// # Safety
/// `sess` must be a valid live session pointer with NO concurrent mutable FFI call
/// (`prf_rs_encode_*` / `prf_rs_decode_*` / `prf_rs_session_destroy`) executing on the same
/// `sess`; `dng_bytes` must be valid for `dng_len` bytes; non-null `out_meta` / `err_buf` must
/// be valid for writes.
#[no_mangle]
pub unsafe extern "C" fn prf_rs_probe_dng(
    sess: *const PrfRsSession,
    dng_bytes: *const u8,
    dng_len: usize,
    out_meta: *mut PrfRsFrameMeta,
    err_buf: *mut c_char,
    err_cap: usize,
) -> c_int {
    let res = catch_unwind(AssertUnwindSafe(|| -> crate::error::Result<FrameMeta> {
        if sess.is_null() || dng_bytes.is_null() || dng_len == 0 {
            return Err(EngineError::invalid(
                "null/empty argument to prf_rs_probe_dng",
            ));
        }
        let bytes = std::slice::from_raw_parts(dng_bytes, dng_len);
        (*sess).inner.probe(bytes)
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
            write_err(err_buf, err_cap, "panic in prf_rs_probe_dng");
            2
        }
    }
}

/// Encode one raw DNG frame directly into an Apple ProRes 422 `icpf` packet.
///
/// # Safety
/// `sess` must be an exclusively borrowed live session pointer; `dng_bytes` must be readable
/// for `dng_len` bytes; `out_ptr`, `out_len`, and optional `out_meta`/`err_buf` must be valid
/// for writes. The returned `*out_ptr` borrows internal session memory until the next encode
/// call or [`prf_rs_session_destroy`].
#[no_mangle]
pub unsafe extern "C" fn prf_rs_encode_dng(
    sess: *mut PrfRsSession,
    dng_bytes: *const u8,
    dng_len: usize,
    out_ptr: *mut *const u8,
    out_len: *mut usize,
    out_meta: *mut PrfRsFrameMeta,
    err_buf: *mut c_char,
    err_cap: usize,
) -> c_int {
    if !out_ptr.is_null() {
        *out_ptr = ptr::null();
    }
    if !out_len.is_null() {
        *out_len = 0;
    }

    let res = catch_unwind(AssertUnwindSafe(
        || -> crate::error::Result<(*const u8, usize, FrameMeta)> {
            if sess.is_null()
                || dng_bytes.is_null()
                || dng_len == 0
                || out_ptr.is_null()
                || out_len.is_null()
            {
                return Err(EngineError::invalid(
                    "null/empty argument to prf_rs_encode_dng",
                ));
            }
            let bytes = std::slice::from_raw_parts(dng_bytes, dng_len);
            let (pkt, meta) = (*sess).inner.encode_dng(bytes)?;
            Ok((pkt.as_ptr(), pkt.len(), meta))
        },
    ));

    match res {
        Ok(Ok((ptr_val, len_val, meta))) => {
            *out_ptr = ptr_val;
            *out_len = len_val;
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
            write_err(err_buf, err_cap, "panic in prf_rs_encode_dng");
            2
        }
    }
}

/// Decode, demosaic, color-grade, resize, and pack one raw DNG frame directly into
/// caller-owned YUV planes (`YUV420P` / `NV12` / `YUV420P10LE` / `YUV422P10LE`) for
/// direct ingestion by MediaCodec / FFmpeg H.265, H.264, or VP9 encoders.
///
/// # Safety
/// `sess` must be an exclusively borrowed live session pointer (no concurrent probe/encode/decode
/// on the same `sess`); `dng_bytes` must be valid for `dng_len` bytes; `dst_y`, `dst_u` (and
/// `dst_v` for 3-plane formats) must point to mutually non-overlapping writable plane buffers of
/// at least `out_h * stride_y` and `chroma_h * stride_{u,v}` bytes.
#[no_mangle]
pub unsafe extern "C" fn prf_rs_decode_dng_yuv(
    sess: *mut PrfRsSession,
    dng_bytes: *const u8,
    dng_len: usize,
    pix_fmt: i32,
    dst_y: *mut u8,
    stride_y: usize,
    dst_u: *mut u8,
    stride_u: usize,
    dst_v: *mut u8,
    stride_v: usize,
    out_meta: *mut PrfRsFrameMeta,
    err_buf: *mut c_char,
    err_cap: usize,
) -> c_int {
    let res = catch_unwind(AssertUnwindSafe(|| -> crate::error::Result<FrameMeta> {
        if sess.is_null()
            || dng_bytes.is_null()
            || dng_len == 0
            || dst_y.is_null()
            || dst_u.is_null()
        {
            return Err(EngineError::invalid(
                "null/empty argument to prf_rs_decode_dng_yuv",
            ));
        }
        let fmt = YuvPixFmt::from_i32(pix_fmt).ok_or_else(|| {
            EngineError::unsupported(format!("Unsupported Rust YUV pix_fmt {pix_fmt}"))
        })?;
        let need_v = fmt != YuvPixFmt::Nv12;
        if need_v && dst_v.is_null() {
            return Err(EngineError::invalid("dst_v is null for 3-plane YUV format"));
        }
        let bytes = std::slice::from_raw_parts(dng_bytes, dng_len);
        // Probe geometry first so we construct exact-sized safe slices for caller planes.
        let probe = (*sess).inner.probe(bytes)?;
        let out_h = probe.out_h as usize;
        let ch = match fmt {
            YuvPixFmt::Yuv422p10le | YuvPixFmt::Yuv444p10le => out_h,
            _ => out_h / 2,
        };
        let y_len = out_h
            .checked_mul(stride_y)
            .ok_or_else(|| EngineError::invalid("Y plane byte size overflow"))?;
        let u_len = ch
            .checked_mul(stride_u)
            .ok_or_else(|| EngineError::invalid("U plane byte size overflow"))?;
        let v_len = if need_v {
            ch.checked_mul(stride_v)
                .ok_or_else(|| EngineError::invalid("V plane byte size overflow"))?
        } else {
            0
        };
        check_disjoint_planes(&[(dst_y, y_len), (dst_u, u_len), (dst_v, v_len)])?;
        let y_slice = std::slice::from_raw_parts_mut(dst_y, y_len);
        let u_slice = std::slice::from_raw_parts_mut(dst_u, u_len);
        let mut empty_v: [u8; 0] = [];
        let v_slice: &mut [u8] = if need_v {
            std::slice::from_raw_parts_mut(dst_v, v_len)
        } else {
            &mut empty_v
        };
        (*sess).inner.decode_dng_to_yuv(
            bytes, fmt, y_slice, stride_y, u_slice, stride_u, v_slice, stride_v,
        )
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
            write_err(err_buf, err_cap, "panic in prf_rs_decode_dng_yuv");
            2
        }
    }
}

/// Decode one raw DNG frame directly into planar `AV_PIX_FMT_GBRP16LE`
/// (`dst_g`, `dst_b`, `dst_r`) using the NEON strip-fused color/AppleLog/LUT pipeline
/// for `preview.cpp` thumbnails and FFmpeg ProRes 4444 paths.
///
/// # Safety
/// `sess` must be exclusively borrowed (no concurrent probe/encode/decode on the same `sess`);
/// `dng_bytes[..dng_len]` and mutually non-overlapping plane buffers `dst_g`/`dst_b`/`dst_r` must
/// be valid.
#[no_mangle]
pub unsafe extern "C" fn prf_rs_decode_dng_gbrp16(
    sess: *mut PrfRsSession,
    dng_bytes: *const u8,
    dng_len: usize,
    force_half_size: c_int,
    dst_g: *mut u8,
    stride_g: usize,
    dst_b: *mut u8,
    stride_b: usize,
    dst_r: *mut u8,
    stride_r: usize,
    out_meta: *mut PrfRsFrameMeta,
    err_buf: *mut c_char,
    err_cap: usize,
) -> c_int {
    let res = catch_unwind(AssertUnwindSafe(|| -> crate::error::Result<FrameMeta> {
        if sess.is_null()
            || dng_bytes.is_null()
            || dng_len == 0
            || dst_g.is_null()
            || dst_b.is_null()
            || dst_r.is_null()
        {
            return Err(EngineError::invalid(
                "null/empty argument to prf_rs_decode_dng_gbrp16",
            ));
        }
        let half = force_half_size != 0;
        let bytes = std::slice::from_raw_parts(dng_bytes, dng_len);
        let probe = (*sess).inner.probe(bytes)?;
        let (_, dec_h_u32) = (*sess).inner.gbrp16_dims(probe.raw_w, probe.raw_h, half);
        let dec_h = dec_h_u32 as usize;
        let g_len = dec_h
            .checked_mul(stride_g)
            .ok_or_else(|| EngineError::invalid("G plane size overflow"))?;
        let b_len = dec_h
            .checked_mul(stride_b)
            .ok_or_else(|| EngineError::invalid("B plane size overflow"))?;
        let r_len = dec_h
            .checked_mul(stride_r)
            .ok_or_else(|| EngineError::invalid("R plane size overflow"))?;
        check_disjoint_planes(&[(dst_g, g_len), (dst_b, b_len), (dst_r, r_len)])?;
        let g_slice = std::slice::from_raw_parts_mut(dst_g, g_len);
        let b_slice = std::slice::from_raw_parts_mut(dst_b, b_len);
        let r_slice = std::slice::from_raw_parts_mut(dst_r, r_len);
        (*sess).inner.decode_dng_to_gbrp16(
            bytes, half, g_slice, stride_g, b_slice, stride_b, r_slice, stride_r,
        )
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
            write_err(err_buf, err_cap, "panic in prf_rs_decode_dng_gbrp16");
            2
        }
    }
}
