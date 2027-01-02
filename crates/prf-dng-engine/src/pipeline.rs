//! Strip-Fused CinemaDNG -> Apple ProRes 422 pipeline.
//!
//! Architecture:
//! 1. Parse TIFF/DNG IFD metadata (zero-copy).
//! 2. Parallel-unpack Bayer RAW into the session's reusable `Vec<u16>` (`~24 MiB` @ 4K,
//!    allocated once across the entire 900-frame sequence -> zero page faults).
//! 3. Derive per-frame WB & 3x3 camera-to-target matrix (`sRGB` or `Rec.2020`).
//! 4. Process all `mb_height` 16-pixel-tall strips **in parallel via rayon**:
//!    Each worker keeps a tiny `~256-512 KiB` L2-resident scratch buffer and fuses:
//!    * 5x5 Malvar-He-Cutler demosaic (or 2x2 binning for `FAST` half-size)
//!    * Optional high-quality bilinear scaling when `out_w/out_h` differs from decoded dims
//!    * 3x3 ColorMatrix + optional Apple Log OETF + optional `.cube` 3D LUT (tetrahedral)
//!    * BT.709 / BT.2020nc RGB -> 10-bit centered YUV422
//!    * NEON / vectorized 8x8 FDCT + SMPTE RDD 36 ProRes 422 slice VLC
//! 5. Gather the per-strip slices into the session's reusable `out_buf` `icpf` packet!

use crate::color::{
    apple_log_lut16, CubeLut3D, DngColorMode, DngMap, FrameColorParams, LensShadingMap,
};
use crate::demosaic::{
    demosaic_row_fine, demosaic_row_half_size_shaded, demosaic_row_malvar,
    normalize_bayer_row_padded_shaded, DngQuality,
};
use crate::error::{EngineError, Result};
use crate::grade::{ColorGrade, GradeInputSpace};
use crate::ljpeg::{unpack_dng_bayer, unpack_dng_linear_rgb};
use crate::mcraw::McrawReader;
use crate::prores::{
    assemble_icpf_frame, encode_slice_from_strip, row_slice_widths, ProresColorTags, ProresProfile,
    SliceScratch,
};
use crate::tiff_dng::{parse_dng, validate_dng_payload, DngMetadata};
use rayon::prelude::*;
use std::sync::{Arc, OnceLock};

/// Process-wide shared default Rayon thread pool used whenever `threads == 0`.
/// Avoids spawning & tearing down 8 OS threads on every single `nativePreview` frame.
pub(crate) fn shared_default_pool() -> Result<Arc<rayon::ThreadPool>> {
    static DEFAULT_POOL: OnceLock<std::result::Result<Arc<rayon::ThreadPool>, String>> =
        OnceLock::new();
    let res = DEFAULT_POOL.get_or_init(|| {
        rayon::ThreadPoolBuilder::new()
            .build()
            .map(Arc::new)
            .map_err(|e| format!("Failed to build shared rayon pool: {e}"))
    });
    match res {
        Ok(pool) => Ok(Arc::clone(pool)),
        Err(msg) => Err(EngineError::nomem(msg.clone())),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum YuvPixFmt {
    /// 8-bit limited-range 4:2:0 planar (Y, U, V).
    Yuv420p = 0,
    /// 8-bit limited-range 4:2:0 semi-planar (Y, interleaved UV).
    Nv12 = 1,
    /// 10-bit little-endian limited-range 4:2:0 planar (Y, U, V).
    Yuv420p10le = 2,
    /// 10-bit little-endian limited-range 4:2:2 planar (Y, U, V).
    Yuv422p10le = 3,
    /// 10-bit little-endian limited-range 4:4:4 planar (Y, U, V).
    Yuv444p10le = 4,
}

impl YuvPixFmt {
    pub fn from_i32(v: i32) -> Option<Self> {
        match v {
            0 => Some(Self::Yuv420p),
            1 => Some(Self::Nv12),
            2 => Some(Self::Yuv420p10le),
            3 => Some(Self::Yuv422p10le),
            4 => Some(Self::Yuv444p10le),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct PipelineConfig {
    pub out_w: u32,
    pub out_h: u32,
    pub prores_profile: ProresProfile,
    pub dng_quality: DngQuality,
    pub dng_color: DngColorMode,
    pub dng_map: DngMap,
    pub lut: Option<Arc<CubeLut3D>>,
    pub lut_intensity: f32,
    pub threads: usize,
    /// When `false`, skip optical `lensShadingMap` correction even if `.mcraw` carries one.
    pub apply_lens_shading: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct FrameMeta {
    pub raw_w: u32,
    pub raw_h: u32,
    pub out_w: u32,
    pub out_h: u32,
    pub fourcc: [u8; 4],
    pub color: ProresColorTags,
}

/// Reusable strip-fused engine session owning its rayon pool handle and frame buffers.
pub struct StripFusedSession {
    cfg: PipelineConfig,
    base_lut: Option<Arc<CubeLut3D>>,
    base_lut_intensity: f32,
    grade: ColorGrade,
    pool: Arc<rayon::ThreadPool>,
    bayer_buf: Vec<u16>,
    raw_scratch: Vec<u16>,
    /// Reusable per-MB-row encoded slice buffers (eliminates ~192 Vec alloc/free per frame!).
    row_outputs: Vec<(Vec<u16>, Vec<u8>)>,
    out_buf: Vec<u8>,
}

/// Per-worker L2-cache-resident scratch buffer (reused across all 16-row strips on a thread).
struct WorkerStripScratch {
    /// 5 sliding padded normalized Bayer rows (`w + 4` floats each) for 5x5 Malvar demosaic.
    bayer_rows: [Vec<f32>; 5],
    /// Demosaiced linear camera RGB row(s).
    rgb_row0: Vec<[f32; 3]>,
    rgb_row1: Vec<[f32; 3]>,
    rgb_scaled: Vec<[f32; 3]>,
    /// 16-row centered 10-bit YUV422 strip padded to `mb_w * 16` luma / `mb_w * 8` chroma.
    y_strip: Vec<f32>,
    u_strip: Vec<f32>,
    v_strip: Vec<f32>,
    slice_scratch: SliceScratch,
}

impl WorkerStripScratch {
    fn new(src_w: usize, dec_w: usize, out_w: usize, y_stride: usize, c_stride: usize) -> Self {
        let padded = src_w + 4;
        Self {
            bayer_rows: [
                vec![0.0; padded],
                vec![0.0; padded],
                vec![0.0; padded],
                vec![0.0; padded],
                vec![0.0; padded],
            ],
            rgb_row0: vec![[0.0; 3]; dec_w],
            rgb_row1: vec![[0.0; 3]; dec_w],
            rgb_scaled: vec![[0.0; 3]; out_w],
            y_strip: vec![0.0; 16 * y_stride],
            u_strip: vec![0.0; 16 * c_stride],
            v_strip: vec![0.0; 16 * c_stride],
            slice_scratch: SliceScratch::default(),
        }
    }
}

impl StripFusedSession {
    pub fn new(cfg: PipelineConfig) -> Result<Self> {
        let pool = if cfg.threads == 0 {
            shared_default_pool()?
        } else {
            Arc::new(
                rayon::ThreadPoolBuilder::new()
                    .num_threads(cfg.threads.min(32))
                    .build()
                    .map_err(|e| EngineError::nomem(format!("Failed to build rayon pool: {e}")))?,
            )
        };

        let base_lut = cfg.lut.clone();
        let base_lut_intensity = cfg.lut_intensity;
        Ok(Self {
            cfg,
            base_lut,
            base_lut_intensity,
            grade: ColorGrade::default(),
            pool,
            bayer_buf: Vec::new(),
            raw_scratch: Vec::new(),
            row_outputs: Vec::new(),
            out_buf: Vec::new(),
        })
    }

    /// Attach (or clear) a primary `ColorGrade` on this session.
    /// Stage 1 (linear EV/Temp/Tint) multiplies `cam_to_target` before Apple Log OETF;
    /// Stage 2 (working-space primary) + optional base `.cube` LUT are fused into one
    /// 65^3 composite `CubeLut3D` so per-frame NEON throughput stays unchanged.
    pub fn set_grade(&mut self, grade: ColorGrade) -> Result<()> {
        let g = grade.sanitized();
        if g.has_primary() {
            let baked = g.bake_composite_lut(
                65,
                GradeInputSpace::WorkingOnly,
                self.base_lut.as_deref(),
                self.base_lut_intensity,
            )?;
            self.cfg.lut = Some(Arc::new(baked));
            self.cfg.lut_intensity = 1.0;
        } else {
            self.cfg.lut = self.base_lut.clone();
            self.cfg.lut_intensity = self.base_lut_intensity;
        }
        self.grade = g;
        Ok(())
    }

    /// Compute Studio linear `RGBA16F` output dimensions `(out_w, out_h)` (both even).
    /// Bounds the **long edge** by `max_w` (when `max_w > 0`) so portrait & 4:3 RAW clips
    /// stay safely inside caller-allocated DirectByteBuffer capacity.
    pub fn rgba16f_dims(
        &self,
        raw_w: u32,
        raw_h: u32,
        force_half_size: bool,
        max_w: u32,
    ) -> (u32, u32) {
        let half = force_half_size || self.cfg.dng_quality == DngQuality::Fast;
        let (dec_w, dec_h) = if half {
            ((raw_w / 2).max(2), (raw_h / 2).max(2))
        } else {
            (raw_w.max(2), raw_h.max(2))
        };
        let long_edge = dec_w.max(dec_h);
        if max_w > 0 && long_edge > max_w {
            if dec_w >= dec_h {
                let ow = (max_w & !1).clamp(2, 8192);
                let oh = ((((dec_h as u64 * ow as u64) / dec_w.max(1) as u64) as u32) & !1)
                    .clamp(2, 8192);
                (ow, oh)
            } else {
                let oh = (max_w & !1).clamp(2, 8192);
                let ow = ((((dec_w as u64 * oh as u64) / dec_h.max(1) as u64) as u32) & !1)
                    .clamp(2, 8192);
                (ow, oh)
            }
        } else {
            ((dec_w & !1).clamp(2, 8192), (dec_h & !1).clamp(2, 8192))
        }
    }

    fn resolve_dims(&self, meta: &DngMetadata) -> Result<(u32, u32, u32, u32)> {
        self.resolve_dims_with_half(meta, false)
    }

    fn resolve_dims_with_half(
        &self,
        meta: &DngMetadata,
        force_half: bool,
    ) -> Result<(u32, u32, u32, u32)> {
        let half = force_half || self.cfg.dng_quality == DngQuality::Fast;
        let (dec_w, dec_h) = if half {
            ((meta.crop_w / 2).max(2), (meta.crop_h / 2).max(2))
        } else {
            (meta.crop_w, meta.crop_h)
        };
        let mut ow = if self.cfg.out_w > 0 {
            self.cfg.out_w
        } else {
            dec_w
        };
        let mut oh = if self.cfg.out_h > 0 {
            self.cfg.out_h
        } else {
            dec_h
        };
        ow = (ow & !1).clamp(2, 8192);
        oh = (oh & !1).clamp(2, 8192);
        if ow > u16::MAX as u32 || oh > u16::MAX as u32 {
            return Err(EngineError::invalid(
                "Output dimensions exceed ProRes u16 limit",
            ));
        }
        Ok((dec_w, dec_h, ow, oh))
    }

    fn color_tags(&self) -> ProresColorTags {
        match self.cfg.dng_map {
            DngMap::None => ProresColorTags {
                primaries: 1, // BT.709
                transfer: 1,  // BT.709
                matrix: 1,    // BT.709
            },
            DngMap::AppleLog => ProresColorTags {
                primaries: 9, // BT.2020
                transfer: 2,  // Unspecified (Apple Log)
                matrix: 9,    // BT.2020nc
            },
        }
    }

    /// Probe a DNG buffer without full encoding to verify fast-path eligibility,
    /// intact payload byte bounds, and output dimensions.
    pub fn probe(&self, dng_bytes: &[u8]) -> Result<FrameMeta> {
        let meta = parse_dng(dng_bytes)?;
        validate_dng_payload(dng_bytes, &meta)?;
        self.probe_meta(&meta, false)
    }

    /// Exact decoded `(width, height)` written by `decode_*_to_gbrp16`.
    /// When `cfg.out_w > 0 && cfg.out_h > 0`, returns the clamped even target preview dimensions
    /// (allowing `preview.cpp` to downscale linear RGB *before* running a 65³ 3D LUT);
    /// otherwise preserves natural/half-size dimensions (including odd heights like `2000x1125`).
    pub fn gbrp16_dims(&self, raw_w: u32, raw_h: u32, force_half_size: bool) -> (u32, u32) {
        if self.cfg.out_w > 0 && self.cfg.out_h > 0 {
            return (
                (self.cfg.out_w & !1).clamp(2, 8192),
                (self.cfg.out_h & !1).clamp(2, 8192),
            );
        }
        let half = force_half_size || self.cfg.dng_quality == DngQuality::Fast;
        if half {
            ((raw_w / 2).max(2), (raw_h / 2).max(2))
        } else {
            (raw_w, raw_h)
        }
    }

    /// Probe a packed `.mcraw` frame blob without decoding pixels.
    pub fn probe_mcraw_blob(
        &self,
        mc: &McrawReader,
        blob: &[u8],
        force_half: bool,
    ) -> Result<FrameMeta> {
        let (_, meta, _) = mc.parse_frame_blob(blob)?;
        self.probe_meta(&meta, force_half)
    }

    fn probe_meta(&self, meta: &DngMetadata, force_half: bool) -> Result<FrameMeta> {
        let (_dec_w, _dec_h, out_w, out_h) = self.resolve_dims_with_half(meta, force_half)?;
        Ok(FrameMeta {
            raw_w: meta.crop_w,
            raw_h: meta.crop_h,
            out_w,
            out_h,
            fourcc: self.cfg.prores_profile.fourcc(),
            color: self.color_tags(),
        })
    }

    /// Encode one raw DNG frame (Bayer CFA or LinearRaw) directly into an Apple ProRes 422 / 4444 `icpf` packet.
    /// Returns `(borrowed_icpf_slice, frame_meta)`.
    pub fn encode_dng(&mut self, dng_bytes: &[u8]) -> Result<(&[u8], FrameMeta)> {
        let meta = parse_dng(dng_bytes)?;
        validate_dng_payload(dng_bytes, &meta)?;
        let raw_buf = &mut self.bayer_buf;
        let raw_scratch = &mut self.raw_scratch;
        self.pool.install(|| {
            if meta.is_linear_raw() {
                unpack_dng_linear_rgb(dng_bytes, &meta, raw_buf, raw_scratch)
            } else {
                unpack_dng_bayer(dng_bytes, &meta, raw_buf, raw_scratch)
            }
        })?;
        self.encode_loaded_bayer(&meta)
    }

    /// Encode one MotionCam `.mcraw` packed frame blob directly into an Apple ProRes 422 `icpf` packet.
    pub fn encode_mcraw_blob(
        &mut self,
        mc: &McrawReader,
        blob: &[u8],
    ) -> Result<(&[u8], FrameMeta)> {
        let bayer_buf = &mut self.bayer_buf;
        let meta = self
            .pool
            .install(|| mc.decode_frame_blob(blob, bayer_buf))?;
        self.encode_loaded_bayer(&meta)
    }

    fn encode_loaded_bayer(&mut self, meta: &DngMetadata) -> Result<(&[u8], FrameMeta)> {
        let (dec_w_u32, dec_h_u32, out_w_u32, out_h_u32) = self.resolve_dims(meta)?;

        // 2. Compute per-frame white balance, LibRaw `adjust_maximum`, & Camera -> Target 3x3 matrix
        //    inside our dedicated thread pool so `dngthreads`/thermal limits are respected.
        let color_params = self
            .pool
            .install(|| {
                FrameColorParams::from_dng(
                    meta,
                    &self.bayer_buf,
                    self.cfg.dng_color,
                    self.cfg.dng_map,
                )
            })
            .with_linear_pre(self.grade.linear_pre_scales());
        let apple_lut = if color_params.apply_apple_log {
            Some(apple_log_lut16())
        } else {
            None
        };

        let src_w = meta.crop_w as usize;
        let src_h = meta.crop_h as usize;
        let dec_w = dec_w_u32 as usize;
        let dec_h = dec_h_u32 as usize;
        let out_w = out_w_u32 as usize;
        let out_h = out_h_u32 as usize;
        let mb_w = out_w.div_ceil(16);
        let mb_h = out_h.div_ceil(16);
        let profile = self.cfg.prores_profile;
        let is_444 = profile.is_444();
        let y_stride = mb_w * 16;
        let c_stride = if is_444 { mb_w * 16 } else { mb_w * 8 };
        let slice_widths = row_slice_widths(mb_w);
        let need_scale = out_w != dec_w || out_h != dec_h;
        let quality = self.cfg.dng_quality;

        let bayer = self.bayer_buf.as_slice();
        let linear_raw = meta.is_linear_raw();
        let cfa = meta.crop_cfa;
        let shading = if self.cfg.apply_lens_shading && !linear_raw {
            meta.lens_shading.as_ref()
        } else {
            None
        };
        let cube_lut = self.cfg.lut.as_deref();
        let lut_int = self.cfg.lut_intensity.clamp(0.0, 1.0);

        // Reuse per-MB-row slice buffers across frames (zero heap churn after frame 0!).
        if self.row_outputs.len() < mb_h {
            self.row_outputs
                .resize_with(mb_h, || (Vec::new(), Vec::new()));
        } else if self.row_outputs.len() > mb_h {
            self.row_outputs.truncate(mb_h);
        }

        // 3. Strip-Fused parallel pass over all `mb_h` macroblock rows!
        let row_outputs = &mut self.row_outputs;
        let est_row_bytes = mb_w * (profile.max_bytes_per_mb() + 24);
        self.pool.install(|| {
            row_outputs.par_iter_mut().enumerate().for_each_init(
                || WorkerStripScratch::new(src_w, dec_w, out_w, y_stride, c_stride),
                |ws, (mb_y, (sizes, bytes))| {
                    fill_yuv_strip(
                        bayer,
                        linear_raw,
                        src_w,
                        src_h,
                        dec_w,
                        dec_h,
                        out_w,
                        out_h,
                        y_stride,
                        c_stride,
                        is_444,
                        mb_y * 16,
                        need_scale,
                        quality,
                        cfa,
                        &color_params,
                        shading,
                        apple_lut,
                        cube_lut,
                        lut_int,
                        ws,
                    );

                    // Encode all slices in this 16-row macroblock strip right while in L2 cache!
                    sizes.clear();
                    if sizes.capacity() < slice_widths.len() {
                        sizes.reserve(slice_widths.len());
                    }
                    bytes.clear();
                    if bytes.capacity() < est_row_bytes {
                        bytes.reserve(est_row_bytes);
                    }
                    let mut mb_x = 0usize;
                    for &mbs in &slice_widths {
                        let sz = encode_slice_from_strip(
                            &ws.y_strip,
                            &ws.u_strip,
                            &ws.v_strip,
                            y_stride,
                            c_stride,
                            mb_x,
                            mbs,
                            profile,
                            &mut ws.slice_scratch,
                            bytes,
                        );
                        sizes.push(sz);
                        mb_x += mbs;
                    }
                },
            );
        });

        // 4. Gather per-strip slices into one contiguous SMPTE RDD 36 `icpf` ProRes packet.
        let color_tags = self.color_tags();
        assemble_icpf_frame(
            out_w_u32 as u16,
            out_h_u32 as u16,
            profile,
            color_tags,
            &self.row_outputs,
            &mut self.out_buf,
        );

        let fmeta = FrameMeta {
            raw_w: meta.crop_w,
            raw_h: meta.crop_h,
            out_w: out_w_u32,
            out_h: out_h_u32,
            fourcc: profile.fourcc(),
            color: color_tags,
        };
        Ok((self.out_buf.as_slice(), fmeta))
    }

    /// Encode one planar 10-bit YUV `AVFrame` (`YUV422P10LE` for ProRes 422 profiles, or
    /// `YUV444P10LE` for ProRes 4444 `ap4h`) directly into a SMPTE RDD 36 `icpf` packet.
    /// Used by standard video (MP4/MOV/MKV/MXF) -> ProRes transcode to replace `prores_ks`.
    #[allow(clippy::too_many_arguments)]
    pub fn encode_yuv10_frame(
        &mut self,
        pix_fmt: YuvPixFmt,
        width: u32,
        height: u32,
        color: ProresColorTags,
        plane_y: &[u8],
        stride_y: usize,
        plane_u: &[u8],
        stride_u: usize,
        plane_v: &[u8],
        stride_v: usize,
    ) -> Result<(&[u8], FrameMeta)> {
        let profile = self.cfg.prores_profile;
        let is_444 = profile.is_444();
        let expected_fmt = if is_444 {
            YuvPixFmt::Yuv444p10le
        } else {
            YuvPixFmt::Yuv422p10le
        };
        if pix_fmt != expected_fmt {
            return Err(EngineError::unsupported(format!(
                "ProRes profile {:?} expects {:?}, got {:?}",
                profile, expected_fmt, pix_fmt
            )));
        }
        if !(2..=8192).contains(&width) || !(2..=8192).contains(&height) {
            return Err(EngineError::invalid(format!(
                "Invalid ProRes dimensions {width}x{height}"
            )));
        }
        if !is_444 && (width & 1) != 0 {
            return Err(EngineError::invalid("ProRes 422 requires even width"));
        }
        let w = width as usize;
        let h = height as usize;
        let cw = if is_444 { w } else { w / 2 };
        let min_sy = w * 2;
        let min_sc = cw * 2;
        if stride_y < min_sy || stride_u < min_sc || stride_v < min_sc {
            return Err(EngineError::invalid(
                "Source YUV10 stride smaller than row width",
            ));
        }
        let need_y = h
            .checked_mul(stride_y)
            .ok_or_else(|| EngineError::invalid("Y plane size overflow"))?;
        let need_u = h
            .checked_mul(stride_u)
            .ok_or_else(|| EngineError::invalid("U plane size overflow"))?;
        let need_v = h
            .checked_mul(stride_v)
            .ok_or_else(|| EngineError::invalid("V plane size overflow"))?;
        if plane_y.len() < need_y || plane_u.len() < need_u || plane_v.len() < need_v {
            return Err(EngineError::invalid("Source YUV10 plane buffer too small"));
        }

        let mb_w = w.div_ceil(16);
        let mb_h = h.div_ceil(16);
        let y_stride = mb_w * 16;
        let c_stride = if is_444 { mb_w * 16 } else { mb_w * 8 };
        let slice_widths = row_slice_widths(mb_w);
        let est_row_bytes = mb_w * (profile.max_bytes_per_mb() + 24);

        if self.row_outputs.len() < mb_h {
            self.row_outputs
                .resize_with(mb_h, || (Vec::new(), Vec::new()));
        } else if self.row_outputs.len() > mb_h {
            self.row_outputs.truncate(mb_h);
        }

        let row_outputs = &mut self.row_outputs;
        self.pool.install(|| {
            row_outputs.par_iter_mut().enumerate().for_each_init(
                || {
                    (
                        vec![0.0f32; 16 * y_stride],
                        vec![0.0f32; 16 * c_stride],
                        vec![0.0f32; 16 * c_stride],
                        SliceScratch::default(),
                    )
                },
                |(y_strip, u_strip, v_strip, scratch), (mb_y, (sizes, bytes))| {
                    let y_start = mb_y * 16;
                    for r in 0..16 {
                        let sy = (y_start + r).min(h - 1);
                        unpack_u16le_centered(
                            &plane_y[sy * stride_y..sy * stride_y + min_sy],
                            &mut y_strip[r * y_stride..(r + 1) * y_stride],
                            w,
                        );
                        unpack_u16le_centered(
                            &plane_u[sy * stride_u..sy * stride_u + min_sc],
                            &mut u_strip[r * c_stride..(r + 1) * c_stride],
                            cw,
                        );
                        unpack_u16le_centered(
                            &plane_v[sy * stride_v..sy * stride_v + min_sc],
                            &mut v_strip[r * c_stride..(r + 1) * c_stride],
                            cw,
                        );
                    }

                    sizes.clear();
                    if sizes.capacity() < slice_widths.len() {
                        sizes.reserve(slice_widths.len());
                    }
                    bytes.clear();
                    if bytes.capacity() < est_row_bytes {
                        bytes.reserve(est_row_bytes);
                    }
                    let mut mb_x = 0usize;
                    for &mbs in &slice_widths {
                        let sz = encode_slice_from_strip(
                            y_strip, u_strip, v_strip, y_stride, c_stride, mb_x, mbs, profile,
                            scratch, bytes,
                        );
                        sizes.push(sz);
                        mb_x += mbs;
                    }
                },
            );
        });

        assemble_icpf_frame(
            width as u16,
            height as u16,
            profile,
            color,
            &self.row_outputs,
            &mut self.out_buf,
        );

        let fmeta = FrameMeta {
            raw_w: width,
            raw_h: height,
            out_w: width,
            out_h: height,
            fourcc: profile.fourcc(),
            color,
        };
        Ok((self.out_buf.as_slice(), fmeta))
    }

    /// Decode, demosaic, color-grade (3x3 ColorMatrix + optional Apple Log + optional `.cube` LUT),
    /// resize, and pack one raw DNG frame **directly** into caller-owned YUV planes (`AVFrame`),
    /// bypassing LibRaw, `AVFilterGraph`, `lut3d`, and `libswscale` for H.265 / H.264 / VP9!
    #[allow(clippy::too_many_arguments)]
    pub fn decode_dng_to_yuv(
        &mut self,
        dng_bytes: &[u8],
        pix_fmt: YuvPixFmt,
        dst_y: &mut [u8],
        stride_y: usize,
        dst_u: &mut [u8],
        stride_u: usize,
        dst_v: &mut [u8],
        stride_v: usize,
    ) -> Result<FrameMeta> {
        let meta = parse_dng(dng_bytes)?;
        validate_dng_payload(dng_bytes, &meta)?;
        let raw_buf = &mut self.bayer_buf;
        let raw_scratch = &mut self.raw_scratch;
        self.pool.install(|| {
            if meta.is_linear_raw() {
                unpack_dng_linear_rgb(dng_bytes, &meta, raw_buf, raw_scratch)
            } else {
                unpack_dng_bayer(dng_bytes, &meta, raw_buf, raw_scratch)
            }
        })?;
        self.decode_loaded_bayer_to_yuv(
            &meta, pix_fmt, dst_y, stride_y, dst_u, stride_u, dst_v, stride_v,
        )
    }

    /// Decode one MotionCam `.mcraw` packed frame blob directly into caller-owned YUV planes.
    #[allow(clippy::too_many_arguments)]
    pub fn decode_mcraw_blob_to_yuv(
        &mut self,
        mc: &McrawReader,
        blob: &[u8],
        pix_fmt: YuvPixFmt,
        dst_y: &mut [u8],
        stride_y: usize,
        dst_u: &mut [u8],
        stride_u: usize,
        dst_v: &mut [u8],
        stride_v: usize,
    ) -> Result<FrameMeta> {
        let bayer_buf = &mut self.bayer_buf;
        let meta = self
            .pool
            .install(|| mc.decode_frame_blob(blob, bayer_buf))?;
        self.decode_loaded_bayer_to_yuv(
            &meta, pix_fmt, dst_y, stride_y, dst_u, stride_u, dst_v, stride_v,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn decode_loaded_bayer_to_yuv(
        &mut self,
        meta: &DngMetadata,
        pix_fmt: YuvPixFmt,
        dst_y: &mut [u8],
        stride_y: usize,
        dst_u: &mut [u8],
        stride_u: usize,
        dst_v: &mut [u8],
        stride_v: usize,
    ) -> Result<FrameMeta> {
        let (dec_w_u32, dec_h_u32, out_w_u32, out_h_u32) = self.resolve_dims(meta)?;
        let out_w = out_w_u32 as usize;
        let out_h = out_h_u32 as usize;
        let is_444 = pix_fmt == YuvPixFmt::Yuv444p10le;
        let cw = if is_444 { out_w } else { out_w / 2 };
        let ch = match pix_fmt {
            YuvPixFmt::Yuv422p10le | YuvPixFmt::Yuv444p10le => out_h,
            YuvPixFmt::Yuv420p | YuvPixFmt::Nv12 | YuvPixFmt::Yuv420p10le => out_h / 2,
        };

        // Validate caller plane capacities before touching any pixel buffer.
        let (min_sy, min_su, min_sv, need_v) = match pix_fmt {
            YuvPixFmt::Yuv420p => (out_w, cw, cw, true),
            YuvPixFmt::Nv12 => (out_w, out_w, 0, false),
            YuvPixFmt::Yuv420p10le | YuvPixFmt::Yuv422p10le | YuvPixFmt::Yuv444p10le => {
                (out_w * 2, cw * 2, cw * 2, true)
            }
        };
        if stride_y < min_sy || stride_u < min_su || (need_v && stride_v < min_sv) {
            return Err(EngineError::invalid(
                "Destination YUV stride smaller than output row width",
            ));
        }
        let need_y_bytes = out_h
            .checked_mul(stride_y)
            .ok_or_else(|| EngineError::invalid("Y plane size overflow"))?;
        let need_u_bytes = ch
            .checked_mul(stride_u)
            .ok_or_else(|| EngineError::invalid("U plane size overflow"))?;
        let need_v_bytes = if need_v {
            ch.checked_mul(stride_v)
                .ok_or_else(|| EngineError::invalid("V plane size overflow"))?
        } else {
            0
        };
        if dst_y.len() < need_y_bytes
            || dst_u.len() < need_u_bytes
            || (need_v && dst_v.len() < need_v_bytes)
        {
            return Err(EngineError::invalid(
                "Destination YUV plane buffer too small",
            ));
        }

        // 2. Per-frame WB, LibRaw `adjust_maximum`, & Camera -> Target 3x3 matrix.
        let color_params = self
            .pool
            .install(|| {
                FrameColorParams::from_dng(
                    meta,
                    &self.bayer_buf,
                    self.cfg.dng_color,
                    self.cfg.dng_map,
                )
            })
            .with_linear_pre(self.grade.linear_pre_scales());
        let apple_lut = if color_params.apply_apple_log {
            Some(apple_log_lut16())
        } else {
            None
        };

        let src_w = meta.crop_w as usize;
        let src_h = meta.crop_h as usize;
        let dec_w = dec_w_u32 as usize;
        let dec_h = dec_h_u32 as usize;
        let mb_w = out_w.div_ceil(16);
        let y_stride = mb_w * 16;
        let c_stride = if is_444 { mb_w * 16 } else { mb_w * 8 };
        let need_scale = out_w != dec_w || out_h != dec_h;
        let quality = self.cfg.dng_quality;
        let bayer = self.bayer_buf.as_slice();
        let linear_raw = meta.is_linear_raw();
        let cfa = meta.crop_cfa;
        let shading = if self.cfg.apply_lens_shading && !linear_raw {
            meta.lens_shading.as_ref()
        } else {
            None
        };
        let cube_lut = self.cfg.lut.as_deref();
        let lut_int = self.cfg.lut_intensity.clamp(0.0, 1.0);

        let y_chunk_bytes = 16 * stride_y;
        let c_rows_per_strip = match pix_fmt {
            YuvPixFmt::Yuv422p10le | YuvPixFmt::Yuv444p10le => 16,
            _ => 8,
        };
        let u_chunk_bytes = c_rows_per_strip * stride_u;
        let v_chunk_bytes = c_rows_per_strip * stride_v;

        let y_slice = &mut dst_y[..need_y_bytes];
        let u_slice = &mut dst_u[..need_u_bytes];

        // 3. Strip-Fused parallel decode + grade + pack straight into disjoint AVFrame row bands!
        self.pool.install(|| match pix_fmt {
            YuvPixFmt::Nv12 => {
                y_slice
                    .par_chunks_mut(y_chunk_bytes)
                    .zip(u_slice.par_chunks_mut(u_chunk_bytes))
                    .enumerate()
                    .for_each_init(
                        || WorkerStripScratch::new(src_w, dec_w, out_w, y_stride, c_stride),
                        |ws, (mb_y, (y_band, uv_band))| {
                            let y_start = mb_y * 16;
                            let strip_h = (out_h - y_start).min(16);
                            fill_yuv_strip(
                                bayer,
                                linear_raw,
                                src_w,
                                src_h,
                                dec_w,
                                dec_h,
                                out_w,
                                out_h,
                                y_stride,
                                c_stride,
                                false,
                                y_start,
                                need_scale,
                                quality,
                                cfa,
                                &color_params,
                                shading,
                                apple_lut,
                                cube_lut,
                                lut_int,
                                ws,
                            );
                            pack_strip_nv12(
                                &ws.y_strip,
                                &ws.u_strip,
                                &ws.v_strip,
                                y_stride,
                                c_stride,
                                out_w,
                                strip_h,
                                y_band,
                                stride_y,
                                uv_band,
                                stride_u,
                            );
                        },
                    );
            }
            YuvPixFmt::Yuv420p
            | YuvPixFmt::Yuv420p10le
            | YuvPixFmt::Yuv422p10le
            | YuvPixFmt::Yuv444p10le => {
                let v_slice = &mut dst_v[..need_v_bytes];
                y_slice
                    .par_chunks_mut(y_chunk_bytes)
                    .zip(u_slice.par_chunks_mut(u_chunk_bytes))
                    .zip(v_slice.par_chunks_mut(v_chunk_bytes))
                    .enumerate()
                    .for_each_init(
                        || WorkerStripScratch::new(src_w, dec_w, out_w, y_stride, c_stride),
                        |ws, (mb_y, ((y_band, u_band), v_band))| {
                            let y_start = mb_y * 16;
                            let strip_h = (out_h - y_start).min(16);
                            fill_yuv_strip(
                                bayer,
                                linear_raw,
                                src_w,
                                src_h,
                                dec_w,
                                dec_h,
                                out_w,
                                out_h,
                                y_stride,
                                c_stride,
                                is_444,
                                y_start,
                                need_scale,
                                quality,
                                cfa,
                                &color_params,
                                shading,
                                apple_lut,
                                cube_lut,
                                lut_int,
                                ws,
                            );
                            match pix_fmt {
                                YuvPixFmt::Yuv420p => pack_strip_yuv420p(
                                    &ws.y_strip,
                                    &ws.u_strip,
                                    &ws.v_strip,
                                    y_stride,
                                    c_stride,
                                    out_w,
                                    strip_h,
                                    y_band,
                                    stride_y,
                                    u_band,
                                    stride_u,
                                    v_band,
                                    stride_v,
                                ),
                                YuvPixFmt::Yuv420p10le => pack_strip_yuv420p10le(
                                    &ws.y_strip,
                                    &ws.u_strip,
                                    &ws.v_strip,
                                    y_stride,
                                    c_stride,
                                    out_w,
                                    strip_h,
                                    y_band,
                                    stride_y,
                                    u_band,
                                    stride_u,
                                    v_band,
                                    stride_v,
                                ),
                                YuvPixFmt::Yuv422p10le => pack_strip_yuv422p10le(
                                    &ws.y_strip,
                                    &ws.u_strip,
                                    &ws.v_strip,
                                    y_stride,
                                    c_stride,
                                    out_w,
                                    strip_h,
                                    y_band,
                                    stride_y,
                                    u_band,
                                    stride_u,
                                    v_band,
                                    stride_v,
                                ),
                                YuvPixFmt::Yuv444p10le => pack_strip_yuv444p10le(
                                    &ws.y_strip,
                                    &ws.u_strip,
                                    &ws.v_strip,
                                    y_stride,
                                    c_stride,
                                    out_w,
                                    strip_h,
                                    y_band,
                                    stride_y,
                                    u_band,
                                    stride_u,
                                    v_band,
                                    stride_v,
                                ),
                                YuvPixFmt::Nv12 => unreachable!(),
                            }
                        },
                    );
            }
        });

        Ok(FrameMeta {
            raw_w: meta.crop_w,
            raw_h: meta.crop_h,
            out_w: out_w_u32,
            out_h: out_h_u32,
            fourcc: self.cfg.prores_profile.fourcc(),
            color: self.color_tags(),
        })
    }

    /// Decode one raw DNG frame directly into planar `AV_PIX_FMT_GBRP16LE`
    /// (`dst_g`, `dst_b`, `dst_r`) for `preview.cpp` thumbnails and FFmpeg ProRes 4444 paths.
    #[allow(clippy::too_many_arguments)]
    pub fn decode_dng_to_gbrp16(
        &mut self,
        dng_bytes: &[u8],
        force_half_size: bool,
        dst_g: &mut [u8],
        stride_g: usize,
        dst_b: &mut [u8],
        stride_b: usize,
        dst_r: &mut [u8],
        stride_r: usize,
    ) -> Result<FrameMeta> {
        let meta = parse_dng(dng_bytes)?;
        validate_dng_payload(dng_bytes, &meta)?;
        let raw_buf = &mut self.bayer_buf;
        let raw_scratch = &mut self.raw_scratch;
        self.pool.install(|| {
            if meta.is_linear_raw() {
                unpack_dng_linear_rgb(dng_bytes, &meta, raw_buf, raw_scratch)
            } else {
                unpack_dng_bayer(dng_bytes, &meta, raw_buf, raw_scratch)
            }
        })?;
        self.decode_loaded_bayer_to_gbrp16(
            &meta,
            force_half_size,
            dst_g,
            stride_g,
            dst_b,
            stride_b,
            dst_r,
            stride_r,
        )
    }

    /// Decode one MotionCam `.mcraw` packed frame blob directly into planar `AV_PIX_FMT_GBRP16LE`
    /// (`dst_g`, `dst_b`, `dst_r`) for `preview.cpp` thumbnails and FFmpeg ProRes 4444 paths.
    #[allow(clippy::too_many_arguments)]
    pub fn decode_mcraw_blob_to_gbrp16(
        &mut self,
        mc: &McrawReader,
        blob: &[u8],
        force_half_size: bool,
        dst_g: &mut [u8],
        stride_g: usize,
        dst_b: &mut [u8],
        stride_b: usize,
        dst_r: &mut [u8],
        stride_r: usize,
    ) -> Result<FrameMeta> {
        let bayer_buf = &mut self.bayer_buf;
        let meta = self
            .pool
            .install(|| mc.decode_frame_blob(blob, bayer_buf))?;
        self.decode_loaded_bayer_to_gbrp16(
            &meta,
            force_half_size,
            dst_g,
            stride_g,
            dst_b,
            stride_b,
            dst_r,
            stride_r,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn decode_loaded_bayer_to_gbrp16(
        &mut self,
        meta: &DngMetadata,
        force_half_size: bool,
        dst_g: &mut [u8],
        stride_g: usize,
        dst_b: &mut [u8],
        stride_b: usize,
        dst_r: &mut [u8],
        stride_r: usize,
    ) -> Result<FrameMeta> {
        let quality = if force_half_size {
            DngQuality::Fast
        } else {
            self.cfg.dng_quality
        };
        let half_size = quality == DngQuality::Fast;
        let (dec_w, dec_h) = if half_size {
            (
                (meta.crop_w / 2).max(2) as usize,
                (meta.crop_h / 2).max(2) as usize,
            )
        } else {
            (meta.crop_w as usize, meta.crop_h as usize)
        };
        let (out_w_u32, out_h_u32) = self.gbrp16_dims(meta.crop_w, meta.crop_h, force_half_size);
        let out_w = out_w_u32 as usize;
        let out_h = out_h_u32 as usize;
        let min_stride = out_w * 2;
        if stride_g < min_stride || stride_b < min_stride || stride_r < min_stride {
            return Err(EngineError::invalid(
                "Destination GBRP16LE stride smaller than row width",
            ));
        }
        let need_g = out_h
            .checked_mul(stride_g)
            .ok_or_else(|| EngineError::invalid("G plane size overflow"))?;
        let need_b = out_h
            .checked_mul(stride_b)
            .ok_or_else(|| EngineError::invalid("B plane size overflow"))?;
        let need_r = out_h
            .checked_mul(stride_r)
            .ok_or_else(|| EngineError::invalid("R plane size overflow"))?;
        if dst_g.len() < need_g || dst_b.len() < need_b || dst_r.len() < need_r {
            return Err(EngineError::invalid(
                "Destination GBRP16LE plane buffer too small",
            ));
        }

        let color_params = self
            .pool
            .install(|| {
                FrameColorParams::from_dng(
                    meta,
                    &self.bayer_buf,
                    self.cfg.dng_color,
                    self.cfg.dng_map,
                )
            })
            .with_linear_pre(self.grade.linear_pre_scales());
        let apple_lut = if color_params.apply_apple_log {
            Some(apple_log_lut16())
        } else {
            None
        };

        let src_w = meta.crop_w as usize;
        let src_h = meta.crop_h as usize;
        let bayer = self.bayer_buf.as_slice();
        let linear_raw = meta.is_linear_raw();
        let cfa = meta.crop_cfa;
        let shading = if self.cfg.apply_lens_shading && !linear_raw {
            meta.lens_shading.as_ref()
        } else {
            None
        };
        let cube_lut = self.cfg.lut.as_deref();
        let lut_int = self.cfg.lut_intensity.clamp(0.0, 1.0);

        let g_slice = &mut dst_g[..need_g];
        let b_slice = &mut dst_b[..need_b];
        let r_slice = &mut dst_r[..need_r];

        if out_w == dec_w && out_h == dec_h {
            self.pool.install(|| {
                g_slice
                    .par_chunks_mut(stride_g)
                    .zip(b_slice.par_chunks_mut(stride_b))
                    .zip(r_slice.par_chunks_mut(stride_r))
                    .enumerate()
                    .for_each_init(
                        || {
                            let padded = src_w + 4;
                            (
                                [
                                    vec![0.0f32; padded],
                                    vec![0.0f32; padded],
                                    vec![0.0f32; padded],
                                    vec![0.0f32; padded],
                                    vec![0.0f32; padded],
                                ],
                                vec![[0.0f32; 3]; dec_w],
                            )
                        },
                        |(bayer_rows, rgb_row), (row_y, ((g_row, b_row), r_row))| {
                            decode_any_row(
                                bayer,
                                linear_raw,
                                src_w,
                                src_h,
                                row_y,
                                quality,
                                cfa,
                                &color_params,
                                shading,
                                bayer_rows,
                                rgb_row,
                            );
                            color_params.grade_and_pack_gbrp16_row(
                                &rgb_row[..dec_w],
                                apple_lut,
                                cube_lut,
                                lut_int,
                                &mut g_row[..min_stride],
                                &mut b_row[..min_stride],
                                &mut r_row[..min_stride],
                            );
                        },
                    );
            });
        } else {
            // Strip-fused bilinear downscale in linear camera RGB space *before* 3x3 matrix,
            // Apple Log, and 65³ 3D LUT (cuts preview LUT evaluations by ~4.5x at 12MP -> 960px!).
            let scale_x = dec_w as f32 / out_w as f32;
            let scale_y = dec_h as f32 / out_h as f32;
            let strip_rows = 16usize;
            self.pool.install(|| {
                g_slice
                    .par_chunks_mut(strip_rows * stride_g)
                    .zip(b_slice.par_chunks_mut(strip_rows * stride_b))
                    .zip(r_slice.par_chunks_mut(strip_rows * stride_r))
                    .enumerate()
                    .for_each_init(
                        || {
                            let padded = src_w + 4;
                            (
                                [
                                    vec![0.0f32; padded],
                                    vec![0.0f32; padded],
                                    vec![0.0f32; padded],
                                    vec![0.0f32; padded],
                                    vec![0.0f32; padded],
                                ],
                                vec![[0.0f32; 3]; dec_w],
                                vec![[0.0f32; 3]; dec_w],
                                vec![[0.0f32; 3]; out_w],
                            )
                        },
                        |(bayer_rows, rgb_row0, rgb_row1, rgb_scaled),
                         (band_idx, ((g_band, b_band), r_band))| {
                            let y_start = band_idx * strip_rows;
                            let bh = (out_h - y_start).min(strip_rows);
                            let mut cached_y0 = usize::MAX;
                            let mut cached_y1 = usize::MAX;
                            for r in 0..bh {
                                let oy = y_start + r;
                                let sy_f = ((oy as f32 + 0.5) * scale_y - 0.5)
                                    .clamp(0.0, (dec_h - 1) as f32);
                                let sy0 = sy_f.floor() as usize;
                                let sy1 = (sy0 + 1).min(dec_h - 1);
                                let wy = sy_f - sy0 as f32;

                                if sy0 != cached_y0 {
                                    if sy0 == cached_y1 {
                                        std::mem::swap(rgb_row0, rgb_row1);
                                        cached_y0 = sy0;
                                        cached_y1 = usize::MAX;
                                    } else {
                                        decode_any_row(
                                            bayer,
                                            linear_raw,
                                            src_w,
                                            src_h,
                                            sy0,
                                            quality,
                                            cfa,
                                            &color_params,
                                            shading,
                                            bayer_rows,
                                            rgb_row0,
                                        );
                                        cached_y0 = sy0;
                                    }
                                }
                                if sy1 != cached_y1 {
                                    if sy1 == sy0 {
                                        rgb_row1.copy_from_slice(rgb_row0);
                                    } else {
                                        decode_any_row(
                                            bayer,
                                            linear_raw,
                                            src_w,
                                            src_h,
                                            sy1,
                                            quality,
                                            cfa,
                                            &color_params,
                                            shading,
                                            bayer_rows,
                                            rgb_row1,
                                        );
                                    }
                                    cached_y1 = sy1;
                                }

                                let one_m_wy = 1.0 - wy;
                                for (ox, dst_px) in rgb_scaled[..out_w].iter_mut().enumerate() {
                                    let sx_f = ((ox as f32 + 0.5) * scale_x - 0.5)
                                        .clamp(0.0, (dec_w - 1) as f32);
                                    let sx0 = sx_f.floor() as usize;
                                    let sx1 = (sx0 + 1).min(dec_w - 1);
                                    let wx = sx_f - sx0 as f32;
                                    let one_m_wx = 1.0 - wx;
                                    let p00 = rgb_row0[sx0];
                                    let p10 = rgb_row0[sx1];
                                    let p01 = rgb_row1[sx0];
                                    let p11 = rgb_row1[sx1];
                                    let w00 = one_m_wx * one_m_wy;
                                    let w10 = wx * one_m_wy;
                                    let w01 = one_m_wx * wy;
                                    let w11 = wx * wy;
                                    *dst_px = [
                                        p00[0] * w00 + p10[0] * w10 + p01[0] * w01 + p11[0] * w11,
                                        p00[1] * w00 + p10[1] * w10 + p01[1] * w01 + p11[1] * w11,
                                        p00[2] * w00 + p10[2] * w10 + p01[2] * w01 + p11[2] * w11,
                                    ];
                                }

                                let g_row = &mut g_band[r * stride_g..r * stride_g + min_stride];
                                let b_row = &mut b_band[r * stride_b..r * stride_b + min_stride];
                                let r_row = &mut r_band[r * stride_r..r * stride_r + min_stride];
                                color_params.grade_and_pack_gbrp16_row(
                                    &rgb_scaled[..out_w],
                                    apple_lut,
                                    cube_lut,
                                    lut_int,
                                    g_row,
                                    b_row,
                                    r_row,
                                );
                            }
                        },
                    );
            });
        }

        Ok(FrameMeta {
            raw_w: meta.crop_w,
            raw_h: meta.crop_h,
            out_w: out_w_u32,
            out_h: out_h_u32,
            fourcc: self.cfg.prores_profile.fourcc(),
            color: self.color_tags(),
        })
    }

    /// Decode one raw DNG frame into unclipped target-space linear `RGBA16F` (`8 bytes/px`)
    /// for GLES 3.0 Studio real-time grading (skips Stage 1/2/3 & Apple Log so the GPU shader
    /// can evaluate EV/WB, Apple Log, Primary Grade, and 3D LUT interactively at 60fps).
    pub fn decode_dng_to_rgba16f(
        &mut self,
        dng_bytes: &[u8],
        force_half_size: bool,
        max_w: u32,
        dst_rgba16f: &mut [u8],
        stride_bytes: usize,
    ) -> Result<FrameMeta> {
        let meta = parse_dng(dng_bytes)?;
        validate_dng_payload(dng_bytes, &meta)?;
        let raw_buf = &mut self.bayer_buf;
        let raw_scratch = &mut self.raw_scratch;
        self.pool.install(|| {
            if meta.is_linear_raw() {
                unpack_dng_linear_rgb(dng_bytes, &meta, raw_buf, raw_scratch)
            } else {
                unpack_dng_bayer(dng_bytes, &meta, raw_buf, raw_scratch)
            }
        })?;
        self.decode_loaded_bayer_to_rgba16f(
            &meta,
            force_half_size,
            max_w,
            dst_rgba16f,
            stride_bytes,
        )
    }

    /// Decode one MotionCam `.mcraw` frame blob into unclipped target-space linear `RGBA16F`
    /// (`8 bytes/px`) for GLES 3.0 Studio real-time grading.
    pub fn decode_mcraw_blob_to_rgba16f(
        &mut self,
        mc: &McrawReader,
        blob: &[u8],
        force_half_size: bool,
        max_w: u32,
        dst_rgba16f: &mut [u8],
        stride_bytes: usize,
    ) -> Result<FrameMeta> {
        let bayer_buf = &mut self.bayer_buf;
        let meta = self
            .pool
            .install(|| mc.decode_frame_blob(blob, bayer_buf))?;
        self.decode_loaded_bayer_to_rgba16f(
            &meta,
            force_half_size,
            max_w,
            dst_rgba16f,
            stride_bytes,
        )
    }

    fn decode_loaded_bayer_to_rgba16f(
        &mut self,
        meta: &DngMetadata,
        force_half_size: bool,
        max_w: u32,
        dst_rgba16f: &mut [u8],
        stride_bytes: usize,
    ) -> Result<FrameMeta> {
        let quality = if force_half_size {
            DngQuality::Fast
        } else {
            self.cfg.dng_quality
        };
        let half_size = quality == DngQuality::Fast;
        let (dec_w, dec_h) = if half_size {
            (
                (meta.crop_w / 2).max(2) as usize,
                (meta.crop_h / 2).max(2) as usize,
            )
        } else {
            (meta.crop_w as usize, meta.crop_h as usize)
        };
        let (out_w_u32, out_h_u32) =
            self.rgba16f_dims(meta.crop_w, meta.crop_h, force_half_size, max_w);
        let out_w = out_w_u32 as usize;
        let out_h = out_h_u32 as usize;
        let min_stride = out_w
            .checked_mul(8)
            .ok_or_else(|| EngineError::invalid("RGBA16F row stride overflow"))?;
        if stride_bytes < min_stride {
            return Err(EngineError::invalid(
                "Destination RGBA16F stride smaller than out_w * 8",
            ));
        }
        let need_bytes = out_h
            .checked_mul(stride_bytes)
            .ok_or_else(|| EngineError::invalid("RGBA16F buffer size overflow"))?;
        if dst_rgba16f.len() < need_bytes {
            return Err(EngineError::invalid("Destination RGBA16F buffer too small"));
        }

        // Deliberately NO linear EV/WB pre-grade here: GLES 3.0 shader evaluates EV/WB live!
        let color_params = self.pool.install(|| {
            FrameColorParams::from_dng(meta, &self.bayer_buf, self.cfg.dng_color, self.cfg.dng_map)
        });

        let src_w = meta.crop_w as usize;
        let src_h = meta.crop_h as usize;
        let bayer = self.bayer_buf.as_slice();
        let linear_raw = meta.is_linear_raw();
        let cfa = meta.crop_cfa;
        let shading = if self.cfg.apply_lens_shading && !linear_raw {
            meta.lens_shading.as_ref()
        } else {
            None
        };

        let out_slice = &mut dst_rgba16f[..need_bytes];
        if out_w == dec_w && out_h == dec_h {
            self.pool.install(|| {
                out_slice
                    .par_chunks_mut(stride_bytes)
                    .enumerate()
                    .for_each_init(
                        || {
                            let padded = src_w + 4;
                            (
                                [
                                    vec![0.0f32; padded],
                                    vec![0.0f32; padded],
                                    vec![0.0f32; padded],
                                    vec![0.0f32; padded],
                                    vec![0.0f32; padded],
                                ],
                                vec![[0.0f32; 3]; dec_w],
                            )
                        },
                        |(bayer_rows, rgb_row), (row_y, dst_row)| {
                            decode_any_row(
                                bayer,
                                linear_raw,
                                src_w,
                                src_h,
                                row_y,
                                quality,
                                cfa,
                                &color_params,
                                shading,
                                bayer_rows,
                                rgb_row,
                            );
                            color_params.pack_linear_rgba16f_row(
                                &rgb_row[..out_w],
                                &mut dst_row[..min_stride],
                            );
                        },
                    );
            });
        } else {
            let scale_x = dec_w as f32 / out_w as f32;
            let scale_y = dec_h as f32 / out_h as f32;
            let strip_rows = 16usize;
            self.pool.install(|| {
                out_slice
                    .par_chunks_mut(strip_rows * stride_bytes)
                    .enumerate()
                    .for_each_init(
                        || {
                            let padded = src_w + 4;
                            (
                                [
                                    vec![0.0f32; padded],
                                    vec![0.0f32; padded],
                                    vec![0.0f32; padded],
                                    vec![0.0f32; padded],
                                    vec![0.0f32; padded],
                                ],
                                vec![[0.0f32; 3]; dec_w],
                                vec![[0.0f32; 3]; dec_w],
                                vec![[0.0f32; 3]; out_w],
                            )
                        },
                        |(bayer_rows, rgb_row0, rgb_row1, rgb_scaled), (band_idx, dst_band)| {
                            let y_start = band_idx * strip_rows;
                            let bh = (out_h - y_start).min(strip_rows);
                            let mut cached_y0 = usize::MAX;
                            let mut cached_y1 = usize::MAX;
                            for r in 0..bh {
                                let oy = y_start + r;
                                let sy_f = ((oy as f32 + 0.5) * scale_y - 0.5)
                                    .clamp(0.0, (dec_h - 1) as f32);
                                let sy0 = sy_f.floor() as usize;
                                let sy1 = (sy0 + 1).min(dec_h - 1);
                                let wy = sy_f - sy0 as f32;

                                if sy0 != cached_y0 {
                                    if sy0 == cached_y1 {
                                        std::mem::swap(rgb_row0, rgb_row1);
                                        cached_y0 = sy0;
                                        cached_y1 = usize::MAX;
                                    } else {
                                        decode_any_row(
                                            bayer,
                                            linear_raw,
                                            src_w,
                                            src_h,
                                            sy0,
                                            quality,
                                            cfa,
                                            &color_params,
                                            shading,
                                            bayer_rows,
                                            rgb_row0,
                                        );
                                        cached_y0 = sy0;
                                    }
                                }
                                if sy1 != cached_y1 {
                                    if sy1 == sy0 {
                                        rgb_row1.copy_from_slice(rgb_row0);
                                    } else {
                                        decode_any_row(
                                            bayer,
                                            linear_raw,
                                            src_w,
                                            src_h,
                                            sy1,
                                            quality,
                                            cfa,
                                            &color_params,
                                            shading,
                                            bayer_rows,
                                            rgb_row1,
                                        );
                                    }
                                    cached_y1 = sy1;
                                }

                                let one_m_wy = 1.0 - wy;
                                for (ox, dst_px) in rgb_scaled[..out_w].iter_mut().enumerate() {
                                    let sx_f = ((ox as f32 + 0.5) * scale_x - 0.5)
                                        .clamp(0.0, (dec_w - 1) as f32);
                                    let sx0 = sx_f.floor() as usize;
                                    let sx1 = (sx0 + 1).min(dec_w - 1);
                                    let wx = sx_f - sx0 as f32;
                                    let one_m_wx = 1.0 - wx;
                                    let p00 = rgb_row0[sx0];
                                    let p10 = rgb_row0[sx1];
                                    let p01 = rgb_row1[sx0];
                                    let p11 = rgb_row1[sx1];
                                    let w00 = one_m_wx * one_m_wy;
                                    let w10 = wx * one_m_wy;
                                    let w01 = one_m_wx * wy;
                                    let w11 = wx * wy;
                                    *dst_px = [
                                        p00[0] * w00 + p10[0] * w10 + p01[0] * w01 + p11[0] * w11,
                                        p00[1] * w00 + p10[1] * w10 + p01[1] * w01 + p11[1] * w11,
                                        p00[2] * w00 + p10[2] * w10 + p01[2] * w01 + p11[2] * w11,
                                    ];
                                }

                                let dst_row =
                                    &mut dst_band[r * stride_bytes..r * stride_bytes + min_stride];
                                color_params.pack_linear_rgba16f_row(&rgb_scaled[..out_w], dst_row);
                            }
                        },
                    );
            });
        }

        Ok(FrameMeta {
            raw_w: meta.crop_w,
            raw_h: meta.crop_h,
            out_w: out_w_u32,
            out_h: out_h_u32,
            fourcc: self.cfg.prores_profile.fourcc(),
            color: self.color_tags(),
        })
    }
}

/// Shared L2-resident 16-row strip demosaic/LinearRaw + optional bilinear resize +
/// 3x3 ColorMatrix + optional Apple Log + optional `.cube` 3D LUT + centered 10-bit YUV422 / YUV444.
#[allow(clippy::too_many_arguments)]
fn fill_yuv_strip(
    raw: &[u16],
    linear_raw: bool,
    src_w: usize,
    src_h: usize,
    dec_w: usize,
    dec_h: usize,
    out_w: usize,
    out_h: usize,
    y_stride: usize,
    c_stride: usize,
    is_444: bool,
    y_start: usize,
    need_scale: bool,
    quality: DngQuality,
    cfa: crate::tiff_dng::CfaPattern,
    color_params: &FrameColorParams,
    shading: Option<&LensShadingMap>,
    apple_lut: Option<&[u16; 65536]>,
    cube_lut: Option<&CubeLut3D>,
    lut_int: f32,
    ws: &mut WorkerStripScratch,
) {
    let half_size = quality == DngQuality::Fast;
    let pack_row = |rgb: &[[f32; 3]], y_dst: &mut [f32], u_dst: &mut [f32], v_dst: &mut [f32]| {
        if is_444 {
            color_params
                .grade_and_pack_yuv444_row(rgb, apple_lut, cube_lut, lut_int, y_dst, u_dst, v_dst);
        } else {
            color_params
                .grade_and_pack_yuv_row(rgb, apple_lut, cube_lut, lut_int, y_dst, u_dst, v_dst);
        }
    };

    if !need_scale {
        // === 1:1 Zero-Intermediate Fast Path ===
        if linear_raw {
            for r in 0..16 {
                let dy = (y_start + r).min(dec_h - 1);
                normalize_linear_rgb_row(
                    raw,
                    src_w,
                    src_h,
                    dy,
                    half_size,
                    color_params,
                    &mut ws.rgb_row0,
                );
                pack_row(
                    &ws.rgb_row0[..out_w],
                    &mut ws.y_strip[r * y_stride..(r + 1) * y_stride],
                    &mut ws.u_strip[r * c_stride..(r + 1) * c_stride],
                    &mut ws.v_strip[r * c_stride..(r + 1) * c_stride],
                );
            }
        } else if half_size {
            for r in 0..16 {
                let dy = (y_start + r).min(dec_h - 1);
                demosaic_row_half_size_shaded(
                    raw,
                    src_w,
                    src_h,
                    dy,
                    cfa,
                    color_params,
                    shading,
                    &mut ws.rgb_row0,
                );
                pack_row(
                    &ws.rgb_row0[..out_w],
                    &mut ws.y_strip[r * y_stride..(r + 1) * y_stride],
                    &mut ws.u_strip[r * c_stride..(r + 1) * c_stride],
                    &mut ws.v_strip[r * c_stride..(r + 1) * c_stride],
                );
            }
        } else {
            // Prime 5-row sliding Bayer window around `y_start`.
            for (k, row_buf) in ws.bayer_rows.iter_mut().enumerate() {
                normalize_bayer_row_padded_shaded(
                    raw,
                    src_w,
                    src_h,
                    y_start as isize + k as isize - 2,
                    color_params,
                    shading,
                    row_buf,
                );
            }
            let mut ring_head = 0usize;
            for r in 0..16 {
                let dy = y_start + r;
                if dy < dec_h {
                    let i0 = ring_head;
                    let i1 = (ring_head + 1) % 5;
                    let i2 = (ring_head + 2) % 5;
                    let i3 = (ring_head + 3) % 5;
                    let i4 = (ring_head + 4) % 5;
                    if quality == DngQuality::Fine {
                        demosaic_row_fine(
                            &ws.bayer_rows[i0],
                            &ws.bayer_rows[i1],
                            &ws.bayer_rows[i2],
                            &ws.bayer_rows[i3],
                            &ws.bayer_rows[i4],
                            src_w,
                            dy,
                            cfa,
                            &mut ws.rgb_row0,
                        );
                    } else {
                        demosaic_row_malvar(
                            &ws.bayer_rows[i0],
                            &ws.bayer_rows[i1],
                            &ws.bayer_rows[i2],
                            &ws.bayer_rows[i3],
                            &ws.bayer_rows[i4],
                            src_w,
                            dy,
                            cfa,
                            &mut ws.rgb_row0,
                        );
                    }
                    pack_row(
                        &ws.rgb_row0[..out_w],
                        &mut ws.y_strip[r * y_stride..(r + 1) * y_stride],
                        &mut ws.u_strip[r * c_stride..(r + 1) * c_stride],
                        &mut ws.v_strip[r * c_stride..(r + 1) * c_stride],
                    );
                    // Advance sliding window by 1 row for next iteration.
                    if r < 15 && dy + 1 < dec_h {
                        normalize_bayer_row_padded_shaded(
                            raw,
                            src_w,
                            src_h,
                            (dy + 3) as isize,
                            color_params,
                            shading,
                            &mut ws.bayer_rows[ring_head],
                        );
                        ring_head = (ring_head + 1) % 5;
                    }
                } else {
                    // Pad bottom partial MB row (e.g. 1080p) by replicating last valid row.
                    let prev_r = r.saturating_sub(1);
                    ws.y_strip
                        .copy_within(prev_r * y_stride..(prev_r + 1) * y_stride, r * y_stride);
                    ws.u_strip
                        .copy_within(prev_r * c_stride..(prev_r + 1) * c_stride, r * c_stride);
                    ws.v_strip
                        .copy_within(prev_r * c_stride..(prev_r + 1) * c_stride, r * c_stride);
                }
            }
        }
    } else {
        // === Strip-Fused Bilinear Resize Path (e.g. 4K -> 1080p / 720p) ===
        let scale_x = dec_w as f32 / out_w as f32;
        let scale_y = dec_h as f32 / out_h as f32;
        let mut cached_y0 = usize::MAX;
        let mut cached_y1 = usize::MAX;

        for r in 0..16 {
            let oy = y_start + r;
            if oy < out_h {
                let sy_f = ((oy as f32 + 0.5) * scale_y - 0.5).clamp(0.0, (dec_h - 1) as f32);
                let sy0 = sy_f.floor() as usize;
                let sy1 = (sy0 + 1).min(dec_h - 1);
                let wy = sy_f - sy0 as f32;

                if sy0 != cached_y0 {
                    if sy0 == cached_y1 {
                        std::mem::swap(&mut ws.rgb_row0, &mut ws.rgb_row1);
                        cached_y0 = sy0;
                        cached_y1 = usize::MAX;
                    } else {
                        decode_any_row(
                            raw,
                            linear_raw,
                            src_w,
                            src_h,
                            sy0,
                            quality,
                            cfa,
                            color_params,
                            shading,
                            &mut ws.bayer_rows,
                            &mut ws.rgb_row0,
                        );
                        cached_y0 = sy0;
                    }
                }
                if sy1 != cached_y1 {
                    if sy1 == sy0 {
                        ws.rgb_row1.copy_from_slice(&ws.rgb_row0);
                    } else {
                        decode_any_row(
                            raw,
                            linear_raw,
                            src_w,
                            src_h,
                            sy1,
                            quality,
                            cfa,
                            color_params,
                            shading,
                            &mut ws.bayer_rows,
                            &mut ws.rgb_row1,
                        );
                    }
                    cached_y1 = sy1;
                }

                let one_m_wy = 1.0 - wy;
                for ox in 0..out_w {
                    let sx_f = ((ox as f32 + 0.5) * scale_x - 0.5).clamp(0.0, (dec_w - 1) as f32);
                    let sx0 = sx_f.floor() as usize;
                    let sx1 = (sx0 + 1).min(dec_w - 1);
                    let wx = sx_f - sx0 as f32;
                    let one_m_wx = 1.0 - wx;
                    let p00 = ws.rgb_row0[sx0];
                    let p10 = ws.rgb_row0[sx1];
                    let p01 = ws.rgb_row1[sx0];
                    let p11 = ws.rgb_row1[sx1];
                    let w00 = one_m_wx * one_m_wy;
                    let w10 = wx * one_m_wy;
                    let w01 = one_m_wx * wy;
                    let w11 = wx * wy;
                    ws.rgb_scaled[ox] = [
                        p00[0] * w00 + p10[0] * w10 + p01[0] * w01 + p11[0] * w11,
                        p00[1] * w00 + p10[1] * w10 + p01[1] * w01 + p11[1] * w11,
                        p00[2] * w00 + p10[2] * w10 + p01[2] * w01 + p11[2] * w11,
                    ];
                }

                pack_row(
                    &ws.rgb_scaled[..out_w],
                    &mut ws.y_strip[r * y_stride..(r + 1) * y_stride],
                    &mut ws.u_strip[r * c_stride..(r + 1) * c_stride],
                    &mut ws.v_strip[r * c_stride..(r + 1) * c_stride],
                );
            } else {
                let prev_r = r.saturating_sub(1);
                ws.y_strip
                    .copy_within(prev_r * y_stride..(prev_r + 1) * y_stride, r * y_stride);
                ws.u_strip
                    .copy_within(prev_r * c_stride..(prev_r + 1) * c_stride, r * c_stride);
                ws.v_strip
                    .copy_within(prev_r * c_stride..(prev_r + 1) * c_stride, r * c_stride);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Direct Strip -> AVFrame YUV Plane Packers (NEON accelerated on AArch64!)
// ---------------------------------------------------------------------------

#[inline]
pub(crate) fn pack_y_f32_to_u8(src: &[f32], dst: &mut [u8], w: usize) {
    #[cfg(target_arch = "aarch64")]
    unsafe {
        pack_y_f32_to_u8_neon(src, dst, w);
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        pack_y_f32_to_u8_scalar(src, dst, w);
    }
}

#[cfg(any(not(target_arch = "aarch64"), test))]
#[inline]
pub(crate) fn pack_y_f32_to_u8_scalar(src: &[f32], dst: &mut [u8], w: usize) {
    for x in 0..w {
        dst[x] = ((src[x] * 0.25 + 128.0).clamp(16.0, 235.0) + 0.5) as u8;
    }
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
unsafe fn pack_y_f32_to_u8_neon(src: &[f32], dst: &mut [u8], w: usize) {
    use std::arch::aarch64::*;

    let v_025 = vdupq_n_f32(0.25);
    let v_128 = vdupq_n_f32(128.0);
    let v_05 = vdupq_n_f32(0.5);
    let v_16 = vdupq_n_f32(16.0);
    let v_235 = vdupq_n_f32(235.0);
    let sp = src.as_ptr();
    let dp = dst.as_mut_ptr();

    let mut x = 0usize;
    while x + 16 <= w {
        let f0 = vaddq_f32(
            vminq_f32(
                vmaxq_f32(vfmaq_f32(v_128, vld1q_f32(sp.add(x)), v_025), v_16),
                v_235,
            ),
            v_05,
        );
        let f1 = vaddq_f32(
            vminq_f32(
                vmaxq_f32(vfmaq_f32(v_128, vld1q_f32(sp.add(x + 4)), v_025), v_16),
                v_235,
            ),
            v_05,
        );
        let f2 = vaddq_f32(
            vminq_f32(
                vmaxq_f32(vfmaq_f32(v_128, vld1q_f32(sp.add(x + 8)), v_025), v_16),
                v_235,
            ),
            v_05,
        );
        let f3 = vaddq_f32(
            vminq_f32(
                vmaxq_f32(vfmaq_f32(v_128, vld1q_f32(sp.add(x + 12)), v_025), v_16),
                v_235,
            ),
            v_05,
        );
        let u16_lo = vcombine_u16(vqmovn_u32(vcvtq_u32_f32(f0)), vqmovn_u32(vcvtq_u32_f32(f1)));
        let u16_hi = vcombine_u16(vqmovn_u32(vcvtq_u32_f32(f2)), vqmovn_u32(vcvtq_u32_f32(f3)));
        let u8_16 = vcombine_u8(vqmovn_u16(u16_lo), vqmovn_u16(u16_hi));
        vst1q_u8(dp.add(x), u8_16);
        x += 16;
    }
    while x < w {
        dst[x] = ((src[x] * 0.25 + 128.0).clamp(16.0, 235.0) + 0.5) as u8;
        x += 1;
    }
}

#[inline]
pub(crate) fn pack_c420_f32_to_u8(r0: &[f32], r1: &[f32], dst: &mut [u8], cw: usize) {
    #[cfg(target_arch = "aarch64")]
    unsafe {
        pack_c420_f32_to_u8_neon(r0, r1, dst, cw);
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        pack_c420_f32_to_u8_scalar(r0, r1, dst, cw);
    }
}

#[cfg(any(not(target_arch = "aarch64"), test))]
#[inline]
pub(crate) fn pack_c420_f32_to_u8_scalar(r0: &[f32], r1: &[f32], dst: &mut [u8], cw: usize) {
    for x in 0..cw {
        dst[x] = (((r0[x] + r1[x]) * 0.125 + 128.0).clamp(16.0, 240.0) + 0.5) as u8;
    }
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
unsafe fn pack_c420_f32_to_u8_neon(r0: &[f32], r1: &[f32], dst: &mut [u8], cw: usize) {
    use std::arch::aarch64::*;

    let v_0125 = vdupq_n_f32(0.125);
    let v_128 = vdupq_n_f32(128.0);
    let v_05 = vdupq_n_f32(0.5);
    let v_16 = vdupq_n_f32(16.0);
    let v_240 = vdupq_n_f32(240.0);
    let p0 = r0.as_ptr();
    let p1 = r1.as_ptr();
    let dp = dst.as_mut_ptr();

    let mut x = 0usize;
    while x + 8 <= cw {
        let s0 = vaddq_f32(vld1q_f32(p0.add(x)), vld1q_f32(p1.add(x)));
        let s1 = vaddq_f32(vld1q_f32(p0.add(x + 4)), vld1q_f32(p1.add(x + 4)));
        let f0 = vaddq_f32(
            vminq_f32(vmaxq_f32(vfmaq_f32(v_128, s0, v_0125), v_16), v_240),
            v_05,
        );
        let f1 = vaddq_f32(
            vminq_f32(vmaxq_f32(vfmaq_f32(v_128, s1, v_0125), v_16), v_240),
            v_05,
        );
        let u16_8 = vcombine_u16(vqmovn_u32(vcvtq_u32_f32(f0)), vqmovn_u32(vcvtq_u32_f32(f1)));
        vst1_u8(dp.add(x), vqmovn_u16(u16_8));
        x += 8;
    }
    while x < cw {
        dst[x] = (((r0[x] + r1[x]) * 0.125 + 128.0).clamp(16.0, 240.0) + 0.5) as u8;
        x += 1;
    }
}

#[inline]
pub(crate) fn pack_uv420_f32_to_nv12(
    u0: &[f32],
    u1: &[f32],
    v0: &[f32],
    v1: &[f32],
    dst_uv: &mut [u8],
    cw: usize,
) {
    #[cfg(target_arch = "aarch64")]
    unsafe {
        pack_uv420_f32_to_nv12_neon(u0, u1, v0, v1, dst_uv, cw);
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        pack_uv420_f32_to_nv12_scalar(u0, u1, v0, v1, dst_uv, cw);
    }
}

#[cfg(any(not(target_arch = "aarch64"), test))]
#[inline]
pub(crate) fn pack_uv420_f32_to_nv12_scalar(
    u0: &[f32],
    u1: &[f32],
    v0: &[f32],
    v1: &[f32],
    dst_uv: &mut [u8],
    cw: usize,
) {
    for x in 0..cw {
        dst_uv[x * 2] = (((u0[x] + u1[x]) * 0.125 + 128.0).clamp(16.0, 240.0) + 0.5) as u8;
        dst_uv[x * 2 + 1] = (((v0[x] + v1[x]) * 0.125 + 128.0).clamp(16.0, 240.0) + 0.5) as u8;
    }
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
unsafe fn pack_uv420_f32_to_nv12_neon(
    u0: &[f32],
    u1: &[f32],
    v0: &[f32],
    v1: &[f32],
    dst_uv: &mut [u8],
    cw: usize,
) {
    use std::arch::aarch64::*;

    let v_0125 = vdupq_n_f32(0.125);
    let v_128 = vdupq_n_f32(128.0);
    let v_05 = vdupq_n_f32(0.5);
    let v_16 = vdupq_n_f32(16.0);
    let v_240 = vdupq_n_f32(240.0);
    let pu0 = u0.as_ptr();
    let pu1 = u1.as_ptr();
    let pv0 = v0.as_ptr();
    let pv1 = v1.as_ptr();
    let dp = dst_uv.as_mut_ptr();

    let mut x = 0usize;
    while x + 8 <= cw {
        let su0 = vaddq_f32(vld1q_f32(pu0.add(x)), vld1q_f32(pu1.add(x)));
        let su1 = vaddq_f32(vld1q_f32(pu0.add(x + 4)), vld1q_f32(pu1.add(x + 4)));
        let fu0 = vaddq_f32(
            vminq_f32(vmaxq_f32(vfmaq_f32(v_128, su0, v_0125), v_16), v_240),
            v_05,
        );
        let fu1 = vaddq_f32(
            vminq_f32(vmaxq_f32(vfmaq_f32(v_128, su1, v_0125), v_16), v_240),
            v_05,
        );
        let u8x8 = vqmovn_u16(vcombine_u16(
            vqmovn_u32(vcvtq_u32_f32(fu0)),
            vqmovn_u32(vcvtq_u32_f32(fu1)),
        ));

        let sv0 = vaddq_f32(vld1q_f32(pv0.add(x)), vld1q_f32(pv1.add(x)));
        let sv1 = vaddq_f32(vld1q_f32(pv0.add(x + 4)), vld1q_f32(pv1.add(x + 4)));
        let fv0 = vaddq_f32(
            vminq_f32(vmaxq_f32(vfmaq_f32(v_128, sv0, v_0125), v_16), v_240),
            v_05,
        );
        let fv1 = vaddq_f32(
            vminq_f32(vmaxq_f32(vfmaq_f32(v_128, sv1, v_0125), v_16), v_240),
            v_05,
        );
        let v8x8 = vqmovn_u16(vcombine_u16(
            vqmovn_u32(vcvtq_u32_f32(fv0)),
            vqmovn_u32(vcvtq_u32_f32(fv1)),
        ));

        vst2_u8(dp.add(x * 2), uint8x8x2_t(u8x8, v8x8));
        x += 8;
    }
    while x < cw {
        dst_uv[x * 2] = (((u0[x] + u1[x]) * 0.125 + 128.0).clamp(16.0, 240.0) + 0.5) as u8;
        dst_uv[x * 2 + 1] = (((v0[x] + v1[x]) * 0.125 + 128.0).clamp(16.0, 240.0) + 0.5) as u8;
        x += 1;
    }
}

#[inline]
fn pack_f32_to_u16le(src: &[f32], dst_bytes: &mut [u8], w: usize, min_v: f32, max_v: f32) {
    #[cfg(target_arch = "aarch64")]
    unsafe {
        use std::arch::aarch64::*;
        let v_512 = vdupq_n_f32(512.0);
        let v_05 = vdupq_n_f32(0.5);
        let v_min = vdupq_n_f32(min_v);
        let v_max = vdupq_n_f32(max_v);
        let sp = src.as_ptr();
        let dp = dst_bytes.as_mut_ptr();
        let mut x = 0usize;
        while x + 8 <= w {
            let f0 = vaddq_f32(
                vminq_f32(
                    vmaxq_f32(vaddq_f32(vld1q_f32(sp.add(x)), v_512), v_min),
                    v_max,
                ),
                v_05,
            );
            let f1 = vaddq_f32(
                vminq_f32(
                    vmaxq_f32(vaddq_f32(vld1q_f32(sp.add(x + 4)), v_512), v_min),
                    v_max,
                ),
                v_05,
            );
            let u16_8 = vcombine_u16(vqmovn_u32(vcvtq_u32_f32(f0)), vqmovn_u32(vcvtq_u32_f32(f1)));
            vst1q_u8(dp.add(x * 2), vreinterpretq_u8_u16(u16_8));
            x += 8;
        }
        while x < w {
            let v = ((src[x] + 512.0).clamp(min_v, max_v) + 0.5) as u16;
            let b = v.to_le_bytes();
            dst_bytes[x * 2] = b[0];
            dst_bytes[x * 2 + 1] = b[1];
            x += 1;
        }
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        for (x, slot) in dst_bytes[..w * 2].chunks_exact_mut(2).enumerate() {
            let v = ((src[x] + 512.0).clamp(min_v, max_v) + 0.5) as u16;
            slot.copy_from_slice(&v.to_le_bytes());
        }
    }
}

#[inline]
fn pack_c420_f32_to_u16le(r0: &[f32], r1: &[f32], dst_bytes: &mut [u8], cw: usize) {
    #[cfg(target_arch = "aarch64")]
    unsafe {
        use std::arch::aarch64::*;
        let v_half = vdupq_n_f32(0.5);
        let v_512 = vdupq_n_f32(512.0);
        let v_min = vdupq_n_f32(64.0);
        let v_max = vdupq_n_f32(960.0);
        let p0 = r0.as_ptr();
        let p1 = r1.as_ptr();
        let dp = dst_bytes.as_mut_ptr();
        let mut x = 0usize;
        while x + 8 <= cw {
            let s0 = vaddq_f32(vld1q_f32(p0.add(x)), vld1q_f32(p1.add(x)));
            let s1 = vaddq_f32(vld1q_f32(p0.add(x + 4)), vld1q_f32(p1.add(x + 4)));
            let f0 = vaddq_f32(
                vminq_f32(vmaxq_f32(vfmaq_f32(v_512, s0, v_half), v_min), v_max),
                v_half,
            );
            let f1 = vaddq_f32(
                vminq_f32(vmaxq_f32(vfmaq_f32(v_512, s1, v_half), v_min), v_max),
                v_half,
            );
            let u16_8 = vcombine_u16(vqmovn_u32(vcvtq_u32_f32(f0)), vqmovn_u32(vcvtq_u32_f32(f1)));
            vst1q_u8(dp.add(x * 2), vreinterpretq_u8_u16(u16_8));
            x += 8;
        }
        while x < cw {
            let v = (((r0[x] + r1[x]) * 0.5 + 512.0).clamp(64.0, 960.0) + 0.5) as u16;
            let b = v.to_le_bytes();
            dst_bytes[x * 2] = b[0];
            dst_bytes[x * 2 + 1] = b[1];
            x += 1;
        }
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        for (x, slot) in dst_bytes[..cw * 2].chunks_exact_mut(2).enumerate() {
            let v = (((r0[x] + r1[x]) * 0.5 + 512.0).clamp(64.0, 960.0) + 0.5) as u16;
            slot.copy_from_slice(&v.to_le_bytes());
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn pack_strip_yuv420p(
    y_strip: &[f32],
    u_strip: &[f32],
    v_strip: &[f32],
    y_stride: usize,
    c_stride: usize,
    out_w: usize,
    strip_h: usize,
    y_band: &mut [u8],
    stride_y: usize,
    u_band: &mut [u8],
    stride_u: usize,
    v_band: &mut [u8],
    stride_v: usize,
) {
    let cw = out_w / 2;
    for r in 0..strip_h {
        pack_y_f32_to_u8(
            &y_strip[r * y_stride..r * y_stride + out_w],
            &mut y_band[r * stride_y..r * stride_y + out_w],
            out_w,
        );
    }
    let ch = strip_h / 2;
    for cr in 0..ch {
        let r0 = cr * 2;
        let r1 = r0 + 1;
        pack_c420_f32_to_u8(
            &u_strip[r0 * c_stride..r0 * c_stride + cw],
            &u_strip[r1 * c_stride..r1 * c_stride + cw],
            &mut u_band[cr * stride_u..cr * stride_u + cw],
            cw,
        );
        pack_c420_f32_to_u8(
            &v_strip[r0 * c_stride..r0 * c_stride + cw],
            &v_strip[r1 * c_stride..r1 * c_stride + cw],
            &mut v_band[cr * stride_v..cr * stride_v + cw],
            cw,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn pack_strip_nv12(
    y_strip: &[f32],
    u_strip: &[f32],
    v_strip: &[f32],
    y_stride: usize,
    c_stride: usize,
    out_w: usize,
    strip_h: usize,
    y_band: &mut [u8],
    stride_y: usize,
    uv_band: &mut [u8],
    stride_uv: usize,
) {
    let cw = out_w / 2;
    for r in 0..strip_h {
        pack_y_f32_to_u8(
            &y_strip[r * y_stride..r * y_stride + out_w],
            &mut y_band[r * stride_y..r * stride_y + out_w],
            out_w,
        );
    }
    let ch = strip_h / 2;
    for cr in 0..ch {
        let r0 = cr * 2;
        let r1 = r0 + 1;
        pack_uv420_f32_to_nv12(
            &u_strip[r0 * c_stride..r0 * c_stride + cw],
            &u_strip[r1 * c_stride..r1 * c_stride + cw],
            &v_strip[r0 * c_stride..r0 * c_stride + cw],
            &v_strip[r1 * c_stride..r1 * c_stride + cw],
            &mut uv_band[cr * stride_uv..cr * stride_uv + out_w],
            cw,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn pack_strip_yuv420p10le(
    y_strip: &[f32],
    u_strip: &[f32],
    v_strip: &[f32],
    y_stride: usize,
    c_stride: usize,
    out_w: usize,
    strip_h: usize,
    y_band: &mut [u8],
    stride_y: usize,
    u_band: &mut [u8],
    stride_u: usize,
    v_band: &mut [u8],
    stride_v: usize,
) {
    let cw = out_w / 2;
    for r in 0..strip_h {
        pack_f32_to_u16le(
            &y_strip[r * y_stride..r * y_stride + out_w],
            &mut y_band[r * stride_y..r * stride_y + out_w * 2],
            out_w,
            64.0,
            940.0,
        );
    }
    let ch = strip_h / 2;
    for cr in 0..ch {
        let r0 = cr * 2;
        let r1 = r0 + 1;
        pack_c420_f32_to_u16le(
            &u_strip[r0 * c_stride..r0 * c_stride + cw],
            &u_strip[r1 * c_stride..r1 * c_stride + cw],
            &mut u_band[cr * stride_u..cr * stride_u + cw * 2],
            cw,
        );
        pack_c420_f32_to_u16le(
            &v_strip[r0 * c_stride..r0 * c_stride + cw],
            &v_strip[r1 * c_stride..r1 * c_stride + cw],
            &mut v_band[cr * stride_v..cr * stride_v + cw * 2],
            cw,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn pack_strip_yuv422p10le(
    y_strip: &[f32],
    u_strip: &[f32],
    v_strip: &[f32],
    y_stride: usize,
    c_stride: usize,
    out_w: usize,
    strip_h: usize,
    y_band: &mut [u8],
    stride_y: usize,
    u_band: &mut [u8],
    stride_u: usize,
    v_band: &mut [u8],
    stride_v: usize,
) {
    let cw = out_w / 2;
    for r in 0..strip_h {
        pack_f32_to_u16le(
            &y_strip[r * y_stride..r * y_stride + out_w],
            &mut y_band[r * stride_y..r * stride_y + out_w * 2],
            out_w,
            64.0,
            940.0,
        );
        pack_f32_to_u16le(
            &u_strip[r * c_stride..r * c_stride + cw],
            &mut u_band[r * stride_u..r * stride_u + cw * 2],
            cw,
            64.0,
            960.0,
        );
        pack_f32_to_u16le(
            &v_strip[r * c_stride..r * c_stride + cw],
            &mut v_band[r * stride_v..r * stride_v + cw * 2],
            cw,
            64.0,
            960.0,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn pack_strip_yuv444p10le(
    y_strip: &[f32],
    u_strip: &[f32],
    v_strip: &[f32],
    y_stride: usize,
    c_stride: usize,
    out_w: usize,
    strip_h: usize,
    y_band: &mut [u8],
    stride_y: usize,
    u_band: &mut [u8],
    stride_u: usize,
    v_band: &mut [u8],
    stride_v: usize,
) {
    for r in 0..strip_h {
        pack_f32_to_u16le(
            &y_strip[r * y_stride..r * y_stride + out_w],
            &mut y_band[r * stride_y..r * stride_y + out_w * 2],
            out_w,
            64.0,
            940.0,
        );
        pack_f32_to_u16le(
            &u_strip[r * c_stride..r * c_stride + out_w],
            &mut u_band[r * stride_u..r * stride_u + out_w * 2],
            out_w,
            64.0,
            960.0,
        );
        pack_f32_to_u16le(
            &v_strip[r * c_stride..r * c_stride + out_w],
            &mut v_band[r * stride_v..r * stride_v + out_w * 2],
            out_w,
            64.0,
            960.0,
        );
    }
}

/// Unpack one row of 10-bit little-endian samples (`0..=1023`) into centered float (`v - 512.0`)
/// and pad the right edge up to macroblock width (`dst.len() >= w`).
#[inline]
fn unpack_u16le_centered(src: &[u8], dst: &mut [f32], w: usize) {
    #[cfg(target_arch = "aarch64")]
    unsafe {
        use std::arch::aarch64::*;
        let v_512 = vdupq_n_f32(512.0);
        let v_max = vdupq_n_u16(1023);
        let sp = src.as_ptr();
        let dp = dst.as_mut_ptr();
        let mut x = 0usize;
        while x + 8 <= w {
            let u16_8 = vminq_u16(vreinterpretq_u16_u8(vld1q_u8(sp.add(x * 2))), v_max);
            let f0 = vsubq_f32(vcvtq_f32_u32(vmovl_u16(vget_low_u16(u16_8))), v_512);
            let f1 = vsubq_f32(vcvtq_f32_u32(vmovl_high_u16(u16_8)), v_512);
            vst1q_f32(dp.add(x), f0);
            vst1q_f32(dp.add(x + 4), f1);
            x += 8;
        }
        while x < w {
            let v = u16::from_le_bytes([src[x * 2], src[x * 2 + 1]]).min(1023);
            dst[x] = v as f32 - 512.0;
            x += 1;
        }
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        for x in 0..w {
            let v = u16::from_le_bytes([src[x * 2], src[x * 2 + 1]]).min(1023);
            dst[x] = v as f32 - 512.0;
        }
    }
    if w > 0 && w < dst.len() {
        let last = dst[w - 1];
        for slot in &mut dst[w..] {
            *slot = last;
        }
    }
}

#[inline]
fn normalize_linear_rgb_row(
    rgb: &[u16],
    src_w: usize,
    src_h: usize,
    row_y: usize,
    half_size: bool,
    color: &FrameColorParams,
    out_rgb: &mut [[f32; 3]],
) {
    let bl = color.black;
    let sc = color.scale;
    if half_size {
        let y0 = (row_y * 2).min(src_h - 1);
        let y1 = (y0 + 1).min(src_h - 1);
        let r0 = &rgb[y0 * src_w * 3..(y0 + 1) * src_w * 3];
        let r1 = &rgb[y1 * src_w * 3..(y1 + 1) * src_w * 3];
        let half_w = out_rgb.len().min(src_w / 2);
        for (hx, slot) in out_rgb[..half_w].iter_mut().enumerate() {
            let x0 = hx * 2;
            let x1 = (x0 + 1).min(src_w - 1);
            let i0 = x0 * 3;
            let i1 = x1 * 3;
            let mut px = [0.0f32; 3];
            for c in 0..3 {
                let avg = 0.25
                    * (r0[i0 + c] as f32
                        + r0[i1 + c] as f32
                        + r1[i0 + c] as f32
                        + r1[i1 + c] as f32);
                px[c] = ((avg - bl[c]) * sc[c]).clamp(0.0, 1.0);
            }
            *slot = px;
        }
        if half_w > 0 && out_rgb.len() > half_w {
            let last = out_rgb[half_w - 1];
            out_rgb[half_w..].fill(last);
        } else if half_w == 0 && !out_rgb.is_empty() && src_w > 0 {
            let mut px = [0.0f32; 3];
            for c in 0..3 {
                let avg = 0.5 * (r0[c] as f32 + r1[c] as f32);
                px[c] = ((avg - bl[c]) * sc[c]).clamp(0.0, 1.0);
            }
            out_rgb.fill(px);
        }
    } else {
        let y = row_y.min(src_h - 1);
        let row = &rgb[y * src_w * 3..(y + 1) * src_w * 3];
        let w = out_rgb.len().min(src_w);
        for (x, slot) in out_rgb[..w].iter_mut().enumerate() {
            let i = x * 3;
            *slot = [
                ((row[i] as f32 - bl[0]) * sc[0]).clamp(0.0, 1.0),
                ((row[i + 1] as f32 - bl[1]) * sc[1]).clamp(0.0, 1.0),
                ((row[i + 2] as f32 - bl[2]) * sc[2]).clamp(0.0, 1.0),
            ];
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn decode_any_row(
    raw: &[u16],
    linear_raw: bool,
    src_w: usize,
    src_h: usize,
    row_y: usize,
    quality: DngQuality,
    cfa: crate::tiff_dng::CfaPattern,
    color: &FrameColorParams,
    shading: Option<&LensShadingMap>,
    bayer_rows: &mut [Vec<f32>; 5],
    out_rgb: &mut [[f32; 3]],
) {
    let half_size = quality == DngQuality::Fast;
    if linear_raw {
        normalize_linear_rgb_row(raw, src_w, src_h, row_y, half_size, color, out_rgb);
    } else if half_size {
        demosaic_row_half_size_shaded(raw, src_w, src_h, row_y, cfa, color, shading, out_rgb);
    } else {
        for (k, row_buf) in bayer_rows.iter_mut().enumerate() {
            normalize_bayer_row_padded_shaded(
                raw,
                src_w,
                src_h,
                row_y as isize + k as isize - 2,
                color,
                shading,
                row_buf,
            );
        }
        if quality == DngQuality::Fine {
            demosaic_row_fine(
                &bayer_rows[0],
                &bayer_rows[1],
                &bayer_rows[2],
                &bayer_rows[3],
                &bayer_rows[4],
                src_w,
                row_y,
                cfa,
                out_rgb,
            );
        } else {
            demosaic_row_malvar(
                &bayer_rows[0],
                &bayer_rows[1],
                &bayer_rows[2],
                &bayer_rows[3],
                &bayer_rows[4],
                src_w,
                row_y,
                cfa,
                out_rgb,
            );
        }
    }
}
