package com.proresforge.app.studio

import java.io.File
import java.nio.ByteBuffer
import java.nio.ByteOrder
import kotlin.math.max
import kotlin.math.min

/** 示波器显示模式（Studio 监视器实时浮层）。 */
enum class ScopeMode {
    OFF,
    HISTOGRAM,
    WAVEFORM,
    RGB_PARADE,
}

/** 单帧示波器统计快照（由 256x144 PBO 异步回读计算，<0.5ms）。 */
data class ScopeData(
    val histR: IntArray,
    val histG: IntArray,
    val histB: IntArray,
    val histLuma: IntArray,
    val histMax: Int,
    val waveCols: Int,
    val waveRows: Int,
    val lumaWave: ByteArray,
    val paradeCols: Int,
    val paradeR: ByteArray,
    val paradeG: ByteArray,
    val paradeB: ByteArray,
    val clippedHighPct: Float,
    val crushedBlackPct: Float,
)

/** 解析后待上传至 GLES 3.0 3D 纹理（GL_RGBA16F）的 .cube LUT 数据。 */
data class GlCubeLutData(
    val size: Int,
    val domainMin: FloatArray,
    val domainMax: FloatArray,
    /** size^3 * 4 个 IEEE binary16 半精度浮点（小端字节序，直接给 glTexImage3D）。 */
    val rgba16fBuffer: ByteBuffer,
)

/**
 * 纯 Kotlin 示波器统计 + `.cube` 3D LUT GL 上传解析器（零 Android GL 依赖，可直接 JVM 单测）。
 */
object ScopeCalculator {

    const val WAVE_COLS = 128
    const val WAVE_ROWS = 64
    const val PARADE_COLS = 64

    /**
     * 从紧凑 RGBA8 像素数组计算直方图、亮度波形、RGB Parade 与过曝/死黑占比。
     */
    fun computeFromRgba8(
        rgba: ByteArray,
        width: Int,
        height: Int,
        stride: Int = width * 4,
    ): ScopeData {
        val hr = IntArray(256)
        val hg = IntArray(256)
        val hb = IntArray(256)
        val hy = IntArray(256)

        val lumaAcc = IntArray(WAVE_COLS * WAVE_ROWS)
        val prAcc = IntArray(PARADE_COLS * WAVE_ROWS)
        val pgAcc = IntArray(PARADE_COLS * WAVE_ROWS)
        val pbAcc = IntArray(PARADE_COLS * WAVE_ROWS)

        if (width <= 0 || height <= 0 || rgba.size < height * stride) {
            return empty()
        }

        var clipped = 0
        var crushed = 0
        val total = width * height

        for (y in 0 until height) {
            val rowOff = y * stride
            for (x in 0 until width) {
                val off = rowOff + x * 4
                val r = rgba[off].toInt() and 0xFF
                val g = rgba[off + 1].toInt() and 0xFF
                val b = rgba[off + 2].toInt() and 0xFF
                // Rec.709 integer luma approximation: (54*R + 183*G + 19*B) >> 8
                val luma = ((54 * r + 183 * g + 19 * b) shr 8).coerceIn(0, 255)

                hr[r]++
                hg[g]++
                hb[b]++
                hy[luma]++

                if (r >= 253 || g >= 253 || b >= 253) clipped++
                if (luma <= 4) crushed++

                val wx = (x * WAVE_COLS) / width
                val wy = (luma * (WAVE_ROWS - 1)) / 255
                lumaAcc[wy * WAVE_COLS + wx]++

                val px = (x * PARADE_COLS) / width
                val ry = (r * (WAVE_ROWS - 1)) / 255
                val gy = (g * (WAVE_ROWS - 1)) / 255
                val by = (b * (WAVE_ROWS - 1)) / 255
                prAcc[ry * PARADE_COLS + px]++
                pgAcc[gy * PARADE_COLS + px]++
                pbAcc[by * PARADE_COLS + px]++
            }
        }

        // 直方图归一化峰顶忽略极端 0/255 尖峰，避免大片黑边压扁中间调曲线
        var histMax = 1
        for (i in 2..253) {
            histMax = max(histMax, max(max(hr[i], hg[i]), max(hb[i], hy[i])))
        }
        if (histMax <= 1) {
            for (i in 0..255) {
                histMax = max(histMax, max(max(hr[i], hg[i]), max(hb[i], hy[i])))
            }
        }

        fun normalizeDensity(acc: IntArray, cols: Int): ByteArray {
            val out = ByteArray(acc.size)
            val gain = max(1f, (height.toFloat() * width.toFloat()) / (cols * WAVE_ROWS * 0.25f))
            for (i in acc.indices) {
                val v = acc[i]
                if (v > 0) {
                    val norm = ((v * 255f) / gain).toInt().coerceIn(32, 255)
                    out[i] = norm.toByte()
                }
            }
            return out
        }

        return ScopeData(
            histR = hr,
            histG = hg,
            histB = hb,
            histLuma = hy,
            histMax = histMax,
            waveCols = WAVE_COLS,
            waveRows = WAVE_ROWS,
            lumaWave = normalizeDensity(lumaAcc, WAVE_COLS),
            paradeCols = PARADE_COLS,
            paradeR = normalizeDensity(prAcc, PARADE_COLS),
            paradeG = normalizeDensity(pgAcc, PARADE_COLS),
            paradeB = normalizeDensity(pbAcc, PARADE_COLS),
            clippedHighPct = (clipped * 100f) / total.coerceAtLeast(1),
            crushedBlackPct = (crushed * 100f) / total.coerceAtLeast(1),
        )
    }

    fun empty(): ScopeData = ScopeData(
        histR = IntArray(256),
        histG = IntArray(256),
        histB = IntArray(256),
        histLuma = IntArray(256),
        histMax = 1,
        waveCols = WAVE_COLS,
        waveRows = WAVE_ROWS,
        lumaWave = ByteArray(WAVE_COLS * WAVE_ROWS),
        paradeCols = PARADE_COLS,
        paradeR = ByteArray(PARADE_COLS * WAVE_ROWS),
        paradeG = ByteArray(PARADE_COLS * WAVE_ROWS),
        paradeB = ByteArray(PARADE_COLS * WAVE_ROWS),
        clippedHighPct = 0f,
        crushedBlackPct = 0f,
    )

    /**
     * 解析磁盘 `.cube` 3D LUT 并打包为 GLES 3.0 `GL_RGBA16F` direct ByteBuffer（R 最快序）。
     * 非 `.cube` / 1D LUT / 格式非法返回 null。
     */
    fun parseCubeLutForGl(path: String): GlCubeLutData? {
        if (!path.lowercase().endsWith(".cube")) return null
        val file = File(path)
        if (!file.isFile || file.length() <= 0L || file.length() > 16L * 1024L * 1024L) return null
        val text = runCatching { file.readText(Charsets.UTF_8) }.getOrNull() ?: return null
        return parseCubeLutTextForGl(text)
    }

    internal fun parseCubeLutTextForGl(text: String): GlCubeLutData? {
        var size = 0
        val dMin = floatArrayOf(0f, 0f, 0f)
        val dMax = floatArrayOf(1f, 1f, 1f)
        var buf: ByteBuffer? = null
        var count = 0
        var expected = 0
        val ws = Regex("\\s+")
        val oneF16 = f32ToF16(1f)

        for (rawLine in text.lineSequence()) {
            val line = rawLine.trimStart('\uFEFF').trim()
            if (line.isEmpty() || line.startsWith("#")) continue
            val parts = line.split(ws)
            when (parts[0]) {
                "TITLE" -> continue
                "LUT_1D_SIZE" -> return null
                "LUT_3D_SIZE" -> {
                    if (size != 0 || parts.size != 2) return null
                    val n = parts[1].toIntOrNull() ?: return null
                    if (n !in 2..128) return null
                    size = n
                    expected = n * n * n
                    buf = ByteBuffer.allocateDirect(expected * 8).order(ByteOrder.LITTLE_ENDIAN)
                }

                "DOMAIN_MIN" -> {
                    if (parts.size != 4) return null
                    for (i in 0..2) {
                        val v = parts[i + 1].toFloatOrNull() ?: return null
                        if (!v.isFinite()) return null
                        dMin[i] = v
                    }
                }

                "DOMAIN_MAX" -> {
                    if (parts.size != 4) return null
                    for (i in 0..2) {
                        val v = parts[i + 1].toFloatOrNull() ?: return null
                        if (!v.isFinite()) return null
                        dMax[i] = v
                    }
                }

                else -> {
                    if (parts.size != 3 || buf == null || count >= expected) return null
                    val r = parts[0].toFloatOrNull() ?: return null
                    val g = parts[1].toFloatOrNull() ?: return null
                    val b = parts[2].toFloatOrNull() ?: return null
                    if (!r.isFinite() || !g.isFinite() || !b.isFinite()) return null
                    buf.putShort(f32ToF16(r))
                    buf.putShort(f32ToF16(g))
                    buf.putShort(f32ToF16(b))
                    buf.putShort(oneF16)
                    count++
                }
            }
        }
        val finalBuf = buf ?: return null
        if (size < 2 || count != expected) return null
        finalBuf.flip()
        return GlCubeLutData(size, dMin, dMax, finalBuf)
    }

    /** 精确 IEEE-754 binary32 -> binary16（与 Rust grade.rs::f32_to_f16 同口径）。 */
    fun f32ToF16(v: Float): Short {
        if (!v.isFinite()) {
            return if (v > 0f) 0x7BFF.toShort() else 0
        }
        val clamped = min(65504f, max(-65504f, v))
        val bits = java.lang.Float.floatToRawIntBits(clamped)
        val sign = (bits ushr 16) and 0x8000
        val exp = (bits ushr 23) and 0xFF
        val frac = bits and 0x007FFFFF
        if (exp == 0) return sign.toShort()
        val newExp = exp - 127 + 15
        if (newExp >= 31) return (sign or 0x7BFF).toShort()
        if (newExp <= 0) {
            if (newExp < -10) return sign.toShort()
            val mant = frac or 0x00800000
            val shift = 14 - newExp
            val roundBit = 1 shl (shift - 1)
            val hm = (mant + roundBit - 1 + ((mant ushr shift) and 1)) ushr shift
            return (sign or hm).toShort()
        }
        val round = ((frac ushr 13) and 1) + 0x0FFF
        val rounded = frac + round
        if (rounded >= 0x00800000) {
            val e = newExp + 1
            if (e >= 31) return (sign or 0x7BFF).toShort()
            return (sign or (e shl 10)).toShort()
        }
        return (sign or (newExp shl 10) or (rounded ushr 13)).toShort()
    }
}
