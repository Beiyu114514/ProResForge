//! Panic-safe `extern "C"` FFI surface matching `app/src/main/cpp/prf_dng_rs.h`.

use crate::color::{CubeLut3D, DngColorMode, DngMap};
use crate::demosaic::DngQuality;
use crate::error::EngineError;
use crate::pipeline::{FrameMeta, PipelineConfig, StripFusedSession, YuvPixFmt};
use crate::prores::ProresProfile;
use std::ffi::CStr;
use std::os::raw::{c_char, c_int};
use std::panic::{catch_unwind, AssertUnwindSafe};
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

#[no_mangle]
pub extern "C" fn prf_rs_version() -> *const c_char {
    #[cfg(target_arch = "aarch64")]
    {
        c"prf-dng-engine 0.1.0 (aarch64-neon full-simd strip-fused)".as_ptr()
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        c"prf-dng-engine 0.1.0 (portable strip-fused)".as_ptr()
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
                    "Unsupported ProRes profile (only 422 Proxy/LT/Standard/HQ)",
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
                    Some(CubeLut3D::from_file(s)?)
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

/// Probe a raw DNG buffer for fast-path compatibility and frame geometry.
///
/// # Safety
/// `sess` must be a valid live session pointer; `dng_bytes` must be valid for `dng_len` bytes;
/// non-null `out_meta` / `err_buf` must be valid for writes.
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
/// `sess` must be an exclusively borrowed live session pointer; `dng_bytes` must be valid
/// for `dng_len` bytes; `dst_y`, `dst_u` (and `dst_v` for 3-plane formats) must point to
/// writable plane buffers of at least `out_h * stride_y` and `chroma_h * stride_{u,v}` bytes.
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
            YuvPixFmt::Yuv422p10le => out_h,
            _ => out_h / 2,
        };
        let y_len = out_h
            .checked_mul(stride_y)
            .ok_or_else(|| EngineError::invalid("Y plane byte size overflow"))?;
        let u_len = ch
            .checked_mul(stride_u)
            .ok_or_else(|| EngineError::invalid("U plane byte size overflow"))?;
        let y_slice = std::slice::from_raw_parts_mut(dst_y, y_len);
        let u_slice = std::slice::from_raw_parts_mut(dst_u, u_len);
        let mut empty_v: [u8; 0] = [];
        let v_slice: &mut [u8] = if need_v {
            let v_len = ch
                .checked_mul(stride_v)
                .ok_or_else(|| EngineError::invalid("V plane byte size overflow"))?;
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
