package com.proresforge.app.studio

import android.content.Context
import android.media.MediaCodec
import android.media.MediaExtractor
import android.media.MediaFormat
import android.net.Uri
import com.proresforge.app.engine.AppLog
import kotlin.coroutines.coroutineContext
import kotlin.math.abs
import kotlin.math.max
import kotlin.math.pow
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.isActive
import kotlinx.coroutines.withContext

/**
 * 纯 Kotlin 音频波形峰值提取器（零 JNI / C ABI 改动）：
 * - 基于 Android Framework `MediaExtractor` + `MediaCodec`（PCM16）在后台抽样为 128 柱归一化峰值 `[0f..1f]`；
 * - 兼容 MP4 / MOV / MKV / WebM / ProRes 等标准封装；RAW 序列（.mcraw / DNG ZIP）无标准音轨时安全返回 null；
 * - 纯数学分桶与包络增益函数无 Android 依赖，可直接 JVM 单测。
 */
object AudioWaveformExtractor {

    const val DEFAULT_BUCKETS = 128

    /** 后台提取归一化峰值数组（失败/取消/无音轨返回 null）。 */
    suspend fun extractPeaks(
        context: Context,
        uri: Uri,
        bucketCount: Int = DEFAULT_BUCKETS,
        maxDecodeMs: Long = 180_000L,
    ): FloatArray? = withContext(Dispatchers.IO) {
        val extractor = MediaExtractor()
        var codec: MediaCodec? = null
        try {
            extractor.setDataSource(context, uri, null)
            var aTrack = -1
            var aFmt: MediaFormat? = null
            for (i in 0 until extractor.trackCount) {
                val f = extractor.getTrackFormat(i)
                val mime = f.getString(MediaFormat.KEY_MIME) ?: continue
                if (mime.startsWith("audio/")) {
                    aTrack = i
                    aFmt = f
                    break
                }
            }
            if (aTrack < 0 || aFmt == null) return@withContext null
            val mime = aFmt.getString(MediaFormat.KEY_MIME) ?: return@withContext null
            val durationUs = if (aFmt.containsKey(MediaFormat.KEY_DURATION)) {
                aFmt.getLong(MediaFormat.KEY_DURATION)
            } else {
                0L
            }
            if (durationUs <= 0L) return@withContext null
            val effectiveDurUs = minOf(durationUs, maxDecodeMs * 1000L)

            extractor.selectTrack(aTrack)
            codec = MediaCodec.createDecoderByType(mime).apply {
                configure(aFmt, null, null, 0)
                start()
            }

            val buckets = FloatArray(bucketCount.coerceAtLeast(16))
            val info = MediaCodec.BufferInfo()
            var pcmBuf = ByteArray(8192)
            var inputEos = false
            var outputEos = false
            var decodedAny = false

            while (!outputEos && coroutineContext.isActive) {
                if (!inputEos) {
                    val inIdx = codec.dequeueInputBuffer(5_000)
                    if (inIdx >= 0) {
                        val buf = codec.getInputBuffer(inIdx)
                        val sz = if (buf != null) extractor.readSampleData(buf, 0) else -1
                        val pts = extractor.sampleTime
                        if (sz < 0 || (effectiveDurUs > 0L && pts > effectiveDurUs)) {
                            codec.queueInputBuffer(inIdx, 0, 0, 0L, MediaCodec.BUFFER_FLAG_END_OF_STREAM)
                            inputEos = true
                        } else {
                            codec.queueInputBuffer(inIdx, 0, sz, pts, 0)
                            extractor.advance()
                        }
                    }
                }

                val outIdx = codec.dequeueOutputBuffer(info, 5_000)
                if (outIdx >= 0) {
                    val outBuf = codec.getOutputBuffer(outIdx)
                    if (outBuf != null && info.size >= 2) {
                        if (pcmBuf.size < info.size) pcmBuf = ByteArray(info.size)
                        outBuf.position(info.offset)
                        outBuf.get(pcmBuf, 0, info.size)
                        val bucketIdx = ((info.presentationTimeUs.coerceAtLeast(0L) * buckets.size) /
                            durationUs.coerceAtLeast(1L)).toInt().coerceIn(0, buckets.lastIndex)
                        val peak = peakPcm16(pcmBuf, info.size)
                        if (peak > buckets[bucketIdx]) buckets[bucketIdx] = peak
                        decodedAny = true
                    }
                    outputEos = (info.flags and MediaCodec.BUFFER_FLAG_END_OF_STREAM) != 0
                    codec.releaseOutputBuffer(outIdx, false)
                }
            }

            if (!coroutineContext.isActive || !decodedAny) return@withContext null
            normalizePeaks(buckets)
        } catch (t: Throwable) {
            AppLog.i(TAG, "AudioWaveformExtractor skipped: ${t.message}")
            null
        } finally {
            runCatching { codec?.stop() }
            runCatching { codec?.release() }
            runCatching { extractor.release() }
        }
    }

    /** 计算小端 PCM16 缓冲的归一化最大绝对峰值 `[0..1]`（步长抽样加速）。 */
    fun peakPcm16(pcm: ByteArray, size: Int, stepBytes: Int = 8): Float {
        if (size < 2) return 0f
        val stride = max(2, stepBytes and 1.inv())
        var maxAbs = 0
        var i = 0
        while (i + 1 < size) {
            val lo = pcm[i].toInt() and 0xFF
            val hi = pcm[i + 1].toInt()
            val sample = abs((hi shl 8) or lo)
            if (sample > maxAbs) maxAbs = sample
            i += stride
        }
        return (maxAbs / 32768f).coerceIn(0f, 1f)
    }

    /** 峰值数组归一化（避免静音/低音量轨贴底难辨识，同时保留整体动态）。 */
    fun normalizePeaks(peaks: FloatArray): FloatArray {
        var maxPeak = 0f
        for (p in peaks) if (p > maxPeak) maxPeak = p
        if (maxPeak <= 1e-4f) return peaks
        val scale = if (maxPeak < 0.99f) 1f / maxPeak else 1f
        return FloatArray(peaks.size) { i -> (peaks[i] * scale).coerceIn(0f, 1f) }
    }

    /** dB 增益转线性振幅倍数（静音返回 0）。 */
    fun gainMultiplier(gainDb: Float, muted: Boolean): Float {
        if (muted) return 0f
        return 10.0.pow((gainDb.coerceIn(-24f, 12f) / 20.0)).toFloat()
    }

    /**
     * 计算 Trim 区间内任意归一化位置 `relMs ∈ [0, trimmedMs]` 的淡入/淡出包络系数 `[0..1]`。
     */
    fun fadeEnvelope(relMs: Long, trimmedMs: Long, fadeInMs: Int, fadeOutMs: Int): Float {
        if (trimmedMs <= 0L) return 1f
        val r = relMs.coerceIn(0L, trimmedMs).toFloat()
        val t = trimmedMs.toFloat()
        var env = 1f
        if (fadeInMs > 0) {
            val fi = fadeInMs.toFloat().coerceAtMost(t)
            if (fi > 0f && r < fi) env = minOf(env, (r / fi).coerceIn(0f, 1f))
        }
        if (fadeOutMs > 0) {
            val fo = fadeOutMs.toFloat().coerceAtMost(t)
            if (fo > 0f && r > t - fo) env = minOf(env, ((t - r) / fo).coerceIn(0f, 1f))
        }
        return env
    }

    private const val TAG = "AudioWaveform"
}
