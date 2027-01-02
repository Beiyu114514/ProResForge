package com.proresforge.app.studio

import android.content.ContentResolver
import android.net.Uri
import android.os.SystemClock
import com.proresforge.app.data.DngColorMode
import com.proresforge.app.data.DngMap
import com.proresforge.app.data.DngQuality
import com.proresforge.app.data.MediaFacts
import com.proresforge.app.engine.AppLog
import com.proresforge.app.engine.FFmpeg
import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.util.concurrent.ArrayBlockingQueue
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicLong
import kotlin.math.roundToLong

/**
 * 面向 MotionCam `.mcraw` / DNG ZIP / Apple ProRes 的常驻原生会话播放器：
 * - 通过 `FFmpeg.nativeOpenStudioSession` 保持单一文件句柄与 Rust Rayon 会话常驻，
 *   避免滑条拖动或逐帧播放时反复打开文件；
 * - 3 帧预读环（零堆抖动 DirectByteBuffer）配合播放期 2x2 FAST 半尺寸解码达到流畅 24–30fps；
 * - 暂停或拖动松手后自动升级当前帧为全分辨率精细解码（高达 1920px RGBA16F），
 *   RAW 全程保持未截断线性高光余量直喂 [StudioGlRenderer]。
 */
class NativeRawPlayer(
    private val resolver: ContentResolver,
    private val renderer: StudioGlRenderer,
    private val onPositionUs: (Long) -> Unit,
    private val onPlayingChanged: (Boolean) -> Unit,
) {
    private class FrameSlot(capacityBytes: Int) {
        val buf: ByteBuffer = ByteBuffer.allocateDirect(capacityBytes).order(ByteOrder.LITTLE_ENDIAN)
        var width = 0
        var height = 0
        var isRawLinear = true
        var ptsUs = 0L
    }

    private val released = AtomicBoolean(false)
    private val playing = AtomicBoolean(false)
    private val playGen = AtomicLong(0L)

    @Volatile private var sessionHandle = 0L
    @Volatile private var currentFacts: MediaFacts? = null
    @Volatile private var trimStartUs = 0L
    @Volatile private var trimEndUs = -1L
    @Volatile private var speedFactor = 1f
    @Volatile private var currentPosUs = 0L

    private val sessionLock = Any()
    private var workerThread: Thread? = null

    // 3-frame prefetch ring (1440x1440 * 8 bytes covers any aspect ratio including portrait/1:1)
    private val slotCapacity = HIRES_MAX_W * HIRES_MAX_W * 8
    private val slots = Array(3) { FrameSlot(slotCapacity) }
    private val freeQueue = ArrayBlockingQueue<FrameSlot>(3).apply {
        slots.forEach { offer(it) }
    }

    @Volatile private var pendingScrubUs = -1L
    @Volatile private var pendingHiResUpgrade = false
    @Volatile private var lastScrubAtMs = 0L

    fun open(
        uri: Uri,
        facts: MediaFacts,
        dngQuality: DngQuality,
        dngColor: DngColorMode,
        dngMap: DngMap,
        lensShading: Boolean,
    ): Boolean {
        release()
        released.set(false)
        val fdPair = FFmpeg.writeFd(uri, resolver) ?: return false
        val handle = try {
            FFmpeg.nativeOpenStudioSession(
                fd = fdPair.first,
                length = fdPair.second,
                dngQ = dngQuality.ordinal,
                dngColor = dngColor.ordinal,
                dngMap = dngMap.ordinal,
                lensShading = lensShading,
            )
        } catch (t: Throwable) {
            if (t is UnsatisfiedLinkError) {
                runCatching { android.os.ParcelFileDescriptor.adoptFd(fdPair.first).close() }
            }
            AppLog.e(TAG, "nativeOpenStudioSession failed: ${t.message}", t)
            0L
        }
        if (handle == 0L) return false

        sessionHandle = handle
        currentFacts = facts
        currentPosUs = trimStartUs
        freeQueue.clear()
        slots.forEach { freeQueue.offer(it) }

        workerThread = Thread(::runLoop, "StudioNativeRaw").apply { start() }
        seekToUs(trimStartUs, upgradeHiRes = true)
        return true
    }

    fun setTrimRange(startUs: Long, endUs: Long) {
        trimStartUs = startUs.coerceAtLeast(0L)
        trimEndUs = endUs
    }

    fun setSpeed(factor: Float) {
        speedFactor = factor.coerceIn(0.25f, 4f)
    }

    fun play() {
        if (released.get() || sessionHandle == 0L) return
        if (playing.compareAndSet(false, true)) {
            pendingHiResUpgrade = false
            playGen.incrementAndGet()
            onPlayingChanged(true)
            synchronized(sessionLock) { (sessionLock as Object).notifyAll() }
        }
    }

    fun pause() {
        if (playing.compareAndSet(true, false)) {
            playGen.incrementAndGet()
            onPlayingChanged(false)
            // 暂停时自动升级当前帧为全分辨率精解
            pendingHiResUpgrade = true
            lastScrubAtMs = SystemClock.elapsedRealtime() - HIRES_DEBOUNCE_MS
            synchronized(sessionLock) { (sessionLock as Object).notifyAll() }
        }
    }

    fun seekToUs(us: Long, upgradeHiRes: Boolean = true) {
        if (released.get() || sessionHandle == 0L) return
        val clamped = clampToDuration(us)
        currentPosUs = clamped
        pendingScrubUs = clamped
        pendingHiResUpgrade = upgradeHiRes && !playing.get()
        lastScrubAtMs = SystemClock.elapsedRealtime()
        synchronized(sessionLock) { (sessionLock as Object).notifyAll() }
    }

    fun release() {
        released.set(true)
        playing.set(false)
        playGen.incrementAndGet()
        synchronized(sessionLock) { (sessionLock as Object).notifyAll() }
        workerThread?.let { runCatching { it.join(1000) } }
        workerThread = null
        val h = sessionHandle
        sessionHandle = 0L
        if (h != 0L) {
            runCatching { FFmpeg.nativeCloseStudioSession(h) }
        }
    }

    // ------------------------------------------------------------------ 后台解码 + 3 帧预读环

    private fun runLoop() {
        val meta = IntArray(4)
        var lastFrameWallNs = 0L

        while (!released.get()) {
            val h = sessionHandle
            if (h == 0L) break

            // 1. 优先响应实时拖动（fastPreview=true 极速跟手）
            val scrub = pendingScrubUs
            if (scrub >= 0L) {
                pendingScrubUs = -1L
                decodeAndPresent(h, scrub, maxW = PLAY_MAX_W, fastPreview = true, meta = meta)
                continue
            }

            // 2. 暂停且拖动稳定 180ms 后自动升级高分辨率帧
            if (!playing.get()) {
                if (pendingHiResUpgrade &&
                    SystemClock.elapsedRealtime() - lastScrubAtMs >= HIRES_DEBOUNCE_MS
                ) {
                    pendingHiResUpgrade = false
                    decodeAndPresent(h, currentPosUs, maxW = HIRES_MAX_W, fastPreview = false, meta = meta)
                    continue
                }
                synchronized(sessionLock) {
                    if (!released.get() && !playing.get() && pendingScrubUs < 0L) {
                        runCatching { (sessionLock as Object).wait(60) }
                    }
                }
                continue
            }

            // 3. 连续播放：按帧步长推进并按 speedFactor 节拍呈现
            val fps = effectiveFps()
            val frameStepUs = (1_000_000.0 / fps).roundToLong().coerceAtLeast(8_000L)
            val endLimit = effectiveEndUs()
            var nextUs = currentPosUs + frameStepUs
            if (nextUs >= endLimit) {
                nextUs = trimStartUs
            }

            val t0 = SystemClock.elapsedRealtimeNanos()
            val ok = decodeAndPresent(h, nextUs, maxW = PLAY_MAX_W, fastPreview = true, meta = meta)
            if (!ok) {
                pause()
                continue
            }
            currentPosUs = nextUs

            val targetIntervalNs = ((frameStepUs * 1000L) / speedFactor.toDouble()).roundToLong()
            val elapsedNs = SystemClock.elapsedRealtimeNanos() - if (lastFrameWallNs == 0L) t0 else lastFrameWallNs
            val sleepMs = (targetIntervalNs - elapsedNs) / 1_000_000L
            if (sleepMs in 1..250) {
                runCatching { Thread.sleep(sleepMs) }
            }
            lastFrameWallNs = SystemClock.elapsedRealtimeNanos()
        }
    }

    private fun decodeAndPresent(
        handle: Long,
        atUs: Long,
        maxW: Int,
        fastPreview: Boolean,
        meta: IntArray,
    ): Boolean {
        val waitMs = if (playing.get()) 40L else 200L
        val slot = freeQueue.poll(waitMs, TimeUnit.MILLISECONDS) ?: return playing.get()
        val nativeArg = toNativePositionArg(atUs)
        slot.buf.clear()
        val rc = try {
            FFmpeg.nativeReadStudioFrame(
                session = handle,
                atUs = nativeArg,
                maxW = maxW,
                fastPreview = fastPreview,
                outRgba16f = slot.buf,
                outMeta = meta,
            )
        } catch (t: Throwable) {
            AppLog.w(TAG, "nativeReadStudioFrame threw: ${t.message}")
            -1
        }
        if (rc != 0 || meta[0] <= 0 || meta[1] <= 0) {
            freeQueue.offer(slot)
            return false
        }
        slot.width = meta[0]
        slot.height = meta[1]
        slot.isRawLinear = (meta[2] != 0)
        slot.ptsUs = atUs

        renderer.uploadRgba16fFrame(
            buffer = slot.buf,
            width = slot.width,
            height = slot.height,
            isRawLinear = slot.isRawLinear,
            onUploaded = { freeQueue.offer(slot) },
        )
        onPositionUs(atUs)
        return true
    }

    private fun effectiveFps(): Double {
        val f = currentFacts ?: return 25.0
        return if (f.fpsNum > 0 && f.fpsDen > 0) {
            (f.fpsNum.toDouble() / f.fpsDen.toDouble()).coerceIn(1.0, 120.0)
        } else {
            25.0
        }
    }

    private fun effectiveDurationUs(): Long {
        val f = currentFacts ?: return 0L
        if (f.durationUs > 0L) return f.durationUs
        if (f.frames > 0L) return ((f.frames.toDouble() / effectiveFps()) * 1_000_000.0).roundToLong()
        return 0L
    }

    private fun effectiveEndUs(): Long {
        val total = effectiveDurationUs()
        val end = trimEndUs
        return when {
            end > trimStartUs && total > 0L -> end.coerceAtMost(total)
            end > trimStartUs -> end
            total > 0L -> total
            else -> Long.MAX_VALUE
        }
    }

    private fun clampToDuration(us: Long): Long {
        val total = effectiveDurationUs()
        return if (total > 0L) us.coerceIn(0L, total) else us.coerceAtLeast(0L)
    }

    /** DNG ZIP 传 0 基帧号（与 nativePreview §10.5 一致）；.mcraw 与普通视频传微秒。 */
    private fun toNativePositionArg(atUs: Long): Long {
        val f = currentFacts ?: return atUs
        if (f.isDngZip && !f.isMcraw) {
            val idx = ((atUs.toDouble() / 1_000_000.0) * effectiveFps()).roundToLong()
            val maxIdx = (f.frames - 1L).coerceAtLeast(0L)
            return idx.coerceIn(0L, maxIdx)
        }
        return atUs
    }

    companion object {
        private const val TAG = "NativeRawPlayer"
        private const val PLAY_MAX_W = 960
        private const val HIRES_MAX_W = 1440
        private const val HIRES_DEBOUNCE_MS = 180L
    }
}
