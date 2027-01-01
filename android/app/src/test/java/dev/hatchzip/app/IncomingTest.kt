package dev.hatchzip.app

import dev.hatchzip.app.ui.OpenFailed
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Assert.fail
import org.junit.Test
import org.w3c.dom.Element
import java.io.File
import javax.xml.parsers.DocumentBuilderFactory

/** How an archive another app hands over is opened: in place where it can be, kept otherwise, never copied. */
class IncomingTest {
    private val downloads = "content://com.android.providers.downloads.documents/document/msf%3A42"
    private val chat = "content://com.example.chat.files/attachments/7/photos.zip"

    /** Opens like [TestDocumentOpener], with a provider that may refuse a writable grant. */
    private class Opener(private val writable: Boolean, private val name: String = "photos.zip") : DocumentOpener {
        private val grants = TestGrants()
        private val inner = TestDocumentOpener(grants, TestDescriptors())
        val calls = mutableListOf<String>()
        val discarded get() = inner.discarded

        override fun open(uri: String, takeGrant: Boolean, continuing: Boolean): PickedArchive {
            calls += "rw"
            if (!writable) throw IllegalStateException("no persistable grant")
            return inner.open(uri, takeGrant, continuing).copy(displayName = name)
        }

        override fun openReadOnly(uri: String): PickedArchive {
            calls += "r"
            return inner.openReadOnly(uri).copy(displayName = name)
        }

        override fun discard(picked: PickedArchive) = inner.discard(picked)

        override fun deleteIfEmptied(uri: String, inode: Long) = inner.deleteIfEmptied(uri, inode)
    }

    @Test
    fun viewOfAWritableSystemDocumentIsOpenedLikeAPickedOne() {
        val uri = Incoming.uri(Incoming.VIEW, downloads, null)!!
        val opener = Opener(writable = true)
        val picked = Incoming.open(uri, "application/zip", opener)
        assertEquals(listOf("rw"), opener.calls)
        assertEquals(GRANT_READ_WRITE, picked.grantModesTaken)
        assertFalse(picked.sharedReadOnly)
    }

    @Test
    fun viewOfAReadOnlyDocumentIsKept() {
        // A system document whose grant can't be made writable falls back to kept.
        val system = Opener(writable = false)
        val kept = Incoming.open(downloads, "application/zip", system)
        assertEquals(listOf("rw", "r"), system.calls)
        assertTrue(kept.sharedReadOnly)
        assertEquals(0, kept.grantModesTaken)
        // Another app's URI is never tried for writing.
        val other = Opener(writable = true)
        val shared = Incoming.open(Incoming.uri(Incoming.VIEW, chat, null)!!, null, other)
        assertEquals(listOf("r"), other.calls)
        assertTrue(shared.sharedReadOnly)
        assertFalse(shared.onPrimaryStorage)
    }

    @Test
    fun sendHandsOverItsStream() {
        assertEquals(chat, Incoming.uri(Incoming.SEND, null, chat))
        // SEND's data is not what it shares, and file:// needs a permission the app doesn't ask for.
        assertNull(Incoming.uri(Incoming.SEND, chat, null))
        assertNull(Incoming.uri(Incoming.VIEW, "file:///sdcard/Download/a.zip", null))
        assertNull(Incoming.uri("android.intent.action.MAIN", chat, chat))
        // A file:// URI is said, not dropped silently; nothing handed over says nothing.
        assertEquals(R.string.share_file_path, Incoming.refusal(Incoming.VIEW, "file:///sdcard/Download/a.zip", null))
        assertEquals(R.string.share_unreadable, Incoming.refusal(Incoming.SEND, null, "http://example.com/a.zip"))
        assertNull(Incoming.refusal(Incoming.VIEW, chat, null))
        assertNull(Incoming.refusal("android.intent.action.MAIN", null, null))
        val opener = Opener(writable = true, name = "backup.tar.zst")
        val picked = Incoming.open(Incoming.uri(Incoming.SEND, null, chat)!!, "application/zstd", opener)
        assertTrue(picked.sharedReadOnly)
    }

    @Test
    fun anUnsupportedTypeIsRefusedAndClosed() {
        for (bad in listOf("notes.pdf", "game.zip.000", "game.part0.rar")) {
            val opener = Opener(writable = true, name = bad)
            try {
                Incoming.open(downloads, "application/octet-stream", opener)
                fail("$bad was taken for an archive")
            } catch (e: OpenFailed) {
                assertEquals(R.string.open_not_archive, e.text)
                assertEquals(listOf(bad), e.args)
            }
            // The descriptor and the grant the open took are given back.
            assertEquals(1, opener.discarded.size)
        }
    }

    @Test
    fun namesAndTypes() {
        listOf("a.zip", "A.ZIP", "a.7z", "a.tar", "a.tar.gz", "a.tgz", "a.tar.bz2", "a.tbz2", "a.tar.xz", "a.txz", "a.tar.zst", "a.tzst")
            .forEach { assertTrue(it, Incoming.supported(it, null)) }
        // RAR, numbered split sets and native split ZIP volumes in either case.
        listOf(
            "a.rar", "A.RAR", "a.part1.rar", "a.part02.rar", "a.r00", "a.r07", "A.R12",
            "a.7z.001", "a.7z.002", "A.7Z.001", "a.zip.001", "a.zip.002",
            "a.z01", "a.z02", "A.Z01", "a.z100", "dir/a.7z.001", "dir/a.z01",
        ).forEach { assertTrue(it, Incoming.supported(it, null)) }
        assertTrue(Incoming.supported("download", "application/vnd.rar"))
        listOf(
            "a.gz", "a.apk", "a.zst", "a.r0", "a.r000", "setup.x64", "driver.x86", "a.s12",
            ".zip", ".7z.001", ".zip.001", ".z01", "report.001", "a.z00", "a.z001",
            "a.zip.000", "a.7z.000", "a.7z.0000", "A.ZIP.000",
            "a.part0.rar", "a.part00.rar", "A.PART0.RAR", ".part0.rar", "a..part0.rar",
        ).forEach {
            assertFalse(it, Incoming.supported(it, "application/octet-stream"))
            assertFalse(it, Incoming.supported(it, "application/zip"))
            assertFalse(it, Incoming.supported(it, "application/vnd.rar"))
        }
        // No name to go by: the type decides, but only a type that names an archive by itself.
        assertTrue(Incoming.supported("download", "application/zip"))
        assertFalse(Incoming.supported("download", "application/gzip"))
        assertFalse(Incoming.supported("notes.pdf", "application/zip"))
        assertTrue(Incoming.isSystemDocument("content://com.android.externalstorage.documents/document/primary%3ADownload%2Fa.zip"))
        assertFalse(Incoming.isSystemDocument("content://com.android.providers.downloads.documents/tree/downloads"))
        assertFalse(Incoming.isSystemDocument(chat))
    }

    /**
     * What "Open with" offers HatchZip for is what [Incoming.supported]
     * takes: an entry in one list only either refuses a file Android just
     * offered, or never offers one HatchZip extracts.
     */
    @Test
    fun manifestOffersWhatIsTaken() {
        val android = "http://schemas.android.com/apk/res/android"
        val doc = DocumentBuilderFactory.newInstance().apply { isNamespaceAware = true }
            .newDocumentBuilder().parse(File("src/main/AndroidManifest.xml"))
        val filters = doc.getElementsByTagName("intent-filter").let { list -> (0 until list.length).map { list.item(it) as Element } }
            .filter { f -> f.children("action").any { it.getAttributeNS(android, "name") == Incoming.VIEW } }
        val data = filters.flatMap { it.children("data") }
        val types = data.mapNotNull { it.getAttributeNS(android, "mimeType").ifEmpty { null } }
            // The by-name filter's type: every provider that doesn't know the file says it.
            .filter { it != "application/octet-stream" }
        assertEquals(types.size, types.toSet().size)
        assertEquals(Incoming.TYPES + Incoming.STREAM_TYPES, types.toSet())
        assertTrue(Incoming.TYPES.intersect(Incoming.STREAM_TYPES).isEmpty())

        // PatternMatcher's .* stops at the first '.', so each name comes with
        // up to two more dots in front of it. It is also case-sensitive, so each
        // name is listed in lower and upper case.
        val patterns = data.mapNotNull { it.getAttributeNS(android, "pathPattern").ifEmpty { null } }
        val expected = (Incoming.SUFFIXES + Incoming.SUFFIXES.map { it.uppercase() }).flatMap { suffix ->
            val escaped = suffix.replace(".", "\\\\.")
            listOf(".*", ".*\\\\..*", ".*\\\\..*\\\\..*").map { it + escaped }
        }
        assertEquals(expected.sorted(), patterns.sorted())
    }

    /**
     * The picker offers every type "Open with" takes: DocumentsUI greys out
     * a .tar.gz MediaStore calls application/gzip unless it is listed.
     */
    @Test
    fun pickerOffersEveryManifestType() {
        val android = "http://schemas.android.com/apk/res/android"
        val doc = DocumentBuilderFactory.newInstance().apply { isNamespaceAware = true }
            .newDocumentBuilder().parse(File("src/main/AndroidManifest.xml"))
        val data = doc.getElementsByTagName("data").let { list -> (0 until list.length).map { list.item(it) as Element } }
        val types = data.mapNotNull { it.getAttributeNS(android, "mimeType").ifEmpty { null } }.toSet()
        assertTrue(types.isNotEmpty())
        assertEquals(emptySet<String>(), types - Incoming.PICK_TYPES.toSet())
        assertTrue("application/octet-stream" in Incoming.PICK_TYPES)
        assertEquals(Incoming.PICK_TYPES.size, Incoming.PICK_TYPES.toSet().size)
    }

    private fun Element.children(tag: String): List<Element> =
        getElementsByTagName(tag).let { list -> (0 until list.length).map { list.item(it) as Element } }
}
