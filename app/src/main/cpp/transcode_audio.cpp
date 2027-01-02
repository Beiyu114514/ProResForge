// transcode_audio.cpp —— 由 transcode.cpp 按职责拆出的编译单元(内部声明见 transcode_internal.h)

#include "transcode_internal.h"

namespace proresforge {

void extra_audio_track_free(ExtraAudioTrack &t)
{
    if (t.bsf) { av_bsf_free(&t.bsf); t.bsf = nullptr; }
    if (t.ap.dec) { avcodec_free_context(&t.ap.dec); t.ap.dec = nullptr; }
    if (t.ap.enc) { avcodec_free_context(&t.ap.enc); t.ap.enc = nullptr; }
    if (t.ap.swr) { swr_free(&t.ap.swr); t.ap.swr = nullptr; }
    if (t.ap.fin) { av_frame_free(&t.ap.fin); t.ap.fin = nullptr; }
    if (t.ap.fout) { av_frame_free(&t.ap.fout); t.ap.fout = nullptr; }
    if (t.ap.ffilt) { av_frame_free(&t.ap.ffilt); t.ap.ffilt = nullptr; }
    if (t.ap.afg) { avfilter_graph_free(&t.ap.afg); t.ap.afg = nullptr; }
    if (t.ap.afifo) { av_audio_fifo_free(t.ap.afifo); t.ap.afifo = nullptr; }
    if (t.ap.pkt) { av_packet_free(&t.ap.pkt); t.ap.pkt = nullptr; }
}


int aac_init_audio_filter(APipe *a, const std::string &af_descr)
{
    if (af_descr.empty() || !a->dec || !a->enc) return 0;
    const AVFilter *abuf = avfilter_get_by_name("abuffer");
    const AVFilter *asnk = avfilter_get_by_name("abuffersink");
    if (!abuf || !asnk) return AVERROR_FILTER_NOT_FOUND;

    a->afg = avfilter_graph_alloc();
    a->ffilt = av_frame_alloc();
    if (!a->afg || !a->ffilt) return AVERROR(ENOMEM);

    char ch_buf[64] = {0};
    if (a->dec->ch_layout.order == AV_CHANNEL_ORDER_UNSPEC) {
        AVChannelLayout def_layout;
        av_channel_layout_default(&def_layout, std::max(1, a->dec->ch_layout.nb_channels));
        av_channel_layout_describe(&def_layout, ch_buf, sizeof(ch_buf));
        av_channel_layout_uninit(&def_layout);
    } else {
        av_channel_layout_describe(&a->dec->ch_layout, ch_buf, sizeof(ch_buf));
    }
    const char *sfmt = av_get_sample_fmt_name(a->dec->sample_fmt);
    char args[256];
    std::snprintf(args, sizeof(args),
                  "time_base=%d/%d:sample_rate=%d:sample_fmt=%s:channel_layout=%s",
                  a->ist ? a->ist->time_base.num : 1,
                  a->ist ? a->ist->time_base.den : a->dec->sample_rate,
                  a->dec->sample_rate,
                  sfmt ? sfmt : "fltp",
                  ch_buf[0] ? ch_buf : "stereo");
    int ret = avfilter_graph_create_filter(&a->afsrc, abuf, "in", args, nullptr, a->afg);
    if (ret < 0) return ret;
    ret = avfilter_graph_create_filter(&a->afsink, asnk, "out", nullptr, nullptr, a->afg);
    if (ret < 0) return ret;

    const char *out_fmt = av_get_sample_fmt_name(a->enc->sample_fmt);
    char fmt_tail[128];
    std::snprintf(fmt_tail, sizeof(fmt_tail),
                  ",aformat=sample_fmts=%s:sample_rates=%d:channel_layouts=stereo[out]",
                  out_fmt ? out_fmt : "fltp", a->enc->sample_rate);
    const std::string tail = "[in]" + af_descr + fmt_tail;

    AVFilterInOut *outputs = avfilter_inout_alloc();
    AVFilterInOut *inputs = avfilter_inout_alloc();
    if (!outputs || !inputs) {
        avfilter_inout_free(&outputs);
        avfilter_inout_free(&inputs);
        return AVERROR(ENOMEM);
    }
    outputs->name = av_strdup("in");
    outputs->filter_ctx = a->afsrc;
    outputs->pad_idx = 0;
    outputs->next = nullptr;
    inputs->name = av_strdup("out");
    inputs->filter_ctx = a->afsink;
    inputs->pad_idx = 0;
    inputs->next = nullptr;
    ret = avfilter_graph_parse_ptr(a->afg, tail.c_str(), &inputs, &outputs, nullptr);
    avfilter_inout_free(&inputs);
    avfilter_inout_free(&outputs);
    if (ret < 0) return ret;
    return avfilter_graph_config(a->afg, nullptr);
}

// 从 fifo 取样本喂编码器并写出包;allow_partial=true 仅用于结尾最后一帧
// (AAC 除最后一帧外必须恰好 frame_size 个样本,否则编码器报 EINVAL)
int aac_emit_fifo(APipe *a, bool allow_partial)
{
    const int frame_size = a->enc->frame_size > 0 ? a->enc->frame_size : 1024;
    while (true) {
        const int have = av_audio_fifo_size(a->afifo);
        int take = 0;
        if (have >= frame_size) take = frame_size;
        else if (allow_partial) take = have;
        if (take <= 0) break;

        AVFrame *fout = a->fout;
        av_frame_unref(fout);
        fout->format = a->enc->sample_fmt;
        fout->ch_layout = a->enc->ch_layout;
        fout->sample_rate = a->enc->sample_rate;
        fout->nb_samples = take;
        int ret = av_frame_get_buffer(fout, 0);
        if (ret < 0) return ret;
        if (av_audio_fifo_read(a->afifo, (void **)fout->data, take) < take)
            return AVERROR(EINVAL);
        fout->pts = a->last_out_pts;
        a->last_out_pts += take;
        int send_err = 0;
        // 音频重采样发射沿用 enc_send_retry 的有限次 EAGAIN 排空;取消已在包边界检查,
        // 这里传 nullptr 保持 aac_emit_fifo/pump_audio_dec 返回契约严格为 0 或 <0(AVERROR)。
        switch (enc_send_retry(a->enc, a->oc, a->ost, fout, a->pkt, nullptr, &send_err)) {
        case kPumpOk: break;
        case kPumpCancel: return AVERROR_EXIT;
        case kPumpEof: return AVERROR_EOF;
        case kPumpSendErr:
        case kPumpRecvErr:
        case kPumpWriteErr:
        case kPumpStall: return send_err;
        }
        ret = enc_drain_write(a->enc, a->oc, a->ost, a->pkt, nullptr, nullptr);
        if (ret < 0 && ret != AVERROR(EAGAIN)) return ret;
    }
    return 0;
}

// 解码出一帧:重采样进 fifo,攒满整帧就喂编码器
int aac_encode_frame(APipe *a, AVFrame *f)
{
    int out_samples = (int)av_rescale_rnd(swr_get_delay(a->swr, a->dec->sample_rate) +
                                              f->nb_samples,
                                          a->enc->sample_rate, a->dec->sample_rate, AV_ROUND_UP);
    if (out_samples > 0) {
        if (av_audio_fifo_space(a->afifo) < out_samples) {
            // realloc 只扩 fifo 缓冲,真失败会在紧随的 av_audio_fifo_write 上暴露
            // (返回 <0 的日志),这里留个 warning 便于定位(旧代码裸调,warn_unused_result)。
            if (av_audio_fifo_realloc(a->afifo, av_audio_fifo_size(a->afifo) + out_samples) < 0)
                av_log(nullptr, AV_LOG_WARNING, "transcode: audio fifo realloc(%d) failed\n", out_samples);
        }
        av_frame_unref(a->fout);
        a->fout->format = a->enc->sample_fmt;
        a->fout->ch_layout = a->enc->ch_layout;
        a->fout->sample_rate = a->enc->sample_rate;
        a->fout->nb_samples = out_samples;
        int ret = av_frame_get_buffer(a->fout, 0);
        if (ret < 0) return ret;
        ret = swr_convert(a->swr, a->fout->data, out_samples,
                          (const uint8_t **)f->data, f->nb_samples);
        if (ret < 0) return ret;
        if (ret > 0) {
            if (!a->pts_init) {
                // 输出 pts 用样本计数(起点取首帧 pts),避免逐帧 rescale 漂移
                a->last_out_pts = (f->pts != AV_NOPTS_VALUE)
                                      ? av_rescale_q(f->pts, a->ist->time_base, a->enc->time_base)
                                      : 0;
                a->pts_init = true;
            }
            int w = av_audio_fifo_write(a->afifo, (void **)a->fout->data, ret);
            // 返回值之前没人看:写入不足/失败会让这几毫秒样本凭空消失(尾部静默丢数据)
            if (w < ret) return w < 0 ? w : AVERROR(EINVAL);
        }
    }
    return aac_emit_fifo(a, false);
}

// swr 内部残样冲进 fifo(EOF 时调用一次)
int aac_flush_resample(APipe *a)
{
    while (true) {
        int n = (int)swr_get_delay(a->swr, a->enc->sample_rate) + 16;
        if (av_audio_fifo_space(a->afifo) < n) {
            // 同上:realloc 失败最终由 fifo_write 暴露,这里只记 warning
            if (av_audio_fifo_realloc(a->afifo, av_audio_fifo_size(a->afifo) + n) < 0)
                av_log(nullptr, AV_LOG_WARNING, "transcode: audio fifo realloc(flush %d) failed\n", n);
        }
        av_frame_unref(a->fout);
        a->fout->format = a->enc->sample_fmt;
        a->fout->ch_layout = a->enc->ch_layout;
        a->fout->sample_rate = a->enc->sample_rate;
        a->fout->nb_samples = n;
        int ret = av_frame_get_buffer(a->fout, 0);
        if (ret < 0) return ret;
        ret = swr_convert(a->swr, a->fout->data, n, nullptr, 0);
        if (ret < 0) return ret;
        if (ret <= 0) break;
        int w = av_audio_fifo_write(a->afifo, (void **)a->fout->data, ret);
        if (w < ret) return w < 0 ? w : AVERROR(EINVAL);
    }
    return 0;
}

int aac_drain_audio_filter(APipe *a, bool allow_partial)
{
    if (!a->afsink || !a->ffilt) return 0;
    while (true) {
        int ret = av_buffersink_get_frame(a->afsink, a->ffilt);
        if (ret == AVERROR(EAGAIN) || ret == AVERROR_EOF) break;
        if (ret < 0) return ret;
        const int n = a->ffilt->nb_samples;
        if (n > 0) {
            if (av_audio_fifo_space(a->afifo) < n) {
                if (av_audio_fifo_realloc(a->afifo, av_audio_fifo_size(a->afifo) + n) < 0)
                    av_log(nullptr, AV_LOG_WARNING, "transcode: audio fifo realloc(af %d) failed\n", n);
            }
            if (!a->pts_init) {
                a->last_out_pts = 0;
                a->pts_init = true;
            }
            const int w = av_audio_fifo_write(a->afifo, (void **)a->ffilt->data, n);
            av_frame_unref(a->ffilt);
            if (w < n) return w < 0 ? w : AVERROR(EINVAL);
        } else {
            av_frame_unref(a->ffilt);
        }
        ret = aac_emit_fifo(a, false);
        if (ret < 0) return ret;
    }
    return allow_partial ? aac_emit_fifo(a, true) : 0;
}

// 把音频解码器里缓存的帧全部重采样编码写盘
int pump_audio_dec(APipe *a)
{
    while (true) {
        int ret = avcodec_receive_frame(a->dec, a->fin);
        if (ret == AVERROR(EAGAIN)) break;
        if (ret == AVERROR_EOF) {
            if (a->afsrc) {
                av_buffersrc_add_frame_flags(a->afsrc, nullptr, 0);
                return aac_drain_audio_filter(a, true);
            }
            ret = aac_flush_resample(a);
            if (ret < 0) return ret;
            return aac_emit_fifo(a, true); // 最后一帧允许不足 frame_size
        }
        if (ret < 0) return ret;
        if (a->trim_active) {
            const AVRational utb{1, AV_TIME_BASE};
            const int64_t raw_ts = (a->fin->best_effort_timestamp != AV_NOPTS_VALUE)
                                       ? a->fin->best_effort_timestamp
                                       : a->fin->pts;
            const int64_t aus = (raw_ts != AV_NOPTS_VALUE && a->ist)
                                    ? av_rescale_q(raw_ts, a->ist->time_base, utb)
                                    : 0;
            if (aus < a->trim_start_us) {
                av_frame_unref(a->fin);
                continue;
            }
            if (a->trim_end_us > 0 && aus >= a->trim_end_us) {
                a->trim_done = true;
                av_frame_unref(a->fin);
                continue;
            }
            if (raw_ts != AV_NOPTS_VALUE && a->ist) {
                const int64_t st = av_rescale_q(a->trim_start_us, utb, a->ist->time_base);
                a->fin->pts = (raw_ts > st) ? (raw_ts - st) : 0;
            }
        }
        if (a->fin->pts == AV_NOPTS_VALUE) a->fin->pts = a->last_out_pts;
        if (a->afsrc) {
            ret = av_buffersrc_add_frame_flags(a->afsrc, a->fin, 0);
            av_frame_unref(a->fin);
            if (ret < 0) return ret;
            ret = aac_drain_audio_filter(a, false);
        } else {
            ret = aac_encode_frame(a, a->fin);
            av_frame_unref(a->fin);
        }
        if (ret != 0) return ret;
    }
    return 0;
}

} // namespace proresforge
