package dev.hatchzip.app

import androidx.lifecycle.ViewModelStore
import dev.hatchzip.app.engine.ArchiveHandle
import dev.hatchzip.app.engine.Engine
import dev.hatchzip.app.engine.EngineError
import dev.hatchzip.app.engine.EngineResult
import dev.hatchzip.app.engine.ErrorDetail
import dev.hatchzip.app.engine.ErrorKind
import dev.hatchzip.app.engine.OpenedArchive
import dev.hatchzip.app.engine.Progress
import dev.hatchzip.app.engine.Restored
import dev.hatchzip.app.engine.RunId
import dev.hatchzip.app.engine.RunState
import dev.hatchzip.app.engine.SpacePlan
import dev.hatchzip.app.engine.UnfinishedRun
import dev.hatchzip.app.ui.HomeViewModel
import dev.hatchzip.app.ui.Message
import dev.hatchzip.app.ui.OpenFailed
import dev.hatchzip.app.ui.OrphanGrants
import dev.hatchzip.app.ui.StartedRun
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.advanceUntilIdle
import kotlinx.coroutines.test.resetMain
import kotlinx.coroutines.test.runTest
import kotlinx.coroutines.test.setMain
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

/**
 * How a run that ended in place is settled: the emptied document is deleted
 * only while it is still the file the engine emptied, and before the run's
 * record goes; one that still holds bytes is left and said so; a run that
 * finished before the app was stopped is settled by the Start screen.
 */
@OptIn(ExperimentalCoroutinesApi::class)
class RunControllerTest {
    /** An engine whose one run has already finished, recording what the app asks of it. */
    private open class Finished(
        private val emptied: Boolean = false,
        private val left: Boolean = false,
        private val listed: List<UnfinishedRun> = emptyList(),
    ) : Engine {
        val calls = mutableListOf<String>()

        /** Runs the bridge no longer records: finished, forgotten or restored. */
        private val ended = mutableSetOf<RunId>()

        override fun open(fd: Int, documentUri: String, displayName: String, onPrimaryStorage: Boolean): EngineResult<OpenedArchive> =
            EngineResult.Ok(OpenedArchive(ArchiveHandle(1), displayName, 10))
        override fun plan(archive: ArchiveHandle, outputDir: String, password: String?, otherVolume: Boolean): EngineResult<SpacePlan> = error("unused")
        override fun start(archive: ArchiveHandle, outputDir: String, password: String?, outputTreeUri: String?, otherVolume: Boolean): EngineResult<RunId> = error("unused")
        override fun progress(run: RunId) = Progress(
            RunState.Finished, 10, 10, 1, 1, if (emptied || left) 10 else 0,
            archiveEmptied = emptied, archiveInode = if (emptied) INODE else 0, archiveLeft = left,
        )
        override fun cancel(run: RunId) = Unit
        override fun finish(run: RunId): EngineResult<Unit> {
            calls += "finish ${run.id}"
            ended += run
            return EngineResult.Ok(Unit)
        }
        override fun listRuns(): List<UnfinishedRun> = listed.filter { it.run !in ended }
        override fun restore(run: RunId): EngineResult<Restored> {
            calls += "restore ${run.id}"
            ended += run
            return EngineResult.Ok(Restored.Forgotten)
        }
        override fun forget(run: RunId): EngineResult<Unit> {
            calls += "forget ${run.id}"
            ended += run
            return EngineResult.Ok(Unit)
        }
        override fun release(archive: ArchiveHandle) {
            calls += "release"
        }
    }

    private val run = StartedRun(RunId("r"), ArchiveHandle(1), "a.zip", "content://docs/a.zip", "/out/a")

    private val scanned = mutableListOf<List<String>>()

    private fun settled(engine: Finished, deletion: Deletion): Pair<List<Pair<String, Long>>, RunController> {
        val dispatcher = StandardTestDispatcher()
        val deleted = mutableListOf<Pair<String, Long>>()
        lateinit var runs: RunController
        runTest(dispatcher) {
            // The test's own scope: the poll ends once the run is settled,
            // and advanceUntilIdle leaves backgroundScope's work alone.
            runs = RunController(engine, TestGrants(run.uri), dispatcher, this, deleteEmptied = { uri, inode ->
                deleted += uri to inode
                engine.calls += "delete"
                deletion
            }, scan = { scanned += it })
            runs.adopt(run)
            advanceUntilIdle()
        }
        return deleted to runs
    }

    @Test
    fun aFolderGrantAnotherRunStillHoldsIsKept() {
        val tree = "content://tree/Game"
        val other = UnfinishedRun(
            RunId("o"), "other.7z.001", "$tree/document/other.7z.001", "/out/other", 5, 10,
            inPlace = true, treeUri = tree, partNames = listOf("other.7z.001", "other.7z.002"),
        )
        val set = run.copy(uri = "$tree/document/a.7z.001", grantUri = tree)
        fun settle(engine: Finished): TestGrants {
            val grants = TestGrants(tree)
            val dispatcher = StandardTestDispatcher()
            runTest(dispatcher) {
                RunController(engine, grants, dispatcher, this).adopt(set)
                advanceUntilIdle()
            }
            return grants
        }
        // Two sets in one folder share its grant: the one still paused keeps it.
        assertEquals(setOf(tree), settle(Finished(listed = listOf(other))).held)
        // Once no run names the folder, its grant goes.
        assertTrue(settle(Finished()).held.isEmpty())
    }

    @Test
    fun anEmptiedArchiveIsDeletedWhileTheEngineStillHoldsIt() {
        val engine = Finished(emptied = true)
        val (deleted, runs) = settled(engine, Deletion.Deleted(null))
        assertEquals(listOf(run.uri to INODE), deleted)
        // Deleted before the engine lets go of the file, so its number is still its own.
        assertEquals(listOf("delete", "release", "finish r"), engine.calls)
        assertNull(runs.state.value?.message)
    }

    @Test
    fun theDeletedArchivesOldPathIsScanned() {
        val engine = Finished(emptied = true)
        settled(engine, Deletion.Deleted("/storage/emulated/0/Download/a.zip"))
        // The archive's old path, so MediaStore drops its row; then the output folder's files (none here).
        assertEquals(listOf("/storage/emulated/0/Download/a.zip"), scanned.first())
    }

    @Test
    fun aKeptArchiveIsNotDeleted() {
        val engine = Finished()
        val (deleted, _) = settled(engine, Deletion.Deleted(null))
        assertTrue(deleted.isEmpty())
        assertEquals(listOf("release", "finish r"), engine.calls)
    }

    @Test
    fun anArchiveThatCouldNotBeDeletedIsSaidSo() {
        val engine = Finished(emptied = true)
        val (_, runs) = settled(engine, Deletion.Failed)
        assertEquals(listOf("delete", "release", "finish r"), engine.calls)
        assertEquals(R.string.run_emptied_not_deleted, runs.state.value?.message.id())
    }

    @Test
    fun aDocumentTheCheckDoesNotRecogniseIsLeftAndSaidSo() {
        val engine = Finished(emptied = true)
        val (_, runs) = settled(engine, Deletion.NotTheArchive)
        assertEquals(listOf("delete", "release", "finish r"), engine.calls)
        assertEquals(R.string.run_emptied_left, runs.state.value?.message.id())
    }

    @Test
    fun anArchiveLeftWithBytesIsNotDeletedAndSaidSo() {
        val engine = Finished(left = true)
        val (deleted, runs) = settled(engine, Deletion.Deleted(null))
        assertTrue(deleted.isEmpty())
        assertEquals(listOf("release", "finish r"), engine.calls)
        assertEquals(R.string.run_archive_left, runs.state.value?.message.id())
    }

    /** A document opener whose open fails with [failure], or hands over a descriptor. */
    private class Opener(private val failure: Exception? = null) : DocumentOpener {
        val opened = mutableListOf<String>()

        override fun open(uri: String, takeGrant: Boolean, continuing: Boolean): PickedArchive {
            failure?.let { throw it }
            opened += uri
            return PickedArchive(7, uri, "a.zip", continuing, 0)
        }

        override fun openReadOnly(uri: String): PickedArchive {
            failure?.let { throw it }
            opened += "r $uri"
            return PickedArchive(8, uri, "a.zip", grantModesTaken = 0, sharedReadOnly = true)
        }

        override fun discard(picked: PickedArchive) = Unit

        override fun deleteIfEmptied(uri: String, inode: Long): Deletion = error("not after a restart")
    }

    private fun home(engine: Finished, grants: TestGrants, documents: DocumentOpener, body: suspend kotlinx.coroutines.test.TestScope.(HomeViewModel) -> Unit) {
        val dispatcher = StandardTestDispatcher()
        val store = ViewModelStore()
        Dispatchers.setMain(dispatcher)
        try {
            runTest(dispatcher) {
                val home = store.create { HomeViewModel(engine, grants, documents, OrphanGrants(engine, grants), dispatcher) }
                advanceUntilIdle()
                body(home)
            }
            store.clear()
        } finally {
            Dispatchers.resetMain()
            // A pick the test took holds its grant in this process-wide map.
            GrantsInUse.clear()
        }
    }

    /**
     * The end notification says what the Progress screen would: the end
     * message of a finished run when there is one, since the person may
     * have left that screen.
     */
    @Test
    fun theEndNotificationCarriesTheEndMessage() {
        fun ended(state: RunState, message: Message? = null, error: EngineError? = null) =
            endMessage(ActiveRun(run, Progress(state, 10, 10, 1, 1, 0, error), message = message))
        val left = Message.Text(R.string.run_emptied_left, listOf("a.zip"))
        assertEquals(left, ended(RunState.Finished, left))
        assertEquals(Message.Text(R.string.progress_finished), ended(RunState.Finished))
        assertEquals(Message.Text(R.string.notification_paused), ended(RunState.Paused))
        val io = EngineError(ErrorKind.Io, "disk")
        assertEquals(Message.Failed(io), ended(RunState.Failed, error = io))
        assertEquals(Message.Text(R.string.progress_stopped), ended(RunState.Failed))
        assertNull(ended(RunState.Running))
    }

    /** A Finished run whose document was not the emptied archive hands its end message to the notification. */
    @Test
    fun aLeftArchiveReachesTheEndNotification() {
        val dispatcher = StandardTestDispatcher()
        var settled: ActiveRun? = null
        runTest(dispatcher) {
            val runs = RunController(engine = Finished(emptied = true), grants = TestGrants(run.uri), io = dispatcher, scope = this, deleteEmptied = { _, _ ->
                Deletion.NotTheArchive
            }, scan = {}) { settled = it }
            runs.adopt(run)
            advanceUntilIdle()
        }
        assertEquals(Message.Text(R.string.run_emptied_left, listOf("a.zip")), endMessage(checkNotNull(settled)))
    }

    private val cut = UnfinishedRun(RunId("c"), "cut.zip", "content://docs/cut.zip", "/out/cut", 5, 10, inPlace = true)
    private val kept = UnfinishedRun(RunId("k"), "kept.zip", "content://docs/kept.zip", "/out/kept", 5, 10)

    @Test
    fun aCutArchiveThatIsGoneIsForgottenOnlyAfterAsking() {
        val engine = Finished(listed = listOf(cut))
        val grants = TestGrants(cut.documentUri)
        val gone = IllegalStateException("The archive could not be opened.", java.io.FileNotFoundException("no such file"))
        home(engine, grants, Opener(gone)) { home ->
            home.restore(cut)
            advanceUntilIdle()
            assertEquals(cut, home.state.value.forgetting)
            assertTrue(engine.calls.none { it.startsWith("restore") || it.startsWith("forget") })
            assertTrue(cut.documentUri in grants.held)

            home.forget(cut)
            advanceUntilIdle()
            assertTrue("forget c" in engine.calls)
            assertNull(home.state.value.forgetting)
            assertTrue(cut.documentUri !in grants.held)
            assertEquals(R.string.home_progress_dropped, home.state.value.message.id())
        }
    }

    @Test
    fun aCutArchiveOutOfReachIsKept() {
        val engine = Finished(listed = listOf(cut))
        val grants = TestGrants(cut.documentUri)
        val denied = OpenFailed(R.string.open_failed, SecurityException("no grant"))
        home(engine, grants, Opener(denied)) { home ->
            home.restore(cut)
            advanceUntilIdle()
            assertNull(home.state.value.forgetting)
            assertEquals(Message.Text(R.string.open_failed, detail = "no grant"), home.state.value.message)
            assertTrue(engine.calls.none { it.startsWith("restore") || it.startsWith("forget") })
            assertTrue(cut.documentUri in grants.held)
            assertEquals(listOf(cut), home.state.value.runs)
        }
    }

    @Test
    fun keepingTheRunChangesNothing() {
        val engine = Finished(listed = listOf(cut))
        val grants = TestGrants(cut.documentUri)
        val gone = IllegalStateException("gone", java.io.FileNotFoundException())
        home(engine, grants, Opener(gone)) { home ->
            home.restore(cut)
            advanceUntilIdle()
            home.keepRun()
            assertNull(home.state.value.forgetting)
            assertTrue(engine.calls.none { it.startsWith("forget") })
        }
    }

    @Test
    fun aKeptArchiveThatIsGoneIsGivenUpWithoutAsking() {
        val engine = Finished(listed = listOf(kept))
        val grants = TestGrants(kept.documentUri)
        val gone = IllegalStateException("gone", java.io.FileNotFoundException())
        home(engine, grants, Opener(gone)) { home ->
            home.restore(kept)
            advanceUntilIdle()
            assertNull(home.state.value.forgetting)
            assertTrue("restore k" in engine.calls)
        }
    }

    /** Another file at the same URI: the engine won't take it, so the run is offered to drop. */
    private open class Unopenable(listed: List<UnfinishedRun>) : Finished(listed = listed) {
        override fun open(fd: Int, documentUri: String, displayName: String, onPrimaryStorage: Boolean): EngineResult<OpenedArchive> =
            EngineResult.Err(EngineError(ErrorKind.NotInPlace, "not a file on this phone"))
    }

    /** The engine opens it but refuses to restore it: not the file the run began on. */
    private class Refusing(listed: List<UnfinishedRun>) : Finished(listed = listed) {
        override fun restore(run: RunId): EngineResult<Restored> {
            calls += "restore ${run.id}"
            return EngineResult.Err(EngineError(ErrorKind.Refused, "its file number is not the one the extraction began on"))
        }
    }

    /** Every entry is out: the engine refuses to restore it, and Continue is what finishes it. */
    private class AllOut(listed: List<UnfinishedRun>) : Finished(listed = listed) {
        override fun restore(run: RunId): EngineResult<Restored> {
            calls += "restore ${run.id}"
            return EngineResult.Err(
                EngineError(ErrorKind.Refused, "every entry is already extracted", ErrorDetail.AllExtracted),
            )
        }
    }

    /** A split archive extracted in place can't be rebuilt here: Continue finishes it. */
    private class SplitRefused(listed: List<UnfinishedRun>) : Finished(listed = listed) {
        override fun restore(run: RunId): EngineResult<Restored> {
            calls += "restore ${run.id}"
            return EngineResult.Err(
                EngineError(ErrorKind.Refused, "game.z01 is a split archive that can't be given back", ErrorDetail.SplitCannotRestore),
            )
        }
    }

    @Test
    fun restoringARunWhoseEntriesAreAllOutSaysContinueAndKeepsIt() {
        val engine = AllOut(listOf(cut))
        val grants = TestGrants(cut.documentUri)
        home(engine, grants, Opener()) { home ->
            home.restore(cut)
            advanceUntilIdle()
            assertNull("offered to forget a run Continue finishes", home.state.value.forgetting)
            assertEquals(Message.Text(R.string.error_all_extracted), home.state.value.message)
            assertEquals(listOf(cut), home.state.value.runs)
            assertTrue(cut.documentUri in grants.held)
            assertTrue(engine.calls.none { it.startsWith("forget") })
        }
    }

    @Test
    fun restoringAnInPlaceSplitRunSaysContinueAndKeepsItWithoutOpening() {
        val split = UnfinishedRun(
            RunId("s"),
            "game.z01",
            "content://tree/doc/game.z01",
            "/out/game",
            5,
            10,
            inPlace = true,
            treeUri = "content://tree/game",
            partNames = listOf("game.z01", "game.z02", "game.zip"),
        )
        val engine = Finished(listed = listOf(split))
        val grants = TestGrants(split.treeUri!!)
        val gone = IllegalStateException("no grant", java.io.FileNotFoundException("tree document"))
        val documents = Opener(gone)
        home(engine, grants, documents) { home ->
            home.restore(split)
            advanceUntilIdle()
            assertNull("offered to forget a paused split run", home.state.value.forgetting)
            assertEquals(Message.Text(R.string.error_split_cannot_restore), home.state.value.message)
            assertEquals(listOf(split), home.state.value.runs)
            assertTrue(split.treeUri in grants.held)
            assertTrue(documents.opened.isEmpty())
            assertTrue(engine.calls.none { it.startsWith("forget") || it.startsWith("restore") })
        }

        // Kept split runs still drop their progress cleanly on restore.
        val keptSplit = split.copy(run = RunId("ks"), inPlace = false)
        val keptEngine = Finished(listed = listOf(keptSplit))
        val keptGrants = TestGrants(keptSplit.treeUri!!)
        val keptDocuments = Opener(gone)
        home(keptEngine, keptGrants, keptDocuments) { home ->
            home.restore(keptSplit)
            advanceUntilIdle()
            assertNull(home.state.value.forgetting)
            assertTrue("restore ks" in keptEngine.calls)
            assertTrue(keptDocuments.opened.isEmpty())
            assertTrue(keptSplit.treeUri !in keptGrants.held)
        }
    }

    @Test
    fun restoringARunRefusedAsSplitCannotRestoreSaysContinueAndKeepsIt() {
        val engine = SplitRefused(listOf(cut))
        val grants = TestGrants(cut.documentUri)
        home(engine, grants, Opener()) { home ->
            home.restore(cut)
            advanceUntilIdle()
            assertNull("offered to forget a split run Continue finishes", home.state.value.forgetting)
            assertEquals(Message.Text(R.string.error_split_cannot_restore), home.state.value.message)
            assertEquals(listOf(cut), home.state.value.runs)
            assertTrue(cut.documentUri in grants.held)
            assertTrue(engine.calls.none { it.startsWith("forget") })
        }
    }

    @Test
    fun aCutRunWhoseDocumentIsAnotherFileIsOfferedToForget() {
        for (engine in listOf(Unopenable(listOf(cut)), Refusing(listOf(cut)))) {
            val grants = TestGrants(cut.documentUri)
            home(engine, grants, Opener()) { home ->
                home.restore(cut)
                advanceUntilIdle()
                // Asked first: never dropped on its own.
                assertEquals(cut, home.state.value.forgetting)
                assertTrue(engine.calls.none { it.startsWith("forget") })
                home.forget(cut)
                advanceUntilIdle()
                assertTrue("forget c" in engine.calls)
                assertTrue(cut.documentUri !in grants.held)
            }
        }
    }

    @Test
    fun aKeptRunWhoseDocumentIsAnotherFileIsDroppedWithoutAsking() {
        val engine = Unopenable(listOf(kept))
        val grants = TestGrants(kept.documentUri)
        val documents = Opener()
        home(engine, grants, documents) { home ->
            home.restore(kept)
            advanceUntilIdle()
            assertNull(home.state.value.forgetting)
            // A kept archive has nothing to rebuild: its progress is dropped
            // without opening the document at all.
            assertTrue("restore k" in engine.calls)
            assertTrue(documents.opened.isEmpty())
            assertTrue(kept.documentUri !in grants.held)
        }
    }

    /**
     * A kept run from a document another app shared: its one-time read
     * grant is gone after the app was stopped (SecurityException, not
     * FileNotFoundException). Restore drops it without opening anything, and
     * Continue, which opens it read only, drops it with a message instead
     * of leaving it stuck.
     */
    @Test
    fun aKeptRunWhoseSharedGrantIsGoneIsDroppedNotStuck() {
        val denied = IllegalStateException("The archive could not be opened.", SecurityException("no grant"))
        val engine = Finished(listed = listOf(kept))
        home(engine, TestGrants(), Opener(denied)) { home ->
            home.restore(kept)
            advanceUntilIdle()
            assertTrue("restore k" in engine.calls)
            assertNull(home.state.value.forgetting)
        }
        val again = Finished(listed = listOf(kept))
        home(again, TestGrants(), Opener(denied)) { home ->
            home.continueRun(kept)
            advanceUntilIdle()
            assertTrue("forget k" in again.calls)
            assertNull(home.state.value.opened)
            assertEquals(Message.Text(R.string.home_unreadable_dropped, listOf("kept.zip", kept.outputDir)), home.state.value.message)
        }
    }

    /**
     * A kept run whose document still has its persisted grant but can't be
     * opened, as when its SD card or USB drive is out: the run stays, so it
     * can continue once the drive is back.
     */
    @Test
    fun aKeptRunOnADriveThatIsOutIsKept() {
        val unmounted = IllegalStateException("The archive could not be opened.", java.io.FileNotFoundException("Missing root"))
        val engine = Finished(listed = listOf(kept))
        val grants = TestGrants(kept.documentUri)
        home(engine, grants, Opener(unmounted)) { home ->
            home.continueRun(kept)
            advanceUntilIdle()
            assertFalse("forget k" in engine.calls)
            assertNull(home.state.value.opened)
            assertEquals(listOf(kept), home.state.value.runs)
            assertTrue(kept.documentUri in grants.held)
            assertEquals(Message.Text(R.string.home_unreachable_kept, listOf("kept.zip")), home.state.value.message)
        }
    }

    /** Continue opens a kept run's document read only, an in-place run's read and write. */
    @Test
    fun continueOpensAKeptRunReadOnly() {
        val documents = Opener()
        // The in-place run holds its grant, as it does unless a restart lost it.
        home(Finished(listed = listOf(kept, cut)), TestGrants(cut.documentUri), documents) { home ->
            home.continueRun(kept)
            advanceUntilIdle()
            val picked = checkNotNull(home.takeOpened())
            assertTrue(picked.continuing)
            assertFalse(picked.sharedReadOnly)
            home.continueRun(cut)
            advanceUntilIdle()
            assertEquals(listOf("r ${kept.documentUri}", cut.documentUri), documents.opened)
        }
    }

    @Test
    fun aFolderGrantAPickOrAWatchedRunUsesIsKept() {
        val tree = "content://tree/Game"
        val finished = UnfinishedRun(
            RunId("f"), "a.7z.001", "$tree/document/a.7z.001", "/out/a", 0, 0,
            finished = true, inPlace = true, treeUri = tree, partNames = listOf("a.7z.001", "a.7z.002"),
        )
        // Set B in the same folder is on the Check screen, or running: the
        // engine lists neither, but its grant is in use.
        GrantsInUse.hold(tree)
        try {
            val grants = TestGrants(tree)
            home(Finished(listed = listOf(finished)), grants, Opener()) { }
            assertEquals(setOf(tree), grants.held)
        } finally {
            GrantsInUse.letGo(tree)
        }
        val grants = TestGrants(tree)
        home(Finished(listed = listOf(finished)), grants, Opener()) { }
        assertTrue(grants.held.isEmpty())
    }

    @Test
    fun theStartScreenSettlesARunThatFinishedBeforeTheAppStopped() {
        val finished = UnfinishedRun(RunId("f"), "b.zip", "content://docs/b.zip", "/out/b", 0, 0, finished = true, inPlace = true)
        val open = UnfinishedRun(RunId("o"), "c.zip", "content://docs/c.zip", "/out/c", 5, 10)
        val engine = Finished(listed = listOf(finished, open))
        val grants = TestGrants(finished.documentUri, open.documentUri)
        // After a restart nothing is deleted: the opener fails the test if asked.
        home(engine, grants, Opener()) { home ->
            assertEquals(listOf(open), home.state.value.runs)
            assertEquals(R.string.home_finished_while_closed, home.state.value.message.id())
        }
        assertTrue("finish f" in engine.calls)
        assertTrue("finish o" !in engine.calls)
        assertTrue(finished.documentUri !in grants.held)
        assertTrue(open.documentUri in grants.held)
    }

    private companion object {
        const val INODE = 4242L
    }
}

private fun Message?.id() = (this as? Message.Text)?.id
