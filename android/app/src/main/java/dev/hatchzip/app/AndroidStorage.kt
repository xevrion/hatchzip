package dev.hatchzip.app

import android.content.ContentResolver
import android.net.Uri
import android.os.Environment
import android.os.ParcelFileDescriptor
import android.os.StatFs
import android.provider.DocumentsContract
import android.provider.OpenableColumns
import android.system.ErrnoException
import android.system.Os
import dev.hatchzip.app.ui.OpenFailed
import dev.hatchzip.app.engine.SetPart
import java.io.FileNotFoundException
import java.io.File

/** The persisted grants, through the content resolver. */
class AndroidGrants(private val resolver: ContentResolver) : Grants {
    override fun release(uri: String, modes: Int) {
        val parsed = Uri.parse(uri)
        resolver.persistedUriPermissions.filter { it.uri == parsed }.forEach { release(it.uri, modes) }
    }

    override fun holds(uri: String): Boolean {
        val parsed = Uri.parse(uri)
        return resolver.persistedUriPermissions.any { it.uri == parsed && it.isReadPermission && it.isWritePermission }
    }

    override fun count(): Int = resolver.persistedUriPermissions.size

    override fun keepOnly(uris: Set<String>) {
        resolver.persistedUriPermissions.filter { it.uri.toString() !in uris }.forEach { release(it.uri, GRANT_READ_WRITE) }
    }

    private fun release(uri: Uri, modes: Int) {
        try {
            resolver.releasePersistableUriPermission(uri, modes)
        } catch (_: SecurityException) {
            // Already gone; nothing left to give back.
        }
    }
}

/** Takes the grant on a picked document and opens it for the engine. */
class Documents(private val resolver: ContentResolver, private val grants: Grants) : DocumentOpener {
    override fun open(uri: String, takeGrant: Boolean, continuing: Boolean): PickedArchive {
        val parsed = Uri.parse(uri)
        val name = displayName(parsed)
        // Picking the archive of an unfinished run again finds its grant
        // already held; a failure here must not take that away from the run.
        val taken = if (takeGrant) GRANT_READ_WRITE and heldModes(parsed).inv() else 0
        if (takeGrant) {
            try {
                resolver.takePersistableUriPermission(parsed, GRANT_READ_WRITE)
            } catch (e: SecurityException) {
                throw OpenFailed(R.string.open_read_only, e)
            }
        }
        val pfd = try {
            resolver.openFileDescriptor(parsed, "rw")
        } catch (e: Exception) {
            if (taken != 0) grants.release(uri, taken)
            throw OpenFailed(R.string.open_failed, e)
        }
        if (pfd == null) {
            if (taken != 0) grants.release(uri, taken)
            throw OpenFailed(R.string.open_failed)
        }
        // Nothing can fail after this, so the descriptor always reaches its owner.
        val fd = pfd.detachFd()
        return PickedArchive(fd, uri, name, continuing, taken, onPrimaryStorage(fd), sharedPath = sharedPath(fd))
    }

    /**
     * Deletes the document at [uri] if it is still the emptied archive. No
     * API deletes a document through a descriptor: the provider finds the
     * file by the URI again inside deleteDocument. So the check is the last
     * thing before the delete, on a descriptor held across it, and what is
     * left is the time from that fstat to the provider's unlink. Inside it,
     * only another file moved onto the archive's very name in that instant
     * would be deleted in its place. A new file can't pass the check by
     * taking the archive's number: the engine holds the archive open until
     * the run is finished, and this descriptor holds it too.
     */
    override fun deleteIfEmptied(uri: String, inode: Long): Deletion {
        val parsed = Uri.parse(uri)
        val pfd = try {
            resolver.openFileDescriptor(parsed, "r") ?: return Deletion.Deleted(null)
        } catch (_: FileNotFoundException) {
            return Deletion.Deleted(null)
        } catch (_: Exception) {
            return Deletion.Failed
        }
        pfd.use {
            val path = sharedPath(pfd.fd)
            return try {
                val st = Os.fstat(pfd.fileDescriptor)
                if (st.st_ino != inode || st.st_size != 0L) return Deletion.NotTheArchive
                val deleted = try {
                    DocumentsContract.deleteDocument(resolver, parsed)
                } catch (_: IllegalArgumentException) {
                    // Not a document URI (a MediaStore one, as the emulator
                    // test hands over): the content resolver deletes those.
                    resolver.delete(parsed, null, null) > 0
                }
                if (deleted) Deletion.Deleted(path) else Deletion.Failed
            } catch (_: FileNotFoundException) {
                Deletion.Deleted(path)
            } catch (_: Exception) {
                Deletion.Failed
            }
        }
    }

    override fun discard(picked: PickedArchive) {
        ParcelFileDescriptor.adoptFd(picked.fd).close()
        picked.set?.later?.filter { it.fd >= 0 }?.forEach { ParcelFileDescriptor.adoptFd(it.fd).close() }
        if (picked.grantModesTaken != 0) grants.release(picked.grantUri, picked.grantModesTaken)
    }

    override fun listFolder(treeUri: String, takeGrant: Boolean): Folder {
        val tree = Uri.parse(treeUri)
        val taken = if (takeGrant) GRANT_READ_WRITE and heldModes(tree).inv() else 0
        if (takeGrant) {
            try {
                resolver.takePersistableUriPermission(tree, GRANT_READ_WRITE)
            } catch (e: SecurityException) {
                throw OpenFailed(R.string.open_read_only, e)
            }
        }
        val children = DocumentsContract.buildChildDocumentsUriUsingTree(tree, DocumentsContract.getTreeDocumentId(tree))
        val files = mutableMapOf<String, String>()
        try {
            resolver.query(
                children,
                arrayOf(DocumentsContract.Document.COLUMN_DOCUMENT_ID, DocumentsContract.Document.COLUMN_DISPLAY_NAME),
                null,
                null,
                null,
            )?.use { c ->
                while (c.moveToNext()) {
                    files[c.getString(1)] = DocumentsContract.buildDocumentUriUsingTree(tree, c.getString(0)).toString()
                }
            }
        } catch (e: Exception) {
            if (taken != 0) grants.release(treeUri, taken)
            throw OpenFailed(R.string.open_failed, e)
        }
        return Folder(files, taken)
    }

    override fun takeFolder(treeUri: String): ChosenFolder? {
        val tree = Uri.parse(treeUri)
        val taken = GRANT_READ_WRITE and heldModes(tree).inv()
        try {
            resolver.takePersistableUriPermission(tree, GRANT_READ_WRITE)
        } catch (_: SecurityException) {
            return null
        }
        val id = DocumentsContract.getTreeDocumentId(tree)
        val path = treeFolderPath(tree.authority, id, Environment.getExternalStorageDirectory().path)
        // The engine writes by path, which scoped storage allows in some
        // folders and not others; trying is the only way to know.
        if (path == null || !createsFiles(File(path))) {
            if (taken != 0) grants.release(treeUri, taken)
            return null
        }
        return ChosenFolder(treeUri, path, taken, primary = isPrimaryTree(id))
    }

    private fun createsFiles(dir: File): Boolean = try {
        val probe = File(dir, ".hatchzip-probe-${System.nanoTime()}")
        probe.createNewFile().also { probe.delete() }
    } catch (_: Exception) {
        false
    }

    override fun openSet(
        treeUri: String,
        parts: List<Pair<String, String?>>,
        grantModesTaken: Int,
        continuing: Boolean,
    ): PickedArchive {
        val opened = mutableListOf<Int>()
        try {
            val fds = parts.map { (name, uri) ->
                if (uri == null) return@map -1
                val pfd = try {
                    resolver.openFileDescriptor(Uri.parse(uri), "rw")
                } catch (e: FileNotFoundException) {
                    null
                } catch (e: Exception) {
                    throw OpenFailed(R.string.open_failed, IllegalStateException("$name could not be opened.", e))
                }
                pfd?.detachFd()?.also { opened += it } ?: -1
            }
            val (firstName, firstUri) = parts.first()
            if (fds.first() < 0 || firstUri == null) {
                throw OpenFailed(R.string.error_missing_part, args = listOf(firstName))
            }
            val later = parts.drop(1).zip(fds.drop(1)) { (name, uri), fd -> SetPart(fd, uri ?: "", name) }
            return PickedArchive(
                fds.first(),
                firstUri,
                firstName,
                continuing,
                grantModesTaken,
                onPrimaryStorage(fds.first()),
                set = PickedSet(treeUri, later),
            )
        } catch (e: Exception) {
            opened.forEach { ParcelFileDescriptor.adoptFd(it).close() }
            if (grantModesTaken != 0) grants.release(treeUri, grantModesTaken)
            throw e
        }
    }

    override fun openReadOnly(uri: String): PickedArchive {
        val parsed = Uri.parse(uri)
        val name = displayName(parsed)
        val pfd = try {
            resolver.openFileDescriptor(parsed, "r")
        } catch (e: Exception) {
            throw OpenFailed(R.string.open_failed, e)
        } ?: throw OpenFailed(R.string.open_failed)
        return PickedArchive(pfd.detachFd(), uri, name, grantModesTaken = 0, sharedReadOnly = true)
    }

    override fun hold(uri: String): Held {
        val parsed = Uri.parse(uri)
        val name = try {
            displayName(parsed)
        } catch (e: Exception) {
            throw OpenFailed(R.string.open_failed, e)
        }
        val taken = GRANT_READ_WRITE and heldModes(parsed).inv()
        val persisted = try {
            resolver.takePersistableUriPermission(parsed, GRANT_READ_WRITE)
            true
        } catch (_: SecurityException) {
            // Shared by an app that gives no persistable grant: opened read
            // only while this process has the one-time grant.
            false
        }
        return Held(uri, name, persisted, if (persisted) taken else 0)
    }

    private fun heldModes(uri: Uri): Int =
        resolver.persistedUriPermissions.filter { it.uri == uri }.fold(0) { modes, p ->
            modes or (if (p.isReadPermission) GRANT_READ else 0) or (if (p.isWritePermission) GRANT_WRITE else 0)
        }

    private fun displayName(uri: Uri): String =
        resolver.query(uri, arrayOf(OpenableColumns.DISPLAY_NAME), null, null, null)?.use { c ->
            if (c.moveToFirst()) c.getString(0) else null
        } ?: uri.lastPathSegment ?: "archive"
}

/**
 * Whether the file behind [fd] is on the phone's own shared storage, the
 * primary StorageVolume, whatever provider handed it over. The descriptor's
 * path says so: shared storage is `emulated` under each mount Android serves
 * it from, and `/data/media` below them. An SD card is never there. A path
 * that can't be read says no, so the run keeps the archive.
 */
fun onPrimaryStorage(fd: Int): Boolean {
    val path = try {
        Os.readlink("/proc/self/fd/$fd")
    } catch (_: ErrnoException) {
        return false
    }
    return PRIMARY.containsMatchIn(path)
}

/**
 * The path other apps know the file behind [fd] by, under /storage/emulated,
 * for the media scanner; null when it is not on shared storage.
 */
fun sharedPath(fd: Int): String? {
    val path = try {
        Os.readlink("/proc/self/fd/$fd")
    } catch (_: ErrnoException) {
        return null
    }
    val m = PRIMARY.find(path) ?: return null
    val user = Regex("""/emulated/(\d+)/""").find(m.value)?.groupValues?.get(1)
        ?: Regex("""^/data/media/(\d+)/""").find(m.value)?.groupValues?.get(1)
        ?: return null
    return "/storage/emulated/$user/" + path.substring(m.range.last + 1)
}

private val PRIMARY = Regex("""^(/storage/emulated/\d+/|/mnt/(user|pass_through|installer|androidwritable)/\d+/emulated/\d+/|/data/media/\d+/)""")

/** Download/HatchZip, from the system rather than a hard-coded /sdcard. */
fun outputParent(): String =
    File(Environment.getExternalStoragePublicDirectory(Environment.DIRECTORY_DOWNLOADS), "HatchZip").path

/** Free space where the output goes; the folder may not exist yet, so the nearest one that does. */
fun freeBytesAt(path: String): Long {
    var dir: File? = File(path)
    while (dir != null && !dir.exists()) dir = dir.parentFile
    return StatFs((dir ?: File("/")).path).availableBytes
}
