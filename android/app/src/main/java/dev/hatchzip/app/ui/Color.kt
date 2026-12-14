package dev.hatchzip.app.ui

import androidx.compose.material3.darkColorScheme
import androidx.compose.material3.lightColorScheme
import androidx.compose.ui.graphics.Color

// Neutral paper and graphite keep the amber archive distinct from the
// blue controls. Green always identifies recovered storage.
val BrandLight = lightColorScheme(
    primary = Color(0xFF294ED3),
    onPrimary = Color(0xFFFFFFFF),
    primaryContainer = Color(0xFFDDE5FF),
    onPrimaryContainer = Color(0xFF102C83),
    inversePrimary = Color(0xFFAEC3FF),
    secondary = Color(0xFF525C72),
    onSecondary = Color(0xFFFFFFFF),
    secondaryContainer = Color(0xFFE6EBF6),
    onSecondaryContainer = Color(0xFF1A243A),
    tertiary = Color(0xFF00735A),
    onTertiary = Color(0xFFFFFFFF),
    tertiaryContainer = Color(0xFFAEF5D9),
    onTertiaryContainer = Color(0xFF004733),
    error = Color(0xFFBA1A1A),
    onError = Color(0xFFFFFFFF),
    errorContainer = Color(0xFFFFDAD6),
    onErrorContainer = Color(0xFF410002),
    background = Color(0xFFFFFFFF),
    onBackground = Color(0xFF16181E),
    surface = Color(0xFFFFFFFF),
    onSurface = Color(0xFF16181E),
    surfaceVariant = Color(0xFFE5E8F0),
    onSurfaceVariant = Color(0xFF515664),
    surfaceTint = Color(0xFF294ED3),
    inverseSurface = Color(0xFF242830),
    inverseOnSurface = Color(0xFFF9FAFF),
    outline = Color(0xFF747987),
    outlineVariant = Color(0xFFCDD1DC),
    scrim = Color(0xFF000000),
    surfaceBright = Color(0xFFFFFFFF),
    surfaceDim = Color(0xFFDCE0E9),
    surfaceContainerLowest = Color(0xFFFFFFFF),
    surfaceContainerLow = Color(0xFFF4F6FB),
    surfaceContainer = Color(0xFFEFF2F8),
    surfaceContainerHigh = Color(0xFFE6EAF2),
    surfaceContainerHighest = Color(0xFFDFE3ED),
)

val BrandDark = darkColorScheme(
    primary = Color(0xFFAEC3FF),
    onPrimary = Color(0xFF06246E),
    primaryContainer = Color(0xFF193A99),
    onPrimaryContainer = Color(0xFFE1E9FF),
    inversePrimary = Color(0xFF294ED3),
    secondary = Color(0xFFC3C9DB),
    onSecondary = Color(0xFF232938),
    secondaryContainer = Color(0xFF32394B),
    onSecondaryContainer = Color(0xFFEAF0FF),
    tertiary = Color(0xFF65E0BA),
    onTertiary = Color(0xFF00382C),
    tertiaryContainer = Color(0xFF084E40),
    onTertiaryContainer = Color(0xFFAEF5D9),
    error = Color(0xFFFFB4AB),
    onError = Color(0xFF690005),
    errorContainer = Color(0xFF93000A),
    onErrorContainer = Color(0xFFFFDAD6),
    background = Color(0xFF111216),
    onBackground = Color(0xFFF3F4FA),
    surface = Color(0xFF111216),
    onSurface = Color(0xFFF3F4FA),
    surfaceVariant = Color(0xFF424651),
    onSurfaceVariant = Color(0xFFC2C6D2),
    surfaceTint = Color(0xFFAEC3FF),
    inverseSurface = Color(0xFFE9EBF1),
    inverseOnSurface = Color(0xFF222630),
    outline = Color(0xFF989FAB),
    outlineVariant = Color(0xFF454954),
    scrim = Color(0xFF000000),
    surfaceBright = Color(0xFF383B43),
    surfaceDim = Color(0xFF111216),
    surfaceContainerLowest = Color(0xFF0B0C10),
    surfaceContainerLow = Color(0xFF1B1D23),
    surfaceContainer = Color(0xFF21242B),
    surfaceContainerHigh = Color(0xFF2A2D35),
    surfaceContainerHighest = Color(0xFF363944),
)

// The Pro accents: the brand schemes with another primary. Not green (it
// means recovered storage) and not amber (the archive).
val VioletLight = BrandLight.copy(
    primary = Color(0xFF6A3FC4),
    onPrimary = Color(0xFFFFFFFF),
    primaryContainer = Color(0xFFEADDFF),
    onPrimaryContainer = Color(0xFF23005C),
    inversePrimary = Color(0xFFD2BCFF),
    surfaceTint = Color(0xFF6A3FC4),
)

val VioletDark = BrandDark.copy(
    primary = Color(0xFFD2BCFF),
    onPrimary = Color(0xFF3B1785),
    primaryContainer = Color(0xFF52299F),
    onPrimaryContainer = Color(0xFFEADDFF),
    inversePrimary = Color(0xFF6A3FC4),
    surfaceTint = Color(0xFFD2BCFF),
)

val SlateLight = BrandLight.copy(
    primary = Color(0xFF3E4A5C),
    onPrimary = Color(0xFFFFFFFF),
    primaryContainer = Color(0xFFD9E2F2),
    onPrimaryContainer = Color(0xFF111C2B),
    inversePrimary = Color(0xFFBAC7DB),
    surfaceTint = Color(0xFF3E4A5C),
)

val SlateDark = BrandDark.copy(
    primary = Color(0xFFBAC7DB),
    onPrimary = Color(0xFF243141),
    primaryContainer = Color(0xFF3A4759),
    onPrimaryContainer = Color(0xFFD9E2F2),
    inversePrimary = Color(0xFF3E4A5C),
    surfaceTint = Color(0xFFBAC7DB),
)
