// HomeScreen.kt — Darkroom 转码工作台:
// 1. 横向紧凑素材批选条(点选切换检视对象 / 一键移除);
// 2. 16:9 监视器预览画布(选片即出首帧预览 + 手势滑动 LUT 分屏对比 + 按住看原图 + 全屏放大 + 紧凑技术规格条);
// 3. 情境告警横幅(坏文件一键剔除 / HDR 推荐 Tonemap / 大尺寸 DNG 耗时预估);
// 4. 一键快捷配方条(高画质归档 / 社交直出 / 剪辑母版 / 轻量代理 / DNG→Apple Log);
// 5. 收敛后的 3–4 组参数卡(格式与画质 / 条件出现 DNG RAW 管线 / 画面规格 / 音频与输出目录);
// 6. 底部常驻「输出配方摘要 + 开始转码」停靠坞。
package com.proresforge.app.ui

import android.Manifest
import android.content.pm.PackageManager
import android.graphics.BitmapFactory
import android.os.Build
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.expandVertically
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.animation.shrinkVertically
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.gestures.detectHorizontalDragGestures
import androidx.compose.foundation.gestures.detectTapGestures
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.aspectRatio
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.offset
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.LazyRow
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.SnackbarDuration
import androidx.compose.material3.SnackbarHost
import androidx.compose.material3.SnackbarHostState
import androidx.compose.material3.SnackbarResult
import androidx.compose.material3.Surface
import androidx.compose.material3.Switch
import androidx.compose.material3.SwitchDefaults
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.draw.drawWithContent
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.ImageBitmap
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.graphics.drawscope.clipRect
import androidx.compose.ui.hapticfeedback.HapticFeedbackType
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.layout.onSizeChanged
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalHapticFeedback
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.IntOffset
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.Dialog
import androidx.compose.ui.window.DialogProperties
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import androidx.lifecycle.viewmodel.compose.viewModel
import com.proresforge.app.R
import com.proresforge.app.data.AudioMode
import com.proresforge.app.data.DngColorMode
import com.proresforge.app.data.DngMap
import com.proresforge.app.data.DngQuality
import com.proresforge.app.data.FormatCatalog
import com.proresforge.app.data.FpsMode
import com.proresforge.app.data.OutFormat
import com.proresforge.app.data.QualityTier
import com.proresforge.app.data.ScaleMode
import com.proresforge.app.ui.theme.DarkroomTheme
import com.proresforge.app.ui.theme.MonoSpecStyle
import java.util.Locale
import kotlin.math.roundToInt
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.withContext

@OptIn(ExperimentalLayoutApi::class)
@Composable
fun HomeScreen(
    modifier: Modifier = Modifier,
    vm: HomeViewModel = viewModel(),
    onOpenJobs: () -> Unit = {},
    onOpenStudio: () -> Unit = {},
) {
    val state by vm.state.collectAsStateWithLifecycle()
    val cs = MaterialTheme.colorScheme
    val ext = DarkroomTheme.colors
    val context = LocalContext.current
    val haptic = LocalHapticFeedback.current

    val pickFiles = rememberLauncherForActivityResult(
        ActivityResultContracts.OpenMultipleDocuments(),
    ) { uris ->
        if (uris.isNotEmpty()) vm.onFilesPicked(uris)
    }
    val pickLut = rememberLauncherForActivityResult(
        ActivityResultContracts.OpenDocument(),
    ) { uri ->
        uri?.let(vm::onLutPicked)
    }
    val pickTree = rememberLauncherForActivityResult(
        ActivityResultContracts.OpenDocumentTree(),
    ) { uri ->
        uri?.let(vm::onOutputDirPicked)
    }

    val launchFilePicker: () -> Unit = {
        pickFiles.launch(
            arrayOf(
                "video/*",
                "application/zip",
                "application/x-zip-compressed",
                "application/octet-stream",
            ),
        )
    }
    val launchLutPicker: () -> Unit = {
        pickLut.launch(arrayOf("text/*", "application/octet-stream", "*/*"))
    }

    val snackbarHostState = remember { SnackbarHostState() }
    var specExpanded by rememberSaveable { mutableStateOf(false) }
    var wipeFraction by rememberSaveable { mutableFloatStateOf(0.52f) }
    var showFullscreenPreview by remember { mutableStateOf(false) }
    var showNotificationRationale by rememberSaveable { mutableStateOf(false) }
    var pendingStart by rememberSaveable { mutableStateOf(false) }

    val notificationPermissionLauncher = rememberLauncherForActivityResult(
        ActivityResultContracts.RequestPermission(),
    ) {
        if (pendingStart) {
            pendingStart = false
            vm.startTranscode()
        }
    }

    fun startWithoutNotificationPermission() {
        NotificationPermissionGate.asked = true
        pendingStart = false
        showNotificationRationale = false
        vm.startTranscode()
    }

    fun requestStart() {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU &&
            context.checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) !=
            PackageManager.PERMISSION_GRANTED &&
            !NotificationPermissionGate.asked
        ) {
            pendingStart = true
            showNotificationRationale = true
        } else {
            vm.startTranscode()
        }
    }

    // Snackbar 消息监听(先 consume 再 showSnackbar,保留 N11-2 防复弹修复)
    val viewJobsLabel = stringResource(R.string.btn_view_jobs)
    LaunchedEffect(state.messageSeq) {
        val msg = state.message ?: return@LaunchedEffect
        val queued = state.queuedHint
        vm.consumeMessage()
        val result = if (queued) {
            snackbarHostState.showSnackbar(msg, actionLabel = viewJobsLabel, duration = SnackbarDuration.Long)
        } else {
            snackbarHostState.showSnackbar(msg, duration = SnackbarDuration.Long)
        }
        if (result == SnackbarResult.ActionPerformed) onOpenJobs()
    }

    // ---------- 监视器首帧预览 & LUT 调色后预览 ----------
    val inspectedFile = state.inspectedFile
    val basePreviewKey = listOf(
        inspectedFile?.uri?.toString().orEmpty(),
        inspectedFile?.facts?.durationUs ?: -1L,
        inspectedFile?.facts?.frames ?: -1L,
        state.dngQuality,
        state.dngColor,
        state.dngMap,
        state.mcrawLensShading,
    )
    var beforeBitmap by remember(basePreviewKey) { mutableStateOf<ImageBitmap?>(null) }
    var loadingBefore by remember(basePreviewKey) { mutableStateOf(false) }

    LaunchedEffect(basePreviewKey) {
        if (inspectedFile?.facts == null) {
            beforeBitmap = null
            loadingBefore = false
            return@LaunchedEffect
        }
        loadingBefore = true
        val bytes = withContext(Dispatchers.IO) { vm.previewBefore() }
        beforeBitmap = bytes.decodeToImage()
        loadingBefore = false
    }

    val lutPreviewKey = listOf(basePreviewKey, state.lut?.path.orEmpty())
    var afterBitmap by remember(lutPreviewKey) { mutableStateOf<ImageBitmap?>(null) }
    var loadingAfter by remember(lutPreviewKey) { mutableStateOf(false) }

    // K-08:滑条拖动去抖 250ms,避免每次刻度变化触发一次完整 native 解码
    LaunchedEffect(lutPreviewKey, state.lutIntensity) {
        if (inspectedFile?.facts == null || state.lut == null) {
            afterBitmap = null
            loadingAfter = false
            return@LaunchedEffect
        }
        loadingAfter = true
        delay(PREVIEW_DEBOUNCE_MS)
        val bytes = withContext(Dispatchers.IO) { vm.previewAfter(state.lutIntensity) }
        afterBitmap = bytes.decodeToImage()
        loadingAfter = false
    }

    val zipFacts = state.files.firstOrNull { it.facts?.isDngZip == true }?.facts
    val hasMcraw = state.files.any { it.facts?.isMcraw == true }
    val hasFpslessDngZip = state.files.any { it.facts?.let { f -> f.isDngZip && !f.isMcraw } == true }
    val hasBadFiles = state.files.any { it.probed && it.facts == null }
    val activePreset = remember(state) { detectActivePreset(state) }

    // R12-10:当批次全部探完且不再含无帧率 DNG zip 时,将 zip 专属帧率(48/50)归位 ORIG
    val allProbed = state.files.all { it.probed }
    LaunchedEffect(state.fps, allProbed, state.files.isNotEmpty(), !hasFpslessDngZip) {
        if (!hasFpslessDngZip && state.files.isNotEmpty() && allProbed && state.fps !in FpsMode.standard) {
            vm.setFps(FpsMode.ORIG)
        }
    }

    Box(modifier.fillMaxSize()) {
        LazyColumn(
            modifier = Modifier.fillMaxSize(),
            contentPadding = PaddingValues(start = 16.dp, end = 16.dp, top = 12.dp, bottom = 112.dp),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            // ---------- 1. 横向紧凑素材批选条 ----------
            item(key = "clip_strip") {
                BatchClipStrip(
                    files = state.files,
                    inspectedUri = inspectedFile?.uri,
                    editRecipes = state.editRecipes,
                    busy = state.busy,
                    onPickFiles = launchFilePicker,
                    onSelect = vm::selectInspectedFile,
                    onRemove = vm::removeFile,
                )
            }

            // ---------- 2. 16:9 监视器 + LUT 滑动对比 + 紧凑技术规格条 ----------
            item(key = "monitor_card") {
                CinemaMonitorCard(
                    inspectedFile = inspectedFile,
                    beforeBitmap = beforeBitmap,
                    afterBitmap = afterBitmap,
                    loadingPreview = loadingBefore || loadingAfter,
                    lut = state.lut,
                    lutIntensity = state.lutIntensity,
                    wipeFraction = wipeFraction,
                    onWipeChange = { wipeFraction = it },
                    specExpanded = specExpanded,
                    onToggleSpec = { specExpanded = !specExpanded },
                    onPickFiles = launchFilePicker,
                    onPickLut = launchLutPicker,
                    onClearLut = vm::clearLut,
                    onLutIntensityChange = vm::setLutIntensity,
                    onExpandPreview = { showFullscreenPreview = true },
                    onOpenStudio = onOpenStudio,
                    hasEditRecipe = !(state.recipeFor(inspectedFile?.uri).isIdentity),
                )
            }

            // ---------- 3. 情境告警横幅(按需出现) ----------
            if (hasBadFiles) {
                item(key = "alert_bad_file") {
                    InlineAlertBanner(
                        message = stringResource(R.string.start_hint_unparseable),
                        tone = BadgeTone.ERROR,
                        actionLabel = stringResource(R.string.btn_remove_bad),
                        onAction = vm::removeUnparseableFiles,
                    )
                }
            }
            if (inspectedFile?.facts?.isHdr == true) {
                item(key = "alert_hdr") {
                    InlineAlertBanner(
                        message = stringResource(R.string.media_hdr_hint),
                        tone = BadgeTone.WARN,
                        actionLabel = if (state.lut == null) stringResource(R.string.lut_pick_action) else null,
                        onAction = if (state.lut == null) launchLutPicker else null,
                    )
                }
            }
            if (zipFacts != null) {
                val frames = if (zipFacts.frames > 0) zipFacts.frames else zipFacts.nbFrames
                if (frames > 0) {
                    val mins = zipEstimateMinutes(frames, zipFacts.width, zipFacts.height, state.dngQuality)
                    val bigRes = zipFacts.width > BIG_RES_EDGE || zipFacts.height > BIG_RES_EDGE
                    item(key = "alert_dng") {
                        InlineAlertBanner(
                            message = if (bigRes) {
                                stringResource(R.string.dng_zip_hint_res, zipFacts.width, zipFacts.height) +
                                    " (" + stringResource(R.string.dng_zip_hint_frames, mins) + ")"
                            } else {
                                stringResource(
                                    R.string.dng_zip_hint,
                                    frames,
                                    zipFacts.width,
                                    zipFacts.height,
                                    stringResource(R.string.dng_zip_hint_frames, mins),
                                )
                            },
                            tone = if (bigRes) BadgeTone.WARN else BadgeTone.INFO,
                            iconRes = R.drawable.ic_raw_dng,
                        )
                    }
                }
            }

            // ---------- 4. 一键快捷配方 ----------
            item(key = "preset_recipes") {
                PresetRecipesSection(
                    hasDngZip = zipFacts != null,
                    activePreset = activePreset,
                    onSelect = { preset ->
                        haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                        vm.applyPreset(preset)
                    },
                )
            }

            // ---------- 5. 输出格式与画质 ----------
            item(key = "codec_quality") {
                CodecAndQualityCard(
                    format = state.format,
                    tier = state.tier,
                    tenBit = state.tenBit,
                    onSelectFormat = vm::setFormat,
                    onSelectTier = vm::setTier,
                    onToggleTenBit = vm::setTenBit,
                )
            }

            // ---------- 6. 条件出现:DNG RAW 解码管线专属卡 ----------
            item(key = "dng_pipeline") {
                AnimatedVisibility(
                    visible = zipFacts != null,
                    enter = fadeIn() + expandVertically(),
                    exit = fadeOut() + shrinkVertically(),
                ) {
                    DngPipelineCard(
                        quality = state.dngQuality,
                        color = state.dngColor,
                        map = state.dngMap,
                        hasMcraw = hasMcraw,
                        mcrawLensShading = state.mcrawLensShading,
                        onSelectQuality = vm::setDngQuality,
                        onSelectColor = vm::setDngColor,
                        onSelectMap = vm::setDngMap,
                        onToggleLensShading = vm::setMcrawLensShading,
                    )
                }
            }

            // ---------- 7. 画面规格(分辨率 + 帧率) ----------
            item(key = "scale_fps") {
                FrameAndTimingCard(
                    scale = state.scale,
                    fps = state.fps,
                    isZipBatch = hasFpslessDngZip,
                    onSelectScale = vm::setScale,
                    onSelectFps = vm::setFps,
                )
            }

            // ---------- 8. 音频与输出目录 ----------
            item(key = "audio_output") {
                AudioAndOutputCard(
                    format = state.format,
                    audio = state.audio,
                    outputDirName = state.outputDirName,
                    onSelectAudio = vm::setAudio,
                    onPickOutputDir = { pickTree.launch(vm.initialTreeUri()) },
                )
            }
        }

        // ---------- 9. 底部常驻「配方摘要 + 开始转码」停靠坞 ----------
        StickyExportDock(
            state = state,
            onStart = {
                haptic.performHapticFeedback(HapticFeedbackType.LongPress)
                requestStart()
            },
            onFixMissing = {
                when {
                    state.files.isEmpty() -> launchFilePicker()
                    hasBadFiles -> vm.removeUnparseableFiles()
                    state.outputDirName == null -> pickTree.launch(vm.initialTreeUri())
                }
            },
            modifier = Modifier.align(Alignment.BottomCenter),
        )

        SnackbarHost(
            hostState = snackbarHostState,
            modifier = Modifier
                .align(Alignment.BottomCenter)
                .padding(start = 14.dp, end = 14.dp, bottom = 84.dp),
        )
    }

    if (showFullscreenPreview && beforeBitmap != null) {
        FullscreenPreviewDialog(
            title = inspectedFile?.name.orEmpty(),
            beforeBitmap = beforeBitmap,
            afterBitmap = afterBitmap,
            lutLabel = state.lut?.let {
                "${it.title.orEmpty()} · ${(state.lutIntensity * 100).toInt()}%"
            },
            wipeFraction = wipeFraction,
            onWipeChange = { wipeFraction = it },
            onDismiss = { showFullscreenPreview = false },
        )
    }

    if (showNotificationRationale) {
        AlertDialog(
            onDismissRequest = {
                showNotificationRationale = false
                pendingStart = false
            },
            containerColor = cs.surface,
            title = { Text(stringResource(R.string.notification_rationale_title)) },
            text = { Text(stringResource(R.string.notification_rationale_message)) },
            confirmButton = {
                TextButton(
                    onClick = {
                        NotificationPermissionGate.asked = true
                        showNotificationRationale = false
                        notificationPermissionLauncher.launch(Manifest.permission.POST_NOTIFICATIONS)
                    },
                ) {
                    Text(stringResource(R.string.notification_allow))
                }
            },
            dismissButton = {
                TextButton(onClick = ::startWithoutNotificationPermission) {
                    Text(stringResource(R.string.notification_skip))
                }
            },
        )
    }
}

// =========================================================================
// 1. Batch Clip Strip
// =========================================================================
@Composable
private fun BatchClipStrip(
    files: List<HomeViewModel.PickedFile>,
    inspectedUri: android.net.Uri?,
    editRecipes: Map<android.net.Uri, com.proresforge.app.data.EditRecipe>,
    busy: Boolean,
    onPickFiles: () -> Unit,
    onSelect: (android.net.Uri) -> Unit,
    onRemove: (android.net.Uri) -> Unit,
) {
    val cs = MaterialTheme.colorScheme
    val ext = DarkroomTheme.colors

    LazyRow(
        modifier = Modifier.fillMaxWidth(),
        horizontalArrangement = Arrangement.spacedBy(8.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        item(key = "add_clips") {
            Row(
                modifier = Modifier
                    .clip(RoundedCornerShape(10.dp))
                    .background(ext.primarySoft)
                    .border(1.dp, ext.primaryBorder, RoundedCornerShape(10.dp))
                    .clickable(enabled = !busy, onClick = onPickFiles)
                    .padding(horizontal = 11.dp, vertical = 8.dp),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(5.dp),
            ) {
                Icon(
                    painter = painterResource(R.drawable.ic_add),
                    contentDescription = null,
                    tint = cs.primary,
                    modifier = Modifier.size(14.dp),
                )
                Text(
                    text = stringResource(R.string.pick_files),
                    style = MaterialTheme.typography.labelLarge,
                    color = cs.primary,
                )
            }
        }

        items(files, key = { it.uri.toString() }) { file ->
            val selected = file.uri == inspectedUri
            val bad = file.probed && file.facts == null
            val bg = when {
                bad -> ext.errorSoft
                selected -> cs.surfaceVariant
                else -> cs.surface
            }
            val border = when {
                bad -> ext.errorBorder
                selected -> ext.primaryBorder
                else -> ext.hairline
            }
            val fg = when {
                bad -> cs.error
                selected -> cs.onSurface
                else -> cs.onSurfaceVariant
            }

            Row(
                modifier = Modifier
                    .widthIn(max = 228.dp)
                    .clip(RoundedCornerShape(10.dp))
                    .background(bg)
                    .border(1.dp, border, RoundedCornerShape(10.dp))
                    .clickable { onSelect(file.uri) }
                    .padding(start = 10.dp, end = 6.dp, top = 7.dp, bottom = 7.dp),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(6.dp),
            ) {
                if (!file.probed) {
                    CircularProgressIndicator(
                        modifier = Modifier.size(12.dp),
                        strokeWidth = 1.6.dp,
                        color = cs.primary,
                    )
                }
                Text(
                    text = file.name,
                    style = MaterialTheme.typography.labelMedium,
                    color = fg,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                    modifier = Modifier.weight(1f, fill = false),
                )
                if (file.facts?.isHdr == true) {
                    StatusBadge(text = "HDR", tone = BadgeTone.WARN)
                } else if (file.facts?.isMcraw == true) {
                    StatusBadge(text = "MCRAW", tone = BadgeTone.INFO)
                } else if (file.facts?.isDngZip == true) {
                    StatusBadge(text = "DNG", tone = BadgeTone.INFO)
                }
                if (!(editRecipes[file.uri]?.isIdentity ?: true)) {
                    StatusBadge(text = stringResource(R.string.studio_edited_badge), tone = BadgeTone.PRIMARY)
                }
                Box(
                    modifier = Modifier
                        .size(20.dp)
                        .clip(CircleShape)
                        .background(cs.onSurface.copy(alpha = 0.08f))
                        .clickable(enabled = !busy) { onRemove(file.uri) },
                    contentAlignment = Alignment.Center,
                ) {
                    Icon(
                        painter = painterResource(R.drawable.ic_close),
                        contentDescription = stringResource(R.string.btn_remove_file),
                        tint = fg,
                        modifier = Modifier.size(11.dp),
                    )
                }
            }
        }
    }
}

// =========================================================================
// 2. Cinema Monitor Card (16:9 Preview + Split-Wipe LUT + Compact Tech Specs)
// =========================================================================
@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun CinemaMonitorCard(
    inspectedFile: HomeViewModel.PickedFile?,
    beforeBitmap: ImageBitmap?,
    afterBitmap: ImageBitmap?,
    loadingPreview: Boolean,
    lut: com.proresforge.app.data.StagedLut?,
    lutIntensity: Float,
    wipeFraction: Float,
    onWipeChange: (Float) -> Unit,
    specExpanded: Boolean,
    onToggleSpec: () -> Unit,
    onPickFiles: () -> Unit,
    onPickLut: () -> Unit,
    onClearLut: () -> Unit,
    onLutIntensityChange: (Float) -> Unit,
    onExpandPreview: () -> Unit,
    onOpenStudio: () -> Unit,
    hasEditRecipe: Boolean,
) {
    val cs = MaterialTheme.colorScheme
    val ext = DarkroomTheme.colors
    val facts = inspectedFile?.facts
    var holdingBefore by remember { mutableStateOf(false) }

    ForgeCard(contentPadding = PaddingValues(0.dp)) {
        // --- A. 16:9 Monitor Viewport ---
        Box(
            modifier = Modifier
                .fillMaxWidth()
                .aspectRatio(16f / 9f)
                .background(ext.monitorCanvas),
            contentAlignment = Alignment.Center,
        ) {
            if (inspectedFile == null) {
                Column(
                    modifier = Modifier.padding(18.dp),
                    horizontalAlignment = Alignment.CenterHorizontally,
                    verticalArrangement = Arrangement.spacedBy(8.dp),
                ) {
                    Box(
                        modifier = Modifier
                            .size(44.dp)
                            .clip(RoundedCornerShape(12.dp))
                            .background(Color(0xFF151820))
                            .border(1.dp, Color(0x22FFFFFF), RoundedCornerShape(12.dp)),
                        contentAlignment = Alignment.Center,
                    ) {
                        Icon(
                            painter = painterResource(R.drawable.ic_nav_studio),
                            contentDescription = null,
                            tint = Color(0xFF9CA3B2),
                            modifier = Modifier.size(22.dp),
                        )
                    }
                    Text(
                        text = stringResource(R.string.monitor_empty_title),
                        style = MaterialTheme.typography.titleSmall,
                        color = Color(0xFFF2F4F8),
                    )
                    Text(
                        text = stringResource(R.string.pick_files_hint),
                        style = MaterialTheme.typography.bodySmall,
                        color = Color(0xFF9CA3B2),
                        maxLines = 2,
                        overflow = TextOverflow.Ellipsis,
                    )
                    Button(
                        onClick = onPickFiles,
                        shape = RoundedCornerShape(10.dp),
                        contentPadding = PaddingValues(horizontal = 14.dp, vertical = 6.dp),
                        colors = ButtonDefaults.buttonColors(
                            containerColor = cs.primary,
                            contentColor = cs.onPrimary,
                        ),
                    ) {
                        Icon(
                            painter = painterResource(R.drawable.ic_add),
                            contentDescription = null,
                            modifier = Modifier.size(14.dp),
                        )
                        Spacer(Modifier.width(5.dp))
                        Text(stringResource(R.string.pick_files), style = MaterialTheme.typography.labelLarge)
                    }
                }
            } else {
                SplitWipePreviewViewport(
                    beforeBitmap = beforeBitmap,
                    afterBitmap = if (lut != null) afterBitmap else null,
                    holdingBefore = holdingBefore,
                    loadingPreview = loadingPreview,
                    wipeFraction = wipeFraction,
                    onWipeChange = onWipeChange,
                    modifier = Modifier.fillMaxSize(),
                )

                // Top HUD badges
                Row(
                    modifier = Modifier
                        .align(Alignment.TopCenter)
                        .fillMaxWidth()
                        .padding(8.dp),
                    horizontalArrangement = Arrangement.SpaceBetween,
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    val leftLabel = if (lut != null && !holdingBefore) {
                        stringResource(R.string.lut_preview_before)
                    } else if (facts != null) {
                        "${facts.codec.uppercase(Locale.US)} · ${facts.width}×${facts.height}"
                    } else {
                        inspectedFile.name
                    }
                    MonitorHudTag(text = leftLabel)
                    if (lut != null) {
                        val rightLabel = if (holdingBefore) {
                            stringResource(R.string.lut_preview_before)
                        } else {
                            "${stringResource(R.string.lut_preview_after)} · ${(lutIntensity * 100).toInt()}%"
                        }
                        MonitorHudTag(text = rightLabel, accent = !holdingBefore)
                    }
                }

                // Bottom HUD actions (Hold Original + Fullscreen Expand)
                Row(
                    modifier = Modifier
                        .align(Alignment.BottomCenter)
                        .fillMaxWidth()
                        .padding(8.dp),
                    horizontalArrangement = Arrangement.SpaceBetween,
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    if (lut != null && afterBitmap != null) {
                        Row(
                            modifier = Modifier
                                .clip(RoundedCornerShape(8.dp))
                                .background(Color(0xC20A0B0E))
                                .border(1.dp, Color(0x2EFFFFFF), RoundedCornerShape(8.dp))
                                .pointerInput(Unit) {
                                    detectTapGestures(
                                        onPress = {
                                            holdingBefore = true
                                            tryAwaitRelease()
                                            holdingBefore = false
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
                                tint = Color(0xFFF2F4F8),
                                modifier = Modifier.size(13.dp),
                            )
                            Text(
                                text = stringResource(R.string.lut_hold_original),
                                style = MaterialTheme.typography.labelSmall,
                                color = Color(0xFFF2F4F8),
                            )
                        }
                    } else {
                        Spacer(Modifier.width(1.dp))
                    }

                    if (beforeBitmap != null) {
                        Row(
                            horizontalArrangement = Arrangement.spacedBy(6.dp),
                            verticalAlignment = Alignment.CenterVertically,
                        ) {
                            Row(
                                modifier = Modifier
                                    .clip(RoundedCornerShape(8.dp))
                                    .background(if (hasEditRecipe) cs.primary else Color(0xC20A0B0E))
                                    .border(
                                        1.dp,
                                        if (hasEditRecipe) Color.Transparent else Color(0x2EFFFFFF),
                                        RoundedCornerShape(8.dp),
                                    )
                                    .clickable(onClick = onOpenStudio)
                                    .padding(horizontal = 9.dp, vertical = 5.dp),
                                verticalAlignment = Alignment.CenterVertically,
                                horizontalArrangement = Arrangement.spacedBy(4.dp),
                            ) {
                                Icon(
                                    painter = painterResource(R.drawable.ic_nav_edit),
                                    contentDescription = null,
                                    tint = if (hasEditRecipe) cs.onPrimary else Color(0xFFF2F4F8),
                                    modifier = Modifier.size(13.dp),
                                )
                                Text(
                                    text = stringResource(R.string.studio_open_edit_cta),
                                    style = MaterialTheme.typography.labelSmall,
                                    color = if (hasEditRecipe) cs.onPrimary else Color(0xFFF2F4F8),
                                )
                            }
                            Box(
                                modifier = Modifier
                                    .size(30.dp)
                                    .clip(RoundedCornerShape(8.dp))
                                    .background(Color(0xC20A0B0E))
                                    .border(1.dp, Color(0x2EFFFFFF), RoundedCornerShape(8.dp))
                                    .clickable(onClick = onExpandPreview),
                                contentAlignment = Alignment.Center,
                            ) {
                                Icon(
                                    painter = painterResource(R.drawable.ic_expand),
                                    contentDescription = stringResource(R.string.preview_expand),
                                    tint = Color(0xFFF2F4F8),
                                    modifier = Modifier.size(14.dp),
                                )
                            }
                        }
                    }
                }
            }
        }

        // --- B. Integrated 3D LUT Controls ---
        HorizontalDivider(thickness = 1.dp, color = ext.hairline)
        Column(
            modifier = Modifier
                .fillMaxWidth()
                .padding(horizontal = 13.dp, vertical = 11.dp),
            verticalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            Row(
                modifier = Modifier.fillMaxWidth(),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.SpaceBetween,
            ) {
                Row(
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(7.dp),
                ) {
                    Icon(
                        painter = painterResource(R.drawable.ic_lut_wheel),
                        contentDescription = null,
                        tint = cs.primary,
                        modifier = Modifier.size(16.dp),
                    )
                    Text(
                        text = stringResource(R.string.pick_lut),
                        style = MaterialTheme.typography.titleSmall,
                        color = cs.onSurface,
                    )
                    lut?.size?.let { grid ->
                        StatusBadge(text = "${grid}³", tone = BadgeTone.PRIMARY, mono = true)
                    }
                }

                Row(
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(4.dp),
                ) {
                    if (lut != null) {
                        TextButton(
                            onClick = onClearLut,
                            contentPadding = PaddingValues(horizontal = 8.dp, vertical = 4.dp),
                        ) {
                            Text(
                                text = stringResource(R.string.btn_clear_lut_short),
                                style = MaterialTheme.typography.labelMedium,
                                color = cs.onSurfaceVariant,
                            )
                        }
                    }
                    Surface(
                        onClick = onPickLut,
                        shape = RoundedCornerShape(9.dp),
                        color = cs.surfaceVariant,
                        border = BorderStroke(1.dp, ext.hairline),
                    ) {
                        Text(
                            text = stringResource(
                                if (lut != null) R.string.lut_switch_action else R.string.lut_pick_action,
                            ),
                            style = MaterialTheme.typography.labelMedium,
                            color = cs.onSurface,
                            modifier = Modifier.padding(horizontal = 10.dp, vertical = 6.dp),
                        )
                    }
                }
            }

            if (lut == null) {
                Text(
                    text = stringResource(R.string.lut_none) + " · " + stringResource(R.string.lut_format_hint),
                    style = MaterialTheme.typography.labelSmall,
                    color = ext.textMuted,
                )
            } else {
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.SpaceBetween,
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    Text(
                        text = lut.title.orEmpty(),
                        style = MonoSpecStyle,
                        color = cs.onSurfaceVariant,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                        modifier = Modifier.weight(1f),
                    )
                    Spacer(Modifier.width(8.dp))
                    Text(
                        text = formatSize(lut.bytes),
                        style = MonoSpecStyle,
                        color = ext.textMuted,
                    )
                }
                LabeledSlider(
                    label = stringResource(R.string.lut_intensity),
                    value = lutIntensity,
                    valueRange = 0f..1f,
                    steps = 19,
                    onChange = onLutIntensityChange,
                    valueText = stringResource(R.string.lut_strength, (lutIntensity * 100).toInt()),
                )
            }
        }

        // --- C. Compact Technical Spec Strip ---
        if (facts != null) {
            HorizontalDivider(thickness = 1.dp, color = ext.hairline)
            Column(
                modifier = Modifier
                    .fillMaxWidth()
                    .background(cs.background.copy(alpha = 0.65f))
                    .padding(horizontal = 13.dp, vertical = 10.dp),
                verticalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                FlowRow(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.spacedBy(6.dp),
                    verticalArrangement = Arrangement.spacedBy(6.dp),
                ) {
                    MonoSpecPill("${facts.codec} · ${facts.container}")
                    MonoSpecPill("${facts.width}×${facts.height}")
                    if (facts.isDngZip) {
                        val fCount = if (facts.frames > 0) facts.frames else facts.nbFrames
                        if (fCount > 0) MonoSpecPill("${fCount}F")
                    }
                    if (facts.fpsNum > 0 && facts.fpsDen > 0) {
                        MonoSpecPill("%.2f fps".format(Locale.US, facts.fpsNum.toDouble() / facts.fpsDen.toDouble()))
                    }
                    if (facts.durationUs > 0) {
                        MonoSpecPill(formatDurationUs(facts.durationUs))
                    }
                    if (facts.pixFmt.isNotBlank()) {
                        MonoSpecPill(facts.pixFmt)
                    }
                    Box(
                        modifier = Modifier
                            .clip(RoundedCornerShape(6.dp))
                            .clickable(onClick = onToggleSpec)
                            .padding(horizontal = 6.dp, vertical = 2.dp),
                    ) {
                        Text(
                            text = stringResource(
                                if (specExpanded) R.string.spec_collapse else R.string.spec_expand,
                            ),
                            style = MaterialTheme.typography.labelSmall,
                            color = cs.primary,
                        )
                    }
                }

                AnimatedVisibility(
                    visible = specExpanded,
                    enter = fadeIn() + expandVertically(),
                    exit = fadeOut() + shrinkVertically(),
                ) {
                    Column(
                        modifier = Modifier
                            .fillMaxWidth()
                            .padding(top = 4.dp),
                        verticalArrangement = Arrangement.spacedBy(3.dp),
                    ) {
                        HorizontalDivider(thickness = 1.dp, color = ext.hairline)
                        Spacer(Modifier.height(4.dp))
                        if (inspectedFile.size > 0L) {
                            FactRow(stringResource(R.string.fact_size), formatSize(inspectedFile.size), monoValue = true)
                        }
                        if (facts.bitrate > 0) {
                            FactRow(
                                stringResource(R.string.fact_bitrate),
                                "%.1f Mbps".format(Locale.US, facts.bitrate / 1_000_000.0),
                                monoValue = true,
                            )
                        }
                        if (facts.nbFrames > 0) {
                            FactRow(stringResource(R.string.fact_frames), facts.nbFrames.toString(), monoValue = true)
                        }
                        FactRow(
                            stringResource(R.string.fact_audio),
                            if (facts.audioCodec.isNullOrEmpty()) {
                                stringResource(R.string.fact_audio_none)
                            } else {
                                "${facts.audioCodec} · ${facts.audioChannels}ch · ${facts.audioRate}Hz"
                            },
                            monoValue = !facts.audioCodec.isNullOrEmpty(),
                        )
                        val colorParts = listOf(facts.cspace, facts.cprim, facts.ctrc)
                            .mapNotNull { it?.takeIf { s -> s.isNotBlank() } }
                        if (colorParts.isNotEmpty()) {
                            FactRow(
                                stringResource(R.string.fact_color),
                                colorParts.joinToString(" / "),
                                monoValue = true,
                            )
                        }
                        if (facts.rotation != 0) {
                            FactRow(
                                stringResource(R.string.fact_resolution),
                                stringResource(R.string.fact_rotation, facts.rotation),
                                monoValue = true,
                            )
                        }
                    }
                }
            }
        }
    }
}

/** 交互式分屏滑块预览画布(支持水平拖拽与点按定位)。 */
@Composable
private fun SplitWipePreviewViewport(
    beforeBitmap: ImageBitmap?,
    afterBitmap: ImageBitmap?,
    holdingBefore: Boolean,
    loadingPreview: Boolean,
    wipeFraction: Float,
    onWipeChange: (Float) -> Unit,
    modifier: Modifier = Modifier,
) {
    val density = LocalDensity.current
    var viewportWidthPx by remember { mutableIntStateOf(0) }
    val showWipe = beforeBitmap != null && afterBitmap != null && !holdingBefore

    Box(
        modifier = modifier
            .onSizeChanged { viewportWidthPx = it.width }
            .then(
                if (showWipe) {
                    Modifier
                        .pointerInput(viewportWidthPx) {
                            detectHorizontalDragGestures { change, _ ->
                                change.consume()
                                if (viewportWidthPx > 0) {
                                    onWipeChange((change.position.x / viewportWidthPx).coerceIn(0.06f, 0.94f))
                                }
                            }
                        }
                        .pointerInput(viewportWidthPx) {
                            detectTapGestures { offset ->
                                if (viewportWidthPx > 0) {
                                    onWipeChange((offset.x / viewportWidthPx).coerceIn(0.06f, 0.94f))
                                }
                            }
                        }
                } else {
                    Modifier
                },
            ),
        contentAlignment = Alignment.Center,
    ) {
        if (beforeBitmap != null) {
            Image(
                bitmap = beforeBitmap,
                contentDescription = stringResource(R.string.lut_preview_before),
                modifier = Modifier.fillMaxSize(),
                contentScale = ContentScale.Crop,
            )
            if (showWipe && afterBitmap != null) {
                Image(
                    bitmap = afterBitmap,
                    contentDescription = stringResource(R.string.lut_preview_after),
                    modifier = Modifier
                        .fillMaxSize()
                        .drawWithContent {
                            clipRect(left = size.width * wipeFraction) {
                                this@drawWithContent.drawContent()
                            }
                        },
                    contentScale = ContentScale.Crop,
                )
                // 分屏竖线与圆形手柄
                if (viewportWidthPx > 0) {
                    val xPx = (viewportWidthPx * wipeFraction).roundToInt()
                    val halfKnobPx = with(density) { 16.dp.roundToPx() }
                    Box(
                        modifier = Modifier
                            .align(Alignment.CenterStart)
                            .offset { IntOffset(xPx - 1, 0) }
                            .width(2.dp)
                            .fillMaxHeight()
                            .background(Color.White.copy(alpha = 0.92f)),
                    )
                    Box(
                        modifier = Modifier
                            .align(Alignment.CenterStart)
                            .offset { IntOffset(xPx - halfKnobPx, 0) }
                            .size(32.dp)
                            .clip(CircleShape)
                            .background(Color(0xE00A0B0E))
                            .border(2.dp, Color.White, CircleShape),
                        contentAlignment = Alignment.Center,
                    ) {
                        Icon(
                            painter = painterResource(R.drawable.ic_compare_arrows),
                            contentDescription = null,
                            tint = Color.White,
                            modifier = Modifier.size(16.dp),
                        )
                    }
                }
            }
        } else if (loadingPreview) {
            CircularProgressIndicator(
                modifier = Modifier.size(24.dp),
                strokeWidth = 2.2.dp,
                color = MaterialTheme.colorScheme.primary,
            )
        } else {
            Text(
                text = stringResource(R.string.preview_none),
                style = MaterialTheme.typography.bodySmall,
                color = Color(0xFF9CA3B2),
            )
        }

        if (loadingPreview && beforeBitmap != null) {
            CircularProgressIndicator(
                modifier = Modifier
                    .align(Alignment.Center)
                    .size(22.dp),
                strokeWidth = 2.dp,
                color = MaterialTheme.colorScheme.primary,
            )
        }
    }
}

@Composable
private fun MonitorHudTag(text: String, accent: Boolean = false) {
    Box(
        modifier = Modifier
            .clip(RoundedCornerShape(6.dp))
            .background(Color(0xBA0A0B0E))
            .border(
                1.dp,
                if (accent) Color(0x8CFF7A1A) else Color(0x28FFFFFF),
                RoundedCornerShape(6.dp),
            )
            .padding(horizontal = 7.dp, vertical = 3.dp),
    ) {
        Text(
            text = text,
            style = MonoSpecStyle,
            color = if (accent) Color(0xFFFFB074) else Color(0xFFF2F4F8),
            maxLines = 1,
        )
    }
}

// =========================================================================
// 4. Quick Preset Recipes
// =========================================================================
private data class PresetCardData(
    val preset: TranscodePreset,
    val titleRes: Int,
    val desc: String,
)

@Composable
private fun PresetRecipesSection(
    hasDngZip: Boolean,
    activePreset: TranscodePreset?,
    onSelect: (TranscodePreset) -> Unit,
) {
    val cs = MaterialTheme.colorScheme
    val ext = DarkroomTheme.colors
    val list = remember(hasDngZip) {
        buildList {
            if (hasDngZip) add(PresetCardData(TranscodePreset.DNG_APPLE_LOG, R.string.preset_dng_log, "ProRes · 25fps · Log"))
            add(PresetCardData(TranscodePreset.ARCHIVE, R.string.preset_archive, "H.265 10b · High"))
            add(PresetCardData(TranscodePreset.SOCIAL, R.string.preset_social, "H.264 · 1080p · AAC"))
            add(PresetCardData(TranscodePreset.MASTER, R.string.preset_master, "ProRes 422 HQ"))
            add(PresetCardData(TranscodePreset.PROXY, R.string.preset_proxy, "VP9 · 720p · 30fps"))
        }
    }

    Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
        Row(
            modifier = Modifier.fillMaxWidth(),
            horizontalArrangement = Arrangement.SpaceBetween,
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Text(
                text = stringResource(R.string.presets_title),
                style = MaterialTheme.typography.labelMedium,
                color = ext.textMuted,
            )
            if (activePreset == null) {
                StatusBadge(text = stringResource(R.string.preset_custom), tone = BadgeTone.NEUTRAL)
            }
        }
        LazyRow(
            horizontalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            items(list, key = { it.preset.name }) { item ->
                val active = activePreset == item.preset
                Column(
                    modifier = Modifier
                        .widthIn(min = 114.dp)
                        .clip(RoundedCornerShape(12.dp))
                        .background(if (active) ext.primarySoft else cs.surface)
                        .border(
                            1.dp,
                            if (active) ext.primaryBorder else ext.hairline,
                            RoundedCornerShape(12.dp),
                        )
                        .clickable { onSelect(item.preset) }
                        .padding(horizontal = 12.dp, vertical = 9.dp),
                ) {
                    Text(
                        text = stringResource(item.titleRes),
                        style = MaterialTheme.typography.labelLarge,
                        color = if (active) cs.primary else cs.onSurface,
                        maxLines = 1,
                    )
                    Spacer(Modifier.height(2.dp))
                    Text(
                        text = item.desc,
                        style = MonoSpecStyle,
                        color = ext.textMuted,
                        maxLines = 1,
                    )
                }
            }
        }
    }
}

// =========================================================================
// 5. Codec & Quality Card
// =========================================================================
@Composable
private fun CodecAndQualityCard(
    format: OutFormat,
    tier: QualityTier,
    tenBit: Boolean,
    onSelectFormat: (OutFormat) -> Unit,
    onSelectTier: (QualityTier) -> Unit,
    onToggleTenBit: (Boolean) -> Unit,
) {
    val cs = MaterialTheme.colorScheme
    val ext = DarkroomTheme.colors
    val spec = FormatCatalog.spec(format)
    val formats = OutFormat.entries

    ForgeCard {
        Row(
            modifier = Modifier.fillMaxWidth(),
            horizontalArrangement = Arrangement.SpaceBetween,
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Text(
                text = stringResource(R.string.codec_quality_title),
                style = MaterialTheme.typography.titleSmall,
                color = cs.onSurface,
            )
            MonoSpecPill(spec.vcodec)
        }

        Spacer(Modifier.height(10.dp))

        // 2x2 Format Tiles
        Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
            formats.chunked(2).forEach { pair ->
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                ) {
                    pair.forEach { fmt ->
                        val active = fmt == format
                        val hintRes = when (fmt) {
                            OutFormat.H264 -> R.string.fmt_hint_h264
                            OutFormat.H265 -> R.string.fmt_hint_h265
                            OutFormat.VP9 -> R.string.fmt_hint_vp9
                            OutFormat.PRORES -> R.string.fmt_hint_prores
                        }
                        Column(
                            modifier = Modifier
                                .weight(1f)
                                .clip(RoundedCornerShape(12.dp))
                                .background(if (active) ext.primarySoft else cs.surfaceVariant)
                                .border(
                                    1.dp,
                                    if (active) ext.primaryBorder else ext.hairline,
                                    RoundedCornerShape(12.dp),
                                )
                                .clickable { onSelectFormat(fmt) }
                                .padding(horizontal = 11.dp, vertical = 10.dp),
                        ) {
                            Row(
                                modifier = Modifier.fillMaxWidth(),
                                horizontalArrangement = Arrangement.SpaceBetween,
                                verticalAlignment = Alignment.CenterVertically,
                            ) {
                                Text(
                                    text = stringResource(fmt.labelRes),
                                    style = MaterialTheme.typography.labelLarge,
                                    color = if (active) cs.primary else cs.onSurface,
                                    maxLines = 1,
                                    overflow = TextOverflow.Ellipsis,
                                )
                                if (fmt == OutFormat.H265) {
                                    StatusBadge(
                                        text = "10b",
                                        tone = if (active) BadgeTone.PRIMARY else BadgeTone.NEUTRAL,
                                        mono = true,
                                    )
                                }
                            }
                            Spacer(Modifier.height(3.dp))
                            Text(
                                text = stringResource(hintRes),
                                style = MaterialTheme.typography.labelSmall,
                                color = ext.textMuted,
                                maxLines = 1,
                                overflow = TextOverflow.Ellipsis,
                            )
                        }
                    }
                }
            }
        }

        AnimatedVisibility(
            visible = spec.supports10Bit,
            enter = fadeIn() + expandVertically(),
            exit = fadeOut() + shrinkVertically(),
        ) {
            Column {
                Spacer(Modifier.height(10.dp))
                HorizontalDivider(thickness = 1.dp, color = ext.hairline)
                Spacer(Modifier.height(10.dp))
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.SpaceBetween,
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    Column(Modifier.weight(1f)) {
                        Text(
                            text = stringResource(R.string.tenbit_toggle),
                            style = MaterialTheme.typography.bodyMedium,
                            color = cs.onSurface,
                        )
                        Text(
                            text = stringResource(R.string.tenbit_sub),
                            style = MaterialTheme.typography.labelSmall,
                            color = ext.textMuted,
                        )
                    }
                    Spacer(Modifier.width(10.dp))
                    Switch(
                        checked = tenBit,
                        onCheckedChange = onToggleTenBit,
                        colors = SwitchDefaults.colors(
                            checkedThumbColor = cs.onPrimary,
                            checkedTrackColor = cs.primary,
                        ),
                    )
                }
            }
        }

        Spacer(Modifier.height(12.dp))
        if (format != OutFormat.PRORES) {
            DarkroomSegmentedBar(
                options = listOf(
                    stringResource(R.string.quality_high),
                    stringResource(R.string.quality_medium),
                    stringResource(R.string.quality_low),
                ),
                selectedIndex = tier.ordinal,
                onSelect = { onSelectTier(QualityTier.entries[it]) },
            )
            Spacer(Modifier.height(7.dp))
        }
        Text(
            text = qualityDescription(format, tier),
            style = MonoSpecStyle,
            color = cs.onSurfaceVariant,
        )
    }
}

// =========================================================================
// 6. Dedicated DNG RAW Pipeline Card
// =========================================================================
@Composable
private fun DngPipelineCard(
    quality: DngQuality,
    color: DngColorMode,
    map: DngMap,
    hasMcraw: Boolean,
    mcrawLensShading: Boolean,
    onSelectQuality: (DngQuality) -> Unit,
    onSelectColor: (DngColorMode) -> Unit,
    onSelectMap: (DngMap) -> Unit,
    onToggleLensShading: (Boolean) -> Unit,
) {
    val cs = MaterialTheme.colorScheme
    val ext = DarkroomTheme.colors

    Surface(
        modifier = Modifier.fillMaxWidth(),
        shape = RoundedCornerShape(16.dp),
        color = cs.surface,
        border = BorderStroke(1.dp, ext.infoBorder),
    ) {
        Column(
            modifier = Modifier
                .background(
                    Brush.verticalGradient(
                        colors = listOf(ext.infoSoft.copy(alpha = 0.45f), Color.Transparent),
                    ),
                )
                .padding(14.dp),
            verticalArrangement = Arrangement.spacedBy(10.dp),
        ) {
            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.SpaceBetween,
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Row(
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(7.dp),
                ) {
                    Icon(
                        painter = painterResource(R.drawable.ic_raw_dng),
                        contentDescription = null,
                        tint = ext.info,
                        modifier = Modifier.size(16.dp),
                    )
                    Text(
                        text = stringResource(R.string.dng_pipeline_title),
                        style = MaterialTheme.typography.titleSmall,
                        color = cs.onSurface,
                    )
                }
                StatusBadge(
                    text = if (hasMcraw) "Rust NEON" else "RAW",
                    tone = BadgeTone.INFO,
                    mono = true,
                )
            }

            Column(verticalArrangement = Arrangement.spacedBy(5.dp)) {
                Text(
                    text = stringResource(R.string.dng_quality_title),
                    style = MaterialTheme.typography.labelSmall,
                    color = cs.onSurfaceVariant,
                )
                DarkroomSegmentedBar(
                    options = DngQuality.entries.map { stringResource(it.labelRes) },
                    selectedIndex = quality.ordinal,
                    onSelect = { onSelectQuality(DngQuality.entries[it]) },
                )
            }

            Column(verticalArrangement = Arrangement.spacedBy(5.dp)) {
                Text(
                    text = stringResource(R.string.dng_color_title),
                    style = MaterialTheme.typography.labelSmall,
                    color = cs.onSurfaceVariant,
                )
                DarkroomSegmentedBar(
                    options = DngColorMode.entries.map { stringResource(it.labelRes) },
                    selectedIndex = color.ordinal,
                    onSelect = { onSelectColor(DngColorMode.entries[it]) },
                )
            }

            Column(verticalArrangement = Arrangement.spacedBy(5.dp)) {
                Text(
                    text = stringResource(R.string.dngmap_title),
                    style = MaterialTheme.typography.labelSmall,
                    color = cs.onSurfaceVariant,
                )
                DarkroomSegmentedBar(
                    options = DngMap.entries.map { stringResource(it.labelRes) },
                    selectedIndex = map.ordinal,
                    onSelect = { onSelectMap(DngMap.entries[it]) },
                )
            }

            if (hasMcraw) {
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.SpaceBetween,
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    Column(Modifier.weight(1f)) {
                        Text(
                            text = stringResource(R.string.mcraw_lens_shading_title),
                            style = MaterialTheme.typography.bodyMedium,
                            color = cs.onSurface,
                        )
                        Text(
                            text = stringResource(R.string.mcraw_lens_shading_sub),
                            style = MaterialTheme.typography.labelSmall,
                            color = ext.textMuted,
                        )
                    }
                    Spacer(Modifier.width(10.dp))
                    Switch(
                        checked = mcrawLensShading,
                        onCheckedChange = onToggleLensShading,
                        colors = SwitchDefaults.colors(
                            checkedThumbColor = cs.onPrimary,
                            checkedTrackColor = cs.primary,
                        ),
                    )
                }
            }
        }
    }
}

// =========================================================================
// 7. Frame & Timing Card (Scale + FPS)
// =========================================================================
@Composable
private fun FrameAndTimingCard(
    scale: ScaleMode,
    fps: FpsMode,
    isZipBatch: Boolean,
    onSelectScale: (ScaleMode) -> Unit,
    onSelectFps: (FpsMode) -> Unit,
) {
    val cs = MaterialTheme.colorScheme
    val fpsOptions = if (isZipBatch) FpsMode.zipOptions else FpsMode.standard
    val currentFps = if (isZipBatch && fps == FpsMode.ORIG) FpsMode.F25 else fps

    ForgeCard {
        Text(
            text = stringResource(R.string.frame_timing_title),
            style = MaterialTheme.typography.titleSmall,
            color = cs.onSurface,
        )
        Spacer(Modifier.height(10.dp))

        Text(
            text = stringResource(R.string.scale_title),
            style = MaterialTheme.typography.labelSmall,
            color = cs.onSurfaceVariant,
        )
        Spacer(Modifier.height(6.dp))
        DarkroomChipFlow(
            options = ScaleMode.entries.map { stringResource(it.labelRes) },
            selectedIndex = scale.ordinal,
            onSelect = { onSelectScale(ScaleMode.entries[it]) },
            mono = false,
        )

        Spacer(Modifier.height(12.dp))
        Row(
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(6.dp),
        ) {
            Text(
                text = stringResource(R.string.fps_title),
                style = MaterialTheme.typography.labelSmall,
                color = cs.onSurfaceVariant,
            )
            if (isZipBatch) {
                StatusBadge(text = "DNG zip", tone = BadgeTone.INFO, mono = true)
            }
        }
        Spacer(Modifier.height(6.dp))
        DarkroomChipFlow(
            options = fpsOptions.map { stringResource(it.labelRes) },
            selectedIndex = fpsOptions.indexOf(currentFps).coerceAtLeast(0),
            onSelect = { onSelectFps(fpsOptions[it]) },
            mono = true,
        )
    }
}

// =========================================================================
// 8. Merged Audio & Output Directory Card
// =========================================================================
@Composable
private fun AudioAndOutputCard(
    format: OutFormat,
    audio: AudioMode,
    outputDirName: String?,
    onSelectAudio: (AudioMode) -> Unit,
    onPickOutputDir: () -> Unit,
) {
    val cs = MaterialTheme.colorScheme
    val ext = DarkroomTheme.colors
    val missing = outputDirName == null
    val allowedModes = FormatCatalog.spec(format).audioModes
    val currentAudio = if (audio in allowedModes) audio else AudioMode.DROP
    val selectedIndex = allowedModes.indexOf(currentAudio).coerceAtLeast(0)

    ForgeCard {
        Row(
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(7.dp),
        ) {
            Icon(
                painter = painterResource(R.drawable.ic_audio_wave),
                contentDescription = null,
                tint = cs.onSurfaceVariant,
                modifier = Modifier.size(16.dp),
            )
            Text(
                text = stringResource(R.string.audio_output_title),
                style = MaterialTheme.typography.titleSmall,
                color = cs.onSurface,
            )
        }

        Spacer(Modifier.height(10.dp))
        DarkroomSegmentedBar(
            options = allowedModes.map { mode ->
                stringResource(
                    when (mode) {
                        AudioMode.COPY -> R.string.audio_copy
                        AudioMode.AAC -> R.string.audio_aac
                        AudioMode.DROP -> R.string.audio_drop
                    },
                )
            },
            selectedIndex = selectedIndex,
            onSelect = { onSelectAudio(allowedModes[it]) },
        )
        if (format == OutFormat.VP9) {
            Spacer(Modifier.height(6.dp))
            Text(
                text = stringResource(R.string.audio_vp9_hint),
                style = MaterialTheme.typography.labelSmall,
                color = ext.textMuted,
            )
        }

        Spacer(Modifier.height(12.dp))
        Row(
            modifier = Modifier
                .fillMaxWidth()
                .clip(RoundedCornerShape(12.dp))
                .background(if (missing) ext.errorSoft else cs.surfaceVariant)
                .border(
                    1.dp,
                    if (missing) ext.errorBorder else ext.hairline,
                    RoundedCornerShape(12.dp),
                )
                .clickable(onClick = onPickOutputDir)
                .padding(horizontal = 11.dp, vertical = 10.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(10.dp),
        ) {
            Icon(
                painter = painterResource(R.drawable.ic_folder),
                contentDescription = null,
                tint = if (missing) cs.error else cs.primary,
                modifier = Modifier.size(17.dp),
            )
            Column(Modifier.weight(1f)) {
                Text(
                    text = stringResource(R.string.output_dir_current),
                    style = MaterialTheme.typography.labelSmall,
                    color = ext.textMuted,
                )
                Text(
                    text = outputDirName ?: stringResource(R.string.output_dir_unset),
                    style = MonoSpecStyle.copy(fontWeight = FontWeight.SemiBold),
                    color = if (missing) cs.error else cs.onSurface,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
            }
            Surface(
                onClick = onPickOutputDir,
                shape = RoundedCornerShape(9.dp),
                color = if (missing) cs.primary else cs.surface,
                border = if (missing) null else BorderStroke(1.dp, ext.hairline),
            ) {
                Text(
                    text = stringResource(
                        if (missing) R.string.output_dir_pick else R.string.output_dir_change,
                    ),
                    style = MaterialTheme.typography.labelMedium,
                    color = if (missing) cs.onPrimary else cs.onSurface,
                    modifier = Modifier.padding(horizontal = 10.dp, vertical = 6.dp),
                )
            }
        }
    }
}

// =========================================================================
// 9. Sticky Bottom Export Recipe Dock
// =========================================================================
@Composable
private fun StickyExportDock(
    state: HomeViewModel.HomeUiState,
    onStart: () -> Unit,
    onFixMissing: () -> Unit,
    modifier: Modifier = Modifier,
) {
    val cs = MaterialTheme.colorScheme
    val ext = DarkroomTheme.colors
    val startHintRes = when {
        state.busy -> null
        state.files.isEmpty() -> R.string.start_hint_pick_files
        state.files.any { !it.probed } -> R.string.start_hint_probing
        state.files.any { it.probed && it.facts == null } -> R.string.start_hint_unparseable
        state.outputDirName == null -> R.string.start_hint_output_dir
        else -> null
    }

    val ready = !state.busy && state.canStart
    val formatLabel = stringResource(state.format.labelRes)
    val scaleLabel = stringResource(state.scale.labelRes)
    val tierLabel = if (state.format == OutFormat.PRORES) {
        "422 HQ"
    } else {
        stringResource(
            when (state.tier) {
                QualityTier.HIGH -> R.string.quality_high
                QualityTier.MEDIUM -> R.string.quality_medium
                QualityTier.LOW -> R.string.quality_low
            },
        )
    }
    val line1 = if (startHintRes != null) {
        stringResource(startHintRes)
    } else {
        val bitTag = if (state.format == OutFormat.H265 && state.tenBit) " 10b" else ""
        "${stringResource(R.string.dock_files_count, state.files.size)} · $formatLabel$bitTag · $scaleLabel"
    }
    val lutSummary = state.lut?.let { "LUT ${(state.lutIntensity * 100).toInt()}%" }
        ?: stringResource(R.string.lut_none)
    val dirSummary = state.outputDirName ?: "—"
    val line2 = "$tierLabel · $lutSummary · → $dirSummary"

    Column(
        modifier = modifier
            .fillMaxWidth()
            .background(ext.dockSurface),
    ) {
        HorizontalDivider(thickness = 1.dp, color = ext.borderStrong)
        Row(
            modifier = Modifier
                .fillMaxWidth()
                .padding(horizontal = 16.dp, vertical = 10.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            Column(
                modifier = Modifier
                    .weight(1f)
                    .then(
                        if (startHintRes != null && !state.busy) {
                            Modifier.clickable(onClick = onFixMissing)
                        } else {
                            Modifier
                        },
                    ),
            ) {
                Text(
                    text = line1,
                    style = MaterialTheme.typography.labelLarge,
                    color = if (startHintRes != null) cs.error else cs.onSurface,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
                Spacer(Modifier.height(2.dp))
                Text(
                    text = line2,
                    style = MonoSpecStyle,
                    color = cs.onSurfaceVariant,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
            }

            Button(
                onClick = onStart,
                enabled = ready,
                shape = RoundedCornerShape(12.dp),
                contentPadding = PaddingValues(horizontal = 16.dp, vertical = 11.dp),
                colors = ButtonDefaults.buttonColors(
                    containerColor = cs.primary,
                    contentColor = cs.onPrimary,
                    disabledContainerColor = cs.primary.copy(alpha = 0.28f),
                    disabledContentColor = cs.onPrimary.copy(alpha = 0.6f),
                ),
            ) {
                if (state.busy) {
                    CircularProgressIndicator(
                        modifier = Modifier.size(16.dp),
                        strokeWidth = 2.dp,
                        color = cs.onPrimary,
                    )
                    Spacer(Modifier.width(6.dp))
                    Text(stringResource(R.string.btn_busy), style = MaterialTheme.typography.labelLarge)
                } else {
                    Icon(
                        painter = painterResource(R.drawable.ic_play),
                        contentDescription = null,
                        modifier = Modifier.size(15.dp),
                    )
                    Spacer(Modifier.width(5.dp))
                    Text(stringResource(R.string.btn_start), style = MaterialTheme.typography.labelLarge)
                }
            }
        }
    }
}

// =========================================================================
// Fullscreen Preview Inspect Dialog
// =========================================================================
@Composable
private fun FullscreenPreviewDialog(
    title: String,
    beforeBitmap: ImageBitmap?,
    afterBitmap: ImageBitmap?,
    lutLabel: String?,
    wipeFraction: Float,
    onWipeChange: (Float) -> Unit,
    onDismiss: () -> Unit,
) {
    val cs = MaterialTheme.colorScheme
    val ext = DarkroomTheme.colors
    Dialog(
        onDismissRequest = onDismiss,
        properties = DialogProperties(usePlatformDefaultWidth = false),
    ) {
        Surface(
            modifier = Modifier
                .fillMaxWidth()
                .padding(16.dp),
            shape = RoundedCornerShape(18.dp),
            color = cs.surface,
            border = BorderStroke(1.dp, ext.borderStrong),
        ) {
            Column(
                modifier = Modifier.padding(14.dp),
                verticalArrangement = Arrangement.spacedBy(10.dp),
            ) {
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.SpaceBetween,
                ) {
                    Text(
                        text = title,
                        style = MonoSpecStyle.copy(fontWeight = FontWeight.SemiBold),
                        color = cs.onSurface,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                        modifier = Modifier.weight(1f),
                    )
                    IconButton(onClick = onDismiss, modifier = Modifier.size(32.dp)) {
                        Icon(
                            painter = painterResource(R.drawable.ic_close),
                            contentDescription = stringResource(R.string.licenses_close),
                            tint = cs.onSurfaceVariant,
                            modifier = Modifier.size(16.dp),
                        )
                    }
                }
                Box(
                    modifier = Modifier
                        .fillMaxWidth()
                        .aspectRatio(16f / 9f)
                        .clip(RoundedCornerShape(12.dp))
                        .background(ext.monitorCanvas)
                        .border(1.dp, ext.hairline, RoundedCornerShape(12.dp)),
                ) {
                    SplitWipePreviewViewport(
                        beforeBitmap = beforeBitmap,
                        afterBitmap = afterBitmap,
                        holdingBefore = false,
                        loadingPreview = false,
                        wipeFraction = wipeFraction,
                        onWipeChange = onWipeChange,
                        modifier = Modifier.fillMaxSize(),
                    )
                }
                Text(
                    text = lutLabel ?: stringResource(R.string.lut_preview_before),
                    style = MonoSpecStyle,
                    color = cs.onSurfaceVariant,
                )
            }
        }
    }
}

/** 当前格式/档位的数值说明:PRORES = 母版质量;VP9 = CQ;H.264/H.265 = CRF。 */
@Composable
private fun qualityDescription(format: OutFormat, tier: QualityTier): String {
    val spec = FormatCatalog.spec(format)
    val lowerIsBetter = stringResource(R.string.quality_lower_is_better)
    return when (format) {
        OutFormat.PRORES ->
            stringResource(R.string.quality_desc_prores)
        OutFormat.VP9 -> {
            val cq = when (tier) {
                QualityTier.HIGH -> spec.vp9CqHigh
                QualityTier.MEDIUM -> spec.vp9CqMedium
                QualityTier.LOW -> spec.vp9CqLow
            }
            stringResource(R.string.quality_desc_vp9, cq, lowerIsBetter)
        }
        else -> {
            val crf = when (tier) {
                QualityTier.HIGH -> spec.crfHigh
                QualityTier.MEDIUM -> spec.crfMedium
                QualityTier.LOW -> spec.crfLow
            }
            stringResource(R.string.quality_desc_crf, crf, lowerIsBetter)
        }
    }
}

private fun ByteArray?.decodeToImage(): ImageBitmap? =
    this?.let { bytes ->
        BitmapFactory.decodeByteArray(bytes, 0, bytes.size)?.asImageBitmap()
    }

private const val BIG_RES_EDGE = 4096

private object NotificationPermissionGate {
    @Volatile
    var asked: Boolean = false
}

private const val PREVIEW_DEBOUNCE_MS = 250L

private fun zipEstimateMinutes(frames: Long, w: Int, h: Int, quality: DngQuality): Long {
    if (frames <= 0) return 0L
    val area = (w.toDouble() * h) / (1920.0 * 1080.0)
    val perFrame = when (quality) {
        DngQuality.FAST -> 0.08
        DngQuality.BALANCED -> 0.15
        DngQuality.FINE -> 0.6
    }
    val seconds = frames * perFrame * area.coerceAtLeast(0.1)
    return maxOf(1L, Math.round(seconds / 60.0))
}
