// ProResForgeApp.kt — Application:尽早初始化日志 + 注册队列持久化/恢复(P2)。
package com.proresforge.app

import android.app.Application
import android.content.Context
import androidx.core.content.pm.PackageInfoCompat
import com.proresforge.app.data.JobStore
import com.proresforge.app.data.PendingJob
import com.proresforge.app.engine.AppLog
import com.proresforge.app.engine.JobBus
import com.proresforge.app.engine.TranscodeService
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.launch

class ProResForgeApp : Application() {

    private val appScope = CoroutineScope(SupervisorJob() + Dispatchers.IO)

    override fun onCreate() {
        super.onCreate()
        AppLog.init(this)
        val ver = runCatching {
            val info = packageManager.getPackageInfo(packageName, 0)
            "v${info.versionName} (${PackageInfoCompat.getLongVersionCode(info)})"
        }.getOrDefault("?")
        AppLog.i(TAG, "app start $ver")
        setupQueueRecovery()
    }

    /**
     * P2 队列恢复:
     * 1. 先读取 `filesDir/pending_jobs.json`(上次进程留下的非终态任务),再注册 JobBus 持久化监听
     *    —— 顺序不可反:若先注册,监听器立即回调空队列会把尚未读取的文件覆盖成 []。
     * 2. 把持久化条目恢复进 JobBus(状态 RUNNING 的条目同样恢复为 QUEUED;输出 fd 以 rwt
     *    打开时截断旧半成品),恢复动作会触发监听把最新快照写回。
     * 3. 尝试拉起 [TranscodeService] 继续执行;Android 12+ 后台启动前台服务受限时捕获异常,
     *    任务保留在 QUEUED,应用回到前台时由 [resumePendingQueueIfNeeded] 再次尝试。
     */
    private fun setupQueueRecovery() {
        appScope.launch {
            val store = JobStore.get(this@ProResForgeApp)
            val pending = runCatching { store.loadPending() }
                .onFailure { AppLog.w(TAG, "queue recovery: 读取 pending_jobs.json 失败", it) }
                .getOrDefault(emptyList())

            JobBus.setQueuePersistence { entries ->
                store.updatePending(entries.map { PendingJob.from(it.id, it.state, it.spec) })
            }
            if (pending.isEmpty()) return@launch

            val entries = pending.map { JobBus.QueueEntry(it.id, it.toSpec(), it.state) }
            val restored = JobBus.restore(entries)
            AppLog.i(TAG, "queue recovery: pending=${pending.size} restored=${restored.size}")
            if (restored.isNotEmpty()) {
                tryStartService(this@ProResForgeApp)
            } else {
                store.updatePending(emptyList())
            }
        }
    }

    companion object {
        private const val TAG = "App"

        /**
         * 应用回到前台时调用(MainActivity.onResume):若 JobBus 中仍有等待执行的 QUEUED 任务
         * (例如启动恢复时被 Android 12+ 后台 FGS 限制拦下),尽力拉起转码服务续跑。
         * 服务已在运行或队列为空时是安全的 no-op(Service 内部幂等)。
         */
        fun resumePendingQueueIfNeeded(context: Context) {
            if (!JobBus.hasQueued()) return
            tryStartService(context.applicationContext)
        }

        private fun tryStartService(context: Context) {
            runCatching { TranscodeService.enqueueStart(context) }
                .onFailure {
                    AppLog.w(TAG, "queue recovery: 启动转码服务失败(保留 QUEUED 待下次前台续跑)", it)
                }
        }
    }
}
