package dev.hatchzip.app.ui

import androidx.lifecycle.ViewModel
import androidx.lifecycle.viewModelScope
import dev.hatchzip.app.ActiveRun
import dev.hatchzip.app.RunController
import dev.hatchzip.app.engine.Progress
import dev.hatchzip.app.engine.RunState
import kotlinx.coroutines.flow.SharingStarted
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.map
import kotlinx.coroutines.flow.stateIn

data class ProgressState(
    val displayName: String,
    val outputDir: String,
    val progress: Progress,
    val pausing: Boolean = false,
    val message: Message? = null,
    /** The archive's size when the run began; 0 when unknown. */
    val archiveBytes: Long = 0,
)

/**
 * Shows a run the [RunController] owns. Leaving the screen leaves the run
 * going: ExtractionService keeps it alive and shows it in its notification.
 */
class ProgressViewModel(
    private val runs: RunController,
    private val run: StartedRun,
) : ViewModel() {
    private val initial = ProgressState(run.displayName, run.outputDir, Progress(RunState.Running, 0, 0, 0, 0, 0), archiveBytes = run.archiveBytes)

    val state: StateFlow<ProgressState> = runs.state
        .map { active -> active?.takeIf { it.run.run == run.run }?.let(::toState) ?: initial }
        .stateIn(viewModelScope, SharingStarted.Eagerly, runs.state.value?.takeIf { it.run.run == run.run }?.let(::toState) ?: initial)

    private fun toState(a: ActiveRun) = ProgressState(a.run.displayName, a.run.outputDir, a.progress, a.pausing, a.message, a.run.archiveBytes)

    fun pause() {
        if (runs.state.value?.run?.run == run.run) runs.pause()
    }
}
