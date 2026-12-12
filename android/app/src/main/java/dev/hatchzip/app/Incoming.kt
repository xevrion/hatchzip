package dev.hatchzip.app

/**
 * Archives other apps hand over through "Open with" (ACTION_VIEW) or the
 * share sheet (ACTION_SEND). Kept free of Android types so the routes are
 * tested on the JVM.
 */
object Incoming {
    const val VIEW = "android.intent.action.VIEW"
    const val SEND = "android.intent.action.SEND"

    /** Shown on the Check screen for an archive another app only lets HatchZip read. */
    const val KEPT_REASON = "The app that shared this archive only lets HatchZip read it, so the archive is kept."

    /**
     * Android's own providers, whose documents the picker hands out too: a
     * grant on one can be made persistable and writable, so it may be
     * extracted in place like a picked one.
     */
    private val SYSTEM_DOCUMENTS = setOf(
        "com.android.externalstorage.documents",
        "com.android.providers.downloads.documents",
    )

    private val SUFFIXES = listOf(
        ".zip", ".7z", ".tar",
        ".tar.gz", ".tgz",
        ".tar.bz2", ".tbz2", ".tbz",
        ".tar.xz", ".txz",
        ".tar.zst", ".tzst",
    )

    /** Types that name a supported archive on their own; the manifest lists the same. */
    private val TYPES = setOf(
        "application/zip",
        "application/x-zip-compressed",
        "application/x-7z-compressed",
        "application/x-tar",
        "application/x-gtar",
        "application/x-compressed-tar",
        "application/x-bzip-compressed-tar",
        "application/x-xz-compressed-tar",
        "application/x-zstd-compressed-tar",
    )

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

    /**
     * Why an intent that hands over something can't be taken, for Home to
     * say; null when [uri] takes it or it hands over nothing.
     */
    fun refusal(action: String?, data: String?, stream: String?): String? {
        val given = when (action) {
            VIEW -> data
            SEND -> stream
            else -> null
        } ?: return null
        if (uri(action, data, stream) != null) return null
        return if (given.startsWith("file://")) {
            "That app handed over a file path, which HatchZip can't open without a storage permission. " +
                "Use Pick an archive instead."
        } else {
            "HatchZip can't open what that app handed over."
        }
    }

    /** A zip, 7z or tar archive by its name, or by its type when the name says nothing. */
    fun supported(name: String, type: String?): Boolean {
        val lower = name.lowercase()
        if (SUFFIXES.any { lower.endsWith(it) }) return true
        val hasSuffix = lower.substringAfterLast('/').contains('.')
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
            throw IllegalStateException(
                "HatchZip can't open ${opened.displayName}. It extracts zip, 7z and tar archives, " +
                    "including .tar.gz, .tar.bz2, .tar.xz and .tar.zst.",
            )
        }
        return opened
    }
}
