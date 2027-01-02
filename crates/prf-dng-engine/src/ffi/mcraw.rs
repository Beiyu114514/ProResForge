//! MotionCam .mcraw 容器与帧读写 FFI(prf_rs_mcraw_* / free_bytes)
//!
//! 由 ffi.rs 拆分;共享类型与错误处理助手在父模块(super)。

use super::*;
use crate::error::EngineError;
use crate::mcraw::{is_mcraw_magic, McrawReader};
use crate::pipeline::{FrameMeta, YuvPixFmt};
use std::os::raw::{c_char, c_int};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::ptr;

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
