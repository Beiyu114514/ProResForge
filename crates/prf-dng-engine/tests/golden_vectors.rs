//! 跨语言色彩 golden 向量消费方（Rust 引擎）。
//!
//! 向量文件 `testdata/golden/color_vectors.json` 由 `scripts/gen-golden-vectors.sh`
//! 从单一真源 `app/src/main/cpp/pf_color_ref.h`（与 GLSL 预览着色器逐式一致）生成。
//! 同一份文件同时被 C++ 宿主门禁 `scripts/test-gpu-parity.sh` 逐条回放：
//!   * 本测试校验 Rust（Apple Log OETF / ColorGrade v1+v2 / LUT 四面体插值）
//!     与 C++/GLSL 参考实现逐向量一致（容差 1e-5；实测最大偏差 ≤ 6e-8）；
//!   * Hable tonemap 与 FilmFx（vignette/grain/sharpen）目前只存在于 C++ 导出路径与
//!     Kotlin GLSL 预览着色器，Rust 引擎无对应实现，因此本测试只统计条数，由 C++ 回放校验。
//!
//! 刷新向量：`bash scripts/gen-golden-vectors.sh`（CI 会用 `--check` 防止文件过期）。

use prf_dng_engine::color::CubeLut3D;
use prf_dng_engine::grade::{forward_apple_log_f32, ColorGrade, GradeInputSpace};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

const TOLERANCE: f64 = 1e-5;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn get_str<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let pat = format!("\"{key}\":\"");
    let start = line.find(&pat)? + pat.len();
    let end = line[start..].find('"')? + start;
    Some(&line[start..end])
}

fn get_num(line: &str, key: &str) -> Option<f64> {
    let pat = format!("\"{key}\":");
    let start = line.find(&pat)? + pat.len();
    let rest = &line[start..];
    let end = rest.find([',', '}']).unwrap_or(rest.len());
    rest[..end].trim().parse::<f64>().ok()
}

fn get_nums(line: &str, key: &str) -> Option<Vec<f64>> {
    let pat = format!("\"{key}\":[");
    let start = line.find(&pat)? + pat.len();
    let end = line[start..].find(']')? + start;
    line[start..end]
        .split(',')
        .map(|s| s.trim().parse::<f64>().ok())
        .collect()
}

fn rgb_from(v: &[f64]) -> [f32; 3] {
    assert_eq!(v.len(), 3, "expected 3-element rgb array");
    [v[0] as f32, v[1] as f32, v[2] as f32]
}

fn max_abs_diff(got: [f32; 3], want: &[f64]) -> f64 {
    assert_eq!(want.len(), 3);
    let mut m = 0.0f64;
    for c in 0..3 {
        m = m.max((got[c] as f64 - want[c]).abs());
    }
    m
}

fn load_lut(root: &Path, name: &str) -> CubeLut3D {
    let text = fs::read_to_string(root.join("sample-luts").join(name))
        .unwrap_or_else(|e| panic!("cannot read sample LUT {name}: {e}"));
    CubeLut3D::parse(&text).unwrap_or_else(|e| panic!("cannot parse sample LUT {name}: {e}"))
}

#[test]
fn golden_vectors_match_rust_engine() {
    let root = repo_root();
    let path = root.join("testdata/golden/color_vectors.json");
    let text =
        fs::read_to_string(&path).unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()));

    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut max_diff: BTreeMap<String, f64> = BTreeMap::new();

    for (lineno, line) in text.lines().enumerate() {
        let line = line.trim();
        if !line.starts_with('{') || !line.contains("\"kind\":") {
            continue;
        }
        let kind = get_str(line, "kind").unwrap_or_else(|| panic!("line {lineno}: missing kind"));
        *counts.entry(kind.to_string()).or_insert(0) += 1;

        match kind {
            "apple_log" => {
                let input = rgb_from(&get_nums(line, "in").expect("in"));
                let want = get_nums(line, "out").expect("out");
                let got = [
                    forward_apple_log_f32(input[0]),
                    forward_apple_log_f32(input[1]),
                    forward_apple_log_f32(input[2]),
                ];
                let d = max_abs_diff(got, &want);
                let e = max_diff.entry(kind.to_string()).or_insert(0.0);
                *e = e.max(d);
                assert!(
                    d <= TOLERANCE,
                    "line {lineno} {}: apple_log diff {d} > {TOLERANCE} (got={got:?}, want={want:?})",
                    get_str(line, "id").unwrap_or("?")
                );
            }
            "grade" => {
                let space_code = get_num(line, "space").expect("space") as i32;
                let space = GradeInputSpace::from_i32(space_code)
                    .unwrap_or_else(|| panic!("line {lineno}: bad space {space_code}"));
                let grade_spec = get_str(line, "grade").expect("grade");
                let grade = ColorGrade::parse_spec(grade_spec)
                    .unwrap_or_else(|e| panic!("line {lineno}: grade parse failed: {e}"));
                let lut_name = get_str(line, "lut").unwrap_or("");
                let lut = if lut_name.is_empty() {
                    None
                } else {
                    Some(load_lut(&root, lut_name))
                };
                let lut_intensity = get_num(line, "lutint").unwrap_or(0.0) as f32;
                let input = rgb_from(&get_nums(line, "in").expect("in"));
                let want = get_nums(line, "out").expect("out");
                let got = grade.apply_full(input, space, lut.as_ref(), lut_intensity);
                let d = max_abs_diff(got, &want);
                let e = max_diff.entry(kind.to_string()).or_insert(0.0);
                *e = e.max(d);
                assert!(
                    d <= TOLERANCE,
                    "line {lineno} {}: grade diff {d} > {TOLERANCE} (got={got:?}, want={want:?})",
                    get_str(line, "id").unwrap_or("?")
                );
            }
            "lut" => {
                let lut_name = get_str(line, "lut").expect("lut");
                let lut = load_lut(&root, lut_name);
                let input = rgb_from(&get_nums(line, "in").expect("in"));
                let want = get_nums(line, "out").expect("out");
                let got = lut.eval_tetrahedral(input);
                let d = max_abs_diff(got, &want);
                let e = max_diff.entry(kind.to_string()).or_insert(0.0);
                *e = e.max(d);
                assert!(
                    d <= TOLERANCE,
                    "line {lineno} {}: lut diff {d} > {TOLERANCE} (got={got:?}, want={want:?})",
                    get_str(line, "id").unwrap_or("?")
                );
            }
            // C++/GLSL 侧独有实现；由 scripts/test-gpu-parity.sh 逐条回放校验。
            "hable" | "vignette" | "grain" | "sharpen" => {}
            other => panic!("line {lineno}: unknown golden vector kind '{other}'"),
        }
    }

    // 防止向量文件被误删/截断成空壳：每一类都必须存在且达到最低条数。
    for (kind, min) in [
        ("apple_log", 7),
        ("grade", 50),
        ("lut", 6),
        ("hable", 9),
        ("vignette", 25),
        ("grain", 6),
        ("sharpen", 6),
    ] {
        let n = counts.get(kind).copied().unwrap_or(0);
        assert!(
            n >= min,
            "golden vectors: kind '{kind}' has {n} entries, expected >= {min}"
        );
    }

    for (kind, d) in &max_diff {
        println!("[golden] rust vs C++/GLSL reference max_abs_diff[{kind}] = {d:.3e} (tol {TOLERANCE:.0e})");
        assert!(
            *d <= TOLERANCE,
            "golden diff for {kind} = {d} exceeds {TOLERANCE}"
        );
    }
}
