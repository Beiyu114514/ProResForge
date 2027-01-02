#!/usr/bin/env bash
# test-hw-encoder.sh —— 阶段 3 M3.3 HwSurfaceEncoder 宿主测试（ASan/UBSan，零 NDK/FFmpeg 依赖）
#
# 直接编译 app/src/main/cpp/hw_encoder.cpp 与 hw_encoder_abi.h，验证:
#   1) 配置校验（偶数尺寸、10-bit 仅限 HEVC、码率/帧率/模式/超时边界）
#   2) 码率钳制、色域映射、profile 选择、无溢出微秒 PTS 换算
#   3) Annex-B NAL 切分（3/4 字节 start code、边界安全）、CSD 合并、参数集提取
#   4) HwOutputAssembler 全部厂商兼容路径:
#        a) INFO_OUTPUT_FORMAT_CHANGED (csd-0 + csd-1) -> IDR -> P
#        b) 拆分两次下发的 CODEC_CONFIG (SPS 与 PPS 分包)
#        c) CODEC_CONFIG | KEY_FRAME 同包携带 IDR（不得丢首帧）
#        d) 无 format change / CODEC_CONFIG 时从首帧 IDR 提取参数集兜底
#        e) PARTIAL_FRAME 3 片重组
#        f) 负值与非单调 presentationTimeUs 钳制
#        g) 回调返回 <0 错误传播
#        h) HEVC VPS/SPS/PPS 完整集合判定
#   5) HwSurfaceEncoder 与 EglWindowBridge 宿主安全烟雾测试（API<26 安全失败、幂等析构/finish）
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

cat > "$TMP/hw_encoder_test.cpp" <<'CPP'
#include <cassert>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <string>
#include <vector>

#include "hw_encoder.h"

using namespace proresforge;

static void test_config_and_helpers() {
    HwEncoderConfig cfg;
    cfg.codec = HwVideoCodec::kAvc;
    cfg.width = 1920;
    cfg.height = 1080;
    cfg.fps_num = 30000;
    cfg.fps_den = 1001;
    cfg.bitrate_bps = 12000000;
    std::string err;
    assert(hw_validate_config(cfg, err));

    // 奇数宽高拒绝
    HwEncoderConfig bad = cfg;
    bad.width = 1921;
    assert(!hw_validate_config(bad, err));

    // 10-bit 仅限 HEVC
    bad = cfg;
    bad.ten_bit = true;
    assert(!hw_validate_config(bad, err));
    bad.codec = HwVideoCodec::kHevc;
    assert(hw_validate_config(bad, err));

    // 非法码率 / 帧率 / bitrate_mode / i_frame_interval
    bad = cfg; bad.bitrate_bps = 0; assert(!hw_validate_config(bad, err));
    bad = cfg; bad.fps_den = 0; assert(!hw_validate_config(bad, err));
    bad = cfg; bad.bitrate_mode = 99; assert(!hw_validate_config(bad, err));
    bad = cfg; bad.i_frame_interval_s = -1.0f; assert(!hw_validate_config(bad, err));

    assert(std::strcmp(hw_mime_type(HwVideoCodec::kAvc), "video/avc") == 0);
    assert(std::strcmp(hw_mime_type(HwVideoCodec::kHevc), "video/hevc") == 0);
    assert(hw_clamp_bitrate_i32(10) == 100000);
    assert(hw_clamp_bitrate_i32(5000000000LL) == 200000000);
    assert(hw_profile_for_config(HwVideoCodec::kAvc, false) == kAvcProfileHigh);
    assert(hw_profile_for_config(HwVideoCodec::kAvc, true) == 0);
    assert(hw_profile_for_config(HwVideoCodec::kHevc, false) == kHevcProfileMain);
    assert(hw_profile_for_config(HwVideoCodec::kHevc, true) == kHevcProfileMain10);

    int32_t s = 0, t = 0, r = 0;
    hw_color_aspects(HwColorSpace::kBt709Sdr, s, t, r);
    assert(s == kColorStandardBt709 && t == kColorTransferSdr && r == kColorRangeLimited);
    hw_color_aspects(HwColorSpace::kBt2020Pq, s, t, r);
    assert(s == kColorStandardBt2020 && t == kColorTransferSt2084);
    hw_color_aspects(HwColorSpace::kBt2020Hlg, s, t, r);
    assert(s == kColorStandardBt2020 && t == kColorTransferHlg);
    hw_color_aspects(HwColorSpace::kBt2020Unspecified, s, t, r);
    assert(s == kColorStandardBt2020 && t == 0 && r == kColorRangeLimited);

    // 1 小时 @ 90kHz = 324,000,000 ticks；NTSC 29.97fps time_base=1001/30000
    assert(hw_pts_us_to_stream_ts(3600000000LL, 1, 90000) == 324000000LL);
    assert(hw_pts_us_to_stream_ts(1001000LL, 1001, 30000) == 30LL);
    assert(hw_pts_us_to_stream_ts(1001000000LL, 1001, 30000) == 30000LL);
    assert(hw_pts_us_to_stream_ts(33367LL, 1001, 30000) == 1LL);
    std::printf("[ok] hw config, color aspects & pts rescale\n");
}

static void test_annexb_helpers() {
    // 4B start code SPS (0x67) + 3B start code PPS (0x68) + 4B start code IDR (0x65)
    const uint8_t stream[] = {
        0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1e,
        0, 0, 1, 0x68, 0xce, 0x38,
        0, 0, 0, 1, 0x65, 0x88, 0x84, 0x21,
    };
    const auto nals = hw_split_annexb_nals(stream, sizeof(stream));
    assert(nals.size() == 3);
    assert(nals[0].start_code_len == 4 && nals[0].header == 0x67 && nals[0].payload_size == 4);
    assert(nals[1].start_code_len == 3 && nals[1].header == 0x68 && nals[1].payload_size == 3);
    assert(nals[2].start_code_len == 4 && nals[2].header == 0x65 && nals[2].payload_size == 4);

    // 参数集提取只保留 SPS+PPS 并统一 4B start code
    const auto ps = hw_extract_param_sets_annexb(HwVideoCodec::kAvc, stream, sizeof(stream));
    assert(ps.size() == (4 + 4) + (4 + 3));
    assert(ps[4] == 0x67 && ps[12] == 0x68);

    // 原始无 start code 的 csd-0 / csd-1 合并自动补 4B start code
    const uint8_t raw_sps[] = {0x67, 0x64};
    const uint8_t raw_pps[] = {0x68, 0xee};
    const auto merged = hw_merge_csd_annexb(raw_sps, sizeof(raw_sps), raw_pps, sizeof(raw_pps));
    assert(merged.size() == 12);
    assert(merged[0] == 0 && merged[3] == 1 && merged[4] == 0x67);
    assert(merged[6] == 0 && merged[9] == 1 && merged[10] == 0x68);

    // 边界：空 / 过短 / 无 start code
    assert(hw_split_annexb_nals(nullptr, 0).empty());
    const uint8_t junk[] = {1, 2, 3, 4, 5};
    assert(hw_split_annexb_nals(junk, sizeof(junk)).empty());

    // HEVC VPS (32->0x40), SPS (33->0x42), PPS (34->0x44), IDR_W_RADL (19->0x26)
    const uint8_t hevc[] = {
        0, 0, 0, 1, 0x40, 0x01,
        0, 0, 0, 1, 0x42, 0x01,
        0, 0, 0, 1, 0x44, 0x01,
        0, 0, 0, 1, 0x26, 0x01,
    };
    const auto hevc_ps = hw_extract_param_sets_annexb(HwVideoCodec::kHevc, hevc, sizeof(hevc));
    assert(hevc_ps.size() == 18); // 3 * (4 + 2)
    std::printf("[ok] annex-b split, merge & param-set extraction\n");
}

static void test_output_assembler() {
    const uint8_t sps[] = {0, 0, 0, 1, 0x67, 0x64, 0x00};
    const uint8_t pps[] = {0, 0, 0, 1, 0x68, 0xee, 0x3c};
    const uint8_t idr[] = {0, 0, 0, 1, 0x65, 0xaa, 0xbb};
    const uint8_t pfr[] = {0, 0, 0, 1, 0x41, 0xcc};

    // a) INFO_OUTPUT_FORMAT_CHANGED 正常路径
    {
        std::vector<uint8_t> got_cfg;
        std::vector<HwEncodedPacket> pkts;
        HwEncoderCallbacks cbs;
        cbs.on_config_data = [&](const std::vector<uint8_t> &c) { got_cfg = c; return 0; };
        cbs.on_packet = [&](const HwEncodedPacket &p) { pkts.push_back(p); return 0; };
        HwOutputAssembler a(HwVideoCodec::kAvc, cbs);
        assert(a.on_format_changed(sps, sizeof(sps), pps, sizeof(pps)) == 0);
        assert(a.config_sent() && got_cfg.size() == sizeof(sps) + sizeof(pps));
        assert(a.on_output_buffer(idr, sizeof(idr), 0, kBufferFlagKeyFrame) == 0);
        assert(a.on_output_buffer(pfr, sizeof(pfr), 33333, 0) == 0);
        assert(a.on_output_buffer(nullptr, 0, 0, kBufferFlagEndOfStream) == 1);
        assert(pkts.size() == 2 && pkts[0].key_frame && !pkts[1].key_frame);
        assert(a.stats().eos_seen && a.stats().keyframes_out == 1);
    }

    // b) 拆分两次下发的 CODEC_CONFIG (SPS 先，PPS 后)
    {
        int cfg_calls = 0;
        std::vector<uint8_t> got_cfg;
        HwEncoderCallbacks cbs;
        cbs.on_config_data = [&](const std::vector<uint8_t> &c) { ++cfg_calls; got_cfg = c; return 0; };
        HwOutputAssembler a(HwVideoCodec::kAvc, cbs);
        assert(a.on_output_buffer(sps, sizeof(sps), 0, kBufferFlagCodecConfig) == 0);
        assert(cfg_calls == 0); // 仅 SPS 暂不发射
        assert(a.on_output_buffer(pps, sizeof(pps), 0, kBufferFlagCodecConfig) == 0);
        assert(cfg_calls == 1 && got_cfg.size() == sizeof(sps) + sizeof(pps));
    }

    // c) CODEC_CONFIG | KEY_FRAME 同包携带 [SPS][PPS][IDR]（不丢首帧）
    {
        std::vector<uint8_t> combo;
        combo.insert(combo.end(), sps, sps + sizeof(sps));
        combo.insert(combo.end(), pps, pps + sizeof(pps));
        combo.insert(combo.end(), idr, idr + sizeof(idr));
        int cfg_calls = 0, pkt_calls = 0;
        HwEncoderCallbacks cbs;
        cbs.on_config_data = [&](const std::vector<uint8_t> &c) {
            ++cfg_calls;
            assert(c.size() == sizeof(sps) + sizeof(pps));
            return 0;
        };
        cbs.on_packet = [&](const HwEncodedPacket &p) {
            ++pkt_calls;
            assert(p.key_frame && p.data.size() == combo.size());
            return 0;
        };
        HwOutputAssembler a(HwVideoCodec::kAvc, cbs);
        assert(a.on_output_buffer(combo.data(), combo.size(), 0,
                                  kBufferFlagCodecConfig | kBufferFlagKeyFrame) == 0);
        assert(cfg_calls == 1 && pkt_calls == 1);
    }

    // d) 无 format change / CODEC_CONFIG，首帧 IDR 内嵌参数集兜底
    {
        std::vector<uint8_t> combo;
        combo.insert(combo.end(), sps, sps + sizeof(sps));
        combo.insert(combo.end(), pps, pps + sizeof(pps));
        combo.insert(combo.end(), idr, idr + sizeof(idr));
        std::vector<std::string> order;
        HwEncoderCallbacks cbs;
        cbs.on_config_data = [&](const std::vector<uint8_t> &) { order.push_back("cfg"); return 0; };
        cbs.on_packet = [&](const HwEncodedPacket &) { order.push_back("pkt"); return 0; };
        HwOutputAssembler a(HwVideoCodec::kAvc, cbs);
        assert(a.on_output_buffer(combo.data(), combo.size(), 0, kBufferFlagKeyFrame) == 0);
        assert(order.size() == 2 && order[0] == "cfg" && order[1] == "pkt");
    }

    // e) PARTIAL_FRAME 3 片重组 + 首片时间戳保留
    {
        std::vector<HwEncodedPacket> pkts;
        HwEncoderCallbacks cbs;
        cbs.on_packet = [&](const HwEncodedPacket &p) { pkts.push_back(p); return 0; };
        HwOutputAssembler a(HwVideoCodec::kAvc, cbs);
        assert(a.on_output_buffer(pfr, 3, 10000, kBufferFlagPartialFrame) == 0);
        assert(a.on_output_buffer(pfr + 3, 2, 10001, kBufferFlagPartialFrame) == 0);
        assert(a.on_output_buffer(pfr + 5, 1, 10002, 0) == 0);
        assert(pkts.size() == 1 && pkts[0].pts_us == 10000);
        assert(pkts[0].data.size() == sizeof(pfr));
        assert(a.stats().partial_chunks == 2);
    }

    // e2) PARTIAL_FRAME 同包带 END_OF_STREAM：不得漏报 EOS 或丢末帧
    {
        std::vector<HwEncodedPacket> pkts;
        HwEncoderCallbacks cbs;
        cbs.on_packet = [&](const HwEncodedPacket &p) { pkts.push_back(p); return 0; };
        HwOutputAssembler a(HwVideoCodec::kAvc, cbs);
        assert(a.on_output_buffer(pfr, 3, 20000, kBufferFlagPartialFrame) == 0);
        assert(a.on_output_buffer(pfr + 3, 3, 20001, kBufferFlagPartialFrame | kBufferFlagEndOfStream) == 1);
        assert(a.stats().eos_seen && pkts.size() == 1 && pkts[0].pts_us == 20000);
        assert(pkts[0].data.size() == sizeof(pfr));
    }

    // e3) PARTIAL_FRAME 后接空 EOS 包：冲刷挂起分片而非静默丢帧
    {
        std::vector<HwEncodedPacket> pkts;
        HwEncoderCallbacks cbs;
        cbs.on_packet = [&](const HwEncodedPacket &p) { pkts.push_back(p); return 0; };
        HwOutputAssembler a(HwVideoCodec::kAvc, cbs);
        assert(a.on_output_buffer(pfr, 4, 30000, kBufferFlagPartialFrame) == 0);
        assert(a.on_output_buffer(nullptr, 0, 0, kBufferFlagEndOfStream) == 1);
        assert(a.stats().eos_seen && pkts.size() == 1 && pkts[0].pts_us == 30000);
        assert(pkts[0].data.size() == 4);
    }

    // f) 负值与非单调 PTS 钳制
    {
        std::vector<int64_t> pts;
        HwEncoderCallbacks cbs;
        cbs.on_packet = [&](const HwEncodedPacket &p) { pts.push_back(p.pts_us); return 0; };
        HwOutputAssembler a(HwVideoCodec::kAvc, cbs);
        assert(a.on_output_buffer(pfr, sizeof(pfr), -500, 0) == 0);
        assert(a.on_output_buffer(pfr, sizeof(pfr), 0, 0) == 0);
        assert(a.on_output_buffer(pfr, sizeof(pfr), 0, 0) == 0);
        assert(a.on_output_buffer(pfr, sizeof(pfr), 50000, 0) == 0);
        assert(pts[0] == 0 && pts[1] == 1 && pts[2] == 2 && pts[3] == 50000);
        assert(a.stats().pts_clamped == 3);
    }

    // g) 回调错误传播
    {
        HwEncoderCallbacks cbs;
        cbs.on_packet = [&](const HwEncodedPacket &) { return -5; };
        HwOutputAssembler a(HwVideoCodec::kAvc, cbs);
        assert(a.on_output_buffer(pfr, sizeof(pfr), 0, 0) == -5);
        assert(a.stats().failed && !a.stats().drain_error.empty());
    }

    // h) HEVC VPS/SPS/PPS 分包完整判定
    {
        const uint8_t vps[] = {0, 0, 0, 1, 0x40, 0x01};
        const uint8_t hsps[] = {0, 0, 0, 1, 0x42, 0x01};
        const uint8_t hpps[] = {0, 0, 0, 1, 0x44, 0x01};
        int cfg_calls = 0;
        HwEncoderCallbacks cbs;
        cbs.on_config_data = [&](const std::vector<uint8_t> &c) { ++cfg_calls; assert(c.size() == 18); return 0; };
        HwOutputAssembler a(HwVideoCodec::kHevc, cbs);
        assert(a.on_output_buffer(vps, sizeof(vps), 0, kBufferFlagCodecConfig) == 0 && cfg_calls == 0);
        assert(a.on_output_buffer(hsps, sizeof(hsps), 0, kBufferFlagCodecConfig) == 0 && cfg_calls == 0);
        assert(a.on_output_buffer(hpps, sizeof(hpps), 0, kBufferFlagCodecConfig) == 0 && cfg_calls == 1);
    }

    std::printf("[ok] HwOutputAssembler (8 vendor edge-case scenarios)\n");
}

static void test_host_smoke() {
    HwSurfaceEncoder enc;
    HwEncoderConfig cfg;
    cfg.codec = HwVideoCodec::kAvc;
    cfg.width = 1920;
    cfg.height = 1080;
    cfg.fps_num = 30;
    cfg.fps_den = 1;
    cfg.bitrate_bps = 8000000;
    std::string err;
    assert(!enc.start(cfg, HwEncoderCallbacks{}, err));
    assert(!err.empty());
    assert(!enc.running());
    assert(enc.input_window() == nullptr);
    assert(enc.finish(false, err));
    assert(enc.finish(true, err)); // 幂等

    EglWindowBridge egl;
    assert(!egl.attach(nullptr, false, err));
    assert(!egl.attached());
    egl.release();
    egl.release(); // 幂等
    std::printf("[ok] HwSurfaceEncoder / EglWindowBridge host smoke: %s\n", err.c_str());
}

int main() {
    test_config_and_helpers();
    test_annexb_helpers();
    test_output_assembler();
    test_host_smoke();
    return 0;
}
CPP

CXX="${CXX:-g++}"
CXXFLAGS=(-std=c++17 -O1 -g -Wall -Wextra -Werror -pthread -I"$ROOT/app/src/main/cpp")
SRCS=("$ROOT/app/src/main/cpp/hw_encoder.cpp" "$TMP/hw_encoder_test.cpp")
if "$CXX" "${CXXFLAGS[@]}" -fsanitize=address,undefined "${SRCS[@]}" -ldl -o "$TMP/hw_enc_test_san" 2>/dev/null; then
    "$TMP/hw_enc_test_san"
elif [[ "${PRF_REQUIRE_SANITIZERS:-0}" == "1" ]]; then
    echo "[error] ASan/UBSan build failed and PRF_REQUIRE_SANITIZERS=1" >&2
    exit 1
else
    echo "[warn] ASan/UBSan unavailable; running uninstrumented host binary" >&2
    "$CXX" "${CXXFLAGS[@]}" "${SRCS[@]}" -ldl -o "$TMP/hw_enc_test"
    "$TMP/hw_enc_test"
fi
