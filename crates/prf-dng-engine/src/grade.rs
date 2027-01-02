//! Primary color grading math, composite 3D LUT baker, standard `.cube` exporter,
//! and IEEE-754 binary16 helpers for Studio linear RGBA16F frames.
//!
//! Single numerical source of truth shared across:
//! * Rust RAW export (`pipeline.rs`: Stage 1 linear EV/WB + Stage 2/3 baked 65^3 LUT)
//! * Rust video export (`video_lut.rs`: Stage 1/2/3 baked 65^3 LUT in NEON YUV pass)
//! * C++ reference (`app/src/main/cpp/pf_color_ref.h`) & `scripts/test-gpu-parity.sh`
//! * Android GLES 3.0 real-time grading shader (`StudioGlRenderer.kt`)

use crate::color::CubeLut3D;
use crate::error::{EngineError, Result};
use rayon::prelude::*;
use std::fmt::Write as _;

/// Input color encoding expected by a baked composite 3D LUT.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GradeInputSpace {
    /// Only apply Stage 2 (Primary) + Stage 3 (Base LUT). Used for RAW export where Stage 1
    /// (EV/Temp/Tint) already ran in linear sensor space before Apple Log / sRGB mapping.
    WorkingOnly = 0,
    /// Standard display/Rec.709 video: linearize via gamma 2.2 -> Stage 1 EV/WB -> gamma 1/2.2
    /// -> Stage 2 Primary -> Stage 3 Base LUT.
    SrgbGamma = 1,
    /// Apple Log footage: exact inverse Apple Log OETF -> Stage 1 EV/WB -> forward Apple Log
    /// OETF -> Stage 2 Primary -> Stage 3 Base LUT. Ideal for exporting `.cube` LUTs to DaVinci
    /// Resolve or MotionCam Pro.
    AppleLog = 2,
}

impl GradeInputSpace {
    pub fn from_i32(v: i32) -> Option<Self> {
        match v {
            0 => Some(Self::WorkingOnly),
            1 => Some(Self::SrgbGamma),
            2 => Some(Self::AppleLog),
            _ => None,
        }
    }
}

/// 3-way color wheel offset (Lift / Gamma / Gain).
/// Each component is normalized to `[-1.0, +1.0]`.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct WheelValue {
    pub r: f32,
    pub g: f32,
    pub b: f32,
    pub y: f32,
}

impl WheelValue {
    #[inline]
    pub fn is_identity(&self) -> bool {
        self.r.abs() <= 1e-5 && self.g.abs() <= 1e-5 && self.b.abs() <= 1e-5 && self.y.abs() <= 1e-5
    }

    #[inline]
    pub fn sanitized(self) -> Self {
        let clean = |v: f32| {
            if v.is_finite() {
                v.clamp(-1.0, 1.0)
            } else {
                0.0
            }
        };
        Self {
            r: clean(self.r),
            g: clean(self.g),
            b: clean(self.b),
            y: clean(self.y),
        }
    }
}

/// Monotone cubic Hermite (Fritsch-Carlson) tone curve with 2..=8 control points in `[0, 1]`.
#[derive(Debug, Clone, PartialEq)]
pub struct ToneCurve {
    pub points: Vec<[f32; 2]>,
}

impl Default for ToneCurve {
    fn default() -> Self {
        Self::identity()
    }
}

impl ToneCurve {
    pub fn identity() -> Self {
        Self {
            points: vec![[0.0, 0.0], [1.0, 1.0]],
        }
    }

    #[inline]
    pub fn is_identity(&self) -> bool {
        self.points.len() == 2
            && (self.points[0][0] - 0.0).abs() <= 1e-4
            && (self.points[0][1] - 0.0).abs() <= 1e-4
            && (self.points[1][0] - 1.0).abs() <= 1e-4
            && (self.points[1][1] - 1.0).abs() <= 1e-4
    }

    /// Normalize/validate control points (2..=8, finite, clamped to `[0, 1]`, strictly increasing x).
    pub fn parse_points(raw: &str) -> Result<Self> {
        let s = raw.trim();
        if s.is_empty() {
            return Ok(Self::identity());
        }
        let mut pts: Vec<[f32; 2]> = Vec::new();
        for tok in s.split(',') {
            let pair: Vec<&str> = tok.trim().split(':').collect();
            if pair.len() != 2 {
                return Err(EngineError::invalid(format!(
                    "Invalid curve point '{tok}' (expected x:y)"
                )));
            }
            let x: f32 = pair[0]
                .trim()
                .parse()
                .map_err(|_| EngineError::invalid(format!("Invalid curve x in '{tok}'")))?;
            let y: f32 = pair[1]
                .trim()
                .parse()
                .map_err(|_| EngineError::invalid(format!("Invalid curve y in '{tok}'")))?;
            if !x.is_finite() || !y.is_finite() {
                return Err(EngineError::invalid("Non-finite curve control point"));
            }
            let xc = x.clamp(0.0, 1.0);
            let yc = y.clamp(0.0, 1.0);
            if let Some(&prev) = pts.last() {
                if xc <= prev[0] + 1e-4 {
                    return Err(EngineError::invalid(
                        "Curve control points must have strictly increasing x",
                    ));
                }
            }
            pts.push([xc, yc]);
        }
        if !(2..=8).contains(&pts.len()) {
            return Err(EngineError::invalid(format!(
                "Curve must have 2..=8 points, got {}",
                pts.len()
            )));
        }
        Ok(Self { points: pts })
    }

    pub fn format_points(&self) -> String {
        self.points
            .iter()
            .map(|p| format!("{:.4}:{:.4}", p[0].clamp(0.0, 1.0), p[1].clamp(0.0, 1.0)))
            .collect::<Vec<_>>()
            .join(",")
    }

    /// Evaluate Fritsch-Carlson monotone cubic Hermite spline (zero overshoot / ringing).
    pub fn sample_table_256(&self) -> [f32; 256] {
        let mut lut = [0.0f32; 256];
        if self.is_identity() || self.points.len() < 2 {
            for (i, v) in lut.iter_mut().enumerate() {
                *v = i as f32 / 255.0;
            }
            return lut;
        }
        let pts = &self.points;
        let n = pts.len();
        let mut deltas = vec![0.0f32; n - 1];
        for i in 0..n - 1 {
            let dx = (pts[i + 1][0] - pts[i][0]).max(1e-6);
            deltas[i] = (pts[i + 1][1] - pts[i][1]) / dx;
        }
        let mut m = vec![0.0f32; n];
        m[0] = deltas[0];
        m[n - 1] = deltas[n - 2];
        for i in 1..n - 1 {
            if deltas[i - 1] * deltas[i] <= 0.0 {
                m[i] = 0.0;
            } else {
                m[i] = 0.5 * (deltas[i - 1] + deltas[i]);
            }
        }
        for i in 0..n - 1 {
            if deltas[i].abs() < 1e-6 {
                m[i] = 0.0;
                m[i + 1] = 0.0;
            } else {
                let a = m[i] / deltas[i];
                let b = m[i + 1] / deltas[i];
                let s2 = a * a + b * b;
                if s2 > 9.0 {
                    let tau = 3.0 / s2.sqrt();
                    m[i] = tau * a * deltas[i];
                    m[i + 1] = tau * b * deltas[i];
                }
            }
        }

        let mut seg = 0usize;
        for (i, out) in lut.iter_mut().enumerate() {
            let x = i as f32 / 255.0;
            if x <= pts[0][0] {
                *out = pts[0][1].clamp(0.0, 1.0);
                continue;
            }
            if x >= pts[n - 1][0] {
                *out = pts[n - 1][1].clamp(0.0, 1.0);
                continue;
            }
            while seg + 1 < n - 1 && x > pts[seg + 1][0] {
                seg += 1;
            }
            let h = (pts[seg + 1][0] - pts[seg][0]).max(1e-6);
            let t = ((x - pts[seg][0]) / h).clamp(0.0, 1.0);
            let t2 = t * t;
            let t3 = t2 * t;
            let h00 = 2.0 * t3 - 3.0 * t2 + 1.0;
            let h10 = t3 - 2.0 * t2 + t;
            let h01 = -2.0 * t3 + 3.0 * t2;
            let h11 = t3 - t2;
            let y =
                h00 * pts[seg][1] + h10 * h * m[seg] + h01 * pts[seg + 1][1] + h11 * h * m[seg + 1];
            *out = y.clamp(0.0, 1.0);
        }
        lut
    }
}

/// 4-channel working-space tone curves (`Master / Luma`, `R`, `G`, `B`).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ToneCurves {
    pub master: ToneCurve,
    pub red: ToneCurve,
    pub green: ToneCurve,
    pub blue: ToneCurve,
}

impl ToneCurves {
    #[inline]
    pub fn is_identity(&self) -> bool {
        self.master.is_identity()
            && self.red.is_identity()
            && self.green.is_identity()
            && self.blue.is_identity()
    }
}

/// Primary + Secondary color grading recipe (supports `v1` 11-field and `v2` LGG + Curves).
#[derive(Debug, Clone, PartialEq)]
pub struct ColorGrade {
    /// Exposure adjustment in EV stops (`-4.0 .. +4.0`).
    pub exposure_ev: f32,
    /// White balance warm/cool shift (`-100.0 .. +100.0`).
    pub temperature: f32,
    /// White balance magenta/green shift (`-100.0 .. +100.0`).
    pub tint: f32,
    /// Filmic S-curve contrast around `pivot` (`-100.0 .. +100.0`).
    pub contrast: f32,
    /// Contrast pivot point (`0.10 .. 0.90`, default `0.435` for Apple Log / `0.50` Rec.709).
    pub pivot: f32,
    /// Highlight recovery / boost (`-100.0 .. +100.0`).
    pub highlights: f32,
    /// Shadow lift / crush (`-100.0 .. +100.0`).
    pub shadows: f32,
    /// White point trim (`-100.0 .. +100.0`).
    pub whites: f32,
    /// Black point trim (`-100.0 .. +100.0`).
    pub blacks: f32,
    /// Global saturation (`-100.0 .. +100.0`).
    pub saturation: f32,
    /// Skin-tone-protecting vibrance (`-100.0 .. +100.0`).
    pub vibrance: f32,
    /// ColorGrade v2: Shadow Lift color wheel (`[-1, +1]`).
    pub lift: WheelValue,
    /// ColorGrade v2: Midtone Gamma color wheel (`[-1, +1]`).
    pub gamma: WheelValue,
    /// ColorGrade v2: Highlight Gain color wheel (`[-1, +1]`).
    pub gain: WheelValue,
    /// ColorGrade v2: Master/R/G/B monotone cubic Hermite curves.
    pub curves: ToneCurves,
}

impl Default for ColorGrade {
    fn default() -> Self {
        Self {
            exposure_ev: 0.0,
            temperature: 0.0,
            tint: 0.0,
            contrast: 0.0,
            pivot: 0.435,
            highlights: 0.0,
            shadows: 0.0,
            whites: 0.0,
            blacks: 0.0,
            saturation: 0.0,
            vibrance: 0.0,
            lift: WheelValue::default(),
            gamma: WheelValue::default(),
            gain: WheelValue::default(),
            curves: ToneCurves::default(),
        }
    }
}

impl ColorGrade {
    /// True when Stage 1 (linear exposure / WB) has any non-zero effect.
    #[inline]
    pub fn has_linear_pre(&self) -> bool {
        self.exposure_ev.abs() > 1e-6 || self.temperature.abs() > 1e-6 || self.tint.abs() > 1e-6
    }

    #[inline]
    pub fn has_wheels(&self) -> bool {
        !self.lift.is_identity() || !self.gamma.is_identity() || !self.gain.is_identity()
    }

    #[inline]
    pub fn has_curves(&self) -> bool {
        !self.curves.is_identity()
    }

    #[inline]
    pub fn has_v2(&self) -> bool {
        self.has_wheels() || self.has_curves()
    }

    /// True when Stage 2 (working-space primary + LGG + curves) has any non-zero effect.
    #[inline]
    pub fn has_primary(&self) -> bool {
        self.contrast.abs() > 1e-6
            || self.highlights.abs() > 1e-6
            || self.shadows.abs() > 1e-6
            || self.whites.abs() > 1e-6
            || self.blacks.abs() > 1e-6
            || self.saturation.abs() > 1e-6
            || self.vibrance.abs() > 1e-6
            || self.has_v2()
    }

    /// True when all grading adjustments are no-ops.
    #[inline]
    pub fn is_identity(&self) -> bool {
        !self.has_linear_pre() && !self.has_primary()
    }

    /// Clamp every field to its valid contract range and replace non-finite inputs with defaults.
    pub fn sanitized(self) -> Self {
        let clean = |v: f32, lo: f32, hi: f32, def: f32| -> f32 {
            if v.is_finite() {
                v.clamp(lo, hi)
            } else {
                def
            }
        };
        Self {
            exposure_ev: clean(self.exposure_ev, -4.0, 4.0, 0.0),
            temperature: clean(self.temperature, -100.0, 100.0, 0.0),
            tint: clean(self.tint, -100.0, 100.0, 0.0),
            contrast: clean(self.contrast, -100.0, 100.0, 0.0),
            pivot: clean(self.pivot, 0.10, 0.90, 0.435),
            highlights: clean(self.highlights, -100.0, 100.0, 0.0),
            shadows: clean(self.shadows, -100.0, 100.0, 0.0),
            whites: clean(self.whites, -100.0, 100.0, 0.0),
            blacks: clean(self.blacks, -100.0, 100.0, 0.0),
            saturation: clean(self.saturation, -100.0, 100.0, 0.0),
            vibrance: clean(self.vibrance, -100.0, 100.0, 0.0),
            lift: self.lift.sanitized(),
            gamma: self.gamma.sanitized(),
            gain: self.gain.sanitized(),
            curves: self.curves,
        }
    }

    /// Parse versioned spec string:
    /// * `v1,<11 floats>`
    /// * `v2,<11 floats>,<lift r,g,b,y>,<gamma r,g,b,y>,<gain r,g,b,y>[;L=...][;R=...][;G=...][;B=...]`
    ///
    /// Empty string parses as identity default.
    pub fn parse_spec(spec: &str) -> Result<Self> {
        let s = spec.trim();
        if s.is_empty() {
            return Ok(Self::default());
        }
        let mut sections = s.split(';');
        let head = sections.next().unwrap_or("").trim();
        let parts: Vec<&str> = head.split(',').map(|p| p.trim()).collect();
        let is_v1 = parts.first() == Some(&"v1");
        let is_v2 = parts.first() == Some(&"v2");
        if (!is_v1 && !is_v2) || (is_v1 && parts.len() != 12) || (is_v2 && parts.len() != 24) {
            return Err(EngineError::invalid(format!(
                "Invalid grade spec (expected v1+11 or v2+23 floats): '{s}'"
            )));
        }
        let parse_f32 = |idx: usize, tok: &str| -> Result<f32> {
            let v: f32 = tok.parse().map_err(|_| {
                EngineError::invalid(format!("Invalid float at grade field {idx}: '{tok}'"))
            })?;
            if !v.is_finite() {
                return Err(EngineError::invalid(format!(
                    "Non-finite float at grade field {idx}"
                )));
            }
            Ok(v)
        };
        let mut vals = [0.0f32; 23];
        let count = if is_v2 { 23 } else { 11 };
        for i in 0..count {
            vals[i] = parse_f32(i, parts[i + 1])?;
        }
        let mut g = Self {
            exposure_ev: vals[0],
            temperature: vals[1],
            tint: vals[2],
            contrast: vals[3],
            pivot: vals[4],
            highlights: vals[5],
            shadows: vals[6],
            whites: vals[7],
            blacks: vals[8],
            saturation: vals[9],
            vibrance: vals[10],
            lift: if is_v2 {
                WheelValue {
                    r: vals[11],
                    g: vals[12],
                    b: vals[13],
                    y: vals[14],
                }
            } else {
                WheelValue::default()
            },
            gamma: if is_v2 {
                WheelValue {
                    r: vals[15],
                    g: vals[16],
                    b: vals[17],
                    y: vals[18],
                }
            } else {
                WheelValue::default()
            },
            gain: if is_v2 {
                WheelValue {
                    r: vals[19],
                    g: vals[20],
                    b: vals[21],
                    y: vals[22],
                }
            } else {
                WheelValue::default()
            },
            curves: ToneCurves::default(),
        };
        if is_v1 && sections.next().is_some() {
            return Err(EngineError::invalid(
                "v1 grade spec must not contain curves",
            ));
        }
        if is_v2 {
            for sec in sections {
                let sec = sec.trim();
                if sec.is_empty() {
                    continue;
                }
                let (k, v) = sec.split_once('=').ok_or_else(|| {
                    EngineError::invalid(format!("Invalid grade curve section '{sec}'"))
                })?;
                let curve = ToneCurve::parse_points(v)?;
                match k.trim() {
                    "L" => g.curves.master = curve,
                    "R" => g.curves.red = curve,
                    "G" => g.curves.green = curve,
                    "B" => g.curves.blue = curve,
                    other => {
                        return Err(EngineError::invalid(format!(
                            "Unknown grade curve channel '{other}'"
                        )));
                    }
                }
            }
        }
        Ok(g.sanitized())
    }

    /// Serialize into canonical `v1,...` (when LGG/curves are identity) or `v2,...`.
    pub fn to_spec(&self) -> String {
        let g = self.clone().sanitized();
        if !g.has_v2() {
            return format!(
                "v1,{:.4},{:.2},{:.2},{:.2},{:.4},{:.2},{:.2},{:.2},{:.2},{:.2},{:.2}",
                g.exposure_ev,
                g.temperature,
                g.tint,
                g.contrast,
                g.pivot,
                g.highlights,
                g.shadows,
                g.whites,
                g.blacks,
                g.saturation,
                g.vibrance
            );
        }
        let mut out = format!(
            "v2,{:.4},{:.2},{:.2},{:.2},{:.4},{:.2},{:.2},{:.2},{:.2},{:.2},{:.2},{:.4},{:.4},{:.4},{:.4},{:.4},{:.4},{:.4},{:.4},{:.4},{:.4},{:.4},{:.4}",
            g.exposure_ev,
            g.temperature,
            g.tint,
            g.contrast,
            g.pivot,
            g.highlights,
            g.shadows,
            g.whites,
            g.blacks,
            g.saturation,
            g.vibrance,
            g.lift.r, g.lift.g, g.lift.b, g.lift.y,
            g.gamma.r, g.gamma.g, g.gamma.b, g.gamma.y,
            g.gain.r, g.gain.g, g.gain.b, g.gain.y,
        );
        if !g.curves.master.is_identity() {
            let _ = write!(out, ";L={}", g.curves.master.format_points());
        }
        if !g.curves.red.is_identity() {
            let _ = write!(out, ";R={}", g.curves.red.format_points());
        }
        if !g.curves.green.is_identity() {
            let _ = write!(out, ";G={}", g.curves.green.format_points());
        }
        if !g.curves.blue.is_identity() {
            let _ = write!(out, ";B={}", g.curves.blue.format_points());
        }
        out
    }

    /// Luminance-normalized linear white balance multipliers `[R, G, B]` for `(temperature, tint)`.
    #[inline]
    pub fn linear_wb_gains(&self) -> [f32; 3] {
        let t = self.temperature.clamp(-100.0, 100.0) * 0.01;
        let n = self.tint.clamp(-100.0, 100.0) * 0.01;
        if t.abs() <= 1e-6 && n.abs() <= 1e-6 {
            return [1.0, 1.0, 1.0];
        }
        let gr = (0.35 * t + 0.15 * n).exp2();
        let gg = (-0.20 * n).exp2();
        let gb = (-0.35 * t + 0.15 * n).exp2();
        let luma = (0.2126 * gr + 0.7152 * gg + 0.0722 * gb).max(1e-6);
        [gr / luma, gg / luma, gb / luma]
    }

    /// Combined Stage 1 linear multipliers `2^EV * wb_gains` for `[R, G, B]`.
    #[inline]
    pub fn linear_pre_scales(&self) -> [f32; 3] {
        if !self.has_linear_pre() {
            return [1.0, 1.0, 1.0];
        }
        let ev_mul = self.exposure_ev.clamp(-4.0, 4.0).exp2();
        let wb = self.linear_wb_gains();
        [ev_mul * wb[0], ev_mul * wb[1], ev_mul * wb[2]]
    }

    /// Apply Stage 2 working-space primary grading to RGB in `[0.0, 1.0]`.
    /// Exact mathematical parity with `pf_color_ref.h::ref_apply_primary_grade`
    /// and `StudioGlRenderer.kt` GLSL ES 3.00 fragment shader.
    #[inline]
    pub fn apply_primary(&self, rgb_in: [f32; 3]) -> [f32; 3] {
        self.apply_primary_with_curves(rgb_in, None)
    }

    #[inline]
    fn apply_primary_with_curves(
        &self,
        rgb_in: [f32; 3],
        pre_curves: Option<&PrecomputedCurves>,
    ) -> [f32; 3] {
        let mut r = rgb_in[0].clamp(0.0, 1.0);
        let mut g = rgb_in[1].clamp(0.0, 1.0);
        let mut b = rgb_in[2].clamp(0.0, 1.0);

        if !self.has_primary() {
            return [r, g, b];
        }

        // 1. Blacks & Whites endpoint lift / gain (neutral-preserving, C-infinity smooth).
        let bl = self.blacks.clamp(-100.0, 100.0) * 0.01;
        let wh = self.whites.clamp(-100.0, 100.0) * 0.01;
        if bl.abs() > 1e-6 || wh.abs() > 1e-6 {
            let black_pt = -bl * 0.12;
            let white_pt = 1.0 - wh * 0.18;
            let inv_span = 1.0 / (white_pt - black_pt).max(0.25);
            r = ((r - black_pt) * inv_span).clamp(0.0, 1.0);
            g = ((g - black_pt) * inv_span).clamp(0.0, 1.0);
            b = ((b - black_pt) * inv_span).clamp(0.0, 1.0);
        }

        // 2. Filmic C^1 S-curve contrast anchored at (0,0), (pivot,pivot), (1,1).
        let ct = self.contrast.clamp(-100.0, 100.0) * 0.01;
        if ct.abs() > 1e-6 {
            let pv = self.pivot.clamp(0.10, 0.90);
            let k = (ct * 1.2).exp2();
            r = contrast_curve(r, pv, k);
            g = contrast_curve(g, pv, k);
            b = contrast_curve(b, pv, k);
        }

        // 3. Highlights & Shadows ratio-preserving tonal zone recovery (zero hue shift).
        let hi = self.highlights.clamp(-100.0, 100.0) * 0.01;
        let sh = self.shadows.clamp(-100.0, 100.0) * 0.01;
        if hi.abs() > 1e-6 || sh.abs() > 1e-6 {
            let y = luma709(r, g, b);
            let sh_mask = (1.0 - smoothstep(0.0, 0.65, y)) * smoothstep(0.0, 0.03, y);
            let hi_mask = smoothstep(0.35, 1.0, y);
            let delta =
                sh * 0.40 * sh_mask * (1.0 - y) + hi * 0.40 * hi_mask * y * (1.0 - 0.15 * y);
            let y_target = (y + delta).clamp(0.0, 1.0);
            if y > 1e-5 {
                let scale = y_target / y;
                r = (r * scale).clamp(0.0, 1.0);
                g = (g * scale).clamp(0.0, 1.0);
                b = (b * scale).clamp(0.0, 1.0);
            }
        }

        // 3b. ColorGrade v2: Lift / Gamma / Gain (white-point anchored lift).
        if self.has_wheels() {
            let l_rgb = [
                (self.lift.r + self.lift.y) * 0.25,
                (self.lift.g + self.lift.y) * 0.25,
                (self.lift.b + self.lift.y) * 0.25,
            ];
            let g_exp = [
                (-(self.gamma.r + self.gamma.y) * 0.9).exp2(),
                (-(self.gamma.g + self.gamma.y) * 0.9).exp2(),
                (-(self.gamma.b + self.gamma.y) * 0.9).exp2(),
            ];
            let gn_mul = [
                (1.0 + (self.gain.r + self.gain.y) * 0.65).max(0.0),
                (1.0 + (self.gain.g + self.gain.y) * 0.65).max(0.0),
                (1.0 + (self.gain.b + self.gain.y) * 0.65).max(0.0),
            ];
            r = (r * gn_mul[0] + l_rgb[0] * (1.0 - r))
                .max(0.0)
                .powf(g_exp[0])
                .clamp(0.0, 1.0);
            g = (g * gn_mul[1] + l_rgb[1] * (1.0 - g))
                .max(0.0)
                .powf(g_exp[1])
                .clamp(0.0, 1.0);
            b = (b * gn_mul[2] + l_rgb[2] * (1.0 - b))
                .max(0.0)
                .powf(g_exp[2])
                .clamp(0.0, 1.0);
        }

        // 3c. ColorGrade v2: Monotone Cubic Hermite Tone Curves (Master -> R/G/B).
        if let Some((m_lut, r_lut, g_lut, b_lut)) = pre_curves {
            r = sample_lut256_linear(r_lut, sample_lut256_linear(m_lut, r));
            g = sample_lut256_linear(g_lut, sample_lut256_linear(m_lut, g));
            b = sample_lut256_linear(b_lut, sample_lut256_linear(m_lut, b));
        } else if self.has_curves() {
            let m_lut = self.curves.master.sample_table_256();
            let r_lut = self.curves.red.sample_table_256();
            let g_lut = self.curves.green.sample_table_256();
            let b_lut = self.curves.blue.sample_table_256();
            r = sample_lut256_linear(&r_lut, sample_lut256_linear(&m_lut, r));
            g = sample_lut256_linear(&g_lut, sample_lut256_linear(&m_lut, g));
            b = sample_lut256_linear(&b_lut, sample_lut256_linear(&m_lut, b));
        }

        // 4. Saturation & skin-tone-protecting Vibrance.
        let sat = self.saturation.clamp(-100.0, 100.0) * 0.01;
        let vib = self.vibrance.clamp(-100.0, 100.0) * 0.01;
        if sat.abs() > 1e-6 || vib.abs() > 1e-6 {
            let y = luma709(r, g, b);
            let mx = r.max(g).max(b);
            let mn = r.min(g).min(b);
            let chroma = mx - mn;
            let skin_raw = ((r - g) * 2.5).clamp(0.0, 1.0) * ((g - b) * 2.5).clamp(0.0, 1.0);
            let skin_prot = 1.0 - 0.65 * skin_raw;
            let vib_eff = if vib >= 0.0 {
                vib * (1.0 - chroma) * skin_prot
            } else {
                vib * (1.0 - 0.5 * chroma)
            };
            let sat_mul = ((1.0 + sat) * (1.0 + vib_eff)).max(0.0);
            r = (y + (r - y) * sat_mul).clamp(0.0, 1.0);
            g = (y + (g - y) * sat_mul).clamp(0.0, 1.0);
            b = (y + (b - y) * sat_mul).clamp(0.0, 1.0);
        }

        [r, g, b]
    }

    /// Evaluate the complete Stage 1 (per `input_space`) -> Stage 2 -> Stage 3 (optional base LUT)
    /// chain on one `[0, 1]` working-space RGB triplet.
    #[inline]
    pub fn apply_full(
        &self,
        rgb_in: [f32; 3],
        input_space: GradeInputSpace,
        base_lut: Option<&CubeLut3D>,
        lut_intensity: f32,
    ) -> [f32; 3] {
        self.apply_full_with_curves(rgb_in, input_space, base_lut, lut_intensity, None)
    }

    #[inline]
    fn apply_full_with_curves(
        &self,
        rgb_in: [f32; 3],
        input_space: GradeInputSpace,
        base_lut: Option<&CubeLut3D>,
        lut_intensity: f32,
        pre_curves: Option<&PrecomputedCurves>,
    ) -> [f32; 3] {
        let mut rgb = [
            rgb_in[0].clamp(0.0, 1.0),
            rgb_in[1].clamp(0.0, 1.0),
            rgb_in[2].clamp(0.0, 1.0),
        ];

        // Stage 1: linear EV / Temp / Tint (skipped when WorkingOnly or identity).
        if self.has_linear_pre() {
            let scales = self.linear_pre_scales();
            match input_space {
                GradeInputSpace::WorkingOnly => {}
                GradeInputSpace::SrgbGamma => {
                    for c in 0..3 {
                        let lin = rgb[c].max(0.0).powf(2.2);
                        let adj = (lin * scales[c]).clamp(0.0, 1.0);
                        rgb[c] = adj.powf(1.0 / 2.2);
                    }
                }
                GradeInputSpace::AppleLog => {
                    for c in 0..3 {
                        let lin = inverse_apple_log_f32(rgb[c]);
                        let adj = if lin > 0.0 {
                            (lin * scales[c]).min(1.0)
                        } else {
                            lin
                        };
                        rgb[c] = forward_apple_log_f32(adj);
                    }
                }
            }
        }

        // Stage 2: Working-space primary grade.
        rgb = self.apply_primary_with_curves(rgb, pre_curves);

        // Stage 3: Base 3D LUT with intensity blend.
        if let Some(lut) = base_lut {
            let li = lut_intensity.clamp(0.0, 1.0);
            if li > 0.0 {
                let graded = lut.eval_tetrahedral(rgb);
                if li >= 0.999 {
                    rgb = [
                        graded[0].clamp(0.0, 1.0),
                        graded[1].clamp(0.0, 1.0),
                        graded[2].clamp(0.0, 1.0),
                    ];
                } else {
                    rgb = [
                        (rgb[0] + (graded[0] - rgb[0]) * li).clamp(0.0, 1.0),
                        (rgb[1] + (graded[1] - rgb[1]) * li).clamp(0.0, 1.0),
                        (rgb[2] + (graded[2] - rgb[2]) * li).clamp(0.0, 1.0),
                    ];
                }
            }
        }

        rgb
    }

    /// Bake Stage 1 (according to `input_space`) + Stage 2 Primary + optional Stage 3 Base LUT
    /// into a single composite `CubeLut3D` (`grid_size` in `2..=65`, typically `33` or `65`).
    /// Parallelized across B-slices via rayon (< 4 ms for 33^3, < 15 ms for 65^3).
    pub fn bake_composite_lut(
        &self,
        grid_size: usize,
        input_space: GradeInputSpace,
        base_lut: Option<&CubeLut3D>,
        lut_intensity: f32,
    ) -> Result<CubeLut3D> {
        if !(2..=65).contains(&grid_size) {
            return Err(EngineError::invalid(format!(
                "Invalid composite LUT grid_size={grid_size} (expected 2..=65)"
            )));
        }
        let g = self.clone().sanitized();
        let li = lut_intensity.clamp(0.0, 1.0);
        let n = grid_size;
        let inv = 1.0f32 / (n - 1) as f32;
        let plane_sz = n * n;
        let total = plane_sz * n;

        let pre_curves: Option<PrecomputedCurves> = if g.has_curves() {
            Some((
                g.curves.master.sample_table_256(),
                g.curves.red.sample_table_256(),
                g.curves.green.sample_table_256(),
                g.curves.blue.sample_table_256(),
            ))
        } else {
            None
        };
        let mut entries = vec![[0.0f32; 3]; total];
        entries
            .par_chunks_mut(plane_sz)
            .enumerate()
            .for_each(|(bi, b_plane)| {
                let fb = bi as f32 * inv;
                for gi in 0..n {
                    let fg = gi as f32 * inv;
                    let row_off = gi * n;
                    for ri in 0..n {
                        let fr = ri as f32 * inv;
                        b_plane[row_off + ri] = g.apply_full_with_curves(
                            [fr, fg, fb],
                            input_space,
                            base_lut,
                            li,
                            pre_curves.as_ref(),
                        );
                    }
                }
            });

        CubeLut3D::from_entries(n, entries)
    }
}

type PrecomputedCurves = ([f32; 256], [f32; 256], [f32; 256], [f32; 256]);

#[inline(always)]
fn sample_lut256_linear(lut: &[f32; 256], x: f32) -> f32 {
    let f = x.clamp(0.0, 1.0) * 255.0;
    let i0 = (f.floor() as usize).min(254);
    let t = f - i0 as f32;
    (lut[i0] + (lut[i0 + 1] - lut[i0]) * t).clamp(0.0, 1.0)
}

#[inline(always)]
fn luma709(r: f32, g: f32, b: f32) -> f32 {
    0.2126 * r + 0.7152 * g + 0.0722 * b
}

#[inline(always)]
fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

#[inline(always)]
fn contrast_curve(x: f32, pivot: f32, k: f32) -> f32 {
    if x <= pivot {
        let u = (x / pivot).clamp(0.0, 1.0);
        pivot * u.powf(k)
    } else {
        let inv_p = 1.0 - pivot;
        let u = ((1.0 - x) / inv_p).clamp(0.0, 1.0);
        1.0 - inv_p * u.powf(k)
    }
}

/// Forward Apple Log OETF in float32 (exact `docs/INTERFACES.md §10.4` constants).
#[inline(always)]
pub fn forward_apple_log_f32(r: f32) -> f32 {
    const R0: f32 = -0.056_410_88;
    const RT: f32 = 0.01;
    const C: f32 = 47.287_113;
    const BETA: f32 = 0.009_640_52;
    const GAMMA: f32 = 0.085_504_79;
    const DELTA: f32 = 0.693_369_45;
    if r >= RT {
        (GAMMA * (r + BETA).max(1e-6).log2() + DELTA).clamp(0.0, 1.0)
    } else if r >= R0 {
        let d = r - R0;
        (C * d * d).clamp(0.0, 1.0)
    } else {
        0.0
    }
}

/// Exact inverse Apple Log EOTF in float32 (`docs/INTERFACES.md §10.4`).
#[inline(always)]
pub fn inverse_apple_log_f32(p: f32) -> f32 {
    const R0: f32 = -0.056_410_88;
    const RT: f32 = 0.01;
    const C: f32 = 47.287_113;
    const BETA: f32 = 0.009_640_52;
    const GAMMA: f32 = 0.085_504_79;
    const DELTA: f32 = 0.693_369_45;
    const PT: f32 = C * (RT - R0) * (RT - R0);
    let pc = p.clamp(0.0, 1.0);
    if pc >= PT {
        ((pc - DELTA) / GAMMA).exp2() - BETA
    } else {
        (pc / C).max(0.0).sqrt() + R0
    }
}

/// Format a `CubeLut3D` into standard Adobe / DaVinci Resolve / MotionCam `.cube` text
/// (R varies fastest, 6 decimal places, values clamped to `[0.0, 1.0]`).
pub fn format_cube_lut(lut: &CubeLut3D, title: &str) -> String {
    let safe_title: String = title
        .chars()
        .filter(|&c| c != '\r' && c != '\n' && c != '"')
        .take(128)
        .collect();
    let title_str = if safe_title.trim().is_empty() {
        "ProResForge Grade"
    } else {
        safe_title.trim()
    };

    // ~28 bytes per RGB line ("0.123456 0.123456 0.123456\n")
    let mut out = String::with_capacity(128 + lut.entries.len() * 28);
    let _ = writeln!(out, "# Created by ProResForge");
    let _ = writeln!(out, "TITLE \"{title_str}\"");
    let _ = writeln!(
        out,
        "DOMAIN_MIN {:.6} {:.6} {:.6}",
        lut.domain_min[0], lut.domain_min[1], lut.domain_min[2]
    );
    let _ = writeln!(
        out,
        "DOMAIN_MAX {:.6} {:.6} {:.6}",
        lut.domain_max[0], lut.domain_max[1], lut.domain_max[2]
    );
    let _ = writeln!(out, "LUT_3D_SIZE {}", lut.size);
    for &[r, g, b] in &lut.entries {
        let _ = writeln!(
            out,
            "{:.6} {:.6} {:.6}",
            r.clamp(0.0, 1.0),
            g.clamp(0.0, 1.0),
            b.clamp(0.0, 1.0)
        );
    }
    out
}

/// Write UTF-8 `.cube` text to a borrowed POSIX `fd` without closing it.
#[cfg(unix)]
pub fn write_bytes_to_borrowed_fd(fd: i32, data: &[u8]) -> Result<()> {
    use std::io::Write;
    use std::mem::ManuallyDrop;
    use std::os::unix::io::FromRawFd;

    if fd < 0 {
        return Err(EngineError::invalid("Invalid negative output fd"));
    }
    // SAFETY: Caller guarantees `fd` is an open writable descriptor; ManuallyDrop prevents closing it.
    let mut f = ManuallyDrop::new(unsafe { std::fs::File::from_raw_fd(fd) });
    f.write_all(data)
        .map_err(|e| EngineError::invalid(format!("Failed writing .cube LUT to fd: {e}")))?;
    Ok(())
}

#[cfg(not(unix))]
pub fn write_bytes_to_borrowed_fd(_fd: i32, _data: &[u8]) -> Result<()> {
    Err(EngineError::unsupported(
        "fd write is only supported on Unix platforms",
    ))
}

/// Convert finite `f32` to IEEE-754 binary16 (`GL_HALF_FLOAT`) bits (round-to-nearest-even).
/// Non-finite values clamp cleanly to `0.0` (NaN/-Inf) or `65504.0` (+Inf) so GL textures never poison.
#[inline(always)]
pub fn f32_to_f16(v: f32) -> u16 {
    if !v.is_finite() {
        return if v.is_sign_positive() && v.is_infinite() {
            0x7BFF // max finite half (65504.0)
        } else {
            0x0000
        };
    }
    let clamped = v.clamp(-65504.0, 65504.0);
    let bits = clamped.to_bits();
    let sign = ((bits >> 16) & 0x8000) as u16;
    let exp = ((bits >> 23) & 0xFF) as i32;
    let frac = bits & 0x007F_FFFF;

    if exp == 0 {
        return sign;
    }
    let new_exp = exp - 127 + 15;
    if new_exp >= 31 {
        return sign | 0x7BFF;
    }
    if new_exp <= 0 {
        if new_exp < -10 {
            return sign;
        }
        // Subnormal half-float
        let mant = frac | 0x0080_0000;
        let shift = (14 - new_exp) as u32;
        let round_bit = 1u32 << (shift - 1);
        let half_mant = (mant + round_bit - 1 + ((mant >> shift) & 1)) >> shift;
        return sign | (half_mant as u16);
    }
    // Normal half-float with round-to-nearest-even
    let round = ((frac >> 13) & 1) + 0x0FFF;
    let rounded = frac + round;
    if rounded >= 0x0080_0000 {
        let e = (new_exp + 1) as u16;
        if e >= 31 {
            return sign | 0x7BFF;
        }
        return sign | (e << 10);
    }
    sign | ((new_exp as u16) << 10) | ((rounded >> 13) as u16)
}

/// Decode IEEE-754 binary16 bits back to `f32` (for host tests & parity verification).
#[inline(always)]
pub fn f16_to_f32(h: u16) -> f32 {
    let sign = ((h as u32) & 0x8000) << 16;
    let exp = ((h >> 10) & 0x1F) as u32;
    let frac = (h & 0x03FF) as u32;
    let bits = if exp == 0 {
        if frac == 0 {
            sign
        } else {
            let mut m = frac;
            let mut e = 127 - 14;
            while (m & 0x0400) == 0 {
                m <<= 1;
                e -= 1;
            }
            m &= 0x03FF;
            sign | (e << 23) | (m << 13)
        }
    } else if exp == 31 {
        sign | 0x7F80_0000 | (frac << 13)
    } else {
        sign | ((exp + 127 - 15) << 23) | (frac << 13)
    };
    f32::from_bits(bits)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_grade_is_bit_exact() {
        let g = ColorGrade::default();
        assert!(g.is_identity());
        assert!(!g.has_linear_pre());
        assert!(!g.has_primary());
        for &(r, gr, b) in &[
            (0.0, 0.0, 0.0),
            (0.18, 0.18, 0.18),
            (0.85, 0.42, 0.19),
            (1.0, 1.0, 1.0),
        ] {
            let out = g.apply_full([r, gr, b], GradeInputSpace::SrgbGamma, None, 0.0);
            assert_eq!(out, [r, gr, b]);
            let out_log = g.apply_full([r, gr, b], GradeInputSpace::AppleLog, None, 0.0);
            assert_eq!(out_log, [r, gr, b]);
        }
    }

    #[test]
    fn grade_spec_roundtrip_and_validation() {
        let g = ColorGrade {
            exposure_ev: 1.25,
            temperature: 22.0,
            tint: -8.5,
            contrast: 30.0,
            pivot: 0.435,
            highlights: -40.0,
            shadows: 35.0,
            whites: 10.0,
            blacks: -12.0,
            saturation: 15.0,
            vibrance: 20.0,
            ..Default::default()
        };
        let spec = g.to_spec();
        let parsed = ColorGrade::parse_spec(&spec).expect("parse valid spec");
        assert!((parsed.exposure_ev - 1.25).abs() < 1e-4);
        assert!((parsed.temperature - 22.0).abs() < 1e-2);
        assert!((parsed.tint - (-8.5)).abs() < 1e-2);
        assert!((parsed.pivot - 0.435).abs() < 1e-4);
        assert!((parsed.vibrance - 20.0).abs() < 1e-2);

        assert!(ColorGrade::parse_spec("").unwrap().is_identity());
        assert!(ColorGrade::parse_spec("v2,0,0,0,0,0.5,0,0,0,0,0,0").is_err());
        assert!(ColorGrade::parse_spec("v1,0,0,0").is_err());
        assert!(ColorGrade::parse_spec("v1,NaN,0,0,0,0.5,0,0,0,0,0,0").is_err());
    }

    #[test]
    fn contrast_curve_anchors_and_monotonicity() {
        for &ct in &[-80.0f32, -30.0, 25.0, 75.0] {
            for &pv in &[0.30f32, 0.435, 0.50, 0.65] {
                let g = ColorGrade {
                    contrast: ct,
                    pivot: pv,
                    ..Default::default()
                };
                assert!((g.apply_primary([0.0, 0.0, 0.0])[0] - 0.0).abs() < 1e-6);
                assert!((g.apply_primary([pv, pv, pv])[0] - pv).abs() < 1e-6);
                assert!((g.apply_primary([1.0, 1.0, 1.0])[0] - 1.0).abs() < 1e-6);

                let mut prev = -1.0f32;
                for i in 0..=100 {
                    let x = i as f32 / 100.0;
                    let y = g.apply_primary([x, x, x])[0];
                    assert!(y >= prev - 1e-6, "non-monotonic at ct={ct} pv={pv} x={x}");
                    prev = y;
                }
            }
        }
    }

    #[test]
    fn wb_is_luma_preserving_and_saturation_minus100_is_mono() {
        let g_wb = ColorGrade {
            temperature: 45.0,
            tint: -20.0,
            ..Default::default()
        };
        let gains = g_wb.linear_wb_gains();
        let luma = 0.2126 * gains[0] + 0.7152 * gains[1] + 0.0722 * gains[2];
        assert!((luma - 1.0).abs() < 1e-5);
        assert!(
            gains[0] > gains[2],
            "positive temperature must warm R over B"
        );

        let g_mono = ColorGrade {
            saturation: -100.0,
            ..Default::default()
        };
        let out = g_mono.apply_primary([0.8, 0.4, 0.1]);
        assert!((out[0] - out[1]).abs() < 1e-6);
        assert!((out[1] - out[2]).abs() < 1e-6);
    }

    #[test]
    fn apple_log_forward_inverse_roundtrip() {
        for i in 0..=1000 {
            let r = i as f32 / 1000.0;
            let p = forward_apple_log_f32(r);
            let r2 = inverse_apple_log_f32(p);
            assert!(
                (r - r2).abs() < 1e-5,
                "Apple Log roundtrip error at r={r}: p={p} r2={r2}"
            );
        }
    }

    #[test]
    fn composite_lut_matches_direct_eval_and_cube_roundtrip() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../sample-luts");
        let base = CubeLut3D::from_file(root.join("golden_hour_17.cube").to_str().unwrap())
            .expect("golden_hour_17.cube");

        let grade = ColorGrade {
            exposure_ev: 0.65,
            temperature: 18.0,
            tint: -6.0,
            contrast: 25.0,
            pivot: 0.435,
            highlights: -30.0,
            shadows: 25.0,
            whites: 8.0,
            blacks: -5.0,
            saturation: 12.0,
            vibrance: 18.0,
            ..Default::default()
        };

        // 1. Bake 65^3 composite LUT and verify high PSNR against direct evaluation.
        let baked65 = grade
            .bake_composite_lut(65, GradeInputSpace::AppleLog, Some(&base), 0.75)
            .expect("bake 65^3");
        let mut mse = 0.0f64;
        let mut count = 0usize;
        for bi in (2..64).step_by(5) {
            for gi in (2..64).step_by(5) {
                for ri in (2..64).step_by(5) {
                    let inp = [
                        (ri as f32 + 0.37) / 64.0,
                        (gi as f32 + 0.61) / 64.0,
                        (bi as f32 + 0.23) / 64.0,
                    ];
                    let direct =
                        grade.apply_full(inp, GradeInputSpace::AppleLog, Some(&base), 0.75);
                    let interp = baked65.eval_tetrahedral(inp);
                    for c in 0..3 {
                        let d = (direct[c] - interp[c]) as f64;
                        mse += d * d;
                        count += 1;
                    }
                }
            }
        }
        mse /= count as f64;
        let psnr = if mse <= 0.0 {
            100.0
        } else {
            -10.0 * mse.log10()
        };
        assert!(
            psnr >= 55.0,
            "65^3 composite LUT PSNR too low: {psnr:.2} dB"
        );

        // 2. Format as .cube text (33^3), re-parse via CubeLut3D::parse, verify exact roundtrip.
        let baked33 = grade
            .bake_composite_lut(33, GradeInputSpace::SrgbGamma, Some(&base), 0.75)
            .expect("bake 33^3");
        let cube_text = format_cube_lut(&baked33, "Sunset Raw Grade");
        assert!(cube_text.contains("TITLE \"Sunset Raw Grade\""));
        assert!(cube_text.contains("LUT_3D_SIZE 33"));
        let reparsed = CubeLut3D::parse(&cube_text).expect("reparse exported .cube");
        assert_eq!(reparsed.size, 33);
        assert_eq!(reparsed.entries.len(), 33 * 33 * 33);
        for (a, b) in baked33.entries.iter().zip(reparsed.entries.iter()) {
            for c in 0..3 {
                assert!((a[c] - b[c]).abs() < 2e-6);
            }
        }
    }

    #[test]
    fn f16_conversion_roundtrip_and_non_finite() {
        for &v in &[0.0f32, 0.0001, 0.01, 0.18, 0.5, 1.0, 2.5, 16.0, 100.0] {
            let h = f32_to_f16(v);
            let back = f16_to_f32(h);
            let tol = (v * 1e-3).max(1e-5);
            assert!(
                (back - v).abs() <= tol,
                "f16 roundtrip failed for {v}: got {back}"
            );
        }
        assert_eq!(f16_to_f32(f32_to_f16(f32::NAN)), 0.0);
        assert_eq!(f16_to_f32(f32_to_f16(f32::NEG_INFINITY)), 0.0);
        assert_eq!(f16_to_f32(f32_to_f16(f32::INFINITY)), 65504.0);
    }

    #[test]
    fn ffi_grade_parse_bake_and_studio_rgba16f_parity() {
        use crate::ffi::{
            prf_rs_bake_cube_lut_alloc, prf_rs_decode_dng_gbrp16, prf_rs_decode_dng_rgba16f,
            prf_rs_free_bytes, prf_rs_grade_parse, prf_rs_lut_apply_yuv, prf_rs_lut_create_graded,
            prf_rs_lut_destroy, prf_rs_session_create, prf_rs_session_destroy,
            prf_rs_session_set_grade, PrfRsConfig, PrfRsFrameMeta, PrfRsGrade,
        };
        use std::ffi::CString;
        use std::ptr;

        let grade = ColorGrade {
            exposure_ev: -0.75,
            temperature: 15.0,
            tint: -5.0,
            contrast: 20.0,
            pivot: 0.435,
            highlights: -25.0,
            shadows: 18.0,
            whites: 5.0,
            blacks: -4.0,
            saturation: 10.0,
            vibrance: 12.0,
            ..Default::default()
        };
        let gspec_c = CString::new(grade.to_spec()).unwrap();
        let mut parsed = PrfRsGrade {
            exposure_ev: 0.0,
            temperature: 0.0,
            tint: 0.0,
            contrast: 0.0,
            pivot: 0.0,
            highlights: 0.0,
            shadows: 0.0,
            whites: 0.0,
            blacks: 0.0,
            saturation: 0.0,
            vibrance: 0.0,
        };
        let mut err = [0 as std::ffi::c_char; 256];
        unsafe {
            assert_eq!(
                prf_rs_grade_parse(gspec_c.as_ptr(), &mut parsed, err.as_mut_ptr(), err.len()),
                0
            );
            assert!((parsed.exposure_ev - (-0.75)).abs() < 1e-3);
            assert!((parsed.contrast - 20.0).abs() < 1e-2);

            // Bake .cube via alloc FFI and re-parse.
            let title_c = CString::new("MotionCam Raw Look").unwrap();
            let mut ptr_out: *mut u8 = ptr::null_mut();
            let mut len_out: usize = 0;
            assert_eq!(
                prf_rs_bake_cube_lut_alloc(
                    gspec_c.as_ptr(),
                    ptr::null(),
                    0.0,
                    2, // AppleLog
                    17,
                    title_c.as_ptr(),
                    &mut ptr_out,
                    &mut len_out,
                    err.as_mut_ptr(),
                    err.len(),
                ),
                0
            );
            assert!(!ptr_out.is_null() && len_out > 100);
            let text = std::str::from_utf8(std::slice::from_raw_parts(ptr_out, len_out)).unwrap();
            let cube = CubeLut3D::parse(text).expect("valid baked cube");
            assert_eq!(cube.size, 17);
            prf_rs_free_bytes(ptr_out, len_out);

            // Graded video LUT session (no base LUT, grade only) runs in-place on YUV420P.
            let hlut = prf_rs_lut_create_graded(
                gspec_c.as_ptr(),
                ptr::null(),
                0.0,
                1, // SrgbGamma
                2,
                err.as_mut_ptr(),
                err.len(),
            );
            assert!(!hlut.is_null());
            let mut y = vec![128u8; 16 * 16];
            let mut u = vec![128u8; 8 * 8];
            let mut v = vec![128u8; 8 * 8];
            assert_eq!(
                prf_rs_lut_apply_yuv(
                    hlut,
                    0, // YUV420P
                    16,
                    16,
                    0,
                    0,
                    y.as_mut_ptr(),
                    16,
                    u.as_mut_ptr(),
                    8,
                    v.as_mut_ptr(),
                    8,
                    err.as_mut_ptr(),
                    err.len(),
                ),
                0
            );
            // Negative EV should darken mid-gray luma below 128.
            assert!(y[0] < 120, "expected darkened luma, got {}", y[0]);
            prf_rs_lut_destroy(hlut);

            // Minimal synthetic 16x16 uncompressed 16-bit RGGB DNG -> compare RGBA16F + shader
            // math against session_set_grade + decode_dng_gbrp16 (Apple Log).
            let dng = build_minimal_test_dng(16, 16);
            let cfg = PrfRsConfig {
                out_w: 0,
                out_h: 0,
                prores_profile: 3,
                dng_quality: 1,
                dng_color: 2, // D65
                dng_map: 1,   // Apple Log
                lut_path: ptr::null(),
                lut_intensity: 0.0,
                threads: 1,
                disable_lens_shading: 0,
            };
            let sess = prf_rs_session_create(&cfg, err.as_mut_ptr(), err.len());
            assert!(!sess.is_null());

            let mut rgba16f = vec![0u8; 16 * 16 * 8];
            let mut meta = std::mem::zeroed::<PrfRsFrameMeta>();
            assert_eq!(
                prf_rs_decode_dng_rgba16f(
                    sess,
                    dng.as_ptr(),
                    dng.len(),
                    0,
                    0,
                    rgba16f.as_mut_ptr(),
                    rgba16f.len(),
                    &mut meta,
                    err.as_mut_ptr(),
                    err.len(),
                ),
                0
            );
            assert_eq!((meta.out_w, meta.out_h), (16, 16));

            assert_eq!(
                prf_rs_session_set_grade(sess, gspec_c.as_ptr(), err.as_mut_ptr(), err.len()),
                0
            );
            let mut g_plane = vec![0u8; 16 * 16 * 2];
            let mut b_plane = vec![0u8; 16 * 16 * 2];
            let mut r_plane = vec![0u8; 16 * 16 * 2];
            assert_eq!(
                prf_rs_decode_dng_gbrp16(
                    sess,
                    dng.as_ptr(),
                    dng.len(),
                    0,
                    g_plane.as_mut_ptr(),
                    32,
                    b_plane.as_mut_ptr(),
                    32,
                    r_plane.as_mut_ptr(),
                    32,
                    &mut meta,
                    err.as_mut_ptr(),
                    err.len(),
                ),
                0
            );
            prf_rs_session_destroy(sess);

            // Simulate the GLES 3.0 shader on the RGBA16F center pixel and assert tight parity.
            let idx = 8 * 16 + 8;
            let off = idx * 8;
            let lr = f16_to_f32(u16::from_le_bytes([rgba16f[off], rgba16f[off + 1]]));
            let lg = f16_to_f32(u16::from_le_bytes([rgba16f[off + 2], rgba16f[off + 3]]));
            let lb = f16_to_f32(u16::from_le_bytes([rgba16f[off + 4], rgba16f[off + 5]]));
            let scales = grade.linear_pre_scales();
            let log_rgb = [
                forward_apple_log_f32((lr * scales[0]).clamp(0.0, 1.0)),
                forward_apple_log_f32((lg * scales[1]).clamp(0.0, 1.0)),
                forward_apple_log_f32((lb * scales[2]).clamp(0.0, 1.0)),
            ];
            let gpu_rgb = grade.apply_primary(log_rgb);
            let r_ref =
                u16::from_le_bytes([r_plane[idx * 2], r_plane[idx * 2 + 1]]) as f32 / 65535.0;
            let g_ref =
                u16::from_le_bytes([g_plane[idx * 2], g_plane[idx * 2 + 1]]) as f32 / 65535.0;
            let b_ref =
                u16::from_le_bytes([b_plane[idx * 2], b_plane[idx * 2 + 1]]) as f32 / 65535.0;
            assert!(
                (gpu_rgb[0] - r_ref).abs() < 2e-3
                    && (gpu_rgb[1] - g_ref).abs() < 2e-3
                    && (gpu_rgb[2] - b_ref).abs() < 2e-3,
                "Studio RGBA16F shader vs Rust export mismatch: gpu={gpu_rgb:?} export={:?}",
                [r_ref, g_ref, b_ref]
            );
        }
    }

    #[test]
    fn cross_layer_golden_probe_matches_cpp_and_shader() {
        let g =
            ColorGrade::parse_spec("v1,0.75,24.0,-12.0,28.0,0.435,-42.0,30.0,12.0,-10.0,18.0,25.0")
                .expect("parse golden cinema spec");
        let probe = [0.42f32, 0.51f32, 0.33f32];
        let srgb = g.apply_full(probe, GradeInputSpace::SrgbGamma, None, 0.0);
        let alog = g.apply_full(probe, GradeInputSpace::AppleLog, None, 0.0);
        // Must match scripts/test-gpu-parity.sh C++ pf_color_ref.h within 1e-4
        let exp_srgb = [0.50373f32, 0.66920f32, 0.27614f32];
        let exp_alog = [0.45501f32, 0.60441f32, 0.26742f32];
        for i in 0..3 {
            assert!(
                (srgb[i] - exp_srgb[i]).abs() < 1e-4,
                "srgb[{i}] drift: got={} want={}",
                srgb[i],
                exp_srgb[i]
            );
            assert!(
                (alog[i] - exp_alog[i]).abs() < 1e-4,
                "applelog[{i}] drift: got={} want={}",
                alog[i],
                exp_alog[i]
            );
        }
    }

    #[test]
    fn v2_wheels_curves_roundtrip_and_golden_probe() {
        let g = ColorGrade {
            exposure_ev: 0.25,
            contrast: 12.0,
            pivot: 0.435,
            lift: WheelValue {
                r: -0.15,
                g: 0.02,
                b: 0.18,
                y: 0.05,
            },
            gamma: WheelValue {
                r: 0.06,
                g: 0.0,
                b: -0.04,
                y: 0.10,
            },
            gain: WheelValue {
                r: 0.20,
                g: 0.05,
                b: -0.12,
                y: 0.08,
            },
            curves: ToneCurves {
                master: ToneCurve {
                    points: vec![[0.0, 0.04], [0.25, 0.20], [0.75, 0.82], [1.0, 0.96]],
                },
                red: ToneCurve {
                    points: vec![[0.0, 0.0], [0.5, 0.56], [1.0, 1.0]],
                },
                green: ToneCurve::identity(),
                blue: ToneCurve {
                    points: vec![[0.0, 0.03], [0.5, 0.46], [1.0, 0.98]],
                },
            },
            ..Default::default()
        };

        // Emits v2 and omits identity G curve
        let spec = g.to_spec();
        assert!(spec.starts_with("v2,"));
        assert!(spec.contains(";L="));
        assert!(spec.contains(";R="));
        assert!(!spec.contains(";G="));
        assert!(spec.contains(";B="));

        let parsed = ColorGrade::parse_spec(&spec).expect("parse v2 spec");
        assert!((parsed.lift.b - 0.18).abs() < 1e-4);
        assert!((parsed.gamma.y - 0.10).abs() < 1e-4);
        assert!((parsed.gain.r - 0.20).abs() < 1e-4);
        assert_eq!(parsed.curves.master.points.len(), 4);
        assert!(parsed.curves.green.is_identity());

        // Strict rejection of malformed v2 specs
        assert!(ColorGrade::parse_spec("v2,0,0,0,0,0.435,0,0,0,0,0,0").is_err());
        assert!(ColorGrade::parse_spec(&format!("{spec};X=0:0,1:1")).is_err());
        assert!(ColorGrade::parse_spec(&format!("{spec};G=0.5:0.5,0.2:0.2")).is_err());

        // White-point anchor check for Lift alone
        let lift_only = ColorGrade {
            lift: WheelValue {
                r: 0.4,
                g: -0.2,
                b: 0.6,
                y: 0.1,
            },
            ..Default::default()
        };
        let white = lift_only.apply_primary([1.0, 1.0, 1.0]);
        assert_eq!(white, [1.0, 1.0, 1.0]);

        // Locked cross-layer golden vector (mirrored in scripts/test-gpu-parity.sh)
        let probe = [0.42f32, 0.51f32, 0.33f32];
        let out_srgb = g.apply_full(probe, GradeInputSpace::SrgbGamma, None, 0.0);
        let out_alog = g.apply_full(probe, GradeInputSpace::AppleLog, None, 0.0);
        let exp_srgb = [0.65056f32, 0.69573f32, 0.33634f32];
        let exp_alog = [0.62623f32, 0.66554f32, 0.32583f32];
        for i in 0..3 {
            assert!((out_srgb[i] - exp_srgb[i]).abs() < 1e-4);
            assert!((out_alog[i] - exp_alog[i]).abs() < 1e-4);
        }
    }

    fn build_minimal_test_dng(w: u32, h: u32) -> Vec<u8> {
        let mut buf = Vec::new();
        buf.extend_from_slice(b"II");
        buf.extend_from_slice(&42u16.to_le_bytes());
        buf.extend_from_slice(&8u32.to_le_bytes());
        let num_entries: u16 = 11;
        buf.extend_from_slice(&num_entries.to_le_bytes());
        let pixel_bytes = w * h * 2;
        let data_off = 8u32 + 2 + (num_entries as u32) * 12 + 4;
        let mut entry = |tag: u16, typ: u16, cnt: u32, val: u32| {
            buf.extend_from_slice(&tag.to_le_bytes());
            buf.extend_from_slice(&typ.to_le_bytes());
            buf.extend_from_slice(&cnt.to_le_bytes());
            buf.extend_from_slice(&val.to_le_bytes());
        };
        entry(256, 4, 1, w); // ImageWidth
        entry(257, 4, 1, h); // ImageLength
        entry(258, 3, 1, 16); // BitsPerSample
        entry(259, 3, 1, 1); // Compression = Uncompressed
        entry(262, 3, 1, 32803); // Photometric = CFA
        entry(273, 4, 1, data_off); // StripOffsets
        entry(277, 3, 1, 1); // SamplesPerPixel
        entry(278, 4, 1, h); // RowsPerStrip
        entry(279, 4, 1, pixel_bytes); // StripByteCounts
        entry(33421, 3, 2, (2u32) | (2u32 << 16)); // CFARepeatPatternDim = 2x2
        entry(33422, 1, 4, (1u32 << 8) | (1u32 << 16) | (2u32 << 24)); // RGGB
        buf.extend_from_slice(&0u32.to_le_bytes()); // next IFD
        debug_assert_eq!(buf.len() as u32, data_off);
        for y in 0..h {
            for x in 0..w {
                let v = ((12000 + (x * 700 + y * 500)) as u16).min(60000);
                buf.extend_from_slice(&v.to_le_bytes());
            }
        }
        buf
    }
}
