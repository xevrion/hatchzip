package dev.hatchzip.app

import androidx.lifecycle.ViewModel
import androidx.lifecycle.ViewModelProvider
import androidx.lifecycle.ViewModelStore
import dev.hatchzip.app.engine.FakeEngine

/** Descriptors as numbers with sizes; remembers which were closed. */
class TestDescriptors : FakeEngine.Descriptors {
    val sizes = mutableMapOf<Int, Long>()
    val closed = mutableListOf<Int>()

    override fun size(fd: Int): Long = sizes.getValue(fd)

    override fun close(fd: Int) {
        closed += fd
    }
}

class TestGrants(vararg held: String) : Grants {
    val held = held.toMutableSet()

    override fun release(uri: String) {
        held -= uri
    }

    override fun keepOnly(uris: Set<String>) {
        held.retainAll(uris)
    }
}

var created = 0

/**
 * Creates a view model inside this store, so clearing the store runs its
 * onCleared. Each gets its own key: a test may hold two of one class.
 */
inline fun <reified T : ViewModel> ViewModelStore.create(crossinline make: () -> T): T =
    ViewModelProvider(
        this,
        object : ViewModelProvider.Factory {
            @Suppress("UNCHECKED_CAST")
            override fun <V : ViewModel> create(modelClass: Class<V>): V = make() as V
        },
    )["vm-${created++}", T::class.java]

const val MB = 1_000_000L
const val GB = 1_000 * MB
const val PARENT = "/storage/emulated/0/Download/HatchZip"
