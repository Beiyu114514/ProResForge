//! In-place Rayon-parallel + AArch64 NEON YUV-to-YUV `.cube` 3D LUT processor for
//! standard video inputs (MP4 / MOV / MKV / MXF transcoding and preview).
//!
//! Replaces FFmpeg's single-threaded CPU `lut3d` + `split`/`blend` + YUV↔GBRP16 roundtrip
//! with a single zero-allocation L1/L2-resident pass directly over `AVFrame` Y/U/V planes:
//! * Supports `YUV420P` (including `YUVJ420P`), `NV12`, `YUV420P10LE`, `YUV422P10LE`,
//!   and `YUV444P10LE`.
//! * Supports BT.709, BT.601, and BT.2020nc color matrices in both limited (MPEG) and
//!   full (JPEG) ranges.
//! * Shares the process-wide cached [`CubeLut3D`] and compact `[u16; 4]` AArch64 NEON
//!   tetrahedral kernel (`eval_tetrahedral_4_neon`) with the RAW pipeline.

use crate::color::CubeLut3D;
use crate::error::{EngineError, Result};
use crate::grade::{ColorGrade, GradeInputSpace};
use crate::pipeline::YuvPixFmt;
use rayon::prelude::*;
use std::sync::Arc;

/// YUV color matrix selection matching `PrfRsColorSpace` in `prf_dng_rs.h`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoColorSpace {
    Bt709 = 0,
    Bt601 = 1,
    Bt2020 = 2,
}

impl VideoColorSpace {
    pub fn from_i32(v: i32) -> Self {
        match v {
            1 => Self::Bt601,
            2 => Self::Bt2020,
            _ => Self::Bt709,
        }
    }

    #[inline]
    fn kr_kg_kb(self) -> (f32, f32, f32) {
        match self {
            Self::Bt709 => (0.2126, 0.7152, 0.0722),
            Self::Bt601 => (0.299, 0.587, 0.114),
            Self::Bt2020 => (0.2627, 0.6780, 0.0593),
        }
    }
}

/// Precomputed YUV↔RGB scaling constants for a `(VideoColorSpace, bit_depth, full_range)` tuple.
#[derive(Debug, Clone, Copy)]
struct YuvCoeffs {
    // Decode: y_n = (y - y_off) * y_inv; cb_n = (u - c_mid) * c_inv; cr_n = (v - c_mid) * c_inv
    y_off: f32,
    y_inv: f32,
    c_mid: f32,
    c_inv: f32,
    // YUV -> RGB:
    //   r = y_n + rv * cr_n
    //   g = y_n - gu * cb_n - gv * cr_n
    //   b = y_n + bu * cb_n
    rv: f32,
    gu: f32,
    gv: f32,
    bu: f32,
    // RGB -> YUV:
    //   y_n = kr*r + kg*g + kb*b
    //   y_out = clamp(y_off + y_scale * y_n, y_min, y_max)
    //   u_out = clamp(c_mid + cb_scale * (b - y_n), c_min, c_max)
    //   v_out = clamp(c_mid + cr_scale * (r - y_n), c_min, c_max)
    kr: f32,
    kg: f32,
    kb: f32,
    y_scale: f32,
    y_min: f32,
    y_max: f32,
    cb_scale: f32,
    cr_scale: f32,
    c_min: f32,
    c_max: f32,
}

impl YuvCoeffs {
    fn new(cs: VideoColorSpace, ten_bit: bool, full_range: bool) -> Self {
        let (kr, kg, kb) = cs.kr_kg_kb();
        let (y_off, y_scale, y_min, y_max, c_mid, c_span, c_min, c_max) =
            match (ten_bit, full_range) {
                (false, false) => (16.0, 219.0, 16.0, 235.0, 128.0, 224.0, 16.0, 240.0),
                (false, true) => (0.0, 255.0, 0.0, 255.0, 128.0, 255.0, 0.0, 255.0),
                (true, false) => (64.0, 876.0, 64.0, 940.0, 512.0, 896.0, 64.0, 960.0),
                (true, true) => (0.0, 1023.0, 0.0, 1023.0, 512.0, 1023.0, 0.0, 1023.0),
            };
        let rv = 2.0 * (1.0 - kr);
        let bu = 2.0 * (1.0 - kb);
        let gu = 2.0 * kb * (1.0 - kb) / kg;
        let gv = 2.0 * kr * (1.0 - kr) / kg;
        let cb_scale = c_span / (2.0 * (1.0 - kb));
        let cr_scale = c_span / (2.0 * (1.0 - kr));
        Self {
            y_off,
            y_inv: 1.0 / y_scale,
            c_mid,
            c_inv: 1.0 / c_span,
            rv,
            gu,
            gv,
            bu,
            kr,
            kg,
            kb,
            y_scale,
            y_min,
            y_max,
            cb_scale,
            cr_scale,
            c_min,
            c_max,
        }
    }

    #[inline(always)]
    fn yuv_to_rgb(&self, y: f32, u: f32, v: f32) -> [f32; 3] {
        let yn = (y - self.y_off) * self.y_inv;
        let cb = (u - self.c_mid) * self.c_inv;
        let cr = (v - self.c_mid) * self.c_inv;
        let r = (yn + self.rv * cr).clamp(0.0, 1.0);
        let g = (yn - self.gu * cb - self.gv * cr).clamp(0.0, 1.0);
        let b = (yn + self.bu * cb).clamp(0.0, 1.0);
        [r, g, b]
    }

    #[inline(always)]
    fn grade_rgb(&self, lut: &CubeLut3D, intensity: f32, rgb: [f32; 3]) -> [f32; 3] {
        let g = lut.eval_tetrahedral(rgb);
        if intensity >= 0.999 {
            [
                g[0].clamp(0.0, 1.0),
                g[1].clamp(0.0, 1.0),
                g[2].clamp(0.0, 1.0),
            ]
        } else {
            [
                (rgb[0] + (g[0] - rgb[0]) * intensity).clamp(0.0, 1.0),
                (rgb[1] + (g[1] - rgb[1]) * intensity).clamp(0.0, 1.0),
                (rgb[2] + (g[2] - rgb[2]) * intensity).clamp(0.0, 1.0),
            ]
        }
    }

    #[inline(always)]
    fn rgb_to_y(&self, rgb: [f32; 3]) -> (f32, f32) {
        let yn = self.kr * rgb[0] + self.kg * rgb[1] + self.kb * rgb[2];
        let y_out = (self.y_off + self.y_scale * yn).clamp(self.y_min, self.y_max);
        (y_out, yn)
    }

    #[inline(always)]
    fn rgb_to_uv(&self, r: f32, b: f32, yn: f32) -> (f32, f32) {
        let u_out = (self.c_mid + self.cb_scale * (b - yn)).clamp(self.c_min, self.c_max);
        let v_out = (self.c_mid + self.cr_scale * (r - yn)).clamp(self.c_min, self.c_max);
        (u_out, v_out)
    }
}

/// Reusable parallel video `.cube` 3D LUT session (backed by the global LUT cache).
pub struct VideoLutSession {
    lut: Arc<CubeLut3D>,
    intensity: f32,
    pool: Arc<rayon::ThreadPool>,
}

impl VideoLutSession {
    pub fn from_file(path: &str, intensity: f32, threads: usize) -> Result<Self> {
        let lut = CubeLut3D::from_file_cached(path)?;
        Self::new(lut, intensity, threads)
    }

    /// Build a parallel NEON YUV grading session from a `ColorGrade` and optional base `.cube` LUT.
    /// When `grade` is identity, delegates straight to the cached base LUT; otherwise bakes a single
    /// 65^3 composite LUT so primary grading + 3D LUT run in one zero-extra-cost NEON pass.
    pub fn from_grade(
        grade: &ColorGrade,
        base_lut_path: Option<&str>,
        lut_intensity: f32,
        input_space: GradeInputSpace,
        threads: usize,
    ) -> Result<Self> {
        let base_lut = match base_lut_path {
            Some(p) if !p.is_empty() => Some(CubeLut3D::from_file_cached(p)?),
            _ => None,
        };
        if grade.is_identity() {
            let Some(lut) = base_lut else {
                return Err(EngineError::invalid(
                    "Neither color grade nor base LUT was provided",
                ));
            };
            return Self::new(lut, lut_intensity, threads);
        }
        let baked =
            grade.bake_composite_lut(65, input_space, base_lut.as_deref(), lut_intensity)?;
        Self::new(Arc::new(baked), 1.0, threads)
    }

    pub fn new(lut: Arc<CubeLut3D>, intensity: f32, threads: usize) -> Result<Self> {
        let pool = if threads == 0 {
            crate::pipeline::shared_default_pool()?
        } else {
            Arc::new(
                rayon::ThreadPoolBuilder::new()
                    .num_threads(threads.min(32))
                    .build()
                    .map_err(|e| {
                        EngineError::nomem(format!("Failed to build LUT rayon pool: {e}"))
                    })?,
            )
        };
        Ok(Self {
            lut,
            intensity: intensity.clamp(0.0, 1.0),
            pool,
        })
    }

    /// Apply the cached `.cube` 3D LUT in-place onto caller-owned YUV planes.
    #[allow(clippy::too_many_arguments)]
    pub fn apply_yuv_in_place(
        &self,
        pix_fmt: YuvPixFmt,
        width: u32,
        height: u32,
        cs: VideoColorSpace,
        full_range: bool,
        plane_y: &mut [u8],
        stride_y: usize,
        plane_u: &mut [u8],
        stride_u: usize,
        plane_v: &mut [u8],
        stride_v: usize,
    ) -> Result<()> {
        if self.intensity <= 0.0 {
            return Ok(());
        }
        let w = width as usize;
        let h = height as usize;
        if w < 2 || h < 2 || w > 16_384 || h > 16_384 {
            return Err(EngineError::invalid(format!(
                "Invalid video dimensions {w}x{h} for LUT"
            )));
        }

        let cw = match pix_fmt {
            YuvPixFmt::Yuv444p10le => w,
            _ => w.div_ceil(2),
        };
        let ch = match pix_fmt {
            YuvPixFmt::Yuv422p10le | YuvPixFmt::Yuv444p10le => h,
            _ => h.div_ceil(2),
        };
        let (min_sy, min_su, min_sv, need_v, ten_bit) = match pix_fmt {
            YuvPixFmt::Yuv420p => (w, cw, cw, true, false),
            YuvPixFmt::Nv12 => (w, cw * 2, 0, false, false),
            YuvPixFmt::Yuv420p10le => (w * 2, cw * 2, cw * 2, true, true),
            YuvPixFmt::Yuv422p10le => (w * 2, cw * 2, cw * 2, true, true),
            YuvPixFmt::Yuv444p10le => (w * 2, w * 2, w * 2, true, true),
        };
        if stride_y < min_sy || stride_u < min_su || (need_v && stride_v < min_sv) {
            return Err(EngineError::invalid("Video LUT plane stride too small"));
        }
        let need_y = h
            .checked_mul(stride_y)
            .ok_or_else(|| EngineError::invalid("Y plane size overflow"))?;
        let need_u = ch
            .checked_mul(stride_u)
            .ok_or_else(|| EngineError::invalid("U plane size overflow"))?;
        let need_v_bytes = if need_v {
            ch.checked_mul(stride_v)
                .ok_or_else(|| EngineError::invalid("V plane size overflow"))?
        } else {
            0
        };
        if plane_y.len() < need_y
            || plane_u.len() < need_u
            || (need_v && plane_v.len() < need_v_bytes)
        {
            return Err(EngineError::invalid("Video LUT plane buffer too small"));
        }

        let coeffs = YuvCoeffs::new(cs, ten_bit, full_range);
        let lut = self.lut.as_ref();
        let intensity = self.intensity;

        let y_buf = &mut plane_y[..need_y];
        let u_buf = &mut plane_u[..need_u];

        self.pool.install(|| match pix_fmt {
            YuvPixFmt::Yuv420p => {
                let v_buf = &mut plane_v[..need_v_bytes];
                y_buf
                    .par_chunks_mut(stride_y * 2)
                    .zip(u_buf.par_chunks_mut(stride_u))
                    .zip(v_buf.par_chunks_mut(stride_v))
                    .for_each(|((y_pair, u_row), v_row)| {
                        if y_pair.len() >= stride_y * 2 {
                            let (y0, y1) = y_pair.split_at_mut(stride_y);
                            apply_yuv420p_rowpair(
                                &mut y0[..w],
                                &mut y1[..w],
                                &mut u_row[..cw],
                                &mut v_row[..cw],
                                &coeffs,
                                lut,
                                intensity,
                            );
                        } else {
                            apply_yuv420p_singlerow(
                                &mut y_pair[..w],
                                &mut u_row[..cw],
                                &mut v_row[..cw],
                                &coeffs,
                                lut,
                                intensity,
                            );
                        }
                    });
            }
            YuvPixFmt::Nv12 => {
                y_buf
                    .par_chunks_mut(stride_y * 2)
                    .zip(u_buf.par_chunks_mut(stride_u))
                    .for_each(|(y_pair, uv_row)| {
                        if y_pair.len() >= stride_y * 2 {
                            let (y0, y1) = y_pair.split_at_mut(stride_y);
                            apply_nv12_rowpair(
                                &mut y0[..w],
                                &mut y1[..w],
                                &mut uv_row[..cw * 2],
                                &coeffs,
                                lut,
                                intensity,
                            );
                        } else {
                            apply_nv12_singlerow(
                                &mut y_pair[..w],
                                &mut uv_row[..cw * 2],
                                &coeffs,
                                lut,
                                intensity,
                            );
                        }
                    });
            }
            YuvPixFmt::Yuv420p10le => {
                let v_buf = &mut plane_v[..need_v_bytes];
                y_buf
                    .par_chunks_mut(stride_y * 2)
                    .zip(u_buf.par_chunks_mut(stride_u))
                    .zip(v_buf.par_chunks_mut(stride_v))
                    .for_each(|((y_pair, u_row), v_row)| {
                        if y_pair.len() >= stride_y * 2 {
                            let (y0, y1) = y_pair.split_at_mut(stride_y);
                            apply_yuv420p10_rowpair(
                                &mut y0[..w * 2],
                                &mut y1[..w * 2],
                                &mut u_row[..cw * 2],
                                &mut v_row[..cw * 2],
                                &coeffs,
                                lut,
                                intensity,
                            );
                        } else {
                            apply_yuv420p10_singlerow(
                                &mut y_pair[..w * 2],
                                &mut u_row[..cw * 2],
                                &mut v_row[..cw * 2],
                                &coeffs,
                                lut,
                                intensity,
                            );
                        }
                    });
            }
            YuvPixFmt::Yuv422p10le => {
                let v_buf = &mut plane_v[..need_v_bytes];
                y_buf
                    .par_chunks_mut(stride_y)
                    .zip(u_buf.par_chunks_mut(stride_u))
                    .zip(v_buf.par_chunks_mut(stride_v))
                    .for_each(|((y_row, u_row), v_row)| {
                        apply_yuv422p10_row(
                            &mut y_row[..w * 2],
                            &mut u_row[..cw * 2],
                            &mut v_row[..cw * 2],
                            &coeffs,
                            lut,
                            intensity,
                        );
                    });
            }
            YuvPixFmt::Yuv444p10le => {
                let v_buf = &mut plane_v[..need_v_bytes];
                y_buf
                    .par_chunks_mut(stride_y)
                    .zip(u_buf.par_chunks_mut(stride_u))
                    .zip(v_buf.par_chunks_mut(stride_v))
                    .for_each(|((y_row, u_row), v_row)| {
                        apply_yuv444p10_row(
                            &mut y_row[..w * 2],
                            &mut u_row[..w * 2],
                            &mut v_row[..w * 2],
                            &coeffs,
                            lut,
                            intensity,
                        );
                    });
            }
        });

        Ok(())
    }
}

#[inline(always)]
fn read_u16le(buf: &[u8], idx: usize) -> f32 {
    u16::from_le_bytes([buf[idx * 2], buf[idx * 2 + 1]]) as f32
}

#[inline(always)]
fn write_u16le(buf: &mut [u8], idx: usize, v: f32) {
    let b = (v + 0.5) as u16;
    let le = b.to_le_bytes();
    buf[idx * 2] = le[0];
    buf[idx * 2 + 1] = le[1];
}

// ---------------------------------------------------------------------------
// Scalar implementations (used on non-aarch64, edge tails, and NEON parity tests)
// ---------------------------------------------------------------------------

#[inline]
fn apply_yuv420p_rowpair_scalar(
    y0: &mut [u8],
    y1: &mut [u8],
    u: &mut [u8],
    v: &mut [u8],
    c: &YuvCoeffs,
    lut: &CubeLut3D,
    intensity: f32,
) {
    let w = y0.len();
    let pairs = w / 2;
    for cx in 0..pairs {
        let x0 = cx * 2;
        let x1 = x0 + 1;
        let uf = u[cx] as f32;
        let vf = v[cx] as f32;
        let g00 = c.grade_rgb(lut, intensity, c.yuv_to_rgb(y0[x0] as f32, uf, vf));
        let g01 = c.grade_rgb(lut, intensity, c.yuv_to_rgb(y0[x1] as f32, uf, vf));
        let g10 = c.grade_rgb(lut, intensity, c.yuv_to_rgb(y1[x0] as f32, uf, vf));
        let g11 = c.grade_rgb(lut, intensity, c.yuv_to_rgb(y1[x1] as f32, uf, vf));
        let (yo00, yn00) = c.rgb_to_y(g00);
        let (yo01, yn01) = c.rgb_to_y(g01);
        let (yo10, yn10) = c.rgb_to_y(g10);
        let (yo11, yn11) = c.rgb_to_y(g11);
        y0[x0] = (yo00 + 0.5) as u8;
        y0[x1] = (yo01 + 0.5) as u8;
        y1[x0] = (yo10 + 0.5) as u8;
        y1[x1] = (yo11 + 0.5) as u8;
        let r_avg = (g00[0] + g01[0] + g10[0] + g11[0]) * 0.25;
        let b_avg = (g00[2] + g01[2] + g10[2] + g11[2]) * 0.25;
        let y_avg = (yn00 + yn01 + yn10 + yn11) * 0.25;
        let (uo, vo) = c.rgb_to_uv(r_avg, b_avg, y_avg);
        u[cx] = (uo + 0.5) as u8;
        v[cx] = (vo + 0.5) as u8;
    }
    if w & 1 != 0 {
        let x0 = pairs * 2;
        let uf = u[pairs] as f32;
        let vf = v[pairs] as f32;
        let g0 = c.grade_rgb(lut, intensity, c.yuv_to_rgb(y0[x0] as f32, uf, vf));
        let g1 = c.grade_rgb(lut, intensity, c.yuv_to_rgb(y1[x0] as f32, uf, vf));
        let (yo0, yn0) = c.rgb_to_y(g0);
        let (yo1, yn1) = c.rgb_to_y(g1);
        y0[x0] = (yo0 + 0.5) as u8;
        y1[x0] = (yo1 + 0.5) as u8;
        let (uo, vo) = c.rgb_to_uv(
            (g0[0] + g1[0]) * 0.5,
            (g0[2] + g1[2]) * 0.5,
            (yn0 + yn1) * 0.5,
        );
        u[pairs] = (uo + 0.5) as u8;
        v[pairs] = (vo + 0.5) as u8;
    }
}

fn apply_yuv420p_singlerow(
    y0: &mut [u8],
    u: &mut [u8],
    v: &mut [u8],
    c: &YuvCoeffs,
    lut: &CubeLut3D,
    intensity: f32,
) {
    let w = y0.len();
    for cx in 0..u.len() {
        let x0 = cx * 2;
        let x1 = (x0 + 1).min(w - 1);
        let uf = u[cx] as f32;
        let vf = v[cx] as f32;
        let g0 = c.grade_rgb(lut, intensity, c.yuv_to_rgb(y0[x0] as f32, uf, vf));
        let g1 = c.grade_rgb(lut, intensity, c.yuv_to_rgb(y0[x1] as f32, uf, vf));
        let (yo0, yn0) = c.rgb_to_y(g0);
        let (yo1, yn1) = c.rgb_to_y(g1);
        y0[x0] = (yo0 + 0.5) as u8;
        if x1 != x0 {
            y0[x1] = (yo1 + 0.5) as u8;
        }
        let (uo, vo) = c.rgb_to_uv(
            (g0[0] + g1[0]) * 0.5,
            (g0[2] + g1[2]) * 0.5,
            (yn0 + yn1) * 0.5,
        );
        u[cx] = (uo + 0.5) as u8;
        v[cx] = (vo + 0.5) as u8;
    }
}

#[inline]
fn apply_nv12_rowpair_scalar(
    y0: &mut [u8],
    y1: &mut [u8],
    uv: &mut [u8],
    c: &YuvCoeffs,
    lut: &CubeLut3D,
    intensity: f32,
) {
    let w = y0.len();
    let pairs = w / 2;
    for cx in 0..pairs {
        let x0 = cx * 2;
        let x1 = x0 + 1;
        let uf = uv[cx * 2] as f32;
        let vf = uv[cx * 2 + 1] as f32;
        let g00 = c.grade_rgb(lut, intensity, c.yuv_to_rgb(y0[x0] as f32, uf, vf));
        let g01 = c.grade_rgb(lut, intensity, c.yuv_to_rgb(y0[x1] as f32, uf, vf));
        let g10 = c.grade_rgb(lut, intensity, c.yuv_to_rgb(y1[x0] as f32, uf, vf));
        let g11 = c.grade_rgb(lut, intensity, c.yuv_to_rgb(y1[x1] as f32, uf, vf));
        let (yo00, yn00) = c.rgb_to_y(g00);
        let (yo01, yn01) = c.rgb_to_y(g01);
        let (yo10, yn10) = c.rgb_to_y(g10);
        let (yo11, yn11) = c.rgb_to_y(g11);
        y0[x0] = (yo00 + 0.5) as u8;
        y0[x1] = (yo01 + 0.5) as u8;
        y1[x0] = (yo10 + 0.5) as u8;
        y1[x1] = (yo11 + 0.5) as u8;
        let r_avg = (g00[0] + g01[0] + g10[0] + g11[0]) * 0.25;
        let b_avg = (g00[2] + g01[2] + g10[2] + g11[2]) * 0.25;
        let y_avg = (yn00 + yn01 + yn10 + yn11) * 0.25;
        let (uo, vo) = c.rgb_to_uv(r_avg, b_avg, y_avg);
        uv[cx * 2] = (uo + 0.5) as u8;
        uv[cx * 2 + 1] = (vo + 0.5) as u8;
    }
    if w & 1 != 0 {
        let x0 = pairs * 2;
        let uf = uv[pairs * 2] as f32;
        let vf = uv[pairs * 2 + 1] as f32;
        let g0 = c.grade_rgb(lut, intensity, c.yuv_to_rgb(y0[x0] as f32, uf, vf));
        let g1 = c.grade_rgb(lut, intensity, c.yuv_to_rgb(y1[x0] as f32, uf, vf));
        let (yo0, yn0) = c.rgb_to_y(g0);
        let (yo1, yn1) = c.rgb_to_y(g1);
        y0[x0] = (yo0 + 0.5) as u8;
        y1[x0] = (yo1 + 0.5) as u8;
        let (uo, vo) = c.rgb_to_uv(
            (g0[0] + g1[0]) * 0.5,
            (g0[2] + g1[2]) * 0.5,
            (yn0 + yn1) * 0.5,
        );
        uv[pairs * 2] = (uo + 0.5) as u8;
        uv[pairs * 2 + 1] = (vo + 0.5) as u8;
    }
}

fn apply_nv12_singlerow(
    y0: &mut [u8],
    uv: &mut [u8],
    c: &YuvCoeffs,
    lut: &CubeLut3D,
    intensity: f32,
) {
    let w = y0.len();
    let cw = uv.len() / 2;
    for cx in 0..cw {
        let x0 = cx * 2;
        let x1 = (x0 + 1).min(w - 1);
        let uf = uv[cx * 2] as f32;
        let vf = uv[cx * 2 + 1] as f32;
        let g0 = c.grade_rgb(lut, intensity, c.yuv_to_rgb(y0[x0] as f32, uf, vf));
        let g1 = c.grade_rgb(lut, intensity, c.yuv_to_rgb(y0[x1] as f32, uf, vf));
        let (yo0, yn0) = c.rgb_to_y(g0);
        let (yo1, yn1) = c.rgb_to_y(g1);
        y0[x0] = (yo0 + 0.5) as u8;
        if x1 != x0 {
            y0[x1] = (yo1 + 0.5) as u8;
        }
        let (uo, vo) = c.rgb_to_uv(
            (g0[0] + g1[0]) * 0.5,
            (g0[2] + g1[2]) * 0.5,
            (yn0 + yn1) * 0.5,
        );
        uv[cx * 2] = (uo + 0.5) as u8;
        uv[cx * 2 + 1] = (vo + 0.5) as u8;
    }
}

#[inline]
fn apply_yuv420p10_rowpair_scalar(
    y0: &mut [u8],
    y1: &mut [u8],
    u: &mut [u8],
    v: &mut [u8],
    c: &YuvCoeffs,
    lut: &CubeLut3D,
    intensity: f32,
) {
    let w = y0.len() / 2;
    let pairs = w / 2;
    for cx in 0..pairs {
        let x0 = cx * 2;
        let x1 = x0 + 1;
        let uf = read_u16le(u, cx);
        let vf = read_u16le(v, cx);
        let g00 = c.grade_rgb(lut, intensity, c.yuv_to_rgb(read_u16le(y0, x0), uf, vf));
        let g01 = c.grade_rgb(lut, intensity, c.yuv_to_rgb(read_u16le(y0, x1), uf, vf));
        let g10 = c.grade_rgb(lut, intensity, c.yuv_to_rgb(read_u16le(y1, x0), uf, vf));
        let g11 = c.grade_rgb(lut, intensity, c.yuv_to_rgb(read_u16le(y1, x1), uf, vf));
        let (yo00, yn00) = c.rgb_to_y(g00);
        let (yo01, yn01) = c.rgb_to_y(g01);
        let (yo10, yn10) = c.rgb_to_y(g10);
        let (yo11, yn11) = c.rgb_to_y(g11);
        write_u16le(y0, x0, yo00);
        write_u16le(y0, x1, yo01);
        write_u16le(y1, x0, yo10);
        write_u16le(y1, x1, yo11);
        let r_avg = (g00[0] + g01[0] + g10[0] + g11[0]) * 0.25;
        let b_avg = (g00[2] + g01[2] + g10[2] + g11[2]) * 0.25;
        let y_avg = (yn00 + yn01 + yn10 + yn11) * 0.25;
        let (uo, vo) = c.rgb_to_uv(r_avg, b_avg, y_avg);
        write_u16le(u, cx, uo);
        write_u16le(v, cx, vo);
    }
    if w & 1 != 0 {
        let x0 = pairs * 2;
        let uf = read_u16le(u, pairs);
        let vf = read_u16le(v, pairs);
        let g0 = c.grade_rgb(lut, intensity, c.yuv_to_rgb(read_u16le(y0, x0), uf, vf));
        let g1 = c.grade_rgb(lut, intensity, c.yuv_to_rgb(read_u16le(y1, x0), uf, vf));
        let (yo0, yn0) = c.rgb_to_y(g0);
        let (yo1, yn1) = c.rgb_to_y(g1);
        write_u16le(y0, x0, yo0);
        write_u16le(y1, x0, yo1);
        let (uo, vo) = c.rgb_to_uv(
            (g0[0] + g1[0]) * 0.5,
            (g0[2] + g1[2]) * 0.5,
            (yn0 + yn1) * 0.5,
        );
        write_u16le(u, pairs, uo);
        write_u16le(v, pairs, vo);
    }
}

fn apply_yuv420p10_singlerow(
    y0: &mut [u8],
    u: &mut [u8],
    v: &mut [u8],
    c: &YuvCoeffs,
    lut: &CubeLut3D,
    intensity: f32,
) {
    let w = y0.len() / 2;
    let cw = u.len() / 2;
    for cx in 0..cw {
        let x0 = cx * 2;
        let x1 = (x0 + 1).min(w - 1);
        let uf = read_u16le(u, cx);
        let vf = read_u16le(v, cx);
        let g0 = c.grade_rgb(lut, intensity, c.yuv_to_rgb(read_u16le(y0, x0), uf, vf));
        let g1 = c.grade_rgb(lut, intensity, c.yuv_to_rgb(read_u16le(y0, x1), uf, vf));
        let (yo0, yn0) = c.rgb_to_y(g0);
        let (yo1, yn1) = c.rgb_to_y(g1);
        write_u16le(y0, x0, yo0);
        if x1 != x0 {
            write_u16le(y0, x1, yo1);
        }
        let (uo, vo) = c.rgb_to_uv(
            (g0[0] + g1[0]) * 0.5,
            (g0[2] + g1[2]) * 0.5,
            (yn0 + yn1) * 0.5,
        );
        write_u16le(u, cx, uo);
        write_u16le(v, cx, vo);
    }
}

#[inline]
fn apply_yuv422p10_row_scalar(
    y: &mut [u8],
    u: &mut [u8],
    v: &mut [u8],
    c: &YuvCoeffs,
    lut: &CubeLut3D,
    intensity: f32,
) {
    let w = y.len() / 2;
    let pairs = w / 2;
    for cx in 0..pairs {
        let x0 = cx * 2;
        let x1 = x0 + 1;
        let uf = read_u16le(u, cx);
        let vf = read_u16le(v, cx);
        let g0 = c.grade_rgb(lut, intensity, c.yuv_to_rgb(read_u16le(y, x0), uf, vf));
        let g1 = c.grade_rgb(lut, intensity, c.yuv_to_rgb(read_u16le(y, x1), uf, vf));
        let (yo0, yn0) = c.rgb_to_y(g0);
        let (yo1, yn1) = c.rgb_to_y(g1);
        write_u16le(y, x0, yo0);
        write_u16le(y, x1, yo1);
        let (uo, vo) = c.rgb_to_uv(
            (g0[0] + g1[0]) * 0.5,
            (g0[2] + g1[2]) * 0.5,
            (yn0 + yn1) * 0.5,
        );
        write_u16le(u, cx, uo);
        write_u16le(v, cx, vo);
    }
    if w & 1 != 0 {
        let x0 = pairs * 2;
        let uf = read_u16le(u, pairs);
        let vf = read_u16le(v, pairs);
        let g0 = c.grade_rgb(lut, intensity, c.yuv_to_rgb(read_u16le(y, x0), uf, vf));
        let (yo0, yn0) = c.rgb_to_y(g0);
        write_u16le(y, x0, yo0);
        let (uo, vo) = c.rgb_to_uv(g0[0], g0[2], yn0);
        write_u16le(u, pairs, uo);
        write_u16le(v, pairs, vo);
    }
}

#[inline]
fn apply_yuv444p10_row_scalar(
    y: &mut [u8],
    u: &mut [u8],
    v: &mut [u8],
    c: &YuvCoeffs,
    lut: &CubeLut3D,
    intensity: f32,
) {
    let w = y.len() / 2;
    for x in 0..w {
        let g = c.grade_rgb(
            lut,
            intensity,
            c.yuv_to_rgb(read_u16le(y, x), read_u16le(u, x), read_u16le(v, x)),
        );
        let (yo, yn) = c.rgb_to_y(g);
        let (uo, vo) = c.rgb_to_uv(g[0], g[2], yn);
        write_u16le(y, x, yo);
        write_u16le(u, x, uo);
        write_u16le(v, x, vo);
    }
}

// ---------------------------------------------------------------------------
// Dispatch wrappers (AArch64 NEON 8-pixel SIMD vs portable scalar)
// ---------------------------------------------------------------------------

#[inline]
fn apply_yuv420p_rowpair(
    y0: &mut [u8],
    y1: &mut [u8],
    u: &mut [u8],
    v: &mut [u8],
    c: &YuvCoeffs,
    lut: &CubeLut3D,
    intensity: f32,
) {
    #[cfg(target_arch = "aarch64")]
    unsafe {
        apply_yuv420p_rowpair_neon(y0, y1, u, v, c, lut, intensity);
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        apply_yuv420p_rowpair_scalar(y0, y1, u, v, c, lut, intensity);
    }
}

#[inline]
fn apply_nv12_rowpair(
    y0: &mut [u8],
    y1: &mut [u8],
    uv: &mut [u8],
    c: &YuvCoeffs,
    lut: &CubeLut3D,
    intensity: f32,
) {
    #[cfg(target_arch = "aarch64")]
    unsafe {
        apply_nv12_rowpair_neon(y0, y1, uv, c, lut, intensity);
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        apply_nv12_rowpair_scalar(y0, y1, uv, c, lut, intensity);
    }
}

#[inline]
fn apply_yuv420p10_rowpair(
    y0: &mut [u8],
    y1: &mut [u8],
    u: &mut [u8],
    v: &mut [u8],
    c: &YuvCoeffs,
    lut: &CubeLut3D,
    intensity: f32,
) {
    #[cfg(target_arch = "aarch64")]
    unsafe {
        apply_yuv420p10_rowpair_neon(y0, y1, u, v, c, lut, intensity);
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        apply_yuv420p10_rowpair_scalar(y0, y1, u, v, c, lut, intensity);
    }
}

#[inline]
fn apply_yuv422p10_row(
    y: &mut [u8],
    u: &mut [u8],
    v: &mut [u8],
    c: &YuvCoeffs,
    lut: &CubeLut3D,
    intensity: f32,
) {
    #[cfg(target_arch = "aarch64")]
    unsafe {
        apply_yuv422p10_row_neon(y, u, v, c, lut, intensity);
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        apply_yuv422p10_row_scalar(y, u, v, c, lut, intensity);
    }
}

#[inline]
fn apply_yuv444p10_row(
    y: &mut [u8],
    u: &mut [u8],
    v: &mut [u8],
    c: &YuvCoeffs,
    lut: &CubeLut3D,
    intensity: f32,
) {
    #[cfg(target_arch = "aarch64")]
    unsafe {
        apply_yuv444p10_row_neon(y, u, v, c, lut, intensity);
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        apply_yuv444p10_row_scalar(y, u, v, c, lut, intensity);
    }
}

// ---------------------------------------------------------------------------
// AArch64 NEON 8-pixel SIMD kernels
// ---------------------------------------------------------------------------

#[cfg(target_arch = "aarch64")]
mod neon {
    use super::*;
    use std::arch::aarch64::*;

    #[target_feature(enable = "neon")]
    #[inline]
    unsafe fn grade_4_yuv(
        y_f: float32x4_t,
        cb_n: float32x4_t,
        cr_n: float32x4_t,
        c: &YuvCoeffs,
        lut: &CubeLut3D,
        intensity: f32,
    ) -> (float32x4_t, float32x4_t, float32x4_t, float32x4_t) {
        let v_zero = vdupq_n_f32(0.0);
        let v_one = vdupq_n_f32(1.0);
        let yn = vmulq_f32(vsubq_f32(y_f, vdupq_n_f32(c.y_off)), vdupq_n_f32(c.y_inv));
        let r = vminq_f32(
            vmaxq_f32(vfmaq_f32(yn, vdupq_n_f32(c.rv), cr_n), v_zero),
            v_one,
        );
        let g = vminq_f32(
            vmaxq_f32(
                vfmsq_f32(
                    vfmsq_f32(yn, vdupq_n_f32(c.gu), cb_n),
                    vdupq_n_f32(c.gv),
                    cr_n,
                ),
                v_zero,
            ),
            v_one,
        );
        let b = vminq_f32(
            vmaxq_f32(vfmaq_f32(yn, vdupq_n_f32(c.bu), cb_n), v_zero),
            v_one,
        );

        let (gr, gg, gb) = lut.eval_tetrahedral_4_neon(r, g, b, intensity);
        let yn_out = vfmaq_f32(
            vfmaq_f32(vmulq_f32(vdupq_n_f32(c.kr), gr), vdupq_n_f32(c.kg), gg),
            vdupq_n_f32(c.kb),
            gb,
        );
        let y_out = vminq_f32(
            vmaxq_f32(
                vfmaq_f32(vdupq_n_f32(c.y_off), vdupq_n_f32(c.y_scale), yn_out),
                vdupq_n_f32(c.y_min),
            ),
            vdupq_n_f32(c.y_max),
        );
        (y_out, gr, gb, yn_out)
    }

    #[target_feature(enable = "neon")]
    #[inline]
    unsafe fn load_u8x8_to_f32x4x2(p: *const u8) -> (float32x4_t, float32x4_t) {
        let u16_8 = vmovl_u8(vld1_u8(p));
        let lo = vcvtq_f32_u32(vmovl_u16(vget_low_u16(u16_8)));
        let hi = vcvtq_f32_u32(vmovl_high_u16(u16_8));
        (lo, hi)
    }

    #[target_feature(enable = "neon")]
    #[inline]
    unsafe fn load_u16x8_to_f32x4x2(p: *const u8) -> (float32x4_t, float32x4_t) {
        let u16_8 = vreinterpretq_u16_u8(vld1q_u8(p));
        let lo = vcvtq_f32_u32(vmovl_u16(vget_low_u16(u16_8)));
        let hi = vcvtq_f32_u32(vmovl_high_u16(u16_8));
        (lo, hi)
    }

    #[target_feature(enable = "neon")]
    #[inline]
    unsafe fn store_f32x4x2_to_u8x8(p: *mut u8, lo: float32x4_t, hi: float32x4_t) {
        let v_05 = vdupq_n_f32(0.5);
        let u16_8 = vcombine_u16(
            vqmovn_u32(vcvtq_u32_f32(vaddq_f32(lo, v_05))),
            vqmovn_u32(vcvtq_u32_f32(vaddq_f32(hi, v_05))),
        );
        vst1_u8(p, vqmovn_u16(u16_8));
    }

    #[target_feature(enable = "neon")]
    #[inline]
    unsafe fn store_f32x4x2_to_u16x8(p: *mut u8, lo: float32x4_t, hi: float32x4_t) {
        let v_05 = vdupq_n_f32(0.5);
        let u16_8 = vcombine_u16(
            vqmovn_u32(vcvtq_u32_f32(vaddq_f32(lo, v_05))),
            vqmovn_u32(vcvtq_u32_f32(vaddq_f32(hi, v_05))),
        );
        vst1q_u8(p, vreinterpretq_u8_u16(u16_8));
    }

    #[target_feature(enable = "neon")]
    #[inline]
    unsafe fn f32x4_to_u16x4(v: float32x4_t) -> uint16x4_t {
        vqmovn_u32(vcvtq_u32_f32(vaddq_f32(v, vdupq_n_f32(0.5))))
    }

    #[allow(clippy::too_many_arguments)]
    #[target_feature(enable = "neon")]
    #[inline]
    unsafe fn chroma4_from_block(
        r00: float32x4_t,
        r01: float32x4_t,
        r10: float32x4_t,
        r11: float32x4_t,
        b00: float32x4_t,
        b01: float32x4_t,
        b10: float32x4_t,
        b11: float32x4_t,
        y00: float32x4_t,
        y01: float32x4_t,
        y10: float32x4_t,
        y11: float32x4_t,
        c: &YuvCoeffs,
    ) -> (float32x4_t, float32x4_t) {
        let r_avg = vmulq_f32(
            vpaddq_f32(vaddq_f32(r00, r10), vaddq_f32(r01, r11)),
            vdupq_n_f32(0.25),
        );
        let b_avg = vmulq_f32(
            vpaddq_f32(vaddq_f32(b00, b10), vaddq_f32(b01, b11)),
            vdupq_n_f32(0.25),
        );
        let y_avg = vmulq_f32(
            vpaddq_f32(vaddq_f32(y00, y10), vaddq_f32(y01, y11)),
            vdupq_n_f32(0.25),
        );
        let v_mid = vdupq_n_f32(c.c_mid);
        let v_cmin = vdupq_n_f32(c.c_min);
        let v_cmax = vdupq_n_f32(c.c_max);
        let u_out = vminq_f32(
            vmaxq_f32(
                vfmaq_f32(v_mid, vsubq_f32(b_avg, y_avg), vdupq_n_f32(c.cb_scale)),
                v_cmin,
            ),
            v_cmax,
        );
        let v_out = vminq_f32(
            vmaxq_f32(
                vfmaq_f32(v_mid, vsubq_f32(r_avg, y_avg), vdupq_n_f32(c.cr_scale)),
                v_cmin,
            ),
            v_cmax,
        );
        (u_out, v_out)
    }

    #[target_feature(enable = "neon")]
    pub(super) unsafe fn apply_yuv420p_rowpair_neon(
        y0: &mut [u8],
        y1: &mut [u8],
        u: &mut [u8],
        v: &mut [u8],
        c: &YuvCoeffs,
        lut: &CubeLut3D,
        intensity: f32,
    ) {
        let w = y0.len();
        let pairs = w / 2;
        let v_mid = vdupq_n_f32(c.c_mid);
        let v_cinv = vdupq_n_f32(c.c_inv);

        let mut cx = 0usize;
        while cx + 4 <= pairs {
            let x = cx * 2;
            let (y0_lo, y0_hi) = load_u8x8_to_f32x4x2(y0.as_ptr().add(x));
            let (y1_lo, y1_hi) = load_u8x8_to_f32x4x2(y1.as_ptr().add(x));

            let u4 = vcvtq_f32_u32(vmovl_u16(vget_low_u16(vmovl_u8(vld1_u8(
                [u[cx], u[cx + 1], u[cx + 2], u[cx + 3], 0, 0, 0, 0].as_ptr(),
            )))));
            let v4 = vcvtq_f32_u32(vmovl_u16(vget_low_u16(vmovl_u8(vld1_u8(
                [v[cx], v[cx + 1], v[cx + 2], v[cx + 3], 0, 0, 0, 0].as_ptr(),
            )))));
            let cb = vmulq_f32(vsubq_f32(u4, v_mid), v_cinv);
            let cr = vmulq_f32(vsubq_f32(v4, v_mid), v_cinv);
            let cb_lo = vzip1q_f32(cb, cb);
            let cb_hi = vzip2q_f32(cb, cb);
            let cr_lo = vzip1q_f32(cr, cr);
            let cr_hi = vzip2q_f32(cr, cr);

            let (yo00, r00, b00, yn00) = grade_4_yuv(y0_lo, cb_lo, cr_lo, c, lut, intensity);
            let (yo01, r01, b01, yn01) = grade_4_yuv(y0_hi, cb_hi, cr_hi, c, lut, intensity);
            let (yo10, r10, b10, yn10) = grade_4_yuv(y1_lo, cb_lo, cr_lo, c, lut, intensity);
            let (yo11, r11, b11, yn11) = grade_4_yuv(y1_hi, cb_hi, cr_hi, c, lut, intensity);

            store_f32x4x2_to_u8x8(y0.as_mut_ptr().add(x), yo00, yo01);
            store_f32x4x2_to_u8x8(y1.as_mut_ptr().add(x), yo10, yo11);

            let (u_out, v_out) = chroma4_from_block(
                r00, r01, r10, r11, b00, b01, b10, b11, yn00, yn01, yn10, yn11, c,
            );
            let uv_packed = vqmovn_u16(vcombine_u16(f32x4_to_u16x4(u_out), f32x4_to_u16x4(v_out)));
            let mut tmp = [0u8; 8];
            vst1_u8(tmp.as_mut_ptr(), uv_packed);
            u[cx..cx + 4].copy_from_slice(&tmp[0..4]);
            v[cx..cx + 4].copy_from_slice(&tmp[4..8]);

            cx += 4;
        }
        if cx * 2 < w {
            let x = cx * 2;
            apply_yuv420p_rowpair_scalar(
                &mut y0[x..],
                &mut y1[x..],
                &mut u[cx..],
                &mut v[cx..],
                c,
                lut,
                intensity,
            );
        }
    }

    #[target_feature(enable = "neon")]
    pub(super) unsafe fn apply_nv12_rowpair_neon(
        y0: &mut [u8],
        y1: &mut [u8],
        uv: &mut [u8],
        c: &YuvCoeffs,
        lut: &CubeLut3D,
        intensity: f32,
    ) {
        let w = y0.len();
        let pairs = w / 2;
        let v_mid = vdupq_n_f32(c.c_mid);
        let v_cinv = vdupq_n_f32(c.c_inv);

        let mut cx = 0usize;
        while cx + 4 <= pairs {
            let x = cx * 2;
            let (y0_lo, y0_hi) = load_u8x8_to_f32x4x2(y0.as_ptr().add(x));
            let (y1_lo, y1_hi) = load_u8x8_to_f32x4x2(y1.as_ptr().add(x));

            let uv8 = vld1_u8(uv.as_ptr().add(x));
            let deint = vuzp_u8(uv8, uv8);
            let u4 = vcvtq_f32_u32(vmovl_u16(vget_low_u16(vmovl_u8(deint.0))));
            let v4 = vcvtq_f32_u32(vmovl_u16(vget_low_u16(vmovl_u8(deint.1))));
            let cb = vmulq_f32(vsubq_f32(u4, v_mid), v_cinv);
            let cr = vmulq_f32(vsubq_f32(v4, v_mid), v_cinv);
            let cb_lo = vzip1q_f32(cb, cb);
            let cb_hi = vzip2q_f32(cb, cb);
            let cr_lo = vzip1q_f32(cr, cr);
            let cr_hi = vzip2q_f32(cr, cr);

            let (yo00, r00, b00, yn00) = grade_4_yuv(y0_lo, cb_lo, cr_lo, c, lut, intensity);
            let (yo01, r01, b01, yn01) = grade_4_yuv(y0_hi, cb_hi, cr_hi, c, lut, intensity);
            let (yo10, r10, b10, yn10) = grade_4_yuv(y1_lo, cb_lo, cr_lo, c, lut, intensity);
            let (yo11, r11, b11, yn11) = grade_4_yuv(y1_hi, cb_hi, cr_hi, c, lut, intensity);

            store_f32x4x2_to_u8x8(y0.as_mut_ptr().add(x), yo00, yo01);
            store_f32x4x2_to_u8x8(y1.as_mut_ptr().add(x), yo10, yo11);

            let (u_out, v_out) = chroma4_from_block(
                r00, r01, r10, r11, b00, b01, b10, b11, yn00, yn01, yn10, yn11, c,
            );
            let u8_lo = vqmovn_u16(vcombine_u16(f32x4_to_u16x4(u_out), vdup_n_u16(0)));
            let v8_lo = vqmovn_u16(vcombine_u16(f32x4_to_u16x4(v_out), vdup_n_u16(0)));
            let zipped = vzip1_u8(u8_lo, v8_lo);
            vst1_u8(uv.as_mut_ptr().add(x), zipped);

            cx += 4;
        }
        if cx * 2 < w {
            let x = cx * 2;
            apply_nv12_rowpair_scalar(&mut y0[x..], &mut y1[x..], &mut uv[x..], c, lut, intensity);
        }
    }

    #[target_feature(enable = "neon")]
    pub(super) unsafe fn apply_yuv420p10_rowpair_neon(
        y0: &mut [u8],
        y1: &mut [u8],
        u: &mut [u8],
        v: &mut [u8],
        c: &YuvCoeffs,
        lut: &CubeLut3D,
        intensity: f32,
    ) {
        let w = y0.len() / 2;
        let pairs = w / 2;
        let v_mid = vdupq_n_f32(c.c_mid);
        let v_cinv = vdupq_n_f32(c.c_inv);

        let mut cx = 0usize;
        while cx + 4 <= pairs {
            let x = cx * 2;
            let (y0_lo, y0_hi) = load_u16x8_to_f32x4x2(y0.as_ptr().add(x * 2));
            let (y1_lo, y1_hi) = load_u16x8_to_f32x4x2(y1.as_ptr().add(x * 2));

            let u4 = vcvtq_f32_u32(vmovl_u16(vreinterpret_u16_u8(vld1_u8(
                u.as_ptr().add(cx * 2),
            ))));
            let v4 = vcvtq_f32_u32(vmovl_u16(vreinterpret_u16_u8(vld1_u8(
                v.as_ptr().add(cx * 2),
            ))));
            let cb = vmulq_f32(vsubq_f32(u4, v_mid), v_cinv);
            let cr = vmulq_f32(vsubq_f32(v4, v_mid), v_cinv);
            let cb_lo = vzip1q_f32(cb, cb);
            let cb_hi = vzip2q_f32(cb, cb);
            let cr_lo = vzip1q_f32(cr, cr);
            let cr_hi = vzip2q_f32(cr, cr);

            let (yo00, r00, b00, yn00) = grade_4_yuv(y0_lo, cb_lo, cr_lo, c, lut, intensity);
            let (yo01, r01, b01, yn01) = grade_4_yuv(y0_hi, cb_hi, cr_hi, c, lut, intensity);
            let (yo10, r10, b10, yn10) = grade_4_yuv(y1_lo, cb_lo, cr_lo, c, lut, intensity);
            let (yo11, r11, b11, yn11) = grade_4_yuv(y1_hi, cb_hi, cr_hi, c, lut, intensity);

            store_f32x4x2_to_u16x8(y0.as_mut_ptr().add(x * 2), yo00, yo01);
            store_f32x4x2_to_u16x8(y1.as_mut_ptr().add(x * 2), yo10, yo11);

            let (u_out, v_out) = chroma4_from_block(
                r00, r01, r10, r11, b00, b01, b10, b11, yn00, yn01, yn10, yn11, c,
            );
            vst1_u8(
                u.as_mut_ptr().add(cx * 2),
                vreinterpret_u8_u16(f32x4_to_u16x4(u_out)),
            );
            vst1_u8(
                v.as_mut_ptr().add(cx * 2),
                vreinterpret_u8_u16(f32x4_to_u16x4(v_out)),
            );

            cx += 4;
        }
        if cx * 2 < w {
            let x = cx * 2;
            apply_yuv420p10_rowpair_scalar(
                &mut y0[x * 2..],
                &mut y1[x * 2..],
                &mut u[cx * 2..],
                &mut v[cx * 2..],
                c,
                lut,
                intensity,
            );
        }
    }

    #[target_feature(enable = "neon")]
    pub(super) unsafe fn apply_yuv422p10_row_neon(
        y: &mut [u8],
        u: &mut [u8],
        v: &mut [u8],
        c: &YuvCoeffs,
        lut: &CubeLut3D,
        intensity: f32,
    ) {
        let w = y.len() / 2;
        let pairs = w / 2;
        let v_mid = vdupq_n_f32(c.c_mid);
        let v_cinv = vdupq_n_f32(c.c_inv);
        let v_half = vdupq_n_f32(0.5);
        let v_cmin = vdupq_n_f32(c.c_min);
        let v_cmax = vdupq_n_f32(c.c_max);

        let mut cx = 0usize;
        while cx + 4 <= pairs {
            let x = cx * 2;
            let (y_lo, y_hi) = load_u16x8_to_f32x4x2(y.as_ptr().add(x * 2));
            let u4 = vcvtq_f32_u32(vmovl_u16(vreinterpret_u16_u8(vld1_u8(
                u.as_ptr().add(cx * 2),
            ))));
            let v4 = vcvtq_f32_u32(vmovl_u16(vreinterpret_u16_u8(vld1_u8(
                v.as_ptr().add(cx * 2),
            ))));
            let cb = vmulq_f32(vsubq_f32(u4, v_mid), v_cinv);
            let cr = vmulq_f32(vsubq_f32(v4, v_mid), v_cinv);

            let (yo0, r0, b0, yn0) = grade_4_yuv(
                y_lo,
                vzip1q_f32(cb, cb),
                vzip1q_f32(cr, cr),
                c,
                lut,
                intensity,
            );
            let (yo1, r1, b1, yn1) = grade_4_yuv(
                y_hi,
                vzip2q_f32(cb, cb),
                vzip2q_f32(cr, cr),
                c,
                lut,
                intensity,
            );

            store_f32x4x2_to_u16x8(y.as_mut_ptr().add(x * 2), yo0, yo1);

            let r_avg = vmulq_f32(vpaddq_f32(r0, r1), v_half);
            let b_avg = vmulq_f32(vpaddq_f32(b0, b1), v_half);
            let y_avg = vmulq_f32(vpaddq_f32(yn0, yn1), v_half);
            let u_out = vminq_f32(
                vmaxq_f32(
                    vfmaq_f32(v_mid, vsubq_f32(b_avg, y_avg), vdupq_n_f32(c.cb_scale)),
                    v_cmin,
                ),
                v_cmax,
            );
            let v_out = vminq_f32(
                vmaxq_f32(
                    vfmaq_f32(v_mid, vsubq_f32(r_avg, y_avg), vdupq_n_f32(c.cr_scale)),
                    v_cmin,
                ),
                v_cmax,
            );
            vst1_u8(
                u.as_mut_ptr().add(cx * 2),
                vreinterpret_u8_u16(f32x4_to_u16x4(u_out)),
            );
            vst1_u8(
                v.as_mut_ptr().add(cx * 2),
                vreinterpret_u8_u16(f32x4_to_u16x4(v_out)),
            );

            cx += 4;
        }
        if cx * 2 < w {
            let x = cx * 2;
            apply_yuv422p10_row_scalar(
                &mut y[x * 2..],
                &mut u[cx * 2..],
                &mut v[cx * 2..],
                c,
                lut,
                intensity,
            );
        }
    }

    #[target_feature(enable = "neon")]
    pub(super) unsafe fn apply_yuv444p10_row_neon(
        y: &mut [u8],
        u: &mut [u8],
        v: &mut [u8],
        c: &YuvCoeffs,
        lut: &CubeLut3D,
        intensity: f32,
    ) {
        let w = y.len() / 2;
        let v_mid = vdupq_n_f32(c.c_mid);
        let v_cinv = vdupq_n_f32(c.c_inv);
        let v_cmin = vdupq_n_f32(c.c_min);
        let v_cmax = vdupq_n_f32(c.c_max);
        let v_cbs = vdupq_n_f32(c.cb_scale);
        let v_crs = vdupq_n_f32(c.cr_scale);

        let mut x = 0usize;
        while x + 8 <= w {
            let off = x * 2;
            let (y0, y1) = load_u16x8_to_f32x4x2(y.as_ptr().add(off));
            let (u0, u1) = load_u16x8_to_f32x4x2(u.as_ptr().add(off));
            let (v0, v1) = load_u16x8_to_f32x4x2(v.as_ptr().add(off));

            let cb0 = vmulq_f32(vsubq_f32(u0, v_mid), v_cinv);
            let cb1 = vmulq_f32(vsubq_f32(u1, v_mid), v_cinv);
            let cr0 = vmulq_f32(vsubq_f32(v0, v_mid), v_cinv);
            let cr1 = vmulq_f32(vsubq_f32(v1, v_mid), v_cinv);

            let (yo0, r0, b0, yn0) = grade_4_yuv(y0, cb0, cr0, c, lut, intensity);
            let (yo1, r1, b1, yn1) = grade_4_yuv(y1, cb1, cr1, c, lut, intensity);

            let uo0 = vminq_f32(
                vmaxq_f32(vfmaq_f32(v_mid, vsubq_f32(b0, yn0), v_cbs), v_cmin),
                v_cmax,
            );
            let uo1 = vminq_f32(
                vmaxq_f32(vfmaq_f32(v_mid, vsubq_f32(b1, yn1), v_cbs), v_cmin),
                v_cmax,
            );
            let vo0 = vminq_f32(
                vmaxq_f32(vfmaq_f32(v_mid, vsubq_f32(r0, yn0), v_crs), v_cmin),
                v_cmax,
            );
            let vo1 = vminq_f32(
                vmaxq_f32(vfmaq_f32(v_mid, vsubq_f32(r1, yn1), v_crs), v_cmin),
                v_cmax,
            );

            store_f32x4x2_to_u16x8(y.as_mut_ptr().add(off), yo0, yo1);
            store_f32x4x2_to_u16x8(u.as_mut_ptr().add(off), uo0, uo1);
            store_f32x4x2_to_u16x8(v.as_mut_ptr().add(off), vo0, vo1);
            x += 8;
        }
        if x < w {
            let off = x * 2;
            apply_yuv444p10_row_scalar(
                &mut y[off..],
                &mut u[off..],
                &mut v[off..],
                c,
                lut,
                intensity,
            );
        }
    }
}

#[cfg(target_arch = "aarch64")]
use neon::{
    apply_nv12_rowpair_neon, apply_yuv420p10_rowpair_neon, apply_yuv420p_rowpair_neon,
    apply_yuv422p10_row_neon, apply_yuv444p10_row_neon,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_lut_preserves_yuv_across_all_formats_matrices_and_ranges() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../sample-luts");
        let lut =
            CubeLut3D::from_file_cached(root.join("identity_passthrough.cube").to_str().unwrap())
                .expect("identity cached");
        // Second load must return the exact same cached Arc!
        let lut2 =
            CubeLut3D::from_file_cached(root.join("identity_passthrough.cube").to_str().unwrap())
                .expect("identity cached hit");
        assert!(Arc::ptr_eq(&lut, &lut2));

        let sess = VideoLutSession::new(lut, 1.0, 2).expect("session");
        for &(w, h) in &[(34usize, 18usize), (35, 19)] {
            for &cs in &[
                VideoColorSpace::Bt709,
                VideoColorSpace::Bt601,
                VideoColorSpace::Bt2020,
            ] {
                for &full in &[false, true] {
                    // YUV420P
                    let cw = w.div_ceil(2);
                    let ch = h.div_ceil(2);
                    let mut y = vec![128u8; h * (w + 4)];
                    let mut u = vec![128u8; ch * (cw + 4)];
                    let mut v = vec![128u8; ch * (cw + 4)];
                    for r in 0..h {
                        for x in 0..w {
                            y[r * (w + 4) + x] = (40 + ((x * 5 + r * 3) % 160)) as u8;
                        }
                    }
                    let (y_ref, u_ref, v_ref) = (y.clone(), u.clone(), v.clone());
                    let mut dummy = [];
                    sess.apply_yuv_in_place(
                        YuvPixFmt::Yuv420p,
                        w as u32,
                        h as u32,
                        cs,
                        full,
                        &mut y,
                        w + 4,
                        &mut u,
                        cw + 4,
                        &mut v,
                        cw + 4,
                    )
                    .unwrap();
                    for r in 0..h {
                        for x in 0..w {
                            let d =
                                (y[r * (w + 4) + x] as i32 - y_ref[r * (w + 4) + x] as i32).abs();
                            assert!(d <= 2, "YUV420P identity drift {d} at ({x},{r})");
                        }
                    }
                    for r in 0..ch {
                        for x in 0..cw {
                            let du =
                                (u[r * (cw + 4) + x] as i32 - u_ref[r * (cw + 4) + x] as i32).abs();
                            let dv =
                                (v[r * (cw + 4) + x] as i32 - v_ref[r * (cw + 4) + x] as i32).abs();
                            assert!(du <= 2 && dv <= 2, "YUV420P chroma drift ({du},{dv})");
                        }
                    }

                    // NV12
                    let mut y_nv = y_ref.clone();
                    let mut uv_nv = vec![128u8; ch * (cw * 2 + 4)];
                    sess.apply_yuv_in_place(
                        YuvPixFmt::Nv12,
                        w as u32,
                        h as u32,
                        cs,
                        full,
                        &mut y_nv,
                        w + 4,
                        &mut uv_nv,
                        cw * 2 + 4,
                        &mut dummy,
                        0,
                    )
                    .unwrap();
                    for r in 0..h {
                        for x in 0..w {
                            let d = (y_nv[r * (w + 4) + x] as i32 - y_ref[r * (w + 4) + x] as i32)
                                .abs();
                            assert!(d <= 2, "NV12 identity drift {d}");
                        }
                    }

                    // 10-bit 4:2:0 / 4:2:2 / 4:4:4
                    for &fmt in &[
                        YuvPixFmt::Yuv420p10le,
                        YuvPixFmt::Yuv422p10le,
                        YuvPixFmt::Yuv444p10le,
                    ] {
                        let cw_f = if fmt == YuvPixFmt::Yuv444p10le { w } else { cw };
                        let ch_f = if fmt == YuvPixFmt::Yuv420p10le { ch } else { h };
                        let sy = w * 2 + 8;
                        let sc = cw_f * 2 + 8;
                        let mut y10 = vec![0u8; h * sy];
                        let mut u10 = vec![0u8; ch_f * sc];
                        let mut v10 = vec![0u8; ch_f * sc];
                        for r in 0..h {
                            for x in 0..w {
                                let val = (200 + ((x * 13 + r * 11) % 600)) as u16;
                                y10[r * sy + x * 2..r * sy + x * 2 + 2]
                                    .copy_from_slice(&val.to_le_bytes());
                            }
                        }
                        for r in 0..ch_f {
                            for x in 0..cw_f {
                                let val = 512u16;
                                u10[r * sc + x * 2..r * sc + x * 2 + 2]
                                    .copy_from_slice(&val.to_le_bytes());
                                v10[r * sc + x * 2..r * sc + x * 2 + 2]
                                    .copy_from_slice(&val.to_le_bytes());
                            }
                        }
                        let y10_ref = y10.clone();
                        sess.apply_yuv_in_place(
                            fmt, w as u32, h as u32, cs, full, &mut y10, sy, &mut u10, sc,
                            &mut v10, sc,
                        )
                        .unwrap();
                        for r in 0..h {
                            for x in 0..w {
                                let a = u16::from_le_bytes([
                                    y10[r * sy + x * 2],
                                    y10[r * sy + x * 2 + 1],
                                ]) as i32;
                                let b = u16::from_le_bytes([
                                    y10_ref[r * sy + x * 2],
                                    y10_ref[r * sy + x * 2 + 1],
                                ]) as i32;
                                assert!((a - b).abs() <= 2, "{fmt:?} identity drift {}", a - b);
                            }
                        }
                    }
                }
            }
        }
    }

    #[cfg(target_arch = "aarch64")]
    #[test]
    fn neon_video_lut_matches_scalar_across_all_5_formats() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../sample-luts");
        let lut = CubeLut3D::from_file_cached(root.join("golden_hour_17.cube").to_str().unwrap())
            .expect("golden_hour");

        let w = 35usize; // Non-multiple-of-8 + odd width exercises NEON + scalar tail!
        let cw = w.div_ceil(2);
        let c8 = YuvCoeffs::new(VideoColorSpace::Bt709, false, false);
        let c10 = YuvCoeffs::new(VideoColorSpace::Bt2020, true, false);

        for &intensity in &[0.65f32, 1.0f32] {
            // 1. YUV420P
            let mut y0_n: Vec<u8> = (0..w).map(|x| (25 + (x * 7) % 190) as u8).collect();
            let mut y1_n: Vec<u8> = (0..w).map(|x| (35 + (x * 11) % 180) as u8).collect();
            let mut u_n: Vec<u8> = (0..cw).map(|x| (90 + (x * 5) % 80) as u8).collect();
            let mut v_n: Vec<u8> = (0..cw).map(|x| (95 + (x * 9) % 75) as u8).collect();
            let (mut y0_s, mut y1_s, mut u_s, mut v_s) =
                (y0_n.clone(), y1_n.clone(), u_n.clone(), v_n.clone());
            apply_yuv420p_rowpair(
                &mut y0_n, &mut y1_n, &mut u_n, &mut v_n, &c8, &lut, intensity,
            );
            apply_yuv420p_rowpair_scalar(
                &mut y0_s, &mut y1_s, &mut u_s, &mut v_s, &c8, &lut, intensity,
            );
            for i in 0..w {
                assert!((y0_n[i] as i32 - y0_s[i] as i32).abs() <= 1);
                assert!((y1_n[i] as i32 - y1_s[i] as i32).abs() <= 1);
            }
            for i in 0..cw {
                assert!((u_n[i] as i32 - u_s[i] as i32).abs() <= 1);
                assert!((v_n[i] as i32 - v_s[i] as i32).abs() <= 1);
            }

            // 2. NV12
            let mut y0_n2: Vec<u8> = (0..w).map(|x| (25 + (x * 7) % 190) as u8).collect();
            let mut y1_n2: Vec<u8> = (0..w).map(|x| (35 + (x * 11) % 180) as u8).collect();
            let mut uv_n: Vec<u8> = (0..cw * 2).map(|x| (92 + (x * 7) % 70) as u8).collect();
            let (mut y0_s2, mut y1_s2, mut uv_s) = (y0_n2.clone(), y1_n2.clone(), uv_n.clone());
            apply_nv12_rowpair(&mut y0_n2, &mut y1_n2, &mut uv_n, &c8, &lut, intensity);
            apply_nv12_rowpair_scalar(&mut y0_s2, &mut y1_s2, &mut uv_s, &c8, &lut, intensity);
            for i in 0..w {
                assert!((y0_n2[i] as i32 - y0_s2[i] as i32).abs() <= 1);
                assert!((y1_n2[i] as i32 - y1_s2[i] as i32).abs() <= 1);
            }
            for i in 0..cw * 2 {
                assert!((uv_n[i] as i32 - uv_s[i] as i32).abs() <= 1);
            }

            // 3-5. 10-bit 4:2:0, 4:2:2, 4:4:4
            let make10 = |n: usize, base: usize, step: usize| -> Vec<u8> {
                let mut b = vec![0u8; n * 2];
                for i in 0..n {
                    let v = (base + (i * step) % 600) as u16;
                    b[i * 2..i * 2 + 2].copy_from_slice(&v.to_le_bytes());
                }
                b
            };
            let check10 = |a: &[u8], b: &[u8], tag: &str| {
                for i in 0..a.len() / 2 {
                    let av = u16::from_le_bytes([a[i * 2], a[i * 2 + 1]]) as i32;
                    let bv = u16::from_le_bytes([b[i * 2], b[i * 2 + 1]]) as i32;
                    assert!((av - bv).abs() <= 2, "{tag} i={i}: neon={av} scalar={bv}");
                }
            };

            let (mut y0a, mut y1a, mut ua, mut va) = (
                make10(w, 120, 23),
                make10(w, 150, 19),
                make10(cw, 300, 17),
                make10(cw, 320, 29),
            );
            let (mut y0b, mut y1b, mut ub, mut vb) =
                (y0a.clone(), y1a.clone(), ua.clone(), va.clone());
            apply_yuv420p10_rowpair(&mut y0a, &mut y1a, &mut ua, &mut va, &c10, &lut, intensity);
            apply_yuv420p10_rowpair_scalar(
                &mut y0b, &mut y1b, &mut ub, &mut vb, &c10, &lut, intensity,
            );
            check10(&y0a, &y0b, "yuv420p10 Y0");
            check10(&y1a, &y1b, "yuv420p10 Y1");
            check10(&ua, &ub, "yuv420p10 U");
            check10(&va, &vb, "yuv420p10 V");

            let (mut ya, mut u2a, mut v2a) =
                (make10(w, 120, 23), make10(cw, 300, 17), make10(cw, 320, 29));
            let (mut yb, mut u2b, mut v2b) = (ya.clone(), u2a.clone(), v2a.clone());
            apply_yuv422p10_row(&mut ya, &mut u2a, &mut v2a, &c10, &lut, intensity);
            apply_yuv422p10_row_scalar(&mut yb, &mut u2b, &mut v2b, &c10, &lut, intensity);
            check10(&ya, &yb, "yuv422p10 Y");
            check10(&u2a, &u2b, "yuv422p10 U");
            check10(&v2a, &v2b, "yuv422p10 V");

            let (mut y4a, mut u4a, mut v4a) =
                (make10(w, 120, 23), make10(w, 300, 17), make10(w, 320, 29));
            let (mut y4b, mut u4b, mut v4b) = (y4a.clone(), u4a.clone(), v4a.clone());
            apply_yuv444p10_row(&mut y4a, &mut u4a, &mut v4a, &c10, &lut, intensity);
            apply_yuv444p10_row_scalar(&mut y4b, &mut u4b, &mut v4b, &c10, &lut, intensity);
            check10(&y4a, &y4b, "yuv444p10 Y");
            check10(&u4a, &u4b, "yuv444p10 U");
            check10(&v4a, &v4b, "yuv444p10 V");
        }
    }
}
