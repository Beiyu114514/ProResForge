// strspec.h
//
// 转码参数 spec 的 k=v 解析器(header-only,纯 C++,不依赖 FFmpeg)。
//
// spec 是一份以 '\n' 分隔的 key=value 文本,由 Kotlin 侧 FFmpeg.Spec 序列化得到,
// 形如(键名集合见 SpecKeys,与契约 INTERFACES.md §3 逐字一致):
//
//   specver=1                  # 协议版本(首行;缺省视为 1,未知版本整份拒绝)
//   vcodec=libx264
//   pixfmt=yuv420p
//   w=1920
//   h=1080
//   fpsnum=30
//   fpsden=1
//   rc=crf
//   crf=20
//   bitrate=8000000
//   gop=2
//   profile=
//   lut=/data/user/0/com.proresforge.app/cache/luts/<sha>.cube
//   lutint=1.0
//   scale=lanczos
//   rotate=auto
//   cspace=
//   cprim=
//   ctrc=
//   audio=copy
//   faststart=1
//   title=
//   src=dngzip              # RAW 序列源(dngzip / mcraw / mcraw_noshade),见契约 §10/§12;缺省 = 普通容器
//   dngq=1                  # 0 快速/1 均衡/2 精细(仅 RAW 序列源有效)
//   dngcolor=camera         # camera/auto/d65(仅 RAW 序列源有效)
//   dngmap=none             # none/applelog(仅 RAW 序列源有效)
//
// 约定:
//   * 键名区分大小写;value 可以含 '='(只按第一个 '=' 切分)。
//   * value 不含换行;text 里的行可以带 '\r'(回车),由 trim 去掉。
//   * 缺失的键通过 get 返回空串 / get_i、get_d 返回 fallback(不抛异常、不崩溃)。
//   * 查找是线性扫描(O(n),n<=37,与下方 kAll 的键数一致),转码全程只解析一次,足够快。
//
// 注意:Kotlin 侧的 Spec → 文本序列化必须使用同一份键名(见 SpecKeys),
// 这里任何改动都会破坏 Kotlin/C++ 的契约,不要单独增删键。
#ifndef PRORESFORGE_STRSPEC_H
#define PRORESFORGE_STRSPEC_H

#include <string>
#include <vector>
#include <cstdlib>
#include <cstdint>
#include <cstdio>

namespace proresforge {

// >>> BEGIN GENERATED: SpecKeys struct (spec/spec_keys.json via scripts/gen-spec-keys.py) -->
// 与契约 INTERFACES.md §3 表完全一致的键名清单(不得增删;由 spec/spec_keys.json 生成)。
// Kotlin 侧 SpecBuilder 逐字使用这些名字(投影见 engine/SpecKeys.kt)。
struct SpecKeys {
    static constexpr int kProtocolVersion = 1; // 当前 spec 协议版本
    static const char *kSpecVersion; // specver  spec 协议版本,当前恒为 `1`;缺省视为 `1`(向后兼容),其他值或非法值整份 spec 拒绝(`Spec::parse` 返回 false,转码返回 2)
    static const char *kVideoCodec; // vcodec  首选编码器名,见 §3.2 fallback 链
    static const char *kPixFmt; // pixfmt  输出像素格式:`yuv420p` / `yuv420p10le` / `yuv422p10le`
    static const char *kWidth; // w  输出宽度,0 = 保持源宽高(仍按 rotate/显示矩阵修正方向)
    static const char *kHeight; // h  输出高度,0 = 保持源宽高(同上)
    static const char *kFpsNum; // fpsnum  输出帧率分子;与 `fpsden` 同为 0 表示源帧率,否则用 `fps` filter 固定
    static const char *kFpsDen; // fpsden  输出帧率分母
    static const char *kRateControl; // rc  `crf`(质量优先) / `bitrate`(目标码率) / `q`(VP9 CQ)
    static const char *kCrf; // crf  rc=crf 时使用
    static const char *kBitrate; // bitrate  rc=bitrate 时(bps)
    static const char *kGopSeconds; // gop  关键帧间隔秒,0 = 编码器默认(换算成帧数给编码器)
    static const char *kProfile; // profile  可空,如 `high` `main` `main10`
    static const char *kLut; // lut  LUT 绝对路径(cacheDir),空 = 不应用 LUT
    static const char *kLutIntensity; // lutint  0.0~1.0,<1 时用 split+blend 与原帧混合;仅在 `lut` 行存在时写(无 LUT 时 `lut`/`lutint` 两行都省略,B11)
    static const char *kScaleFlags; // scale  `lanczos`(默认) / `bicubic` / `fast_bilinear`
    static const char *kRotate; // rotate  `auto`(按显示矩阵,ProRes 常见) / `0` / `90` / `180` / `270`
    static const char *kColorSpace; // cspace  可空输出色彩空间标签(如 `bt709`,记入流 metadata,不转换)
    static const char *kColorPrimaries; // cprim  可空输出色彩原色标签(记入流 metadata,不转换)
    static const char *kColorTrc; // ctrc  可空输出传递特性标签(记入流 metadata,不转换)
    static const char *kAudio; // audio  `copy`(容器兼容则直接拷贝,必要时 bsf;MP4/MOV 不兼容时降级 AAC;WebM 不兼容且非 Opus/Vorbis 时显式失败) / `aac`(重采样 48k stereo,仅 MP4/MOV) / `drop`
    static const char *kFastStart; // faststart  0/1,MP4/MOV 结束时二次扫描把 moov 前置
    static const char *kTitle; // title  可空元数据
    static const char *kSource; // src  `dngzip` / `mcraw` / `mcraw_noshade`(默认空=普通容器输入)。MotionCam RAW 序列源,由内置 Rust 条带融合引擎解码(见 §10/§12)
    static const char *kDngQuality; // dngq  RAW 序列源有效: Rust 解马赛克画质档 `0`(快速,2×2 半尺寸) / `1`(均衡,5×5 Malvar-He-Cutler 全尺寸) / `2`(精细,5×5 方向自适应 Hamilton-Adams + 色差插值全尺寸)。默认 1
    static const char *kDngColor; // dngcolor  RAW 序列源有效: `camera`(相机/机身 WB,默认) / `auto`(灰世界自动 WB) / `d65`(固定日光,增益全 1)
    static const char *kDngMap; // dngmap  RAW 序列源有效: `none`(线性,sRGB 输出,默认) / `applelog`(Rec.2020 线性 + Apple Log OETF)
    static const char *kDngThreads; // dngthreads  RAW 序列源有效: 并行解码线程数,`0`(默认)= 按内存与核数自动推算,见 §10.7/§12
    static const char *kDngDepth; // dngdepth  RAW 序列源有效: 预取深度(已解码帧在队列里排队的上限),`0`(默认)= 2
    static const char *kTrim; // trim  Studio 裁剪区间:`startUs,endUs`(`endUs=0` 表示到片尾;RAW 直接切片帧区间)
    static const char *kCrop; // crop  Studio 构图裁切:`x,y,w,h`(归一化 `0..1`,旋转后显示坐标系,导出自动偶数对齐)
    static const char *kTransform; // xform  Studio 几何变换:`extraRotateDeg,flipH,flipV,straightenDeg`(旋转 0/90/180/270,拉直 -45..+45)
    static const char *kSpeed; // speed  Studio 变速:`factor,retime|conform`(`0.25..4.0`;`conform` 保留全部 RAW 帧改写输出帧率)
    static const char *kGrade; // grade  Studio 调色配方:`v1,ev,temp,tint,contrast,pivot,highlights,shadows,whites,blacks,sat,vib` 或向后兼容 `v2,<11项>,lift(4),gamma(4),gain(4)[;L=x:y,...][;R=...][;G=...][;B=...]`(三向色轮与单调三次 Hermite 曲线;RAW 线性前置 EV/WB,其余烘焙入复合 65³ LUT)
    static const char *kAudioGain; // again  Studio 音频微调:`gainDb,fadeInMs,fadeOutMs`(`-24..+12 dB`,启用时自动由 copy 切至 AAC)
    static const char *kTonemap; // tonemap  HDR→SDR Hable 色调映射:`hable`(仅对 PQ/HLG 源生效,输出标记为 BT.709 SDR)
    static const char *kFx; // fx  FilmFx 质感后处理:`vignette,grain,sharpen`(`vignette ∈ [-1,1]`,`grain/sharpen ∈ [0,1]`)
    static const char *kAudioMap; // amap  多音轨映射:逗号分隔的输入音轨流索引(如 `1,2`,最多 16 轨);缺省保留最佳单轨
    // 全部键名(共 37 个,与契约 §3 表格行一致;顺序即表格顺序,定义见文件末尾)。
    static const char *const kAll[37];
};
// <<< END GENERATED: SpecKeys struct

// 一份解析后的 spec。构造后调用 parse(spec_text, out)。
// 只提供 getter,不做校验之外的逻辑;校验由 transcode.cpp 负责。
class Spec {
public:
    std::string spec_text;

    // 一条解析后的 k=v(必须在使用它的方法签名之前可见,参数类型不做完整类上下文延迟)
    typedef std::pair<std::string, std::string> KV;

    // 解析整段文本;失败返回 false(spec_text 为空时视为空 spec,返回 true)。
    // 协议版本:specver 缺省或为空视为 1(兼容旧 spec);显式值必须是
    // SpecKeys::kProtocolVersion,否则整份 spec 拒绝(未知版本不能静默按当前语义执行)。
    bool parse(const char *text) {
        pairs.clear();
        if (!text) return true;
        spec_text = text;
        size_t pos = 0;
        std::string s(text);
        while (pos < s.size()) {
            size_t nl = s.find('\n', pos);
            if (nl == std::string::npos) nl = s.size();
            std::string line = trim(s.substr(pos, nl - pos));
            if (!line.empty() && line[0] != '#') {
                size_t eq = line.find('=');
                if (eq != std::string::npos) {
                    std::string k = trim(line.substr(0, eq));
                    std::string v = trim(line.substr(eq + 1));
                    if (!k.empty()) pairs.push_back(KV(k, v));
                }
            }
            pos = nl + 1;
        }
        std::string ver;
        if (find(pairs, SpecKeys::kSpecVersion, &ver) && !ver.empty()) {
            char *end = nullptr;
            const long v = std::strtol(ver.c_str(), &end, 10);
            if (end == ver.c_str() || *end != '\0' || v != SpecKeys::kProtocolVersion) {
                pairs.clear();
                return false;
            }
        }
        return true;
    }

    bool parse(const std::string &text) { return parse(text.c_str()); }

    // ---------- 字符串 ----------
    // 查找键,找不到返回 false
    static bool find(const std::vector<KV> &v, const std::string &key, std::string *out) {
        for (size_t i = 0; i < v.size(); i++) {
            if (v[i].first == key) { if (out) *out = v[i].second; return true; }
        }
        return false;
    }

    bool find(const std::string &key, std::string *out) const { return find(pairs, key, out); }

    // 取值,缺失时返回空串
    static std::string get(const std::vector<KV> &v, const std::string &key) {
        std::string s;
        return find(v, key, &s) ? s : std::string();
    }

    static std::string get(const std::vector<KV> &v, const char *key) {
        return get(v, std::string(key));
    }

    std::string get(const char *key) const { return get(pairs, std::string(key)); }
    std::string get(const std::string &key) const { return get(pairs, key); }

    // 写入/更新键(已存在则覆盖,否则追加)
    static void set(std::vector<KV> &v, const std::string &key, const std::string &value) {
        for (size_t i = 0; i < v.size(); i++) {
            if (v[i].first == key) { v[i].second = value; return; }
        }
        v.push_back(KV(key, value));
    }

    static void set(std::vector<KV> &v, const char *key, const std::string &value) {
        set(v, std::string(key), value);
    }

    void set(const char *key, const std::string &value) { set(pairs, key, value); }

    // ---------- 数值 ----------
    static bool get_i(const std::vector<KV> &v, const char *key, long long *out) {
        std::string s = get(v, key);
        if (s.empty()) return false;
        char *end = nullptr;
        long long n = std::strtoll(s.c_str(), &end, 10);
        if (!end || *end != '\0') return false; // 有垃圾字符,拒绝
        if (out) *out = n;
        return true;
    }

    static long long get_i(const std::vector<KV> &v, const char *key, long long fallback) {
        long long n = 0;
        return get_i(v, key, &n) ? n : fallback;
    }

    long long get_i(const char *key, long long fallback) const { return get_i(pairs, key, fallback); }

    // 写入/更新数值键(nativeInfo 等收集侧用)
    void set_i(const char *key, long long value) { set_i(pairs, key, value); }

    static bool set_i(std::vector<KV> &v, const char *key, long long value) {
        char buf[32];
        std::snprintf(buf, sizeof(buf), "%lld", value);
        set(v, key, std::string(buf));
        return true;
    }

    static bool get_l(const std::vector<KV> &v, const char *key, int64_t *out) {
        std::string s = get(v, key);
        if (s.empty()) return false;
        char *end = nullptr;
        long long n = std::strtoll(s.c_str(), &end, 10);
        if (!end || *end != '\0') return false;
        if (out) *out = (int64_t)n;
        return true;
    }

    static int64_t get_l(const std::vector<KV> &v, const char *key, int64_t fallback) {
        int64_t n = 0;
        return get_l(v, key, &n) ? n : fallback;
    }

    int64_t get_l(const char *key, int64_t fallback) const { return get_l(pairs, key, fallback); }

    static bool get_d(const std::vector<KV> &v, const char *key, double *out) {
        std::string s = get(v, key);
        if (s.empty()) return false;
        char *end = nullptr;
        double d = std::strtod(s.c_str(), &end);
        if (!end || *end != '\0') return false;
        if (out) *out = d;
        return true;
    }

    static double get_d(const std::vector<KV> &v, const char *key, double fallback) {
        double d = 0;
        return get_d(v, key, &d) ? d : fallback;
    }

    double get_d(const char *key, double fallback) const { return get_d(pairs, key, fallback); }

    // 直接访问底层
    const std::vector<KV> &items() const { return pairs; }

    // 重新序列化成 "k=v\n" 文本(调试/日志用)
    static std::string serialize(const std::vector<KV> &v) {
        std::string s;
        for (size_t i = 0; i < v.size(); i++) {
            s += v[i].first;
            s += '=';
            s += v[i].second;
            s += '\n';
        }
        return s;
    }

    // ---------- 文本工具 ----------
    // 去掉首尾空白(空格/制表/回车/换行)
    static std::string trim(const std::string &s) {
        size_t b = 0, e = s.size();
        while (b < e && is_ws(s[b])) b++;
        while (e > b && is_ws(s[e - 1])) e--;
        return s.substr(b, e - b);
    }

    static std::string trim(const char *s) { return s ? trim(std::string(s)) : std::string(); }

    // 按 sep 切分(不忽略空段)
    static std::vector<std::string> split(const std::string &s, char sep) {
        std::vector<std::string> out;
        size_t pos = 0;
        while (true) {
            size_t p = s.find(sep, pos);
            if (p == std::string::npos) { out.push_back(s.substr(pos)); break; }
            out.push_back(s.substr(pos, p - pos));
            pos = p + 1;
        }
        return out;
    }

private:
    std::vector<KV> pairs;

    static bool is_ws(char c) {
        return c == ' ' || c == '\t' || c == '\r' || c == '\n' || c == '\f' || c == '\v';
    }
};

// >>> BEGIN GENERATED: SpecKeys definitions (spec/spec_keys.json via scripts/gen-spec-keys.py) -->
// 键名定义(由 spec/spec_keys.json 生成,协议版本 1)
inline const char *SpecKeys::kSpecVersion = "specver";
inline const char *SpecKeys::kVideoCodec = "vcodec";
inline const char *SpecKeys::kPixFmt = "pixfmt";
inline const char *SpecKeys::kWidth = "w";
inline const char *SpecKeys::kHeight = "h";
inline const char *SpecKeys::kFpsNum = "fpsnum";
inline const char *SpecKeys::kFpsDen = "fpsden";
inline const char *SpecKeys::kRateControl = "rc";
inline const char *SpecKeys::kCrf = "crf";
inline const char *SpecKeys::kBitrate = "bitrate";
inline const char *SpecKeys::kGopSeconds = "gop";
inline const char *SpecKeys::kProfile = "profile";
inline const char *SpecKeys::kLut = "lut";
inline const char *SpecKeys::kLutIntensity = "lutint";
inline const char *SpecKeys::kScaleFlags = "scale";
inline const char *SpecKeys::kRotate = "rotate";
inline const char *SpecKeys::kColorSpace = "cspace";
inline const char *SpecKeys::kColorPrimaries = "cprim";
inline const char *SpecKeys::kColorTrc = "ctrc";
inline const char *SpecKeys::kAudio = "audio";
inline const char *SpecKeys::kFastStart = "faststart";
inline const char *SpecKeys::kTitle = "title";
inline const char *SpecKeys::kSource = "src";
inline const char *SpecKeys::kDngQuality = "dngq";
inline const char *SpecKeys::kDngColor = "dngcolor";
inline const char *SpecKeys::kDngMap = "dngmap";
inline const char *SpecKeys::kDngThreads = "dngthreads";
inline const char *SpecKeys::kDngDepth = "dngdepth";
inline const char *SpecKeys::kTrim = "trim";
inline const char *SpecKeys::kCrop = "crop";
inline const char *SpecKeys::kTransform = "xform";
inline const char *SpecKeys::kSpeed = "speed";
inline const char *SpecKeys::kGrade = "grade";
inline const char *SpecKeys::kAudioGain = "again";
inline const char *SpecKeys::kTonemap = "tonemap";
inline const char *SpecKeys::kFx = "fx";
inline const char *SpecKeys::kAudioMap = "amap";

// 键名清单(契约 §3 表顺序,共 37 个);inline 变量,不需要额外的 .cpp 定义。
inline const char *const SpecKeys::kAll[37] = {
    SpecKeys::kSpecVersion, SpecKeys::kVideoCodec, SpecKeys::kPixFmt, SpecKeys::kWidth,
    SpecKeys::kHeight, SpecKeys::kFpsNum, SpecKeys::kFpsDen, SpecKeys::kRateControl,
    SpecKeys::kCrf, SpecKeys::kBitrate, SpecKeys::kGopSeconds, SpecKeys::kProfile,
    SpecKeys::kLut, SpecKeys::kLutIntensity, SpecKeys::kScaleFlags, SpecKeys::kRotate,
    SpecKeys::kColorSpace, SpecKeys::kColorPrimaries, SpecKeys::kColorTrc, SpecKeys::kAudio,
    SpecKeys::kFastStart, SpecKeys::kTitle, SpecKeys::kSource, SpecKeys::kDngQuality,
    SpecKeys::kDngColor, SpecKeys::kDngMap, SpecKeys::kDngThreads, SpecKeys::kDngDepth,
    SpecKeys::kTrim, SpecKeys::kCrop, SpecKeys::kTransform, SpecKeys::kSpeed,
    SpecKeys::kGrade, SpecKeys::kAudioGain, SpecKeys::kTonemap, SpecKeys::kFx,
    SpecKeys::kAudioMap
};
// <<< END GENERATED: SpecKeys definitions

} // namespace proresforge

#endif // PRORESFORGE_STRSPEC_H
