package com.proresforge.app.data

import android.net.Uri
import kotlinx.serialization.Serializable

/**
 * 待执行队列持久化 DTO（`filesDir/pending_jobs.json`，由 [JobStore] 管理；P2 队列恢复）。
 *
 * 只保存**非终态**（QUEUED / RUNNING）任务的 [JobSpec] 快照：
 * - 正常入队 / 开始执行 / 取消 / 完成都会触发 [com.proresforge.app.engine.JobBus] 的持久化
 *   监听，把当前快照合并写入该文件；
 * - 进程被杀（RUNNING 来不及收尾）或服务被系统销毁后，下次应用启动由
 *   `ProResForgeApp` 读取该文件并恢复为 QUEUED 重新驱动 [com.proresforge.app.engine.TranscodeService]；
 * - 恢复后重新执行的任务输出 fd 以 `rwt` 打开（截断旧半成品），失败/取消路径照常删除输出文档。
 *
 * 字段与 [JobSpec] 一一对应（Uri 存字符串以保证跨进程可序列化）；带默认值的字段
 * 保证旧版 pending_jobs.json 向后兼容。
 */
@Serializable
data class PendingJob(
    val id: String,
    /** 最后一次观测到的状态：QUEUED 或 RUNNING（RUNNING = 进程在任务执行中被终止，恢复后重新排队）。 */
    val state: JobState,
    val inputUri: String,
    val inputName: String,
    val outputUri: String,
    val outputName: String,
    val format: OutFormat,
    val tier: QualityTier,
    val scale: ScaleMode,
    val fps: FpsMode,
    val lutPath: String? = null,
    val lutName: String? = null,
    val lutIntensity: Float = 1f,
    val audio: AudioMode = AudioMode.COPY,
    val tenBit: Boolean = false,
    val faststart: Boolean = true,
    val dngQuality: DngQuality = DngQuality.BALANCED,
    val dngColor: DngColorMode = DngColorMode.CAMERA,
    val dngMap: DngMap = DngMap.NONE,
    val mcrawLensShading: Boolean = true,
    val editRecipe: EditRecipe = EditRecipe(),
) {
    /**
     * 还原为运行期 [JobSpec]（Uri 用 [Uri.parse] 重建；SAF 权限由调用方在选文件时持久化）。
     * [parseUri] 仅用于纯 JVM 单测注入占位 Uri（mockable android.jar 下 `Uri.parse` 返回 null）。
     */
    fun toSpec(parseUri: (String) -> Uri = { Uri.parse(it) }): JobSpec = JobSpec(
        inputUri = parseUri(inputUri),
        inputName = inputName,
        outputUri = parseUri(outputUri),
        outputName = outputName,
        format = format,
        tier = tier,
        scale = scale,
        fps = fps,
        lutPath = lutPath,
        lutName = lutName,
        lutIntensity = lutIntensity,
        audio = audio,
        tenBit = tenBit,
        faststart = faststart,
        dngQuality = dngQuality,
        dngColor = dngColor,
        dngMap = dngMap,
        mcrawLensShading = mcrawLensShading,
        editRecipe = editRecipe,
    )

    companion object {
        /** 从 [JobSpec] 生成持久化快照（只允许非终态任务）。 */
        fun from(id: String, state: JobState, spec: JobSpec): PendingJob {
            require(state == JobState.QUEUED || state == JobState.RUNNING) {
                "PendingJob only persists non-terminal jobs, got $state"
            }
            return PendingJob(
                id = id,
                state = state,
                inputUri = spec.inputUri.toString(),
                inputName = spec.inputName,
                outputUri = spec.outputUri.toString(),
                outputName = spec.outputName,
                format = spec.format,
                tier = spec.tier,
                scale = spec.scale,
                fps = spec.fps,
                lutPath = spec.lutPath,
                lutName = spec.lutName,
                lutIntensity = spec.lutIntensity,
                audio = spec.audio,
                tenBit = spec.tenBit,
                faststart = spec.faststart,
                dngQuality = spec.dngQuality,
                dngColor = spec.dngColor,
                dngMap = spec.dngMap,
                mcrawLensShading = spec.mcrawLensShading,
                editRecipe = spec.editRecipe,
            )
        }
    }
}
