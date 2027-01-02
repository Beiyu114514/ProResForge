//! 解析器鲁棒性 / 确定性变异测试（无 nightly、无外部依赖，随 `cargo test` 在 CI 运行）。
//!
//! 覆盖 P1 解析器 fuzz 清单：grade_parse / tone curves / .cube LUT / LJpeg / mcraw JSON /
//! mcraw type7·type6·uncompressed / tiff_dng / dngzip(inflate + open) / McrawReader::open_path。
//! 每个用例用固定种子的 xorshift64* 对合法种子做确定性变异（翻转、截断、插入、极端字节、
//! 追加随机），断言解析器在任意字节输入下只返回 `Ok`/`Err`，绝不 panic、越界或无限挂起；
//! 成功解析的结果也必须保持不变量（数值有限、落在合法区间）。
//!
//! 说明：CI 的 `rust-dng-engine` job 在标准 stable 工具链上跑 `cargo test --release`，
//! 因此这里采用「确定性变异语料 + 结果不变量」而不是需要 nightly/libFuzzer 的 cargo-fuzz；
//! 宿主 C++ 侧对应门禁见 `scripts/test-host-cpp.sh`（ASan/UBSan 下随机 spec/grade/LUT 输入）。

use prf_dng_engine::color::CubeLut3D;
use prf_dng_engine::dngzip::{inflate_raw_slice, is_zip_magic, DngZipReader};
use prf_dng_engine::grade::{ColorGrade, GradeInputSpace, ToneCurve};
use prf_dng_engine::ljpeg::decode_ljpeg_stream;
use prf_dng_engine::mcraw::{is_mcraw_magic, McrawReader};
use prf_dng_engine::mcraw_codec::{
    decode_mcraw_type6_legacy, decode_mcraw_type7, decode_mcraw_uncompressed,
};
use prf_dng_engine::mcraw_json::parse_json;
use prf_dng_engine::tiff_dng::{parse_dng, validate_dng_payload};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed ^ 0x9E37_79B9_7F4A_7C15)
    }
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: usize) -> usize {
        assert!(n > 0);
        (self.next() % n as u64) as usize
    }
}

/// 对种子做 1..=6 次确定性变异操作。
fn mutate(seed: &[u8], rng: &mut Rng) -> Vec<u8> {
    let mut v = seed.to_vec();
    let ops = 1 + rng.below(6);
    for _ in 0..ops {
        match rng.below(7) {
            0 if !v.is_empty() => {
                let i = rng.below(v.len());
                v[i] ^= 1 << rng.below(8);
            }
            1 if !v.is_empty() => {
                let i = rng.below(v.len());
                v.truncate(i);
            }
            2 => {
                let i = if v.is_empty() {
                    0
                } else {
                    rng.below(v.len() + 1)
                };
                v.insert(i, (rng.next() & 0xff) as u8);
            }
            3 if !v.is_empty() => {
                let i = rng.below(v.len());
                v[i] = [0x00, 0x7f, 0x80, 0xff][rng.below(4)];
            }
            4 => {
                let n = 1 + rng.below(16);
                for _ in 0..n {
                    v.push((rng.next() & 0xff) as u8);
                }
            }
            5 if !v.is_empty() => {
                let i = rng.below(v.len());
                let j = rng.below(v.len());
                v.swap(i, j);
            }
            _ => {
                // 小块重复（放大解析器结构）
                if !v.is_empty() {
                    let i = rng.below(v.len());
                    let chunk = v[i..v.len().min(i + 8)].to_vec();
                    v.extend_from_slice(&chunk);
                }
            }
        }
    }
    v
}

fn random_bytes(rng: &mut Rng, max_len: usize) -> Vec<u8> {
    let n = rng.below(max_len + 1);
    (0..n).map(|_| (rng.next() & 0xff) as u8).collect()
}

fn all_finite_rgb(c: [f32; 3]) -> bool {
    c.iter().all(|v| v.is_finite())
}

fn tmp_path(tag: &str, seq: &AtomicU64) -> PathBuf {
    let n = seq.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "prf_robustness_{}_{}_{}_{}.bin",
        tag,
        std::process::id(),
        n,
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ))
}

#[test]
fn grade_and_curves_never_panic() {
    let seeds: [&str; 3] = [
        "",
        "v1,0.75,24.0,-12.0,28.0,0.435,-42.0,30.0,12.0,-10.0,18.0,25.0",
        "v2,0.25,0,0,12,0.435,0,0,0,0,0,0,-0.15,0.02,0.18,0.05,0.06,0,-0.04,0.1,0.2,0.05,-0.12,0.08;\
         L=0:0.04,0.25:0.2,0.75:0.82,1:0.96;R=0:0,0.5:0.56,1:1;B=0:0.03,0.5:0.46,1:0.98",
    ];
    let mut rng = Rng::new(0x4752_4144_4501);
    for _ in 0..600 {
        let seed = seeds[rng.below(seeds.len())].as_bytes();
        let bytes = mutate(seed, &mut rng);
        let s = String::from_utf8_lossy(&bytes);
        if let Ok(g) = ColorGrade::parse_spec(&s) {
            for (name, v) in [
                ("ev", g.exposure_ev),
                ("temp", g.temperature),
                ("tint", g.tint),
                ("contrast", g.contrast),
                ("pivot", g.pivot),
                ("highlights", g.highlights),
                ("shadows", g.shadows),
                ("whites", g.whites),
                ("blacks", g.blacks),
                ("saturation", g.saturation),
                ("vibrance", g.vibrance),
            ] {
                assert!(v.is_finite(), "parsed non-finite {name}={v} from {s:?}");
            }
            for space in [
                GradeInputSpace::WorkingOnly,
                GradeInputSpace::SrgbGamma,
                GradeInputSpace::AppleLog,
            ] {
                let out = g.apply_full([0.27, 0.54, 0.78], space, None, 0.0);
                assert!(
                    all_finite_rgb(out) && out.iter().all(|v| (0.0..=1.0).contains(v)),
                    "apply_full produced invalid output {out:?} for {s:?}"
                );
            }
            // 成功解析的配方应能稳定序列化回 spec 文本（再次解析不 panic）
            let round = g.to_spec();
            assert!(
                ColorGrade::parse_spec(&round).is_ok(),
                "to_spec roundtrip failed: {round:?}"
            );
        }
    }

    let curve_seeds: [&str; 3] = [
        "0:0,0.5:0.5,1:1",
        "0.0000:0.1000,0.2500:0.2000,0.5000:0.5500,0.7500:0.8200,1.0000:0.9500",
        "0:0.04,0.25:0.2,0.75:0.82,1:0.96",
    ];
    for _ in 0..400 {
        let seed = curve_seeds[rng.below(curve_seeds.len())].as_bytes();
        let bytes = mutate(seed, &mut rng);
        let s = String::from_utf8_lossy(&bytes);
        if let Ok(c) = ToneCurve::parse_points(&s) {
            let table = c.sample_table_256();
            assert!(
                table
                    .iter()
                    .all(|v| v.is_finite() && (0.0..=1.0).contains(v)),
                "curve table out of range for {s:?}"
            );
        }
    }
}

#[test]
fn cube_lut_parse_and_eval_never_panic() {
    const MIN_LUT: &str = "LUT_3D_SIZE 2\n0 0 0\n1 0 0\n0 1 0\n1 1 0\n0 0 1\n1 0 1\n0 1 1\n1 1 1\n";
    const DOMAIN_LUT: &str = "LUT_3D_SIZE 2\nDOMAIN_MIN 0.2 0.2 0.2\nDOMAIN_MAX 0.6 0.6 0.6\n\
        0 0 0\n1 0 0\n0 1 0\n1 1 0\n0 0 1\n1 0 1\n0 1 1\n1 1 1\n";
    let mut rng = Rng::new(0x4355_4245_0002);
    for i in 0..500 {
        let seed = if i % 2 == 0 { MIN_LUT } else { DOMAIN_LUT };
        let bytes = mutate(seed.as_bytes(), &mut rng);
        let s = String::from_utf8_lossy(&bytes);
        if let Ok(lut) = CubeLut3D::parse(&s) {
            let probes = [
                [0.0, 0.0, 0.0],
                [1.0, 1.0, 1.0],
                [0.37, 0.61, 0.19],
                [-0.5, 1.5, 0.5],
                [f32::NAN, 0.5, 0.5],
            ];
            for p in probes {
                let out = lut.eval_tetrahedral(p);
                // 输入含 NaN 时输出允许传播 NaN，但绝不 panic / 越界索引。
                let _ = out;
            }
        }
    }
    // 随机文本同样不得 panic
    for _ in 0..200 {
        let bytes = random_bytes(&mut rng, 256);
        let s = String::from_utf8_lossy(&bytes);
        let _ = CubeLut3D::parse(&s);
    }
}

#[test]
fn ljpeg_decoder_never_panics() {
    let mut rng = Rng::new(0x4C4A_5045_4703);
    let seeds: [&[u8]; 3] = [
        &[],
        &[
            0xFF, 0xD8, 0xFF, 0xC3, 0x00, 0x11, 0x08, 0x00, 0x10, 0x00, 0x10, 0x01,
        ],
        &[
            0xFF, 0xD8, 0xFF, 0xDA, 0x00, 0x08, 0x01, 0x01, 0x00, 0x00, 0x3F, 0x00, 0xFF, 0xD9,
        ],
    ];
    for i in 0..900 {
        let m = if i % 3 == 0 {
            random_bytes(&mut rng, 512)
        } else {
            mutate(seeds[rng.below(seeds.len())], &mut rng)
        };
        let _ = decode_ljpeg_stream(&m);
    }
}

#[test]
fn mcraw_json_never_panics() {
    let mut rng = Rng::new(0x4D43_4A53_4F4E);
    let seeds: [&str; 4] = [
        "{}",
        "{\"colorMatrix1\":[1,0,0,0,1,0,0,0,1],\"colorMatrix2\":[0.9,0.1,0,0,1,0,0,0.1,0.9],\
         \"width\":4000,\"height\":3000,\"blackLevel\":64,\"dynamicBlackLevel\":[64,65,64,65],\
         \"asShotNeutral\":[0.5,1.0,0.6],\"sensorArrangment\":\"RGGB\",\
         \"lensShadingMap\":[1.0,1.0,1.0,1.0,0.9,0.95,0.95,0.9]}",
        "{\"a\":[1,[2,[3,[4]]],{\"b\":true,\"c\":null,\"d\":-1.25e-3}],\"e\":\"esc\\\"aped\"}",
        "[]",
    ];
    for _ in 0..700 {
        let seed = seeds[rng.below(seeds.len())].as_bytes();
        let m = mutate(seed, &mut rng);
        if let Ok(v) = parse_json(&m) {
            // 解析成功的结果：只做无副作用的字段访问，确保不 panic
            let _ = v.get("colorMatrix1").and_then(|x| x.as_f64_array::<9>());
            let _ = v.as_i64();
            let _ = v.as_str();
        }
    }
}

#[test]
fn mcraw_codec_never_panics() {
    let mut rng = Rng::new(0x4D43_5257_434F);
    for _ in 0..500 {
        let w = 1 + rng.below(16);
        let h = 1 + rng.below(16);
        let mut out = vec![0u16; w * h];
        let m = if rng.below(2) == 0 {
            random_bytes(&mut rng, 256)
        } else {
            mutate(&[0x07, 0x00, 0x40, 0x00, 0x00, 0x01, 0xFF, 0xFF], &mut rng)
        };
        let _ = decode_mcraw_type7(&m, w, h, &mut out);
        let _ = decode_mcraw_type6_legacy(&m, w, h, &mut out);
        let fmt = ["raw16", "raw10", "raw12", "bogus"][rng.below(4)];
        let _ = decode_mcraw_uncompressed(&m, w, h, w * 2, fmt, &mut out);
    }
}

#[test]
fn tiff_dng_parser_never_panics() {
    let mut rng = Rng::new(0x5449_4646_444E);
    let mut seeds: Vec<Vec<u8>> = Vec::new();
    // 最小 TIFF 头（小端 II*、IFD0 偏移 8、0 个条目）
    seeds.push(vec![b'I', b'I', 42, 0, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    seeds.push(vec![b'M', b'M', 0, 42, 0, 0, 0, 8, 0, 0, 0, 0, 0, 0]);
    // 少量带 IFD 条目头形状的种子
    seeds.push(vec![
        b'I', b'I', 42, 0, 8, 0, 0, 0, 1, 0, 0x00, 0x01, 3, 0, 1, 0, 0, 0, 10, 0, 0, 0, 0, 0, 0, 0,
    ]);
    for i in 0..800 {
        let m = if i % 4 == 0 {
            random_bytes(&mut rng, 512)
        } else {
            mutate(&seeds[rng.below(seeds.len())], &mut rng)
        };
        if let Ok(meta) = parse_dng(&m) {
            let _ = validate_dng_payload(&m, &meta);
        }
    }
}

#[test]
fn dngzip_and_inflate_never_panic() {
    let mut rng = Rng::new(0x5A49_505F_0004);
    // 裸 DEFLATE inflate：随机字节 + 变异有效头
    let deflate_seeds: [&[u8]; 2] = [&[0x03, 0x00], &[0xCB, 0x48, 0xCD, 0xC9, 0xC9, 0x07, 0x00]];
    for _ in 0..600 {
        let m = if rng.below(2) == 0 {
            random_bytes(&mut rng, 128)
        } else {
            mutate(deflate_seeds[rng.below(deflate_seeds.len())], &mut rng)
        };
        let cap = rng.below(512);
        let mut dst = vec![0u8; cap];
        let _ = inflate_raw_slice(&m, &mut dst);
    }
    assert!(is_zip_magic(b"PK\x03\x04"));
    assert!(!is_zip_magic(b"PK\x01\x02"));

    // ZIP 读取器：随机/变异字节写入临时文件后 open_path 只能 Ok/Err，不得 panic
    let zip_seeds: [&[u8]; 2] = [
        b"PK\x03\x04\x14\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00",
        b"PK\x05\x06\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00",
    ];
    let seq = AtomicU64::new(0);
    for _ in 0..120 {
        let m = if rng.below(3) == 0 {
            random_bytes(&mut rng, 256)
        } else {
            mutate(zip_seeds[rng.below(zip_seeds.len())], &mut rng)
        };
        let path = tmp_path("zip", &seq);
        fs::write(&path, &m).expect("write temp zip");
        let opened = DngZipReader::open_path(&path);
        let _ = fs::remove_file(&path);
        if let Ok(reader) = opened {
            let _ = reader.frame_count();
            let n = reader.frame_count();
            for i in 0..n.min(3) {
                let _ = reader.frame_usize(i);
                let _ = reader.read_frame(i);
            }
        }
    }
}

#[test]
fn mcraw_reader_open_never_panics() {
    let mut rng = Rng::new(0x4D43_5241_5705);
    let mut magic_seed = b"MOTION \x03".to_vec();
    magic_seed.extend_from_slice(&[0u8; 32]);
    assert!(is_mcraw_magic(b"MOTION \x03"));
    let seq = AtomicU64::new(0);
    for i in 0..120 {
        let m = if i % 3 == 0 {
            random_bytes(&mut rng, 256)
        } else {
            mutate(&magic_seed, &mut rng)
        };
        let path = tmp_path("mcraw", &seq);
        fs::write(&path, &m).expect("write temp mcraw");
        let opened = McrawReader::open_path(&path);
        let _ = fs::remove_file(&path);
        if let Ok(reader) = opened {
            let _ = reader.frame_count();
            let n = reader.frame_count();
            for idx in 0..n.min(2) {
                let _ = reader.frame_blob_size(idx);
                let _ = reader.read_frame_blob(idx);
            }
        }
    }
}
