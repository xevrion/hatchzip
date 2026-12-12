package dev.hatchzip.app.ui

import java.math.BigDecimal
import java.math.RoundingMode

private val UNITS = listOf("kB", "MB", "GB", "TB")
private val THOUSAND = BigDecimal(1000)

/** Sizes in decimal units, as Android's own Files app shows them. */
fun formatBytes(bytes: Long): String {
    if (bytes < 1000) return "$bytes B"
    // The unit is picked from the rounded value, so 999.6 kB is shown as
    // 1.0 MB, not 1000 kB.
    var unit = 0
    var shown = rounded(bytes, unit)
    while (shown >= THOUSAND && unit < UNITS.lastIndex) {
        unit++
        shown = rounded(bytes, unit)
    }
    return "${shown.toPlainString()} ${UNITS[unit]}"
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

fun formatPercent(fraction: Float): String = "${(fraction * 100).toInt().coerceIn(0, 100)}%"
