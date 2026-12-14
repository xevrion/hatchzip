package dev.hatchzip.app

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Test

class CountdownTest {
    private val wall = 1_000_000_000L

    /** Feeds an update every [stepMillis] at [bytesPerSecond] from [start] to [until], and gives the last answer. */
    private fun Countdown.feed(
        bytesPerSecond: Long,
        until: Long,
        start: Long = 0,
        startBytes: Long = 0,
        total: Long = 1_000_000_000,
        stepMillis: Long = 250,
        ticking: Boolean = true,
    ): Long? {
        var end: Long? = null
        var t = start
        while (t <= until) {
            end = update(t, wall + t, startBytes + bytesPerSecond * (t - start) / 1000, total, ticking)
            t += stepMillis
        }
        return end
    }

    @Test
    fun steadyRateGivesTheTimeLeft() {
        val c = Countdown()
        // 10 MB/s for 6 s: 60 MB done, 940 MB left, 94 s.
        val end = c.feed(10_000_000, until = 6_000)
        assertEquals(wall + 6_000 + 94_000, end)
    }

    @Test
    fun nothingInTheFirstSeconds() {
        val c = Countdown()
        assertNull(c.feed(10_000_000, until = 4_750))
        assertNotNull(c.update(5_000, wall + 5_000, 50_000_000, 1_000_000_000, true))
    }

    @Test
    fun unknownTotalGivesNothing() {
        val c = Countdown()
        assertNull(c.feed(10_000_000, until = 20_000, total = 0))
    }

    @Test
    fun noProgressGivesNothing() {
        val c = Countdown()
        assertNull(c.feed(0, until = 20_000))
    }

    @Test
    fun pausedGivesNothingAndStartsOver() {
        val c = Countdown()
        assertNotNull(c.feed(10_000_000, until = 10_000))
        assertNull(c.update(10_250, wall + 10_250, 100_000_000, 1_000_000_000, false))
        // After the pause the warm up runs again before a new estimate.
        assertNull(c.feed(10_000_000, start = 20_000, until = 24_000, startBytes = 100_000_000))
        assertNotNull(c.feed(10_000_000, start = 24_250, until = 26_000, startBytes = 142_500_000))
    }

    @Test
    fun aSuddenChangeIsUnstable() {
        val c = Countdown()
        assertNotNull(c.feed(10_000_000, until = 10_000))
        // Four times faster: the newer half of the window no longer agrees with the older.
        assertNull(c.feed(40_000_000, start = 10_000, until = 13_000, startBytes = 100_000_000))
        // Once the window holds only the new rate, it is the estimate:
        // 700 MB done at 25 s, 300 MB left at 40 MB/s.
        val end = c.feed(40_000_000, start = 13_000, until = 25_000, startBytes = 220_000_000)
        assertEquals(wall + 25_000 + 7_500, end)
    }

    @Test
    fun smoothsOverTheWindow() {
        val c = Countdown()
        // Alternating fast and slow updates average out to 10 MB/s.
        var bytes = 0L
        var end: Long? = null
        for (i in 0..40) {
            val t = i * 250L
            end = c.update(t, wall + t, bytes, 1_000_000_000, true)
            bytes += if (i % 2 == 0) 4_000_000 else 1_000_000
        }
        // 10 s in, 100 MB done at 10 MB/s: 90 s left.
        assertEquals(wall + 10_000 + 90_000, end)
    }

    @Test
    fun goingBackStartsOver() {
        val c = Countdown()
        assertNotNull(c.feed(10_000_000, until = 10_000))
        assertNull(c.update(10_250, wall + 10_250, 0, 1_000_000_000, true))
    }

    @Test
    fun steadyKeepsACloseEnd() {
        assertEquals(100_000L, Countdown.steady(100_000, 105_000))
        assertEquals(100_000L, Countdown.steady(100_000, 90_000))
        assertEquals(120_000L, Countdown.steady(100_000, 120_000))
        assertEquals(50_000L, Countdown.steady(null, 50_000))
        assertNull(Countdown.steady(100_000, null))
    }
}
