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
        folder.newFile("Camera (4).zip.hatchzip-pack.tmp")
        assertEquals(File(folder.root, "Camera (5).zip"), packArchive(folder.root, "Camera"))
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
    fun selectionOnlyBecomesRecoverableWithANativeJournal() {
        val record = File(folder.root, "record")
        val job = PackJob("tree", "/Camera", File(folder.root, "Camera.zip").path, emptyList(), 0)
        job.save(record)
        assertFalse(checkNotNull(PackJob.load(record)).resume)
        folder.newFile("Camera.zip.hatchzip-pack")
        assertTrue(checkNotNull(PackJob.load(record)).resume)
    }

    @Test
    fun acceptingImagesAloneIsNotEnoughToRestore() {
        val photo = PackDocument("a.jpg", "primary:Camera/a.jpg", 10, 123, false, inode = 82)
        val job = PackJob("tree", "/Camera", "/out.zip", listOf(photo), 0)
        assertFalse(job.canRestoreHere { it == ".jpg" })
        assertTrue(job.canRestoreHere { it == ".jpg" || it == ".jpg.hatchzip-part" })
    }

    @Test
    fun onlyContinuingNeedsTheSourceGrant() {
        val job = PackJob("source", "/Camera", "/out.zip", emptyList(), 0, resume = true)
        assertEquals(listOf("source"), job.requiredGrants(PackAction.Continue))
        for (action in listOf(PackAction.Finish, PackAction.Restore)) {
            assertTrue(job.requiredGrants(action).isEmpty())
            assertEquals(listOf("out"), job.copy(outputTree = "out").requiredGrants(action))
        }
    }

    @Test
    fun newGrantsCannotDisplacePausedRuns() {
        val grants = TestGrants(*Array(Queue.MAX_GRANTS) { "uri$it" })
        assertFalse(grants.canTakePackGrant("new"))
        assertTrue(grants.canTakePackGrant("uri0"))
    }

    @Test
    fun refundOnCheckOnlyLocksANewPack() {
        val job = PackJob("tree", "/Camera", "/out.zip", emptyList(), 0)
        assertTrue(job.allowed(true))
        assertFalse(job.allowed(false))
        assertTrue(job.copy(resume = true).allowed(false))
    }

    @Test
    fun hideProviderExceptionsButKeepNativeDamageReports() {
        assertEquals("Stopped", SecurityException("provider internals").packProblem("Stopped"))
        assertEquals("Damaged a.jpg", PackFailure("Damaged a.jpg").packProblem("Stopped"))
    }

    @Test
    fun excludesProviderFiles() {
        for (name in listOf(".NoMedia", ".thumbnails", ".trashed-12-a", ".pending-33-b")) {
            assertTrue(excludedFromPack(name))
        }
        assertFalse(excludedFromPack("pending.jpg"))
    }

    @Test
    fun onlyAFreshMatchCanConfirmTheSourceOfAnUncommittedEntry() {
        val doc = PackDocument("a.jpg", "primary:Camera/a.jpg", 10, 123, false, inode = 82)
        val job = PackJob("tree", "/Camera", "/out.zip", listOf(doc), 0, resume = true)
        for (replacement in listOf(doc.copy(inode = 83), doc.copy(size = 11), doc.copy(modified = 124))) {
            val seen = job.relisted(listOf(replacement)).documents.single()
            assertTrue(seen.present)
            assertFalse(seen.confirmed)
        }
        val fresh = job.relisted(listOf(doc))
        assertTrue(fresh.documents.single().confirmed)
        val record = File(folder.root, "record")
        fresh.save(record)
        assertFalse(checkNotNull(PackJob.load(record)).documents.single().confirmed)
    }

    @Test
    fun restartKeepsTheSelectionAndOriginalMetadata() {
        val doc = PackDocument("a", "primary:Camera/a", 10, 123, false, inode = 82)
        val job = PackJob("tree", "/Camera", "/out.zip", listOf(doc), 0, remove = true, resume = true, outputTree = "destination")
        val record = File(folder.root, "record")
        job.save(record)
        val resumed = checkNotNull(PackJob.load(record))
        assertEquals(job.copy(resume = true), resumed)
        assertEquals(listOf("tree", "destination"), resumed.grants)
        val new = doc.copy(name = "b", id = "primary:Camera/b")
        assertEquals(listOf(doc.copy(present = false)), resumed.relisted(listOf(new)).documents)
        assertEquals(listOf(doc), resumed.relisted(listOf(new, doc.copy(size = 20, inode = 83))).documents)
    }
}
