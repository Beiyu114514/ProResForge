// MainActivity.kt — 应用唯一入口 Activity:读取并同步外观主题(Darkroom 深色/浅色/跟随系统),
// 挂载 ProResForgeTheme { AppNav(...) }。
package com.proresforge.app

import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import com.proresforge.app.data.SettingsStore
import com.proresforge.app.ui.AppNav
import com.proresforge.app.ui.theme.ProResForgeTheme

class MainActivity : ComponentActivity() {

    override fun onCreate(savedInstanceState: Bundle?) {
        // U-01:显式声明 edge-to-edge(Android 15 / targetSdk 35 下系统本就强制),
        // 系统栏图标明暗由 ProResForgeTheme 随深浅色同步更新,确保浅色模式图标清晰可读。
        enableEdgeToEdge()
        super.onCreate(savedInstanceState)
        val settings = SettingsStore(applicationContext)
        setContent {
            var themeMode by remember { mutableStateOf(settings.themeMode) }
            ProResForgeTheme(themeMode = themeMode) {
                AppNav(
                    themeMode = themeMode,
                    onThemeModeChange = { next ->
                        themeMode = next
                        settings.themeMode = next
                    },
                )
            }
        }
    }

    override fun onResume() {
        super.onResume()
        // P2 队列恢复:冷启动时 Application 已在恢复未完成任务;若启动恢复被后台 FGS 限制
        // 拦下(或服务被系统销毁后仍有 QUEUED),回到前台时再尝试拉起转码服务。
        ProResForgeApp.resumePendingQueueIfNeeded(applicationContext)
    }
}
