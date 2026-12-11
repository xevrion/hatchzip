package dev.hatchzip.app

import android.app.Application
import dev.hatchzip.app.engine.Engine
import dev.hatchzip.app.ui.OrphanGrants
import java.io.File

class HatchZipApp : Application() {
    // Debug builds run on FakeEngine (src/debug). The engine bridge replaces
    // it, and calls session::set_state_dir from here before anything else
    // (docs/android.md). Until then there is no release build.
    val engine: Engine by lazy { createEngine() }

    val grants: Grants by lazy { AndroidGrants(contentResolver) }

    val documents: Documents by lazy { Documents(contentResolver, grants) }

    val orphanGrants: OrphanGrants by lazy { OrphanGrants(engine, grants) }

    val outputs: OutputFolder by lazy { OutputFolder(outputParent()) { File(it).exists() } }
}
