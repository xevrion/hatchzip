package dev.hatchzip.app

import dev.hatchzip.app.engine.ArchiveHandle
import dev.hatchzip.app.engine.Engine
import dev.hatchzip.app.engine.EngineError
import dev.hatchzip.app.engine.EngineResult
import dev.hatchzip.app.engine.ErrorKind
import dev.hatchzip.app.engine.OpenedArchive
import dev.hatchzip.app.engine.Progress
import dev.hatchzip.app.engine.RunId
import dev.hatchzip.app.engine.RunState
import dev.hatchzip.app.engine.SpacePlan
import dev.hatchzip.app.engine.UnfinishedRun
import dev.hatchzip.app.ui.StartedRun
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.advanceUntilIdle
import kotlinx.coroutines.test.runTest
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

/** How a run that emptied its archive is settled: the document goes before the run's record. */
@OptIn(ExperimentalCoroutinesApi::class)
class RunControllerTest {
    /** An engine whose one run has already finished, recording what the app asks of it. */
    private class Finished(private val emptied: Boolean) : Engine {
        val calls = mutableListOf<String>()

        override fun open(fd: Int, documentUri: String, displayName: String, onPrimaryStorage: Boolean) =
            EngineResult.Ok(OpenedArchive(ArchiveHandle(1), displayName, 10))
        override fun plan(archive: ArchiveHandle, outputDir: String): EngineResult<SpacePlan> = error("unused")
        override fun start(archive: ArchiveHandle, outputDir: String): EngineResult<RunId> = error("unused")
        override fun progress(run: RunId) = Progress(RunState.Finished, 10, 10, 1, 1, if (emptied) 10 else 0, archiveEmptied = emptied)
        override fun cancel(run: RunId) = Unit
        override fun finish(run: RunId): EngineResult<Unit> {
            calls += "finish"
            return EngineResult.Ok(Unit)
        }
        override fun listRuns(): List<UnfinishedRun> = emptyList()
        override fun restore(run: RunId): EngineResult<Unit> = EngineResult.Err(EngineError(ErrorKind.Internal, "unused"))
        override fun release(archive: ArchiveHandle) {
            calls += "release"
        }
    }

    private val run = StartedRun(RunId("r"), ArchiveHandle(1), "a.zip", "content://docs/a.zip", "/out/a")

    private fun settled(emptied: Boolean, deletes: Boolean): Triple<Finished, List<String>, RunController> {
        val dispatcher = StandardTestDispatcher()
        val engine = Finished(emptied)
        val deleted = mutableListOf<String>()
        lateinit var runs: RunController
        runTest(dispatcher) {
            // The test's own scope: the poll ends once the run is settled,
            // and advanceUntilIdle leaves backgroundScope's work alone.
            runs = RunController(engine, TestGrants(run.uri), dispatcher, this, deleteDocument = {
                deleted += it
                engine.calls += "delete"
                deletes
            })
            runs.adopt(run)
            advanceUntilIdle()
        }
        return Triple(engine, deleted, runs)
    }

    @Test
    fun anEmptiedArchiveIsDeletedBeforeTheRunIsForgotten() {
        val (engine, deleted, runs) = settled(emptied = true, deletes = true)
        assertEquals(listOf(run.uri), deleted)
        assertEquals(listOf("release", "delete", "finish"), engine.calls)
        assertNull(runs.state.value?.message)
    }

    @Test
    fun aKeptArchiveIsNotDeleted() {
        val (engine, deleted, _) = settled(emptied = false, deletes = true)
        assertTrue(deleted.isEmpty())
        assertEquals(listOf("release", "finish"), engine.calls)
    }

    @Test
    fun anArchiveThatCouldNotBeDeletedIsSaidSo() {
        val (engine, _, runs) = settled(emptied = true, deletes = false)
        assertEquals(listOf("release", "delete", "finish"), engine.calls)
        assertTrue(runs.state.value?.message.orEmpty().contains("could not be deleted"))
    }
}
