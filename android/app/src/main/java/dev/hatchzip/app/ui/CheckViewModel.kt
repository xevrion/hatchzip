package dev.hatchzip.app.ui

import androidx.lifecycle.ViewModel
import androidx.lifecycle.viewModelScope
import dev.hatchzip.app.Grants
import dev.hatchzip.app.PickedArchive
import dev.hatchzip.app.engine.ArchiveHandle
import dev.hatchzip.app.engine.Engine
import dev.hatchzip.app.engine.EngineError
import dev.hatchzip.app.engine.EngineResult
import dev.hatchzip.app.engine.OpenedArchive
import dev.hatchzip.app.engine.RunId
import dev.hatchzip.app.engine.SpacePlan
import kotlinx.coroutines.CoroutineDispatcher
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

sealed interface CheckState {
    data object Loading : CheckState

    data class Ready(val archive: OpenedArchive, val plan: SpacePlan, val starting: Boolean = false) : CheckState

    data class Failed(val name: String, val error: EngineError) : CheckState
}

/** What the Progress screen needs once a run has started. */
data class StartedRun(
    val run: RunId,
    val archive: ArchiveHandle,
    val displayName: String,
    val uri: String,
    val outputDir: String,
)

class CheckViewModel(
    private val engine: Engine,
    private val grants: Grants,
    private val io: CoroutineDispatcher,
    private val picked: PickedArchive,
    private val outputParent: String,
) : ViewModel() {
    private val _state = MutableStateFlow<CheckState>(CheckState.Loading)
    val state: StateFlow<CheckState> = _state.asStateFlow()

    private var handle: ArchiveHandle? = null
    private var started = false

    init {
        viewModelScope.launch {
            _state.value = withContext(io) { openAndPlan() }
        }
    }

    private fun openAndPlan(): CheckState {
        val opened = when (val r = engine.open(picked.fd, picked.uri, picked.displayName)) {
            is EngineResult.Ok -> r.value
            is EngineResult.Err -> return CheckState.Failed(picked.displayName, r.error)
        }
        handle = opened.handle
        return when (val r = engine.plan(opened.handle, outputParent)) {
            is EngineResult.Ok -> CheckState.Ready(opened, r.value)
            is EngineResult.Err -> CheckState.Failed(picked.displayName, r.error)
        }
    }

    fun extract(onStarted: (StartedRun) -> Unit) {
        val ready = _state.value as? CheckState.Ready ?: return
        if (!ready.plan.fits || ready.starting) return
        _state.value = ready.copy(starting = true)
        viewModelScope.launch {
            when (val r = withContext(io) { engine.start(ready.archive.handle, outputParent) }) {
                is EngineResult.Ok -> {
                    started = true
                    onStarted(
                        StartedRun(r.value, ready.archive.handle, ready.archive.displayName, picked.uri, ready.plan.outputDir),
                    )
                }
                is EngineResult.Err -> _state.value = CheckState.Failed(ready.archive.displayName, r.error)
            }
        }
    }

    /**
     * Leaving without extracting closes the archive, and gives back the grant
     * unless an unfinished run still needs it. Once a run started, the
     * Progress screen owns both.
     */
    override fun onCleared() {
        if (started) return
        handle?.let(engine::release)
        if (!picked.continuing) grants.release(picked.uri)
    }
}
