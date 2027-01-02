package com.proresforge.app.data

import android.content.ContentResolver
import android.content.Context
import android.net.Uri
import com.proresforge.app.engine.AppLog
import com.proresforge.app.engine.FFmpeg
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext
import kotlinx.serialization.Serializable
import kotlinx.serialization.builtins.ListSerializer
import kotlinx.serialization.json.Json
import java.io.File
import java.util.Locale
import java.util.UUID
import kotlin.math.abs
import kotlin.math.sqrt

/** 画幅裁切比例预设（用于 Studio 构图面板与交互裁切框）。 */
@Serializable
enum class AspectPreset(val ratio: Float?) {
    FREE(null),
    R16_9(16f / 9f),
    R9_16(9f / 16f),
    R4_5(4f / 5f),
    R239_1(2.39f),
    R1_1(1f),
}

/** 归一化裁切框（0..1，位于自动/手动旋转后的显示坐标系）。 */
@Serializable
data class CropRect(
    val x: Float = 0f,
    val y: Float = 0f,
    val w: Float = 1f,
    val h: Float = 1f,
) {
    val isIdentity: Boolean
        get() = x <= 1e-4f && y <= 1e-4f && w >= 1f - 1e-4f && h >= 1f - 1e-4f

    fun normalized(): CropRect {
        val nx = x.coerceIn(0f, 0.95f)
        val ny = y.coerceIn(0f, 0.95f)
        val nw = w.coerceIn(0.05f, 1f - nx)
        val nh = h.coerceIn(0.05f, 1f - ny)
        return CropRect(nx, ny, nw, nh)
    }

    /** 序列化为 strspec.h `crop=x,y,w,h`；恒等返回 null。 */
    fun toSpecValue(): String? {
        val c = normalized()
        if (c.isIdentity) return null
        return String.format(Locale.US, "%.4f,%.4f,%.4f,%.4f", c.x, c.y, c.w, c.h)
    }

    companion object {
        /** 在源画幅 [srcAspect] (w/h) 内居中裁出目标画幅 [targetAspect]。 */
        fun centeredForAspect(srcAspect: Float, targetAspect: Float): CropRect {
            if (srcAspect <= 0f || targetAspect <= 0f) return CropRect()
            return if (srcAspect > targetAspect) {
                val w = (targetAspect / srcAspect).coerceIn(0.05f, 1f)
                CropRect(x = (1f - w) * 0.5f, y = 0f, w = w, h = 1f)
            } else {
                val h = (srcAspect / targetAspect).coerceIn(0.05f, 1f)
                CropRect(x = 0f, y = (1f - h) * 0.5f, w = 1f, h = h)
            }
        }
    }
}

/** 变速模式：RETIME 抽/补帧 + 音频 atempo；CONFORM_FPS 保留全部 RAW 帧直接改写输出帧率（无损慢放）。 */
@Serializable
enum class SpeedMode {
    RETIME,
    CONFORM_FPS,
}

/** 三向色轮（Lift / Gamma / Gain）RGB + 主亮度偏移，各分量归一化至 [-1, +1]。 */
@Serializable
data class WheelValue(
    val r: Float = 0f,
    val g: Float = 0f,
    val b: Float = 0f,
    val y: Float = 0f,
) {
    val isIdentity: Boolean
        get() = abs(r) <= 1e-4f && abs(g) <= 1e-4f && abs(b) <= 1e-4f && abs(y) <= 1e-4f

    fun sanitized(): WheelValue = WheelValue(
        r = if (r.isFinite()) r.coerceIn(-1f, 1f) else 0f,
        g = if (g.isFinite()) g.coerceIn(-1f, 1f) else 0f,
        b = if (b.isFinite()) b.coerceIn(-1f, 1f) else 0f,
        y = if (y.isFinite()) y.coerceIn(-1f, 1f) else 0f,
    )

    companion object {
        /**
         * 将色轮极坐标 (dx, dy) ∈ 单位圆转换为 Rec.709 亮度中性的 RGB 偏移。
         * - 方向：+x = 青/蓝(-R)，-y = 暖黄/红(+R) 等标准矢量色相布局（与 Rec.709 矢量示波器一致）
         * - 自动减去加权亮度分摊，确保拖动色轮只改色调不漂移曝光。
         */
        fun fromWheelOffset(dx: Float, dy: Float, masterY: Float = 0f): WheelValue {
            val mag = sqrt(dx * dx + dy * dy).coerceAtMost(1f)
            val nx = if (mag > 1e-5f) dx * (mag / sqrt(dx * dx + dy * dy)) else 0f
            val ny = if (mag > 1e-5f) dy * (mag / sqrt(dx * dx + dy * dy)) else 0f
            // Mapping in (Cb, Cr) plane aligned to vectorscope: Cb = nx, Cr = -ny
            val cb = nx
            val cr = -ny
            val rawR = 1.15f * cr
            val rawG = -0.25f * cb - 0.52f * cr
            val rawB = 1.15f * cb
            val luma = 0.2126f * rawR + 0.7152f * rawG + 0.0722f * rawB
            return WheelValue(
                r = (rawR - luma).coerceIn(-1f, 1f),
                g = (rawG - luma).coerceIn(-1f, 1f),
                b = (rawB - luma).coerceIn(-1f, 1f),
                y = masterY.coerceIn(-1f, 1f),
            )
        }

        /** 反解回色轮归一化坐标 (dx, dy) 用于绘制控制圆点（消除 luma 偏置的精确 2x2 逆变换）。 */
        fun toWheelOffset(w: WheelValue): Pair<Float, Float> {
            val drg = w.r - w.g
            val dbg = w.b - w.g
            val det = 1.67f * 1.40f - 0.25f * 0.52f // 2.208f
            val cr = (1.40f * drg - 0.25f * dbg) / det
            val cb = (1.67f * dbg - 0.52f * drg) / det
            val dx = cb
            val dy = -cr
            val len = sqrt(dx * dx + dy * dy)
            return if (len > 1f) (dx / len) to (dy / len) else dx to dy
        }
    }
}

/** 曲线控制点（归一化 [0, 1]）。 */
@Serializable
data class CurvePoint(
    val x: Float,
    val y: Float,
)

/** Fritsch-Carlson 单调三次 Hermite 曲线（2..8 个控制点，防振铃/过冲）。 */
@Serializable
data class ToneCurve(
    val points: List<CurvePoint> = listOf(CurvePoint(0f, 0f), CurvePoint(1f, 1f)),
) {
    val isIdentity: Boolean
        get() = points.size == 2 &&
            abs(points[0].x) <= 1e-4f && abs(points[0].y) <= 1e-4f &&
            abs(points[1].x - 1f) <= 1e-4f && abs(points[1].y - 1f) <= 1e-4f

    fun normalized(): ToneCurve {
        val sorted = points
            .filter { it.x.isFinite() && it.y.isFinite() }
            .map { CurvePoint(it.x.coerceIn(0f, 1f), it.y.coerceIn(0f, 1f)) }
            .sortedBy { it.x }
        val dedup = ArrayList<CurvePoint>(sorted.size.coerceAtLeast(2))
        for (p in sorted) {
            if (dedup.isEmpty() || p.x > dedup.last().x + 1e-4f) {
                dedup.add(p)
            }
        }
        if (dedup.size < 2) return ToneCurve()
        return ToneCurve(dedup.take(8))
    }

    fun formatPoints(): String =
        normalized().points.joinToString(",") {
            String.format(Locale.US, "%.4f:%.4f", it.x, it.y)
        }

    /** 采样为 256 项 [0..1] 浮点表（与 Rust `grade.rs` / C++ `pf_color_ref.h` 完全一致）。 */
    fun sampleTable256(): FloatArray {
        val lut = FloatArray(256)
        val norm = normalized()
        val pts = norm.points
        if (norm.isIdentity || pts.size < 2) {
            for (i in 0..255) lut[i] = i / 255f
            return lut
        }
        val n = pts.size
        val deltas = FloatArray(n - 1)
        for (i in 0 until n - 1) {
            val dx = (pts[i + 1].x - pts[i].x).coerceAtLeast(1e-6f)
            deltas[i] = (pts[i + 1].y - pts[i].y) / dx
        }
        val m = FloatArray(n)
        m[0] = deltas[0]
        m[n - 1] = deltas[n - 2]
        for (i in 1 until n - 1) {
            m[i] = if (deltas[i - 1] * deltas[i] <= 0f) 0f else 0.5f * (deltas[i - 1] + deltas[i])
        }
        for (i in 0 until n - 1) {
            if (abs(deltas[i]) < 1e-6f) {
                m[i] = 0f
                m[i + 1] = 0f
            } else {
                val a = m[i] / deltas[i]
                val b = m[i + 1] / deltas[i]
                val s2 = a * a + b * b
                if (s2 > 9f) {
                    val tau = 3f / sqrt(s2)
                    m[i] = tau * a * deltas[i]
                    m[i + 1] = tau * b * deltas[i]
                }
            }
        }
        var seg = 0
        for (i in 0..255) {
            val x = i / 255f
            if (x <= pts[0].x) { lut[i] = pts[0].y; continue }
            if (x >= pts[n - 1].x) { lut[i] = pts[n - 1].y; continue }
            while (seg + 1 < n - 1 && x > pts[seg + 1].x) seg++
            val h = (pts[seg + 1].x - pts[seg].x).coerceAtLeast(1e-6f)
            val t = ((x - pts[seg].x) / h).coerceIn(0f, 1f)
            val t2 = t * t
            val t3 = t2 * t
            val y = (2f * t3 - 3f * t2 + 1f) * pts[seg].y +
                (t3 - 2f * t2 + t) * h * m[seg] +
                (-2f * t3 + 3f * t2) * pts[seg + 1].y +
                (t3 - t2) * h * m[seg + 1]
            lut[i] = y.coerceIn(0f, 1f)
        }
        return lut
    }

    companion object {
        fun parsePoints(raw: String): ToneCurve? {
            val s = raw.trim()
            if (s.isEmpty()) return ToneCurve()
            val pts = ArrayList<CurvePoint>()
            for (tok in s.split(',')) {
                val pair = tok.trim().split(':')
                if (pair.size != 2) return null
                val x = pair[0].trim().toFloatOrNull() ?: return null
                val y = pair[1].trim().toFloatOrNull() ?: return null
                if (!x.isFinite() || !y.isFinite()) return null
                val xc = x.coerceIn(0f, 1f)
                val yc = y.coerceIn(0f, 1f)
                if (pts.isNotEmpty() && xc <= pts.last().x + 1e-4f) return null
                pts.add(CurvePoint(xc, yc))
            }
            if (pts.size !in 2..8) return null
            return ToneCurve(pts)
        }

        val FILM_S = ToneCurve(
            listOf(CurvePoint(0f, 0f), CurvePoint(0.25f, 0.21f), CurvePoint(0.75f, 0.79f), CurvePoint(1f, 1f)),
        )
        val FADED_LIFT = ToneCurve(
            listOf(CurvePoint(0f, 0.06f), CurvePoint(0.25f, 0.26f), CurvePoint(0.75f, 0.78f), CurvePoint(1f, 0.96f)),
        )
        val SOFT_HIGH = ToneCurve(
            listOf(CurvePoint(0f, 0f), CurvePoint(0.50f, 0.50f), CurvePoint(0.80f, 0.77f), CurvePoint(1f, 0.92f)),
        )
    }
}

/** 4 通道色调曲线（Master / R / G / B）。 */
@Serializable
data class ToneCurves(
    val master: ToneCurve = ToneCurve(),
    val red: ToneCurve = ToneCurve(),
    val green: ToneCurve = ToneCurve(),
    val blue: ToneCurve = ToneCurve(),
) {
    val isIdentity: Boolean
        get() = master.isIdentity && red.isIdentity && green.isIdentity && blue.isIdentity
}

/**
 * 调色配方（支持 `v1` 11 项基础调色与 `v2` 三向色轮 + RGB/Luma 曲线；
 * 字段顺序与 Rust grade.rs / C++ pf_color_ref.h / GL Shader 一致）。
 */
@Serializable
data class ColorGrade(
    val exposureEv: Float = 0f,   // -4.0 .. +4.0 EV
    val temperature: Float = 0f,  // -100 .. +100
    val tint: Float = 0f,         // -100 .. +100
    val contrast: Float = 0f,     // -100 .. +100
    val pivot: Float = 0.435f,    // 0.10 .. 0.90 (Apple Log 默认 0.435 / Rec.709 0.50)
    val highlights: Float = 0f,   // -100 .. +100
    val shadows: Float = 0f,      // -100 .. +100
    val whites: Float = 0f,       // -100 .. +100
    val blacks: Float = 0f,       // -100 .. +100
    val saturation: Float = 0f,   // -100 .. +100
    val vibrance: Float = 0f,     // -100 .. +100
    val lift: WheelValue = WheelValue(),
    val gamma: WheelValue = WheelValue(),
    val gain: WheelValue = WheelValue(),
    val curves: ToneCurves = ToneCurves(),
) {
    val hasLinearPre: Boolean
        get() = abs(exposureEv) > 1e-4f || abs(temperature) > 1e-3f || abs(tint) > 1e-3f

    val hasWheels: Boolean
        get() = !lift.isIdentity || !gamma.isIdentity || !gain.isIdentity

    val hasCurves: Boolean
        get() = !curves.isIdentity

    val hasV2: Boolean
        get() = hasWheels || hasCurves

    val hasPrimary: Boolean
        get() = abs(contrast) > 1e-3f ||
            abs(highlights) > 1e-3f ||
            abs(shadows) > 1e-3f ||
            abs(whites) > 1e-3f ||
            abs(blacks) > 1e-3f ||
            abs(saturation) > 1e-3f ||
            abs(vibrance) > 1e-3f ||
            hasV2

    val isIdentity: Boolean
        get() = !hasLinearPre && !hasPrimary

    fun sanitized(): ColorGrade = ColorGrade(
        exposureEv = clean(exposureEv, -4f, 4f, 0f),
        temperature = clean(temperature, -100f, 100f, 0f),
        tint = clean(tint, -100f, 100f, 0f),
        contrast = clean(contrast, -100f, 100f, 0f),
        pivot = clean(pivot, 0.10f, 0.90f, 0.435f),
        highlights = clean(highlights, -100f, 100f, 0f),
        shadows = clean(shadows, -100f, 100f, 0f),
        whites = clean(whites, -100f, 100f, 0f),
        blacks = clean(blacks, -100f, 100f, 0f),
        saturation = clean(saturation, -100f, 100f, 0f),
        vibrance = clean(vibrance, -100f, 100f, 0f),
        lift = lift.sanitized(),
        gamma = gamma.sanitized(),
        gain = gain.sanitized(),
        curves = ToneCurves(
            master = curves.master.normalized(),
            red = curves.red.normalized(),
            green = curves.green.normalized(),
            blue = curves.blue.normalized(),
        ),
    )

    /** 序列化为版本化 `v1,...` 或 `v2,...` spec 串；[includeWhenIdentity]=false 时恒等返回 null。 */
    fun toSpecValue(includeWhenIdentity: Boolean = false): String? {
        val g = sanitized()
        if (!includeWhenIdentity && g.isIdentity) return null
        if (!g.hasV2) {
            return String.format(
                Locale.US,
                "v1,%.4f,%.2f,%.2f,%.2f,%.4f,%.2f,%.2f,%.2f,%.2f,%.2f,%.2f",
                g.exposureEv, g.temperature, g.tint,
                g.contrast, g.pivot,
                g.highlights, g.shadows, g.whites, g.blacks,
                g.saturation, g.vibrance
            )
        }
        val sb = StringBuilder(224)
        sb.append(
            String.format(
                Locale.US,
                "v2,%.4f,%.2f,%.2f,%.2f,%.4f,%.2f,%.2f,%.2f,%.2f,%.2f,%.2f,%.4f,%.4f,%.4f,%.4f,%.4f,%.4f,%.4f,%.4f,%.4f,%.4f,%.4f,%.4f",
                g.exposureEv, g.temperature, g.tint,
                g.contrast, g.pivot,
                g.highlights, g.shadows, g.whites, g.blacks,
                g.saturation, g.vibrance,
                g.lift.r, g.lift.g, g.lift.b, g.lift.y,
                g.gamma.r, g.gamma.g, g.gamma.b, g.gamma.y,
                g.gain.r, g.gain.g, g.gain.b, g.gain.y,
            ),
        )
        if (!g.curves.master.isIdentity) sb.append(";L=").append(g.curves.master.formatPoints())
        if (!g.curves.red.isIdentity) sb.append(";R=").append(g.curves.red.formatPoints())
        if (!g.curves.green.isIdentity) sb.append(";G=").append(g.curves.green.formatPoints())
        if (!g.curves.blue.isIdentity) sb.append(";B=").append(g.curves.blue.formatPoints())
        return sb.toString()
    }

    companion object {
        private fun clean(v: Float, lo: Float, hi: Float, def: Float): Float =
            if (v.isFinite()) v.coerceIn(lo, hi) else def

        fun parseSpec(raw: String?): ColorGrade? {
            if (raw.isNullOrBlank()) return ColorGrade()
            val sections = raw.trim().split(';')
            val parts = sections[0].trim().split(',').map { it.trim() }
            val isV1 = parts.firstOrNull() == "v1"
            val isV2 = parts.firstOrNull() == "v2"
            if ((!isV1 && !isV2) || (isV1 && parts.size != 12) || (isV2 && parts.size != 24)) return null
            if (isV1 && sections.size > 1) return null
            val nvals = if (isV2) 23 else 11
            val vals = FloatArray(23)
            for (i in 0 until nvals) {
                val f = parts[i + 1].toFloatOrNull() ?: return null
                if (!f.isFinite()) return null
                vals[i] = f
            }
            var master = ToneCurve()
            var red = ToneCurve()
            var green = ToneCurve()
            var blue = ToneCurve()
            if (isV2) {
                for (si in 1 until sections.size) {
                    val sec = sections[si].trim()
                    if (sec.isEmpty()) continue
                    val eq = sec.indexOf('=')
                    if (eq <= 0) return null
                    val k = sec.substring(0, eq).trim()
                    val v = sec.substring(eq + 1)
                    val curve = ToneCurve.parsePoints(v) ?: return null
                    when (k) {
                        "L" -> master = curve
                        "R" -> red = curve
                        "G" -> green = curve
                        "B" -> blue = curve
                        else -> return null
                    }
                }
            }
            return ColorGrade(
                exposureEv = vals[0],
                temperature = vals[1],
                tint = vals[2],
                contrast = vals[3],
                pivot = vals[4],
                highlights = vals[5],
                shadows = vals[6],
                whites = vals[7],
                blacks = vals[8],
                saturation = vals[9],
                vibrance = vals[10],
                lift = if (isV2) WheelValue(vals[11], vals[12], vals[13], vals[14]) else WheelValue(),
                gamma = if (isV2) WheelValue(vals[15], vals[16], vals[17], vals[18]) else WheelValue(),
                gain = if (isV2) WheelValue(vals[19], vals[20], vals[21], vals[22]) else WheelValue(),
                curves = ToneCurves(master = master, red = red, green = green, blue = blue),
            ).sanitized()
        }
    }
}

/** 单片段剪辑配方（Trim / 构图裁切旋转拉直 / 变速 / 音频微调）。 */
@Serializable
data class ClipEdit(
    val trimStartUs: Long = 0L,
    val trimEndUs: Long = -1L, // <=0 表示到片尾
    val crop: CropRect = CropRect(),
    val aspectPreset: AspectPreset = AspectPreset.FREE,
    val extraRotateDeg: Int = 0, // 0 / 90 / 180 / 270
    val flipH: Boolean = false,
    val flipV: Boolean = false,
    val straightenDeg: Float = 0f, // -45 .. +45
    val speed: Float = 1f, // 0.25 .. 4.0
    val speedMode: SpeedMode = SpeedMode.RETIME,
    val audioGainDb: Float = 0f, // -24 .. +12
    val audioMute: Boolean = false,
    val fadeInMs: Int = 0,
    val fadeOutMs: Int = 0,
    val tonemapHable: Boolean = false,
    val fxVignette: Float = 0f, // -1 .. +1 (negative darkens corners)
    val fxGrain: Float = 0f,    //  0 ..  1
    val fxSharpen: Float = 0f,  //  0 ..  1
    /** 多音轨映射：null = 默认最佳单轨；空表 = 静音；非空 = 按顺序保留对应输入流索引。 */
    val selectedAudioTracks: List<Int>? = null,
) {
    val normalizedRotateDeg: Int
        get() = (((extraRotateDeg % 360) + 360) % 360).let {
            if (it == 90 || it == 180 || it == 270) it else 0
        }

    val hasTrim: Boolean
        get() = trimStartUs > 0L || trimEndUs > 0L

    val hasCrop: Boolean
        get() = !crop.normalized().isIdentity

    val hasXform: Boolean
        get() = normalizedRotateDeg != 0 || flipH || flipV || abs(straightenDeg) >= 0.01f

    val hasSpeed: Boolean
        get() = abs(speed.coerceIn(0.25f, 4f) - 1f) > 1e-3f

    val hasAudioAdjust: Boolean
        get() = audioMute || abs(audioGainDb) >= 0.05f || fadeInMs > 0 || fadeOutMs > 0 || selectedAudioTracks != null

    val hasFx: Boolean
        get() = abs(fxVignette) > 1e-4f || fxGrain > 1e-4f || fxSharpen > 1e-4f

    val isIdentity: Boolean
        get() = !hasTrim && !hasCrop && !hasXform && !hasSpeed && !hasAudioAdjust && !tonemapHable && !hasFx

    fun trimSpecValue(): String? {
        if (!hasTrim) return null
        val s = trimStartUs.coerceAtLeast(0L)
        val e = if (trimEndUs > s) trimEndUs else 0L
        if (s == 0L && e == 0L) return null
        return "$s,$e"
    }

    fun cropSpecValue(): String? = crop.toSpecValue()

    fun xformSpecValue(): String? {
        if (!hasXform) return null
        val rot = normalizedRotateDeg
        val fh = if (flipH) 1 else 0
        val fv = if (flipV) 1 else 0
        val st = straightenDeg.coerceIn(-45f, 45f)
        return String.format(Locale.US, "%d,%d,%d,%.2f", rot, fh, fv, st)
    }

    fun speedSpecValue(): String? {
        if (!hasSpeed) return null
        val f = speed.coerceIn(0.25f, 4f)
        val mode = if (speedMode == SpeedMode.CONFORM_FPS) "conform" else "retime"
        return String.format(Locale.US, "%.3f,%s", f, mode)
    }

    fun audioGainSpecValue(): String? {
        if (audioMute) return null
        val db = audioGainDb.coerceIn(-24f, 12f)
        val fi = fadeInMs.coerceIn(0, 15_000)
        val fo = fadeOutMs.coerceIn(0, 15_000)
        if (abs(db) < 0.05f && fi == 0 && fo == 0) return null
        return String.format(Locale.US, "%.2f,%d,%d", db, fi, fo)
    }

    fun tonemapSpecValue(): String? = if (tonemapHable) "hable" else null

    fun fxSpecValue(): String? {
        if (!hasFx) return null
        val vig = fxVignette.coerceIn(-1f, 1f)
        val gr = fxGrain.coerceIn(0f, 1f)
        val sh = fxSharpen.coerceIn(0f, 1f)
        return String.format(Locale.US, "%.3f,%.3f,%.3f", vig, gr, sh)
    }

    fun audioMapSpecValue(): String? {
        if (audioMute) return null
        val tracks = selectedAudioTracks?.filter { it >= 0 }?.distinct()?.take(16) ?: return null
        if (tracks.isEmpty()) return null
        return tracks.joinToString(",")
    }

    /** 边界清洗（用于外部 JSON 配方导入与跨片段合并，防止 NaN / 越界值进入渲染或转码管线）。 */
    fun sanitized(): ClipEdit {
        val safeStart = trimStartUs.coerceAtLeast(0L)
        val safeEnd = if (trimEndUs <= 0L || trimEndUs <= safeStart) -1L else trimEndUs
        val normCrop = crop.normalized()
        return copy(
            trimStartUs = safeStart,
            trimEndUs = safeEnd,
            crop = CropRect(
                x = if (normCrop.x.isFinite()) normCrop.x else 0f,
                y = if (normCrop.y.isFinite()) normCrop.y else 0f,
                w = if (normCrop.w.isFinite()) normCrop.w else 1f,
                h = if (normCrop.h.isFinite()) normCrop.h else 1f,
            ).normalized(),
            extraRotateDeg = normalizedRotateDeg,
            straightenDeg = if (straightenDeg.isFinite()) straightenDeg.coerceIn(-45f, 45f) else 0f,
            speed = if (speed.isFinite()) speed.coerceIn(0.25f, 4f) else 1f,
            audioGainDb = if (audioGainDb.isFinite()) audioGainDb.coerceIn(-24f, 12f) else 0f,
            fadeInMs = fadeInMs.coerceIn(0, 15_000),
            fadeOutMs = fadeOutMs.coerceIn(0, 15_000),
            fxVignette = if (fxVignette.isFinite()) fxVignette.coerceIn(-1f, 1f) else 0f,
            fxGrain = if (fxGrain.isFinite()) fxGrain.coerceIn(0f, 1f) else 0f,
            fxSharpen = if (fxSharpen.isFinite()) fxSharpen.coerceIn(0f, 1f) else 0f,
            selectedAudioTracks = selectedAudioTracks?.filter { it in 0..1024 }?.distinct()?.take(16),
        )
    }
}

/** 单片段完整编辑 + 调色配方（不可变；可序列化入 HistoryItem 与批量同步）。 */
@Serializable
data class EditRecipe(
    val clip: ClipEdit = ClipEdit(),
    val grade: ColorGrade = ColorGrade(),
) {
    val isIdentity: Boolean
        get() = clip.isIdentity && grade.isIdentity

    /** 批量同步调色与构图到其他片段时，保留目标片段各自的 Trim 区间。 */
    fun applyLookAndFramingFrom(source: EditRecipe): EditRecipe = copy(
        clip = clip.copy(
            crop = source.clip.crop,
            aspectPreset = source.clip.aspectPreset,
            extraRotateDeg = source.clip.extraRotateDeg,
            flipH = source.clip.flipH,
            flipV = source.clip.flipV,
            straightenDeg = source.clip.straightenDeg,
            audioGainDb = source.clip.audioGainDb,
            audioMute = source.clip.audioMute,
            fadeInMs = source.clip.fadeInMs,
            fadeOutMs = source.clip.fadeOutMs,
            selectedAudioTracks = source.clip.selectedAudioTracks,
            tonemapHable = source.clip.tonemapHable,
            fxVignette = source.clip.fxVignette,
            fxGrain = source.clip.fxGrain,
            fxSharpen = source.clip.fxSharpen,
        ),
        grade = source.grade,
    )
}

/** 轻量不可变 Undo / Redo 历史栈（StudioViewModel 驱动）。 */
class EditHistoryStack(
    initial: EditRecipe = EditRecipe(),
    private val maxDepth: Int = 64,
) {
    private val undoStack = ArrayDeque<EditRecipe>()
    private val redoStack = ArrayDeque<EditRecipe>()
    var current: EditRecipe = initial
        private set

    val canUndo: Boolean get() = undoStack.isNotEmpty()
    val canRedo: Boolean get() = redoStack.isNotEmpty()

    /** 提交一次新状态（与当前相同则忽略；清空 redo 栈）。 */
    fun commit(next: EditRecipe): EditRecipe {
        if (next == current) return current
        undoStack.addLast(current)
        while (undoStack.size > maxDepth) undoStack.removeFirst()
        redoStack.clear()
        current = next
        return current
    }

    /** 连续滑条拖动时原地预览（不刷爆历史栈）；松手后再调 [commitSnapshot]。 */
    fun preview(next: EditRecipe): EditRecipe {
        current = next
        return current
    }

    /** 从拖动前保存的基准快照提交一次撤销节点。 */
    fun commitFromSnapshot(beforeDrag: EditRecipe, afterDrag: EditRecipe): EditRecipe {
        if (beforeDrag == afterDrag) {
            current = afterDrag
            return current
        }
        undoStack.addLast(beforeDrag)
        while (undoStack.size > maxDepth) undoStack.removeFirst()
        redoStack.clear()
        current = afterDrag
        return current
    }

    fun undo(): EditRecipe {
        if (undoStack.isEmpty()) return current
        redoStack.addLast(current)
        current = undoStack.removeLast()
        return current
    }

    fun redo(): EditRecipe {
        if (redoStack.isEmpty()) return current
        undoStack.addLast(current)
        current = redoStack.removeLast()
        return current
    }

    fun reset(recipe: EditRecipe = EditRecipe()) {
        undoStack.clear()
        redoStack.clear()
        current = recipe
    }
}

/** 调色预设关联基础 LUT 的本地可用状态。 */
enum class PresetLutStatus {
    /** 预设未绑定 LUT。 */
    NONE,
    /** 本地暂存副本存在且可恢复。 */
    AVAILABLE,
    /** 预设记录了 LUT 名/路径，但本地副本缺失（如导入自边车或旧档被清理）。 */
    MISSING,
}

/** 用户保存或内置的调色预设。 */
@Serializable
data class GradePreset(
    val id: String,
    val name: String,
    val grade: ColorGrade,
    val lutName: String? = null,
    val lutPath: String? = null,
    val lutIntensity: Float = 1f,
    val builtIn: Boolean = false,
    val createdAt: Long = 0L,
) {
    /** 判断当前预设是否引用了基础 LUT 及其本地文件可用性。 */
    fun resolveLutStatus(fileExists: (String) -> Boolean = { File(it).isFile }): PresetLutStatus {
        val hasRef = !lutName.isNullOrBlank() || !lutPath.isNullOrBlank()
        if (!hasRef) return PresetLutStatus.NONE
        val path = lutPath
        return if (!path.isNullOrBlank() && fileExists(path)) {
            PresetLutStatus.AVAILABLE
        } else {
            PresetLutStatus.MISSING
        }
    }
}

/**
 * 调色预设持久化仓库（filesDir/grade_presets.json），含内置电影预设与原子落盘。
 */
class GradePresetStore internal constructor(private val file: File) {

    constructor(context: Context) : this(File(context.applicationContext.filesDir, "grade_presets.json"))

    private val json = Json {
        ignoreUnknownKeys = true
        encodeDefaults = true
    }
    private val listSerializer = ListSerializer(GradePreset.serializer())
    private val mutex = Mutex()
    private var loaded = false

    private val _presets = MutableStateFlow<List<GradePreset>>(BUILT_IN_PRESETS)
    val presets: StateFlow<List<GradePreset>> = _presets.asStateFlow()

    suspend fun load(): List<GradePreset> = withContext(Dispatchers.IO) {
        mutex.withLock {
            loadLocked()
            _presets.value
        }
    }

    suspend fun saveUserPreset(
        name: String,
        grade: ColorGrade,
        lutName: String? = null,
        lutPath: String? = null,
        lutIntensity: Float = 1f,
    ): GradePreset = withContext(Dispatchers.IO) {
        val cleanName = name.trim().ifEmpty { "Preset" }.take(40)
        val item = GradePreset(
            id = UUID.randomUUID().toString(),
            name = cleanName,
            grade = grade.sanitized(),
            lutName = lutName,
            lutPath = lutPath,
            lutIntensity = lutIntensity.coerceIn(0f, 1f),
            builtIn = false,
            createdAt = System.currentTimeMillis(),
        )
        mutex.withLock {
            loadLocked()
            val userList = (listOf(item) + _presets.value.filterNot { it.builtIn }).take(MAX_USER_PRESETS)
            check(writeLocked(userList)) { "Failed to persist grade_presets.json" }
            _presets.value = userList + BUILT_IN_PRESETS
        }
        item
    }

    suspend fun deleteUserPreset(id: String): Boolean = withContext(Dispatchers.IO) {
        mutex.withLock {
            loadLocked()
            val userList = _presets.value.filterNot { it.builtIn || it.id == id }
            if (!writeLocked(userList)) return@withLock false
            _presets.value = userList + BUILT_IN_PRESETS
            true
        }
    }

    private fun loadLocked() {
        if (loaded) return
        loaded = true
        if (!file.isFile) {
            _presets.value = BUILT_IN_PRESETS
            return
        }
        val user = try {
            json.decodeFromString(listSerializer, file.readText())
                .filterNot { it.builtIn }
                .take(MAX_USER_PRESETS)
        } catch (e: Exception) {
            // 坏档先备份，避免下次保存静默覆盖导致原预设永久丢失
            val backup = File(file.parentFile, "${file.name}.corrupt-${System.currentTimeMillis()}")
            runCatching { file.copyTo(backup, overwrite = true) }
            AppLog.w(TAG, "grade_presets.json 解析失败，已备份至 ${backup.name}: ${e.message}")
            emptyList()
        }
        _presets.value = user + BUILT_IN_PRESETS
    }

    private fun writeLocked(userPresets: List<GradePreset>): Boolean {
        val tmp = File(file.parentFile, file.name + ".tmp")
        return try {
            file.parentFile?.let { if (!it.exists()) it.mkdirs() }
            tmp.writeText(json.encodeToString(listSerializer, userPresets))
            if (!tmp.renameTo(file)) {
                if (file.exists()) file.delete()
                check(tmp.renameTo(file)) { "renameTo failed for ${file.name}" }
            }
            true
        } catch (e: Exception) {
            AppLog.e(TAG, "grade_presets.json 写入失败: ${e.message}", e)
            runCatching { if (tmp.exists()) tmp.delete() }
            false
        }
    }

    companion object {
        private const val TAG = "GradePresetStore"
        private const val MAX_USER_PRESETS = 64
        private const val FILE_NAME = "grade_presets.json"

        /** 供 LutManager.pruneUnused() 在 IO 线程查询所有用户预设引用的本地 LUT 路径，防误删。 */
        fun readReferencedLutPaths(context: Context): Set<String> =
            readReferencedLutPaths(File(context.applicationContext.filesDir, FILE_NAME))

        internal fun readReferencedLutPaths(presetFile: File): Set<String> {
            if (!presetFile.isFile) return emptySet()
            return try {
                val parser = Json { ignoreUnknownKeys = true }
                parser.decodeFromString(ListSerializer(GradePreset.serializer()), presetFile.readText())
                    .filterNot { it.builtIn }
                    .mapNotNull { it.lutPath?.takeIf(String::isNotBlank) }
                    .toSet()
            } catch (_: Exception) {
                emptySet()
            }
        }

        val BUILT_IN_PRESETS: List<GradePreset> = listOf(
            GradePreset(
                id = "builtin-raw-filmic",
                name = "MotionCam Filmic",
                grade = ColorGrade(
                    exposureEv = 0.15f,
                    temperature = 6f,
                    contrast = 22f,
                    pivot = 0.435f,
                    highlights = -28f,
                    shadows = 18f,
                    whites = 6f,
                    blacks = -6f,
                    saturation = 8f,
                    vibrance = 14f,
                ),
                builtIn = true,
            ),
            GradePreset(
                id = "builtin-highlight-roll",
                name = "Highlight Recovery",
                grade = ColorGrade(
                    exposureEv = -0.35f,
                    contrast = 10f,
                    pivot = 0.435f,
                    highlights = -55f,
                    shadows = 32f,
                    whites = -10f,
                    vibrance = 10f,
                ),
                builtIn = true,
            ),
            GradePreset(
                id = "builtin-golden-warm",
                name = "Warm Cinema",
                grade = ColorGrade(
                    temperature = 24f,
                    tint = 4f,
                    contrast = 18f,
                    pivot = 0.45f,
                    highlights = -18f,
                    shadows = 12f,
                    saturation = 6f,
                    vibrance = 18f,
                ),
                builtIn = true,
            ),
            GradePreset(
                id = "builtin-noir-bw",
                name = "Noir Monochrome",
                grade = ColorGrade(
                    contrast = 38f,
                    pivot = 0.46f,
                    highlights = -15f,
                    shadows = -12f,
                    whites = 15f,
                    blacks = -18f,
                    saturation = -100f,
                ),
                builtIn = true,
            ),
        )
    }
}

/** 导出 `.cube` 3D LUT 时的输入色彩空间（与 Rust `PrfRsGradeInputSpace` 一一对应）。 */
enum class CubeExportSpace(val nativeCode: Int) {
    /** 仅导出工作空间一级调色 + 基础 LUT（跳过线性 EV/WB）。 */
    WORKING_ONLY(0),
    /** 标准 Rec.709 / sRGB 视频空间。 */
    SRGB_GAMMA(1),
    /** Apple Log 空间（MotionCam RAW / DaVinci Resolve Apple Log 工作流推荐）。 */
    APPLE_LOG(2),
}

/** SAF 自定义 `.cube` LUT 导出助手（经 Rust `prf_rs_bake_cube_lut_to_fd` 直写目标 fd）。 */
object CubeLutExporter {
    suspend fun exportToUri(
        resolver: ContentResolver,
        outUri: Uri,
        grade: ColorGrade,
        baseLutPath: String?,
        lutIntensity: Float,
        space: CubeExportSpace,
        gridSize: Int,
        title: String,
    ): Result<Unit> = withContext(Dispatchers.IO) {
        // 先计算 spec 再打开 fd，避免异常时 detached fd 泄漏
        val spec = grade.toSpecValue(includeWhenIdentity = true) ?: ""
        val outFd = FFmpeg.createOutFd(outUri, resolver)
            ?: return@withContext Result.failure(IllegalStateException("Cannot open output document"))
        var nativeTookOwnership = false
        try {
            nativeTookOwnership = true
            val rc = FFmpeg.nativeBakeCubeLut(
                grade = spec,
                baseLutPath = baseLutPath,
                lutInt = lutIntensity.coerceIn(0f, 1f).toDouble(),
                inputSpace = space.nativeCode,
                gridSize = gridSize,
                title = title,
                outFd = outFd,
            )
            if (rc == 0) {
                Result.success(Unit)
            } else {
                runCatching { android.provider.DocumentsContract.deleteDocument(resolver, outUri) }
                Result.failure(IllegalStateException("nativeBakeCubeLut failed (rc=$rc)"))
            }
        } catch (t: Throwable) {
            if (!nativeTookOwnership || t is UnsatisfiedLinkError) {
                runCatching { android.os.ParcelFileDescriptor.adoptFd(outFd).close() }
            }
            runCatching { android.provider.DocumentsContract.deleteDocument(resolver, outUri) }
            Result.failure(t)
        }
    }
}
