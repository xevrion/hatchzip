package dev.hatchzip.app

/** The grant modes, equal to Intent.FLAG_GRANT_READ_URI_PERMISSION and _WRITE_. */
const val GRANT_READ = 1
const val GRANT_WRITE = 2
const val GRANT_READ_WRITE = GRANT_READ or GRANT_WRITE

/**
 * The persisted SAF grants the app holds. Android keeps at most 512 per app
 * and drops the oldest silently, so the app keeps one per unfinished run and
 * none otherwise.
 */
interface Grants {
    /** Gives back [modes] of the grant on [uri]; all of it unless told otherwise. */
    fun release(uri: String, modes: Int = GRANT_READ_WRITE)

    /** Releases every grant whose URI is not in [uris]. */
    fun keepOnly(uris: Set<String>)
}

/**
 * An archive the person picked or a run to continue, with its descriptor
 * open read and write; or one another app shared, open read only.
 */
data class PickedArchive(
    val fd: Int,
    val uri: String,
    val displayName: String,
    /** True when this continues an unfinished run, whose grant must outlive this screen. */
    val continuing: Boolean = false,
    /**
     * The grant modes this pick added. Only these are given back when the
     * person leaves without a run: a mode held before the pick (an unfinished
     * run's grant) belongs to whoever took it.
     */
    val grantModesTaken: Int = if (continuing) 0 else GRANT_READ_WRITE,
    /** The document is on the phone's own shared storage, where it is extracted in place. */
    val onPrimaryStorage: Boolean = false,
    /**
     * Another app shared it read only, so it can only be extracted kept,
     * which the Check screen says.
     */
    val sharedReadOnly: Boolean = false,
)

/** Opens a document for the engine, and undoes that if nobody takes the result. */
interface DocumentOpener {
    /**
     * Takes the grant on [uri] when [takeGrant] and opens it "rw". Throws
     * with a message the person can act on when the provider gives less.
     */
    fun open(uri: String, takeGrant: Boolean, continuing: Boolean): PickedArchive

    /**
     * Opens [uri], which another app shared, "r" with no grant taken: it is
     * extracted with the archive kept ([PickedArchive.sharedReadOnly]).
     */
    fun openReadOnly(uri: String): PickedArchive

    /** Closes [picked]'s descriptor and gives back the grant modes the pick took. */
    fun discard(picked: PickedArchive)

    /**
     * Deletes the document at [uri], an archive a run emptied, but only while
     * it is still that file: file number [inode], and empty. A document
     * replaced at the same URI (deleted and downloaded again) is left alone.
     */
    fun deleteIfEmptied(uri: String, inode: Long): Deletion
}

/** What [DocumentOpener.deleteIfEmptied] did. */
sealed interface Deletion {
    /** Deleted, or gone already. [path] is where it was, for the media scanner, when known. */
    data class Deleted(val path: String?) : Deletion

    /** The document is another file now, or not empty: left alone. */
    data object NotTheArchive : Deletion

    data object Failed : Deletion
}
