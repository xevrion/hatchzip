package dev.hatchzip.app

import dev.hatchzip.app.engine.EngineError
import dev.hatchzip.app.engine.ErrorDetail
import dev.hatchzip.app.engine.ErrorKind
import dev.hatchzip.app.engine.FakeEngine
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

    private class App(val engine: FakeEngine, val runs: RunController, val queue: QueueController, val finished: MutableList<Queue>)

    private fun TestScope.app(grants: TestGrants, documents: DocumentOpener, engine: FakeEngine = engine()): App {
        val finished = mutableListOf<Queue>()
        lateinit var queue: QueueController
        val runs = RunController(engine, grants, dispatcher, backgroundScope) { queue.settled(it) }
        queue = QueueController(engine, grants, documents, outputs, runs, store, dispatcher, backgroundScope) { finished += it }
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
}
