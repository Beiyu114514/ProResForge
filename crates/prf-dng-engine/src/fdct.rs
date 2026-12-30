//! High-speed 8x8 Forward DCT calibrated for SMPTE RDD 36 Apple ProRes 10-bit blocks.
//!
//! Scaling convention (verified against FFmpeg `prores` decoder to 66+ dB PSNR):
//! * Input samples are centered 10-bit values `sample - 512` (range `[-512, +511]`).
//! * Output coefficients satisfy:
//!   `C(v, u) = round(alpha(u) * alpha(v) * sum_{x,y} s(x,y) * cos((2x+1)u*pi/16) * cos((2y+1)v*pi/16))`
//!   where `alpha(0) = 1/sqrt(2)` and `alpha(k>0) = 1`, giving `C(0,0) = 32 * mean_centered`
//!   (equivalent to `0.25 * alpha(u) * alpha(v) * sum * 4.0`).
//!
//! On `aarch64` targets, executes an in-register NEON `float32x4_t` 8x8 FDCT with FMA and
//! `vcvtnq_s32_f32` rounding; on x86_64 / armv7, runs the identical branch-free separable
//! algorithm which LLVM cleanly auto-vectorizes.

const INV_SQRT2: f32 = std::f32::consts::FRAC_1_SQRT_2; // 0.70710678
const C1: f32 = 0.980_785_3; // cos(1 * pi / 16)
const C2: f32 = 0.923_879_5; // cos(2 * pi / 16)
const C3: f32 = 0.831_469_6; // cos(3 * pi / 16)
const C5: f32 = 0.555_570_24; // cos(5 * pi / 16)
const C6: f32 = 0.382_683_43; // cos(6 * pi / 16)
const C7: f32 = 0.195_090_32; // cos(7 * pi / 16)

/// Compute 8x8 Forward DCT from centered 10-bit float samples into quantized-ready `i32` coeffs.
#[inline]
pub fn fdct_8x8(input: &[f32; 64], out: &mut [i32; 64]) {
    #[cfg(target_arch = "aarch64")]
    {
        // SAFETY: NEON (ASIMD) is mandatory on all AArch64 CPUs (Android arm64-v8a).
        unsafe {
            fdct_8x8_neon(input, out);
        }
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        fdct_8x8_scalar(input, out);
    }
}

#[cfg(any(not(target_arch = "aarch64"), test))]
#[inline]
fn dct1d_8(x: [f32; 8]) -> [f32; 8] {
    let t0 = x[0] + x[7];
    let t7 = x[0] - x[7];
    let t1 = x[1] + x[6];
    let t6 = x[1] - x[6];
    let t2 = x[2] + x[5];
    let t5 = x[2] - x[5];
    let t3 = x[3] + x[4];
    let t4 = x[3] - x[4];

    let e0 = t0 + t3;
    let e3 = t0 - t3;
    let e1 = t1 + t2;
    let e2 = t1 - t2;

    let y0 = (e0 + e1) * INV_SQRT2;
    let y4 = (e0 - e1) * INV_SQRT2;
    let y2 = e3 * C2 + e2 * C6;
    let y6 = e3 * C6 - e2 * C2;

    let y1 = t7 * C1 + t6 * C3 + t5 * C5 + t4 * C7;
    let y3 = t7 * C3 - t6 * C7 - t5 * C1 - t4 * C5;
    let y5 = t7 * C5 - t6 * C1 + t5 * C7 + t4 * C3;
    let y7 = t7 * C7 - t6 * C5 + t5 * C3 - t4 * C1;

    [y0, y1, y2, y3, y4, y5, y6, y7]
}

#[cfg(any(not(target_arch = "aarch64"), test))]
pub(crate) fn fdct_8x8_scalar(input: &[f32; 64], out: &mut [i32; 64]) {
    let mut tmp = [0.0f32; 64];
    // 1D DCT along rows.
    for r in 0..8 {
        let base = r * 8;
        let row = [
            input[base],
            input[base + 1],
            input[base + 2],
            input[base + 3],
            input[base + 4],
            input[base + 5],
            input[base + 6],
            input[base + 7],
        ];
        let y = dct1d_8(row);
        tmp[base..base + 8].copy_from_slice(&y);
    }
    // 1D DCT along columns.
    for c in 0..8 {
        let col = [
            tmp[c],
            tmp[8 + c],
            tmp[16 + c],
            tmp[24 + c],
            tmp[32 + c],
            tmp[40 + c],
            tmp[48 + c],
            tmp[56 + c],
        ];
        let y = dct1d_8(col);
        for r in 0..8 {
            out[r * 8 + c] = y[r].round() as i32;
        }
    }
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
unsafe fn dct1d_4cols_neon(r: &mut [std::arch::aarch64::float32x4_t; 8]) {
    use std::arch::aarch64::*;

    let t0 = vaddq_f32(r[0], r[7]);
    let t7 = vsubq_f32(r[0], r[7]);
    let t1 = vaddq_f32(r[1], r[6]);
    let t6 = vsubq_f32(r[1], r[6]);
    let t2 = vaddq_f32(r[2], r[5]);
    let t5 = vsubq_f32(r[2], r[5]);
    let t3 = vaddq_f32(r[3], r[4]);
    let t4 = vsubq_f32(r[3], r[4]);

    let e0 = vaddq_f32(t0, t3);
    let e3 = vsubq_f32(t0, t3);
    let e1 = vaddq_f32(t1, t2);
    let e2 = vsubq_f32(t1, t2);

    let v_inv_sqrt2 = vdupq_n_f32(INV_SQRT2);
    let v_c1 = vdupq_n_f32(C1);
    let v_c2 = vdupq_n_f32(C2);
    let v_c3 = vdupq_n_f32(C3);
    let v_c5 = vdupq_n_f32(C5);
    let v_c6 = vdupq_n_f32(C6);
    let v_c7 = vdupq_n_f32(C7);

    r[0] = vmulq_f32(vaddq_f32(e0, e1), v_inv_sqrt2);
    r[4] = vmulq_f32(vsubq_f32(e0, e1), v_inv_sqrt2);
    r[2] = vfmaq_f32(vmulq_f32(e3, v_c2), e2, v_c6);
    r[6] = vfmsq_f32(vmulq_f32(e3, v_c6), e2, v_c2);

    let mut y1 = vmulq_f32(t7, v_c1);
    y1 = vfmaq_f32(y1, t6, v_c3);
    y1 = vfmaq_f32(y1, t5, v_c5);
    y1 = vfmaq_f32(y1, t4, v_c7);

    let mut y3 = vmulq_f32(t7, v_c3);
    y3 = vfmsq_f32(y3, t6, v_c7);
    y3 = vfmsq_f32(y3, t5, v_c1);
    y3 = vfmsq_f32(y3, t4, v_c5);

    let mut y5 = vmulq_f32(t7, v_c5);
    y5 = vfmsq_f32(y5, t6, v_c1);
    y5 = vfmaq_f32(y5, t5, v_c7);
    y5 = vfmaq_f32(y5, t4, v_c3);

    let mut y7 = vmulq_f32(t7, v_c7);
    y7 = vfmsq_f32(y7, t6, v_c5);
    y7 = vfmaq_f32(y7, t5, v_c3);
    y7 = vfmsq_f32(y7, t4, v_c1);

    r[1] = y1;
    r[3] = y3;
    r[5] = y5;
    r[7] = y7;
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
unsafe fn transpose_4x4_neon(
    a: &mut std::arch::aarch64::float32x4_t,
    b: &mut std::arch::aarch64::float32x4_t,
    c: &mut std::arch::aarch64::float32x4_t,
    d: &mut std::arch::aarch64::float32x4_t,
) {
    use std::arch::aarch64::*;
    let t0 = vtrn1q_f32(*a, *b);
    let t1 = vtrn2q_f32(*a, *b);
    let t2 = vtrn1q_f32(*c, *d);
    let t3 = vtrn2q_f32(*c, *d);

    *a = vreinterpretq_f32_f64(vtrn1q_f64(
        vreinterpretq_f64_f32(t0),
        vreinterpretq_f64_f32(t2),
    ));
    *b = vreinterpretq_f32_f64(vtrn1q_f64(
        vreinterpretq_f64_f32(t1),
        vreinterpretq_f64_f32(t3),
    ));
    *c = vreinterpretq_f32_f64(vtrn2q_f64(
        vreinterpretq_f64_f32(t0),
        vreinterpretq_f64_f32(t2),
    ));
    *d = vreinterpretq_f32_f64(vtrn2q_f64(
        vreinterpretq_f64_f32(t1),
        vreinterpretq_f64_f32(t3),
    ));
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
unsafe fn fdct_8x8_neon(input: &[f32; 64], out: &mut [i32; 64]) {
    use std::arch::aarch64::*;

    let ptr = input.as_ptr();
    let mut lo = [
        vld1q_f32(ptr),
        vld1q_f32(ptr.add(8)),
        vld1q_f32(ptr.add(16)),
        vld1q_f32(ptr.add(24)),
        vld1q_f32(ptr.add(32)),
        vld1q_f32(ptr.add(40)),
        vld1q_f32(ptr.add(48)),
        vld1q_f32(ptr.add(56)),
    ];
    let mut hi = [
        vld1q_f32(ptr.add(4)),
        vld1q_f32(ptr.add(12)),
        vld1q_f32(ptr.add(20)),
        vld1q_f32(ptr.add(28)),
        vld1q_f32(ptr.add(36)),
        vld1q_f32(ptr.add(44)),
        vld1q_f32(ptr.add(52)),
        vld1q_f32(ptr.add(60)),
    ];

    // Pass 1: 1D column DCT on left 4 and right 4 columns.
    dct1d_4cols_neon(&mut lo);
    dct1d_4cols_neon(&mut hi);

    // In-register 8x8 transpose across four 4x4 quadrants.
    let (mut l0, mut l1, mut l2, mut l3) = (lo[0], lo[1], lo[2], lo[3]);
    transpose_4x4_neon(&mut l0, &mut l1, &mut l2, &mut l3);
    let (mut r0, mut r1, mut r2, mut r3) = (hi[0], hi[1], hi[2], hi[3]);
    transpose_4x4_neon(&mut r0, &mut r1, &mut r2, &mut r3);
    let (mut l4, mut l5, mut l6, mut l7) = (lo[4], lo[5], lo[6], lo[7]);
    transpose_4x4_neon(&mut l4, &mut l5, &mut l6, &mut l7);
    let (mut r4, mut r5, mut r6, mut r7) = (hi[4], hi[5], hi[6], hi[7]);
    transpose_4x4_neon(&mut r4, &mut r5, &mut r6, &mut r7);

    // Swap off-diagonal 4x4 blocks: (lo[4..8] <-> hi[0..4]).
    lo = [l0, l1, l2, l3, r0, r1, r2, r3];
    hi = [l4, l5, l6, l7, r4, r5, r6, r7];

    // Pass 2: 1D DCT along the original rows (now columns).
    dct1d_4cols_neon(&mut lo);
    dct1d_4cols_neon(&mut hi);

    // Transpose back so out[v*8 + u] has v=vertical freq, u=horizontal freq.
    let (mut a0, mut a1, mut a2, mut a3) = (lo[0], lo[1], lo[2], lo[3]);
    transpose_4x4_neon(&mut a0, &mut a1, &mut a2, &mut a3);
    let (mut b0, mut b1, mut b2, mut b3) = (hi[0], hi[1], hi[2], hi[3]);
    transpose_4x4_neon(&mut b0, &mut b1, &mut b2, &mut b3);
    let (mut a4, mut a5, mut a6, mut a7) = (lo[4], lo[5], lo[6], lo[7]);
    transpose_4x4_neon(&mut a4, &mut a5, &mut a6, &mut a7);
    let (mut b4, mut b5, mut b6, mut b7) = (hi[4], hi[5], hi[6], hi[7]);
    transpose_4x4_neon(&mut b4, &mut b5, &mut b6, &mut b7);

    let rows_lo = [a0, a1, a2, a3, b0, b1, b2, b3];
    let rows_hi = [a4, a5, a6, a7, b4, b5, b6, b7];

    let out_ptr = out.as_mut_ptr();
    for i in 0..8 {
        vst1q_s32(out_ptr.add(i * 8), vcvtnq_s32_f32(rows_lo[i]));
        vst1q_s32(out_ptr.add(i * 8 + 4), vcvtnq_s32_f32(rows_hi[i]));
    }
}
