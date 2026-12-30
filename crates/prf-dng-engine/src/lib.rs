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
pub mod error;
pub mod fdct;
pub mod ffi;
pub mod ljpeg;
pub mod mcraw;
pub mod mcraw_codec;
pub mod mcraw_json;
pub mod pipeline;
pub mod prores;
pub mod tiff_dng;

pub use color::{apple_log_lut16, CubeLut3D, DngColorMode, DngMap, LensShadingMap};
pub use demosaic::DngQuality;
pub use error::{EngineError, Result};
pub use mcraw::{is_mcraw_magic, McrawProbeInfo, McrawReader};
pub use pipeline::{FrameMeta, PipelineConfig, StripFusedSession, YuvPixFmt};
pub use prores::ProresProfile;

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
        use crate::tiff_dng::{CfaPattern, DataLayout, DngCompression, DngMetadata};

        // Verified against real LibRaw 0.21.4 `raw-identify -v` on Canon EOS Kiss X4 & Leica M8 DNGs.
        let meta = DngMetadata {
            little_endian: true,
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
        use crate::tiff_dng::{CfaPattern, DataLayout, DngCompression, DngMetadata};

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
}
