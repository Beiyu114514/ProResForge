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

use crate::color::{apple_log_lut16, CubeLut3D, DngColorMode, DngMap, FrameColorParams};
use crate::demosaic::{
    demosaic_row_half_size, demosaic_row_malvar, normalize_bayer_row_padded, DngQuality,
};
use crate::error::{EngineError, Result};
use crate::ljpeg::unpack_dng_bayer;
use crate::prores::{
    assemble_icpf_frame, encode_slice_from_strip, row_slice_widths, ProresColorTags, ProresProfile,
    SliceScratch,
};
use crate::tiff_dng::{parse_dng, DngMetadata};
use rayon::prelude::*;

#[derive(Debug, Clone)]
pub struct PipelineConfig {
    pub out_w: u32,
    pub out_h: u32,
    pub prores_profile: ProresProfile,
    pub dng_quality: DngQuality,
    pub dng_color: DngColorMode,
    pub dng_map: DngMap,
    pub lut: Option<CubeLut3D>,
    pub lut_intensity: f32,
    pub threads: usize,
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

/// Reusable strip-fused engine session owning its dedicated rayon pool and frame buffers.
pub struct StripFusedSession {
    cfg: PipelineConfig,
    pool: rayon::ThreadPool,
    bayer_buf: Vec<u16>,
    raw_scratch: Vec<u16>,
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
        let mut builder = rayon::ThreadPoolBuilder::new();
        if cfg.threads > 0 {
            builder = builder.num_threads(cfg.threads.min(32));
        }
        let pool = builder
            .build()
            .map_err(|e| EngineError::nomem(format!("Failed to build rayon pool: {e}")))?;

        Ok(Self {
            cfg,
            pool,
            bayer_buf: Vec::new(),
            raw_scratch: Vec::new(),
            out_buf: Vec::new(),
        })
    }

    fn resolve_dims(&self, meta: &DngMetadata) -> Result<(u32, u32, u32, u32)> {
        let (dec_w, dec_h) = if self.cfg.dng_quality == DngQuality::Fast {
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

    /// Probe a DNG buffer without full encoding to verify fast-path eligibility and dimensions.
    pub fn probe(&self, dng_bytes: &[u8]) -> Result<FrameMeta> {
        let meta = parse_dng(dng_bytes)?;
        let (_dec_w, _dec_h, out_w, out_h) = self.resolve_dims(&meta)?;
        Ok(FrameMeta {
            raw_w: meta.crop_w,
            raw_h: meta.crop_h,
            out_w,
            out_h,
            fourcc: self.cfg.prores_profile.fourcc(),
            color: self.color_tags(),
        })
    }

    /// Encode one raw DNG frame directly into an Apple ProRes 422 `icpf` packet.
    /// Returns `(borrowed_icpf_slice, frame_meta)`.
    pub fn encode_dng(&mut self, dng_bytes: &[u8]) -> Result<(&[u8], FrameMeta)> {
        let meta = parse_dng(dng_bytes)?;
        let (dec_w_u32, dec_h_u32, out_w_u32, out_h_u32) = self.resolve_dims(&meta)?;

        // 1. Unpack Bayer RAW in parallel into reusable `self.bayer_buf`.
        let bayer_buf = &mut self.bayer_buf;
        let raw_scratch = &mut self.raw_scratch;
        self.pool
            .install(|| unpack_dng_bayer(dng_bytes, &meta, bayer_buf, raw_scratch))?;

        // 2. Compute per-frame white balance & Camera -> Target 3x3 matrix.
        let color_params = FrameColorParams::from_dng(
            &meta,
            &self.bayer_buf,
            self.cfg.dng_color,
            self.cfg.dng_map,
        );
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
        let y_stride = mb_w * 16;
        let c_stride = mb_w * 8;
        let slice_widths = row_slice_widths(mb_w);
        let need_scale = out_w != dec_w || out_h != dec_h;
        let half_size = self.cfg.dng_quality == DngQuality::Fast;

        let bayer = self.bayer_buf.as_slice();
        let cfa = meta.crop_cfa;
        let profile = self.cfg.prores_profile;
        let cube_lut = self.cfg.lut.as_ref();
        let lut_int = self.cfg.lut_intensity.clamp(0.0, 1.0);

        // 3. Strip-Fused parallel pass over all `mb_h` macroblock rows!
        let row_outputs: Vec<(Vec<u16>, Vec<u8>)> = self.pool.install(|| {
            (0..mb_h)
                .into_par_iter()
                .map_init(
                    || WorkerStripScratch::new(src_w, dec_w, out_w, y_stride, c_stride),
                    |ws, mb_y| {
                        let y_start = mb_y * 16;

                        if !need_scale {
                            // === 1:1 Zero-Intermediate Fast Path ===
                            if half_size {
                                for r in 0..16 {
                                    let dy = (y_start + r).min(dec_h - 1);
                                    demosaic_row_half_size(
                                        bayer,
                                        src_w,
                                        src_h,
                                        dy,
                                        cfa,
                                        &color_params,
                                        &mut ws.rgb_row0,
                                    );
                                    color_params.grade_and_pack_yuv_row(
                                        &ws.rgb_row0[..out_w],
                                        apple_lut,
                                        cube_lut,
                                        lut_int,
                                        &mut ws.y_strip[r * y_stride..(r + 1) * y_stride],
                                        &mut ws.u_strip[r * c_stride..(r + 1) * c_stride],
                                        &mut ws.v_strip[r * c_stride..(r + 1) * c_stride],
                                    );
                                }
                            } else {
                                // Prime 5-row sliding Bayer window around `y_start`.
                                for (k, row_buf) in ws.bayer_rows.iter_mut().enumerate() {
                                    normalize_bayer_row_padded(
                                        bayer,
                                        src_w,
                                        src_h,
                                        y_start as isize + k as isize - 2,
                                        &color_params,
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
                                        color_params.grade_and_pack_yuv_row(
                                            &ws.rgb_row0[..out_w],
                                            apple_lut,
                                            cube_lut,
                                            lut_int,
                                            &mut ws.y_strip[r * y_stride..(r + 1) * y_stride],
                                            &mut ws.u_strip[r * c_stride..(r + 1) * c_stride],
                                            &mut ws.v_strip[r * c_stride..(r + 1) * c_stride],
                                        );
                                        // Advance sliding window by 1 row for next iteration.
                                        if r < 15 && dy + 1 < dec_h {
                                            normalize_bayer_row_padded(
                                                bayer,
                                                src_w,
                                                src_h,
                                                (dy + 3) as isize,
                                                &color_params,
                                                &mut ws.bayer_rows[ring_head],
                                            );
                                            ring_head = (ring_head + 1) % 5;
                                        }
                                    } else {
                                        // Pad bottom partial MB row (e.g. 1080p) by replicating last valid row.
                                        let prev_r = r.saturating_sub(1);
                                        ws.y_strip.copy_within(
                                            prev_r * y_stride..(prev_r + 1) * y_stride,
                                            r * y_stride,
                                        );
                                        ws.u_strip.copy_within(
                                            prev_r * c_stride..(prev_r + 1) * c_stride,
                                            r * c_stride,
                                        );
                                        ws.v_strip.copy_within(
                                            prev_r * c_stride..(prev_r + 1) * c_stride,
                                            r * c_stride,
                                        );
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
                                    let sy_f = ((oy as f32 + 0.5) * scale_y - 0.5)
                                        .clamp(0.0, (dec_h - 1) as f32);
                                    let sy0 = sy_f.floor() as usize;
                                    let sy1 = (sy0 + 1).min(dec_h - 1);
                                    let wy = sy_f - sy0 as f32;

                                    if sy0 != cached_y0 {
                                        if sy0 == cached_y1 {
                                            std::mem::swap(&mut ws.rgb_row0, &mut ws.rgb_row1);
                                            cached_y0 = sy0;
                                            cached_y1 = usize::MAX;
                                        } else {
                                            demosaic_any_row(
                                                bayer,
                                                src_w,
                                                src_h,
                                                sy0,
                                                half_size,
                                                cfa,
                                                &color_params,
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
                                            demosaic_any_row(
                                                bayer,
                                                src_w,
                                                src_h,
                                                sy1,
                                                half_size,
                                                cfa,
                                                &color_params,
                                                &mut ws.bayer_rows,
                                                &mut ws.rgb_row1,
                                            );
                                        }
                                        cached_y1 = sy1;
                                    }

                                    let one_m_wy = 1.0 - wy;
                                    for ox in 0..out_w {
                                        let sx_f = ((ox as f32 + 0.5) * scale_x - 0.5)
                                            .clamp(0.0, (dec_w - 1) as f32);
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
                                            p00[0] * w00
                                                + p10[0] * w10
                                                + p01[0] * w01
                                                + p11[0] * w11,
                                            p00[1] * w00
                                                + p10[1] * w10
                                                + p01[1] * w01
                                                + p11[1] * w11,
                                            p00[2] * w00
                                                + p10[2] * w10
                                                + p01[2] * w01
                                                + p11[2] * w11,
                                        ];
                                    }

                                    color_params.grade_and_pack_yuv_row(
                                        &ws.rgb_scaled[..out_w],
                                        apple_lut,
                                        cube_lut,
                                        lut_int,
                                        &mut ws.y_strip[r * y_stride..(r + 1) * y_stride],
                                        &mut ws.u_strip[r * c_stride..(r + 1) * c_stride],
                                        &mut ws.v_strip[r * c_stride..(r + 1) * c_stride],
                                    );
                                } else {
                                    let prev_r = r.saturating_sub(1);
                                    ws.y_strip.copy_within(
                                        prev_r * y_stride..(prev_r + 1) * y_stride,
                                        r * y_stride,
                                    );
                                    ws.u_strip.copy_within(
                                        prev_r * c_stride..(prev_r + 1) * c_stride,
                                        r * c_stride,
                                    );
                                    ws.v_strip.copy_within(
                                        prev_r * c_stride..(prev_r + 1) * c_stride,
                                        r * c_stride,
                                    );
                                }
                            }
                        }

                        // Encode all slices in this 16-row macroblock strip right while in L2 cache!
                        let mut sizes = Vec::with_capacity(slice_widths.len());
                        let mut bytes = Vec::with_capacity(mb_w * 200);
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
                                &mut bytes,
                            );
                            sizes.push(sz);
                            mb_x += mbs;
                        }
                        (sizes, bytes)
                    },
                )
                .collect()
        });

        // 4. Gather per-strip slices into one contiguous SMPTE RDD 36 `icpf` ProRes packet.
        let color_tags = self.color_tags();
        assemble_icpf_frame(
            out_w_u32 as u16,
            out_h_u32 as u16,
            profile,
            color_tags,
            &row_outputs,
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
}

#[allow(clippy::too_many_arguments)]
fn demosaic_any_row(
    bayer: &[u16],
    src_w: usize,
    src_h: usize,
    row_y: usize,
    half_size: bool,
    cfa: crate::tiff_dng::CfaPattern,
    color: &FrameColorParams,
    bayer_rows: &mut [Vec<f32>; 5],
    out_rgb: &mut [[f32; 3]],
) {
    if half_size {
        demosaic_row_half_size(bayer, src_w, src_h, row_y, cfa, color, out_rgb);
    } else {
        for (k, row_buf) in bayer_rows.iter_mut().enumerate() {
            normalize_bayer_row_padded(
                bayer,
                src_w,
                src_h,
                row_y as isize + k as isize - 2,
                color,
                row_buf,
            );
        }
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
