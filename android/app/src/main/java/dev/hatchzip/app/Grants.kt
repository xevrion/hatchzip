package dev.hatchzip.app

/**
 * The persisted SAF grants the app holds. Android keeps at most 512 per app
 * and drops the oldest silently, so the app keeps one per unfinished run and
 * none otherwise.
 */
interface Grants {
    fun release(uri: String)

    /** Releases every grant whose URI is not in [uris]. */
    fun keepOnly(uris: Set<String>)
}

/** An archive the person picked or a run to continue, with its descriptor open read and write. */
data class PickedArchive(
    val fd: Int,
    val uri: String,
    val displayName: String,
    /** True when this continues an unfinished run, whose grant must outlive this screen. */
    val continuing: Boolean = false,
)
