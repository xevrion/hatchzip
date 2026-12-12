package dev.hatchzip.app.ui

import androidx.lifecycle.ViewModel
import androidx.lifecycle.viewModelScope
import dev.hatchzip.app.Grants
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
)

class CheckViewModel(
    private val engine: Engine,
    private val grants: Grants,
    private val io: CoroutineDispatcher,
    private val picked: PickedArchive,
    private val outputs: OutputFolder,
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

    private enum class Phase { Opening, Open, Starting, Started, Handed }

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

    private fun planned(opened: OpenedArchive): CheckState =
        when (val r = engine.plan(opened.handle, outputDir, password)) {
            is EngineResult.Ok -> CheckState.Ready(opened, r.value, sharedReadOnly = picked.sharedReadOnly)
            is EngineResult.Err -> askAgain(opened, r.error) ?: CheckState.Failed(picked.displayName, r.error)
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

    fun extract(onStarted: (StartedRun) -> Unit) {
        val ready = _state.value as? CheckState.Ready ?: return
        if (!ready.plan.fits || ready.starting) return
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
        }
    }

    /** Starts the run; null when it failed or the person already left (then it is paused again). */
    private fun start(ready: CheckState.Ready): StartedRun? {
        val r = engine.start(ready.archive.handle, outputDir, password)
        // The run's thread holds it from here; nothing else needs it.
        if (r is EngineResult.Ok) password = null
        synchronized(lock) {
            if (cleared) {
                // Nobody is left to watch it: pause it and keep the grant,
                // so it shows on the Start screen.
                if (r is EngineResult.Ok) engine.cancel(r.value)
                engine.release(ready.archive.handle)
                if (r is EngineResult.Err) releaseGrantUnlessARunNeedsIt()
                return null
            }
            if (r is EngineResult.Ok) startedRun = r.value
            phase = if (r is EngineResult.Ok) Phase.Started else Phase.Open
        }
        return when (r) {
            is EngineResult.Ok -> StartedRun(r.value, ready.archive.handle, ready.archive.displayName, picked.uri, ready.plan.outputDir, picked.grantUri)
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
            // The hold the Start screen took for this pick; a run started
            // from it holds the grant itself (RunController.adopt).
            GrantsInUse.letGo(picked.grantUri)
            when (phase) {
                // The engine call in flight sees cleared and cleans up.
                Phase.Opening, Phase.Starting -> Unit
                Phase.Open -> {
                    handle?.let(engine::release)
                    releaseGrantUnlessARunNeedsIt()
                }
                // Started but never handed over: pause it rather than leave it unwatched.
                Phase.Started -> {
                    startedRun?.let(engine::cancel)
                    handle?.let(engine::release)
                }
                Phase.Handed -> Unit
            }
        }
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
