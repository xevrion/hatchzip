package dev.hatchzip.app.ui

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
            assertEquals("$bytes bytes", shown, formatBytes(bytes))
        }
    }
}
