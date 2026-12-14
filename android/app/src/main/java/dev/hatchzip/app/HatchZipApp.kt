package dev.hatchzip.app

import android.app.Application
import android.media.MediaScannerConnection
import dev.hatchzip.app.engine.Engine
import dev.hatchzip.app.ui.AppearanceStore
import dev.hatchzip.app.ui.OrphanGrants
import dev.hatchzip.app.ui.StartedRun
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.MainScope
import java.io.File

class HatchZipApp : Application() {
    // Release builds run the engine through the JNI bridge (src/release),
    // debug builds FakeEngine (src/debug).
    val engine: Engine by lazy { createEngine(this) }

    val grants: Grants by lazy { AndroidGrants(contentResolver) }

    val documents: Documents by lazy { Documents(contentResolver, grants) }

    val orphanGrants: OrphanGrants by lazy { OrphanGrants(engine, grants) }

    val outputs: OutputFolder by lazy { OutputFolder(outputParent()) { File(it).exists() } }

    /** HatchZip Pro: Play Billing in the play build, always owned in the free one (createProStore per flavor). */
    val pro: ProStore by lazy { createProStore(this) }

    val appearance: AppearanceStore by lazy { AppearanceStore(this) }

    /** Lives as long as the process, like the run it watches. */
    private val processScope: CoroutineScope = MainScope()

    val runs: RunController by lazy {
        RunController(
            engine,
            grants,
            Dispatchers.IO,
            processScope,
            deleteEmptied = documents::deleteIfEmptied,
            scan = ::scan,
        ) { ExtractionService.showEnd(this, it) }
    }

    /** Hands paths to the media scanner, so MediaStore matches what is on disk. */
    fun scan(paths: List<String>) {
        if (paths.isNotEmpty()) MediaScannerConnection.scanFile(this, paths.toTypedArray(), null, null)
    }

    /**
     * Hands a run the Check screen just started to the controller and the
     * foreground service. If Android refuses the service (the app went to
     * the background while the run started), the run is paused rather than
     * left going without it.
     */
    fun runStarted(run: StartedRun) {
        runs.adopt(run)
        if (!ExtractionService.start(this)) runs.pause()
    }
}
