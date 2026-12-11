package dev.hatchzip.app.ui

import androidx.lifecycle.ViewModel
import androidx.lifecycle.viewModelScope
import dev.hatchzip.app.Grants
import dev.hatchzip.app.engine.Engine
import dev.hatchzip.app.engine.EngineResult
import dev.hatchzip.app.engine.Progress
import dev.hatchzip.app.engine.RunState
import kotlinx.coroutines.CoroutineDispatcher
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

data class ProgressState(
    val displayName: String,
    val outputDir: String,
    val progress: Progress,
    val pausing: Boolean = false,
    val message: String? = null,
)

/**
 * Polls a run until it stops. Until the foreground service exists the run is
 * watched from here; the service will own it and this will only read it.
 */
class ProgressViewModel(
    private val engine: Engine,
    private val grants: Grants,
    private val io: CoroutineDispatcher,
    private val run: StartedRun,
    private val pollMillis: Long = 250,
) : ViewModel() {
    private val _state = MutableStateFlow(
        ProgressState(run.displayName, run.outputDir, Progress(RunState.Running, 0, 0, 0, 0, 0)),
    )
    val state: StateFlow<ProgressState> = _state.asStateFlow()

    private var polling: Job? = null
    private var released = false

    init {
        poll()
    }

    private fun poll() {
        polling?.cancel()
        polling = viewModelScope.launch {
            while (isActive) {
                val p = withContext(io) { engine.progress(run.run) }
                _state.update { it.copy(progress = p, pausing = it.pausing && p.state == RunState.Running) }
                if (p.state != RunState.Running) {
                    settle(p.state)
                    break
                }
                delay(pollMillis)
            }
        }
    }

    private suspend fun settle(state: RunState) {
        when (state) {
            RunState.Finished -> withContext(io) {
                val r = engine.finish(run.run)
                if (r is EngineResult.Err) _state.update { it.copy(message = r.error.message) }
                releaseArchive()
                // Deleting the emptied document comes with the engine bridge.
                grants.release(run.uri)
            }
            // A failed or paused run keeps its journal and its grant, so it
            // can be continued or restored from the Start screen.
            RunState.Failed, RunState.Paused -> withContext(io) { releaseArchive() }
            RunState.Running -> Unit
        }
    }

    private fun releaseArchive() {
        if (released) return
        released = true
        engine.release(run.archive)
    }

    fun pause() {
        if (_state.value.progress.state != RunState.Running) return
        _state.update { it.copy(pausing = true) }
        viewModelScope.launch { withContext(io) { engine.cancel(run.run) } }
    }

    override fun onCleared() {
        // Leaving the screen does not stop the run in the final design (the
        // service owns it). Until then, leaving pauses it so nothing runs
        // unwatched.
        if (_state.value.progress.state == RunState.Running) engine.cancel(run.run)
        releaseArchive()
    }
}
