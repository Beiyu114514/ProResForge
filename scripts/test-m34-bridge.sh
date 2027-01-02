#!/usr/bin/env bash
# test-m34-bridge.sh —— 阶段 3 M3.4 宿主测试（ASan/UBSan，零 NDK/FFmpeg 依赖）
#
# 验证:
#   1) decide_gpu_hw_path() 全部 8 条准入/回退分支（含 10-bit API<33 拒绝静默降级）
#   2) hw_is_cube_lut_path() / hw_estimate_bitrate() / hw_build_encoder_config()
#   3) try_init_vulkan_color_backend() 显式拒绝（不伪造成功）
#   4) HwMuxBridge 多线程并发压力测试:
#        - 视频包先于 on_config_data 到达时缓存，并在 write_header 后严格保序冲刷
#        - 音频包先于 on_config_data 到达时缓存，并在 write_header 后冲刷
#        - set_extradata / write_header 至多执行一次
#        - write_video_packet / audio 回调严格串行（原子重入检测 zero overlap）
#        - 未收到参数集即 finalize_before_trailer() 明确报错
#        - pending 队列超限与写入失败错误锁存
#   5) HwSurfaceEncoder / EglWindowBridge 失败回退烟雾测试
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

cat > "$TMP/m34_bridge_test.cpp" <<'CPP'
#include <atomic>
#include <cassert>
#include <chrono>
#include <cstdint>
#include <cstdio>
#include <string>
#include <thread>
#include <vector>

#include "gpu_pipeline.h"
#include "hw_encoder.h"
#include "hw_mux_bridge.h"

using namespace proresforge;

static GpuCaps make_ready_caps(int api) {
    GpuCaps c;
    c.android_api = api;
    c.vulkan_loader = true;
    c.vulkan_instance_ok = true;
    c.vulkan_ahb_ext = true;
    c.vulkan_ycbcr_ext = true;
    c.ahb_symbols = true;
    c.egl_loader = true;
    c.egl_presentation_time = true;
    c.vulkan_device_count = 1;
    return c;
}

static void test_gpu_path_policy() {
    GpuCaps ready33 = make_ready_caps(33);
    GpuCaps ready30 = make_ready_caps(30);
    GpuCaps not_ready;

    GpuPathRequest req;
    req.opt_in = false;
    req.has_spv = true;
    req.is_h264_or_hevc = true;
    req.width = 1920;
    req.height = 1080;

    // 1) opt-in 关闭
    assert(!decide_gpu_hw_path(ready33, req).enabled);
    // 2) 缺 SPV
    req.opt_in = true;
    req.has_spv = false;
    assert(!decide_gpu_hw_path(ready33, req).enabled);
    // 3) 非 H.264/HEVC
    req.has_spv = true;
    req.is_h264_or_hevc = false;
    assert(!decide_gpu_hw_path(ready33, req).enabled);
    // 4) 非 .cube LUT
    req.is_h264_or_hevc = true;
    req.has_lut = true;
    req.lut_is_cube_3d = false;
    assert(!decide_gpu_hw_path(ready33, req).enabled);
    // 5) 奇数尺寸
    req.has_lut = false;
    req.width = 1921;
    assert(!decide_gpu_hw_path(ready33, req).enabled);
    // 6) 设备能力不足
    req.width = 1920;
    assert(!decide_gpu_hw_path(not_ready, req).enabled);
    // 7) 10-bit 在 API 30 拒绝静默降级
    req.ten_bit = true;
    assert(!decide_gpu_hw_path(ready30, req).enabled);
    // 8) 10-bit 在 API 33 放行；8-bit 在 API 30 放行
    assert(decide_gpu_hw_path(ready33, req).enabled);
    req.ten_bit = false;
    assert(decide_gpu_hw_path(ready30, req).enabled);

    // try_init_vulkan_color_backend 在未接入真实 NDK Vulkan dispatch 前不得伪造成功
    std::string err;
    assert(!try_init_vulkan_color_backend(ready33, req, nullptr, err));
    assert(!err.empty());

    assert(hw_is_cube_lut_path("/cache/luts/a.cube"));
    assert(hw_is_cube_lut_path("/cache/luts/A.CUBE"));
    assert(!hw_is_cube_lut_path("/cache/luts/a.3dl"));
    assert(!hw_is_cube_lut_path(""));

    // 码率估算与配置映射
    assert(hw_estimate_bitrate(10000000, 18, 1920, 1080, 30) == 3500000);
    assert(hw_estimate_bitrate(10000000, 23, 1920, 1080, 30) == 1800000);
    assert(hw_estimate_bitrate(10000000, 28, 1920, 1080, 30) == 1000000);
    assert(hw_resolve_color_space(true, "", "") == HwColorSpace::kBt2020Unspecified);
    assert(hw_resolve_color_space(false, "bt2020nc", "smpte2084") == HwColorSpace::kBt2020Pq);
    assert(hw_resolve_color_space(false, "bt2020nc", "arib-std-b67") == HwColorSpace::kBt2020Hlg);
    assert(hw_resolve_color_space(false, "bt2020nc", "") == HwColorSpace::kBt2020Unspecified);
    assert(hw_resolve_color_space(false, "bt709", "bt709") == HwColorSpace::kBt709Sdr);

    HwEncoderConfig cfg = hw_build_encoder_config(
        HwVideoCodec::kHevc, 3840, 2160, 30000, 1001, 0, "bitrate", 20, 25000000, 3, true,
        HwColorSpace::kBt2020Unspecified);
    assert(cfg.bitrate_bps == 25000000 && cfg.i_frame_interval_s == 3.0f && cfg.ten_bit);
    assert(cfg.color_space == HwColorSpace::kBt2020Unspecified);
    std::string verr;
    assert(hw_validate_config(cfg, verr));
    std::printf("[ok] gpu_pipeline policy, lut path check & encoder config mapping\n");
}

static void test_mux_bridge_concurrency_and_order() {
    // 1) 多线程并发 + 先包后 config + 严格串行检查
    {
        std::atomic<int> in_mux{0};
        std::atomic<int> overlap_detected{0};
        int cfg_calls = 0;
        int hdr_calls = 0;
        std::vector<int64_t> video_pts;
        std::vector<int> audio_ids;
        std::vector<std::string> events;

        HwMuxOps ops;
        ops.set_extradata = [&](const std::vector<uint8_t> &e) {
            assert(!e.empty());
            ++cfg_calls;
            events.push_back("extradata");
            return 0;
        };
        ops.write_header = [&]() {
            assert(cfg_calls == 1);
            ++hdr_calls;
            events.push_back("header");
            return 0;
        };
        ops.write_video_packet = [&](const HwEncodedPacket &p) {
            if (in_mux.fetch_add(1) != 0) overlap_detected.store(1);
            video_pts.push_back(p.pts_us);
            events.push_back("v");
            std::this_thread::yield();
            in_mux.fetch_sub(1);
            return 0;
        };

        HwMuxBridge bridge(std::move(ops));
        // 在 config 到来前先到 2 个视频包与 1 个音频包
        HwEncodedPacket p0{{0, 0, 0, 1, 0x65}, 0, true, 1};
        HwEncodedPacket p1{{0, 0, 0, 1, 0x41}, 1000, false, 0};
        assert(bridge.on_video_packet(p0) == 0);
        assert(bridge.on_video_packet(p1) == 0);
        assert(bridge.submit_audio_write([&]() {
            if (in_mux.fetch_add(1) != 0) overlap_detected.store(1);
            audio_ids.push_back(0);
            events.push_back("a");
            in_mux.fetch_sub(1);
            return 0;
        }) == 0);
        assert(!bridge.header_written());

        // config 到达 -> 必须先写 extradata、header，再冲刷 v0, v1, a0
        assert(bridge.on_config_data({0, 0, 0, 1, 0x67, 0x64}) == 0);
        assert(bridge.header_written() && cfg_calls == 1 && hdr_calls == 1);
        assert(events[0] == "extradata" && events[1] == "header");
        assert(events[2] == "v" && events[3] == "v" && events[4] == "a");

        // 双线程并发写入 400 包
        std::thread vt([&]() {
            for (int i = 2; i < 202; ++i) {
                HwEncodedPacket p{{0, 0, 0, 1, 0x41}, i * 1000LL, false, 0};
                assert(bridge.on_video_packet(p) == 0);
            }
        });
        std::thread at([&]() {
            for (int i = 1; i < 201; ++i) {
                assert(bridge.submit_audio_write([&, i]() {
                    if (in_mux.fetch_add(1) != 0) overlap_detected.store(1);
                    audio_ids.push_back(i);
                    std::this_thread::yield();
                    in_mux.fetch_sub(1);
                    return 0;
                }) == 0);
            }
        });
        vt.join();
        at.join();
        assert(overlap_detected.load() == 0);
        assert(bridge.finalize_before_trailer() == 0);
        assert(bridge.video_packets_written() == 202);
        assert(bridge.audio_packets_written() == 201);
        for (size_t i = 0; i < video_pts.size(); ++i) {
            assert(video_pts[i] == static_cast<int64_t>(i) * 1000LL);
        }
    }

    // 2) 未收到 config 即 finalize_before_trailer 必须报错
    {
        HwMuxBridge bridge({});
        assert(bridge.finalize_before_trailer() < 0);
        assert(bridge.failed());
    }

    // 3) pending 队列超限拦截
    {
        HwMuxBridgeLimits lim;
        lim.max_pending_packets = 2;
        lim.max_pending_bytes = 1024;
        HwMuxBridge bridge({}, lim);
        HwEncodedPacket p{{1, 2, 3, 4}, 0, false, 0};
        assert(bridge.on_video_packet(p) == 0);
        assert(bridge.on_video_packet(p) == 0);
        assert(bridge.on_video_packet(p) < 0);
        assert(bridge.failed());
    }

    // 4) write_video_packet 报错后锁存并阻断后续音频写入
    {
        HwMuxOps ops;
        ops.write_video_packet = [](const HwEncodedPacket &) { return -28; }; // -ENOSPC
        HwMuxBridge bridge(std::move(ops));
        assert(bridge.on_config_data({0, 0, 0, 1, 0x67}) == 0);
        HwEncodedPacket p{{0, 0, 0, 1, 0x65}, 0, true, 1};
        assert(bridge.on_video_packet(p) == -28);
        assert(bridge.submit_audio_write([]() { return 0; }) == -28);
        assert(bridge.last_error() == -28);
    }

    std::printf("[ok] HwMuxBridge (ordering, concurrency serialization, limits & error latch)\n");
}

static void test_preflight_fallback_smoke() {
    HwSurfaceEncoder enc;
    EglWindowBridge egl;
    std::string err;
    HwEncoderConfig cfg = hw_build_encoder_config(
        HwVideoCodec::kAvc, 1920, 1080, 30, 1, 0, "crf", 20, 0, 2, false);
    // 宿主上启动必失败，验证无崩溃且可安全进入回退
    assert(!enc.start(cfg, HwEncoderCallbacks{}, err));
    assert(!egl.attach(enc.input_window(), false, err));
    assert(enc.finish(true, err));
    egl.release();
    std::printf("[ok] M3.4 preflight fallback smoke\n");
}

int main() {
    test_gpu_path_policy();
    test_mux_bridge_concurrency_and_order();
    test_preflight_fallback_smoke();
    return 0;
}
CPP

CXX="${CXX:-g++}"
CXXFLAGS=(-std=c++17 -O1 -g -Wall -Wextra -Werror -pthread -I"$ROOT/app/src/main/cpp")
SRCS=("$ROOT/app/src/main/cpp/hw_encoder.cpp" "$TMP/m34_bridge_test.cpp")
if "$CXX" "${CXXFLAGS[@]}" -fsanitize=address,undefined "${SRCS[@]}" -ldl -o "$TMP/m34_test_san" 2>/dev/null; then
    "$TMP/m34_test_san"
elif [[ "${PRF_REQUIRE_SANITIZERS:-0}" == "1" ]]; then
    echo "[error] ASan/UBSan build failed and PRF_REQUIRE_SANITIZERS=1" >&2
    exit 1
else
    echo "[warn] ASan/UBSan unavailable; running uninstrumented host binary" >&2
    "$CXX" "${CXXFLAGS[@]}" "${SRCS[@]}" -ldl -o "$TMP/m34_test"
    "$TMP/m34_test"
fi
