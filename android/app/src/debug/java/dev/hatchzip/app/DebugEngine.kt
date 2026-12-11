package dev.hatchzip.app

import android.os.ParcelFileDescriptor
import dev.hatchzip.app.engine.Engine
import dev.hatchzip.app.engine.FakeEngine

/**
 * The engine of debug builds until the JNI bridge exists. It lives in
 * src/debug so no release build can ship it.
 */
internal fun createEngine(): Engine = FakeEngine(AndroidDescriptors, ::freeBytesAt)

/** What the fake engine needs from a raw descriptor, through ParcelFileDescriptor. */
object AndroidDescriptors : FakeEngine.Descriptors {
    override fun size(fd: Int): Long {
        val pfd = ParcelFileDescriptor.adoptFd(fd)
        // statSize is -1 for anything but a regular file.
        return pfd.statSize.also { pfd.detachFd() }
    }

    override fun close(fd: Int) = ParcelFileDescriptor.adoptFd(fd).close()
}
