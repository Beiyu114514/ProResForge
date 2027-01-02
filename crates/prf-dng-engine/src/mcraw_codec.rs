//! MotionCam `.mcraw` RAW pixel decompression (CompressionType 7 NEON parallel, Type 6 legacy,
//! and uncompressed RAW16/RAW10/RAW12).
//!
//! Bit-exact port of Apache-2.0 `mirsadm/motioncam-decoder` (`RawData.cpp` & `RawData_Legacy.cpp`),
//! accelerated on AArch64 with native NEON 8-lane SIMD unpack + `vst2q_u16` Bayer interleave and
//! prefix-summed Rayon parallelism across 4-row bands.

use crate::error::{EngineError, Result};
use rayon::prelude::*;

pub const MOTIONCAM_COMPRESSION_LEGACY: u32 = 6;
pub const MOTIONCAM_COMPRESSION_CURRENT: u32 = 7;

const T7_ENCODING_BLOCK: usize = 64;
const T7_HEADER_LEN: usize = 2;
const T7_METADATA_OFFSET: usize = 16;

const T7_BLOCK_LENGTH: [usize; 17] = [
    0,   // 0
    8,   // 1
    16,  // 2
    24,  // 3
    32,  // 4
    40,  // 5
    48,  // 6
    64,  // 7 -> decoded as 8
    64,  // 8
    80,  // 9 -> decoded as 10
    80,  // 10
    128, // 11..=16 -> decoded as 16
    128, 128, 128, 128, 128,
];

const T6_BLOCK_SIZE: usize = 16;
const T6_ENCODING_BLOCK: usize = T6_BLOCK_SIZE * 2;
const T6_HEADER_LEN: usize = 2;
const T6_BLOCK_LENGTH: [usize; 17] = [
    0, 2, 4, 6, 8, 10, 12, 14, 16, 18, 20, 32, 32, 32, 32, 32, 32,
];

#[inline]
fn read_u32_le(input: &[u8], off: usize) -> Result<u32> {
    let s = input
        .get(off..off + 4)
        .ok_or_else(|| EngineError::invalid("mcraw compressed frame truncated reading u32"))?;
    Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

#[inline(always)]
fn decode_block_header(input: &[u8]) -> (u8, u16) {
    let b0 = input[0];
    let b1 = input[1];
    let bits = (b0 >> 4) & 0x0F;
    let reference = (((b0 & 0x0F) as u16) << 8) | (b1 as u16);
    (bits, reference)
}

#[inline(always)]
fn t7_block_bytes(bits: u16) -> usize {
    T7_BLOCK_LENGTH[(bits as usize).min(16)]
}

// ---------------------------------------------------------------------------
// CompressionType 7 — 64-pixel block decoders (AArch64 NEON + portable scalar)
// ---------------------------------------------------------------------------

#[cfg(target_arch = "aarch64")]
mod neon_t7 {
    use std::arch::aarch64::*;

    #[inline(always)]
    unsafe fn load8(src: *const u8) -> uint16x8_t {
        vmovl_u8(vld1_u8(src))
    }

    #[inline(always)]
    unsafe fn store8(dst: *mut u16, v: uint16x8_t) {
        vst1q_u16(dst, v);
    }

    #[inline(always)]
    pub unsafe fn decode1(out: &mut [u16; 64], input: &[u8]) {
        let p = load8(input.as_ptr());
        let m = vdupq_n_u16(0x01);
        let dp = out.as_mut_ptr();
        store8(dp, vandq_u16(p, m));
        store8(dp.add(8), vandq_u16(vshrq_n_u16::<1>(p), m));
        store8(dp.add(16), vandq_u16(vshrq_n_u16::<2>(p), m));
        store8(dp.add(24), vandq_u16(vshrq_n_u16::<3>(p), m));
        store8(dp.add(32), vandq_u16(vshrq_n_u16::<4>(p), m));
        store8(dp.add(40), vandq_u16(vshrq_n_u16::<5>(p), m));
        store8(dp.add(48), vandq_u16(vshrq_n_u16::<6>(p), m));
        store8(dp.add(56), vandq_u16(vshrq_n_u16::<7>(p), m));
    }

    #[inline(always)]
    pub unsafe fn decode2(out: &mut [u16; 64], input: &[u8]) {
        let m = vdupq_n_u16(0x03);
        let dp = out.as_mut_ptr();
        for half in 0..2 {
            let p = load8(input.as_ptr().add(half * 8));
            let base = half * 32;
            store8(dp.add(base), vandq_u16(p, m));
            store8(dp.add(base + 8), vandq_u16(vshrq_n_u16::<2>(p), m));
            store8(dp.add(base + 16), vandq_u16(vshrq_n_u16::<4>(p), m));
            store8(dp.add(base + 24), vandq_u16(vshrq_n_u16::<6>(p), m));
        }
    }

    #[inline(always)]
    pub unsafe fn decode3(out: &mut [u16; 64], input: &[u8]) {
        let n = vdupq_n_u16(0x07);
        let t = vdupq_n_u16(0x03);
        let r = vdupq_n_u16(0x01);
        let ip = input.as_ptr();
        let p0 = load8(ip);
        let p1 = load8(ip.add(8));
        let p2 = load8(ip.add(16));

        let r0 = vandq_u16(p0, n);
        let r1 = vandq_u16(vshrq_n_u16::<3>(p0), n);
        let r2 = vorrq_u16(
            vandq_u16(vshrq_n_u16::<6>(p0), t),
            vshlq_n_u16::<2>(vandq_u16(vshrq_n_u16::<6>(p2), r)),
        );
        let r3 = vandq_u16(p1, n);
        let r4 = vandq_u16(vshrq_n_u16::<3>(p1), n);
        let r5 = vorrq_u16(
            vandq_u16(vshrq_n_u16::<6>(p1), t),
            vshlq_n_u16::<2>(vandq_u16(vshrq_n_u16::<7>(p2), r)),
        );
        let r6 = vandq_u16(p2, n);
        let r7 = vandq_u16(vshrq_n_u16::<3>(p2), n);

        let dp = out.as_mut_ptr();
        store8(dp, r0);
        store8(dp.add(8), r1);
        store8(dp.add(16), r2);
        store8(dp.add(24), r3);
        store8(dp.add(32), r4);
        store8(dp.add(40), r5);
        store8(dp.add(48), r6);
        store8(dp.add(56), r7);
    }

    #[inline(always)]
    pub unsafe fn decode4(out: &mut [u16; 64], input: &[u8]) {
        let m = vdupq_n_u16(0x0F);
        let ip = input.as_ptr();
        let dp = out.as_mut_ptr();
        for c in 0..4 {
            let p = load8(ip.add(c * 8));
            store8(dp.add(c * 16), vandq_u16(p, m));
            store8(dp.add(c * 16 + 8), vandq_u16(vshrq_n_u16::<4>(p), m));
        }
    }

    #[inline(always)]
    pub unsafe fn decode5(out: &mut [u16; 64], input: &[u8]) {
        let n = vdupq_n_u16(0x1F);
        let l = vdupq_n_u16(0x07);
        let u = vdupq_n_u16(0x03);
        let f = vdupq_n_u16(0x01);
        let ip = input.as_ptr();
        let p0 = load8(ip);
        let p1 = load8(ip.add(8));
        let p2 = load8(ip.add(16));
        let p3 = load8(ip.add(24));
        let p4 = load8(ip.add(32));

        let r0 = vandq_u16(p0, n);
        let r1 = vandq_u16(p1, n);
        let r2 = vandq_u16(p2, n);
        let r3 = vandq_u16(p3, n);
        let r4 = vandq_u16(p4, n);
        let r5 = vorrq_u16(
            vandq_u16(vshrq_n_u16::<5>(p0), l),
            vshlq_n_u16::<3>(vandq_u16(vshrq_n_u16::<5>(p3), u)),
        );
        let r6 = vorrq_u16(
            vandq_u16(vshrq_n_u16::<5>(p1), l),
            vshlq_n_u16::<3>(vandq_u16(vshrq_n_u16::<5>(p4), u)),
        );
        let tmp0 = vandq_u16(vshrq_n_u16::<5>(p2), l);
        let tmp1 = vorrq_u16(tmp0, vshlq_n_u16::<3>(vandq_u16(vshrq_n_u16::<7>(p3), f)));
        let r7 = vorrq_u16(tmp1, vshlq_n_u16::<4>(vandq_u16(vshrq_n_u16::<7>(p4), f)));

        let dp = out.as_mut_ptr();
        store8(dp, r0);
        store8(dp.add(8), r1);
        store8(dp.add(16), r2);
        store8(dp.add(24), r3);
        store8(dp.add(32), r4);
        store8(dp.add(40), r5);
        store8(dp.add(48), r6);
        store8(dp.add(56), r7);
    }

    #[inline(always)]
    pub unsafe fn decode6(out: &mut [u16; 64], input: &[u8]) {
        let n = vdupq_n_u16(0x3F);
        let l = vdupq_n_u16(0x03);
        let ip = input.as_ptr();
        let p0 = load8(ip);
        let p1 = load8(ip.add(8));
        let p2 = load8(ip.add(16));
        let p3 = load8(ip.add(24));
        let p4 = load8(ip.add(32));
        let p5 = load8(ip.add(40));

        let r0 = vandq_u16(p0, n);
        let r1 = vandq_u16(p1, n);
        let r2 = vandq_u16(p2, n);
        let r3 = vandq_u16(p3, n);
        let r4 = vandq_u16(p4, n);
        let r5 = vandq_u16(p5, n);
        let r6 = vorrq_u16(
            vorrq_u16(
                vandq_u16(vshrq_n_u16::<6>(p0), l),
                vshlq_n_u16::<2>(vandq_u16(vshrq_n_u16::<6>(p1), l)),
            ),
            vshlq_n_u16::<4>(vandq_u16(vshrq_n_u16::<6>(p2), l)),
        );
        let r7 = vorrq_u16(
            vorrq_u16(
                vandq_u16(vshrq_n_u16::<6>(p3), l),
                vshlq_n_u16::<2>(vandq_u16(vshrq_n_u16::<6>(p4), l)),
            ),
            vshlq_n_u16::<4>(vandq_u16(vshrq_n_u16::<6>(p5), l)),
        );

        let dp = out.as_mut_ptr();
        store8(dp, r0);
        store8(dp.add(8), r1);
        store8(dp.add(16), r2);
        store8(dp.add(24), r3);
        store8(dp.add(32), r4);
        store8(dp.add(40), r5);
        store8(dp.add(48), r6);
        store8(dp.add(56), r7);
    }

    #[inline(always)]
    pub unsafe fn decode8(out: &mut [u16; 64], input: &[u8]) {
        let ip = input.as_ptr();
        let dp = out.as_mut_ptr();
        for k in 0..8 {
            store8(dp.add(k * 8), load8(ip.add(k * 8)));
        }
    }

    #[inline(always)]
    pub unsafe fn decode10(out: &mut [u16; 64], input: &[u8]) {
        let l = vdupq_n_u16(0x03);
        let ip = input.as_ptr();
        let p0 = load8(ip);
        let p1 = load8(ip.add(8));
        let p2 = load8(ip.add(16));
        let p3 = load8(ip.add(24));
        let p4 = load8(ip.add(32));
        let p5 = load8(ip.add(40));
        let p6 = load8(ip.add(48));
        let p7 = load8(ip.add(56));
        let p8 = load8(ip.add(64));
        let p9 = load8(ip.add(72));

        let r0 = vorrq_u16(p0, vshlq_n_u16::<8>(vandq_u16(p4, l)));
        let r1 = vorrq_u16(p1, vshlq_n_u16::<8>(vandq_u16(vshrq_n_u16::<2>(p4), l)));
        let r2 = vorrq_u16(p2, vshlq_n_u16::<8>(vandq_u16(vshrq_n_u16::<4>(p4), l)));
        let r3 = vorrq_u16(p3, vshlq_n_u16::<8>(vandq_u16(vshrq_n_u16::<6>(p4), l)));

        let r4 = vorrq_u16(p5, vshlq_n_u16::<8>(vandq_u16(p9, l)));
        let r5 = vorrq_u16(p6, vshlq_n_u16::<8>(vandq_u16(vshrq_n_u16::<2>(p9), l)));
        let r6 = vorrq_u16(p7, vshlq_n_u16::<8>(vandq_u16(vshrq_n_u16::<4>(p9), l)));
        let r7 = vorrq_u16(p8, vshlq_n_u16::<8>(vandq_u16(vshrq_n_u16::<6>(p9), l)));

        let dp = out.as_mut_ptr();
        store8(dp, r0);
        store8(dp.add(8), r1);
        store8(dp.add(16), r2);
        store8(dp.add(24), r3);
        store8(dp.add(32), r4);
        store8(dp.add(40), r5);
        store8(dp.add(48), r6);
        store8(dp.add(56), r7);
    }

    #[inline(always)]
    pub unsafe fn decode16(out: &mut [u16; 64], input: &[u8]) {
        // AArch64 Android/Linux is little-endian; vld1q_u8 handles unaligned loads cleanly.
        let ip = input.as_ptr();
        let dp = out.as_mut_ptr();
        for k in 0..8 {
            let v = vreinterpretq_u16_u8(vld1q_u8(ip.add(k * 16)));
            store8(dp.add(k * 8), v);
        }
    }

    /// Add per-channel references and 2-way interleave 32 pairs -> 64 Bayer pixels directly
    /// into a destination row slice (`dst.len() >= 64`).
    #[inline(always)]
    pub unsafe fn add_ref_interleave_32(
        even_src: *const u16,
        odd_src: *const u16,
        ref_even: u16,
        ref_odd: u16,
        dst: *mut u16,
    ) {
        let ve = vdupq_n_u16(ref_even);
        let vo = vdupq_n_u16(ref_odd);
        for k in 0..4 {
            let a = vaddq_u16(vld1q_u16(even_src.add(k * 8)), ve);
            let b = vaddq_u16(vld1q_u16(odd_src.add(k * 8)), vo);
            vst2q_u16(dst.add(k * 16), uint16x8x2_t(a, b));
        }
    }
}

#[cfg(any(not(target_arch = "aarch64"), test))]
#[inline(always)]
fn decode_t7_block_scalar(out: &mut [u16; 64], bits: u16, input: &[u8]) {
    match bits {
        0 => out.fill(0),
        1 => {
            for i in 0..8 {
                let p = input[i] as u16;
                out[i] = p & 0x01;
                out[8 + i] = (p >> 1) & 0x01;
                out[16 + i] = (p >> 2) & 0x01;
                out[24 + i] = (p >> 3) & 0x01;
                out[32 + i] = (p >> 4) & 0x01;
                out[40 + i] = (p >> 5) & 0x01;
                out[48 + i] = (p >> 6) & 0x01;
                out[56 + i] = (p >> 7) & 0x01;
            }
        }
        2 => {
            for half in 0..2 {
                let base_in = half * 8;
                let base_out = half * 32;
                for i in 0..8 {
                    let p = input[base_in + i] as u16;
                    out[base_out + i] = p & 0x03;
                    out[base_out + 8 + i] = (p >> 2) & 0x03;
                    out[base_out + 16 + i] = (p >> 4) & 0x03;
                    out[base_out + 24 + i] = (p >> 6) & 0x03;
                }
            }
        }
        3 => {
            for i in 0..8 {
                let p0 = input[i] as u16;
                let p1 = input[8 + i] as u16;
                let p2 = input[16 + i] as u16;
                out[i] = p0 & 0x07;
                out[8 + i] = (p0 >> 3) & 0x07;
                out[16 + i] = ((p0 >> 6) & 0x03) | (((p2 >> 6) & 0x01) << 2);
                out[24 + i] = p1 & 0x07;
                out[32 + i] = (p1 >> 3) & 0x07;
                out[40 + i] = ((p1 >> 6) & 0x03) | (((p2 >> 7) & 0x01) << 2);
                out[48 + i] = p2 & 0x07;
                out[56 + i] = (p2 >> 3) & 0x07;
            }
        }
        4 => {
            for c in 0..4 {
                let base_in = c * 8;
                let base_out = c * 16;
                for i in 0..8 {
                    let p = input[base_in + i] as u16;
                    out[base_out + i] = p & 0x0F;
                    out[base_out + 8 + i] = (p >> 4) & 0x0F;
                }
            }
        }
        5 => {
            for i in 0..8 {
                let p0 = input[i] as u16;
                let p1 = input[8 + i] as u16;
                let p2 = input[16 + i] as u16;
                let p3 = input[24 + i] as u16;
                let p4 = input[32 + i] as u16;
                out[i] = p0 & 0x1F;
                out[8 + i] = p1 & 0x1F;
                out[16 + i] = p2 & 0x1F;
                out[24 + i] = p3 & 0x1F;
                out[32 + i] = p4 & 0x1F;
                out[40 + i] = ((p0 >> 5) & 0x07) | (((p3 >> 5) & 0x03) << 3);
                out[48 + i] = ((p1 >> 5) & 0x07) | (((p4 >> 5) & 0x03) << 3);
                out[56 + i] =
                    ((p2 >> 5) & 0x07) | (((p3 >> 7) & 0x01) << 3) | (((p4 >> 7) & 0x01) << 4);
            }
        }
        6 => {
            for i in 0..8 {
                let p0 = input[i] as u16;
                let p1 = input[8 + i] as u16;
                let p2 = input[16 + i] as u16;
                let p3 = input[24 + i] as u16;
                let p4 = input[32 + i] as u16;
                let p5 = input[40 + i] as u16;
                out[i] = p0 & 0x3F;
                out[8 + i] = p1 & 0x3F;
                out[16 + i] = p2 & 0x3F;
                out[24 + i] = p3 & 0x3F;
                out[32 + i] = p4 & 0x3F;
                out[40 + i] = p5 & 0x3F;
                out[48 + i] =
                    ((p0 >> 6) & 0x03) | (((p1 >> 6) & 0x03) << 2) | (((p2 >> 6) & 0x03) << 4);
                out[56 + i] =
                    ((p3 >> 6) & 0x03) | (((p4 >> 6) & 0x03) << 2) | (((p5 >> 6) & 0x03) << 4);
            }
        }
        7 | 8 => {
            for i in 0..64 {
                out[i] = input[i] as u16;
            }
        }
        9 | 10 => {
            for i in 0..8 {
                let p0 = input[i] as u16;
                let p1 = input[8 + i] as u16;
                let p2 = input[16 + i] as u16;
                let p3 = input[24 + i] as u16;
                let p4 = input[32 + i] as u16;
                let p5 = input[40 + i] as u16;
                let p6 = input[48 + i] as u16;
                let p7 = input[56 + i] as u16;
                let p8 = input[64 + i] as u16;
                let p9 = input[72 + i] as u16;
                out[i] = p0 | ((p4 & 0x03) << 8);
                out[8 + i] = p1 | (((p4 >> 2) & 0x03) << 8);
                out[16 + i] = p2 | (((p4 >> 4) & 0x03) << 8);
                out[24 + i] = p3 | (((p4 >> 6) & 0x03) << 8);
                out[32 + i] = p5 | ((p9 & 0x03) << 8);
                out[40 + i] = p6 | (((p9 >> 2) & 0x03) << 8);
                out[48 + i] = p7 | (((p9 >> 4) & 0x03) << 8);
                out[56 + i] = p8 | (((p9 >> 6) & 0x03) << 8);
            }
        }
        _ => {
            for (dst, pair) in out.iter_mut().zip(input[..128].chunks_exact(2)) {
                *dst = u16::from_le_bytes([pair[0], pair[1]]);
            }
        }
    }
}

#[inline(always)]
fn decode_t7_block(out: &mut [u16; 64], bits: u16, input: &[u8], offset: usize) -> usize {
    let need = t7_block_bytes(bits);
    if offset + need > input.len() {
        out.fill(0);
        return input.len().saturating_sub(offset);
    }
    let slice = &input[offset..offset + need];
    #[cfg(target_arch = "aarch64")]
    // SAFETY: slice length is verified `== need`, matching each NEON decoder's read span.
    unsafe {
        match bits {
            0 => out.fill(0),
            1 => neon_t7::decode1(out, slice),
            2 => neon_t7::decode2(out, slice),
            3 => neon_t7::decode3(out, slice),
            4 => neon_t7::decode4(out, slice),
            5 => neon_t7::decode5(out, slice),
            6 => neon_t7::decode6(out, slice),
            7 | 8 => neon_t7::decode8(out, slice),
            9 | 10 => neon_t7::decode10(out, slice),
            _ => neon_t7::decode16(out, slice),
        }
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        decode_t7_block_scalar(out, bits, slice);
    }
    need
}

/// Upper bound on reasonable alignment padding for MotionCam type-7 encoded dimensions.
const T7_MAX_PAD_W: usize = 512;
const T7_MAX_PAD_H: usize = 64;
const T7_MAX_PIXELS: usize = crate::tiff_dng::MAX_RAW_SAMPLES;

fn decode_t7_metadata(input: &[u8], mut offset: usize, max_blocks: usize) -> Result<Vec<u16>> {
    let num_blocks = read_u32_le(input, offset)? as usize;
    offset += 4;
    if num_blocks > max_blocks || num_blocks > 32 * 1024 * 1024 {
        return Err(EngineError::invalid("mcraw metadata block count too large"));
    }
    let min_meta_bytes = num_blocks
        .div_ceil(T7_ENCODING_BLOCK)
        .checked_mul(T7_HEADER_LEN)
        .ok_or_else(|| EngineError::invalid("mcraw metadata size overflow"))?;
    if input.len().saturating_sub(offset) < min_meta_bytes {
        return Err(EngineError::invalid(
            "mcraw metadata truncated before declared block headers",
        ));
    }
    let mut out = Vec::new();
    out.try_reserve_exact(num_blocks)
        .map_err(|_| EngineError::nomem("Out of memory allocating mcraw metadata"))?;
    out.resize(num_blocks, 0);
    let mut blk = [0u16; T7_ENCODING_BLOCK];
    let mut i = 0usize;
    while i < num_blocks {
        if offset + T7_HEADER_LEN > input.len() {
            return Err(EngineError::invalid(
                "mcraw metadata truncated before block header",
            ));
        }
        let (bits, reference) = decode_block_header(&input[offset..offset + 2]);
        offset += T7_HEADER_LEN;
        offset += decode_t7_block(&mut blk, bits as u16, input, offset);
        let take = (num_blocks - i).min(T7_ENCODING_BLOCK);
        for x in 0..take {
            out[i + x] = blk[x].wrapping_add(reference);
        }
        i += T7_ENCODING_BLOCK;
    }
    Ok(out)
}

#[inline(always)]
fn write_interleaved_pair(even: &[u16], odd: &[u16], ref_even: u16, ref_odd: u16, dst: &mut [u16]) {
    debug_assert!(even.len() >= 32 && odd.len() >= 32);
    if dst.len() >= 64 {
        #[cfg(target_arch = "aarch64")]
        // SAFETY: even/odd have >= 32 u16s and dst has >= 64 u16s.
        unsafe {
            neon_t7::add_ref_interleave_32(
                even.as_ptr(),
                odd.as_ptr(),
                ref_even,
                ref_odd,
                dst.as_mut_ptr(),
            );
            return;
        }
        #[cfg(not(target_arch = "aarch64"))]
        {
            for k in 0..32 {
                dst[k * 2] = even[k].wrapping_add(ref_even);
                dst[k * 2 + 1] = odd[k].wrapping_add(ref_odd);
            }
            return;
        }
    }
    // Partial tail tile where `width` is not a multiple of 64.
    for (idx, slot) in dst.iter_mut().enumerate() {
        let k = idx / 2;
        *slot = if (idx & 1) == 0 {
            even[k].wrapping_add(ref_even)
        } else {
            odd[k].wrapping_add(ref_odd)
        };
    }
}

/// Pre-validate an `.mcraw` frame payload against declared dimensions BEFORE allocating
/// the output Bayer buffer, so tiny crafted blobs with huge JSON dimensions cannot induce
/// large allocations or OOM aborts.
pub(crate) fn validate_mcraw_payload(
    input: &[u8],
    width: usize,
    height: usize,
    row_stride: usize,
    is_compressed: bool,
    compression_type: u32,
    pixel_format: &str,
) -> Result<()> {
    if width == 0 || height == 0 {
        return Err(EngineError::invalid("mcraw frame has zero dimensions"));
    }
    if !is_compressed {
        let fmt = pixel_format.to_ascii_lowercase();
        let min_row = match fmt.as_str() {
            "raw16" | "" => width
                .checked_mul(2)
                .ok_or_else(|| EngineError::invalid("mcraw row stride overflow"))?,
            "raw10" => width
                .div_ceil(4)
                .checked_mul(5)
                .ok_or_else(|| EngineError::invalid("mcraw row stride overflow"))?,
            "raw12" => width
                .div_ceil(2)
                .checked_mul(3)
                .ok_or_else(|| EngineError::invalid("mcraw row stride overflow"))?,
            other => {
                return Err(EngineError::unsupported(format!(
                    "mcraw unsupported uncompressed pixelFormat '{other}'"
                )));
            }
        };
        let stride = row_stride.max(min_row);
        let need = stride
            .checked_mul(height)
            .ok_or_else(|| EngineError::invalid("mcraw uncompressed size overflow"))?;
        if input.len() < need {
            return Err(EngineError::invalid(
                "mcraw uncompressed frame payload truncated",
            ));
        }
        return Ok(());
    }

    match compression_type {
        MOTIONCAM_COMPRESSION_CURRENT => {
            if input.len() < T7_METADATA_OFFSET {
                return Err(EngineError::invalid("mcraw type-7 payload < 16 bytes"));
            }
            let encoded_w = read_u32_le(input, 0)? as usize;
            let encoded_h = read_u32_le(input, 4)? as usize;
            let bits_offset = read_u32_le(input, 8)? as usize;
            let refs_offset = read_u32_le(input, 12)? as usize;
            if bits_offset > input.len()
                || refs_offset > input.len()
                || encoded_w == 0
                || encoded_w % T7_ENCODING_BLOCK != 0
                || encoded_w < width
                || encoded_w > width.saturating_add(T7_MAX_PAD_W)
                || encoded_h == 0
                || encoded_h % 4 != 0
                || encoded_h < height
                || encoded_h > height.saturating_add(T7_MAX_PAD_H)
            {
                return Err(EngineError::invalid(format!(
                    "mcraw type-7 invalid header: enc={encoded_w}x{encoded_h} raw={width}x{height} bits_off={bits_offset} refs_off={refs_offset} len={}",
                    input.len()
                )));
            }
            let encoded_pixels = encoded_w
                .checked_mul(encoded_h)
                .ok_or_else(|| EngineError::invalid("mcraw type-7 pixel count overflow"))?;
            if encoded_pixels > T7_MAX_PIXELS {
                return Err(EngineError::invalid(
                    "mcraw type-7 encoded dimensions exceed maximum pixel budget",
                ));
            }
            let blocks_per_band = encoded_w / T7_ENCODING_BLOCK;
            let num_bands = encoded_h / 4;
            let total_meta_entries = num_bands
                .checked_mul(blocks_per_band)
                .and_then(|v| v.checked_mul(4))
                .ok_or_else(|| EngineError::invalid("mcraw type-7 block count overflow"))?;
            let min_stream_bytes = 4usize
                .checked_add(
                    total_meta_entries
                        .div_ceil(T7_ENCODING_BLOCK)
                        .checked_mul(T7_HEADER_LEN)
                        .ok_or_else(|| EngineError::invalid("mcraw type-7 metadata overflow"))?,
                )
                .ok_or_else(|| EngineError::invalid("mcraw type-7 metadata overflow"))?;
            if input.len() - bits_offset < min_stream_bytes
                || input.len() - refs_offset < min_stream_bytes
            {
                return Err(EngineError::invalid(
                    "mcraw type-7 payload too small for declared dimensions",
                ));
            }
            Ok(())
        }
        MOTIONCAM_COMPRESSION_LEGACY => {
            if input.is_empty() {
                return Err(EngineError::invalid("mcraw legacy frame empty"));
            }
            let pairs_per_row = width.div_ceil(T6_ENCODING_BLOCK);
            let min_bytes = pairs_per_row
                .checked_mul(height)
                .and_then(|v| v.checked_mul(T6_HEADER_LEN * 2))
                .ok_or_else(|| EngineError::invalid("mcraw legacy size overflow"))?;
            if input.len() < min_bytes {
                return Err(EngineError::invalid(
                    "mcraw legacy payload too small for declared dimensions",
                ));
            }
            Ok(())
        }
        other => Err(EngineError::unsupported(format!(
            "mcraw unsupported compressionType {other}"
        ))),
    }
}

/// Decode a MotionCam CompressionType 7 frame into `out` (`width * height` `u16` Bayer pixels).
///
/// Exploits the upfront `bits`/`refs` metadata tables to prefix-sum exact byte offsets for every
/// 4-row band and decompresses all bands in parallel via Rayon (using caller's thread pool if inside
/// `pool.install(...)`).
pub fn decode_mcraw_type7(
    input: &[u8],
    width: usize,
    height: usize,
    out: &mut [u16],
) -> Result<()> {
    if width == 0 || height == 0 {
        return Err(EngineError::invalid("mcraw frame has zero dimensions"));
    }
    let expected_pixels = width
        .checked_mul(height)
        .ok_or_else(|| EngineError::invalid("mcraw frame dimension overflow"))?;
    if out.len() < expected_pixels {
        return Err(EngineError::invalid("mcraw output Bayer buffer too small"));
    }
    if input.len() < T7_METADATA_OFFSET {
        return Err(EngineError::invalid("mcraw type-7 payload < 16 bytes"));
    }

    let encoded_w = read_u32_le(input, 0)? as usize;
    let encoded_h = read_u32_le(input, 4)? as usize;
    let bits_offset = read_u32_le(input, 8)? as usize;
    let refs_offset = read_u32_le(input, 12)? as usize;

    if bits_offset > input.len()
        || refs_offset > input.len()
        || encoded_w == 0
        || encoded_w % T7_ENCODING_BLOCK != 0
        || encoded_w < width
        || encoded_w > width.saturating_add(T7_MAX_PAD_W)
        || encoded_h == 0
        || encoded_h % 4 != 0
        || encoded_h < height
        || encoded_h > height.saturating_add(T7_MAX_PAD_H)
    {
        return Err(EngineError::invalid(format!(
            "mcraw type-7 invalid header: enc={}x{} raw={}x{} bits_off={} refs_off={} len={}",
            encoded_w,
            encoded_h,
            width,
            height,
            bits_offset,
            refs_offset,
            input.len()
        )));
    }
    let encoded_pixels = encoded_w
        .checked_mul(encoded_h)
        .ok_or_else(|| EngineError::invalid("mcraw type-7 pixel count overflow"))?;
    if encoded_pixels > T7_MAX_PIXELS {
        return Err(EngineError::invalid(
            "mcraw type-7 encoded dimensions exceed maximum pixel budget",
        ));
    }

    let blocks_per_band = encoded_w / T7_ENCODING_BLOCK;
    let num_bands = encoded_h / 4;
    let total_meta_entries = num_bands
        .checked_mul(blocks_per_band)
        .and_then(|v| v.checked_mul(4))
        .ok_or_else(|| EngineError::invalid("mcraw type-7 block count overflow"))?;
    // MotionCam pads bits/refs metadata streams to a multiple of T7_ENCODING_BLOCK (64).
    let max_meta_entries = total_meta_entries
        .div_ceil(T7_ENCODING_BLOCK)
        .checked_mul(T7_ENCODING_BLOCK)
        .ok_or_else(|| EngineError::invalid("mcraw type-7 block count overflow"))?;

    let bits = decode_t7_metadata(input, bits_offset, max_meta_entries)?;
    let refs = decode_t7_metadata(input, refs_offset, max_meta_entries)?;
    if bits.len() < total_meta_entries || refs.len() < total_meta_entries {
        return Err(EngineError::invalid(format!(
            "mcraw type-7 metadata too short: bits={} refs={} need={}",
            bits.len(),
            refs.len(),
            total_meta_entries
        )));
    }

    // Prefix-sum exact starting byte offset for every 4-row band so all bands decode in parallel.
    let mut band_offsets = Vec::with_capacity(num_bands);
    let mut cur_off = T7_METADATA_OFFSET;
    let entries_per_band = blocks_per_band * 4;
    for band in 0..num_bands {
        band_offsets.push(cur_off);
        let base = band * entries_per_band;
        for k in 0..entries_per_band {
            let need = t7_block_bytes(bits[base + k]);
            if cur_off + need > input.len() {
                cur_off = input.len();
            } else {
                cur_off += need;
            }
        }
    }

    let active_bands = height.div_ceil(4);
    let band_stride = width * 4;
    let out_active = &mut out[..expected_pixels];

    out_active
        .par_chunks_mut(band_stride)
        .enumerate()
        .for_each(|(band, band_out)| {
            if band >= active_bands {
                return;
            }
            let mut off = band_offsets[band];
            let mut meta_idx = band * entries_per_band;
            let mut p0 = [0u16; T7_ENCODING_BLOCK];
            let mut p1 = [0u16; T7_ENCODING_BLOCK];
            let mut p2 = [0u16; T7_ENCODING_BLOCK];
            let mut p3 = [0u16; T7_ENCODING_BLOCK];

            let rows_in_band = (height - band * 4).min(4);
            let mut x = 0usize;
            while x < encoded_w {
                let b0 = bits[meta_idx];
                let b1 = bits[meta_idx + 1];
                let b2 = bits[meta_idx + 2];
                let b3 = bits[meta_idx + 3];
                let r0 = refs[meta_idx];
                let r1 = refs[meta_idx + 1];
                let r2 = refs[meta_idx + 2];
                let r3 = refs[meta_idx + 3];
                meta_idx += 4;

                off += decode_t7_block(&mut p0, b0, input, off);
                off += decode_t7_block(&mut p1, b1, input, off);
                off += decode_t7_block(&mut p2, b2, input, off);
                off += decode_t7_block(&mut p3, b3, input, off);

                if x < width {
                    let take = (width - x).min(T7_ENCODING_BLOCK);
                    write_interleaved_pair(
                        &p0[..32],
                        &p1[..32],
                        r0,
                        r1,
                        &mut band_out[x..x + take],
                    );
                    if rows_in_band >= 2 {
                        let base = width + x;
                        write_interleaved_pair(
                            &p2[..32],
                            &p3[..32],
                            r2,
                            r3,
                            &mut band_out[base..base + take],
                        );
                    }
                    if rows_in_band >= 3 {
                        let base = width * 2 + x;
                        write_interleaved_pair(
                            &p0[32..64],
                            &p1[32..64],
                            r0,
                            r1,
                            &mut band_out[base..base + take],
                        );
                    }
                    if rows_in_band >= 4 {
                        let base = width * 3 + x;
                        write_interleaved_pair(
                            &p2[32..64],
                            &p3[32..64],
                            r2,
                            r3,
                            &mut band_out[base..base + take],
                        );
                    }
                }
                x += T7_ENCODING_BLOCK;
            }
        });

    Ok(())
}

// ---------------------------------------------------------------------------
// CompressionType 6 — Legacy 16-pixel MSB-first packed block decoder
// ---------------------------------------------------------------------------

#[inline]
fn decode_t6_block(
    out: &mut [u16; T6_BLOCK_SIZE],
    input: &[u8],
    offset: usize,
) -> Result<(usize, u16)> {
    if offset + T6_HEADER_LEN > input.len() {
        return Err(EngineError::invalid("mcraw legacy block header truncated"));
    }
    let (raw_bits, reference) = decode_block_header(&input[offset..offset + 2]);
    let bits = (raw_bits as usize).min(16);
    let block_bytes = T6_BLOCK_LENGTH[bits];
    if offset + T6_HEADER_LEN + block_bytes > input.len() {
        return Err(EngineError::invalid("mcraw legacy block payload truncated"));
    }

    let payload = &input[offset + T6_HEADER_LEN..offset + T6_HEADER_LEN + block_bytes];
    match bits {
        0 => out.fill(0),
        1..=10 => {
            let mask = (1u32 << bits) - 1;
            let mut acc: u32 = 0;
            let mut avail: usize = 0;
            let mut byte_idx = 0usize;
            for dst in out.iter_mut() {
                while avail < bits {
                    acc = (acc << 8) | (payload[byte_idx] as u32);
                    byte_idx += 1;
                    avail += 8;
                }
                avail -= bits;
                *dst = ((acc >> avail) & mask) as u16;
            }
        }
        _ => {
            // 11..=16 bits are stored as 16 big-endian u16 values.
            for (dst, pair) in out.iter_mut().zip(payload.chunks_exact(2)) {
                *dst = u16::from_be_bytes([pair[0], pair[1]]);
            }
        }
    }
    Ok((T6_HEADER_LEN + block_bytes, reference))
}

/// Decode a MotionCam Legacy CompressionType 6 frame into `out` (`width * height` `u16`).
pub fn decode_mcraw_type6_legacy(
    input: &[u8],
    width: usize,
    height: usize,
    out: &mut [u16],
) -> Result<()> {
    if width == 0 || height == 0 || input.is_empty() {
        return Err(EngineError::invalid(
            "mcraw legacy frame empty or invalid dimensions",
        ));
    }
    let expected_pixels = width
        .checked_mul(height)
        .ok_or_else(|| EngineError::invalid("mcraw legacy dimension overflow"))?;
    if out.len() < expected_pixels {
        return Err(EngineError::invalid("mcraw output Bayer buffer too small"));
    }

    let padded_w = width.div_ceil(T6_ENCODING_BLOCK) * T6_ENCODING_BLOCK;
    let mut row = vec![0u16; padded_w];
    let mut p0 = [0u16; T6_BLOCK_SIZE];
    let mut p1 = [0u16; T6_BLOCK_SIZE];
    let mut offset = 0usize;

    for y in 0..height {
        let mut x = 0usize;
        while x < padded_w {
            let (c0, ref0) = decode_t6_block(&mut p0, input, offset)?;
            offset += c0;
            let (c1, ref1) = decode_t6_block(&mut p1, input, offset)?;
            offset += c1;
            for k in 0..T6_BLOCK_SIZE {
                row[x + k * 2] = p0[k].wrapping_add(ref0);
                row[x + k * 2 + 1] = p1[k].wrapping_add(ref1);
            }
            x += T6_ENCODING_BLOCK;
        }
        out[y * width..(y + 1) * width].copy_from_slice(&row[..width]);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Uncompressed RAW16 / MIPI RAW10 / MIPI RAW12 fallback
// ---------------------------------------------------------------------------

pub fn decode_mcraw_uncompressed(
    input: &[u8],
    width: usize,
    height: usize,
    row_stride: usize,
    pixel_format: &str,
    out: &mut [u16],
) -> Result<()> {
    let expected_pixels = width
        .checked_mul(height)
        .ok_or_else(|| EngineError::invalid("mcraw uncompressed dimension overflow"))?;
    if out.len() < expected_pixels {
        return Err(EngineError::invalid("mcraw output Bayer buffer too small"));
    }
    let fmt = pixel_format.to_ascii_lowercase();
    match fmt.as_str() {
        "raw16" | "" => {
            let stride = if row_stride >= width * 2 {
                row_stride
            } else {
                width * 2
            };
            if input.len() < stride.saturating_mul(height) {
                return Err(EngineError::invalid("mcraw uncompressed raw16 truncated"));
            }
            for y in 0..height {
                let src = &input[y * stride..y * stride + width * 2];
                let dst = &mut out[y * width..(y + 1) * width];
                for (d, pair) in dst.iter_mut().zip(src.chunks_exact(2)) {
                    *d = u16::from_le_bytes([pair[0], pair[1]]);
                }
            }
            Ok(())
        }
        "raw10" => {
            // Android Camera2 MIPI RAW10: 5 bytes -> 4 pixels.
            let min_row = width.div_ceil(4) * 5;
            let stride = row_stride.max(min_row);
            if input.len() < stride.saturating_mul(height) {
                return Err(EngineError::invalid("mcraw uncompressed raw10 truncated"));
            }
            for y in 0..height {
                let src = &input[y * stride..y * stride + min_row];
                let dst = &mut out[y * width..(y + 1) * width];
                let mut x = 0usize;
                let mut s = 0usize;
                while x + 4 <= width {
                    let b0 = src[s] as u16;
                    let b1 = src[s + 1] as u16;
                    let b2 = src[s + 2] as u16;
                    let b3 = src[s + 3] as u16;
                    let lo = src[s + 4] as u16;
                    dst[x] = (b0 << 2) | (lo & 0x03);
                    dst[x + 1] = (b1 << 2) | ((lo >> 2) & 0x03);
                    dst[x + 2] = (b2 << 2) | ((lo >> 4) & 0x03);
                    dst[x + 3] = (b3 << 2) | ((lo >> 6) & 0x03);
                    x += 4;
                    s += 5;
                }
                if x < width {
                    let lo = src[s + 4] as u16;
                    for rem in 0..(width - x) {
                        dst[x + rem] = ((src[s + rem] as u16) << 2) | ((lo >> (rem * 2)) & 0x03);
                    }
                }
            }
            Ok(())
        }
        "raw12" => {
            // Android Camera2 MIPI RAW12: 3 bytes -> 2 pixels.
            let min_row = width.div_ceil(2) * 3;
            let stride = row_stride.max(min_row);
            if input.len() < stride.saturating_mul(height) {
                return Err(EngineError::invalid("mcraw uncompressed raw12 truncated"));
            }
            for y in 0..height {
                let src = &input[y * stride..y * stride + min_row];
                let dst = &mut out[y * width..(y + 1) * width];
                let mut x = 0usize;
                let mut s = 0usize;
                while x + 2 <= width {
                    let b0 = src[s] as u16;
                    let b1 = src[s + 1] as u16;
                    let lo = src[s + 2] as u16;
                    dst[x] = (b0 << 4) | (lo & 0x0F);
                    dst[x + 1] = (b1 << 4) | ((lo >> 4) & 0x0F);
                    x += 2;
                    s += 3;
                }
                if x < width {
                    dst[x] = ((src[s] as u16) << 4) | ((src[s + 2] as u16) & 0x0F);
                }
            }
            Ok(())
        }
        other => Err(EngineError::unsupported(format!(
            "mcraw unsupported uncompressed pixelFormat '{other}'"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn type7_neon_matches_scalar_for_all_bit_widths() {
        let mut src = [0u8; 128];
        for (i, b) in src.iter_mut().enumerate() {
            *b = ((i * 73 + 19) & 0xFF) as u8;
        }
        for bits in 0u16..=16 {
            let mut fast = [0u16; 64];
            let mut scalar = [0u16; 64];
            let need = t7_block_bytes(bits);
            let consumed = decode_t7_block(&mut fast, bits, &src[..need], 0);
            assert_eq!(consumed, need);
            decode_t7_block_scalar(&mut scalar, bits, &src[..need]);
            assert_eq!(fast, scalar, "mismatch at bits={bits}");
        }
    }

    #[test]
    fn type7_constant_frame_matches_motioncam_test_vector() {
        // Exact test vector from `mirsadm/motioncam-decoder/tests/DecoderTest.cpp::makeCurrentConstantFrame`
        let mut encoded = vec![0u8; 28];
        encoded[0..4].copy_from_slice(&64u32.to_le_bytes());
        encoded[4..8].copy_from_slice(&4u32.to_le_bytes());
        encoded[8..12].copy_from_slice(&16u32.to_le_bytes());
        encoded[12..16].copy_from_slice(&22u32.to_le_bytes());
        encoded[16..20].copy_from_slice(&64u32.to_le_bytes());
        encoded[20] = 0;
        encoded[21] = 0;
        encoded[22..26].copy_from_slice(&64u32.to_le_bytes());
        let val: u16 = 321;
        encoded[26] = ((val >> 8) & 0x0F) as u8;
        encoded[27] = (val & 0xFF) as u8;

        let mut out = vec![0u16; 64 * 4];
        decode_mcraw_type7(&encoded, 64, 4, &mut out).unwrap();
        assert!(out.iter().all(|&p| p == 321));
    }

    #[test]
    fn type6_legacy_alternating_frame_matches_reference() {
        // 32x1 frame: even pixels = 100 (bits=0, ref=100), odd pixels = 200 (bits=0, ref=200)
        // Exact end (no trailing padding byte required now that boundary checks use `>`).
        let mut encoded = Vec::new();
        let write_hdr = |buf: &mut Vec<u8>, bits: u8, r: u16| {
            buf.push((bits << 4) | (((r >> 8) as u8) & 0x0F));
            buf.push((r & 0xFF) as u8);
        };
        write_hdr(&mut encoded, 0, 100);
        write_hdr(&mut encoded, 0, 200);

        let mut out = vec![0u16; 32];
        decode_mcraw_type6_legacy(&encoded, 32, 1, &mut out).unwrap();
        for (x, &val) in out.iter().enumerate().take(32) {
            assert_eq!(val, if x % 2 == 0 { 100 } else { 200 });
        }

        // Truncated legacy payload (missing second block payload) must return Err, not zero-fill Ok.
        let mut trunc = Vec::new();
        write_hdr(&mut trunc, 0, 100);
        write_hdr(&mut trunc, 8, 200); // claims 16 bytes payload, none present
        assert!(decode_mcraw_type6_legacy(&trunc, 32, 1, &mut out).is_err());
    }

    #[test]
    fn type7_rejects_excessive_padding_and_huge_encoded_dims() {
        // 131 KiB payload claiming 16384x16384 encoded dims for a 64x4 frame must be rejected.
        let mut bad = vec![0u8; 32];
        bad[0..4].copy_from_slice(&16384u32.to_le_bytes());
        bad[4..8].copy_from_slice(&16384u32.to_le_bytes());
        bad[8..12].copy_from_slice(&16u32.to_le_bytes());
        bad[12..16].copy_from_slice(&24u32.to_le_bytes());
        assert!(validate_mcraw_payload(&bad, 64, 4, 0, true, 7, "").is_err());
        let mut out = vec![0u16; 64 * 4];
        assert!(decode_mcraw_type7(&bad, 64, 4, &mut out).is_err());

        // num_blocks exceeding padded max_meta_entries (64 for 64x4) must be rejected.
        let mut bad_meta = vec![0u8; 28];
        bad_meta[0..4].copy_from_slice(&64u32.to_le_bytes());
        bad_meta[4..8].copy_from_slice(&4u32.to_le_bytes());
        bad_meta[8..12].copy_from_slice(&16u32.to_le_bytes());
        bad_meta[12..16].copy_from_slice(&22u32.to_le_bytes());
        bad_meta[16..20].copy_from_slice(&128u32.to_le_bytes()); // > 64 padded entries
        bad_meta[22..26].copy_from_slice(&64u32.to_le_bytes());
        assert!(decode_mcraw_type7(&bad_meta, 64, 4, &mut out).is_err());
    }
}
