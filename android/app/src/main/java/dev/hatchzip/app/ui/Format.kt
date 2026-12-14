package dev.hatchzip.app.ui

import android.content.res.Resources
import androidx.compose.runtime.Composable
import androidx.compose.ui.res.stringResource
import dev.hatchzip.app.R
import java.math.BigDecimal
import java.math.RoundingMode
import java.text.NumberFormat
import java.util.Locale

private val UNITS = listOf("kB", "MB", "GB", "TB")
private val THOUSAND = BigDecimal(1000)

/**
 * The language the app's strings are shown in. Android picks the strings
 * folder from the system's language list, so the first system language may
 * be one the app has no strings for; numbers follow the strings instead.
 */
fun Resources.appLocale(): Locale = Locale.forLanguageTag(getString(R.string.locale_tag))

@Composable
fun appLocale(): Locale = Locale.forLanguageTag(stringResource(R.string.locale_tag))

/** Sizes in decimal units, as Android's own Files app shows them, written for [locale]. */
fun formatBytes(bytes: Long, locale: Locale): String {
    if (bytes < 1000) return "${number(BigDecimal.valueOf(bytes), locale)} B"
    // The unit is picked from the rounded value, so 999.6 kB is shown as
    // 1.0 MB, not 1000 kB.
    var unit = 0
    var shown = rounded(bytes, unit)
    while (shown >= THOUSAND && unit < UNITS.lastIndex) {
        unit++
        shown = rounded(bytes, unit)
    }
    return "${number(shown, locale)} ${UNITS[unit]}"
}

/**
 * [bytes] in [unit] of [UNITS], rounded half up the way it is shown: one
 * decimal below 10, none from there. Decimal arithmetic, so a size exactly
 * halfway, like 9.95 kB, rounds up instead of going whichever way a double
 * happens to fall.
 */
private fun rounded(bytes: Long, unit: Int): BigDecimal {
    val value = BigDecimal.valueOf(bytes).movePointLeft(3 * (unit + 1))
    val tenths = value.setScale(1, RoundingMode.HALF_UP)
    return if (tenths < BigDecimal.TEN) tenths else value.setScale(0, RoundingMode.HALF_UP)
}

/** [value], already rounded, with exactly its own decimals and [locale]'s separator. */
private fun number(value: BigDecimal, locale: Locale): String =
    NumberFormat.getNumberInstance(locale).apply {
        isGroupingUsed = false
        minimumFractionDigits = value.scale()
        maximumFractionDigits = value.scale()
    }.format(value)

/** [fraction] as a whole percent, cut down as before, with [locale]'s sign and its place. */
fun formatPercent(fraction: Float, locale: Locale): String {
    val percent = (fraction * 100).toInt().coerceIn(0, 100)
    return NumberFormat.getPercentInstance(locale).format(BigDecimal.valueOf(percent.toLong()).movePointLeft(2))
}
