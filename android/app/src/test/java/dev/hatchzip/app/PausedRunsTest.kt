package dev.hatchzip.app

import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder
import java.io.File

class PausedRunsTest {
    @get:Rule
    val tmp = TemporaryFolder()

    private val runs get() = File(tmp.root, "runs")

    @Test
    fun noRunsFolder() = assertFalse(PausedRuns.anyIn(runs))

    @Test
    fun emptyRunsFolder() {
        runs.mkdirs()
        assertFalse(PausedRuns.anyIn(runs))
    }

    @Test
    fun aRunFolderWithoutItsRecordIsNotARun() {
        // What a run's folder is between mkdir and the record's write, or
        // after the app removed the record and before the folder went.
        File(runs, "a1b2").mkdirs()
        File(runs, "stray").writeText("")
        assertFalse(PausedRuns.anyIn(runs))
    }

    @Test
    fun aRunWithItsJournal() {
        File(runs, "empty").mkdirs()
        File(runs, "a1b2").mkdirs()
        File(runs, "a1b2/${PausedRuns.RECORD}").writeText("{}")
        File(runs, "a1b2/${PausedRuns.JOURNAL}").writeText("")
        assertTrue(PausedRuns.anyIn(runs))
    }

    @Test
    fun aFinishedRunNotYetSettledIsNotPaused() {
        // The engine removed the journal at the end; the app has yet to
        // delete the emptied document and the record.
        File(runs, "a1b2").mkdirs()
        File(runs, "a1b2/${PausedRuns.RECORD}").writeText("{}")
        assertFalse(PausedRuns.anyIn(runs))
    }

    @Test
    fun aJournalWithoutItsRecordIsNotARun() {
        File(runs, "a1b2").mkdirs()
        File(runs, "a1b2/${PausedRuns.JOURNAL}").writeText("")
        assertFalse(PausedRuns.anyIn(runs))
    }

    @Test
    fun theRecordMustBeAFile() {
        File(runs, "a1b2/${PausedRuns.RECORD}").mkdirs()
        File(runs, "a1b2/${PausedRuns.JOURNAL}").writeText("")
        assertFalse(PausedRuns.anyIn(runs))
    }
}
