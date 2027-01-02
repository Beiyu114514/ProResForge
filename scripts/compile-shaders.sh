#!/usr/bin/env bash
# compile-shaders.sh —— 离线将 GLSL Compute Shader 编译为 SPIR-V C++ 数组头文件
# (避免在 APK 中打包运行时 shaderc，减少数 MB 体积与启动耗时)。
#
# 用法:
#   ./scripts/compile-shaders.sh                       # 生成/刷新 color_fused_spv.h
#   ./scripts/compile-shaders.sh --check               # 核对头文件存在、SHA-256 与魔数有效
#   ./scripts/compile-shaders.sh --out <path>          # 指定输出/校验目标路径（不改工作树）
#   ./scripts/compile-shaders.sh --require-spirv-val   # 缺少 spirv-val 时直接失败（CI 用）
#
# 编译器探测顺序:
#   $GLSLC → PATH 中的 glslc → $NDK/shader-tools/<host>/glslc → glslangValidator
# 校验器探测顺序:
#   $SPIRV_VAL → PATH 中的 spirv-val → $NDK/shader-tools/<host>/spirv-val
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SRC="${ROOT}/app/src/main/cpp/shaders/color_fused.comp"
OUT="${ROOT}/app/src/main/cpp/shaders/color_fused_spv.h"
MODE="build"
REQUIRE_VAL=0

while [[ $# -gt 0 ]]; do
    case "$1" in
        --check)
            MODE="check"
            shift
            ;;
        --out)
            if [[ $# -lt 2 || -z "${2:-}" ]]; then
                echo "[error] --out 缺少目标文件路径" >&2
                exit 2
            fi
            OUT="$2"
            shift 2
            ;;
        --require-spirv-val)
            REQUIRE_VAL=1
            shift
            ;;
        -h|--help)
            sed -n '2,14p' "$0"
            exit 0
            ;;
        *)
            echo "未知参数: $1 (支持 --check / --out <path> / --require-spirv-val / --help)" >&2
            exit 2
            ;;
    esac
done

[[ -f "$SRC" ]] || { echo "[error] 找不到 shader 源码: $SRC" >&2; exit 1; }

sha256_file() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | awk '{print $1}'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$1" | awk '{print $1}'
    else
        echo "[error] 缺少 sha256sum / shasum" >&2
        exit 1
    fi
}

SRC_SHA="$(sha256_file "$SRC")"

if [[ "$MODE" == "check" ]]; then
    if [[ ! -f "$OUT" ]]; then
        echo "[error] 缺少生成的 SPIR-V 头文件: $OUT (请运行 ./scripts/compile-shaders.sh)" >&2
        exit 1
    fi
    GOT_SHA="$(sed -n 's|^// source-sha256: ||p' "$OUT" | head -n 1)"
    if [[ "$GOT_SHA" != "$SRC_SHA" ]]; then
        echo "[error] SPIR-V 头文件已过期: recorded=${GOT_SHA:-(空)} actual=${SRC_SHA}" >&2
        exit 1
    fi
    if ! grep -q 'kColorFusedSpv' "$OUT" || ! grep -q '0x07230203u' "$OUT"; then
        echo "[error] SPIR-V 头文件缺少数组声明或合法魔数 0x07230203u: $OUT" >&2
        exit 1
    fi
    GOT_ARRAY_SHA="$(sed -n 's|^// array-sha256: ||p' "$OUT" | head -n 1)"
    if [[ -n "$GOT_ARRAY_SHA" ]]; then
        ACTUAL_ARRAY_SHA="$(python3 - "$OUT" <<'PY'
import hashlib, pathlib, re, sys
txt = pathlib.Path(sys.argv[1]).read_text(encoding='utf-8')
m = re.search(r'kColorFusedSpv\[\d+\]\s*=\s*\{([^}]*)\};', txt, re.S)
if not m:
    raise SystemExit("missing kColorFusedSpv array body")
words = re.findall(r'0x[0-9a-fA-F]{8}u', m.group(1))
if not words:
    raise SystemExit("empty kColorFusedSpv array body")
print(hashlib.sha256(",".join(w.lower() for w in words).encode("ascii")).hexdigest())
PY
)"
        if [[ "$GOT_ARRAY_SHA" != "$ACTUAL_ARRAY_SHA" ]]; then
            echo "[error] SPIR-V 数组内容被篡改或截断: recorded=$GOT_ARRAY_SHA actual=$ACTUAL_ARRAY_SHA" >&2
            exit 1
        fi
    fi
    echo "[ok] SPIR-V header matches color_fused.comp ($SRC_SHA)"
    exit 0
fi

find_ndk_tool() {
    local tool="$1"
    local ndk_root="${NDK:-${ANDROID_NDK_HOME:-${ANDROID_NDK_ROOT:-${NDK_HOME:-}}}}"
    if [[ -n "$ndk_root" ]]; then
        for host in linux-x86_64 darwin-x86_64 darwin-arm64 windows-x86_64; do
            for ext in "" ".exe"; do
                local cand="${ndk_root}/shader-tools/${host}/${tool}${ext}"
                if [[ -x "$cand" ]]; then
                    echo "$cand"
                    return 0
                fi
            done
        done
    fi
    return 1
}

find_compiler() {
    if [[ -n "${GLSLC:-}" && -x "${GLSLC}" ]]; then
        echo "glslc:${GLSLC}"
        return 0
    fi
    if command -v glslc >/dev/null 2>&1; then
        echo "glslc:$(command -v glslc)"
        return 0
    fi
    local ndk_glslc
    if ndk_glslc="$(find_ndk_tool glslc)"; then
        echo "glslc:${ndk_glslc}"
        return 0
    fi
    if command -v glslangValidator >/dev/null 2>&1; then
        echo "glslang:$(command -v glslangValidator)"
        return 0
    fi
    return 1
}

find_spirv_val() {
    if [[ -n "${SPIRV_VAL:-}" && -x "${SPIRV_VAL}" ]]; then
        echo "${SPIRV_VAL}"
        return 0
    fi
    if command -v spirv-val >/dev/null 2>&1; then
        command -v spirv-val
        return 0
    fi
    find_ndk_tool spirv-val
}

COMP="$(find_compiler || true)"
if [[ -z "$COMP" ]]; then
    echo "[error] 未找到 glslc 或 glslangValidator；请安装 Android NDK (shader-tools) 或 Vulkan SDK。" >&2
    exit 1
fi

VAL_BIN="$(find_spirv_val || true)"
if [[ -z "$VAL_BIN" && "$REQUIRE_VAL" -eq 1 ]]; then
    echo "[error] 未找到 spirv-val（--require-spirv-val 已开启）；请安装 spirv-tools / NDK shader-tools / Vulkan SDK。" >&2
    exit 1
fi

KIND="${COMP%%:*}"
BIN="${COMP#*:}"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
SPV="$TMP/color_fused.spv"

mkdir -p "$(dirname "$OUT")"

echo "==> 使用 ${BIN} 编译 ${SRC}"
if [[ "$KIND" == "glslc" ]]; then
    "$BIN" --target-env=vulkan1.1 -O -fshader-stage=comp "$SRC" -o "$SPV"
else
    "$BIN" -V --target-env vulkan1.1 -S comp "$SRC" -o "$SPV"
fi

if [[ -n "$VAL_BIN" ]]; then
    echo "==> 使用 ${VAL_BIN} 校验 SPIR-V (vulkan1.1)"
    "$VAL_BIN" --target-env vulkan1.1 "$SPV"
else
    echo "[warn] 未安装 spirv-val，跳过语义校验" >&2
fi

python3 - "$SPV" "$OUT" "$SRC_SHA" <<'PY'
import hashlib, pathlib, struct, sys

spv_path = pathlib.Path(sys.argv[1])
out_path = pathlib.Path(sys.argv[2])
src_sha = sys.argv[3]

data = spv_path.read_bytes()
if len(data) < 20 or len(data) % 4 != 0:
    raise SystemExit(f"非法 SPIR-V 长度: {len(data)}")
magic = struct.unpack_from("<I", data, 0)[0]
if magic != 0x07230203:
    raise SystemExit(f"非法 SPIR-V 魔数: 0x{magic:08x}")

words = struct.unpack(f"<{len(data) // 4}I", data)
array_sha = hashlib.sha256(",".join(f"0x{w:08x}u" for w in words).encode("ascii")).hexdigest()
lines = [
    "// 自动生成文件，请勿手改；由 scripts/compile-shaders.sh 产出。",
    f"// source-sha256: {src_sha}",
    f"// array-sha256: {array_sha}",
    f"// spirv-words: {len(words)} ({len(data)} bytes)",
    "#ifndef PRORESFORGE_COLOR_FUSED_SPV_H",
    "#define PRORESFORGE_COLOR_FUSED_SPV_H",
    "",
    "#include <cstddef>",
    "#include <cstdint>",
    "",
    "namespace proresforge {",
    "",
    f"inline constexpr uint32_t kColorFusedSpv[{len(words)}] = {{",
]
for i in range(0, len(words), 6):
    chunk = ", ".join(f"0x{w:08x}u" for w in words[i:i + 6])
    lines.append(f"    {chunk},")
lines.extend([
    "};",
    "inline constexpr size_t kColorFusedSpvSizeBytes = sizeof(kColorFusedSpv);",
    "",
    "} // namespace proresforge",
    "",
    "#endif // PRORESFORGE_COLOR_FUSED_SPV_H",
    "",
])
out_path.write_text("\n".join(lines), encoding="utf-8")
print(f"[ok] wrote {out_path} ({len(words)} words, {len(data)} bytes)")
PY
