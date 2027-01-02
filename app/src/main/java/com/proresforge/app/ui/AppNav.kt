// AppNav.kt — Darkroom 应用外壳:
// - 统一单层 TopAppBar(品牌标识 / 剪辑台撤销与导出 / 活跃任务计数 / 顶栏轻量动作 / 全局设置入口);
// - 底部 4 Tab(转码 / 剪辑 / 任务 / 历史)配定制电影感图标 + 任务 Tab 实时活跃徽标 + Crossfade 过渡;
// - 全局设置底部抽屉收敛外观主题切换、运行日志预览与分享、开源许可与隐私声明。
package com.proresforge.app.ui

import android.content.Context
import android.content.Intent
import android.widget.Toast
import androidx.annotation.DrawableRes
import androidx.annotation.StringRes
import androidx.compose.animation.Crossfade
import androidx.compose.animation.core.tween
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Badge
import androidx.compose.material3.BadgedBox
import androidx.compose.material3.BottomSheetDefaults
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.ModalBottomSheet
import androidx.compose.material3.NavigationBar
import androidx.compose.material3.NavigationBarItem
import androidx.compose.material3.NavigationBarItemDefaults
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TopAppBar
import androidx.compose.material3.TopAppBarDefaults
import androidx.compose.material3.rememberModalBottomSheetState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import androidx.lifecycle.viewmodel.compose.viewModel
import com.proresforge.app.R
import com.proresforge.app.data.AppThemeMode
import com.proresforge.app.data.JobState
import com.proresforge.app.data.JobStore
import com.proresforge.app.engine.AppLog
import com.proresforge.app.engine.JobBus
import com.proresforge.app.ui.theme.DarkroomTheme
import com.proresforge.app.ui.theme.MonoSpecStyle
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

private data class NavItem(
    @StringRes val labelRes: Int,
    @DrawableRes val iconRes: Int,
    val index: Int,
)

@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun AppNav(
    themeMode: AppThemeMode = AppThemeMode.DARK,
    onThemeModeChange: (AppThemeMode) -> Unit = {},
) {
    // rememberSaveable:旋转/进程死亡后停在用户上次看的 Tab
    var tab by rememberSaveable { mutableIntStateOf(0) }
    var showSettings by remember { mutableStateOf(false) }
    var showLogs by remember { mutableStateOf(false) }
    var showLicenses by remember { mutableStateOf(false) }
    var showCancelAllConfirm by remember { mutableStateOf(false) }
    var showClearHistoryConfirm by remember { mutableStateOf(false) }
    var showExportCubeDialog by remember { mutableStateOf(false) }

    val context = LocalContext.current
    val scope = rememberCoroutineScope()
    val fontScale = LocalDensity.current.fontScale
    val cs = MaterialTheme.colorScheme
    val ext = DarkroomTheme.colors

    // Activity 级共享 HomeViewModel 与 StudioViewModel: 转码页/剪辑页/历史页无缝互通
    val homeVm: HomeViewModel = viewModel()
    val studioVm: StudioViewModel = viewModel()
    val homeState by homeVm.state.collectAsStateWithLifecycle()
    val studioState by studioVm.state.collectAsStateWithLifecycle()
    val jobs by JobBus.jobs.collectAsStateWithLifecycle()
    val jobStore = remember(context) { JobStore.get(context) }
    val history by jobStore.history.collectAsStateWithLifecycle()

    val activeJobCount = remember(jobs) {
        jobs.values.count { it.state == JobState.RUNNING || it.state == JobState.QUEUED }
    }
    val hasFinishedJobs = remember(jobs) {
        jobs.values.any {
            it.state == JobState.DONE || it.state == JobState.FAILED || it.state == JobState.CANCELLED
        }
    }

    val items = remember {
        listOf(
            NavItem(R.string.tab_transcode, R.drawable.ic_nav_studio, 0),
            NavItem(R.string.tab_edit, R.drawable.ic_nav_edit, 1),
            NavItem(R.string.tab_jobs, R.drawable.ic_nav_jobs, 2),
            NavItem(R.string.tab_history, R.drawable.ic_nav_history, 3),
        )
    }

    Scaffold(
        containerColor = cs.background,
        topBar = {
            Column {
                TopAppBar(
                    title = {
                        when (tab) {
                            0 -> Row(
                                verticalAlignment = Alignment.CenterVertically,
                                horizontalArrangement = Arrangement.spacedBy(10.dp),
                            ) {
                                Box(
                                    modifier = Modifier
                                        .size(30.dp)
                                        .clip(RoundedCornerShape(8.dp))
                                        .background(Color(0xFF0E1116))
                                        .border(1.dp, ext.primaryBorder, RoundedCornerShape(8.dp)),
                                    contentAlignment = Alignment.Center,
                                ) {
                                    Icon(
                                        painter = painterResource(R.drawable.ic_launcher_foreground),
                                        contentDescription = null,
                                        tint = Color.Unspecified,
                                        modifier = Modifier.size(30.dp),
                                    )
                                }
                                Column {
                                    Text(
                                        text = stringResource(R.string.app_name),
                                        style = MaterialTheme.typography.titleLarge,
                                        maxLines = 1,
                                        overflow = TextOverflow.Ellipsis,
                                    )
                                    // U-04:字体缩放 ≥1.3 倍时隐藏副标题,防止撑破顶栏被裁切
                                    if (fontScale < 1.3f) {
                                        Text(
                                            text = stringResource(R.string.app_tagline),
                                            style = MaterialTheme.typography.labelSmall,
                                            color = cs.onSurfaceVariant,
                                            maxLines = 1,
                                            overflow = TextOverflow.Ellipsis,
                                        )
                                    }
                                }
                            }

                            1 -> Row(
                                verticalAlignment = Alignment.CenterVertically,
                                horizontalArrangement = Arrangement.spacedBy(8.dp),
                            ) {
                                Text(
                                    text = stringResource(R.string.studio_title),
                                    style = MaterialTheme.typography.titleLarge,
                                    maxLines = 1,
                                    overflow = TextOverflow.Ellipsis,
                                )
                            }

                            2 -> Row(
                                verticalAlignment = Alignment.CenterVertically,
                                horizontalArrangement = Arrangement.spacedBy(8.dp),
                            ) {
                                Text(
                                    text = stringResource(R.string.tab_jobs),
                                    style = MaterialTheme.typography.titleLarge,
                                    maxLines = 1,
                                    overflow = TextOverflow.Ellipsis,
                                )
                                if (activeJobCount > 0) {
                                    StatusBadge(
                                        text = activeJobCount.toString(),
                                        tone = BadgeTone.PRIMARY,
                                        mono = true,
                                    )
                                }
                            }

                            else -> Row(
                                verticalAlignment = Alignment.CenterVertically,
                                horizontalArrangement = Arrangement.spacedBy(8.dp),
                            ) {
                                Text(
                                    text = stringResource(R.string.tab_history),
                                    style = MaterialTheme.typography.titleLarge,
                                    maxLines = 1,
                                    overflow = TextOverflow.Ellipsis,
                                )
                                if (history.isNotEmpty()) {
                                    StatusBadge(
                                        text = history.size.toString(),
                                        tone = BadgeTone.NEUTRAL,
                                        mono = true,
                                    )
                                }
                            }
                        }
                    },
                    actions = {
                        if (tab == 1 && studioState.activeUri != null) {
                            IconButton(
                                onClick = studioVm::undo,
                                enabled = studioState.canUndo,
                            ) {
                                Icon(
                                    painter = painterResource(R.drawable.ic_undo),
                                    contentDescription = stringResource(R.string.studio_undo),
                                    tint = if (studioState.canUndo) cs.onSurface else ext.textMuted.copy(alpha = 0.4f),
                                    modifier = Modifier.size(19.dp),
                                )
                            }
                            IconButton(
                                onClick = studioVm::redo,
                                enabled = studioState.canRedo,
                            ) {
                                Icon(
                                    painter = painterResource(R.drawable.ic_redo),
                                    contentDescription = stringResource(R.string.studio_redo),
                                    tint = if (studioState.canRedo) cs.onSurface else ext.textMuted.copy(alpha = 0.4f),
                                    modifier = Modifier.size(19.dp),
                                )
                            }
                            IconButton(onClick = { showExportCubeDialog = true }) {
                                Icon(
                                    painter = painterResource(R.drawable.ic_download),
                                    contentDescription = stringResource(R.string.studio_export_cube),
                                    tint = cs.onSurfaceVariant,
                                    modifier = Modifier.size(19.dp),
                                )
                            }
                            TextButton(
                                onClick = {
                                    val active = studioState.activeUri ?: return@TextButton
                                    if (homeState.outputDirName == null) {
                                        Toast.makeText(
                                            context,
                                            context.getString(R.string.studio_no_output_dir_hint),
                                            Toast.LENGTH_SHORT,
                                        ).show()
                                        tab = 0
                                    } else {
                                        studioVm.pausePlayback()
                                        homeVm.startTranscode(onlyUri = active)
                                        tab = 2
                                    }
                                },
                                enabled = !homeState.busy && studioState.facts != null,
                            ) {
                                Text(
                                    text = stringResource(R.string.studio_export_video),
                                    color = cs.primary,
                                    style = MaterialTheme.typography.labelLarge,
                                )
                            }
                        } else if (tab == 2) {
                            if (activeJobCount > 0) {
                                TextButton(onClick = { showCancelAllConfirm = true }) {
                                    Text(
                                        text = stringResource(R.string.btn_cancel_all),
                                        color = cs.error,
                                        style = MaterialTheme.typography.labelLarge,
                                    )
                                }
                            }
                            if (hasFinishedJobs) {
                                TextButton(onClick = { JobBus.clearFinished() }) {
                                    Text(
                                        text = stringResource(R.string.btn_clear_finished_short),
                                        color = cs.onSurfaceVariant,
                                        style = MaterialTheme.typography.labelLarge,
                                    )
                                }
                            }
                        } else if (tab == 3 && history.isNotEmpty()) {
                            TextButton(onClick = { showClearHistoryConfirm = true }) {
                                Text(
                                    text = stringResource(R.string.btn_clear_history_short),
                                    color = cs.error,
                                    style = MaterialTheme.typography.labelLarge,
                                )
                            }
                        }
                        IconButton(onClick = { showSettings = true }) {
                            Icon(
                                painter = painterResource(R.drawable.ic_settings),
                                contentDescription = stringResource(R.string.settings_title),
                                tint = cs.onSurfaceVariant,
                                modifier = Modifier.size(20.dp),
                            )
                        }
                    },
                    colors = TopAppBarDefaults.topAppBarColors(
                        containerColor = cs.background,
                        titleContentColor = cs.onSurface,
                    ),
                )
                HorizontalDivider(thickness = 1.dp, color = ext.hairline)
            }
        },
        bottomBar = {
            Column {
                HorizontalDivider(thickness = 1.dp, color = ext.hairline)
                NavigationBar(
                    containerColor = ext.navBarSurface,
                    tonalElevation = 0.dp,
                ) {
                    items.forEach { item ->
                        val selected = tab == item.index
                        NavigationBarItem(
                            selected = selected,
                            onClick = { tab = item.index },
                            icon = {
                                if (item.index == 2 && activeJobCount > 0) {
                                    BadgedBox(
                                        badge = {
                                            Badge(
                                                containerColor = cs.primary,
                                                contentColor = cs.onPrimary,
                                            ) {
                                                Text(
                                                    text = if (activeJobCount > 99) "99+" else activeJobCount.toString(),
                                                    style = MonoSpecStyle,
                                                )
                                            }
                                        },
                                    ) {
                                        Icon(
                                            painter = painterResource(item.iconRes),
                                            contentDescription = stringResource(item.labelRes),
                                            modifier = Modifier.size(22.dp),
                                        )
                                    }
                                } else {
                                    Icon(
                                        painter = painterResource(item.iconRes),
                                        contentDescription = stringResource(item.labelRes),
                                        modifier = Modifier.size(22.dp),
                                    )
                                }
                            },
                            label = {
                                Text(
                                    text = stringResource(item.labelRes),
                                    style = MaterialTheme.typography.labelSmall,
                                    maxLines = 1,
                                    overflow = TextOverflow.Ellipsis,
                                )
                            },
                            colors = NavigationBarItemDefaults.colors(
                                selectedIconColor = cs.primary,
                                selectedTextColor = cs.primary,
                                unselectedIconColor = ext.textMuted,
                                unselectedTextColor = ext.textMuted,
                                indicatorColor = ext.primarySoft,
                            ),
                        )
                    }
                }
            }
        },
    ) { innerPadding ->
        Box(
            Modifier
                .fillMaxSize()
                .padding(innerPadding),
        ) {
            Crossfade(
                targetState = tab,
                animationSpec = tween(durationMillis = 160),
                label = "tab_crossfade",
            ) { activeTab ->
                when (activeTab) {
                    0 -> HomeScreen(
                        vm = homeVm,
                        onOpenJobs = { tab = 2 },
                        onOpenStudio = { tab = 1 },
                    )

                    1 -> StudioScreen(
                        homeVm = homeVm,
                        studioVm = studioVm,
                        showExportCubeDialog = showExportCubeDialog,
                        onDismissExportCubeDialog = { showExportCubeDialog = false },
                        onRequestExportCubeDialog = { showExportCubeDialog = true },
                    )

                    2 -> JobsScreen(
                        onOpenStudio = { tab = 0 },
                    )

                    else -> HistoryScreen(
                        onReuseRecipe = { item ->
                            homeVm.applyHistoryRecipe(item)
                            tab = 0
                        },
                    )
                }
            }
        }
    }

    // 全局设置抽屉(外观主题 / 日志 / 开源许可)
    if (showSettings) {
        GlobalSettingsSheet(
            themeMode = themeMode,
            onThemeModeChange = onThemeModeChange,
            onOpenLogs = {
                showSettings = false
                showLogs = true
            },
            onOpenLicenses = {
                showSettings = false
                showLicenses = true
            },
            onDismiss = { showSettings = false },
        )
    }

    if (showLogs) {
        DiagnosticLogsSheet(
            onShare = {
                showLogs = false
                shareLogs(context)
            },
            onDismiss = { showLogs = false },
        )
    }

    if (showLicenses) {
        LicensesDialog(onDismiss = { showLicenses = false })
    }

    if (showCancelAllConfirm) {
        AlertDialog(
            onDismissRequest = { showCancelAllConfirm = false },
            containerColor = cs.surface,
            title = { Text(stringResource(R.string.cancel_all_title)) },
            text = { Text(stringResource(R.string.cancel_all_message)) },
            confirmButton = {
                TextButton(
                    onClick = {
                        showCancelAllConfirm = false
                        JobBus.cancelAll()
                    },
                ) {
                    Text(stringResource(R.string.btn_cancel_all), color = cs.error)
                }
            },
            dismissButton = {
                TextButton(onClick = { showCancelAllConfirm = false }) {
                    Text(stringResource(R.string.history_clear_cancel))
                }
            },
        )
    }

    if (showClearHistoryConfirm) {
        AlertDialog(
            onDismissRequest = { showClearHistoryConfirm = false },
            containerColor = cs.surface,
            title = { Text(stringResource(R.string.history_clear_title)) },
            text = { Text(stringResource(R.string.history_clear_message)) },
            confirmButton = {
                TextButton(
                    onClick = {
                        showClearHistoryConfirm = false
                        scope.launch { jobStore.clear() }
                    },
                ) {
                    Text(stringResource(R.string.history_clear_confirm), color = cs.error)
                }
            },
            dismissButton = {
                TextButton(onClick = { showClearHistoryConfirm = false }) {
                    Text(stringResource(R.string.history_clear_cancel))
                }
            },
        )
    }
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
private fun GlobalSettingsSheet(
    themeMode: AppThemeMode,
    onThemeModeChange: (AppThemeMode) -> Unit,
    onOpenLogs: () -> Unit,
    onOpenLicenses: () -> Unit,
    onDismiss: () -> Unit,
) {
    val cs = MaterialTheme.colorScheme
    val ext = DarkroomTheme.colors
    val sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true)

    ModalBottomSheet(
        onDismissRequest = onDismiss,
        sheetState = sheetState,
        containerColor = cs.surface,
        contentColor = cs.onSurface,
        dragHandle = { BottomSheetDefaults.DragHandle(color = ext.borderStrong) },
    ) {
        Column(
            modifier = Modifier
                .fillMaxWidth()
                .navigationBarsPadding()
                .padding(horizontal = 16.dp, vertical = 4.dp),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            Row(
                modifier = Modifier.fillMaxWidth(),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.SpaceBetween,
            ) {
                Text(
                    text = stringResource(R.string.settings_title),
                    style = MaterialTheme.typography.titleLarge,
                )
                IconButton(onClick = onDismiss) {
                    Icon(
                        painter = painterResource(R.drawable.ic_close),
                        contentDescription = stringResource(R.string.licenses_close),
                        tint = cs.onSurfaceVariant,
                        modifier = Modifier.size(18.dp),
                    )
                }
            }

            Column(verticalArrangement = Arrangement.spacedBy(6.dp)) {
                Text(
                    text = stringResource(R.string.settings_theme_label),
                    style = MaterialTheme.typography.labelMedium,
                    color = cs.onSurfaceVariant,
                )
                val modes = listOf(AppThemeMode.DARK, AppThemeMode.LIGHT, AppThemeMode.SYSTEM)
                DarkroomSegmentedBar(
                    options = listOf(
                        stringResource(R.string.theme_dark),
                        stringResource(R.string.theme_light),
                        stringResource(R.string.theme_system),
                    ),
                    selectedIndex = modes.indexOf(themeMode).coerceAtLeast(0),
                    onSelect = { onThemeModeChange(modes[it]) },
                )
            }

            SettingsSheetRow(
                iconRes = R.drawable.ic_doc,
                iconTint = cs.primary,
                title = stringResource(R.string.settings_logs_title),
                subtitle = stringResource(R.string.settings_logs_sub),
                onClick = onOpenLogs,
            )

            SettingsSheetRow(
                iconRes = R.drawable.ic_shield,
                iconTint = ext.info,
                title = stringResource(R.string.btn_licenses),
                subtitle = stringResource(R.string.settings_licenses_sub),
                onClick = onOpenLicenses,
            )

            Text(
                text = stringResource(R.string.settings_privacy_footer),
                style = MaterialTheme.typography.labelSmall,
                color = ext.textMuted,
                textAlign = TextAlign.Center,
                modifier = Modifier
                    .fillMaxWidth()
                    .padding(top = 4.dp, bottom = 14.dp),
            )
        }
    }
}

@Composable
private fun SettingsSheetRow(
    @DrawableRes iconRes: Int,
    iconTint: Color,
    title: String,
    subtitle: String,
    onClick: () -> Unit,
) {
    val cs = MaterialTheme.colorScheme
    val ext = DarkroomTheme.colors
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .clip(RoundedCornerShape(12.dp))
            .background(cs.surfaceVariant)
            .border(1.dp, ext.hairline, RoundedCornerShape(12.dp))
            .clickable(onClick = onClick)
            .padding(horizontal = 13.dp, vertical = 12.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(11.dp),
    ) {
        Icon(
            painter = painterResource(iconRes),
            contentDescription = null,
            tint = iconTint,
            modifier = Modifier.size(18.dp),
        )
        Column(Modifier.weight(1f)) {
            Text(
                text = title,
                style = MaterialTheme.typography.titleSmall,
                color = cs.onSurface,
            )
            Spacer(Modifier.height(2.dp))
            Text(
                text = subtitle,
                style = MaterialTheme.typography.labelSmall,
                color = cs.onSurfaceVariant,
                maxLines = 2,
                overflow = TextOverflow.Ellipsis,
            )
        }
        Icon(
            painter = painterResource(R.drawable.ic_chevron_right),
            contentDescription = null,
            tint = ext.textMuted,
            modifier = Modifier.size(16.dp),
        )
    }
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
private fun DiagnosticLogsSheet(
    onShare: () -> Unit,
    onDismiss: () -> Unit,
) {
    val context = LocalContext.current
    val cs = MaterialTheme.colorScheme
    val ext = DarkroomTheme.colors
    var logText by remember { mutableStateOf<String?>(null) }

    LaunchedEffect(Unit) {
        logText = withContext(Dispatchers.IO) { AppLog.readRecentLines(context, maxLines = 80) }
    }

    val sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true)
    ModalBottomSheet(
        onDismissRequest = onDismiss,
        sheetState = sheetState,
        containerColor = cs.surface,
        contentColor = cs.onSurface,
        dragHandle = { BottomSheetDefaults.DragHandle(color = ext.borderStrong) },
    ) {
        Column(
            modifier = Modifier
                .fillMaxWidth()
                .navigationBarsPadding()
                .padding(horizontal = 16.dp, vertical = 4.dp),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            Row(
                modifier = Modifier.fillMaxWidth(),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.SpaceBetween,
            ) {
                Text(
                    text = stringResource(R.string.settings_logs_title),
                    style = MaterialTheme.typography.titleLarge,
                )
                IconButton(onClick = onDismiss) {
                    Icon(
                        painter = painterResource(R.drawable.ic_close),
                        contentDescription = stringResource(R.string.licenses_close),
                        tint = cs.onSurfaceVariant,
                        modifier = Modifier.size(18.dp),
                    )
                }
            }

            Box(
                modifier = Modifier
                    .fillMaxWidth()
                    .heightIn(min = 160.dp, max = 320.dp)
                    .clip(RoundedCornerShape(12.dp))
                    .background(cs.background)
                    .border(1.dp, ext.hairline, RoundedCornerShape(12.dp))
                    .verticalScroll(rememberScrollState())
                    .padding(12.dp),
            ) {
                val content = logText
                Text(
                    text = when {
                        content == null -> stringResource(R.string.progress_indeterminate)
                        content.isBlank() -> stringResource(R.string.toast_no_logs)
                        else -> content
                    },
                    style = MaterialTheme.typography.bodySmall,
                    fontFamily = FontFamily.Monospace,
                    color = cs.onSurfaceVariant,
                )
            }

            Button(
                onClick = onShare,
                modifier = Modifier.fillMaxWidth(),
                shape = RoundedCornerShape(11.dp),
                colors = ButtonDefaults.buttonColors(
                    containerColor = cs.primary,
                    contentColor = cs.onPrimary,
                ),
            ) {
                Icon(
                    painter = painterResource(R.drawable.ic_share),
                    contentDescription = null,
                    modifier = Modifier.size(16.dp),
                )
                Spacer(Modifier.width(6.dp))
                Text(stringResource(R.string.btn_share_logs), style = MaterialTheme.typography.labelLarge)
            }
            Spacer(Modifier.height(10.dp))
        }
    }
}

/** 通过系统分享面板发送日志文件(FileProvider,见 AndroidManifest / res/xml/file_paths.xml)。 */
private fun shareLogs(context: Context) {
    val uris = AppLog.logShareUris(context)
    if (uris.isEmpty()) {
        Toast.makeText(context, context.getString(R.string.toast_no_logs), Toast.LENGTH_SHORT).show()
        return
    }
    val send = Intent(Intent.ACTION_SEND_MULTIPLE).apply {
        type = "text/plain"
        putParcelableArrayListExtra(Intent.EXTRA_STREAM, ArrayList(uris))
        addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
    }
    runCatching {
        context.startActivity(Intent.createChooser(send, context.getString(R.string.btn_logs)))
    }.onFailure {
        Toast.makeText(context, context.getString(R.string.toast_share_failed), Toast.LENGTH_SHORT).show()
    }
}
