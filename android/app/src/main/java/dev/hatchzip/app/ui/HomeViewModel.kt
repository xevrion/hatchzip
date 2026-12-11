package dev.hatchzip.app.ui

import androidx.lifecycle.ViewModel
import androidx.lifecycle.viewModelScope
import dev.hatchzip.app.Grants
import dev.hatchzip.app.engine.Engine
import dev.hatchzip.app.engine.EngineResult
import dev.hatchzip.app.engine.UnfinishedRun
import kotlinx.coroutines.CoroutineDispatcher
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
)

class HomeViewModel(
    private val engine: Engine,
    private val grants: Grants,
    private val io: CoroutineDispatcher,
) : ViewModel() {
    private val _state = MutableStateFlow(HomeState())
    val state: StateFlow<HomeState> = _state.asStateFlow()

    init {
        refresh()
    }

    /**
     * Lists the unfinished runs and releases every grant no run names, so a
     * grant left behind by a crash never counts against Android's 512.
     */
    fun refresh() {
        viewModelScope.launch {
            val runs = withContext(io) {
                engine.listRuns().also { runs -> grants.keepOnly(runs.map { it.documentUri }.toSet()) }
            }
            _state.update { it.copy(loading = false, runs = runs) }
        }
    }

    fun restore(run: UnfinishedRun) {
        viewModelScope.launch {
            val result = withContext(io) { engine.restore(run.run) }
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

    fun showMessage(message: String) = _state.update { it.copy(message = message) }

    fun messageShown() = _state.update { it.copy(message = null) }
}
