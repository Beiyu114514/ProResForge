// Theme.kt — Darkroom 专业暗房主题系统:
// - 深色(默认):零色偏中性暗房灰黑(#0A0B0E / #13151A / #1B1E25) + 电影琥珀橙(#FF7A1A),
//   对齐启动图标底色(#0E1116),消除深蓝背景对 LUT 调色审片的视觉色偏;
// - 浅色:高对比 Studio Daylight(主强调 #B84F0A 白字 ≥5.0:1 达 WCAG AA,描边 ≥3:1);
// - 扩展语义色(Done / Warn / Info / Hairline Border / Dock Surface)通过 LocalDarkroomColors 提供。
package com.proresforge.app.ui.theme

import android.app.Activity
import androidx.compose.foundation.isSystemInDarkTheme
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.darkColorScheme
import androidx.compose.material3.lightColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.Immutable
import androidx.compose.runtime.ReadOnlyComposable
import androidx.compose.runtime.SideEffect
import androidx.compose.runtime.staticCompositionLocalOf
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalView
import androidx.core.view.WindowCompat
import com.proresforge.app.data.AppThemeMode

// Darkroom 中性暗房色阶
private val DarkCanvas = Color(0xFF0A0B0E)
private val DarkSurface = Color(0xFF13151A)
private val DarkSurfaceElevated = Color(0xFF1B1E25)
private val DarkSurfaceHighest = Color(0xFF242832)
private val DarkNavBar = Color(0xFF0F1116)
private val DarkDockSurface = Color(0xEB101217)
private val DarkTextPrimary = Color(0xFFF2F4F8)
private val DarkTextSecondary = Color(0xFF9CA3B2)
private val DarkTextMuted = Color(0xFF6B7385)
private val DarkOutline = Color(0xFF565F73) // U-13: 控件描边 ≥3:1
private val DarkHairline = Color(0x18FFFFFF)
private val DarkBorderStrong = Color(0x2EFFFFFF)

private val ForgeOrange = Color(0xFFFF7A1A)
private val ForgeOrangePressed = Color(0xFFE5670B)
private val ForgeOnOrange = Color(0xFF1B0C00)
private val ForgeOrangeSoftDark = Color(0x24FF7A1A)
private val ForgeOrangeBorderDark = Color(0x7AFF7A1A)

// Daylight 高对比浅色色阶(U-02/U-13 WCAG AA)
private val LightCanvas = Color(0xFFF3F4F6)
private val LightSurface = Color(0xFFFFFFFF)
private val LightSurfaceElevated = Color(0xFFECEDF1)
private val LightSurfaceHighest = Color(0xFFE0E3EA)
private val LightDockSurface = Color(0xF0FFFFFF)
private val LightTextPrimary = Color(0xFF11141A)
private val LightTextSecondary = Color(0xFF4B5565)
private val LightTextMuted = Color(0xFF6B7280)
private val LightOutline = Color(0xFF767F91)
private val LightHairline = Color(0x170F172A)
private val LightBorderStrong = Color(0x2E0F172A)

private val ForgeOrangeLight = Color(0xFFB84F0A) // 白字对比度 ≈5.0:1,达 AA
private val ForgeOrangeSoftLight = Color(0x1CB84F0A)
private val ForgeOrangeBorderLight = Color(0x6BB84F0A)

@Immutable
data class DarkroomExtendedColors(
    val isDark: Boolean,
    val primarySoft: Color,
    val primaryBorder: Color,
    val done: Color,
    val doneSoft: Color,
    val warn: Color,
    val warnSoft: Color,
    val warnBorder: Color,
    val errorSoft: Color,
    val errorBorder: Color,
    val info: Color,
    val infoSoft: Color,
    val infoBorder: Color,
    val hairline: Color,
    val borderStrong: Color,
    val textMuted: Color,
    val dockSurface: Color,
    val navBarSurface: Color,
    val monitorCanvas: Color,
)

private val DarkExtended = DarkroomExtendedColors(
    isDark = true,
    primarySoft = ForgeOrangeSoftDark,
    primaryBorder = ForgeOrangeBorderDark,
    done = Color(0xFF34D399),
    doneSoft = Color(0x2434D399),
    warn = Color(0xFFFBBF24),
    warnSoft = Color(0x24FBBF24),
    warnBorder = Color(0x45FBBF24),
    errorSoft = Color(0x24F87171),
    errorBorder = Color(0x4AF87171),
    info = Color(0xFF60A5FA),
    infoSoft = Color(0x2460A5FA),
    infoBorder = Color(0x5260A5FA),
    hairline = DarkHairline,
    borderStrong = DarkBorderStrong,
    textMuted = DarkTextMuted,
    dockSurface = DarkDockSurface,
    navBarSurface = DarkNavBar,
    monitorCanvas = Color(0xFF07080A),
)

private val LightExtended = DarkroomExtendedColors(
    isDark = false,
    primarySoft = ForgeOrangeSoftLight,
    primaryBorder = ForgeOrangeBorderLight,
    done = Color(0xFF0F766E),
    doneSoft = Color(0x1C0F766E),
    warn = Color(0xFFB45309),
    warnSoft = Color(0x1CB45309),
    warnBorder = Color(0x45B45309),
    errorSoft = Color(0x1AB91C1C),
    errorBorder = Color(0x45B91C1C),
    info = Color(0xFF1D4ED8),
    infoSoft = Color(0x1A1D4ED8),
    infoBorder = Color(0x451D4ED8),
    hairline = LightHairline,
    borderStrong = LightBorderStrong,
    textMuted = LightTextMuted,
    dockSurface = LightDockSurface,
    navBarSurface = LightSurface,
    monitorCanvas = Color(0xFF0A0B0E),
)

val LocalDarkroomColors = staticCompositionLocalOf { DarkExtended }

object DarkroomTheme {
    val colors: DarkroomExtendedColors
        @Composable
        @ReadOnlyComposable
        get() = LocalDarkroomColors.current
}

private val DarkColors = darkColorScheme(
    primary = ForgeOrange,
    onPrimary = ForgeOnOrange,
    primaryContainer = ForgeOrangePressed,
    onPrimaryContainer = Color.White,
    secondary = Color(0xFF60A5FA),
    onSecondary = Color(0xFF091B36),
    secondaryContainer = Color(0xFF282019),
    onSecondaryContainer = Color(0xFFFFB784),
    background = DarkCanvas,
    onBackground = DarkTextPrimary,
    surface = DarkSurface,
    onSurface = DarkTextPrimary,
    surfaceVariant = DarkSurfaceElevated,
    onSurfaceVariant = DarkTextSecondary,
    error = Color(0xFFF87171),
    onError = Color(0xFF3B0909),
    outline = DarkOutline,
    outlineVariant = DarkHairline,
    inverseSurface = Color(0xFFE7ECF5),
    inverseOnSurface = Color(0xFF171A21),
    inversePrimary = Color(0xFF9A4407),
    surfaceContainerLowest = DarkCanvas,
    surfaceContainerLow = DarkNavBar,
    surfaceContainer = DarkSurface,
    surfaceContainerHigh = DarkSurfaceElevated,
    surfaceContainerHighest = DarkSurfaceHighest,
)

private val LightColors = lightColorScheme(
    primary = ForgeOrangeLight,
    onPrimary = Color.White,
    primaryContainer = Color(0xFFFFDFC8),
    onPrimaryContainer = Color(0xFF3A1800),
    secondary = Color(0xFF1D4ED8),
    onSecondary = Color.White,
    secondaryContainer = Color(0xFFFFDFC8),
    onSecondaryContainer = Color(0xFF3A1800),
    background = LightCanvas,
    onBackground = LightTextPrimary,
    surface = LightSurface,
    onSurface = LightTextPrimary,
    surfaceVariant = LightSurfaceElevated,
    onSurfaceVariant = LightTextSecondary,
    error = Color(0xFFB91C1C),
    onError = Color.White,
    outline = LightOutline,
    outlineVariant = LightHairline,
    inverseSurface = Color(0xFF1E222B),
    inverseOnSurface = Color(0xFFF2F4F8),
    inversePrimary = Color(0xFFFFB074),
    surfaceContainerLowest = LightSurface,
    surfaceContainerLow = Color(0xFFFAFBFD),
    surfaceContainer = LightCanvas,
    surfaceContainerHigh = LightSurfaceElevated,
    surfaceContainerHighest = LightSurfaceHighest,
)

@Composable
fun ProResForgeTheme(
    themeMode: AppThemeMode = AppThemeMode.DARK,
    content: @Composable () -> Unit,
) {
    val darkTheme = when (themeMode) {
        AppThemeMode.DARK -> true
        AppThemeMode.LIGHT -> false
        AppThemeMode.SYSTEM -> isSystemInDarkTheme()
    }
    ProResForgeTheme(darkTheme = darkTheme, content = content)
}

@Composable
fun ProResForgeTheme(
    darkTheme: Boolean,
    content: @Composable () -> Unit,
) {
    // 同步状态栏/导航栏图标明暗(应用内手动切换暗房/浅色时也能立刻保证图标可读,延续 U-01)
    val view = LocalView.current
    if (!view.isInEditMode) {
        SideEffect {
            val window = (view.context as? Activity)?.window ?: return@SideEffect
            val controller = WindowCompat.getInsetsController(window, view)
            controller.isAppearanceLightStatusBars = !darkTheme
            controller.isAppearanceLightNavigationBars = !darkTheme
        }
    }

    val extended = if (darkTheme) DarkExtended else LightExtended
    CompositionLocalProvider(LocalDarkroomColors provides extended) {
        MaterialTheme(
            colorScheme = if (darkTheme) DarkColors else LightColors,
            typography = DarkroomTypography,
            content = content,
        )
    }
}
