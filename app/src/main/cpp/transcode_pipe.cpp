// transcode_pipe.cpp —— 由 transcode.cpp 按职责拆出的编译单元(内部声明见 transcode_internal.h)

#include "transcode_internal.h"

namespace proresforge {

// sframe 里的帧 → 编码 → 写盘(内含 pts 单调化;泵控核心见 pf_encpump.h)
int encode_out(Pipe *p)
{
    AVFrame *f = p->sframe;
    // pts 兜底:last_pts 初值 AV_NOPTS_VALUE(见 Pipe 定义处)。首帧 NOPTS 退回 0,
    // 之后沿用“上一帧 + 1”;首帧 pts=0 不会再被误判成 1。
    int64_t pts = f->pts;
    if (pts == AV_NOPTS_VALUE ||
        (p->last_pts != AV_NOPTS_VALUE && pts <= p->last_pts)) {
        pts = (p->last_pts == AV_NOPTS_VALUE) ? 0 : p->last_pts + 1;
    }
    p->last_pts = pts;
    f->pts = pts;

#if defined(PRF_HAS_RUST_DNG_ENGINE) && PRF_HAS_RUST_DNG_ENGINE
    if (p->rs_prores_sess) {
        const uint8_t *rs_ptr = nullptr;
        size_t rs_len = 0;
        char rerr[256] = {0};
        const int32_t erc = prf_rs_encode_yuv_prores(
            p->rs_prores_sess, p->rs_prores_pix_fmt,
            (uint32_t)f->width, (uint32_t)f->height,
            p->rs_prores_cprim, p->rs_prores_ctrc, p->rs_prores_cspace,
            f->data[0], (size_t)f->linesize[0],
            f->data[1], (size_t)f->linesize[1],
            f->data[2], (size_t)f->linesize[2],
            &rs_ptr, &rs_len, nullptr, rerr, sizeof(rerr));
        if (erc != PRF_RS_OK || !rs_ptr || rs_len == 0) {
            av_log(nullptr, AV_LOG_ERROR,
                   "transcode: Rust video->ProRes encode failed (rc=%d): %s\n",
                   erc, rerr[0] ? rerr : "unknown");
            return AVERROR(EINVAL);
        }
        av_packet_unref(p->pkt);
        int ret = av_new_packet(p->pkt, (int)rs_len);
        if (ret < 0) return ret;
        std::memcpy(p->pkt->data, rs_ptr, rs_len);
        p->pkt->stream_index = p->vost->index;
        p->pkt->flags = AV_PKT_FLAG_KEY;
        p->pkt->pts = av_rescale_q(pts, p->enc_tb, p->vost->time_base);
        p->pkt->dts = p->pkt->pts;
        p->pkt->duration = av_rescale_q(1, p->enc_tb, p->vost->time_base);
        ret = av_interleaved_write_frame(p->oc, p->pkt);
        av_packet_unref(p->pkt);
        if (ret < 0) {
            av_log(nullptr, AV_LOG_ERROR,
                   "transcode: video mux write failed ret=%d (%s)\n", ret, err_str(ret));
        }
        return ret;
    }
#endif

    f->time_base = p->enc->time_base;

    const char *codec_name = (p->enc->codec && p->enc->codec->name)
                                 ? p->enc->codec->name : "unknown";
    const char *pix_name = av_get_pix_fmt_name(p->enc->pix_fmt);
    auto log_encode_error = [&](const char *stage, int error) {
        if (error != AVERROR(EAGAIN) && error != AVERROR_EOF) {
            av_log(nullptr, AV_LOG_ERROR,
                   "transcode: video encode %s failed codec=%s pix_fmt=%s size=%dx%d "
                   "pts=%lld ret=%d (%s)\n",
                   stage, codec_name, pix_name ? pix_name : "unknown", p->enc->width,
                   p->enc->height, (long long)pts, error, err_str(error));
        }
        return error;
    };

    // R12-3:send 被拒不再一轮判死 —— 与收尾 flush 同一套零进展上限(不变量见
    // enc_send_retry 注释):每轮 drain,有产出即收,连续超 kFlushStallLimit 轮
    // 零进展才以真实负错误失败。硬件编码器编码中段「输入缓冲全满 + 输出未就绪」
    // 的瞬态由此吸收,健康文件不再中途报错。
    int err = 0;
    switch (enc_send_retry(p->enc, p->oc, p->vost, f, p->pkt, nullptr, &err)) {
    case kPumpOk: break;
    case kPumpEof: return AVERROR_EOF;
    case kPumpSendErr: return log_encode_error("send_frame", err);
    case kPumpRecvErr: return log_encode_error("receive-after-send-eagain", err);
    case kPumpWriteErr:
        av_log(nullptr, AV_LOG_ERROR,
               "transcode: video mux write failed ret=%d (%s)\n", err, err_str(err));
        return err;
    case kPumpStall: return err; // AVERROR(EAGAIN):log_encode_error 对其静默
    case kPumpCancel: break;     // cancel_check=false 不可达;按可继续处理
    }

    bool wr_failed = false;
    int ret = enc_drain_write(p->enc, p->oc, p->vost, p->pkt, nullptr, &wr_failed);
    if (ret == AVERROR(EAGAIN)) return 0;
    if (ret == AVERROR_EOF) return ret;
    if (ret < 0) {
        if (!wr_failed) return log_encode_error("receive_packet", ret);
        av_log(nullptr, AV_LOG_ERROR,
               "transcode: video mux write failed ret=%d (%s)\n", ret, err_str(ret));
        return ret;
    }
    return 0;
}

// filtergraph 能出多少帧就编码写多少
int drain_graph(Pipe *p)
{
    while (true) {
        int ret = av_buffersink_get_frame(p->fsink, p->sframe);
        if (ret == AVERROR(EAGAIN)) break;
        if (ret == AVERROR_EOF) break;
        if (ret < 0) return ret;

        // 进度:优先按帧 pts 与总时长比,退回按已处理帧数比。
        // 必须用 pts——滤镜图只重定时 pts;best_effort_timestamp 仍是输入侧时基,
        // 按 sink_tb 换算会算出天文数字,进度直接顶到 100%。
        double pct = -1.0;
        int64_t t = p->sframe->pts;
        if (t != AV_NOPTS_VALUE && p->duration_us > 0) {
            int64_t us = av_rescale_q(t, p->sink_tb, (AVRational){1, AV_TIME_BASE});
            if (us >= 0) pct = 100.0 * (double)us / (double)p->duration_us;
        }
        if (pct < 0.0 && p->total > 0) {
            pct = 100.0 * (double)p->frames / (double)p->total;
        }
        if (pct < 0.0) pct = 0.0;
        if (pct > 100.0) pct = 100.0;

        if (p->tonemap_active && p->src_hdr_trc != HdrTransferRef::kNone) {
            ret = av_frame_make_writable(p->sframe);
            if (ret < 0) {
                av_frame_unref(p->sframe);
                return ret;
            }
            pf_apply_tonemap_hable_frame(p->sframe, p->src_hdr_trc);
        }

#if defined(PRF_HAS_RUST_DNG_ENGINE) && PRF_HAS_RUST_DNG_ENGINE
        if (p->rs_lut) {
            ret = av_frame_make_writable(p->sframe);
            if (ret < 0) {
                av_frame_unref(p->sframe);
                return ret;
            }
            const int32_t fcs = (p->sframe->colorspace != AVCOL_SPC_UNSPECIFIED)
                                    ? resolve_rs_color_space(p->sframe->colorspace)
                                    : p->rs_lut_default_cs;
            const int32_t ffull = (p->sframe->color_range == AVCOL_RANGE_JPEG ||
                                   p->sframe->format == AV_PIX_FMT_YUVJ420P) ? 1 : 0;
            char lerr[256] = {0};
            const int32_t lrc = prf_rs_lut_apply_yuv(
                p->rs_lut, p->rs_lut_pix_fmt,
                (uint32_t)p->sframe->width, (uint32_t)p->sframe->height,
                fcs, ffull,
                p->sframe->data[0], (size_t)p->sframe->linesize[0],
                p->sframe->data[1], (size_t)p->sframe->linesize[1],
                p->sframe->data[2], (size_t)p->sframe->linesize[2],
                lerr, sizeof(lerr));
            if (lrc != PRF_RS_OK) {
                av_log(nullptr, AV_LOG_ERROR,
                       "transcode: Rust NEON video LUT failed (rc=%d): %s\n",
                       lrc, lerr[0] ? lerr : "unknown");
                av_frame_unref(p->sframe);
                return AVERROR(EINVAL);
            }
        }
#endif

        if (p->fx.active) {
            ret = av_frame_make_writable(p->sframe);
            if (ret < 0) {
                av_frame_unref(p->sframe);
                return ret;
            }
            // push_frame 已提前 p->frames++，这里减 1 与 Rust YUV 直出路径首帧索引 0 对齐
            const uint32_t fx_idx = (p->frames > 0) ? (uint32_t)(p->frames - 1) : 0u;
            pf_apply_fx_frame(p->sframe, p->fx, fx_idx);
        }

        // sink 输出的 pts 已在 sink_tb,转成编码器 time_base
        const AVRational dst_tb = p->enc ? p->enc->time_base : p->enc_tb;
        p->sframe->pts = av_rescale_q(p->sframe->pts, p->sink_tb, dst_tb);
        ret = encode_out(p);
        av_frame_unref(p->sframe);
        if (ret < 0) return ret;

        p->rep((int)(pct + 0.5), "decode", p->frames);
    }
    return 0;
}

// 一帧解码输出 → filtergraph。
// keep=true 时用 AV_BUFFERSRC_FLAG_KEEP_REF 推帧且不 unref:帧的 buffer 归调用方
// 继续持有(DNG zip 零拷贝直写槽位专用);keep=false 是常规容器路径
// (flags=0,move 之后 unref 是 no-op,仅兜底)。
int push_frame(Pipe *p, AVFrame *f, bool keep)
{
    if (f->pts == AV_NOPTS_VALUE) {
        // 源没有 pts:按帧率合成,保证单调递增
        f->pts = av_rescale_q(p->synth_pts, (AVRational){p->fps_den, p->fps_num},
                              p->fsrc->inputs[0]->time_base);
        p->synth_pts++;
    }
    int ret = av_buffersrc_add_frame_flags(p->fsrc, f,
                                           keep ? AV_BUFFERSRC_FLAG_KEEP_REF : 0);
    if (!keep) av_frame_unref(f);
    if (ret < 0) return ret;
    // 进度帧数按「已处理的源帧」计(与 totalFrames 同口径):fps 滤镜会复制/丢帧,
    // 若按输出帧计,CFR 化时会出现 119/112 这类越过总数的显示
    p->frames++;
    return drain_graph(p);
}

int push_decoded(Pipe *p)
{
    if (p->trim_active) {
        const AVRational utb{1, AV_TIME_BASE};
        const int64_t raw_ts = (p->dframe->best_effort_timestamp != AV_NOPTS_VALUE)
                                   ? p->dframe->best_effort_timestamp
                                   : p->dframe->pts;
        const int64_t frame_us = (raw_ts != AV_NOPTS_VALUE)
                                     ? av_rescale_q(raw_ts, p->src_vtb, utb)
                                     : 0;
        if (frame_us < p->trim_start_us) {
            av_frame_unref(p->dframe);
            return 0;
        }
        if (p->trim_end_us > 0 && frame_us >= p->trim_end_us) {
            p->trim_done = true;
            av_frame_unref(p->dframe);
            return 0;
        }
        if (raw_ts != AV_NOPTS_VALUE) {
            const int64_t start_ts = av_rescale_q(p->trim_start_us, utb, p->src_vtb);
            p->dframe->pts = (raw_ts > start_ts) ? (raw_ts - start_ts) : 0;
        }
    }
    return push_frame(p, p->dframe, false);
}

// 把解码器里缓存的帧全部排空
int pump_decoder(Pipe *p)
{
    while (true) {
        int ret = avcodec_receive_frame(p->dec, p->dframe);
        if (ret == AVERROR(EAGAIN)) break;
        if (ret == AVERROR_EOF) break;
        if (ret < 0) return ret;
        ret = push_decoded(p);
        if (ret < 0) return ret;
        if (p->trim_done) break;
    }
    return 0;
}

} // namespace proresforge
