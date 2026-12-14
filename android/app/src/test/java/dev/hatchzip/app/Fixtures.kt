package dev.hatchzip.app

import androidx.lifecycle.ViewModel
import androidx.lifecycle.ViewModelProvider
import androidx.lifecycle.ViewModelStore
import dev.hatchzip.app.engine.FakeEngine
import dev.hatchzip.app.ui.OpenFailed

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

    override fun release(uri: String, modes: Int) {
        if (modes != 0) held -= uri
    }

    override fun keepOnly(uris: Set<String>) {
        held.retainAll(uris)
    }

    override fun holds(uri: String): Boolean = uri in held

    override fun count(): Int = held.size
}

/** Opens documents as numbered descriptors; a grant taken is added to [grants]. */
class TestDocumentOpener(private val grants: TestGrants, private val descriptors: TestDescriptors) : DocumentOpener {
    private var nextFd = 100
    val discarded = mutableListOf<PickedArchive>()

    /** Documents that can't be read, as a moved one. */
    val unreadable = mutableSetOf<String>()

    /** Documents that no longer exist, as an archive deleted once emptied. */
    val gone = mutableSetOf<String>()

    override fun hold(uri: String): Held {
        if (uri in unreadable) throw OpenFailed(R.string.open_failed)
        val taken = if (uri !in grants.held) GRANT_READ_WRITE else 0
        grants.held += uri
        return Held(uri, uri.substringAfterLast('/'), persisted = true, grantModesTaken = taken)
    }

    override fun open(uri: String, takeGrant: Boolean, continuing: Boolean): PickedArchive {
        if (uri in unreadable) throw OpenFailed(R.string.open_failed)
        if (uri in gone) throw OpenFailed(R.string.open_failed, java.io.FileNotFoundException(uri))
        val fd = nextFd++
        descriptors.sizes[fd] = 100 * MB
        val taken = if (takeGrant && uri !in grants.held) GRANT_READ_WRITE else 0
        if (takeGrant) grants.held += uri
        return PickedArchive(fd, uri, uri.substringAfterLast('/'), continuing, taken)
    }

    override fun openReadOnly(uri: String): PickedArchive {
        val fd = nextFd++
        descriptors.sizes[fd] = 100 * MB
        return PickedArchive(fd, uri, uri.substringAfterLast('/'), grantModesTaken = 0, sharedReadOnly = true)
    }

    override fun discard(picked: PickedArchive) {
        discarded += picked
        descriptors.close(picked.fd)
        grants.release(picked.uri, picked.grantModesTaken)
    }

    val deleted = mutableListOf<Pair<String, Long>>()

    override fun deleteIfEmptied(uri: String, inode: Long): Deletion {
        deleted += uri to inode
        return Deletion.Deleted(null)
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

/** The password FakeEngine takes for secret.zip in the tests. */
const val SECRET = "hunter2"
