package dev.hatchzip.app.ui

import android.os.Build
import android.provider.Settings
import androidx.compose.foundation.isSystemInDarkTheme
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Shapes
import androidx.compose.material3.Typography
import androidx.compose.material3.dynamicDarkColorScheme
import androidx.compose.material3.dynamicLightColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.remember
import androidx.compose.runtime.staticCompositionLocalOf
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalInspectionMode
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextDirection
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp

/**
 * Material 3, with the wallpaper's colours where Android offers them (12 and
 * later), else HatchZip's own; [appearance] can pick light or dark and an
 * accent instead. [dynamic] false never uses the wallpaper (screenshots).
 */
@Composable
fun HatchZipTheme(dynamic: Boolean = true, appearance: Appearance = Appearance.Default, content: @Composable () -> Unit) {
    val dark = appearance.isDark()
    val context = LocalContext.current
    val colors = when (appearance.accent) {
        Accent.Wallpaper, Accent.Blue -> when {
            appearance.accent == Accent.Wallpaper && dynamic && wallpaperColors() ->
                if (dark) dynamicDarkColorScheme(context) else dynamicLightColorScheme(context)
            dark -> BrandDark
            else -> BrandLight
        }
        Accent.Violet -> if (dark) VioletDark else VioletLight
        Accent.Slate -> if (dark) SlateDark else SlateLight
    }
    // "Remove animations" in Android's settings sets the scale to 0; the
    // illustration then opens on its resting frame.
    val inspecting = LocalInspectionMode.current
    val still = remember(context, inspecting) {
        inspecting || runCatching {
            Settings.Global.getFloat(context.contentResolver, Settings.Global.ANIMATOR_DURATION_SCALE, 1f) == 0f
        }.getOrDefault(false)
    }
    CompositionLocalProvider(LocalStill provides still) {
        MaterialTheme(colorScheme = colors, typography = HatchZipType, shapes = HatchZipShapes, content = content)
    }
}

/** Whether this appearance shows the dark colours. */
@Composable
fun Appearance.isDark(): Boolean = when (mode) {
    ThemeMode.System -> isSystemInDarkTheme()
    ThemeMode.Light -> false
    ThemeMode.Dark -> true
}

/** Whether Android offers the wallpaper's colours: 12 and later. */
fun wallpaperColors(): Boolean = Build.VERSION.SDK_INT >= Build.VERSION_CODES.S

/** True when nothing should loop: animations are off, or a screenshot is being taken. */
val LocalStill = staticCompositionLocalOf { false }

private val base = Typography()

/** The system font (so every script renders), with heavier headings and tighter display sizes. */
val HatchZipType = Typography(
    displayLarge = base.displayLarge.copy(fontWeight = FontWeight.SemiBold, letterSpacing = (-1.5).sp),
    displayMedium = base.displayMedium.copy(fontWeight = FontWeight.SemiBold, letterSpacing = (-1.5).sp),
    displaySmall = base.displaySmall.copy(fontWeight = FontWeight.SemiBold, letterSpacing = (-1).sp),
    headlineLarge = base.headlineLarge.copy(fontWeight = FontWeight.SemiBold),
    headlineMedium = base.headlineMedium.copy(fontWeight = FontWeight.SemiBold),
    headlineSmall = base.headlineSmall.copy(fontWeight = FontWeight.SemiBold),
    titleLarge = base.titleLarge.copy(fontWeight = FontWeight.SemiBold),
    titleMedium = base.titleMedium.copy(fontWeight = FontWeight.SemiBold),
    titleSmall = base.titleSmall,
    bodyLarge = base.bodyLarge,
    bodyMedium = base.bodyMedium,
    bodySmall = base.bodySmall,
    labelLarge = base.labelLarge.copy(fontWeight = FontWeight.SemiBold),
    labelMedium = base.labelMedium,
    labelSmall = base.labelSmall,
)

/** Digits of equal width, so a counting number doesn't shake. */
fun TextStyle.tabular(): TextStyle = copy(fontFeatureSettings = "tnum", textDirection = TextDirection.ContentOrLtr)

/** A path or translated sentence can run left to right inside a mirrored layout. */
fun TextStyle.contentDirection(): TextStyle = copy(textDirection = TextDirection.ContentOrLtr)

val HatchZipShapes = Shapes(
    extraSmall = RoundedCornerShape(8.dp),
    small = RoundedCornerShape(12.dp),
    medium = RoundedCornerShape(16.dp),
    large = RoundedCornerShape(24.dp),
    extraLarge = RoundedCornerShape(32.dp),
)
