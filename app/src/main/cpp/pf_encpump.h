// pf_encpump.h —— 编码器与 BSF 的 send/drain/flush 公共泵控(header-only)。
//
// 统一约束(R10-5 / R12-3):
//   * 每轮 send 返回 EAGAIN 时先 drain,写出包 = 有进展(抖动计数清零);
//   * 连续 kFlushStallLimit 轮零进展才返回 AVERROR(EAGAIN),拒绝静默卡死或截断;
//   * cancel_flag 非空时在重试/flush 边界检查取消标志,立即退出。
#ifndef PRORESFORGE_PF_ENCPUMP_H
#define PRORESFORGE_PF_ENCPUMP_H

#include <atomic>

extern "C" {
#include <libavcodec/avcodec.h>
#include <libavcodec/bsf.h>
#include <libavformat/avformat.h>
}

namespace proresforge {

constexpr int kFlushStallLimit = 8;

enum EncPumpHow {
    kPumpOk = 0,
    kPumpEof,
    kPumpSendErr,
    kPumpRecvErr,
    kPumpWriteErr,
    kPumpStall,
    kPumpCancel,
};

enum EncFlushHow {
    kFlushOk = 0,
    kFlushCancel,
    kFlushStall,
    kFlushDrainErr,
    kFlushSendErr,
};

inline int enc_drain_write(AVCodecContext *ec, AVFormatContext *oc, AVStream *ost,
                           AVPacket *pk, bool *wrote, bool *wr_failed)
{
    if (wrote) *wrote = false;
    if (wr_failed) *wr_failed = false;
    while (true) {
        int ret = avcodec_receive_packet(ec, pk);
        if (ret == AVERROR(EAGAIN) || ret == AVERROR_EOF) return ret;
        if (ret < 0) {
            av_packet_unref(pk);
            return ret;
        }
        av_packet_rescale_ts(pk, ec->time_base, ost->time_base);
        pk->stream_index = ost->index;
        ret = av_interleaved_write_frame(oc, pk);
        av_packet_unref(pk);
        if (ret < 0) {
            if (wr_failed) *wr_failed = true;
            return ret;
        }
        if (wrote) *wrote = true;
    }
}

inline EncPumpHow enc_send_retry(AVCodecContext *ec, AVFormatContext *oc, AVStream *ost,
                                 AVFrame *send_input, AVPacket *pk,
                                 const std::atomic<bool> *cancel_flag, int *err)
{
    int stall = 0;
    while (true) {
        if (cancel_flag && cancel_flag->load(std::memory_order_relaxed)) {
            *err = 0;
            return kPumpCancel;
        }
        int ret = avcodec_send_frame(ec, send_input);
        if (ret != AVERROR(EAGAIN)) {
            if (ret < 0 && ret != AVERROR_EOF) {
                *err = ret;
                return kPumpSendErr;
            }
            return kPumpOk;
        }
        bool wrote = false, wr_failed = false;
        ret = enc_drain_write(ec, oc, ost, pk, &wrote, &wr_failed);
        if (ret == AVERROR_EOF) return kPumpEof;
        if (ret < 0 && ret != AVERROR(EAGAIN)) {
            *err = ret;
            return wr_failed ? kPumpWriteErr : kPumpRecvErr;
        }
        if (!wrote) {
            if (++stall > kFlushStallLimit) {
                *err = AVERROR(EAGAIN);
                return kPumpStall;
            }
        } else {
            stall = 0;
        }
    }
}

inline EncFlushHow flush_encoder(AVCodecContext *ec, AVFormatContext *oc, AVStream *ost,
                                 AVPacket *pk, const std::atomic<bool> *cancel_flag, int *err)
{
    EncPumpHow how = enc_send_retry(ec, oc, ost, nullptr, pk, cancel_flag, err);
    if (how == kPumpCancel) return kFlushCancel;
    if (how == kPumpSendErr) return kFlushSendErr;
    if (how == kPumpStall) return kFlushStall;
    if (how == kPumpRecvErr || how == kPumpWriteErr) return kFlushDrainErr;
    bool wr_failed = false;
    int ret = enc_drain_write(ec, oc, ost, pk, nullptr, &wr_failed);
    if (ret < 0 && ret != AVERROR(EAGAIN) && ret != AVERROR_EOF) {
        *err = ret;
        return kFlushDrainErr;
    }
    return kFlushOk;
}

inline int drain_audio_bsf(AVBSFContext *bsf, AVFormatContext *oc, AVStream *ost,
                           AVPacket *pkt, bool *wrote = nullptr)
{
    if (wrote) *wrote = false;
    while (true) {
        int ret = av_bsf_receive_packet(bsf, pkt);
        if (ret == AVERROR(EAGAIN) || ret == AVERROR_EOF) return ret;
        if (ret < 0) {
            av_packet_unref(pkt);
            return ret;
        }
        pkt->stream_index = ost->index;
        ret = av_interleaved_write_frame(oc, pkt);
        av_packet_unref(pkt);
        if (ret < 0) return ret;
        if (wrote) *wrote = true;
    }
}

/**
 * 有限次零进展重试的 BSF send + drain(带取消检查)。
 * @return 0 成功; 1 已取消; AVERROR_EOF 流已结束; <0 真实错误(含超时 AVERROR(EAGAIN))。
 */
inline int pf_bsf_send_drain(AVBSFContext *bsf, AVFormatContext *oc, AVStream *ost,
                             AVPacket *send_pkt, AVPacket *out_pkt,
                             const std::atomic<bool> *cancel_flag)
{
    int stall = 0;
    while (true) {
        if (cancel_flag && cancel_flag->load(std::memory_order_relaxed)) return 1;
        int ret = av_bsf_send_packet(bsf, send_pkt);
        if (ret != AVERROR(EAGAIN)) {
            if (ret == AVERROR_EOF && send_pkt != nullptr) return AVERROR_EOF;
            if (ret < 0 && ret != AVERROR_EOF) return ret;
            break;
        }
        bool wrote = false;
        const int dr = drain_audio_bsf(bsf, oc, ost, out_pkt, &wrote);
        if (dr == AVERROR_EOF) return AVERROR_EOF;
        if (dr < 0 && dr != AVERROR(EAGAIN)) return dr;
        if (!wrote) {
            if (++stall > kFlushStallLimit) return AVERROR(EAGAIN);
        } else {
            stall = 0;
        }
    }
    const int dr = drain_audio_bsf(bsf, oc, ost, out_pkt, nullptr);
    return (dr == AVERROR(EAGAIN) || dr == AVERROR_EOF) ? 0 : dr;
}

} // namespace proresforge

#endif // PRORESFORGE_PF_ENCPUMP_H
