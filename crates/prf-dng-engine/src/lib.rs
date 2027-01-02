//! ProResForge Strip-Fused CinemaDNG -> Apple ProRes 422 Engine.
//!
//! Replaces the multi-pass LibRaw `dcraw_process()` + `libswscale` + `prores_ks` Trellis
//! chain with a single-pass L2-cache-resident strip-fused pipeline:
//!
//!   DNG bytes -> TIFF/IFD + parallel LJpeg/packed Bayer unpack (~24 MiB reused)
//!             -> rayon parallel 16-row strips:
//!                  5x5 Malvar-He-Cutler demosaic (or 2x2 half-size)
//!                  + White Balance + 3x3 ColorMatrix + Apple Log OETF + .cube 3D LUT
//!                  + BT.709 / BT.2020nc RGB -> 10-bit YUV422
//!                  + NEON 8x8 FDCT + SMPTE RDD 36 ProRes 422 slice VLC
//!             -> contiguous `icpf` ProRes packet fed directly to FFmpeg MOV muxer.

pub mod color;
pub mod demosaic;
pub mod dngzip;
pub mod error;
pub mod fdct;
pub mod ffi;
pub mod grade;
pub mod ljpeg;
pub mod mcraw;
pub mod mcraw_codec;
pub mod mcraw_json;
pub mod pipeline;
pub mod prores;
pub mod tiff_dng;
pub mod video_lut;

pub use color::{apple_log_lut16, CubeLut3D, DngColorMode, DngMap, LensShadingMap};
pub use demosaic::DngQuality;
pub use dngzip::{is_zip_magic, DngZipEntry, DngZipReader};
pub use error::{EngineError, Result};
pub use grade::{format_cube_lut, ColorGrade, GradeInputSpace};
pub use mcraw::{is_mcraw_magic, McrawProbeInfo, McrawReader};
pub use pipeline::{FrameMeta, PipelineConfig, StripFusedSession, YuvPixFmt};
pub use prores::{ProresColorTags, ProresProfile};
pub use video_lut::{VideoColorSpace, VideoLutSession};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fdct::{fdct_8x8, fdct_8x8_scalar};

    #[test]
    fn apple_log_lut_matches_contract_anchors() {
        let lut = apple_log_lut16();
        assert_eq!(lut[0], 9861);
        assert_eq!(lut[655], 13665);
        assert_eq!(lut[11796], 31999);
        assert_eq!(lut[65535], 45518);
        for i in 0..65535 {
            assert!(lut[i] <= lut[i + 1], "monotonicity violated at {i}");
        }
    }

    #[test]
    fn fdct_matches_reference_f64_dct() {
        let mut blk = [0.0f32; 64];
        for y in 0..8 {
            for x in 0..8 {
                blk[y * 8 + x] = ((x * 53 + y * 37) % 900) as f32 - 450.0;
            }
        }
        let mut fast = [0i32; 64];
        let mut scalar = [0i32; 64];
        fdct_8x8(&blk, &mut fast);
        fdct_8x8_scalar(&blk, &mut scalar);
        assert_eq!(fast, scalar);

        // Compare against exact IEEE f64 2D Type-II DCT with ProRes scale=4.0 (0.25*4 = 1.0).
        for v in 0..8 {
            let av = if v == 0 {
                std::f64::consts::FRAC_1_SQRT_2
            } else {
                1.0
            };
            for u in 0..8 {
                let au = if u == 0 {
                    std::f64::consts::FRAC_1_SQRT_2
                } else {
                    1.0
                };
                let mut sum = 0.0f64;
                for y in 0..8 {
                    let cy = (((2 * y + 1) * v) as f64 * std::f64::consts::PI / 16.0).cos();
                    for x in 0..8 {
                        let cx = (((2 * x + 1) * u) as f64 * std::f64::consts::PI / 16.0).cos();
                        sum += (blk[y * 8 + x] as f64) * cx * cy;
                    }
                }
                let expected = (au * av * sum).round() as i32;
                let diff = (fast[v * 8 + u] - expected).abs();
                assert!(
                    diff <= 1,
                    "FDCT mismatch at ({u},{v}): got {} expected {} (diff {diff})",
                    fast[v * 8 + u],
                    expected
                );
            }
        }
    }

    #[test]
    fn cube_lut_matches_sample_luts_and_rejects_1d() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../sample-luts");
        let id_path = root.join("identity_passthrough.cube");
        let lut = CubeLut3D::from_file(id_path.to_str().unwrap()).expect("identity cube");
        assert_eq!(lut.size, 17);
        for &(r, g, b) in &[(0.0, 0.0, 0.0), (0.18, 0.5, 0.82), (1.0, 1.0, 1.0)] {
            let out = lut.eval_tetrahedral([r, g, b]);
            assert!((out[0] - r).abs() < 1e-4);
            assert!((out[1] - g).abs() < 1e-4);
            assert!((out[2] - b).abs() < 1e-4);
        }
        let err = CubeLut3D::parse("LUT_1D_SIZE 4\n0 0 0\n1 1 1\n").unwrap_err();
        assert!(matches!(err, EngineError::Unsupported(_)));
    }

    #[test]
    fn color_matrix_matches_libraw_cam_xyz_coeff_within_1e4() {
        use crate::color::{DngColorMode, DngMap, FrameColorParams};
        use crate::tiff_dng::{
            CfaPattern, DataLayout, DngCompression, DngMetadata, RawPhotometric,
        };

        // Verified against real LibRaw 0.21.4 `raw-identify -v` on Canon EOS Kiss X4 & Leica M8 DNGs.
        let meta = DngMetadata {
            little_endian: true,
            photometric: RawPhotometric::BayerCfa,
            samples_per_pixel: 1,
            raw_w: 16,
            raw_h: 16,
            crop_x: 0,
            crop_y: 0,
            crop_w: 16,
            crop_h: 16,
            bits_per_sample: 16,
            compression: DngCompression::Uncompressed,
            layout: DataLayout::Strips {
                rows_per_strip: 16,
                offsets: vec![0],
                byte_counts: vec![512],
            },
            raw_cfa: CfaPattern::RGGB,
            crop_cfa: CfaPattern::RGGB,
            black_level: [0.0; 4],
            white_level: 16383.0,
            linearization_table: None,
            // MotionCam convention: ColorMatrix1 = D65 (21), ColorMatrix2 = StdA (17)
            color_matrix_1: Some([
                0.7675, -0.2195, -0.0305, -0.5860, 1.4118, 0.1857, -0.2425, 0.4007, 0.6578,
            ]),
            color_matrix_2: Some([
                1.0469, -0.5314, 0.1280, -0.4326, 1.2176, 0.2419, -0.0886, 0.2473, 0.7160,
            ]),
            camera_calibration_1: None,
            camera_calibration_2: None,
            forward_matrix_1: None,
            forward_matrix_2: None,
            illuminant_1: 21,
            illuminant_2: 17,
            as_shot_neutral: Some([0.47506, 1.0, 0.79662]),
            as_shot_white_xy: None,
            lens_shading: None,
        };

        let p = FrameColorParams::from_dng(&meta, &[], DngColorMode::Camera, DngMap::None);
        let expect_libraw: [f32; 9] = [
            1.8087, -0.3836, -0.4251, -0.1526, 1.4540, -0.3014, 0.0758, -0.6642, 1.5885,
        ];
        for i in 0..9 {
            assert!(
                (p.cam_to_target[i] - expect_libraw[i]).abs() < 2e-4,
                "idx={i}: got={} expect={}",
                p.cam_to_target[i],
                expect_libraw[i]
            );
        }
    }

    #[cfg(target_arch = "aarch64")]
    #[test]
    fn neon_normalize_bayer_matches_scalar_all_widths() {
        use crate::color::FrameColorParams;
        use crate::demosaic::{normalize_bayer_row_padded, normalize_bayer_row_padded_scalar};

        let color = FrameColorParams {
            black: [64.0, 62.0, 65.0, 63.0],
            scale: [2.1 / 16319.0, 1.0 / 16321.0, 1.0 / 16318.0, 1.35 / 16320.0],
            cam_to_target: [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0],
            yuv_kr_kg_kb: [0.2627, 0.6780, 0.0593],
            apply_apple_log: true,
        };

        for &w in &[1usize, 2, 7, 8, 9, 15, 16, 37, 130] {
            let h = 4usize;
            let mut bayer = vec![0u16; w * h];
            for (i, slot) in bayer.iter_mut().enumerate() {
                *slot = ((i * 997 + 13) % 16384) as u16;
            }
            for y in -1isize..=4 {
                let mut got = vec![0.0f32; w + 4];
                let mut exp = vec![0.0f32; w + 4];
                normalize_bayer_row_padded(&bayer, w, h, y, &color, &mut got);
                normalize_bayer_row_padded_scalar(&bayer, w, h, y, &color, &mut exp);
                for x in 0..w + 4 {
                    let d = (got[x] - exp[x]).abs();
                    assert!(
                        d < 1e-6,
                        "norm mismatch w={w} y={y} x={x}: neon={} scalar={}",
                        got[x],
                        exp[x]
                    );
                }
            }
        }
    }

    #[cfg(target_arch = "aarch64")]
    #[test]
    fn neon_malvar_demosaic_matches_scalar_all_cfa_and_widths() {
        use crate::demosaic::{demosaic_row_malvar, demosaic_row_malvar_scalar};
        use crate::tiff_dng::CfaPattern;

        for &cfa in &[
            CfaPattern::RGGB,
            CfaPattern::GRBG,
            CfaPattern::GBRG,
            CfaPattern::BGGR,
        ] {
            for &w in &[6usize, 8, 10, 14, 15, 16, 34, 65] {
                let mut rows = [
                    vec![0.0f32; w + 4],
                    vec![0.0f32; w + 4],
                    vec![0.0f32; w + 4],
                    vec![0.0f32; w + 4],
                    vec![0.0f32; w + 4],
                ];
                for (r, row) in rows.iter_mut().enumerate() {
                    for (x, slot) in row.iter_mut().enumerate() {
                        let v = ((r * 31 + x * 17 + 5) % 1000) as f32 / 999.0;
                        *slot = v;
                    }
                }
                for y in 0..2 {
                    let mut got = vec![[0.0f32; 3]; w];
                    let mut exp = vec![[0.0f32; 3]; w];
                    demosaic_row_malvar(
                        &rows[0], &rows[1], &rows[2], &rows[3], &rows[4], w, y, cfa, &mut got,
                    );
                    demosaic_row_malvar_scalar(
                        &rows[0], &rows[1], &rows[2], &rows[3], &rows[4], w, y, cfa, &mut exp,
                    );
                    for x in 0..w {
                        for c in 0..3 {
                            let d = (got[x][c] - exp[x][c]).abs();
                            assert!(
                                d < 1e-5,
                                "malvar mismatch cfa={cfa:?} w={w} y={y} x={x} c={c}: neon={} scalar={}",
                                got[x][c],
                                exp[x][c]
                            );
                        }
                    }
                }
            }
        }
    }

    #[cfg(target_arch = "aarch64")]
    #[test]
    fn neon_half_size_demosaic_matches_scalar_all_cfa() {
        use crate::color::FrameColorParams;
        use crate::demosaic::{demosaic_row_half_size, demosaic_row_half_size_scalar};
        use crate::tiff_dng::CfaPattern;

        let color = FrameColorParams {
            black: [64.0, 62.0, 65.0, 63.0],
            scale: [1.8 / 16319.0, 1.0 / 16321.0, 1.0 / 16318.0, 1.4 / 16320.0],
            cam_to_target: [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0],
            yuv_kr_kg_kb: [0.2126, 0.7152, 0.0722],
            apply_apple_log: false,
        };

        for &cfa in &[
            CfaPattern::RGGB,
            CfaPattern::GRBG,
            CfaPattern::GBRG,
            CfaPattern::BGGR,
        ] {
            for &(w, h) in &[(8usize, 4usize), (14, 5), (18, 6), (66, 7)] {
                let mut bayer = vec![0u16; w * h];
                for (i, slot) in bayer.iter_mut().enumerate() {
                    *slot = ((i * 571 + 41) % 16384) as u16;
                }
                let half_w = w / 2;
                let half_h = h.div_ceil(2);
                for hy in 0..half_h {
                    let mut got = vec![[0.0f32; 3]; half_w];
                    let mut exp = vec![[0.0f32; 3]; half_w];
                    demosaic_row_half_size(&bayer, w, h, hy, cfa, &color, &mut got);
                    demosaic_row_half_size_scalar(&bayer, w, h, hy, cfa, &color, &mut exp);
                    for x in 0..half_w {
                        for c in 0..3 {
                            let d = (got[x][c] - exp[x][c]).abs();
                            assert!(
                                d < 1e-6,
                                "half_size mismatch cfa={cfa:?} w={w} h={h} hy={hy} x={x} c={c}: neon={} scalar={}",
                                got[x][c],
                                exp[x][c]
                            );
                        }
                    }
                }
            }
        }
    }

    #[cfg(target_arch = "aarch64")]
    #[test]
    fn neon_apple_log_matches_lut16_across_all_65536_values() {
        use crate::color::{apple_log_4_neon, apple_log_lut16};
        use std::arch::aarch64::{vld1q_f32, vst1q_f32};

        let lut = apple_log_lut16();
        let mut max_diff = 0i32;
        for base in (0u32..65536).step_by(4) {
            let inp = [
                base as f32 / 65535.0,
                (base + 1) as f32 / 65535.0,
                (base + 2) as f32 / 65535.0,
                (base + 3) as f32 / 65535.0,
            ];
            let mut out = [0.0f32; 4];
            unsafe {
                let v = apple_log_4_neon(vld1q_f32(inp.as_ptr()));
                vst1q_f32(out.as_mut_ptr(), v);
            }
            for (k, &val) in out.iter().enumerate() {
                let idx = (base + k as u32) as usize;
                let got16 = (val * 65535.0).round().clamp(0.0, 65535.0) as i32;
                let ref16 = lut[idx] as i32;
                let diff = (got16 - ref16).abs();
                if diff > max_diff {
                    max_diff = diff;
                }
                if matches!(idx, 0 | 655 | 11796 | 65535) {
                    assert_eq!(got16, ref16, "Apple Log anchor {idx} mismatch");
                }
            }
        }
        assert!(
            max_diff <= 1,
            "NEON Apple Log max_diff={max_diff} LSB (> 1 LSB)"
        );
    }

    #[cfg(target_arch = "aarch64")]
    #[test]
    fn neon_grade_and_pack_yuv_matches_scalar_bt709_applelog_and_lut() {
        use crate::color::{apple_log_lut16, CubeLut3D, FrameColorParams};

        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../sample-luts");
        let lut = CubeLut3D::from_file(root.join("golden_hour_17.cube").to_str().unwrap())
            .expect("golden_hour_17.cube");

        let w = 34usize; // Exercises 4x8 NEON chunks + 2-pixel scalar tail + right-edge padding!
        let y_stride = 48usize;
        let c_stride = 24usize;
        let mut cam_rgb = vec![[0.0f32; 3]; w];
        for (x, px) in cam_rgb.iter_mut().enumerate() {
            px[0] = ((x * 29 + 3) % 100) as f32 / 99.0;
            px[1] = ((x * 47 + 11) % 100) as f32 / 99.0;
            px[2] = ((x * 71 + 19) % 100) as f32 / 99.0;
        }

        let cases = [
            (
                "bt709_none",
                FrameColorParams {
                    black: [0.0; 4],
                    scale: [1.0; 4],
                    cam_to_target: [
                        1.8087, -0.3836, -0.4251, -0.1526, 1.4540, -0.3014, 0.0758, -0.6642, 1.5885,
                    ],
                    yuv_kr_kg_kb: [0.2126, 0.7152, 0.0722],
                    apply_apple_log: false,
                },
                None,
                None,
                0.0,
            ),
            (
                "applelog_only",
                FrameColorParams {
                    black: [0.0; 4],
                    scale: [1.0; 4],
                    cam_to_target: [
                        1.0879, 0.2093, -0.2972, -0.0145, 1.3030, -0.2885, 0.0840, -0.4731, 1.3891,
                    ],
                    yuv_kr_kg_kb: [0.2627, 0.6780, 0.0593],
                    apply_apple_log: true,
                },
                Some(apple_log_lut16()),
                None,
                0.0,
            ),
            (
                "applelog_lut_065",
                FrameColorParams {
                    black: [0.0; 4],
                    scale: [1.0; 4],
                    cam_to_target: [
                        1.0879, 0.2093, -0.2972, -0.0145, 1.3030, -0.2885, 0.0840, -0.4731, 1.3891,
                    ],
                    yuv_kr_kg_kb: [0.2627, 0.6780, 0.0593],
                    apply_apple_log: true,
                },
                Some(apple_log_lut16()),
                Some(&lut),
                0.65,
            ),
            (
                "applelog_lut_100",
                FrameColorParams {
                    black: [0.0; 4],
                    scale: [1.0; 4],
                    cam_to_target: [
                        1.0879, 0.2093, -0.2972, -0.0145, 1.3030, -0.2885, 0.0840, -0.4731, 1.3891,
                    ],
                    yuv_kr_kg_kb: [0.2627, 0.6780, 0.0593],
                    apply_apple_log: true,
                },
                Some(apple_log_lut16()),
                Some(&lut),
                1.0,
            ),
        ];

        for (label, color, alut, clut, lint) in cases {
            let (mut gy, mut gu, mut gv) = (
                vec![0.0f32; y_stride],
                vec![0.0f32; c_stride],
                vec![0.0f32; c_stride],
            );
            let (mut ey, mut eu, mut ev) = (
                vec![0.0f32; y_stride],
                vec![0.0f32; c_stride],
                vec![0.0f32; c_stride],
            );
            color.grade_and_pack_yuv_row(&cam_rgb, alut, clut, lint, &mut gy, &mut gu, &mut gv);
            color.grade_and_pack_yuv_row_scalar(
                &cam_rgb, alut, clut, lint, &mut ey, &mut eu, &mut ev,
            );

            for x in 0..y_stride {
                let d = (gy[x] - ey[x]).abs();
                assert!(
                    d < 0.05,
                    "{label} Y mismatch x={x}: neon={} scalar={}",
                    gy[x],
                    ey[x]
                );
            }
            for p in 0..c_stride {
                let du = (gu[p] - eu[p]).abs();
                let dv = (gv[p] - ev[p]).abs();
                assert!(
                    du < 0.05,
                    "{label} U mismatch p={p}: neon={} scalar={}",
                    gu[p],
                    eu[p]
                );
                assert!(
                    dv < 0.05,
                    "{label} V mismatch p={p}: neon={} scalar={}",
                    gv[p],
                    ev[p]
                );
            }
        }
    }

    #[test]
    fn clipped_highlight_is_neutral_white_and_10bit_parallel_strip_unpacks_exact() {
        use crate::color::{DngColorMode, DngMap, FrameColorParams};
        use crate::demosaic::{demosaic_row_malvar, normalize_bayer_row_padded};
        use crate::ljpeg::unpack_dng_bayer;
        use crate::tiff_dng::{
            CfaPattern, DataLayout, DngCompression, DngMetadata, RawPhotometric,
        };

        // 128x96 single-strip 10-bit packed DNG (>= 64 rows -> exercises parallel single-strip unpack
        // AND 8-pixel/10-byte fast unpacker!). Top half = neutral gray midtone, bottom half = blown window
        // saturating at 812 (78% of 1023-64, triggering LibRaw `adjust_maximum(thr=0.75)`!).
        let (w, h) = (128usize, 96usize);
        let bl = 64u16;
        let wl = 1023u16;
        let raw_hi = 812u16; // (812 - 64) / (1023 - 64) = 0.780 > 0.75
        let asn = [0.5f64, 1.0, 0.7];
        let mut expected = vec![0u16; w * h];
        for y in 0..h {
            for x in 0..w {
                let cell = ((y & 1) << 1) | (x & 1);
                let ch = [0, 1, 1, 2][cell];
                let v = if y < h / 2 {
                    (bl as f64 + 250.0 * asn[ch]).round() as u16
                } else {
                    raw_hi
                };
                expected[y * w + x] = v.min(wl);
            }
        }
        let mut packed = Vec::with_capacity(w * h * 10 / 8);
        for row in expected.chunks_exact(w) {
            for g in row.chunks_exact(4) {
                packed.push((g[0] >> 2) as u8);
                packed.push((((g[0] & 3) << 6) | (g[1] >> 4)) as u8);
                packed.push((((g[1] & 0xF) << 4) | (g[2] >> 6)) as u8);
                packed.push((((g[2] & 0x3F) << 2) | (g[3] >> 8)) as u8);
                packed.push((g[3] & 0xFF) as u8);
            }
        }

        let meta = DngMetadata {
            little_endian: true,
            photometric: RawPhotometric::BayerCfa,
            samples_per_pixel: 1,
            raw_w: w as u32,
            raw_h: h as u32,
            crop_x: 0,
            crop_y: 0,
            crop_w: w as u32,
            crop_h: h as u32,
            bits_per_sample: 10,
            compression: DngCompression::Uncompressed,
            layout: DataLayout::Strips {
                rows_per_strip: h as u32,
                offsets: vec![0],
                byte_counts: vec![packed.len() as u32],
            },
            raw_cfa: CfaPattern::RGGB,
            crop_cfa: CfaPattern::RGGB,
            black_level: [bl as f32; 4],
            white_level: wl as f32,
            linearization_table: None,
            color_matrix_1: Some([
                0.7675, -0.2195, -0.0305, -0.5860, 1.4118, 0.1857, -0.2425, 0.4007, 0.6578,
            ]),
            color_matrix_2: None,
            camera_calibration_1: None,
            camera_calibration_2: None,
            forward_matrix_1: None,
            forward_matrix_2: None,
            illuminant_1: 21,
            illuminant_2: 0,
            as_shot_neutral: Some(asn),
            as_shot_white_xy: None,
            lens_shading: None,
        };

        let mut bayer = Vec::new();
        let mut scratch = Vec::new();
        unpack_dng_bayer(&packed, &meta, &mut bayer, &mut scratch).expect("10-bit unpack");
        assert_eq!(bayer, expected, "10-bit single-strip unpack mismatch");

        for &map in &[DngMap::None, DngMap::AppleLog] {
            let color = FrameColorParams::from_dng(&meta, &bayer, DngColorMode::Camera, map);
            // Verify adjust_maximum scaled effective range from 959 -> 748 (LibRaw parity!).
            let expected_g_scale = 1.0f32 / (raw_hi - bl) as f32;
            assert!(
                (color.scale[1] - expected_g_scale).abs() < 1e-6,
                "adjust_maximum scale mismatch: got {} expected {}",
                color.scale[1],
                expected_g_scale
            );

            // Demosaic a highlight row (y = 72) and verify pure neutral white (zero pink cast!).
            let mut rows = [
                vec![0.0f32; w + 4],
                vec![0.0f32; w + 4],
                vec![0.0f32; w + 4],
                vec![0.0f32; w + 4],
                vec![0.0f32; w + 4],
            ];
            for (k, rbuf) in rows.iter_mut().enumerate() {
                normalize_bayer_row_padded(&bayer, w, h, 72 + k as isize - 2, &color, rbuf);
            }
            let mut rgb_row = vec![[0.0f32; 3]; w];
            demosaic_row_malvar(
                &rows[0],
                &rows[1],
                &rows[2],
                &rows[3],
                &rows[4],
                w,
                72,
                meta.crop_cfa,
                &mut rgb_row,
            );
            let graded = color.grade_pixel(rgb_row[w / 2], None, None, 0.0);
            for ch in 0..3 {
                assert!(
                    (graded[ch] - 1.0).abs() < 1e-5,
                    "highlight cast in map={map:?}: got {graded:?}"
                );
            }

            // Demosaic a midtone gray row (y = 24) and verify exact LibRaw exposure (~250/748).
            for (k, rbuf) in rows.iter_mut().enumerate() {
                normalize_bayer_row_padded(&bayer, w, h, 24 + k as isize - 2, &color, rbuf);
            }
            demosaic_row_malvar(
                &rows[0],
                &rows[1],
                &rows[2],
                &rows[3],
                &rows[4],
                w,
                24,
                meta.crop_cfa,
                &mut rgb_row,
            );
            let mid = color.grade_pixel(rgb_row[w / 2], None, None, 0.0);
            let expect_mid = 250.0f32 / (raw_hi - bl) as f32;
            for ch in 0..3 {
                assert!(
                    (mid[ch] - expect_mid).abs() < 2e-3,
                    "midtone exposure mismatch map={map:?}: got {mid:?} expect {expect_mid}"
                );
            }
        }
    }

    #[cfg(target_arch = "aarch64")]
    #[test]
    fn neon_fast_quant_and_ac_energy_match_scalar_bit_exact() {
        use crate::prores::{
            sum_luma_ac_energy, sum_luma_ac_energy_scalar, FastQuant, ProresProfile,
        };

        let mut blocks = [[0i32; 64]; 32];
        for (b, blk) in blocks.iter_mut().enumerate() {
            for (i, slot) in blk.iter_mut().enumerate() {
                let raw = (((b * 131 + i * 977 + 19) % 40_000) as i32) - 20_000;
                *slot = raw;
            }
            // Inject deadzone boundary stress values
            blk[1] = 0;
            blk[2] = 1;
            blk[3] = -1;
            blk[4] = 2;
            blk[5] = -2;
            blk[6] = 28_672;
            blk[7] = -28_672;
        }

        for n in [1usize, 4, 8, 16, 32] {
            let got_e = sum_luma_ac_energy(&blocks[..n]);
            let exp_e = sum_luma_ac_energy_scalar(&blocks[..n]);
            assert_eq!(got_e, exp_e, "AC energy mismatch for n={n}");
        }

        for prof in [
            ProresProfile::Proxy,
            ProresProfile::Lt,
            ProresProfile::Standard,
            ProresProfile::Hq,
        ] {
            let (lq, cq) = prof.qmats();
            for qmat in [lq, cq] {
                for &qs in &[1u8, 4, 5, 8, 16, 48, 128, 160, 224] {
                    let fq = FastQuant::new(qmat, qs);
                    for blk in &blocks[..8] {
                        let mut got = [0i32; 64];
                        let mut exp = [0i32; 64];
                        fq.quantize_block(blk, &mut got);
                        fq.quantize_block_scalar(blk, &mut exp);
                        assert_eq!(got, exp, "FastQuant NEON mismatch prof={prof:?} qs={qs}");
                    }
                }
            }
        }
    }

    #[cfg(target_arch = "aarch64")]
    #[test]
    fn neon_65cube_lut_and_yuv_packers_match_scalar() {
        use crate::color::{apple_log_lut16, CubeLut3D, FrameColorParams};
        use crate::pipeline::{
            pack_c420_f32_to_u8, pack_c420_f32_to_u8_scalar, pack_uv420_f32_to_nv12,
            pack_uv420_f32_to_nv12_scalar, pack_y_f32_to_u8, pack_y_f32_to_u8_scalar,
        };

        // Synthetic non-linear 65^3 Resolve-sized .cube LUT exercising all 6 simplices & u16x4 NEON path.
        let n = 65usize;
        let mut text = format!("LUT_3D_SIZE {n}\n");
        for b in 0..n {
            let fb = b as f32 / (n - 1) as f32;
            for g in 0..n {
                let fg = g as f32 / (n - 1) as f32;
                for r in 0..n {
                    let fr = r as f32 / (n - 1) as f32;
                    let or = (0.85 * fr + 0.10 * fg + 0.05 * fb * fb).clamp(0.0, 1.0);
                    let og = (0.05 * fr + 0.88 * fg + 0.07 * fb).clamp(0.0, 1.0);
                    let ob = (0.08 * fr * fr + 0.07 * fg + 0.85 * fb).clamp(0.0, 1.0);
                    text.push_str(&format!("{or:.5} {og:.5} {ob:.5}\n"));
                }
            }
        }
        let lut65 = CubeLut3D::parse(&text).expect("parse 65^3 cube");

        let color = FrameColorParams {
            black: [0.0; 4],
            scale: [1.0; 4],
            cam_to_target: [
                1.0879, 0.2093, -0.2972, -0.0145, 1.3030, -0.2885, 0.0840, -0.4731, 1.3891,
            ],
            yuv_kr_kg_kb: [0.2627, 0.6780, 0.0593],
            apply_apple_log: true,
        };

        let w = 50usize; // 6x8 NEON chunks + 2-pixel scalar tail
        let mut cam_rgb = vec![[0.0f32; 3]; w];
        for (x, px) in cam_rgb.iter_mut().enumerate() {
            px[0] = ((x * 37 + 5) % 101) as f32 / 100.0;
            px[1] = ((x * 59 + 13) % 101) as f32 / 100.0;
            px[2] = ((x * 83 + 29) % 101) as f32 / 100.0;
        }

        for &lint in &[0.65f32, 1.0f32] {
            let (mut gy, mut gu, mut gv) = (vec![0.0f32; 64], vec![0.0f32; 32], vec![0.0f32; 32]);
            let (mut ey, mut eu, mut ev) = (vec![0.0f32; 64], vec![0.0f32; 32], vec![0.0f32; 32]);
            color.grade_and_pack_yuv_row(
                &cam_rgb,
                Some(apple_log_lut16()),
                Some(&lut65),
                lint,
                &mut gy,
                &mut gu,
                &mut gv,
            );
            color.grade_and_pack_yuv_row_scalar(
                &cam_rgb,
                Some(apple_log_lut16()),
                Some(&lut65),
                lint,
                &mut ey,
                &mut eu,
                &mut ev,
            );
            for x in 0..64 {
                assert!(
                    (gy[x] - ey[x]).abs() < 0.08,
                    "65^3 LUT Y mismatch lint={lint} x={x}: {} vs {}",
                    gy[x],
                    ey[x]
                );
            }
            for p in 0..32 {
                assert!((gu[p] - eu[p]).abs() < 0.08);
                assert!((gv[p] - ev[p]).abs() < 0.08);
            }
        }

        let mut y_in = vec![0.0f32; 50];
        let mut u0 = vec![0.0f32; 25];
        let mut u1 = vec![0.0f32; 25];
        let mut v0 = vec![0.0f32; 25];
        let mut v1 = vec![0.0f32; 25];
        for (i, s) in y_in.iter_mut().enumerate() {
            *s = (i as f32 * 18.7) - 448.0;
        }
        for i in 0..25 {
            u0[i] = (i as f32 * 31.3) - 400.0;
            u1[i] = (i as f32 * 27.1) - 350.0;
            v0[i] = 380.0 - (i as f32 * 29.5);
            v1[i] = 320.0 - (i as f32 * 24.9);
        }
        let (mut gy8, mut ey8) = (vec![0u8; 50], vec![0u8; 50]);
        pack_y_f32_to_u8(&y_in, &mut gy8, 50);
        pack_y_f32_to_u8_scalar(&y_in, &mut ey8, 50);
        assert_eq!(gy8, ey8, "pack_y_f32_to_u8 NEON mismatch");

        let (mut gc8, mut ec8) = (vec![0u8; 25], vec![0u8; 25]);
        pack_c420_f32_to_u8(&u0, &u1, &mut gc8, 25);
        pack_c420_f32_to_u8_scalar(&u0, &u1, &mut ec8, 25);
        assert_eq!(gc8, ec8, "pack_c420_f32_to_u8 NEON mismatch");

        let (mut gnv, mut env) = (vec![0u8; 50], vec![0u8; 50]);
        pack_uv420_f32_to_nv12(&u0, &u1, &v0, &v1, &mut gnv, 25);
        pack_uv420_f32_to_nv12_scalar(&u0, &u1, &v0, &v1, &mut env, 25);
        assert_eq!(gnv, env, "pack_uv420_f32_to_nv12 NEON mismatch");
    }

    #[test]
    fn lens_shading_neon_and_half_size_match_exact_bilinear_all_cfa() {
        use crate::color::FrameColorParams;
        use crate::demosaic::{
            demosaic_row_half_size_shaded, normalize_bayer_row_padded_shaded,
            normalize_bayer_row_padded_shaded_scalar,
        };
        use crate::tiff_dng::CfaPattern;

        let mw = 17usize;
        let mh = 13usize;
        let make_ch = |corner_gain: f32| -> Vec<f32> {
            let mut v = Vec::with_capacity(mw * mh);
            for gy in 0..mh {
                let ny = (gy as f32 / (mh - 1) as f32) * 2.0 - 1.0;
                for gx in 0..mw {
                    let nx = (gx as f32 / (mw - 1) as f32) * 2.0 - 1.0;
                    let r2 = (nx * nx + ny * ny) * 0.5;
                    v.push(1.05 + (corner_gain - 1.05) * r2);
                }
            }
            v
        };
        let raw_chs = [make_ch(4.5), make_ch(3.8), make_ch(3.7), make_ch(3.5)];
        let color = FrameColorParams {
            black: [64.0, 64.0, 63.0, 64.0],
            scale: [1.9 / 959.0, 1.0 / 959.0, 1.0 / 959.0, 1.5 / 959.0],
            cam_to_target: [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0],
            yuv_kr_kg_kb: [0.2126, 0.7152, 0.0722],
            apply_apple_log: false,
        };

        for cfa in [
            CfaPattern::RGGB,
            CfaPattern::GRBG,
            CfaPattern::GBRG,
            CfaPattern::BGGR,
        ] {
            // Test center-crop mapping (e.g. 134x98 cropped inside 160x120 full sensor).
            let (w, h) = (134usize, 98usize);
            let ls = LensShadingMap::from_camera2_rgbg(
                cfa,
                mw,
                mh,
                raw_chs.clone(),
                w as u32,
                h as u32,
                160,
                120,
            )
            .unwrap();
            // Minimum normalized gain must be 1.0 (center exposure preserved).
            let center_g = ls.sample_cell(0, w / 2, h / 2);
            assert!((center_g - 1.0).abs() < 0.05, "center gain {center_g}");

            let mut bayer = vec![0u16; w * h];
            for y in 0..h {
                for x in 0..w {
                    bayer[y * w + x] = (80 + ((x * 11 + y * 7) % 350)) as u16;
                }
            }
            let mut got = vec![0.0f32; w + 4];
            let mut exp = vec![0.0f32; w + 4];
            for y in [-1isize, 0, 1, 27, 48, 97, 98] {
                normalize_bayer_row_padded_shaded(&bayer, w, h, y, &color, Some(&ls), &mut got);
                normalize_bayer_row_padded_shaded_scalar(&bayer, w, h, y, &color, &ls, &mut exp);
                for x in 0..(w + 4) {
                    assert!(
                        (got[x] - exp[x]).abs() < 1e-5,
                        "shaded normalize mismatch cfa={cfa:?} y={y} x={x}: {} vs {}",
                        got[x],
                        exp[x]
                    );
                }
            }
            // Verify half-size shaded row matches direct bilinear sample_cell.
            let mut half_rgb = vec![[0.0f32; 3]; w / 2];
            demosaic_row_half_size_shaded(&bayer, w, h, 3, cfa, &color, Some(&ls), &mut half_rgb);
            for (hx, &px) in half_rgb.iter().enumerate() {
                let (x0, x1, y0, y1) = (hx * 2, hx * 2 + 1, 6, 7);
                let mut ref_acc = [0.0f32; 3];
                for &(cx, cy, cell) in &[
                    (x0, y0, 0usize),
                    (x1, y0, 1usize),
                    (x0, y1, 2usize),
                    (x1, y1, 3usize),
                ] {
                    let g = ls.sample_cell(cell, cx, cy);
                    let v =
                        ((bayer[cy * w + cx] as f32 - color.black[cell]) * color.scale[cell] * g)
                            .clamp(0.0, 1.0);
                    ref_acc[cfa.0[cell] as usize] += v;
                }
                ref_acc[1] *= 0.5;
                for c in 0..3 {
                    assert!((px[c] - ref_acc[c]).abs() < 1e-5);
                }
            }
        }
    }

    #[cfg(target_arch = "aarch64")]
    #[test]
    fn neon_grade_and_pack_gbrp16_matches_scalar_all_modes() {
        use crate::color::{apple_log_lut16, CubeLut3D, FrameColorParams};

        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../sample-luts");
        let lut = CubeLut3D::from_file(root.join("golden_hour_17.cube").to_str().unwrap())
            .expect("golden_hour_17.cube");

        let cases = [
            (
                "bt709_none",
                FrameColorParams {
                    black: [0.0; 4],
                    scale: [1.0; 4],
                    cam_to_target: [
                        1.8087, -0.3836, -0.4251, -0.1526, 1.4540, -0.3014, 0.0758, -0.6642, 1.5885,
                    ],
                    yuv_kr_kg_kb: [0.2126, 0.7152, 0.0722],
                    apply_apple_log: false,
                },
                None,
                None,
                0.0f32,
            ),
            (
                "applelog_only",
                FrameColorParams {
                    black: [0.0; 4],
                    scale: [1.0; 4],
                    cam_to_target: [
                        1.0879, 0.2093, -0.2972, -0.0145, 1.3030, -0.2885, 0.0840, -0.4731, 1.3891,
                    ],
                    yuv_kr_kg_kb: [0.2627, 0.6780, 0.0593],
                    apply_apple_log: true,
                },
                Some(apple_log_lut16()),
                None,
                0.0f32,
            ),
            (
                "applelog_lut_065",
                FrameColorParams {
                    black: [0.0; 4],
                    scale: [1.0; 4],
                    cam_to_target: [
                        1.0879, 0.2093, -0.2972, -0.0145, 1.3030, -0.2885, 0.0840, -0.4731, 1.3891,
                    ],
                    yuv_kr_kg_kb: [0.2627, 0.6780, 0.0593],
                    apply_apple_log: true,
                },
                Some(apple_log_lut16()),
                Some(&lut),
                0.65f32,
            ),
            (
                "applelog_lut_100",
                FrameColorParams {
                    black: [0.0; 4],
                    scale: [1.0; 4],
                    cam_to_target: [
                        1.0879, 0.2093, -0.2972, -0.0145, 1.3030, -0.2885, 0.0840, -0.4731, 1.3891,
                    ],
                    yuv_kr_kg_kb: [0.2627, 0.6780, 0.0593],
                    apply_apple_log: true,
                },
                Some(apple_log_lut16()),
                Some(&lut),
                1.0f32,
            ),
        ];

        for &w in &[3usize, 7, 8, 9, 34, 37] {
            let mut cam_rgb = vec![[0.0f32; 3]; w];
            for (x, px) in cam_rgb.iter_mut().enumerate() {
                px[0] = ((x * 29 + 3) % 100) as f32 / 99.0;
                px[1] = ((x * 47 + 11) % 100) as f32 / 99.0;
                px[2] = ((x * 71 + 19) % 100) as f32 / 99.0;
            }
            for (label, color, alut, clut, lint) in &cases {
                let (mut gg, mut gb, mut gr) =
                    (vec![0u8; w * 2], vec![0u8; w * 2], vec![0u8; w * 2]);
                let (mut eg, mut eb, mut er) =
                    (vec![0u8; w * 2], vec![0u8; w * 2], vec![0u8; w * 2]);
                color.grade_and_pack_gbrp16_row(
                    &cam_rgb, *alut, *clut, *lint, &mut gg, &mut gb, &mut gr,
                );
                color.grade_and_pack_gbrp16_row_scalar(
                    &cam_rgb, *alut, *clut, *lint, &mut eg, &mut eb, &mut er,
                );
                // Allow <= 2 LSB difference from compact u16x4 NEON LUT + float32 Apple Log poly.
                for x in 0..w {
                    for (ch_name, got_b, exp_b) in
                        [("G", &gg, &eg), ("B", &gb, &eb), ("R", &gr, &er)]
                    {
                        let gv = u16::from_le_bytes([got_b[x * 2], got_b[x * 2 + 1]]) as i32;
                        let ev = u16::from_le_bytes([exp_b[x * 2], exp_b[x * 2 + 1]]) as i32;
                        assert!(
                            (gv - ev).abs() <= 2,
                            "{label} w={w} x={x} {ch_name}: neon={gv} scalar={ev}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn dng_probe_header_and_decode_gbrp16_cover_odd_half_height_truncation_and_linear_raw() {
        use crate::ffi::{
            prf_rs_decode_dng_gbrp16, prf_rs_probe_dng_header, prf_rs_session_create,
            prf_rs_session_destroy, PrfRsConfig, PrfRsFrameMeta,
        };
        use std::ffi::CString;

        fn build_minimal_dng(w: u32, h: u32, photometric: u16, truncate_bytes: usize) -> Vec<u8> {
            let num_entries: u16 = 12;
            let ifd_off: u32 = 8;
            let extra_off: u32 = ifd_off + 2 + (num_entries as u32) * 12 + 4;
            let pixel_off: u32 = (extra_off + 128 + 15) & !15;
            let pixel_bytes = (w as usize) * (h as usize) * 2;
            let mut buf = vec![0u8; pixel_off as usize + pixel_bytes];
            buf[0..2].copy_from_slice(b"II");
            buf[2..4].copy_from_slice(&42u16.to_le_bytes());
            buf[4..8].copy_from_slice(&ifd_off.to_le_bytes());

            // Write AsShotNeutral (3 RATIONALs = 24 bytes) at extra_off
            let asn_off = extra_off as usize;
            let asn_pairs: [(u32, u32); 3] = [(500, 1000), (1000, 1000), (750, 1000)];
            for (k, (n, d)) in asn_pairs.iter().enumerate() {
                buf[asn_off + k * 8..asn_off + k * 8 + 4].copy_from_slice(&n.to_le_bytes());
                buf[asn_off + k * 8 + 4..asn_off + k * 8 + 8].copy_from_slice(&d.to_le_bytes());
            }

            let mut cur_ifd = ifd_off as usize;
            buf[cur_ifd..cur_ifd + 2].copy_from_slice(&num_entries.to_le_bytes());
            cur_ifd += 2;
            let mut write_tag = |tag: u16, typ: u16, count: u32, val: u32| {
                buf[cur_ifd..cur_ifd + 2].copy_from_slice(&tag.to_le_bytes());
                buf[cur_ifd + 2..cur_ifd + 4].copy_from_slice(&typ.to_le_bytes());
                buf[cur_ifd + 4..cur_ifd + 8].copy_from_slice(&count.to_le_bytes());
                buf[cur_ifd + 8..cur_ifd + 12].copy_from_slice(&val.to_le_bytes());
                cur_ifd += 12;
            };

            write_tag(256, 4, 1, w); // ImageWidth
            write_tag(257, 4, 1, h); // ImageLength
            write_tag(258, 3, 1, 16); // BitsPerSample
            write_tag(259, 3, 1, 1); // Compression = Uncompressed
            write_tag(262, 3, 1, photometric as u32); // Photometric (32803=CFA, 34892=LinearRaw)
            write_tag(273, 4, 1, pixel_off); // StripOffsets
            write_tag(277, 3, 1, 1); // SamplesPerPixel
            write_tag(278, 4, 1, h); // RowsPerStrip
            write_tag(279, 4, 1, pixel_bytes as u32); // StripByteCounts
            write_tag(33421, 3, 2, 2 | (2 << 16)); // CFARepeatPatternDim = [2, 2]
            write_tag(33422, 1, 4, u32::from_le_bytes([0, 1, 1, 2])); // CFAPattern = RGGB
            write_tag(50728, 5, 3, extra_off); // AsShotNeutral

            // Fill smooth Bayer gradient
            let mut off = pixel_off as usize;
            for y in 0..h as usize {
                for x in 0..w as usize {
                    let v = (4096 + ((x * 220 + y * 180) % 45000)) as u16;
                    buf[off..off + 2].copy_from_slice(&v.to_le_bytes());
                    off += 2;
                }
            }
            if truncate_bytes > 0 {
                let new_len = buf.len().saturating_sub(truncate_bytes);
                buf.truncate(new_len);
            }
            buf
        }

        // 130x98 -> half-size is 65x49 (ODD width & height, exercises the 4000x2250 -> 2000x1125 case!)
        let valid_dng = build_minimal_dng(130, 98, 32803, 0);
        let truncated_dng = build_minimal_dng(130, 98, 32803, 64);
        let linear_raw_dng = build_minimal_dng(130, 98, 34892, 0);

        let mut rw = 0u32;
        let mut rh = 0u32;
        let mut err = [0 as std::os::raw::c_char; 256];
        unsafe {
            assert_eq!(
                prf_rs_probe_dng_header(
                    valid_dng.as_ptr(),
                    valid_dng.len(),
                    &mut rw,
                    &mut rh,
                    err.as_mut_ptr(),
                    err.len(),
                ),
                0
            );
            assert_eq!((rw, rh), (130, 98));

            // Truncated payload must fail with PRF_RS_INVALID (2)
            assert_eq!(
                prf_rs_probe_dng_header(
                    truncated_dng.as_ptr(),
                    truncated_dng.len(),
                    &mut rw,
                    &mut rh,
                    err.as_mut_ptr(),
                    err.len(),
                ),
                2
            );

            // LinearRaw (Photometric=34892) is now natively supported and must return PRF_RS_OK (0)
            assert_eq!(
                prf_rs_probe_dng_header(
                    linear_raw_dng.as_ptr(),
                    linear_raw_dng.len(),
                    &mut rw,
                    &mut rh,
                    err.as_mut_ptr(),
                    err.len(),
                ),
                0
            );
            assert_eq!((rw, rh), (130, 98));

            // Non-RAW standard RGB TIFF (Photometric=2) must report PRF_RS_UNSUPPORTED (1)
            let rgb_tiff = build_minimal_dng(130, 98, 2, 0);
            assert_eq!(
                prf_rs_probe_dng_header(
                    rgb_tiff.as_ptr(),
                    rgb_tiff.len(),
                    &mut rw,
                    &mut rh,
                    err.as_mut_ptr(),
                    err.len(),
                ),
                1
            );

            // Decode to half-size (65x49) GBRP16LE with Apple Log + .cube LUT via FFI
            let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../sample-luts");
            let lut_c = CString::new(root.join("golden_hour_17.cube").to_str().unwrap()).unwrap();
            let cfg = PrfRsConfig {
                out_w: 0,
                out_h: 0,
                prores_profile: 3,
                dng_quality: 1, // BALANCED -> force_half_size=1 overrides to 65x49
                dng_color: 0,
                dng_map: 1, // Apple Log
                lut_path: lut_c.as_ptr(),
                lut_intensity: 0.75,
                threads: 2,
                disable_lens_shading: 0,
            };
            let sess = prf_rs_session_create(&cfg, err.as_mut_ptr(), err.len());
            assert!(!sess.is_null(), "session create failed");

            let (pw, ph) = (65usize, 49usize);
            let stride = ((pw * 2) + 31) & !31; // 32-byte aligned linesize like FFmpeg AVFrame
            let mut g_plane = vec![0u8; ph * stride];
            let mut b_plane = vec![0u8; ph * stride];
            let mut r_plane = vec![0u8; ph * stride];
            let mut meta = std::mem::zeroed::<PrfRsFrameMeta>();
            let rc = prf_rs_decode_dng_gbrp16(
                sess,
                valid_dng.as_ptr(),
                valid_dng.len(),
                1,
                g_plane.as_mut_ptr(),
                stride,
                b_plane.as_mut_ptr(),
                stride,
                r_plane.as_mut_ptr(),
                stride,
                &mut meta,
                err.as_mut_ptr(),
                err.len(),
            );
            assert_eq!(rc, 0, "prf_rs_decode_dng_gbrp16 failed");
            assert_eq!(
                (meta.raw_w, meta.raw_h, meta.out_w, meta.out_h),
                (130, 98, 65, 49)
            );
            // Verify non-zero pixel values written across full odd height including row 48
            let last_g = u16::from_le_bytes([
                g_plane[48 * stride + 64 * 2],
                g_plane[48 * stride + 64 * 2 + 1],
            ]);
            assert!(
                last_g > 9000,
                "unexpected dark pixel at bottom-right: {last_g}"
            );

            // LinearRaw (Photometric=34892) is now natively decoded by decode_dng_gbrp16 (rc == 0)
            let rc_lin = prf_rs_decode_dng_gbrp16(
                sess,
                linear_raw_dng.as_ptr(),
                linear_raw_dng.len(),
                1,
                g_plane.as_mut_ptr(),
                stride,
                b_plane.as_mut_ptr(),
                stride,
                r_plane.as_mut_ptr(),
                stride,
                &mut meta,
                err.as_mut_ptr(),
                err.len(),
            );
            assert_eq!(rc_lin, 0);
            assert_eq!((meta.out_w, meta.out_h), (pw as u32, ph as u32));

            // Non-RAW standard RGB TIFF (Photometric=2) must return PRF_RS_UNSUPPORTED (1)
            let rc_rgb = prf_rs_decode_dng_gbrp16(
                sess,
                rgb_tiff.as_ptr(),
                rgb_tiff.len(),
                1,
                g_plane.as_mut_ptr(),
                stride,
                b_plane.as_mut_ptr(),
                stride,
                r_plane.as_mut_ptr(),
                stride,
                &mut meta,
                err.as_mut_ptr(),
                err.len(),
            );
            assert_eq!(rc_rgb, 1);

            prf_rs_session_destroy(sess);
        }
    }

    #[test]
    fn cube_lut_cache_hits_same_arc_and_invalidates_on_file_update() {
        use std::sync::Arc;
        let tmp_path =
            std::env::temp_dir().join(format!("prf_lut_cache_test_{}.cube", std::process::id()));
        let lut_v1 = "LUT_3D_SIZE 2\n\
            0.0 0.0 0.0\n1.0 0.0 0.0\n0.0 1.0 0.0\n1.0 1.0 0.0\n\
            0.0 0.0 1.0\n1.0 0.0 1.0\n0.0 1.0 1.0\n1.0 1.0 1.0\n";
        std::fs::write(&tmp_path, lut_v1).unwrap();
        let p = tmp_path.to_str().unwrap();

        let a = CubeLut3D::from_file_cached(p).expect("first load");
        let b = CubeLut3D::from_file_cached(p).expect("cache hit");
        assert!(Arc::ptr_eq(&a, &b), "expected Arc cache hit");

        // Rewrite with different length/values -> must automatically invalidate cache!
        let lut_v2 = "# modified\nLUT_3D_SIZE 2\n\
            0.10 0.10 0.10\n0.90 0.10 0.10\n0.10 0.90 0.10\n0.90 0.90 0.10\n\
            0.10 0.10 0.90\n0.90 0.10 0.90\n0.10 0.90 0.90\n0.90 0.90 0.90\n";
        std::fs::write(&tmp_path, lut_v2).unwrap();
        let c = CubeLut3D::from_file_cached(p).expect("reloaded after edit");
        assert!(!Arc::ptr_eq(&a, &c), "cache failed to invalidate on update");
        assert!((c.entries[0][0] - 0.10).abs() < 1e-5);
        let _ = std::fs::remove_file(&tmp_path);
    }

    #[cfg(target_arch = "aarch64")]
    #[test]
    fn neon_grade_and_pack_yuv444_matches_scalar_all_modes() {
        use crate::color::{apple_log_lut16, CubeLut3D, FrameColorParams};

        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../sample-luts");
        let lut = CubeLut3D::from_file_cached(root.join("golden_hour_17.cube").to_str().unwrap())
            .expect("golden_hour");

        let w = 35usize; // Odd + non-multiple-of-8 + right-edge macroblock pad!
        let stride = 48usize;
        let mut cam_rgb = vec![[0.0f32; 3]; w];
        for (x, px) in cam_rgb.iter_mut().enumerate() {
            px[0] = ((x * 29 + 3) % 100) as f32 / 99.0;
            px[1] = ((x * 47 + 11) % 100) as f32 / 99.0;
            px[2] = ((x * 71 + 19) % 100) as f32 / 99.0;
        }
        let cases = [
            (
                "bt709_444",
                FrameColorParams {
                    black: [0.0; 4],
                    scale: [1.0; 4],
                    cam_to_target: [
                        1.8087, -0.3836, -0.4251, -0.1526, 1.4540, -0.3014, 0.0758, -0.6642, 1.5885,
                    ],
                    yuv_kr_kg_kb: [0.2126, 0.7152, 0.0722],
                    apply_apple_log: false,
                },
                None,
                None,
                0.0f32,
            ),
            (
                "applelog_lut_444",
                FrameColorParams {
                    black: [0.0; 4],
                    scale: [1.0; 4],
                    cam_to_target: [
                        1.0879, 0.2093, -0.2972, -0.0145, 1.3030, -0.2885, 0.0840, -0.4731, 1.3891,
                    ],
                    yuv_kr_kg_kb: [0.2627, 0.6780, 0.0593],
                    apply_apple_log: true,
                },
                Some(apple_log_lut16()),
                Some(lut.as_ref()),
                0.75f32,
            ),
        ];

        for (label, color, alut, clut, lint) in cases {
            let (mut gy, mut gu, mut gv) = (
                vec![0.0f32; stride],
                vec![0.0f32; stride],
                vec![0.0f32; stride],
            );
            let (mut ey, mut eu, mut ev) = (
                vec![0.0f32; stride],
                vec![0.0f32; stride],
                vec![0.0f32; stride],
            );
            color.grade_and_pack_yuv444_row(&cam_rgb, alut, clut, lint, &mut gy, &mut gu, &mut gv);
            color.grade_and_pack_yuv444_row_scalar(
                &cam_rgb, alut, clut, lint, &mut ey, &mut eu, &mut ev,
            );
            for x in 0..stride {
                assert!((gy[x] - ey[x]).abs() < 0.05, "{label} Y x={x}");
                assert!((gu[x] - eu[x]).abs() < 0.05, "{label} U x={x}");
                assert!((gv[x] - ev[x]).abs() < 0.05, "{label} V x={x}");
            }
        }
    }

    /// Build a minimal valid classic TIFF/DNG with `PhotometricInterpretation = 34892` (LinearRaw)
    /// supporting `spp = 3` or `spp = 1`, `bps = 16` or `12`, and `Compression = 1` or `7`.
    fn build_synthetic_linear_raw_dng(
        w: u32,
        h: u32,
        spp: u16,
        bps: u16,
        compression: u16,
        strip_payload: &[u8],
    ) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"II");
        out.extend_from_slice(&42u16.to_le_bytes());
        out.extend_from_slice(&8u32.to_le_bytes()); // IFD0 offset

        // Reserve space for IFD0 (13 tags * 12 + 2 + 4 = 162 bytes) at offset 8 -> payload starts at 256.
        let n_tags: u16 = 13;
        out.extend_from_slice(&n_tags.to_le_bytes());
        let entries_start = out.len();
        out.resize(entries_start + (n_tags as usize) * 12 + 4, 0);

        let mut extra_data = Vec::new();
        let extra_base = 256usize;
        let mut push_extra = |bytes: &[u8]| -> u32 {
            let off = (extra_base + extra_data.len()) as u32;
            extra_data.extend_from_slice(bytes);
            while extra_data.len() % 4 != 0 {
                extra_data.push(0);
            }
            off
        };

        let mut bps_bytes = Vec::new();
        for _ in 0..spp {
            bps_bytes.extend_from_slice(&bps.to_le_bytes());
        }
        let bps_off = if bps_bytes.len() <= 4 {
            0u32
        } else {
            push_extra(&bps_bytes)
        };

        // Identity-ish ColorMatrix1 (sRGB D65 -> XYZ^-1 approx) and neutral WB.
        let mut cm1_bytes = Vec::new();
        // sRGB_to_XYZ_D65^-1 approx (XYZ -> camera RGB)
        let cm1_vals: [i32; 9] = [32406, -15372, -4986, -9689, 18758, 415, 557, -2040, 10570];
        for v in cm1_vals {
            cm1_bytes.extend_from_slice(&v.to_le_bytes());
            cm1_bytes.extend_from_slice(&10000i32.to_le_bytes());
        }
        let cm1_off = push_extra(&cm1_bytes);

        let mut asn_bytes = Vec::new();
        for _ in 0..3 {
            asn_bytes.extend_from_slice(&1000u32.to_le_bytes());
            asn_bytes.extend_from_slice(&1000u32.to_le_bytes());
        }
        let asn_off = push_extra(&asn_bytes);

        let mut bl_bytes = Vec::new();
        for _ in 0..spp {
            bl_bytes.extend_from_slice(&64u32.to_le_bytes());
        }
        let bl_off = if bl_bytes.len() <= 4 {
            0u32
        } else {
            push_extra(&bl_bytes)
        };

        let payload_off = push_extra(strip_payload);
        let white_level = (1u32 << bps) - 1;

        let mut idx = 0usize;
        let mut write_tag = |tag: u16, typ: u16, count: u32, val_or_off: u32| {
            let p = entries_start + idx * 12;
            out[p..p + 2].copy_from_slice(&tag.to_le_bytes());
            out[p + 2..p + 4].copy_from_slice(&typ.to_le_bytes());
            out[p + 4..p + 8].copy_from_slice(&count.to_le_bytes());
            out[p + 8..p + 12].copy_from_slice(&val_or_off.to_le_bytes());
            idx += 1;
        };

        write_tag(254, 4, 1, 0); // NewSubfileType = full-res
        write_tag(256, 4, 1, w);
        write_tag(257, 4, 1, h);
        if bps_bytes.len() <= 4 {
            let mut inline = [0u8; 4];
            inline[..bps_bytes.len()].copy_from_slice(&bps_bytes);
            write_tag(258, 3, spp as u32, u32::from_le_bytes(inline));
        } else {
            write_tag(258, 3, spp as u32, bps_off);
        }
        write_tag(259, 3, 1, compression as u32);
        write_tag(262, 3, 1, 34892); // Photometric = LinearRaw
        write_tag(273, 4, 1, payload_off); // StripOffsets
        write_tag(277, 3, 1, spp as u32); // SamplesPerPixel
        write_tag(278, 4, 1, h); // RowsPerStrip
        write_tag(279, 4, 1, strip_payload.len() as u32); // StripByteCounts
        if bl_bytes.len() <= 4 {
            write_tag(50714, 4, 1, 64);
        } else {
            write_tag(50714, 4, spp as u32, bl_off);
        }
        write_tag(50717, 4, 1, white_level);
        write_tag(50721, 10, 9, cm1_off);
        let _ = asn_off; // keep Tag count = 13 cleanly sorted

        assert_eq!(idx, n_tags as usize);
        out.resize(extra_base, 0);
        out.extend_from_slice(&extra_data);
        out
    }

    #[test]
    fn linear_raw_uncompressed_16bit_12bit_and_mono_encode_prores_yuv_gbrp16() {
        use crate::tiff_dng::{parse_dng, validate_dng_payload, RawPhotometric};

        let (w, h) = (64usize, 48usize);
        // 1) 16-bit 3-channel LinearRaw (gray gradient + color bars)
        let mut raw16 = Vec::with_capacity(w * h * 3 * 2);
        for y in 0..h {
            for x in 0..w {
                let r = (64 + (x * 900).min(60_000)) as u16;
                let g = (64 + (y * 1100).min(60_000)) as u16;
                let b = (64 + ((x + y) * 500).min(60_000)) as u16;
                raw16.extend_from_slice(&r.to_le_bytes());
                raw16.extend_from_slice(&g.to_le_bytes());
                raw16.extend_from_slice(&b.to_le_bytes());
            }
        }
        let dng16 = build_synthetic_linear_raw_dng(w as u32, h as u32, 3, 16, 1, &raw16);
        let meta = parse_dng(&dng16).expect("parse 16-bit LinearRaw");
        assert_eq!(meta.photometric, RawPhotometric::LinearRaw);
        assert_eq!(meta.samples_per_pixel, 3);
        validate_dng_payload(&dng16, &meta).expect("validate 16-bit LinearRaw");

        for &prof in &[ProresProfile::Hq, ProresProfile::Prores4444] {
            let mut sess = StripFusedSession::new(PipelineConfig {
                out_w: 0,
                out_h: 0,
                prores_profile: prof,
                dng_quality: DngQuality::Balanced,
                dng_color: DngColorMode::Camera,
                dng_map: DngMap::AppleLog,
                lut: None,
                lut_intensity: 0.0,
                threads: 2,
                apply_lens_shading: false,
            })
            .unwrap();
            let (pkt, fm) = sess.encode_dng(&dng16).expect("encode LinearRaw ProRes");
            assert_eq!(&pkt[4..8], b"icpf");
            assert_eq!(fm.out_w, w as u32);
            assert_eq!(fm.out_h, h as u32);
            assert_eq!(fm.fourcc, prof.fourcc());

            // YUV420P direct decode
            let (mut y, mut u, mut v) =
                (vec![0u8; w * h], vec![0u8; w * h / 4], vec![0u8; w * h / 4]);
            let ym = sess
                .decode_dng_to_yuv(
                    &dng16,
                    YuvPixFmt::Yuv420p,
                    &mut y,
                    w,
                    &mut u,
                    w / 2,
                    &mut v,
                    w / 2,
                )
                .expect("LinearRaw -> YUV420P");
            assert_eq!(ym.out_w, w as u32);
            assert!(y.iter().any(|&px| px > 40));

            // Half-size GBRP16LE preview decode
            let (hw, hh) = (w / 2, h / 2);
            let (mut gp, mut bp, mut rp) = (
                vec![0u8; hw * hh * 2],
                vec![0u8; hw * hh * 2],
                vec![0u8; hw * hh * 2],
            );
            let gm = sess
                .decode_dng_to_gbrp16(
                    &dng16,
                    true,
                    &mut gp,
                    hw * 2,
                    &mut bp,
                    hw * 2,
                    &mut rp,
                    hw * 2,
                )
                .expect("LinearRaw -> half-size GBRP16LE");
            assert_eq!((gm.out_w, gm.out_h), (hw as u32, hh as u32));
            let r0 = u16::from_le_bytes([rp[0], rp[1]]);
            assert!(
                r0 >= 9860,
                "Apple Log black floor should be >= 9861, got {r0}"
            );
        }

        // 2) 12-bit packed 3-channel LinearRaw (2 samples per 3 bytes)
        let mut samples12 = Vec::with_capacity(w * h * 3);
        for i in 0..(w * h * 3) {
            samples12.push((64 + (i * 17) % 3900) as u16);
        }
        let mut packed12 = Vec::with_capacity(w * h * 3 * 3 / 2);
        for pair in samples12.chunks_exact(2) {
            packed12.push((pair[0] >> 4) as u8);
            packed12.push((((pair[0] & 0x0F) << 4) | (pair[1] >> 8)) as u8);
            packed12.push((pair[1] & 0xFF) as u8);
        }
        let dng12 = build_synthetic_linear_raw_dng(w as u32, h as u32, 3, 12, 1, &packed12);
        let mut sess12 = StripFusedSession::new(PipelineConfig {
            out_w: 0,
            out_h: 0,
            prores_profile: ProresProfile::Hq,
            dng_quality: DngQuality::Balanced,
            dng_color: DngColorMode::Auto,
            dng_map: DngMap::None,
            lut: None,
            lut_intensity: 0.0,
            threads: 2,
            apply_lens_shading: false,
        })
        .unwrap();
        let (pkt12, _) = sess12.encode_dng(&dng12).expect("encode 12-bit LinearRaw");
        assert_eq!(&pkt12[4..8], b"icpf");

        // 3) 1-channel monochrome LinearRaw (expands cleanly to RGB)
        let mut mono16 = Vec::with_capacity(w * h * 2);
        for i in 0..(w * h) {
            mono16.extend_from_slice(&((64 + (i * 13) % 40_000) as u16).to_le_bytes());
        }
        let dng_mono = build_synthetic_linear_raw_dng(w as u32, h as u32, 1, 16, 1, &mono16);
        let (pkt_m, _) = sess12.encode_dng(&dng_mono).expect("encode mono LinearRaw");
        assert_eq!(&pkt_m[4..8], b"icpf");
    }

    #[test]
    fn linear_raw_ljpeg_pred7_ncomp3_and_multicell_black_level() {
        use crate::ljpeg::decode_ljpeg_stream;
        use crate::tiff_dng::parse_dng;

        // Build a minimal Lossless JPEG stream with SOF3 prec=12, 4x3, ncomp=3, SOS pred=7,
        // single Huffman table with symbols {0 (code 0, len 1), 1 (code 10, len 2), 2 (code 110, len 3)}.
        // Encode a 4x3 RGB image where diffs are small (-3..+3) and verify exact predictor-7 reconstruction.
        let (w, h) = (4usize, 3usize);
        let img: Vec<[u16; 3]> = (0..w * h)
            .map(|i| {
                let x = i % w;
                let y = i / w;
                [
                    (2048 + x as i32 - y as i32) as u16,
                    (2048 + (x as i32) * 2) as u16,
                    (2048 - (y as i32) * 2) as u16,
                ]
            })
            .collect();

        // Bit writer with JPEG 0xFF byte stuffing.
        struct BitW {
            out: Vec<u8>,
            cur: u8,
            nbits: u8,
        }
        impl BitW {
            fn put(&mut self, val: u32, n: u8) {
                for i in (0..n).rev() {
                    self.cur = (self.cur << 1) | (((val >> i) & 1) as u8);
                    self.nbits += 1;
                    if self.nbits == 8 {
                        self.out.push(self.cur);
                        if self.cur == 0xFF {
                            self.out.push(0x00);
                        }
                        self.cur = 0;
                        self.nbits = 0;
                    }
                }
            }
            fn flush(&mut self) {
                if self.nbits > 0 {
                    let pad = 8 - self.nbits;
                    self.put((1u32 << pad) - 1, pad);
                }
            }
        }
        let mut bw = BitW {
            out: Vec::new(),
            cur: 0,
            nbits: 0,
        };
        let init_pred = 2048i32;
        for y in 0..h {
            for x in 0..w {
                for c in 0..3 {
                    let pred = if x == 0 && y == 0 {
                        init_pred
                    } else if y == 0 {
                        img[y * w + (x - 1)][c] as i32
                    } else if x == 0 {
                        img[(y - 1) * w + x][c] as i32
                    } else {
                        (img[y * w + (x - 1)][c] as i32 + img[(y - 1) * w + x][c] as i32) >> 1
                    };
                    let diff = img[y * w + x][c] as i32 - pred;
                    assert!((-3..=3).contains(&diff), "unexpected diff {diff}");
                    if diff == 0 {
                        bw.put(0b0, 1); // ssss=0
                    } else if diff.abs() == 1 {
                        bw.put(0b10, 2); // ssss=1
                        bw.put(if diff > 0 { 1 } else { 0 }, 1);
                    } else {
                        bw.put(0b110, 3); // ssss=2
                        bw.put(
                            if diff > 0 {
                                diff as u32
                            } else {
                                (diff + 3) as u32
                            },
                            2,
                        );
                    }
                }
            }
        }
        bw.flush();

        let mut stream = Vec::new();
        stream.extend_from_slice(&[0xFF, 0xD8]); // SOI
                                                 // DHT: table 0, counts=[1,1,1,0..], symbols=[0,1,2]
        stream.extend_from_slice(&[0xFF, 0xC4, 0x00, 22, 0x00]);
        stream.extend_from_slice(&[1, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        stream.extend_from_slice(&[0, 1, 2]);
        // SOF3: prec=12, h=3, w=4, ncomp=3
        stream.extend_from_slice(&[
            0xFF, 0xC3, 0x00, 17, 12, 0, h as u8, 0, w as u8, 3, 1, 0x11, 0, 2, 0x11, 0, 3, 0x11, 0,
        ]);
        // SOS: ns=3, comps 1/2/3 -> tbl 0, pred=7, Se=0, Al=0
        stream.extend_from_slice(&[0xFF, 0xDA, 0x00, 12, 3, 1, 0, 2, 0, 3, 0, 7, 0, 0]);
        stream.extend_from_slice(&bw.out);
        stream.extend_from_slice(&[0xFF, 0xD9]); // EOI

        let (dw, dh, dc, dec) = decode_ljpeg_stream(&stream).expect("decode pred=7 ncomp=3");
        assert_eq!((dw, dh, dc), (w, h, 3));
        for i in 0..(w * h) {
            assert_eq!(
                [dec[i * 3], dec[i * 3 + 1], dec[i * 3 + 2]],
                img[i],
                "pixel {i} mismatch"
            );
        }

        // Verify Samsung-style 12-entry (2x2x3) BlackLevel and mono 4-entry (2x2x1) BlackLevel parsing.
        let mut dng_12bl =
            build_synthetic_linear_raw_dng(8, 8, 3, 12, 1, &[0u8; 8 * 8 * 3 * 3 / 2]);
        // Patch tag 50714 (BlackLevel) in IFD0 to point to 12 u32 entries:
        // 4 cells of [10, 20, 30], [14, 24, 34], [10, 20, 30], [14, 24, 34] => avg [12.0, 22.0, 32.0]
        let bl12_off = dng_12bl.len() as u32;
        for &v in &[10u32, 20, 30, 14, 24, 34, 10, 20, 30, 14, 24, 34] {
            dng_12bl.extend_from_slice(&v.to_le_bytes());
        }
        let n_entries = u16::from_le_bytes([dng_12bl[8], dng_12bl[9]]) as usize;
        for i in 0..n_entries {
            let p = 10 + i * 12;
            let tag = u16::from_le_bytes([dng_12bl[p], dng_12bl[p + 1]]);
            if tag == 50714 {
                dng_12bl[p + 4..p + 8].copy_from_slice(&12u32.to_le_bytes());
                dng_12bl[p + 8..p + 12].copy_from_slice(&bl12_off.to_le_bytes());
            }
        }
        let m12 = parse_dng(&dng_12bl).expect("parse 12-entry LinearRaw BlackLevel");
        assert_eq!(m12.black_level, [12.0, 22.0, 32.0, 0.0]);

        let mut dng_mono4 = build_synthetic_linear_raw_dng(8, 8, 1, 16, 1, &[0u8; 8 * 8 * 2]);
        let bl4_off = dng_mono4.len() as u32;
        for &v in &[60u32, 64, 68, 64] {
            dng_mono4.extend_from_slice(&v.to_le_bytes());
        }
        for i in 0..n_entries {
            let p = 10 + i * 12;
            let tag = u16::from_le_bytes([dng_mono4[p], dng_mono4[p + 1]]);
            if tag == 50714 {
                dng_mono4[p + 4..p + 8].copy_from_slice(&4u32.to_le_bytes());
                dng_mono4[p + 8..p + 12].copy_from_slice(&bl4_off.to_le_bytes());
            }
        }
        let mm4 = parse_dng(&dng_mono4).expect("parse mono 4-entry LinearRaw BlackLevel");
        assert_eq!(mm4.black_level, [64.0, 64.0, 64.0, 0.0]);
    }

    #[test]
    fn gbrp16_preview_downscales_before_lut_and_reuses_shared_pool() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../sample-luts");
        let lut = crate::color::CubeLut3D::from_file_cached(
            root.join("golden_hour_17.cube").to_str().unwrap(),
        )
        .expect("golden_hour_17.cube");

        // Build a 128x96 LinearRaw gradient and decode via shared pool (threads=0) directly to 32x24.
        let (w, h) = (128usize, 96usize);
        let mut raw16 = Vec::with_capacity(w * h * 3 * 2);
        for y in 0..h {
            for x in 0..w {
                let r = (200 + x * 450) as u16;
                let g = (200 + y * 550) as u16;
                let b = (200 + (x + y) * 240) as u16;
                raw16.extend_from_slice(&r.to_le_bytes());
                raw16.extend_from_slice(&g.to_le_bytes());
                raw16.extend_from_slice(&b.to_le_bytes());
            }
        }
        let dng = build_synthetic_linear_raw_dng(w as u32, h as u32, 3, 16, 1, &raw16);

        let (tw, th) = (32usize, 24usize);
        let mut sess = StripFusedSession::new(PipelineConfig {
            out_w: tw as u32,
            out_h: th as u32,
            prores_profile: ProresProfile::Hq,
            dng_quality: DngQuality::Fast,
            dng_color: DngColorMode::Camera,
            dng_map: DngMap::AppleLog,
            lut: Some(lut),
            lut_intensity: 0.75,
            threads: 0, // exercises shared_default_pool()
            apply_lens_shading: false,
        })
        .unwrap();
        assert_eq!(
            sess.gbrp16_dims(w as u32, h as u32, true),
            (tw as u32, th as u32)
        );

        let stride = tw * 2;
        let (mut g, mut b, mut r) = (
            vec![0u8; th * stride],
            vec![0u8; th * stride],
            vec![0u8; th * stride],
        );
        let meta = sess
            .decode_dng_to_gbrp16(&dng, true, &mut g, stride, &mut b, stride, &mut r, stride)
            .expect("downscaled preview gbrp16");
        assert_eq!((meta.out_w, meta.out_h), (tw as u32, th as u32));
        // Verify smooth non-zero monotonic gradient across left->right & top->bottom.
        let r_tl = u16::from_le_bytes([r[0], r[1]]);
        let r_br = u16::from_le_bytes([
            r[(th - 1) * stride + (tw - 1) * 2],
            r[(th - 1) * stride + (tw - 1) * 2 + 1],
        ]);
        assert!(
            r_br > r_tl + 5000,
            "expected strong gradient, got tl={r_tl} br={r_br}"
        );
    }

    #[test]
    fn cube_lut_rejects_huge_declared_size_on_tiny_input_and_excess_rows() {
        // 16-byte malicious header must fail immediately without reserving ~201 MB.
        let err = CubeLut3D::parse("LUT_3D_SIZE 256\n")
            .expect_err("tiny file claiming 256^3 must be rejected");
        assert_eq!(err.ffi_code(), 2);

        // Duplicate LUT_3D_SIZE must be rejected.
        let dup = "LUT_3D_SIZE 2\nLUT_3D_SIZE 2\n0 0 0\n1 0 0\n0 1 0\n1 1 0\n0 0 1\n1 0 1\n0 1 1\n1 1 1\n";
        assert!(CubeLut3D::parse(dup).is_err());

        // Extra rows beyond N^3 must be rejected.
        let extra =
            "LUT_3D_SIZE 2\n0 0 0\n1 0 0\n0 1 0\n1 1 0\n0 0 1\n1 0 1\n0 1 1\n1 1 1\n0 0 0\n";
        assert!(CubeLut3D::parse(extra).is_err());
    }

    fn build_synthetic_bayer_dng(w: u32, h: u32, bps: u16, strip_payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"II");
        out.extend_from_slice(&42u16.to_le_bytes());
        out.extend_from_slice(&8u32.to_le_bytes());
        let data_off: u32 = 256;
        let entries: &[(u16, u16, u32, u32)] = &[
            (256, 4, 1, w),
            (257, 4, 1, h),
            (258, 3, 1, bps as u32),
            (259, 3, 1, 1),
            (262, 3, 1, 32803),
            (273, 4, 1, data_off),
            (277, 3, 1, 1),
            (278, 4, 1, h),
            (279, 4, 1, strip_payload.len() as u32),
            (33422, 1, 4, 0x0201_0100), // RGGB
        ];
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        for &(tag, typ, cnt, val) in entries {
            out.extend_from_slice(&tag.to_le_bytes());
            out.extend_from_slice(&typ.to_le_bytes());
            out.extend_from_slice(&cnt.to_le_bytes());
            out.extend_from_slice(&val.to_le_bytes());
        }
        out.extend_from_slice(&0u32.to_le_bytes());
        out.resize(data_off as usize, 0);
        out.extend_from_slice(strip_payload);
        out
    }

    #[test]
    fn tiff_dng_rejects_oversized_tile_geometry_without_overflow() {
        let dng = build_synthetic_bayer_dng(16, 16, 16, &vec![0u8; 16 * 16 * 2]);
        // Craft a minimal tiled DNG header with TileWidth = u32::MAX (0xFFFF_FFFF) to verify
        // both parse_dng and validate_dng_payload reject it cleanly without overflow/OOM.
        let mut buf = Vec::<u8>::new();
        buf.extend_from_slice(b"II");
        buf.extend_from_slice(&42u16.to_le_bytes());
        buf.extend_from_slice(&8u32.to_le_bytes()); // IFD0 at 8
        let entries: &[(u16, u16, u32, u32)] = &[
            (256, 4, 1, 16),            // ImageWidth
            (257, 4, 1, 16),            // ImageLength
            (258, 3, 1, 16),            // BitsPerSample
            (259, 3, 1, 1),             // Compression = Uncompressed
            (262, 3, 1, 32803),         // Photometric = CFA
            (277, 3, 1, 1),             // SamplesPerPixel
            (322, 4, 1, u32::MAX),      // TileWidth = 0xFFFF_FFFF (malicious!)
            (323, 4, 1, 16),            // TileLength
            (324, 4, 1, 200),           // TileOffsets
            (325, 4, 1, 32),            // TileByteCounts
            (33422, 1, 4, 0x0201_0100), // CFAPattern RGGB inline
        ];
        buf.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        for &(tag, typ, cnt, val) in entries {
            buf.extend_from_slice(&tag.to_le_bytes());
            buf.extend_from_slice(&typ.to_le_bytes());
            buf.extend_from_slice(&cnt.to_le_bytes());
            buf.extend_from_slice(&val.to_le_bytes());
        }
        buf.extend_from_slice(&0u32.to_le_bytes()); // next IFD
        buf.resize(256, 0);
        let err = tiff_dng::parse_dng(&buf).expect_err("oversized TileWidth must be rejected");
        assert_eq!(err.ffi_code(), 2);

        // Also validate_dng_payload directly rejects mutated oversized tile_w.
        let mut meta = tiff_dng::parse_dng(&dng).unwrap();
        meta.layout = tiff_dng::DataLayout::Tiles {
            tile_w: u32::MAX,
            tile_h: 16,
            offsets: vec![0],
            byte_counts: vec![16],
        };
        assert!(tiff_dng::validate_dng_payload(&dng, &meta).is_err());
    }

    #[test]
    fn catch_unwind_is_active_even_in_release_profile() {
        let caught = std::panic::catch_unwind(|| {
            panic!("synthetic panic to verify unwind profile");
        });
        assert!(caught.is_err());
    }

    #[test]
    fn fine_demosaic_reduces_edge_zipper_and_differs_from_balanced_across_all_cfa() {
        use crate::color::FrameColorParams;
        use crate::demosaic::{demosaic_row_fine, demosaic_row_malvar, normalize_bayer_row_padded};
        use crate::tiff_dng::CfaPattern;

        let w = 64usize;
        let h = 64usize;
        let color = FrameColorParams {
            black: [0.0; 4],
            scale: [1.0 / 65535.0; 4],
            cam_to_target: [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0],
            yuv_kr_kg_kb: [0.2126, 0.7152, 0.0722],
            apply_apple_log: false,
        };

        // 1. Constant colored surface must be reconstructed accurately for all 4 Bayer CFAs.
        for cfa in [
            CfaPattern::RGGB,
            CfaPattern::GRBG,
            CfaPattern::GBRG,
            CfaPattern::BGGR,
        ] {
            let target = [0.75f32, 0.45f32, 0.25f32];
            let mut bayer = vec![0u16; w * h];
            for y in 0..h {
                for x in 0..w {
                    let c = cfa.color_at(x, y) as usize;
                    bayer[y * w + x] = (target[c] * 65535.0).round() as u16;
                }
            }
            let mut rows = [
                vec![0.0f32; w + 4],
                vec![0.0f32; w + 4],
                vec![0.0f32; w + 4],
                vec![0.0f32; w + 4],
                vec![0.0f32; w + 4],
            ];
            let mut out = vec![[0.0f32; 3]; w];
            for y in 4..h - 4 {
                for (k, buf) in rows.iter_mut().enumerate() {
                    normalize_bayer_row_padded(
                        &bayer,
                        w,
                        h,
                        y as isize + k as isize - 2,
                        &color,
                        buf,
                    );
                }
                demosaic_row_fine(
                    &rows[0], &rows[1], &rows[2], &rows[3], &rows[4], w, y, cfa, &mut out,
                );
                for (x, px) in out.iter().enumerate().take(w - 4).skip(4) {
                    for ch in 0..3 {
                        assert!(
                            (px[ch] - target[ch]).abs() < 1e-3,
                            "CFA {:?} ({x},{y}) ch={ch}: got {} expect {}",
                            cfa,
                            px[ch],
                            target[ch]
                        );
                    }
                }
            }
        }

        // 2. High-contrast neutral vertical + horizontal step edges: Fine must suppress false
        //    color / zipper artifacts significantly better than Malvar-He-Cutler (Balanced).
        let mut edge_bayer = vec![0u16; w * h];
        let mut truth = vec![0.0f32; w * h];
        for y in 0..h {
            for x in 0..w {
                // Sharp vertical stripes (4px wide) on top half, horizontal stripes on bottom half.
                let bright = if y < h / 2 {
                    (x / 4) % 2 == 1
                } else {
                    (y / 4) % 2 == 1
                };
                let v = if bright { 0.9f32 } else { 0.1f32 };
                truth[y * w + x] = v;
                edge_bayer[y * w + x] = (v * 65535.0).round() as u16;
            }
        }

        let mut rows = [
            vec![0.0f32; w + 4],
            vec![0.0f32; w + 4],
            vec![0.0f32; w + 4],
            vec![0.0f32; w + 4],
            vec![0.0f32; w + 4],
        ];
        let mut out_bal = vec![[0.0f32; 3]; w];
        let mut out_fine = vec![[0.0f32; 3]; w];
        let mut mse_bal = 0.0f64;
        let mut mse_fine = 0.0f64;
        let mut chroma_err_bal = 0.0f64;
        let mut chroma_err_fine = 0.0f64;
        let mut count = 0usize;
        for y in 4..h - 4 {
            if (h / 2 - 2..=h / 2 + 2).contains(&y) {
                continue;
            }
            for (k, buf) in rows.iter_mut().enumerate() {
                normalize_bayer_row_padded(
                    &edge_bayer,
                    w,
                    h,
                    y as isize + k as isize - 2,
                    &color,
                    buf,
                );
            }
            demosaic_row_malvar(
                &rows[0],
                &rows[1],
                &rows[2],
                &rows[3],
                &rows[4],
                w,
                y,
                CfaPattern::RGGB,
                &mut out_bal,
            );
            demosaic_row_fine(
                &rows[0],
                &rows[1],
                &rows[2],
                &rows[3],
                &rows[4],
                w,
                y,
                CfaPattern::RGGB,
                &mut out_fine,
            );
            for x in 4..w - 4 {
                let t = truth[y * w + x] as f64;
                for ch in 0..3 {
                    let db = out_bal[x][ch] as f64 - t;
                    let df = out_fine[x][ch] as f64 - t;
                    mse_bal += db * db;
                    mse_fine += df * df;
                }
                // False color on neutral edge = |R - G| + |B - G|
                chroma_err_bal += ((out_bal[x][0] - out_bal[x][1]).abs()
                    + (out_bal[x][2] - out_bal[x][1]).abs())
                    as f64;
                chroma_err_fine += ((out_fine[x][0] - out_fine[x][1]).abs()
                    + (out_fine[x][2] - out_fine[x][1]).abs())
                    as f64;
                count += 1;
            }
        }
        let psnr_bal = 10.0 * (1.0 / (mse_bal / (count * 3) as f64)).log10();
        let psnr_fine = 10.0 * (1.0 / (mse_fine / (count * 3) as f64)).log10();
        assert!(
            psnr_fine > psnr_bal + 3.0,
            "Fine demosaic must beat Balanced on sharp edges: fine={psnr_fine:.2} dB vs bal={psnr_bal:.2} dB"
        );
        assert!(
            chroma_err_fine < chroma_err_bal * 0.5,
            "Fine demosaic must sharply reduce false color: fine={chroma_err_fine:.3} vs bal={chroma_err_bal:.3}"
        );

        // 3. End-to-end StripFusedSession produces distinct ProRes packets for Balanced vs Fine.
        let mut raw_le = Vec::with_capacity(w * h * 2);
        for &px in &edge_bayer {
            raw_le.extend_from_slice(&px.to_le_bytes());
        }
        let dng = build_synthetic_bayer_dng(w as u32, h as u32, 16, &raw_le);
        let mk = |q| {
            let mut s = StripFusedSession::new(PipelineConfig {
                out_w: 0,
                out_h: 0,
                prores_profile: ProresProfile::Hq,
                dng_quality: q,
                dng_color: DngColorMode::D65,
                dng_map: DngMap::None,
                lut: None,
                lut_intensity: 0.0,
                threads: 1,
                apply_lens_shading: false,
            })
            .unwrap();
            s.encode_dng(&dng).unwrap().0.to_vec()
        };
        let pkt_bal = mk(DngQuality::Balanced);
        let pkt_fine = mk(DngQuality::Fine);
        assert_ne!(
            pkt_bal, pkt_fine,
            "dngq=2 (Fine) must differ from dngq=1 (Balanced)"
        );

        // 4. prf_rs_version returns valid UTF-8 C string without c"" MSRV bump.
        let ver = unsafe { std::ffi::CStr::from_ptr(ffi::prf_rs_version()) }
            .to_str()
            .expect("valid UTF-8 version string");
        assert!(ver.contains("prf-dng-engine"));
    }

    #[test]
    fn demosaic_border_rows_preserve_cfa_parity_on_colored_field() {
        use crate::color::FrameColorParams;
        use crate::demosaic::{
            demosaic_row_fine, demosaic_row_half_size, demosaic_row_malvar,
            normalize_bayer_row_padded,
        };
        use crate::tiff_dng::CfaPattern;

        let color = FrameColorParams {
            black: [0.0; 4],
            scale: [1.0 / 65535.0; 4],
            cam_to_target: [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0],
            apply_apple_log: false,
            yuv_kr_kg_kb: [0.2126, 0.7152, 0.0722],
        };
        // Non-gray constant color (R=0.8, G=0.4, B=0.2) exposes CFA parity errors immediately!
        let target_rgb = [0.8f32, 0.4f32, 0.2f32];
        for cfa in [
            CfaPattern::RGGB,
            CfaPattern::BGGR,
            CfaPattern::GRBG,
            CfaPattern::GBRG,
        ] {
            for &(w, h) in &[(8usize, 8usize), (6, 4), (4, 3), (4, 2)] {
                let mut bayer = vec![0u16; w * h];
                for y in 0..h {
                    for x in 0..w {
                        let ch = cfa.color_at(x, y) as usize;
                        bayer[y * w + x] = (target_rgb[ch] * 65535.0).round() as u16;
                    }
                }
                let mut rows = [
                    vec![0.0f32; w + 4],
                    vec![0.0f32; w + 4],
                    vec![0.0f32; w + 4],
                    vec![0.0f32; w + 4],
                    vec![0.0f32; w + 4],
                ];
                let mut out_m = vec![[0.0f32; 3]; w];
                let mut out_f = vec![[0.0f32; 3]; w];
                for y in 0..h {
                    for (k, buf) in rows.iter_mut().enumerate() {
                        normalize_bayer_row_padded(
                            &bayer,
                            w,
                            h,
                            y as isize + k as isize - 2,
                            &color,
                            buf,
                        );
                    }
                    demosaic_row_malvar(
                        &rows[0], &rows[1], &rows[2], &rows[3], &rows[4], w, y, cfa, &mut out_m,
                    );
                    demosaic_row_fine(
                        &rows[0], &rows[1], &rows[2], &rows[3], &rows[4], w, y, cfa, &mut out_f,
                    );
                    for x in 0..w {
                        for ch in 0..3 {
                            assert!(
                                (out_m[x][ch] - target_rgb[ch]).abs() < 1e-3,
                                "Malvar border parity err cfa={:?} {w}x{h} ({x},{y}) ch={ch}: got {} want {}",
                                cfa.0, out_m[x][ch], target_rgb[ch]
                            );
                            assert!(
                                (out_f[x][ch] - target_rgb[ch]).abs() < 1e-3,
                                "Fine border parity err cfa={:?} {w}x{h} ({x},{y}) ch={ch}: got {} want {}",
                                cfa.0, out_f[x][ch], target_rgb[ch]
                            );
                        }
                    }
                }
            }
        }

        // Tiny crop_w = 2 or 3 half-size path must fill all dec_w=2 output columns (no stale pixels).
        for tiny_w in [2usize, 3usize] {
            let bayer = vec![32768u16; tiny_w * 2];
            let mut out = [[-1.0f32; 3]; 2];
            demosaic_row_half_size(&bayer, tiny_w, 2, 0, CfaPattern::RGGB, &color, &mut out);
            for (x, px) in out.iter().enumerate() {
                for (ch, &val) in px.iter().enumerate() {
                    assert!(
                        (val - 0.5).abs() < 1e-3,
                        "tiny_w={tiny_w} col={x} ch={ch} unwritten/wrong: {val}"
                    );
                }
            }
        }
    }

    #[test]
    fn ljpeg_rejects_oversubscribed_dht_and_duplicate_or_unknown_sos_without_panic() {
        use crate::ljpeg::decode_ljpeg_stream;

        // 1. Oversubscribed DHT: 3 symbols of length 1 (canonical max is 2).
        let mut bad_dht = vec![0xFF, 0xD8]; // SOI
        bad_dht.extend_from_slice(&[0xFF, 0xC4, 0x00, 22, 0x00]); // DHT len=22, th=0
        bad_dht.push(3); // 3 symbols of bit length 1 -> oversubscribed!
        bad_dht.extend_from_slice(&[0u8; 15]);
        bad_dht.extend_from_slice(&[0, 1, 2]);
        bad_dht.extend_from_slice(&[0xFF, 0xD9]);
        assert!(
            decode_ljpeg_stream(&bad_dht).is_err(),
            "oversubscribed DHT must return Err, not panic"
        );

        // 2. Duplicate SOS component ID leaving slot 1 pointing to missing DHT 0.
        let mut dup_sos = vec![0xFF, 0xD8];
        // SOF3: precision=12, h=2, w=2, ncomp=2 (ids 1 and 2)
        dup_sos.extend_from_slice(&[
            0xFF, 0xC3, 0x00, 14, 12, 0, 2, 0, 2, 2, 1, 0x11, 0, 2, 0x11, 0,
        ]);
        // DHT for table id 1 ONLY (table 0 remains None!)
        dup_sos.extend_from_slice(&[0xFF, 0xC4, 0x00, 20, 0x01]);
        dup_sos.push(1); // 1 symbol of length 1
        dup_sos.extend_from_slice(&[0u8; 15]);
        dup_sos.push(0);
        // SOS: ns=2, both entries reference cid=1 and td=1!
        dup_sos.extend_from_slice(&[0xFF, 0xDA, 0x00, 10, 2, 1, 0x10, 1, 0x10, 1, 0, 0]);
        dup_sos.extend_from_slice(&[0x00, 0x00, 0xFF, 0xD9]);
        assert!(
            decode_ljpeg_stream(&dup_sos).is_err(),
            "duplicate SOS cid must return Err, not unwrap panic"
        );

        // 3. Unknown SOS component ID (cid=99 when SOF has 1 and 2).
        let mut unk_sos = dup_sos.clone();
        let sos_pos = unk_sos.windows(2).position(|w| w == [0xFF, 0xDA]).unwrap();
        unk_sos[sos_pos + 7] = 99;
        assert!(
            decode_ljpeg_stream(&unk_sos).is_err(),
            "unknown SOS cid must return Err"
        );
    }

    #[test]
    fn dng_pipeline_rejects_short_strip_table_and_huge_linear_raw_before_alloc() {
        // Craft a minimal classic LE TIFF with Bayer 8x8, RowsPerStrip=4 (needs 2 strips)
        // but StripOffsets/StripByteCounts only supply 1 strip!
        let mut dng = Vec::new();
        dng.extend_from_slice(b"II");
        dng.extend_from_slice(&42u16.to_le_bytes());
        dng.extend_from_slice(&8u32.to_le_bytes());
        let tags: &[(u16, u16, u32, u32)] = &[
            (256, 4, 1, 8),            // ImageWidth = 8
            (257, 4, 1, 8),            // ImageLength = 8
            (258, 3, 1, 16),           // BitsPerSample = 16
            (259, 3, 1, 1),            // Compression = 1
            (262, 3, 1, 32803),        // Photometric = Bayer CFA
            (273, 4, 1, 200),          // StripOffsets = [200] (ONLY 1 strip!)
            (277, 3, 1, 1),            // SamplesPerPixel = 1
            (278, 4, 1, 4),            // RowsPerStrip = 4 (needs 2 strips!)
            (279, 4, 1, 64),           // StripByteCounts = [64] (4 rows * 8 * 2B)
            (33421, 3, 2, 0x00020002), // CFARepeatPatternDim = [2, 2]
            (33422, 1, 4, 0x02010100), // CFAPattern = RGGB
        ];
        dng.extend_from_slice(&(tags.len() as u16).to_le_bytes());
        for &(tag, typ, cnt, val) in tags {
            dng.extend_from_slice(&tag.to_le_bytes());
            dng.extend_from_slice(&typ.to_le_bytes());
            dng.extend_from_slice(&cnt.to_le_bytes());
            dng.extend_from_slice(&val.to_le_bytes());
        }
        dng.extend_from_slice(&0u32.to_le_bytes());
        dng.resize(264, 0);

        let mut sess = StripFusedSession::new(PipelineConfig {
            out_w: 0,
            out_h: 0,
            prores_profile: ProresProfile::Hq,
            dng_quality: DngQuality::Balanced,
            dng_color: DngColorMode::D65,
            dng_map: DngMap::None,
            lut: None,
            lut_intensity: 0.0,
            threads: 1,
            apply_lens_shading: false,
        })
        .unwrap();
        assert!(
            sess.encode_dng(&dng).is_err(),
            "encode_dng must reject short strip table"
        );
        let mut y = vec![0u8; 64];
        let mut u = vec![0u8; 32];
        let mut v = vec![0u8; 32];
        assert!(
            sess.decode_dng_to_yuv(&dng, YuvPixFmt::Yuv420p, &mut y, 8, &mut u, 4, &mut v, 4)
                .is_err(),
            "decode_dng_to_yuv must reject short strip table"
        );
        let mut g = vec![0u8; 8 * 8 * 2];
        let mut b = vec![0u8; 8 * 8 * 2];
        let mut r = vec![0u8; 8 * 8 * 2];
        assert!(
            sess.decode_dng_to_gbrp16(&dng, false, &mut g, 16, &mut b, 16, &mut r, 16)
                .is_err(),
            "decode_dng_to_gbrp16 must reject short strip table"
        );

        // Oversized 16384x16384x3 LinearRaw (~1.6 GiB) in tiny 300-byte DNG must fail fast before alloc.
        let mut huge = Vec::new();
        huge.extend_from_slice(b"II");
        huge.extend_from_slice(&42u16.to_le_bytes());
        huge.extend_from_slice(&8u32.to_le_bytes());
        let htags: &[(u16, u16, u32, u32)] = &[
            (256, 4, 1, 16384),
            (257, 4, 1, 16384),
            (258, 3, 1, 16),
            (259, 3, 1, 1),
            (262, 3, 1, 34892), // LinearRaw
            (273, 4, 1, 200),
            (277, 3, 1, 3), // spp = 3 -> 16384*16384*3 = 805M samples > 256M cap!
            (278, 4, 1, 16384),
            (279, 4, 1, 16),
        ];
        huge.extend_from_slice(&(htags.len() as u16).to_le_bytes());
        for &(tag, typ, cnt, val) in htags {
            huge.extend_from_slice(&tag.to_le_bytes());
            huge.extend_from_slice(&typ.to_le_bytes());
            huge.extend_from_slice(&cnt.to_le_bytes());
            huge.extend_from_slice(&val.to_le_bytes());
        }
        huge.extend_from_slice(&0u32.to_le_bytes());
        huge.resize(256, 0);
        let err = sess
            .encode_dng(&huge)
            .expect_err("huge LinearRaw must fail");
        assert_eq!(err.ffi_code(), 3, "expected PRF_RS_NOMEM, got: {err}");
    }

    #[test]
    fn cube_lut_and_tiff_reject_non_finite_and_grammar_mismatch() {
        // NaN / Inf / SIZE / lowercase / trailing tokens rejected by Rust CubeLut3D::parse.
        let valid_2 = "LUT_3D_SIZE 2\n0 0 0\n1 0 0\n0 1 0\n1 1 0\n0 0 1\n1 0 1\n0 1 1\n1 1 1\n";
        assert!(CubeLut3D::parse(valid_2).is_ok());
        assert!(CubeLut3D::parse(&valid_2.replace("LUT_3D_SIZE", "SIZE")).is_err());
        assert!(CubeLut3D::parse(&valid_2.replace("LUT_3D_SIZE", "lut_3d_size")).is_err());
        assert!(CubeLut3D::parse(&valid_2.replace("0 0 0", "NaN 0 0")).is_err());
        assert!(CubeLut3D::parse(&valid_2.replace("0 0 0", "inf 0 0")).is_err());
        assert!(CubeLut3D::parse(&format!("DOMAIN_MIN NaN 0 0\n{valid_2}")).is_err());
        assert!(CubeLut3D::parse(&valid_2.replace("0 0 0", "0 0 0 0")).is_err());

        // TIFF FLOAT BlackLevel = NaN must be rejected.
        let mut nan_dng = Vec::new();
        nan_dng.extend_from_slice(b"II");
        nan_dng.extend_from_slice(&42u16.to_le_bytes());
        nan_dng.extend_from_slice(&8u32.to_le_bytes());
        let tags: &[(u16, u16, u32, u32)] = &[
            (256, 4, 1, 4),
            (257, 4, 1, 4),
            (258, 3, 1, 16),
            (259, 3, 1, 1),
            (262, 3, 1, 32803),
            (273, 4, 1, 200),
            (277, 3, 1, 1),
            (278, 4, 1, 4),
            (279, 4, 1, 32),
            (33421, 3, 2, 0x00020002),
            (33422, 1, 4, 0x02010100),
            (50714, 11, 1, f32::NAN.to_bits()), // TAG_BLACK_LEVEL FLOAT NaN
        ];
        nan_dng.extend_from_slice(&(tags.len() as u16).to_le_bytes());
        for &(tag, typ, cnt, val) in tags {
            nan_dng.extend_from_slice(&tag.to_le_bytes());
            nan_dng.extend_from_slice(&typ.to_le_bytes());
            nan_dng.extend_from_slice(&cnt.to_le_bytes());
            nan_dng.extend_from_slice(&val.to_le_bytes());
        }
        nan_dng.extend_from_slice(&0u32.to_le_bytes());
        nan_dng.resize(256, 0);
        assert!(crate::tiff_dng::parse_dng(&nan_dng).is_err());
    }

    #[test]
    fn mcraw_tiny_input_rejects_huge_allocations_and_ffi_rejects_overlapping_planes() {
        use crate::mcraw_codec::decode_mcraw_type7;

        // 20-byte crafted Type-7 input claiming 32M metadata blocks must fail without 64 MiB alloc.
        let mut tiny_t7 = vec![0u8; 20];
        tiny_t7[0..4].copy_from_slice(&64u32.to_le_bytes());
        tiny_t7[4..8].copy_from_slice(&4u32.to_le_bytes());
        tiny_t7[8..12].copy_from_slice(&16u32.to_le_bytes());
        tiny_t7[12..16].copy_from_slice(&16u32.to_le_bytes());
        tiny_t7[16..20].copy_from_slice(&(32 * 1024 * 1024u32).to_le_bytes());
        let mut out = vec![0u16; 64 * 4];
        assert!(decode_mcraw_type7(&tiny_t7, 64, 4, &mut out).is_err());

        // FFI overlapping plane pointers must be rejected before creating aliasing &mut slices.
        let cfg = ffi::PrfRsConfig {
            out_w: 0,
            out_h: 0,
            prores_profile: 3,
            dng_quality: 0,
            dng_color: 2,
            dng_map: 0,
            lut_path: std::ptr::null(),
            lut_intensity: 0.0,
            threads: 1,
            disable_lens_shading: 0,
        };
        let raw_le = vec![0u8; 8 * 8 * 2];
        let dng = build_synthetic_bayer_dng(8, 8, 16, &raw_le);
        let mut err_buf = [0 as std::os::raw::c_char; 256];
        let sess = unsafe { ffi::prf_rs_session_create(&cfg, err_buf.as_mut_ptr(), err_buf.len()) };
        assert!(!sess.is_null());
        let mut shared = vec![0u8; 1024];
        let rc = unsafe {
            ffi::prf_rs_decode_dng_yuv(
                sess,
                dng.as_ptr(),
                dng.len(),
                0, // YUV420P
                shared.as_mut_ptr(),
                8,
                shared.as_mut_ptr(), // intentionally aliases Y plane!
                4,
                shared.as_mut_ptr().add(512),
                4,
                std::ptr::null_mut(),
                err_buf.as_mut_ptr(),
                err_buf.len(),
            )
        };
        assert_eq!(
            rc, 2,
            "overlapping FFI output planes must return PRF_RS_INVALID"
        );
        unsafe { ffi::prf_rs_session_destroy(sess) };
    }

    #[test]
    fn lens_shading_gbrg_bggr_preserve_row_parity_g_even_g_odd() {
        use crate::tiff_dng::CfaPattern;
        // Camera2 order: [R, G_even (row 0), G_odd (row 1), B]
        let ch = [
            vec![1.0f32; 4], // R
            vec![1.5f32; 4], // G_even (even rows: cells 0, 1)
            vec![2.5f32; 4], // G_odd  (odd rows: cells 2, 3)
            vec![1.0f32; 4], // B
        ];
        for cfa in [
            CfaPattern::RGGB,
            CfaPattern::GRBG,
            CfaPattern::GBRG,
            CfaPattern::BGGR,
        ] {
            let ls =
                LensShadingMap::from_camera2_rgbg(cfa, 2, 2, ch.clone(), 4, 4, 4, 4).expect("ls");
            for cell in 0..4 {
                if cfa.0[cell] == 1 {
                    let expected = if cell < 2 { 1.5f32 } else { 2.5f32 };
                    let got = ls.sample_cell(cell, 0, 0);
                    assert!(
                        (got - expected).abs() < 1e-5,
                        "cfa={:?} cell={cell}: got {got}, expected {expected}",
                        cfa.0
                    );
                }
            }
        }
    }

    #[test]
    fn tiff_dng_rejects_unbounded_tag_count_and_u16_truncation() {
        let build_ifd = |tags: &[(u16, u16, u32, u32)]| -> Vec<u8> {
            let mut d = Vec::new();
            d.extend_from_slice(b"II");
            d.extend_from_slice(&42u16.to_le_bytes());
            d.extend_from_slice(&8u32.to_le_bytes());
            d.extend_from_slice(&(tags.len() as u16).to_le_bytes());
            for &(tag, typ, cnt, val) in tags {
                d.extend_from_slice(&tag.to_le_bytes());
                d.extend_from_slice(&typ.to_le_bytes());
                d.extend_from_slice(&cnt.to_le_bytes());
                d.extend_from_slice(&val.to_le_bytes());
            }
            d.extend_from_slice(&0u32.to_le_bytes());
            d.resize(512, 0);
            d
        };

        // SubIFDs BYTE count=64 exceeds MAX_SUBIFDS (16) even though file is only 512 bytes.
        let sub_overflow = build_ifd(&[
            (256, 4, 1, 8),
            (257, 4, 1, 8),
            (258, 3, 1, 16),
            (259, 3, 1, 1),
            (262, 3, 1, 32803),
            (273, 4, 1, 256),
            (279, 4, 1, 128),
            (330, 1, 64, 200), // SubIFDs count=64
            (33421, 3, 2, 0x00020002),
            (33422, 1, 4, 0x02010100),
        ]);
        assert!(crate::tiff_dng::parse_dng(&sub_overflow).is_err());

        // SamplesPerPixel=65537 must NOT truncate to 1 and pass as Bayer.
        let spp_trunc = build_ifd(&[
            (256, 4, 1, 8),
            (257, 4, 1, 8),
            (258, 3, 1, 16),
            (259, 3, 1, 1),
            (262, 3, 1, 32803),
            (273, 4, 1, 256),
            (277, 4, 1, 65537), // truncates to 1 if cast to u16 before validation!
            (279, 4, 1, 128),
            (33421, 3, 2, 0x00020002),
            (33422, 1, 4, 0x02010100),
        ]);
        assert!(crate::tiff_dng::parse_dng(&spp_trunc).is_err());

        // BitsPerSample=65544 must NOT truncate to 8 and pass validation.
        let bps_trunc = build_ifd(&[
            (256, 4, 1, 8),
            (257, 4, 1, 8),
            (258, 4, 1, 65544), // truncates to 8 if cast to u16 before validation!
            (259, 3, 1, 1),
            (262, 3, 1, 32803),
            (273, 4, 1, 256),
            (279, 4, 1, 128),
            (33421, 3, 2, 0x00020002),
            (33422, 1, 4, 0x02010100),
        ]);
        assert!(crate::tiff_dng::parse_dng(&bps_trunc).is_err());
    }

    #[test]
    fn ffi_rejects_invalid_pix_fmt_and_dims_before_slice_creation() {
        let cfg = ffi::PrfRsConfig {
            out_w: 0,
            out_h: 0,
            prores_profile: 3,
            dng_quality: 0,
            dng_color: 2,
            dng_map: 0,
            lut_path: std::ptr::null(),
            lut_intensity: 0.0,
            threads: 1,
            disable_lens_shading: 0,
        };
        let mut err_buf = [0 as std::os::raw::c_char; 256];
        let sess = unsafe { ffi::prf_rs_session_create(&cfg, err_buf.as_mut_ptr(), err_buf.len()) };
        assert!(!sess.is_null());

        let dummy = [0u8; 64];
        let mut out_ptr: *const u8 = std::ptr::null();
        let mut out_len: usize = 0;

        // YUV420P (0) must be rejected cleanly before from_raw_parts.
        let rc_fmt = unsafe {
            ffi::prf_rs_encode_yuv_prores(
                sess,
                0, // YUV420P - unsupported for ProRes encode
                16,
                16,
                1,
                1,
                1,
                dummy.as_ptr(),
                16,
                dummy.as_ptr(),
                8,
                dummy.as_ptr(),
                8,
                &mut out_ptr,
                &mut out_len,
                std::ptr::null_mut(),
                err_buf.as_mut_ptr(),
                err_buf.len(),
            )
        };
        assert_eq!(rc_fmt, 1, "expected PRF_RS_UNSUPPORTED for YUV420P");

        // Zero width with valid YUV422P10LE (3) must return PRF_RS_INVALID.
        let rc_dim = unsafe {
            ffi::prf_rs_encode_yuv_prores(
                sess,
                3, // YUV422P10LE
                0,
                16,
                1,
                1,
                1,
                dummy.as_ptr(),
                32,
                dummy.as_ptr(),
                16,
                dummy.as_ptr(),
                16,
                &mut out_ptr,
                &mut out_len,
                std::ptr::null_mut(),
                err_buf.as_mut_ptr(),
                err_buf.len(),
            )
        };
        assert_eq!(rc_dim, 2, "expected PRF_RS_INVALID for width=0");

        // prf_rs_lut_apply_yuv must reject oversized dimensions before constructing slices.
        let mut lut_dummy = [0u8; 64];
        let rc_lut_dim = unsafe {
            ffi::prf_rs_lut_apply_yuv(
                std::ptr::NonNull::dangling().as_ptr(),
                3, // YUV422P10LE
                crate::tiff_dng::MAX_DIM + 1,
                16,
                0,
                0,
                lut_dummy.as_mut_ptr(),
                32,
                lut_dummy.as_mut_ptr(),
                16,
                lut_dummy.as_mut_ptr(),
                16,
                err_buf.as_mut_ptr(),
                err_buf.len(),
            )
        };
        assert_eq!(rc_lut_dim, 2, "expected PRF_RS_INVALID for oversized width");

        unsafe { ffi::prf_rs_session_destroy(sess) };
    }

    #[test]
    fn demosaic_half_size_h2_preserves_cfa_parity() {
        use crate::color::FrameColorParams;
        use crate::demosaic::demosaic_row_half_size_scalar;
        use crate::tiff_dng::CfaPattern;

        // 4x2 RGGB Bayer frame: row 0 = [R=1000, G=500, R=1000, G=500], row 1 = [G=500, B=200, G=500, B=200]
        let bayer: Vec<u16> = vec![1000, 500, 1000, 500, 500, 200, 500, 200];
        let color = FrameColorParams {
            black: [0.0; 4],
            scale: [1.0 / 1000.0; 4],
            cam_to_target: [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0],
            yuv_kr_kg_kb: [0.2126, 0.7152, 0.0722],
            apply_apple_log: false,
        };
        let mut row0 = [[0.0f32; 3]; 2];
        let mut row1 = [[0.0f32; 3]; 2];
        demosaic_row_half_size_scalar(&bayer, 4, 2, 0, CfaPattern::RGGB, &color, &mut row0);
        demosaic_row_half_size_scalar(&bayer, 4, 2, 1, CfaPattern::RGGB, &color, &mut row1);
        // hy=1 on h=2 must clamp y0 to 0 (not 1), so row1 matches row0 instead of swapping CFA rows.
        assert_eq!(row0, row1);
        assert!((row0[0][0] - 1.0).abs() < 1e-4);
        assert!((row0[0][1] - 0.5).abs() < 1e-4);
        assert!((row0[0][2] - 0.2).abs() < 1e-4);
    }
}
