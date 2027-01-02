//! 纯 Rust ZIP64 dngzip 容器读取 FFI(prf_rs_dngzip_*)
//!
//! 由 ffi.rs 拆分;共享类型与错误处理助手在父模块(super)。

use super::*;
use crate::dngzip::{is_zip_magic, DngZipReader};
use crate::error::EngineError;
use std::os::raw::{c_char, c_int};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::ptr;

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
