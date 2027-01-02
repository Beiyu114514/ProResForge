//! Color science, white balance, Apple Log OETF, `.cube` 3D LUT tetrahedral
//! interpolation, and 10-bit BT.709 / BT.2020nc RGB -> YUV422 conversion.
//!
//! Numerical parity contracts:
//! * Apple Log 16-bit LUT uses the exact Apple Whitepaper 2023-09 constants from
//!   `docs/INTERFACES.md §10.4` (anchors: 0->9861, 655->13665, 11796->31999, 65535->45518).
//! * `.cube` 3D LUT parser & 6-simplex tetrahedral interpolation match
//!   `app/src/main/cpp/pf_color_ref.h` and `shaders/color_fused.comp`.

use crate::error::{EngineError, Result};
use crate::tiff_dng::{CfaPattern, DngMetadata};
use rayon::prelude::*;
use std::fs::File;
use std::io::Read;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::UNIX_EPOCH;

/// Per-frame 2D optical lens-shading (vignette & color-cast) gain map parsed from
/// Android Camera2 / MotionCam `.mcraw` `lensShadingMap`.
///
/// Pre-reordered into Bayer 2x2 cell order `[cell(0,0), cell(1,0), cell(0,1), cell(1,1)]`,
/// normalized so minimum gain == `1.0` (preserving center exposure and neutral white highlight
/// clipping), with center-crop coordinate mapping from `originalWidth x originalHeight` ->
/// active `width x height`.
#[derive(Debug, Clone)]
pub struct LensShadingMap {
    pub map_w: usize,
    pub map_h: usize,
    /// Four `map_w * map_h` row-major grids indexed by Bayer 2x2 cell `((y & 1) << 1) | (x & 1)`.
    pub cell_grids: [Vec<f32>; 4],
    /// Linear coordinate mapping `u = x * u_scale + u_offset`, `v = y * v_scale + v_offset`.
    pub u_scale: f32,
    pub u_offset: f32,
    pub v_scale: f32,
    pub v_offset: f32,
}

impl LensShadingMap {
    /// Construct and validate from Android Camera2 `[R, G_even(Gr), G_odd(Gb), B]` grids.
    #[allow(clippy::too_many_arguments)]
    pub fn from_camera2_rgbg(
        cfa: CfaPattern,
        map_w: usize,
        map_h: usize,
        channels: [Vec<f32>; 4],
        active_w: u32,
        active_h: u32,
        orig_w: u32,
        orig_h: u32,
    ) -> Option<Self> {
        if !(2..=64).contains(&map_w) || !(2..=64).contains(&map_h) {
            return None;
        }
        let expected = map_w.checked_mul(map_h)?;
        let mut min_gain = f32::INFINITY;
        for ch in &channels {
            if ch.len() != expected {
                return None;
            }
            for &g in ch {
                if !g.is_finite() || g <= 0.0 {
                    return None;
                }
                if g < min_gain {
                    min_gain = g;
                }
            }
        }
        if !min_gain.is_finite() || min_gain <= 0.0 {
            return None;
        }
        let inv_min = if min_gain > 1.0 { 1.0 / min_gain } else { 1.0 };
        let norm_ch: [Vec<f32>; 4] = std::array::from_fn(|i| {
            channels[i]
                .iter()
                .map(|&g| (g * inv_min).clamp(1.0, 16.0))
                .collect()
        });

        let cam2_for_cell = |cell: usize| -> usize {
            match cfa.0[cell] {
                0 => 0, // R
                2 => 3, // B
                _ => {
                    // Camera2 COLOR_CORRECTION_SHADING_MAP defines [R, G_even, G_odd, B]
                    // strictly by Bayer row parity (cells 0/1 = even row, cells 2/3 = odd row).
                    if cell < 2 {
                        1 // G_even
                    } else {
                        2 // G_odd
                    }
                }
            }
        };
        let cell_grids = std::array::from_fn(|cell| norm_ch[cam2_for_cell(cell)].clone());

        let aw = active_w.max(2);
        let ah = active_h.max(2);
        let ow = orig_w.max(aw);
        let oh = orig_h.max(ah);
        let ox = (ow - aw) as f32 * 0.5;
        let oy = (oh - ah) as f32 * 0.5;
        let u_scale = (map_w - 1) as f32 / (ow - 1) as f32;
        let u_offset = ox * u_scale;
        let v_scale = (map_h - 1) as f32 / (oh - 1) as f32;
        let v_offset = oy * v_scale;

        Some(Self {
            map_w,
            map_h,
            cell_grids,
            u_scale,
            u_offset,
            v_scale,
            v_offset,
        })
    }

    /// Exact bilinear sample for Bayer cell `cell` (`0..4`) at active pixel `(x, y)`.
    #[inline(always)]
    pub fn sample_cell(&self, cell: usize, x: usize, y: usize) -> f32 {
        let max_u = (self.map_w - 1) as f32;
        let max_v = (self.map_h - 1) as f32;
        let u = (x as f32 * self.u_scale + self.u_offset).clamp(0.0, max_u);
        let v = (y as f32 * self.v_scale + self.v_offset).clamp(0.0, max_v);
        let u0 = (u as usize).min(self.map_w - 2);
        let v0 = (v as usize).min(self.map_h - 2);
        let du = u - u0 as f32;
        let dv = v - v0 as f32;
        let grid = &self.cell_grids[cell];
        let row0 = v0 * self.map_w + u0;
        let row1 = row0 + self.map_w;
        let top = grid[row0] + (grid[row0 + 1] - grid[row0]) * du;
        let bot = grid[row1] + (grid[row1 + 1] - grid[row1]) * du;
        top + (bot - top) * dv
    }

    /// Vertically interpolate the two Bayer cells (`c0`, `c1`) of row `y` into tiny stack arrays
    /// (`out0[..map_w]`, `out1[..map_w]`) so horizontal evaluation runs as piecewise-linear spans.
    #[inline]
    pub fn interp_row_1d(
        &self,
        y: usize,
        c0: usize,
        c1: usize,
        out0: &mut [f32; 64],
        out1: &mut [f32; 64],
    ) {
        let max_v = (self.map_h - 1) as f32;
        let v = (y as f32 * self.v_scale + self.v_offset).clamp(0.0, max_v);
        let v0 = (v as usize).min(self.map_h - 2);
        let dv = v - v0 as f32;
        let g0 = &self.cell_grids[c0];
        let g1 = &self.cell_grids[c1];
        let r0 = v0 * self.map_w;
        let r1 = r0 + self.map_w;
        for col in 0..self.map_w {
            let a0 = g0[r0 + col];
            out0[col] = a0 + (g0[r1 + col] - a0) * dv;
            let b0 = g1[r0 + col];
            out1[col] = b0 + (g1[r1 + col] - b0) * dv;
        }
    }
}

const MAX_LUT_FILE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_CACHED_LUTS: usize = 2;

struct CachedCubeLut {
    path: String,
    file_len: u64,
    mtime_nanos: Option<u128>,
    lut: Arc<CubeLut3D>,
}

fn lut_cache() -> &'static Mutex<Vec<CachedCubeLut>> {
    static CACHE: OnceLock<Mutex<Vec<CachedCubeLut>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(Vec::with_capacity(MAX_CACHED_LUTS)))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DngColorMode {
    Camera = 0,
    Auto = 1,
    D65 = 2,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DngMap {
    None = 0,
    AppleLog = 1,
}

/// 16-bit Apple Log OETF lookup table (128 KiB, exact `docs/INTERFACES.md §10.4` constants).
pub fn apple_log_lut16() -> &'static [u16; 65536] {
    static LUT: OnceLock<Box<[u16; 65536]>> = OnceLock::new();
    LUT.get_or_init(|| {
        const R0: f64 = -0.05641088;
        const RT: f64 = 0.01;
        const C: f64 = 47.28711236;
        const BETA: f64 = 0.00964052;
        const GAMMA: f64 = 0.08550479;
        const DELTA: f64 = 0.69336945;
        let mut t = vec![0u16; 65536].into_boxed_slice();
        for x in 0u32..65536 {
            let r = (x as f64) / 65535.0;
            let p = if r >= RT {
                GAMMA * (r + BETA).log2() + DELTA
            } else {
                C * (r - R0) * (r - R0)
            };
            let v = (p * 65535.0).round() as i64;
            t[x as usize] = v.clamp(0, 65535) as u16;
        }
        t.try_into().unwrap()
    })
}

/// Float-domain Apple Log OETF matching `apple_log_lut16` quantization semantics.
#[inline(always)]
pub fn apply_apple_log_f32(v: f32, lut: &[u16; 65536]) -> f32 {
    let idx = (v.clamp(0.0, 1.0) * 65535.0 + 0.5) as usize;
    (lut[idx.min(65535)] as f32) * (1.0 / 65535.0)
}

/// Parsed `.cube` 3D LUT (R varies fastest: `idx = r + g*N + b*N*N`).
#[derive(Debug, Clone)]
pub struct CubeLut3D {
    pub size: usize,
    pub domain_min: [f32; 3],
    pub domain_max: [f32; 3],
    /// Precomputed `(size - 1) / (domain_max[c] - domain_min[c])` (eliminates per-pixel divisions).
    inv_span: [f32; 3],
    pub entries: Vec<[f32; 3]>,
    /// Compact 8-byte-aligned `[R16, G16, B16, 0]` table (33% smaller than `[f32; 3]` for L2/L3
    /// cache residency on 65^3 Resolve LUTs, plus single-instruction `vld1_u16` NEON loads).
    /// Populated whenever all LUT entries lie in `[0.0, 1.0]`.
    #[cfg(target_arch = "aarch64")]
    entries_u16: Option<Vec<[u16; 4]>>,
}

impl CubeLut3D {
    /// Load a `.cube` 3D LUT from disk with process-wide LRU caching (capacity = 2, keyed by
    /// `(path, file_len, mtime)`). Eliminates repeated ~7.5 MiB 65³ ASCII parses when dragging
    /// the preview intensity slider or running consecutive jobs with the same LUT.
    pub fn from_file_cached(path: &str) -> Result<Arc<Self>> {
        let lower = path.to_ascii_lowercase();
        if !lower.ends_with(".cube") {
            return Err(EngineError::unsupported(
                "Only .cube 3D LUT is supported on Rust fast path (fallback to FFmpeg lut3d)",
            ));
        }
        let meta = std::fs::metadata(path)
            .map_err(|e| EngineError::invalid(format!("Failed to stat LUT '{path}': {e}")))?;
        let file_len = meta.len();
        if file_len > MAX_LUT_FILE_BYTES {
            return Err(EngineError::invalid("LUT file exceeds 16 MiB limit"));
        }
        let mtime_nanos = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_nanos());

        if let Ok(mut guard) = lut_cache().lock() {
            if let Some(pos) = guard.iter().position(|e| {
                e.path == path && e.file_len == file_len && e.mtime_nanos == mtime_nanos
            }) {
                // Move to back as most-recently-used.
                let last = guard.len() - 1;
                if pos != last {
                    let item = guard.remove(pos);
                    guard.push(item);
                }
                return Ok(Arc::clone(&guard[last].lut));
            }
        }

        // Parse outside the cache mutex so concurrent callers never block on file I/O.
        let parsed = Arc::new(Self::from_file(path)?);
        if let Ok(mut guard) = lut_cache().lock() {
            guard.retain(|e| e.path != path);
            if guard.len() >= MAX_CACHED_LUTS {
                guard.remove(0);
            }
            guard.push(CachedCubeLut {
                path: path.to_owned(),
                file_len,
                mtime_nanos,
                lut: Arc::clone(&parsed),
            });
        }
        Ok(parsed)
    }

    pub fn from_file(path: &str) -> Result<Self> {
        let lower = path.to_ascii_lowercase();
        if !lower.ends_with(".cube") {
            return Err(EngineError::unsupported(
                "Only .cube 3D LUT is supported on Rust fast path (fallback to FFmpeg lut3d)",
            ));
        }
        let mut f = File::open(path)
            .map_err(|e| EngineError::invalid(format!("Failed to open LUT '{path}': {e}")))?;
        let mut text = String::new();
        let mut limited = (&mut f).take(MAX_LUT_FILE_BYTES + 1);
        limited
            .read_to_string(&mut text)
            .map_err(|e| EngineError::invalid(format!("Failed to read LUT '{path}': {e}")))?;
        if text.len() as u64 > MAX_LUT_FILE_BYTES {
            return Err(EngineError::invalid("LUT file exceeds 16 MiB limit"));
        }
        Self::parse(&text)
    }

    pub fn parse(text: &str) -> Result<Self> {
        let mut size: usize = 0;
        let mut expect: usize = 0;
        let mut domain_min = [0.0f32; 3];
        let mut domain_max = [1.0f32; 3];
        let mut entries: Vec<[f32; 3]> = Vec::new();

        for raw_line in text.lines() {
            let line = raw_line.trim_start_matches('\u{FEFF}').trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let mut it = line.split_whitespace();
            let first = match it.next() {
                Some(tok) => tok,
                None => continue,
            };
            match first {
                "TITLE" => continue,
                "LUT_1D_SIZE" => {
                    return Err(EngineError::unsupported(
                        "1D .cube LUT unsupported on Rust fast path",
                    ))
                }
                "LUT_3D_SIZE" => {
                    if size != 0 {
                        return Err(EngineError::invalid("Duplicate LUT_3D_SIZE"));
                    }
                    let n: usize = it
                        .next()
                        .and_then(|s| s.parse().ok())
                        .ok_or_else(|| EngineError::invalid("Invalid LUT_3D_SIZE"))?;
                    if it.next().is_some() {
                        return Err(EngineError::invalid(
                            "Unexpected trailing tokens after LUT_3D_SIZE",
                        ));
                    }
                    if !(2..=256).contains(&n) {
                        return Err(EngineError::invalid("LUT_3D_SIZE out of range 2..=256"));
                    }
                    let total = n
                        .checked_mul(n)
                        .and_then(|v| v.checked_mul(n))
                        .ok_or_else(|| EngineError::invalid("LUT_3D_SIZE overflow"))?;
                    // Every RGB triplet line requires at least 5 bytes ("0 0 0") and all
                    // preceding rows also need a newline (>= 6 bytes/row). Reject tiny/malicious
                    // files before reserving memory so a 16-byte "LUT_3D_SIZE 256" header cannot
                    // induce a ~201 MB allocation.
                    let min_required_bytes = total.saturating_mul(6).saturating_sub(1);
                    if text.len() < min_required_bytes {
                        return Err(EngineError::invalid(format!(
                            "LUT_3D_SIZE={n} expects {total} rows, input too short ({} bytes)",
                            text.len()
                        )));
                    }
                    size = n;
                    expect = total;
                    entries
                        .try_reserve_exact(total)
                        .map_err(|_| EngineError::nomem("Out of memory allocating 3D LUT"))?;
                }
                "DOMAIN_MIN" => {
                    domain_min = parse_3f(&mut it, "DOMAIN_MIN")?;
                }
                "DOMAIN_MAX" => {
                    domain_max = parse_3f(&mut it, "DOMAIN_MAX")?;
                }
                _ => {
                    let r: f32 = first
                        .parse()
                        .map_err(|_| EngineError::invalid(format!("Invalid LUT row: {line}")))?;
                    let g: f32 = it
                        .next()
                        .and_then(|s| s.parse().ok())
                        .ok_or_else(|| EngineError::invalid(format!("Invalid LUT row: {line}")))?;
                    let b: f32 = it
                        .next()
                        .and_then(|s| s.parse().ok())
                        .ok_or_else(|| EngineError::invalid(format!("Invalid LUT row: {line}")))?;
                    if it.next().is_some() || !r.is_finite() || !g.is_finite() || !b.is_finite() {
                        return Err(EngineError::invalid(format!("Invalid LUT row: {line}")));
                    }
                    if expect > 0 && entries.len() >= expect {
                        return Err(EngineError::invalid(format!(
                            "LUT_3D_SIZE={size} has more than {expect} rows"
                        )));
                    }
                    entries.push([r, g, b]);
                }
            }
        }
        if size < 2 {
            return Err(EngineError::invalid("Missing LUT_3D_SIZE"));
        }
        if entries.len() != expect {
            return Err(EngineError::invalid(format!(
                "LUT_3D_SIZE={size} expects {expect} rows, found {}",
                entries.len()
            )));
        }
        let nm1 = (size - 1) as f32;
        let inv_span = [
            nm1 / (domain_max[0] - domain_min[0]).max(1e-6),
            nm1 / (domain_max[1] - domain_min[1]).max(1e-6),
            nm1 / (domain_max[2] - domain_min[2]).max(1e-6),
        ];
        #[cfg(target_arch = "aarch64")]
        let entries_u16 = {
            let all_unit = entries.iter().all(|e| {
                e[0] >= 0.0
                    && e[0] <= 1.0
                    && e[1] >= 0.0
                    && e[1] <= 1.0
                    && e[2] >= 0.0
                    && e[2] <= 1.0
            });
            if all_unit {
                Some(
                    entries
                        .iter()
                        .map(|e| {
                            [
                                (e[0] * 65535.0 + 0.5) as u16,
                                (e[1] * 65535.0 + 0.5) as u16,
                                (e[2] * 65535.0 + 0.5) as u16,
                                0u16,
                            ]
                        })
                        .collect(),
                )
            } else {
                None
            }
        };

        Ok(Self {
            size,
            domain_min,
            domain_max,
            inv_span,
            entries,
            #[cfg(target_arch = "aarch64")]
            entries_u16,
        })
    }

    /// Construct a `CubeLut3D` directly from in-memory `[0, 1]` domain entries
    /// (R varies fastest: `idx = r + g*N + b*N*N`). Builds the compact `u16x4` table on AArch64.
    pub fn from_entries(size: usize, entries: Vec<[f32; 3]>) -> Result<Self> {
        if !(2..=256).contains(&size) {
            return Err(EngineError::invalid("LUT_3D_SIZE out of range 2..=256"));
        }
        let expect = size
            .checked_mul(size)
            .and_then(|v| v.checked_mul(size))
            .ok_or_else(|| EngineError::invalid("LUT_3D_SIZE overflow"))?;
        if entries.len() != expect {
            return Err(EngineError::invalid(format!(
                "LUT entries len {} != {expect}",
                entries.len()
            )));
        }
        let domain_min = [0.0f32; 3];
        let domain_max = [1.0f32; 3];
        let nm1 = (size - 1) as f32;
        let inv_span = [nm1, nm1, nm1];
        #[cfg(target_arch = "aarch64")]
        let entries_u16 = {
            let all_unit = entries.iter().all(|e| {
                e[0] >= 0.0
                    && e[0] <= 1.0
                    && e[1] >= 0.0
                    && e[1] <= 1.0
                    && e[2] >= 0.0
                    && e[2] <= 1.0
            });
            if all_unit {
                Some(
                    entries
                        .iter()
                        .map(|e| {
                            [
                                (e[0] * 65535.0 + 0.5) as u16,
                                (e[1] * 65535.0 + 0.5) as u16,
                                (e[2] * 65535.0 + 0.5) as u16,
                                0u16,
                            ]
                        })
                        .collect(),
                )
            } else {
                None
            }
        };
        Ok(Self {
            size,
            domain_min,
            domain_max,
            inv_span,
            entries,
            #[cfg(target_arch = "aarch64")]
            entries_u16,
        })
    }

    /// Exact 6-simplex tetrahedral interpolation matching `pf_color_ref.h`.
    #[inline(always)]
    pub fn eval_tetrahedral(&self, rgb: [f32; 3]) -> [f32; 3] {
        let n = self.size;
        let nm1 = (n - 1) as f32;
        let nm2 = n - 2;

        let fx = ((rgb[0] - self.domain_min[0]) * self.inv_span[0]).clamp(0.0, nm1);
        let fy = ((rgb[1] - self.domain_min[1]) * self.inv_span[1]).clamp(0.0, nm1);
        let fz = ((rgb[2] - self.domain_min[2]) * self.inv_span[2]).clamp(0.0, nm1);

        let ix = (fx as usize).min(nm2);
        let iy = (fy as usize).min(nm2);
        let iz = (fz as usize).min(nm2);

        let fr = fx - (ix as f32);
        let fg = fy - (iy as f32);
        let fb = fz - (iz as f32);

        let s1 = n;
        let s2 = n * n;
        let base = ix + iy * s1 + iz * s2;

        let e = &self.entries;
        let c000 = e[base];
        let c111 = e[base + 1 + s1 + s2];

        let (c1, c2, w1, w2, w3) = if fr >= fg {
            if fg >= fb {
                (e[base + 1], e[base + 1 + s1], fr, fg, fb)
            } else if fr >= fb {
                (e[base + 1], e[base + 1 + s2], fr, fb, fg)
            } else {
                (e[base + s2], e[base + 1 + s2], fb, fr, fg)
            }
        } else if fb >= fg {
            (e[base + s2], e[base + s1 + s2], fb, fg, fr)
        } else if fb >= fr {
            (e[base + s1], e[base + s1 + s2], fg, fb, fr)
        } else {
            (e[base + s1], e[base + 1 + s1], fg, fr, fb)
        };

        [
            c000[0] + w1 * (c1[0] - c000[0]) + w2 * (c2[0] - c1[0]) + w3 * (c111[0] - c2[0]),
            c000[1] + w1 * (c1[1] - c000[1]) + w2 * (c2[1] - c1[1]) + w3 * (c111[1] - c2[1]),
            c000[2] + w1 * (c1[2] - c000[2]) + w2 * (c2[2] - c1[2]) + w3 * (c111[2] - c2[2]),
        ]
    }

    /// AArch64 NEON 4-pixel tetrahedral interpolation + intensity blend using compact `[u16; 4]`
    /// entries (`vld1_u16` single-instruction vertex loads + 3-channel SIMD `vfmaq_f32` +
    /// register-only 4x4 transpose, zero stack store-forwarding stalls).
    #[cfg(target_arch = "aarch64")]
    #[target_feature(enable = "neon")]
    #[inline]
    pub(crate) unsafe fn eval_tetrahedral_4_neon(
        &self,
        r: std::arch::aarch64::float32x4_t,
        g: std::arch::aarch64::float32x4_t,
        b: std::arch::aarch64::float32x4_t,
        lut_intensity: f32,
    ) -> (
        std::arch::aarch64::float32x4_t,
        std::arch::aarch64::float32x4_t,
        std::arch::aarch64::float32x4_t,
    ) {
        use std::arch::aarch64::*;

        let Some(ref u16_tbl) = self.entries_u16 else {
            // Fallback for out-of-[0, 1] exotic HDR LUTs.
            let mut ra = [0.0f32; 4];
            let mut ga = [0.0f32; 4];
            let mut ba = [0.0f32; 4];
            vst1q_f32(ra.as_mut_ptr(), r);
            vst1q_f32(ga.as_mut_ptr(), g);
            vst1q_f32(ba.as_mut_ptr(), b);
            for i in 0..4 {
                let graded = self.eval_tetrahedral([ra[i], ga[i], ba[i]]);
                if lut_intensity >= 0.999 {
                    ra[i] = graded[0].clamp(0.0, 1.0);
                    ga[i] = graded[1].clamp(0.0, 1.0);
                    ba[i] = graded[2].clamp(0.0, 1.0);
                } else {
                    ra[i] = (ra[i] + (graded[0] - ra[i]) * lut_intensity).clamp(0.0, 1.0);
                    ga[i] = (ga[i] + (graded[1] - ga[i]) * lut_intensity).clamp(0.0, 1.0);
                    ba[i] = (ba[i] + (graded[2] - ba[i]) * lut_intensity).clamp(0.0, 1.0);
                }
            }
            return (
                vld1q_f32(ra.as_ptr()),
                vld1q_f32(ga.as_ptr()),
                vld1q_f32(ba.as_ptr()),
            );
        };

        let n = self.size;
        let s1 = n;
        let s2 = n * n;
        let s_all = 1 + s1 + s2;
        debug_assert_eq!(u16_tbl.len(), n * n * n);

        let v_zero = vdupq_n_f32(0.0);
        let v_one = vdupq_n_f32(1.0);
        let v_nm1 = vdupq_n_f32((n - 1) as f32);
        let v_nm2 = vdupq_n_u32((n - 2) as u32);
        let v_inv65535 = vdupq_n_f32(1.0 / 65535.0);

        // Compute normalized cube coordinates, integer lattice indices, and fractional weights for 4 pixels in parallel.
        let fx = vminq_f32(
            vmaxq_f32(
                vmulq_f32(
                    vsubq_f32(r, vdupq_n_f32(self.domain_min[0])),
                    vdupq_n_f32(self.inv_span[0]),
                ),
                v_zero,
            ),
            v_nm1,
        );
        let fy = vminq_f32(
            vmaxq_f32(
                vmulq_f32(
                    vsubq_f32(g, vdupq_n_f32(self.domain_min[1])),
                    vdupq_n_f32(self.inv_span[1]),
                ),
                v_zero,
            ),
            v_nm1,
        );
        let fz = vminq_f32(
            vmaxq_f32(
                vmulq_f32(
                    vsubq_f32(b, vdupq_n_f32(self.domain_min[2])),
                    vdupq_n_f32(self.inv_span[2]),
                ),
                v_zero,
            ),
            v_nm1,
        );

        let ix = vminq_u32(vcvtq_u32_f32(fx), v_nm2);
        let iy = vminq_u32(vcvtq_u32_f32(fy), v_nm2);
        let iz = vminq_u32(vcvtq_u32_f32(fz), v_nm2);

        let vfr = vsubq_f32(fx, vcvtq_f32_u32(ix));
        let vfg = vsubq_f32(fy, vcvtq_f32_u32(iy));
        let vfb = vsubq_f32(fz, vcvtq_f32_u32(iz));

        let vbase = vmlaq_u32(
            vmlaq_u32(ix, iy, vdupq_n_u32(s1 as u32)),
            iz,
            vdupq_n_u32(s2 as u32),
        );

        let mut base_a = [0u32; 4];
        let mut fr_a = [0.0f32; 4];
        let mut fg_a = [0.0f32; 4];
        let mut fb_a = [0.0f32; 4];
        vst1q_u32(base_a.as_mut_ptr(), vbase);
        vst1q_f32(fr_a.as_mut_ptr(), vfr);
        vst1q_f32(fg_a.as_mut_ptr(), vfg);
        vst1q_f32(fb_a.as_mut_ptr(), vfb);

        let ptr = u16_tbl.as_ptr() as *const u16;
        let mut out_px = [v_zero; 4];

        for k in 0..4 {
            let base = base_a[k] as usize;
            let fr = fr_a[k];
            let fg = fg_a[k];
            let fb = fb_a[k];

            let (o1, o2, w1, w2, w3) = if fr >= fg {
                if fg >= fb {
                    (1, 1 + s1, fr, fg, fb)
                } else if fr >= fb {
                    (1, 1 + s2, fr, fb, fg)
                } else {
                    (s2, 1 + s2, fb, fr, fg)
                }
            } else if fb >= fg {
                (s2, s1 + s2, fb, fg, fr)
            } else if fb >= fr {
                (s1, s1 + s2, fg, fb, fr)
            } else {
                (s1, 1 + s1, fg, fr, fb)
            };

            // SAFETY: ix, iy, iz <= n - 2 => base + 1 + s1 + s2 <= n^3 - 1 < u16_tbl.len().
            let c000 = vcvtq_f32_u32(vmovl_u16(vld1_u16(ptr.add(base * 4))));
            let c1 = vcvtq_f32_u32(vmovl_u16(vld1_u16(ptr.add((base + o1) * 4))));
            let c2 = vcvtq_f32_u32(vmovl_u16(vld1_u16(ptr.add((base + o2) * 4))));
            let c111 = vcvtq_f32_u32(vmovl_u16(vld1_u16(ptr.add((base + s_all) * 4))));

            let interp = vfmaq_f32(
                vfmaq_f32(
                    vfmaq_f32(c000, vsubq_f32(c1, c000), vdupq_n_f32(w1)),
                    vsubq_f32(c2, c1),
                    vdupq_n_f32(w2),
                ),
                vsubq_f32(c111, c2),
                vdupq_n_f32(w3),
            );
            out_px[k] = vmulq_f32(interp, v_inv65535);
        }

        // Register-only 4x4 transpose: AoS [r,g,b,0] x 4 -> SoA (r4, g4, b4).
        let t0 = vtrn1q_f32(out_px[0], out_px[1]);
        let t1 = vtrn2q_f32(out_px[0], out_px[1]);
        let t2 = vtrn1q_f32(out_px[2], out_px[3]);
        let t3 = vtrn2q_f32(out_px[2], out_px[3]);
        let mut gr = vcombine_f32(vget_low_f32(t0), vget_low_f32(t2));
        let mut gg = vcombine_f32(vget_low_f32(t1), vget_low_f32(t3));
        let mut gb = vcombine_f32(vget_high_f32(t0), vget_high_f32(t2));

        if lut_intensity < 0.999 {
            let vi = vdupq_n_f32(lut_intensity);
            gr = vfmaq_f32(r, vsubq_f32(gr, r), vi);
            gg = vfmaq_f32(g, vsubq_f32(gg, g), vi);
            gb = vfmaq_f32(b, vsubq_f32(gb, b), vi);
        }
        (
            vminq_f32(vmaxq_f32(gr, v_zero), v_one),
            vminq_f32(vmaxq_f32(gg, v_zero), v_one),
            vminq_f32(vmaxq_f32(gb, v_zero), v_one),
        )
    }
}

fn parse_3f<'a>(it: &mut impl Iterator<Item = &'a str>, name: &str) -> Result<[f32; 3]> {
    let mut a = [0.0f32; 3];
    for slot in &mut a {
        let v: f32 = it
            .next()
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| EngineError::invalid(format!("Invalid {name}")))?;
        if !v.is_finite() {
            return Err(EngineError::invalid(format!("Non-finite {name}")));
        }
        *slot = v;
    }
    if it.next().is_some() {
        return Err(EngineError::invalid(format!(
            "Unexpected trailing tokens in {name}"
        )));
    }
    Ok(a)
}

// ---------------------------------------------------------------------------
// 3x3 matrix helpers & DNG ColorMatrix -> Target RGB derivation
// ---------------------------------------------------------------------------

fn mul3x3(a: [f64; 9], b: [f64; 9]) -> [f64; 9] {
    let mut c = [0.0; 9];
    for r in 0..3 {
        for col in 0..3 {
            c[r * 3 + col] =
                a[r * 3] * b[col] + a[r * 3 + 1] * b[3 + col] + a[r * 3 + 2] * b[6 + col];
        }
    }
    c
}

fn inv3x3(m: [f64; 9]) -> Option<[f64; 9]> {
    let det = m[0] * (m[4] * m[8] - m[5] * m[7]) - m[1] * (m[3] * m[8] - m[5] * m[6])
        + m[2] * (m[3] * m[7] - m[4] * m[6]);
    if det.abs() < 1e-12 {
        return None;
    }
    let inv_d = 1.0 / det;
    Some([
        (m[4] * m[8] - m[5] * m[7]) * inv_d,
        (m[2] * m[7] - m[1] * m[8]) * inv_d,
        (m[1] * m[5] - m[2] * m[4]) * inv_d,
        (m[5] * m[6] - m[3] * m[8]) * inv_d,
        (m[0] * m[8] - m[2] * m[6]) * inv_d,
        (m[2] * m[3] - m[0] * m[5]) * inv_d,
        (m[3] * m[7] - m[4] * m[6]) * inv_d,
        (m[1] * m[6] - m[0] * m[7]) * inv_d,
        (m[0] * m[4] - m[1] * m[3]) * inv_d,
    ])
}

/// Exact LibRaw `xyz_rgb` (sRGB -> XYZ D65) matrix.
const SRGB_TO_XYZ_D65: [f64; 9] = [
    0.412453, 0.357580, 0.180423, 0.212671, 0.715160, 0.072169, 0.019334, 0.119193, 0.950227,
];

/// Exact ITU-R BT.2020 (Rec.2020 -> XYZ D65) matrix (matches LibRaw `output_color = 8`).
const REC2020_TO_XYZ_D65: [f64; 9] = [
    0.6369580, 0.1446169, 0.1688810, 0.2627002, 0.6779981, 0.0593017, 0.0000000, 0.0280727,
    1.0609851,
];

const IDENTITY_3X3: [f64; 9] = [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];

fn illuminant_kelvin(code: u16) -> f64 {
    match code {
        17 => 2856.0, // Standard light A
        18 => 4874.0, // Standard light B
        19 => 6774.0, // Standard light C
        20 => 5500.0, // D55
        21 => 6504.0, // D65
        22 => 7504.0, // D75
        23 => 5003.0, // D50
        1 | 10 => 5500.0,
        3 => 3200.0,
        _ => 6504.0,
    }
}

/// Precomputed per-frame color transform parameters (fits in a single cache line!).
#[derive(Debug, Clone, Copy)]
pub struct FrameColorParams {
    /// Per-2x2-CFA black level offset `[tl, tr, bl, br]` (in raw sensor counts).
    pub black: [f32; 4],
    /// Per-2x2-CFA normalization + WB multiplier `[tl, tr, bl, br]`:
    /// `linear_cam = ((raw - black[cell]) * scale[cell]).clamp(0.0, 1.0)`.
    pub scale: [f32; 4],
    /// Row-normalized 3x3 Camera Linear RGB -> Target Linear RGB (sRGB or Rec.2020).
    pub cam_to_target: [f32; 9],
    /// RGB -> YUV limited-range 10-bit coefficients (`[Kr, Kg, Kb]`).
    pub yuv_kr_kg_kb: [f32; 3],
    pub apply_apple_log: bool,
}

impl FrameColorParams {
    /// Derive white-balance & camera-to-target color matrix from DNG metadata and raw samples
    /// (supports both Bayer CFA single-channel and LinearRaw 3-channel interleaved RGB buffers).
    pub fn from_dng(
        meta: &DngMetadata,
        raw_samples: &[u16],
        color_mode: DngColorMode,
        dng_map: DngMap,
    ) -> Self {
        let linear_raw = meta.is_linear_raw();
        // 1. Channel WB gains [R, G, B].
        let raw_wb: [f64; 3] = match color_mode {
            DngColorMode::D65 => [1.0, 1.0, 1.0],
            DngColorMode::Camera => {
                if let Some([rn, gn, bn]) = meta.as_shot_neutral {
                    [1.0 / rn, 1.0 / gn, 1.0 / bn]
                } else if let Some([wx, wy]) = meta.as_shot_white_xy {
                    wb_from_white_xy(meta, wx, wy).unwrap_or([1.0, 1.0, 1.0])
                } else {
                    [1.0, 1.0, 1.0]
                }
            }
            DngColorMode::Auto => {
                if linear_raw {
                    estimate_auto_wb_linear_rgb(meta, raw_samples)
                } else {
                    estimate_auto_wb(meta, raw_samples)
                }
            }
        };
        // Normalize so minimum channel gain == 1.0 (matches LibRaw `no_auto_bright=1` exposure).
        let min_g = raw_wb[0].min(raw_wb[1]).min(raw_wb[2]).max(1e-6);
        let wb = [
            (raw_wb[0] / min_g) as f32,
            (raw_wb[1] / min_g) as f32,
            (raw_wb[2] / min_g) as f32,
        ];

        // 2. Highlight ceiling adjustment (`adjust_maximum(thr = 0.75)`):
        //    Real camera sensors often saturate below nominal `WhiteLevel - BlackLevel`
        //    (e.g. 0.76-0.85 of nominal full scale). Scaling the ceiling down to `data_max`
        //    when `0.75 * nom < data_max < nom` guarantees neutral highlight clipping.
        let nom_min_black = if linear_raw {
            meta.black_level[0]
                .min(meta.black_level[1])
                .min(meta.black_level[2])
        } else {
            meta.black_level
                .iter()
                .copied()
                .fold(f32::INFINITY, f32::min)
        };
        let nom_range = (meta.white_level - nom_min_black).max(1.0);
        let data_max = if linear_raw {
            compute_linear_rgb_data_max(raw_samples, &meta.black_level)
        } else {
            compute_bayer_data_max(raw_samples, meta.crop_w as usize, &meta.black_level)
        };
        let adjusted_max = if data_max > 0.0 && data_max < nom_range && data_max > nom_range * 0.75
        {
            Some(data_max)
        } else {
            None
        };

        // 3. Per-cell (Bayer) or per-RGB-channel (LinearRaw) `(black, scale)`.
        let mut scale = [0.0f32; 4];
        if linear_raw {
            for ch in 0..3 {
                let ch_nom = (meta.white_level - meta.black_level[ch]).max(1.0);
                let range = match adjusted_max {
                    Some(adj) => adj.min(ch_nom).max(1.0),
                    None => ch_nom,
                };
                scale[ch] = wb[ch] / range;
            }
        } else {
            for cell in 0..4 {
                let cell_nom = (meta.white_level - meta.black_level[cell]).max(1.0);
                let range = match adjusted_max {
                    Some(adj) => adj.min(cell_nom).max(1.0),
                    None => cell_nom,
                };
                let ch = meta.crop_cfa.0[cell] as usize;
                scale[cell] = wb[ch] / range;
            }
        }

        // 4. Camera -> Target Linear RGB 3x3 matrix (exact LibRaw `cam_xyz_coeff()` parity).
        let target_to_xyz_d65 = match dng_map {
            DngMap::None => SRGB_TO_XYZ_D65,
            DngMap::AppleLog => REC2020_TO_XYZ_D65,
        };
        let cam_to_target_f64 = derive_cam_to_target(meta, target_to_xyz_d65);
        let mut cam_to_target = [0.0f32; 9];
        for i in 0..9 {
            cam_to_target[i] = cam_to_target_f64[i] as f32;
        }

        let yuv_kr_kg_kb = match dng_map {
            DngMap::None => [0.2126, 0.7152, 0.0722], // ITU-R BT.709
            DngMap::AppleLog => [0.2627, 0.6780, 0.0593], // ITU-R BT.2020nc
        };

        Self {
            black: meta.black_level,
            scale,
            cam_to_target,
            yuv_kr_kg_kb,
            apply_apple_log: dng_map == DngMap::AppleLog,
        }
    }

    /// Apply Stage 1 linear exposure & white balance scales `[sr, sg, sb]` directly into
    /// `cam_to_target` rows (zero extra per-pixel math; preserves linear highlight headroom
    /// prior to clamping and Apple Log OETF).
    #[inline]
    pub fn with_linear_pre(mut self, scales: [f32; 3]) -> Self {
        for row in 0..3 {
            let s = scales[row];
            self.cam_to_target[row * 3] *= s;
            self.cam_to_target[row * 3 + 1] *= s;
            self.cam_to_target[row * 3 + 2] *= s;
        }
        self
    }

    /// Transform a row of demosaiced camera linear RGB into unclipped (`>= 0.0`) target linear RGB
    /// (`sRGB` or `Rec.2020`) packed as IEEE-754 binary16 `RGBA16F` (`[r, g, b, 1.0]`, 8 bytes/px)
    /// for GLES 3.0 Studio real-time grading (retaining linear highlight headroom > 1.0).
    #[inline]
    pub fn pack_linear_rgba16f_row(&self, cam_rgb_row: &[[f32; 3]], dst_rgba16f: &mut [u8]) {
        use crate::grade::f32_to_f16;
        let w = cam_rgb_row.len();
        assert!(dst_rgba16f.len() >= w * 8);
        let m = &self.cam_to_target;
        const ONE_F16: [u8; 2] = 0x3C00u16.to_le_bytes(); // 1.0 in IEEE binary16
        for (x, &px) in cam_rgb_row.iter().enumerate() {
            let r = (m[0] * px[0] + m[1] * px[1] + m[2] * px[2]).max(0.0);
            let g = (m[3] * px[0] + m[4] * px[1] + m[5] * px[2]).max(0.0);
            let b = (m[6] * px[0] + m[7] * px[1] + m[8] * px[2]).max(0.0);
            let off = x * 8;
            dst_rgba16f[off..off + 2].copy_from_slice(&f32_to_f16(r).to_le_bytes());
            dst_rgba16f[off + 2..off + 4].copy_from_slice(&f32_to_f16(g).to_le_bytes());
            dst_rgba16f[off + 4..off + 6].copy_from_slice(&f32_to_f16(b).to_le_bytes());
            dst_rgba16f[off + 6..off + 8].copy_from_slice(&ONE_F16);
        }
    }

    /// Transform a linear camera RGB triplet through 3x3 matrix, optional Apple Log OETF,
    /// and optional `.cube` 3D LUT with intensity blend -> final display/log RGB in `[0, 1]`.
    #[inline(always)]
    pub fn grade_pixel(
        &self,
        cam_rgb: [f32; 3],
        apple_lut: Option<&[u16; 65536]>,
        cube_lut: Option<&CubeLut3D>,
        lut_intensity: f32,
    ) -> [f32; 3] {
        let m = &self.cam_to_target;
        let mut r = (m[0] * cam_rgb[0] + m[1] * cam_rgb[1] + m[2] * cam_rgb[2]).clamp(0.0, 1.0);
        let mut g = (m[3] * cam_rgb[0] + m[4] * cam_rgb[1] + m[5] * cam_rgb[2]).clamp(0.0, 1.0);
        let mut b = (m[6] * cam_rgb[0] + m[7] * cam_rgb[1] + m[8] * cam_rgb[2]).clamp(0.0, 1.0);

        if let Some(alut) = apple_lut {
            r = apply_apple_log_f32(r, alut);
            g = apply_apple_log_f32(g, alut);
            b = apply_apple_log_f32(b, alut);
        }

        if let Some(lut) = cube_lut {
            if lut_intensity > 0.0 {
                let graded = lut.eval_tetrahedral([r, g, b]);
                if lut_intensity >= 0.999 {
                    r = graded[0];
                    g = graded[1];
                    b = graded[2];
                } else {
                    r += (graded[0] - r) * lut_intensity;
                    g += (graded[1] - g) * lut_intensity;
                    b += (graded[2] - b) * lut_intensity;
                }
            }
        }

        [r.clamp(0.0, 1.0), g.clamp(0.0, 1.0), b.clamp(0.0, 1.0)]
    }

    /// Convert two horizontally adjacent graded RGB pixels `(rgb0, rgb1)` directly to
    /// 10-bit limited-range YUV422 centered at `0` (`sample - 512`, ready for ProRes FDCT!).
    #[inline(always)]
    pub fn rgb_pair_to_yuv10_centered(
        &self,
        rgb0: [f32; 3],
        rgb1: [f32; 3],
    ) -> (f32, f32, f32, f32) {
        let [kr, kg, kb] = self.yuv_kr_kg_kb;
        let inv_2_1m_kb = 896.0 / (2.0 * (1.0 - kb));
        let inv_2_1m_kr = 896.0 / (2.0 * (1.0 - kr));

        let y0_n = kr * rgb0[0] + kg * rgb0[1] + kb * rgb0[2];
        let y1_n = kr * rgb1[0] + kg * rgb1[1] + kb * rgb1[2];

        // 10-bit limited range: Y in [64, 940], centered by -512 => [-448, +428].
        let y0 = (64.0 + 876.0 * y0_n).clamp(64.0, 940.0) - 512.0;
        let y1 = (64.0 + 876.0 * y1_n).clamp(64.0, 940.0) - 512.0;

        // 4:2:2 chroma pair average, centered at 512 => Cb/Cr in [-448, +448].
        let r_avg = 0.5 * (rgb0[0] + rgb1[0]);
        let b_avg = 0.5 * (rgb0[2] + rgb1[2]);
        let y_avg = 0.5 * (y0_n + y1_n);
        let cb = ((b_avg - y_avg) * inv_2_1m_kb).clamp(-448.0, 448.0);
        let cr = ((r_avg - y_avg) * inv_2_1m_kr).clamp(-448.0, 448.0);
        (y0, y1, cb, cr)
    }

    /// Fused per-row 3x3 ColorMatrix + optional Apple Log OETF + optional `.cube` 3D LUT +
    /// 10-bit limited-range centered YUV422 pack + right-edge macroblock padding.
    ///
    /// On `aarch64`, runs an 8-pixel/iter NEON kernel using `vld3q_f32`, `vfmaq_f32`,
    /// branchless full-precision float32 Apple Log (`max_err < 6e-8`, zero 128 KiB LUT misses),
    /// and single-instruction `vpaddq_f32` pairwise 4:2:2 chroma subsampling.
    #[allow(clippy::too_many_arguments)]
    #[inline]
    pub fn grade_and_pack_yuv_row(
        &self,
        cam_rgb_row: &[[f32; 3]],
        apple_lut: Option<&[u16; 65536]>,
        cube_lut: Option<&CubeLut3D>,
        lut_intensity: f32,
        y_dst: &mut [f32],
        u_dst: &mut [f32],
        v_dst: &mut [f32],
    ) {
        #[cfg(target_arch = "aarch64")]
        {
            // SAFETY: NEON (ASIMD) is mandatory on all AArch64 CPUs (Android arm64-v8a).
            unsafe {
                self.grade_and_pack_yuv_row_neon(
                    cam_rgb_row,
                    apple_lut,
                    cube_lut,
                    lut_intensity,
                    y_dst,
                    u_dst,
                    v_dst,
                );
            }
        }
        #[cfg(not(target_arch = "aarch64"))]
        {
            self.grade_and_pack_yuv_row_scalar(
                cam_rgb_row,
                apple_lut,
                cube_lut,
                lut_intensity,
                y_dst,
                u_dst,
                v_dst,
            );
        }
    }

    #[cfg(any(not(target_arch = "aarch64"), test))]
    #[allow(clippy::too_many_arguments)]
    #[inline]
    pub(crate) fn grade_and_pack_yuv_row_scalar(
        &self,
        cam_rgb_row: &[[f32; 3]],
        apple_lut: Option<&[u16; 65536]>,
        cube_lut: Option<&CubeLut3D>,
        lut_intensity: f32,
        y_dst: &mut [f32],
        u_dst: &mut [f32],
        v_dst: &mut [f32],
    ) {
        let w = cam_rgb_row.len();
        let pairs = w / 2;
        assert!(y_dst.len() >= w && u_dst.len() >= pairs && v_dst.len() >= pairs);
        for p in 0..pairs {
            let x0 = p * 2;
            let g0 = self.grade_pixel(cam_rgb_row[x0], apple_lut, cube_lut, lut_intensity);
            let g1 = self.grade_pixel(cam_rgb_row[x0 + 1], apple_lut, cube_lut, lut_intensity);
            let (y0, y1, cb, cr) = self.rgb_pair_to_yuv10_centered(g0, g1);
            y_dst[x0] = y0;
            y_dst[x0 + 1] = y1;
            u_dst[p] = cb;
            v_dst[p] = cr;
        }
        pad_yuv_right_edge(w, pairs, y_dst, u_dst, v_dst);
    }

    #[cfg(target_arch = "aarch64")]
    #[allow(clippy::too_many_arguments)]
    #[target_feature(enable = "neon")]
    unsafe fn grade_and_pack_yuv_row_neon(
        &self,
        cam_rgb_row: &[[f32; 3]],
        apple_lut: Option<&[u16; 65536]>,
        cube_lut: Option<&CubeLut3D>,
        lut_intensity: f32,
        y_dst: &mut [f32],
        u_dst: &mut [f32],
        v_dst: &mut [f32],
    ) {
        use std::arch::aarch64::*;

        let w = cam_rgb_row.len();
        let pairs = w / 2;
        assert!(y_dst.len() >= w && u_dst.len() >= pairs && v_dst.len() >= pairs);

        let m = &self.cam_to_target;
        let m0 = vdupq_n_f32(m[0]);
        let m1 = vdupq_n_f32(m[1]);
        let m2 = vdupq_n_f32(m[2]);
        let m3 = vdupq_n_f32(m[3]);
        let m4 = vdupq_n_f32(m[4]);
        let m5 = vdupq_n_f32(m[5]);
        let m6 = vdupq_n_f32(m[6]);
        let m7 = vdupq_n_f32(m[7]);
        let m8 = vdupq_n_f32(m[8]);

        let [kr, kg, kb] = self.yuv_kr_kg_kb;
        let v_kr = vdupq_n_f32(kr);
        let v_kg = vdupq_n_f32(kg);
        let v_kb = vdupq_n_f32(kb);
        // Pairwise sum (vpaddq) gives 2x average, so bake 0.5 directly into chroma scale!
        let v_cb_half = vdupq_n_f32(896.0 / (4.0 * (1.0 - kb)));
        let v_cr_half = vdupq_n_f32(896.0 / (4.0 * (1.0 - kr)));

        let v_zero = vdupq_n_f32(0.0);
        let v_one = vdupq_n_f32(1.0);
        let v_876 = vdupq_n_f32(876.0);
        let v_neg448 = vdupq_n_f32(-448.0);
        let v_428 = vdupq_n_f32(428.0);
        let v_pos448 = vdupq_n_f32(448.0);

        let do_apple = apple_lut.is_some();
        let active_lut = if lut_intensity > 0.0 { cube_lut } else { None };

        let src_f32 = cam_rgb_row.as_ptr() as *const f32;
        let y_ptr = y_dst.as_mut_ptr();
        let u_ptr = u_dst.as_mut_ptr();
        let v_ptr = v_dst.as_mut_ptr();

        let mut x = 0usize;
        while x + 8 <= w {
            // Load 8 interleaved RGB pixels as two SoA 4-pixel triples.
            let rgb0 = vld3q_f32(src_f32.add(x * 3));
            let rgb1 = vld3q_f32(src_f32.add((x + 4) * 3));

            // 3x3 Camera -> Target Linear RGB + clamp [0, 1].
            let mut r0 = vminq_f32(
                vmaxq_f32(
                    vfmaq_f32(vfmaq_f32(vmulq_f32(m0, rgb0.0), m1, rgb0.1), m2, rgb0.2),
                    v_zero,
                ),
                v_one,
            );
            let mut g0 = vminq_f32(
                vmaxq_f32(
                    vfmaq_f32(vfmaq_f32(vmulq_f32(m3, rgb0.0), m4, rgb0.1), m5, rgb0.2),
                    v_zero,
                ),
                v_one,
            );
            let mut b0 = vminq_f32(
                vmaxq_f32(
                    vfmaq_f32(vfmaq_f32(vmulq_f32(m6, rgb0.0), m7, rgb0.1), m8, rgb0.2),
                    v_zero,
                ),
                v_one,
            );

            let mut r1 = vminq_f32(
                vmaxq_f32(
                    vfmaq_f32(vfmaq_f32(vmulq_f32(m0, rgb1.0), m1, rgb1.1), m2, rgb1.2),
                    v_zero,
                ),
                v_one,
            );
            let mut g1 = vminq_f32(
                vmaxq_f32(
                    vfmaq_f32(vfmaq_f32(vmulq_f32(m3, rgb1.0), m4, rgb1.1), m5, rgb1.2),
                    v_zero,
                ),
                v_one,
            );
            let mut b1 = vminq_f32(
                vmaxq_f32(
                    vfmaq_f32(vfmaq_f32(vmulq_f32(m6, rgb1.0), m7, rgb1.1), m8, rgb1.2),
                    v_zero,
                ),
                v_one,
            );

            // Branchless full-precision float32 Apple Log OETF (zero 128 KiB LUT misses!).
            if do_apple {
                r0 = apple_log_4_neon(r0);
                g0 = apple_log_4_neon(g0);
                b0 = apple_log_4_neon(b0);
                r1 = apple_log_4_neon(r1);
                g1 = apple_log_4_neon(g1);
                b1 = apple_log_4_neon(b1);
            }

            // Optional .cube 3D LUT tetrahedral interpolation (compact u16x4 + register-only NEON!).
            if let Some(lut) = active_lut {
                (r0, g0, b0) = lut.eval_tetrahedral_4_neon(r0, g0, b0, lut_intensity);
                (r1, g1, b1) = lut.eval_tetrahedral_4_neon(r1, g1, b1, lut_intensity);
            }

            // 10-bit limited-range centered Y: clamp(64 + 876*yn, 64, 940) - 512 == clamp(876*yn - 448, -448, 428).
            let y0_n = vfmaq_f32(vfmaq_f32(vmulq_f32(v_kr, r0), v_kg, g0), v_kb, b0);
            let y1_n = vfmaq_f32(vfmaq_f32(vmulq_f32(v_kr, r1), v_kg, g1), v_kb, b1);
            let y0 = vminq_f32(vmaxq_f32(vfmaq_f32(v_neg448, v_876, y0_n), v_neg448), v_428);
            let y1 = vminq_f32(vmaxq_f32(vfmaq_f32(v_neg448, v_876, y1_n), v_neg448), v_428);
            vst1q_f32(y_ptr.add(x), y0);
            vst1q_f32(y_ptr.add(x + 4), y1);

            // 4:2:2 pairwise horizontal chroma subsampling in 3 hardware `faddp.4s` instructions!
            let r_sum = vpaddq_f32(r0, r1);
            let b_sum = vpaddq_f32(b0, b1);
            let y_sum = vpaddq_f32(y0_n, y1_n);
            let cb = vminq_f32(
                vmaxq_f32(vmulq_f32(vsubq_f32(b_sum, y_sum), v_cb_half), v_neg448),
                v_pos448,
            );
            let cr = vminq_f32(
                vmaxq_f32(vmulq_f32(vsubq_f32(r_sum, y_sum), v_cr_half), v_neg448),
                v_pos448,
            );
            vst1q_f32(u_ptr.add(x / 2), cb);
            vst1q_f32(v_ptr.add(x / 2), cr);

            x += 8;
        }

        // Scalar tail for remaining 0..3 pixel pairs.
        for p in (x / 2)..pairs {
            let x0 = p * 2;
            let g0 = self.grade_pixel(cam_rgb_row[x0], apple_lut, cube_lut, lut_intensity);
            let g1 = self.grade_pixel(cam_rgb_row[x0 + 1], apple_lut, cube_lut, lut_intensity);
            let (y0, y1, cb, cr) = self.rgb_pair_to_yuv10_centered(g0, g1);
            y_dst[x0] = y0;
            y_dst[x0 + 1] = y1;
            u_dst[p] = cb;
            v_dst[p] = cr;
        }
        pad_yuv_right_edge(w, pairs, y_dst, u_dst, v_dst);
    }

    /// Fused per-row 3x3 ColorMatrix + optional Apple Log OETF + optional `.cube` 3D LUT +
    /// 10-bit limited-range centered **YUV 4:4:4** pack + right-edge macroblock padding
    /// (for native ProRes 4444 `ap4h`, zero horizontal chroma subsampling).
    #[allow(clippy::too_many_arguments)]
    #[inline]
    pub fn grade_and_pack_yuv444_row(
        &self,
        cam_rgb_row: &[[f32; 3]],
        apple_lut: Option<&[u16; 65536]>,
        cube_lut: Option<&CubeLut3D>,
        lut_intensity: f32,
        y_dst: &mut [f32],
        u_dst: &mut [f32],
        v_dst: &mut [f32],
    ) {
        #[cfg(target_arch = "aarch64")]
        {
            // SAFETY: NEON (ASIMD) is mandatory on all AArch64 CPUs (Android arm64-v8a).
            unsafe {
                self.grade_and_pack_yuv444_row_neon(
                    cam_rgb_row,
                    apple_lut,
                    cube_lut,
                    lut_intensity,
                    y_dst,
                    u_dst,
                    v_dst,
                );
            }
        }
        #[cfg(not(target_arch = "aarch64"))]
        {
            self.grade_and_pack_yuv444_row_scalar(
                cam_rgb_row,
                apple_lut,
                cube_lut,
                lut_intensity,
                y_dst,
                u_dst,
                v_dst,
            );
        }
    }

    #[cfg(any(not(target_arch = "aarch64"), test))]
    #[allow(clippy::too_many_arguments)]
    #[inline]
    pub(crate) fn grade_and_pack_yuv444_row_scalar(
        &self,
        cam_rgb_row: &[[f32; 3]],
        apple_lut: Option<&[u16; 65536]>,
        cube_lut: Option<&CubeLut3D>,
        lut_intensity: f32,
        y_dst: &mut [f32],
        u_dst: &mut [f32],
        v_dst: &mut [f32],
    ) {
        let w = cam_rgb_row.len();
        assert!(y_dst.len() >= w && u_dst.len() >= w && v_dst.len() >= w);
        let [kr, kg, kb] = self.yuv_kr_kg_kb;
        let cb_scale = 896.0 / (2.0 * (1.0 - kb));
        let cr_scale = 896.0 / (2.0 * (1.0 - kr));
        for (x, &px) in cam_rgb_row.iter().enumerate() {
            let g = self.grade_pixel(px, apple_lut, cube_lut, lut_intensity);
            let yn = kr * g[0] + kg * g[1] + kb * g[2];
            y_dst[x] = (64.0 + 876.0 * yn).clamp(64.0, 940.0) - 512.0;
            u_dst[x] = ((g[2] - yn) * cb_scale).clamp(-448.0, 448.0);
            v_dst[x] = ((g[0] - yn) * cr_scale).clamp(-448.0, 448.0);
        }
        pad_yuv_right_edge(w, w, y_dst, u_dst, v_dst);
    }

    #[cfg(target_arch = "aarch64")]
    #[allow(clippy::too_many_arguments)]
    #[target_feature(enable = "neon")]
    unsafe fn grade_and_pack_yuv444_row_neon(
        &self,
        cam_rgb_row: &[[f32; 3]],
        apple_lut: Option<&[u16; 65536]>,
        cube_lut: Option<&CubeLut3D>,
        lut_intensity: f32,
        y_dst: &mut [f32],
        u_dst: &mut [f32],
        v_dst: &mut [f32],
    ) {
        use std::arch::aarch64::*;

        let w = cam_rgb_row.len();
        assert!(y_dst.len() >= w && u_dst.len() >= w && v_dst.len() >= w);

        let m = &self.cam_to_target;
        let m0 = vdupq_n_f32(m[0]);
        let m1 = vdupq_n_f32(m[1]);
        let m2 = vdupq_n_f32(m[2]);
        let m3 = vdupq_n_f32(m[3]);
        let m4 = vdupq_n_f32(m[4]);
        let m5 = vdupq_n_f32(m[5]);
        let m6 = vdupq_n_f32(m[6]);
        let m7 = vdupq_n_f32(m[7]);
        let m8 = vdupq_n_f32(m[8]);

        let [kr, kg, kb] = self.yuv_kr_kg_kb;
        let v_kr = vdupq_n_f32(kr);
        let v_kg = vdupq_n_f32(kg);
        let v_kb = vdupq_n_f32(kb);
        let cb_scale = 896.0 / (2.0 * (1.0 - kb));
        let cr_scale = 896.0 / (2.0 * (1.0 - kr));
        let v_cb = vdupq_n_f32(cb_scale);
        let v_cr = vdupq_n_f32(cr_scale);

        let v_zero = vdupq_n_f32(0.0);
        let v_one = vdupq_n_f32(1.0);
        let v_876 = vdupq_n_f32(876.0);
        let v_neg448 = vdupq_n_f32(-448.0);
        let v_428 = vdupq_n_f32(428.0);
        let v_pos448 = vdupq_n_f32(448.0);

        let do_apple = apple_lut.is_some();
        let active_lut = if lut_intensity > 0.0 { cube_lut } else { None };

        let src_f32 = cam_rgb_row.as_ptr() as *const f32;
        let y_ptr = y_dst.as_mut_ptr();
        let u_ptr = u_dst.as_mut_ptr();
        let v_ptr = v_dst.as_mut_ptr();

        let mut x = 0usize;
        while x + 8 <= w {
            let rgb0 = vld3q_f32(src_f32.add(x * 3));
            let rgb1 = vld3q_f32(src_f32.add((x + 4) * 3));

            let mut r0 = vminq_f32(
                vmaxq_f32(
                    vfmaq_f32(vfmaq_f32(vmulq_f32(m0, rgb0.0), m1, rgb0.1), m2, rgb0.2),
                    v_zero,
                ),
                v_one,
            );
            let mut g0 = vminq_f32(
                vmaxq_f32(
                    vfmaq_f32(vfmaq_f32(vmulq_f32(m3, rgb0.0), m4, rgb0.1), m5, rgb0.2),
                    v_zero,
                ),
                v_one,
            );
            let mut b0 = vminq_f32(
                vmaxq_f32(
                    vfmaq_f32(vfmaq_f32(vmulq_f32(m6, rgb0.0), m7, rgb0.1), m8, rgb0.2),
                    v_zero,
                ),
                v_one,
            );

            let mut r1 = vminq_f32(
                vmaxq_f32(
                    vfmaq_f32(vfmaq_f32(vmulq_f32(m0, rgb1.0), m1, rgb1.1), m2, rgb1.2),
                    v_zero,
                ),
                v_one,
            );
            let mut g1 = vminq_f32(
                vmaxq_f32(
                    vfmaq_f32(vfmaq_f32(vmulq_f32(m3, rgb1.0), m4, rgb1.1), m5, rgb1.2),
                    v_zero,
                ),
                v_one,
            );
            let mut b1 = vminq_f32(
                vmaxq_f32(
                    vfmaq_f32(vfmaq_f32(vmulq_f32(m6, rgb1.0), m7, rgb1.1), m8, rgb1.2),
                    v_zero,
                ),
                v_one,
            );

            if do_apple {
                r0 = apple_log_4_neon(r0);
                g0 = apple_log_4_neon(g0);
                b0 = apple_log_4_neon(b0);
                r1 = apple_log_4_neon(r1);
                g1 = apple_log_4_neon(g1);
                b1 = apple_log_4_neon(b1);
            }

            if let Some(lut) = active_lut {
                (r0, g0, b0) = lut.eval_tetrahedral_4_neon(r0, g0, b0, lut_intensity);
                (r1, g1, b1) = lut.eval_tetrahedral_4_neon(r1, g1, b1, lut_intensity);
            }

            let y0_n = vfmaq_f32(vfmaq_f32(vmulq_f32(v_kr, r0), v_kg, g0), v_kb, b0);
            let y1_n = vfmaq_f32(vfmaq_f32(vmulq_f32(v_kr, r1), v_kg, g1), v_kb, b1);

            let y0 = vminq_f32(vmaxq_f32(vfmaq_f32(v_neg448, v_876, y0_n), v_neg448), v_428);
            let y1 = vminq_f32(vmaxq_f32(vfmaq_f32(v_neg448, v_876, y1_n), v_neg448), v_428);
            let u0 = vminq_f32(
                vmaxq_f32(vmulq_f32(vsubq_f32(b0, y0_n), v_cb), v_neg448),
                v_pos448,
            );
            let u1 = vminq_f32(
                vmaxq_f32(vmulq_f32(vsubq_f32(b1, y1_n), v_cb), v_neg448),
                v_pos448,
            );
            let v0 = vminq_f32(
                vmaxq_f32(vmulq_f32(vsubq_f32(r0, y0_n), v_cr), v_neg448),
                v_pos448,
            );
            let v1 = vminq_f32(
                vmaxq_f32(vmulq_f32(vsubq_f32(r1, y1_n), v_cr), v_neg448),
                v_pos448,
            );

            vst1q_f32(y_ptr.add(x), y0);
            vst1q_f32(y_ptr.add(x + 4), y1);
            vst1q_f32(u_ptr.add(x), u0);
            vst1q_f32(u_ptr.add(x + 4), u1);
            vst1q_f32(v_ptr.add(x), v0);
            vst1q_f32(v_ptr.add(x + 4), v1);

            x += 8;
        }

        for (xi, &px) in cam_rgb_row.iter().enumerate().take(w).skip(x) {
            let g = self.grade_pixel(px, apple_lut, cube_lut, lut_intensity);
            let yn = kr * g[0] + kg * g[1] + kb * g[2];
            y_dst[xi] = (64.0 + 876.0 * yn).clamp(64.0, 940.0) - 512.0;
            u_dst[xi] = ((g[2] - yn) * cb_scale).clamp(-448.0, 448.0);
            v_dst[xi] = ((g[0] - yn) * cr_scale).clamp(-448.0, 448.0);
        }
        pad_yuv_right_edge(w, w, y_dst, u_dst, v_dst);
    }

    /// Fused per-row 3x3 ColorMatrix + optional Apple Log OETF + optional `.cube` 3D LUT +
    /// direct planar `AV_PIX_FMT_GBRP16LE` pack (`g_dst`, `b_dst`, `r_dst`, each `>= w * 2` bytes).
    ///
    /// On `aarch64`, runs an 8-pixel/iter NEON kernel using `vld3q_f32`, `vfmaq_f32`,
    /// branchless `apple_log_4_neon`, compact `u16x4` `eval_tetrahedral_4_neon`, and
    /// vectorized 16-bit LE planar stores so preview & ProRes 4444 match transcode color
    /// identically at NEON speed.
    #[allow(clippy::too_many_arguments)]
    #[inline]
    pub fn grade_and_pack_gbrp16_row(
        &self,
        cam_rgb_row: &[[f32; 3]],
        apple_lut: Option<&[u16; 65536]>,
        cube_lut: Option<&CubeLut3D>,
        lut_intensity: f32,
        g_dst: &mut [u8],
        b_dst: &mut [u8],
        r_dst: &mut [u8],
    ) {
        #[cfg(target_arch = "aarch64")]
        {
            // SAFETY: NEON (ASIMD) is mandatory on all AArch64 CPUs (Android arm64-v8a).
            unsafe {
                self.grade_and_pack_gbrp16_row_neon(
                    cam_rgb_row,
                    apple_lut,
                    cube_lut,
                    lut_intensity,
                    g_dst,
                    b_dst,
                    r_dst,
                );
            }
        }
        #[cfg(not(target_arch = "aarch64"))]
        {
            self.grade_and_pack_gbrp16_row_scalar(
                cam_rgb_row,
                apple_lut,
                cube_lut,
                lut_intensity,
                g_dst,
                b_dst,
                r_dst,
            );
        }
    }

    #[cfg(any(not(target_arch = "aarch64"), test))]
    #[allow(clippy::too_many_arguments)]
    #[inline]
    pub(crate) fn grade_and_pack_gbrp16_row_scalar(
        &self,
        cam_rgb_row: &[[f32; 3]],
        apple_lut: Option<&[u16; 65536]>,
        cube_lut: Option<&CubeLut3D>,
        lut_intensity: f32,
        g_dst: &mut [u8],
        b_dst: &mut [u8],
        r_dst: &mut [u8],
    ) {
        let w = cam_rgb_row.len();
        assert!(g_dst.len() >= w * 2 && b_dst.len() >= w * 2 && r_dst.len() >= w * 2);
        for (x, &px) in cam_rgb_row.iter().enumerate() {
            let graded = self.grade_pixel(px, apple_lut, cube_lut, lut_intensity);
            let rv = (graded[0] * 65535.0 + 0.5) as u16;
            let gv = (graded[1] * 65535.0 + 0.5) as u16;
            let bv = (graded[2] * 65535.0 + 0.5) as u16;
            let off = x * 2;
            g_dst[off..off + 2].copy_from_slice(&gv.to_le_bytes());
            b_dst[off..off + 2].copy_from_slice(&bv.to_le_bytes());
            r_dst[off..off + 2].copy_from_slice(&rv.to_le_bytes());
        }
    }

    #[cfg(target_arch = "aarch64")]
    #[allow(clippy::too_many_arguments)]
    #[target_feature(enable = "neon")]
    unsafe fn grade_and_pack_gbrp16_row_neon(
        &self,
        cam_rgb_row: &[[f32; 3]],
        apple_lut: Option<&[u16; 65536]>,
        cube_lut: Option<&CubeLut3D>,
        lut_intensity: f32,
        g_dst: &mut [u8],
        b_dst: &mut [u8],
        r_dst: &mut [u8],
    ) {
        use std::arch::aarch64::*;

        let w = cam_rgb_row.len();
        assert!(g_dst.len() >= w * 2 && b_dst.len() >= w * 2 && r_dst.len() >= w * 2);

        let m = &self.cam_to_target;
        let m0 = vdupq_n_f32(m[0]);
        let m1 = vdupq_n_f32(m[1]);
        let m2 = vdupq_n_f32(m[2]);
        let m3 = vdupq_n_f32(m[3]);
        let m4 = vdupq_n_f32(m[4]);
        let m5 = vdupq_n_f32(m[5]);
        let m6 = vdupq_n_f32(m[6]);
        let m7 = vdupq_n_f32(m[7]);
        let m8 = vdupq_n_f32(m[8]);

        let v_zero = vdupq_n_f32(0.0);
        let v_one = vdupq_n_f32(1.0);
        let v_65535 = vdupq_n_f32(65535.0);
        let v_05 = vdupq_n_f32(0.5);

        let do_apple = apple_lut.is_some();
        let active_lut = if lut_intensity > 0.0 { cube_lut } else { None };

        let src_f32 = cam_rgb_row.as_ptr() as *const f32;
        let g_ptr = g_dst.as_mut_ptr();
        let b_ptr = b_dst.as_mut_ptr();
        let r_ptr = r_dst.as_mut_ptr();

        let mut x = 0usize;
        while x + 8 <= w {
            let rgb0 = vld3q_f32(src_f32.add(x * 3));
            let rgb1 = vld3q_f32(src_f32.add((x + 4) * 3));

            let mut r0 = vminq_f32(
                vmaxq_f32(
                    vfmaq_f32(vfmaq_f32(vmulq_f32(m0, rgb0.0), m1, rgb0.1), m2, rgb0.2),
                    v_zero,
                ),
                v_one,
            );
            let mut g0 = vminq_f32(
                vmaxq_f32(
                    vfmaq_f32(vfmaq_f32(vmulq_f32(m3, rgb0.0), m4, rgb0.1), m5, rgb0.2),
                    v_zero,
                ),
                v_one,
            );
            let mut b0 = vminq_f32(
                vmaxq_f32(
                    vfmaq_f32(vfmaq_f32(vmulq_f32(m6, rgb0.0), m7, rgb0.1), m8, rgb0.2),
                    v_zero,
                ),
                v_one,
            );

            let mut r1 = vminq_f32(
                vmaxq_f32(
                    vfmaq_f32(vfmaq_f32(vmulq_f32(m0, rgb1.0), m1, rgb1.1), m2, rgb1.2),
                    v_zero,
                ),
                v_one,
            );
            let mut g1 = vminq_f32(
                vmaxq_f32(
                    vfmaq_f32(vfmaq_f32(vmulq_f32(m3, rgb1.0), m4, rgb1.1), m5, rgb1.2),
                    v_zero,
                ),
                v_one,
            );
            let mut b1 = vminq_f32(
                vmaxq_f32(
                    vfmaq_f32(vfmaq_f32(vmulq_f32(m6, rgb1.0), m7, rgb1.1), m8, rgb1.2),
                    v_zero,
                ),
                v_one,
            );

            if do_apple {
                r0 = apple_log_4_neon(r0);
                g0 = apple_log_4_neon(g0);
                b0 = apple_log_4_neon(b0);
                r1 = apple_log_4_neon(r1);
                g1 = apple_log_4_neon(g1);
                b1 = apple_log_4_neon(b1);
            }

            if let Some(lut) = active_lut {
                (r0, g0, b0) = lut.eval_tetrahedral_4_neon(r0, g0, b0, lut_intensity);
                (r1, g1, b1) = lut.eval_tetrahedral_4_neon(r1, g1, b1, lut_intensity);
            }

            r0 = vminq_f32(vmaxq_f32(r0, v_zero), v_one);
            g0 = vminq_f32(vmaxq_f32(g0, v_zero), v_one);
            b0 = vminq_f32(vmaxq_f32(b0, v_zero), v_one);
            r1 = vminq_f32(vmaxq_f32(r1, v_zero), v_one);
            g1 = vminq_f32(vmaxq_f32(g1, v_zero), v_one);
            b1 = vminq_f32(vmaxq_f32(b1, v_zero), v_one);

            let r16 = vcombine_u16(
                vqmovn_u32(vcvtq_u32_f32(vfmaq_f32(v_05, v_65535, r0))),
                vqmovn_u32(vcvtq_u32_f32(vfmaq_f32(v_05, v_65535, r1))),
            );
            let g16 = vcombine_u16(
                vqmovn_u32(vcvtq_u32_f32(vfmaq_f32(v_05, v_65535, g0))),
                vqmovn_u32(vcvtq_u32_f32(vfmaq_f32(v_05, v_65535, g1))),
            );
            let b16 = vcombine_u16(
                vqmovn_u32(vcvtq_u32_f32(vfmaq_f32(v_05, v_65535, b0))),
                vqmovn_u32(vcvtq_u32_f32(vfmaq_f32(v_05, v_65535, b1))),
            );

            let off = x * 2;
            vst1q_u8(g_ptr.add(off), vreinterpretq_u8_u16(g16));
            vst1q_u8(b_ptr.add(off), vreinterpretq_u8_u16(b16));
            vst1q_u8(r_ptr.add(off), vreinterpretq_u8_u16(r16));

            x += 8;
        }

        // Scalar tail for remaining 0..7 pixels.
        for (xi, &px) in cam_rgb_row.iter().enumerate().take(w).skip(x) {
            let graded = self.grade_pixel(px, apple_lut, cube_lut, lut_intensity);
            let rv = (graded[0] * 65535.0 + 0.5) as u16;
            let gv = (graded[1] * 65535.0 + 0.5) as u16;
            let bv = (graded[2] * 65535.0 + 0.5) as u16;
            let off = xi * 2;
            g_dst[off..off + 2].copy_from_slice(&gv.to_le_bytes());
            b_dst[off..off + 2].copy_from_slice(&bv.to_le_bytes());
            r_dst[off..off + 2].copy_from_slice(&rv.to_le_bytes());
        }
    }
}

#[inline(always)]
fn pad_yuv_right_edge(
    w: usize,
    pairs: usize,
    y_dst: &mut [f32],
    u_dst: &mut [f32],
    v_dst: &mut [f32],
) {
    if w < y_dst.len() && w >= 2 {
        let last_y = y_dst[w - 1];
        for slot in &mut y_dst[w..] {
            *slot = last_y;
        }
        let last_u = u_dst[pairs - 1];
        let last_v = v_dst[pairs - 1];
        for slot in &mut u_dst[pairs..] {
            *slot = last_u;
        }
        for slot in &mut v_dst[pairs..] {
            *slot = last_v;
        }
    }
}

/// Branchless AArch64 NEON Apple Log OETF (4 floats in parallel, `max_err = 5.27e-8`,
/// `max_diff <= 1 LSB` in 16-bit vs `apple_log_lut16()` across all 65,536 values).
#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
#[inline]
pub(crate) unsafe fn apple_log_4_neon(
    r: std::arch::aarch64::float32x4_t,
) -> std::arch::aarch64::float32x4_t {
    use std::arch::aarch64::*;

    const R0: f32 = -0.056_410_88;
    const RT: f32 = 0.01;
    const C: f32 = 47.287_113;
    const BETA: f32 = 0.009_640_52;
    const GAMMA: f32 = 0.085_504_79;
    const DELTA: f32 = 0.693_369_45;
    // 2 / (k * ln(2)) for k = 1, 3, 5, 7 with folded mantissa m in [sqrt(0.5), sqrt(2)) -> |u| <= 0.1716.
    const C1: f32 = 2.885_39;
    const C3: f32 = 0.961_796_7;
    const C5: f32 = 0.577_078_02;
    const C7: f32 = 0.412_198_58;

    let v_zero = vdupq_n_f32(0.0);
    let v_one = vdupq_n_f32(1.0);
    let v_half = vdupq_n_f32(0.5);
    let v_sqrt2 = vdupq_n_f32(std::f32::consts::SQRT_2);

    // Log branch: GAMMA * log2(r + BETA) + DELTA
    let x = vaddq_f32(r, vdupq_n_f32(BETA));
    let bits = vreinterpretq_u32_f32(x);
    let e_i = vsubq_s32(
        vreinterpretq_s32_u32(vshrq_n_u32(bits, 23)),
        vdupq_n_s32(127),
    );
    let m_raw = vreinterpretq_f32_u32(vorrq_u32(
        vandq_u32(bits, vdupq_n_u32(0x007F_FFFF)),
        vdupq_n_u32(0x3F80_0000),
    ));
    let ge = vcgeq_f32(m_raw, v_sqrt2);
    let m = vbslq_f32(ge, vmulq_f32(m_raw, v_half), m_raw);
    let e = vaddq_f32(vcvtq_f32_s32(e_i), vbslq_f32(ge, v_one, v_zero));

    let u = vdivq_f32(vsubq_f32(m, v_one), vaddq_f32(m, v_one));
    let u2 = vmulq_f32(u, u);
    let poly = vfmaq_f32(
        vdupq_n_f32(C1),
        u2,
        vfmaq_f32(
            vdupq_n_f32(C3),
            u2,
            vfmaq_f32(vdupq_n_f32(C5), u2, vdupq_n_f32(C7)),
        ),
    );
    let log2_x = vfmaq_f32(e, poly, u);
    let p_log = vfmaq_f32(vdupq_n_f32(DELTA), vdupq_n_f32(GAMMA), log2_x);

    // Toe quadratic branch: C * (r - R0)^2
    let d = vsubq_f32(r, vdupq_n_f32(R0));
    let p_quad = vmulq_f32(vdupq_n_f32(C), vmulq_f32(d, d));

    let mask = vcgeq_f32(r, vdupq_n_f32(RT));
    let out = vbslq_f32(mask, p_log, p_quad);
    vminq_f32(vmaxq_f32(out, v_zero), v_one)
}

fn estimate_auto_wb(meta: &DngMetadata, bayer: &[u16]) -> [f64; 3] {
    let w = meta.crop_w as usize;
    let h = meta.crop_h as usize;
    let mut sum = [0.0f64; 3];
    let mut cnt = [0u64; 3];
    let hi_cut = meta.white_level * 0.95;
    let step_y = 8usize;
    let step_x = 8usize;
    for y in (0..h.saturating_sub(1)).step_by(step_y) {
        let row0 = y * w;
        let row1 = (y + 1) * w;
        for x in (0..w.saturating_sub(1)).step_by(step_x) {
            let vals = [
                bayer[row0 + x] as f32,
                bayer[row0 + x + 1] as f32,
                bayer[row1 + x] as f32,
                bayer[row1 + x + 1] as f32,
            ];
            for c in 0..4 {
                if vals[c] < hi_cut {
                    let v = (vals[c] - meta.black_level[c]).max(0.0) as f64;
                    let ch = meta.crop_cfa.0[c] as usize;
                    sum[ch] += v;
                    cnt[ch] += 1;
                }
            }
        }
    }
    let mr = if cnt[0] > 0 {
        sum[0] / cnt[0] as f64
    } else {
        1.0
    };
    let mg = if cnt[1] > 0 {
        sum[1] / cnt[1] as f64
    } else {
        1.0
    };
    let mb = if cnt[2] > 0 {
        sum[2] / cnt[2] as f64
    } else {
        1.0
    };
    if mr <= 1e-6 || mg <= 1e-6 || mb <= 1e-6 {
        [1.0, 1.0, 1.0]
    } else {
        [mg / mr, 1.0, mg / mb]
    }
}

/// Compute the maximum post-black-subtraction sample across the active Bayer image,
/// matching LibRaw `subtract_black()` -> `imgdata.color.data_maximum`.
///
/// Tracks per-2x2-CFA integer maxima `[tl, tr, bl, br]` in parallel (monotone in `raw - black`)
/// so a 4096x3072 frame scans in <0.5 ms with zero float conversion in the inner loop.
fn compute_bayer_data_max(bayer: &[u16], w: usize, black: &[f32; 4]) -> f32 {
    if bayer.is_empty() || w == 0 {
        return 0.0;
    }
    let h = bayer.len() / w;
    if h == 0 {
        return 0.0;
    }

    let scan_band = |start_row: usize, slice: &[u16]| -> [u16; 4] {
        let mut m = [0u16; 4];
        let rows = slice.len() / w;
        for r in 0..rows {
            let y = start_row + r;
            let row = &slice[r * w..(r + 1) * w];
            let base = (y & 1) << 1;
            let mut m0 = m[base];
            let mut m1 = m[base | 1];
            let mut chunks = row.chunks_exact(2);
            for pair in &mut chunks {
                if pair[0] > m0 {
                    m0 = pair[0];
                }
                if pair[1] > m1 {
                    m1 = pair[1];
                }
            }
            if let Some(&last) = chunks.remainder().first() {
                if last > m0 {
                    m0 = last;
                }
            }
            m[base] = m0;
            m[base | 1] = m1;
        }
        m
    };

    let cell_max = if bayer.len() >= 65_536 && h >= 64 {
        // Chunk by 64 rows (always even!) so row parity matches `start_row` cleanly.
        let chunk_rows = 64usize;
        bayer
            .par_chunks(w * chunk_rows)
            .enumerate()
            .map(|(idx, slice)| scan_band(idx * chunk_rows, slice))
            .reduce(
                || [0u16; 4],
                |a, b| {
                    [
                        a[0].max(b[0]),
                        a[1].max(b[1]),
                        a[2].max(b[2]),
                        a[3].max(b[3]),
                    ]
                },
            )
    } else {
        scan_band(0, bayer)
    };

    let mut data_max = 0.0f32;
    for cell in 0..4 {
        let v = (cell_max[cell] as f32 - black[cell]).max(0.0);
        if v > data_max {
            data_max = v;
        }
    }
    data_max
}

fn estimate_auto_wb_linear_rgb(meta: &DngMetadata, rgb: &[u16]) -> [f64; 3] {
    let w = meta.crop_w as usize;
    let h = meta.crop_h as usize;
    if w == 0 || h == 0 || rgb.len() < w * h * 3 {
        return [1.0, 1.0, 1.0];
    }
    let step = ((w.min(h) / 128).max(1)) * 2;
    let mut sum = [0.0f64; 3];
    let mut cnt = 0u64;
    let hi = (meta.white_level * 0.98) as f64;
    let mut y = 0usize;
    while y < h {
        let mut x = 0usize;
        while x < w {
            let base = (y * w + x) * 3;
            let r = (rgb[base] as f64 - meta.black_level[0] as f64).max(0.0);
            let g = (rgb[base + 1] as f64 - meta.black_level[1] as f64).max(0.0);
            let b = (rgb[base + 2] as f64 - meta.black_level[2] as f64).max(0.0);
            if r < hi && g < hi && b < hi {
                sum[0] += r;
                sum[1] += g;
                sum[2] += b;
                cnt += 1;
            }
            x += step;
        }
        y += step;
    }
    if cnt == 0 || sum[0] <= 1e-6 || sum[1] <= 1e-6 || sum[2] <= 1e-6 {
        [1.0, 1.0, 1.0]
    } else {
        [sum[1] / sum[0], 1.0, sum[1] / sum[2]]
    }
}

fn compute_linear_rgb_data_max(rgb: &[u16], black: &[f32; 4]) -> f32 {
    if rgb.len() < 3 {
        return 0.0;
    }
    let scan = |slice: &[u16]| -> [u16; 3] {
        let mut m = [0u16; 3];
        for px in slice.chunks_exact(3) {
            if px[0] > m[0] {
                m[0] = px[0];
            }
            if px[1] > m[1] {
                m[1] = px[1];
            }
            if px[2] > m[2] {
                m[2] = px[2];
            }
        }
        m
    };
    let ch_max = if rgb.len() >= 196_608 {
        rgb.par_chunks(3 * 32_768).map(scan).reduce(
            || [0u16; 3],
            |a, b| [a[0].max(b[0]), a[1].max(b[1]), a[2].max(b[2])],
        )
    } else {
        scan(rgb)
    };
    let mut data_max = 0.0f32;
    for ch in 0..3 {
        let v = (ch_max[ch] as f32 - black[ch]).max(0.0);
        if v > data_max {
            data_max = v;
        }
    }
    data_max
}

fn choose_daylight_xyz_to_cam(meta: &DngMetadata) -> Option<[f64; 9]> {
    let chosen_cm: Option<([f64; 9], Option<[f64; 9]>)> =
        match (meta.color_matrix_1, meta.color_matrix_2) {
            (Some(cm1), Some(cm2)) => {
                let k1 = illuminant_kelvin(meta.illuminant_1);
                let k2 = illuminant_kelvin(meta.illuminant_2);
                if (k2 - 6504.0).abs() <= (k1 - 6504.0).abs() {
                    Some((cm2, meta.camera_calibration_2))
                } else {
                    Some((cm1, meta.camera_calibration_1))
                }
            }
            (Some(cm1), None) => Some((cm1, meta.camera_calibration_1)),
            (None, Some(cm2)) => Some((cm2, meta.camera_calibration_2)),
            (None, None) => None,
        };
    chosen_cm.map(|(cm, cal_opt)| {
        if let Some(cal) = cal_opt {
            mul3x3(cal, cm)
        } else {
            cm
        }
    })
}

fn wb_from_white_xy(meta: &DngMetadata, wx: f64, wy: f64) -> Option<[f64; 3]> {
    if wy <= 1e-6 {
        return None;
    }
    let xyz_to_cam = choose_daylight_xyz_to_cam(meta)?;
    let xyz = [wx / wy, 1.0, (1.0 - wx - wy) / wy];
    let r = xyz_to_cam[0] * xyz[0] + xyz_to_cam[1] * xyz[1] + xyz_to_cam[2] * xyz[2];
    let g = xyz_to_cam[3] * xyz[0] + xyz_to_cam[4] * xyz[1] + xyz_to_cam[5] * xyz[2];
    let b = xyz_to_cam[6] * xyz[0] + xyz_to_cam[7] * xyz[1] + xyz_to_cam[8] * xyz[2];
    if r > 1e-6 && g > 1e-6 && b > 1e-6 {
        Some([1.0 / r, 1.0 / g, 1.0 / b])
    } else {
        None
    }
}

fn derive_cam_to_target(meta: &DngMetadata, target_to_xyz_d65: [f64; 9]) -> [f64; 9] {
    let Some(xyz_to_cam) = choose_daylight_xyz_to_cam(meta) else {
        return IDENTITY_3X3;
    };

    // Exact LibRaw `cam_xyz_coeff()` math (verified < 1e-4 max diff on real DNGs):
    // 1. xyz_to_cam = CameraCalibration * ColorMatrix
    // 2. target_to_cam = xyz_to_cam * target_to_xyz_d65
    // 3. Row-normalize target_to_cam BEFORE inversion so D65 white maps to (1,1,1) in
    //    white-balanced camera RGB (removes un-WB'd sensor channel sensitivity ratios!).
    // 4. cam_to_target = inv(target_to_cam)
    let mut target_to_cam = mul3x3(xyz_to_cam, target_to_xyz_d65);
    for row in 0..3 {
        let s = target_to_cam[row * 3] + target_to_cam[row * 3 + 1] + target_to_cam[row * 3 + 2];
        if s.abs() > 1e-9 {
            target_to_cam[row * 3] /= s;
            target_to_cam[row * 3 + 1] /= s;
            target_to_cam[row * 3 + 2] /= s;
        }
    }

    inv3x3(target_to_cam).unwrap_or(IDENTITY_3X3)
}
