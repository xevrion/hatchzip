package dev.hatchzip.app.ui

import androidx.lifecycle.ViewModel
import androidx.lifecycle.viewModelScope
import dev.hatchzip.app.Grants
import dev.hatchzip.app.ChosenFolder
import dev.hatchzip.app.DocumentOpener
import dev.hatchzip.app.GrantsInUse
import dev.hatchzip.app.OutputFolder
import dev.hatchzip.app.PickedArchive
import dev.hatchzip.app.engine.ArchiveHandle
import dev.hatchzip.app.engine.Engine
import dev.hatchzip.app.engine.EngineError
import dev.hatchzip.app.engine.EngineResult
import dev.hatchzip.app.engine.ErrorKind
import dev.hatchzip.app.engine.OpenedArchive
import dev.hatchzip.app.engine.RunId
import dev.hatchzip.app.engine.SpacePlan
import dev.hatchzip.app.openPicked
import dev.hatchzip.app.releaseChosen
import kotlinx.coroutines.CoroutineDispatcher
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

sealed interface CheckState {
    data object Loading : CheckState

    data class Ready(
        val archive: OpenedArchive,
        val plan: SpacePlan,
        val starting: Boolean = false,
        /** Another app shared it read only, so it is kept ([PickedArchive.sharedReadOnly]). */
        val sharedReadOnly: Boolean = false,
        /** A new run may go to a folder the person chooses; a continued one keeps its own. */
        val canChooseFolder: Boolean = false,
        /** The output is in a folder the person chose, not Download/HatchZip. */
        val folderChosen: Boolean = false,
        /** The folder picker is open, or its folder is being checked. */
        val choosingFolder: Boolean = false,
        /** The last folder chosen has no path or refuses files, so the output stayed where it was. */
        val folderUnwritable: Boolean = false,
        /** The engine refused the last folder chosen; the output stayed where it was. */
        val folderError: EngineError? = null,
        /**
         * A continued run's output folder grant was revoked (Settings). Nothing
         * starts until the person chooses that folder again; the journal is
         * not touched meanwhile.
         */
        val outputGrantLost: Boolean = false,
        /** The folder a continued run writes to, when another one was chosen to replace its revoked grant. */
        val folderNeeded: String? = null,
    ) : CheckState

    data class Failed(val name: String, val error: EngineError) : CheckState

    /**
     * The archive is encrypted and the plan needs its password. [wrong]: the
     * last one given didn't open it. [checking]: the engine is proving one.
     */
    data class NeedsPassword(
        val archive: OpenedArchive,
        val wrong: Boolean = false,
        val checking: Boolean = false,
    ) : CheckState
}

/** What the Progress screen needs once a run has started. */
data class StartedRun(
    val run: RunId,
    val archive: ArchiveHandle,
    val displayName: String,
    val uri: String,
    val outputDir: String,
    /** The persisted grant the run holds: its folder's for a split set. */
    val grantUri: String = uri,
    /** The grant on the output folder the person chose, held until the run ends; null for Download/HatchZip. */
    val outputTreeUri: String? = null,
    /** The archive's size when the run began, for the screen that shows it shrinking; 0 when unknown. */
    val archiveBytes: Long = 0,
) {
    /** Every persisted grant the run holds. */
    val grantUris: List<String> get() = listOfNotNull(grantUri, outputTreeUri)
}

class CheckViewModel(
    private val engine: Engine,
    private val grants: Grants,
    private val io: CoroutineDispatcher,
    private val picked: PickedArchive,
    private val outputs: OutputFolder,
    /** Takes the grant on an output folder the person chose ([DocumentOpener.takeFolder]). */
    private val documents: DocumentOpener? = null,
) : ViewModel() {
    private val _state = MutableStateFlow<CheckState>(CheckState.Loading)
    val state: StateFlow<CheckState> = _state.asStateFlow()

    // The engine calls run on io and can't be interrupted, while onCleared
    // runs on main whenever the person leaves. Whoever comes second cleans
    // up, decided under this lock.
    private val lock = Any()
    private var phase = Phase.Opening
    private var handle: ArchiveHandle? = null
    private var cleared = false
    private var startedRun: RunId? = null
    @Volatile private var outputDir = ""

    // Only ever in memory, for as long as this screen is: never saved, so a
    // run continued after the app was killed asks for it again.
    @Volatile private var password: String? = null

    /** The output folder the person chose on this screen, whose grant this screen holds until a run takes it. */
    private var chosen: ChosenFolder? = null

    /** [Released]: handed over, and this screen's holds given back, since the run holds the grants itself. */
    private enum class Phase { Opening, Open, Starting, Started, Handed, Released }

    init {
        // ATOMIC and NonCancellable: the engine owns the descriptor from the
        // moment it was picked, so open must run even if the person has
        // already left, or nothing would ever close it.
        viewModelScope.launch(start = CoroutineStart.ATOMIC) {
            withContext(io + NonCancellable) { openAndPlan() }
        }
    }

    private fun openAndPlan() {
        val opened = when (val r = engine.openPicked(picked)) {
            is EngineResult.Ok -> r.value
            is EngineResult.Err -> {
                synchronized(lock) {
                    phase = Phase.Open
                    if (cleared) releaseGrantUnlessARunNeedsIt()
                }
                _state.value = CheckState.Failed(picked.displayName, r.error)
                return
            }
        }
        synchronized(lock) {
            if (cleared) {
                engine.release(opened.handle)
                releaseGrantUnlessARunNeedsIt()
                return
            }
            handle = opened.handle
            phase = Phase.Open
        }
        outputDir = outputs.choose(picked.uri, opened.displayName, engine.listRuns())
        _state.value = planned(opened)
    }

    private fun planned(opened: OpenedArchive): CheckState {
        // The engine writes by path whatever the grant says, so a revoked
        // grant is caught here, before start, not by a write that fails.
        val lost = picked.outputTreeUri?.let { !grants.holds(it) } ?: false
        return when (val r = engine.plan(opened.handle, outputDir, password)) {
            is EngineResult.Ok -> CheckState.Ready(
                opened,
                r.value,
                sharedReadOnly = picked.sharedReadOnly,
                canChooseFolder = canChoose() || lost,
                outputGrantLost = lost,
            )
            is EngineResult.Err -> askAgain(opened, r.error) ?: CheckState.Failed(picked.displayName, r.error)
        }
    }

    /** Asks for the password when the engine needs one, or a better one; null for any other error. */
    private fun askAgain(opened: OpenedArchive, error: EngineError): CheckState? {
        if (error.kind != ErrorKind.PasswordNeeded && error.kind != ErrorKind.WrongPassword) return null
        password = null
        return CheckState.NeedsPassword(opened, wrong = error.kind == ErrorKind.WrongPassword)
    }

    /** Plans again with [entered], which the engine proves before the plan is shown. */
    fun submitPassword(entered: String) {
        val asking = _state.value as? CheckState.NeedsPassword ?: return
        if (asking.checking || entered.isEmpty()) return
        synchronized(lock) {
            if (cleared || phase != Phase.Open) return
        }
        password = entered
        _state.value = asking.copy(checking = true)
        viewModelScope.launch {
            _state.value = withContext(io) { planned(asking.archive) }
        }
    }

    /** The person chose a folder on another storage volume than the archive's, where the engine keeps it. */
    private fun otherVolume(folder: ChosenFolder?) = folder != null && (!folder.primary || !picked.onPrimaryStorage)

    // A run being continued writes where it began, whatever is chosen.
    private fun canChoose() = documents != null && !picked.continuing && picked.outputTreeUri == null

    /** The folder picker is about to open: nothing starts until it answers. */
    fun choosingFolder(): Boolean {
        val ready = _state.value as? CheckState.Ready ?: return false
        if (!ready.canChooseFolder || ready.starting || ready.choosingFolder) return false
        _state.value = ready.copy(choosingFolder = true, folderUnwritable = false, folderError = null, folderNeeded = null)
        return true
    }

    /**
     * The person chose the folder [treeUri] for the output, or none when
     * null. The folder's grant is taken and the plan made again for a
     * folder named after the archive inside it; a folder the app can't
     * write to by path, or one the engine refuses, leaves the output where
     * it was and says so.
     */
    fun folderChosen(treeUri: String?) = changeFolder { ready ->
        if (treeUri == null) return@changeFolder ready
        if (ready.outputGrantLost) return@changeFolder regrant(ready, treeUri)
        val taken = documents?.takeFolder(treeUri) ?: return@changeFolder ready.copy(folderUnwritable = true)
        // The same folder again finds its grant held: the modes the first
        // choice took are still this screen's to give back.
        val folder = chosen?.takeIf { it.treeUri == taken.treeUri }
            ?.let { taken.copy(grantModesTaken = taken.grantModesTaken or it.grantModesTaken) } ?: taken
        GrantsInUse.hold(folder.treeUri)
        replan(ready, folder)
    }

    /**
     * Takes the grant again on the folder the run writes to, after it was
     * revoked; any other folder is refused, since a continued run keeps the
     * folder it began in and the plan was made for this one.
     */
    private fun regrant(ready: CheckState.Ready, treeUri: String): CheckState.Ready {
        val expected = chosen?.treeUri ?: picked.outputTreeUri
        if (treeUri != expected) {
            val folder = outputDir.substringBeforeLast('/')
            return ready.copy(folderNeeded = folder)
        }
        val folder = documents?.takeFolder(treeUri) ?: return ready.copy(folderUnwritable = true)
        val before = chosen
        if (before == null) GrantsInUse.hold(folder.treeUri)
        chosen = folder.copy(grantModesTaken = folder.grantModesTaken or (before?.grantModesTaken ?: 0))
        return ready.copy(outputGrantLost = false, canChooseFolder = canChoose(), folderUnwritable = false, folderError = null, folderNeeded = null)
    }

    /** Goes back to Download/HatchZip from a folder the person chose. */
    fun useDefaultFolder() = changeFolder { ready -> if (chosen == null) ready else replan(ready, null) }

    private fun changeFolder(change: (CheckState.Ready) -> CheckState.Ready) {
        val ready = _state.value as? CheckState.Ready ?: return
        viewModelScope.launch(start = CoroutineStart.ATOMIC) {
            withContext(io + NonCancellable) {
                synchronized(lock) {
                    if (cleared || phase != Phase.Open) return@withContext
                    // Open while the folder changes, so Extract waits for it.
                    phase = Phase.Starting
                }
                val next = change(ready.copy(choosingFolder = true)).copy(choosingFolder = false)
                synchronized(lock) {
                    phase = Phase.Open
                    if (cleared) {
                        onClearedWhileOpen()
                        return@withContext
                    }
                }
                _state.value = next
            }
        }
    }

    /**
     * Plans for [folder], or Download/HatchZip when null, and gives back the
     * folder chosen before. An engine refusal keeps the folder there was.
     */
    private fun replan(ready: CheckState.Ready, folder: ChosenFolder?): CheckState.Ready {
        val runs = engine.listRuns()
        val dir = if (folder == null) {
            outputs.choose(picked.uri, ready.archive.displayName, runs)
        } else {
            outputs.choose(picked.uri, ready.archive.displayName, runs, inside = folder.path)
        }
        return when (val r = engine.plan(ready.archive.handle, dir, password, otherVolume(folder))) {
            is EngineResult.Ok -> {
                chosen?.let(::giveBack)
                chosen = folder
                outputDir = dir
                ready.copy(plan = r.value, folderChosen = folder != null, folderUnwritable = false, folderError = null)
            }
            is EngineResult.Err -> {
                folder?.let(::giveBack)
                ready.copy(folderError = r.error)
            }
        }
    }

    /** Lets go of an output folder this screen chose and no run took. */
    private fun giveBack(folder: ChosenFolder) {
        GrantsInUse.letGo(folder.treeUri)
        grants.releaseChosen(folder, engine)
    }

    fun extract(onStarted: (StartedRun) -> Unit) {
        val ready = _state.value as? CheckState.Ready ?: return
        if (!ready.plan.fits || ready.starting || ready.choosingFolder || ready.outputGrantLost) return
        synchronized(lock) {
            if (cleared || phase != Phase.Open) return
            phase = Phase.Starting
        }
        _state.value = ready.copy(starting = true)
        viewModelScope.launch(start = CoroutineStart.ATOMIC) {
            val started = withContext(io + NonCancellable) { start(ready) } ?: return@launch
            synchronized(lock) {
                if (cleared) return@launch
                phase = Phase.Handed
            }
            onStarted(started)
            // The run holds its grants now (RunController.adopt). This
            // screen's holds go at once, not when it is cleared after its
            // exit animation: a short run can finish first, and its
            // release would then find the grant still held and keep it.
            synchronized(lock) {
                if (cleared || phase != Phase.Handed) return@launch
                picked.grantUris.forEach(GrantsInUse::letGo)
                chosen?.let { GrantsInUse.letGo(it.treeUri) }
                phase = Phase.Released
            }
        }
    }

    /** Starts the run; null when it failed or the person already left (then it is paused again). */
    private fun start(ready: CheckState.Ready): StartedRun? {
        val outputTree = chosen?.treeUri ?: picked.outputTreeUri
        // Checked again: the grant can be revoked while the screen is open.
        if (outputTree != null && !grants.holds(outputTree)) {
            synchronized(lock) {
                phase = Phase.Open
                if (cleared) {
                    onClearedWhileOpen()
                    return null
                }
            }
            _state.value = ready.copy(outputGrantLost = true, canChooseFolder = true)
            return null
        }
        val r = engine.start(ready.archive.handle, outputDir, password, outputTree, otherVolume(chosen))
        // The run's thread holds it from here; nothing else needs it.
        if (r is EngineResult.Ok) password = null
        synchronized(lock) {
            if (cleared) {
                // Nobody is left to watch it: pause it and keep the grant,
                // so it shows on the Start screen.
                if (r is EngineResult.Ok) engine.cancel(r.value)
                engine.release(ready.archive.handle)
                if (r is EngineResult.Err) releaseGrantUnlessARunNeedsIt()
                // A run that began records the folder chosen and keeps its grant.
                chosen?.let { if (r is EngineResult.Err) giveBack(it) else GrantsInUse.letGo(it.treeUri) }
                return null
            }
            if (r is EngineResult.Ok) startedRun = r.value
            phase = if (r is EngineResult.Ok) Phase.Started else Phase.Open
        }
        return when (r) {
            is EngineResult.Ok ->
                StartedRun(r.value, ready.archive.handle, ready.archive.displayName, picked.uri, ready.plan.outputDir, picked.grantUri, outputTree, ready.archive.sizeBytes)
            is EngineResult.Err -> {
                _state.value = askAgain(ready.archive, r.error) ?: CheckState.Failed(ready.archive.displayName, r.error)
                null
            }
        }
    }

    /**
     * Leaving without extracting closes the archive, and gives back the grant
     * unless an unfinished run still needs it. Once the Progress screen has
     * the run, it owns both.
     */
    override fun onCleared() {
        synchronized(lock) {
            cleared = true
            // The holds the Start screen took for this pick; a run started
            // from it holds the grants itself (RunController.adopt).
            if (phase != Phase.Released) picked.grantUris.forEach(GrantsInUse::letGo)
            when (phase) {
                // The engine call in flight sees cleared and cleans up.
                Phase.Opening, Phase.Starting -> Unit
                Phase.Open -> onClearedWhileOpen()
                // Started but never handed over: pause it rather than leave it unwatched.
                // Its record names the folder chosen, so the grant stays.
                Phase.Started -> {
                    startedRun?.let(engine::cancel)
                    handle?.let(engine::release)
                    chosen?.let { GrantsInUse.letGo(it.treeUri) }
                }
                Phase.Handed -> chosen?.let { GrantsInUse.letGo(it.treeUri) }
                Phase.Released -> Unit
            }
        }
    }

    /** Left without a run: the archive is closed and every grant this screen took given back. Under [lock]. */
    private fun onClearedWhileOpen() {
        handle?.let(engine::release)
        releaseGrantUnlessARunNeedsIt()
        chosen?.let(::giveBack)
        chosen = null
    }

    /** Gives back only the grant modes this pick took, and none a run still needs. */
    private fun releaseGrantUnlessARunNeedsIt() {
        if (picked.continuing || picked.grantModesTaken == 0) return
        // Picking the archive of an unfinished run again continues that run.
        if (GrantsInUse.holds(picked.grantUri)) return
        if (engine.listRuns().any { it.documentUri == picked.uri || it.grantUri == picked.grantUri }) return
        grants.release(picked.grantUri, picked.grantModesTaken)
    }
}
