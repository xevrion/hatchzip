package dev.hatchzip.app.ui

import androidx.lifecycle.ViewModel
import androidx.lifecycle.viewModelScope
import dev.hatchzip.app.DocumentOpener
import dev.hatchzip.app.Grants
import dev.hatchzip.app.PickedArchive
import dev.hatchzip.app.engine.Engine
import dev.hatchzip.app.engine.EngineResult
import dev.hatchzip.app.engine.ErrorKind
import dev.hatchzip.app.engine.Restored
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
    /**
     * A run extracted in place whose archive is gone, waiting for the person
     * to say whether to drop it ([HomeViewModel.forget]): what was left of
     * the archive can't be given back after that.
     */
    val forgetting: UnfinishedRun? = null,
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
            val runs = withContext(io) { engine.listRuns().filter { !it.finished || !settleFinished(it) } }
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
            when (val attempt = withContext(io) { restoreOpen(run) }) {
                is RestoreAttempt.Done -> when (val result = attempt.result) {
                    is EngineResult.Ok -> {
                        withContext(io) { grants.release(run.documentUri) }
                        val message = when (result.value) {
                            Restored.Rebuilt -> "${run.displayName} is a normal archive again"
                            Restored.Forgotten ->
                                "Only the progress of ${run.displayName} was dropped; the extracted folder is left in Download/HatchZip"
                        }
                        _state.update { it.copy(message = message) }
                    }
                    is EngineResult.Err -> _state.update { it.copy(message = result.error.message) }
                }
                RestoreAttempt.Gone -> _state.update { it.copy(forgetting = run) }
                // Opened, but not something the engine can restore (a
                // different file at the same URI). Nothing will make it so,
                // so it can be dropped: asked first for a cut archive.
                is RestoreAttempt.Unrestorable ->
                    if (run.inPlace) {
                        _state.update { it.copy(forgetting = run, message = attempt.message) }
                    } else {
                        dropProgress(run)
                    }
                is RestoreAttempt.Failed -> _state.update { it.copy(message = attempt.message) }
            }
            refresh()
        }
    }

    /** The person confirmed [run]'s archive is gone: drop its progress. */
    fun forget(run: UnfinishedRun) {
        _state.update { it.copy(forgetting = null) }
        viewModelScope.launch {
            dropProgress(run)
            refresh()
        }
    }

    private suspend fun dropProgress(run: UnfinishedRun) {
        val result = withContext(io) { engine.forget(run.run) }
        val message = when (result) {
            is EngineResult.Ok -> {
                withContext(io) { grants.release(run.documentUri) }
                "The progress of ${run.displayName} was dropped; the extracted folder is left in Download/HatchZip"
            }
            is EngineResult.Err -> result.error.message
        }
        _state.update { it.copy(message = message) }
    }

    /** The person kept [HomeState.forgetting]: nothing changes. */
    fun keepRun() = _state.update { it.copy(forgetting = null) }

    /**
     * Ends a run that finished before the app was stopped, then forgets it.
     * True when it is gone from the list.
     *
     * Its emptied document is not deleted here. Once the engine let go of
     * the file, its number can be given to another, and a new download that
     * is still empty would pass every check left. The person is told
     * instead, which costs at most an empty file in Download.
     */
    private fun settleFinished(run: UnfinishedRun): Boolean {
        if (engine.finish(run.run) is EngineResult.Err) return false
        grants.release(run.documentUri)
        if (!run.started) {
            _state.update {
                it.copy(message = "HatchZip was closed before extracting ${run.displayName} began. Nothing was changed.")
            }
        } else if (run.inPlace) {
            _state.update {
                it.copy(
                    message = "${run.displayName} finished before HatchZip was closed. If an empty " +
                        "${run.displayName} is still in Download, delete it yourself.",
                )
            }
        }
        return true
    }

    private sealed interface RestoreAttempt {
        data class Done(val result: EngineResult<Restored>) : RestoreAttempt

        /** The document is gone and the run cut its archive: ask before dropping it. */
        data object Gone : RestoreAttempt

        /** The document could not be opened or read for another reason; the run is kept. */
        data class Failed(val message: String) : RestoreAttempt

        /** Opened, but the engine can't restore what it is: offered to drop. */
        data class Unrestorable(val message: String) : RestoreAttempt
    }

    /**
     * Restores [run] with its archive open, which the engine needs to rebuild
     * an archive a run cut. Only a document confirmed gone counts as no
     * archive: a lost grant or a moved file can be put right, and moving the
     * archive back saves it, so those only say what went wrong.
     */
    private fun restoreOpen(run: UnfinishedRun): RestoreAttempt {
        val picked = try {
            documents.open(run.documentUri, takeGrant = false, continuing = true)
        } catch (e: Exception) {
            if (!isGone(e)) return RestoreAttempt.Failed(e.message ?: "The archive could not be opened.")
            // A kept archive was never touched, so its progress goes
            // without asking; a cut one is the person's call.
            return if (run.inPlace) RestoreAttempt.Gone else RestoreAttempt.Done(engine.restore(run.run))
        }
        val handle = when (val opened = engine.open(picked.fd, picked.uri, picked.displayName, picked.onPrimaryStorage)) {
            is EngineResult.Ok -> opened.value.handle
            // Only a document that is not a file this app may change stays
            // that way; reading it can fail for a moment (Io), and a cut
            // archive is not offered to drop for that.
            is EngineResult.Err -> return if (opened.error.kind == ErrorKind.NotInPlace) {
                RestoreAttempt.Unrestorable(opened.error.message)
            } else {
                RestoreAttempt.Failed("${opened.error.message}. Try again; the extraction is kept.")
            }
        }
        try {
            val result = engine.restore(run.run)
            val refused = result is EngineResult.Err &&
                result.error.kind in setOf(ErrorKind.Refused, ErrorKind.Mismatch, ErrorKind.NotInPlace)
            return if (refused) RestoreAttempt.Unrestorable((result as EngineResult.Err).error.message) else RestoreAttempt.Done(result)
        } finally {
            engine.release(handle)
        }
    }

    /** Whether opening failed because the document does not exist. */
    private fun isGone(e: Throwable): Boolean =
        generateSequence(e) { it.cause }.any { it is java.io.FileNotFoundException }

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
