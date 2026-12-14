package dev.hatchzip.app

import dev.hatchzip.app.engine.UnfinishedRun

/**
 * Where an archive extracts to: `Download/HatchZip/<archive name>/`, or
 * `<archive name>/` inside a folder the person chose (docs/android.md,
 * "Output folder").
 *
 * An unfinished run of the same document keeps the folder it started in. Any
 * other folder already there gets a number, `photos (2)`, so a new
 * extraction never mixes its files into one it did not make.
 *
 * [exists] is a hint, not the last word: through scoped storage the app does
 * not see files other apps made in Download, so a file named like the folder
 * can be missed here. The engine checks the folder it is given before the
 * archive is touched (the bridge, like session::retarget on the desktop).
 */
class OutputFolder(private val parent: String, private val exists: (String) -> Boolean) {
    /**
     * The folder for [displayName] inside [inside], `Download/HatchZip`
     * unless the person chose another ([ChosenFolder.path]).
     */
    fun choose(documentUri: String, displayName: String, runs: List<UnfinishedRun>, inside: String = parent): String {
        runs.firstOrNull { it.documentUri == documentUri }?.let { return it.outputDir }
        val base = folderName(displayName)
        // Shared storage may be case-insensitive (Samsung's is), so a run's
        // folder is matched without case too.
        val claimed = runs.map { it.outputDir.lowercase() }.toSet()
        val dir = inside.trimEnd('/')
        return sequenceOf("$dir/$base")
            .plus(generateSequence(2) { it + 1 }.map { "$dir/$base ($it)" })
            .first { !exists(it) && it.lowercase() !in claimed }
    }

    companion object {
        // The same suffixes as session::default_output, longest first where one ends another.
        private val SUFFIXES = listOf(
            ".tar.gz", ".tar.xz", ".tar.bz2", ".tar.zst", ".tgz", ".txz", ".tbz2", ".tbz", ".tzst",
            ".zip", ".7z", ".rar", ".tar",
        )

        private val RAR_PART = Regex("""\.part\d+\.rar$""", RegexOption.IGNORE_CASE)

        /** Characters shared storage refuses in a name (unix::android_name_problem), and the separator. */
        private val REFUSED = setOf(':', '?', '*', '"', '|', '\\', '/')

        /** The folder name for an archive: its name without the archive suffix, made safe for shared storage. */
        fun folderName(displayName: String): String {
            // `game.part1.rar` is a volume of `game`, as the core names it.
            val part = RAR_PART.find(displayName)?.takeIf { it.range.first > 0 }
            val suffix = SUFFIXES.firstOrNull { displayName.endsWith(it, ignoreCase = true) && displayName.length > it.length }
            val stem = when {
                part != null -> displayName.substring(0, part.range.first)
                suffix == null -> displayName
                else -> displayName.dropLast(suffix.length)
            }
            val safe = stem.map { if (it in REFUSED || it.code < 0x20) '_' else it }.joinToString("").trimEnd('.', ' ').trim()
            return safe.ifEmpty { "archive" }
        }
    }
}
