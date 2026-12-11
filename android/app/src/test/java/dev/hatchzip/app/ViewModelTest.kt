package dev.hatchzip.app

import androidx.lifecycle.ViewModelStore
import dev.hatchzip.app.engine.EngineResult
import dev.hatchzip.app.engine.ErrorKind
import dev.hatchzip.app.engine.FakeEngine
import dev.hatchzip.app.engine.RunId
import dev.hatchzip.app.engine.RunState
import dev.hatchzip.app.ui.CheckState
import dev.hatchzip.app.ui.CheckViewModel
import dev.hatchzip.app.ui.HomeViewModel
import dev.hatchzip.app.ui.ProgressViewModel
import dev.hatchzip.app.ui.StartedRun
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.TestScope
import kotlinx.coroutines.test.advanceTimeBy
import kotlinx.coroutines.test.advanceUntilIdle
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

@OptIn(ExperimentalCoroutinesApi::class)
class ViewModelTest {
    private val dispatcher = StandardTestDispatcher()
    private val descriptors = TestDescriptors()
    private var free = 10 * GB
    private val store = ViewModelStore()

    // 100 MB at 40 MB per second: a run takes 2.5 s of test time.
    private val engine = FakeEngine(
        descriptors = descriptors,
        freeBytes = { free },
        clock = { dispatcher.scheduler.currentTime },
        bytesPerMilli = 40_000,
        failingNames = setOf("broken.zip"),
    )

    @Before
    fun setUp() = Dispatchers.setMain(dispatcher)

    @After
    fun tearDown() {
        store.clear()
        Dispatchers.resetMain()
    }

    private fun picked(fd: Int, name: String, size: Long, continuing: Boolean = false): PickedArchive {
        descriptors.sizes[fd] = size
        return PickedArchive(fd, "content://docs/$name", name, continuing)
    }

    private fun check(picked: PickedArchive, grants: Grants) =
        store.create { CheckViewModel(engine, grants, dispatcher, picked, PARENT) }

    /** Opens and starts a run through the Check screen, as the app does. */
    private fun TestScope.started(picked: PickedArchive, grants: Grants): StartedRun {
        val vm = check(picked, grants)
        runCurrent()
        var started: StartedRun? = null
        vm.extract { started = it }
        runCurrent()
        return checkNotNull(started) { "the run did not start: ${vm.state.value}" }
    }

    @Test
    fun checkShowsTheArchiveAndItsPlan() = runTest(dispatcher) {
        val vm = check(picked(3, "photos.zip", 100 * MB), TestGrants())
        assertEquals(CheckState.Loading, vm.state.value)
        runCurrent()

        val ready = vm.state.value as CheckState.Ready
        assertEquals("photos.zip", ready.archive.displayName)
        assertEquals(100 * MB, ready.archive.sizeBytes)
        assertEquals("$PARENT/photos", ready.plan.outputDir)
        assertEquals(10 * GB, ready.plan.freeBytes)
        assertTrue(ready.plan.fits)
    }

    @Test
    fun checkSaysWhenTheArchiveDoesNotFitAndRefusesToStart() = runTest(dispatcher) {
        free = 10 * MB
        val vm = check(picked(3, "photos.tar.gz", 100 * MB), TestGrants())
        runCurrent()

        val plan = (vm.state.value as CheckState.Ready).plan
        assertEquals("$PARENT/photos", plan.outputDir)
        assertFalse(plan.fits)
        assertEquals(plan.neededBytes - 10 * MB, plan.shortBy)

        var started = false
        vm.extract { started = true }
        runCurrent()
        assertFalse(started)
        assertTrue(engine.listRuns().isEmpty())
    }

    @Test
    fun checkRefusesADocumentThatIsNotARegularFile() = runTest(dispatcher) {
        val vm = check(picked(3, "stream.zip", -1), TestGrants())
        runCurrent()

        val failed = vm.state.value as CheckState.Failed
        assertEquals(ErrorKind.NotInPlace, failed.error.kind)
        assertEquals(listOf(3), descriptors.closed)
    }

    @Test
    fun leavingCheckClosesTheArchiveAndGivesBackTheGrant() = runTest(dispatcher) {
        val grants = TestGrants("content://docs/photos.zip")
        check(picked(3, "photos.zip", 100 * MB), grants)
        runCurrent()

        store.clear()
        assertEquals(listOf(3), descriptors.closed)
        assertTrue(grants.held.isEmpty())
    }

    @Test
    fun leavingCheckForARunToContinueKeepsItsGrant() = runTest(dispatcher) {
        val grants = TestGrants("content://docs/photos.zip")
        check(picked(3, "photos.zip", 100 * MB, continuing = true), grants)
        runCurrent()

        store.clear()
        assertEquals(listOf(3), descriptors.closed)
        assertEquals(setOf("content://docs/photos.zip"), grants.held)
    }

    @Test
    fun leavingCheckBeforeTheArchiveOpensStillClosesIt() = runTest(dispatcher) {
        val grants = TestGrants("content://docs/photos.zip")
        check(picked(3, "photos.zip", 100 * MB), grants)

        // Back before the engine has even been asked to open the archive.
        store.clear()
        runCurrent()

        assertEquals(listOf(3), descriptors.closed)
        assertTrue(grants.held.isEmpty())
    }

    @Test
    fun leavingCheckWhileTheRunStartsPausesItAndKeepsItsGrant() = runTest(dispatcher) {
        val grants = TestGrants("content://docs/photos.zip")
        val vm = check(picked(3, "photos.zip", 100 * MB), grants)
        runCurrent()
        var handedOver = false
        vm.extract { handedOver = true }

        // Back after Extract, before start has returned.
        store.clear()
        runCurrent()
        advanceTimeBy(1_000)
        runCurrent()

        assertFalse(handedOver)
        val run = engine.listRuns().single()
        assertEquals(RunState.Paused, engine.progress(run.run).state)
        assertEquals(listOf(3), descriptors.closed)
        assertEquals(setOf("content://docs/photos.zip"), grants.held)
    }

    @Test
    fun pickingAnUnfinishedRunsArchiveAgainKeepsItsGrantOnLeaving() = runTest(dispatcher) {
        val grants = TestGrants("content://docs/photos.zip")
        val first = started(picked(3, "photos.zip", 100 * MB), grants)
        engine.cancel(first.run)
        engine.release(first.archive)

        // Picked through the picker rather than Continue, then left.
        val other = ViewModelStore()
        other.create { CheckViewModel(engine, grants, dispatcher, picked(4, "photos.zip", 100 * MB), PARENT) }
        runCurrent()
        other.clear()

        assertEquals(setOf("content://docs/photos.zip"), grants.held)
    }

    @Test
    fun cancellingARunThatAlreadyEndedLeavesItFinished() = runTest(dispatcher) {
        val run = started(picked(3, "photos.zip", 100 * MB), TestGrants())
        advanceTimeBy(5_000)

        engine.cancel(run.run)

        assertEquals(RunState.Finished, engine.progress(run.run).state)
        assertTrue(engine.listRuns().isEmpty())
    }

    @Test
    fun leavingProgressPausesTheRun() = runTest(dispatcher) {
        val grants = TestGrants("content://docs/photos.zip")
        val run = started(picked(3, "photos.zip", 100 * MB), grants)
        val progress = ViewModelStore()
        progress.create { ProgressViewModel(engine, grants, dispatcher, run) }
        advanceTimeBy(500)
        runCurrent()

        progress.clear()

        assertEquals(RunState.Paused, engine.progress(run.run).state)
        assertEquals(listOf(3), descriptors.closed)
        assertEquals(setOf("content://docs/photos.zip"), grants.held)
    }

    @Test
    fun progressRunsToTheEndThenReleasesEverything() = runTest(dispatcher) {
        val grants = TestGrants("content://docs/photos.zip")
        val run = started(picked(3, "photos.zip", 100 * MB), grants)
        val vm = store.create { ProgressViewModel(engine, grants, dispatcher, run) }
        runCurrent()
        assertEquals(RunState.Running, vm.state.value.progress.state)

        advanceTimeBy(1_250)
        runCurrent()
        val halfway = vm.state.value.progress
        assertEquals(RunState.Running, halfway.state)
        assertEquals(50 * MB, halfway.bytesDone)
        assertEquals(0.5f, halfway.fraction)

        advanceTimeBy(2_000)
        runCurrent()
        val done = vm.state.value.progress
        assertEquals(RunState.Finished, done.state)
        assertEquals(100 * MB, done.bytesDone)
        assertEquals(done.filesTotal, done.filesDone)
        assertNull(vm.state.value.message)
        assertTrue(engine.listRuns().isEmpty())
        assertEquals(listOf(3), descriptors.closed)
        assertTrue(grants.held.isEmpty())
    }

    @Test
    fun pauseStopsTheRunAndKeepsItForLater() = runTest(dispatcher) {
        val grants = TestGrants("content://docs/photos.zip")
        val run = started(picked(3, "photos.zip", 100 * MB), grants)
        val vm = store.create { ProgressViewModel(engine, grants, dispatcher, run) }
        advanceTimeBy(500)
        runCurrent()

        vm.pause()
        assertTrue(vm.state.value.pausing)
        advanceTimeBy(250)
        runCurrent()

        val paused = vm.state.value.progress
        assertEquals(RunState.Paused, paused.state)
        assertFalse(vm.state.value.pausing)
        val unfinished = engine.listRuns().single()
        assertEquals(run.run, unfinished.run)
        assertEquals(paused.bytesDone, unfinished.bytesDone)
        assertTrue(paused.bytesDone in 1 until 100 * MB)
        // The grant stays with the unfinished run; the descriptor does not.
        assertEquals(setOf("content://docs/photos.zip"), grants.held)
        assertEquals(listOf(3), descriptors.closed)
    }

    @Test
    fun aFailedRunShowsTheErrorAndStaysListed() = runTest(dispatcher) {
        val grants = TestGrants("content://docs/broken.zip")
        val run = started(picked(3, "broken.zip", 100 * MB), grants)
        val vm = store.create { ProgressViewModel(engine, grants, dispatcher, run) }
        advanceTimeBy(5_000)
        runCurrent()

        val failed = vm.state.value.progress
        assertEquals(RunState.Failed, failed.state)
        assertEquals(ErrorKind.Io, failed.error?.kind)
        assertEquals(50 * MB, failed.bytesDone)
        assertEquals(run.run, engine.listRuns().single().run)
        assertEquals(setOf("content://docs/broken.zip"), grants.held)
    }

    @Test
    fun homeListsUnfinishedRunsAndDropsGrantsNoRunNeeds() = runTest(dispatcher) {
        val grants = TestGrants("content://docs/photos.zip", "content://docs/left-by-a-crash.zip")
        val run = started(picked(3, "photos.zip", 100 * MB), grants)
        advanceTimeBy(1_000)
        engine.cancel(run.run)

        val home = store.create { HomeViewModel(engine, grants, dispatcher) }
        assertTrue(home.state.value.loading)
        advanceUntilIdle()

        val listed = home.state.value.runs.single()
        assertFalse(home.state.value.loading)
        assertEquals("photos.zip", listed.displayName)
        assertEquals(40 * MB, listed.bytesDone)
        assertEquals("$PARENT/photos", listed.outputDir)
        assertEquals(setOf("content://docs/photos.zip"), grants.held)
    }

    @Test
    fun restoreForgetsTheRunAndGivesBackItsGrant() = runTest(dispatcher) {
        val grants = TestGrants("content://docs/photos.zip")
        val run = started(picked(3, "photos.zip", 100 * MB), grants)
        engine.cancel(run.run)
        val home = store.create { HomeViewModel(engine, grants, dispatcher) }
        advanceUntilIdle()

        home.restore(home.state.value.runs.single())
        advanceUntilIdle()

        assertTrue(home.state.value.runs.isEmpty())
        assertTrue(grants.held.isEmpty())
        assertEquals("photos.zip is a normal archive again", home.state.value.message)
        home.messageShown()
        assertNull(home.state.value.message)
    }

    @Test
    fun continuingPicksUpWhereThePausedRunStopped() = runTest(dispatcher) {
        val grants = TestGrants("content://docs/photos.zip")
        val first = started(picked(3, "photos.zip", 100 * MB), grants)
        advanceTimeBy(1_000)
        engine.cancel(first.run)
        engine.release(first.archive)

        val again = started(picked(4, "photos.zip", 100 * MB, continuing = true), grants)
        assertEquals(first.run, again.run)
        assertEquals(40 * MB, engine.progress(again.run).bytesDone)
    }

    @Test
    fun finishIsRefusedBeforeTheRunEnds() = runTest(dispatcher) {
        val run = started(picked(3, "photos.zip", 100 * MB), TestGrants())
        assertTrue(engine.finish(run.run) is EngineResult.Err)
        assertTrue(engine.restore(RunId("nope")) is EngineResult.Err)
    }

    @Test
    fun folderNamesDropTheArchiveSuffix() {
        assertEquals("photos", FakeEngine.stem("photos.zip"))
        assertEquals("backup", FakeEngine.stem("backup.TAR.GZ"))
        assertEquals("notes.v2", FakeEngine.stem("notes.v2.7z"))
        assertEquals(".zip", FakeEngine.stem(".zip"))
        assertEquals("readme", FakeEngine.stem("readme"))
    }
}
