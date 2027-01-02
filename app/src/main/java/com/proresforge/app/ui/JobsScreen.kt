// JobsScreen.kt — Darkroom 实时任务队列页:
// - 当前运行任务高亮为实时遥测主卡(脉动指示点 / 大号等宽进度 / 四段管线步进 / 帧数·速率·耗时三格读数);
// - 排队中与本次已结束分组展示,完成项展示体积压缩率(-XX%)与就地打开/分享;
// - 全部取消与清理终态已收敛至 AppNav 顶栏,空态提供一键跳转转码工作台。
package com.proresforge.app.ui

import androidx.compose.animation.core.RepeatMode
import androidx.compose.animation.core.animateFloat
import androidx.compose.animation.core.animateFloatAsState
import androidx.compose.animation.core.infiniteRepeatable
import androidx.compose.animation.core.rememberInfiniteTransition
import androidx.compose.animation.core.tween
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableLongStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.alpha
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.StrokeCap
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import com.proresforge.app.R
import com.proresforge.app.data.FormatCatalog
import com.proresforge.app.data.JobRecord
import com.proresforge.app.data.JobState
import com.proresforge.app.data.OutFormat
import com.proresforge.app.engine.JobBus
import com.proresforge.app.ui.theme.DarkroomTheme
import com.proresforge.app.ui.theme.MonoSpecStyle
import com.proresforge.app.ui.theme.TelemetryHeroStyle
import com.proresforge.app.ui.theme.TelemetryValueStyle
import java.util.Locale
import kotlinx.coroutines.delay

@Composable
fun JobsScreen(
    modifier: Modifier = Modifier,
    onOpenStudio: () -> Unit = {},
) {
    val jobs by JobBus.jobs.collectAsStateWithLifecycle()
    val currentId by JobBus.currentId.collectAsStateWithLifecycle()

    val running = remember(jobs) {
        jobs.values.filter { it.state == JobState.RUNNING }.sortedBy { it.startedAt }
    }
    val queued = remember(jobs) {
        jobs.values.filter { it.state == JobState.QUEUED }
    }
    val finished = remember(jobs) {
        jobs.values.filter {
            it.state == JobState.DONE || it.state == JobState.FAILED || it.state == JobState.CANCELLED
        }.sortedByDescending { it.endedAt }
    }

    // 仅在有运行中任务时每秒刷一次时钟,让已耗时与实时速率平滑更新
    var nowMs by remember { mutableLongStateOf(System.currentTimeMillis()) }
    val hasRunning = running.isNotEmpty()
    LaunchedEffect(hasRunning) {
        while (hasRunning) {
            nowMs = System.currentTimeMillis()
            delay(1000L)
        }
    }

    Box(modifier.fillMaxSize()) {
        if (jobs.isEmpty()) {
            EmptyStateView(
                iconRes = R.drawable.ic_nav_jobs,
                title = stringResource(R.string.jobs_empty_title),
                description = stringResource(R.string.jobs_empty_desc),
                actionLabel = stringResource(R.string.btn_go_studio),
                onAction = onOpenStudio,
                modifier = Modifier.align(Alignment.Center),
            )
        } else {
            LazyColumn(
                modifier = Modifier.fillMaxSize(),
                contentPadding = PaddingValues(horizontal = 16.dp, vertical = 12.dp),
                verticalArrangement = Arrangement.spacedBy(10.dp),
            ) {
                items(running, key = { "run_${it.id}" }) { job ->
                    HeroRunningJobCard(
                        job = job,
                        isCurrent = job.id == currentId,
                        nowMs = nowMs,
                        onCancel = { JobBus.cancel(job.id) },
                    )
                }

                if (queued.isNotEmpty()) {
                    item(key = "head_queued") {
                        SectionGroupHeader(
                            title = stringResource(R.string.job_state_queued),
                            count = queued.size,
                        )
                    }
                    items(queued, key = { "q_${it.id}" }) { job ->
                        QueuedJobCard(
                            job = job,
                            onCancel = { JobBus.cancel(job.id) },
                        )
                    }
                }

                if (finished.isNotEmpty()) {
                    item(key = "head_finished") {
                        SectionGroupHeader(
                            title = stringResource(R.string.jobs_finished_section),
                            count = finished.size,
                        )
                    }
                    items(finished, key = { "fin_${it.id}" }) { job ->
                        FinishedJobCard(job = job)
                    }
                }
            }
        }
    }
}

@Composable
private fun SectionGroupHeader(title: String, count: Int) {
    val ext = DarkroomTheme.colors
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .padding(top = 4.dp, bottom = 2.dp),
        horizontalArrangement = Arrangement.SpaceBetween,
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Text(
            text = title,
            style = MaterialTheme.typography.labelMedium,
            color = ext.textMuted,
        )
        Text(
            text = count.toString(),
            style = MonoSpecStyle,
            color = ext.textMuted,
        )
    }
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun HeroRunningJobCard(
    job: JobRecord,
    isCurrent: Boolean,
    nowMs: Long,
    onCancel: () -> Unit,
) {
    val cs = MaterialTheme.colorScheme
    val ext = DarkroomTheme.colors
    val vcodec = FormatCatalog.spec(job.spec.format).vcodec
    val pulseTransition = rememberInfiniteTransition(label = "live_pulse")
    val pulseAlpha by pulseTransition.animateFloat(
        initialValue = 1f,
        targetValue = 0.3f,
        animationSpec = infiniteRepeatable(tween(900), RepeatMode.Reverse),
        label = "pulse_alpha",
    )

    val animatedProgress by animateFloatAsState(
        targetValue = if (job.pct in 0..100) job.pct / 100f else 0f,
        animationSpec = tween(durationMillis = 260),
        label = "job_progress",
    )

    val elapsedMs = if (job.startedAt > 0L) (nowMs - job.startedAt).coerceAtLeast(0L) else 0L
    val fpsRateText = if (job.frame > 0L && elapsedMs >= 1000L) {
        "%.1f fps".format(Locale.US, job.frame.toDouble() / (elapsedMs / 1000.0))
    } else {
        "-"
    }
    val stageIndex = stageOrdinal(job.stage)

    Surface(
        modifier = Modifier.fillMaxWidth(),
        shape = RoundedCornerShape(16.dp),
        color = cs.surface,
        border = BorderStroke(1.dp, ext.primaryBorder),
    ) {
        Column(
            modifier = Modifier
                .background(
                    Brush.verticalGradient(
                        colors = listOf(ext.primarySoft.copy(alpha = 0.55f), Color.Transparent),
                    ),
                )
                .padding(14.dp),
            verticalArrangement = Arrangement.spacedBy(10.dp),
        ) {
            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.SpaceBetween,
                verticalAlignment = Alignment.Top,
            ) {
                Column(Modifier.weight(1f)) {
                    Row(
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(6.dp),
                    ) {
                        Box(
                            modifier = Modifier
                                .size(7.dp)
                                .alpha(pulseAlpha)
                                .clip(CircleShape)
                                .background(cs.primary),
                        )
                        Text(
                            text = if (isCurrent) {
                                stringResource(
                                    R.string.job_state_current,
                                    stringResource(R.string.job_state_running),
                                )
                            } else {
                                stringResource(R.string.job_state_running)
                            },
                            style = MaterialTheme.typography.labelMedium,
                            color = cs.primary,
                        )
                        MonoSpecPill(vcodec)
                    }
                    Spacer(Modifier.height(5.dp))
                    Text(
                        text = job.spec.inputName,
                        style = MaterialTheme.typography.titleSmall,
                        color = cs.onSurface,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                    Text(
                        text = "→ ${job.spec.outputName}",
                        style = MonoSpecStyle,
                        color = cs.onSurfaceVariant,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                }
                Spacer(Modifier.width(10.dp))
                Text(
                    text = if (job.pct in 0..100) "${job.pct}%" else stringResource(R.string.progress_indeterminate),
                    style = TelemetryHeroStyle,
                    color = cs.primary,
                )
            }

            // 平滑进度条
            if (job.pct in 0..100) {
                LinearProgressIndicator(
                    progress = { animatedProgress },
                    modifier = Modifier
                        .fillMaxWidth()
                        .height(6.dp),
                    color = cs.primary,
                    trackColor = cs.surfaceContainerHighest,
                    strokeCap = StrokeCap.Round,
                )
            } else {
                LinearProgressIndicator(
                    modifier = Modifier
                        .fillMaxWidth()
                        .height(6.dp),
                    color = cs.primary,
                    trackColor = cs.surfaceContainerHighest,
                    strokeCap = StrokeCap.Round,
                )
            }

            // 四段转码管线步进器(初始化 → 转码中 → 音频 → 收尾)
            val steps = listOf(
                stringResource(R.string.stage_init),
                stringResource(R.string.stage_decode),
                stringResource(R.string.stage_audio),
                stringResource(R.string.stage_finalize),
            )
            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.spacedBy(5.dp),
            ) {
                steps.forEachIndexed { idx, label ->
                    val barColor = when {
                        idx < stageIndex -> ext.done
                        idx == stageIndex -> cs.primary
                        else -> cs.surfaceContainerHighest
                    }
                    val textColor = when {
                        idx < stageIndex -> ext.done
                        idx == stageIndex -> cs.primary
                        else -> ext.textMuted
                    }
                    Column(
                        modifier = Modifier.weight(1f),
                        horizontalAlignment = Alignment.CenterHorizontally,
                        verticalArrangement = Arrangement.spacedBy(4.dp),
                    ) {
                        Box(
                            modifier = Modifier
                                .fillMaxWidth()
                                .height(3.dp)
                                .clip(CircleShape)
                                .background(barColor),
                        )
                        Text(
                            text = label,
                            style = MaterialTheme.typography.labelSmall.copy(
                                fontWeight = if (idx == stageIndex) FontWeight.SemiBold else FontWeight.Normal,
                            ),
                            color = textColor,
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                            textAlign = TextAlign.Center,
                        )
                    }
                }
            }

            // 遥测三格读数(帧进度 / 实时速率 / 已耗时)
            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.spacedBy(6.dp),
            ) {
                TelemetryCell(
                    label = stringResource(R.string.telemetry_frames),
                    value = frameText(job.frame, job.totalFrames),
                    modifier = Modifier.weight(1f),
                )
                TelemetryCell(
                    label = stringResource(R.string.telemetry_speed),
                    value = fpsRateText,
                    modifier = Modifier.weight(1f),
                )
                TelemetryCell(
                    label = stringResource(R.string.telemetry_elapsed),
                    value = formatDurationMs(elapsedMs),
                    modifier = Modifier.weight(1f),
                )
            }

            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.SpaceBetween,
                verticalAlignment = Alignment.CenterVertically,
            ) {
                FlowRow(
                    modifier = Modifier.weight(1f),
                    horizontalArrangement = Arrangement.spacedBy(6.dp),
                    verticalArrangement = Arrangement.spacedBy(4.dp),
                ) {
                    val fmtTag = stringResource(job.spec.format.labelRes) +
                        if (job.spec.format == OutFormat.H265 && job.spec.tenBit) " 10b" else ""
                    MonoSpecPill(fmtTag)
                    if (!job.spec.lutName.isNullOrEmpty()) {
                        StatusBadge(
                            text = "LUT ${(job.spec.lutIntensity * 100).toInt()}%",
                            tone = BadgeTone.PRIMARY,
                            mono = true,
                        )
                    }
                    if (!job.spec.editRecipe.grade.isIdentity) {
                        StatusBadge(text = stringResource(R.string.studio_graded_badge), tone = BadgeTone.PRIMARY)
                    }
                    if (job.spec.editRecipe.clip.hasTrim) {
                        StatusBadge(text = stringResource(R.string.studio_trimmed_badge), tone = BadgeTone.INFO)
                    }
                }
                Spacer(Modifier.width(8.dp))
                Surface(
                    onClick = onCancel,
                    shape = RoundedCornerShape(9.dp),
                    color = ext.errorSoft,
                    border = BorderStroke(1.dp, ext.errorBorder),
                ) {
                    Text(
                        text = stringResource(R.string.btn_cancel),
                        style = MaterialTheme.typography.labelMedium,
                        color = cs.error,
                        modifier = Modifier.padding(horizontal = 11.dp, vertical = 6.dp),
                    )
                }
            }
        }
    }
}

@Composable
private fun TelemetryCell(label: String, value: String, modifier: Modifier = Modifier) {
    val cs = MaterialTheme.colorScheme
    val ext = DarkroomTheme.colors
    Column(
        modifier = modifier
            .clip(RoundedCornerShape(9.dp))
            .background(cs.background)
            .border(1.dp, ext.hairline, RoundedCornerShape(9.dp))
            .padding(horizontal = 8.dp, vertical = 7.dp),
    ) {
        Text(
            text = label,
            style = MaterialTheme.typography.labelSmall,
            color = ext.textMuted,
            maxLines = 1,
        )
        Spacer(Modifier.height(2.dp))
        Text(
            text = value,
            style = TelemetryValueStyle,
            color = cs.onSurface,
            maxLines = 1,
            overflow = TextOverflow.Ellipsis,
        )
    }
}

@Composable
private fun QueuedJobCard(job: JobRecord, onCancel: () -> Unit) {
    val cs = MaterialTheme.colorScheme
    ForgeCard(contentPadding = PaddingValues(horizontal = 13.dp, vertical = 11.dp)) {
        Row(
            modifier = Modifier.fillMaxWidth(),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            Column(Modifier.weight(1f)) {
                Text(
                    text = job.spec.inputName,
                    style = MaterialTheme.typography.titleSmall,
                    color = cs.onSurface,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
                Text(
                    text = "→ ${job.spec.outputName}",
                    style = MonoSpecStyle,
                    color = cs.onSurfaceVariant,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
            }
            TextButton(
                onClick = onCancel,
                contentPadding = PaddingValues(horizontal = 8.dp, vertical = 4.dp),
            ) {
                Text(
                    text = stringResource(R.string.btn_cancel),
                    color = cs.error,
                    style = MaterialTheme.typography.labelMedium,
                )
            }
        }
        Spacer(Modifier.height(6.dp))
        Row(
            horizontalArrangement = Arrangement.spacedBy(6.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            StatusBadge(text = stringResource(R.string.job_state_queued), tone = BadgeTone.NEUTRAL)
            MonoSpecPill(stringResource(job.spec.format.labelRes))
            if (!job.spec.lutName.isNullOrEmpty()) {
                StatusBadge(
                    text = "LUT ${(job.spec.lutIntensity * 100).toInt()}%",
                    tone = BadgeTone.PRIMARY,
                    mono = true,
                )
            }
            if (!job.spec.editRecipe.isIdentity) {
                StatusBadge(text = stringResource(R.string.studio_edited_badge), tone = BadgeTone.INFO)
            }
        }
    }
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun FinishedJobCard(job: JobRecord) {
    val context = LocalContext.current
    val cs = MaterialTheme.colorScheme
    val ext = DarkroomTheme.colors
    val isDone = job.state == JobState.DONE
    val isFailed = job.state == JobState.FAILED
    val savedPct = if (isDone) compressionSavedPct(job.inSize, job.outSize) else null

    ForgeCard(contentPadding = PaddingValues(13.dp)) {
        Row(
            modifier = Modifier.fillMaxWidth(),
            horizontalArrangement = Arrangement.SpaceBetween,
            verticalAlignment = Alignment.Top,
        ) {
            Column(Modifier.weight(1f)) {
                Text(
                    text = job.spec.inputName,
                    style = MaterialTheme.typography.titleSmall,
                    color = cs.onSurface,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
                Text(
                    text = "→ ${job.spec.outputName}",
                    style = MonoSpecStyle,
                    color = cs.onSurfaceVariant,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
            }
            Spacer(Modifier.width(8.dp))
            StatusBadge(
                text = jobStateLabel(job.state),
                tone = when {
                    isDone -> BadgeTone.DONE
                    isFailed -> BadgeTone.ERROR
                    else -> BadgeTone.NEUTRAL
                },
            )
        }

        Spacer(Modifier.height(8.dp))
        FlowRow(
            horizontalArrangement = Arrangement.spacedBy(6.dp),
            verticalArrangement = Arrangement.spacedBy(6.dp),
        ) {
            MonoSpecPill(stringResource(job.spec.format.labelRes))
            if (savedPct != null) {
                StatusBadge(
                    text = stringResource(R.string.saved_size_pct, savedPct),
                    tone = BadgeTone.DONE,
                    mono = true,
                )
            }
            if (isDone) {
                MonoSpecPill("${formatSize(job.inSize)} → ${formatSize(job.outSize)}")
                MonoSpecPill(formatDurationMs(job.durationMs))
            } else if (job.startedAt > 0L) {
                MonoSpecPill(formatClock(job.startedAt))
            }
        }

        val error = job.error
        if (!isDone && !error.isNullOrEmpty()) {
            Spacer(Modifier.height(8.dp))
            InlineAlertBanner(message = error, tone = BadgeTone.ERROR)
        }

        if (isDone) {
            Spacer(Modifier.height(10.dp))
            HorizontalDivider(thickness = 1.dp, color = ext.hairline)
            Spacer(Modifier.height(8.dp))
            Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                CompactTonalActionButton(
                    iconRes = R.drawable.ic_play,
                    label = stringResource(R.string.open),
                    onClick = {
                        openOutputUri(context, job.spec.outputUri.toString(), job.spec.format.mime)
                    },
                )
                CompactTonalActionButton(
                    iconRes = R.drawable.ic_share,
                    label = stringResource(R.string.share),
                    onClick = {
                        shareOutputUri(
                            context,
                            job.spec.outputUri.toString(),
                            job.spec.format.mime,
                            job.spec.outputName,
                        )
                    },
                )
            }
        }
    }
}

@Composable
internal fun CompactTonalActionButton(
    iconRes: Int,
    label: String,
    primary: Boolean = false,
    onClick: () -> Unit,
    modifier: Modifier = Modifier,
) {
    val cs = MaterialTheme.colorScheme
    val ext = DarkroomTheme.colors
    Surface(
        onClick = onClick,
        modifier = modifier,
        shape = RoundedCornerShape(9.dp),
        color = if (primary) cs.primary else cs.surfaceVariant,
        border = if (primary) null else BorderStroke(1.dp, ext.hairline),
    ) {
        Row(
            modifier = Modifier.padding(horizontal = 11.dp, vertical = 7.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(5.dp),
        ) {
            Icon(
                painter = painterResource(iconRes),
                contentDescription = null,
                tint = if (primary) cs.onPrimary else cs.onSurface,
                modifier = Modifier.size(14.dp),
            )
            Text(
                text = label,
                style = MaterialTheme.typography.labelMedium,
                color = if (primary) cs.onPrimary else cs.onSurface,
            )
        }
    }
}

@Composable
private fun jobStateLabel(state: JobState): String = stringResource(
    when (state) {
        JobState.QUEUED -> R.string.job_state_queued
        JobState.RUNNING -> R.string.job_state_running
        JobState.DONE -> R.string.job_state_done
        JobState.FAILED -> R.string.job_state_failed
        JobState.CANCELLED -> R.string.job_state_cancelled
    },
)

private fun stageOrdinal(stage: String): Int = when (stage) {
    "init" -> 0
    "decode" -> 1
    "audio" -> 2
    "finalize" -> 3
    "done" -> 4
    else -> 0
}

private fun frameText(frame: Long, totalFrames: Long): String =
    if (totalFrames > 0) "$frame/$totalFrames" else "-"
