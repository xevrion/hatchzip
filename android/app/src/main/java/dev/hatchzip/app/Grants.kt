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

    /** Whether the app still holds a persisted grant on [uri]; the person can revoke one in Settings. */
    fun holds(uri: String): Boolean = true

    /** How many persisted grants the app holds, against Android's cap of 512. */
    fun count(): Int = 0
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
    /** For a run being continued, the grant on the output folder it began with, if one was chosen. */
    val outputTreeUri: String? = null,
) {
    /** The persisted grant this pick holds: the folder's for a split set. */
    val grantUri: String get() = set?.treeUri ?: uri

    /** Every persisted grant this pick holds: [grantUri], and a continued run's output folder. */
    val grantUris: List<String> get() = listOfNotNull(grantUri, outputTreeUri)
}

/**
 * An output folder the person chose with ACTION_OPEN_DOCUMENT_TREE: the
 * grant on [treeUri], which the run holds until it ends, and the [path] the
 * engine writes to. [grantModesTaken] are the modes this choice took, given
 * back if no run takes the folder.
 */
data class ChosenFolder(
    val treeUri: String,
    val path: String,
    val grantModesTaken: Int,
    /** On the phone's own storage, not an SD card or USB drive ([isPrimaryTree]). */
    val primary: Boolean = true,
)

/** Whether a tree document ID of the phone's storage provider is on its own storage (`primary:`). */
fun isPrimaryTree(treeDocumentId: String): Boolean = treeDocumentId.startsWith("primary:")

/**
 * The path of the folder a tree grant names, for the engine, which writes
 * by path: only folders of the phone's own storage provider have one,
 * `/storage/emulated/0/...` ([primaryRoot]) for the phone's storage and
 * `/storage/<volume>/...` for an SD card or USB drive. Null for any other
 * provider (a cloud drive), which has no path to write to.
 */
fun treeFolderPath(authority: String?, treeDocumentId: String, primaryRoot: String): String? {
    if (authority != EXTERNAL_STORAGE) return null
    val volume = treeDocumentId.substringBefore(':', "")
    val rel = treeDocumentId.substringAfter(':', "").trim('/')
    if (volume.isEmpty() || '/' in volume || volume == "." || volume == "..") return null
    if (rel.split('/').any { it == "." || it == ".." }) return null
    val root = if (volume == "primary") primaryRoot.trimEnd('/') else "/storage/$volume"
    return if (rel.isEmpty()) root else "$root/$rel"
}

private const val EXTERNAL_STORAGE = "com.android.externalstorage.documents"

data class PickedSet(val treeUri: String, val later: List<SetPart>)

/**
 * Gives back the grant on [uri], a run's that has ended, unless a run the
 * engine still records holds it too: two split sets in one folder share
 * that folder's grant.
 */
fun Grants.releaseUnlessARunHolds(uri: String, engine: Engine) {
    if (!GrantsInUse.holds(uri) && engine.listRuns().none { uri in it.grantUris }) release(uri)
}

/** [releaseUnlessARunHolds] for every grant a run that ended held. */
fun Grants.releaseUnlessARunHolds(uris: List<String>, engine: Engine) = uris.forEach { releaseUnlessARunHolds(it, engine) }

/**
 * Gives back the modes [chosen] took on an output folder no run took, or
 * none if a run or a screen still uses that folder.
 */
fun Grants.releaseChosen(chosen: ChosenFolder, engine: Engine) {
    if (chosen.grantModesTaken == 0 || GrantsInUse.holds(chosen.treeUri)) return
    if (engine.listRuns().any { chosen.treeUri in it.grantUris }) return
    release(chosen.treeUri, chosen.grantModesTaken)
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
 */
fun folderThePickerRefuses(path: String?): Boolean {
    val dir = path?.substringBeforeLast('/', "") ?: return false
    val m = Regex("""^/storage/emulated/\d+(/.*)?$""").matchEntire(dir) ?: return false
    val rel = m.groupValues[1].trimStart('/')
    return rel.isEmpty() ||
        rel.equals("Download", ignoreCase = true) ||
        Regex("""^Android/(data|obb)(/.*)?$""", RegexOption.IGNORE_CASE).matches(rel)
}

/** Opens [picked] in the engine, as one file or as a split set. */
fun Engine.openPicked(picked: PickedArchive): EngineResult<OpenedArchive> = when (val set = picked.set) {
    null -> open(picked.fd, picked.uri, picked.displayName, picked.onPrimaryStorage)
    else -> openSet(listOf(SetPart(picked.fd, picked.uri, picked.displayName)) + set.later, set.treeUri, picked.onPrimaryStorage)
}

/**
 * Whether the picked document's name says it is one volume of a split set
 * (`game.7z.001`, `game.zip.002`, `game.z01`, `game.part1.rar`, `game.r00`),
 * whose volumes are opened through one grant on their folder. Only by name,
 * as the engine finds the volumes. A `.zip` is opened as a whole archive, so
 * the split ZIP it ends is picked by one of its `.z01`, `.z02` volumes; a
 * plain `.rar` likewise, so a set named `.rar`, `.r00`, ... is picked by its
 * `.r00` or a later volume.
 */
fun isSplitSetPart(displayName: String): Boolean {
    val base = displayName.substringAfterLast('/')
    return NUMBERED_PART.matches(base) || ZIP_SEGMENT.matches(base) ||
        RAR_PART.matches(base) || isOldRarVolume(base)
}

/**
 * `game.r00` to `game.r99`, the volumes after `game.rar` in RAR's old naming.
 * A set of more than 101 volumes goes on in `.s00` and beyond, names other
 * files have too (`setup.x64`), so those are not taken by name.
 */
fun isOldRarVolume(displayName: String): Boolean =
    OLD_RAR_VOLUME.matches(displayName.substringAfterLast('/'))

/**
 * `game.part0.rar`, `game.part00.rar`: RAR parts start at 1, so a zero part
 * is not a valid archive even though its name ends in `.rar`.
 */
fun isZeroRarPart(displayName: String): Boolean =
    ZERO_RAR_PART.matches(displayName.substringAfterLast('/'))

private val NUMBERED_PART = Regex("""[^/]*[^./][^/]*\.[^./]+\.(?!0+$)\d{3,}""")
private val RAR_PART = Regex("""[^/]*[^./][^/]*\.part0*[1-9]\d*\.rar""", RegexOption.IGNORE_CASE)
private val ZERO_RAR_PART = Regex(""".*\.part0+\.rar""", RegexOption.IGNORE_CASE)
private val OLD_RAR_VOLUME = Regex("""[^/]*[^./][^/]*\.[rR]\d\d""")
// `.z01` to `.z99`, then `.z100` with no padding, as the core reads them.
private val ZIP_SEGMENT = Regex("""[^/]*[^./][^/]*\.[zZ](0[1-9]|[1-9]\d+)""")

/**
 * Whether [displayName] is named like a split ZIP segment that no tool
 * writes (`.z00`, `.z001`). Split ZIP segments are `.z01`, `.z02`, ...,
 * then `.z100` with no padding, and the set ends with its `.zip`.
 */
fun isMisnamedSplitZipPart(displayName: String): Boolean {
    val base = displayName.substringAfterLast('/')
    return BAD_ZIP_SEGMENT.matches(base) && !ZIP_SEGMENT.matches(base)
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
     * Takes the grant on the folder [treeUri] names for the output, and
     * checks the app can create files in it by path. Null, with any grant
     * it took given back, when the folder has no path or refuses files.
     */
    fun takeFolder(treeUri: String): ChosenFolder? = null

    /**
     * For a queue: takes a persisted grant on [uri] when the provider gives
     * one, without opening it, and reads its name. Throws with a message the
     * person can act on when the document can't be read at all.
     */
    fun hold(uri: String): Held = error("queues are not supported here")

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

/** A document a queue holds: [persisted] when a persisted grant is held, [grantModesTaken] the modes [DocumentOpener.hold] took. */
data class Held(val uri: String, val displayName: String, val persisted: Boolean, val grantModesTaken: Int)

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
