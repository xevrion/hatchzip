package dev.hatchzip.app.ui

import java.util.Locale

/** Sizes in decimal units, as Android's own Files app shows them. */
fun formatBytes(bytes: Long): String {
    if (bytes < 1000) return "$bytes B"
    val units = listOf("kB", "MB", "GB", "TB")
    var value = bytes / 1000.0
    var unit = 0
    while (value >= 1000 && unit < units.lastIndex) {
        value /= 1000
        unit++
    }
    val digits = if (value < 10) 1 else 0
    return String.format(Locale.ROOT, "%.${digits}f %s", value, units[unit])
}

fun formatPercent(fraction: Float): String = "${(fraction * 100).toInt().coerceIn(0, 100)}%"
