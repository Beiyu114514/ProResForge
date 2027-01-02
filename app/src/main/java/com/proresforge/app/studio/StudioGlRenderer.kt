package com.proresforge.app.studio

import android.graphics.SurfaceTexture
import android.opengl.EGL14
import android.opengl.EGLConfig
import android.opengl.EGLContext
import android.opengl.EGLDisplay
import android.opengl.EGLSurface
import android.opengl.GLES11Ext
import android.opengl.GLES30
import android.os.Handler
import android.os.HandlerThread
import android.os.SystemClock
import android.view.Surface
import com.proresforge.app.data.ClipEdit
import com.proresforge.app.data.ColorGrade
import com.proresforge.app.data.DngMap
import com.proresforge.app.engine.AppLog
import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.nio.FloatBuffer
import kotlin.math.abs
import kotlin.math.cos
import kotlin.math.max
import kotlin.math.pow
import kotlin.math.sin

/**
 * 实时渲染参数快照（纯值对象，由 StudioViewModel 推送给 GL 线程，零锁竞争）。
 */
data class StudioRenderParams(
    val grade: ColorGrade = ColorGrade(),
    val clip: ClipEdit = ClipEdit(),
    val containerRotationDeg: Int = 0,
    val dngMap: DngMap = DngMap.NONE,
    val lutIntensity: Float = 1f,
    val previewCrop: Boolean = false,
    val splitCompare: Boolean = false,
    val splitX: Float = 0.5f,
    val bypassGrade: Boolean = false,
    val zebraEnabled: Boolean = false,
    val zebraThreshold: Float = 0.96f,
    val falseColorEnabled: Boolean = false,
    val scopeMode: ScopeMode = ScopeMode.OFF,
    val hdrTransferCode: Int = 0, // 0=SDR, 1=PQ(smpte2084), 2=HLG(arib-std-b67)
)

/**
 * Studio GLES 3.0 实时调色与示波器渲染引擎（纯 Android Framework EGL14/GLES30，
 * 不碰 CMake 链接图，100% 遵守 minSdk=24 门禁）。
 *
 * 双 Producer 架构：
 * - OES 路径（MediaCodec -> SurfaceTexture -> GL_TEXTURE_EXTERNAL_OES）：普通 H.264/H.265/VP9 60fps 零拷贝播放；
 * - RGBA16F 路径（NativeRawPlayer -> glTexImage2D GL_RGBA16F）：MotionCam .mcraw / DNG ZIP 保留线性高光余量、
 *   Apple ProRes 保留 10-bit 精度。
 *
 * 着色器数学与 Rust `grade.rs` / C++ `pf_color_ref.h` 逐公式 100% 对齐，
 * 并通过双缓冲 GLES 3.0 PBO 异步回读 256x144 FBO 实现零阻塞实时示波器。
 */
class StudioGlRenderer(
    private val onScopeUpdated: (ScopeData) -> Unit,
    private val onOesSurfaceReady: (Surface) -> Unit,
) {
    private val glThread = HandlerThread("ProResForge-StudioGL").apply { start() }
    private val glHandler = Handler(glThread.looper)

    @Volatile
    private var released = false

    @Volatile
    private var params = StudioRenderParams()

    // EGL state (GL thread only)
    private var eglDisplay: EGLDisplay = EGL14.EGL_NO_DISPLAY
    private var eglContext: EGLContext = EGL14.EGL_NO_CONTEXT
    private var eglSurface: EGLSurface = EGL14.EGL_NO_SURFACE
    private var eglConfig: EGLConfig? = null
    private var viewportW = 0
    private var viewportH = 0

    // Programs (GL thread only)
    private var prog2d = 0
    private var progOes = 0
    private var quadVbo = 0

    // Input textures
    private var texOes = 0
    private var oesSurfaceTexture: SurfaceTexture? = null
    private var oesSurface: Surface? = null
    private val oesTexMatrix = FloatArray(16).apply {
        this[0] = 1f; this[5] = 1f; this[10] = 1f; this[15] = 1f
    }
    private var oesFrameAvailable = false

    private var texRgba16f = 0
    private var texRgbaW = 0
    private var texRgbaH = 0
    private var sourceW = 16
    private var sourceH = 9
    private var activeIsOes = false
    private var activeIsRawLinear = false
    private var hasAnyFrame = false

    // 3D LUT texture (GL_RGBA16F)
    private var texLut3d = 0
    private var lutSize = 0
    private var lutDomainMin = floatArrayOf(0f, 0f, 0f)
    private var lutDomainMax = floatArrayOf(1f, 1f, 1f)

    // ColorGrade v2: 256x1 RGBA16F Tone Curves LUT (R, G, B, Master)
    private var texCurves = 0
    private var lastCurvesRef: com.proresforge.app.data.ToneCurves? = null
    private val curvesBuf: ByteBuffer = ByteBuffer.allocateDirect(256 * 8).order(ByteOrder.LITTLE_ENDIAN)

    // 256x144 FBO + double-buffered PBO for async scope readback
    private var scopeFbo = 0
    private var scopeTex = 0
    private val scopePbos = IntArray(2)
    private var pboWriteIdx = 0
    private var pboPrimed = false
    private var lastScopeAtMs = 0L
    private val scopeBytes = ByteArray(SCOPE_W * SCOPE_H * 4)

    // Pending frame upload guard (coalesces rapid uploads)
    @Volatile
    private var renderScheduled = false

    fun attachSurface(surfaceTexture: SurfaceTexture, width: Int, height: Int) {
        if (released) return
        glHandler.post {
            initEglAndGl(surfaceTexture, width, height)
            drawNow()
        }
    }

    fun resizeSurface(width: Int, height: Int) {
        if (released) return
        glHandler.post {
            viewportW = width.coerceAtLeast(1)
            viewportH = height.coerceAtLeast(1)
            drawNow()
        }
    }

    fun detachSurface(onDetached: (() -> Unit)? = null) {
        if (released) {
            onDetached?.invoke()
            return
        }
        glHandler.post {
            try {
                releaseGlSurfaceOnly()
            } finally {
                onDetached?.invoke()
            }
        }
    }

    fun updateParams(newParams: StudioRenderParams) {
        params = newParams
        requestRender()
    }

    fun setOesVideoDimensions(width: Int, height: Int) {
        if (released) return
        glHandler.post {
            if (width > 0 && height > 0) {
                sourceW = width
                sourceH = height
                activeIsOes = true
                activeIsRawLinear = false
            }
        }
    }

    /** 上传来自 NativeRawPlayer 的直接内存 RGBA16F 帧并在上传后立刻重绘。 */
    fun uploadRgba16fFrame(
        buffer: ByteBuffer,
        width: Int,
        height: Int,
        isRawLinear: Boolean,
        onUploaded: (() -> Unit)? = null,
    ) {
        if (released || width <= 0 || height <= 0) {
            onUploaded?.invoke()
            return
        }
        glHandler.post {
            try {
                if (eglContext == EGL14.EGL_NO_CONTEXT) return@post
                GLES30.glActiveTexture(GLES30.GL_TEXTURE0)
                GLES30.glBindTexture(GLES30.GL_TEXTURE_2D, texRgba16f)
                buffer.position(0)
                GLES30.glPixelStorei(GLES30.GL_UNPACK_ALIGNMENT, 2)
                if (texRgbaW != width || texRgbaH != height) {
                    GLES30.glTexImage2D(
                        GLES30.GL_TEXTURE_2D,
                        0,
                        GLES30.GL_RGBA16F,
                        width,
                        height,
                        0,
                        GLES30.GL_RGBA,
                        GLES30.GL_HALF_FLOAT,
                        buffer,
                    )
                    texRgbaW = width
                    texRgbaH = height
                } else {
                    GLES30.glTexSubImage2D(
                        GLES30.GL_TEXTURE_2D,
                        0,
                        0,
                        0,
                        width,
                        height,
                        GLES30.GL_RGBA,
                        GLES30.GL_HALF_FLOAT,
                        buffer,
                    )
                }
                sourceW = width
                sourceH = height
                activeIsOes = false
                activeIsRawLinear = isRawLinear
                hasAnyFrame = true
                drawNow()
            } finally {
                onUploaded?.invoke()
            }
        }
    }

    /** 上传或清空 `.cube` 3D LUT（已由后台 IO 解析为 GL_RGBA16F ByteBuffer）。 */
    fun setCubeLut(lut: GlCubeLutData?) {
        if (released) return
        glHandler.post {
            if (eglContext == EGL14.EGL_NO_CONTEXT) return@post
            if (lut == null) {
                lutSize = 0
            } else {
                GLES30.glActiveTexture(GLES30.GL_TEXTURE1)
                GLES30.glBindTexture(GLES30.GL_TEXTURE_3D, texLut3d)
                GLES30.glPixelStorei(GLES30.GL_UNPACK_ALIGNMENT, 2)
                lut.rgba16fBuffer.position(0)
                GLES30.glTexImage3D(
                    GLES30.GL_TEXTURE_3D,
                    0,
                    GLES30.GL_RGBA16F,
                    lut.size,
                    lut.size,
                    lut.size,
                    0,
                    GLES30.GL_RGBA,
                    GLES30.GL_HALF_FLOAT,
                    lut.rgba16fBuffer,
                )
                lutSize = lut.size
                lutDomainMin = lut.domainMin.copyOf()
                lutDomainMax = lut.domainMax.copyOf()
            }
            drawNow()
        }
    }

    fun requestRender() {
        if (released || renderScheduled) return
        renderScheduled = true
        glHandler.post {
            renderScheduled = false
            drawNow()
        }
    }

    fun release() {
        if (released) return
        released = true
        glHandler.post {
            destroyAllGl()
            glThread.quitSafely()
        }
        if (Thread.currentThread() !== glThread) {
            runCatching { glThread.join(1000) }
        }
    }

    // ------------------------------------------------------------------ EGL / GL 初始化

    private fun resetEglDisplayOnFailure() {
        if (eglDisplay != EGL14.EGL_NO_DISPLAY) {
            if (eglSurface != EGL14.EGL_NO_SURFACE) {
                EGL14.eglDestroySurface(eglDisplay, eglSurface)
                eglSurface = EGL14.EGL_NO_SURFACE
            }
            if (eglContext != EGL14.EGL_NO_CONTEXT) {
                EGL14.eglDestroyContext(eglDisplay, eglContext)
                eglContext = EGL14.EGL_NO_CONTEXT
            }
            EGL14.eglTerminate(eglDisplay)
            eglDisplay = EGL14.EGL_NO_DISPLAY
        }
        eglConfig = null
    }

    private fun initEglAndGl(surfaceTexture: SurfaceTexture, width: Int, height: Int) {
        viewportW = width.coerceAtLeast(1)
        viewportH = height.coerceAtLeast(1)

        if (eglDisplay == EGL14.EGL_NO_DISPLAY) {
            val disp = EGL14.eglGetDisplay(EGL14.EGL_DEFAULT_DISPLAY)
            if (disp == EGL14.EGL_NO_DISPLAY) {
                AppLog.e(TAG, "eglGetDisplay failed")
                return
            }
            eglDisplay = disp
            val version = IntArray(2)
            if (!EGL14.eglInitialize(eglDisplay, version, 0, version, 1)) {
                AppLog.e(TAG, "eglInitialize failed")
                eglDisplay = EGL14.EGL_NO_DISPLAY
                return
            }
            val cfgAttribs = intArrayOf(
                EGL14.EGL_RED_SIZE, 8,
                EGL14.EGL_GREEN_SIZE, 8,
                EGL14.EGL_BLUE_SIZE, 8,
                EGL14.EGL_ALPHA_SIZE, 8,
                EGL14.EGL_RENDERABLE_TYPE, EGL14.EGL_OPENGL_ES2_BIT or 0x0040, // ES3 bit
                EGL14.EGL_NONE,
            )
            val configs = arrayOfNulls<EGLConfig>(1)
            val numCfg = IntArray(1)
            if (!EGL14.eglChooseConfig(eglDisplay, cfgAttribs, 0, configs, 0, 1, numCfg, 0) ||
                numCfg[0] <= 0
            ) {
                AppLog.e(TAG, "eglChooseConfig ES3 failed")
                resetEglDisplayOnFailure()
                return
            }
            eglConfig = configs[0]
            val ctxAttribs = intArrayOf(EGL14.EGL_CONTEXT_CLIENT_VERSION, 3, EGL14.EGL_NONE)
            eglContext = EGL14.eglCreateContext(eglDisplay, eglConfig, EGL14.EGL_NO_CONTEXT, ctxAttribs, 0)
            if (eglContext == EGL14.EGL_NO_CONTEXT) {
                AppLog.e(TAG, "eglCreateContext ES3 failed")
                resetEglDisplayOnFailure()
                return
            }
        }

        if (eglSurface != EGL14.EGL_NO_SURFACE) {
            EGL14.eglDestroySurface(eglDisplay, eglSurface)
            eglSurface = EGL14.EGL_NO_SURFACE
        }
        val surfAttribs = intArrayOf(EGL14.EGL_NONE)
        eglSurface = EGL14.eglCreateWindowSurface(eglDisplay, eglConfig, surfaceTexture, surfAttribs, 0)
        if (eglSurface == EGL14.EGL_NO_SURFACE) {
            AppLog.e(TAG, "eglCreateWindowSurface failed")
            return
        }
        if (!EGL14.eglMakeCurrent(eglDisplay, eglSurface, eglSurface, eglContext)) {
            AppLog.e(TAG, "eglMakeCurrent failed")
            return
        }

        if (prog2d == 0) {
            setupGlObjects()
        }
    }

    private fun setupGlObjects() {
        prog2d = buildProgram(VERTEX_SHADER, FRAGMENT_SHADER_2D)
        progOes = buildProgram(VERTEX_SHADER, FRAGMENT_SHADER_OES)

        // Fullscreen quad: (x, y, u, v)
        val quad = floatArrayOf(
            -1f, -1f, 0f, 1f,
             1f, -1f, 1f, 1f,
            -1f,  1f, 0f, 0f,
             1f,  1f, 1f, 0f,
        )
        val fb: FloatBuffer = ByteBuffer.allocateDirect(quad.size * 4)
            .order(ByteOrder.nativeOrder())
            .asFloatBuffer()
            .put(quad)
        fb.position(0)
        val vbos = IntArray(1)
        GLES30.glGenBuffers(1, vbos, 0)
        quadVbo = vbos[0]
        GLES30.glBindBuffer(GLES30.GL_ARRAY_BUFFER, quadVbo)
        GLES30.glBufferData(GLES30.GL_ARRAY_BUFFER, quad.size * 4, fb, GLES30.GL_STATIC_DRAW)

        val texs = IntArray(4)
        GLES30.glGenTextures(4, texs, 0)
        texRgba16f = texs[0]
        texOes = texs[1]
        texLut3d = texs[2]
        texCurves = texs[3]

        GLES30.glBindTexture(GLES30.GL_TEXTURE_2D, texRgba16f)
        GLES30.glTexParameteri(GLES30.GL_TEXTURE_2D, GLES30.GL_TEXTURE_MIN_FILTER, GLES30.GL_LINEAR)
        GLES30.glTexParameteri(GLES30.GL_TEXTURE_2D, GLES30.GL_TEXTURE_MAG_FILTER, GLES30.GL_LINEAR)
        GLES30.glTexParameteri(GLES30.GL_TEXTURE_2D, GLES30.GL_TEXTURE_WRAP_S, GLES30.GL_CLAMP_TO_EDGE)
        GLES30.glTexParameteri(GLES30.GL_TEXTURE_2D, GLES30.GL_TEXTURE_WRAP_T, GLES30.GL_CLAMP_TO_EDGE)

        GLES30.glBindTexture(GLES11Ext.GL_TEXTURE_EXTERNAL_OES, texOes)
        GLES30.glTexParameteri(GLES11Ext.GL_TEXTURE_EXTERNAL_OES, GLES30.GL_TEXTURE_MIN_FILTER, GLES30.GL_LINEAR)
        GLES30.glTexParameteri(GLES11Ext.GL_TEXTURE_EXTERNAL_OES, GLES30.GL_TEXTURE_MAG_FILTER, GLES30.GL_LINEAR)
        GLES30.glTexParameteri(GLES11Ext.GL_TEXTURE_EXTERNAL_OES, GLES30.GL_TEXTURE_WRAP_S, GLES30.GL_CLAMP_TO_EDGE)
        GLES30.glTexParameteri(GLES11Ext.GL_TEXTURE_EXTERNAL_OES, GLES30.GL_TEXTURE_WRAP_T, GLES30.GL_CLAMP_TO_EDGE)

        GLES30.glBindTexture(GLES30.GL_TEXTURE_3D, texLut3d)
        GLES30.glTexParameteri(GLES30.GL_TEXTURE_3D, GLES30.GL_TEXTURE_MIN_FILTER, GLES30.GL_NEAREST)
        GLES30.glTexParameteri(GLES30.GL_TEXTURE_3D, GLES30.GL_TEXTURE_MAG_FILTER, GLES30.GL_NEAREST)
        GLES30.glTexParameteri(GLES30.GL_TEXTURE_3D, GLES30.GL_TEXTURE_WRAP_S, GLES30.GL_CLAMP_TO_EDGE)
        GLES30.glTexParameteri(GLES30.GL_TEXTURE_3D, GLES30.GL_TEXTURE_WRAP_T, GLES30.GL_CLAMP_TO_EDGE)
        GLES30.glTexParameteri(GLES30.GL_TEXTURE_3D, GLES30.GL_TEXTURE_WRAP_R, GLES30.GL_CLAMP_TO_EDGE)

        // 256x1 RGBA16F identity curve texture
        GLES30.glBindTexture(GLES30.GL_TEXTURE_2D, texCurves)
        GLES30.glTexParameteri(GLES30.GL_TEXTURE_2D, GLES30.GL_TEXTURE_MIN_FILTER, GLES30.GL_LINEAR)
        GLES30.glTexParameteri(GLES30.GL_TEXTURE_2D, GLES30.GL_TEXTURE_MAG_FILTER, GLES30.GL_LINEAR)
        GLES30.glTexParameteri(GLES30.GL_TEXTURE_2D, GLES30.GL_TEXTURE_WRAP_S, GLES30.GL_CLAMP_TO_EDGE)
        GLES30.glTexParameteri(GLES30.GL_TEXTURE_2D, GLES30.GL_TEXTURE_WRAP_T, GLES30.GL_CLAMP_TO_EDGE)
        uploadCurvesIfNeeded(com.proresforge.app.data.ToneCurves(), force = true)

        // OES SurfaceTexture for MediaCodec
        oesSurfaceTexture = SurfaceTexture(texOes).apply {
            setOnFrameAvailableListener({
                glHandler.post {
                    oesFrameAvailable = true
                    activeIsOes = true
                    activeIsRawLinear = false
                    hasAnyFrame = true
                    drawNow()
                }
            }, glHandler)
        }
        oesSurface = Surface(oesSurfaceTexture)
        oesSurface?.let(onOesSurfaceReady)

        // 256x144 FBO + double PBO for async scopes
        val fbos = IntArray(1)
        val stexs = IntArray(1)
        GLES30.glGenFramebuffers(1, fbos, 0)
        GLES30.glGenTextures(1, stexs, 0)
        scopeFbo = fbos[0]
        scopeTex = stexs[0]
        GLES30.glBindTexture(GLES30.GL_TEXTURE_2D, scopeTex)
        GLES30.glTexImage2D(
            GLES30.GL_TEXTURE_2D, 0, GLES30.GL_RGBA8, SCOPE_W, SCOPE_H, 0,
            GLES30.GL_RGBA, GLES30.GL_UNSIGNED_BYTE, null,
        )
        GLES30.glTexParameteri(GLES30.GL_TEXTURE_2D, GLES30.GL_TEXTURE_MIN_FILTER, GLES30.GL_LINEAR)
        GLES30.glTexParameteri(GLES30.GL_TEXTURE_2D, GLES30.GL_TEXTURE_MAG_FILTER, GLES30.GL_LINEAR)
        GLES30.glBindFramebuffer(GLES30.GL_FRAMEBUFFER, scopeFbo)
        GLES30.glFramebufferTexture2D(
            GLES30.GL_FRAMEBUFFER, GLES30.GL_COLOR_ATTACHMENT0,
            GLES30.GL_TEXTURE_2D, scopeTex, 0,
        )
        GLES30.glBindFramebuffer(GLES30.GL_FRAMEBUFFER, 0)

        GLES30.glGenBuffers(2, scopePbos, 0)
        val pboSize = SCOPE_W * SCOPE_H * 4
        for (i in 0..1) {
            GLES30.glBindBuffer(GLES30.GL_PIXEL_PACK_BUFFER, scopePbos[i])
            GLES30.glBufferData(GLES30.GL_PIXEL_PACK_BUFFER, pboSize, null, GLES30.GL_STREAM_READ)
        }
        GLES30.glBindBuffer(GLES30.GL_PIXEL_PACK_BUFFER, 0)
    }

    // ------------------------------------------------------------------ 渲染与 PBO 示波器

    private fun drawNow() {
        if (eglDisplay == EGL14.EGL_NO_DISPLAY || eglSurface == EGL14.EGL_NO_SURFACE) return
        if (!EGL14.eglMakeCurrent(eglDisplay, eglSurface, eglSurface, eglContext)) return

        if (oesFrameAvailable) {
            oesFrameAvailable = false
            runCatching {
                oesSurfaceTexture?.updateTexImage()
                oesSurfaceTexture?.getTransformMatrix(oesTexMatrix)
            }
        }

        val p = params
        GLES30.glBindFramebuffer(GLES30.GL_FRAMEBUFFER, 0)
        GLES30.glViewport(0, 0, viewportW, viewportH)
        GLES30.glClearColor(0.039f, 0.043f, 0.055f, 1f) // #0A0B0E Darkroom background
        GLES30.glClear(GLES30.GL_COLOR_BUFFER_BIT)

        if (!hasAnyFrame) {
            EGL14.eglSwapBuffers(eglDisplay, eglSurface)
            return
        }

        val prog = if (activeIsOes) progOes else prog2d
        if (prog == 0) return

        // Letterbox / pillarbox rect keeping true displayed aspect ratio
        val totalRot = (((p.containerRotationDeg + p.clip.normalizedRotateDeg) % 360) + 360) % 360
        val rotSwap = (totalRot == 90 || totalRot == 270)
        val dispW = if (rotSwap) sourceH.toFloat() else sourceW.toFloat()
        val dispH = if (rotSwap) sourceW.toFloat() else sourceH.toFloat()
        val crop = p.clip.crop.normalized()
        val effW = if (p.previewCrop && !crop.isIdentity) dispW * crop.w else dispW
        val effH = if (p.previewCrop && !crop.isIdentity) dispH * crop.h else dispH
        val srcAspect = (effW / effH.coerceAtLeast(1f)).coerceAtLeast(0.1f)
        val viewAspect = viewportW.toFloat() / viewportH.coerceAtLeast(1).toFloat()

        val fitW: Int
        val fitH: Int
        if (srcAspect > viewAspect) {
            fitW = viewportW
            fitH = (viewportW / srcAspect).toInt().coerceIn(1, viewportH)
        } else {
            fitH = viewportH
            fitW = (viewportH * srcAspect).toInt().coerceIn(1, viewportW)
        }
        val vpX = (viewportW - fitW) / 2
        val vpY = (viewportH - fitH) / 2

        GLES30.glViewport(vpX, vpY, fitW, fitH)
        renderPass(prog, p, forScope = false)
        EGL14.eglSwapBuffers(eglDisplay, eglSurface)

        // Throttled async PBO scope readback (~20 Hz)
        if (p.scopeMode != ScopeMode.OFF) {
            val now = SystemClock.elapsedRealtime()
            if (now - lastScopeAtMs >= 50L) {
                lastScopeAtMs = now
                updateScopesAsync(prog, p)
            }
        }
    }

    private fun renderPass(prog: Int, p: StudioRenderParams, forScope: Boolean) {
        GLES30.glUseProgram(prog)

        GLES30.glActiveTexture(GLES30.GL_TEXTURE0)
        if (activeIsOes) {
            GLES30.glBindTexture(GLES11Ext.GL_TEXTURE_EXTERNAL_OES, texOes)
        } else {
            GLES30.glBindTexture(GLES30.GL_TEXTURE_2D, texRgba16f)
        }
        GLES30.glUniform1i(GLES30.glGetUniformLocation(prog, "uTex"), 0)

        GLES30.glActiveTexture(GLES30.GL_TEXTURE1)
        GLES30.glBindTexture(GLES30.GL_TEXTURE_3D, texLut3d)
        GLES30.glUniform1i(GLES30.glGetUniformLocation(prog, "uLutTex"), 1)

        if (activeIsOes) {
            GLES30.glUniformMatrix4fv(
                GLES30.glGetUniformLocation(prog, "uOesMatrix"), 1, false, oesTexMatrix, 0,
            )
        }

        val totalRot = (((p.containerRotationDeg + p.clip.normalizedRotateDeg) % 360) + 360) % 360
        val rad = Math.toRadians(p.clip.straightenDeg.toDouble()).toFloat()
        val absR = abs(rad)
        val zoom = if (absR >= 1e-4f) (cos(absR.toDouble()) + sin(absR.toDouble())).toFloat() else 1f
        val crop = if (p.previewCrop) p.clip.crop.normalized() else com.proresforge.app.data.CropRect()

        GLES30.glUniform1i(GLES30.glGetUniformLocation(prog, "uRotDeg"), totalRot)
        GLES30.glUniform1i(GLES30.glGetUniformLocation(prog, "uFlipH"), if (p.clip.flipH) 1 else 0)
        GLES30.glUniform1i(GLES30.glGetUniformLocation(prog, "uFlipV"), if (p.clip.flipV) 1 else 0)
        GLES30.glUniform2f(GLES30.glGetUniformLocation(prog, "uStraighten"), rad, zoom)
        GLES30.glUniform4f(GLES30.glGetUniformLocation(prog, "uCrop"), crop.x, crop.y, crop.w, crop.h)

        val g = p.grade.sanitized()
        val preScales = computeLinearPreScales(g)
        GLES30.glUniform1i(GLES30.glGetUniformLocation(prog, "uIsRawLinear"), if (activeIsRawLinear) 1 else 0)
        GLES30.glUniform1i(
            GLES30.glGetUniformLocation(prog, "uApplyAppleLog"),
            if (activeIsRawLinear && p.dngMap == DngMap.APPLE_LOG) 1 else 0,
        )
        GLES30.glUniform1i(GLES30.glGetUniformLocation(prog, "uHasLinearPre"), if (g.hasLinearPre) 1 else 0)
        GLES30.glUniform3f(
            GLES30.glGetUniformLocation(prog, "uLinearPre"),
            preScales[0], preScales[1], preScales[2],
        )
        GLES30.glUniform1i(GLES30.glGetUniformLocation(prog, "uHasPrimary"), if (g.hasPrimary) 1 else 0)
        GLES30.glUniform4f(
            GLES30.glGetUniformLocation(prog, "uTone1"),
            g.contrast * 0.01f, g.pivot, g.highlights * 0.01f, g.shadows * 0.01f,
        )
        GLES30.glUniform4f(
            GLES30.glGetUniformLocation(prog, "uTone2"),
            g.whites * 0.01f, g.blacks * 0.01f, g.saturation * 0.01f, g.vibrance * 0.01f,
        )

        // ColorGrade v2: Lift/Gamma/Gain color wheels
        GLES30.glUniform1i(GLES30.glGetUniformLocation(prog, "uHasWheels"), if (g.hasWheels) 1 else 0)
        GLES30.glUniform3f(
            GLES30.glGetUniformLocation(prog, "uLift"),
            (g.lift.r + g.lift.y) * 0.25f,
            (g.lift.g + g.lift.y) * 0.25f,
            (g.lift.b + g.lift.y) * 0.25f,
        )
        GLES30.glUniform3f(
            GLES30.glGetUniformLocation(prog, "uGamma"),
            2.0.pow((-(g.gamma.r + g.gamma.y) * 0.9).toDouble()).toFloat(),
            2.0.pow((-(g.gamma.g + g.gamma.y) * 0.9).toDouble()).toFloat(),
            2.0.pow((-(g.gamma.b + g.gamma.y) * 0.9).toDouble()).toFloat(),
        )
        GLES30.glUniform3f(
            GLES30.glGetUniformLocation(prog, "uGain"),
            max(0f, 1f + (g.gain.r + g.gain.y) * 0.65f),
            max(0f, 1f + (g.gain.g + g.gain.y) * 0.65f),
            max(0f, 1f + (g.gain.b + g.gain.y) * 0.65f),
        )

        // ColorGrade v2: 256x1 RGBA16F Tone Curves LUT texture
        val hasCurves = g.hasCurves
        if (hasCurves) uploadCurvesIfNeeded(g.curves, force = false)
        GLES30.glActiveTexture(GLES30.GL_TEXTURE2)
        GLES30.glBindTexture(GLES30.GL_TEXTURE_2D, texCurves)
        GLES30.glUniform1i(GLES30.glGetUniformLocation(prog, "uCurvesTex"), 2)
        GLES30.glUniform1i(GLES30.glGetUniformLocation(prog, "uHasCurves"), if (hasCurves) 1 else 0)

        GLES30.glUniform1i(GLES30.glGetUniformLocation(prog, "uLutSize"), lutSize)
        GLES30.glUniform1f(GLES30.glGetUniformLocation(prog, "uLutInt"), p.lutIntensity.coerceIn(0f, 1f))
        GLES30.glUniform3fv(GLES30.glGetUniformLocation(prog, "uLutMin"), 1, lutDomainMin, 0)
        GLES30.glUniform3fv(GLES30.glGetUniformLocation(prog, "uLutMax"), 1, lutDomainMax, 0)

        GLES30.glUniform1i(
            GLES30.glGetUniformLocation(prog, "uSplitMode"),
            if (forScope) 0 else if (p.bypassGrade) 2 else if (p.splitCompare) 1 else 0,
        )
        GLES30.glUniform1f(GLES30.glGetUniformLocation(prog, "uSplitX"), p.splitX.coerceIn(0.05f, 0.95f))
        GLES30.glUniform1f(
            GLES30.glGetUniformLocation(prog, "uZebraThresh"),
            if (!forScope && p.zebraEnabled && !p.falseColorEnabled) p.zebraThreshold else 2.0f,
        )
        GLES30.glUniform1i(
            GLES30.glGetUniformLocation(prog, "uFalseColor"),
            if (!forScope && p.falseColorEnabled) 1 else 0,
        )
        GLES30.glUniform1i(
            GLES30.glGetUniformLocation(prog, "uTonemapTrc"),
            if (!activeIsRawLinear && p.clip.tonemapHable) p.hdrTransferCode else 0,
        )
        GLES30.glUniform3f(
            GLES30.glGetUniformLocation(prog, "uFx"),
            p.clip.fxVignette.coerceIn(-1f, 1f),
            p.clip.fxGrain.coerceIn(0f, 1f),
            p.clip.fxSharpen.coerceIn(0f, 1f),
        )
        GLES30.glUniform1f(
            GLES30.glGetUniformLocation(prog, "uFrameSeed"),
            (System.nanoTime() and 0xFFFFL).toFloat(),
        )
        val stepW = (if (activeIsOes) sourceW else texRgbaW).coerceAtLeast(1)
        val stepH = (if (activeIsOes) sourceH else texRgbaH).coerceAtLeast(1)
        GLES30.glUniform2f(
            GLES30.glGetUniformLocation(prog, "uTexelStep"),
            1f / stepW.toFloat(),
            1f / stepH.toFloat(),
        )

        GLES30.glBindBuffer(GLES30.GL_ARRAY_BUFFER, quadVbo)
        val aPos = GLES30.glGetAttribLocation(prog, "aPos")
        val aUv = GLES30.glGetAttribLocation(prog, "aUv")
        GLES30.glEnableVertexAttribArray(aPos)
        GLES30.glEnableVertexAttribArray(aUv)
        GLES30.glVertexAttribPointer(aPos, 2, GLES30.GL_FLOAT, false, 16, 0)
        GLES30.glVertexAttribPointer(aUv, 2, GLES30.GL_FLOAT, false, 16, 8)
        GLES30.glDrawArrays(GLES30.GL_TRIANGLE_STRIP, 0, 4)
        GLES30.glDisableVertexAttribArray(aPos)
        GLES30.glDisableVertexAttribArray(aUv)
    }

    private fun updateScopesAsync(prog: Int, p: StudioRenderParams) {
        if (scopeFbo == 0) return
        GLES30.glBindFramebuffer(GLES30.GL_FRAMEBUFFER, scopeFbo)
        GLES30.glViewport(0, 0, SCOPE_W, SCOPE_H)
        renderPass(prog, p, forScope = true)

        val writeIdx = pboWriteIdx
        val readIdx = 1 - writeIdx
        pboWriteIdx = readIdx

        // Async DMA into write PBO (zero stall)
        GLES30.glBindBuffer(GLES30.GL_PIXEL_PACK_BUFFER, scopePbos[writeIdx])
        GLES30.glReadPixels(0, 0, SCOPE_W, SCOPE_H, GLES30.GL_RGBA, GLES30.GL_UNSIGNED_BYTE, 0)

        // Read back previous frame's PBO
        if (pboPrimed) {
            GLES30.glBindBuffer(GLES30.GL_PIXEL_PACK_BUFFER, scopePbos[readIdx])
            val mapped = GLES30.glMapBufferRange(
                GLES30.GL_PIXEL_PACK_BUFFER,
                0,
                scopeBytes.size,
                GLES30.GL_MAP_READ_BIT,
            ) as? ByteBuffer
            if (mapped != null) {
                mapped.position(0)
                mapped.get(scopeBytes, 0, scopeBytes.size)
                GLES30.glUnmapBuffer(GLES30.GL_PIXEL_PACK_BUFFER)
                val data = ScopeCalculator.computeFromRgba8(scopeBytes, SCOPE_W, SCOPE_H)
                onScopeUpdated(data)
            }
        } else {
            pboPrimed = true
        }
        GLES30.glBindBuffer(GLES30.GL_PIXEL_PACK_BUFFER, 0)
        GLES30.glBindFramebuffer(GLES30.GL_FRAMEBUFFER, 0)
    }

    private fun uploadCurvesIfNeeded(curves: com.proresforge.app.data.ToneCurves, force: Boolean) {
        if (!force && curves == lastCurvesRef) return
        lastCurvesRef = curves
        val mLut = curves.master.sampleTable256()
        val rLut = curves.red.sampleTable256()
        val gLut = curves.green.sampleTable256()
        val bLut = curves.blue.sampleTable256()
        curvesBuf.clear()
        for (i in 0..255) {
            curvesBuf.putShort(ScopeCalculator.f32ToF16(rLut[i]))
            curvesBuf.putShort(ScopeCalculator.f32ToF16(gLut[i]))
            curvesBuf.putShort(ScopeCalculator.f32ToF16(bLut[i]))
            curvesBuf.putShort(ScopeCalculator.f32ToF16(mLut[i]))
        }
        curvesBuf.flip()
        GLES30.glActiveTexture(GLES30.GL_TEXTURE2)
        GLES30.glBindTexture(GLES30.GL_TEXTURE_2D, texCurves)
        GLES30.glPixelStorei(GLES30.GL_UNPACK_ALIGNMENT, 2)
        GLES30.glTexImage2D(
            GLES30.GL_TEXTURE_2D, 0, GLES30.GL_RGBA16F, 256, 1, 0,
            GLES30.GL_RGBA, GLES30.GL_HALF_FLOAT, curvesBuf,
        )
    }

    private fun releaseGlSurfaceOnly() {
        if (eglDisplay != EGL14.EGL_NO_DISPLAY && eglSurface != EGL14.EGL_NO_SURFACE) {
            EGL14.eglMakeCurrent(eglDisplay, EGL14.EGL_NO_SURFACE, EGL14.EGL_NO_SURFACE, EGL14.EGL_NO_CONTEXT)
            EGL14.eglDestroySurface(eglDisplay, eglSurface)
            eglSurface = EGL14.EGL_NO_SURFACE
        }
    }

    private fun destroyAllGl() {
        if (eglDisplay != EGL14.EGL_NO_DISPLAY && eglContext != EGL14.EGL_NO_CONTEXT) {
            if (eglSurface != EGL14.EGL_NO_SURFACE) {
                EGL14.eglMakeCurrent(eglDisplay, eglSurface, eglSurface, eglContext)
            }
            oesSurface?.release(); oesSurface = null
            oesSurfaceTexture?.release(); oesSurfaceTexture = null
            if (prog2d != 0) { GLES30.glDeleteProgram(prog2d); prog2d = 0 }
            if (progOes != 0) { GLES30.glDeleteProgram(progOes); progOes = 0 }
            if (quadVbo != 0) { GLES30.glDeleteBuffers(1, intArrayOf(quadVbo), 0); quadVbo = 0 }
            if (scopePbos[0] != 0) { GLES30.glDeleteBuffers(2, scopePbos, 0); scopePbos.fill(0) }
            if (scopeFbo != 0) { GLES30.glDeleteFramebuffers(1, intArrayOf(scopeFbo), 0); scopeFbo = 0 }
            val ts = intArrayOf(texRgba16f, texOes, texLut3d, texCurves, scopeTex).filter { it != 0 }.toIntArray()
            if (ts.isNotEmpty()) GLES30.glDeleteTextures(ts.size, ts, 0)
            texRgba16f = 0; texOes = 0; texLut3d = 0; texCurves = 0; scopeTex = 0
            EGL14.eglMakeCurrent(eglDisplay, EGL14.EGL_NO_SURFACE, EGL14.EGL_NO_SURFACE, EGL14.EGL_NO_CONTEXT)
            if (eglSurface != EGL14.EGL_NO_SURFACE) {
                EGL14.eglDestroySurface(eglDisplay, eglSurface)
                eglSurface = EGL14.EGL_NO_SURFACE
            }
            EGL14.eglDestroyContext(eglDisplay, eglContext)
            eglContext = EGL14.EGL_NO_CONTEXT
            EGL14.eglTerminate(eglDisplay)
            eglDisplay = EGL14.EGL_NO_DISPLAY
        }
    }

    private fun buildProgram(vsSrc: String, fsSrc: String): Int {
        val vs = compileShader(GLES30.GL_VERTEX_SHADER, vsSrc)
        val fs = compileShader(GLES30.GL_FRAGMENT_SHADER, fsSrc)
        if (vs == 0 || fs == 0) return 0
        val prog = GLES30.glCreateProgram()
        GLES30.glAttachShader(prog, vs)
        GLES30.glAttachShader(prog, fs)
        GLES30.glLinkProgram(prog)
        val ok = IntArray(1)
        GLES30.glGetProgramiv(prog, GLES30.GL_LINK_STATUS, ok, 0)
        GLES30.glDeleteShader(vs)
        GLES30.glDeleteShader(fs)
        if (ok[0] == 0) {
            AppLog.e(TAG, "GL program link failed: ${GLES30.glGetProgramInfoLog(prog)}")
            GLES30.glDeleteProgram(prog)
            return 0
        }
        return prog
    }

    private fun compileShader(type: Int, src: String): Int {
        val sh = GLES30.glCreateShader(type)
        GLES30.glShaderSource(sh, src)
        GLES30.glCompileShader(sh)
        val ok = IntArray(1)
        GLES30.glGetShaderiv(sh, GLES30.GL_COMPILE_STATUS, ok, 0)
        if (ok[0] == 0) {
            AppLog.e(TAG, "GL shader compile failed: ${GLES30.glGetShaderInfoLog(sh)}")
            GLES30.glDeleteShader(sh)
            return 0
        }
        return sh
    }

    companion object {
        private const val TAG = "StudioGlRenderer"
        const val SCOPE_W = 256
        const val SCOPE_H = 144

        /** 与 Rust `grade.rs::linear_pre_scales` 完全一致的亮度归一化线性缩放系数。 */
        fun computeLinearPreScales(g: ColorGrade): FloatArray {
            if (!g.hasLinearPre) return floatArrayOf(1f, 1f, 1f)
            val evMul = 2.0.pow(g.exposureEv.coerceIn(-4f, 4f).toDouble()).toFloat()
            val t = g.temperature.coerceIn(-100f, 100f) * 0.01
            val n = g.tint.coerceIn(-100f, 100f) * 0.01
            if (abs(t) <= 1e-6 && abs(n) <= 1e-6) {
                return floatArrayOf(evMul, evMul, evMul)
            }
            val gr = 2.0.pow(0.35 * t + 0.15 * n)
            val gg = 2.0.pow(-0.20 * n)
            val gb = 2.0.pow(-0.35 * t + 0.15 * n)
            val luma = max(0.2126 * gr + 0.7152 * gg + 0.0722 * gb, 1e-6)
            return floatArrayOf(
                (evMul * (gr / luma)).toFloat(),
                (evMul * (gg / luma)).toFloat(),
                (evMul * (gb / luma)).toFloat(),
            )
        }

        private const val VERTEX_SHADER = """#version 300 es
in vec2 aPos;
in vec2 aUv;
out vec2 vUv;
void main() {
    gl_Position = vec4(aPos, 0.0, 1.0);
    vUv = aUv;
}
"""

        // 共享的 GLES 3.00 调色核心（与 Rust grade.rs / C++ pf_color_ref.h 逐公式对齐）
        private const val GRADING_BODY = """
in vec2 vUv;
out vec4 fragColor;

uniform highp sampler3D uLutTex;
uniform highp sampler2D uCurvesTex;
uniform int uHasWheels;
uniform vec3 uLift;
uniform vec3 uGamma;
uniform vec3 uGain;
uniform int uHasCurves;
uniform int uRotDeg;
uniform int uFlipH;
uniform int uFlipV;
uniform vec2 uStraighten; // (radians, inscribedZoom)
uniform vec4 uCrop;       // (x, y, w, h)

uniform int uIsRawLinear;
uniform int uApplyAppleLog;
uniform int uHasLinearPre;
uniform vec3 uLinearPre;
uniform int uHasPrimary;
uniform vec4 uTone1;      // (contrast, pivot, highlights, shadows)
uniform vec4 uTone2;      // (whites, blacks, saturation, vibrance)

uniform int uLutSize;
uniform float uLutInt;
uniform vec3 uLutMin;
uniform vec3 uLutMax;

uniform int uSplitMode;   // 0=graded, 1=A/B split, 2=full bypass (original)
uniform float uSplitX;
uniform float uZebraThresh;
uniform int uFalseColor;
uniform int uTonemapTrc;  // 0=off, 1=PQ(smpte2084), 2=HLG(arib-std-b67)
uniform vec3 uFx;         // (vignette, grain, sharpen)
uniform float uFrameSeed;
uniform vec2 uTexelStep;

float pqEotfNits(float v) {
    float vp = pow(clamp(v, 0.0, 1.0), 1.0 / ((2523.0 / 4096.0) * 128.0));
    float num = max(vp - (3424.0 / 4096.0), 0.0);
    float den = max((2413.0 / 4096.0) * 32.0 - (2392.0 / 4096.0) * 32.0 * vp, 1e-6);
    return 10000.0 * pow(num / den, 1.0 / (2610.0 / 16384.0));
}

float hlgInvOetf(float e) {
    float x = clamp(e, 0.0, 1.0);
    if (x <= 0.5) return (x * x) / 3.0;
    return (exp((x - 0.55991073) / 0.17883277) + 0.28466892) / 12.0;
}

vec3 hablePartial(vec3 x) {
    vec3 k = max(x, vec3(0.0));
    return max(vec3(0.0), ((k * (0.15 * k + 0.05) + 0.004) / (k * (0.15 * k + 0.50) + 0.06)) - (0.004 / 0.06));
}

vec3 applyHableTonemap(vec3 src, int trc) {
    if (trc == 0) return clamp(src, 0.0, 1.0);
    const float kRefWhite = 203.0;
    const float kPeak = 1000.0 / 203.0;
    vec3 lin = (trc == 1)
        ? vec3(pqEotfNits(src.r), pqEotfNits(src.g), pqEotfNits(src.b)) / kRefWhite
        : vec3(hlgInvOetf(src.r), hlgInvOetf(src.g), hlgInvOetf(src.b)) * kPeak;
    vec3 c709 = max(vec3(
         1.6605 * lin.r - 0.5876 * lin.g - 0.0728 * lin.b,
        -0.1246 * lin.r + 1.1329 * lin.g - 0.0083 * lin.b,
        -0.0182 * lin.r - 0.1006 * lin.g + 1.1187 * lin.b
    ), vec3(0.0));
    float wScale = 1.0 / hablePartial(vec3(kPeak)).r;
    vec3 m = clamp(hablePartial(c709) * wScale, 0.0, 1.0);
    float y = dot(m, vec3(0.2126, 0.7152, 0.0722));
    float desat = clamp((y - 0.72) / 0.28, 0.0, 1.0) * 0.35;
    m = mix(m, vec3(y), desat);
    return pow(clamp(m, 0.0, 1.0), vec3(1.0 / 2.2));
}

float fxGrainHash(vec2 p, float seed) {
    vec3 p3 = fract(vec3(p.xyx) * 0.1031 + seed * 0.017);
    p3 += dot(p3, p3.yzx + 33.33);
    return fract((p3.x + p3.y) * p3.z) * 2.0 - 1.0;
}

vec2 transformUv(vec2 uv) {
    // 1. Crop window
    vec2 p = uCrop.xy + uv * uCrop.zw;
    // 2. Straighten (clockwise around 0.5, 0.5 with inscribed zoom)
    if (abs(uStraighten.x) >= 0.0001) {
        vec2 c = (p - 0.5) / uStraighten.y;
        float ca = cos(-uStraighten.x);
        float sa = sin(-uStraighten.x);
        p = vec2(c.x * ca - c.y * sa, c.x * sa + c.y * ca) + 0.5;
    }
    // 3. Flips
    if (uFlipH != 0) p.x = 1.0 - p.x;
    if (uFlipV != 0) p.y = 1.0 - p.y;
    // 4. Rotation (clockwise display rotation -> inverse UV mapping)
    if (uRotDeg == 90) return vec2(p.y, 1.0 - p.x);
    if (uRotDeg == 180) return vec2(1.0 - p.x, 1.0 - p.y);
    if (uRotDeg == 270) return vec2(1.0 - p.y, p.x);
    return p;
}

float appleLogCh(float r) {
    const float R0 = -0.05641088;
    const float RT = 0.01;
    const float C = 47.28711236;
    const float BETA = 0.00964052;
    const float GAMMA = 0.08550479;
    const float DELTA = 0.69336945;
    float p = (r >= RT) ? (GAMMA * log2(max(r + BETA, 1e-6)) + DELTA)
                        : (C * (r - R0) * (r - R0));
    return clamp(p, 0.0, 1.0);
}

vec3 appleLogRgb(vec3 c) {
    return vec3(appleLogCh(c.r), appleLogCh(c.g), appleLogCh(c.b));
}

float contrastCurve(float x, float pv, float k) {
    if (x <= pv) {
        return pv * pow(clamp(x / pv, 0.0, 1.0), k);
    }
    float invP = 1.0 - pv;
    return 1.0 - invP * pow(clamp((1.0 - x) / invP, 0.0, 1.0), k);
}

vec3 applyPrimary(vec3 rgb) {
    vec3 c = clamp(rgb, 0.0, 1.0);
    if (uHasPrimary == 0) return c;

    // 1. Blacks & Whites
    float wh = uTone2.x;
    float bl = uTone2.y;
    if (abs(bl) > 1e-6 || abs(wh) > 1e-6) {
        float blackPt = -bl * 0.12;
        float whitePt = 1.0 - wh * 0.18;
        float invSpan = 1.0 / max(whitePt - blackPt, 0.25);
        c = clamp((c - blackPt) * invSpan, 0.0, 1.0);
    }

    // 2. Filmic C1 S-curve contrast around pivot
    float ct = uTone1.x;
    if (abs(ct) > 1e-6) {
        float pv = clamp(uTone1.y, 0.10, 0.90);
        float k = exp2(ct * 1.2);
        c = vec3(contrastCurve(c.r, pv, k), contrastCurve(c.g, pv, k), contrastCurve(c.b, pv, k));
    }

    // 3. Ratio-preserving Highlights & Shadows
    float hi = uTone1.z;
    float sh = uTone1.w;
    if (abs(hi) > 1e-6 || abs(sh) > 1e-6) {
        float y = dot(c, vec3(0.2126, 0.7152, 0.0722));
        float shMask = (1.0 - smoothstep(0.0, 0.65, y)) * smoothstep(0.0, 0.03, y);
        float hiMask = smoothstep(0.35, 1.0, y);
        float delta = sh * 0.40 * shMask * (1.0 - y) + hi * 0.40 * hiMask * y * (1.0 - 0.15 * y);
        float yTarget = clamp(y + delta, 0.0, 1.0);
        if (y > 1e-5) {
            c = clamp(c * (yTarget / y), 0.0, 1.0);
        }
    }

    // 3b. ColorGrade v2: Lift / Gamma / Gain color wheels (white-point anchored lift)
    if (uHasWheels != 0) {
        c = clamp(pow(max(c * uGain + uLift * (1.0 - c), vec3(0.0)), uGamma), 0.0, 1.0);
    }

    // 3c. ColorGrade v2: Monotone Cubic Hermite Curves (Master -> R/G/B via 256x1 RGBA16F LUT)
    if (uHasCurves != 0) {
        float mr = texture(uCurvesTex, vec2((c.r * 255.0 + 0.5) / 256.0, 0.5)).a;
        float mg = texture(uCurvesTex, vec2((c.g * 255.0 + 0.5) / 256.0, 0.5)).a;
        float mb = texture(uCurvesTex, vec2((c.b * 255.0 + 0.5) / 256.0, 0.5)).a;
        c.r = texture(uCurvesTex, vec2((mr * 255.0 + 0.5) / 256.0, 0.5)).r;
        c.g = texture(uCurvesTex, vec2((mg * 255.0 + 0.5) / 256.0, 0.5)).g;
        c.b = texture(uCurvesTex, vec2((mb * 255.0 + 0.5) / 256.0, 0.5)).b;
    }

    // 4. Saturation & Skin-tone-protecting Vibrance
    float sat = uTone2.z;
    float vib = uTone2.w;
    if (abs(sat) > 1e-6 || abs(vib) > 1e-6) {
        float y = dot(c, vec3(0.2126, 0.7152, 0.0722));
        float mx = max(c.r, max(c.g, c.b));
        float mn = min(c.r, min(c.g, c.b));
        float chroma = mx - mn;
        float skinRaw = clamp((c.r - c.g) * 2.5, 0.0, 1.0) * clamp((c.g - c.b) * 2.5, 0.0, 1.0);
        float skinProt = 1.0 - 0.65 * skinRaw;
        float vibEff = (vib >= 0.0) ? (vib * (1.0 - chroma) * skinProt) : (vib * (1.0 - 0.5 * chroma));
        float satMul = max(0.0, (1.0 + sat) * (1.0 + vibEff));
        c = clamp(vec3(y) + (c - vec3(y)) * satMul, 0.0, 1.0);
    }
    return c;
}

vec3 evalLutTetrahedral(vec3 rgb) {
    int N = uLutSize;
    vec3 span = max(uLutMax - uLutMin, vec3(1e-6));
    vec3 norm = clamp((rgb - uLutMin) / span, 0.0, 1.0);
    vec3 f = norm * float(N - 1);
    ivec3 i0 = clamp(ivec3(floor(f)), ivec3(0), ivec3(N - 2));
    vec3 d = f - vec3(i0);
    float fr = d.r, fg = d.g, fb = d.b;

    vec3 c000 = texelFetch(uLutTex, i0, 0).rgb;
    vec3 c111 = texelFetch(uLutTex, i0 + ivec3(1, 1, 1), 0).rgb;
    vec3 c1, c2;
    float w1, w2, w3;
    if (fr >= fg) {
        if (fg >= fb) {
            c1 = texelFetch(uLutTex, i0 + ivec3(1, 0, 0), 0).rgb;
            c2 = texelFetch(uLutTex, i0 + ivec3(1, 1, 0), 0).rgb;
            w1 = fr; w2 = fg; w3 = fb;
        } else if (fr >= fb) {
            c1 = texelFetch(uLutTex, i0 + ivec3(1, 0, 0), 0).rgb;
            c2 = texelFetch(uLutTex, i0 + ivec3(1, 0, 1), 0).rgb;
            w1 = fr; w2 = fb; w3 = fg;
        } else {
            c1 = texelFetch(uLutTex, i0 + ivec3(0, 0, 1), 0).rgb;
            c2 = texelFetch(uLutTex, i0 + ivec3(1, 0, 1), 0).rgb;
            w1 = fb; w2 = fr; w3 = fg;
        }
    } else {
        if (fb >= fg) {
            c1 = texelFetch(uLutTex, i0 + ivec3(0, 0, 1), 0).rgb;
            c2 = texelFetch(uLutTex, i0 + ivec3(0, 1, 1), 0).rgb;
            w1 = fb; w2 = fg; w3 = fr;
        } else if (fb >= fr) {
            c1 = texelFetch(uLutTex, i0 + ivec3(0, 1, 0), 0).rgb;
            c2 = texelFetch(uLutTex, i0 + ivec3(0, 1, 1), 0).rgb;
            w1 = fg; w2 = fb; w3 = fr;
        } else {
            c1 = texelFetch(uLutTex, i0 + ivec3(0, 1, 0), 0).rgb;
            c2 = texelFetch(uLutTex, i0 + ivec3(1, 1, 0), 0).rgb;
            w1 = fg; w2 = fr; w3 = fb;
        }
    }
    return c000 + w1 * (c1 - c000) + w2 * (c2 - c1) + w3 * (c111 - c2);
}

vec4 shadePixel(vec3 srcRgb, float sharpenDelta) {
    bool showOriginal = (uSplitMode == 2) || (uSplitMode == 1 && vUv.x < uSplitX);
    vec3 rgb;
    if (showOriginal) {
        if (uIsRawLinear != 0) {
            rgb = clamp(srcRgb, 0.0, 1.0);
            if (uApplyAppleLog != 0) rgb = appleLogRgb(rgb);
        } else {
            rgb = clamp(srcRgb, 0.0, 1.0);
        }
    } else {
        if (uIsRawLinear != 0) {
            // MotionCam RAW: Stage 1 EV/WB executes in unclipped linear sensor space!
            rgb = max(srcRgb, vec3(0.0));
            if (uHasLinearPre != 0) rgb *= uLinearPre;
            rgb = clamp(rgb, 0.0, 1.0);
            if (uApplyAppleLog != 0) rgb = appleLogRgb(rgb);
        } else {
            rgb = (uTonemapTrc != 0) ? applyHableTonemap(srcRgb, uTonemapTrc) : clamp(srcRgb, 0.0, 1.0);
            if (uHasLinearPre != 0) {
                vec3 lin = pow(rgb, vec3(2.2)) * uLinearPre;
                rgb = pow(clamp(lin, 0.0, 1.0), vec3(1.0 / 2.2));
            }
        }
        rgb = applyPrimary(rgb);
        if (uLutSize > 1 && uLutInt > 0.0) {
            vec3 graded = evalLutTetrahedral(rgb);
            rgb = clamp(mix(rgb, graded, uLutInt), 0.0, 1.0);
        }
        // FilmFx: sharpen, radial vignette, midtone-weighted organic film grain
        if (uFx.z > 0.0001) {
            rgb = clamp(rgb + vec3(sharpenDelta * (uFx.z * 1.4)), 0.0, 1.0);
        }
        if (abs(uFx.x) > 0.0001) {
            vec2 d = (vUv - 0.5) * 2.0;
            float r2 = min(dot(d, d), 2.0);
            float vig = clamp(1.0 + uFx.x * 0.45 * (r2 * 0.5), 0.15, 1.85);
            rgb = clamp(rgb * vig, 0.0, 1.0);
        }
        if (uFx.y > 0.0001) {
            float y = dot(rgb, vec3(0.2126, 0.7152, 0.0722));
            float midW = 4.0 * y * (1.0 - y);
            float g = fxGrainHash(gl_FragCoord.xy, uFrameSeed) * (uFx.y * 0.085) * (0.35 + 0.65 * midW);
            rgb = clamp(rgb + vec3(g), 0.0, 1.0);
        }
    }
    // ARRI/SmallHD-style Rec.709 IRE False Color exposure map (display pass only)
    if (uFalseColor != 0 && !showOriginal) {
        float y = dot(rgb, vec3(0.2126, 0.7152, 0.0722));
        if (y < 0.03) {
            rgb = vec3(0.42, 0.08, 0.68);      // 0-3 IRE crushed black (Purple)
        } else if (y < 0.10) {
            rgb = vec3(0.10, 0.25, 0.85);      // 3-10 IRE deep shadow (Blue)
        } else if (y < 0.22) {
            rgb = vec3(0.12, 0.72, 0.86);      // 10-22 IRE shadow (Cyan)
        } else if (y >= 0.38 && y <= 0.46) {
            rgb = vec3(0.18, 0.78, 0.30);      // 38-46 IRE 18% middle gray (Green)
        } else if (y >= 0.56 && y <= 0.64) {
            rgb = vec3(0.96, 0.45, 0.68);      // 56-64 IRE skin tone key (Pink)
        } else if (y >= 0.78 && y < 0.90) {
            rgb = vec3(0.98, 0.86, 0.16);      // 78-90 IRE highlight (Yellow)
        } else if (y >= 0.90 && y < 0.97) {
            rgb = vec3(0.98, 0.45, 0.10);      // 90-97 IRE near-clip (Orange)
        } else if (y >= 0.97) {
            rgb = vec3(0.94, 0.10, 0.10);      // 97-100+ IRE clipped (Red)
        } else {
            rgb = vec3(y);                     // Neutral luminance context
        }
    } else if (uZebraThresh <= 1.0 && max(rgb.r, max(rgb.g, rgb.b)) >= uZebraThresh) {
        // Overexposure Zebra overlay (display pass only)
        float stripe = mod(floor(gl_FragCoord.x + gl_FragCoord.y), 10.0);
        if (stripe < 4.0) {
            rgb = mix(rgb, vec3(1.0, 0.35, 0.10), 0.65);
        }
    }
    return vec4(rgb, 1.0);
}
"""

        private const val FRAGMENT_SHADER_2D = """#version 300 es
precision highp float;
uniform highp sampler2D uTex;
""" + GRADING_BODY + """
void main() {
    vec2 uv = transformUv(vUv);
    if (uv.x < 0.0 || uv.x > 1.0 || uv.y < 0.0 || uv.y > 1.0) {
        fragColor = vec4(0.0, 0.0, 0.0, 1.0);
        return;
    }
    vec3 c = texture(uTex, uv).rgb;
    float sDelta = 0.0;
    if (uFx.z > 0.0001) {
        vec3 lw = vec3(0.2126, 0.7152, 0.0722);
        float cl = dot(clamp(c, 0.0, 1.0), lw);
        float l0 = dot(clamp(texture(uTex, uv + vec2(-uTexelStep.x, 0.0)).rgb, 0.0, 1.0), lw);
        float l1 = dot(clamp(texture(uTex, uv + vec2( uTexelStep.x, 0.0)).rgb, 0.0, 1.0), lw);
        float l2 = dot(clamp(texture(uTex, uv + vec2(0.0, -uTexelStep.y)).rgb, 0.0, 1.0), lw);
        float l3 = dot(clamp(texture(uTex, uv + vec2(0.0,  uTexelStep.y)).rgb, 0.0, 1.0), lw);
        sDelta = clamp(cl - (l0 + l1 + l2 + l3) * 0.25, -0.18, 0.18);
    }
    fragColor = shadePixel(c, sDelta);
}
"""

        private const val FRAGMENT_SHADER_OES = """#version 300 es
#extension GL_OES_EGL_image_external_essl3 : require
precision highp float;
uniform samplerExternalOES uTex;
uniform mat4 uOesMatrix;
""" + GRADING_BODY + """
void main() {
    vec2 uv = transformUv(vUv);
    if (uv.x < 0.0 || uv.x > 1.0 || uv.y < 0.0 || uv.y > 1.0) {
        fragColor = vec4(0.0, 0.0, 0.0, 1.0);
        return;
    }
    // SurfaceTexture uses bottom-left origin; flip Y before OES matrix
    vec2 st = (uOesMatrix * vec4(uv.x, 1.0 - uv.y, 0.0, 1.0)).xy;
    vec3 c = texture(uTex, st).rgb;
    float sDelta = 0.0;
    if (uFx.z > 0.0001) {
        vec3 lw = vec3(0.2126, 0.7152, 0.0722);
        vec2 dx = (uOesMatrix * vec4(uTexelStep.x, 0.0, 0.0, 0.0)).xy;
        vec2 dy = (uOesMatrix * vec4(0.0, -uTexelStep.y, 0.0, 0.0)).xy;
        float cl = dot(clamp(c, 0.0, 1.0), lw);
        float l0 = dot(clamp(texture(uTex, st - dx).rgb, 0.0, 1.0), lw);
        float l1 = dot(clamp(texture(uTex, st + dx).rgb, 0.0, 1.0), lw);
        float l2 = dot(clamp(texture(uTex, st - dy).rgb, 0.0, 1.0), lw);
        float l3 = dot(clamp(texture(uTex, st + dy).rgb, 0.0, 1.0), lw);
        sDelta = clamp(cl - (l0 + l1 + l2 + l3) * 0.25, -0.18, 0.18);
    }
    fragColor = shadePixel(c, sDelta);
}
"""
    }
}
