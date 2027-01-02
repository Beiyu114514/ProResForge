package com.proresforge.app.studio

import android.content.Context
import android.media.AudioAttributes
import android.media.AudioFormat
import android.media.AudioTrack
import android.media.MediaCodec
import android.media.MediaExtractor
import android.media.MediaFormat
import android.net.Uri
import android.os.SystemClock
import android.view.Surface
import com.proresforge.app.engine.AppLog
import java.util.concurrent.atomic.AtomicBoolean
import kotlin.math.pow

/**
 * 面向普通视频（H.264 / H.265 / VP9）的硬件 MediaCodec 零拷贝播放器：
 * - 视频直出到 [StudioGlRenderer] 的 SurfaceTexture (GL_TEXTURE_EXTERNAL_OES)，60fps 实时调色；
 * - 伴音经独立 MediaCodec + AudioTrack 与视频时钟同步播放（支持静音/增益/Trim 区间循环与变速）；
 * - 若容器/编码器不支持硬解（例如 Apple ProRes / .mcraw / DNG ZIP），[open] 返回 false，
 *   由上层无缝切换至 [NativeRawPlayer]。
 */
class HwVideoPlayer(
    private val context: Context,
    private val onPositionUs: (Long) -> Unit,
    private val onPlayingChanged: (Boolean) -> Unit,
) {
    private val lock = Any()
    private val playing = AtomicBoolean(false)
    private val released = AtomicBoolean(false)

    @Volatile private var trimStartUs = 0L
    @Volatile private var trimEndUs = -1L
    @Volatile private var speedFactor = 1f
    @Volatile private var audioMuted = false
    @Volatile private var audioGainDb = 0f
    @Volatile private var seekTargetUs = -1L

    private var currentUri: Uri? = null
    private var outputSurface: Surface? = null
    private var durationUs = 0L
    private var videoWidth = 0
    private var videoHeight = 0

    private var videoThread: Thread? = null
    private var audioThread: Thread? = null

    fun open(uri: Uri, surface: Surface): Boolean {
        release()
        released.set(false)
        val probe = MediaExtractor()
        return try {
            probe.setDataSource(context, uri, null)
            var vTrack = -1
            var vFmt: MediaFormat? = null
            for (i in 0 until probe.trackCount) {
                val f = probe.getTrackFormat(i)
                val mime = f.getString(MediaFormat.KEY_MIME) ?: continue
                if (mime.startsWith("video/")) {
                    vTrack = i
                    vFmt = f
                    break
                }
            }
            if (vTrack < 0 || vFmt == null) return false
            val mime = vFmt.getString(MediaFormat.KEY_MIME) ?: return false
            // ProRes / raw 均不走 MediaCodec，交由 NativeRawPlayer 常驻会话
            if (mime.contains("prores", true) || mime.contains("raw", true)) return false

            // 禁止 MediaCodec 隐式旋转 Surface，统一交由 StudioGlRenderer 处理 containerRotationDeg
            if (vFmt.containsKey(MediaFormat.KEY_ROTATION)) {
                vFmt.setInteger(MediaFormat.KEY_ROTATION, 0)
            }
            // 预检能否创建并配置硬件解码器
            val testCodec = MediaCodec.createDecoderByType(mime)
            try {
                testCodec.configure(vFmt, surface, null, 0)
            } finally {
                runCatching { testCodec.release() }
            }

            videoWidth = vFmt.getInteger(MediaFormat.KEY_WIDTH)
            videoHeight = vFmt.getInteger(MediaFormat.KEY_HEIGHT)
            durationUs = if (vFmt.containsKey(MediaFormat.KEY_DURATION)) {
                vFmt.getLong(MediaFormat.KEY_DURATION)
            } else {
                0L
            }
            currentUri = uri
            outputSurface = surface
            startPlaybackLoop(uri, surface)
            seekToUs(0L)
            true
        } catch (t: Throwable) {
            AppLog.i(TAG, "HwVideoPlayer 不可用，回退 NativeRawPlayer: ${t.message}")
            false
        } finally {
            runCatching { probe.release() }
        }
    }

    fun videoDimensions(): Pair<Int, Int> = videoWidth to videoHeight

    fun setTrimRange(startUs: Long, endUs: Long) {
        trimStartUs = startUs.coerceAtLeast(0L)
        trimEndUs = endUs
    }

    fun setSpeed(factor: Float) {
        speedFactor = factor.coerceIn(0.25f, 4f)
    }

    fun setAudioAdjust(gainDb: Float, muted: Boolean) {
        audioGainDb = gainDb.coerceIn(-24f, 12f)
        audioMuted = muted
    }

    fun play() {
        if (released.get() || currentUri == null) return
        if (playing.compareAndSet(false, true)) {
            onPlayingChanged(true)
            synchronized(lock) { (lock as Object).notifyAll() }
        }
    }

    fun pause() {
        if (playing.compareAndSet(true, false)) {
            onPlayingChanged(false)
            synchronized(lock) { (lock as Object).notifyAll() }
        }
    }

    fun seekToUs(us: Long) {
        if (released.get() || currentUri == null) return
        seekTargetUs = us.coerceAtLeast(0L)
        synchronized(lock) { (lock as Object).notifyAll() }
    }

    fun release() {
        released.set(true)
        playing.set(false)
        synchronized(lock) { (lock as Object).notifyAll() }
        videoThread?.let { runCatching { it.join(800) } }
        audioThread?.let { runCatching { it.join(800) } }
        videoThread = null
        audioThread = null
        currentUri = null
        outputSurface = null
    }

    private fun startPlaybackLoop(uri: Uri, surface: Surface) {
        videoThread = Thread({ runVideoLoop(uri, surface) }, "StudioHwVideo").apply { start() }
        audioThread = Thread({ runAudioLoop(uri) }, "StudioHwAudio").apply { start() }
    }

    private fun runVideoLoop(uri: Uri, surface: Surface) {
        val extractor = MediaExtractor()
        var codec: MediaCodec? = null
        try {
            extractor.setDataSource(context, uri, null)
            var vTrack = -1
            var vFmt: MediaFormat? = null
            for (i in 0 until extractor.trackCount) {
                val f = extractor.getTrackFormat(i)
                if (f.getString(MediaFormat.KEY_MIME)?.startsWith("video/") == true) {
                    vTrack = i
                    vFmt = f
                    break
                }
            }
            if (vTrack < 0 || vFmt == null) return
            if (vFmt.containsKey(MediaFormat.KEY_ROTATION)) {
                vFmt.setInteger(MediaFormat.KEY_ROTATION, 0)
            }
            extractor.selectTrack(vTrack)
            val mime = vFmt.getString(MediaFormat.KEY_MIME) ?: return
            codec = MediaCodec.createDecoderByType(mime).apply {
                configure(vFmt, surface, null, 0)
                start()
            }

            val info = MediaCodec.BufferInfo()
            var baseWallUs = 0L
            var baseMediaUs = -1L
            var inputEos = false
            var lastReportedMs = 0L

            while (!released.get()) {
                // Handle seek
                val pendingSeek = seekTargetUs
                if (pendingSeek >= 0L) {
                    seekTargetUs = -1L
                    extractor.seekTo(pendingSeek, MediaExtractor.SEEK_TO_PREVIOUS_SYNC)
                    codec.flush()
                    inputEos = false
                    baseMediaUs = -1L

                    // Decode forward to exact target frame and render it immediately
                    var rendered = false
                    var steps = 0
                    while (!released.get() && !rendered && steps++ < 180) {
                        val inIdx = codec.dequeueInputBuffer(8_000)
                        if (inIdx >= 0 && !inputEos) {
                            val buf = codec.getInputBuffer(inIdx)
                            val sz = if (buf != null) extractor.readSampleData(buf, 0) else -1
                            if (sz < 0) {
                                codec.queueInputBuffer(inIdx, 0, 0, 0L, MediaCodec.BUFFER_FLAG_END_OF_STREAM)
                                inputEos = true
                            } else {
                                codec.queueInputBuffer(inIdx, 0, sz, extractor.sampleTime, 0)
                                extractor.advance()
                            }
                        }
                        val outIdx = codec.dequeueOutputBuffer(info, 8_000)
                        if (outIdx >= 0) {
                            val reached = info.presentationTimeUs >= pendingSeek - 20_000L ||
                                (info.flags and MediaCodec.BUFFER_FLAG_END_OF_STREAM) != 0
                            codec.releaseOutputBuffer(outIdx, reached)
                            if (reached) {
                                rendered = true
                                onPositionUs(info.presentationTimeUs)
                            }
                        }
                    }
                    continue
                }

                if (!playing.get()) {
                    baseMediaUs = -1L
                    synchronized(lock) {
                        if (!released.get() && !playing.get() && seekTargetUs < 0L) {
                            runCatching { (lock as Object).wait(100) }
                        }
                    }
                    continue
                }

                // Feed input
                if (!inputEos) {
                    val inIdx = codec.dequeueInputBuffer(5_000)
                    if (inIdx >= 0) {
                        val buf = codec.getInputBuffer(inIdx)
                        val sz = if (buf != null) extractor.readSampleData(buf, 0) else -1
                        if (sz < 0) {
                            codec.queueInputBuffer(inIdx, 0, 0, 0L, MediaCodec.BUFFER_FLAG_END_OF_STREAM)
                            inputEos = true
                        } else {
                            codec.queueInputBuffer(inIdx, 0, sz, extractor.sampleTime, 0)
                            extractor.advance()
                        }
                    }
                }

                // Drain output with speed-scaled wall-clock pacing
                val outIdx = codec.dequeueOutputBuffer(info, 8_000)
                if (outIdx >= 0) {
                    val pts = info.presentationTimeUs
                    val endBound = trimEndUs
                    val eos = (info.flags and MediaCodec.BUFFER_FLAG_END_OF_STREAM) != 0
                    if (eos || (endBound > 0L && pts >= endBound)) {
                        codec.releaseOutputBuffer(outIdx, false)
                        // Loop cleanly back to trimStartUs
                        seekTargetUs = trimStartUs
                        continue
                    }

                    val nowUs = SystemClock.elapsedRealtimeNanos() / 1000L
                    if (baseMediaUs < 0L) {
                        baseMediaUs = pts
                        baseWallUs = nowUs
                    } else {
                        val mediaDelta = ((pts - baseMediaUs).toDouble() / speedFactor.toDouble()).toLong()
                        val targetWallUs = baseWallUs + mediaDelta
                        val waitMs = (targetWallUs - nowUs) / 1000L
                        if (waitMs in 2..200) {
                            runCatching { Thread.sleep(waitMs) }
                        } else if (waitMs < -150) {
                            baseMediaUs = pts
                            baseWallUs = SystemClock.elapsedRealtimeNanos() / 1000L
                        }
                    }

                    codec.releaseOutputBuffer(outIdx, true)
                    val nowMs = SystemClock.elapsedRealtime()
                    if (nowMs - lastReportedMs >= 33L) {
                        lastReportedMs = nowMs
                        onPositionUs(pts)
                    }
                }
            }
        } catch (t: Throwable) {
            AppLog.w(TAG, "HwVideoPlayer video loop ended: ${t.message}")
        } finally {
            runCatching { codec?.stop() }
            runCatching { codec?.release() }
            runCatching { extractor.release() }
        }
    }

    private fun runAudioLoop(uri: Uri) {
        val extractor = MediaExtractor()
        var codec: MediaCodec? = null
        var track: AudioTrack? = null
        try {
            extractor.setDataSource(context, uri, null)
            var aTrack = -1
            var aFmt: MediaFormat? = null
            for (i in 0 until extractor.trackCount) {
                val f = extractor.getTrackFormat(i)
                if (f.getString(MediaFormat.KEY_MIME)?.startsWith("audio/") == true) {
                    aTrack = i
                    aFmt = f
                    break
                }
            }
            if (aTrack < 0 || aFmt == null) return
            extractor.selectTrack(aTrack)
            val mime = aFmt.getString(MediaFormat.KEY_MIME) ?: return
            val sampleRate = aFmt.getInteger(MediaFormat.KEY_SAMPLE_RATE)
            val ch = aFmt.getInteger(MediaFormat.KEY_CHANNEL_COUNT)
            val chMask = if (ch == 1) AudioFormat.CHANNEL_OUT_MONO else AudioFormat.CHANNEL_OUT_STEREO
            val minBuf = AudioTrack.getMinBufferSize(sampleRate, chMask, AudioFormat.ENCODING_PCM_16BIT)
                .coerceAtLeast(4096)

            codec = MediaCodec.createDecoderByType(mime).apply {
                configure(aFmt, null, null, 0)
                start()
            }
            track = AudioTrack.Builder()
                .setAudioAttributes(
                    AudioAttributes.Builder()
                        .setUsage(AudioAttributes.USAGE_MEDIA)
                        .setContentType(AudioAttributes.CONTENT_TYPE_MOVIE)
                        .build(),
                )
                .setAudioFormat(
                    AudioFormat.Builder()
                        .setSampleRate(sampleRate)
                        .setChannelMask(chMask)
                        .setEncoding(AudioFormat.ENCODING_PCM_16BIT)
                        .build(),
                )
                .setBufferSizeInBytes(minBuf * 2)
                .setTransferMode(AudioTrack.MODE_STREAM)
                .build()

            val info = MediaCodec.BufferInfo()
            var lastSyncSeek = -1L
            var pcmBuf = ByteArray(8192)
            var inputEos = false

            while (!released.get()) {
                val curSeek = seekTargetUs
                if (curSeek >= 0L && curSeek != lastSyncSeek) {
                    lastSyncSeek = curSeek
                    extractor.seekTo(curSeek, MediaExtractor.SEEK_TO_CLOSEST_SYNC)
                    codec.flush()
                    track.pause()
                    track.flush()
                    inputEos = false
                }
                if (!playing.get() || audioMuted || kotlin.math.abs(speedFactor - 1f) > 0.05f) {
                    if (track.playState == AudioTrack.PLAYSTATE_PLAYING) track.pause()
                    synchronized(lock) {
                        if (!released.get()) runCatching { (lock as Object).wait(80) }
                    }
                    continue
                }
                if (track.playState != AudioTrack.PLAYSTATE_PLAYING) track.play()

                val linearGain = 10.0.pow((audioGainDb / 20.0)).toFloat().coerceIn(0f, 4f)
                track.setVolume(linearGain.coerceAtMost(1f))
                val boostGain = if (linearGain > 1.005f) linearGain else 1f

                if (!inputEos) {
                    val inIdx = codec.dequeueInputBuffer(5_000)
                    if (inIdx >= 0) {
                        val buf = codec.getInputBuffer(inIdx)
                        val sz = if (buf != null) extractor.readSampleData(buf, 0) else -1
                        if (sz < 0) {
                            codec.queueInputBuffer(inIdx, 0, 0, 0L, MediaCodec.BUFFER_FLAG_END_OF_STREAM)
                            inputEos = true
                        } else {
                            codec.queueInputBuffer(inIdx, 0, sz, extractor.sampleTime, 0)
                            extractor.advance()
                        }
                    }
                }
                val outIdx = codec.dequeueOutputBuffer(info, 8_000)
                if (outIdx >= 0) {
                    val outBuf = codec.getOutputBuffer(outIdx)
                    val endBound = trimEndUs
                    if (endBound > 0L && info.presentationTimeUs >= endBound) {
                        codec.releaseOutputBuffer(outIdx, false)
                        extractor.seekTo(trimStartUs, MediaExtractor.SEEK_TO_CLOSEST_SYNC)
                        codec.flush()
                        inputEos = false
                        continue
                    }
                    if (outBuf != null && info.size > 0) {
                        if (pcmBuf.size < info.size) pcmBuf = ByteArray(info.size)
                        outBuf.position(info.offset)
                        outBuf.get(pcmBuf, 0, info.size)
                        if (boostGain > 1.005f) {
                            var i = 0
                            while (i + 1 < info.size) {
                                val lo = pcmBuf[i].toInt() and 0xFF
                                val hi = pcmBuf[i + 1].toInt()
                                val sample = ((hi shl 8) or lo)
                                val scaled = (sample * boostGain).toInt().coerceIn(-32768, 32767)
                                pcmBuf[i] = (scaled and 0xFF).toByte()
                                pcmBuf[i + 1] = ((scaled ushr 8) and 0xFF).toByte()
                                i += 2
                            }
                        }
                        track.write(pcmBuf, 0, info.size)
                    }
                    codec.releaseOutputBuffer(outIdx, false)
                    if ((info.flags and MediaCodec.BUFFER_FLAG_END_OF_STREAM) != 0) {
                        extractor.seekTo(trimStartUs, MediaExtractor.SEEK_TO_CLOSEST_SYNC)
                        codec.flush()
                        inputEos = false
                    }
                }
            }
        } catch (t: Throwable) {
            AppLog.w(TAG, "HwVideoPlayer audio loop ended: ${t.message}")
        } finally {
            runCatching { track?.stop() }
            runCatching { track?.release() }
            runCatching { codec?.stop() }
            runCatching { codec?.release() }
            runCatching { extractor.release() }
        }
    }

    companion object {
        private const val TAG = "HwVideoPlayer"
    }
}
