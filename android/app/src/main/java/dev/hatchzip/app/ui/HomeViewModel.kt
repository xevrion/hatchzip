package dev.hatchzip.app.ui

import androidx.lifecycle.ViewModel
import androidx.lifecycle.viewModelScope
import dev.hatchzip.app.DocumentOpener
import dev.hatchzip.app.Grants
import dev.hatchzip.app.PickedArchive
import dev.hatchzip.app.engine.Engine
import dev.hatchzip.app.engine.EngineResult
import dev.hatchzip.app.engine.RunId
import dev.hatchzip.app.engine.UnfinishedRun
import kotlinx.coroutines.CoroutineDispatcher
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Job
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

data class HomeState(
    val loading: Boolean = true,
    val runs: List<UnfinishedRun> = emptyList(),
    val message: String? = null,
    /** True while a picked archive is being opened. */
    val opening: Boolean = false,
    /** An opened archive waiting for the Check screen to take it ([HomeViewModel.takeOpened]). */
    val opened: PickedArchive? = null,
)

/**
 * Releases every persisted grant no run names, once per process: a grant left
 * by a crash between "run ended" and "grant released" never counts against
 * Android's 512. Only once, at startup, because later a grant can be in use
 * without a run yet: one just taken by a pick, or held by the Check screen.
 */
class OrphanGrants(private val engine: Engine, private val grants: Grants) {
    private var done = false

    @Synchronized
    fun sweepOnce() {
        if (done) return
        grants.keepOnly(engine.listRuns().map { it.documentUri }.toSet())
        done = true
    }
}

/**
 * The Start screen, and the opening of picked archives. Opening lives here,
 * in a view model that outlives rotation, because the descriptor it makes
 * must always reach an owner: a coroutine tied to the composition would be
 * cancelled by a rotation and drop it.
 */
class HomeViewModel(
    private val engine: Engine,
    private val grants: Grants,
    private val documents: DocumentOpener,
    private val orphans: OrphanGrants,
    private val io: CoroutineDispatcher,
    /** The run the service is extracting now, which is not offered to continue or restore. */
    private val running: () -> RunId? = { null },
) : ViewModel() {
    private val _state = MutableStateFlow(HomeState())
    val state: StateFlow<HomeState> = _state.asStateFlow()

    private val sweep: Job = viewModelScope.launch(io) { orphans.sweepOnce() }

    // The open runs on io and can't be interrupted; onCleared runs on main.
    // Whoever comes second discards the opened archive, decided under this lock.
    private val lock = Any()
    private var cleared = false
    private var pending: PickedArchive? = null

    init {
        refresh()
    }

    /**
     * Lists the unfinished runs, from the run records the engine keeps on
     * disk: after the process was killed, those are what says a run is
     * unfinished (#369), and the startup sweep reads them before it drops
     * any grant. The running run is not offered: the service is extracting it.
     */
    fun refresh() {
        viewModelScope.launch {
            sweep.join()
            val runs = withContext(io) { engine.listRuns() }
            val going = running()
            _state.update { it.copy(loading = false, runs = runs.filter { r -> r.run != going }) }
        }
    }

    /** Opens [uri] for the Check screen; [state]'s `opened` says when it is ready. */
    fun open(uri: String, takeGrant: Boolean, continuing: Boolean) {
        synchronized(lock) {
            if (_state.value.opening || pending != null) return
            _state.update { it.copy(opening = true) }
        }
        // ATOMIC and NonCancellable: once the descriptor exists it must be
        // handed over or discarded, even if the screen is gone by then.
        viewModelScope.launch(start = CoroutineStart.ATOMIC) {
            withContext(io + NonCancellable) {
                // The startup sweep must not see this pick's new grant.
                sweep.join()
                val picked = try {
                    documents.open(uri, takeGrant, continuing)
                } catch (e: Exception) {
                    _state.update { it.copy(opening = false, message = e.message ?: "The archive could not be opened.") }
                    return@withContext
                }
                synchronized(lock) {
                    if (cleared) {
                        documents.discard(picked)
                    } else {
                        pending = picked
                        _state.update { it.copy(opening = false, opened = picked) }
                    }
                }
            }
        }
    }

    /** Hands the opened archive over; the caller owns its descriptor and the grant modes it took. */
    fun takeOpened(): PickedArchive? = synchronized(lock) {
        pending.also {
            pending = null
            _state.update { it.copy(opened = null) }
        }
    }

    fun restore(run: UnfinishedRun) {
        viewModelScope.launch {
            val result = withContext(io) { restoreOpen(run) }
            when (result) {
                is EngineResult.Ok -> {
                    withContext(io) { grants.release(run.documentUri) }
                    _state.update { it.copy(message = "${run.displayName} is a normal archive again") }
                }
                is EngineResult.Err -> _state.update { it.copy(message = result.error.message) }
            }
            refresh()
        }
    }

    /**
     * Restores [run] with its archive open, which the engine needs to rebuild
     * an archive a run cut. A document that can't be opened any more is left
     * to the engine: a run that kept its archive is given up without it.
     */
    private fun restoreOpen(run: UnfinishedRun): EngineResult<Unit> {
        val picked = try {
            documents.open(run.documentUri, takeGrant = false, continuing = true)
        } catch (_: Exception) {
            null
        }
        val handle = picked?.let {
            (engine.open(it.fd, it.uri, it.displayName, it.onPrimaryStorage) as? EngineResult.Ok)?.value?.handle
        }
        try {
            return engine.restore(run.run)
        } finally {
            handle?.let(engine::release)
        }
    }

    fun showMessage(message: String) = _state.update { it.copy(message = message) }

    fun messageShown() = _state.update { it.copy(message = null) }

    override fun onCleared() {
        synchronized(lock) {
            cleared = true
            pending?.let(documents::discard)
            pending = null
        }
    }
}
