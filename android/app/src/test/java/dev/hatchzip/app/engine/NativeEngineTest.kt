package dev.hatchzip.app.engine

import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

/**
 * NativeEngine reads the answers in the shapes crates/android writes them
 * (its `answers_in_the_shape_the_app_reads` test pins the Rust side).
 */
class NativeEngineTest {
    private open class Canned : NativeEngine.Calls {
        override fun init(stateDir: String) = """{"ok":null}"""
        override fun open(fd: Int, documentUri: String, displayName: String, onPrimaryStorage: Boolean) = """{"ok":{"handle":3,"size":9}}"""
        override fun plan(handle: Long, outputParent: String, password: String, otherVolume: Boolean) =
            """{"ok":{"outputDir":"/d/HatchZip/a","needed":100,"normalNeeds":180,"free":50,"solidBlockBound":true,""" +
                """"archiveKeptWhole":false,"refusedNames":["CON"],"keptNotInPlace":true,"renamedCount":4,""" +
                """"renamedNames":[{"from":"a:b","to":"a\uff1ab"}]}}"""
        override fun start(handle: Long, outputParent: String, password: String, outputTree: String, otherVolume: Boolean) = """{"ok":"00ff00ff00ff00ff"}"""
        override fun progress(run: String) =
            """{"ok":{"state":"Paused","bytesDone":1,"bytesTotal":2,"filesDone":3,"filesTotal":4,""" +
                """"bytesFreed":5,"error":null}}"""
        override fun cancel(run: String) = """{"ok":null}"""
        override fun finish(run: String) = """{"err":{"kind":"Internal","message":"the run has not finished"}}"""
        override fun listRuns() =
            """{"ok":[{"run":"ab","displayName":"a.zip","documentUri":"content://x/1","outputDir":"/o",""" +
                """"bytesDone":7,"bytesTotal":8,"bytesFreed":6}]}"""
        override fun restore(run: String) = """{"err":{"kind":"Refused","message":"no"}}"""
        override fun forget(run: String) = """{"ok":null}"""
        override fun release(handle: Long) = """{"ok":null}"""
        val closed = mutableListOf<Int>()
        override fun closeUnopened(fd: Int) {
            closed += fd
        }
    }

    private val engine = NativeEngine(Canned())

    @Test
    fun readsEachAnswer() {
        assertEquals(
            EngineResult.Ok(OpenedArchive(ArchiveHandle(3), "a.zip", 9)),
            engine.open(5, "content://x/1", "a.zip"),
        )
        val plan = (engine.plan(ArchiveHandle(3), "/d/HatchZip") as EngineResult.Ok).value
        assertEquals(
            SpacePlan(
                "/d/HatchZip/a", 100, 50, true, false, listOf("CON"),
                keptNotInPlace = true, renamedCount = 4, renamedNames = listOf(RenamedName("a:b", "a\uff1ab")),
                normalNeedsBytes = 180,
            ),
            plan,
        )
        assertEquals(EngineResult.Ok(RunId("00ff00ff00ff00ff")), engine.start(ArchiveHandle(3), "/d"))
        assertEquals(Progress(RunState.Paused, 1, 2, 3, 4, 5, null), engine.progress(RunId("r")))
        assertEquals(
            listOf(UnfinishedRun(RunId("ab"), "a.zip", "content://x/1", "/o", 7, 8, bytesFreed = 6)),
            engine.listRuns(),
        )
        assertEquals(
            EngineResult.Err(EngineError(ErrorKind.Internal, "the run has not finished")),
            engine.finish(RunId("r")),
        )
        assertEquals(EngineResult.Err(EngineError(ErrorKind.Refused, "no")), engine.restore(RunId("r")))
    }

    @Test
    fun passesThePasswordAndReadsWhatItSaysAboutIt() {
        val seen = mutableListOf<String>()
        val engine = NativeEngine(object : Canned() {
            override fun plan(handle: Long, outputParent: String, password: String, otherVolume: Boolean): String {
                seen += password
                return """{"err":{"kind":"PasswordNeeded","message":"this archive is password protected"}}"""
            }

            override fun start(handle: Long, outputParent: String, password: String, outputTree: String, otherVolume: Boolean): String {
                seen += password
                return """{"err":{"kind":"WrongPassword","message":"incorrect password"}}"""
            }
        })
        assertEquals(ErrorKind.PasswordNeeded, (engine.plan(ArchiveHandle(1), "/d") as EngineResult.Err).error.kind)
        assertEquals(ErrorKind.WrongPassword, (engine.start(ArchiveHandle(1), "/d", "pw") as EngineResult.Err).error.kind)
        // No password goes over as "", which the bridge reads as none.
        assertEquals(listOf("", "pw"), seen)
    }

    @Test
    fun aRunThatEmptiedItsArchiveSaysSo() {
        val engine = NativeEngine(object : Canned() {
            override fun progress(run: String) =
                """{"ok":{"state":"Finished","bytesDone":2,"bytesTotal":2,"filesDone":4,"filesTotal":4,""" +
                    """"bytesFreed":9,"archiveEmptied":true,"error":null}}"""
        })
        assertEquals(Progress(RunState.Finished, 2, 2, 4, 4, 9, null, archiveEmptied = true), engine.progress(RunId("r")))
    }

    @Test
    fun readsWhatARestoreLeft() {
        var given: String? = null
        val engine = NativeEngine(object : Canned() {
            override fun restoreWith(run: String, password: String): String {
                given = password
                return """{"ok":{"how":"Rebuilt","changed":1,"unchecked":7,""" +
                    """"changedNames":["a/b.txt"],"uncheckedNames":["c.bin","d.bin"]}}"""
            }
        })
        assertEquals(
            EngineResult.Ok(RestoreResult(Restored.Rebuilt, 1, 7, listOf("a/b.txt"), listOf("c.bin", "d.bin"))),
            engine.restoreWith(RunId("r"), null),
        )
        // No password crosses as "", as for plan and start.
        assertEquals("", given)
        engine.restoreWith(RunId("r"), "pw")
        assertEquals("pw", given)
    }

    @Test
    fun readsTheEndsOfRunsInPlace() {
        val engine = NativeEngine(object : Canned() {
            override fun progress(run: String) =
                """{"ok":{"state":"Finished","bytesDone":2,"bytesTotal":2,"filesDone":4,"filesTotal":4,""" +
                    """"bytesFreed":9,"archiveEmptied":true,"archiveInode":77,"archiveLeft":false,"error":null}}"""
            override fun restore(run: String) = """{"ok":"Forgotten"}"""
            override fun listRuns() =
                """{"ok":[{"run":"ab","displayName":"a.zip","documentUri":"content://x/1","outputDir":"/o",""" +
                    """"bytesDone":0,"bytesTotal":0,"finished":true,"inPlace":true}]}"""
        })
        val p = engine.progress(RunId("r"))
        assertEquals(77L, p.archiveInode)
        assertEquals(false, p.archiveLeft)
        assertEquals(EngineResult.Ok(Restored.Forgotten), engine.restore(RunId("r")))
        val run = engine.listRuns().single()
        assertEquals(true, run.finished)
        assertEquals(true, run.inPlace)
        assertEquals(EngineResult.Ok(Unit), engine.forget(RunId("r")))
    }

    @Test
    fun aFailedRunCarriesItsError() {
        val engine = NativeEngine(object : Canned() {
            override fun progress(run: String) =
                """{"ok":{"state":"Failed","bytesDone":1,"bytesTotal":2,"filesDone":0,"filesTotal":4,""" +
                    """"bytesFreed":0,"error":{"kind":"Io","message":"disk full"}}}"""
        })
        val p = engine.progress(RunId("r"))
        assertEquals(RunState.Failed, p.state)
        assertEquals(EngineError(ErrorKind.Io, "disk full"), p.error)
    }

    @Test
    fun aThrowOrAGarbledAnswerIsAnInternalError() {
        val engine = NativeEngine(object : Canned() {
            override fun open(fd: Int, documentUri: String, displayName: String, onPrimaryStorage: Boolean): String =
                throw RuntimeException("panicked")
            override fun plan(handle: Long, outputParent: String, password: String, otherVolume: Boolean) = "not json"
            override fun restore(run: String) = """{"err":{"kind":"SomethingNew","message":"m"}}"""
        })
        assertEquals(
            EngineResult.Err(EngineError(ErrorKind.Internal, "panicked")),
            engine.open(1, "u", "n"),
        )
        val plan = engine.plan(ArchiveHandle(1), "/d") as EngineResult.Err
        assertEquals(ErrorKind.Internal, plan.error.kind)
        assertEquals(EngineResult.Err(EngineError(ErrorKind.Internal, "m", ErrorDetail.UnknownKind)), engine.restore(RunId("r")))
        val p = engine.progress(RunId("r"))
        assertTrue(p.error == null)
    }

    @Test
    fun aPanicInFinishOrRestoreIsAnInternalError() {
        val engine = NativeEngine(object : Canned() {
            override fun finish(run: String): String = throw RuntimeException("panicked in finish")
            override fun restore(run: String): String = throw RuntimeException("panicked in restore")
        })
        assertEquals(
            EngineResult.Err(EngineError(ErrorKind.Internal, "panicked in finish")),
            engine.finish(RunId("r")),
        )
        assertEquals(
            EngineResult.Err(EngineError(ErrorKind.Internal, "panicked in restore")),
            engine.restore(RunId("r")),
        )
    }

    @Test
    fun anUnexpectedShapeOrStateIsNotACrash() {
        val engine = NativeEngine(object : Canned() {
            override fun start(handle: Long, outputParent: String, password: String, outputTree: String, otherVolume: Boolean) = """{"ok":{"not":"a string"}}"""
            override fun progress(run: String) =
                """{"ok":{"state":"Exploded","bytesDone":1,"bytesTotal":2,"filesDone":0,"filesTotal":4,""" +
                    """"bytesFreed":0,"error":null}}"""
        })
        assertEquals(ErrorKind.Internal, (engine.start(ArchiveHandle(1), "/d") as EngineResult.Err).error.kind)
        assertEquals(RunState.Failed, engine.progress(RunId("r")).state)
    }

    @Test
    fun aLibraryThatFailedToLoadClosesTheDescriptor() {
        val calls = object : Canned() {
            override fun open(fd: Int, documentUri: String, displayName: String, onPrimaryStorage: Boolean): String =
                throw UnsatisfiedLinkError("no libhatchzip_android.so")
        }
        val r = NativeEngine(calls).open(42, "u", "n") as EngineResult.Err
        assertEquals(ErrorKind.Internal, r.error.kind)
        assertEquals(listOf(42), calls.closed)
    }
}
