package dev.hatchzip.app

import dev.hatchzip.app.engine.Engine
import dev.hatchzip.app.engine.EngineResult
import dev.hatchzip.app.engine.OpenedArchive
import dev.hatchzip.app.engine.SetPart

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
    /**
     * For a split set: the folder grant its volumes were found through, and
     * the volumes after the first. [uri], [fd] and [displayName] are the
     * first volume's, and [grantModesTaken] the modes taken on the folder.
     */
    val set: PickedSet? = null,
    /** Where the document is under /storage/emulated, when it is on shared storage ([sharedPath]). */
    val sharedPath: String? = null,
) {
    /** The persisted grant this pick holds: the folder's for a split set. */
    val grantUri: String get() = set?.treeUri ?: uri
}

data class PickedSet(val treeUri: String, val later: List<SetPart>)

/**
 * Gives back the grant on [uri], a run's that has ended, unless a run the
 * engine still records holds it too: two split sets in one folder share
 * that folder's grant.
 */
fun Grants.releaseUnlessARunHolds(uri: String, engine: Engine) {
    if (!GrantsInUse.holds(uri) && engine.listRuns().none { it.grantUri == uri }) release(uri)
}

/**
 * Grants in use where the engine's list of runs can't see them: a pick
 * waiting for or on the Check screen, and the run the app is watching.
 * Counted, since one folder can hold two sets.
 */
object GrantsInUse {
    private val counts = mutableMapOf<String, Int>()

    @Synchronized fun hold(uri: String) {
        counts[uri] = (counts[uri] ?: 0) + 1
    }

    @Synchronized fun letGo(uri: String) {
        val n = (counts[uri] ?: return) - 1
        if (n > 0) counts[uri] = n else counts.remove(uri)
    }

    @Synchronized fun holds(uri: String): Boolean = uri in counts

    /** For tests, which share the process. */
    @Synchronized internal fun clear() = counts.clear()
}

/**
 * Where the folder picker can't go: on Android 11 and later it grants
 * neither the root of a storage volume nor its `Download` folder, nor
 * `Android/data` and `Android/obb`. [path] is the picked document's
 * (see [sharedPath]); null when it is not known, and the picker is tried.
 * Gives the refused folder's name as the person knows it.
 */
fun folderThePickerRefuses(path: String?): String? {
    val dir = path?.substringBeforeLast('/', "") ?: return null
    val m = Regex("""^/storage/emulated/\d+(/.*)?$""").matchEntire(dir) ?: return null
    val rel = m.groupValues[1].trimStart('/')
    return when {
        rel.isEmpty() -> "the phone's storage"
        rel.equals("Download", ignoreCase = true) -> rel
        Regex("""^Android/(data|obb)(/.*)?$""", RegexOption.IGNORE_CASE).matches(rel) -> rel
        else -> null
    }
}

/** Opens [picked] in the engine, as one file or as a split set. */
fun Engine.openPicked(picked: PickedArchive): EngineResult<OpenedArchive> = when (val set = picked.set) {
    null -> open(picked.fd, picked.uri, picked.displayName, picked.onPrimaryStorage)
    else -> openSet(listOf(SetPart(picked.fd, picked.uri, picked.displayName)) + set.later, set.treeUri, picked.onPrimaryStorage)
}

/**
 * Whether the picked document's name says it is one volume of a split set
 * (`game.7z.001`, `game.zip.002`, `game.z01`), whose volumes are opened
 * through one grant on their folder. Only by name, as the engine finds the
 * volumes. A `.zip` is opened as a whole archive, so the split ZIP it ends
 * is picked by one of its `.z01`, `.z02` volumes. RAR volumes are not
 * extracted.
 */
fun isSplitSetPart(displayName: String): Boolean =
    NUMBERED_PART.matches(displayName) || ZIP_SEGMENT.matches(displayName)

private val NUMBERED_PART = Regex("""[^/]*[^./][^/]*\.[^./]+\.\d{3,}""")
// `.z01` to `.z99`, then `.z100` with no padding, as the core reads them.
private val ZIP_SEGMENT = Regex("""[^/]*[^./][^/]*\.[zZ](0[1-9]|[1-9]\d+)""")

/**
 * Why [displayName] is named like a split ZIP segment that no tool writes
 * (`.z00`, `.z001`), or null. Split ZIP segments are `.z01`, `.z02`, ...,
 * then `.z100` with no padding, and the set ends with its `.zip`.
 */
fun splitNameProblem(displayName: String): String? =
    if (BAD_ZIP_SEGMENT.matches(displayName) && !ZIP_SEGMENT.matches(displayName)) {
        "$displayName is not named like a part of a split ZIP, whose parts are .z01, .z02 and so on, " +
            "ending with a .zip. Rename the parts that way and pick one again. Nothing was modified."
    } else {
        null
    }

private val BAD_ZIP_SEGMENT = Regex("""[^/]*[^./][^/]*\.[zZ]0\d*""")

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

    /**
     * Takes the grant on the folder [treeUri] names when [takeGrant], and
     * lists its files. Throws with a message the person can act on.
     */
    fun listFolder(treeUri: String, takeGrant: Boolean): Folder =
        error("split archives are not supported here")

    /**
     * Opens the volumes of a split set "rw", first to last: [parts] maps each
     * name to its document URI, null for one not in the folder, which gets
     * fd -1 (the engine accepts that only for a volume the run emptied). The
     * first must be there. [grantModesTaken] are the folder grant's modes
     * this pick took, given back by [discard].
     */
    fun openSet(
        treeUri: String,
        parts: List<Pair<String, String?>>,
        grantModesTaken: Int,
        continuing: Boolean,
    ): PickedArchive = error("split archives are not supported here")
}

/** A folder's files by display name, with their document URIs, and the grant modes listing it took. */
data class Folder(val files: Map<String, String>, val grantModesTaken: Int)

/** What [DocumentOpener.deleteIfEmptied] did. */
sealed interface Deletion {
    /** Deleted, or gone already. [path] is where it was, for the media scanner, when known. */
    data class Deleted(val path: String?) : Deletion

    /** The document is another file now, or not empty: left alone. */
    data object NotTheArchive : Deletion

    data object Failed : Deletion
}
