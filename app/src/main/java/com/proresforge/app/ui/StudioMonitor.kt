// StudioMonitor — 由 StudioScreen.kt 按界面职责拆分的 Studio 组件(同一包 ui,跨文件符号为 internal)。
package com.proresforge.app.ui

import android.graphics.SurfaceTexture
import android.view.TextureView
import androidx.compose.foundation.Canvas
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.gestures.detectDragGestures
import androidx.compose.foundation.gestures.detectHorizontalDragGestures
import androidx.compose.foundation.gestures.detectTapGestures
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.aspectRatio
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.offset
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.Size
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.Path
import androidx.compose.ui.graphics.drawscope.Stroke
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.layout.onSizeChanged
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.IntOffset
import androidx.compose.ui.unit.dp
import androidx.compose.ui.viewinterop.AndroidView
import com.proresforge.app.R
import com.proresforge.app.data.CropRect
import com.proresforge.app.studio.ScopeCalculator
import com.proresforge.app.studio.ScopeData
import com.proresforge.app.studio.ScopeMode
import com.proresforge.app.ui.theme.DarkroomTheme
import com.proresforge.app.ui.theme.MonoSpecStyle
import java.util.Locale
import kotlin.math.abs
import kotlin.math.min
import kotlin.math.roundToInt

@Composable
internal fun StudioGlMonitorViewport(
    state: StudioUiState,
    studioVm: StudioViewModel,
) {
    val ext = DarkroomTheme.colors
    val cs = MaterialTheme.colorScheme
    val density = LocalDensity.current
    var boxW by remember { mutableIntStateOf(1) }
    var boxH by remember { mutableIntStateOf(1) }

    Box(
        modifier = Modifier
            .fillMaxWidth()
            .aspectRatio(16f / 9f)
            .background(ext.monitorCanvas)
            .onSizeChanged {
                boxW = it.width.coerceAtLeast(1)
                boxH = it.height.coerceAtLeast(1)
            },
    ) {
        // Live GLES 3.0 Surface
        AndroidView(
            factory = { ctx ->
                TextureView(ctx).apply {
                    isOpaque = true
                    surfaceTextureListener = object : TextureView.SurfaceTextureListener {
                        override fun onSurfaceTextureAvailable(st: SurfaceTexture, w: Int, h: Int) {
                            studioVm.renderer.attachSurface(st, w, h)
                            studioVm.onMonitorSurfaceAvailable()
                        }

                        override fun onSurfaceTextureSizeChanged(st: SurfaceTexture, w: Int, h: Int) {
                            studioVm.renderer.resizeSurface(w, h)
                        }

                        override fun onSurfaceTextureDestroyed(st: SurfaceTexture): Boolean {
                            studioVm.renderer.detachSurface {
                                runCatching { st.release() }
                            }
                            return false
                        }

                        override fun onSurfaceTextureUpdated(st: SurfaceTexture) = Unit
                    }
                }
            },
            modifier = Modifier.fillMaxSize(),
        )

        // Interactive Crop Overlay (active when Framing tab & not previewing crop)
        if (state.activeTab == StudioToolTab.CROP && !state.previewCrop && state.facts != null) {
            InteractiveCropOverlay(
                crop = state.recipe.clip.crop.normalized(),
                aspectRatioLock = state.recipe.clip.aspectPreset.ratio,
                containerRotationDeg = state.facts.rotation,
                extraRotateDeg = state.recipe.clip.normalizedRotateDeg,
                srcWidth = state.facts.width,
                srcHeight = state.facts.height,
                onCropDragStart = studioVm::beginSliderDrag,
                onCropChange = { next -> studioVm.previewClip { it.copy(crop = next) } },
                onCropDragEnd = studioVm::commitSliderDrag,
                modifier = Modifier.fillMaxSize(),
            )
        } else if (state.splitCompare && !state.bypassGrade) {
            // Draggable A/B split-screen divider
            Box(
                modifier = Modifier
                    .fillMaxSize()
                    .pointerInput(boxW) {
                        detectHorizontalDragGestures { change, _ ->
                            change.consume()
                            studioVm.setSplitX(change.position.x / boxW.toFloat())
                        }
                    },
            ) {
                val xPx = (boxW * state.splitX).roundToInt()
                val halfKnobPx = with(density) { 14.dp.roundToPx() }
                Box(
                    modifier = Modifier
                        .align(Alignment.CenterStart)
                        .offset { IntOffset(xPx - 1, 0) }
                        .width(2.dp)
                        .fillMaxHeight()
                        .background(Color.White.copy(alpha = 0.9f)),
                )
                Box(
                    modifier = Modifier
                        .align(Alignment.CenterStart)
                        .offset { IntOffset(xPx - halfKnobPx, 0) }
                        .size(28.dp)
                        .clip(CircleShape)
                        .background(Color(0xE00A0B0E))
                        .border(1.5.dp, Color.White, CircleShape),
                    contentAlignment = Alignment.Center,
                ) {
                    Icon(
                        painter = painterResource(R.drawable.ic_compare_arrows),
                        contentDescription = null,
                        tint = Color.White,
                        modifier = Modifier.size(14.dp),
                    )
                }
            }
        }

        // Loading spinner while opening native/HW session
        if (state.isOpening) {
            CircularProgressIndicator(
                modifier = Modifier
                    .align(Alignment.Center)
                    .size(28.dp),
                strokeWidth = 2.4.dp,
                color = cs.primary,
            )
        }

        // Top HUD: Original/Split badge + Scope & Zebra toggles
        Row(
            modifier = Modifier
                .align(Alignment.TopCenter)
                .fillMaxWidth()
                .padding(8.dp),
            horizontalArrangement = Arrangement.SpaceBetween,
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Row(horizontalArrangement = Arrangement.spacedBy(5.dp)) {
                if (state.bypassGrade) {
                    StudioHudPill(text = stringResource(R.string.studio_original_badge), active = true)
                } else if (state.splitCompare) {
                    StudioHudPill(text = stringResource(R.string.lut_preview_before), active = false)
                } else if (state.backendLabel.isNotEmpty()) {
                    StudioHudPill(text = state.backendLabel, active = false)
                }
            }

            Row(horizontalArrangement = Arrangement.spacedBy(5.dp)) {
                val scopeLabel = stringResource(
                    when (state.scopeMode) {
                        ScopeMode.OFF -> R.string.studio_scope_off
                        ScopeMode.HISTOGRAM -> R.string.studio_scope_hist
                        ScopeMode.WAVEFORM -> R.string.studio_scope_wave
                        ScopeMode.RGB_PARADE -> R.string.studio_scope_parade
                        ScopeMode.VECTORSCOPE -> R.string.studio_scope_vector
                    },
                )
                StudioHudChip(
                    iconRes = R.drawable.ic_scope,
                    label = scopeLabel,
                    active = state.scopeMode != ScopeMode.OFF,
                    onClick = studioVm::cycleScopeMode,
                )
                StudioHudChip(
                    iconRes = null,
                    label = stringResource(R.string.studio_false_color),
                    active = state.falseColorEnabled,
                    onClick = studioVm::toggleFalseColor,
                )
                StudioHudChip(
                    iconRes = null,
                    label = stringResource(R.string.studio_zebra),
                    active = state.zebraEnabled,
                    onClick = studioVm::toggleZebra,
                )
                StudioHudChip(
                    iconRes = R.drawable.ic_compare_arrows,
                    label = "A/B",
                    active = state.splitCompare,
                    onClick = studioVm::toggleSplitCompare,
                )
            }
        }

        // False Color IRE Exposure Legend (left edge when active)
        if (state.falseColorEnabled && !state.bypassGrade) {
            FalseColorLegendBar(
                modifier = Modifier
                    .align(Alignment.CenterStart)
                    .padding(start = 8.dp),
            )
        }

        // Live Scope Overlay (bottom-left above hold button, non-intrusive translucent darkroom scope)
        if (state.scopeMode != ScopeMode.OFF) {
            ScopeOverlayCard(
                mode = state.scopeMode,
                data = state.scopeData,
                modifier = Modifier
                    .align(Alignment.BottomEnd)
                    .padding(8.dp),
            )
        }

        // Bottom-left Hold-for-Original button
        Row(
            modifier = Modifier
                .align(Alignment.BottomStart)
                .padding(8.dp)
                .clip(RoundedCornerShape(8.dp))
                .background(if (state.bypassGrade) cs.primary else Color(0xC20A0B0E))
                .border(1.dp, Color(0x2EFFFFFF), RoundedCornerShape(8.dp))
                .pointerInput(Unit) {
                    detectTapGestures(
                        onPress = {
                            studioVm.setBypassGrade(true)
                            tryAwaitRelease()
                            studioVm.setBypassGrade(false)
                        },
                    )
                }
                .padding(horizontal = 9.dp, vertical = 5.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(5.dp),
        ) {
            Icon(
                painter = painterResource(R.drawable.ic_eye),
                contentDescription = null,
                tint = if (state.bypassGrade) cs.onPrimary else Color(0xFFF2F4F8),
                modifier = Modifier.size(13.dp),
            )
            Text(
                text = stringResource(R.string.lut_hold_original),
                style = MaterialTheme.typography.labelSmall,
                color = if (state.bypassGrade) cs.onPrimary else Color(0xFFF2F4F8),
            )
        }
    }
}

@Composable
internal fun StudioHudPill(text: String, active: Boolean) {
    val cs = MaterialTheme.colorScheme
    Box(
        modifier = Modifier
            .clip(RoundedCornerShape(7.dp))
            .background(if (active) cs.primary else Color(0xBF0A0B0E))
            .border(1.dp, if (active) Color.Transparent else Color(0x28FFFFFF), RoundedCornerShape(7.dp))
            .padding(horizontal = 7.dp, vertical = 3.dp),
    ) {
        Text(
            text = text,
            style = MonoSpecStyle.copy(fontWeight = FontWeight.SemiBold),
            color = if (active) cs.onPrimary else Color(0xFFF2F4F8),
        )
    }
}

@Composable
internal fun StudioHudChip(
    iconRes: Int?,
    label: String,
    active: Boolean,
    onClick: () -> Unit,
) {
    val cs = MaterialTheme.colorScheme
    Row(
        modifier = Modifier
            .clip(RoundedCornerShape(7.dp))
            .background(if (active) cs.primary else Color(0xBF0A0B0E))
            .border(1.dp, if (active) Color.Transparent else Color(0x2EFFFFFF), RoundedCornerShape(7.dp))
            .clickable(onClick = onClick)
            .padding(horizontal = 7.dp, vertical = 4.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(4.dp),
    ) {
        if (iconRes != null) {
            Icon(
                painter = painterResource(iconRes),
                contentDescription = null,
                tint = if (active) cs.onPrimary else Color(0xFFF2F4F8),
                modifier = Modifier.size(12.dp),
            )
        }
        Text(
            text = label,
            style = MaterialTheme.typography.labelSmall.copy(fontWeight = FontWeight.SemiBold),
            color = if (active) cs.onPrimary else Color(0xFFF2F4F8),
        )
    }
}

// =========================================================================
// Live Scopes Canvas (Histogram / Luma Waveform / RGB Parade / Vectorscope)
// + ARRI/SmallHD-style False Color IRE Legend Bar
// =========================================================================

@Composable
internal fun FalseColorLegendBar(modifier: Modifier = Modifier) {
    val bands = remember {
        listOf(
            "100" to Color(0xFFF01A1A),
            "92" to Color(0xFFFA731A),
            "84" to Color(0xFFFADB29),
            "60" to Color(0xFFF573AD),
            "42" to Color(0xFF2EC74D),
            "16" to Color(0xFF1FB8DB),
            "6" to Color(0xFF1A40D9),
            "0" to Color(0xFF6B14AD),
        )
    }
    Column(
        modifier = modifier
            .clip(RoundedCornerShape(6.dp))
            .background(Color(0xC80A0B0E))
            .border(1.dp, Color(0x28FFFFFF), RoundedCornerShape(6.dp))
            .padding(horizontal = 4.dp, vertical = 4.dp),
        verticalArrangement = Arrangement.spacedBy(2.dp),
        horizontalAlignment = Alignment.CenterHorizontally,
    ) {
        bands.forEach { (ire, color) ->
            Row(
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(3.dp),
            ) {
                Box(
                    modifier = Modifier
                        .size(width = 8.dp, height = 7.dp)
                        .clip(RoundedCornerShape(2.dp))
                        .background(color),
                )
                Text(
                    text = ire,
                    style = MonoSpecStyle.copy(fontSize = MaterialTheme.typography.labelSmall.fontSize * 0.78f),
                    color = Color(0xFFE5E9F0),
                )
            }
        }
    }
}

@Composable
internal fun ScopeOverlayCard(
    mode: ScopeMode,
    data: ScopeData,
    modifier: Modifier = Modifier,
) {
    val ext = DarkroomTheme.colors
    val isVector = mode == ScopeMode.VECTORSCOPE
    Column(
        modifier = modifier
            .width(if (isVector) 126.dp else 168.dp)
            .clip(RoundedCornerShape(10.dp))
            .background(Color(0xD90A0B0E))
            .border(1.dp, Color(0x33FFFFFF), RoundedCornerShape(10.dp))
            .padding(6.dp),
        verticalArrangement = Arrangement.spacedBy(3.dp),
    ) {
        Canvas(
            modifier = Modifier
                .fillMaxWidth()
                .height(if (isVector) 114.dp else 68.dp),
        ) {
            val w = size.width
            val h = size.height
            if (!isVector) {
                // Graticule IRE 25 / 50 / 75 lines
                for (g in 1..3) {
                    val gy = h * (g / 4f)
                    drawLine(
                        color = Color(0x24FFFFFF),
                        start = Offset(0f, gy),
                        end = Offset(w, gy),
                        strokeWidth = 1f,
                    )
                }
            }

            when (mode) {
                ScopeMode.HISTOGRAM -> {
                    val maxVal = data.histMax.coerceAtLeast(1).toFloat()
                    fun drawCurve(bins: IntArray, color: Color, strokeWidth: Float) {
                        val path = Path()
                        for (i in 0 until 256 step 2) {
                            val x = (i / 255f) * w
                            val norm = (bins[i] / maxVal).coerceIn(0f, 1f)
                            val y = h - norm * h
                            if (i == 0) path.moveTo(x, y) else path.lineTo(x, y)
                        }
                        drawPath(path, color = color, style = Stroke(width = strokeWidth))
                    }
                    drawCurve(data.histR, Color(0xCCEF4444), 1.6f)
                    drawCurve(data.histG, Color(0xCC22C55E), 1.6f)
                    drawCurve(data.histB, Color(0xCC3B82F6), 1.6f)
                    drawCurve(data.histLuma, Color(0xE6F2F4F8), 1.8f)
                }

                ScopeMode.WAVEFORM -> {
                    val cols = data.waveCols
                    val rows = data.waveRows
                    val cw = w / cols.toFloat()
                    val ch = h / rows.toFloat()
                    for (r in 0 until rows) {
                        val y = h - (r + 1) * ch
                        val rowOff = r * cols
                        for (c in 0 until cols) {
                            val v = data.lumaWave[rowOff + c].toInt() and 0xFF
                            if (v > 0) {
                                val alpha = (v / 255f).coerceIn(0.18f, 0.95f)
                                drawRect(
                                    color = Color(0xFF34D399).copy(alpha = alpha),
                                    topLeft = Offset(c * cw, y),
                                    size = Size(cw + 0.6f, ch + 0.6f),
                                )
                            }
                        }
                    }
                }

                ScopeMode.RGB_PARADE -> {
                    val cols = data.paradeCols
                    val rows = data.waveRows
                    val laneW = w / 3f
                    val cw = laneW / cols.toFloat()
                    val ch = h / rows.toFloat()
                    fun drawLane(buf: ByteArray, laneIdx: Int, baseColor: Color) {
                        val ox = laneIdx * laneW
                        for (r in 0 until rows) {
                            val y = h - (r + 1) * ch
                            val rowOff = r * cols
                            for (c in 0 until cols) {
                                val v = buf[rowOff + c].toInt() and 0xFF
                                if (v > 0) {
                                    val alpha = (v / 255f).coerceIn(0.20f, 0.95f)
                                    drawRect(
                                        color = baseColor.copy(alpha = alpha),
                                        topLeft = Offset(ox + c * cw, y),
                                        size = Size(cw + 0.5f, ch + 0.5f),
                                    )
                                }
                            }
                        }
                    }
                    drawLane(data.paradeR, 0, Color(0xFFF87171))
                    drawLane(data.paradeG, 1, Color(0xFF34D399))
                    drawLane(data.paradeB, 2, Color(0xFF60A5FA))
                    // Lane separators
                    drawLine(Color(0x33FFFFFF), Offset(laneW, 0f), Offset(laneW, h), 1f)
                    drawLine(Color(0x33FFFFFF), Offset(laneW * 2f, 0f), Offset(laneW * 2f, h), 1f)
                }

                ScopeMode.VECTORSCOPE -> {
                    val dim = min(w, h)
                    val cx = w * 0.5f
                    val cy = h * 0.5f
                    val radius = dim * 0.48f

                    // Outer & inner saturation rings (50% / 75% / 100%)
                    for (rf in floatArrayOf(0.50f, 0.75f, 1.0f)) {
                        drawCircle(
                            color = Color(0x28FFFFFF),
                            radius = radius * rf,
                            center = Offset(cx, cy),
                            style = Stroke(width = if (rf == 1.0f) 1.2f else 0.9f),
                        )
                    }
                    // Crosshair axes (Cb / Cr)
                    drawLine(Color(0x26FFFFFF), Offset(cx - radius, cy), Offset(cx + radius, cy), 0.9f)
                    drawLine(Color(0x26FFFFFF), Offset(cx, cy - radius), Offset(cx, cy + radius), 0.9f)

                    // NTSC 123° Skin-Tone I-line (subtle amber)
                    drawLine(
                        color = Color(0xAAFF7A1A),
                        start = Offset(cx, cy),
                        end = Offset(
                            cx + ScopeCalculator.SKIN_LINE_CB * radius,
                            cy - ScopeCalculator.SKIN_LINE_CR * radius,
                        ),
                        strokeWidth = 1.4f,
                    )

                    // 75% Rec.709 color-bar target boxes (R, Mg, B, Cy, G, Yl)
                    val boxHalf = 3.2f
                    ScopeCalculator.REC709_TARGETS_75.forEach { t ->
                        val tx = cx + (t.cb / 0.5f) * radius
                        val ty = cy - (t.cr / 0.5f) * radius
                        drawRect(
                            color = Color(t.argb).copy(alpha = 0.8f),
                            topLeft = Offset(tx - boxHalf, ty - boxHalf),
                            size = Size(boxHalf * 2f, boxHalf * 2f),
                            style = Stroke(width = 1.2f),
                        )
                    }

                    // Log-compressed Cb/Cr density cloud
                    val n = data.vectorSize
                    if (n > 0 && data.vectorGrid.size >= n * n) {
                        val cell = (radius * 2f) / n.toFloat()
                        val ox = cx - radius
                        val oy = cy - radius
                        for (vy in 0 until n) {
                            val rowOff = vy * n
                            for (vx in 0 until n) {
                                val v = data.vectorGrid[rowOff + vx].toInt() and 0xFF
                                if (v > 0) {
                                    val alpha = (v / 255f).coerceIn(0.22f, 0.95f)
                                    drawRect(
                                        color = Color(0xFFE5F9F0).copy(alpha = alpha),
                                        topLeft = Offset(ox + vx * cell, oy + vy * cell),
                                        size = Size(cell + 0.6f, cell + 0.6f),
                                    )
                                }
                            }
                        }
                    }
                }

                ScopeMode.OFF -> Unit
            }
        }

        Row(
            modifier = Modifier.fillMaxWidth(),
            horizontalArrangement = Arrangement.SpaceBetween,
        ) {
            Text(
                text = String.format(Locale.US, "HI %.1f%%", data.clippedHighPct),
                style = MonoSpecStyle,
                color = if (data.clippedHighPct >= 1f) ext.warn else Color(0xFFB4BCCB),
            )
            Text(
                text = String.format(Locale.US, "BLK %.1f%%", data.crushedBlackPct),
                style = MonoSpecStyle,
                color = Color(0xFFB4BCCB),
            )
        }
    }
}

// =========================================================================
// Interactive Rule-of-Thirds Crop Overlay
// =========================================================================

internal enum class CropDragHandle { NONE, MOVE, TL, TR, BL, BR }

@Composable
internal fun InteractiveCropOverlay(
    crop: CropRect,
    aspectRatioLock: Float?,
    containerRotationDeg: Int,
    extraRotateDeg: Int,
    srcWidth: Int,
    srcHeight: Int,
    onCropDragStart: () -> Unit,
    onCropChange: (CropRect) -> Unit,
    onCropDragEnd: () -> Unit,
    modifier: Modifier = Modifier,
) {
    val cs = MaterialTheme.colorScheme
    var boxW by remember { mutableIntStateOf(1) }
    var boxH by remember { mutableIntStateOf(1) }
    var activeHandle by remember { mutableStateOf(CropDragHandle.NONE) }

    val totalRot = (((containerRotationDeg + extraRotateDeg) % 360) + 360) % 360
    val rotSwap = (totalRot == 90 || totalRot == 270)
    val dispW = (if (rotSwap) srcHeight else srcWidth).toFloat().coerceAtLeast(1f)
    val dispH = (if (rotSwap) srcWidth else srcHeight).toFloat().coerceAtLeast(1f)
    val videoAspect = dispW / dispH

    fun computeVideoRect(): Triple<Float, Float, Pair<Float, Float>> {
        val bw = boxW.toFloat().coerceAtLeast(1f)
        val bh = boxH.toFloat().coerceAtLeast(1f)
        val viewAspect = bw / bh
        return if (videoAspect > viewAspect) {
            val vh = bw / videoAspect
            Triple(0f, (bh - vh) * 0.5f, bw to vh)
        } else {
            val vw = bh * videoAspect
            Triple((bw - vw) * 0.5f, 0f, vw to bh)
        }
    }

    val latestCrop by rememberUpdatedState(crop)
    val latestAspectRatioLock by rememberUpdatedState(aspectRatioLock)
    val latestBoxW by rememberUpdatedState(boxW)
    val latestBoxH by rememberUpdatedState(boxH)
    val latestVideoAspect by rememberUpdatedState(videoAspect)
    val latestOnCropChange by rememberUpdatedState(onCropChange)
    val latestOnCropDragStart by rememberUpdatedState(onCropDragStart)
    val latestOnCropDragEnd by rememberUpdatedState(onCropDragEnd)

    fun computeVideoRectLatest(): Triple<Float, Float, Pair<Float, Float>> {
        val bw = latestBoxW.toFloat()
        val bh = latestBoxH.toFloat()
        val va = latestVideoAspect
        return if (bw / bh > va) {
            val vw = bh * va
            Triple((bw - vw) * 0.5f, 0f, vw to bh)
        } else {
            val vh = bw / va
            Triple(0f, (bh - vh) * 0.5f, bw to vh)
        }
    }

    Box(
        modifier = modifier
            .onSizeChanged {
                boxW = it.width.coerceAtLeast(1)
                boxH = it.height.coerceAtLeast(1)
            }
            .pointerInput(Unit) {
                detectDragGestures(
                    onDragStart = { start ->
                        val c = latestCrop
                        val (vx, vy, dims) = computeVideoRectLatest()
                        val (vw, vh) = dims
                        val cx0 = vx + c.x * vw
                        val cy0 = vy + c.y * vh
                        val cx1 = vx + (c.x + c.w) * vw
                        val cy1 = vy + (c.y + c.h) * vh
                        val hitR = 44f
                        activeHandle = when {
                            abs(start.x - cx0) <= hitR && abs(start.y - cy0) <= hitR -> CropDragHandle.TL
                            abs(start.x - cx1) <= hitR && abs(start.y - cy0) <= hitR -> CropDragHandle.TR
                            abs(start.x - cx0) <= hitR && abs(start.y - cy1) <= hitR -> CropDragHandle.BL
                            abs(start.x - cx1) <= hitR && abs(start.y - cy1) <= hitR -> CropDragHandle.BR
                            start.x in cx0..cx1 && start.y in cy0..cy1 -> CropDragHandle.MOVE
                            else -> CropDragHandle.NONE
                        }
                        if (activeHandle != CropDragHandle.NONE) latestOnCropDragStart()
                    },
                    onDragEnd = {
                        if (activeHandle != CropDragHandle.NONE) latestOnCropDragEnd()
                        activeHandle = CropDragHandle.NONE
                    },
                    onDragCancel = {
                        if (activeHandle != CropDragHandle.NONE) latestOnCropDragEnd()
                        activeHandle = CropDragHandle.NONE
                    },
                ) { change, dragAmount ->
                    if (activeHandle == CropDragHandle.NONE) return@detectDragGestures
                    change.consume()
                    val c = latestCrop
                    val (_, _, dims) = computeVideoRectLatest()
                    val dx = dragAmount.x / dims.first.coerceAtLeast(1f)
                    val dy = dragAmount.y / dims.second.coerceAtLeast(1f)
                    val minSize = 0.12f

                    var x0 = c.x
                    var y0 = c.y
                    var x1 = c.x + c.w
                    var y1 = c.y + c.h

                    when (activeHandle) {
                        CropDragHandle.MOVE -> {
                            val nx = (c.x + dx).coerceIn(0f, 1f - c.w)
                            val ny = (c.y + dy).coerceIn(0f, 1f - c.h)
                            latestOnCropChange(CropRect(nx, ny, c.w, c.h))
                            return@detectDragGestures
                        }

                        CropDragHandle.TL -> {
                            x0 = (x0 + dx).coerceIn(0f, x1 - minSize)
                            y0 = (y0 + dy).coerceIn(0f, y1 - minSize)
                        }

                        CropDragHandle.TR -> {
                            x1 = (x1 + dx).coerceIn(x0 + minSize, 1f)
                            y0 = (y0 + dy).coerceIn(0f, y1 - minSize)
                        }

                        CropDragHandle.BL -> {
                            x0 = (x0 + dx).coerceIn(0f, x1 - minSize)
                            y1 = (y1 + dy).coerceIn(y0 + minSize, 1f)
                        }

                        CropDragHandle.BR -> {
                            x1 = (x1 + dx).coerceIn(x0 + minSize, 1f)
                            y1 = (y1 + dy).coerceIn(y0 + minSize, 1f)
                        }

                        CropDragHandle.NONE -> return@detectDragGestures
                    }

                    var nw = x1 - x0
                    var nh = y1 - y0
                    val lock = latestAspectRatioLock
                    val va = latestVideoAspect
                    if (lock != null && lock > 0f) {
                        // normH = normW * (videoAspect / aspectRatioLock)
                        val targetH = (nw * (va / lock)).coerceIn(minSize, 1f)
                        if (activeHandle == CropDragHandle.TL || activeHandle == CropDragHandle.TR) {
                            y0 = (y1 - targetH).coerceAtLeast(0f)
                            nh = y1 - y0
                            nw = (nh * (lock / va)).coerceIn(minSize, 1f)
                            if (activeHandle == CropDragHandle.TL) x0 = (x1 - nw).coerceAtLeast(0f)
                            else x1 = (x0 + nw).coerceAtMost(1f)
                        } else {
                            y1 = (y0 + targetH).coerceAtMost(1f)
                            nh = y1 - y0
                            nw = (nh * (lock / va)).coerceIn(minSize, 1f)
                            if (activeHandle == CropDragHandle.BL) x0 = (x1 - nw).coerceAtLeast(0f)
                            else x1 = (x0 + nw).coerceAtMost(1f)
                        }
                    }
                    latestOnCropChange(CropRect(x0, y0, (x1 - x0).coerceAtLeast(minSize), (y1 - y0).coerceAtLeast(minSize)).normalized())
                }
            },
    ) {
        val accent = cs.primary
        Canvas(Modifier.fillMaxSize()) {
            val (vx, vy, dims) = computeVideoRect()
            val (vw, vh) = dims
            val left = vx + crop.x * vw
            val top = vy + crop.y * vh
            val rectW = crop.w * vw
            val rectH = crop.h * vh
            val right = left + rectW
            val bottom = top + rectH

            // Dim outside mask
            val mask = Color(0x8C000000)
            drawRect(mask, Offset(0f, 0f), Size(size.width, top.coerceAtLeast(0f)))
            drawRect(mask, Offset(0f, bottom), Size(size.width, (size.height - bottom).coerceAtLeast(0f)))
            drawRect(mask, Offset(0f, top), Size(left.coerceAtLeast(0f), rectH))
            drawRect(mask, Offset(right, top), Size((size.width - right).coerceAtLeast(0f), rectH))

            // Outer border
            drawRect(
                color = Color.White,
                topLeft = Offset(left, top),
                size = Size(rectW, rectH),
                style = Stroke(width = 2.2f),
            )

            // Rule of thirds
            val gridColor = Color(0x55FFFFFF)
            for (i in 1..2) {
                val gx = left + rectW * (i / 3f)
                val gy = top + rectH * (i / 3f)
                drawLine(gridColor, Offset(gx, top), Offset(gx, bottom), 1f)
                drawLine(gridColor, Offset(left, gy), Offset(right, gy), 1f)
            }

            // Corner amber L-brackets
            val arm = 18.dp.toPx()
            val stroke = 3.5.dp.toPx()
            // TL
            drawLine(accent, Offset(left, top), Offset(left + arm, top), stroke)
            drawLine(accent, Offset(left, top), Offset(left, top + arm), stroke)
            // TR
            drawLine(accent, Offset(right, top), Offset(right - arm, top), stroke)
            drawLine(accent, Offset(right, top), Offset(right, top + arm), stroke)
            // BL
            drawLine(accent, Offset(left, bottom), Offset(left + arm, bottom), stroke)
            drawLine(accent, Offset(left, bottom), Offset(left, bottom - arm), stroke)
            // BR
            drawLine(accent, Offset(right, bottom), Offset(right - arm, bottom), stroke)
            drawLine(accent, Offset(right, bottom), Offset(right, bottom - arm), stroke)
        }
    }
}

// =========================================================================
// 3. Transport + Filmstrip Trim Timeline
// =========================================================================
