// transcode.cpp
//
// 转码管线主体(按职责拆分后的入口与主流程;共享内部声明见 transcode_internal.h):
//   transcode.cpp            取消状态 + 小工具 + DNG 并行定参 + run_transcode 主流程
//   transcode_io.cpp         fd / 内存 AVIOContext(pread/pwrite)
//   transcode_faststart.cpp  faststart(mp4/mov):结束后把 moov box 挪到 ftyp 之后
//   transcode_encoder.cpp    编码器 fallback chain / 码率估算 / 封装兼容
//   transcode_filter.cpp     filtergraph 描述串 + HDR→SDR Hable + FilmFx
//   transcode_pipe.cpp       视频解码→滤镜→编码→写盘
//   transcode_audio.cpp      音频 copy 直通 / aac 重采样转码 / 多轨
//   transcode_raw.cpp        Rust 条带融合引擎 RAW / mcraw / ProRes / LUT 辅助
//
//   输入(fd) → 自定义 AVIO → avformat 解码 → filtergraph → 编码 → 自定义 AVIO → 输出(fd)
//
// 设计要点(与契约 INTERFACES.md 对齐):
//   * 自定义 AVIOContext 由本文件负责释放:avformat_open_input / avformat_close_input /
//     avformat_free_context 都不会关闭 CUSTOM_IO 的 pb(n6.1 源码实测);
//     buffer 的释放见 fd_io_free_avio(必须 free pb->buffer,不是留存指针)。
//   * 取消:全局 std::atomic<bool> g_cancel,主循环轮询;收到取消后立即收尾清理,
//     不写 trailer(残file由 Kotlin 删除)。
//   * 编码器按契约 fallback chain 用 avcodec_find_encoder_by_name 逐个尝试。
//   * 进度:reporter(pct, stage) 在转码线程直接回调 Kotlin(attach 后的同步调用)。

// prores_ks 帧级线程数:3(实测拐点=2,方案"从 3 或 4 中选",0=auto 禁止)。
// 需要 A/B 时用 -DPRF_PRORES_THREADS=1/2/4 覆盖。
#ifndef PRF_PRORES_THREADS
#define PRF_PRORES_THREADS 3
#endif

#include "transcode_internal.h"

namespace proresforge {

// ---------------------------------------------------------------------------
// 取消标志
// ---------------------------------------------------------------------------
std::atomic<bool> g_cancel{false};
std::mutex g_cancel_mu;
bool g_transcode_active = false;
bool g_cancel_pending = false;

bool begin_transcode()
{
    std::lock_guard<std::mutex> lk(g_cancel_mu);
    if (g_transcode_active) return false;
    // 消费 nativeRun 启动前已经到达的取消请求。任务结束时会清掉 pending,
    // 因而这里不会把上一任务的旧取消带进新任务。
    g_cancel.store(g_cancel_pending, std::memory_order_relaxed);
    g_cancel_pending = false;
    g_transcode_active = true;
    return true;
}

void end_transcode()
{
    std::lock_guard<std::mutex> lk(g_cancel_mu);
    g_transcode_active = false;
    g_cancel.store(false, std::memory_order_relaxed);
    g_cancel_pending = false;
}

void request_cancel()
{
    std::lock_guard<std::mutex> lk(g_cancel_mu);
    if (g_transcode_active) {
        g_cancel.store(true, std::memory_order_relaxed);
    } else {
        // JobBus 已将任务标成当前任务,但 nativeRun 尚未完成 JNI 参数准备时,
        // 取消先放在 pending,由 begin_transcode 消费为启动即取消。
        g_cancel_pending = true;
    }
}

// 让「未消费的 pending 取消」显式过期:
// 转码根本没起来(probe/fd 早退、nativeRun 前就被判 CANCELLED 跳过)时,残留的
// pending 会被下一次 begin_transcode 消费,把无关的新任务误判成取消。
// 只清 pending:任务已经开跑(g_transcode_active)时取消的是当前转码,不能抹。
void clear_cancel_pending()
{
    std::lock_guard<std::mutex> lk(g_cancel_mu);
    if (!g_transcode_active) g_cancel_pending = false;
}

bool is_cancelled() { return g_cancel.load(std::memory_order_relaxed); }

// R10-5:连续「零进展」轮数上限 kFlushStallLimit = 8 已收敛至 pf_encpump.h，
// 供收尾 flush、主路径 encode_out(R12-3)与 BSF 泵控共用，此处不再重复定义。

// ---------------------------------------------------------------------------
// DNG 序列 zip 的并行解码定参(dngthreads/dngdepth)
// ---------------------------------------------------------------------------
// 为什么不是「有几个核就开几个线程」:LibRaw 解一帧的内存峰值与分辨率成正比,
// 实测(4096x3072 rgb48le=72MB)VmHWM 213MB,即 ≈ rgb 字节数 × 2.95 + 16MB
// (DNG 压缩态 15.7MB + unpack raw 25MB + imgdata.image 100MB + 输出 rgb 72MB,
// 其中大部分 malloc 块 recycle 后不还给内核)。N 路并行就要 N 份,所以线程数
// 必须由内存预算反推,否则 4K DNG 序列会直接把进程推到 LMK 枪口上。
// 预算默认 1GB(= kBudget,见下):dngthreads>0 可强制指定(调参/绕过低内存机型)。
// 同时给主线程(滤镜+编码+写盘)留一个核:线程数最多 cores-1。
// 预取深度默认 2(depth=1 会退化成串行 —— 帧 i+1 的解码必须等帧 i 被取走才开始,
// 实测 433ms→424ms 没有重叠;depth=3/4 相比 2 几乎没有额外收益却多占 72MB/帧)。
// P1-1(2026-10-06)复核「默认 depth 是否随 dngthreads 联动」:host 60 帧矩阵
// (interleaved 4 reps,T=2/T=4 × d2/d3/d4)显示 d 越大墙钟与 user CPU 一致地升
// (瓶颈在 prores_ks 编码线程,不在解码 worker),且每个深度槽位 +130-160MB RSS;
// 唯二看似「d3 更快」的单次跑与受控重复方向相反,判为负载噪声,不满足 ≥10% 门槛。
// 结论:不联动,默认保持 2;spec>0 仍强制优先(语义 0=自动不变)。
// 实测明细与真机复测协议见 docs/INTERFACES.md §10.7.2。
DngParallel dng_parallel_params(int spec_threads, int spec_depth, int w, int h)
{
    DngParallel p;

    // 可用核数:Android 上优先 sched_getaffinity(它反映 cpuset/大核限制),
    // 失败再退回 sysconf,最后退回 4。
    int cores = 0;
#if defined(__ANDROID__)
    cpu_set_t set;
    if (sched_getaffinity(0, sizeof(set), &set) == 0) {
        cores = (int)CPU_COUNT(&set);
    }
#endif
    if (cores <= 0) {
        long sc = sysconf(_SC_NPROCESSORS_ONLN);
        cores = (sc > 0) ? (int)sc : 4;
    }
    if (cores < 1) cores = 1;

    // 单帧峰值预算(bytes)
    const double rgb_bytes = (double)(w > 0 ? w : 4096) * (double)(h > 0 ? h : 3072) *
                             3.0 * 2.0;
    const double peak_per_frame = rgb_bytes * 2.95 + 16.0 * 1048576.0;
    // 阶段 2:按 /proc/meminfo MemAvailable 动态推导预算(35%,夹取 [384MiB, 1.5GiB],
    // 读不到时回退 1GiB),避免低内存机 LMK 同时允许旗舰机吃满内存余量。
    p.mem_avail_bytes = read_mem_available_bytes();
    p.budget_bytes = compute_dng_mem_budget_bytes(p.mem_avail_bytes);
    const double kBudget = static_cast<double>(p.budget_bytes);

    int by_mem = (int)(kBudget / (peak_per_frame > 1.0 ? peak_per_frame : 1.0));
    if (by_mem < 1) by_mem = 1;
    if (by_mem > 4) by_mem = 4;
    if (by_mem > cores - 1) by_mem = cores - 1;   // 给编码留一个核
    if (by_mem < 1) by_mem = 1;                   // 单核设备:仍然正确,只是没并行

    p.nthreads = (spec_threads > 0) ? spec_threads : by_mem;
    if (p.nthreads > cores) p.nthreads = cores;
    if (p.nthreads < 1) p.nthreads = 1;
    if (p.nthreads > 16) p.nthreads = 16;

    p.depth = (spec_depth > 0) ? spec_depth : 2;
    if (p.depth < 2) p.depth = 2;      // 深度 1 没有重叠,等于串行
    if (p.depth > 8) p.depth = 8;
    return p;
}

// ---------------------------------------------------------------------------
// 阶段 1 统一单池帧载体(DNG zip 直写 AV_PIX_FMT_GBRP16LE AVFrame):
//   删掉 DngFrame::rgb(72 MiB) + 独立 AvFramePool(最多 3×72 MiB)双重缓冲,
//   改为把 AVFrame* 直接放进 FrameQueue<DngAvFrame> 槽位。
//   worker 直接解包进 avf(Apple Log 顺手查 128 KiB 1D 表);next() 仅做指针
//   swap(0 B 拷贝);消费端以 AV_BUFFERSRC_FLAG_KEEP_REF 借引用进滤镜图,
//   drain_graph 消费后引用计数回落 1,环回时 worker 通过 av_frame_is_writable()
//   校验后原地复用热页,仅在 fps 滤镜等临时扣帧时安全回退重新分配。
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// 小工具
// ---------------------------------------------------------------------------
const char *err_str(int errnum)
{
    static thread_local char buf[AV_ERROR_MAX_STRING_SIZE];
    av_strerror(errnum, buf, sizeof(buf));
    return buf;
}

enum AVPixelFormat parse_pix_fmt(const std::string &s)
{
    if (s.empty()) return AV_PIX_FMT_NONE;
    return av_get_pix_fmt(s.c_str());
}

int detect_rotation_deg(AVStream *st, const std::string &rotate_spec)
{
    // 显式值优先(auto 才识别 display matrix side data)
    if (!rotate_spec.empty() && rotate_spec != "auto") {
        long v = std::strtol(rotate_spec.c_str(), nullptr, 10);
        if (v < 0) v = -v;
        v = v % 360;
        switch (v) {
            case 90: return 90;
            case 180: return 180;
            case 270: return 270;
            default: return 0;
        }
    }
    if (!st) return 0;
    const int32_t *matrix =
        (const int32_t *)av_stream_get_side_data(st, AV_PKT_DATA_DISPLAYMATRIX, nullptr);
    if (!matrix && st->codecpar) {
        // 探测路径不跑 avformat_find_stream_info,_mov demuxer 把矩阵挂在
        // codecpar->coded_side_data(只有 find_stream_info 才迁到 stream side data),
        // 这里兜底读一遍,否则摄像头竖拍文件探测会报 rot=0。
        const AVPacketSideData *sd = av_packet_side_data_get(
            st->codecpar->coded_side_data, st->codecpar->nb_coded_side_data,
            AV_PKT_DATA_DISPLAYMATRIX);
        if (sd && sd->size >= 9 * sizeof(int32_t))
            matrix = (const int32_t *)sd->data;
    }
    if (!matrix) return 0;
    // 与 ffmpeg CLI autorotate 同一套算法(display matrix → 顺时针角度)
    double theta = -av_display_rotation_get(matrix);
    theta -= 360.0 * std::floor(theta / 360.0 + 0.9 / 360.0);
    if (std::fabs(theta - 90.0) < 0.01) return 90;
    if (std::fabs(theta - 180.0) < 0.01) return 180;
    if (std::fabs(theta - 270.0) < 0.01) return 270;
    return 0;
}

// ---------------------------------------------------------------------------
// 以下为文件内部实现
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// 主入口
// ---------------------------------------------------------------------------
int run_transcode(const TranscodeParams &params)
{
    const bool owns_lifecycle = begin_transcode();

    // 返回值语义:0 成功 / 1 取消 / 2 输出格式或编码器不支持 /
    // 3 输入文件损坏或无法解码 / <0 = -AVERROR
    int result = 0;
    int ret = 0;

    // fd 契约 §2:两个 fd 的所有权已从 Kotlin 移交进来,done: 标签统一 close。
    // 但 spec.parse / build_chain / 分配等任何 bad_alloc 会跳过 done: 的 close
    // (JNI 入口的 catch 只能收成返回码,无法安全补 close —— 不知道这里关没关)。
    // FdGuard 兜住异常出口:正常路径 close 后置 -1(守卫变 no-op),两者互斥。
    // 注意 out_ctx.fd 与 fd_out_owned 是同一个数字:fd_out_owned 置 -1 后
    // fd_io_write 对已关 fd 的写会返回负错误码,不会再有副作用。
    int fd_in_owned = params.fd_in;
    int fd_out_owned = params.fd_out;
    FdGuard fd_in_guard{ &fd_in_owned };
    FdGuard fd_out_guard{ &fd_out_owned };

    // 输入
    AVFormatContext *ic = nullptr;
    FdIoCtx *in_ctx = nullptr;
    AVIOContext *in_pb = nullptr;
    uint8_t *in_buf = nullptr;

    // 输出
    AVFormatContext *oc = nullptr;
    FdIoCtx out_ctx;
    out_ctx.fd = params.fd_out;
    out_ctx.pos = 0;
    out_ctx.size = 0;
    AVIOContext *out_pb = nullptr;
    uint8_t *out_buf = nullptr;
    // av_write_trailer 调用过的标记(P1-03):faststart 移动 moov 的前提就是
    // moov 已由 trailer 写入,因此只允许在「trailer 已写过(且仅此一次,
    // 绝不重复 av_write_trailer)」之后跑;成功路径与 loop_error 路径共用。
    bool trailer_written = false;
    // 阶段 2 单遍 faststart:若 muxer 接受了 moov_size 预留,trailer 会直接回填头部,
    // 不再执行 faststart_move_moov 的全文件平移 IO。
    // 注意:reserved_moov 必须在首个 goto done 之前声明,避免跨越初始化编译报错。
    bool used_reserved_moov = false;
    int64_t reserved_moov = 0;

    // 视频
    int vstream = -1;
    AVStream *v_ist = nullptr;
    AVCodecContext *dec = nullptr;
    Pipe vp;
    AVCodecContext *enc = nullptr;
    AVStream *v_ost = nullptr;
    AVPacket *pkt = nullptr;
    AVFrame *dframe = nullptr;
    AVFrame *sframe = nullptr;

    // 音频
    int astream = -1;
    AVFormatContext *audio_ic = nullptr; // 普通容器复用 ic,DNG ZIP 指向内存 WAV context
    MemIoCtx *audio_in_ctx = nullptr;
    AVIOContext *audio_in_pb = nullptr;
    uint8_t *audio_in_buf = nullptr;
    std::vector<uint8_t> dng_audio_buf;
    AVStream *a_ist = nullptr;
    AVCodecContext *adec = nullptr;
    AVCodecContext *aenc = nullptr;
    SwrContext *swr = nullptr;
    AVBSFContext *bsf = nullptr;
    AVStream *a_ost = nullptr;
    APipe ap;
    AVPacket *apkt = nullptr;
    AVPacket *zip_audio_pkt = nullptr;
    AVFrame *aframe_in = nullptr;
    AVFrame *aframe_out = nullptr;
    AVDictionary *mux_opts = nullptr;
    bool mov_muxer = false;
    bool audio_copy = false; // true = 直通;false = 不处理或 aac
    std::vector<ExtraAudioTrack> extra_tracks;
    bool audio_aac = false;
    std::string audio_mode;

    // DNG 序列 zip / MotionCam .mcraw(契约 §10/§12):不走 FFmpeg 视频 demuxer，
    // 全程由 Rust 引擎负责 ZIP64/mcraw 容器读取 + Bayer/LinearRaw 解码。
    DngZip dngzip;
    size_t raw_frame_count = 0;
    size_t raw_start_frame = 0;
    size_t raw_end_frame = 0;
    int zip_w = 0, zip_h = 0;
    bool raw_gbrp_has_lut = false;
    // init 段首帧解码产物:zip/mcraw 路径直接 seed 进 FrameQueue<DngAvFrame>(见下方主循环),
    // 非 zip/mcraw 路径保持空,零影响。
    DngAvFrame seed_frame;
    bool have_seed = false;
    std::atomic<int64_t> dng_pool_hits{0};
    std::atomic<int64_t> dng_pool_misses{0};
    DngQuality dngq = DngQuality::BALANCED;
    DngColorMode dngcm = DngColorMode::CAMERA;
    DngMap dngmap = DngMap::NONE;
    bool use_rust_prores = false;
    bool use_rust_yuv = false;
    bool use_rust_video_prores = false;
    bool use_rust_video_lut = false;
#if defined(PRF_HAS_RUST_DNG_ENGINE) && PRF_HAS_RUST_DNG_ENGINE
    PrfRsGuard rs_guard;
    PrfRsGuard raw_gbrp_guard;
    PrfRsMcrawGuard mcraw_guard;
    PrfRsLutGuard rs_lut_guard;
    PrfRsMcrawInfo mcraw_info{};
    PrfRsFrameMeta rs_meta{};
    std::vector<uint8_t> seed_rs_pkt;
    int rs_av_profile = 3;
    int32_t rs_prores_profile = PRF_RS_PRORES_HQ;
    bool rs_yuv_candidate = false;
    int32_t rs_pix_fmt = PRF_RS_PIXFMT_YUV420P;
    int32_t rs_lut_pix_fmt = PRF_RS_PIXFMT_YUV420P;
#endif

    // ---------------- spec ----------------
    proresforge::Spec spec;
    // 协议版本校验(specver,见 strspec.h):失败时不在此处 goto(会跨过后续局部变量
    // 初始化),记录 spec_ok 后在启动前的统一检查点以 result=2 拒绝。
    const bool spec_ok = spec.parse(params.spec_text);

    std::string vcodec = spec.get(SpecKeys::kVideoCodec);
    if (vcodec.empty()) vcodec = "h264";
    const Family *fam = family_of(vcodec);
    if (!fam) fam = &kFamilies[0]; // 未知 → 退回 h264
    std::vector<std::string> chain = build_chain(fam, vcodec);

    enum AVPixelFormat want_fmt = parse_pix_fmt(spec.get(SpecKeys::kPixFmt));
    // 注意第二参用 0LL/1LL:字面量 0 同时可转 long long 与 long long*,会造成重载歧义
    int out_w = (int)spec.get_i(SpecKeys::kWidth, 0LL);
    int out_h = (int)spec.get_i(SpecKeys::kHeight, 0LL);
    int fps_num = (int)spec.get_i(SpecKeys::kFpsNum, 0LL);
    int fps_den = (int)spec.get_i(SpecKeys::kFpsDen, 0LL);
    std::string rc = spec.get(SpecKeys::kRateControl);
    int crf = (int)spec.get_i(SpecKeys::kCrf, 20);
    int64_t bitrate = spec.get_l(SpecKeys::kBitrate, 0LL);
    int gop_seconds = (int)spec.get_i(SpecKeys::kGopSeconds, 0LL);
    std::string profile = spec.get(SpecKeys::kProfile);
    audio_mode = spec.get(SpecKeys::kAudio);
    if (audio_mode.empty()) audio_mode = "copy";
    int faststart = (int)spec.get_i(SpecKeys::kFastStart, 1LL);

    // Studio 剪辑与调色扩展键（trim / crop / xform / speed / grade / again）
    PfEditSpec edit;
    edit.trim = pf_parse_trim(spec.get(SpecKeys::kTrim));
    edit.crop = pf_parse_crop(spec.get(SpecKeys::kCrop));
    edit.xform = pf_parse_xform(spec.get(SpecKeys::kTransform));
    edit.speed = pf_parse_speed(spec.get(SpecKeys::kSpeed));
    edit.audio_gain = pf_parse_audio_gain(spec.get(SpecKeys::kAudioGain));
    edit.tonemap_hable = pf_parse_tonemap_hable(spec.get(SpecKeys::kTonemap));
    edit.fx = pf_parse_fx(spec.get(SpecKeys::kFx));
    const std::vector<int> req_audio_map = pf_parse_audio_map(spec.get(SpecKeys::kAudioMap));
    const std::string grade_spec = spec.get(SpecKeys::kGrade);
    const bool has_grade = !grade_spec.empty();
    const bool raw_has_geom =
        edit.crop.active || edit.xform.active || edit.fx.active ||
        (edit.speed.active && !edit.speed.conform);

    // DNG zip / MotionCam .mcraw 开关先于 avformat_open_input 判定(契约 §10.3 / §12)
    const std::string src_mode = spec.get(SpecKeys::kSource);
    const bool mcraw_no_shade = (src_mode == "mcraw_noshade");
    const bool mcraw_src = (src_mode == "mcraw") || mcraw_no_shade;
    const bool zip_src = pf_is_raw_source(src_mode);
    if (zip_src) {
        {
            long v = spec.get_l(SpecKeys::kDngQuality, 1LL);
            if (v < 0) v = 0;
            if (v > 2) v = 2;
            dngq = (DngQuality)(int)v;
        }
        {
            const std::string c = spec.get(SpecKeys::kDngColor);
            if (c == "auto") dngcm = DngColorMode::AUTO;
            else if (c == "d65") dngcm = DngColorMode::D65;
            else dngcm = DngColorMode::CAMERA;
        }
        dngmap = spec.get(SpecKeys::kDngMap) == "applelog"
                     ? DngMap::APPLE_LOG
                     : DngMap::NONE;
    }

    vp.rep.p = &params;
    if (!spec_ok) {
        av_log(nullptr, AV_LOG_ERROR,
               "transcode: spec parse failed (unsupported specver or malformed spec)\n");
        result = 2; // 参数 / 协议版本不支持(与输出格式/编码器不支持同码)
        goto done;
    }
    // nativeCancel 可以在 JNI 参数准备完成、真正打开输入之前到达。此时直接
    // 返回取消码,避免启动窗口继续创建输出头或消费首帧。
    if (is_cancelled()) {
        result = 1;
        goto done;
    }
    vp.rep(0, "init", 0);

    // ---------------- 打开输入 ----------------
    if (zip_src) {
        // DNG 序列 zip / MotionCam .mcraw(契约 §10.3):不走 FFmpeg 视频 demuxer。
        // 首帧解不开 → 当作「输入损坏/无法解码」(result=3),与 Kotlin 侧的损坏终态一致。
        std::string zerr;
        if (mcraw_src) {
#if defined(PRF_HAS_RUST_DNG_ENGINE) && PRF_HAS_RUST_DNG_ENGINE
            char merr[256] = {0};
            mcraw_guard.mc = prf_rs_mcraw_open_fd(
                params.fd_in, params.length, &mcraw_info, merr, sizeof(merr));
            if (!mcraw_guard.mc || mcraw_info.nb_frames == 0) {
                av_log(nullptr, AV_LOG_ERROR, "transcode: mcraw open failed: %s\n",
                       merr[0] ? merr : "empty mcraw");
                result = kTranscodeInvalidInput;
                goto done;
            }
            raw_frame_count = (size_t)mcraw_info.nb_frames;
            // 按 mcraw 源帧率换算 Trim 帧区间 [raw_start_frame, raw_end_frame)，零冗余解码前导帧
            raw_start_frame = 0;
            raw_end_frame = raw_frame_count;
            if (edit.trim.active) {
                const double bfps = (mcraw_info.fps_num > 0 && mcraw_info.fps_den > 0)
                    ? ((double)mcraw_info.fps_num / (double)mcraw_info.fps_den)
                    : ((fps_num > 0 && fps_den > 0) ? ((double)fps_num / (double)fps_den) : 25.0);
                long long sf = std::llround(((double)edit.trim.start_us / 1000000.0) * bfps);
                if (sf < 0) sf = 0;
                if ((size_t)sf >= raw_frame_count) sf = (long long)(raw_frame_count - 1);
                raw_start_frame = (size_t)sf;
                if (edit.trim.end_us > 0) {
                    long long ef = std::llround(((double)edit.trim.end_us / 1000000.0) * bfps);
                    if (ef <= sf) ef = sf + 1;
                    if ((size_t)ef > raw_frame_count) ef = (long long)raw_frame_count;
                    raw_end_frame = (size_t)ef;
                }
            }
            if (mcraw_read_frame_blob(mcraw_guard.mc, raw_start_frame, seed_frame.raw, zerr) != 0) {
                av_log(nullptr, AV_LOG_ERROR, "transcode: mcraw 首帧读取失败: %s\n",
                       zerr.c_str());
                result = kTranscodeInvalidInput;
                goto done;
            }
#else
            av_log(nullptr, AV_LOG_ERROR,
                   "transcode: mcraw 需要 Rust 引擎(当前构包未启用 PRF_HAS_RUST_DNG_ENGINE)\n");
            result = kTranscodeInvalidInput;
            goto done;
#endif
        } else {
            if (dngzip.open(params.fd_in, params.length, zerr) != 0) {
                av_log(nullptr, AV_LOG_ERROR, "transcode: dngzip open failed: %s\n", zerr.c_str());
                result = kTranscodeInvalidInput;
                goto done;
            }
            raw_frame_count = dngzip.frame_count();
            if (raw_frame_count == 0) {
                av_log(nullptr, AV_LOG_ERROR,
                       "transcode: dngzip 里没有 frame-NNNNN.dng 帧(不是 MotionCam 序列 zip)\n");
                result = kTranscodeInvalidInput;
                goto done;
            }
            raw_start_frame = 0;
            raw_end_frame = raw_frame_count;
            if (edit.trim.active) {
                const double bfps = (fps_num > 0 && fps_den > 0)
                    ? ((double)fps_num / (double)fps_den) : 25.0;
                long long sf = std::llround(((double)edit.trim.start_us / 1000000.0) * bfps);
                if (sf < 0) sf = 0;
                if ((size_t)sf >= raw_frame_count) sf = (long long)(raw_frame_count - 1);
                raw_start_frame = (size_t)sf;
                if (edit.trim.end_us > 0) {
                    long long ef = std::llround(((double)edit.trim.end_us / 1000000.0) * bfps);
                    if (ef <= sf) ef = sf + 1;
                    if ((size_t)ef > raw_frame_count) ef = (long long)raw_frame_count;
                    raw_end_frame = (size_t)ef;
                }
            }
            if (dngzip.read_frame(raw_start_frame, seed_frame.raw, zerr) != 0) {
                av_log(nullptr, AV_LOG_ERROR, "transcode: dngzip 首帧读取失败: %s\n", zerr.c_str());
                result = kTranscodeInvalidInput;
                goto done;
            }
        }

#if defined(PRF_HAS_RUST_DNG_ENGINE) && PRF_HAS_RUST_DNG_ENGINE
        // 优先尝试 Rust 条带融合引擎(端到端零大帧中间缓冲):
        //   * ProRes 422(Proxy/LT/Standard/HQ)与 4444:首帧完整试编并缓存 seed_rs_pkt,直出 icpf 包;
        //   * H.265/H.264/VP9 等其他编码家族:先探首帧几何与格式兼容性(rs_yuv_candidate),
        //     编码器选定 pix_fmt 后再对首帧试解 YUV(use_rust_yuv),直喂硬编/软编、跳过 filtergraph。
        // 启用裁切/旋转/翻转/非 conform 变速(raw_has_geom)时，转走 Rust 16-bit GBRP16(含完整
        // 线性 EV/WB + 一级调色 + .cube LUT) → AVFilterGraph 几何变换，保持像素级精确。
        if (!raw_has_geom) {
            const bool want_rs_prores =
                fam && fam->name && std::strcmp(fam->name, "prores") == 0 &&
                map_rust_prores_profile(profile, want_fmt, rs_prores_profile, rs_av_profile);
            int rs_req_w = 0;
            int rs_req_h = 0;
            if (out_w > 0 && out_h > 0) {
                rs_req_w = round_down_even(out_w);
                rs_req_h = round_down_even(out_h);
                if (rs_req_w < 2) rs_req_w = 2;
                if (rs_req_h < 2) rs_req_h = 2;
                if (rs_req_w > 8192) rs_req_w = 8192;
                if (rs_req_h > 8192) rs_req_h = 8192;
            }
            const std::string rs_lut = spec.get(SpecKeys::kLut);
            const double rs_lut_int = spec.get_d(SpecKeys::kLutIntensity, 1.0);
            const bool rs_use_lut = !rs_lut.empty() && rs_lut_int > 0.0;
            int rs_threads = (int)spec.get_l(SpecKeys::kDngThreads, 0LL);
            if (rs_threads < 0) rs_threads = 0;

            PrfRsConfig rs_cfg{};
            rs_cfg.out_w = (uint32_t)rs_req_w;
            rs_cfg.out_h = (uint32_t)rs_req_h;
            rs_cfg.prores_profile = want_rs_prores ? rs_prores_profile : PRF_RS_PRORES_HQ;
            rs_cfg.dng_quality = (int32_t)dngq;
            rs_cfg.dng_color = (int32_t)dngcm;
            rs_cfg.dng_map = (dngmap == DngMap::APPLE_LOG)
                                 ? PRF_RS_DNGMAP_APPLE_LOG
                                 : PRF_RS_DNGMAP_NONE;
            rs_cfg.lut_path = rs_use_lut ? rs_lut.c_str() : nullptr;
            rs_cfg.lut_intensity = rs_use_lut
                ? (float)(rs_lut_int > 1.0 ? 1.0 : (rs_lut_int < 0.0 ? 0.0 : rs_lut_int))
                : 0.0f;
            rs_cfg.threads = (uint32_t)rs_threads;
            rs_cfg.disable_lens_shading = mcraw_no_shade ? 1 : 0;

            char rs_err[256] = {0};
            rs_guard.sess = prf_rs_session_create(&rs_cfg, rs_err, sizeof(rs_err));
            if (rs_guard.sess && has_grade) {
                if (prf_rs_session_set_grade(rs_guard.sess, grade_spec.c_str(),
                                             rs_err, sizeof(rs_err)) != PRF_RS_OK) {
                    av_log(nullptr, AV_LOG_ERROR,
                           "transcode: RAW grade 参数非法: %s\n",
                           rs_err[0] ? rs_err : "invalid grade");
                    rs_guard.reset();
                    result = AVERROR(EINVAL);
                    goto done;
                }
            }
            if (rs_guard.sess) {
                if (want_rs_prores) {
                    const uint8_t *rs_pkt_ptr = nullptr;
                    size_t rs_pkt_len = 0;
                    const int32_t rc = mcraw_src
                        ? prf_rs_encode_mcraw(
                              rs_guard.sess, mcraw_guard.mc,
                              seed_frame.raw.data(), seed_frame.raw.size(),
                              &rs_pkt_ptr, &rs_pkt_len, &rs_meta, rs_err, sizeof(rs_err))
                        : prf_rs_encode_dng(
                              rs_guard.sess, seed_frame.raw.data(), seed_frame.raw.size(),
                              &rs_pkt_ptr, &rs_pkt_len, &rs_meta, rs_err, sizeof(rs_err));
                    if (rc == PRF_RS_OK && rs_pkt_ptr && rs_pkt_len > 0 &&
                        rs_meta.out_w >= 2 && rs_meta.out_h >= 2 &&
                        rs_meta.out_w <= 8192 && rs_meta.out_h <= 8192) {
                        seed_rs_pkt.assign(rs_pkt_ptr, rs_pkt_ptr + rs_pkt_len);
                        use_rust_prores = true;
                        zip_w = (int)rs_meta.out_w;
                        zip_h = (int)rs_meta.out_h;
                        seed_frame.raw.clear();
                        seed_frame.raw.shrink_to_fit();
                        av_log(nullptr, AV_LOG_INFO,
                               "transcode: Rust strip-fused %s->ProRes %s enabled "
                               "(ver=%s fourcc=%.4s profile=%d raw=%ux%u out=%ux%u map=%s pkt=%zuB)\n",
                               mcraw_src ? "MCRAW" : "DNG",
                               rs_prores_profile == PRF_RS_PRORES_4444 ? "4444" : "422",
                               prf_rs_version(), rs_meta.fourcc, rs_av_profile,
                               rs_meta.raw_w, rs_meta.raw_h, rs_meta.out_w, rs_meta.out_h,
                               dngmap == DngMap::APPLE_LOG ? "applelog" : "none",
                               seed_rs_pkt.size());
                    } else {
                        av_log(nullptr, AV_LOG_INFO,
                               "transcode: Rust %s->ProRes fallback (rc=%d: %s)\n",
                               mcraw_src ? "MCRAW" : "DNG",
                               rc, rs_err[0] ? rs_err : "unsupported");
                        rs_guard.reset();
                    }
                } else {
                    const int32_t rc = mcraw_src
                        ? prf_rs_probe_mcraw(
                              rs_guard.sess, mcraw_guard.mc,
                              seed_frame.raw.data(), seed_frame.raw.size(),
                              &rs_meta, rs_err, sizeof(rs_err))
                        : prf_rs_probe_dng(
                              rs_guard.sess, seed_frame.raw.data(), seed_frame.raw.size(),
                              &rs_meta, rs_err, sizeof(rs_err));
                    if (rc == PRF_RS_OK &&
                        rs_meta.out_w >= 2 && rs_meta.out_h >= 2 &&
                        rs_meta.out_w <= 8192 && rs_meta.out_h <= 8192) {
                        rs_yuv_candidate = true;
                        zip_w = (int)((dngq == DngQuality::FAST)
                                          ? std::max<uint32_t>(2, rs_meta.raw_w / 2)
                                          : rs_meta.raw_w);
                        zip_h = (int)((dngq == DngQuality::FAST)
                                          ? std::max<uint32_t>(2, rs_meta.raw_h / 2)
                                          : rs_meta.raw_h);
                    } else {
                        av_log(nullptr, AV_LOG_INFO,
                               "transcode: Rust %s->YUV probe fallback (rc=%d: %s)\n",
                               mcraw_src ? "MCRAW" : "DNG",
                               rc, rs_err[0] ? rs_err : "unsupported");
                        rs_guard.reset();
                    }
                }
            } else {
                av_log(nullptr, AV_LOG_INFO,
                       "transcode: Rust %s session fallback (%s)\n",
                       mcraw_src ? "MCRAW" : "DNG",
                       rs_err[0] ? rs_err : "init failed");
            }
        }
#endif

        if (!use_rust_prores
#if defined(PRF_HAS_RUST_DNG_ENGINE) && PRF_HAS_RUST_DNG_ENGINE
            && !rs_yuv_candidate
#endif
        ) {
#if defined(PRF_HAS_RUST_DNG_ENGINE) && PRF_HAS_RUST_DNG_ENGINE
            seed_frame.avf = av_frame_alloc();
            if (!seed_frame.avf) {
                result = AVERROR(ENOMEM);
                goto done;
            }
            int rs_threads = (int)spec.get_l(SpecKeys::kDngThreads, 0LL);
            if (rs_threads < 0) rs_threads = 0;
            PrfRsConfig gcfg{};
            gcfg.out_w = 0;
            gcfg.out_h = 0;
            gcfg.prores_profile = PRF_RS_PRORES_HQ;
            gcfg.dng_quality = (int32_t)dngq;
            gcfg.dng_color = (int32_t)dngcm;
            gcfg.dng_map = (dngmap == DngMap::APPLE_LOG)
                               ? PRF_RS_DNGMAP_APPLE_LOG
                               : PRF_RS_DNGMAP_NONE;
            const std::string gl_lut = spec.get(SpecKeys::kLut);
            const double gl_lut_int = spec.get_d(SpecKeys::kLutIntensity, 1.0);
            const bool gl_try_cube = !gl_lut.empty() && gl_lut_int > 0.0;
            gcfg.lut_path = gl_try_cube ? gl_lut.c_str() : nullptr;
            gcfg.lut_intensity = gl_try_cube
                ? (float)std::clamp(gl_lut_int, 0.0, 1.0)
                : 0.0f;
            gcfg.threads = (uint32_t)rs_threads;
            gcfg.disable_lens_shading = mcraw_no_shade ? 1 : 0;
            char gerr[256] = {0};
            raw_gbrp_guard.sess = prf_rs_session_create(&gcfg, gerr, sizeof(gerr));
            if (raw_gbrp_guard.sess && gl_try_cube) {
                raw_gbrp_has_lut = true;
            } else if (!raw_gbrp_guard.sess && gl_try_cube) {
                // 非 .cube（例如 .3dl）：退回无 LUT 的 Rust 会话，由 filtergraph 负责 .3dl
                gcfg.lut_path = nullptr;
                gcfg.lut_intensity = 0.0f;
                gerr[0] = '\0';
                raw_gbrp_guard.sess = prf_rs_session_create(&gcfg, gerr, sizeof(gerr));
            }
            if (raw_gbrp_guard.sess && has_grade) {
                if (prf_rs_session_set_grade(raw_gbrp_guard.sess, grade_spec.c_str(),
                                             gerr, sizeof(gerr)) != PRF_RS_OK) {
                    av_log(nullptr, AV_LOG_ERROR,
                           "transcode: RAW GBRP16 grade 参数非法: %s\n",
                           gerr[0] ? gerr : "invalid grade");
                    result = AVERROR(EINVAL);
                    goto done;
                }
            }
            const int dec_rc = !raw_gbrp_guard.sess
                ? -1
                : (mcraw_src
                       ? mcraw_decode_to_gbrp16_frame(
                             raw_gbrp_guard.sess, mcraw_guard.mc,
                             seed_frame.raw.data(), seed_frame.raw.size(),
                             dngq, seed_frame.avf, zip_w, zip_h, zerr,
                             &dng_pool_hits, &dng_pool_misses)
                       : dng_decode_to_gbrp16_frame_rs(
                             raw_gbrp_guard.sess,
                             seed_frame.raw.data(), seed_frame.raw.size(),
                             dngq, seed_frame.avf, zip_w, zip_h, zerr,
                             &dng_pool_hits, &dng_pool_misses));
            if (dec_rc != 0) {
                av_log(nullptr, AV_LOG_ERROR, "transcode: %s 首帧 GBRP16 解码失败: %s\n",
                       mcraw_src ? "mcraw" : "dngzip",
                       !zerr.empty() ? zerr.c_str() : gerr);
                zip_w = 0;
                zip_h = 0;
                result = kTranscodeInvalidInput;
                goto done;
            }
            seed_frame.w = zip_w;
            seed_frame.h = zip_h;
            have_seed = true;
#else
            av_log(nullptr, AV_LOG_ERROR,
                   "transcode: RAW 解码需要 Rust 引擎(未启用 PRF_HAS_RUST_DNG_ENGINE)\n");
            result = kTranscodeInvalidInput;
            goto done;
#endif
        }
        bool has_raw_audio = false;
        if (mcraw_src) {
#if defined(PRF_HAS_RUST_DNG_ENGINE) && PRF_HAS_RUST_DNG_ENGINE
            has_raw_audio = (mcraw_info.has_audio != 0);
#endif
        } else {
            has_raw_audio = dngzip.has_audio();
        }
        if (has_raw_audio && audio_mode != "drop") {
            std::string audio_err;
            bool audio_loaded = false;
            if (mcraw_src) {
#if defined(PRF_HAS_RUST_DNG_ENGINE) && PRF_HAS_RUST_DNG_ENGINE
                uint8_t *wav_ptr = nullptr;
                size_t wav_len = 0;
                char aerr[256] = {0};
                if (prf_rs_mcraw_read_audio_wav(mcraw_guard.mc, &wav_ptr, &wav_len,
                                                aerr, sizeof(aerr)) == PRF_RS_OK &&
                    wav_ptr && wav_len > 44) {
                    dng_audio_buf.assign(wav_ptr, wav_ptr + wav_len);
                    prf_rs_free_bytes(wav_ptr, wav_len);
                    audio_loaded = true;
                } else {
                    if (wav_ptr) prf_rs_free_bytes(wav_ptr, wav_len);
                    audio_err = aerr[0] ? aerr : "mcraw audio wav synthesis failed";
                }
#endif
            } else if (dngzip.read_audio(dng_audio_buf, audio_err) == 0) {
                audio_loaded = true;
            }
            if (!audio_loaded) {
                av_log(nullptr, AV_LOG_ERROR,
                       "transcode: %s 音频读取失败: %s\n",
                       mcraw_src ? "mcraw" : "ZIP audio.wav", audio_err.c_str());
                result = kTranscodeInvalidInput;
                goto done;
            }
            ret = mem_io_open_input(dng_audio_buf.data(), (int64_t)dng_audio_buf.size(),
                                    &audio_ic, &audio_in_ctx, &audio_in_pb, &audio_in_buf);
            if (ret < 0 || !audio_ic || avformat_find_stream_info(audio_ic, nullptr) < 0) {
                av_log(nullptr, AV_LOG_ERROR,
                       "transcode: %s 音频解析失败(ret=%d,%s)\n",
                       mcraw_src ? "mcraw" : "ZIP audio.wav", ret, err_str(ret));
                result = kTranscodeInvalidInput;
                goto done;
            }
            astream = av_find_best_stream(audio_ic, AVMEDIA_TYPE_AUDIO, -1, -1, nullptr, 0);
            if (astream < 0) {
                av_log(nullptr, AV_LOG_WARNING, "transcode: %s 没有可用音频流\n",
                       mcraw_src ? "mcraw" : "ZIP audio.wav");
                mem_io_free_input(&audio_ic, &audio_in_ctx, &audio_in_pb, &audio_in_buf);
            }
        }
    } else {
        ret = fd_io_open_input(params.fd_in, params.length, &ic, &in_ctx, &in_pb, &in_buf);
        if (ret < 0) {
            result = kTranscodeInvalidInput;
            goto done;
        }
        ret = avformat_find_stream_info(ic, nullptr);
        if (ret < 0) {
            result = kTranscodeInvalidInput;
            goto done;
        }
        vstream = av_find_best_stream(ic, AVMEDIA_TYPE_VIDEO, -1, -1, nullptr, 0);
        if (vstream < 0) {
            result = kTranscodeInvalidInput;
            goto done;
        }
        v_ist = ic->streams[vstream];
    }

    // ---------------- 输出容器 + 解码器 + 编码器 + 音频 + filtergraph ----------------
    {
        ret = avformat_alloc_output_context2(&oc, nullptr, fam->container, nullptr);
        if (ret < 0 || !oc) {
            result = ret < 0 ? ret : AVERROR(EINVAL);
            goto done;
        }
        // 2 MiB 输出缓冲:4K ProRes 单帧 3-5 MiB,相比旧 256 KiB 减少 8x SAF/fd write 系统调用
        out_pb = fd_io_new_avio(&out_ctx, 0x200000, true, &out_buf);
        if (!out_pb) {
            result = AVERROR(ENOMEM);
            goto done;
        }
        oc->pb = out_pb;
        oc->flags |= AVFMT_FLAG_CUSTOM_IO;

        // 解码器(RAW 序列分支没有 FFmpeg 视频解码器:帧由 Rust 引擎输出)
        if (!zip_src) {
            const AVCodec *dcodec = avcodec_find_decoder(v_ist->codecpar->codec_id);
            if (!dcodec) {
                result = kTranscodeInvalidInput;
                goto done;
            }
            dec = avcodec_alloc_context3(dcodec);
            if (!dec) {
                result = AVERROR(ENOMEM);
                goto done;
            }
            ret = avcodec_parameters_to_context(dec, v_ist->codecpar);
            if (ret < 0) {
                result = ret;
                goto done;
            }
            dec->thread_count = 4;
            dec->thread_type = FF_THREAD_FRAME | FF_THREAD_SLICE;
            ret = avcodec_open2(dec, dcodec, nullptr);
            if (ret < 0) {
                result = kTranscodeInvalidInput;
                goto done;
            }
            if (dec->pix_fmt == AV_PIX_FMT_NONE) {
                av_log(nullptr, AV_LOG_ERROR,
                       "transcode: input video pixel format is unknown; input may be damaged "
                       "(codec=%s size=%dx%d)\n",
                       dec->codec && dec->codec->name ? dec->codec->name : "unknown",
                       dec->width, dec->height);
                result = kTranscodeInvalidInput;
                goto done;
            }
        }

        int rotation = 0;
        int src_w = 0;
        int src_h = 0;
        if (zip_src) {
            // RAW 帧没有容器旋转信息(传感器方向由相机侧处理),src 即 Rust RAW 解码输出尺寸
            src_w = zip_w;
            src_h = zip_h;
        } else {
            rotation = detect_rotation_deg(v_ist, spec.get(SpecKeys::kRotate));
            src_w = dec->width;
            src_h = dec->height;
        }

        // 旋转/翻转/裁切后的期望显示尺寸
        const int total_rot = ((rotation + edit.xform.extra_rotate_deg) % 360 + 360) % 360;
        const int disp_w = (total_rot == 90 || total_rot == 270) ? src_h : src_w;
        const int disp_h = (total_rot == 90 || total_rot == 270) ? src_w : src_h;
        if (edit.crop.active) {
            if (!pf_compute_crop_rect(disp_w, disp_h, edit.crop,
                                      edit.crop_px_x, edit.crop_px_y,
                                      edit.crop_px_w, edit.crop_px_h)) {
                edit.crop.active = false;
            }
        }
        const int expect_w = edit.crop.active ? edit.crop_px_w : disp_w;
        const int expect_h = edit.crop.active ? edit.crop_px_h : disp_h;

        // 输出尺寸(spec 没给就取旋转+裁切后的显示尺寸)
        if (out_w <= 0 || out_h <= 0) {
            out_w = expect_w;
            out_h = expect_h;
        }
        out_w = round_down_even(out_w);
        out_h = round_down_even(out_h);
        if (out_w < 2) out_w = 2;
        if (out_h < 2) out_h = 2;
        if (out_w > 8192) out_w = 8192;
        if (out_h > 8192) out_h = 8192;

        // 帧率(zip 没有容器帧率,缺 spec 按 25fps 兜底;mcraw 优先用内嵌时间戳帧率)
        if (fps_num <= 0 || fps_den <= 0) {
            bool have = false;
            if (mcraw_src) {
#if defined(PRF_HAS_RUST_DNG_ENGINE) && PRF_HAS_RUST_DNG_ENGINE
                if (mcraw_info.fps_num > 0 && mcraw_info.fps_den > 0) {
                    fps_num = (int)mcraw_info.fps_num;
                    fps_den = (int)mcraw_info.fps_den;
                    have = true;
                }
#endif
            } else if (!zip_src) {
                if (v_ist->avg_frame_rate.num > 0 && v_ist->avg_frame_rate.den > 0) {
                    fps_num = v_ist->avg_frame_rate.num;
                    fps_den = v_ist->avg_frame_rate.den;
                    have = true;
                } else if (dec->framerate.num > 0 && dec->framerate.den > 0) {
                    fps_num = dec->framerate.num;
                    fps_den = dec->framerate.den;
                    have = true;
                }
            }
            if (!have) {
                fps_num = 25;
                fps_den = 1;
            }
        }
        // 原生帧率重映射慢放(CONFORM_FPS): 保留每一帧 RAW，直接按变速系数缩放输出帧率
        if (zip_src && edit.speed.active && edit.speed.conform &&
            std::fabs(edit.speed.factor - 1.0) > 1e-4) {
            const double target_fps = std::clamp(
                ((double)fps_num / (double)(fps_den > 0 ? fps_den : 1)) * edit.speed.factor,
                1.0, 240.0);
            const double rounded_int = std::round(target_fps);
            if (std::fabs(target_fps - rounded_int) < 0.01) {
                fps_num = (int)rounded_int;
                fps_den = 1;
            } else {
                fps_num = (int)std::llround(target_fps * 1000.0);
                fps_den = 1000;
            }
        }

        // 是否需要 scale(旋转+裁切后的期望尺寸与目标一致就不加,省一次缩放)
        bool need_scale = (out_w != expect_w || out_h != expect_h);

        // M3.4 零拷贝 Vulkan + HwSurfaceEncoder 预检与回退接缝（默认 PRF_ENABLE_GPU_ZERO_COPY=0）：
        //   * 未开启 opt-in 时不触碰 libvulkan.so / vkCreateInstance，保持现有稳定管线零开销；
        //   * 开启 opt-in 时按序校验 SPV、编码家族、.cube 3D LUT、偶数尺寸、GPU 能力与
        //     API 33+ 10-bit 约束，任一预检失败均在写出任何容器字节前安全回退 FFmpeg/CPU 管线。
        {
#if PRF_ENABLE_GPU_ZERO_COPY
            const GpuCaps &gcaps = probe_gpu_caps();
            const std::string lut_path = spec.get(SpecKeys::kLut);
            const bool is_hw_fam = fam && fam->name &&
                                   (std::strcmp(fam->name, "h264") == 0 ||
                                    std::strcmp(fam->name, "hevc") == 0);
            const bool ten_bit_req = (want_fmt == AV_PIX_FMT_YUV420P10LE ||
                                      want_fmt == AV_PIX_FMT_YUV422P10LE);
            GpuPathRequest greq;
            greq.opt_in = true;
            greq.has_spv = has_compiled_color_fused_spv();
            greq.is_h264_or_hevc = is_hw_fam;
            greq.ten_bit = ten_bit_req;
            greq.has_lut = !lut_path.empty();
            greq.lut_is_cube_3d = lut_path.empty() || hw_is_cube_lut_path(lut_path);
            greq.width = out_w;
            greq.height = out_h;

            const GpuPathDecision gd = decide_gpu_hw_path(gcaps, greq);
            if (!gd.enabled) {
                av_log(nullptr, AV_LOG_INFO,
                       "transcode: M3.4 gpu/hw fallback (%s; %s)\n",
                       gd.reason, gcaps.summary().c_str());
            } else {
                CubeLut3D cube_lut;
                const CubeLut3D *cube_ptr = nullptr;
                std::string gerr;
                bool lut_parse_ok = true;
                if (!lut_path.empty()) {
                    constexpr size_t kMaxGpuLutBytes = 16u * 1024u * 1024u;
                    FILE *lf = std::fopen(lut_path.c_str(), "rb");
                    if (!lf) {
                        gerr = "无法打开 LUT 文件";
                        lut_parse_ok = false;
                    } else {
                        std::string text;
                        char chunk[4096];
                        size_t n = 0;
                        bool size_exceeded = false;
                        while ((n = std::fread(chunk, 1, sizeof(chunk), lf)) > 0) {
                            if (n > kMaxGpuLutBytes - text.size()) {
                                size_exceeded = true;
                                break;
                            }
                            text.append(chunk, n);
                        }
                        const bool read_err = std::ferror(lf) != 0;
                        std::fclose(lf);
                        if (size_exceeded) {
                            gerr = "LUT 文件超过 16 MiB 上限";
                            lut_parse_ok = false;
                        } else if (read_err) {
                            gerr = "读取 LUT 文件失败";
                            lut_parse_ok = false;
                        } else if (!parse_cube_lut_text(text, cube_lut, gerr)) {
                            lut_parse_ok = false;
                        } else {
                            cube_ptr = &cube_lut;
                        }
                    }
                }
                if (!lut_parse_ok) {
                    av_log(nullptr, AV_LOG_WARNING,
                           "transcode: M3.4 LUT 解析拒绝 (%s), falling back to FFmpeg/CPU\n",
                           gerr.c_str());
                } else if (!try_init_vulkan_color_backend(gcaps, greq, cube_ptr, gerr)) {
                    av_log(nullptr, AV_LOG_WARNING,
                           "transcode: M3.4 Vulkan backend unavailable (%s), falling back to FFmpeg/CPU\n",
                           gerr.c_str());
                } else {
                    const HwVideoCodec hw_codec =
                        (std::strcmp(fam->name, "hevc") == 0) ? HwVideoCodec::kHevc : HwVideoCodec::kAvc;
                    int64_t src_bps = (v_ist && v_ist->codecpar) ? v_ist->codecpar->bit_rate : 0;
                    if (src_bps <= 0 && ic) src_bps = ic->bit_rate;
                    const HwColorSpace hw_cs = hw_resolve_color_space(
                        zip_src && dngmap == DngMap::APPLE_LOG,
                        spec.get(SpecKeys::kColorSpace),
                        spec.get(SpecKeys::kColorTrc));
                    const HwEncoderConfig hw_cfg = hw_build_encoder_config(
                        hw_codec, out_w, out_h, fps_num, fps_den, src_bps,
                        rc, crf, bitrate, gop_seconds, ten_bit_req, hw_cs);
                    HwSurfaceEncoder hw_enc;
                    EglWindowBridge egl_bridge;
                    std::string hw_err;
                    if (!hw_enc.start(hw_cfg, HwEncoderCallbacks{}, hw_err) ||
                        !egl_bridge.attach(hw_enc.input_window(), ten_bit_req, hw_err)) {
                        egl_bridge.release();
                        std::string ignored;
                        hw_enc.finish(/*cancel=*/true, ignored);
                        av_log(nullptr, AV_LOG_WARNING,
                               "transcode: M3.4 HwSurfaceEncoder/EGL preflight failed (%s), falling back to FFmpeg/CPU\n",
                               hw_err.c_str());
                    }
                    // M3.5 在 Vulkan Dispatch 接入后，在此处挂载 HwMuxBridge 驱动主循环。
                }
            }
#else
            av_log(nullptr, AV_LOG_DEBUG,
                   "transcode: M3.4 gpu/hw zero-copy opt-in disabled (PRF_ENABLE_GPU_ZERO_COPY=0)\n");
#endif
        }

        // 编码器(fallback chain)或 Rust Strip-Fused ProRes 422/4444 直通流配置
        enum AVPixelFormat enc_fmt = AV_PIX_FMT_NONE;
#if defined(PRF_HAS_RUST_DNG_ENGINE) && PRF_HAS_RUST_DNG_ENGINE
        if (!use_rust_prores &&
            fam && fam->name && std::strcmp(fam->name, "prores") == 0 &&
            out_w >= 2 && out_h >= 2 && out_w <= 8192 && out_h <= 8192 &&
            map_rust_prores_profile(profile, want_fmt, rs_prores_profile, rs_av_profile) &&
            (((out_w & 1) == 0) || rs_prores_profile == PRF_RS_PRORES_4444)) {
            PrfRsConfig rcfg{};
            rcfg.out_w = (uint32_t)out_w;
            rcfg.out_h = (uint32_t)out_h;
            rcfg.prores_profile = rs_prores_profile;
            rcfg.dng_quality = PRF_RS_DNGQ_BALANCED;
            rcfg.dng_color = PRF_RS_DNGCOLOR_CAMERA;
            rcfg.dng_map = PRF_RS_DNGMAP_NONE;
            rcfg.lut_path = nullptr;
            rcfg.lut_intensity = 0.0f;
            rcfg.threads = 0;
            rcfg.disable_lens_shading = 0;
            char rerr[256] = {0};
            rs_guard.sess = prf_rs_session_create(&rcfg, rerr, sizeof(rerr));
            if (rs_guard.sess) {
                use_rust_video_prores = true;
                static const uint8_t kFourccs[5][4] = {
                    {'a','p','c','o'}, {'a','p','c','s'}, {'a','p','c','n'},
                    {'a','p','c','h'}, {'a','p','4','h'}
                };
                const int idx = (rs_prores_profile >= 0 && rs_prores_profile <= 4)
                                    ? rs_prores_profile : 3;
                std::memcpy(rs_meta.fourcc, kFourccs[idx], 4);
                av_log(nullptr, AV_LOG_INFO,
                       "transcode: Rust NEON video->ProRes %s enabled "
                       "(ver=%s fourcc=%.4s profile=%d out=%dx%d)\n",
                       rs_prores_profile == PRF_RS_PRORES_4444 ? "4444" : "422",
                       prf_rs_version(), rs_meta.fourcc, rs_av_profile, out_w, out_h);
            } else {
                av_log(nullptr, AV_LOG_INFO,
                       "transcode: Rust video->ProRes fallback (%s)\n",
                       rerr[0] ? rerr : "init failed");
            }
        }
#endif
        if (use_rust_prores || use_rust_video_prores) {
#if defined(PRF_HAS_RUST_DNG_ENGINE) && PRF_HAS_RUST_DNG_ENGINE
            enc_fmt = (rs_prores_profile == PRF_RS_PRORES_4444)
                          ? AV_PIX_FMT_YUV444P10LE
                          : AV_PIX_FMT_YUV422P10LE;
            v_ost = avformat_new_stream(oc, nullptr);
            if (!v_ost) {
                result = AVERROR(ENOMEM);
                goto done;
            }
            v_ost->codecpar->codec_type = AVMEDIA_TYPE_VIDEO;
            v_ost->codecpar->codec_id = AV_CODEC_ID_PRORES;
            v_ost->codecpar->codec_tag = MKTAG(rs_meta.fourcc[0], rs_meta.fourcc[1],
                                               rs_meta.fourcc[2], rs_meta.fourcc[3]);
            v_ost->codecpar->format = enc_fmt;
            v_ost->codecpar->profile = rs_av_profile;
            v_ost->codecpar->width = out_w;
            v_ost->codecpar->height = out_h;
            v_ost->codecpar->sample_aspect_ratio = (AVRational){1, 1};
            v_ost->codecpar->color_range = AVCOL_RANGE_MPEG;
            v_ost->codecpar->field_order = AV_FIELD_PROGRESSIVE;
            v_ost->codecpar->bits_per_coded_sample = 24;
            v_ost->time_base = (AVRational){fps_den, fps_num};
            v_ost->avg_frame_rate = (AVRational){fps_num, fps_den};
            if (use_rust_video_prores && v_ist && v_ist->codecpar) {
                v_ost->codecpar->color_space = v_ist->codecpar->color_space;
                v_ost->codecpar->color_primaries = v_ist->codecpar->color_primaries;
                v_ost->codecpar->color_trc = v_ist->codecpar->color_trc;
            }
#endif
        } else {
        // 候选顺序保持契约语义：先满足请求像素格式，
        // 再允许降级到各编码器的首选格式；每个候选都必须完成 open2 才算可用。
        // MediaCodec 在部分设备上会在 open2 阶段以 EINVAL 拒绝分辨率/码率/位深，
        // 不能只按 avcodec_find_encoder 的结果认定它可用。
        std::vector<std::pair<const AVCodec *, enum AVPixelFormat>> candidates;
        auto add_candidate = [&](const AVCodec *c, enum AVPixelFormat fmt) {
            if (!c || fmt == AV_PIX_FMT_NONE) return;
            for (size_t i = 0; i < candidates.size(); i++) {
                if (candidates[i].first == c) return;
            }
            candidates.push_back({c, fmt});
        };
        if (want_fmt != AV_PIX_FMT_NONE) {
            for (size_t i = 0; i < chain.size(); i++) {
                const AVCodec *c = avcodec_find_encoder_by_name(chain[i].c_str());
                if (c && codec_supports(c, want_fmt)) add_candidate(c, want_fmt);
            }
        }
        for (size_t i = 0; i < chain.size(); i++) {
            const AVCodec *c = avcodec_find_encoder_by_name(chain[i].c_str());
            if (c) add_candidate(c, codec_best_fmt(c));
        }
        if (candidates.empty()) {
            av_log(nullptr, AV_LOG_ERROR,
                   "transcode: no output encoder available for requested codec family=%s\n",
                   fam && fam->name ? fam->name : "unknown");
            result = 2;
            goto done;
        }

        const AVCodec *ecodec = nullptr;
        std::string enc_name;
        bool is_mc = false;
        bool is_x264 = false;
        bool is_x265 = false;
        bool is_vp9 = false;
        bool is_prores = false;
        int last_open_ret = AVERROR(EINVAL);

        // 把候选参数集中到一个函数,这样 MediaCodec 预检和正式编码器使用完全相同
        // 的 width/height/pix_fmt/fps/码率选项。预检不能复用正式上下文:send_frame
        // 会改变编码器状态,必须在临时上下文上验证后再重新 open 正式上下文。
        auto configure_encoder = [&](AVCodecContext *ctx, const AVCodec *codec,
                                     enum AVPixelFormat fmt, AVDictionary **opts) {
            const std::string name = (codec && codec->name) ? codec->name : "unknown";
            const bool mc = name.find("mediacodec") != std::string::npos;
            const bool x264 = name == "libx264";
            const bool x265 = name == "libx265";
            const bool vp9 = name == "libvpx-vp9";
            const bool prores = name == "prores_ks";

            ctx->width = out_w;
            ctx->height = out_h;
            ctx->pix_fmt = fmt;
            ctx->sample_aspect_ratio = (AVRational){1, 1};
            ctx->framerate = (AVRational){fps_num, fps_den};
            ctx->time_base = (AVRational){fps_den, fps_num}; // 统一 1/fps
            // 分数帧率(如 30000/1001)必须先除以 fps_den,否则 gop_size 与码率估算会放大 ~1001 倍
            const double eff_fps = (fps_den > 0)
                                       ? (static_cast<double>(fps_num) / static_cast<double>(fps_den))
                                       : static_cast<double>(fps_num);
            const int gop_fps = std::max(1, static_cast<int>(std::llround(eff_fps)));
            // mediacodec 没有默认关键帧间隔(gop_size/fps == 0 会变成每帧关键帧),故给 2 秒
            ctx->gop_size = (gop_seconds > 0 || mc)
                                ? std::max(1, static_cast<int>(std::llround(
                                      eff_fps * static_cast<double>(gop_seconds > 0 ? gop_seconds : 2))))
                                : 0;
            ctx->max_b_frames = (x264 || x265) ? 2 : 0;

            // 码率控制(契约 §3.2)
            if (x264) {
                av_dict_set(opts, "preset", "medium", 0);
                if (!profile.empty()) av_dict_set(opts, "profile", profile.c_str(), 0);
                if (rc == "bitrate" && bitrate > 0) ctx->bit_rate = bitrate;
                else av_dict_set_int(opts, "crf", crf, 0);
            } else if (x265) {
                if (rc == "bitrate" && bitrate > 0) ctx->bit_rate = bitrate;
                else av_dict_set_int(opts, "crf", crf, 0);
                if (!profile.empty()) av_dict_set(opts, "profile", profile.c_str(), 0);
                else if (pix_depth(fmt) >= 10) av_dict_set(opts, "profile", "main10", 0);
                av_dict_set(opts, "log-level", "error", 0);
            } else if (vp9) {
                int cq = crf;
                if (cq < 0) cq = 0;
                if (cq > 63) cq = 63;
                if (rc == "bitrate" && bitrate > 0) {
                    ctx->bit_rate = bitrate;
                    av_dict_set_int(opts, "b", bitrate, 0);
                } else {
                    // FFmpeg libvpxenc.c constant-quality mode requires bit_rate=0 + crf=<0..63>
                    // ("cq-level" is not a libvpx-vp9 AVOption and was silently ignored).
                    ctx->bit_rate = 0;
                    av_dict_set_int(opts, "crf", cq, 0);
                }
                av_dict_set(opts, "deadline", "good", 0);
                av_dict_set(opts, "cpu-used", "5", 0);
                av_dict_set(opts, "row-mt", "1", 0);
                // Tile columns are required so row-mt=1 scales across threads on 2K/4K.
                const int tile_cols = (out_w >= 2048) ? 2 : (out_w >= 1024 ? 1 : 0);
                av_dict_set_int(opts, "tile-columns", tile_cols, 0);
                const long ncpu = sysconf(_SC_NPROCESSORS_ONLN);
                ctx->thread_count = (int)std::clamp<long>(ncpu > 0 ? ncpu : 4, 2, 6);
            } else if (prores) {
                const char *p = "hq"; // 422 HQ
                if (!profile.empty()) p = profile.c_str();
                else if (fmt == AV_PIX_FMT_YUV444P10 || fmt == AV_PIX_FMT_YUVA444P10) p = "4444";
                av_opt_set(ctx->priv_data, "profile", p, 0);
#if defined(PRF_PRORES_THREADS) && PRF_PRORES_THREADS > 1
                ctx->thread_count = PRF_PRORES_THREADS;
                ctx->thread_type  = FF_THREAD_FRAME;
#endif
            } else if (mc) {
                int64_t src_bps = (v_ist && v_ist->codecpar) ? v_ist->codecpar->bit_rate : 0;
                if (src_bps <= 0 && ic) src_bps = ic->bit_rate;
                const int64_t bps = (rc == "bitrate" && bitrate > 0)
                                        ? bitrate
                                        : estimate_mc_bitrate(src_bps, crf, out_w, out_h, gop_fps);
                ctx->bit_rate = bps;
                if (av_opt_set_int(ctx->priv_data, "bitrate_mode", 1, 0) < 0) {
                    av_log(nullptr, AV_LOG_WARNING,
                           "transcode: bitrate_mode set failed for %s\n", name.c_str());
                }
            } else if (rc == "bitrate" && bitrate > 0) {
                ctx->bit_rate = bitrate;
            }
        };

        bool preflight_fatal = false;
        auto preflight_mediacodec = [&](const AVCodec *codec, enum AVPixelFormat fmt) -> int {
            const char *name = (codec && codec->name) ? codec->name : "unknown";
            const char *pf = av_get_pix_fmt_name(fmt);
            AVCodecContext *probe = avcodec_alloc_context3(codec);
            if (!probe) {
                preflight_fatal = true;
                return AVERROR(ENOMEM);
            }

            auto fail_probe = [&](const char *stage, int error, AVFrame *frame, AVPacket *packet) -> int {
                av_log(nullptr, AV_LOG_ERROR,
                       "transcode: video encoder preflight failed codec=%s pix_fmt=%s "
                       "size=%dx%d fps=%d/%d stage=%s ret=%d (%s)\n",
                       name, pf ? pf : "unknown", out_w, out_h, fps_num, fps_den,
                       stage, error, err_str(error));
                av_packet_free(&packet);
                av_frame_free(&frame);
                avcodec_free_context(&probe);
                return error;
            };

            AVDictionary *probe_opts = nullptr;
            configure_encoder(probe, codec, fmt, &probe_opts);
            int probe_ret = avcodec_open2(probe, codec, &probe_opts);
            av_dict_free(&probe_opts);
            if (probe_ret < 0)
                return fail_probe("open", probe_ret, nullptr, nullptr);

            AVFrame *frame = av_frame_alloc();
            AVPacket *packet = av_packet_alloc();
            if (!frame || !packet) {
                preflight_fatal = true;
                return fail_probe("alloc", AVERROR(ENOMEM), frame, packet);
            }
            frame->format = fmt;
            frame->width = out_w;
            frame->height = out_h;
            frame->pts = 0;
            probe_ret = av_frame_get_buffer(frame, 32);
            if (probe_ret < 0) {
                if (probe_ret == AVERROR(ENOMEM)) preflight_fatal = true;
                return fail_probe("frame-buffer", probe_ret, frame, packet);
            }

            auto drain_probe = [&]() -> int {
                while (true) {
                    int r = avcodec_receive_packet(probe, packet);
                    if (r == AVERROR(EAGAIN) || r == AVERROR_EOF) return 0;
                    if (r < 0) return r;
                    av_packet_unref(packet);
                }
            };

            // 空白但尺寸/格式正确的帧足以触发 MediaCodec 的输入协商;临时上下文
            // 只用于探测,绝不把这一个测试包写入输出文件。
            probe_ret = avcodec_send_frame(probe, frame);
            if (probe_ret == AVERROR(EAGAIN)) {
                int r = drain_probe();
                if (r < 0) return fail_probe("receive-after-send-eagain", r, frame, packet);
                probe_ret = avcodec_send_frame(probe, frame);
            }
            if (probe_ret < 0 && probe_ret != AVERROR(EAGAIN) && probe_ret != AVERROR_EOF)
                return fail_probe("send-frame", probe_ret, frame, packet);
            if (probe_ret == 0) {
                int r = drain_probe();
                if (r < 0) return fail_probe("receive-packet", r, frame, packet);
            }

            av_log(nullptr, AV_LOG_INFO,
                   "transcode: video encoder preflight ok codec=%s pix_fmt=%s size=%dx%d fps=%d/%d\n",
                   name, pf ? pf : "unknown", out_w, out_h, fps_num, fps_den);
            av_packet_free(&packet);
            av_frame_free(&frame);
            avcodec_free_context(&probe);
            return 0;
        };

        for (size_t candidate_i = 0; candidate_i < candidates.size(); candidate_i++) {
            const AVCodec *candidate_codec = candidates[candidate_i].first;
            const enum AVPixelFormat candidate_fmt = candidates[candidate_i].second;
            const char *candidate_pf = av_get_pix_fmt_name(candidate_fmt);
            enc = avcodec_alloc_context3(candidate_codec);
            if (!enc) {
                result = AVERROR(ENOMEM);
                goto done;
            }
            enc_fmt = candidate_fmt;
            enc_name = candidate_codec->name ? candidate_codec->name : "unknown";
            is_mc = enc_name.find("mediacodec") != std::string::npos;
            is_x264 = enc_name == "libx264";
            is_x265 = enc_name == "libx265";
            is_vp9 = enc_name == "libvpx-vp9";
            is_prores = enc_name == "prores_ks";

            AVDictionary *enc_opts = nullptr;
            configure_encoder(enc, candidate_codec, candidate_fmt, &enc_opts);
            if (is_mc) {
                ret = preflight_mediacodec(candidate_codec, candidate_fmt);
                if (ret < 0) {
                    av_dict_free(&enc_opts);
                    last_open_ret = ret;
                    av_log(nullptr, AV_LOG_WARNING,
                           "transcode: video encoder preflight rejected codec=%s pix_fmt=%s "
                           "ret=%d (%s)%s\n",
                           enc_name.c_str(), candidate_pf ? candidate_pf : "unknown", ret,
                           err_str(ret), candidate_i + 1 < candidates.size()
                           ? "; trying fallback" : "; no fallback available");
                    avcodec_free_context(&enc);
                    if (preflight_fatal) {
                        result = ret;
                        goto done;
                    }
                    continue;
                }
            }

            ret = avcodec_open2(enc, candidate_codec, &enc_opts);
            av_dict_free(&enc_opts);
            if (ret == 0) {
                ecodec = candidate_codec;
                av_log(nullptr, AV_LOG_INFO,
                       "transcode: video encoder selected=%s pix_fmt=%s size=%dx%d fps=%d/%d\n",
                       enc_name.c_str(), candidate_pf ? candidate_pf : "unknown",
                       out_w, out_h, fps_num, fps_den);
                break;
            }

            last_open_ret = ret;
            av_log(nullptr, AV_LOG_WARNING,
                   "transcode: video encoder open failed codec=%s pix_fmt=%s size=%dx%d fps=%d/%d "
                   "ret=%d (%s)%s\n",
                   enc_name.c_str(), candidate_pf ? candidate_pf : "unknown", out_w, out_h,
                   fps_num, fps_den, ret, err_str(ret), candidate_i + 1 < candidates.size()
                   ? "; trying fallback" : "; no fallback available");
            avcodec_free_context(&enc);
        }
        if (!enc || !ecodec) {
            av_log(nullptr, AV_LOG_ERROR,
                   "transcode: no usable output video encoder for requested format (last_ret=%d, %s)\n",
                   last_open_ret, err_str(last_open_ret));
            result = 2;
            goto done;
        }

        // 输出视频流
        v_ost = avformat_new_stream(oc, nullptr);
        if (!v_ost) {
            result = AVERROR(ENOMEM);
            goto done;
        }
        ret = avcodec_parameters_from_context(v_ost->codecpar, enc);
        if (ret < 0) {
            result = ret;
            goto done;
        }
        v_ost->time_base = enc->time_base;
        v_ost->avg_frame_rate = (AVRational){fps_num, fps_den};
        } // end if (use_rust_prores) ... else FFmpeg encoder

        // 输出色彩标签(契约 §3:cspace/cprim/ctrc 记入流 metadata,不做任何转换;
        // mp4/mov muxer 会据此写 colr box;不认识的标签解析成 UNSPECIFIED,等于没写)
        {
            const std::string cs = spec.get(SpecKeys::kColorSpace);
            const std::string cp = spec.get(SpecKeys::kColorPrimaries);
            const std::string ct = spec.get(SpecKeys::kColorTrc);
            if (!cs.empty()) v_ost->codecpar->color_space = (enum AVColorSpace)av_color_space_from_name(cs.c_str());
            if (!cp.empty()) v_ost->codecpar->color_primaries = (enum AVColorPrimaries)av_color_primaries_from_name(cp.c_str());
            if (!ct.empty()) v_ost->codecpar->color_trc = (enum AVColorTransferCharacteristic)av_color_transfer_from_name(ct.c_str());
        }
        if (zip_src) {
            if (dngmap == DngMap::APPLE_LOG) {
                // Apple Log 没有 H.273 transfer 枚举;保持 unknown,避免被 bt709 误读。
                v_ost->codecpar->color_space = AVCOL_SPC_BT2020_NCL;
                v_ost->codecpar->color_primaries = AVCOL_PRI_BT2020;
                v_ost->codecpar->color_trc = AVCOL_TRC_UNSPECIFIED;
            } else {
                // 契约 §10.3 / §12:Rust 线性模式输出 sRGB,按 bt709 primaries/trc 打标
                if (v_ost->codecpar->color_primaries == AVCOL_PRI_UNSPECIFIED)
                    v_ost->codecpar->color_primaries = AVCOL_PRI_BT709;
                if (v_ost->codecpar->color_trc == AVCOL_TRC_UNSPECIFIED)
                    v_ost->codecpar->color_trc = AVCOL_TRC_BT709;
                if (v_ost->codecpar->color_space == AVCOL_SPC_UNSPECIFIED)
                    v_ost->codecpar->color_space = AVCOL_SPC_BT709;
            }
        }
        if (edit.tonemap_hable && !zip_src && v_ist && v_ist->codecpar &&
            pf_supports_yuv_post_fx(enc_fmt) &&
            (v_ist->codecpar->color_trc == AVCOL_TRC_SMPTE2084 ||
             v_ist->codecpar->color_trc == AVCOL_TRC_ARIB_STD_B67)) {
            v_ost->codecpar->color_space = AVCOL_SPC_BT709;
            v_ost->codecpar->color_primaries = AVCOL_PRI_BT709;
            v_ost->codecpar->color_trc = AVCOL_TRC_BT709;
        }
        // 容器级 title 元数据(契约 §3:可空)
        {
            const std::string ttl = spec.get(SpecKeys::kTitle);
            if (!ttl.empty()) av_dict_set(&oc->metadata, "title", ttl.c_str(), 0);
        }

        // ---------------- 音频 ----------------
        // 普通容器从 ic 取音频;DNG zip 从同一个 ZIP 解出的 WAV context 取音频。
        if (zip_src) {
            // astream 已在 zip 初始化阶段设置;audio_ic 可能因没有可用流被释放。
            if (audio_ic && astream >= 0) a_ist = audio_ic->streams[astream];
        } else if (!req_audio_map.empty()) {
            for (int idx : req_audio_map) {
                if (idx >= 0 && (unsigned int)idx < ic->nb_streams &&
                    ic->streams[idx] && ic->streams[idx]->codecpar &&
                    ic->streams[idx]->codecpar->codec_type == AVMEDIA_TYPE_AUDIO) {
                    if (astream < 0) {
                        astream = idx;
                        a_ist = ic->streams[idx];
                    } else {
                        ExtraAudioTrack et;
                        et.ist_idx = idx;
                        et.ist = ic->streams[idx];
                        extra_tracks.push_back(et);
                    }
                }
            }
            if (astream < 0) {
                av_log(nullptr, AV_LOG_WARNING,
                       "transcode: amap 无有效音轨索引，回退为静音/忽略\n");
            }
        } else {
            astream = av_find_best_stream(ic, AVMEDIA_TYPE_AUDIO, -1, vstream, nullptr, 0);
            if (astream >= 0) a_ist = ic->streams[astream];
        }
        if (astream >= 0 && a_ist && audio_mode != "drop") {
            enum AVCodecID aid = a_ist->codecpar->codec_id;
            const char *cname = (oc->oformat && oc->oformat->name) ? oc->oformat->name : "unknown";
            const char *aname = avcodec_get_name(aid);
            const bool need_audio_dsp =
                edit.trim.active || edit.audio_gain.active ||
                (edit.speed.active && std::fabs(edit.speed.factor - 1.0) > 1e-4);
            if (need_audio_dsp && audio_mode == "copy") {
                if (container_takes_audio(oc->oformat, AV_CODEC_ID_AAC)) {
                    av_log(nullptr, AV_LOG_INFO,
                           "transcode: Trim/变速/音频增益生效，音轨由 copy 自动切换为 AAC 重编码\n");
                    audio_mode = "aac";
                } else {
                    av_log(nullptr, AV_LOG_ERROR,
                           "transcode: container '%s' does not support AAC re-encoding required by "
                           "Trim/Speed/Audio gain; select 'drop' audio or use MP4/MOV\n",
                           cname);
                    result = 2;
                    goto done;
                }
            }

            if (audio_mode == "copy" && !container_takes_audio(oc->oformat, aid)) {
                if (container_takes_audio(oc->oformat, AV_CODEC_ID_AAC)) {
                    av_log(nullptr, AV_LOG_INFO,
                           "transcode: audio codec '%s' cannot copy into '%s', auto fallback to AAC\n",
                           aname ? aname : "unknown", cname);
                    audio_mode = "aac"; // 容器支持 AAC 时自动降级
                } else {
                    // 例如 WebM 仅接受 Opus/Vorbis，当前构建未内置 Opus/Vorbis 编码器；
                    // 拒绝静默丢弃用户请求的音轨，明确返回不支持(RC_UNSUPPORTED=2)。
                    av_log(nullptr, AV_LOG_ERROR,
                           "transcode: container '%s' does not accept audio codec '%s' for copy "
                           "and does not support AAC fallback; select 'drop' audio or use MP4/MOV\n",
                           cname, aname ? aname : "unknown");
                    result = 2;
                    goto done;
                }
            }

            // PCM 族不能 copy 进 MP4(sowt/in24/in32 等是 MOV tag,MP4 只认压缩音频)
            // N11-1:上界原来是 PCM_F16LE,漏掉同块的 F24LE/VIDC/SGA(0x10803–0x10805);
            // PCM 块占满 0x10000–0x10FFF,ADPCM_IMA_QT(0x11000)起是下一个块,用 <
            // 覆盖整个 PCM 块。
            if (audio_mode == "copy") {
                bool is_pcm = (aid >= AV_CODEC_ID_FIRST_AUDIO && aid < AV_CODEC_ID_ADPCM_IMA_QT);
                bool is_mp4 = (std::strcmp(oc->oformat->name, "mp4") == 0 ||
                              std::strcmp(oc->oformat->name, "ipod") == 0 ||
                              std::strcmp(oc->oformat->name, "m4v") == 0);
                if (is_pcm && is_mp4) {
                    av_log(nullptr, AV_LOG_INFO,
                           "transcode: PCM audio cannot copy to MP4, auto fallback to AAC\n");
                    audio_mode = "aac";
                }
            }

            if (audio_mode == "aac" && !container_takes_audio(oc->oformat, AV_CODEC_ID_AAC)) {
                av_log(nullptr, AV_LOG_ERROR,
                       "transcode: container '%s' does not support AAC audio; "
                       "select 'copy' (Opus/Vorbis source) or 'drop' audio\n",
                       cname);
                result = 2;
                goto done;
            }

            if (audio_mode == "copy") {
                a_ost = avformat_new_stream(oc, nullptr);
                if (!a_ost) {
                    result = AVERROR(ENOMEM);
                    goto done;
                }
                ret = avcodec_parameters_copy(a_ost->codecpar, a_ist->codecpar);
                if (ret < 0) {
                    result = ret;
                    goto done;
                }
                if (zip_src) {
                    // WAV 的 codec_tag=1 是 RIFF/WAVE 格式码,不能原样带进
                    // MOV/MP4;清零让目标 muxer 按 codec_id 选择 sowt 等合法 tag。
                    a_ost->codecpar->codec_tag = 0;
                }
                a_ost->time_base = a_ist->time_base;
                // AAC ADTS → mp4/mov 需要 aac_adtstoasc。
                // R12-8:bsf 拿不到/分配/init 失败绝不能静默降级成无 bsf 直通 ——
                // copy 循环对无 bsf 只有裸 mux,ADTS 帧会原样写进 MP4/MOV 音轨,
                // trailer 照走、rc=0 报 done,产出音轨不可播放。按「不做隐式回退」
                // 哲学硬失败;失败出口不在此释放 bsf(统一留给 done: 的
                // av_bsf_free,杜绝双重释放)。
                if (aid == AV_CODEC_ID_AAC) {
                    const char *cn = fam->container;
                    if (std::strcmp(cn, "mp4") == 0 || std::strcmp(cn, "mov") == 0 ||
                        std::strcmp(cn, "ipod") == 0 || std::strcmp(cn, "m4v") == 0) {
                        const AVBitStreamFilter *f = av_bsf_get_by_name("aac_adtstoasc");
                        if (!f) {
                            av_log(nullptr, AV_LOG_ERROR,
                                   "transcode: aac_adtstoasc bsf not available in this "
                                   "build, cannot copy AAC into %s\n", cn);
                            result = AVERROR_BSF_NOT_FOUND;
                            goto done;
                        }
                        ret = av_bsf_alloc(f, &bsf);
                        if (ret < 0) {
                            av_log(nullptr, AV_LOG_ERROR,
                                   "transcode: aac_adtstoasc bsf alloc failed ret=%d (%s)\n",
                                   ret, err_str(ret));
                            result = ret;
                            goto done;
                        }
                        ret = avcodec_parameters_copy(bsf->par_in, a_ist->codecpar);
                        if (ret == 0) ret = av_bsf_init(bsf);
                        if (ret == 0 && bsf->par_out) {
                            ret = avcodec_parameters_copy(a_ost->codecpar, bsf->par_out);
                        }
                        if (ret < 0) {
                            av_log(nullptr, AV_LOG_ERROR,
                                   "transcode: aac_adtstoasc bsf init failed ret=%d (%s)\n",
                                   ret, err_str(ret));
                            result = ret;
                            goto done;
                        }
                    }
                }
                audio_copy = true;
            } else if (audio_mode == "aac") {
                const AVCodec *ac = avcodec_find_encoder(AV_CODEC_ID_AAC);
                const AVCodec *ad = avcodec_find_decoder(aid);
                if (ac && ad) {
                    adec = avcodec_alloc_context3(ad);
                    if (adec) {
                        ret = avcodec_parameters_to_context(adec, a_ist->codecpar);
                        if (ret == 0) ret = avcodec_open2(adec, ad, nullptr);
                        if (ret < 0) {
                            avcodec_free_context(&adec);
                        }
                    }
                }
                if (adec && ac) {
                    aenc = avcodec_alloc_context3(ac);
                    if (aenc) {
                        // 原生 AAC 编码器首选 fltp,显式挑出来比直接取 [0] 稳
                        aenc->sample_fmt = AV_SAMPLE_FMT_NONE;
                        for (int i = 0; ac->sample_fmts && ac->sample_fmts[i] != AV_SAMPLE_FMT_NONE; i++) {
                            if (ac->sample_fmts[i] == AV_SAMPLE_FMT_FLTP) {
                                aenc->sample_fmt = AV_SAMPLE_FMT_FLTP;
                                break;
                            }
                        }
                        // 没挑到 fltp:退回列表首项。若列表本身就是空的(理论上 AAC 一定
                        // 有,自定义 build 未必),用 NONE 而不是解引用空数组。
                        if (aenc->sample_fmt == AV_SAMPLE_FMT_NONE && ac->sample_fmts &&
                            ac->sample_fmts[0] != AV_SAMPLE_FMT_NONE) {
                            aenc->sample_fmt = ac->sample_fmts[0];
                        }
                        aenc->sample_rate = 48000;
                        av_channel_layout_default(&aenc->ch_layout, 2);
                        aenc->time_base = (AVRational){1, 48000};
                        aenc->bit_rate = 160000;
                        if (avcodec_open2(aenc, ac, nullptr) == 0) {
                            // 先完成 swr 初始化再向 oc 注册输出音轨:避免 swr_alloc/swr_init
                            // 失败后在 oc->streams 留下无配置的孤立空音轨,并杜绝 swr==nullptr
                            // 却置 audio_aac=true 导致后续空指针解引用崩溃。
                            swr = swr_alloc();
                            bool swr_ok = false;
                            if (swr) {
                                ret = av_opt_set_chlayout(swr, "in_chlayout", &adec->ch_layout, 0);
                                ret |= av_opt_set_int(swr, "in_sample_rate", adec->sample_rate, 0);
                                ret |= av_opt_set_sample_fmt(swr, "in_sample_fmt", adec->sample_fmt, 0);
                                ret |= av_opt_set_chlayout(swr, "out_chlayout", &aenc->ch_layout, 0);
                                ret |= av_opt_set_int(swr, "out_sample_rate", aenc->sample_rate, 0);
                                ret |= av_opt_set_sample_fmt(swr, "out_sample_fmt", aenc->sample_fmt, 0);
                                if (ret == 0 && swr_init(swr) >= 0) {
                                    swr_ok = true;
                                } else {
                                    swr_free(&swr);
                                }
                            }
                            if (swr_ok) {
                                a_ost = avformat_new_stream(oc, nullptr);
                                if (a_ost &&
                                    avcodec_parameters_from_context(a_ost->codecpar, aenc) == 0) {
                                    a_ost->time_base = aenc->time_base;
                                    audio_aac = true;
                                } else {
                                    swr_free(&swr);
                                    avcodec_free_context(&aenc);
                                    avcodec_free_context(&adec);
                                    audio_mode = "drop";
                                }
                            } else {
                                avcodec_free_context(&aenc);
                                avcodec_free_context(&adec);
                                audio_mode = "drop";
                            }
                        } else {
                            avcodec_free_context(&aenc);
                            avcodec_free_context(&adec);
                            audio_mode = "drop";
                        }
                    } else {
                        avcodec_free_context(&adec);
                        audio_mode = "drop";
                    }
                }
                // 上面任一步不可用(找不到 aac 编码器/解码器、打开失败)就丢轨,
                // 别把半成品状态带进主循环
                if (audio_mode == "aac" && !audio_aac) audio_mode = "drop";
            }
        }

        // ---------------- 分配帧/包 + 建 filtergraph ----------------
        pkt = av_packet_alloc();
        dframe = av_frame_alloc();
        sframe = av_frame_alloc();
        apkt = av_packet_alloc();
        if (zip_src && audio_ic && astream >= 0) zip_audio_pkt = av_packet_alloc();
        if (audio_aac) {
            aframe_in = av_frame_alloc();
            aframe_out = av_frame_alloc();
        }
        if (!pkt || !dframe || !sframe || !apkt ||
            (zip_src && audio_ic && astream >= 0 && !zip_audio_pkt)) {
            result = AVERROR(ENOMEM);
            goto done;
        }
        if (audio_aac && (!aframe_in || !aframe_out)) {
            result = AVERROR(ENOMEM);
            goto done;
        }

#if defined(PRF_HAS_RUST_DNG_ENGINE) && PRF_HAS_RUST_DNG_ENGINE
        // 编码器已选定目标像素格式 enc_fmt:若此前探针认为可走 Rust YUV 直出,
        // 此处对首帧执行完整试解直写 seed_frame.avf,成功则彻底跳过 AVFilterGraph;
        // 失败(或编码器选了非支持格式如 yuv422p)则无感回退 Rust GBRP16 + filtergraph 首帧解码。
        if (zip_src && !use_rust_prores && rs_yuv_candidate) {
            if (rs_guard.sess && map_rust_pix_fmt(enc_fmt, rs_pix_fmt)) {
                seed_frame.avf = av_frame_alloc();
                if (!seed_frame.avf) {
                    result = AVERROR(ENOMEM);
                    goto done;
                }
                seed_frame.avf->format = enc_fmt;
                seed_frame.avf->width = out_w;
                seed_frame.avf->height = out_h;
                ret = av_frame_get_buffer(seed_frame.avf, 32);
                if (ret < 0) {
                    result = ret;
                    goto done;
                }
                char rs_err[256] = {0};
                const int32_t yrc = mcraw_src
                    ? prf_rs_decode_mcraw_yuv(
                          rs_guard.sess, mcraw_guard.mc,
                          seed_frame.raw.data(), seed_frame.raw.size(),
                          rs_pix_fmt,
                          seed_frame.avf->data[0], (size_t)seed_frame.avf->linesize[0],
                          seed_frame.avf->data[1], (size_t)seed_frame.avf->linesize[1],
                          seed_frame.avf->data[2], (size_t)seed_frame.avf->linesize[2],
                          &rs_meta, rs_err, sizeof(rs_err))
                    : prf_rs_decode_dng_yuv(
                          rs_guard.sess, seed_frame.raw.data(), seed_frame.raw.size(),
                          rs_pix_fmt,
                          seed_frame.avf->data[0], (size_t)seed_frame.avf->linesize[0],
                          seed_frame.avf->data[1], (size_t)seed_frame.avf->linesize[1],
                          seed_frame.avf->data[2], (size_t)seed_frame.avf->linesize[2],
                          &rs_meta, rs_err, sizeof(rs_err));
                if (yrc == PRF_RS_OK &&
                    (int)rs_meta.out_w == out_w && (int)rs_meta.out_h == out_h) {
                    seed_frame.avf->color_range = AVCOL_RANGE_MPEG;
                    seed_frame.avf->colorspace = v_ost->codecpar->color_space;
                    seed_frame.avf->color_primaries = v_ost->codecpar->color_primaries;
                    seed_frame.avf->color_trc = v_ost->codecpar->color_trc;
                    use_rust_yuv = true;
                    have_seed = true;
                    seed_frame.raw.clear();
                    seed_frame.raw.shrink_to_fit();
                    const char *epf = av_get_pix_fmt_name(enc_fmt);
                    av_log(nullptr, AV_LOG_INFO,
                           "transcode: Rust strip-fused %s->YUV enabled "
                           "(ver=%s codec=%s pix_fmt=%s raw=%ux%u out=%ux%u map=%s)\n",
                           mcraw_src ? "MCRAW" : "DNG",
                           prf_rs_version(),
                           (enc && enc->codec && enc->codec->name) ? enc->codec->name : "unknown",
                           epf ? epf : "unknown",
                           rs_meta.raw_w, rs_meta.raw_h, rs_meta.out_w, rs_meta.out_h,
                           dngmap == DngMap::APPLE_LOG ? "applelog" : "none");
                } else {
                    av_log(nullptr, AV_LOG_INFO,
                           "transcode: Rust %s->YUV fallback (rc=%d: %s)\n",
                           mcraw_src ? "MCRAW" : "DNG",
                           yrc, rs_err[0] ? rs_err : "unsupported");
                    av_frame_free(&seed_frame.avf);
                    rs_guard.reset();
                    rs_yuv_candidate = false;
                }
            } else {
                const char *epf = av_get_pix_fmt_name(enc_fmt);
                av_log(nullptr, AV_LOG_INFO,
                       "transcode: Rust %s->YUV fallback (pix_fmt=%s)\n",
                       mcraw_src ? "MCRAW" : "DNG",
                       epf ? epf : "unknown");
                rs_guard.reset();
                rs_yuv_candidate = false;
            }
            if (!use_rust_yuv && !have_seed) {
                seed_frame.avf = av_frame_alloc();
                if (!seed_frame.avf) {
                    result = AVERROR(ENOMEM);
                    goto done;
                }
                std::string zerr;
                int rs_threads = (int)spec.get_l(SpecKeys::kDngThreads, 0LL);
                if (rs_threads < 0) rs_threads = 0;
                PrfRsConfig gcfg{};
                gcfg.out_w = 0;
                gcfg.out_h = 0;
                gcfg.prores_profile = PRF_RS_PRORES_HQ;
                gcfg.dng_quality = (int32_t)dngq;
                gcfg.dng_color = (int32_t)dngcm;
                gcfg.dng_map = (dngmap == DngMap::APPLE_LOG)
                                   ? PRF_RS_DNGMAP_APPLE_LOG
                                   : PRF_RS_DNGMAP_NONE;
                gcfg.lut_path = nullptr;
                gcfg.lut_intensity = 0.0f;
                gcfg.threads = (uint32_t)rs_threads;
                gcfg.disable_lens_shading = mcraw_no_shade ? 1 : 0;
                char gerr[256] = {0};
                raw_gbrp_guard.sess = prf_rs_session_create(&gcfg, gerr, sizeof(gerr));
                if (raw_gbrp_guard.sess && has_grade) {
                    if (prf_rs_session_set_grade(raw_gbrp_guard.sess, grade_spec.c_str(),
                                                 gerr, sizeof(gerr)) != PRF_RS_OK) {
                        av_log(nullptr, AV_LOG_ERROR,
                               "transcode: RAW GBRP16 fallback grade 参数非法: %s\n",
                               gerr[0] ? gerr : "invalid grade");
                        result = AVERROR(EINVAL);
                        goto done;
                    }
                }
                const int dec_rc = !raw_gbrp_guard.sess
                    ? -1
                    : (mcraw_src
                           ? mcraw_decode_to_gbrp16_frame(
                                 raw_gbrp_guard.sess, mcraw_guard.mc,
                                 seed_frame.raw.data(), seed_frame.raw.size(),
                                 dngq, seed_frame.avf, zip_w, zip_h, zerr,
                                 &dng_pool_hits, &dng_pool_misses)
                           : dng_decode_to_gbrp16_frame_rs(
                                 raw_gbrp_guard.sess,
                                 seed_frame.raw.data(), seed_frame.raw.size(),
                                 dngq, seed_frame.avf, zip_w, zip_h, zerr,
                                 &dng_pool_hits, &dng_pool_misses));
                if (dec_rc != 0) {
                    av_log(nullptr, AV_LOG_ERROR, "transcode: %s 首帧 GBRP16 解码失败: %s\n",
                           mcraw_src ? "mcraw" : "dngzip",
                           !zerr.empty() ? zerr.c_str() : gerr);
                    result = kTranscodeInvalidInput;
                    goto done;
                }
                seed_frame.w = zip_w;
                seed_frame.h = zip_h;
                have_seed = true;
                need_scale = (out_w != zip_w || out_h != zip_h);
            }
        }
#endif

        if (!use_rust_prores && !use_rust_yuv) {
#if defined(PRF_HAS_RUST_DNG_ENGINE) && PRF_HAS_RUST_DNG_ENGINE
            if (!zip_src) {
                const std::string lut_path = spec.get(SpecKeys::kLut);
                double lut_int = spec.get_d(SpecKeys::kLutIntensity, 1.0);
                if (lut_int < 0.0) lut_int = 0.0;
                if (lut_int > 1.0) lut_int = 1.0;
                const bool want_vlut = !lut_path.empty() && lut_int > 0.0;
                bool fmt_ok = map_rust_pix_fmt(enc_fmt, rs_lut_pix_fmt);
                if (!fmt_ok && enc_fmt == AV_PIX_FMT_YUVJ420P) {
                    rs_lut_pix_fmt = PRF_RS_PIXFMT_YUV420P;
                    fmt_ok = true;
                }
                if ((want_vlut || has_grade) && fmt_ok) {
                    char lerr[256] = {0};
                    if (has_grade) {
                        rs_lut_guard.lut = prf_rs_lut_create_graded(
                            grade_spec.c_str(),
                            want_vlut ? lut_path.c_str() : nullptr,
                            (float)lut_int,
                            PRF_RS_GRADE_SPACE_SRGB,
                            0, lerr, sizeof(lerr));
                        if (rs_lut_guard.lut) {
                            use_rust_video_lut = want_vlut;
                            const char *epf = av_get_pix_fmt_name(enc_fmt);
                            av_log(nullptr, AV_LOG_INFO,
                                   "transcode: Rust NEON composite grade%s enabled (pix_fmt=%s)\n",
                                   want_vlut ? " + .cube LUT" : "",
                                   epf ? epf : "unknown");
                        } else if (want_vlut) {
                            // 可能是 .3dl LUT：先在 Rust 烘焙纯一级调色，.3dl 交由 filtergraph
                            lerr[0] = '\0';
                            rs_lut_guard.lut = prf_rs_lut_create_graded(
                                grade_spec.c_str(), nullptr, 0.0f,
                                PRF_RS_GRADE_SPACE_SRGB, 0, lerr, sizeof(lerr));
                            if (!rs_lut_guard.lut) {
                                av_log(nullptr, AV_LOG_ERROR,
                                       "transcode: grade 参数非法: %s\n",
                                       lerr[0] ? lerr : "invalid grade");
                                result = AVERROR(EINVAL);
                                goto done;
                            }
                        } else {
                            av_log(nullptr, AV_LOG_ERROR,
                                   "transcode: grade 参数非法: %s\n",
                                   lerr[0] ? lerr : "invalid grade");
                            result = AVERROR(EINVAL);
                            goto done;
                        }
                    } else if (want_vlut) {
                        rs_lut_guard.lut = prf_rs_lut_create(
                            lut_path.c_str(), (float)lut_int, 0, lerr, sizeof(lerr));
                        if (rs_lut_guard.lut) {
                            use_rust_video_lut = true;
                            const char *epf = av_get_pix_fmt_name(enc_fmt);
                            av_log(nullptr, AV_LOG_INFO,
                                   "transcode: Rust NEON video .cube LUT enabled "
                                   "(pix_fmt=%s intensity=%.3f)\n",
                                   epf ? epf : "unknown", lut_int);
                        } else {
                            av_log(nullptr, AV_LOG_INFO,
                                   "transcode: Rust video LUT fallback to FFmpeg lut3d (%s)\n",
                                   lerr[0] ? lerr : "unsupported");
                        }
                    }
                }
            }
#endif
            const AVFilter *buffersrc = avfilter_get_by_name("buffer");
            const AVFilter *buffersink = avfilter_get_by_name("buffersink");
            if (!buffersrc || !buffersink) {
                result = AVERROR_UNKNOWN;
                goto done;
            }
            vp.g = avfilter_graph_alloc();
            if (!vp.g) {
                result = AVERROR(ENOMEM);
                goto done;
            }
            char bargs[512];
            if (zip_src) {
                // Rust RAW 引擎直写 gbrp16le(applelog 与一级调色已在解包时烘焙),time_base=fps_den/fps_num,sar=1
                std::snprintf(bargs, sizeof(bargs),
                              "video_size=%dx%d:pix_fmt=%d:time_base=%d/%d:pixel_aspect=%d/%d",
                              zip_w, zip_h, (int)AV_PIX_FMT_GBRP16LE, fps_den, fps_num, 1, 1);
            } else {
                std::snprintf(bargs, sizeof(bargs),
                              "video_size=%dx%d:pix_fmt=%d:time_base=%d/%d:pixel_aspect=%d/%d",
                              dec->width, dec->height, (int)dec->pix_fmt, v_ist->time_base.num,
                              v_ist->time_base.den, dec->sample_aspect_ratio.num,
                              dec->sample_aspect_ratio.den);
            }
            ret = avfilter_graph_create_filter(&vp.fsrc, buffersrc, "in", bargs, nullptr, vp.g);
            if (ret < 0) {
                result = ret;
                goto done;
            }
            ret = avfilter_graph_create_filter(&vp.fsink, buffersink, "out", nullptr, nullptr, vp.g);
            if (ret < 0) {
                result = ret;
                goto done;
            }
            const bool skip_fg_lut = zip_src ? raw_gbrp_has_lut : use_rust_video_lut;
            const int fg_total_rot = ((rotation + edit.xform.extra_rotate_deg) % 360 + 360) % 360;
            const int fg_disp_w = (fg_total_rot == 90 || fg_total_rot == 270) ? src_h : src_w;
            const int fg_disp_h = (fg_total_rot == 90 || fg_total_rot == 270) ? src_w : src_h;
            std::string descr = build_descr(spec, fps_num, fps_den, enc_fmt, rotation, need_scale,
                                            out_w, out_h, skip_fg_lut, &edit, fg_disp_w, fg_disp_h);
            AVFilterInOut *inputs = avfilter_inout_alloc();
            AVFilterInOut *outputs = avfilter_inout_alloc();
            if (!inputs || !outputs) {
                if (inputs) avfilter_inout_free(&inputs);
                if (outputs) avfilter_inout_free(&outputs);
                result = AVERROR(ENOMEM);
                goto done;
            }
            inputs->name = av_strdup("out");
            inputs->filter_ctx = vp.fsink;
            inputs->pad_idx = 0;
            inputs->next = nullptr;
            outputs->name = av_strdup("in");
            outputs->filter_ctx = vp.fsrc;
            outputs->pad_idx = 0;
            outputs->next = nullptr;
            ret = avfilter_graph_parse_ptr(vp.g, descr.c_str(), &inputs, &outputs, nullptr);
            avfilter_inout_free(&inputs);
            avfilter_inout_free(&outputs);
            if (ret < 0) {
                result = ret;
                goto done;
            }
            ret = avfilter_graph_config(vp.g, nullptr);
            if (ret < 0) {
                result = ret;
                goto done;
            }
            vp.sink_tb = av_buffersink_get_time_base(vp.fsink);
        }

        // 总帧数/总时长估算
        vp.oc = oc;
        vp.ic = ic;
        vp.dec = dec;
        vp.enc = enc;
        vp.vost = v_ost;
        vp.dframe = dframe;
        vp.sframe = sframe;
        vp.pkt = pkt;
        vp.enc_tb = (AVRational){fps_den, fps_num};
        vp.fx = edit.fx;
        if (edit.tonemap_hable && !zip_src && v_ist && v_ist->codecpar &&
            pf_supports_yuv_post_fx(enc_fmt)) {
            if (v_ist->codecpar->color_trc == AVCOL_TRC_SMPTE2084) {
                vp.tonemap_active = true;
                vp.src_hdr_trc = HdrTransferRef::kPqSmpte2084;
            } else if (v_ist->codecpar->color_trc == AVCOL_TRC_ARIB_STD_B67) {
                vp.tonemap_active = true;
                vp.src_hdr_trc = HdrTransferRef::kHlgAribB67;
            }
        }
#if defined(PRF_HAS_RUST_DNG_ENGINE) && PRF_HAS_RUST_DNG_ENGINE
        if (rs_lut_guard.lut) {
            vp.rs_lut = rs_lut_guard.lut;
            vp.rs_lut_pix_fmt = rs_lut_pix_fmt;
            const enum AVColorSpace dcs =
                (dec && dec->colorspace != AVCOL_SPC_UNSPECIFIED)
                    ? dec->colorspace
                    : v_ost->codecpar->color_space;
            vp.rs_lut_default_cs = resolve_rs_color_space(dcs);
        }
        if (use_rust_video_prores) {
            vp.rs_prores_sess = rs_guard.sess;
            vp.rs_prores_pix_fmt = (rs_prores_profile == PRF_RS_PRORES_4444)
                                       ? PRF_RS_PIXFMT_YUV444P10LE
                                       : PRF_RS_PIXFMT_YUV422P10LE;
            auto h273_or_unspec = [](int v) -> uint8_t {
                return (v > 0 && v < 255) ? (uint8_t)v : (uint8_t)2;
            };
            vp.rs_prores_cprim = h273_or_unspec((int)v_ost->codecpar->color_primaries);
            vp.rs_prores_ctrc = h273_or_unspec((int)v_ost->codecpar->color_trc);
            vp.rs_prores_cspace = h273_or_unspec((int)v_ost->codecpar->color_space);
        }
#endif
        vp.duration_us = (ic && ic->duration > 0) ? ic->duration : 0;
        vp.fps_num = fps_num;
        vp.fps_den = fps_den;
        if (zip_src) {
            const size_t trimmed_raw = (raw_end_frame > raw_start_frame)
                ? (raw_end_frame - raw_start_frame) : raw_frame_count;
            // 契约 §10.3:进度分母就是实际导出帧数;时长按 trimmed/fps 折算
            // 非 conform 变速(setpts=PTS/factor)会改变输出时长与帧数，同步缩放进度与音频 fade-out 基准
            const bool retime = edit.speed.active && !edit.speed.conform && edit.speed.factor > 0.0;
            const double scaled_frames = retime
                ? ((double)trimmed_raw / edit.speed.factor)
                : (double)trimmed_raw;
            vp.rep.total = std::max<int64_t>(1, (int64_t)std::llround(scaled_frames));
            const int64_t raw_dur_us = av_rescale_q((int64_t)trimmed_raw,
                                                    (AVRational){fps_den, fps_num},
                                                    (AVRational){1, AV_TIME_BASE});
            vp.duration_us = retime
                ? (int64_t)std::llround((double)raw_dur_us / edit.speed.factor)
                : raw_dur_us;
        } else {
            vp.src_vtb = v_ist->time_base;
            if (edit.trim.active) {
                vp.trim_active = true;
                vp.trim_start_us = edit.trim.start_us;
                vp.trim_end_us = edit.trim.end_us;
                const int64_t span_us = (edit.trim.end_us > edit.trim.start_us)
                    ? (edit.trim.end_us - edit.trim.start_us)
                    : ((vp.duration_us > edit.trim.start_us) ? (vp.duration_us - edit.trim.start_us) : 0);
                if (span_us > 0) {
                    vp.duration_us = (edit.speed.active && edit.speed.factor > 0.0)
                        ? (int64_t)((double)span_us / edit.speed.factor)
                        : span_us;
                }
            } else if (edit.speed.active && edit.speed.factor > 0.0 && vp.duration_us > 0) {
                vp.duration_us = (int64_t)((double)vp.duration_us / edit.speed.factor);
            }
            int64_t nb = v_ist->nb_frames;
            if (vp.duration_us > 0) {
                double fps = (double)fps_num / (fps_den > 0 ? fps_den : 1);
                if (fps > 0 && (edit.trim.active || edit.speed.active || nb <= 0)) {
                    nb = (int64_t)((double)vp.duration_us / (double)AV_TIME_BASE * fps + 0.5);
                }
            }
            vp.rep.total = nb > 0 ? nb : -1;
        }

        ap.oc = oc;
        ap.dec = adec;
        ap.enc = aenc;
        ap.swr = swr;
        ap.ost = a_ost;
        ap.ist = a_ist;
        ap.fin = aframe_in;
        ap.fout = aframe_out;
        ap.pkt = apkt;
        if (edit.trim.active) {
            ap.trim_active = true;
            ap.trim_start_us = edit.trim.start_us;
            ap.trim_end_us = edit.trim.end_us;
        }
        if (aenc) {
            ap.afifo = av_audio_fifo_alloc(aenc->sample_fmt, aenc->ch_layout.nb_channels,
                                           (aenc->frame_size > 0 ? aenc->frame_size : 1024) * 4);
            if (!ap.afifo) {
                result = AVERROR(ENOMEM);
                goto done;
            }
            const std::string af_descr =
                pf_build_audio_filter_descr(edit.audio_gain, edit.speed, vp.duration_us);
            if (!af_descr.empty()) {
                ret = aac_init_audio_filter(&ap, af_descr);
                if (ret < 0) {
                    av_log(nullptr, AV_LOG_ERROR,
                           "transcode: 音频滤镜初始化失败 (%s): %s\n",
                           af_descr.c_str(), err_str(ret));
                    result = ret;
                    goto done;
                }
                av_log(nullptr, AV_LOG_INFO, "transcode: 音频 DSP 启用: %s\n", af_descr.c_str());
            }
        }
    }

    // 额外映射音轨(amap[1..]): 按主音轨策略独立建立 copy(bsf) 或 swr->AAC 编码上下文
    if (!zip_src && !extra_tracks.empty() && audio_mode != "drop") {
        const std::string extra_af_descr =
            pf_build_audio_filter_descr(edit.audio_gain, edit.speed, vp.duration_us);
        for (size_t ti = 0; ti < extra_tracks.size(); ++ti) {
            ExtraAudioTrack &et = extra_tracks[ti];
            if (!et.ist || !et.ist->codecpar) continue;
            const enum AVCodecID eid = et.ist->codecpar->codec_id;
            std::string emode = spec.get(SpecKeys::kAudio);
            if (emode.empty()) emode = "copy";
            const bool need_dsp =
                edit.trim.active || edit.audio_gain.active ||
                (edit.speed.active && std::fabs(edit.speed.factor - 1.0) > 1e-4);
            if (need_dsp && emode == "copy") {
                if (container_takes_audio(oc->oformat, AV_CODEC_ID_AAC)) emode = "aac";
                else { result = 2; goto done; }
            }
            if (emode == "copy" && !container_takes_audio(oc->oformat, eid)) {
                if (container_takes_audio(oc->oformat, AV_CODEC_ID_AAC)) emode = "aac";
                else { result = 2; goto done; }
            }
            if (emode == "copy") {
                const bool is_pcm = (eid >= AV_CODEC_ID_FIRST_AUDIO && eid < AV_CODEC_ID_ADPCM_IMA_QT);
                const bool is_mp4 = (std::strcmp(oc->oformat->name, "mp4") == 0 ||
                                     std::strcmp(oc->oformat->name, "ipod") == 0 ||
                                     std::strcmp(oc->oformat->name, "m4v") == 0);
                if (is_pcm && is_mp4) emode = "aac";
            }
            if (emode == "copy") {
                et.ost = avformat_new_stream(oc, nullptr);
                if (!et.ost) { result = AVERROR(ENOMEM); goto done; }
                ret = avcodec_parameters_copy(et.ost->codecpar, et.ist->codecpar);
                if (ret < 0) { result = ret; goto done; }
                et.ost->time_base = et.ist->time_base;
                av_dict_copy(&et.ost->metadata, et.ist->metadata, 0);
                if (eid == AV_CODEC_ID_AAC) {
                    const char *cn = fam->container;
                    if (std::strcmp(cn, "mp4") == 0 || std::strcmp(cn, "mov") == 0 ||
                        std::strcmp(cn, "ipod") == 0 || std::strcmp(cn, "m4v") == 0) {
                        const AVBitStreamFilter *f = av_bsf_get_by_name("aac_adtstoasc");
                        if (!f) { result = AVERROR_BSF_NOT_FOUND; goto done; }
                        ret = av_bsf_alloc(f, &et.bsf);
                        if (ret < 0) { result = ret; goto done; }
                        ret = avcodec_parameters_copy(et.bsf->par_in, et.ist->codecpar);
                        if (ret < 0) { result = ret; goto done; }
                        et.bsf->time_base_in = et.ist->time_base;
                        ret = av_bsf_init(et.bsf);
                        if (ret == 0 && et.bsf->par_out) {
                            ret = avcodec_parameters_copy(et.ost->codecpar, et.bsf->par_out);
                        }
                        if (ret < 0) { result = ret; goto done; }
                    }
                }
                et.ap.pkt = av_packet_alloc();
                if (!et.ap.pkt) { result = AVERROR(ENOMEM); goto done; }
                et.copy = true;
            } else if (emode == "aac" && container_takes_audio(oc->oformat, AV_CODEC_ID_AAC)) {
                const AVCodec *ad = avcodec_find_decoder(eid);
                const AVCodec *ac = avcodec_find_encoder(AV_CODEC_ID_AAC);
                if (!ad || !ac) continue;
                et.ap.dec = avcodec_alloc_context3(ad);
                et.ap.enc = avcodec_alloc_context3(ac);
                if (!et.ap.dec || !et.ap.enc) { result = AVERROR(ENOMEM); goto done; }
                if (avcodec_parameters_to_context(et.ap.dec, et.ist->codecpar) < 0 ||
                    avcodec_open2(et.ap.dec, ad, nullptr) < 0) {
                    extra_audio_track_free(et);
                    continue;
                }
                et.ap.enc->sample_fmt = AV_SAMPLE_FMT_FLTP;
                et.ap.enc->sample_rate = 48000;
                av_channel_layout_default(&et.ap.enc->ch_layout, 2);
                et.ap.enc->time_base = (AVRational){1, 48000};
                et.ap.enc->bit_rate = 160000;
                if (avcodec_open2(et.ap.enc, ac, nullptr) < 0) {
                    extra_audio_track_free(et);
                    continue;
                }
                SwrContext *eswr = nullptr;
                swr_alloc_set_opts2(&eswr,
                    &et.ap.enc->ch_layout, et.ap.enc->sample_fmt, et.ap.enc->sample_rate,
                    &et.ap.dec->ch_layout, et.ap.dec->sample_fmt, et.ap.dec->sample_rate,
                    0, nullptr);
                if (!eswr || swr_init(eswr) < 0) {
                    if (eswr) swr_free(&eswr);
                    extra_audio_track_free(et);
                    continue;
                }
                et.ap.swr = eswr;
                et.ost = avformat_new_stream(oc, nullptr);
                if (!et.ost || avcodec_parameters_from_context(et.ost->codecpar, et.ap.enc) < 0) {
                    extra_audio_track_free(et);
                    result = AVERROR(ENOMEM);
                    goto done;
                }
                et.ost->time_base = et.ap.enc->time_base;
                av_dict_copy(&et.ost->metadata, et.ist->metadata, 0);
                et.ap.oc = oc;
                et.ap.ost = et.ost;
                et.ap.ist = et.ist;
                et.ap.fin = av_frame_alloc();
                et.ap.fout = av_frame_alloc();
                et.ap.pkt = av_packet_alloc();
                et.ap.afifo = av_audio_fifo_alloc(et.ap.enc->sample_fmt, et.ap.enc->ch_layout.nb_channels, 4096);
                if (!et.ap.fin || !et.ap.fout || !et.ap.pkt || !et.ap.afifo) {
                    extra_audio_track_free(et);
                    result = AVERROR(ENOMEM);
                    goto done;
                }
                et.ap.trim_active = edit.trim.active;
                et.ap.trim_start_us = edit.trim.start_us;
                et.ap.trim_end_us = edit.trim.end_us;
                if (!extra_af_descr.empty()) {
                    if (aac_init_audio_filter(&et.ap, extra_af_descr) < 0) {
                        extra_audio_track_free(et);
                        result = AVERROR(EINVAL);
                        goto done;
                    }
                }
                et.aac = true;
            }
        }
    }

    // ---------------- 写文件头 ----------------
    mov_muxer = oc->oformat && oc->oformat->name &&
                (std::strstr(oc->oformat->name, "mov") != nullptr ||
                 std::strstr(oc->oformat->name, "mp4") != nullptr);
    if (zip_src && dngmap == DngMap::APPLE_LOG && mov_muxer) {
        // FFmpeg 6.1 只有 write_colr 才会在 transfer=unknown 时仍写出 nclc。
        av_dict_set(&mux_opts, "movflags", "+write_colr", 0);
    }
    // 单遍 moov_size 预留仅在帧数/时长确定且音频包率可控时启用(DNG zip 恒为定帧率 + 已知 WAV,
    // 普通容器则需 nb_frames>0 && duration_us>0 且非 audio_copy);若估算超出 64 MiB 上限或元信息不可靠,
    // estimate_reserved_moov_size 返回 0,安全回退到 faststart_move_moov,避免 av_write_trailer 报
    // reserved_moov_size is too small 导致已完成编码的任务在收尾失败。
    reserved_moov = 0;
    if (faststart > 0 && extra_tracks.empty() &&
        (zip_src || (v_ist && v_ist->nb_frames > 0 && vp.duration_us > 0 && !audio_copy)) &&
        fam && is_faststart_container(fam->container)) {
        reserved_moov = estimate_reserved_moov_size(
            vp.rep.total, vp.duration_us, fps_num, fps_den, a_ost != nullptr);
        if (reserved_moov > 0) {
            av_dict_set_int(&mux_opts, "moov_size", reserved_moov, 0);
            av_log(nullptr, AV_LOG_INFO,
                   "transcode: faststart 预留 moov_size=%lld 字节(单遍写入,免平移 mdat)\n",
                   (long long)reserved_moov);
        }
    }
    ret = mux_opts ? avformat_write_header(oc, &mux_opts)
                   : avformat_write_header(oc, nullptr);
    if (ret >= 0 && reserved_moov > 0) {
        // 仅当 muxer 真正消费了 moov_size(字典里已被移除)才跳过事后平移兜底
        used_reserved_moov = (av_dict_get(mux_opts, "moov_size", nullptr, 0) == nullptr);
    }
    av_dict_free(&mux_opts);
    if (ret < 0) {
        result = ret;
        goto done;
    }

    // ---------------- 主循环 ----------------
    {
        if (zip_src) {
            // DNG 视频解码和 ZIP 音频读取共享同一输出容器;按音频时间戳
            // 读取 WAV 包,沿用普通容器的 copy/AAC 写包逻辑。
            bool audio_reported = false;
            bool audio_eof = false;
            bool audio_packet_pending = false;
            AVPacket *audio_pkt = zip_audio_pkt;
            auto write_copy_packet = [&](AVPacket *packet) -> int {
                av_packet_rescale_ts(packet, a_ist->time_base, a_ost->time_base);
                packet->stream_index = a_ost->index;
                if (bsf) {
                    return pf_bsf_send_drain(bsf, oc, a_ost, packet, apkt, &g_cancel);
                }
                return av_interleaved_write_frame(oc, packet);
            };
            auto pump_zip_audio = [&](int64_t video_pts, bool drain_all) -> int {
                if (!audio_ic || astream < 0 || audio_mode == "drop") return 0;
                AVPacket *read_pkt = audio_pkt;
                while (!audio_eof) {
                    int r = 0;
                    if (audio_packet_pending) {
                        audio_packet_pending = false;
                    } else {
                        r = av_read_frame(audio_ic, read_pkt);
                        if (r == AVERROR_EOF) {
                            audio_eof = true;
                            break;
                        }
                        if (r < 0) return r;
                    }
                    if (read_pkt->stream_index != astream) {
                        av_packet_unref(read_pkt);
                        continue;
                    }
                    int64_t pts = read_pkt->pts;
                    if (pts == AV_NOPTS_VALUE) pts = read_pkt->dts;
                    const int64_t audio_us = (pts == AV_NOPTS_VALUE)
                        ? 0 : av_rescale_q(pts, a_ist->time_base, (AVRational){1, AV_TIME_BASE});
                    const int64_t video_us = av_rescale_q(video_pts,
                        (AVRational){fps_den, fps_num}, (AVRational){1, AV_TIME_BASE});
                    const double spd = (edit.speed.active && edit.speed.factor > 0.0)
                        ? edit.speed.factor : 1.0;
                    const int64_t target_audio_us =
                        (edit.trim.active ? edit.trim.start_us : 0) +
                        (int64_t)((double)video_us * spd);
                    if (pts != AV_NOPTS_VALUE && audio_us > target_audio_us && !drain_all) {
                        audio_packet_pending = true;
                        break;
                    }
                    if (audio_copy) {
                        r = write_copy_packet(read_pkt);
                        av_packet_unref(read_pkt);
                        if (r == 1) return 1;
                        if (r == AVERROR_EOF) {
                            audio_eof = true;
                            break;
                        }
                        if (r < 0) return r;
                    } else if (audio_aac && adec) {
                        while (true) {
                            r = avcodec_send_packet(adec, read_pkt);
                            if (r != AVERROR(EAGAIN)) break;
                            const int pr = pump_audio_dec(&ap);
                            if (pr < 0) {
                                av_packet_unref(read_pkt);
                                return pr;
                            }
                        }
                        av_packet_unref(read_pkt);
                        if (r < 0 && r != AVERROR_EOF) return r;
                        r = pump_audio_dec(&ap);
                        if (r < 0) return r;
                    } else {
                        av_packet_unref(read_pkt);
                    }
                    if (!audio_reported) {
                        audio_reported = true;
                        vp.rep(-1, "audio", vp.frames);
                    }
                }
                return 0;
            };

            const size_t total_frames = (raw_end_frame > raw_start_frame)
                ? (raw_end_frame - raw_start_frame) : raw_frame_count;
            auto read_raw_frame = [&](size_t frame_idx, std::vector<uint8_t> &out_raw,
                                      std::string &e) -> int {
                const size_t abs_idx = raw_start_frame + frame_idx;
                if (mcraw_src) {
#if defined(PRF_HAS_RUST_DNG_ENGINE) && PRF_HAS_RUST_DNG_ENGINE
                    return mcraw_read_frame_blob(mcraw_guard.mc, abs_idx, out_raw, e);
#else
                    e = "mcraw not built";
                    return -1;
#endif
                }
                return dngzip.read_frame(abs_idx, out_raw, e);
            };
            if (use_rust_prores) {
#if defined(PRF_HAS_RUST_DNG_ENGINE) && PRF_HAS_RUST_DNG_ENGINE
                // Rust 条带融合主循环:
                //   * 首帧(i=0)直接写 init 阶段试编好的 seed_rs_pkt;
                //   * 剩余帧(1..N-1)由轻量 FrameQueue<vector<uint8_t>> 后台预读,
                //     主线程调用 prf_rs_encode_{dng,mcraw} 全核条带融合编码直出 icpf 包。
                const AVRational frame_tb{fps_den, fps_num};
                auto write_rust_video_pkt = [&](size_t frame_idx, const uint8_t *data,
                                                size_t len) -> int {
                    if (!data || len == 0 || len > (size_t)std::numeric_limits<int>::max()) {
                        return AVERROR(EINVAL);
                    }
                    av_packet_unref(pkt);
                    int r = av_new_packet(pkt, (int)len);
                    if (r < 0) return r;
                    std::memcpy(pkt->data, data, len);
                    pkt->stream_index = v_ost->index;
                    pkt->flags = AV_PKT_FLAG_KEY;
                    pkt->pts = av_rescale_q((int64_t)frame_idx, frame_tb, v_ost->time_base);
                    pkt->dts = pkt->pts;
                    pkt->duration = av_rescale_q(1, frame_tb, v_ost->time_base);
                    r = av_interleaved_write_frame(oc, pkt);
                    av_packet_unref(pkt);
                    if (r < 0) return r;
                    vp.frames++;
                    double pct = (vp.rep.total > 0)
                        ? (100.0 * (double)vp.frames / (double)vp.rep.total)
                        : 0.0;
                    if (pct > 100.0) pct = 100.0;
                    vp.rep((int)(pct + 0.5), "decode", vp.frames);
                    return 0;
                };

                proresforge::FrameQueue<std::vector<uint8_t>> raw_pool;
                bool raw_pool_started = false;
                if (total_frames > 1) {
                    auto read_fn = [&](size_t idx, std::vector<uint8_t> &out_raw,
                                       std::string &e) -> int {
                        return read_raw_frame(idx + 1, out_raw, e);
                    };
                    const int io_threads = (total_frames > 3) ? 3 : ((total_frames > 2) ? 2 : 1);
                    const size_t io_depth = (total_frames > 3) ? 3 : 2;
                    if (!raw_pool.start(total_frames - 1, read_fn, io_threads, io_depth)) {
                        av_log(nullptr, AV_LOG_ERROR,
                               "transcode: Rust RAW 预读队列启动失败: %s\n",
                               raw_pool.last_error().c_str());
                        result = AVERROR(EIO);
                        goto done;
                    }
                    raw_pool_started = true;
                }

                std::vector<uint8_t> raw_buf;
                for (size_t i = 0; i < total_frames; i++) {
                    if (g_cancel.load(std::memory_order_relaxed)) {
                        if (raw_pool_started) { raw_pool.cancel(); raw_pool.stop(); }
                        result = 1;
                        goto done;
                    }
                    if (i == 0) {
                        ret = write_rust_video_pkt(0, seed_rs_pkt.data(), seed_rs_pkt.size());
                        seed_rs_pkt.clear();
                        seed_rs_pkt.shrink_to_fit();
                        if (ret < 0) {
                            if (raw_pool_started) { raw_pool.cancel(); raw_pool.stop(); }
                            goto loop_error;
                        }
                    } else {
                        std::string e;
                        int rc = raw_pool.next(raw_buf, e);
                        if (rc != proresforge::FrameQueue<std::vector<uint8_t>>::kNextOk) {
                            if (rc == proresforge::FrameQueue<std::vector<uint8_t>>::kNextCancelled) {
                                raw_pool.cancel();
                                raw_pool.stop();
                                result = 1;
                                goto done;
                            }
                            av_log(nullptr, AV_LOG_ERROR,
                                   "transcode: Rust RAW 序列读取失败(第 %zu 帧): %s\n",
                                   i + 1, e.c_str());
                            raw_pool.cancel();
                            raw_pool.stop();
                            result = kTranscodeInvalidInput;
                            goto loop_error;
                        }
                        const uint8_t *rs_pkt_ptr = nullptr;
                        size_t rs_pkt_len = 0;
                        PrfRsFrameMeta cur_meta{};
                        char rs_err[256] = {0};
                        const int32_t erc = mcraw_src
                            ? prf_rs_encode_mcraw(
                                  rs_guard.sess, mcraw_guard.mc,
                                  raw_buf.data(), raw_buf.size(),
                                  &rs_pkt_ptr, &rs_pkt_len, &cur_meta, rs_err, sizeof(rs_err))
                            : prf_rs_encode_dng(
                                  rs_guard.sess, raw_buf.data(), raw_buf.size(),
                                  &rs_pkt_ptr, &rs_pkt_len, &cur_meta, rs_err, sizeof(rs_err));
                        if (erc != PRF_RS_OK || !rs_pkt_ptr || rs_pkt_len == 0) {
                            av_log(nullptr, AV_LOG_ERROR,
                                   "transcode: Rust %s->ProRes 编码失败(第 %zu 帧, rc=%d): %s\n",
                                   mcraw_src ? "MCRAW" : "DNG",
                                   i + 1, erc, rs_err[0] ? rs_err : "unknown");
                            raw_pool.cancel();
                            raw_pool.stop();
                            result = kTranscodeInvalidInput;
                            goto loop_error;
                        }
                        if ((int)cur_meta.out_w != out_w || (int)cur_meta.out_h != out_h) {
                            av_log(nullptr, AV_LOG_ERROR,
                                   "transcode: 第 %zu 帧尺寸与首帧不一致(%ux%u vs %dx%d)\n",
                                   i + 1, cur_meta.out_w, cur_meta.out_h, out_w, out_h);
                            raw_pool.cancel();
                            raw_pool.stop();
                            result = kTranscodeInvalidInput;
                            goto loop_error;
                        }
                        ret = write_rust_video_pkt(i, rs_pkt_ptr, rs_pkt_len);
                        if (ret < 0) {
                            raw_pool.cancel();
                            raw_pool.stop();
                            goto loop_error;
                        }
                    }
                    if (audio_ic && astream >= 0 && audio_mode != "drop") {
                        const int audio_ret = pump_zip_audio((int64_t)i, false);
                        if (audio_ret == 1) {
                            if (raw_pool_started) { raw_pool.cancel(); raw_pool.stop(); }
                            result = 1;
                            goto done;
                        }
                        if (audio_ret < 0) {
                            ret = audio_ret;
                            if (raw_pool_started) { raw_pool.cancel(); raw_pool.stop(); }
                            goto loop_error;
                        }
                    }
                }
                if (raw_pool_started) raw_pool.stop();
#endif
            } else if (use_rust_yuv) {
#if defined(PRF_HAS_RUST_DNG_ENGINE) && PRF_HAS_RUST_DNG_ENGINE
                // Rust 条带融合 RAW → YUV 直喂编码器主循环(H.265 / H.264 / VP9):
                //   * 首帧(i=0)直接送 init 阶段已解好的 seed_frame.avf 进 encode_out;
                //   * 剩余帧(1..N-1)由 3 线程 FrameQueue 预读原始字节,
                //     主线程调用 prf_rs_decode_{dng,mcraw}_yuv 并行直写可复用 sframe 后送硬编/软编。
                proresforge::FrameQueue<std::vector<uint8_t>> raw_pool;
                bool raw_pool_started = false;
                if (total_frames > 1) {
                    auto read_fn = [&](size_t idx, std::vector<uint8_t> &out_raw,
                                       std::string &e) -> int {
                        return read_raw_frame(idx + 1, out_raw, e);
                    };
                    const int io_threads = (total_frames > 3) ? 3 : ((total_frames > 2) ? 2 : 1);
                    const size_t io_depth = (total_frames > 3) ? 3 : 2;
                    if (!raw_pool.start(total_frames - 1, read_fn, io_threads, io_depth)) {
                        av_log(nullptr, AV_LOG_ERROR,
                               "transcode: Rust RAW->YUV 预读队列启动失败: %s\n",
                               raw_pool.last_error().c_str());
                        result = AVERROR(EIO);
                        goto done;
                    }
                    raw_pool_started = true;
                }

                std::vector<uint8_t> raw_buf;
                for (size_t i = 0; i < total_frames; i++) {
                    if (g_cancel.load(std::memory_order_relaxed)) {
                        if (raw_pool_started) { raw_pool.cancel(); raw_pool.stop(); }
                        result = 1;
                        goto done;
                    }
                    if (i == 0) {
                        av_frame_unref(vp.sframe);
                        av_frame_move_ref(vp.sframe, seed_frame.avf);
                        av_frame_free(&seed_frame.avf);
                    } else {
                        std::string e;
                        int rc = raw_pool.next(raw_buf, e);
                        if (rc != proresforge::FrameQueue<std::vector<uint8_t>>::kNextOk) {
                            if (rc == proresforge::FrameQueue<std::vector<uint8_t>>::kNextCancelled) {
                                raw_pool.cancel();
                                raw_pool.stop();
                                result = 1;
                                goto done;
                            }
                            av_log(nullptr, AV_LOG_ERROR,
                                   "transcode: Rust RAW->YUV 序列读取失败(第 %zu 帧): %s\n",
                                   i + 1, e.c_str());
                            raw_pool.cancel();
                            raw_pool.stop();
                            result = kTranscodeInvalidInput;
                            goto loop_error;
                        }
                        if (!vp.sframe->buf[0] || !av_frame_is_writable(vp.sframe) ||
                            vp.sframe->format != enc->pix_fmt ||
                            vp.sframe->width != out_w || vp.sframe->height != out_h) {
                            av_frame_unref(vp.sframe);
                            vp.sframe->format = enc->pix_fmt;
                            vp.sframe->width = out_w;
                            vp.sframe->height = out_h;
                            ret = av_frame_get_buffer(vp.sframe, 32);
                            if (ret < 0) {
                                raw_pool.cancel();
                                raw_pool.stop();
                                goto loop_error;
                            }
                        }
                        PrfRsFrameMeta cur_meta{};
                        char rs_err[256] = {0};
                        const int32_t erc = mcraw_src
                            ? prf_rs_decode_mcraw_yuv(
                                  rs_guard.sess, mcraw_guard.mc,
                                  raw_buf.data(), raw_buf.size(),
                                  rs_pix_fmt,
                                  vp.sframe->data[0], (size_t)vp.sframe->linesize[0],
                                  vp.sframe->data[1], (size_t)vp.sframe->linesize[1],
                                  vp.sframe->data[2], (size_t)vp.sframe->linesize[2],
                                  &cur_meta, rs_err, sizeof(rs_err))
                            : prf_rs_decode_dng_yuv(
                                  rs_guard.sess, raw_buf.data(), raw_buf.size(),
                                  rs_pix_fmt,
                                  vp.sframe->data[0], (size_t)vp.sframe->linesize[0],
                                  vp.sframe->data[1], (size_t)vp.sframe->linesize[1],
                                  vp.sframe->data[2], (size_t)vp.sframe->linesize[2],
                                  &cur_meta, rs_err, sizeof(rs_err));
                        if (erc != PRF_RS_OK) {
                            av_log(nullptr, AV_LOG_ERROR,
                                   "transcode: Rust %s->YUV 解码失败(第 %zu 帧, rc=%d): %s\n",
                                   mcraw_src ? "MCRAW" : "DNG",
                                   i + 1, erc, rs_err[0] ? rs_err : "unknown");
                            raw_pool.cancel();
                            raw_pool.stop();
                            result = kTranscodeInvalidInput;
                            goto loop_error;
                        }
                        if ((int)cur_meta.out_w != out_w || (int)cur_meta.out_h != out_h) {
                            av_log(nullptr, AV_LOG_ERROR,
                                   "transcode: 第 %zu 帧尺寸与首帧不一致(%ux%u vs %dx%d)\n",
                                   i + 1, cur_meta.out_w, cur_meta.out_h, out_w, out_h);
                            raw_pool.cancel();
                            raw_pool.stop();
                            result = kTranscodeInvalidInput;
                            goto loop_error;
                        }
                        vp.sframe->color_range = AVCOL_RANGE_MPEG;
                        vp.sframe->colorspace = v_ost->codecpar->color_space;
                        vp.sframe->color_primaries = v_ost->codecpar->color_primaries;
                        vp.sframe->color_trc = v_ost->codecpar->color_trc;
                    }
                    if (vp.fx.active) {
                        pf_apply_fx_frame(vp.sframe, vp.fx, (uint32_t)vp.frames);
                    }
                    vp.sframe->pts = (int64_t)i;
                    ret = encode_out(&vp);
                    if (ret < 0) {
                        if (raw_pool_started) { raw_pool.cancel(); raw_pool.stop(); }
                        goto loop_error;
                    }
                    vp.frames++;
                    double pct = (vp.rep.total > 0)
                        ? (100.0 * (double)vp.frames / (double)vp.rep.total)
                        : 0.0;
                    if (pct > 100.0) pct = 100.0;
                    vp.rep((int)(pct + 0.5), "decode", vp.frames);

                    if (audio_ic && astream >= 0 && audio_mode != "drop") {
                        const int audio_ret = pump_zip_audio((int64_t)i, false);
                        if (audio_ret == 1) {
                            if (raw_pool_started) { raw_pool.cancel(); raw_pool.stop(); }
                            result = 1;
                            goto done;
                        }
                        if (audio_ret < 0) {
                            ret = audio_ret;
                            if (raw_pool_started) { raw_pool.cancel(); raw_pool.stop(); }
                            goto loop_error;
                        }
                    }
                }
                if (raw_pool_started) raw_pool.stop();
#endif
            } else {
            int spec_dng_threads = (int)spec.get_l(SpecKeys::kDngThreads, 0LL);
            int spec_dng_depth = (int)spec.get_l(SpecKeys::kDngDepth, 0LL);
            if (spec_dng_threads < 0) spec_dng_threads = 0;
            if (spec_dng_depth < 0) spec_dng_depth = 0;
            const DngParallel par =
                dng_parallel_params(spec_dng_threads, spec_dng_depth, zip_w, zip_h);
            // Rust GBRP16 路径内部已用 Rayon 全核并行，外部 FrameQueue 固定 1 worker 避免争用单 Session。
            const int gbrp_workers = 1;
            av_log(nullptr, AV_LOG_INFO,
                   "transcode: %s Rust GBRP16 解码 %zu 帧:%d 队列线程 / 预取深度 %d(源 %dx%d, MemAvailable=%lldMiB, 预算=%lldMiB, specThreads=%d)",
                   mcraw_src ? "mcraw(GBRP16)" : "dngzip(GBRP16)",
                   total_frames, gbrp_workers, par.depth, zip_w, zip_h,
                   (long long)(par.mem_avail_bytes / (1024LL * 1024LL)),
                   (long long)(par.budget_bytes / (1024LL * 1024LL)),
                   spec_dng_threads);

            auto decode_fn = [&](size_t i, DngAvFrame &out, std::string &e) -> int {
                if (!out.avf) {
                    out.avf = av_frame_alloc();
                    if (!out.avf) {
                        e = "RAW: av_frame_alloc 失败";
                        return -1;
                    }
                }
                if (read_raw_frame(i, out.raw, e) != 0) return -1;
                int fw = 0, fh = 0;
#if defined(PRF_HAS_RUST_DNG_ENGINE) && PRF_HAS_RUST_DNG_ENGINE
                if (!raw_gbrp_guard.sess) {
                    e = "RAW Rust GBRP16 session not initialized";
                    return -1;
                }
                const int rc = mcraw_src
                    ? mcraw_decode_to_gbrp16_frame(
                          raw_gbrp_guard.sess, mcraw_guard.mc,
                          out.raw.data(), out.raw.size(), dngq, out.avf,
                          fw, fh, e, &dng_pool_hits, &dng_pool_misses)
                    : dng_decode_to_gbrp16_frame_rs(
                          raw_gbrp_guard.sess,
                          out.raw.data(), out.raw.size(), dngq, out.avf,
                          fw, fh, e, &dng_pool_hits, &dng_pool_misses);
                if (rc != 0) return -1;
#else
                e = "RAW decoding requires Rust engine (PRF_HAS_RUST_DNG_ENGINE=1)";
                return -1;
#endif
                if (fw != zip_w || fh != zip_h) {
                    e = "第 " + std::to_string(i + 1) + " 帧尺寸与首帧不一致(" +
                        std::to_string(fw) + "x" + std::to_string(fh) + " vs " +
                        std::to_string(zip_w) + "x" + std::to_string(zip_h) + ")";
                    return -1;
                }
                out.w = fw;
                out.h = fh;
                return 0;
            };

            proresforge::FrameQueue<DngAvFrame> pool;
            if (have_seed) {
                if (!pool.seed(std::move(seed_frame))) {
                    av_log(nullptr, AV_LOG_WARNING,
                           "transcode: RAW 首帧 seed 被拒(已启动/重复 seed?),退回全量解码\n");
                }
            }
            if (!pool.start(total_frames, decode_fn, gbrp_workers, (size_t)par.depth)) {
                av_log(nullptr, AV_LOG_ERROR, "transcode: DNG 解码队列启动失败: %s\n",
                       pool.last_error().c_str());
                result = AVERROR(EIO);
                goto done;
            }

            DngAvFrame df;
            for (size_t i = 0; i < total_frames; i++) {
                if (g_cancel.load(std::memory_order_relaxed)) {
                    pool.cancel();
                    pool.stop();
                    result = 1;
                    goto done;
                }
                std::string e;
                int rc = pool.next(df, e);
                if (rc != proresforge::FrameQueue<DngAvFrame>::kNextOk) {
                    // L-5:区分「取消」/「队列空(正常收尾)」/失败。队列在上面的
                    // 固定 i < total_frames 循环里不可能提前取空;万一出现,那是
                    // 派帧侧的 bug,不能当取消显给用户,按失败报。
                    if (rc == proresforge::FrameQueue<DngAvFrame>::kNextCancelled) {
                        av_log(nullptr, AV_LOG_ERROR,
                               "transcode: DNG 序列解码被取消(第 %zu 帧): %s\n", i + 1, e.c_str());
                        pool.cancel();
                        pool.stop();
                        result = 1;
                        goto done;
                    }
                    if (rc == proresforge::FrameQueue<DngAvFrame>::kNextDrained) {
                        av_log(nullptr, AV_LOG_ERROR,
                               "transcode: DNG 序列帧数不足(第 %zu 帧时队列已空): %s\n",
                               i + 1, e.c_str());
                        pool.cancel();
                        pool.stop();
                        result = kTranscodeInvalidInput;   // 不静默跳帧(契约 §10.3)
                        goto loop_error;
                    }
                    av_log(nullptr, AV_LOG_ERROR, "transcode: DNG 序列解码失败(第 %zu 帧): %s\n",
                           i + 1, e.c_str());
                    pool.cancel();
                    pool.stop();
                    result = kTranscodeInvalidInput;   // 不静默跳帧(契约 §10.3)
                    goto loop_error;
                }
                if (!df.avf) {
                    av_log(nullptr, AV_LOG_ERROR,
                           "transcode: DNG 第 %zu 帧 AVFrame 为空\n", i + 1);
                    pool.cancel();
                    pool.stop();
                    result = kTranscodeInvalidInput;
                    goto loop_error;
                }
                // pts 始终由消费端赋(worker 不碰时间轴);keep=true 让 buffersrc 只 clone
                // 引用,帧缓冲随 df 下一轮 swap 回环复用。
                df.avf->pts = (int64_t)i;
                ret = push_frame(&vp, df.avf, true);
                if (ret < 0) {
                    pool.cancel();
                    pool.stop();
                    goto loop_error;
                }
                if (audio_ic && astream >= 0 && audio_mode != "drop") {
                    const int audio_ret = pump_zip_audio((int64_t)i, false);
                    if (audio_ret == 1) {
                        pool.cancel();
                        pool.stop();
                        result = 1;
                        goto done;
                    }
                    if (audio_ret < 0) {
                        ret = audio_ret;
                        pool.cancel();
                        pool.stop();
                        goto loop_error;
                    }
                }
            }
            pool.stop();   // 正常收尾:join 掉还在收尾的工作线程(此时队列应已空)
            av_log(nullptr, AV_LOG_INFO,
                   "transcode: DNG 零拷贝 AVFrame(depth=%d):原地复用 %lld 帧 / 分配 %lld 帧",
                   par.depth, (long long)dng_pool_hits.load(),
                   (long long)dng_pool_misses.load());
            } // end if (use_rust_prores) ... else LibRaw+FFmpeg

            if (!audio_eof && audio_ic && astream >= 0 && audio_mode != "drop") {
                ret = pump_zip_audio((int64_t)total_frames, true);
                if (ret == 1) {
                    result = 1;
                    goto done;
                }
                if (ret < 0) {
                    goto loop_error;
                }
                if (audio_packet_pending) {
                    audio_packet_pending = false;
                }
            }
            if (audio_copy && bsf) {
                ret = pf_bsf_send_drain(bsf, oc, a_ost, nullptr, apkt, &g_cancel);
                if (ret == 1) { result = 1; goto done; }
                if (ret < 0 && ret != AVERROR_EOF) goto loop_error;
            }
            if (audio_aac && adec) {

                while (true) {
                    ret = avcodec_send_packet(adec, nullptr);
                    if (ret != AVERROR(EAGAIN)) break;
                    ret = pump_audio_dec(&ap);
                    if (ret < 0) goto loop_error;
                }
                if (ret < 0 && ret != AVERROR_EOF) goto loop_error;
                ret = pump_audio_dec(&ap);
                if (ret < 0) goto loop_error;
            }
        } else {

        // Trim 起点快速 seek（关键帧向后回退，随后由 push_decoded/pump_audio_dec 精确丢弃前置帧）
        if (edit.trim.active && edit.trim.start_us > 0) {
            const AVRational utb{1, AV_TIME_BASE};
            const int64_t seek_ts = av_rescale_q(edit.trim.start_us, utb, v_ist->time_base);
            if (av_seek_frame(ic, vstream, seek_ts, AVSEEK_FLAG_BACKWARD) >= 0) {
                if (dec) avcodec_flush_buffers(dec);
                if (adec) avcodec_flush_buffers(adec);
                for (auto &et : extra_tracks) {
                    if (et.ap.dec) avcodec_flush_buffers(et.ap.dec);
                }
            }
        }

        bool eof_seen = false;
        bool audio_reported = false;
        while (true) {
            if (g_cancel.load(std::memory_order_relaxed)) {
                result = 1;
                goto done;
            }
            const bool trim_all_done = vp.trim_done && (!audio_aac || !adec || ap.trim_done);
            ret = trim_all_done ? AVERROR_EOF : av_read_frame(ic, pkt);
            if (ret < 0) {
                // 只有真正的 EOF 才能进入解码器冲刷；I/O 错误、EAGAIN 等
                // 不能被误当成输入结束，否则会把截断/读失败输入报告成成功。
                if (ret != AVERROR_EOF) goto loop_error;
                if (eof_seen) break; // 第二次读到尾:结束
                eof_seen = true;
                // 冲刷解码器 → filtergraph(注意:滤镜图的 EOF 要等解码器缓帧
                // 全部推入后才能打,否则 push_decoded 会撞上 buffersrc 的 EOF → EINVAL)
                if (dec) {
                    while (true) {
                        ret = avcodec_send_packet(dec, nullptr);
                        if (ret != AVERROR(EAGAIN)) break;
                        const int pump_ret = pump_decoder(&vp);
                        if (pump_ret < 0) { ret = pump_ret; goto loop_error; }
                        // pump 成功只排空已有帧;NULL 仍未被接受,必须重送。
                    }
                    if (ret < 0 && ret != AVERROR_EOF) goto loop_error;
                }
                if (audio_aac && adec && aenc && swr && aframe_in) {
                    while (true) {
                        ret = avcodec_send_packet(adec, nullptr);
                        if (ret != AVERROR(EAGAIN)) break;
                        const int pump_ret = pump_audio_dec(&ap);
                        if (pump_ret < 0) { ret = pump_ret; goto loop_error; }
                        // 同上:不要让 pump 的 0 覆盖 send 的 EAGAIN。
                    }
                    if (ret < 0 && ret != AVERROR_EOF) goto loop_error;
                }
                if (dec) {
                    ret = pump_decoder(&vp);
                    if (ret < 0) goto loop_error;
                }
                if (audio_aac && adec && aenc && swr && aframe_in) {
                    ret = pump_audio_dec(&ap);
                    if (ret < 0) goto loop_error;
                }
                if (bsf) {
                    ret = pf_bsf_send_drain(bsf, oc, a_ost, nullptr, apkt, &g_cancel);
                    if (ret == 1) { result = 1; goto done; }
                    if (ret < 0 && ret != AVERROR_EOF) goto loop_error;
                }
                continue;
            }

            int si = pkt->stream_index;
            if (vstream >= 0 && si == vstream) {
                // ---- 视频 ----
                while (true) {
                    ret = avcodec_send_packet(dec, pkt);
                    if (ret != AVERROR(EAGAIN)) break;
                    const int pump_ret = pump_decoder(&vp);
                    if (pump_ret < 0) {
                        ret = pump_ret;
                        av_packet_unref(pkt);
                        goto loop_error;
                    }
                }
                av_packet_unref(pkt);
                if (ret == AVERROR_EOF) continue;
                if (ret < 0) goto loop_error;
                ret = pump_decoder(&vp);
                if (ret < 0) goto loop_error;
            } else if (astream >= 0 && si == astream && audio_copy && a_ost) {
                // ---- 音频直通 ----
                av_packet_rescale_ts(pkt, a_ist->time_base, a_ost->time_base);
                pkt->stream_index = a_ost->index;
                if (bsf) {
                    ret = pf_bsf_send_drain(bsf, oc, a_ost, pkt, apkt, &g_cancel);
                    av_packet_unref(pkt);
                    if (ret == 1) { result = 1; goto done; }
                    if (ret == AVERROR_EOF) continue;
                    if (ret < 0) goto loop_error;
                } else {
                    ret = av_interleaved_write_frame(oc, pkt);
                    av_packet_unref(pkt);
                    if (ret < 0) goto loop_error;
                }
                if (!audio_reported) {
                    audio_reported = true;
                    vp.rep(-1, "audio", vp.frames);
                }
            } else if (astream >= 0 && si == astream && audio_aac && adec) {
                // ---- 音频转码 ----
                while (true) {
                    ret = avcodec_send_packet(adec, pkt);
                    if (ret != AVERROR(EAGAIN)) break;
                    const int pump_ret = pump_audio_dec(&ap);
                    if (pump_ret < 0) {
                        ret = pump_ret;
                        av_packet_unref(pkt);
                        goto loop_error;
                    }
                }
                av_packet_unref(pkt);
                if (ret == AVERROR_EOF) continue;
                if (ret < 0) goto loop_error;
                ret = pump_audio_dec(&ap);
                if (ret < 0) goto loop_error;
                if (!audio_reported) {
                    audio_reported = true;
                    vp.rep(-1, "audio", vp.frames);
                }
            } else {
                bool handled_extra = false;
                for (auto &et : extra_tracks) {
                    if (si != et.ist_idx) continue;
                    handled_extra = true;
                    if (et.copy && et.ost) {
                        av_packet_rescale_ts(pkt, et.ist->time_base, et.ost->time_base);
                        pkt->stream_index = et.ost->index;
                        if (et.bsf) {
                            ret = pf_bsf_send_drain(et.bsf, oc, et.ost, pkt, et.ap.pkt, &g_cancel);
                            av_packet_unref(pkt);
                            if (ret == 1) { result = 1; goto done; }
                            if (ret == AVERROR_EOF) break;
                            if (ret < 0) goto loop_error;
                        } else {
                            ret = av_interleaved_write_frame(oc, pkt);
                            av_packet_unref(pkt);
                            if (ret < 0) goto loop_error;
                        }
                    } else if (et.aac && et.ap.dec) {
                        while (true) {
                            ret = avcodec_send_packet(et.ap.dec, pkt);
                            if (ret != AVERROR(EAGAIN)) break;
                            const int pump_ret = pump_audio_dec(&et.ap);
                            if (pump_ret < 0) {
                                ret = pump_ret;
                                av_packet_unref(pkt);
                                goto loop_error;
                            }
                        }
                        av_packet_unref(pkt);
                        if (ret == AVERROR_EOF) break;
                        if (ret < 0) goto loop_error;
                        ret = pump_audio_dec(&et.ap);
                        if (ret < 0) goto loop_error;
                    } else {
                        av_packet_unref(pkt);
                    }
                    break;
                }
                if (!handled_extra) av_packet_unref(pkt);
            }
        }

        } // end if (zip_src) ... else 普通容器主循环

        // ---------------- flush 编码器 ----------------
        if (result == 0) vp.rep(100, "decode", vp.frames);
        // 滤镜图 EOF:解码器缓帧已全部推入,现在关掉输入并排空滤镜内部
        // 缓存的帧(fps/scale 等滤镜在 EOF 时才吐出尾帧)。重复 EOF 安全。
        if (vp.fsrc) {
            // EOF:返回值 <0 只是「输入已被关闭/已 EOF 过」,不是致命错误;
            // 真正要判断的是紧接着的 drain_graph(尾帧排空失败才算错)。
            ret = av_buffersrc_add_frame_flags(vp.fsrc, nullptr, 0);
            if (ret < 0 && ret != AVERROR_EOF) {
                result = ret;
                goto done;
            }
            ret = drain_graph(&vp);
            if (ret < 0) {
                result = ret;
                goto done;
            }
        }
        if (enc) {
            // 收尾 flush(视频):send NULL 被拒时排空重试、零进展封顶、取消自看
            // 等不变量收敛在 flush_encoder(R10-5/R12-3,见 enc_send_retry 注释)。
            // 路由与被替换的旧实现逐项对齐:send 失败走 loop_error(尽力写尾),
            // receive/写盘失败与零进展触顶置 result 后直接 done —— 绝不把截断的
            // 音/视频流报成「成功」。
            int ferr = 0;
            switch (flush_encoder(enc, oc, v_ost, pkt, &g_cancel, &ferr)) {
            case kFlushOk: break;
            case kFlushCancel: result = 1; goto done; // 与主循环取消点同一返回码
            case kFlushStall:
            case kFlushDrainErr: result = ferr; goto done;
            case kFlushSendErr: result = ferr; goto loop_error;
            }
        }
        if (audio_aac && aenc) {
            // 收尾 flush(AAC):与视频共用 flush_encoder,差异只在编码器/流/包。
            int ferr = 0;
            switch (flush_encoder(aenc, oc, a_ost, apkt, &g_cancel, &ferr)) {
            case kFlushOk: break;
            case kFlushCancel: result = 1; goto done;
            case kFlushStall:
            case kFlushDrainErr: result = ferr; goto done;
            case kFlushSendErr: result = ferr; goto loop_error;
            }
        }
        for (auto &et : extra_tracks) {
            if (et.copy && et.bsf && et.ost) {
                ret = pf_bsf_send_drain(et.bsf, oc, et.ost, nullptr, et.ap.pkt, &g_cancel);
                if (ret == 1) { result = 1; goto done; }
                if (ret < 0 && ret != AVERROR_EOF) goto loop_error;
            }
            if (et.aac && et.ap.dec && et.ap.enc) {
                while (true) {
                    ret = avcodec_send_packet(et.ap.dec, nullptr);
                    if (ret != AVERROR(EAGAIN)) break;
                    ret = pump_audio_dec(&et.ap);
                    if (ret < 0) goto loop_error;
                }
                if (ret < 0 && ret != AVERROR_EOF) goto loop_error;
                ret = pump_audio_dec(&et.ap);
                if (ret < 0) goto loop_error;
                int ferr = 0;
                switch (flush_encoder(et.ap.enc, oc, et.ost, et.ap.pkt, &g_cancel, &ferr)) {
                case kFlushOk: break;
                case kFlushCancel: result = 1; goto done;
                case kFlushStall:
                case kFlushDrainErr: result = ferr; goto done;
                case kFlushSendErr: result = ferr; goto loop_error;
                }
            }
        }
        if (result == 0) vp.rep(100, "audio", vp.frames);
    }

    // ---------------- 写文件尾 + faststart ----------------
    if (!oc) {
        result = AVERROR(EINVAL);
        goto done;
    }
    ret = av_write_trailer(oc);
    trailer_written = true;   // 已调用(仅此一次;faststart 只在此之后进行)
    if (ret < 0) {
        result = ret;
        goto done;
    }
    // 自定义 AVIO 的残留 buffer 必须手动 flush(avformat 不会替我们 flush)
    if (out_pb) avio_flush(out_pb);
    vp.rep(0, "finalize", vp.frames);

    // 释放输出上下文(自定义 pb 不随之关闭,下面显式释放)
    avformat_free_context(oc);
    oc = nullptr;
    fd_io_free_avio(&out_pb, &out_buf);

    if (faststart > 0 && !used_reserved_moov && fam && trailer_written) {
        const char *cn = fam->container;
        if (is_faststart_container(cn)) {
            // P1-03:faststart 失败必须可观测、可判定,不能伪装成已完成。
            // faststart_move_moov 内部已在「搬移后重新扫描顶层 box」自检
            // ([ftyp][moov]、偏移/尺寸/总长度),这里的职责是把任何失败升级为
            // 任务失败:AV_LOG_ERROR 带阶段/errno/输出长度/失败点,并把 result
            // 置非 0 —— 由下面 done 的既有错误清理 vp.rep(-1, "error") 上报,
            // Kotlin 侧删除输出文件,最终不留下可被误认为成品的半搬移文件。
            // 不补写 trailer(已写过且仅此一次),不改既有清理流程。
            FaststartFail fsf;
            if (!faststart_move_moov(&out_ctx, &fsf)) {
                char ebuf[80];
                if (fsf.err != 0)
                    snprintf(ebuf, sizeof(ebuf), "%d(%s)", fsf.err, std::strerror(fsf.err));
                else
                    snprintf(ebuf, sizeof(ebuf), "n/a");
                av_log(nullptr, AV_LOG_ERROR,
                       "transcode: faststart 失败(stage=moov-move, point=%s, errno=%s, "
                       "out_len=%lld, out_ctx.size=%lld):按失败收尾,不伪装完成\n",
                       fsf.point ? fsf.point : "unknown", ebuf,
                       (long long)out_fd_len(out_ctx.fd), (long long)out_ctx.size);
                if (result == 0) result = AVERROR(EIO);
            }
        }
    }

    if (result == 0) vp.rep(100, "done", vp.frames);
    goto done;

loop_error:
    // 主循环出错:尽量把尾写完,让输出尽量可播,再返回错误码。
    // (旧代码在这里置 loop_error,但变量声明已被删——编译器抓到的漏网点,正好删掉。)
    if (result == 0) result = ret;
    if (enc) {
        // 尽力而为:单次 send + 一轮排空(enc_drain_write),不重试、不看取消;
        // 错误只在 result 意外为 0 时补填(入口已保证 result != 0,守卫按旧代码保留)。
        ret = avcodec_send_frame(enc, nullptr);
        if (ret >= 0 || ret == AVERROR(EAGAIN) || ret == AVERROR_EOF) {
            ret = enc_drain_write(enc, oc, v_ost, pkt, nullptr, nullptr);
            if (ret < 0 && ret != AVERROR(EAGAIN) && ret != AVERROR_EOF &&
                result == 0) {
                result = ret;
            }
        } else if (result == 0) {
            result = ret;
        }
    }
    if (audio_aac && aenc) {
        ret = avcodec_send_frame(aenc, nullptr);
        if (ret >= 0 || ret == AVERROR(EAGAIN) || ret == AVERROR_EOF) {
            ret = enc_drain_write(aenc, oc, a_ost, apkt, nullptr, nullptr);
            if (ret < 0 && ret != AVERROR(EAGAIN) && ret != AVERROR_EOF &&
                result == 0) {
                result = ret;
            }
        } else if (result == 0) {
            result = ret;
        }
    }
    if (oc) {
        if (av_write_trailer(oc) == 0 && out_pb) {
            avio_flush(out_pb);
        }
        // 错误收尾路径也(且仅)在这里调一次 trailer;打标记后 faststart 才允许跑,
        // 调用顺序本身保证 av_write_trailer 绝不会因 faststart 被重复调用。
        trailer_written = true;
        avformat_free_context(oc);
        oc = nullptr;
        fd_io_free_avio(&out_pb, &out_buf);
        // 错误收尾路径的 faststart:保留 best-effort 尝试(此时 trailer 已写过,
        // 上面 trailer_written 为真),让错误输出也尽量可播;但铁律:
        //   * 绝不重复 av_write_trailer(moov 只能来自这唯一一次 trailer);
        //   * 只写 AV_LOG_WARNING(同样带 errno/输出长度/阶段),不改 result
        //     —— 原始错误是任务结果,绝不被 faststart 覆盖;
        //   * 不产生二次异常(纯日志 + 局部栈变量,无分配无抛出)。
        if (faststart > 0 && !used_reserved_moov && fam && trailer_written) {
            const char *cn = fam->container;
            if (is_faststart_container(cn)) {
                FaststartFail fsf;
                if (!faststart_move_moov(&out_ctx, &fsf)) {
                    char ebuf[80];
                    if (fsf.err != 0)
                        snprintf(ebuf, sizeof(ebuf), "%d(%s)", fsf.err, std::strerror(fsf.err));
                    else
                        snprintf(ebuf, sizeof(ebuf), "n/a");
                    av_log(nullptr, AV_LOG_WARNING,
                           "transcode: faststart 失败(stage=moov-move, point=%s, errno=%s, "
                           "out_len=%lld, out_ctx.size=%lld):错误收尾路径仅告警,原始错误不变\n",
                           fsf.point ? fsf.point : "unknown", ebuf,
                           (long long)out_fd_len(out_ctx.fd), (long long)out_ctx.size);
                }
            }
        }
    }

done:
    // ---------------- 统一清理 ----------------
    // 先释放依赖借用 fd_in 的 Rust 句柄(含 DngZip),再 close(fd_in)。
    dngzip.close();
#if defined(PRF_HAS_RUST_DNG_ENGINE) && PRF_HAS_RUST_DNG_ENGINE
    rs_guard.reset();
    raw_gbrp_guard.reset();
    mcraw_guard.reset();
#endif
    // fd 是 Kotlin detachFd() 移交过来的所有权(契约 §2),native 用完必须 close;
    // 此处是正常路径唯一出口:close 后置 -1(函数入口的 FdGuard 随之变 no-op,
    // 异常出口由守卫兜底),绝不 double-close。
    if (fd_in_owned >= 0) { close(fd_in_owned); fd_in_owned = -1; }
    if (fd_out_owned >= 0) { close(fd_out_owned); fd_out_owned = -1; }
    if (oc) avformat_free_context(oc);
    fd_io_free_avio(&out_pb, &out_buf);
    fd_io_free_input(&ic, &in_ctx, &in_pb, &in_buf);
    if (audio_ic && audio_ic != ic) {
        mem_io_free_input(&audio_ic, &audio_in_ctx, &audio_in_pb, &audio_in_buf);
    }
    dng_audio_buf.clear();
    if (vp.g) avfilter_graph_free(&vp.g);
    if (enc) avcodec_free_context(&enc);
    if (dec) avcodec_free_context(&dec);
    if (aenc) avcodec_free_context(&aenc);
    if (adec) avcodec_free_context(&adec);
    if (swr) swr_free(&swr);
    if (bsf) av_bsf_free(&bsf);
    if (pkt) av_packet_free(&pkt);
    if (apkt) av_packet_free(&apkt);
    if (zip_audio_pkt) av_packet_free(&zip_audio_pkt);
    if (dframe) av_frame_free(&dframe);
    if (sframe) av_frame_free(&sframe);
    if (aframe_in) av_frame_free(&aframe_in);
    if (aframe_out) av_frame_free(&aframe_out);
    if (ap.ffilt) av_frame_free(&ap.ffilt);
    if (ap.afg) avfilter_graph_free(&ap.afg);
    if (ap.afifo) av_audio_fifo_free(ap.afifo);
    for (auto &et : extra_tracks) extra_audio_track_free(et);
    extra_tracks.clear();

    if (result != 0 && result != 1) {
        vp.rep(-1, "error", vp.frames);
    }
    if (owns_lifecycle) end_transcode();
    return result;
}

} // namespace proresforge
