package dev.hatchzip.app

import androidx.annotation.StringRes
import dev.hatchzip.app.ui.OpenFailed

/**
 * Archives other apps hand over through "Open with" (ACTION_VIEW) or the
 * share sheet (ACTION_SEND). Kept free of Android types, string resource
 * ids aside, so the routes are tested on the JVM.
 */
object Incoming {
    const val VIEW = "android.intent.action.VIEW"
    const val SEND = "android.intent.action.SEND"
    const val SEND_MULTIPLE = "android.intent.action.SEND_MULTIPLE"

    /**
     * Android's own providers, whose documents the picker hands out too: a
     * grant on one can be made persistable and writable, so it may be
     * extracted in place like a picked one.
     */
    private val SYSTEM_DOCUMENTS = setOf(
        "com.android.externalstorage.documents",
        "com.android.providers.downloads.documents",
    )

    /** The names taken; the manifest's path patterns match the same. */
    internal val SUFFIXES = listOf(
        ".zip", ".7z", ".rar", ".r00", ".tar",
        ".tar.gz", ".tgz",
        ".tar.bz2", ".tbz2", ".tbz",
        ".tar.xz", ".txz",
        ".tar.zst", ".tzst",
        ".7z.001", ".zip.001", ".z01",
    )

    /**
     * Types Android also gives a compressed tar, so the manifest lists them,
     * but a plain .gz of one file has them too: taken only by the name.
     */
    internal val STREAM_TYPES = setOf(
        "application/gzip",
        "application/x-gzip",
        "application/x-bzip2",
        "application/x-bzip",
        "application/x-xz",
        "application/zstd",
        "application/x-zstd",
    )

    /** Types that name a supported archive on their own; the manifest lists these and [STREAM_TYPES]. */
    internal val TYPES = setOf(
        "application/zip",
        "application/x-zip-compressed",
        "application/x-7z-compressed",
        "application/vnd.rar",
        "application/x-rar-compressed",
        "application/x-rar",
        "application/rar",
        "application/x-tar",
        "application/x-gtar",
        "application/x-compressed-tar",
        "application/x-bzip-compressed-tar",
        "application/x-xz-compressed-tar",
        "application/x-zstd-compressed-tar",
    )

    /**
     * What the document picker offers: every type the manifest lists, so
     * DocumentsUI doesn't grey out a .tar.gz MediaStore calls application/gzip,
     * and octet-stream, which many providers report for any archive. A single
     * compressed file is pickable then too, so a pick is checked by name.
     */
    val PICK_TYPES: Array<String> = (TYPES + STREAM_TYPES + "application/octet-stream").toTypedArray()

    /** The document an intent hands over: VIEW's data, SEND's EXTRA_STREAM. Null for anything else. */
    fun uri(action: String?, data: String?, stream: String?): String? {
        val uri = when (action) {
            VIEW -> data
            SEND -> stream
            else -> null
        }
        // A file:// URI would need a storage permission the app doesn't ask for.
        return uri?.takeIf { it.startsWith("content://") }
    }

    /** The documents a SEND_MULTIPLE hands over that can be taken, each once, in order. */
    fun uris(streams: List<String>): List<String> = streams.filter { it.startsWith("content://") }.distinct()

    /** Why a SEND_MULTIPLE can't be taken at all; null when [uris] takes one, or it hands over nothing. */
    @StringRes
    fun refusal(streams: List<String>): Int? = when {
        streams.isEmpty() || uris(streams).isNotEmpty() -> null
        streams.any { it.startsWith("file://") } -> R.string.share_file_path
        else -> R.string.share_unreadable
    }

    /**
     * Why an intent that hands over something can't be taken, for Home to
     * say; null when [uri] takes it or it hands over nothing.
     */
    @StringRes
    fun refusal(action: String?, data: String?, stream: String?): Int? {
        val given = when (action) {
            VIEW -> data
            SEND -> stream
            else -> null
        } ?: return null
        if (uri(action, data, stream) != null) return null
        return if (given.startsWith("file://")) R.string.share_file_path else R.string.share_unreadable
    }

    /**
     * A zip, 7z, RAR or tar archive by its name, or by its type when the name
     * says nothing. Split archive volumes (`.7z.001`, `.zip.001`, `.z01`,
     * `.part2.rar`, `.r00` and later parts) are taken too: they open the whole
     * set through their folder, as a picked one does.
     */
    fun supported(name: String, type: String?): Boolean {
        val base = name.substringAfterLast('/')
        if (isZeroRarPart(base)) return false
        val lower = base.lowercase()
        if (SUFFIXES.any { lower.endsWith(it) && lower.length > it.length } || isSplitSetPart(base)) return true
        val hasSuffix = lower.contains('.')
        return !hasSuffix && type?.lowercase() in TYPES
    }

    fun isSystemDocument(uri: String): Boolean {
        val rest = uri.removePrefix("content://")
        val authority = rest.substringBefore('/')
        return authority in SYSTEM_DOCUMENTS && rest.substringAfter('/', "").startsWith("document/")
    }

    /**
     * Opens what another app handed over. A document of Android's own
     * providers is opened like a picked one when its grant can be made
     * persistable and writable; anything else, or that failing, is opened
     * read only and extracted with the archive kept. Nothing is copied.
     * Throws with a message the person can act on.
     */
    fun open(uri: String, type: String?, documents: DocumentOpener): PickedArchive {
        val picked = if (isSystemDocument(uri)) {
            try {
                documents.open(uri, takeGrant = true, continuing = false)
            } catch (_: Exception) {
                null
            }
        } else {
            null
        }
        val opened = picked ?: documents.openReadOnly(uri)
        if (!supported(opened.displayName, type)) {
            documents.discard(opened)
            throw OpenFailed(R.string.open_not_archive, args = listOf(opened.displayName))
        }
        return opened
    }
}
