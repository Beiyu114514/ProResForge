// StudioScreen.kt — Darkroom 实时 60fps 剪辑与调色工作台:
// - 顶部紧凑素材切换条(与转码页共享多选素材,带 RAW/已调色角标);
// - 上区 16:9 GLES 3.0 实时监视器(OES 60fps + RAW/ProRes RGBA16F):
//   支持按住对比原片、A/B 拖动分屏、过曝斑马纹、交互式三分线裁切框、实时示波器浮层(直方图/亮度波形/RGB Parade);
// - 中区播控 + 胶片缩略图裁剪时间线(逐帧步进 ±1F / 拖动入出点手柄 / 实时寻帧);
// - 下区专业暗房工具面板(RAW 线性显影 / 光影 / 色彩 / LUT 与预设与 .cube 导出 / 剪辑与变速 / 构图 / 音频)。
package com.proresforge.app.ui

import android.graphics.Bitmap
import android.graphics.SurfaceTexture
import android.net.Uri
import android.view.TextureView
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.Canvas
import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.gestures.detectDragGestures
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
import androidx.compose.foundation.lazy.LazyRow
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Slider
import androidx.compose.material3.SliderDefaults
import androidx.compose.material3.SnackbarDuration
import androidx.compose.material3.SnackbarHost
import androidx.compose.material3.SnackbarHostState
import androidx.compose.material3.Surface
import androidx.compose.material3.Switch
import androidx.compose.material3.SwitchDefaults
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.Size
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.Path
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.graphics.drawscope.Stroke
import androidx.compose.ui.hapticfeedback.HapticFeedbackType
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.layout.onSizeChanged
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalHapticFeedback
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.IntOffset
import androidx.compose.ui.unit.dp
import androidx.compose.ui.viewinterop.AndroidView
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import com.proresforge.app.R
import com.proresforge.app.data.AspectPreset
import com.proresforge.app.data.CropRect
import com.proresforge.app.data.CubeExportSpace
import com.proresforge.app.data.CurvePoint
import com.proresforge.app.data.DngColorMode
import com.proresforge.app.data.DngMap
import com.proresforge.app.data.DngQuality
import com.proresforge.app.data.GradePreset
import com.proresforge.app.data.LutMatchStatus
import com.proresforge.app.data.PresetLutStatus
import com.proresforge.app.data.RecipePasteMask
import com.proresforge.app.data.RecipeSidecar
import com.proresforge.app.data.SpeedMode
import com.proresforge.app.data.ToneCurve
import com.proresforge.app.data.ToneCurves
import com.proresforge.app.data.WheelValue
import com.proresforge.app.studio.AudioWaveformExtractor
import com.proresforge.app.studio.ScopeCalculator
import com.proresforge.app.studio.ScopeData
import com.proresforge.app.studio.ScopeMode
import com.proresforge.app.ui.theme.DarkroomTheme
import com.proresforge.app.ui.theme.MonoSpecStyle
import java.util.Locale
import kotlin.math.abs
import kotlin.math.hypot
import kotlin.math.min
import kotlin.math.roundToInt
import kotlin.math.roundToLong

@Composable
fun StudioScreen(
    homeVm: HomeViewModel,
    studioVm: StudioViewModel,
    showExportCubeDialog: Boolean,
    onDismissExportCubeDialog: () -> Unit,
    onRequestExportCubeDialog: () -> Unit,
    modifier: Modifier = Modifier,
) {
    val homeState by homeVm.state.collectAsStateWithLifecycle()
    val state by studioVm.state.collectAsStateWithLifecycle()
    val presets by studioVm.presets.collectAsStateWithLifecycle()
    val cs = MaterialTheme.colorScheme
    val ext = DarkroomTheme.colors
    val snackbarHostState = remember { SnackbarHostState() }

    val pickFiles = rememberLauncherForActivityResult(
        ActivityResultContracts.OpenMultipleDocuments(),
    ) { uris ->
        if (uris.isNotEmpty()) homeVm.onFilesPicked(uris)
    }
    val pickLut = rememberLauncherForActivityResult(
        ActivityResultContracts.OpenDocument(),
    ) { uri ->
        uri?.let(homeVm::onLutPicked)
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

    // 离开剪辑 Tab 时自动暂停实时播放与音频输出
    DisposableEffect(Unit) {
        studioVm.bindRecipeSink(homeVm::updateEditRecipe)
        onDispose { studioVm.pausePlayback() }
    }

    val inspected = homeState.inspectedFile
    val externalRecipe = homeState.recipeFor(inspected?.uri)
    LaunchedEffect(
        inspected?.uri,
        inspected?.facts,
        externalRecipe,
        homeState.dngQuality,
        homeState.dngColor,
        homeState.dngMap,
        homeState.mcrawLensShading,
        homeState.lut?.path,
        homeState.lutIntensity,
        homeState.fps,
    ) {
        studioVm.syncExternalState(
            picked = inspected,
            externalRecipe = externalRecipe,
            dngQuality = homeState.dngQuality,
            dngColor = homeState.dngColor,
            dngMap = homeState.dngMap,
            lensShading = homeState.mcrawLensShading,
            lut = homeState.lut,
            lutIntensity = homeState.lutIntensity,
            dngFallbackFps = homeState.fps.fps?.toDouble() ?: 25.0,
        )
    }

    LaunchedEffect(state.toastSeq) {
        val msg = state.toastMessage ?: return@LaunchedEffect
        studioVm.consumeToast()
        snackbarHostState.showSnackbar(msg, duration = SnackbarDuration.Short)
    }

    var showSavePresetDialog by remember { mutableStateOf(false) }
    var showPasteRecipeDialog by remember { mutableStateOf(false) }

    // Pending export .cube / sidecar config captured right before launching SAF picker
    var pendingCubeTitle by rememberSaveable { mutableStateOf("ProResForge_Look") }
    var pendingCubeGrid by rememberSaveable { mutableIntStateOf(33) }
    var pendingCubeSpaceOrd by rememberSaveable { mutableIntStateOf(CubeExportSpace.APPLE_LOG.ordinal) }
    var pendingCubeMergeBase by rememberSaveable { mutableStateOf(true) }
    var pendingIncludeSidecar by rememberSaveable { mutableStateOf(true) }

    val createCubeLauncher = rememberLauncherForActivityResult(
        ActivityResultContracts.CreateDocument("application/octet-stream"),
    ) { outUri ->
        if (outUri != null) {
            val space = CubeExportSpace.entries.getOrElse(pendingCubeSpaceOrd) { CubeExportSpace.APPLE_LOG }
            studioVm.exportCubeLut(
                outUri = outUri,
                title = pendingCubeTitle,
                gridSize = pendingCubeGrid,
                space = space,
                mergeBaseLut = pendingCubeMergeBase && homeState.lut != null,
                baseLutPath = homeState.lut?.path,
                lutIntensity = homeState.lutIntensity,
            )
        }
    }

    val pickSidecarDirLauncher = rememberLauncherForActivityResult(
        ActivityResultContracts.OpenDocumentTree(),
    ) { treeUri ->
        if (treeUri != null) {
            val space = CubeExportSpace.entries.getOrElse(pendingCubeSpaceOrd) { CubeExportSpace.APPLE_LOG }
            studioVm.exportRecipeSidecarPair(
                outputDir = homeVm.sharedOutputDir,
                targetTreeUri = treeUri,
                title = pendingCubeTitle,
                gridSize = pendingCubeGrid,
                space = space,
                mergeBaseLut = pendingCubeMergeBase && homeState.lut != null,
                lut = homeState.lut,
                lutIntensity = homeState.lutIntensity,
            )
        }
    }

    val exportRecipeJsonLauncher = rememberLauncherForActivityResult(
        ActivityResultContracts.CreateDocument("application/json"),
    ) { outUri ->
        if (outUri != null) {
            studioVm.exportRecipeJsonOnly(
                outUri = outUri,
                title = pendingCubeTitle,
                lut = homeState.lut,
                lutIntensity = homeState.lutIntensity,
            )
        }
    }

    val importRecipeJsonLauncher = rememberLauncherForActivityResult(
        ActivityResultContracts.OpenDocument(),
    ) { uri ->
        if (uri != null) {
            studioVm.importRecipeJson(uri, homeState.lut?.path)
        }
    }

    Box(modifier.fillMaxSize()) {
        if (homeState.files.isEmpty()) {
            EmptyStateView(
                iconRes = R.drawable.ic_nav_edit,
                title = stringResource(R.string.studio_empty_title),
                description = stringResource(R.string.studio_empty_desc),
                actionLabel = stringResource(R.string.pick_files),
                onAction = launchFilePicker,
                modifier = Modifier.align(Alignment.Center),
            )
        } else {
            Column(
                modifier = Modifier.fillMaxSize(),
            ) {
                // 1. 顶部素材切换条
                StudioClipSwitcherBar(
                    files = homeState.files,
                    inspectedUri = inspected?.uri,
                    editRecipes = homeState.editRecipes,
                    onPickFiles = launchFilePicker,
                    onSelect = homeVm::selectInspectedFile,
                )

                // 2. 16:9 GLES 3.0 实时监视器（含 A/B 分屏、按住看原片、裁切框、实时示波器）
                StudioGlMonitorViewport(
                    state = state,
                    studioVm = studioVm,
                )

                // 3. 播控 + 胶片缩略图裁剪时间线
                FilmstripTrimTimeline(
                    state = state,
                    onTogglePlay = studioVm::togglePlayPause,
                    onStepFrames = studioVm::stepFrames,
                    onScrubTo = { us -> studioVm.seekToUs(us, upgradeHiRes = false) },
                    onScrubFinished = { us -> studioVm.seekToUs(us, upgradeHiRes = true) },
                    onTrimChange = { startUs, endUs ->
                        studioVm.beginSliderDrag()
                        studioVm.previewClip { it.copy(trimStartUs = startUs, trimEndUs = endUs) }
                    },
                    onTrimCommit = studioVm::commitSliderDrag,
                    onFadeChange = { fiMs, foMs ->
                        studioVm.beginSliderDrag()
                        studioVm.previewClip { it.copy(fadeInMs = fiMs, fadeOutMs = foMs) }
                    },
                    onFadeCommit = studioVm::commitSliderDrag,
                )

                HorizontalDivider(thickness = 1.dp, color = ext.hairline)

                // 4. 工具分类条
                StudioToolTabStrip(
                    isRawSource = state.isRawSource,
                    activeTab = state.activeTab,
                    onSelectTab = studioVm::setToolTab,
                )

                HorizontalDivider(thickness = 1.dp, color = ext.hairline)

                // 5. 当前工具控制面板（可滚动）
                Column(
                    modifier = Modifier
                        .weight(1f)
                        .fillMaxWidth()
                        .verticalScroll(rememberScrollState())
                        .padding(horizontal = 16.dp, vertical = 12.dp),
                    verticalArrangement = Arrangement.spacedBy(12.dp),
                ) {
                    when (state.activeTab) {
                        StudioToolTab.RAW -> RawDevelopPanel(
                            state = state,
                            homeState = homeState,
                            studioVm = studioVm,
                            homeVm = homeVm,
                        )

                        StudioToolTab.TONE -> TonePanel(
                            state = state,
                            studioVm = studioVm,
                        )

                        StudioToolTab.COLOR -> ColorPanel(
                            state = state,
                            studioVm = studioVm,
                        )

                        StudioToolTab.WHEELS -> WheelsPanel(
                            state = state,
                            studioVm = studioVm,
                        )

                        StudioToolTab.CURVES -> CurvesPanel(
                            state = state,
                            studioVm = studioVm,
                        )

                        StudioToolTab.LUT -> LutAndPresetsPanel(
                            homeState = homeState,
                            presets = presets,
                            isExportingCube = state.isExportingCube,
                            isExportingSidecar = state.isExportingSidecar,
                            onPickLut = launchLutPicker,
                            onClearLut = homeVm::clearLut,
                            onLutIntensityChange = homeVm::setLutIntensity,
                            onApplyPreset = { preset ->
                                studioVm.applyPreset(preset, homeVm::restoreLutForPreset)
                            },
                            onDeletePreset = { preset ->
                                studioVm.deleteUserPreset(preset, homeVm::pruneUnusedLuts)
                            },
                            onRequestSavePreset = { showSavePresetDialog = true },
                            onRequestExportCube = {
                                pendingCubeSpaceOrd = if (state.isRawSource && homeState.dngMap == DngMap.APPLE_LOG) {
                                    CubeExportSpace.APPLE_LOG.ordinal
                                } else {
                                    CubeExportSpace.SRGB_GAMMA.ordinal
                                }
                                onRequestExportCubeDialog()
                            },
                            onRequestImportRecipe = {
                                importRecipeJsonLauncher.launch(arrayOf("application/json", "text/plain", "*/*"))
                            },
                            onRequestExportRecipeJson = {
                                val safeFile = pendingCubeTitle.trim().ifEmpty { "ProResForge_Look" }
                                    .replace(Regex("[^A-Za-z0-9._-]"), "_")
                                exportRecipeJsonLauncher.launch("$safeFile.${RecipeSidecar.FILE_EXT}")
                            },
                        )

                        StudioToolTab.TRIM -> TrimAndSpeedPanel(
                            state = state,
                            studioVm = studioVm,
                        )

                        StudioToolTab.CROP -> FramingPanel(
                            state = state,
                            studioVm = studioVm,
                        )

                        StudioToolTab.AUDIO -> AudioPanel(
                            state = state,
                            studioVm = studioVm,
                        )
                    }

                    // 跨片段复制/粘贴属性 & 批量同步调色到全部素材
                    if (state.activeUri != null) {
                        HorizontalDivider(thickness = 1.dp, color = ext.hairline)
                        Row(
                            modifier = Modifier.fillMaxWidth(),
                            horizontalArrangement = Arrangement.spacedBy(8.dp),
                        ) {
                            Surface(
                                onClick = studioVm::copyActiveRecipe,
                                shape = RoundedCornerShape(10.dp),
                                color = cs.surfaceVariant,
                                border = BorderStroke(1.dp, ext.hairline),
                                modifier = Modifier.weight(1f),
                            ) {
                                Row(
                                    modifier = Modifier.padding(horizontal = 10.dp, vertical = 9.dp),
                                    verticalAlignment = Alignment.CenterVertically,
                                    horizontalArrangement = Arrangement.Center,
                                ) {
                                    Icon(
                                        painter = painterResource(R.drawable.ic_doc),
                                        contentDescription = null,
                                        tint = cs.primary,
                                        modifier = Modifier.size(14.dp),
                                    )
                                    Spacer(Modifier.width(5.dp))
                                    Text(
                                        text = stringResource(R.string.studio_recipe_copy),
                                        style = MaterialTheme.typography.labelLarge,
                                        color = cs.onSurface,
                                    )
                                }
                            }
                            val canPaste = state.clipboardRecipe != null
                            Surface(
                                onClick = { if (canPaste) showPasteRecipeDialog = true },
                                enabled = canPaste,
                                shape = RoundedCornerShape(10.dp),
                                color = if (canPaste) ext.primarySoft else cs.surface,
                                border = BorderStroke(1.dp, if (canPaste) ext.primaryBorder else ext.hairline),
                                modifier = Modifier.weight(1f),
                            ) {
                                Row(
                                    modifier = Modifier.padding(horizontal = 10.dp, vertical = 9.dp),
                                    verticalAlignment = Alignment.CenterVertically,
                                    horizontalArrangement = Arrangement.Center,
                                ) {
                                    Icon(
                                        painter = painterResource(R.drawable.ic_reuse),
                                        contentDescription = null,
                                        tint = if (canPaste) cs.primary else ext.textMuted,
                                        modifier = Modifier.size(14.dp),
                                    )
                                    Spacer(Modifier.width(5.dp))
                                    Text(
                                        text = stringResource(R.string.studio_recipe_paste),
                                        style = MaterialTheme.typography.labelLarge,
                                        color = if (canPaste) cs.onSurface else ext.textMuted,
                                    )
                                }
                            }
                        }
                    }

                    if (homeState.files.size > 1 && state.activeUri != null) {
                        Surface(
                            onClick = { homeVm.syncLookAndFramingToAll(state.activeUri!!) },
                            shape = RoundedCornerShape(10.dp),
                            color = cs.surfaceVariant,
                            border = BorderStroke(1.dp, ext.hairline),
                            modifier = Modifier.fillMaxWidth(),
                        ) {
                            Row(
                                modifier = Modifier.padding(horizontal = 12.dp, vertical = 10.dp),
                                verticalAlignment = Alignment.CenterVertically,
                                horizontalArrangement = Arrangement.Center,
                            ) {
                                Icon(
                                    painter = painterResource(R.drawable.ic_reuse),
                                    contentDescription = null,
                                    tint = cs.primary,
                                    modifier = Modifier.size(15.dp),
                                )
                                Spacer(Modifier.width(6.dp))
                                Text(
                                    text = stringResource(R.string.studio_sync_batch, homeState.files.size),
                                    style = MaterialTheme.typography.labelLarge,
                                    color = cs.onSurface,
                                )
                            }
                        }
                    }

                    Spacer(Modifier.height(12.dp))
                }
            }
        }

        SnackbarHost(
            hostState = snackbarHostState,
            modifier = Modifier
                .align(Alignment.BottomCenter)
                .padding(horizontal = 14.dp, vertical = 10.dp),
        )
    }

    if (showSavePresetDialog) {
        SavePresetDialog(
            onConfirm = { name ->
                showSavePresetDialog = false
                studioVm.saveUserPreset(
                    name = name,
                    lutName = homeState.lut?.title,
                    lutPath = homeState.lut?.path,
                    lutIntensity = homeState.lutIntensity,
                )
            },
            onDismiss = { showSavePresetDialog = false },
        )
    }

    if (showExportCubeDialog) {
        ExportCubeLutDialog(
            initialTitle = pendingCubeTitle,
            initialGrid = pendingCubeGrid,
            initialSpace = CubeExportSpace.entries.getOrElse(pendingCubeSpaceOrd) { CubeExportSpace.APPLE_LOG },
            activeLutName = homeState.lut?.title,
            initialMergeBase = pendingCubeMergeBase,
            initialIncludeSidecar = pendingIncludeSidecar,
            outputDirName = homeState.outputDirName,
            onConfirm = { title, grid, space, mergeBase, includeSidecar ->
                onDismissExportCubeDialog()
                val safeTitle = title.trim().ifEmpty { "ProResForge_Look" }
                pendingCubeTitle = safeTitle
                pendingCubeGrid = grid
                pendingCubeSpaceOrd = space.ordinal
                pendingCubeMergeBase = mergeBase
                pendingIncludeSidecar = includeSidecar
                if (includeSidecar) {
                    if (homeState.outputDirName != null) {
                        studioVm.exportRecipeSidecarPair(
                            outputDir = homeVm.sharedOutputDir,
                            targetTreeUri = null,
                            title = safeTitle,
                            gridSize = grid,
                            space = space,
                            mergeBaseLut = mergeBase && homeState.lut != null,
                            lut = homeState.lut,
                            lutIntensity = homeState.lutIntensity,
                        )
                    } else {
                        pickSidecarDirLauncher.launch(homeVm.initialTreeUri())
                    }
                } else {
                    val safeFile = safeTitle.replace(Regex("[^A-Za-z0-9._-]"), "_")
                    createCubeLauncher.launch("$safeFile.cube")
                }
            },
            onDismiss = onDismissExportCubeDialog,
        )
    }

    if (showPasteRecipeDialog && state.clipboardRecipe != null) {
        PasteRecipeDialog(
            sourceName = state.clipboardSourceName,
            onConfirm = { mask ->
                showPasteRecipeDialog = false
                studioVm.pasteClipboardRecipe(mask)
            },
            onDismiss = { showPasteRecipeDialog = false },
        )
    }

    val importedSidecar = state.pendingImportedSidecar
    if (importedSidecar != null) {
        ImportRecipeSidecarDialog(
            sidecar = importedSidecar,
            lutMatch = state.pendingImportedLutMatch,
            batchCount = homeState.files.size,
            onApplyCurrent = { mask ->
                studioVm.applyImportedSidecarToCurrent(mask)
            },
            onApplyAll = { mask ->
                homeVm.applyRecipeToAll(importedSidecar.recipe, mask)
                studioVm.dismissImportedSidecar()
            },
            onSavePreset = {
                studioVm.saveImportedSidecarAsPreset(importedSidecar.name)
            },
            onDismiss = studioVm::dismissImportedSidecar,
        )
    }
}

// =========================================================================
// 1. Top Clip Switcher Strip
// =========================================================================
@Composable
private fun StudioClipSwitcherBar(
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
@Composable
private fun StudioGlMonitorViewport(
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
private fun StudioHudPill(text: String, active: Boolean) {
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
private fun StudioHudChip(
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
private fun FalseColorLegendBar(modifier: Modifier = Modifier) {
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
private fun ScopeOverlayCard(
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
private enum class CropDragHandle { NONE, MOVE, TL, TR, BL, BR }

@Composable
private fun InteractiveCropOverlay(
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
private enum class TimelineDragTarget { PLAYHEAD, TRIM_IN, TRIM_OUT }

@Composable
private fun FilmstripTrimTimeline(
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

private enum class FadeDragHandle { NONE, FADE_IN, FADE_OUT }

@Composable
private fun AudioWaveformFadeBar(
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
@Composable
private fun StudioToolTabStrip(
    isRawSource: Boolean,
    activeTab: StudioToolTab,
    onSelectTab: (StudioToolTab) -> Unit,
) {
    val cs = MaterialTheme.colorScheme
    val ext = DarkroomTheme.colors
    val tabs = remember(isRawSource) {
        buildList {
            if (isRawSource) add(StudioToolTab.RAW)
            add(StudioToolTab.TONE)
            add(StudioToolTab.COLOR)
            add(StudioToolTab.WHEELS)
            add(StudioToolTab.CURVES)
            add(StudioToolTab.LUT)
            add(StudioToolTab.TRIM)
            add(StudioToolTab.CROP)
            add(StudioToolTab.AUDIO)
        }
    }

    LazyRow(
        modifier = Modifier
            .fillMaxWidth()
            .background(cs.background)
            .padding(horizontal = 12.dp, vertical = 8.dp),
        horizontalArrangement = Arrangement.spacedBy(6.dp),
    ) {
        items(tabs, key = { it.name }) { tab ->
            val selected = tab == activeTab
            val labelRes = when (tab) {
                StudioToolTab.RAW -> R.string.studio_tab_raw
                StudioToolTab.TONE -> R.string.studio_tab_tone
                StudioToolTab.COLOR -> R.string.studio_tab_color
                StudioToolTab.WHEELS -> R.string.studio_tab_wheels
                StudioToolTab.CURVES -> R.string.studio_tab_curves
                StudioToolTab.LUT -> R.string.studio_tab_lut
                StudioToolTab.TRIM -> R.string.studio_tab_trim
                StudioToolTab.CROP -> R.string.studio_tab_crop
                StudioToolTab.AUDIO -> R.string.studio_tab_audio
            }
            Box(
                modifier = Modifier
                    .clip(RoundedCornerShape(9.dp))
                    .background(if (selected) ext.primarySoft else cs.surface)
                    .border(
                        1.dp,
                        if (selected) ext.primaryBorder else ext.hairline,
                        RoundedCornerShape(9.dp),
                    )
                    .clickable { onSelectTab(tab) }
                    .padding(horizontal = 12.dp, vertical = 7.dp),
            ) {
                Text(
                    text = stringResource(labelRes),
                    style = MaterialTheme.typography.labelLarge,
                    color = if (selected) cs.primary else cs.onSurfaceVariant,
                )
            }
        }
    }
}

// =========================================================================
// 5. Tool Panels
// =========================================================================
@Composable
private fun RawDevelopPanel(
    state: StudioUiState,
    homeState: HomeViewModel.HomeUiState,
    studioVm: StudioViewModel,
    homeVm: HomeViewModel,
) {
    val g = state.recipe.grade
    InlineAlertBanner(
        message = stringResource(R.string.studio_raw_linear_hint),
        tone = BadgeTone.INFO,
        iconRes = R.drawable.ic_raw_dng,
    )

    StudioGradeSlider(
        label = stringResource(R.string.studio_grade_exposure),
        value = g.exposureEv,
        defaultValue = 0f,
        valueRange = -4f..4f,
        valueText = String.format(Locale.US, "%+.2f EV", g.exposureEv),
        onDragStart = studioVm::beginSliderDrag,
        onValueChange = { v -> studioVm.previewGrade { it.copy(exposureEv = v) } },
        onDragFinish = studioVm::commitSliderDrag,
        onReset = { studioVm.commitGrade { it.copy(exposureEv = 0f) } },
    )
    StudioGradeSlider(
        label = stringResource(R.string.studio_grade_temp),
        value = g.temperature,
        defaultValue = 0f,
        valueRange = -100f..100f,
        valueText = String.format(Locale.US, "%+.0f", g.temperature),
        onDragStart = studioVm::beginSliderDrag,
        onValueChange = { v -> studioVm.previewGrade { it.copy(temperature = v) } },
        onDragFinish = studioVm::commitSliderDrag,
        onReset = { studioVm.commitGrade { it.copy(temperature = 0f) } },
    )
    StudioGradeSlider(
        label = stringResource(R.string.studio_grade_tint),
        value = g.tint,
        defaultValue = 0f,
        valueRange = -100f..100f,
        valueText = String.format(Locale.US, "%+.0f", g.tint),
        onDragStart = studioVm::beginSliderDrag,
        onValueChange = { v -> studioVm.previewGrade { it.copy(tint = v) } },
        onDragFinish = studioVm::commitSliderDrag,
        onReset = { studioVm.commitGrade { it.copy(tint = 0f) } },
    )

    // Color mapping (Linear / Apple Log)
    StudioSectionLabel(stringResource(R.string.dngmap_title))
    DarkroomSegmentedBar(
        options = listOf(
            stringResource(R.string.dngmap_none),
            stringResource(R.string.dngmap_applelog),
        ),
        selectedIndex = homeState.dngMap.ordinal,
        onSelect = { homeVm.setDngMap(DngMap.entries[it]) },
    )

    // Demosaic quality
    StudioSectionLabel(stringResource(R.string.dng_quality_title))
    DarkroomSegmentedBar(
        options = listOf(
            stringResource(R.string.dngq_fast),
            stringResource(R.string.dngq_balanced),
            stringResource(R.string.dngq_fine),
        ),
        selectedIndex = homeState.dngQuality.ordinal,
        onSelect = { homeVm.setDngQuality(DngQuality.entries[it]) },
    )

    // Base WB mode
    StudioSectionLabel(stringResource(R.string.dng_color_title))
    DarkroomSegmentedBar(
        options = listOf(
            stringResource(R.string.dngcolor_camera),
            stringResource(R.string.dngcolor_auto),
            stringResource(R.string.dngcolor_d65),
        ),
        selectedIndex = homeState.dngColor.ordinal,
        onSelect = { homeVm.setDngColor(DngColorMode.entries[it]) },
    )

    if (state.facts?.isMcraw == true) {
        StudioSwitchRow(
            title = stringResource(R.string.mcraw_lens_shading_title),
            subtitle = stringResource(R.string.mcraw_lens_shading_sub),
            checked = homeState.mcrawLensShading,
            onCheckedChange = homeVm::setMcrawLensShading,
        )
    }
}

@Composable
private fun TonePanel(
    state: StudioUiState,
    studioVm: StudioViewModel,
) {
    val g = state.recipe.grade
    val cs = MaterialTheme.colorScheme
    Row(
        modifier = Modifier.fillMaxWidth(),
        horizontalArrangement = Arrangement.SpaceBetween,
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Text(
            text = stringResource(R.string.studio_slider_reset_hint),
            style = MaterialTheme.typography.labelSmall,
            color = DarkroomTheme.colors.textMuted,
        )
        if (!g.isIdentity) {
            TextButton(
                onClick = studioVm::resetGrade,
                contentPadding = PaddingValues(horizontal = 8.dp, vertical = 2.dp),
            ) {
                Text(stringResource(R.string.studio_reset_grade), color = cs.primary, style = MaterialTheme.typography.labelMedium)
            }
        }
    }

    StudioGradeSlider(
        label = stringResource(R.string.studio_grade_exposure),
        value = g.exposureEv,
        defaultValue = 0f,
        valueRange = -4f..4f,
        valueText = String.format(Locale.US, "%+.2f EV", g.exposureEv),
        onDragStart = studioVm::beginSliderDrag,
        onValueChange = { v -> studioVm.previewGrade { it.copy(exposureEv = v) } },
        onDragFinish = studioVm::commitSliderDrag,
        onReset = { studioVm.commitGrade { it.copy(exposureEv = 0f) } },
    )
    StudioGradeSlider(
        label = stringResource(R.string.studio_grade_contrast),
        value = g.contrast,
        defaultValue = 0f,
        valueRange = -100f..100f,
        valueText = String.format(Locale.US, "%+.0f", g.contrast),
        onDragStart = studioVm::beginSliderDrag,
        onValueChange = { v -> studioVm.previewGrade { it.copy(contrast = v) } },
        onDragFinish = studioVm::commitSliderDrag,
        onReset = { studioVm.commitGrade { it.copy(contrast = 0f) } },
    )
    StudioGradeSlider(
        label = stringResource(R.string.studio_grade_pivot),
        value = g.pivot,
        defaultValue = 0.435f,
        valueRange = 0.10f..0.90f,
        valueText = String.format(Locale.US, "%.3f", g.pivot),
        onDragStart = studioVm::beginSliderDrag,
        onValueChange = { v -> studioVm.previewGrade { it.copy(pivot = v) } },
        onDragFinish = studioVm::commitSliderDrag,
        onReset = { studioVm.commitGrade { it.copy(pivot = 0.435f) } },
    )
    StudioGradeSlider(
        label = stringResource(R.string.studio_grade_highlights),
        value = g.highlights,
        defaultValue = 0f,
        valueRange = -100f..100f,
        valueText = String.format(Locale.US, "%+.0f", g.highlights),
        onDragStart = studioVm::beginSliderDrag,
        onValueChange = { v -> studioVm.previewGrade { it.copy(highlights = v) } },
        onDragFinish = studioVm::commitSliderDrag,
        onReset = { studioVm.commitGrade { it.copy(highlights = 0f) } },
    )
    StudioGradeSlider(
        label = stringResource(R.string.studio_grade_shadows),
        value = g.shadows,
        defaultValue = 0f,
        valueRange = -100f..100f,
        valueText = String.format(Locale.US, "%+.0f", g.shadows),
        onDragStart = studioVm::beginSliderDrag,
        onValueChange = { v -> studioVm.previewGrade { it.copy(shadows = v) } },
        onDragFinish = studioVm::commitSliderDrag,
        onReset = { studioVm.commitGrade { it.copy(shadows = 0f) } },
    )
    StudioGradeSlider(
        label = stringResource(R.string.studio_grade_whites),
        value = g.whites,
        defaultValue = 0f,
        valueRange = -100f..100f,
        valueText = String.format(Locale.US, "%+.0f", g.whites),
        onDragStart = studioVm::beginSliderDrag,
        onValueChange = { v -> studioVm.previewGrade { it.copy(whites = v) } },
        onDragFinish = studioVm::commitSliderDrag,
        onReset = { studioVm.commitGrade { it.copy(whites = 0f) } },
    )
    StudioGradeSlider(
        label = stringResource(R.string.studio_grade_blacks),
        value = g.blacks,
        defaultValue = 0f,
        valueRange = -100f..100f,
        valueText = String.format(Locale.US, "%+.0f", g.blacks),
        onDragStart = studioVm::beginSliderDrag,
        onValueChange = { v -> studioVm.previewGrade { it.copy(blacks = v) } },
        onDragFinish = studioVm::commitSliderDrag,
        onReset = { studioVm.commitGrade { it.copy(blacks = 0f) } },
    )
}

@Composable
private fun ColorPanel(
    state: StudioUiState,
    studioVm: StudioViewModel,
) {
    val g = state.recipe.grade
    StudioGradeSlider(
        label = stringResource(R.string.studio_grade_temp),
        value = g.temperature,
        defaultValue = 0f,
        valueRange = -100f..100f,
        valueText = String.format(Locale.US, "%+.0f", g.temperature),
        onDragStart = studioVm::beginSliderDrag,
        onValueChange = { v -> studioVm.previewGrade { it.copy(temperature = v) } },
        onDragFinish = studioVm::commitSliderDrag,
        onReset = { studioVm.commitGrade { it.copy(temperature = 0f) } },
    )
    StudioGradeSlider(
        label = stringResource(R.string.studio_grade_tint),
        value = g.tint,
        defaultValue = 0f,
        valueRange = -100f..100f,
        valueText = String.format(Locale.US, "%+.0f", g.tint),
        onDragStart = studioVm::beginSliderDrag,
        onValueChange = { v -> studioVm.previewGrade { it.copy(tint = v) } },
        onDragFinish = studioVm::commitSliderDrag,
        onReset = { studioVm.commitGrade { it.copy(tint = 0f) } },
    )
    StudioGradeSlider(
        label = stringResource(R.string.studio_grade_saturation),
        value = g.saturation,
        defaultValue = 0f,
        valueRange = -100f..100f,
        valueText = String.format(Locale.US, "%+.0f", g.saturation),
        onDragStart = studioVm::beginSliderDrag,
        onValueChange = { v -> studioVm.previewGrade { it.copy(saturation = v) } },
        onDragFinish = studioVm::commitSliderDrag,
        onReset = { studioVm.commitGrade { it.copy(saturation = 0f) } },
    )
    StudioGradeSlider(
        label = stringResource(R.string.studio_grade_vibrance),
        value = g.vibrance,
        defaultValue = 0f,
        valueRange = -100f..100f,
        valueText = String.format(Locale.US, "%+.0f", g.vibrance),
        onDragStart = studioVm::beginSliderDrag,
        onValueChange = { v -> studioVm.previewGrade { it.copy(vibrance = v) } },
        onDragFinish = studioVm::commitSliderDrag,
        onReset = { studioVm.commitGrade { it.copy(vibrance = 0f) } },
    )
    if (state.facts?.isHdr == true && !state.isRawSource) {
        HorizontalDivider(thickness = 1.dp, color = DarkroomTheme.colors.hairline)
        StudioSwitchRow(
            title = stringResource(R.string.studio_tonemap_hable_title),
            subtitle = stringResource(R.string.studio_tonemap_hable_desc),
            checked = state.recipe.clip.tonemapHable,
            onCheckedChange = { enabled -> studioVm.commitClip { it.copy(tonemapHable = enabled) } },
        )
    }
    HorizontalDivider(thickness = 1.dp, color = DarkroomTheme.colors.hairline)
    StudioSectionLabel(stringResource(R.string.studio_fx_section))
    val clip = state.recipe.clip
    StudioGradeSlider(
        label = stringResource(R.string.studio_fx_vignette),
        value = clip.fxVignette,
        defaultValue = 0f,
        valueRange = -1f..1f,
        valueText = String.format(Locale.US, "%+.0f%%", clip.fxVignette * 100f),
        onDragStart = studioVm::beginSliderDrag,
        onValueChange = { v -> studioVm.previewClip { it.copy(fxVignette = v) } },
        onDragFinish = studioVm::commitSliderDrag,
        onReset = { studioVm.commitClip { it.copy(fxVignette = 0f) } },
    )
    StudioGradeSlider(
        label = stringResource(R.string.studio_fx_grain),
        value = clip.fxGrain,
        defaultValue = 0f,
        valueRange = 0f..1f,
        valueText = String.format(Locale.US, "%.0f%%", clip.fxGrain * 100f),
        onDragStart = studioVm::beginSliderDrag,
        onValueChange = { v -> studioVm.previewClip { it.copy(fxGrain = v) } },
        onDragFinish = studioVm::commitSliderDrag,
        onReset = { studioVm.commitClip { it.copy(fxGrain = 0f) } },
    )
    StudioGradeSlider(
        label = stringResource(R.string.studio_fx_sharpen),
        value = clip.fxSharpen,
        defaultValue = 0f,
        valueRange = 0f..1f,
        valueText = String.format(Locale.US, "%.0f%%", clip.fxSharpen * 100f),
        onDragStart = studioVm::beginSliderDrag,
        onValueChange = { v -> studioVm.previewClip { it.copy(fxSharpen = v) } },
        onDragFinish = studioVm::commitSliderDrag,
        onReset = { studioVm.commitClip { it.copy(fxSharpen = 0f) } },
    )
}

// =========================================================================
// ColorGrade v2: Single Large Precision Color Wheel (Lift / Gamma / Gain)
// =========================================================================
private enum class ActiveWheel { LIFT, GAMMA, GAIN }

@Composable
private fun WheelsPanel(
    state: StudioUiState,
    studioVm: StudioViewModel,
) {
    val g = state.recipe.grade
    val cs = MaterialTheme.colorScheme
    val ext = DarkroomTheme.colors
    var active by rememberSaveable { mutableStateOf(ActiveWheel.GAMMA) }
    val haptic = LocalHapticFeedback.current

    val wheel = when (active) {
        ActiveWheel.LIFT -> g.lift
        ActiveWheel.GAMMA -> g.gamma
        ActiveWheel.GAIN -> g.gain
    }

    fun updateWheel(previewOnly: Boolean, next: WheelValue) {
        val transform: (com.proresforge.app.data.ColorGrade) -> com.proresforge.app.data.ColorGrade = { cg ->
            when (active) {
                ActiveWheel.LIFT -> cg.copy(lift = next)
                ActiveWheel.GAMMA -> cg.copy(gamma = next)
                ActiveWheel.GAIN -> cg.copy(gain = next)
            }
        }
        if (previewOnly) studioVm.previewGrade(transform) else studioVm.commitGrade(transform)
    }

    // Segmented wheel switcher with modified dots
    val wheelEntries = listOf(
        Triple(ActiveWheel.LIFT, R.string.studio_wheel_lift, !g.lift.isIdentity),
        Triple(ActiveWheel.GAMMA, R.string.studio_wheel_gamma, !g.gamma.isIdentity),
        Triple(ActiveWheel.GAIN, R.string.studio_wheel_gain, !g.gain.isIdentity),
    )
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .clip(RoundedCornerShape(10.dp))
            .background(cs.background)
            .border(1.dp, ext.hairline, RoundedCornerShape(10.dp))
            .padding(3.dp),
        horizontalArrangement = Arrangement.spacedBy(3.dp),
    ) {
        wheelEntries.forEach { (id, labelRes, modified) ->
            val selected = id == active
            Row(
                modifier = Modifier
                    .weight(1f)
                    .clip(RoundedCornerShape(7.dp))
                    .background(if (selected) cs.surfaceContainerHighest else Color.Transparent)
                    .clickable { active = id }
                    .padding(horizontal = 6.dp, vertical = 8.dp),
                horizontalArrangement = Arrangement.Center,
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Text(
                    text = stringResource(labelRes),
                    style = MaterialTheme.typography.labelLarge,
                    color = if (selected) cs.onSurface else cs.onSurfaceVariant,
                    maxLines = 1,
                )
                if (modified) {
                    Spacer(Modifier.width(4.dp))
                    Box(
                        modifier = Modifier
                            .size(5.dp)
                            .clip(CircleShape)
                            .background(cs.primary),
                    )
                }
            }
        }
    }

    // Single large chromaticity disc (196dp) + live RGB readout
    val (puckDx, puckDy) = WheelValue.toWheelOffset(wheel)
    var wheelSizePx by remember { mutableIntStateOf(1) }

    Column(
        modifier = Modifier.fillMaxWidth(),
        horizontalAlignment = Alignment.CenterHorizontally,
        verticalArrangement = Arrangement.spacedBy(10.dp),
    ) {
        Box(
            modifier = Modifier
                .size(196.dp)
                .onSizeChanged { wheelSizePx = min(it.width, it.height).coerceAtLeast(1) }
                .pointerInput(active, wheel.y, wheelSizePx) {
                    detectTapGestures(
                        onDoubleTap = {
                            haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                            updateWheel(previewOnly = false, WheelValue(0f, 0f, 0f, wheel.y))
                        },
                    )
                }
                .pointerInput(active, wheel.y, wheelSizePx) {
                    detectDragGestures(
                        onDragStart = { studioVm.beginSliderDrag() },
                        onDragEnd = { studioVm.commitSliderDrag() },
                        onDragCancel = { studioVm.commitSliderDrag() },
                    ) { change, _ ->
                        change.consume()
                        val r = wheelSizePx * 0.5f
                        val dx = (change.position.x - r) / r
                        val dy = (change.position.y - r) / r
                        val next = WheelValue.fromWheelOffset(dx, dy, wheel.y)
                        updateWheel(previewOnly = true, next)
                    }
                },
            contentAlignment = Alignment.Center,
        ) {
            val accent = cs.primary
            Canvas(Modifier.fillMaxSize()) {
                val radius = min(size.width, size.height) * 0.48f
                val center = Offset(size.width * 0.5f, size.height * 0.5f)
                // Sweep gradient aligned to Rec.709 Cb/Cr orientation (Cb right -> Blue, -Cr top -> Red)
                drawCircle(
                    brush = Brush.sweepGradient(
                        colors = listOf(
                            Color(0xFF4F8DFF), // 0° (+Cb, Blue)
                            Color(0xFF39D0B8), // 60° (Cyan/Green)
                            Color(0xFF43D166), // 120° (Green)
                            Color(0xFFF3D849), // 180° (-Cb, Yellow)
                            Color(0xFFFF5C5C), // 240° (+Cr, Red)
                            Color(0xFFD95BFF), // 300° (Magenta)
                            Color(0xFF4F8DFF), // 360°
                        ),
                        center = center,
                    ),
                    radius = radius,
                    center = center,
                )
                // Soft neutral center fade so fine shifts near white stay legible
                drawCircle(
                    brush = Brush.radialGradient(
                        colors = listOf(Color(0xFFECEFF4), Color(0x55ECEFF4), Color.Transparent),
                        center = center,
                        radius = radius,
                    ),
                    radius = radius,
                    center = center,
                )
                // Outer ring & subtle crosshairs
                drawCircle(Color(0x55FFFFFF), radius = radius, center = center, style = Stroke(width = 1.4f))
                drawCircle(Color(0x28000000), radius = radius * 0.5f, center = center, style = Stroke(width = 1f))
                drawLine(Color(0x38000000), Offset(center.x - radius, center.y), Offset(center.x + radius, center.y), 1f)
                drawLine(Color(0x38000000), Offset(center.x, center.y - radius), Offset(center.x, center.y + radius), 1f)

                // Draggable puck
                val px = center.x + puckDx * radius
                val py = center.y + puckDy * radius
                drawCircle(Color(0xD80A0B0E), radius = 10.dp.toPx(), center = Offset(px, py))
                drawCircle(
                    color = if (wheel.isIdentity) Color.White else accent,
                    radius = 10.dp.toPx(),
                    center = Offset(px, py),
                    style = Stroke(width = 2.4.dp.toPx()),
                )
                drawCircle(Color.White, radius = 2.2.dp.toPx(), center = Offset(px, py))
            }
        }

        // Compact numeric readout & reset row
        Row(
            modifier = Modifier.fillMaxWidth(),
            horizontalArrangement = Arrangement.SpaceBetween,
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Text(
                text = String.format(Locale.US, "R%+.2f  G%+.2f  B%+.2f", wheel.r, wheel.g, wheel.b),
                style = MonoSpecStyle,
                color = cs.onSurfaceVariant,
            )
            if (!wheel.isIdentity) {
                TextButton(
                    onClick = { updateWheel(previewOnly = false, WheelValue()) },
                    contentPadding = PaddingValues(horizontal = 8.dp, vertical = 2.dp),
                ) {
                    Text(stringResource(R.string.studio_wheel_reset), color = cs.primary, style = MaterialTheme.typography.labelMedium)
                }
            }
        }

        StudioGradeSlider(
            label = stringResource(R.string.studio_wheel_master_y),
            value = wheel.y,
            defaultValue = 0f,
            valueRange = -1f..1f,
            valueText = String.format(Locale.US, "%+.2f", wheel.y),
            onDragStart = studioVm::beginSliderDrag,
            onValueChange = { y -> updateWheel(previewOnly = true, wheel.copy(y = y)) },
            onDragFinish = studioVm::commitSliderDrag,
            onReset = { updateWheel(previewOnly = false, wheel.copy(y = 0f)) },
        )

        if (g.hasWheels) {
            TextButton(
                onClick = {
                    studioVm.commitGrade {
                        it.copy(lift = WheelValue(), gamma = WheelValue(), gain = WheelValue())
                    }
                },
            ) {
                Text(stringResource(R.string.studio_wheels_reset_all), color = cs.onSurfaceVariant, style = MaterialTheme.typography.labelMedium)
            }
        }
    }
}

// =========================================================================
// ColorGrade v2: Interactive RGB / Luma Monotone Cubic Hermite Curve Editor
// =========================================================================
private enum class ActiveCurveChannel(val color: Color) {
    MASTER(Color(0xFFF2F4F8)),
    RED(Color(0xFFF87171)),
    GREEN(Color(0xFF34D399)),
    BLUE(Color(0xFF60A5FA)),
}

@Composable
private fun CurvesPanel(
    state: StudioUiState,
    studioVm: StudioViewModel,
) {
    val curves = state.recipe.grade.curves
    val cs = MaterialTheme.colorScheme
    val ext = DarkroomTheme.colors
    val haptic = LocalHapticFeedback.current
    var channel by rememberSaveable { mutableStateOf(ActiveCurveChannel.MASTER) }

    val activeCurve = when (channel) {
        ActiveCurveChannel.MASTER -> curves.master
        ActiveCurveChannel.RED -> curves.red
        ActiveCurveChannel.GREEN -> curves.green
        ActiveCurveChannel.BLUE -> curves.blue
    }

    fun applyCurve(previewOnly: Boolean, next: ToneCurve) {
        val transform: (com.proresforge.app.data.ColorGrade) -> com.proresforge.app.data.ColorGrade = { cg ->
            val updated = when (channel) {
                ActiveCurveChannel.MASTER -> cg.curves.copy(master = next.normalized())
                ActiveCurveChannel.RED -> cg.curves.copy(red = next.normalized())
                ActiveCurveChannel.GREEN -> cg.curves.copy(green = next.normalized())
                ActiveCurveChannel.BLUE -> cg.curves.copy(blue = next.normalized())
            }
            cg.copy(curves = updated)
        }
        if (previewOnly) studioVm.previewGrade(transform) else studioVm.commitGrade(transform)
    }

    // Channel tabs
    Row(
        modifier = Modifier.fillMaxWidth(),
        horizontalArrangement = Arrangement.spacedBy(6.dp),
    ) {
        val entries = listOf(
            Triple(ActiveCurveChannel.MASTER, R.string.studio_curve_master, !curves.master.isIdentity),
            Triple(ActiveCurveChannel.RED, R.string.studio_curve_red, !curves.red.isIdentity),
            Triple(ActiveCurveChannel.GREEN, R.string.studio_curve_green, !curves.green.isIdentity),
            Triple(ActiveCurveChannel.BLUE, R.string.studio_curve_blue, !curves.blue.isIdentity),
        )
        entries.forEach { (ch, labelRes, modified) ->
            val selected = ch == channel
            Row(
                modifier = Modifier
                    .weight(1f)
                    .clip(RoundedCornerShape(9.dp))
                    .background(if (selected) cs.surfaceVariant else cs.surface)
                    .border(
                        width = 1.dp,
                        color = if (selected) ch.color.copy(alpha = 0.85f) else ext.hairline,
                        shape = RoundedCornerShape(9.dp),
                    )
                    .clickable { channel = ch }
                    .padding(vertical = 7.dp),
                horizontalArrangement = Arrangement.Center,
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Box(
                    modifier = Modifier
                        .size(7.dp)
                        .clip(CircleShape)
                        .background(ch.color),
                )
                Spacer(Modifier.width(5.dp))
                Text(
                    text = stringResource(labelRes),
                    style = MaterialTheme.typography.labelMedium,
                    color = if (selected || modified) cs.onSurface else cs.onSurfaceVariant,
                    maxLines = 1,
                )
            }
        }
    }

    // Interactive curve editor canvas with live background luma histogram
    var boxW by remember { mutableIntStateOf(1) }
    var boxH by remember { mutableIntStateOf(1) }
    var dragIdx by remember { mutableIntStateOf(-1) }
    val hist = state.scopeData.histLuma
    val histMax = state.scopeData.histMax.coerceAtLeast(1).toFloat()
    val latestActiveCurve by rememberUpdatedState(activeCurve)
    val latestCurveW by rememberUpdatedState(boxW)
    val latestCurveH by rememberUpdatedState(boxH)
    val latestApplyCurve by rememberUpdatedState<(Boolean, ToneCurve) -> Unit> { preview, curve ->
        applyCurve(previewOnly = preview, curve)
    }

    Box(
        modifier = Modifier
            .fillMaxWidth()
            .height(212.dp)
            .clip(RoundedCornerShape(12.dp))
            .background(Color(0xFF0D0F14))
            .border(1.dp, ext.borderStrong, RoundedCornerShape(12.dp))
            .onSizeChanged {
                boxW = it.width.coerceAtLeast(1)
                boxH = it.height.coerceAtLeast(1)
            }
            .pointerInput(channel) {
                detectTapGestures(
                    onDoubleTap = { pos ->
                        val pts = latestActiveCurve.points
                        val bw = latestCurveW
                        val bh = latestCurveH
                        val hitIdx = pts.indexOfFirst { p ->
                            hypot(pos.x - p.x * bw, pos.y - (1f - p.y) * bh) <= 36f
                        }
                        if (hitIdx in 1 until pts.lastIndex) {
                            haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                            latestApplyCurve(false, ToneCurve(pts.filterIndexed { i, _ -> i != hitIdx }))
                        }
                    },
                    onTap = { pos ->
                        val pts = latestActiveCurve.points
                        if (pts.size >= 8) return@detectTapGestures
                        val bw = latestCurveW
                        val bh = latestCurveH
                        val hit = pts.any { p ->
                            hypot(pos.x - p.x * bw, pos.y - (1f - p.y) * bh) <= 34f
                        }
                        if (!hit) {
                            val nx = (pos.x / bw).coerceIn(0.02f, 0.98f)
                            val ny = (1f - pos.y / bh).coerceIn(0f, 1f)
                            if (pts.none { abs(it.x - nx) < 0.03f }) {
                                latestApplyCurve(false, ToneCurve(pts + CurvePoint(nx, ny)))
                            }
                        }
                    },
                )
            }
            .pointerInput(channel) {
                detectDragGestures(
                    onDragStart = { start ->
                        val pts = latestActiveCurve.points
                        val bw = latestCurveW
                        val bh = latestCurveH
                        dragIdx = pts.indexOfFirst { p ->
                            hypot(start.x - p.x * bw, start.y - (1f - p.y) * bh) <= 42f
                        }
                        if (dragIdx >= 0) studioVm.beginSliderDrag()
                    },
                    onDragEnd = {
                        if (dragIdx >= 0) studioVm.commitSliderDrag()
                        dragIdx = -1
                    },
                    onDragCancel = {
                        if (dragIdx >= 0) studioVm.commitSliderDrag()
                        dragIdx = -1
                    },
                ) { change, _ ->
                    if (dragIdx < 0) return@detectDragGestures
                    change.consume()
                    val pts = latestActiveCurve.points.toMutableList()
                    if (dragIdx >= pts.size) return@detectDragGestures
                    val cur = pts[dragIdx]
                    val ny = (1f - change.position.y / latestCurveH).coerceIn(0f, 1f)
                    val nx = when (dragIdx) {
                        0 -> cur.x
                        pts.lastIndex -> cur.x
                        else -> (change.position.x / latestCurveW).coerceIn(
                            pts[dragIdx - 1].x + 0.03f,
                            pts[dragIdx + 1].x - 0.03f,
                        )
                    }
                    pts[dragIdx] = CurvePoint(nx, ny)
                    latestApplyCurve(true, ToneCurve(pts))
                }
            },
    ) {
        val curveColor = channel.color
        val table = remember(activeCurve) { activeCurve.sampleTable256() }
        Canvas(Modifier.fillMaxSize()) {
            val w = size.width
            val h = size.height

            // Subtle background luma histogram (skip when scope readback has no data yet)
            if (state.scopeData.histMax > 0) {
                val histPath = Path().apply {
                    moveTo(0f, h)
                    for (i in 0 until 256 step 2) {
                        val x = (i / 255f) * w
                        val y = h - (hist[i] / histMax).coerceIn(0f, 1f) * h * 0.85f
                        lineTo(x, y)
                    }
                    lineTo(w, h)
                    close()
                }
                drawPath(histPath, color = Color(0x1CFFFFFF))
            }

            // 4x4 grid + identity diagonal
            for (i in 1..3) {
                val f = i / 4f
                drawLine(Color(0x1EFFFFFF), Offset(w * f, 0f), Offset(w * f, h), 1f)
                drawLine(Color(0x1EFFFFFF), Offset(0f, h * f), Offset(w, h * f), 1f)
            }
            drawLine(Color(0x32FFFFFF), Offset(0f, h), Offset(w, 0f), 1.2f)

            // Monotone Hermite curve stroke
            val path = Path()
            for (i in 0..255 step 2) {
                val x = (i / 255f) * w
                val y = (1f - table[i]) * h
                if (i == 0) path.moveTo(x, y) else path.lineTo(x, y)
            }
            drawPath(path, color = curveColor, style = Stroke(width = 2.4.dp.toPx()))

            // Control points
            activeCurve.points.forEach { p ->
                val cx = p.x * w
                val cy = (1f - p.y) * h
                drawCircle(Color(0xFF0D0F14), radius = 6.dp.toPx(), center = Offset(cx, cy))
                drawCircle(curveColor, radius = 6.dp.toPx(), center = Offset(cx, cy), style = Stroke(width = 2.dp.toPx()))
            }
        }
    }

    Text(
        text = stringResource(R.string.studio_curve_hint),
        style = MaterialTheme.typography.labelSmall,
        color = ext.textMuted,
    )

    // Quick curve presets
    val presets = listOf(
        R.string.studio_curve_preset_linear to ToneCurve(),
        R.string.studio_curve_preset_film_s to ToneCurve.FILM_S,
        R.string.studio_curve_preset_fade to ToneCurve.FADED_LIFT,
        R.string.studio_curve_preset_soft_hi to ToneCurve.SOFT_HIGH,
    )
    DarkroomChipFlow(
        options = presets.map { stringResource(it.first) },
        selectedIndex = presets.indexOfFirst { it.second == activeCurve },
        onSelect = { applyCurve(previewOnly = false, presets[it].second) },
    )

    if (!curves.isIdentity) {
        TextButton(
            onClick = { studioVm.commitGrade { it.copy(curves = ToneCurves()) } },
        ) {
            Text(stringResource(R.string.studio_curves_reset_all), color = cs.onSurfaceVariant, style = MaterialTheme.typography.labelMedium)
        }
    }
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun LutAndPresetsPanel(
    homeState: HomeViewModel.HomeUiState,
    presets: List<GradePreset>,
    isExportingCube: Boolean,
    isExportingSidecar: Boolean,
    onPickLut: () -> Unit,
    onClearLut: () -> Unit,
    onLutIntensityChange: (Float) -> Unit,
    onApplyPreset: (GradePreset) -> Unit,
    onDeletePreset: (GradePreset) -> Unit,
    onRequestSavePreset: () -> Unit,
    onRequestExportCube: () -> Unit,
    onRequestImportRecipe: () -> Unit,
    onRequestExportRecipeJson: () -> Unit,
) {
    val cs = MaterialTheme.colorScheme
    val ext = DarkroomTheme.colors
    val lut = homeState.lut

    // Active 3D LUT card
    ForgeCard(contentPadding = PaddingValues(12.dp)) {
        Row(
            modifier = Modifier.fillMaxWidth(),
            horizontalArrangement = Arrangement.SpaceBetween,
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Row(
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(6.dp),
            ) {
                Icon(
                    painter = painterResource(R.drawable.ic_lut_wheel),
                    contentDescription = null,
                    tint = cs.primary,
                    modifier = Modifier.size(16.dp),
                )
                Text(stringResource(R.string.pick_lut), style = MaterialTheme.typography.titleSmall)
                lut?.size?.let { StatusBadge("${it}³", BadgeTone.PRIMARY, mono = true) }
            }
            Row(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                if (lut != null) {
                    TextButton(
                        onClick = onClearLut,
                        contentPadding = PaddingValues(horizontal = 6.dp, vertical = 2.dp),
                    ) {
                        Text(stringResource(R.string.btn_clear_lut_short), color = cs.onSurfaceVariant)
                    }
                }
                CompactTonalActionButton(
                    iconRes = R.drawable.ic_add,
                    label = stringResource(if (lut != null) R.string.lut_switch_action else R.string.lut_pick_action),
                    onClick = onPickLut,
                )
            }
        }
        if (lut != null) {
            Spacer(Modifier.height(6.dp))
            Text(
                text = lut.title.orEmpty(),
                style = MonoSpecStyle,
                color = cs.onSurfaceVariant,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
            )
            LabeledSlider(
                label = stringResource(R.string.lut_intensity),
                value = homeState.lutIntensity,
                valueRange = 0f..1f,
                steps = 19,
                onChange = onLutIntensityChange,
                valueText = stringResource(R.string.lut_strength, (homeState.lutIntensity * 100).toInt()),
            )
        } else {
            Spacer(Modifier.height(4.dp))
            Text(
                text = stringResource(R.string.lut_format_hint),
                style = MaterialTheme.typography.labelSmall,
                color = ext.textMuted,
            )
        }
    }

    // Export Custom .cube LUT + Save Preset row
    Row(
        modifier = Modifier.fillMaxWidth(),
        horizontalArrangement = Arrangement.spacedBy(8.dp),
    ) {
        Button(
            onClick = onRequestExportCube,
            enabled = !isExportingCube,
            shape = RoundedCornerShape(10.dp),
            colors = ButtonDefaults.buttonColors(containerColor = cs.primary, contentColor = cs.onPrimary),
            modifier = Modifier.weight(1f),
        ) {
            if (isExportingCube) {
                CircularProgressIndicator(Modifier.size(14.dp), strokeWidth = 2.dp, color = cs.onPrimary)
            } else {
                Icon(painterResource(R.drawable.ic_download), null, Modifier.size(15.dp))
            }
            Spacer(Modifier.width(6.dp))
            Text(stringResource(R.string.studio_export_cube), style = MaterialTheme.typography.labelLarge)
        }
        Surface(
            onClick = onRequestSavePreset,
            shape = RoundedCornerShape(10.dp),
            color = cs.surfaceVariant,
            border = BorderStroke(1.dp, ext.hairline),
        ) {
            Row(
                modifier = Modifier.padding(horizontal = 12.dp, vertical = 10.dp),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(5.dp),
            ) {
                Icon(painterResource(R.drawable.ic_add), null, tint = cs.primary, modifier = Modifier.size(14.dp))
                Text(stringResource(R.string.studio_preset_save), style = MaterialTheme.typography.labelLarge)
            }
        }
    }

    // Recipe Sidecar (.recipe.json) import & standalone export
    Row(
        modifier = Modifier.fillMaxWidth(),
        horizontalArrangement = Arrangement.spacedBy(8.dp),
    ) {
        Surface(
            onClick = onRequestImportRecipe,
            shape = RoundedCornerShape(10.dp),
            color = cs.surfaceVariant,
            border = BorderStroke(1.dp, ext.hairline),
            modifier = Modifier.weight(1f),
        ) {
            Row(
                modifier = Modifier.padding(horizontal = 10.dp, vertical = 9.dp),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.Center,
            ) {
                Icon(painterResource(R.drawable.ic_doc), null, tint = cs.primary, modifier = Modifier.size(14.dp))
                Spacer(Modifier.width(5.dp))
                Text(stringResource(R.string.studio_recipe_import_btn), style = MaterialTheme.typography.labelLarge)
            }
        }
        Surface(
            onClick = onRequestExportRecipeJson,
            enabled = !isExportingSidecar,
            shape = RoundedCornerShape(10.dp),
            color = cs.surfaceVariant,
            border = BorderStroke(1.dp, ext.hairline),
            modifier = Modifier.weight(1f),
        ) {
            Row(
                modifier = Modifier.padding(horizontal = 10.dp, vertical = 9.dp),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.Center,
            ) {
                Icon(painterResource(R.drawable.ic_share), null, tint = cs.primary, modifier = Modifier.size(14.dp))
                Spacer(Modifier.width(5.dp))
                Text(stringResource(R.string.studio_recipe_export_json_btn), style = MaterialTheme.typography.labelLarge)
            }
        }
    }

    // Built-in & User Grade Presets
    StudioSectionLabel(stringResource(R.string.studio_presets_title))
    FlowRow(
        modifier = Modifier.fillMaxWidth(),
        horizontalArrangement = Arrangement.spacedBy(8.dp),
        verticalArrangement = Arrangement.spacedBy(8.dp),
    ) {
        presets.forEach { preset ->
            Row(
                modifier = Modifier
                    .clip(RoundedCornerShape(10.dp))
                    .background(cs.surface)
                    .border(1.dp, ext.hairline, RoundedCornerShape(10.dp))
                    .clickable { onApplyPreset(preset) }
                    .padding(horizontal = 11.dp, vertical = 8.dp),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(6.dp),
            ) {
                val lutStatus = remember(preset.lutPath, preset.lutName) { preset.resolveLutStatus() }
                if (lutStatus != PresetLutStatus.NONE) {
                    Box(
                        modifier = Modifier
                            .size(6.dp)
                            .clip(CircleShape)
                            .background(if (lutStatus == PresetLutStatus.AVAILABLE) cs.primary else cs.tertiary),
                    )
                }
                Text(
                    text = preset.name,
                    style = MaterialTheme.typography.labelLarge,
                    color = cs.onSurface,
                )
                if (!preset.builtIn) {
                    Icon(
                        painter = painterResource(R.drawable.ic_close),
                        contentDescription = null,
                        tint = ext.textMuted,
                        modifier = Modifier
                            .size(14.dp)
                            .clickable { onDeletePreset(preset) },
                    )
                }
            }
        }
    }
}

@Composable
private fun TrimAndSpeedPanel(
    state: StudioUiState,
    studioVm: StudioViewModel,
) {
    val clip = state.recipe.clip
    val cs = MaterialTheme.colorScheme
    val endUs = StudioViewModel.effectiveTrimEndUs(state)
    val durUs = (endUs - clip.trimStartUs).coerceAtLeast(0L)

    Text(
        text = stringResource(
            R.string.studio_trim_range,
            formatTimecodeUs(clip.trimStartUs, state.fps),
            formatTimecodeUs(endUs, state.fps),
            formatDurationUs(durUs),
        ),
        style = MonoSpecStyle,
        color = cs.onSurfaceVariant,
    )

    Row(
        modifier = Modifier.fillMaxWidth(),
        horizontalArrangement = Arrangement.spacedBy(8.dp),
    ) {
        CompactTonalActionButton(
            iconRes = R.drawable.ic_step_prev,
            label = stringResource(R.string.studio_trim_set_in),
            onClick = studioVm::setTrimInAtPlayhead,
            modifier = Modifier.weight(1f),
        )
        CompactTonalActionButton(
            iconRes = R.drawable.ic_step_next,
            label = stringResource(R.string.studio_trim_set_out),
            onClick = studioVm::setTrimOutAtPlayhead,
            modifier = Modifier.weight(1f),
        )
        if (clip.hasTrim) {
            CompactTonalActionButton(
                iconRes = R.drawable.ic_close,
                label = stringResource(R.string.studio_trim_clear),
                onClick = studioVm::clearTrim,
            )
        }
    }

    StudioSectionLabel(stringResource(R.string.studio_speed_title))
    val presets = listOf(0.25f, 0.5f, 0.75f, 1.0f, 1.5f, 2.0f, 4.0f)
    val selectedIdx = presets.indexOfFirst { abs(it - clip.speed) < 0.02f }
    DarkroomChipFlow(
        options = presets.map { String.format(Locale.US, "%.2gx", it) },
        selectedIndex = selectedIdx,
        onSelect = { studioVm.setSpeed(presets[it]) },
        mono = true,
    )

    StudioGradeSlider(
        label = stringResource(R.string.studio_speed_title),
        value = clip.speed,
        defaultValue = 1f,
        valueRange = 0.25f..4.0f,
        valueText = String.format(Locale.US, "%.2fx", clip.speed),
        onDragStart = studioVm::beginSliderDrag,
        onValueChange = { v -> studioVm.previewClip { it.copy(speed = v) } },
        onDragFinish = studioVm::commitSliderDrag,
        onReset = { studioVm.setSpeed(1f) },
    )

    if (state.isRawSource) {
        DarkroomSegmentedBar(
            options = listOf(
                stringResource(R.string.studio_speed_mode_retime),
                stringResource(R.string.studio_speed_mode_conform),
            ),
            selectedIndex = clip.speedMode.ordinal,
            onSelect = { studioVm.setSpeedMode(SpeedMode.entries[it]) },
        )
        if (clip.speedMode == SpeedMode.CONFORM_FPS) {
            InlineAlertBanner(
                message = stringResource(R.string.studio_speed_conform_hint),
                tone = BadgeTone.INFO,
                iconRes = R.drawable.ic_raw_dng,
            )
        }
    }
}

@Composable
private fun FramingPanel(
    state: StudioUiState,
    studioVm: StudioViewModel,
) {
    val clip = state.recipe.clip
    StudioSectionLabel(stringResource(R.string.studio_aspect_title))
    val aspectEntries = AspectPreset.entries
    val aspectLabels = aspectEntries.map { preset ->
        when (preset) {
            AspectPreset.FREE -> stringResource(R.string.studio_aspect_free)
            AspectPreset.R16_9 -> "16:9"
            AspectPreset.R9_16 -> "9:16"
            AspectPreset.R4_5 -> "4:5"
            AspectPreset.R239_1 -> "2.39:1"
            AspectPreset.R1_1 -> "1:1"
        }
    }
    DarkroomChipFlow(
        options = aspectLabels,
        selectedIndex = aspectEntries.indexOf(clip.aspectPreset),
        onSelect = { studioVm.setAspectPreset(aspectEntries[it]) },
        mono = true,
    )

    Row(
        modifier = Modifier.fillMaxWidth(),
        horizontalArrangement = Arrangement.spacedBy(8.dp),
    ) {
        CompactTonalActionButton(
            iconRes = R.drawable.ic_rotate,
            label = stringResource(R.string.studio_rotate_90),
            onClick = studioVm::rotate90,
            modifier = Modifier.weight(1f),
        )
        CompactTonalActionButton(
            iconRes = R.drawable.ic_flip_h,
            label = stringResource(R.string.studio_flip_h),
            primary = clip.flipH,
            onClick = studioVm::toggleFlipH,
        )
        CompactTonalActionButton(
            iconRes = R.drawable.ic_flip_v,
            label = stringResource(R.string.studio_flip_v),
            primary = clip.flipV,
            onClick = studioVm::toggleFlipV,
        )
    }

    Row(
        modifier = Modifier.fillMaxWidth(),
        horizontalArrangement = Arrangement.spacedBy(8.dp),
    ) {
        CompactTonalActionButton(
            iconRes = R.drawable.ic_crop,
            label = stringResource(
                if (state.previewCrop) R.string.studio_edit_crop_frame else R.string.studio_preview_crop,
            ),
            primary = state.previewCrop,
            onClick = studioVm::togglePreviewCrop,
            modifier = Modifier.weight(1f),
        )
        if (clip.hasCrop || clip.hasXform) {
            CompactTonalActionButton(
                iconRes = R.drawable.ic_close,
                label = stringResource(R.string.studio_reset_framing),
                onClick = studioVm::resetFraming,
            )
        }
    }

    StudioGradeSlider(
        label = stringResource(R.string.studio_straighten),
        value = clip.straightenDeg,
        defaultValue = 0f,
        valueRange = -45f..45f,
        valueText = String.format(Locale.US, "%+.1f°", clip.straightenDeg),
        onDragStart = studioVm::beginSliderDrag,
        onValueChange = { v -> studioVm.previewClip { it.copy(straightenDeg = v) } },
        onDragFinish = studioVm::commitSliderDrag,
        onReset = { studioVm.commitClip { it.copy(straightenDeg = 0f) } },
    )
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun AudioPanel(
    state: StudioUiState,
    studioVm: StudioViewModel,
) {
    val clip = state.recipe.clip
    val cs = MaterialTheme.colorScheme
    val ext = DarkroomTheme.colors
    if (!state.hasAudio) {
        InlineAlertBanner(
            message = stringResource(R.string.studio_audio_none_hint),
            tone = BadgeTone.INFO,
            iconRes = R.drawable.ic_audio_wave,
        )
    }
    val tracks = state.facts?.audioTracks.orEmpty()
    if (tracks.size > 1 && !state.isRawSource) {
        StudioSectionLabel(stringResource(R.string.studio_audio_tracks_title, tracks.size))
        FlowRow(
            modifier = Modifier.fillMaxWidth(),
            horizontalArrangement = Arrangement.spacedBy(8.dp),
            verticalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            val activeSelection = clip.selectedAudioTracks
            tracks.forEachIndexed { pos, track ->
                val selected = when {
                    clip.audioMute -> false
                    activeSelection == null -> pos == 0
                    else -> track.streamIndex in activeSelection
                }
                val chLabel = when (track.channels) {
                    1 -> "1.0"
                    2 -> "2.0"
                    6 -> "5.1"
                    8 -> "7.1"
                    else -> "${track.channels}ch"
                }
                val label = buildString {
                    append("#").append(pos + 1)
                    if (track.language.isNotBlank()) append(" ").append(track.language.uppercase(Locale.US))
                    append(" · ").append(track.codec.uppercase(Locale.US)).append(" ").append(chLabel)
                }
                Surface(
                    onClick = {
                        studioVm.commitClip { cur ->
                            val base = cur.selectedAudioTracks ?: listOf(tracks.first().streamIndex)
                            val next = if (track.streamIndex in base) {
                                base - track.streamIndex
                            } else {
                                (base + track.streamIndex).sorted()
                            }
                            cur.copy(
                                selectedAudioTracks = next,
                                audioMute = next.isEmpty(),
                            )
                        }
                    },
                    shape = RoundedCornerShape(8.dp),
                    color = if (selected) ext.primarySoft else cs.surfaceVariant,
                    border = BorderStroke(1.dp, if (selected) ext.primaryBorder else ext.hairline),
                ) {
                    Text(
                        text = label,
                        style = MonoSpecStyle,
                        color = if (selected) cs.primary else cs.onSurfaceVariant,
                        modifier = Modifier.padding(horizontal = 10.dp, vertical = 6.dp),
                    )
                }
            }
        }
        HorizontalDivider(thickness = 1.dp, color = ext.hairline)
    }
    StudioSwitchRow(
        title = stringResource(R.string.studio_audio_mute),
        subtitle = null,
        checked = clip.audioMute,
        onCheckedChange = { muted -> studioVm.commitClip { it.copy(audioMute = muted) } },
    )
    StudioGradeSlider(
        label = stringResource(R.string.studio_audio_gain),
        value = clip.audioGainDb,
        defaultValue = 0f,
        valueRange = -24f..12f,
        valueText = String.format(Locale.US, "%+.1f dB", clip.audioGainDb),
        onDragStart = studioVm::beginSliderDrag,
        onValueChange = { v -> studioVm.previewClip { it.copy(audioGainDb = v) } },
        onDragFinish = studioVm::commitSliderDrag,
        onReset = { studioVm.commitClip { it.copy(audioGainDb = 0f) } },
    )
    StudioGradeSlider(
        label = stringResource(R.string.studio_audio_fade_in),
        value = clip.fadeInMs.toFloat(),
        defaultValue = 0f,
        valueRange = 0f..5000f,
        valueText = "${clip.fadeInMs} ms",
        onDragStart = studioVm::beginSliderDrag,
        onValueChange = { v -> studioVm.previewClip { it.copy(fadeInMs = (v / 100f).roundToInt() * 100) } },
        onDragFinish = studioVm::commitSliderDrag,
        onReset = { studioVm.commitClip { it.copy(fadeInMs = 0) } },
    )
    StudioGradeSlider(
        label = stringResource(R.string.studio_audio_fade_out),
        value = clip.fadeOutMs.toFloat(),
        defaultValue = 0f,
        valueRange = 0f..5000f,
        valueText = "${clip.fadeOutMs} ms",
        onDragStart = studioVm::beginSliderDrag,
        onValueChange = { v -> studioVm.previewClip { it.copy(fadeOutMs = (v / 100f).roundToInt() * 100) } },
        onDragFinish = studioVm::commitSliderDrag,
        onReset = { studioVm.commitClip { it.copy(fadeOutMs = 0) } },
    )
}

// =========================================================================
// Shared Precision Darkroom Controls & Dialogs
// =========================================================================
@Composable
private fun StudioSectionLabel(text: String) {
    Text(
        text = text,
        style = MaterialTheme.typography.labelMedium,
        color = MaterialTheme.colorScheme.onSurfaceVariant,
    )
}

@Composable
private fun StudioSwitchRow(
    title: String,
    subtitle: String?,
    checked: Boolean,
    onCheckedChange: (Boolean) -> Unit,
) {
    val cs = MaterialTheme.colorScheme
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .clip(RoundedCornerShape(10.dp))
            .background(cs.surface)
            .border(1.dp, DarkroomTheme.colors.hairline, RoundedCornerShape(10.dp))
            .padding(horizontal = 12.dp, vertical = 8.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.SpaceBetween,
    ) {
        Column(Modifier.weight(1f).padding(end = 8.dp)) {
            Text(title, style = MaterialTheme.typography.titleSmall, color = cs.onSurface)
            if (subtitle != null) {
                Text(subtitle, style = MaterialTheme.typography.labelSmall, color = cs.onSurfaceVariant)
            }
        }
        Switch(
            checked = checked,
            onCheckedChange = onCheckedChange,
            colors = SwitchDefaults.colors(checkedThumbColor = cs.onPrimary, checkedTrackColor = cs.primary),
        )
    }
}

@Composable
private fun StudioGradeSlider(
    label: String,
    value: Float,
    defaultValue: Float,
    valueRange: ClosedFloatingPointRange<Float>,
    valueText: String,
    onDragStart: () -> Unit,
    onValueChange: (Float) -> Unit,
    onDragFinish: () -> Unit,
    onReset: () -> Unit,
) {
    val cs = MaterialTheme.colorScheme
    val haptic = LocalHapticFeedback.current
    val modified = abs(value - defaultValue) > 1e-3f

    Column(Modifier.fillMaxWidth()) {
        Row(
            modifier = Modifier
                .fillMaxWidth()
                .pointerInput(Unit) {
                    detectTapGestures(
                        onDoubleTap = {
                            haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                            onReset()
                        },
                    )
                },
            horizontalArrangement = Arrangement.SpaceBetween,
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Text(
                text = label,
                style = MaterialTheme.typography.bodySmall,
                color = if (modified) cs.onSurface else cs.onSurfaceVariant,
            )
            Text(
                text = valueText,
                style = MonoSpecStyle.copy(fontWeight = if (modified) FontWeight.Bold else FontWeight.Medium),
                color = if (modified) cs.primary else cs.onSurfaceVariant,
            )
        }
        Slider(
            value = value.coerceIn(valueRange.start, valueRange.endInclusive),
            onValueChange = { next ->
                onDragStart()
                onValueChange(next)
            },
            onValueChangeFinished = onDragFinish,
            valueRange = valueRange,
            colors = SliderDefaults.colors(
                thumbColor = if (modified) cs.primary else cs.onSurfaceVariant,
                activeTrackColor = cs.primary,
                inactiveTrackColor = cs.surfaceContainerHighest,
            ),
        )
    }
}

@Composable
private fun SavePresetDialog(
    onConfirm: (String) -> Unit,
    onDismiss: () -> Unit,
) {
    val cs = MaterialTheme.colorScheme
    var name by remember { mutableStateOf("") }
    AlertDialog(
        onDismissRequest = onDismiss,
        containerColor = cs.surface,
        title = { Text(stringResource(R.string.studio_preset_save_title)) },
        text = {
            OutlinedTextField(
                value = name,
                onValueChange = { name = it },
                label = { Text(stringResource(R.string.studio_preset_name_hint)) },
                singleLine = true,
                modifier = Modifier.fillMaxWidth(),
            )
        },
        confirmButton = {
            TextButton(onClick = { onConfirm(name) }) {
                Text(stringResource(R.string.studio_confirm), color = cs.primary)
            }
        },
        dismissButton = {
            TextButton(onClick = onDismiss) {
                Text(stringResource(R.string.btn_cancel))
            }
        },
    )
}

@Composable
private fun ExportCubeLutDialog(
    initialTitle: String,
    initialGrid: Int,
    initialSpace: CubeExportSpace,
    activeLutName: String?,
    initialMergeBase: Boolean,
    initialIncludeSidecar: Boolean,
    outputDirName: String?,
    onConfirm: (title: String, gridSize: Int, space: CubeExportSpace, mergeBase: Boolean, includeSidecar: Boolean) -> Unit,
    onDismiss: () -> Unit,
) {
    val cs = MaterialTheme.colorScheme
    val ext = DarkroomTheme.colors
    var title by remember(initialTitle) { mutableStateOf(initialTitle) }
    var gridSize by remember(initialGrid) { mutableIntStateOf(initialGrid) }
    var space by remember(initialSpace) { mutableStateOf(initialSpace) }
    var mergeBase by remember(initialMergeBase) { mutableStateOf(initialMergeBase) }
    var includeSidecar by remember(initialIncludeSidecar) { mutableStateOf(initialIncludeSidecar) }

    AlertDialog(
        onDismissRequest = onDismiss,
        containerColor = cs.surface,
        title = { Text(stringResource(R.string.studio_cube_dialog_title)) },
        text = {
            Column(verticalArrangement = Arrangement.spacedBy(12.dp)) {
                OutlinedTextField(
                    value = title,
                    onValueChange = { title = it },
                    label = { Text(stringResource(R.string.studio_cube_title_label)) },
                    singleLine = true,
                    modifier = Modifier.fillMaxWidth(),
                )
                Column(verticalArrangement = Arrangement.spacedBy(6.dp)) {
                    StudioSectionLabel(stringResource(R.string.studio_cube_grid_label))
                    DarkroomSegmentedBar(
                        options = listOf(
                            stringResource(R.string.studio_cube_grid_33),
                            stringResource(R.string.studio_cube_grid_65),
                        ),
                        selectedIndex = if (gridSize == 65) 1 else 0,
                        onSelect = { gridSize = if (it == 1) 65 else 33 },
                    )
                }
                Column(verticalArrangement = Arrangement.spacedBy(6.dp)) {
                    StudioSectionLabel(stringResource(R.string.studio_cube_space_label))
                    val spaces = listOf(
                        CubeExportSpace.APPLE_LOG,
                        CubeExportSpace.SRGB_GAMMA,
                        CubeExportSpace.WORKING_ONLY,
                    )
                    DarkroomSegmentedBar(
                        options = listOf(
                            stringResource(R.string.studio_cube_space_applelog),
                            stringResource(R.string.studio_cube_space_srgb),
                            stringResource(R.string.studio_cube_space_working),
                        ),
                        selectedIndex = spaces.indexOf(space).coerceAtLeast(0),
                        onSelect = { space = spaces[it] },
                    )
                }
                if (!activeLutName.isNullOrBlank()) {
                    StudioSwitchRow(
                        title = stringResource(R.string.studio_cube_merge_base, activeLutName),
                        subtitle = null,
                        checked = mergeBase,
                        onCheckedChange = { mergeBase = it },
                    )
                }
                StudioSwitchRow(
                    title = stringResource(R.string.studio_sidecar_include_toggle),
                    subtitle = if (includeSidecar) {
                        if (!outputDirName.isNullOrBlank()) {
                            stringResource(R.string.studio_sidecar_dir_hint, outputDirName)
                        } else {
                            stringResource(R.string.studio_sidecar_pick_dir_hint)
                        }
                    } else {
                        null
                    },
                    checked = includeSidecar,
                    onCheckedChange = { includeSidecar = it },
                )
            }
        },
        confirmButton = {
            TextButton(onClick = { onConfirm(title, gridSize, space, mergeBase, includeSidecar) }) {
                val btnRes = when {
                    includeSidecar && !outputDirName.isNullOrBlank() -> R.string.studio_sidecar_export_pair_btn
                    includeSidecar -> R.string.studio_sidecar_pick_dir_btn
                    else -> R.string.studio_cube_export_btn
                }
                Text(stringResource(btnRes), color = cs.primary)
            }
        },
        dismissButton = {
            TextButton(onClick = onDismiss) {
                Text(stringResource(R.string.btn_cancel), color = ext.textMuted)
            }
        },
    )
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun RecipeMaskSelector(
    mask: RecipePasteMask,
    onChange: (RecipePasteMask) -> Unit,
) {
    val cs = MaterialTheme.colorScheme
    val ext = DarkroomTheme.colors
    FlowRow(
        horizontalArrangement = Arrangement.spacedBy(8.dp),
        verticalArrangement = Arrangement.spacedBy(8.dp),
    ) {
        val items: List<Triple<String, Boolean, () -> RecipePasteMask>> = listOf(
            Triple(stringResource(R.string.studio_mask_grade), mask.grade, { mask.copy(grade = !mask.grade) }),
            Triple(stringResource(R.string.studio_mask_framing), mask.framing, { mask.copy(framing = !mask.framing) }),
            Triple(stringResource(R.string.studio_mask_audio), mask.audio, { mask.copy(audio = !mask.audio) }),
            Triple(stringResource(R.string.studio_mask_speed), mask.speed, { mask.copy(speed = !mask.speed) }),
            Triple(stringResource(R.string.studio_mask_trim), mask.trim, { mask.copy(trim = !mask.trim) }),
        )
        items.forEach { (label, checked, toggle) ->
            Surface(
                onClick = { onChange(toggle()) },
                shape = RoundedCornerShape(8.dp),
                color = if (checked) ext.primarySoft else cs.surfaceVariant,
                border = BorderStroke(1.dp, if (checked) ext.primaryBorder else ext.hairline),
            ) {
                Text(
                    text = label,
                    style = MaterialTheme.typography.labelMedium,
                    color = if (checked) cs.primary else cs.onSurfaceVariant,
                    modifier = Modifier.padding(horizontal = 10.dp, vertical = 6.dp),
                )
            }
        }
    }
}

@Composable
private fun PasteRecipeDialog(
    sourceName: String,
    onConfirm: (RecipePasteMask) -> Unit,
    onDismiss: () -> Unit,
) {
    val cs = MaterialTheme.colorScheme
    var mask by remember { mutableStateOf(RecipePasteMask()) }
    AlertDialog(
        onDismissRequest = onDismiss,
        containerColor = cs.surface,
        title = { Text(stringResource(R.string.studio_recipe_paste_title)) },
        text = {
            Column(verticalArrangement = Arrangement.spacedBy(10.dp)) {
                Text(
                    text = stringResource(R.string.studio_recipe_paste_source, sourceName),
                    style = MaterialTheme.typography.bodySmall,
                    color = cs.onSurfaceVariant,
                )
                RecipeMaskSelector(mask = mask, onChange = { mask = it })
            }
        },
        confirmButton = {
            TextButton(
                onClick = { onConfirm(mask) },
                enabled = !mask.isEmpty,
            ) {
                Text(stringResource(R.string.studio_recipe_paste_apply), color = cs.primary)
            }
        },
        dismissButton = {
            TextButton(onClick = onDismiss) {
                Text(stringResource(R.string.btn_cancel))
            }
        },
    )
}

@Composable
private fun ImportRecipeSidecarDialog(
    sidecar: RecipeSidecar,
    lutMatch: LutMatchStatus,
    batchCount: Int,
    onApplyCurrent: (RecipePasteMask) -> Unit,
    onApplyAll: (RecipePasteMask) -> Unit,
    onSavePreset: () -> Unit,
    onDismiss: () -> Unit,
) {
    val cs = MaterialTheme.colorScheme
    val ext = DarkroomTheme.colors
    var mask by remember { mutableStateOf(RecipePasteMask()) }
    val displayName = sidecar.name.ifBlank { stringResource(R.string.studio_recipe_unnamed) }

    AlertDialog(
        onDismissRequest = onDismiss,
        containerColor = cs.surface,
        title = { Text(stringResource(R.string.studio_recipe_import_dialog_title, displayName)) },
        text = {
            Column(verticalArrangement = Arrangement.spacedBy(10.dp)) {
                val src = sidecar.sourceClip
                val metaParts = buildList {
                    add("v${sidecar.schemaVersion}")
                    sidecar.cubeMeta?.let { add("${it.gridSize}³ ${it.space}") }
                    if (src != null && src.displayName.isNotBlank()) add(src.displayName)
                }
                Text(
                    text = metaParts.joinToString(" · "),
                    style = MonoSpecStyle,
                    color = cs.onSurfaceVariant,
                )
                if (lutMatch == LutMatchStatus.MATCHED) {
                    StatusBadge(stringResource(R.string.studio_recipe_lut_matched), BadgeTone.DONE)
                } else if (lutMatch == LutMatchStatus.MISSING_OR_DIFFERENT) {
                    val lutLabel = sidecar.lut?.title ?: "LUT"
                    Text(
                        text = stringResource(R.string.studio_recipe_lut_mismatch, lutLabel),
                        style = MaterialTheme.typography.labelSmall,
                        color = cs.tertiary,
                    )
                }
                StudioSectionLabel(stringResource(R.string.studio_recipe_select_attrs))
                RecipeMaskSelector(mask = mask, onChange = { mask = it })
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                ) {
                    Surface(
                        onClick = onSavePreset,
                        shape = RoundedCornerShape(8.dp),
                        color = cs.surfaceVariant,
                        border = BorderStroke(1.dp, ext.hairline),
                        modifier = Modifier.weight(1f),
                    ) {
                        Text(
                            text = stringResource(R.string.studio_recipe_save_as_preset),
                            style = MaterialTheme.typography.labelMedium,
                            color = cs.onSurface,
                            modifier = Modifier.padding(horizontal = 10.dp, vertical = 7.dp),
                        )
                    }
                    if (batchCount > 1) {
                        Surface(
                            onClick = { if (!mask.isEmpty) onApplyAll(mask) },
                            enabled = !mask.isEmpty,
                            shape = RoundedCornerShape(8.dp),
                            color = ext.primarySoft,
                            border = BorderStroke(1.dp, ext.primaryBorder),
                            modifier = Modifier.weight(1f),
                        ) {
                            Text(
                                text = stringResource(R.string.studio_recipe_apply_all_btn, batchCount),
                                style = MaterialTheme.typography.labelMedium,
                                color = cs.primary,
                                modifier = Modifier.padding(horizontal = 10.dp, vertical = 7.dp),
                            )
                        }
                    }
                }
            }
        },
        confirmButton = {
            TextButton(
                onClick = { onApplyCurrent(mask) },
                enabled = !mask.isEmpty,
            ) {
                Text(stringResource(R.string.studio_recipe_apply_current_btn), color = cs.primary)
            }
        },
        dismissButton = {
            TextButton(onClick = onDismiss) {
                Text(stringResource(R.string.btn_cancel))
            }
        },
    )
}

private fun formatTimecodeUs(us: Long, fps: Double): String {
    if (us < 0L) return "00:00.00"
    val totalSec = us / 1_000_000L
    val m = totalSec / 60L
    val s = totalSec % 60L
    val remUs = us % 1_000_000L
    val safeFps = fps.coerceIn(1.0, 120.0)
    val frame = ((remUs / 1_000_000.0) * safeFps).toInt().coerceIn(0, safeFps.toInt())
    return String.format(Locale.US, "%02d:%02d.%02d", m, s, frame)
}
