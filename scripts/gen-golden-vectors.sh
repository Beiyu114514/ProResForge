#!/usr/bin/env bash
# gen-golden-vectors.sh —— 生成/校验跨语言色彩 golden 向量 testdata/golden/color_vectors.json。
#
# 单一真源:app/src/main/cpp/pf_color_ref.h(与 GLSL 预览着色器逐式一致的参考实现),
# 生成器:scripts/golden_vectors_gen.cpp。
#
# 用法(仓库根目录):
#   bash scripts/gen-golden-vectors.sh              # 重新生成并写回仓库
#   bash scripts/gen-golden-vectors.sh --check      # 校验已提交文件与生成器输出逐字节一致(CI 门禁)
#   bash scripts/gen-golden-vectors.sh --out FILE   # 写到指定路径
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"
OUT="testdata/golden/color_vectors.json"
CHECK=0
while [[ $# -gt 0 ]]; do
    case "$1" in
        --check) CHECK=1; shift ;;
        --out) OUT="$2"; shift 2 ;;
        *) echo "用法: $0 [--check] [--out FILE]" >&2; exit 2 ;;
    esac
done
CXX="${CXX:-g++}"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
"$CXX" -std=c++17 -O1 -Wall -Wextra -Werror \
    -I"$ROOT/app/src/main/cpp" \
    "$ROOT/scripts/golden_vectors_gen.cpp" -o "$TMP/golden_vectors_gen"
LC_ALL=C "$TMP/golden_vectors_gen" "$ROOT" > "$TMP/color_vectors.json"
if [[ $CHECK -eq 1 ]]; then
    if [[ ! -f "$OUT" ]]; then
        echo "[FAIL] 缺少 $OUT(先运行 bash scripts/gen-golden-vectors.sh)" >&2
        exit 1
    fi
    if ! diff -u "$OUT" "$TMP/color_vectors.json" > "$TMP/diff.txt"; then
        echo "[FAIL] $OUT 与生成器输出不一致,请运行: bash scripts/gen-golden-vectors.sh" >&2
        head -40 "$TMP/diff.txt" >&2
        exit 1
    fi
    echo "[ok] golden color vectors up to date ($OUT)"
else
    mkdir -p "$(dirname "$OUT")"
    cp "$TMP/color_vectors.json" "$OUT"
    echo "[ok] wrote $OUT ($(wc -l < "$OUT") lines)"
fi
