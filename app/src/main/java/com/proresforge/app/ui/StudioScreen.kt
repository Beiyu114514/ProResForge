// StudioScreen.kt — Darkroom 实时 60fps 剪辑与调色工作台:
// - 顶部紧凑素材切换条(与转码页共享多选素材,带 RAW/已调色角标);
// - 上区 16:9 GLES 3.0 实时监视器(OES 60fps + RAW/ProRes RGBA16F):
//   支持按住对比原片、A/B 拖动分屏、过曝斑马纹、交互式三分线裁切框、实时示波器浮层(直方图/亮度波形/RGB Parade);
// - 中区播控 + 胶片缩略图裁剪时间线(逐帧步进 ±1F / 拖动入出点手柄 / 实时寻帧);
// - 下区专业暗房工具面板(RAW 线性显影 / 光影 / 色彩 / LUT 与预设与 .cube 导出 / 剪辑与变速 / 构图 / 音频)。
package com.proresforge.app.ui

import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.border
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.SnackbarDuration
import androidx.compose.material3.SnackbarHost
import androidx.compose.material3.SnackbarHostState
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import com.proresforge.app.R
import com.proresforge.app.data.CubeExportSpace
import com.proresforge.app.data.DngMap
import com.proresforge.app.data.RecipeSidecar
import com.proresforge.app.ui.theme.DarkroomTheme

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
