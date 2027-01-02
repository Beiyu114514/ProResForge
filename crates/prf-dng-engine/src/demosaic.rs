//! Cache-resident strip demosaicing directly from 16-bit Bayer CFA into linear Camera RGB.
//!
//! Never allocates a full-frame RGB buffer! Each rayon worker calls [`demosaic_row_malvar`]
//! (or [`demosaic_row_half_size`]) row-by-row for just a 16-row ProRes macroblock strip,
//! keeping the working set comfortably inside L1/L2 cache (~256-512 KiB).
//!
//! On `aarch64` (Android `arm64-v8a`), all three hot kernels execute hand-tuned NEON SIMD:
//! * [`normalize_bayer_row_padded`]: 8 `u16` -> 8 normalized `f32` per iteration (`vld1q_u16` + `vmovl_u16`).
//! * [`demosaic_row_malvar`]: 8 pixels/iter 5x5 Malvar-He-Cutler using `vld2q_f32` + `vfmaq_f32` + `vst3q_f32`.
//! * [`demosaic_row_half_size`]: 4 quads (8 src pixels/row) per iter using `vld2_u16` + `vst3q_f32`.

use crate::color::{FrameColorParams, LensShadingMap};
use crate::tiff_dng::CfaPattern;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DngQuality {
    Fast = 0,
    Balanced = 1,
    Fine = 2,
}

/// Mirror out-of-bounds row coordinate `idx` into `[0, len - 1]` while preserving
/// Bayer CFA vertical parity (`(result & 1) == idx.rem_euclid(2)` for all `len >= 2`).
/// Mirrors `fill_bayer_halo` horizontally (`-2 -> 2, -1 -> 1, len -> len-2, len+1 -> len-3`).
#[inline(always)]
fn mirror_bayer_idx(idx: isize, len: usize) -> usize {
    if len <= 1 {
        return 0;
    }
    if idx < 0 {
        let m = (-idx) as usize;
        if m < len {
            m
        } else {
            m & 1
        }
    } else {
        let u = idx as usize;
        if u < len {
            u
        } else {
            let over = u - (len - 1);
            if over < len {
                (len - 1) - over
            } else if ((len - 1) & 1) == (u & 1) {
                len - 1
            } else {
                len - 2
            }
        }
    }
}

/// Normalize a single Bayer sample at `(x, y)` into clipped `[0.0, 1.0]` white-balanced
/// linear camera space (matches LibRaw `scale_colors()` highlight clipping before demosaic).
#[inline(always)]
fn norm_bayer(bayer: &[u16], w: usize, x: usize, y: usize, color: &FrameColorParams) -> f32 {
    let cell = ((y & 1) << 1) | (x & 1);
    let raw = bayer[y * w + x] as f32;
    ((raw - color.black[cell]) * color.scale[cell]).clamp(0.0, 1.0)
}

/// Fill one normalized Bayer float row (`w + 4` entries with 2-pixel left/right halo)
/// so the 5x5 Malvar-He-Cutler inner loop has **zero bounds checks**.
#[inline]
pub fn normalize_bayer_row_padded(
    bayer: &[u16],
    w: usize,
    h: usize,
    y: isize,
    color: &FrameColorParams,
    out_padded: &mut [f32],
) {
    #[cfg(target_arch = "aarch64")]
    {
        // SAFETY: NEON (ASIMD) is mandatory on all AArch64 CPUs (Android arm64-v8a).
        unsafe {
            normalize_bayer_row_padded_neon(bayer, w, h, y, color, out_padded);
        }
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        normalize_bayer_row_padded_scalar(bayer, w, h, y, color, out_padded);
    }
}

#[inline(always)]
fn fill_bayer_halo(out_padded: &mut [f32], w: usize) {
    // 2-pixel mirror padding preserving CFA parity (index -2 has same color as 0, -1 same as 1).
    let p0 = out_padded[2];
    let p1 = if w > 1 { out_padded[3] } else { p0 };
    let p2 = if w > 2 { out_padded[4] } else { p0 };
    out_padded[0] = p2;
    out_padded[1] = p1;

    let last = out_padded[w + 1];
    let prev1 = if w > 1 { out_padded[w] } else { last };
    let prev2 = if w > 2 { out_padded[w - 1] } else { last };
    out_padded[w + 2] = prev1;
    out_padded[w + 3] = prev2;
}

#[cfg(any(not(target_arch = "aarch64"), test))]
#[inline]
pub(crate) fn normalize_bayer_row_padded_scalar(
    bayer: &[u16],
    w: usize,
    h: usize,
    y: isize,
    color: &FrameColorParams,
    out_padded: &mut [f32],
) {
    assert!(out_padded.len() >= w + 4);
    let cy = mirror_bayer_idx(y, h);
    let row = &bayer[cy * w..(cy + 1) * w];
    let c0 = (cy & 1) << 1;
    let c1 = c0 | 1;
    let b0 = color.black[c0];
    let s0 = color.scale[c0];
    let b1 = color.black[c1];
    let s1 = color.scale[c1];

    let dst = &mut out_padded[2..w + 2];
    let pairs = w / 2;
    for i in 0..pairs {
        let x0 = i * 2;
        dst[x0] = ((row[x0] as f32 - b0) * s0).clamp(0.0, 1.0);
        dst[x0 + 1] = ((row[x0 + 1] as f32 - b1) * s1).clamp(0.0, 1.0);
    }
    if (w & 1) != 0 {
        let x = w - 1;
        dst[x] = ((row[x] as f32 - b0) * s0).clamp(0.0, 1.0);
    }
    fill_bayer_halo(out_padded, w);
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
unsafe fn normalize_bayer_row_padded_neon(
    bayer: &[u16],
    w: usize,
    h: usize,
    y: isize,
    color: &FrameColorParams,
    out_padded: &mut [f32],
) {
    use std::arch::aarch64::*;

    assert!(out_padded.len() >= w + 4);
    let cy = mirror_bayer_idx(y, h);
    let row = &bayer[cy * w..(cy + 1) * w];
    let c0 = (cy & 1) << 1;
    let c1 = c0 | 1;
    let b0 = color.black[c0];
    let s0 = color.scale[c0];
    let b1 = color.black[c1];
    let s1 = color.scale[c1];

    let dst = &mut out_padded[2..w + 2];
    let b_arr = [b0, b1, b0, b1];
    let s_arr = [s0, s1, s0, s1];
    let v_b = vld1q_f32(b_arr.as_ptr());
    let v_s = vld1q_f32(s_arr.as_ptr());
    let v_zero = vdupq_n_f32(0.0);
    let v_one = vdupq_n_f32(1.0);

    let row_ptr = row.as_ptr();
    let dst_ptr = dst.as_mut_ptr();
    let mut x = 0usize;
    while x + 8 <= w {
        let raw8 = vld1q_u16(row_ptr.add(x));
        let lo = vcvtq_f32_u32(vmovl_u16(vget_low_u16(raw8)));
        let hi = vcvtq_f32_u32(vmovl_u16(vget_high_u16(raw8)));
        let out_lo = vminq_f32(vmaxq_f32(vmulq_f32(vsubq_f32(lo, v_b), v_s), v_zero), v_one);
        let out_hi = vminq_f32(vmaxq_f32(vmulq_f32(vsubq_f32(hi, v_b), v_s), v_zero), v_one);
        vst1q_f32(dst_ptr.add(x), out_lo);
        vst1q_f32(dst_ptr.add(x + 4), out_hi);
        x += 8;
    }
    while x + 1 < w {
        dst[x] = ((row[x] as f32 - b0) * s0).clamp(0.0, 1.0);
        dst[x + 1] = ((row[x + 1] as f32 - b1) * s1).clamp(0.0, 1.0);
        x += 2;
    }
    if x < w {
        dst[x] = ((row[x] as f32 - b0) * s0).clamp(0.0, 1.0);
    }
    fill_bayer_halo(out_padded, w);
}

/// Optional lens-shading-aware variant of [`normalize_bayer_row_padded`].
/// Zero overhead when `shading` is `None`; when `Some`, evaluates 2D bilinear shading in
/// piecewise-linear spans across each grid cell (~240 px/span on 4K -> 2 extra vector adds/8 px).
#[inline]
pub fn normalize_bayer_row_padded_shaded(
    bayer: &[u16],
    w: usize,
    h: usize,
    y: isize,
    color: &FrameColorParams,
    shading: Option<&LensShadingMap>,
    out_padded: &mut [f32],
) {
    let Some(ls) = shading else {
        normalize_bayer_row_padded(bayer, w, h, y, color, out_padded);
        return;
    };
    #[cfg(target_arch = "aarch64")]
    {
        // SAFETY: NEON (ASIMD) is mandatory on all AArch64 CPUs.
        unsafe {
            normalize_bayer_row_padded_shaded_neon(bayer, w, h, y, color, ls, out_padded);
        }
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        normalize_bayer_row_padded_shaded_scalar(bayer, w, h, y, color, ls, out_padded);
    }
}

#[cfg(any(not(target_arch = "aarch64"), test))]
#[inline]
pub(crate) fn normalize_bayer_row_padded_shaded_scalar(
    bayer: &[u16],
    w: usize,
    h: usize,
    y: isize,
    color: &FrameColorParams,
    ls: &LensShadingMap,
    out_padded: &mut [f32],
) {
    assert!(out_padded.len() >= w + 4);
    let cy = mirror_bayer_idx(y, h);
    let row = &bayer[cy * w..(cy + 1) * w];
    let c0 = (cy & 1) << 1;
    let c1 = c0 | 1;
    let b0 = color.black[c0];
    let s0 = color.scale[c0];
    let b1 = color.black[c1];
    let s1 = color.scale[c1];

    let mut g0_1d = [1.0f32; 64];
    let mut g1_1d = [1.0f32; 64];
    ls.interp_row_1d(cy, c0, c1, &mut g0_1d, &mut g1_1d);
    let max_u = (ls.map_w - 1) as f32;
    let max_seg = ls.map_w - 2;

    let dst = &mut out_padded[2..w + 2];
    for (x, slot) in dst.iter_mut().enumerate() {
        let u = (x as f32 * ls.u_scale + ls.u_offset).clamp(0.0, max_u);
        let u0 = (u as usize).min(max_seg);
        let du = u - u0 as f32;
        if (x & 1) == 0 {
            let gain = g0_1d[u0] + (g0_1d[u0 + 1] - g0_1d[u0]) * du;
            *slot = ((row[x] as f32 - b0) * (s0 * gain)).clamp(0.0, 1.0);
        } else {
            let gain = g1_1d[u0] + (g1_1d[u0 + 1] - g1_1d[u0]) * du;
            *slot = ((row[x] as f32 - b1) * (s1 * gain)).clamp(0.0, 1.0);
        }
    }
    fill_bayer_halo(out_padded, w);
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
unsafe fn normalize_bayer_row_padded_shaded_neon(
    bayer: &[u16],
    w: usize,
    h: usize,
    y: isize,
    color: &FrameColorParams,
    ls: &LensShadingMap,
    out_padded: &mut [f32],
) {
    use std::arch::aarch64::*;

    assert!(out_padded.len() >= w + 4);
    let cy = mirror_bayer_idx(y, h);
    let row = &bayer[cy * w..(cy + 1) * w];
    let c0 = (cy & 1) << 1;
    let c1 = c0 | 1;
    let b0 = color.black[c0];
    let s0 = color.scale[c0];
    let b1 = color.black[c1];
    let s1 = color.scale[c1];

    let mut g0_1d = [1.0f32; 64];
    let mut g1_1d = [1.0f32; 64];
    ls.interp_row_1d(cy, c0, c1, &mut g0_1d, &mut g1_1d);

    let max_u = (ls.map_w - 1) as f32;
    let max_seg = ls.map_w - 2;
    let dst = &mut out_padded[2..w + 2];
    let b_arr = [b0, b1, b0, b1];
    let v_b = vld1q_f32(b_arr.as_ptr());
    let v_zero = vdupq_n_f32(0.0);
    let v_one = vdupq_n_f32(1.0);
    let row_ptr = row.as_ptr();
    let dst_ptr = dst.as_mut_ptr();

    let eval_scalar = |x: usize| -> f32 {
        let u = (x as f32 * ls.u_scale + ls.u_offset).clamp(0.0, max_u);
        let u0 = (u as usize).min(max_seg);
        let du = u - u0 as f32;
        if (x & 1) == 0 {
            let gain = g0_1d[u0] + (g0_1d[u0 + 1] - g0_1d[u0]) * du;
            ((row[x] as f32 - b0) * (s0 * gain)).clamp(0.0, 1.0)
        } else {
            let gain = g1_1d[u0] + (g1_1d[u0 + 1] - g1_1d[u0]) * du;
            ((row[x] as f32 - b1) * (s1 * gain)).clamp(0.0, 1.0)
        }
    };

    let mut x = 0usize;
    for seg in 0..=max_seg {
        if x >= w {
            break;
        }
        let seg_hi = (seg + 1) as f32;
        let mut x_end = if seg == max_seg || ls.u_scale <= 0.0 {
            w
        } else {
            let est = ((seg_hi - ls.u_offset) / ls.u_scale).ceil() as isize;
            est.clamp(x as isize, w as isize) as usize
        };
        if seg < max_seg {
            while x_end > x && ((x_end - 1) as f32 * ls.u_scale + ls.u_offset) >= seg_hi {
                x_end -= 1;
            }
            while x_end < w && (x_end as f32 * ls.u_scale + ls.u_offset) < seg_hi {
                x_end += 1;
            }
        }
        if x_end <= x {
            continue;
        }
        // Align to even `x` so NEON lane 0 is always cell `c0`.
        if (x & 1) != 0 {
            dst[x] = eval_scalar(x);
            x += 1;
        }
        if x + 8 <= x_end {
            // Check span endpoints stay strictly inside `[0, max_u]` (no clamping inside span).
            let u_first = x as f32 * ls.u_scale + ls.u_offset;
            let u_last = (x_end - 1) as f32 * ls.u_scale + ls.u_offset;
            if u_first >= 0.0 && u_last <= max_u {
                let seg_f = seg as f32;
                let de = (g0_1d[seg + 1] - g0_1d[seg]) * s0;
                let do_ = (g1_1d[seg + 1] - g1_1d[seg]) * s1;
                let base_e = g0_1d[seg] * s0;
                let base_o = g1_1d[seg] * s1;
                let step_e = de * ls.u_scale;
                let step_o = do_ * ls.u_scale;

                let du0 = u_first - seg_f;
                let se0 = base_e + de * du0;
                let so1 = base_o + do_ * (du0 + ls.u_scale);
                let sc0_arr = [se0, so1, se0 + 2.0 * step_e, so1 + 2.0 * step_o];
                let sc1_arr = [
                    se0 + 4.0 * step_e,
                    so1 + 4.0 * step_o,
                    se0 + 6.0 * step_e,
                    so1 + 6.0 * step_o,
                ];
                let step8_arr = [8.0 * step_e, 8.0 * step_o, 8.0 * step_e, 8.0 * step_o];
                let mut v_sc0 = vld1q_f32(sc0_arr.as_ptr());
                let mut v_sc1 = vld1q_f32(sc1_arr.as_ptr());
                let v_step8 = vld1q_f32(step8_arr.as_ptr());

                while x + 8 <= x_end {
                    let raw8 = vld1q_u16(row_ptr.add(x));
                    let lo = vcvtq_f32_u32(vmovl_u16(vget_low_u16(raw8)));
                    let hi = vcvtq_f32_u32(vmovl_u16(vget_high_u16(raw8)));
                    let out_lo = vminq_f32(
                        vmaxq_f32(vmulq_f32(vsubq_f32(lo, v_b), v_sc0), v_zero),
                        v_one,
                    );
                    let out_hi = vminq_f32(
                        vmaxq_f32(vmulq_f32(vsubq_f32(hi, v_b), v_sc1), v_zero),
                        v_one,
                    );
                    vst1q_f32(dst_ptr.add(x), out_lo);
                    vst1q_f32(dst_ptr.add(x + 4), out_hi);
                    v_sc0 = vaddq_f32(v_sc0, v_step8);
                    v_sc1 = vaddq_f32(v_sc1, v_step8);
                    x += 8;
                }
            }
        }
        while x < x_end {
            dst[x] = eval_scalar(x);
            x += 1;
        }
    }
    while x < w {
        dst[x] = eval_scalar(x);
        x += 1;
    }
    fill_bayer_halo(out_padded, w);
}

/// Demosaic ONE full-resolution row `y` into `out_rgb` (`w` elements of `[f32; 3]`)
/// using the 5x5 Malvar-He-Cutler (2004) gradient-corrected kernel over 5 pre-normalized
/// padded rows `r_m2, r_m1, r_0, r_p1, r_p2` (each length `>= w + 4`, pixel `x` at index `x + 2`).
#[allow(clippy::too_many_arguments)]
#[inline]
pub fn demosaic_row_malvar(
    r_m2: &[f32],
    r_m1: &[f32],
    r_0: &[f32],
    r_p1: &[f32],
    r_p2: &[f32],
    w: usize,
    y: usize,
    cfa: CfaPattern,
    out_rgb: &mut [[f32; 3]],
) {
    #[cfg(target_arch = "aarch64")]
    {
        // SAFETY: NEON (ASIMD) is mandatory on all AArch64 CPUs (Android arm64-v8a).
        unsafe {
            demosaic_row_malvar_neon(r_m2, r_m1, r_0, r_p1, r_p2, w, y, cfa, out_rgb);
        }
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        demosaic_row_malvar_scalar(r_m2, r_m1, r_0, r_p1, r_p2, w, y, cfa, out_rgb);
    }
}

#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn malvar_pair_scalar(
    r_m2: &[f32],
    r_m1: &[f32],
    r_0: &[f32],
    r_p1: &[f32],
    r_p2: &[f32],
    x0: usize,
    even_is_green: bool,
    row_is_red: bool,
    out_rgb: &mut [[f32; 3]],
) {
    let k0 = x0 + 2;
    let k1 = k0 + 1;
    if !even_is_green {
        let c0 = r_0[k0];
        let g_at_rb = 0.125
            * (4.0 * c0 + 2.0 * (r_m1[k0] + r_p1[k0] + r_0[k0 - 1] + r_0[k0 + 1])
                - (r_m2[k0] + r_p2[k0] + r_0[k0 - 2] + r_0[k0 + 2]));
        let opp_at_rb = 0.125
            * (6.0 * c0 + 2.0 * (r_m1[k0 - 1] + r_m1[k0 + 1] + r_p1[k0 - 1] + r_p1[k0 + 1])
                - 1.5 * (r_m2[k0] + r_p2[k0] + r_0[k0 - 2] + r_0[k0 + 2]));

        let c1 = r_0[k1];
        let horiz = 0.125
            * (5.0 * c1 + 4.0 * (r_0[k1 - 1] + r_0[k1 + 1])
                - (r_0[k1 - 2]
                    + r_0[k1 + 2]
                    + r_m1[k1 - 1]
                    + r_m1[k1 + 1]
                    + r_p1[k1 - 1]
                    + r_p1[k1 + 1])
                + 0.5 * (r_m2[k1] + r_p2[k1]));
        let vert = 0.125
            * (5.0 * c1 + 4.0 * (r_m1[k1] + r_p1[k1])
                - (r_m2[k1]
                    + r_p2[k1]
                    + r_m1[k1 - 1]
                    + r_m1[k1 + 1]
                    + r_p1[k1 - 1]
                    + r_p1[k1 + 1])
                + 0.5 * (r_0[k1 - 2] + r_0[k1 + 2]));

        if row_is_red {
            out_rgb[x0] = [c0, g_at_rb.clamp(0.0, 1.0), opp_at_rb.clamp(0.0, 1.0)];
            out_rgb[x0 + 1] = [horiz.clamp(0.0, 1.0), c1, vert.clamp(0.0, 1.0)];
        } else {
            out_rgb[x0] = [opp_at_rb.clamp(0.0, 1.0), g_at_rb.clamp(0.0, 1.0), c0];
            out_rgb[x0 + 1] = [vert.clamp(0.0, 1.0), c1, horiz.clamp(0.0, 1.0)];
        }
    } else {
        let c0 = r_0[k0];
        let horiz = 0.125
            * (5.0 * c0 + 4.0 * (r_0[k0 - 1] + r_0[k0 + 1])
                - (r_0[k0 - 2]
                    + r_0[k0 + 2]
                    + r_m1[k0 - 1]
                    + r_m1[k0 + 1]
                    + r_p1[k0 - 1]
                    + r_p1[k0 + 1])
                + 0.5 * (r_m2[k0] + r_p2[k0]));
        let vert = 0.125
            * (5.0 * c0 + 4.0 * (r_m1[k0] + r_p1[k0])
                - (r_m2[k0]
                    + r_p2[k0]
                    + r_m1[k0 - 1]
                    + r_m1[k0 + 1]
                    + r_p1[k0 - 1]
                    + r_p1[k0 + 1])
                + 0.5 * (r_0[k0 - 2] + r_0[k0 + 2]));

        let c1 = r_0[k1];
        let g_at_rb = 0.125
            * (4.0 * c1 + 2.0 * (r_m1[k1] + r_p1[k1] + r_0[k1 - 1] + r_0[k1 + 1])
                - (r_m2[k1] + r_p2[k1] + r_0[k1 - 2] + r_0[k1 + 2]));
        let opp_at_rb = 0.125
            * (6.0 * c1 + 2.0 * (r_m1[k1 - 1] + r_m1[k1 + 1] + r_p1[k1 - 1] + r_p1[k1 + 1])
                - 1.5 * (r_m2[k1] + r_p2[k1] + r_0[k1 - 2] + r_0[k1 + 2]));

        if row_is_red {
            out_rgb[x0] = [horiz.clamp(0.0, 1.0), c0, vert.clamp(0.0, 1.0)];
            out_rgb[x0 + 1] = [c1, g_at_rb.clamp(0.0, 1.0), opp_at_rb.clamp(0.0, 1.0)];
        } else {
            out_rgb[x0] = [vert.clamp(0.0, 1.0), c0, horiz.clamp(0.0, 1.0)];
            out_rgb[x0 + 1] = [opp_at_rb.clamp(0.0, 1.0), g_at_rb.clamp(0.0, 1.0), c1];
        }
    }
}

#[cfg(any(not(target_arch = "aarch64"), test))]
#[allow(clippy::too_many_arguments)]
#[inline]
pub(crate) fn demosaic_row_malvar_scalar(
    r_m2: &[f32],
    r_m1: &[f32],
    r_0: &[f32],
    r_p1: &[f32],
    r_p2: &[f32],
    w: usize,
    y: usize,
    cfa: CfaPattern,
    out_rgb: &mut [[f32; 3]],
) {
    assert!(
        r_m2.len() >= w + 4
            && r_m1.len() >= w + 4
            && r_0.len() >= w + 4
            && r_p1.len() >= w + 4
            && r_p2.len() >= w + 4
            && out_rgb.len() >= w
    );
    let c_even = cfa.color_at(0, y);
    let c_odd = cfa.color_at(1, y);
    let even_is_green = c_even == 1;
    let row_is_red = c_even == 0 || c_odd == 0;

    let pairs = w / 2;
    for p in 0..pairs {
        malvar_pair_scalar(
            r_m2,
            r_m1,
            r_0,
            r_p1,
            r_p2,
            p * 2,
            even_is_green,
            row_is_red,
            out_rgb,
        );
    }

    if (w & 1) != 0 {
        let x = w - 1;
        out_rgb[x] = if x > 0 { out_rgb[x - 1] } else { [0.0; 3] };
    }
}

#[cfg(target_arch = "aarch64")]
#[allow(clippy::too_many_arguments)]
#[target_feature(enable = "neon")]
unsafe fn malvar_row_neon_const<const EVEN_GREEN: bool, const ROW_RED: bool>(
    r_m2: &[f32],
    r_m1: &[f32],
    r_0: &[f32],
    r_p1: &[f32],
    r_p2: &[f32],
    w: usize,
    out_rgb: &mut [[f32; 3]],
) {
    use std::arch::aarch64::*;

    let v_zero = vdupq_n_f32(0.0);
    let v_one = vdupq_n_f32(1.0);
    let v_0125 = vdupq_n_f32(0.125);
    let v_05 = vdupq_n_f32(0.5);
    let v_15 = vdupq_n_f32(1.5);
    let v_2 = vdupq_n_f32(2.0);
    let v_4 = vdupq_n_f32(4.0);
    let v_5 = vdupq_n_f32(5.0);
    let v_6 = vdupq_n_f32(6.0);

    let pm2 = r_m2.as_ptr();
    let pm1 = r_m1.as_ptr();
    let p0 = r_0.as_ptr();
    let pp1 = r_p1.as_ptr();
    let pp2 = r_p2.as_ptr();
    let dst_f32 = out_rgb.as_mut_ptr() as *mut f32;

    // 8 pixels (4 even + 4 odd) per NEON iteration:
    //   k = x0 + 2 -> k-2 = x0 >= 0, and vld2q(ptr + k + 2) reads [x0+4 .. x0+11] <= w+3 < w+4.
    let mut x0 = 0usize;
    while x0 + 8 <= w {
        let k = x0 + 2;

        // De-interleave even & odd columns in one hardware `ld2.4s` instruction per load.
        let r0_l = vld2q_f32(p0.add(k - 2)); // .0 = E(-2), .1 = E(-1) = O(-2)
        let r0_c = vld2q_f32(p0.add(k)); // .0 = E(0)  = O(-1), .1 = O(0) = E(+1)
        let r0_r = vld2q_f32(p0.add(k + 2)); // .0 = E(+2) = O(+1), .1 = O(+2)

        let m1_l = vld2q_f32(pm1.add(k - 2));
        let m1_c = vld2q_f32(pm1.add(k));
        let m1_r = vld2q_f32(pm1.add(k + 2));

        let p1_l = vld2q_f32(pp1.add(k - 2));
        let p1_c = vld2q_f32(pp1.add(k));
        let p1_r = vld2q_f32(pp1.add(k + 2));

        let m2_c = vld2q_f32(pm2.add(k));
        let p2_c = vld2q_f32(pp2.add(k));

        let (r_e, g_e, b_e, r_o, g_o, b_o) = if !EVEN_GREEN {
            // Even x = R (or B), Odd x = G
            let c0 = r0_c.0;
            let cross2 = vaddq_f32(vaddq_f32(m2_c.0, p2_c.0), vaddq_f32(r0_l.0, r0_r.0));
            let nbr_g = vaddq_f32(vaddq_f32(m1_c.0, p1_c.0), vaddq_f32(r0_l.1, r0_c.1));
            let g_at_rb = vminq_f32(
                vmaxq_f32(
                    vmulq_f32(
                        vsubq_f32(vfmaq_f32(vmulq_f32(v_4, c0), v_2, nbr_g), cross2),
                        v_0125,
                    ),
                    v_zero,
                ),
                v_one,
            );
            let diag_rb = vaddq_f32(vaddq_f32(m1_l.1, m1_c.1), vaddq_f32(p1_l.1, p1_c.1));
            let opp_at_rb = vminq_f32(
                vmaxq_f32(
                    vmulq_f32(
                        vfmsq_f32(vfmaq_f32(vmulq_f32(v_6, c0), v_2, diag_rb), v_15, cross2),
                        v_0125,
                    ),
                    v_zero,
                ),
                v_one,
            );

            let c1 = r0_c.1;
            let diag_g = vaddq_f32(vaddq_f32(m1_c.0, m1_r.0), vaddq_f32(p1_c.0, p1_r.0));
            let h2 = vaddq_f32(r0_l.1, r0_r.1);
            let v2 = vaddq_f32(m2_c.1, p2_c.1);
            let c1_5 = vmulq_f32(v_5, c1);
            let horiz = vminq_f32(
                vmaxq_f32(
                    vmulq_f32(
                        vfmaq_f32(
                            vsubq_f32(
                                vfmaq_f32(c1_5, v_4, vaddq_f32(r0_c.0, r0_r.0)),
                                vaddq_f32(h2, diag_g),
                            ),
                            v_05,
                            v2,
                        ),
                        v_0125,
                    ),
                    v_zero,
                ),
                v_one,
            );
            let vert = vminq_f32(
                vmaxq_f32(
                    vmulq_f32(
                        vfmaq_f32(
                            vsubq_f32(
                                vfmaq_f32(c1_5, v_4, vaddq_f32(m1_c.1, p1_c.1)),
                                vaddq_f32(v2, diag_g),
                            ),
                            v_05,
                            h2,
                        ),
                        v_0125,
                    ),
                    v_zero,
                ),
                v_one,
            );

            if ROW_RED {
                (c0, g_at_rb, opp_at_rb, horiz, c1, vert)
            } else {
                (opp_at_rb, g_at_rb, c0, vert, c1, horiz)
            }
        } else {
            // Even x = G, Odd x = R (or B)
            let c0 = r0_c.0;
            let diag_g = vaddq_f32(vaddq_f32(m1_l.1, m1_c.1), vaddq_f32(p1_l.1, p1_c.1));
            let h2 = vaddq_f32(r0_l.0, r0_r.0);
            let v2 = vaddq_f32(m2_c.0, p2_c.0);
            let c0_5 = vmulq_f32(v_5, c0);
            let horiz = vminq_f32(
                vmaxq_f32(
                    vmulq_f32(
                        vfmaq_f32(
                            vsubq_f32(
                                vfmaq_f32(c0_5, v_4, vaddq_f32(r0_l.1, r0_c.1)),
                                vaddq_f32(h2, diag_g),
                            ),
                            v_05,
                            v2,
                        ),
                        v_0125,
                    ),
                    v_zero,
                ),
                v_one,
            );
            let vert = vminq_f32(
                vmaxq_f32(
                    vmulq_f32(
                        vfmaq_f32(
                            vsubq_f32(
                                vfmaq_f32(c0_5, v_4, vaddq_f32(m1_c.0, p1_c.0)),
                                vaddq_f32(v2, diag_g),
                            ),
                            v_05,
                            h2,
                        ),
                        v_0125,
                    ),
                    v_zero,
                ),
                v_one,
            );

            let c1 = r0_c.1;
            let cross2 = vaddq_f32(vaddq_f32(m2_c.1, p2_c.1), vaddq_f32(r0_l.1, r0_r.1));
            let nbr_g = vaddq_f32(vaddq_f32(m1_c.1, p1_c.1), vaddq_f32(r0_c.0, r0_r.0));
            let g_at_rb = vminq_f32(
                vmaxq_f32(
                    vmulq_f32(
                        vsubq_f32(vfmaq_f32(vmulq_f32(v_4, c1), v_2, nbr_g), cross2),
                        v_0125,
                    ),
                    v_zero,
                ),
                v_one,
            );
            let diag_rb = vaddq_f32(vaddq_f32(m1_c.0, m1_r.0), vaddq_f32(p1_c.0, p1_r.0));
            let opp_at_rb = vminq_f32(
                vmaxq_f32(
                    vmulq_f32(
                        vfmsq_f32(vfmaq_f32(vmulq_f32(v_6, c1), v_2, diag_rb), v_15, cross2),
                        v_0125,
                    ),
                    v_zero,
                ),
                v_one,
            );

            if ROW_RED {
                (horiz, c0, vert, c1, g_at_rb, opp_at_rb)
            } else {
                (vert, c0, horiz, opp_at_rb, g_at_rb, c1)
            }
        };

        // Re-interleave even & odd pixels and store 8 RGB pixels with 2 hardware `st3.4s` stores!
        let rgb_lo = float32x4x3_t(
            vzip1q_f32(r_e, r_o),
            vzip1q_f32(g_e, g_o),
            vzip1q_f32(b_e, b_o),
        );
        let rgb_hi = float32x4x3_t(
            vzip2q_f32(r_e, r_o),
            vzip2q_f32(g_e, g_o),
            vzip2q_f32(b_e, b_o),
        );
        vst3q_f32(dst_f32.add(x0 * 3), rgb_lo);
        vst3q_f32(dst_f32.add((x0 + 4) * 3), rgb_hi);

        x0 += 8;
    }

    // Scalar tail for remaining 0..7 pixels.
    let pairs = w / 2;
    for p in (x0 / 2)..pairs {
        malvar_pair_scalar(
            r_m2,
            r_m1,
            r_0,
            r_p1,
            r_p2,
            p * 2,
            EVEN_GREEN,
            ROW_RED,
            out_rgb,
        );
    }
    if (w & 1) != 0 {
        let x = w - 1;
        out_rgb[x] = if x > 0 { out_rgb[x - 1] } else { [0.0; 3] };
    }
}

#[cfg(target_arch = "aarch64")]
#[allow(clippy::too_many_arguments)]
#[target_feature(enable = "neon")]
unsafe fn demosaic_row_malvar_neon(
    r_m2: &[f32],
    r_m1: &[f32],
    r_0: &[f32],
    r_p1: &[f32],
    r_p2: &[f32],
    w: usize,
    y: usize,
    cfa: CfaPattern,
    out_rgb: &mut [[f32; 3]],
) {
    assert!(
        r_m2.len() >= w + 4
            && r_m1.len() >= w + 4
            && r_0.len() >= w + 4
            && r_p1.len() >= w + 4
            && r_p2.len() >= w + 4
            && out_rgb.len() >= w
    );
    let c_even = cfa.color_at(0, y);
    let c_odd = cfa.color_at(1, y);
    let even_is_green = c_even == 1;
    let row_is_red = c_even == 0 || c_odd == 0;

    match (even_is_green, row_is_red) {
        (false, true) => {
            malvar_row_neon_const::<false, true>(r_m2, r_m1, r_0, r_p1, r_p2, w, out_rgb)
        }
        (false, false) => {
            malvar_row_neon_const::<false, false>(r_m2, r_m1, r_0, r_p1, r_p2, w, out_rgb)
        }
        (true, true) => {
            malvar_row_neon_const::<true, true>(r_m2, r_m1, r_0, r_p1, r_p2, w, out_rgb)
        }
        (true, false) => {
            malvar_row_neon_const::<true, false>(r_m2, r_m1, r_0, r_p1, r_p2, w, out_rgb)
        }
    }
}

/// Smooth inverse-squared-gradient directional blend between two candidate values.
/// Follows the lower-gradient direction cleanly on edges while blending 50/50 in flat areas.
#[inline(always)]
fn dir_blend(val_a: f32, val_b: f32, grad_a: f32, grad_b: f32) -> f32 {
    const EPS: f32 = 1e-6;
    let wa = 1.0 / (EPS + grad_a * grad_a);
    let wb = 1.0 / (EPS + grad_b * grad_b);
    (wa * val_a + wb * val_b) / (wa + wb)
}

/// 3x3 directional Green estimate at an R/B site from its 4 orthogonal Green neighbors.
#[inline(always)]
fn dir_g_3x3(g_l: f32, g_r: f32, g_u: f32, g_d: f32) -> f32 {
    let dh = (g_l - g_r).abs();
    let dv = (g_u - g_d).abs();
    dir_blend(0.5 * (g_l + g_r), 0.5 * (g_u + g_d), dh, dv).clamp(0.0, 1.0)
}

/// 5x5 directional gradient-weighted Hamilton-Adams + color-difference demosaic for
/// `DngQuality::Fine` (`dngq = 2`).
///
/// Uses the exact same 5-row L2-resident padded Bayer window (`w + 4` floats/row) as
/// [`demosaic_row_malvar`], adding zero memory overhead while suppressing zipper artifacts
/// and false color along high-contrast horizontal, vertical, and diagonal edges.
#[allow(clippy::too_many_arguments)]
pub fn demosaic_row_fine(
    r_m2: &[f32],
    r_m1: &[f32],
    r_0: &[f32],
    r_p1: &[f32],
    r_p2: &[f32],
    w: usize,
    y: usize,
    cfa: CfaPattern,
    out_rgb: &mut [[f32; 3]],
) {
    assert!(
        r_m2.len() >= w + 4
            && r_m1.len() >= w + 4
            && r_0.len() >= w + 4
            && r_p1.len() >= w + 4
            && r_p2.len() >= w + 4
            && out_rgb.len() >= w
    );
    let c_even = cfa.color_at(0, y);
    let c_odd = cfa.color_at(1, y);
    let even_is_green = c_even == 1;
    let row_is_red = c_even == 0 || c_odd == 0;

    for (x, slot) in out_rgb.iter_mut().enumerate().take(w) {
        let i = x + 2;
        let is_green = if (x & 1) == 0 {
            even_is_green
        } else {
            !even_is_green
        };

        if is_green {
            let g = r_0[i];

            // Horizontal R/B neighbors at (i-1, y) and (i+1, y) with directional G estimates.
            let g_l = dir_g_3x3(r_0[i - 2], g, r_m1[i - 1], r_p1[i - 1]);
            let g_r = dir_g_3x3(g, r_0[i + 2], r_m1[i + 1], r_p1[i + 1]);
            let c_horiz = (g + 0.5 * ((r_0[i - 1] - g_l) + (r_0[i + 1] - g_r))).clamp(0.0, 1.0);

            // Vertical B/R neighbors at (i, y-1) and (i, y+1) with directional G estimates.
            let g_u = dir_g_3x3(r_m1[i - 1], r_m1[i + 1], r_m2[i], g);
            let g_d = dir_g_3x3(r_p1[i - 1], r_p1[i + 1], g, r_p2[i]);
            let c_vert = (g + 0.5 * ((r_m1[i] - g_u) + (r_p1[i] - g_d))).clamp(0.0, 1.0);

            *slot = if row_is_red {
                [c_horiz, g, c_vert]
            } else {
                [c_vert, g, c_horiz]
            };
        } else {
            let c = r_0[i];

            // 5x5 Hamilton-Adams directional Green interpolation.
            let lap_h = 2.0 * c - r_0[i - 2] - r_0[i + 2];
            let lap_v = 2.0 * c - r_m2[i] - r_p2[i];
            let dh = (r_0[i - 1] - r_0[i + 1]).abs() + lap_h.abs();
            let dv = (r_m1[i] - r_p1[i]).abs() + lap_v.abs();
            let gh = 0.5 * (r_0[i - 1] + r_0[i + 1]) + 0.25 * lap_h;
            let gv = 0.5 * (r_m1[i] + r_p1[i]) + 0.25 * lap_v;
            let g = dir_blend(gh, gv, dh, dv).clamp(0.0, 1.0);

            // Opposite chroma at 4 diagonal neighbors via directional color-difference blending.
            let g_tl = dir_g_3x3(r_m1[i - 2], r_m1[i], r_m2[i - 1], r_0[i - 1]);
            let g_tr = dir_g_3x3(r_m1[i], r_m1[i + 2], r_m2[i + 1], r_0[i + 1]);
            let g_bl = dir_g_3x3(r_p1[i - 2], r_p1[i], r_0[i - 1], r_p2[i - 1]);
            let g_br = dir_g_3x3(r_p1[i], r_p1[i + 2], r_0[i + 1], r_p2[i + 1]);

            let diag_tl = r_m1[i - 1];
            let diag_tr = r_m1[i + 1];
            let diag_bl = r_p1[i - 1];
            let diag_br = r_p1[i + 1];

            let d_tl = diag_tl - g_tl;
            let d_tr = diag_tr - g_tr;
            let d_bl = diag_bl - g_bl;
            let d_br = diag_br - g_br;

            let grad_nwse = (diag_tl - diag_br).abs() + (g_tl - g_br).abs();
            let grad_nesw = (diag_tr - diag_bl).abs() + (g_tr - g_bl).abs();
            let opp_diff = dir_blend(
                0.5 * (d_tl + d_br),
                0.5 * (d_tr + d_bl),
                grad_nwse,
                grad_nesw,
            );
            let opp = (g + opp_diff).clamp(0.0, 1.0);

            *slot = if row_is_red { [c, g, opp] } else { [opp, g, c] };
        }
    }
}

/// Fast 2x2 Bayer binning for `DngQuality::Fast` (`half_size = 1`):
/// produces one half-width row `hy` (`half_w = w / 2`) directly from Bayer rows `2*hy, 2*hy+1`.
#[inline]
pub fn demosaic_row_half_size(
    bayer: &[u16],
    w: usize,
    h: usize,
    hy: usize,
    cfa: CfaPattern,
    color: &FrameColorParams,
    out_rgb: &mut [[f32; 3]],
) {
    #[cfg(target_arch = "aarch64")]
    {
        // SAFETY: NEON (ASIMD) is mandatory on all AArch64 CPUs (Android arm64-v8a).
        unsafe {
            demosaic_row_half_size_neon(bayer, w, h, hy, cfa, color, out_rgb);
        }
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        demosaic_row_half_size_scalar(bayer, w, h, hy, cfa, color, out_rgb);
    }
}

#[cfg(any(not(target_arch = "aarch64"), test))]
#[inline]
pub(crate) fn demosaic_row_half_size_scalar(
    bayer: &[u16],
    w: usize,
    h: usize,
    hy: usize,
    cfa: CfaPattern,
    color: &FrameColorParams,
    out_rgb: &mut [[f32; 3]],
) {
    let y0 = (hy * 2).min(h.saturating_sub(2) & !1);
    let y1 = (y0 + 1).min(h - 1);
    let half_w = w / 2;
    assert!(out_rgb.len() >= half_w);

    let c0 = cfa.0[0] as usize;
    let c1 = cfa.0[1] as usize;
    let c2 = cfa.0[2] as usize;
    let c3 = cfa.0[3] as usize;

    for (hx, slot) in out_rgb.iter_mut().enumerate().take(half_w) {
        let x0 = hx * 2;
        let x1 = x0 + 1;
        let v0 = norm_bayer(bayer, w, x0, y0, color);
        let v1 = norm_bayer(bayer, w, x1, y0, color);
        let v2 = norm_bayer(bayer, w, x0, y1, color);
        let v3 = norm_bayer(bayer, w, x1, y1, color);

        let mut acc = [0.0f32; 3];
        acc[c0] += v0;
        acc[c1] += v1;
        acc[c2] += v2;
        acc[c3] += v3;
        acc[1] *= 0.5;
        *slot = acc;
    }
    if half_w > 0 && out_rgb.len() > half_w {
        let last = out_rgb[half_w - 1];
        out_rgb[half_w..].fill(last);
    } else if half_w == 0 && !out_rgb.is_empty() && w > 0 {
        let v = norm_bayer(bayer, w, 0, y0, color);
        out_rgb.fill([v, v, v]);
    }
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
unsafe fn demosaic_row_half_size_neon(
    bayer: &[u16],
    w: usize,
    h: usize,
    hy: usize,
    cfa: CfaPattern,
    color: &FrameColorParams,
    out_rgb: &mut [[f32; 3]],
) {
    use std::arch::aarch64::*;

    let y0 = (hy * 2).min(h.saturating_sub(2) & !1);
    let y1 = (y0 + 1).min(h - 1);
    let half_w = w / 2;
    assert!(out_rgb.len() >= half_w && bayer.len() >= (y1 + 1) * w);

    // For edge case where y1 == y0 (odd height last row), fall back to scalar so cell index matches.
    let cell2 = (y1 & 1) << 1;
    let v_b0 = vdupq_n_f32(color.black[0]);
    let v_b1 = vdupq_n_f32(color.black[1]);
    let v_b2 = vdupq_n_f32(color.black[cell2]);
    let v_b3 = vdupq_n_f32(color.black[cell2 | 1]);
    let v_s0 = vdupq_n_f32(color.scale[0]);
    let v_s1 = vdupq_n_f32(color.scale[1]);
    let v_s2 = vdupq_n_f32(color.scale[cell2]);
    let v_s3 = vdupq_n_f32(color.scale[cell2 | 1]);
    let v_zero = vdupq_n_f32(0.0);
    let v_one = vdupq_n_f32(1.0);
    let v_half = vdupq_n_f32(0.5);

    let r0_ptr = bayer.as_ptr().add(y0 * w);
    let r1_ptr = bayer.as_ptr().add(y1 * w);
    let dst_f32 = out_rgb.as_mut_ptr() as *mut f32;

    let mut hx = 0usize;
    while hx + 4 <= half_w {
        let x = hx * 2;
        let q0 = vld2_u16(r0_ptr.add(x));
        let q1 = vld2_u16(r1_ptr.add(x));

        let v0 = vminq_f32(
            vmaxq_f32(
                vmulq_f32(vsubq_f32(vcvtq_f32_u32(vmovl_u16(q0.0)), v_b0), v_s0),
                v_zero,
            ),
            v_one,
        );
        let v1 = vminq_f32(
            vmaxq_f32(
                vmulq_f32(vsubq_f32(vcvtq_f32_u32(vmovl_u16(q0.1)), v_b1), v_s1),
                v_zero,
            ),
            v_one,
        );
        let v2 = vminq_f32(
            vmaxq_f32(
                vmulq_f32(vsubq_f32(vcvtq_f32_u32(vmovl_u16(q1.0)), v_b2), v_s2),
                v_zero,
            ),
            v_one,
        );
        let v3 = vminq_f32(
            vmaxq_f32(
                vmulq_f32(vsubq_f32(vcvtq_f32_u32(vmovl_u16(q1.1)), v_b3), v_s3),
                v_zero,
            ),
            v_one,
        );

        let (r, g, b) = match cfa.0 {
            [0, 1, 1, 2] => (v0, vmulq_f32(vaddq_f32(v1, v2), v_half), v3),
            [1, 0, 2, 1] => (v1, vmulq_f32(vaddq_f32(v0, v3), v_half), v2),
            [1, 2, 0, 1] => (v2, vmulq_f32(vaddq_f32(v0, v3), v_half), v1),
            _ => (v3, vmulq_f32(vaddq_f32(v1, v2), v_half), v0),
        };
        vst3q_f32(dst_f32.add(hx * 3), float32x4x3_t(r, g, b));
        hx += 4;
    }

    let c0 = cfa.0[0] as usize;
    let c1 = cfa.0[1] as usize;
    let c2 = cfa.0[2] as usize;
    let c3 = cfa.0[3] as usize;
    for (i, slot) in out_rgb.iter_mut().enumerate().take(half_w).skip(hx) {
        let x0 = i * 2;
        let x1 = x0 + 1;
        let v0 = norm_bayer(bayer, w, x0, y0, color);
        let v1 = norm_bayer(bayer, w, x1, y0, color);
        let v2 = norm_bayer(bayer, w, x0, y1, color);
        let v3 = norm_bayer(bayer, w, x1, y1, color);
        let mut acc = [0.0f32; 3];
        acc[c0] += v0;
        acc[c1] += v1;
        acc[c2] += v2;
        acc[c3] += v3;
        acc[1] *= 0.5;
        *slot = acc;
    }
    if half_w > 0 && out_rgb.len() > half_w {
        let last = out_rgb[half_w - 1];
        out_rgb[half_w..].fill(last);
    } else if half_w == 0 && !out_rgb.is_empty() && w > 0 {
        let v = norm_bayer(bayer, w, 0, y0, color);
        out_rgb.fill([v, v, v]);
    }
}

/// Optional lens-shading-aware 2x2 Bayer binning for `DngQuality::Fast` and half-res previews.
#[inline]
#[allow(clippy::too_many_arguments)]
pub fn demosaic_row_half_size_shaded(
    bayer: &[u16],
    w: usize,
    h: usize,
    hy: usize,
    cfa: CfaPattern,
    color: &FrameColorParams,
    shading: Option<&LensShadingMap>,
    out_rgb: &mut [[f32; 3]],
) {
    let Some(ls) = shading else {
        demosaic_row_half_size(bayer, w, h, hy, cfa, color, out_rgb);
        return;
    };
    let y0 = (hy * 2).min(h.saturating_sub(2) & !1);
    let y1 = (y0 + 1).min(h - 1);
    let half_w = w / 2;
    assert!(out_rgb.len() >= half_w);

    let cell2 = (y1 & 1) << 1;
    let mut g0_1d = [1.0f32; 64];
    let mut g1_1d = [1.0f32; 64];
    let mut g2_1d = [1.0f32; 64];
    let mut g3_1d = [1.0f32; 64];
    ls.interp_row_1d(y0, 0, 1, &mut g0_1d, &mut g1_1d);
    ls.interp_row_1d(y1, cell2, cell2 | 1, &mut g2_1d, &mut g3_1d);

    let max_u = (ls.map_w - 1) as f32;
    let max_seg = ls.map_w - 2;
    let r0 = &bayer[y0 * w..(y0 + 1) * w];
    let r1 = &bayer[y1 * w..(y1 + 1) * w];
    let b0 = color.black[0];
    let s0 = color.scale[0];
    let b1 = color.black[1];
    let s1 = color.scale[1];
    let b2 = color.black[cell2];
    let s2 = color.scale[cell2];
    let b3 = color.black[cell2 | 1];
    let s3 = color.scale[cell2 | 1];
    let c0 = cfa.0[0] as usize;
    let c1 = cfa.0[1] as usize;
    let c2 = cfa.0[2] as usize;
    let c3 = cfa.0[3] as usize;

    for (hx, slot) in out_rgb.iter_mut().enumerate().take(half_w) {
        let x0 = hx * 2;
        let x1 = x0 + 1;
        let u0_f = (x0 as f32 * ls.u_scale + ls.u_offset).clamp(0.0, max_u);
        let i0 = (u0_f as usize).min(max_seg);
        let du0 = u0_f - i0 as f32;
        let u1_f = (x1 as f32 * ls.u_scale + ls.u_offset).clamp(0.0, max_u);
        let i1 = (u1_f as usize).min(max_seg);
        let du1 = u1_f - i1 as f32;

        let gain0 = g0_1d[i0] + (g0_1d[i0 + 1] - g0_1d[i0]) * du0;
        let gain1 = g1_1d[i1] + (g1_1d[i1 + 1] - g1_1d[i1]) * du1;
        let gain2 = g2_1d[i0] + (g2_1d[i0 + 1] - g2_1d[i0]) * du0;
        let gain3 = g3_1d[i1] + (g3_1d[i1 + 1] - g3_1d[i1]) * du1;

        let v0 = ((r0[x0] as f32 - b0) * (s0 * gain0)).clamp(0.0, 1.0);
        let v1 = ((r0[x1] as f32 - b1) * (s1 * gain1)).clamp(0.0, 1.0);
        let v2 = ((r1[x0] as f32 - b2) * (s2 * gain2)).clamp(0.0, 1.0);
        let v3 = ((r1[x1] as f32 - b3) * (s3 * gain3)).clamp(0.0, 1.0);

        let mut acc = [0.0f32; 3];
        acc[c0] += v0;
        acc[c1] += v1;
        acc[c2] += v2;
        acc[c3] += v3;
        acc[1] *= 0.5;
        *slot = acc;
    }
    if half_w > 0 && out_rgb.len() > half_w {
        let last = out_rgb[half_w - 1];
        out_rgb[half_w..].fill(last);
    } else if half_w == 0 && !out_rgb.is_empty() && w > 0 {
        let v = norm_bayer(bayer, w, 0, y0, color);
        out_rgb.fill([v, v, v]);
    }
}
