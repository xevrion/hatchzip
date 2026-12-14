package dev.hatchzip.app.ui

import java.util.Locale
import org.junit.Assert.assertEquals
import org.junit.Test

class FormatTest {
    /** A size that rounds to 1000 of a unit is shown as 1 of the next one. */
    @Test
    fun sizesRoundBeforeTheUnitIsPicked() {
        for ((bytes, shown) in listOf(
            0L to "0 B",
            999L to "999 B",
            1000L to "1.0 kB",
            9_949L to "9.9 kB",
            9_950L to "10 kB",
            999_499L to "999 kB",
            999_500L to "1.0 MB",
            999_600L to "1.0 MB",
            1_000_000L to "1.0 MB",
            999_499_999L to "999 MB",
            999_500_000L to "1.0 GB",
            999_950_000L to "1.0 GB",
            999_499_999_999L to "999 GB",
            999_500_000_000L to "1.0 TB",
            1_500_000_000_000L to "1.5 TB",
            999_500_000_000_000L to "1000 TB",
            Long.MAX_VALUE to "9223372 TB",
        )) {
            assertEquals("$bytes bytes", shown, formatBytes(bytes, Locale.ENGLISH))
        }
    }

    /** Sizes and percentages use the decimal sign and percent style of the app's language. */
    @Test
    fun numbersFollowTheLanguage() {
        // Spanish, Russian and Swedish put a space (no-break) before the sign.
        for ((tag, size, percent) in listOf(
            Triple("en", "1.5 MB", "50%"),
            Triple("es", "1,5 MB", "50\u00a0%"),
            Triple("ru", "1,5 MB", "50\u00a0%"),
            Triple("tr", "1,5 MB", "%50"),
        )) {
            val locale = Locale.forLanguageTag(tag)
            assertEquals(tag, size, formatBytes(1_500_000, locale))
            assertEquals(tag, percent, formatPercent(0.5f, locale))
            assertEquals(tag, "999 B", formatBytes(999, locale))
            assertEquals(tag, "10 kB", formatBytes(9_950, locale))
        }
    }

    /** The percent is cut down to a whole number, never rounded up to 100 early. */
    @Test
    fun percentsAreCutDown() {
        assertEquals("99%", formatPercent(0.999f, Locale.ENGLISH))
        assertEquals("0%", formatPercent(-0.1f, Locale.ENGLISH))
        assertEquals("100%", formatPercent(1.5f, Locale.ENGLISH))
    }
}
