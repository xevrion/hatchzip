package dev.hatchzip.app

import androidx.lifecycle.SavedStateHandle
import androidx.lifecycle.ViewModelStore
import dev.hatchzip.app.engine.Engine
import dev.hatchzip.app.engine.EngineError
import dev.hatchzip.app.engine.EngineResult
import dev.hatchzip.app.engine.ErrorKind
import dev.hatchzip.app.engine.FakeEngine
import dev.hatchzip.app.ui.OrphanGrants
import dev.hatchzip.app.engine.RunId
import dev.hatchzip.app.engine.OpenedArchive
import dev.hatchzip.app.engine.RunState
import dev.hatchzip.app.engine.UnfinishedRun
import dev.hatchzip.app.ui.CheckState
import dev.hatchzip.app.ui.CheckViewModel
import dev.hatchzip.app.ui.ASK_NAME
import dev.hatchzip.app.ui.ASK_URI
import dev.hatchzip.app.ui.FolderAsk
import dev.hatchzip.app.ui.HomeViewModel
import dev.hatchzip.app.ui.Message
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
import org.junit.Assert.assertNotNull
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
    private val existing = mutableSetOf<String>()
    private val outputs = OutputFolder(PARENT) { it in existing }

    // 100 MB at 40 MB per second: a run takes 2.5 s of test time.
    private val engine = FakeEngine(
        descriptors = descriptors,
        freeBytes = { free },
        clock = { dispatcher.scheduler.currentTime },
        bytesPerMilli = 40_000,
        failingNames = setOf("broken.zip"),
        passwords = mapOf("secret.zip" to SECRET),
    )

    @Before
    fun setUp() = Dispatchers.setMain(dispatcher)

    @After
    fun tearDown() {
        store.clear()
        Dispatchers.resetMain()
        GrantsInUse.clear()
    }

    private fun picked(fd: Int, name: String, size: Long, continuing: Boolean = false): PickedArchive {
        descriptors.sizes[fd] = size
        return PickedArchive(fd, "content://docs/$name", name, continuing)
    }

    private fun check(picked: PickedArchive, grants: Grants) =
        store.create { CheckViewModel(engine, grants, dispatcher, picked, outputs) }

    private fun home(grants: TestGrants, orphans: OrphanGrants = OrphanGrants(engine, grants), documents: DocumentOpener = TestDocumentOpener(grants, descriptors)) =
        store.create { HomeViewModel(engine, grants, documents, orphans, dispatcher) }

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
    fun checkAsksForThePasswordAgainAfterAWrongOneAndStartsWithTheRightOne() = runTest(dispatcher) {
        val vm = check(picked(3, "secret.zip", 100 * MB), TestGrants())
        runCurrent()
        assertFalse((vm.state.value as CheckState.NeedsPassword).wrong)

        vm.submitPassword("not it")
        assertTrue((vm.state.value as CheckState.NeedsPassword).checking)
        runCurrent()
        val wrong = vm.state.value as CheckState.NeedsPassword
        assertTrue(wrong.wrong)
        assertFalse(wrong.checking)
        assertTrue(engine.listRuns().isEmpty())

        vm.submitPassword(SECRET)
        runCurrent()
        assertTrue((vm.state.value as CheckState.Ready).plan.fits)
        var started: StartedRun? = null
        vm.extract { started = it }
        runCurrent()
        assertNotNull("the run did not start: ${vm.state.value}", started)
    }

    @Test
    fun aRunContinuedAfterTheProcessDiedAsksForThePasswordAgain() = runTest(dispatcher) {
        val records = kotlin.io.path.createTempFile("runs", ".tsv").toFile().apply { delete() }
        val passwords = mapOf("secret.zip" to SECRET)
        val before = FakeEngine(descriptors, { free }, { dispatcher.scheduler.currentTime }, records = records, passwords = passwords)
        descriptors.sizes[3] = 100 * MB
        val opened = (before.open(3, "content://docs/secret.zip", "secret.zip") as EngineResult.Ok).value
        val run = (before.start(opened.handle, PARENT, SECRET) as EngineResult.Ok).value
        advanceTimeBy(1_000)
        // The process dies here.

        val after = FakeEngine(descriptors, { free }, { dispatcher.scheduler.currentTime }, records = records, passwords = passwords)
        val again = picked(4, "secret.zip", 100 * MB, continuing = true)
        val vm = store.create { CheckViewModel(after, TestGrants(again.uri), dispatcher, again, outputs) }
        runCurrent()
        assertFalse((vm.state.value as CheckState.NeedsPassword).wrong)

        vm.submitPassword(SECRET)
        runCurrent()
        var started: StartedRun? = null
        vm.extract { started = it }
        runCurrent()
        assertEquals(run, started?.run)
        records.delete()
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
        other.create { CheckViewModel(engine, grants, dispatcher, picked(4, "photos.zip", 100 * MB), outputs) }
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

    /** Hands a started run to a controller, as the app does, and shows it on a Progress screen. */
    private fun TestScope.watched(run: StartedRun, grants: Grants, into: ViewModelStore = store): Pair<RunController, ProgressViewModel> {
        val runs = RunController(engine, grants, dispatcher, backgroundScope)
        runs.adopt(run)
        return runs to into.create { ProgressViewModel(runs, run) }
    }

    @Test
    fun leavingProgressLeavesTheRunGoingToTheEnd() = runTest(dispatcher) {
        val grants = TestGrants("content://docs/photos.zip")
        val run = started(picked(3, "photos.zip", 100 * MB), grants)
        val progress = ViewModelStore()
        val (runs, _) = watched(run, grants, progress)
        advanceTimeBy(500)
        runCurrent()

        progress.clear()
        assertEquals(RunState.Running, engine.progress(run.run).state)
        advanceTimeBy(3_000)
        runCurrent()

        assertEquals(RunState.Finished, runs.state.value?.progress?.state)
        assertNull(runs.running)
        assertTrue(engine.listRuns().isEmpty())
        assertEquals(listOf(3), descriptors.closed)
        assertTrue(grants.held.isEmpty())
    }

    @Test
    fun aFinishedRunHandsItsFilesToTheMediaScanner() = runTest(dispatcher) {
        val grants = TestGrants("content://docs/photos.zip")
        val out = kotlin.io.path.createTempDirectory("hatchzip-scan").toFile()
        out.resolve("a/b").mkdirs()
        out.resolve("a/b/c.jpg").writeText("photo")
        out.resolve("d.txt").writeText("text")
        val run = started(picked(3, "photos.zip", 100 * MB), grants).copy(outputDir = out.path)
        val scanned = mutableListOf<List<String>>()
        val runs = RunController(engine, grants, dispatcher, backgroundScope, scan = { scanned += it })
        runs.adopt(run)
        advanceTimeBy(5_000)
        runCurrent()

        assertEquals(RunState.Finished, runs.state.value?.progress?.state)
        assertEquals(
            listOf(setOf(out.resolve("a/b/c.jpg").path, out.resolve("d.txt").path)),
            scanned.map { it.toSet() },
        )
        out.deleteRecursively()
    }

    @Test
    fun aPausedRunIsNotScanned() = runTest(dispatcher) {
        val grants = TestGrants("content://docs/photos.zip")
        val run = started(picked(3, "photos.zip", 100 * MB), grants)
        val scanned = mutableListOf<List<String>>()
        val runs = RunController(engine, grants, dispatcher, backgroundScope, scan = { scanned += it })
        runs.adopt(run)
        advanceTimeBy(500)
        runCurrent()
        runs.pause()
        advanceTimeBy(1_000)
        runCurrent()

        assertEquals(RunState.Paused, runs.state.value?.progress?.state)
        assertTrue(scanned.isEmpty())
    }

    @Test
    fun progressRunsToTheEndThenReleasesEverything() = runTest(dispatcher) {
        val grants = TestGrants("content://docs/photos.zip")
        val run = started(picked(3, "photos.zip", 100 * MB), grants)
        val (_, vm) = watched(run, grants)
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
        val (_, vm) = watched(run, grants)
        advanceTimeBy(500)
        runCurrent()

        vm.pause()
        // The screen's state follows the controller's on the main dispatcher.
        runCurrent()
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
        val (_, vm) = watched(run, grants)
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

        val home = home(grants)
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
        val home = home(grants)
        advanceUntilIdle()

        home.restore(home.state.value.runs.single())
        advanceUntilIdle()

        assertTrue(home.state.value.runs.isEmpty())
        assertTrue(grants.held.isEmpty())
        assertEquals(Message.Text(R.string.home_restored, listOf("photos.zip")), home.state.value.message)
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

    /** Takes output folder grants into [grants]; a folder in [unwritable] has no path or refuses files. */
    private fun folders(grants: TestGrants, unwritable: Set<String> = emptySet()) =
        object : DocumentOpener by TestDocumentOpener(grants, descriptors) {
            override fun takeFolder(treeUri: String): ChosenFolder? {
                if (treeUri in unwritable) return null
                val taken = if (treeUri in grants.held) 0 else GRANT_READ_WRITE
                grants.held += treeUri
                return ChosenFolder(treeUri, "/storage/1234-ABCD/" + treeUri.substringAfterLast('/'), taken)
            }
        }

    @Test
    fun aChosenOutputFolderIsHeldUntilItsRunEnds() = runTest(dispatcher) {
        val doc = "content://docs/photos.zip"
        val tree = "content://tree/Files"
        val grants = TestGrants(doc)
        val vm = store.create {
            CheckViewModel(engine, grants, dispatcher, picked(3, "photos.zip", 100 * MB), outputs, folders(grants, setOf("content://tree/cloud")))
        }
        runCurrent()
        assertTrue((vm.state.value as CheckState.Ready).canChooseFolder)

        // A folder with no path keeps the output where it was.
        assertTrue(vm.choosingFolder())
        vm.folderChosen("content://tree/cloud")
        runCurrent()
        var ready = vm.state.value as CheckState.Ready
        assertTrue(ready.folderUnwritable)
        assertEquals("$PARENT/photos", ready.plan.outputDir)

        assertTrue(vm.choosingFolder())
        vm.folderChosen(tree)
        runCurrent()
        ready = vm.state.value as CheckState.Ready
        assertFalse(ready.folderUnwritable)
        assertTrue(ready.folderChosen)
        assertEquals("/storage/1234-ABCD/Files/photos", ready.plan.outputDir)
        assertEquals(setOf(doc, tree), grants.held)

        // Back to the default gives the folder's grant back; choosing it again takes it again.
        vm.useDefaultFolder()
        runCurrent()
        assertEquals("$PARENT/photos", (vm.state.value as CheckState.Ready).plan.outputDir)
        assertEquals(setOf(doc), grants.held)
        assertTrue(vm.choosingFolder())
        vm.folderChosen(tree)
        runCurrent()

        var started: StartedRun? = null
        vm.extract { started = it }
        runCurrent()
        val run = checkNotNull(started)
        assertEquals(tree, run.outputTreeUri)
        assertEquals("/storage/1234-ABCD/Files/photos", run.outputDir)
        assertEquals(tree, engine.listRuns().single().outputTreeUri)
        val (runs, _) = watched(run, grants)
        // The Check screen goes; the run still holds both grants.
        store.clear()
        assertEquals(setOf(doc, tree), grants.held)

        advanceTimeBy(5_000)
        runCurrent()
        assertEquals(RunState.Finished, runs.state.value?.progress?.state)
        assertTrue(grants.held.isEmpty())
    }

    @Test
    fun leavingCheckGivesBackAChosenFolderNoRunTook() = runTest(dispatcher) {
        val grants = TestGrants("content://docs/photos.zip")
        val vm = store.create { CheckViewModel(engine, grants, dispatcher, picked(3, "photos.zip", 100 * MB), outputs, folders(grants)) }
        runCurrent()
        vm.choosingFolder()
        vm.folderChosen("content://tree/Files")
        runCurrent()
        assertTrue("content://tree/Files" in grants.held)

        store.clear()
        runCurrent()
        assertFalse("content://tree/Files" in grants.held)
    }

    /**
     * A phone that restarted seconds after the pick has lost the grant
     * Android had not written down yet. Opening the document would only fail
     * with the system's Permission Denial, so Continue asks for the pick that
     * finds the run again, and opens nothing.
     */
    @Test
    fun continuingAnInPlaceRunWhoseGrantIsGoneAsksToPickItAgain() = runTest(dispatcher) {
        val grants = TestGrants()
        val documents = TestDocumentOpener(grants, descriptors)
        val home = home(grants, documents = documents)
        advanceUntilIdle()
        val run = UnfinishedRun(RunId("lost"), "photos.zip", "content://docs/photos.zip", "$PARENT/photos", 10 * MB, 100 * MB, inPlace = true)

        home.continueRun(run)
        advanceUntilIdle()

        assertEquals(Message.Text(R.string.home_pick_again, listOf("photos.zip")), home.state.value.message)
        assertNull(home.takeOpened())
        assertTrue(descriptors.sizes.isEmpty())
    }

    @Test
    fun aRunContinuedAfterTheProcessDiedKeepsItsChosenFolderGrant() = runTest(dispatcher) {
        val records = kotlin.io.path.createTempFile("runs", ".tsv").toFile().apply { delete() }
        val doc = "content://docs/photos.zip"
        val tree = "content://tree/Files"
        val before = FakeEngine(descriptors, { free }, { dispatcher.scheduler.currentTime }, records = records)
        descriptors.sizes[3] = 100 * MB
        val opened = (before.open(3, doc, "photos.zip") as EngineResult.Ok).value
        val run = (before.start(opened.handle, "/storage/1234-ABCD/Files/photos", outputTreeUri = tree) as EngineResult.Ok).value
        advanceTimeBy(1_000)
        before.progress(run)
        // The process dies here.

        val grants = TestGrants(doc, tree, "content://tree/left-by-a-crash")
        val after = FakeEngine(descriptors, { free }, { dispatcher.scheduler.currentTime }, records = records)
        val home = store.create { HomeViewModel(after, grants, folders(grants), OrphanGrants(after, grants), dispatcher) }
        advanceUntilIdle()
        // The startup sweep keeps the run's output folder grant.
        assertEquals(setOf(doc, tree), grants.held)
        assertEquals(tree, home.state.value.runs.single().outputTreeUri)

        home.open(doc, takeGrant = false, continuing = true)
        advanceUntilIdle()
        val picked = checkNotNull(home.takeOpened())
        assertEquals(tree, picked.outputTreeUri)
        val vm = store.create { CheckViewModel(after, grants, dispatcher, picked, outputs, folders(grants)) }
        runCurrent()
        val ready = vm.state.value as CheckState.Ready
        // A run that goes on keeps its folder: no other can be chosen.
        assertFalse(ready.canChooseFolder)
        assertEquals("/storage/1234-ABCD/Files/photos", ready.plan.outputDir)
        var started: StartedRun? = null
        vm.extract { started = it }
        runCurrent()
        assertEquals(tree, checkNotNull(started).outputTreeUri)
        val runs = RunController(after, grants, dispatcher, backgroundScope)
        runs.adopt(started!!)
        store.clear()
        advanceTimeBy(5_000)
        runCurrent()
        assertEquals(RunState.Finished, runs.state.value?.progress?.state)
        assertTrue(grants.held.isEmpty())
        records.delete()
    }

    @Test
    fun aContinuedRunWhoseOutputGrantWasRevokedWaitsForThatFolderAgain() = runTest(dispatcher) {
        val doc = "content://docs/photos.zip"
        val tree = "content://tree/Files"
        descriptors.sizes[3] = 100 * MB
        val opened = (engine.open(3, doc, "photos.zip") as EngineResult.Ok).value
        val run = (engine.start(opened.handle, "/storage/1234-ABCD/Files/photos", outputTreeUri = tree) as EngineResult.Ok).value
        advanceTimeBy(500)
        engine.cancel(run)
        engine.release(opened.handle)
        val paused = engine.listRuns().single()
        val before = paused.bytesDone

        // The person revoked the folder's access in Settings: only the document's grant is left.
        val grants = TestGrants(doc)
        descriptors.sizes[4] = 100 * MB
        val picked = PickedArchive(4, doc, "photos.zip", continuing = true, outputTreeUri = tree)
        val vm = store.create { CheckViewModel(engine, grants, dispatcher, picked, outputs, folders(grants)) }
        runCurrent()
        var ready = vm.state.value as CheckState.Ready
        assertTrue(ready.outputGrantLost)
        assertTrue(ready.canChooseFolder)

        var started: StartedRun? = null
        vm.extract { started = it }
        runCurrent()
        assertNull(started)
        assertEquals(RunState.Paused, engine.progress(run).state)
        assertEquals(before, engine.listRuns().single().bytesDone)

        // Another folder is refused; the run keeps the folder it began in.
        assertTrue(vm.choosingFolder())
        vm.folderChosen("content://tree/Other")
        runCurrent()
        ready = vm.state.value as CheckState.Ready
        assertTrue(ready.outputGrantLost)
        assertNotNull(ready.folderNeeded)
        assertFalse("content://tree/Other" in grants.held)

        assertTrue(vm.choosingFolder())
        vm.folderChosen(tree)
        runCurrent()
        ready = vm.state.value as CheckState.Ready
        assertFalse(ready.outputGrantLost)
        assertEquals("/storage/1234-ABCD/Files/photos", ready.plan.outputDir)
        assertTrue(tree in grants.held)
        vm.extract { started = it }
        runCurrent()
        assertEquals(tree, checkNotNull(started).outputTreeUri)
        assertEquals(RunState.Running, engine.progress(run).state)
    }

    @Test
    fun aTreeGrantNamesAPathOnlyOnThePhonesOwnStorage() {
        val ext = "com.android.externalstorage.documents"
        val root = "/storage/emulated/0"
        assertEquals("$root/Download/Games", treeFolderPath(ext, "primary:Download/Games", root))
        assertEquals("/storage/1234-ABCD/Files", treeFolderPath(ext, "1234-ABCD:Files", root))
        assertEquals("/storage/1234-ABCD", treeFolderPath(ext, "1234-ABCD:", root))
        assertNull(treeFolderPath("com.google.android.apps.docs.storage", "primary:Download", root))
        assertNull(treeFolderPath(ext, "primary:Download/../Android/data", root))
        assertNull(treeFolderPath(ext, "no-colon", root))
    }

    @Test
    fun finishIsRefusedBeforeTheRunEnds() = runTest(dispatcher) {
        val run = started(picked(3, "photos.zip", 100 * MB), TestGrants())
        assertTrue(engine.finish(run.run) is EngineResult.Err)
        assertTrue(engine.restore(RunId("nope")) is EngineResult.Err)
    }

    @Test
    fun aRunOutlivesTheProcessAndHomeKeepsItsGrant() = runTest(dispatcher) {
        val records = kotlin.io.path.createTempFile("runs", ".tsv").toFile().apply { delete() }
        val before = FakeEngine(descriptors, { free }, { dispatcher.scheduler.currentTime }, records = records)
        descriptors.sizes[3] = 100 * MB
        val opened = (before.open(3, "content://docs/photos.zip", "photos.zip") as EngineResult.Ok).value
        val run = (before.start(opened.handle, PARENT) as EngineResult.Ok).value
        advanceTimeBy(1_000)
        before.progress(run)
        advanceTimeBy(500)
        // The process dies here: nothing is paused, released or finished.

        val grants = TestGrants("content://docs/photos.zip", "content://docs/left-by-a-crash.zip")
        val after = FakeEngine(descriptors, { free }, { dispatcher.scheduler.currentTime }, records = records)
        val home = store.create { HomeViewModel(after, grants, TestDocumentOpener(grants, descriptors), OrphanGrants(after, grants), dispatcher) }
        advanceUntilIdle()

        val listed = home.state.value.runs.single()
        assertEquals(run, listed.run)
        assertEquals(40 * MB, listed.bytesDone)
        assertEquals(RunState.Paused, after.progress(run).state)
        assertEquals(setOf("content://docs/photos.zip"), grants.held)

        // Continue picks up from the saved point and runs to the end.
        descriptors.sizes[4] = 100 * MB
        val again = (after.open(4, "content://docs/photos.zip", "photos.zip") as EngineResult.Ok).value
        assertEquals(run, (after.start(again.handle, PARENT) as EngineResult.Ok).value)
        advanceTimeBy(1_500)
        assertEquals(RunState.Finished, after.progress(run).state)
        assertEquals(EngineResult.Ok(Unit), after.finish(run))
        assertTrue(FakeEngine(descriptors, { free }, records = records).listRuns().isEmpty())
        records.delete()
    }

    @Test
    fun adoptingTheSameRunAgainReleasesTheHandleItHeld() = runTest(dispatcher) {
        val grants = TestGrants("content://docs/photos.zip")
        val first = started(picked(3, "photos.zip", 100 * MB), grants)
        val settled = mutableListOf<RunState>()
        val runs = RunController(engine, grants, dispatcher, backgroundScope) { settled += it.progress.state }
        runs.adopt(first)
        runCurrent()
        // Paused and continued before the poll saw the pause.
        engine.cancel(first.run)
        val again = started(picked(4, "photos.zip", 100 * MB, continuing = true), grants)
        assertEquals(first.run, again.run)
        runs.adopt(again)
        runCurrent()
        assertEquals(listOf(3), descriptors.closed)

        advanceTimeBy(5_000)
        runCurrent()
        assertEquals(listOf(RunState.Finished), settled)
        assertEquals(listOf(3, 4), descriptors.closed)
        assertTrue(grants.held.isEmpty())
        assertTrue(engine.listRuns().isEmpty())
    }

    @Test
    fun homeDoesNotOfferTheRunThatIsGoing() = runTest(dispatcher) {
        val grants = TestGrants("content://docs/photos.zip")
        val run = started(picked(3, "photos.zip", 100 * MB), grants)
        val (runs, _) = watched(run, grants)
        runCurrent()

        val home = store.create { HomeViewModel(engine, grants, TestDocumentOpener(grants, descriptors), OrphanGrants(engine, grants), dispatcher) { runs.running } }
        runCurrent()

        assertTrue(home.state.value.runs.isEmpty())
        assertEquals(setOf("content://docs/photos.zip"), grants.held)
    }

    @Test
    fun nothingStartsWhileARunIsGoing() = runTest(dispatcher) {
        val grants = TestGrants("content://docs/photos.zip")
        val runs = RunController(engine, grants, dispatcher, backgroundScope)
        var started = 0
        val shown = mutableListOf<StartedRun>()
        assertTrue(runs.startIfIdle(shown::add) { started++ })
        assertEquals(1, started)

        val run = started(picked(3, "photos.zip", 100 * MB), grants)
        runs.adopt(run)
        runCurrent()
        // Pick, Continue, a share and Extract show the going run instead.
        assertFalse(runs.startIfIdle(shown::add) { started++ })
        assertEquals(1, started)
        assertEquals(listOf(run), shown)

        // A pausing run still holds the service until it stops.
        runs.pause()
        assertFalse(runs.startIfIdle(shown::add) { started++ })
        advanceTimeBy(3_000)
        runCurrent()
        assertNull(runs.going)
        assertTrue(runs.startIfIdle(shown::add) { started++ })
        assertEquals(2, started)
    }

    @Test
    fun aPickedPartOfASplitSetAsksForItsFolder() = runTest(dispatcher) {
        for (
            name in listOf(
                "game.7z.001", "game.7z.003", "game.zip.002", "game.z01", "GAME.Z02",
                "game.part1.rar", "game.part02.rar", "GAME.PART3.RAR", "game.r00", "game.R07",
            )
        ) {
            assertTrue(name, isSplitSetPart(name))
        }
        for (
            name in listOf(
                "game.7z", "game.zip", "report.001", "photos.2024.zip", ".z01", "game.rar",
                "game.part.rar", ".r00", "game.s12", "setup.x64", "game.z001", "game.z00",
                "game.zip.000", "game.7z.0000", "game.part0.rar", "game.part00.rar", "GAME.PART0.RAR",
            )
        ) {
            assertFalse(name, isSplitSetPart(name))
        }
        // Named like a split ZIP part no tool writes: said precisely.
        assertTrue(isMisnamedSplitZipPart("game.z001"))
        assertFalse(isMisnamedSplitZipPart("game.z01"))
        assertFalse(isMisnamedSplitZipPart("game.z100"))

        val grants = TestGrants()
        val documents = TestDocumentOpener(grants, descriptors)
        val home = home(grants, documents = documents)
        runCurrent()
        home.open("content://docs/game.7z.002", takeGrant = true, continuing = false)
        runCurrent()
        assertEquals(FolderAsk("game.7z.002", "content://docs/game.7z.002"), home.state.value.askFolder)
        assertNull(home.state.value.opened)
        // The volume's own grant and descriptor go back: one grant on the
        // folder covers every volume.
        assertTrue(grants.held.isEmpty())
        assertEquals(listOf("content://docs/game.7z.002"), documents.discarded.map { it.uri })
        home.folderChosen(null)
        assertNull(home.state.value.askFolder)

        // A whole archive goes straight to the Check screen.
        home.open("content://docs/photos.zip", takeGrant = true, continuing = false)
        runCurrent()
        assertNull(home.state.value.askFolder)
        assertNotNull(home.takeOpened())

        // "Open with" on a volume asks for its folder the same way.
        for (name in listOf("game.r00", "game.part2.rar", "game.7z.001", "game.7z.002", "game.zip.001", "game.z01", "GAME.Z02")) {
            home.openShared("content://docs/$name", null)
            runCurrent()
            assertEquals(FolderAsk(name, "content://docs/$name"), home.state.value.askFolder)
            assertNull(home.takeOpened())
            assertEquals("content://docs/$name", documents.discarded.last().uri)
            home.folderChosen(null)
        }
        // A whole RAR shared that way goes to the Check screen.
        home.openShared("content://docs/game.rar", null)
        runCurrent()
        assertNull(home.state.value.askFolder)
        assertNotNull(home.takeOpened())
    }

    @Test
    fun aSharedSplitPartNotInTheResolvedSetOpensNothingWritable() = runTest(dispatcher) {
        val grants = TestGrants()
        val inner = TestDocumentOpener(grants, descriptors)
        var folderFiles: Map<String, String> = emptyMap()
        val openedSets = mutableListOf<List<String>>()
        val documents = object : DocumentOpener by inner {
            override fun listFolder(treeUri: String, takeGrant: Boolean): Folder {
                if (takeGrant) grants.held += treeUri
                return Folder(
                    files = folderFiles,
                    grantModesTaken = if (takeGrant) GRANT_READ_WRITE else 0,
                )
            }

            override fun openSet(
                treeUri: String,
                parts: List<Pair<String, String?>>,
                grantModesTaken: Int,
                continuing: Boolean,
            ): PickedArchive {
                openedSets += parts.map { it.first }
                return inner.open(
                    uri = parts.first().second ?: "$treeUri/${parts.first().first}",
                    takeGrant = false,
                    continuing = continuing,
                ).copy(
                    displayName = parts.first().first,
                    set = PickedSet(treeUri, emptyList()),
                    grantModesTaken = grantModesTaken,
                )
            }
        }
        var resolvedVolumes: List<String>? = null
        val stub = object : Engine by engine {
            override fun volumeNames(picked: String, names: List<String>): EngineResult<List<String>?> =
                EngineResult.Ok(resolvedVolumes)
        }
        val home = store.create { HomeViewModel(stub, grants, documents, OrphanGrants(stub, grants), dispatcher) }
        runCurrent()

        // Zero-numbered parts are refused on both share and pick before asking for a folder.
        for (bad in listOf("game.zip.000", "game.part0.rar")) {
            home.openShared("content://chat/$bad", null)
            runCurrent()
            assertNull(home.state.value.askFolder)
            assertNull(home.takeOpened())
            assertTrue(grants.held.isEmpty())
            assertEquals(Message.Text(R.string.open_not_archive, listOf(bad)), home.state.value.message)
            home.messageShown()

            home.open("content://docs/$bad", takeGrant = true, continuing = false)
            runCurrent()
            assertNull(home.state.value.askFolder)
            assertNull(home.takeOpened())
            assertTrue(grants.held.isEmpty())
            assertEquals(Message.Text(R.string.open_not_archive, listOf(bad)), home.state.value.message)
            home.messageShown()
        }

        // A shared .z02 that is not in the chosen folder must not open that folder's .z01/.zip writable.
        folderFiles = mapOf(
            "game.z01" to "content://tree/other/game.z01",
            "game.zip" to "content://tree/other/game.zip",
        )
        resolvedVolumes = listOf("game.z01", "game.zip")
        home.openShared("content://chat/game.z02", null)
        runCurrent()
        assertEquals(FolderAsk("game.z02", "content://chat/game.z02"), home.state.value.askFolder)
        home.folderChosen("content://tree/other")
        runCurrent()
        assertTrue(openedSets.isEmpty())
        assertTrue(grants.held.isEmpty())
        assertNull(home.takeOpened())
        assertEquals(Message.Text(R.string.error_missing_part, listOf("game.z02")), home.state.value.message)
        home.messageShown()

        // Even when the file is in the folder, if the resolved set excludes it, open nothing writable.
        folderFiles = mapOf(
            "game.7z.001" to "content://tree/stray/game.7z.001",
            "game.7z.002" to "content://tree/stray/game.7z.002",
            "game.7z.008" to "content://tree/stray/game.7z.008",
        )
        resolvedVolumes = listOf("game.7z.001", "game.7z.002")
        home.openShared("content://chat/game.7z.008", null)
        runCurrent()
        home.folderChosen("content://tree/stray")
        runCurrent()
        assertTrue(openedSets.isEmpty())
        assertTrue(grants.held.isEmpty())
        assertNull(home.takeOpened())
        assertEquals(Message.Text(R.string.error_missing_part, listOf("game.7z.008")), home.state.value.message)
        home.messageShown()

        // When the shared part belongs to the resolved set in the chosen folder, it opens normally.
        folderFiles = mapOf(
            "game.z01" to "content://tree/game/game.z01",
            "game.z02" to "content://tree/game/game.z02",
            "game.zip" to "content://tree/game/game.zip",
        )
        resolvedVolumes = listOf("game.z01", "game.z02", "game.zip")
        home.openShared("content://chat/game.z02", null)
        runCurrent()
        home.folderChosen("content://tree/game")
        runCurrent()
        assertEquals(listOf(listOf("game.z01", "game.z02", "game.zip")), openedSets)
        assertNotNull(home.takeOpened())
    }

    @Test
    fun aPickedFileThatIsNotAnArchiveIsRefusedAndGivenBack() = runTest(dispatcher) {
        val grants = TestGrants()
        val documents = TestDocumentOpener(grants, descriptors)
        val home = home(grants, documents = documents)
        runCurrent()
        // The picker offers application/gzip for .tar.gz, so a lone .gz can be picked.
        home.open("content://docs/notes.txt.gz", takeGrant = true, continuing = false)
        runCurrent()
        assertEquals(Message.Text(R.string.open_not_archive, listOf("notes.txt.gz")), home.state.value.message)
        assertNull(home.takeOpened())
        assertTrue(grants.held.isEmpty())
        assertEquals(listOf("content://docs/notes.txt.gz"), documents.discarded.map { it.uri })

        home.open("content://docs/backup.tar.gz", takeGrant = true, continuing = false)
        runCurrent()
        assertNotNull(home.takeOpened())
    }

    @Test
    fun aFolderAskOutlivesTheProcess() = runTest(dispatcher) {
        val grants = TestGrants()
        val inner = TestDocumentOpener(grants, descriptors)
        val listed = mutableListOf<String>()
        val documents = object : DocumentOpener by inner {
            override fun listFolder(treeUri: String, takeGrant: Boolean): Folder {
                listed += treeUri
                throw IllegalStateException("not listed in this test")
            }
        }
        val first = SavedStateHandle()
        val before = store.create { HomeViewModel(engine, grants, documents, OrphanGrants(engine, grants), dispatcher, saved = first) }
        runCurrent()
        before.open("content://docs/game.7z.002", takeGrant = true, continuing = false)
        runCurrent()
        assertEquals("game.7z.002", first.get<String>(ASK_NAME))
        assertEquals("content://docs/game.7z.002", first.get<String>(ASK_URI))

        // The process died while the folder picker was open; the new view
        // model starts from what was saved and takes the granted folder.
        val saved = SavedStateHandle(mapOf(ASK_NAME to "game.7z.002", ASK_URI to "content://docs/game.7z.002"))
        val after = ViewModelStore().create { HomeViewModel(engine, grants, documents, OrphanGrants(engine, grants), dispatcher, saved = saved) }
        runCurrent()
        assertEquals(FolderAsk("game.7z.002", "content://docs/game.7z.002"), after.state.value.askFolder)
        after.folderChosen("content://tree/game")
        runCurrent()
        assertEquals(listOf("content://tree/game"), listed)
        assertNull(after.state.value.askFolder)
        assertNull(saved.get<String>(ASK_NAME))
    }

    @Test
    fun aSplitSetInTheRootOfDownloadIsMovedIntoAFolderFirst() = runTest(dispatcher) {
        assertTrue(folderThePickerRefuses("/storage/emulated/0/Download/game.7z.001"))
        assertTrue(folderThePickerRefuses("/storage/emulated/0/game.z01"))
        assertTrue(folderThePickerRefuses("/storage/emulated/0/Android/data/x/game.7z.001"))
        assertFalse(folderThePickerRefuses("/storage/emulated/0/Download/game/game.7z.001"))
        assertFalse(folderThePickerRefuses(null))

        val grants = TestGrants()
        val inner = TestDocumentOpener(grants, descriptors)
        var at = "/storage/emulated/0/Download"
        val documents = object : DocumentOpener by inner {
            override fun open(uri: String, takeGrant: Boolean, continuing: Boolean) =
                inner.open(uri, takeGrant, continuing).let { it.copy(sharedPath = "$at/${it.displayName}") }
        }
        val home = store.create {
            HomeViewModel(engine, grants, documents, OrphanGrants(engine, grants), dispatcher, treeRootsRefused = true)
        }
        runCurrent()
        home.open("content://docs/game.7z.001", takeGrant = true, continuing = false)
        runCurrent()
        // The picker would refuse Download itself: no dead end, the person
        // is told where to move the parts, and nothing is held.
        assertNull(home.state.value.askFolder)
        assertEquals(
            Message.Text(R.string.split_move_parts, listOf("game.7z.001", "game")),
            home.state.value.message,
        )
        assertTrue(grants.held.isEmpty())
        assertEquals(listOf("content://docs/game.7z.001"), inner.discarded.map { it.uri })

        // From a folder inside Download, the folder is asked for.
        home.messageShown()
        at = "/storage/emulated/0/Download/game"
        home.open("content://docs/game.7z.001", takeGrant = true, continuing = false)
        runCurrent()
        assertEquals("game.7z.001", home.state.value.askFolder?.name)
    }

    @Test
    fun folderNamesDropTheArchiveSuffix() {
        assertEquals("photos", OutputFolder.folderName("photos.zip"))
        assertEquals("backup", OutputFolder.folderName("backup.TAR.GZ"))
        assertEquals("notes.v2", OutputFolder.folderName("notes.v2.7z"))
        assertEquals("game", OutputFolder.folderName("game.rar"))
        assertEquals("game", OutputFolder.folderName("game.part1.rar"))
        assertEquals("game", OutputFolder.folderName("game.PART02.RAR"))
        assertEquals(".zip", OutputFolder.folderName(".zip"))
        assertEquals("readme", OutputFolder.folderName("readme"))
        // Shared storage refuses these, and a name ending in a dot.
        assertEquals("a_b_c", OutputFolder.folderName("a:b?c.zip"))
        assertEquals("draft", OutputFolder.folderName("draft..zip"))
        assertEquals("archive", OutputFolder.folderName("....zip"))
    }

    @Test
    fun aTakenOutputFolderGetsTheFirstFreeNumber() = runTest(dispatcher) {
        existing += setOf("$PARENT/photos", "$PARENT/photos (2)")
        val vm = check(picked(3, "photos.zip", 100 * MB), TestGrants())
        runCurrent()

        assertEquals("$PARENT/photos (3)", (vm.state.value as CheckState.Ready).plan.outputDir)
    }

    @Test
    fun aRunKeepsItsFolderAndOthersStayOutOfIt() = runTest(dispatcher) {
        val grants = TestGrants("content://docs/photos.zip")
        val first = started(picked(3, "photos.zip", 100 * MB), grants)
        engine.cancel(first.run)
        engine.release(first.archive)
        // The run made its folder.
        existing += "$PARENT/photos"

        // Continuing goes back into it.
        val again = check(picked(4, "photos.zip", 100 * MB, continuing = true), grants)
        runCurrent()
        assertEquals("$PARENT/photos", (again.state.value as CheckState.Ready).plan.outputDir)

        // Another photos.zip, from another folder, does not share it; nor does
        // it take a folder a run has claimed but not made yet, in any case.
        existing.clear()
        val other = check(PickedArchive(5, "content://elsewhere/PHOTOS.zip", "PHOTOS.zip").also { descriptors.sizes[5] = MB }, TestGrants())
        runCurrent()
        assertEquals("$PARENT/PHOTOS (2)", (other.state.value as CheckState.Ready).plan.outputDir)
    }

    @Test
    fun leavingCheckKeepsAGrantThePickDidNotTake() = runTest(dispatcher) {
        val grants = TestGrants("content://docs/photos.zip")
        check(picked(3, "photos.zip", 100 * MB).copy(grantModesTaken = 0), grants)
        runCurrent()

        store.clear()
        assertEquals(listOf(3), descriptors.closed)
        assertEquals(setOf("content://docs/photos.zip"), grants.held)
    }

    @Test
    fun orphanGrantsAreSweptOnceAtStartupNotWhileAPickIsInUse() = runTest(dispatcher) {
        val grants = TestGrants("content://docs/left-by-a-crash.zip")
        val orphans = OrphanGrants(engine, grants)
        val first = home(grants, orphans)
        advanceUntilIdle()
        assertTrue(grants.held.isEmpty())

        // A pick holds a grant with no run yet, as while the Check screen shows.
        first.open("content://docs/photos.zip", takeGrant = true, continuing = false)
        advanceUntilIdle()
        assertNotNull(first.takeOpened())

        // The Start screen shown again, or made again after a rotation, does not sweep it.
        first.refresh()
        home(grants, orphans)
        advanceUntilIdle()
        assertEquals(setOf("content://docs/photos.zip"), grants.held)
    }

    @Test
    fun aPickRightAtStartupKeepsItsGrant() = runTest(dispatcher) {
        val grants = TestGrants()
        val home = home(grants)
        // Picked before the startup sweep has run.
        home.open("content://docs/photos.zip", takeGrant = true, continuing = false)
        advanceUntilIdle()

        assertEquals(setOf("content://docs/photos.zip"), grants.held)
        assertNotNull(home.state.value.opened)
    }

    @Test
    fun anOpenedArchiveIsHandedOverOnce() = runTest(dispatcher) {
        val grants = TestGrants()
        val documents = TestDocumentOpener(grants, descriptors)
        val home = home(grants, documents = documents)
        home.open("content://docs/photos.zip", takeGrant = true, continuing = false)
        advanceUntilIdle()

        val picked = checkNotNull(home.takeOpened())
        assertNull(home.takeOpened())
        assertNull(home.state.value.opened)

        // Once handed over, it is the Check screen's to close.
        store.clear()
        assertTrue(documents.discarded.isEmpty())
        assertFalse(picked.fd in descriptors.closed)
    }

    @Test
    fun anArchiveOpenedAfterTheScreenWentIsClosedAndItsGrantGivenBack() = runTest(dispatcher) {
        val grants = TestGrants()
        val documents = TestDocumentOpener(grants, descriptors)
        val home = home(grants, documents = documents)
        home.open("content://docs/photos.zip", takeGrant = true, continuing = false)

        // The activity finishes while the provider is still opening the document.
        store.clear()
        advanceUntilIdle()

        val discarded = documents.discarded.single()
        assertEquals(listOf(discarded.fd), descriptors.closed)
        assertTrue(grants.held.isEmpty())
    }

    @Test
    fun anOpenedArchiveNobodyTookIsClosedWhenTheScreenGoes() = runTest(dispatcher) {
        val grants = TestGrants("content://docs/photos.zip")
        val documents = TestDocumentOpener(grants, descriptors)
        // Swept already, as by an earlier Start screen in this process.
        val orphans = OrphanGrants(engine, TestGrants()).also { it.sweepOnce() }
        val home = home(grants, orphans, documents)
        advanceUntilIdle()
        // Re-picking an archive whose grant is already held takes no new mode.
        home.open("content://docs/photos.zip", takeGrant = true, continuing = false)
        advanceUntilIdle()

        store.clear()

        assertEquals(1, documents.discarded.size)
        assertEquals(setOf("content://docs/photos.zip"), grants.held)
    }

    @Test
    fun aRunStoppedBeforeItBeganSaysNothingWasChanged() = runTest(dispatcher) {
        var listed = listOf(
            UnfinishedRun(RunId("r"), "photos.zip", "content://docs/photos.zip", "$PARENT/photos", 0, 0, finished = true, started = false, inPlace = true),
        )
        val stub = object : Engine by engine {
            override fun listRuns() = listed

            override fun finish(run: RunId): EngineResult<Unit> {
                listed = emptyList()
                return EngineResult.Ok(Unit)
            }
        }
        val grants = TestGrants("content://docs/photos.zip")
        val home = store.create { HomeViewModel(stub, grants, TestDocumentOpener(grants, descriptors), OrphanGrants(stub, grants), dispatcher) }
        advanceUntilIdle()

        assertTrue(home.state.value.runs.isEmpty())
        assertEquals(Message.Text(R.string.home_closed_before_start, listOf("photos.zip")), home.state.value.message)
        assertTrue(grants.held.isEmpty())
    }

    @Test
    fun aReadErrorKeepsAnInPlaceRunAndOnlyALastingOneOffersToForget() = runTest(dispatcher) {
        val run = UnfinishedRun(RunId("r"), "photos.zip", "content://docs/photos.zip", "$PARENT/photos", 1, 2, inPlace = true)
        var kind = ErrorKind.Io
        val stub = object : Engine by engine {
            override fun listRuns() = listOf(run)

            override fun open(fd: Int, documentUri: String, displayName: String, onPrimaryStorage: Boolean): EngineResult<OpenedArchive> =
                EngineResult.Err(EngineError(kind, "reading the archive: busy"))
        }
        val grants = TestGrants("content://docs/photos.zip")
        val home = store.create { HomeViewModel(stub, grants, TestDocumentOpener(grants, descriptors), OrphanGrants(stub, grants), dispatcher) }
        advanceUntilIdle()

        home.restore(run)
        advanceUntilIdle()
        assertNull(home.state.value.forgetting)
        assertEquals(listOf(run), home.state.value.runs)
        assertEquals(
            Message.Failed(EngineError(ErrorKind.Io, "reading the archive: busy"), then = R.string.home_try_again_kept),
            home.state.value.message,
        )
        assertEquals(setOf("content://docs/photos.zip"), grants.held)

        kind = ErrorKind.NotInPlace
        home.restore(run)
        advanceUntilIdle()
        assertEquals(run, home.state.value.forgetting)
    }
}
