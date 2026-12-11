package dev.hatchzip.app

import android.content.ContentResolver
import android.content.Intent
import android.net.Uri
import android.os.Environment
import android.os.ParcelFileDescriptor
import android.os.StatFs
import android.provider.OpenableColumns
import dev.hatchzip.app.engine.FakeEngine
import java.io.File

/** The persisted grants, through the content resolver. */
class AndroidGrants(private val resolver: ContentResolver) : Grants {
    override fun release(uri: String) {
        val parsed = Uri.parse(uri)
        resolver.persistedUriPermissions.filter { it.uri == parsed }.forEach { release(it.uri) }
    }

    override fun keepOnly(uris: Set<String>) {
        resolver.persistedUriPermissions.filter { it.uri.toString() !in uris }.forEach { release(it.uri) }
    }

    private fun release(uri: Uri) {
        try {
            resolver.releasePersistableUriPermission(uri, READ_WRITE)
        } catch (_: SecurityException) {
            // Already gone; nothing left to give back.
        }
    }
}

/** Takes the grant on a picked document and opens it for the engine. */
class Documents(private val resolver: ContentResolver) {
    /**
     * Persists read and write access to [uri] and opens it "rw". Throws with a
     * message the person can act on when the provider gives less than that.
     */
    fun open(uri: Uri, takeGrant: Boolean, continuing: Boolean): PickedArchive {
        val name = displayName(uri)
        if (takeGrant) {
            try {
                resolver.takePersistableUriPermission(uri, READ_WRITE)
            } catch (e: SecurityException) {
                throw IllegalStateException("This app can't change that file. Copy the archive to this phone first.", e)
            }
        }
        val pfd = try {
            resolver.openFileDescriptor(uri, "rw")
        } catch (e: Exception) {
            if (takeGrant) releaseQuietly(uri)
            throw IllegalStateException("The archive could not be opened.", e)
        }
        if (pfd == null) {
            if (takeGrant) releaseQuietly(uri)
            throw IllegalStateException("The archive could not be opened.")
        }
        // Nothing can fail after this, so the descriptor always reaches the engine.
        return PickedArchive(pfd.detachFd(), uri.toString(), name, continuing)
    }

    private fun releaseQuietly(uri: Uri) {
        try {
            resolver.releasePersistableUriPermission(uri, READ_WRITE)
        } catch (_: SecurityException) {
            // Never held; nothing to give back.
        }
    }

    private fun displayName(uri: Uri): String =
        resolver.query(uri, arrayOf(OpenableColumns.DISPLAY_NAME), null, null, null)?.use { c ->
            if (c.moveToFirst()) c.getString(0) else null
        } ?: uri.lastPathSegment ?: "archive"
}

/** What the fake engine needs from a raw descriptor, through ParcelFileDescriptor. */
object AndroidDescriptors : FakeEngine.Descriptors {
    override fun size(fd: Int): Long {
        val pfd = ParcelFileDescriptor.adoptFd(fd)
        // statSize is -1 for anything but a regular file.
        return pfd.statSize.also { pfd.detachFd() }
    }

    override fun close(fd: Int) = ParcelFileDescriptor.adoptFd(fd).close()
}

/** Download/HatchZip, from the system rather than a hard-coded /sdcard. */
fun outputParent(): String =
    File(Environment.getExternalStoragePublicDirectory(Environment.DIRECTORY_DOWNLOADS), "HatchZip").path

/** Free space where the output goes; the folder may not exist yet, so the nearest one that does. */
fun freeBytesAt(path: String): Long {
    var dir: File? = File(path)
    while (dir != null && !dir.exists()) dir = dir.parentFile
    return StatFs((dir ?: File("/")).path).availableBytes
}

private const val READ_WRITE = Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_GRANT_WRITE_URI_PERMISSION
