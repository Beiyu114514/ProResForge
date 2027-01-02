// StudioTimeline — 由 StudioScreen.kt 按界面职责拆分的 Studio 组件(同一包 ui,跨文件符号为 internal)。
package com.proresforge.app.ui

import android.graphics.Bitmap
import android.net.Uri
import androidx.compose.foundation.Canvas
import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.gestures.detectHorizontalDragGestures
import androidx.compose.foundation.gestures.detectTapGestures
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.offset
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.lazy.LazyRow
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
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
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.hapticfeedback.HapticFeedbackType
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.layout.onSizeChanged
import androidx.compose.ui.platform.LocalHapticFeedback
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import com.proresforge.app.R
import com.proresforge.app.studio.AudioWaveformExtractor
import com.proresforge.app.ui.theme.DarkroomTheme
import com.proresforge.app.ui.theme.MonoSpecStyle
import java.util.Locale
import kotlin.math.abs
import kotlin.math.roundToInt
import kotlin.math.roundToLong

@Composable
internal fun StudioClipSwitcherBar(
    files: List<HomeViewModel.PickedFile>,
    inspectedUri: Uri?,
    editRecipes: Map<Uri, com.proresforge.app.data.EditRecipe>,
    onPickFiles: () -> Unit,
    onSelect: (Uri) -> Unit,
) {
    val cs = MaterialTheme.colorScheme
    val ext = DarkroomTheme.colors
    LazyRow(
        modifier = Modifier
            .fillMaxWidth()
            .background(cs.background)
            .padding(horizontal = 12.dp, vertical = 6.dp),
        horizontalArrangement = Arrangement.spacedBy(6.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        item(key = "studio_add") {
            Box(
                modifier = Modifier
                    .clip(RoundedCornerShape(8.dp))
                    .background(ext.primarySoft)
                    .border(1.dp, ext.primaryBorder, RoundedCornerShape(8.dp))
                    .clickable(onClick = onPickFiles)
                    .padding(horizontal = 9.dp, vertical = 5.dp),
            ) {
                Icon(
                    painter = painterResource(R.drawable.ic_add),
                    contentDescription = stringResource(R.string.pick_files),
                    tint = cs.primary,
                    modifier = Modifier.size(14.dp),
                )
            }
        }
        items(files, key = { it.uri.toString() }) { file ->
            val selected = file.uri == inspectedUri
            val edited = !(editRecipes[file.uri]?.isIdentity ?: true)
            Row(
                modifier = Modifier
                    .widthIn(max = 196.dp)
                    .clip(RoundedCornerShape(8.dp))
                    .background(if (selected) cs.surfaceVariant else cs.surface)
                    .border(1.dp, if (selected) ext.primaryBorder else ext.hairline, RoundedCornerShape(8.dp))
                    .clickable { onSelect(file.uri) }
                    .padding(horizontal = 9.dp, vertical = 5.dp),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(5.dp),
            ) {
                Text(
                    text = file.name,
                    style = MaterialTheme.typography.labelMedium,
                    color = if (selected) cs.onSurface else cs.onSurfaceVariant,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                    modifier = Modifier.weight(1f, fill = false),
                )
                if (file.facts?.isMcraw == true) {
                    StatusBadge(text = "RAW", tone = BadgeTone.INFO)
                } else if (file.facts?.isDngZip == true) {
                    StatusBadge(text = "DNG", tone = BadgeTone.INFO)
                }
                if (edited) {
                    Box(
                        modifier = Modifier
                            .size(6.dp)
                            .clip(CircleShape)
                            .background(cs.primary),
                    )
                }
            }
        }
    }
}

// =========================================================================
// 2. Live GLES 3.0 Monitor Viewport + Scopes + Split Compare + Crop Overlay
// =========================================================================

internal enum class TimelineDragTarget { PLAYHEAD, TRIM_IN, TRIM_OUT }

@Composable
internal fun FilmstripTrimTimeline(
    state: StudioUiState,
    onTogglePlay: () -> Unit,
    onStepFrames: (Int) -> Unit,
    onScrubTo: (Long) -> Unit,
    onScrubFinished: (Long) -> Unit,
    onTrimChange: (Long, Long) -> Unit,
    onTrimCommit: () -> Unit,
    onFadeChange: (Int, Int) -> Unit,
    onFadeCommit: () -> Unit,
) {
    val cs = MaterialTheme.colorScheme
    val ext = DarkroomTheme.colors
    val haptic = LocalHapticFeedback.current

    val durUs = state.durationUs.coerceAtLeast(1L)
    val startUs = state.recipe.clip.trimStartUs.coerceIn(0L, durUs)
    val endUs = StudioViewModel.effectiveTrimEndUs(state).coerceIn(startUs, durUs)
    val trimmedUs = (endUs - startUs).coerceAtLeast(0L)

    var trackWidthPx by remember { mutableIntStateOf(1) }
    var dragTarget by remember { mutableStateOf(TimelineDragTarget.PLAYHEAD) }

    Column(
        modifier = Modifier
            .fillMaxWidth()
            .background(cs.surface)
            .padding(horizontal = 12.dp, vertical = 8.dp),
        verticalArrangement = Arrangement.spacedBy(8.dp),
    ) {
        // Transport controls + timecode
        Row(
            modifier = Modifier.fillMaxWidth(),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.SpaceBetween,
        ) {
            Row(
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(4.dp),
            ) {
                IconButton(
                    onClick = { onStepFrames(-1) },
                    modifier = Modifier.size(32.dp),
                ) {
                    Icon(
                        painter = painterResource(R.drawable.ic_step_prev),
                        contentDescription = stringResource(R.string.studio_step_prev),
                        tint = cs.onSurfaceVariant,
                        modifier = Modifier.size(16.dp),
                    )
                }
                Box(
                    modifier = Modifier
                        .size(34.dp)
                        .clip(CircleShape)
                        .background(cs.primary)
                        .clickable(onClick = onTogglePlay),
                    contentAlignment = Alignment.Center,
                ) {
                    Icon(
                        painter = painterResource(if (state.isPlaying) R.drawable.ic_pause else R.drawable.ic_play),
                        contentDescription = stringResource(
                            if (state.isPlaying) R.string.studio_pause else R.string.studio_play,
                        ),
                        tint = cs.onPrimary,
                        modifier = Modifier.size(16.dp),
                    )
                }
                IconButton(
                    onClick = { onStepFrames(1) },
                    modifier = Modifier.size(32.dp),
                ) {
                    Icon(
                        painter = painterResource(R.drawable.ic_step_next),
                        contentDescription = stringResource(R.string.studio_step_next),
                        tint = cs.onSurfaceVariant,
                        modifier = Modifier.size(16.dp),
                    )
                }
            }

            Column(horizontalAlignment = Alignment.End) {
                Text(
                    text = "${formatTimecodeUs(state.positionUs, state.fps)} / ${formatTimecodeUs(state.durationUs, state.fps)}",
                    style = MonoSpecStyle.copy(fontWeight = FontWeight.SemiBold),
                    color = cs.onSurface,
                )
                if (state.recipe.clip.hasTrim || state.recipe.clip.hasSpeed) {
                    val outDurUs = (trimmedUs / state.recipe.clip.speed.coerceIn(0.25f, 4f)).roundToLong()
                    Text(
                        text = "${formatDurationUs(outDurUs)} · ${String.format(Locale.US, "%.2fx", state.recipe.clip.speed)}",
                        style = MonoSpecStyle,
                        color = cs.primary,
                    )
                }
            }
        }

        // Filmstrip Track with Trim Handles & Playhead
        val startFrac = (startUs.toFloat() / durUs.toFloat()).coerceIn(0f, 1f)
        val endFrac = (endUs.toFloat() / durUs.toFloat()).coerceIn(startFrac, 1f)
        val playFrac = (state.positionUs.toFloat() / durUs.toFloat()).coerceIn(0f, 1f)

        val latestDurUs by rememberUpdatedState(durUs)
        val latestStartFrac by rememberUpdatedState(startFrac)
        val latestEndFrac by rememberUpdatedState(endFrac)
        val latestStartUs by rememberUpdatedState(startUs)
        val latestEndUs by rememberUpdatedState(endUs)
        val latestPosUs by rememberUpdatedState(state.positionUs)
        val latestTrackW by rememberUpdatedState(trackWidthPx)
        val latestOnScrubTo by rememberUpdatedState(onScrubTo)
        val latestOnScrubFinished by rememberUpdatedState(onScrubFinished)
        val latestOnTrimChange by rememberUpdatedState(onTrimChange)
        val latestOnTrimCommit by rememberUpdatedState(onTrimCommit)

        Box(
            modifier = Modifier
                .fillMaxWidth()
                .height(44.dp)
                .clip(RoundedCornerShape(8.dp))
                .background(cs.background)
                .border(1.dp, ext.hairline, RoundedCornerShape(8.dp))
                .onSizeChanged { trackWidthPx = it.width.coerceAtLeast(1) }
                .pointerInput(Unit) {
                    detectTapGestures { offset ->
                        val frac = (offset.x / latestTrackW.toFloat()).coerceIn(0f, 1f)
                        latestOnScrubFinished((frac * latestDurUs).roundToLong())
                    }
                }
                .pointerInput(Unit) {
                    detectHorizontalDragGestures(
                        onDragStart = { start ->
                            val inPx = latestStartFrac * latestTrackW
                            val outPx = latestEndFrac * latestTrackW
                            val hitPx = 40f
                            dragTarget = when {
                                abs(start.x - inPx) <= hitPx -> TimelineDragTarget.TRIM_IN
                                abs(start.x - outPx) <= hitPx -> TimelineDragTarget.TRIM_OUT
                                else -> TimelineDragTarget.PLAYHEAD
                            }
                            if (dragTarget != TimelineDragTarget.PLAYHEAD) {
                                haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                            }
                        },
                        onDragEnd = {
                            if (dragTarget != TimelineDragTarget.PLAYHEAD) {
                                latestOnTrimCommit()
                            }
                            latestOnScrubFinished(latestPosUs)
                        },
                        onDragCancel = {
                            if (dragTarget != TimelineDragTarget.PLAYHEAD) {
                                latestOnTrimCommit()
                            }
                            latestOnScrubFinished(latestPosUs)
                        },
                    ) { change, _ ->
                        change.consume()
                        val dUs = latestDurUs
                        val frac = (change.position.x / latestTrackW.toFloat()).coerceIn(0f, 1f)
                        val targetUs = (frac * dUs).roundToLong()
                        val minGapUs = 200_000L.coerceAtMost(dUs / 4L)
                        when (dragTarget) {
                            TimelineDragTarget.PLAYHEAD -> latestOnScrubTo(targetUs)
                            TimelineDragTarget.TRIM_IN -> {
                                val nextStart = targetUs.coerceIn(0L, (latestEndUs - minGapUs).coerceAtLeast(0L))
                                val storedEnd = if (latestEndUs >= dUs - 20_000L) -1L else latestEndUs
                                latestOnTrimChange(nextStart, storedEnd)
                                latestOnScrubTo(nextStart)
                            }

                            TimelineDragTarget.TRIM_OUT -> {
                                val nextEnd = targetUs.coerceIn((latestStartUs + minGapUs).coerceAtMost(dUs), dUs)
                                val storedEnd = if (nextEnd >= dUs - 20_000L) -1L else nextEnd
                                onTrimChange(startUs, storedEnd)
                                onScrubTo(nextEnd)
                            }
                        }
                    }
                },
        ) {
            // Filmstrip thumbnails
            Row(Modifier.fillMaxSize()) {
                val thumbs: List<Bitmap?> = if (state.filmstrip.isNotEmpty()) {
                    state.filmstrip
                } else {
                    List(8) { null }
                }
                thumbs.forEach { bmp ->
                    Box(
                        modifier = Modifier
                            .weight(1f)
                            .fillMaxHeight()
                            .background(Color(0xFF14171E)),
                    ) {
                        if (bmp != null && !bmp.isRecycled) {
                            Image(
                                bitmap = bmp.asImageBitmap(),
                                contentDescription = null,
                                contentScale = ContentScale.Crop,
                                modifier = Modifier.fillMaxSize(),
                            )
                        }
                    }
                }
            }

            // Trim masks, amber borders, and playhead
            val primaryColor = cs.primary
            Canvas(Modifier.fillMaxSize()) {
                val w = size.width
                val h = size.height
                val inX = startFrac * w
                val outX = endFrac * w
                val playX = playFrac * w

                // Out-of-trim dark veil
                if (inX > 1f) {
                    drawRect(Color(0xA6000000), Offset.Zero, Size(inX, h))
                }
                if (outX < w - 1f) {
                    drawRect(Color(0xA6000000), Offset(outX, 0f), Size(w - outX, h))
                }

                // Active trim box frame + thick In/Out handles
                val handleW = 10.dp.toPx()
                drawLine(primaryColor, Offset(inX, 1.5f), Offset(outX, 1.5f), 3f)
                drawLine(primaryColor, Offset(inX, h - 1.5f), Offset(outX, h - 1.5f), 3f)
                drawRect(primaryColor, Offset(inX, 0f), Size(handleW, h))
                drawRect(primaryColor, Offset((outX - handleW).coerceAtLeast(inX), 0f), Size(handleW, h))
                // Grip ticks inside handles
                drawLine(Color(0xFF1B0C00), Offset(inX + handleW * 0.5f, h * 0.3f), Offset(inX + handleW * 0.5f, h * 0.7f), 2f)
                drawLine(
                    Color(0xFF1B0C00),
                    Offset((outX - handleW * 0.5f).coerceAtLeast(inX + handleW), h * 0.3f),
                    Offset((outX - handleW * 0.5f).coerceAtLeast(inX + handleW), h * 0.7f),
                    2f,
                )

                // White playhead needle
                drawLine(Color.White, Offset(playX, 0f), Offset(playX, h), 2.5.dp.toPx())
            }
        }

        // Audio Waveform & Visual Fade-In / Fade-Out Envelope Bar
        if (state.hasAudio && (state.audioWaveform != null || state.recipe.clip.hasAudioAdjust)) {
            AudioWaveformFadeBar(
                peaks = state.audioWaveform,
                durationUs = durUs,
                trimStartUs = startUs,
                trimEndUs = endUs,
                playFrac = playFrac,
                gainDb = state.recipe.clip.audioGainDb,
                muted = state.recipe.clip.audioMute,
                fadeInMs = state.recipe.clip.fadeInMs,
                fadeOutMs = state.recipe.clip.fadeOutMs,
                onFadeChange = onFadeChange,
                onFadeCommit = onFadeCommit,
            )
        }
    }
}

internal enum class FadeDragHandle { NONE, FADE_IN, FADE_OUT }

@Composable
internal fun AudioWaveformFadeBar(
    peaks: FloatArray?,
    durationUs: Long,
    trimStartUs: Long,
    trimEndUs: Long,
    playFrac: Float,
    gainDb: Float,
    muted: Boolean,
    fadeInMs: Int,
    fadeOutMs: Int,
    onFadeChange: (Int, Int) -> Unit,
    onFadeCommit: () -> Unit,
) {
    val cs = MaterialTheme.colorScheme
    val ext = DarkroomTheme.colors
    val haptic = LocalHapticFeedback.current
    var barW by remember { mutableIntStateOf(1) }
    var dragHandle by remember { mutableStateOf(FadeDragHandle.NONE) }

    val durUs = durationUs.coerceAtLeast(1L)
    val startFrac = (trimStartUs.toFloat() / durUs.toFloat()).coerceIn(0f, 1f)
    val endFrac = (trimEndUs.toFloat() / durUs.toFloat()).coerceIn(startFrac, 1f)
    val trimmedMs = ((trimEndUs - trimStartUs).coerceAtLeast(0L) / 1000L).coerceAtLeast(1L)
    val maxFadeMs = minOf(5000L, trimmedMs / 2L).toInt().coerceAtLeast(0)
    val fiMs = fadeInMs.coerceIn(0, maxFadeMs)
    val foMs = fadeOutMs.coerceIn(0, maxFadeMs)
    val fiFrac = startFrac + (fiMs * 1000f / durUs.toFloat())
    val foFrac = endFrac - (foMs * 1000f / durUs.toFloat())
    val gainLin = AudioWaveformExtractor.gainMultiplier(gainDb, muted)

    val latestFadeDurUs by rememberUpdatedState(durUs)
    val latestFadeStartUs by rememberUpdatedState(trimStartUs)
    val latestFadeEndUs by rememberUpdatedState(trimEndUs)
    val latestFiFrac by rememberUpdatedState(fiFrac)
    val latestFoFrac by rememberUpdatedState(foFrac)
    val latestFiMs by rememberUpdatedState(fiMs)
    val latestFoMs by rememberUpdatedState(foMs)
    val latestMaxFadeMs by rememberUpdatedState(maxFadeMs)
    val latestBarW by rememberUpdatedState(barW)
    val latestOnFadeChange by rememberUpdatedState(onFadeChange)
    val latestOnFadeCommit by rememberUpdatedState(onFadeCommit)

    Box(
        modifier = Modifier
            .fillMaxWidth()
            .height(24.dp)
            .clip(RoundedCornerShape(6.dp))
            .background(Color(0xFF0E1117))
            .border(1.dp, ext.hairline, RoundedCornerShape(6.dp))
            .onSizeChanged { barW = it.width.coerceAtLeast(1) }
            .pointerInput(Unit) {
                detectHorizontalDragGestures(
                    onDragStart = { start ->
                        val fiPx = latestFiFrac * latestBarW
                        val foPx = latestFoFrac * latestBarW
                        val hitR = 36f
                        dragHandle = when {
                            abs(start.x - fiPx) <= hitR && abs(start.x - fiPx) <= abs(start.x - foPx) -> FadeDragHandle.FADE_IN
                            abs(start.x - foPx) <= hitR -> FadeDragHandle.FADE_OUT
                            else -> FadeDragHandle.NONE
                        }
                        if (dragHandle != FadeDragHandle.NONE) {
                            haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                        }
                    },
                    onDragEnd = {
                        if (dragHandle != FadeDragHandle.NONE) latestOnFadeCommit()
                        dragHandle = FadeDragHandle.NONE
                    },
                    onDragCancel = {
                        if (dragHandle != FadeDragHandle.NONE) latestOnFadeCommit()
                        dragHandle = FadeDragHandle.NONE
                    },
                ) { change, _ ->
                    if (dragHandle == FadeDragHandle.NONE) return@detectHorizontalDragGestures
                    change.consume()
                    val posMs = ((change.position.x / latestBarW.toFloat()).coerceIn(0f, 1f) * (latestFadeDurUs / 1000f))
                    val inMs = latestFadeStartUs / 1000f
                    val outMs = latestFadeEndUs / 1000f
                    val maxF = latestMaxFadeMs
                    when (dragHandle) {
                        FadeDragHandle.FADE_IN -> {
                            val nextFi = (((posMs - inMs).roundToInt() / 50) * 50).coerceIn(0, maxF)
                            latestOnFadeChange(nextFi, latestFoMs)
                        }

                        FadeDragHandle.FADE_OUT -> {
                            val nextFo = (((outMs - posMs).roundToInt() / 50) * 50).coerceIn(0, maxF)
                            latestOnFadeChange(latestFiMs, nextFo)
                        }

                        FadeDragHandle.NONE -> Unit
                    }
                }
            },
    ) {
        val waveColor = if (muted) Color(0x556B7385) else Color(0xFF34D399)
        val fadeColor = cs.primary
        Canvas(Modifier.fillMaxSize()) {
            val w = size.width
            val h = size.height
            val midY = h * 0.5f
            val inX = startFrac * w
            val outX = endFrac * w
            val fiX = fiFrac * w
            val foX = foFrac * w
            val playX = playFrac * w

            // Symmetric waveform bars
            val arr = peaks
            if (arr != null && arr.isNotEmpty()) {
                val barStep = w / arr.size.toFloat()
                val barWidth = (barStep * 0.65f).coerceAtLeast(1f)
                for (i in arr.indices) {
                    val x = i * barStep + barStep * 0.5f
                    val tUs = ((i + 0.5f) / arr.size.toFloat()) * durUs.toFloat()
                    val relMs = ((tUs - trimStartUs).coerceAtLeast(0f) / 1000f).roundToLong()
                    val inside = x in inX..outX
                    val env = if (inside) {
                        AudioWaveformExtractor.fadeEnvelope(relMs, trimmedMs, fiMs, foMs)
                    } else {
                        1f
                    }
                    val amp = (arr[i] * gainLin * env).coerceIn(0f, 1f)
                    val halfH = (amp * midY * 0.88f).coerceAtLeast(if (muted) 0.7f else 1.1f)
                    drawLine(
                        color = if (inside) waveColor else waveColor.copy(alpha = 0.25f),
                        start = Offset(x, midY - halfH),
                        end = Offset(x, midY + halfH),
                        strokeWidth = barWidth,
                    )
                }
            } else {
                // Flat centerline while decoding / muted
                drawLine(waveColor.copy(alpha = 0.45f), Offset(0f, midY), Offset(w, midY), 1.2f)
            }

            // Fade-In triangular shade & ramp line
            if (fiX > inX + 1f) {
                val pIn = Path().apply {
                    moveTo(inX, 0f)
                    lineTo(fiX, 0f)
                    lineTo(inX, h)
                    close()
                }
                drawPath(pIn, Color(0x88000000))
                drawLine(fadeColor, Offset(inX, h), Offset(fiX, 0f), 1.6f)
            }
            // Fade-Out triangular shade & ramp line
            if (outX > foX + 1f) {
                val pOut = Path().apply {
                    moveTo(foX, 0f)
                    lineTo(outX, 0f)
                    lineTo(outX, h)
                    close()
                }
                drawPath(pOut, Color(0x88000000))
                drawLine(fadeColor, Offset(foX, 0f), Offset(outX, h), 1.6f)
            }

            // Draggable diamond handles at top edge of Fade-In / Fade-Out
            val ds = 4.5.dp.toPx()
            for (hx in floatArrayOf(fiX, foX)) {
                val diamond = Path().apply {
                    moveTo(hx, 0f)
                    lineTo(hx + ds, ds)
                    lineTo(hx, ds * 2f)
                    lineTo(hx - ds, ds)
                    close()
                }
                drawPath(diamond, fadeColor)
            }

            // Playhead needle continuation
            drawLine(Color.White.copy(alpha = 0.85f), Offset(playX, 0f), Offset(playX, h), 1.8.dp.toPx())
        }

        // Live FI / FO badge while dragging or active
        if (dragHandle != FadeDragHandle.NONE || fiMs > 0 || foMs > 0) {
            val label = buildString {
                if (fiMs > 0) append("FI ${fiMs}ms")
                if (fiMs > 0 && foMs > 0) append(" · ")
                if (foMs > 0) append("FO ${foMs}ms")
            }
            if (label.isNotEmpty()) {
                Text(
                    text = label,
                    style = MonoSpecStyle.copy(fontSize = MaterialTheme.typography.labelSmall.fontSize * 0.78f),
                    color = cs.primary,
                    modifier = Modifier
                        .align(Alignment.Center)
                        .clip(RoundedCornerShape(4.dp))
                        .background(Color(0xC80A0B0E))
                        .padding(horizontal = 4.dp, vertical = 1.dp),
                )
            }
        }
    }
}

// =========================================================================
// 4. Tool Category Strip
// =========================================================================
