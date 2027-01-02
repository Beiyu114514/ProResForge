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

    /** Per-open isolated session state so a slow exiting worker never touches a newer session. */
    private class SessionState(
        val gen: Long,
        val handle: Long,
        val facts: MediaFacts,
        val slotCapacity: Int,
    ) {
        val closed = AtomicBoolean(false)
        val slots = Array(3) { FrameSlot(slotCapacity) }
        val freeQueue = ArrayBlockingQueue<FrameSlot>(3).apply {
            slots.forEach { offer(it) }
        }
        var worker: Thread? = null
    }

    private val released = AtomicBoolean(false)
    private val playing = AtomicBoolean(false)
    private val playGen = AtomicLong(0L)
    private val sessionGen = AtomicLong(0L)

    @Volatile private var activeSession: SessionState? = null
    @Volatile private var trimStartUs = 0L
    @Volatile private var trimEndUs = -1L
    @Volatile private var speedFactor = 1f
    @Volatile private var currentPosUs = 0L
    @Volatile private var fallbackFps = 25.0

    private val sessionLock = Any()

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
        val gen = sessionGen.incrementAndGet()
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
        if (sessionGen.get() != gen || released.get()) {
            runCatching { FFmpeg.nativeCloseStudioSession(handle) }
            return false
        }

        // Lazy-allocate direct buffers only when a session actually opens; sized to source aspect.
        val maxDim = maxOf(facts.width, facts.height).coerceIn(2, HIRES_MAX_W)
        val slotCapacity = maxDim * maxDim * 8
        val session = SessionState(gen = gen, handle = handle, facts = facts, slotCapacity = slotCapacity)
        activeSession = session
        currentPosUs = trimStartUs

        val t = Thread({ runLoop(session) }, "StudioNativeRaw-$gen")
        session.worker = t
        t.start()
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

    fun setFallbackFps(fps: Double) {
        fallbackFps = fps.coerceIn(1.0, 120.0)
    }

    fun play() {
        val s = activeSession ?: return
        if (released.get() || s.closed.get() || s.handle == 0L) return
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
        val s = activeSession ?: return
        if (released.get() || s.closed.get() || s.handle == 0L) return
        val clamped = clampToDuration(us, s.facts)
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
        sessionGen.incrementAndGet()
        val prev = activeSession
        activeSession = null
        prev?.closed?.set(true)
        synchronized(sessionLock) { (sessionLock as Object).notifyAll() }
        prev?.worker?.let { worker ->
            if (worker !== Thread.currentThread()) {
                runCatching { worker.join(1000) }
            }
        }
        // Native handle is closed by the worker thread in its finally block once it exits,
        // preventing use-after-free if nativeReadStudioFrame runs longer than the join timeout.
    }

    // ------------------------------------------------------------------ 后台解码 + 3 帧预读环

    private fun runLoop(session: SessionState) {
        val meta = IntArray(4)
        var lastFrameWallNs = 0L

        try {
            while (!released.get() && !session.closed.get() && sessionGen.get() == session.gen) {
                // 1. 优先响应实时拖动（fastPreview=true 极速跟手）
                val scrub = pendingScrubUs
                if (scrub >= 0L) {
                    pendingScrubUs = -1L
                    decodeAndPresent(session, scrub, maxW = PLAY_MAX_W, fastPreview = true, meta = meta)
                    continue
                }

                // 2. 暂停且拖动稳定 180ms 后自动升级高分辨率帧
                if (!playing.get()) {
                    if (pendingHiResUpgrade &&
                        SystemClock.elapsedRealtime() - lastScrubAtMs >= HIRES_DEBOUNCE_MS
                    ) {
                        pendingHiResUpgrade = false
                        decodeAndPresent(session, currentPosUs, maxW = HIRES_MAX_W, fastPreview = false, meta = meta)
                        continue
                    }
                    synchronized(sessionLock) {
                        if (!released.get() && !session.closed.get() &&
                            sessionGen.get() == session.gen &&
                            !playing.get() && pendingScrubUs < 0L
                        ) {
                            runCatching { (sessionLock as Object).wait(60) }
                        }
                    }
                    continue
                }

                // 3. 连续播放：按帧步长推进并按 speedFactor 节拍呈现
                val fps = effectiveFps(session.facts)
                val frameStepUs = (1_000_000.0 / fps).roundToLong().coerceAtLeast(8_000L)
                val endLimit = effectiveEndUs(session.facts)
                var nextUs = currentPosUs + frameStepUs
                if (nextUs >= endLimit) {
                    nextUs = trimStartUs
                }

                val t0 = SystemClock.elapsedRealtimeNanos()
                val ok = decodeAndPresent(session, nextUs, maxW = PLAY_MAX_W, fastPreview = true, meta = meta)
                if (!ok) {
                    if (sessionGen.get() == session.gen && !session.closed.get()) pause()
                    continue
                }
                if (sessionGen.get() != session.gen || session.closed.get()) break
                currentPosUs = nextUs

                val targetIntervalNs = ((frameStepUs * 1000L) / speedFactor.toDouble()).roundToLong()
                val elapsedNs = SystemClock.elapsedRealtimeNanos() - if (lastFrameWallNs == 0L) t0 else lastFrameWallNs
                val sleepMs = (targetIntervalNs - elapsedNs) / 1_000_000L
                if (sleepMs in 1..250) {
                    runCatching { Thread.sleep(sleepMs) }
                }
                lastFrameWallNs = SystemClock.elapsedRealtimeNanos()
            }
        } finally {
            session.closed.set(true)
            runCatching { FFmpeg.nativeCloseStudioSession(session.handle) }
        }
    }

    private fun decodeAndPresent(
        session: SessionState,
        atUs: Long,
        maxW: Int,
        fastPreview: Boolean,
        meta: IntArray,
    ): Boolean {
        if (session.closed.get() || sessionGen.get() != session.gen) return false
        val waitMs = if (playing.get()) 40L else 200L
        val slot = session.freeQueue.poll(waitMs, TimeUnit.MILLISECONDS) ?: return playing.get()
        if (session.closed.get() || sessionGen.get() != session.gen) {
            session.freeQueue.offer(slot)
            return false
        }
        val nativeArg = toNativePositionArg(atUs, session.facts)
        slot.buf.clear()
        val rc = try {
            FFmpeg.nativeReadStudioFrame(
                session = session.handle,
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
        if (session.closed.get() || sessionGen.get() != session.gen ||
            rc != 0 || meta[0] <= 0 || meta[1] <= 0
        ) {
            session.freeQueue.offer(slot)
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
            onUploaded = { session.freeQueue.offer(slot) },
        )
        if (!session.closed.get() && sessionGen.get() == session.gen) {
            onPositionUs(atUs)
        }
        return true
    }

    private fun effectiveFps(f: MediaFacts): Double =
        if (f.fpsNum > 0 && f.fpsDen > 0) {
            (f.fpsNum.toDouble() / f.fpsDen.toDouble()).coerceIn(1.0, 120.0)
        } else {
            fallbackFps
        }

    private fun effectiveDurationUs(f: MediaFacts): Long {
        if (f.durationUs > 0L) return f.durationUs
        if (f.frames > 0L) return ((f.frames.toDouble() / effectiveFps(f)) * 1_000_000.0).roundToLong()
        return 0L
    }

    private fun effectiveEndUs(f: MediaFacts): Long {
        val total = effectiveDurationUs(f)
        val end = trimEndUs
        return when {
            end > trimStartUs && total > 0L -> end.coerceAtMost(total)
            end > trimStartUs -> end
            total > 0L -> total
            else -> Long.MAX_VALUE
        }
    }

    private fun clampToDuration(us: Long, f: MediaFacts): Long {
        val total = effectiveDurationUs(f)
        return if (total > 0L) us.coerceIn(0L, total) else us.coerceAtLeast(0L)
    }

    /** DNG ZIP 传 0 基帧号（与 nativePreview §10.5 一致）；.mcraw 与普通视频传微秒。 */
    private fun toNativePositionArg(atUs: Long, f: MediaFacts): Long {
        if (f.isDngZip && !f.isMcraw) {
            val idx = ((atUs.toDouble() / 1_000_000.0) * effectiveFps(f)).roundToLong()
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
