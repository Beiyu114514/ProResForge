//! Panic-safe `extern "C"` FFI surface matching `app/src/main/cpp/prf_dng_rs.h`.

use crate::color::{CubeLut3D, DngColorMode, DngMap};
use crate::demosaic::DngQuality;
use crate::dngzip::{is_zip_magic, DngZipReader};
use crate::error::EngineError;
use crate::grade::{format_cube_lut, write_bytes_to_borrowed_fd, ColorGrade, GradeInputSpace};
use crate::mcraw::{is_mcraw_magic, McrawProbeInfo, McrawReader};
use crate::pipeline::{FrameMeta, PipelineConfig, StripFusedSession, YuvPixFmt};
use crate::prores::{ProresColorTags, ProresProfile};
use crate::tiff_dng::{parse_dng, validate_dng_payload};
use crate::video_lut::{VideoColorSpace, VideoLutSession};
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

// ===========================================================================
// MotionCam `.mcraw` native container + strip-fused FFI surface
// ===========================================================================

/// Return `1` if `magic[..len]` begins with `"MOTION "\x03`, else `0`.
///
/// # Safety
/// If `len > 0`, `magic` must be valid for `len` readable bytes.
#[no_mangle]
pub unsafe extern "C" fn prf_rs_mcraw_is_magic(magic: *const u8, len: usize) -> c_int {
    if magic.is_null() || len < 8 {
        return 0;
    }
    let slice = std::slice::from_raw_parts(magic, len);
    if is_mcraw_magic(slice) {
        1
    } else {
        0
    }
}

/// Open a `.mcraw` container on a borrowed POSIX `fd` (caller retains fd ownership & close).
///
/// # Safety
/// `fd` must stay open until [`prf_rs_mcraw_close`] is called.
#[no_mangle]
pub unsafe extern "C" fn prf_rs_mcraw_open_fd(
    fd: c_int,
    file_len: i64,
    out_info: *mut PrfRsMcrawInfo,
    err_buf: *mut c_char,
    err_cap: usize,
) -> *mut PrfRsMcraw {
    let res = catch_unwind(AssertUnwindSafe(|| -> crate::error::Result<PrfRsMcraw> {
        let len_u64 = if file_len > 0 { file_len as u64 } else { 0 };
        let reader = McrawReader::open_borrowed_fd(fd, len_u64)?;
        Ok(PrfRsMcraw { inner: reader })
    }));
    match res {
        Ok(Ok(mc)) => {
            if !out_info.is_null() {
                *out_info = mc.inner.probe.into();
            }
            Box::into_raw(Box::new(mc))
        }
        Ok(Err(e)) => {
            write_err(err_buf, err_cap, &e.to_string());
            ptr::null_mut()
        }
        Err(_) => {
            write_err(err_buf, err_cap, "panic in prf_rs_mcraw_open_fd");
            ptr::null_mut()
        }
    }
}

/// Close a `.mcraw` reader handle (does NOT close the underlying borrowed `fd`).
///
/// # Safety
/// `mc` must be NULL or returned by [`prf_rs_mcraw_open_fd`] and not previously freed.
#[no_mangle]
pub unsafe extern "C" fn prf_rs_mcraw_close(mc: *mut PrfRsMcraw) {
    if !mc.is_null() {
        let _ = catch_unwind(AssertUnwindSafe(|| {
            drop(Box::from_raw(mc));
        }));
    }
}

/// Return exact packed blob size (`4 + raw_len + json_len`) for `frame_idx`.
///
/// # Safety
/// `mc` must be a live handle; concurrent calls across worker threads are safe.
#[no_mangle]
pub unsafe extern "C" fn prf_rs_mcraw_frame_blob_size(
    mc: *const PrfRsMcraw,
    frame_idx: usize,
    out_size: *mut usize,
    err_buf: *mut c_char,
    err_cap: usize,
) -> c_int {
    let res = catch_unwind(AssertUnwindSafe(|| -> crate::error::Result<usize> {
        if mc.is_null() || out_size.is_null() {
            return Err(EngineError::invalid(
                "null argument to prf_rs_mcraw_frame_blob_size",
            ));
        }
        (*mc).inner.frame_blob_size(frame_idx)
    }));
    match res {
        Ok(Ok(sz)) => {
            *out_size = sz;
            0
        }
        Ok(Err(e)) => {
            write_err(err_buf, err_cap, &e.to_string());
            e.ffi_code()
        }
        Err(_) => {
            write_err(err_buf, err_cap, "panic in prf_rs_mcraw_frame_blob_size");
            2
        }
    }
}

/// Thread-safe read of compressed RAW payload + frame JSON into caller-reused buffer `dst`.
///
/// # Safety
/// `mc` must be live; `dst` must be writable for `dst_cap` bytes.
#[no_mangle]
pub unsafe extern "C" fn prf_rs_mcraw_read_frame_blob_into(
    mc: *const PrfRsMcraw,
    frame_idx: usize,
    dst: *mut u8,
    dst_cap: usize,
    out_len: *mut usize,
    err_buf: *mut c_char,
    err_cap: usize,
) -> c_int {
    let res = catch_unwind(AssertUnwindSafe(|| -> crate::error::Result<usize> {
        if mc.is_null() || dst.is_null() || out_len.is_null() {
            return Err(EngineError::invalid(
                "null argument to prf_rs_mcraw_read_frame_blob_into",
            ));
        }
        let slice = std::slice::from_raw_parts_mut(dst, dst_cap);
        (*mc).inner.read_frame_blob_into(frame_idx, slice)
    }));
    match res {
        Ok(Ok(written)) => {
            *out_len = written;
            0
        }
        Ok(Err(e)) => {
            write_err(err_buf, err_cap, &e.to_string());
            e.ffi_code()
        }
        Err(_) => {
            write_err(
                err_buf,
                err_cap,
                "panic in prf_rs_mcraw_read_frame_blob_into",
            );
            2
        }
    }
}

/// Synthesize a timestamp-aligned in-memory RIFF/WAV buffer for embedded `.mcraw` audio.
/// Free `*out_ptr` with [`prf_rs_free_bytes`].
///
/// # Safety
/// `mc` must be live; `out_ptr` and `out_len` must be valid writable pointers.
#[no_mangle]
pub unsafe extern "C" fn prf_rs_mcraw_read_audio_wav(
    mc: *const PrfRsMcraw,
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
        if mc.is_null() || out_ptr.is_null() || out_len.is_null() {
            return Err(EngineError::invalid(
                "null argument to prf_rs_mcraw_read_audio_wav",
            ));
        }
        Ok((*mc).inner.build_audio_wav()?.into_boxed_slice())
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
            write_err(err_buf, err_cap, "panic in prf_rs_mcraw_read_audio_wav");
            2
        }
    }
}

/// Free a byte buffer allocated by [`prf_rs_mcraw_read_audio_wav`].
///
/// # Safety
/// `(ptr, len)` must have been returned by [`prf_rs_mcraw_read_audio_wav`] and not already freed.
#[no_mangle]
pub unsafe extern "C" fn prf_rs_free_bytes(ptr_val: *mut u8, len: usize) {
    if !ptr_val.is_null() {
        let _ = catch_unwind(AssertUnwindSafe(|| {
            let slice_ptr = ptr::slice_from_raw_parts_mut(ptr_val, len);
            drop(Box::from_raw(slice_ptr));
        }));
    }
}

/// Probe a packed `.mcraw` frame blob without decoding pixels.
///
/// # Safety
/// `sess` must be live with NO concurrent mutable call on the same `sess`; `mc`, and
/// `blob[..blob_len]` must be valid.
#[no_mangle]
pub unsafe extern "C" fn prf_rs_probe_mcraw(
    sess: *const PrfRsSession,
    mc: *const PrfRsMcraw,
    blob: *const u8,
    blob_len: usize,
    out_meta: *mut PrfRsFrameMeta,
    err_buf: *mut c_char,
    err_cap: usize,
) -> c_int {
    let res = catch_unwind(AssertUnwindSafe(|| -> crate::error::Result<FrameMeta> {
        if sess.is_null() || mc.is_null() || blob.is_null() || blob_len == 0 {
            return Err(EngineError::invalid(
                "null/empty argument to prf_rs_probe_mcraw",
            ));
        }
        let bytes = std::slice::from_raw_parts(blob, blob_len);
        (*sess).inner.probe_mcraw_blob(&(*mc).inner, bytes, false)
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
            write_err(err_buf, err_cap, "panic in prf_rs_probe_mcraw");
            2
        }
    }
}

/// Encode one packed `.mcraw` frame blob directly into an Apple ProRes 422 `icpf` packet.
///
/// # Safety
/// `sess` must be exclusively borrowed; `mc` and `blob[..blob_len]` must be valid.
#[no_mangle]
pub unsafe extern "C" fn prf_rs_encode_mcraw(
    sess: *mut PrfRsSession,
    mc: *const PrfRsMcraw,
    blob: *const u8,
    blob_len: usize,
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
                || mc.is_null()
                || blob.is_null()
                || blob_len == 0
                || out_ptr.is_null()
                || out_len.is_null()
            {
                return Err(EngineError::invalid(
                    "null/empty argument to prf_rs_encode_mcraw",
                ));
            }
            let bytes = std::slice::from_raw_parts(blob, blob_len);
            let (pkt, meta) = (*sess).inner.encode_mcraw_blob(&(*mc).inner, bytes)?;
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
            write_err(err_buf, err_cap, "panic in prf_rs_encode_mcraw");
            2
        }
    }
}

/// Decode one packed `.mcraw` frame blob directly into caller-owned YUV planes.
///
/// # Safety
/// `sess` must be exclusively borrowed (no concurrent probe/encode/decode on the same `sess`);
/// `mc`, `blob[..blob_len]`, and mutually non-overlapping plane buffers must be valid.
#[no_mangle]
pub unsafe extern "C" fn prf_rs_decode_mcraw_yuv(
    sess: *mut PrfRsSession,
    mc: *const PrfRsMcraw,
    blob: *const u8,
    blob_len: usize,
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
            || mc.is_null()
            || blob.is_null()
            || blob_len == 0
            || dst_y.is_null()
            || dst_u.is_null()
        {
            return Err(EngineError::invalid(
                "null/empty argument to prf_rs_decode_mcraw_yuv",
            ));
        }
        let fmt = YuvPixFmt::from_i32(pix_fmt).ok_or_else(|| {
            EngineError::unsupported(format!("Unsupported Rust YUV pix_fmt {pix_fmt}"))
        })?;
        let need_v = fmt != YuvPixFmt::Nv12;
        if need_v && dst_v.is_null() {
            return Err(EngineError::invalid("dst_v is null for 3-plane YUV format"));
        }
        let bytes = std::slice::from_raw_parts(blob, blob_len);
        let probe = (*sess).inner.probe_mcraw_blob(&(*mc).inner, bytes, false)?;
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
        (*sess).inner.decode_mcraw_blob_to_yuv(
            &(*mc).inner,
            bytes,
            fmt,
            y_slice,
            stride_y,
            u_slice,
            stride_u,
            v_slice,
            stride_v,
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
            write_err(err_buf, err_cap, "panic in prf_rs_decode_mcraw_yuv");
            2
        }
    }
}

/// Decode one packed `.mcraw` frame blob directly into planar `AV_PIX_FMT_GBRP16LE`
/// (`dst_g`, `dst_b`, `dst_r`) for `preview.cpp` and ProRes 4444 paths.
///
/// # Safety
/// `sess` must be exclusively borrowed (no concurrent probe/encode/decode on the same `sess`);
/// `mc`, `blob[..blob_len]`, and mutually non-overlapping plane buffers must be valid.
#[no_mangle]
pub unsafe extern "C" fn prf_rs_decode_mcraw_gbrp16(
    sess: *mut PrfRsSession,
    mc: *const PrfRsMcraw,
    blob: *const u8,
    blob_len: usize,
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
            || mc.is_null()
            || blob.is_null()
            || blob_len == 0
            || dst_g.is_null()
            || dst_b.is_null()
            || dst_r.is_null()
        {
            return Err(EngineError::invalid(
                "null/empty argument to prf_rs_decode_mcraw_gbrp16",
            ));
        }
        let half = force_half_size != 0;
        let bytes = std::slice::from_raw_parts(blob, blob_len);
        let probe = (*sess).inner.probe_mcraw_blob(&(*mc).inner, bytes, half)?;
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
        (*sess).inner.decode_mcraw_blob_to_gbrp16(
            &(*mc).inner,
            bytes,
            half,
            g_slice,
            stride_g,
            b_slice,
            stride_b,
            r_slice,
            stride_r,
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
            write_err(err_buf, err_cap, "panic in prf_rs_decode_mcraw_gbrp16");
            2
        }
    }
}

// ===========================================================================
// Standard video (MP4/MOV/MKV/MXF) NEON `.cube` 3D LUT & direct YUV -> ProRes
// ===========================================================================

pub struct PrfRsLut {
    inner: VideoLutSession,
}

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

/// Encode one planar 10-bit YUV frame (`YUV422P10LE` for ProRes 422, or `YUV444P10LE` for
/// ProRes 4444 `ap4h`) directly into a SMPTE RDD 36 `icpf` packet (replaces `prores_ks`).
///
/// # Safety
/// `sess` must be exclusively borrowed; plane buffers must be readable for `height * stride` bytes.
#[no_mangle]
pub unsafe extern "C" fn prf_rs_encode_yuv_prores(
    sess: *mut PrfRsSession,
    pix_fmt: i32,
    width: u32,
    height: u32,
    color_primaries: u8,
    color_trc: u8,
    color_space: u8,
    plane_y: *const u8,
    stride_y: usize,
    plane_u: *const u8,
    stride_u: usize,
    plane_v: *const u8,
    stride_v: usize,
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
                || plane_y.is_null()
                || plane_u.is_null()
                || plane_v.is_null()
                || out_ptr.is_null()
                || out_len.is_null()
            {
                return Err(EngineError::invalid(
                    "null argument to prf_rs_encode_yuv_prores",
                ));
            }
            let fmt = YuvPixFmt::from_i32(pix_fmt).ok_or_else(|| {
                EngineError::unsupported(format!("Unsupported Rust ProRes pix_fmt {pix_fmt}"))
            })?;
            if fmt != YuvPixFmt::Yuv422p10le && fmt != YuvPixFmt::Yuv444p10le {
                return Err(EngineError::unsupported(format!(
                    "prf_rs_encode_yuv_prores only supports YUV422P10LE/YUV444P10LE, got {fmt:?}"
                )));
            }
            if width == 0
                || height == 0
                || width > crate::tiff_dng::MAX_DIM
                || height > crate::tiff_dng::MAX_DIM
            {
                return Err(EngineError::invalid(format!(
                    "Invalid dimensions {width}x{height} in prf_rs_encode_yuv_prores"
                )));
            }
            let h = height as usize;
            let y_len = h
                .checked_mul(stride_y)
                .ok_or_else(|| EngineError::invalid("Y plane size overflow"))?;
            let u_len = h
                .checked_mul(stride_u)
                .ok_or_else(|| EngineError::invalid("U plane size overflow"))?;
            let v_len = h
                .checked_mul(stride_v)
                .ok_or_else(|| EngineError::invalid("V plane size overflow"))?;
            let y_slice = std::slice::from_raw_parts(plane_y, y_len);
            let u_slice = std::slice::from_raw_parts(plane_u, u_len);
            let v_slice = std::slice::from_raw_parts(plane_v, v_len);
            let tags = ProresColorTags {
                primaries: color_primaries,
                transfer: color_trc,
                matrix: color_space,
            };
            let (pkt, meta) = (*sess).inner.encode_yuv10_frame(
                fmt, width, height, tags, y_slice, stride_y, u_slice, stride_u, v_slice, stride_v,
            )?;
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
            write_err(err_buf, err_cap, "panic in prf_rs_encode_yuv_prores");
            2
        }
    }
}

// ===========================================================================
// Pure-Rust ZIP64 `dngzip` container reader FFI (replaces `dngzip.cpp` + zlib)
// ===========================================================================

#[repr(C)]
pub struct PrfRsDngZipInfo {
    pub frame_count: u64,
    pub has_audio: i32,
    pub used_fallback: i32,
}

pub struct PrfRsDngZip {
    inner: DngZipReader,
}

/// Return `1` if `magic[..len]` begins with ZIP local header magic `PK\x03\x04`, else `0`.
///
/// # Safety
/// If `len > 0`, `magic` must be valid for `len` readable bytes.
#[no_mangle]
pub unsafe extern "C" fn prf_rs_dngzip_is_magic(magic: *const u8, len: usize) -> c_int {
    if magic.is_null() || len < 4 {
        return 0;
    }
    let slice = std::slice::from_raw_parts(magic, len);
    if is_zip_magic(slice) {
        1
    } else {
        0
    }
}

/// Open a DNG sequence ZIP / ZIP64 archive on a borrowed POSIX `fd` (caller retains close).
///
/// # Safety
/// `fd` must stay open until [`prf_rs_dngzip_close`] is called.
#[no_mangle]
pub unsafe extern "C" fn prf_rs_dngzip_open_fd(
    fd: c_int,
    file_len: i64,
    out_info: *mut PrfRsDngZipInfo,
    err_buf: *mut c_char,
    err_cap: usize,
) -> *mut PrfRsDngZip {
    let res = catch_unwind(AssertUnwindSafe(|| -> crate::error::Result<PrfRsDngZip> {
        let reader = DngZipReader::open_borrowed_fd(fd, file_len)?;
        Ok(PrfRsDngZip { inner: reader })
    }));
    match res {
        Ok(Ok(zip)) => {
            if !out_info.is_null() {
                *out_info = PrfRsDngZipInfo {
                    frame_count: zip.inner.frame_count() as u64,
                    has_audio: if zip.inner.has_audio() { 1 } else { 0 },
                    used_fallback: if zip.inner.used_fallback_dng_match {
                        1
                    } else {
                        0
                    },
                };
            }
            if zip.inner.frame_count() == 0 && !zip.inner.diag_sample_names.is_empty() {
                let msg = format!(
                    "no .dng entries matched; sample entries: {}",
                    zip.inner.diag_sample_names.join(", ")
                );
                write_err(err_buf, err_cap, &msg);
            }
            Box::into_raw(Box::new(zip))
        }
        Ok(Err(e)) => {
            write_err(err_buf, err_cap, &e.to_string());
            ptr::null_mut()
        }
        Err(_) => {
            write_err(err_buf, err_cap, "panic in prf_rs_dngzip_open_fd");
            ptr::null_mut()
        }
    }
}

/// Close a DNG ZIP reader handle (does NOT close the underlying borrowed `fd`).
///
/// # Safety
/// `zip` must be NULL or returned by [`prf_rs_dngzip_open_fd`] and not previously freed.
#[no_mangle]
pub unsafe extern "C" fn prf_rs_dngzip_close(zip: *mut PrfRsDngZip) {
    if !zip.is_null() {
        let _ = catch_unwind(AssertUnwindSafe(|| {
            drop(Box::from_raw(zip));
        }));
    }
}

/// Return uncompressed byte length of frame `frame_idx` (enforcing the 512 MiB cap).
///
/// # Safety
/// `zip` must be a live handle; concurrent calls across worker threads are safe.
#[no_mangle]
pub unsafe extern "C" fn prf_rs_dngzip_frame_size(
    zip: *const PrfRsDngZip,
    frame_idx: usize,
    out_size: *mut usize,
    err_buf: *mut c_char,
    err_cap: usize,
) -> c_int {
    let res = catch_unwind(AssertUnwindSafe(|| -> crate::error::Result<usize> {
        if zip.is_null() || out_size.is_null() {
            return Err(EngineError::invalid(
                "null argument to prf_rs_dngzip_frame_size",
            ));
        }
        (*zip).inner.frame_usize(frame_idx)
    }));
    match res {
        Ok(Ok(sz)) => {
            *out_size = sz;
            0
        }
        Ok(Err(e)) => {
            write_err(err_buf, err_cap, &e.to_string());
            e.ffi_code()
        }
        Err(_) => {
            write_err(err_buf, err_cap, "panic in prf_rs_dngzip_frame_size");
            2
        }
    }
}

/// Thread-safe read & decompress (STORE / raw DEFLATE + IEEE CRC-32 check) of frame `frame_idx`
/// into caller-reused buffer `dst[..dst_cap]`.
///
/// # Safety
/// `zip` must be live; `dst` must be writable for `dst_cap` bytes.
#[no_mangle]
pub unsafe extern "C" fn prf_rs_dngzip_read_frame_into(
    zip: *const PrfRsDngZip,
    frame_idx: usize,
    dst: *mut u8,
    dst_cap: usize,
    out_len: *mut usize,
    err_buf: *mut c_char,
    err_cap: usize,
) -> c_int {
    let res = catch_unwind(AssertUnwindSafe(|| -> crate::error::Result<usize> {
        if zip.is_null() || dst.is_null() || out_len.is_null() {
            return Err(EngineError::invalid(
                "null argument to prf_rs_dngzip_read_frame_into",
            ));
        }
        let slice = std::slice::from_raw_parts_mut(dst, dst_cap);
        (*zip).inner.read_frame_into(frame_idx, slice)
    }));
    match res {
        Ok(Ok(written)) => {
            *out_len = written;
            0
        }
        Ok(Err(e)) => {
            write_err(err_buf, err_cap, &e.to_string());
            e.ffi_code()
        }
        Err(_) => {
            write_err(err_buf, err_cap, "panic in prf_rs_dngzip_read_frame_into");
            2
        }
    }
}

/// Return uncompressed byte length of embedded `audio.wav`.
///
/// # Safety
/// `zip` must be live; `out_size` must be writable.
#[no_mangle]
pub unsafe extern "C" fn prf_rs_dngzip_audio_size(
    zip: *const PrfRsDngZip,
    out_size: *mut usize,
    err_buf: *mut c_char,
    err_cap: usize,
) -> c_int {
    let res = catch_unwind(AssertUnwindSafe(|| -> crate::error::Result<usize> {
        if zip.is_null() || out_size.is_null() {
            return Err(EngineError::invalid(
                "null argument to prf_rs_dngzip_audio_size",
            ));
        }
        (*zip).inner.audio_usize()
    }));
    match res {
        Ok(Ok(sz)) => {
            *out_size = sz;
            0
        }
        Ok(Err(e)) => {
            write_err(err_buf, err_cap, &e.to_string());
            e.ffi_code()
        }
        Err(_) => {
            write_err(err_buf, err_cap, "panic in prf_rs_dngzip_audio_size");
            2
        }
    }
}

/// Thread-safe read & decompress of embedded `audio.wav` into `dst[..dst_cap]`.
///
/// # Safety
/// `zip` must be live; `dst` must be writable for `dst_cap` bytes.
#[no_mangle]
pub unsafe extern "C" fn prf_rs_dngzip_read_audio_into(
    zip: *const PrfRsDngZip,
    dst: *mut u8,
    dst_cap: usize,
    out_len: *mut usize,
    err_buf: *mut c_char,
    err_cap: usize,
) -> c_int {
    let res = catch_unwind(AssertUnwindSafe(|| -> crate::error::Result<usize> {
        if zip.is_null() || dst.is_null() || out_len.is_null() {
            return Err(EngineError::invalid(
                "null argument to prf_rs_dngzip_read_audio_into",
            ));
        }
        let slice = std::slice::from_raw_parts_mut(dst, dst_cap);
        (*zip).inner.read_audio_into(slice)
    }));
    match res {
        Ok(Ok(written)) => {
            *out_len = written;
            0
        }
        Ok(Err(e)) => {
            write_err(err_buf, err_cap, &e.to_string());
            e.ffi_code()
        }
        Err(_) => {
            write_err(err_buf, err_cap, "panic in prf_rs_dngzip_read_audio_into");
            2
        }
    }
}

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
