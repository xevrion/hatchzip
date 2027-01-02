package dev.hatchzip.app

import dev.hatchzip.app.engine.EngineError
import dev.hatchzip.app.engine.EngineResult
import dev.hatchzip.app.engine.ErrorDetail
import dev.hatchzip.app.engine.ErrorKind
import dev.hatchzip.app.engine.NativeEngine
import dev.hatchzip.app.engine.RunId
import dev.hatchzip.app.engine.SetPart
import dev.hatchzip.app.ui.Bytes
import dev.hatchzip.app.ui.Message
import dev.hatchzip.app.ui.OpenFailed
import dev.hatchzip.app.ui.kindTexts
import dev.hatchzip.app.ui.lines
import dev.hatchzip.app.ui.localized
import dev.hatchzip.app.ui.openFailed
import java.lang.reflect.Proxy
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

/** Errors are said in the app's language from their kind and detail code, never from the English. */
class MessagesTest {
    private fun kind(kind: ErrorKind) = localized(EngineError(kind, "the core's English"))

    @Test
    fun notInPlace() = assertEquals(Message.Text(R.string.error_not_in_place), kind(ErrorKind.NotInPlace))

    @Test
    fun refused() = assertEquals(Message.Text(R.string.error_refused), kind(ErrorKind.Refused))

    @Test
    fun notEnoughSpace() = assertEquals(Message.Text(R.string.error_no_space), kind(ErrorKind.NotEnoughSpace))

    @Test
    fun mismatch() = assertEquals(Message.Text(R.string.error_mismatch), kind(ErrorKind.Mismatch))

    @Test
    fun io() = assertEquals(Message.Text(R.string.error_io), kind(ErrorKind.Io))

    @Test
    fun internal() = assertEquals(Message.Text(R.string.error_internal), kind(ErrorKind.Internal))

    @Test
    fun aDetailCodeComesBeforeTheKind() {
        fun detail(d: ErrorDetail) = localized(EngineError(ErrorKind.Refused, "English", d))
        assertEquals(Message.Text(R.string.error_no_space_more, listOf(Bytes(6))), detail(ErrorDetail.NoSpace(6)))
        assertEquals(Message.Text(R.string.error_no_space), detail(ErrorDetail.NoSpace(null)))
        assertEquals(Message.Text(R.string.error_password_needed), detail(ErrorDetail.PasswordNeeded))
        assertEquals(Message.Text(R.string.error_wrong_password), detail(ErrorDetail.WrongPassword))
        assertEquals(Message.Text(R.string.error_missing_part, listOf("a.7z.002")), detail(ErrorDetail.MissingPart("a.7z.002")))
        assertEquals(Message.Text(R.string.error_missing_part, listOf("a.r00")), detail(ErrorDetail.MissingPart("a.r00")))
        assertEquals(Message.Text(R.string.error_missing_rar_volume, listOf("a.r00")), detail(ErrorDetail.NextVolume("a.r00")))
        assertEquals(Message.Text(R.string.error_damaged), detail(ErrorDetail.Damaged))
        assertEquals(Message.Text(R.string.error_refused_name), detail(ErrorDetail.RefusedName))
        assertEquals(Message.Text(R.string.error_case_clash), detail(ErrorDetail.CaseClash))
        assertEquals(Message.Text(R.string.error_unsupported), detail(ErrorDetail.Unsupported))
        assertEquals(Message.Text(R.string.error_all_extracted), detail(ErrorDetail.AllExtracted))
        assertEquals(Message.Text(R.string.error_split_cannot_restore), detail(ErrorDetail.SplitCannotRestore))
    }

    /** A kind added to the bridge before the app has text for it shows the core's English alone. */
    @Test
    fun aKindWithoutTextFallsBackToTheEnglish() {
        val fresh = ErrorKind.Mismatch
        assertNull(localized(EngineError(fresh, "English"), kindTexts - fresh))
    }

    @Test
    fun theTranslatedLinesComeFirstAndTheEnglishLast() {
        val text = { t: Message.Text -> "T${t.id}" }
        val string = { id: Int -> "S$id" }
        val io = EngineError(ErrorKind.Io, "English")
        assertEquals(
            listOf("T${R.string.error_io}", "S${R.string.home_try_again_kept}", "English"),
            Message.Failed(io, then = R.string.home_try_again_kept).lines(text, string),
        )
        assertEquals(listOf("English"), Message.Failed(io.copy(detail = ErrorDetail.UnknownKind)).lines(text, string))
        assertEquals(listOf("T${R.string.open_failed}", "busy"), Message.Text(R.string.open_failed, detail = "busy").lines(text, string))
    }

    @Test
    fun nativeEngineReadsTheDetailCodes() {
        fun finishing(answer: String): EngineResult<Unit> {
            val calls = Proxy.newProxyInstance(
                NativeEngine.Calls::class.java.classLoader,
                arrayOf(NativeEngine.Calls::class.java),
            ) { _, _, _ -> answer } as NativeEngine.Calls
            return NativeEngine(calls).finish(RunId("r"))
        }
        assertEquals(
            EngineResult.Err(EngineError(ErrorKind.NotEnoughSpace, "full", ErrorDetail.NoSpace(6))),
            finishing("""{"err":{"kind":"NotEnoughSpace","message":"full","detail":{"code":"noSpace","more":6}}}"""),
        )
        assertEquals(
            EngineResult.Err(EngineError(ErrorKind.Refused, "gone", ErrorDetail.MissingPart("a.z01"))),
            finishing("""{"err":{"kind":"Refused","message":"gone","detail":{"code":"missingPart","name":"a.z01"}}}"""),
        )
        assertEquals(
            EngineResult.Err(EngineError(ErrorKind.Refused, "goes on", ErrorDetail.NextVolume("a.r00"))),
            finishing("""{"err":{"kind":"Refused","message":"goes on","detail":{"code":"nextVolume","name":"a.r00"}}}"""),
        )
        assertEquals(
            EngineResult.Err(EngineError(ErrorKind.Refused, "names differ only in case", ErrorDetail.CaseClash)),
            finishing("""{"err":{"kind":"Refused","message":"names differ only in case","detail":{"code":"caseClash"}}}"""),
        )
        assertEquals(
            EngineResult.Err(EngineError(ErrorKind.Refused, "split archive", ErrorDetail.SplitCannotRestore)),
            finishing("""{"err":{"kind":"Refused","message":"split archive","detail":{"code":"splitCannotRestore"}}}"""),
        )
        // A kind from a newer bridge is shown in its English alone.
        assertEquals(
            EngineResult.Err(EngineError(ErrorKind.Internal, "m", ErrorDetail.UnknownKind)),
            finishing("""{"err":{"kind":"SomethingNew","message":"m"}}"""),
        )
        // A code from a newer bridge gives no detail: the kind and the English stay.
        assertEquals(
            EngineResult.Err(EngineError(ErrorKind.Io, "m")),
            finishing("""{"err":{"kind":"Io","message":"m","detail":{"code":"somethingNew"}}}"""),
        )
    }

    /** A split set whose first part is gone is named in the app's language, not as a general refusal. */
    @Test
    fun aMissingFirstPartOfASetIsSaidAsAMissingPart() {
        val answer =
            """{"err":{"kind":"Refused","message":"set.7z.001 is missing. Put every volume in one folder and try again. Nothing was modified","detail":{"code":"missingPart","name":"set.7z.001"}}}"""
        val calls = Proxy.newProxyInstance(
            NativeEngine.Calls::class.java.classLoader,
            arrayOf(NativeEngine.Calls::class.java),
        ) { _, _, _ -> answer } as NativeEngine.Calls
        val opened = NativeEngine(calls).openSet(
            listOf(SetPart(-1, "content://set/1", "set.7z.001"), SetPart(-1, "content://set/2", "set.7z.002")),
            "content://tree",
            true,
        )
        val error = (opened as EngineResult.Err).error
        assertEquals(Message.Text(R.string.error_missing_part, listOf("set.7z.001")), localized(error))
    }

    @Test
    fun openingKeepsTheSystemsEnglishUnderTheText() {
        val cause = SecurityException("No persistable permission grants found")
        assertEquals(Message.Text(R.string.open_read_only, detail = cause.message), openFailed(OpenFailed(R.string.open_read_only, cause)))
        assertEquals(Message.Text(R.string.open_failed, detail = "busy"), openFailed(java.io.IOException("busy")))
        // A split set's first part gone from its folder is said in the app's language, with no English under it.
        assertEquals(
            Message.Text(R.string.error_missing_part, listOf("game.7z.001")),
            openFailed(OpenFailed(R.string.error_missing_part, args = listOf("game.7z.001"))),
        )
    }
}
