//! 普通视频 YUV -> ProRes 422/4444 直出 FFI(prf_rs_encode_yuv_prores)
//!
//! 由 ffi.rs 拆分;共享类型与错误处理助手在父模块(super)。

use super::*;
use crate::error::EngineError;
use crate::pipeline::{FrameMeta, YuvPixFmt};
use crate::prores::ProresColorTags;
use std::os::raw::{c_char, c_int};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::ptr;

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
