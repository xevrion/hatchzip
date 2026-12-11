package dev.hatchzip.app

import android.app.Application
import dev.hatchzip.app.engine.Engine
import dev.hatchzip.app.engine.FakeEngine

class HatchZipApp : Application() {
    // The engine bridge replaces this, and calls session::set_state_dir from
    // here before anything else (docs/android.md).
    val engine: Engine by lazy { FakeEngine(AndroidDescriptors, ::freeBytesAt) }

    val grants: Grants by lazy { AndroidGrants(contentResolver) }

    val documents: Documents by lazy { Documents(contentResolver) }
}
