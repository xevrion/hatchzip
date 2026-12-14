package dev.hatchzip.app

import java.io.File

/**
 * Whether an unfinished run is waiting, answered from the files alone so the
 * boot receiver never loads the native engine. The engine keeps one folder
 * per run under `runs/`, with its `record.json` written before anything else
 * and removed only when the run is settled (crates/android/src/bridge.rs).
 * A run is paused while its `journal` is there too: without one it has
 * finished and only waits for the app to settle it, which is nothing to
 * continue.
 */
object PausedRuns {
    const val RECORD = "record.json"
    const val JOURNAL = "journal"

    /** True when [runsDir], the engine's `runs/` folder, holds a run with its record and its journal. */
    fun anyIn(runsDir: File): Boolean =
        runsDir.listFiles()?.any { File(it, RECORD).isFile && File(it, JOURNAL).isFile } == true
}
