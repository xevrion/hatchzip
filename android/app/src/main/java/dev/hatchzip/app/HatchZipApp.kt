package dev.hatchzip.app

import android.app.Application
import dev.hatchzip.app.engine.Engine
import dev.hatchzip.app.ui.OrphanGrants
import java.io.File

class HatchZipApp : Application() {
    // Release builds run the engine through the JNI bridge (src/release),
    // debug builds FakeEngine (src/debug).
    val engine: Engine by lazy { createEngine(this) }

    val grants: Grants by lazy { AndroidGrants(contentResolver) }

    val documents: Documents by lazy { Documents(contentResolver, grants) }

    val orphanGrants: OrphanGrants by lazy { OrphanGrants(engine, grants) }

    val outputs: OutputFolder by lazy { OutputFolder(outputParent()) { File(it).exists() } }
}
