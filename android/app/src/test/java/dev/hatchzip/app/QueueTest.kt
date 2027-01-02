package dev.hatchzip.app

import dev.hatchzip.app.engine.ArchiveHandle
import dev.hatchzip.app.engine.Engine
import dev.hatchzip.app.engine.EngineError
import dev.hatchzip.app.engine.EngineResult
import dev.hatchzip.app.engine.SpacePlan
import dev.hatchzip.app.engine.ErrorDetail
import dev.hatchzip.app.engine.ErrorKind
import dev.hatchzip.app.engine.FakeEngine
import dev.hatchzip.app.engine.Progress
import dev.hatchzip.app.engine.RunId
import dev.hatchzip.app.engine.RunState
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.TestScope
import kotlinx.coroutines.test.advanceTimeBy
import kotlinx.coroutines.test.resetMain
import kotlinx.coroutines.test.runCurrent
import kotlinx.coroutines.test.runTest
import kotlinx.coroutines.test.setMain
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Test
import java.io.File
import kotlin.io.path.createTempDirectory

/** The queue's own sums, which the screen, the notification and the service go by. */
class QueueModelTest {
    private fun item(name: String, state: ItemState = ItemState.Waiting, persisted: Boolean = true) =
        QueueItem("content://docs/$name", name, persisted, state)

    @Test
    fun positionCountsTheArchiveGoingFromOne() {
        val q = Queue(
            listOf(item("a.zip", ItemState.Extracted), item("b.zip", ItemState.Skipped), item("c.zip", ItemState.Going), item("d.zip")),
            started = true,
        )
        assertEquals(3, q.position)
        assertEquals("c.zip", q.current?.displayName)
        assertEquals(1, q.extracted)
        assertEquals(1, q.skipped)
        assertTrue(q.going)
        assertFalse(q.finished)
    }

    @Test
    fun aFinishedQueueIsNeitherGoingNorWaitingToContinue() {
        val q = Queue(listOf(item("a.zip", ItemState.Extracted), item("b.zip", ItemState.Skipped)), started = true, paused = true)
        assertTrue(q.finished)
        assertFalse(q.going)
        assertFalse(q.waitingToContinue)
        assertNull(q.current)
        assertEquals(2, q.position)
    }

    @Test
    fun aQueueNotStartedIsNotGoing() {
        assertFalse(Queue(listOf(item("a.zip"))).going)
    }

    /** Only items that have not ended keep a grant, and only one the app could persist. */
    @Test
    fun grantsAreKeptForItemsNotEnded() {
        val q = Queue(
            listOf(item("a.zip", ItemState.Extracted), item("b.zip", ItemState.Going), item("c.zip"), item("d.zip", persisted = false)),
        )
        assertEquals(listOf("content://docs/b.zip", "content://docs/c.zip"), q.grantUris)
    }
}

class QueueStoreTest {
    private val dir = createTempDirectory("hatchzip-queue").toFile()
    private val file = File(dir, "queue.json")

    @After
    fun tearDown() {
        dir.deleteRecursively()
    }

    @Test
    fun aQueueReadsBackAsItWasWritten() {
        val q = Queue(
            listOf(
                QueueItem("content://docs/a.zip", "a.zip", true, ItemState.Extracted, run = "run-1"),
                QueueItem("content://docs/b.zip", "b.zip", true, ItemState.Skipped, skip = Skip(SkipReason.NoSpace, bytes = 123 * MB)),
                QueueItem(
                    "content://docs/c.7z", "c.7z", true, ItemState.Skipped, run = "run-2",
                    skip = Skip(SkipReason.Stopped, EngineError(ErrorKind.Io, "Could not write", ErrorDetail.NoSpace(42))),
                ),
                QueueItem("content://docs/d.zip", "d.zip", true, ItemState.Skipped, skip = Skip(SkipReason.Refused, EngineError(ErrorKind.Refused, "links", ErrorDetail.MissingPart("d.z01")))),
                QueueItem("content://docs/h.rar", "h.rar", true, ItemState.Skipped, skip = Skip(SkipReason.Refused, EngineError(ErrorKind.Refused, "goes on", ErrorDetail.NextVolume("h.r00")))),
                QueueItem("content://docs/i.z01", "i.z01", true, ItemState.Skipped, skip = Skip(SkipReason.Refused, EngineError(ErrorKind.Refused, "split", ErrorDetail.SplitCannotRestore))),
                QueueItem("content://docs/e.zip", "e.zip", true, ItemState.Skipped, skip = Skip(SkipReason.RefusedNames, detail = "a:b\nc|d")),
                QueueItem("content://chat/f.zip", "f.zip", false, ItemState.Going, run = "run-3"),
                QueueItem("content://docs/g.zip", "g.zip", true),
            ),
            started = true,
            paused = true,
            leftOut = 3,
        )
        QueueStore(file).save(q)
        assertEquals(q, QueueStore(file).load())
    }

    @Test
    fun noFileIsNoQueue() {
        assertNull(QueueStore(file).load())
        assertFalse(QueueStore.unfinishedIn(file))
    }

    /** A file this build can't read is no queue, not a crash at start. */
    @Test
    fun aDamagedFileIsNoQueue() {
        file.writeText("{\"items\": [")
        assertNull(QueueStore(file).load())
    }

    @Test
    fun savingNoQueueDeletesTheFile() {
        QueueStore(file).save(Queue(listOf(QueueItem("content://docs/a.zip", "a.zip", true))))
        assertTrue(file.isFile)
        QueueStore(file).save(null)
        assertFalse(file.exists())
    }

    /** What the boot receiver asks: a started queue with archives left. */
    @Test
    fun onlyAStartedUnfinishedQueueIsWaiting() {
        val waiting = QueueItem("content://docs/a.zip", "a.zip", true)
        QueueStore(file).save(Queue(listOf(waiting)))
        assertFalse(QueueStore.unfinishedIn(file))
        QueueStore(file).save(Queue(listOf(waiting), started = true, paused = true))
        assertTrue(QueueStore.unfinishedIn(file))
        QueueStore(file).save(Queue(listOf(waiting.copy(state = ItemState.Extracted)), started = true))
        assertFalse(QueueStore.unfinishedIn(file))
    }
}

/**
 * A queue run through the real RunController and the fake engine: one
 * archive at a time, skipping what can't be extracted, pausing and coming
 * back paused after the process died, and keeping a grant only while an
 * item or a run needs it.
 */
@OptIn(ExperimentalCoroutinesApi::class)
class QueueControllerTest {
    private val dispatcher = StandardTestDispatcher()
    private val descriptors = TestDescriptors()
    private val dir = createTempDirectory("hatchzip-queue").toFile()
    private val records = File(dir, "runs.tsv")
    private val store = QueueStore(File(dir, "queue.json"))
    private val outputs = OutputFolder(PARENT) { false }

    /** An output folder named "big" has no room for anything. */
    private fun engine() = FakeEngine(
        descriptors = descriptors,
        freeBytes = { if ("big" in it) 1 * MB else 10 * GB },
        clock = { dispatcher.scheduler.currentTime },
        bytesPerMilli = 40_000,
        failingNames = setOf("broken.zip"),
        records = records,
        passwords = mapOf("secret.zip" to SECRET),
    )

    private class App(val engine: Engine, val runs: RunController, val queue: QueueController, val finished: MutableList<Queue>)

    private fun TestScope.app(
        grants: TestGrants,
        documents: DocumentOpener,
        engine: Engine = engine(),
        store: QueueStore = this@QueueControllerTest.store,
        packing: () -> Boolean = { false },
    ): App {
        val finished = mutableListOf<Queue>()
        lateinit var queue: QueueController
        val runs = RunController(engine, grants, dispatcher, backgroundScope, deleteEmptied = documents::deleteIfEmptied) { queue.settled(it) }
        queue = QueueController(engine, grants, documents, outputs, runs, store, dispatcher, backgroundScope, packing = packing) { finished += it }
        return App(engine, runs, queue, finished)
    }

    private fun uri(name: String) = "content://docs/$name"

    /**
     * Lets every run of a queue go to its end. The queue and the run's poll
     * live in backgroundScope, which advanceUntilIdle does not wait for, so
     * time is moved on: 100 MB at 40 MB per second is 2.5 s a run.
     */
    private fun TestScope.settle() {
        advanceTimeBy(60_000)
        runCurrent()
    }

    @Before
    fun setUp() = Dispatchers.setMain(dispatcher)

    @After
    fun tearDown() {
        Dispatchers.resetMain()
        GrantsInUse.clear()
        dir.deleteRecursively()
    }

    @Test
    fun pausedQueueCannotResumeWhilePacking() = runTest(dispatcher) {
        val grants = TestGrants()
        var packing = false
        val app = app(grants, TestDocumentOpener(grants, descriptors), packing = { packing })
        assertTrue(app.queue.create(listOf(uri("a.zip"), uri("b.zip"))))
        app.queue.start()
        app.queue.pause()
        settle()
        packing = true
        app.queue.start()
        assertTrue(app.queue.state.value!!.paused)
        assertFalse(app.queue.working.value)
        packing = false
        app.queue.start()
        settle()
        assertTrue(app.queue.state.value!!.finished)
    }

    @Test
    fun eachArchiveIsExtractedInTurnAndOneThatCantBeIsSkipped() = runTest(dispatcher) {
        val grants = TestGrants()
        val documents = TestDocumentOpener(grants, descriptors)
        val app = app(grants, documents)
        val names = listOf("a.zip", "notes.txt", "broken.zip", "big.zip", "secret.zip", "game.7z.001", "b.zip")

        assertTrue(app.queue.create(names.map(::uri)))
        assertEquals(names.map(::uri).toSet(), grants.held)
        app.queue.start()
        settle()

        val q = app.queue.state.value!!
        assertTrue(q.finished)
        assertEquals(
            listOf(ItemState.Extracted, ItemState.Skipped, ItemState.Skipped, ItemState.Skipped, ItemState.Skipped, ItemState.Skipped, ItemState.Extracted),
            q.items.map { it.state },
        )
        assertEquals(
            listOf(null, SkipReason.NotArchive, SkipReason.Stopped, SkipReason.NoSpace, SkipReason.PasswordNeeded, SkipReason.SplitPart, null),
            q.items.map { it.skip?.why },
        )
        assertEquals(ErrorKind.Io, q.items[2].skip?.error?.kind)
        assertTrue(q.items[3].skip!!.bytes > 0)
        // Said once, when the last one ended.
        assertEquals(listOf(q), app.finished)
        // Only the stopped run keeps its grant, to be continued or restored from Start.
        assertEquals(setOf(uri("broken.zip")), grants.held)
        assertEquals(listOf("broken.zip"), app.engine.listRuns().map { it.displayName })
        // Every descriptor opened was closed.
        assertEquals(descriptors.sizes.keys, descriptors.closed.toSet())
        // The file says the same, for the next process.
        assertEquals(q, store.load())
    }

    @Test
    fun theQueueRunsOneArchiveAtATime() = runTest(dispatcher) {
        val grants = TestGrants()
        val app = app(grants, TestDocumentOpener(grants, descriptors))
        app.queue.create(listOf(uri("a.zip"), uri("b.zip")))
        app.queue.start()
        advanceTimeBy(1_000)
        runCurrent()

        val q = app.queue.state.value!!
        assertEquals(listOf(ItemState.Going, ItemState.Waiting), q.items.map { it.state })
        assertEquals(1, app.engine.listRuns().size)
        assertEquals(q.items[0].run, app.runs.running?.id)
    }

    /**
     * Paused, the run stops at its batch boundary and the queue with it; the
     * process dies; the next one finds the queue paused, and Continue goes
     * on with that same run, then the rest.
     */
    @Test
    fun aPausedQueueComesBackPausedAndContinuesItsRun() = runTest(dispatcher) {
        val grants = TestGrants()
        val documents = TestDocumentOpener(grants, descriptors)
        val before = app(grants, documents)
        before.queue.create(listOf(uri("a.zip"), uri("b.zip")))
        before.queue.start()
        advanceTimeBy(1_000)
        runCurrent()
        before.queue.pause()
        advanceTimeBy(1_000)
        runCurrent()

        val paused = before.queue.state.value!!
        assertTrue(paused.waitingToContinue)
        val run = paused.items[0].run!!
        assertEquals(listOf(RunState.Paused), before.engine.listRuns().map { before.engine.progress(it.run).state })

        // A new process: no holds, the engine and the queue read from their files.
        GrantsInUse.clear()
        val after = app(grants, documents)
        after.queue.load()
        val loaded = after.queue.state.value!!
        assertTrue(loaded.waitingToContinue)
        assertEquals(setOf(uri("a.zip"), uri("b.zip")), after.queue.grantUris())
        // The startup sweep keeps them.
        grants.held += "content://docs/orphan.zip"
        dev.hatchzip.app.ui.OrphanGrants(after.engine, grants) { after.queue.grantUris() }.sweepOnce()
        assertEquals(setOf(uri("a.zip"), uri("b.zip")), grants.held)

        after.queue.start()
        runCurrent()
        assertEquals(run, after.runs.running?.id)
        settle()

        val done = after.queue.state.value!!
        assertEquals(listOf(ItemState.Extracted, ItemState.Extracted), done.items.map { it.state })
        assertEquals(run, done.items[0].run)
        assertTrue(after.engine.listRuns().isEmpty())
        assertTrue(grants.held.isEmpty())
    }

    /** A run of the queue continued or dropped from the Start screen while paused is not started again. */
    @Test
    fun aRunEndedFromTheStartScreenIsNotStartedAgain() = runTest(dispatcher) {
        val grants = TestGrants()
        val app = app(grants, TestDocumentOpener(grants, descriptors))
        app.queue.create(listOf(uri("a.zip"), uri("b.zip")))
        app.queue.start()
        advanceTimeBy(1_000)
        runCurrent()
        app.queue.pause()
        advanceTimeBy(1_000)
        runCurrent()
        val run = app.queue.state.value!!.items[0].run!!
        app.engine.forget(RunId(run))

        app.queue.start()
        settle()

        val q = app.queue.state.value!!
        assertEquals(listOf(SkipReason.EndedElsewhere, null), q.items.map { it.skip?.why })
        assertEquals(ItemState.Extracted, q.items[1].state)
        assertTrue(grants.held.isEmpty())
    }

    /** Android keeps 512 persisted grants at most: a queue takes what is left under its limit, and counts the rest. */
    @Test
    fun aQueueStaysUnderTheGrantCap() = runTest(dispatcher) {
        val grants = TestGrants(*Array(Queue.MAX_GRANTS - 2) { "content://other/$it" })
        val app = app(grants, TestDocumentOpener(grants, descriptors))

        app.queue.create(listOf(uri("a.zip"), uri("b.zip"), uri("c.zip"), uri("a.zip")))

        val q = app.queue.state.value!!
        assertEquals(listOf("a.zip", "b.zip"), q.items.map { it.displayName })
        assertEquals(1, q.leftOut)
        assertEquals(Queue.MAX_GRANTS, grants.held.size)
    }

    /** Leaving a queue before it started gives back what it took, but not a grant a run still needs. */
    @Test
    fun clearingAQueueNotStartedGivesBackItsGrants() = runTest(dispatcher) {
        val grants = TestGrants()
        val documents = TestDocumentOpener(grants, descriptors)
        val app = app(grants, documents)
        // An unfinished run of b.zip from before, which holds its grant.
        descriptors.sizes[1] = 100 * MB
        val opened = (app.engine.open(1, uri("b.zip"), "b.zip", false) as dev.hatchzip.app.engine.EngineResult.Ok).value
        app.engine.start(opened.handle, "$PARENT/b")
        app.engine.cancel(app.engine.listRuns().single().run)
        grants.held += uri("b.zip")

        app.queue.create(listOf(uri("a.zip"), uri("b.zip")))
        app.queue.clear()
        settle()

        assertNull(app.queue.state.value)
        assertEquals(setOf(uri("b.zip")), grants.held)
        assertNull(store.load())
    }

    @Test
    fun aDocumentThatCantBeReadIsSkippedAtOnce() = runTest(dispatcher) {
        val grants = TestGrants()
        val documents = TestDocumentOpener(grants, descriptors)
        documents.unreadable += uri("gone.zip")
        val app = app(grants, documents)

        app.queue.create(listOf(uri("gone.zip"), uri("a.zip")))
        val q = app.queue.state.value!!
        assertEquals(SkipReason.Unreadable, q.items[0].skip?.why)
        assertEquals(setOf(uri("a.zip")), grants.held)
        app.queue.start()
        settle()
        assertEquals(ItemState.Extracted, app.queue.state.value!!.items[1].state)
    }

    /** One unfinished queue at a time: a new pick shows it rather than replacing it. */
    @Test
    fun anUnfinishedQueueIsNotReplaced() = runTest(dispatcher) {
        val grants = TestGrants()
        val app = app(grants, TestDocumentOpener(grants, descriptors))
        app.queue.create(listOf(uri("a.zip"), uri("b.zip")))
        app.queue.start()
        advanceTimeBy(500)
        runCurrent()

        assertFalse(app.queue.create(listOf(uri("c.zip"), uri("d.zip"))))
        assertEquals(listOf("a.zip", "b.zip"), app.queue.state.value!!.items.map { it.displayName })
        // Not going, it can't be cleared either.
        app.queue.clear()
        assertTrue(app.queue.state.value!!.going)
    }

    /** The queue's runs are its own to report: the app posts one notification for the queue, not one per archive. */
    @Test
    fun theQueueOwnsItsRuns() = runTest(dispatcher) {
        val grants = TestGrants()
        val settled = mutableListOf<Boolean>()
        val engine = engine()
        lateinit var queue: QueueController
        val runs = RunController(engine, grants, dispatcher, backgroundScope) { settled += queue.settled(it) }
        queue = QueueController(engine, grants, TestDocumentOpener(grants, descriptors), outputs, runs, store, dispatcher, backgroundScope)
        queue.create(listOf(uri("a.zip"), uri("b.zip")))
        queue.start()
        settle()

        assertEquals(listOf(true, true), settled)
    }

    /** Calls [onPlan] as an archive is planned, the moment a queue hands over to its next archive. */
    private class Planning(val inner: Engine) : Engine by inner {
        var onPlan: () -> Unit = {}
        var onStart: () -> Unit = {}
        var onRelease: () -> Unit = {}

        /** How long a cancelled run still reports itself running, as one winding down to its batch boundary does. */
        var stopLagMillis = 0L
        var clock: () -> Long = { 0 }
        private val cancelledAt = mutableMapOf<RunId, Long>()

        override fun plan(archive: ArchiveHandle, outputDir: String, password: String?, otherVolume: Boolean): EngineResult<SpacePlan> {
            val hook = onPlan
            onPlan = {}
            hook()
            return inner.plan(archive, outputDir, password, otherVolume)
        }

        override fun start(archive: ArchiveHandle, outputDir: String, password: String?, outputTreeUri: String?, otherVolume: Boolean): EngineResult<RunId> {
            val hook = onStart
            onStart = {}
            hook()
            return inner.start(archive, outputDir, password, outputTreeUri, otherVolume)
        }

        override fun release(archive: ArchiveHandle) {
            val hook = onRelease
            onRelease = {}
            hook()
            inner.release(archive)
        }

        /** The stop flag comes too late: the run goes on to its end, as one that finishes within its first batch. */
        var ignoreCancel = false

        override fun cancel(run: RunId) {
            cancelledAt[run] = clock()
            if (!ignoreCancel) inner.cancel(run)
        }

        /** A finished run reports its archive emptied, for the document to be deleted. */
        var emptied = false

        /** [finish] fails, as when the run's record can't be dropped. */
        var finishFails = false

        override fun progress(run: RunId): Progress {
            val p = inner.progress(run).let { if (emptied && it.state == RunState.Finished) it.copy(archiveEmptied = true, archiveInode = INODE) else it }
            val at = cancelledAt[run] ?: return p
            // A run that ended (or ignored the stop and ended) reports itself running as long.
            return if (p.state != RunState.Running && clock() < at + stopLagMillis) p.copy(state = RunState.Running) else p
        }

        override fun finish(run: RunId): EngineResult<Unit> =
            if (finishFails) EngineResult.Err(EngineError(ErrorKind.Io, "could not drop the record")) else inner.finish(run)
    }

    /** Something unexpected thrown while an archive is opened skips it with the reason; the queue goes on, not stuck. */
    @Test
    fun anErrorOpeningAnArchiveSkipsItAndTheQueueGoesOn() = runTest(dispatcher) {
        val grants = TestGrants()
        val engine = Planning(engine())
        val app = app(grants, TestDocumentOpener(grants, descriptors), engine)
        engine.onPlan = { throw IllegalStateException("the provider went away") }
        app.queue.create(listOf(uri("a.zip"), uri("b.zip")))
        app.queue.start()
        settle()

        val q = app.queue.state.value!!
        assertEquals(listOf(ItemState.Skipped, ItemState.Extracted), q.items.map { it.state })
        assertEquals(SkipReason.Refused, q.items[0].skip?.why)
        assertEquals("the provider went away", q.items[0].skip?.detail)
        assertTrue(q.finished)
        assertFalse(app.queue.working.value)
        assertEquals(descriptors.sizes.keys, descriptors.closed.toSet())
        assertTrue(grants.held.isEmpty())
    }

    /** An Error, not only an Exception, skips the archive: the item can't stay going with nothing running it. */
    @Test
    fun anErrorOfTheRuntimeSkipsTheArchiveToo() = runTest(dispatcher) {
        val grants = TestGrants()
        val engine = Planning(engine())
        val app = app(grants, TestDocumentOpener(grants, descriptors), engine)
        engine.onPlan = { throw OutOfMemoryError() }
        app.queue.create(listOf(uri("a.zip"), uri("b.zip")))
        app.queue.start()
        settle()

        val q = app.queue.state.value!!
        assertEquals(listOf(ItemState.Skipped, ItemState.Extracted), q.items.map { it.state })
        // No message: the error's name is shown.
        assertEquals("OutOfMemoryError", q.items[0].skip?.detail)
        assertEquals(descriptors.sizes.keys, descriptors.closed.toSet())
    }

    /** Adopts a run of another archive as the queue's run starts, as a run from the Check screen would be. */
    private fun TestScope.anotherRunAsTheQueueStarts(engine: Planning, app: App) {
        engine.onStart = {
            descriptors.sizes[1] = 100 * MB
            val other = (engine.inner.open(1, uri("other.zip"), "other.zip", false) as EngineResult.Ok).value
            val run = (engine.inner.start(other.handle, "$PARENT/other") as EngineResult.Ok).value
            app.runs.adopt(dev.hatchzip.app.ui.StartedRun(run, other.handle, "other.zip", uri("other.zip"), "$PARENT/other"))
        }
    }

    /**
     * Cancelled for another run, the queue's run finished anyway before it
     * saw the stop: it is settled as a watched run is (its record finished,
     * its handle released, its grant given back) and counts as extracted,
     * not as ended elsewhere.
     */
    @Test
    fun aCancelledRunThatFinishedAnywayIsSettled() = runTest(dispatcher) {
        val grants = TestGrants()
        val engine = Planning(engine()).apply { ignoreCancel = true }
        val app = app(grants, TestDocumentOpener(grants, descriptors), engine)
        anotherRunAsTheQueueStarts(engine, app)
        app.queue.create(listOf(uri("a.zip")))
        app.queue.start()
        runCurrent()
        // Written before the wait: a kill now finds the run.
        assertTrue(store.load()!!.items[0].run != null)
        settle()

        val q = app.queue.state.value!!
        assertEquals(listOf(ItemState.Extracted), q.items.map { it.state })
        assertTrue(q.finished)
        assertTrue(engine.listRuns().isEmpty())
        assertTrue(grants.held.isEmpty())
        assertEquals(descriptors.sizes.keys, descriptors.closed.toSet())
        assertEquals(listOf(q), app.finished)
    }

    /**
     * Cancelled for another run, the queue's run ignored the stop and was
     * still reported running when the wait ran out; it finished after. On
     * Continue it is settled, not taken for one ended elsewhere: extracted,
     * its emptied document deleted while its handle was still open, its
     * grant given back.
     */
    @Test
    fun aCancelledRunThatFinishedAfterTheWaitIsSettledOnContinue() = runTest(dispatcher) {
        val grants = TestGrants()
        val engine = Planning(engine()).apply {
            ignoreCancel = true
            emptied = true
            stopLagMillis = 4 * 60 * 1000
            clock = { dispatcher.scheduler.currentTime }
        }
        val documents = TestDocumentOpener(grants, descriptors)
        val a = uri("a.zip")
        // The queue's descriptors (from 100; the other run's is 1) still open as a.zip is deleted.
        val openAtDelete = mutableListOf<Int>()
        val pinning = object : DocumentOpener by documents {
            override fun deleteIfEmptied(uri: String, inode: Long): Deletion {
                if (uri == a) openAtDelete += descriptors.sizes.keys.filter { it >= 100 && it !in descriptors.closed }
                return documents.deleteIfEmptied(uri, inode)
            }
        }
        val app = app(grants, pinning, engine)
        anotherRunAsTheQueueStarts(engine, app)
        app.queue.create(listOf(uri("a.zip")))
        app.queue.start()
        advanceTimeBy(3 * 60 * 1000 + 1_000)
        runCurrent()
        assertFalse(app.queue.working.value)
        assertTrue(app.queue.state.value!!.waitingToContinue)

        advanceTimeBy(2 * 60 * 1000)
        runCurrent()
        app.queue.start()
        settle()

        val q = app.queue.state.value!!
        assertEquals(listOf(ItemState.Extracted), q.items.map { it.state })
        assertNull(q.items[0].skip)
        assertEquals(listOf(q), app.finished)
        assertEquals(listOf(a to INODE), documents.deleted.filter { it.first == a })
        // Its handle still pinned the file as it was deleted.
        assertEquals(1, openAtDelete.size)
        assertTrue(engine.listRuns().isEmpty())
        assertTrue(grants.held.isEmpty())
        assertEquals(descriptors.sizes.keys, descriptors.closed.toSet())
    }

    /**
     * Continue pressed while a cancelled run that outlived the wait still
     * goes waits for it again, then goes on with that same run: no second
     * run of the archive is started.
     */
    @Test
    fun continueAfterTheWaitGoesOnWithTheSameRun() = runTest(dispatcher) {
        val grants = TestGrants()
        val engine = Planning(engine()).apply {
            stopLagMillis = 4 * 60 * 1000
            clock = { dispatcher.scheduler.currentTime }
        }
        val app = app(grants, TestDocumentOpener(grants, descriptors), engine)
        anotherRunAsTheQueueStarts(engine, app)
        app.queue.create(listOf(uri("a.zip")))
        app.queue.start()
        advanceTimeBy(3 * 60 * 1000 + 1_000)
        runCurrent()
        val run = app.queue.state.value!!.items[0].run!!
        assertFalse(app.queue.working.value)

        // Still going: Continue waits for it, with the service up.
        app.queue.start()
        advanceTimeBy(30_000)
        runCurrent()
        assertTrue(app.queue.working.value)
        assertNull(app.runs.running)
        assertEquals(listOf(RunId(run)), engine.listRuns().filter { it.displayName == "a.zip" }.map { it.run })

        settle()
        val q = app.queue.state.value!!
        assertEquals(listOf(ItemState.Extracted), q.items.map { it.state })
        assertEquals(run, q.items[0].run)
        assertTrue(engine.listRuns().isEmpty())
        assertTrue(grants.held.isEmpty())
        assertEquals(descriptors.sizes.keys, descriptors.closed.toSet())
    }

    /**
     * A cancelled run that failed before it saw the stop is settled as
     * stopped: skipped with its error, its handle released, its record and
     * grant kept for the Start screen.
     */
    @Test
    fun aCancelledRunThatFailedAnywayIsSkippedAsStopped() = runTest(dispatcher) {
        val grants = TestGrants()
        val engine = Planning(engine()).apply { ignoreCancel = true }
        val app = app(grants, TestDocumentOpener(grants, descriptors), engine)
        anotherRunAsTheQueueStarts(engine, app)
        app.queue.create(listOf(uri("broken.zip")))
        app.queue.start()
        settle()

        val q = app.queue.state.value!!
        assertEquals(listOf(ItemState.Skipped), q.items.map { it.state })
        assertEquals(SkipReason.Stopped, q.items[0].skip?.why)
        assertEquals(ErrorKind.Io, q.items[0].skip?.error?.kind)
        assertEquals(listOf(q), app.finished)
        assertEquals(listOf("broken.zip"), engine.listRuns().map { it.displayName })
        assertEquals(setOf(uri("broken.zip")), grants.held)
        assertEquals(descriptors.sizes.keys, descriptors.closed.toSet())
        assertFalse(app.queue.working.value)
    }

    /** A cancelled run that finished anyway but whose end could not be recorded is extracted, with the error under it. */
    @Test
    fun aFailedFinishOfACancelledRunIsShown() = runTest(dispatcher) {
        val grants = TestGrants()
        val engine = Planning(engine()).apply {
            ignoreCancel = true
            finishFails = true
        }
        val app = app(grants, TestDocumentOpener(grants, descriptors), engine)
        anotherRunAsTheQueueStarts(engine, app)
        app.queue.create(listOf(uri("a.zip")))
        app.queue.start()
        settle()

        val item = app.queue.state.value!!.items.single()
        assertEquals(ItemState.Extracted, item.state)
        assertEquals("could not drop the record", item.skip?.error?.message)
        assertEquals(item, store.load()!!.items.single())
    }

    /** A cancelled run that never reports itself stopped is waited for 3 minutes, then left paused for Continue. */
    @Test
    fun theWaitForACancelledRunEnds() = runTest(dispatcher) {
        val grants = TestGrants()
        val engine = Planning(engine()).apply {
            stopLagMillis = 60 * 60 * 1000
            clock = { dispatcher.scheduler.currentTime }
        }
        val app = app(grants, TestDocumentOpener(grants, descriptors), engine)
        anotherRunAsTheQueueStarts(engine, app)
        app.queue.create(listOf(uri("a.zip")))
        app.queue.start()
        advanceTimeBy(2 * 60 * 1000)
        runCurrent()
        assertTrue(app.queue.working.value)

        advanceTimeBy(2 * 60 * 1000)
        runCurrent()
        assertFalse(app.queue.working.value)
        val q = app.queue.state.value!!
        assertTrue(q.waitingToContinue)
        assertTrue(q.items[0].run != null)
    }

    /**
     * The queue's run started while a run of its own was adopted: it is
     * cancelled, and the queue stays working (the service up) until it has
     * stopped at its batch boundary. Continue, once the other run is done,
     * goes on with that same run.
     */
    @Test
    fun aRunCancelledForAnotherIsWaitedForThenContinued() = runTest(dispatcher) {
        val grants = TestGrants()
        val engine = Planning(engine()).apply {
            stopLagMillis = 1_000
            clock = { dispatcher.scheduler.currentTime }
        }
        val app = app(grants, TestDocumentOpener(grants, descriptors), engine)
        engine.onStart = {
            descriptors.sizes[1] = 100 * MB
            val other = (engine.inner.open(1, uri("other.zip"), "other.zip", false) as EngineResult.Ok).value
            val run = (engine.inner.start(other.handle, "$PARENT/other") as EngineResult.Ok).value
            app.runs.adopt(dev.hatchzip.app.ui.StartedRun(run, other.handle, "other.zip", uri("other.zip"), "$PARENT/other"))
        }
        app.queue.create(listOf(uri("a.zip")))
        app.queue.start()
        runCurrent()

        // Cancelled, still winding down: the queue waits for it.
        assertTrue(app.queue.working.value)
        assertEquals(setOf("a.zip", "other.zip"), engine.listRuns().map { it.displayName }.toSet())
        advanceTimeBy(500)
        runCurrent()
        assertTrue(app.queue.working.value)

        advanceTimeBy(1_000)
        runCurrent()
        assertFalse(app.queue.working.value)
        val paused = app.queue.state.value!!
        assertTrue(paused.waitingToContinue)
        val run = paused.items[0].run!!
        assertEquals(ItemState.Going, paused.items[0].state)

        // The other run ends; Continue goes on with the queue's own run.
        advanceTimeBy(5_000)
        runCurrent()
        assertNull(app.runs.running)
        app.queue.start()
        settle()

        val done = app.queue.state.value!!
        assertEquals(listOf(ItemState.Extracted), done.items.map { it.state })
        assertEquals(run, done.items[0].run)
        assertTrue(engine.listRuns().isEmpty())
        assertTrue(grants.held.isEmpty())
    }

    /**
     * Pause pressed on the main thread while the engine starts the next run,
     * which can take as long as reading the archive again: Pause returns at
     * once (no ANR, and Service.onTimeout returns in time), and the run that
     * started is paused through RunController as soon as it is adopted.
     */
    @Test
    fun pauseDoesNotWaitForARunToStart() = runTest(dispatcher) {
        val grants = TestGrants()
        val engine = Planning(engine())
        val app = app(grants, TestDocumentOpener(grants, descriptors), engine)
        var returned = false
        engine.onStart = {
            // The start is in progress on this thread; Pause comes from another.
            val main = Thread { app.queue.pause() }.apply { start() }
            main.join(1_000)
            returned = !main.isAlive
        }
        app.queue.create(listOf(uri("a.zip"), uri("b.zip")))
        app.queue.start()
        settle()

        assertTrue("Pause waited for the engine's start", returned)
        val q = app.queue.state.value!!
        assertTrue(q.waitingToContinue)
        val run = q.items[0].run
        assertEquals(ItemState.Going, q.items[0].state)
        assertEquals(listOf(RunId(run!!)), engine.listRuns().map { it.run })
        assertEquals(RunState.Paused, engine.progress(RunId(run)).state)
        assertNull(app.runs.running)
        assertFalse(app.queue.working.value)
    }

    /** Continue pressed in the moment between a deferred archive and the queue pausing for it: the queue goes on. */
    @Test
    fun continuePressedAsTheQueueDefersIsKept() = runTest(dispatcher) {
        val grants = TestGrants()
        val engine = Planning(engine())
        val app = app(grants, TestDocumentOpener(grants, descriptors), engine)
        engine.onPlan = {
            app.queue.pause()
            // Released as the archive is deferred, just before the queue hears of it.
            engine.onRelease = { app.queue.start() }
        }
        app.queue.create(listOf(uri("a.zip")))
        app.queue.start()
        settle()

        assertEquals(listOf(ItemState.Extracted), app.queue.state.value?.items?.map { it.state })
    }

    /**
     * Paused while the next archive is planned: nothing starts, the archive
     * waits as it was with its grant, and the queue can be stopped once
     * that is settled, which gives the grant back.
     */
    @Test
    fun pausingWhileAnArchiveIsOpenedStartsNothing() = runTest(dispatcher) {
        val grants = TestGrants()
        val engine = Planning(engine())
        val app = app(grants, TestDocumentOpener(grants, descriptors), engine)
        engine.onPlan = { app.queue.pause() }
        app.queue.create(listOf(uri("a.zip"), uri("b.zip")))
        app.queue.start()
        settle()

        val q = app.queue.state.value!!
        assertTrue(q.waitingToContinue)
        assertEquals(listOf(ItemState.Waiting, ItemState.Waiting), q.items.map { it.state })
        assertTrue(engine.listRuns().isEmpty())
        assertNull(app.runs.running)
        assertFalse(app.queue.working.value)
        assertEquals(descriptors.sizes.keys, descriptors.closed.toSet())
        assertEquals(setOf(uri("a.zip"), uri("b.zip")), grants.held)

        app.queue.clear()
        settle()
        assertTrue(grants.held.isEmpty())
    }

    /** Stop is refused while an archive is being opened: its grant is not dropped under a run about to start. */
    @Test
    fun stoppingWhileAnArchiveIsOpenedIsRefused() = runTest(dispatcher) {
        val grants = TestGrants()
        val engine = Planning(engine())
        val app = app(grants, TestDocumentOpener(grants, descriptors), engine)
        engine.onPlan = {
            app.queue.pause()
            app.queue.clear()
        }
        app.queue.create(listOf(uri("a.zip")))
        app.queue.start()
        runCurrent()

        assertEquals(listOf(ItemState.Waiting), app.queue.state.value?.items?.map { it.state })
        assertEquals(setOf(uri("a.zip")), grants.held)
        // Continued, it extracts as if nothing happened.
        app.queue.start()
        settle()
        assertEquals(listOf(ItemState.Extracted), app.queue.state.value?.items?.map { it.state })
    }

    /** A run started on its own while the next archive was planned: the queue starts no second run, and pauses. */
    @Test
    fun aRunStartedElsewhereDuringTheHandoffPausesTheQueue() = runTest(dispatcher) {
        val grants = TestGrants()
        val engine = Planning(engine())
        val app = app(grants, TestDocumentOpener(grants, descriptors), engine)
        engine.onPlan = {
            descriptors.sizes[1] = 100 * MB
            val other = (engine.open(1, uri("other.zip"), "other.zip", false) as EngineResult.Ok).value
            val run = (engine.start(other.handle, "$PARENT/other") as EngineResult.Ok).value
            app.runs.adopt(dev.hatchzip.app.ui.StartedRun(run, other.handle, "other.zip", uri("other.zip"), "$PARENT/other"))
        }
        app.queue.create(listOf(uri("a.zip")))
        app.queue.start()
        runCurrent()

        assertTrue(app.queue.state.value!!.waitingToContinue)
        assertEquals(listOf("other.zip"), engine.listRuns().map { it.displayName })
    }

    /** The startup sweep, asking while the file is still being read, waits for it and keeps the queue's grants. */
    @Test
    fun theSweepWaitsForTheSavedQueue() = runTest(dispatcher) {
        store.save(Queue(listOf(QueueItem(uri("a.zip"), "a.zip", true)), started = true, paused = true))
        val reading = java.util.concurrent.CountDownLatch(1)
        val release = java.util.concurrent.CountDownLatch(1)
        val slow = object : QueueStore(File(dir, "queue.json")) {
            override fun load(): Queue? {
                reading.countDown()
                release.await()
                return super.load()
            }
        }
        val grants = TestGrants(uri("a.zip"))
        val app = app(grants, TestDocumentOpener(grants, descriptors), store = slow)
        val loader = Thread { app.queue.load() }.apply { start() }
        reading.await()
        var swept: Set<String>? = null
        val sweeper = Thread { swept = app.queue.grantUris() }.apply { start() }
        sweeper.join(200)
        assertTrue("the sweep went ahead without the queue", sweeper.isAlive)
        release.countDown()
        loader.join()
        sweeper.join()

        assertEquals(setOf(uri("a.zip")), swept)
        assertTrue(GrantsInUse.holds(uri("a.zip")))
    }

    /** A queue that can't be written (a full disk) goes on in memory instead of ending the app. */
    @Test
    fun aFailedSaveKeepsTheQueueGoing() = runTest(dispatcher) {
        val full = object : QueueStore(File(dir, "queue.json")) {
            override fun save(queue: Queue?) {
                throw java.io.IOException("No space left on device")
            }
        }
        val grants = TestGrants()
        val app = app(grants, TestDocumentOpener(grants, descriptors), store = full)
        app.queue.create(listOf(uri("a.zip")))
        app.queue.start()
        settle()

        assertEquals(listOf(ItemState.Extracted), app.queue.state.value?.items?.map { it.state })
    }

    /**
     * Killed after a run settled, before the queue wrote it down: the run's
     * record is gone, and so is the archive it emptied. That item extracted.
     */
    @Test
    fun aRunThatEndedBeforeTheQueueSavedCountsAsExtracted() = runTest(dispatcher) {
        store.save(
            Queue(
                listOf(QueueItem(uri("a.zip"), "a.zip", true, ItemState.Going, run = "run-9"), QueueItem(uri("b.zip"), "b.zip", true)),
                started = true,
            ),
        )
        val grants = TestGrants(uri("a.zip"), uri("b.zip"))
        val documents = TestDocumentOpener(grants, descriptors)
        documents.gone += uri("a.zip")
        val app = app(grants, documents)
        app.queue.load()
        app.queue.start()
        settle()

        assertEquals(listOf(ItemState.Extracted, ItemState.Extracted), app.queue.state.value?.items?.map { it.state })
    }

    /** The end of each run is written as it settles, not only when the loop hears of it. */
    @Test
    fun theEndOfARunIsSavedAsItSettles() = runTest(dispatcher) {
        val grants = TestGrants()
        lateinit var queue: QueueController
        var savedAtSettle: Queue? = null
        val engine = engine()
        val runs = RunController(engine, grants, dispatcher, backgroundScope) {
            queue.settled(it)
            savedAtSettle = store.load()
        }
        queue = QueueController(engine, grants, TestDocumentOpener(grants, descriptors), outputs, runs, store, dispatcher, backgroundScope)
        queue.create(listOf(uri("a.zip"), uri("b.zip")))
        queue.start()
        advanceTimeBy(3_000)
        runCurrent()

        assertEquals(ItemState.Extracted, savedAtSettle?.items?.first()?.state)
    }
}

/** The file number a finished run reports for its emptied archive. */
private const val INODE = 7L
