package dev.hatchzip.app.ui

import android.content.Context
import dev.hatchzip.app.Pro
import dev.hatchzip.app.ProFeature
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow

/** Light or dark. */
enum class ThemeMode { System, Light, Dark }

/** The colour buttons and highlights take. */
enum class Accent {
    /** The wallpaper's colours (Android 12 and later), else Blue. */
    Wallpaper,

    /** HatchZip's own. */
    Blue,
    Violet,
    Slate,
}

/** How the app looks. Anything but the default is a Pro theme. */
data class Appearance(val mode: ThemeMode = ThemeMode.System, val accent: Accent = Accent.Wallpaper) {
    /**
     * What is shown: the choice when Pro allows themes, else the default, so
     * a refunded purchase falls back without losing the choice.
     */
    fun shown(proOwned: Boolean): Appearance = if (Pro.allows(ProFeature.Themes, proOwned)) this else Default

    companion object {
        val Default = Appearance()
    }
}

/** The chosen appearance, kept in the app's preferences. */
class AppearanceStore(context: Context) {
    private val prefs = context.getSharedPreferences("appearance", Context.MODE_PRIVATE)

    private val mutable = MutableStateFlow(
        Appearance(
            mode = enumOr(prefs.getString(MODE, null), ThemeMode.System),
            accent = enumOr(prefs.getString(ACCENT, null), Accent.Wallpaper),
        ),
    )
    val state: StateFlow<Appearance> = mutable.asStateFlow()

    fun set(appearance: Appearance) {
        mutable.value = appearance
        prefs.edit().putString(MODE, appearance.mode.name).putString(ACCENT, appearance.accent.name).apply()
    }

    private companion object {
        const val MODE = "mode"
        const val ACCENT = "accent"

        /** A name a later version no longer has reads as the default. */
        inline fun <reified E : Enum<E>> enumOr(name: String?, default: E): E =
            enumValues<E>().firstOrNull { it.name == name } ?: default
    }
}
