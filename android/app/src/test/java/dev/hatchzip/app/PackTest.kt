package dev.hatchzip.app

import java.io.File
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder

class PackTest {
    @get:Rule val folder = TemporaryFolder()

    @Test
    fun reservesUnfinishedNamesToo() {
        folder.newFile("Camera.zip")
        folder.newFile("Camera (2).zip.hatchzip-packing")
        folder.newFile("Camera (3).zip.hatchzip-pack")
        assertEquals(File(folder.root, "Camera (4).zip"), packArchive(folder.root, "Camera"))
    }

    @Test
    fun onlyANamedArchiveWithoutItsJournalSettlesAClosingRecord() {
        val zip = folder.newFile("Camera.zip")
        val job = PackJob("tree", "/Camera", zip.path, emptyList(), 0)
        assertFalse(job.settled())
        val closing = job.copy(finalizing = true)
        assertTrue(closing.settled())
        folder.newFile("Camera.zip.hatchzip-pack")
        assertFalse(closing.settled())
    }

    @Test
    fun excludesProviderFiles() {
        for (name in listOf(".NoMedia", ".thumbnails", ".trashed-12-a", ".pending-33-b")) {
            assertTrue(excludedFromPack(name))
        }
        assertFalse(excludedFromPack("pending.jpg"))
    }

    @Test
    fun restartKeepsTheSelectionAndOriginalMetadata() {
        val doc = PackDocument("a", "primary:Camera/a", 10, 123, false)
        val job = PackJob("tree", "/Camera", "/out.zip", listOf(doc), 0, remove = true, outputTree = "destination")
        val record = File(folder.root, "record")
        job.save(record)
        val resumed = checkNotNull(PackJob.load(record))
        assertEquals(job.copy(resume = true), resumed)
        assertEquals(listOf("tree", "destination"), resumed.grants)
        val new = doc.copy(name = "b", id = "primary:Camera/b")
        assertEquals(listOf(doc.copy(present = false)), resumed.relisted(listOf(new)).documents)
        assertEquals(listOf(doc), resumed.relisted(listOf(new, doc.copy(size = 20))).documents)
    }
}
