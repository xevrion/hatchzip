package dev.hatchzip.app

/**
 * When the run going now should end, for the countdown in its notification.
 *
 * The rate is bytes over time across the updates of the last [windowMillis],
 * so one slow or fast batch does not swing it. There is no estimate until
 * [warmupMillis] of updates have come in, while the rates in the older and
 * newer halves of the window are more than twice apart (the rate is still
 * settling), or while the run is not ticking (paused, or waiting to pause).
 * [steady] keeps the end already shown when a new one is close to it.
 *
 * No Android here, so the JVM tests can drive it with made-up clocks.
 */
class Countdown(
    private val windowMillis: Long = 10_000,
    private val warmupMillis: Long = 5_000,
) {
    private class Sample(val at: Long, val bytes: Long)

    private val samples = ArrayDeque<Sample>()
    private var since = -1L

    /**
     * Takes one update and gives the wall clock time the run should end at,
     * or null when there is no estimate to show. [elapsed] is a clock that
     * never jumps (SystemClock.elapsedRealtime), [wall] the wall clock the
     * notification counts down to.
     */
    fun update(elapsed: Long, wall: Long, bytesDone: Long, bytesTotal: Long, ticking: Boolean): Long? {
        if (!ticking || bytesTotal <= 0) {
            reset()
            return null
        }
        samples.lastOrNull()?.let { last ->
            // Going back means the engine started over; the old samples say nothing.
            if (bytesDone < last.bytes || elapsed < last.at) reset()
        }
        if (since < 0) since = elapsed
        val last = samples.lastOrNull()
        if (last == null || elapsed > last.at) samples.addLast(Sample(elapsed, bytesDone))
        while (samples.size > 2 && elapsed - samples.first().at > windowMillis) samples.removeFirst()

        if (elapsed - since < warmupMillis || samples.size < 3) return null
        val rate = rate(samples.first(), samples.last()) ?: return null
        val mid = samples[samples.size / 2]
        val older = rate(samples.first(), mid) ?: return null
        val newer = rate(mid, samples.last()) ?: return null
        if (newer > older * 2 || older > newer * 2) return null

        val left = (bytesTotal - bytesDone).coerceAtLeast(0)
        return wall + (left * 1000.0 / rate).toLong()
    }

    fun reset() {
        samples.clear()
        since = -1
    }

    /** Bytes per second between two samples, null when unknown or zero. */
    private fun rate(from: Sample, to: Sample): Double? {
        val ms = to.at - from.at
        val bytes = to.bytes - from.bytes
        if (ms <= 0 || bytes <= 0) return null
        return bytes * 1000.0 / ms
    }

    companion object {
        /**
         * The end to show: [shown] while [end] is within [toleranceMillis] of
         * it, so the clock counts down without jumping, else [end].
         */
        fun steady(shown: Long?, end: Long?, toleranceMillis: Long = 10_000): Long? =
            if (shown != null && end != null && kotlin.math.abs(end - shown) <= toleranceMillis) shown else end
    }
}
