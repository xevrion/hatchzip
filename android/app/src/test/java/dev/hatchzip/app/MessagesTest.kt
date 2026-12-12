package dev.hatchzip.app

import dev.hatchzip.app.engine.EngineError
import dev.hatchzip.app.engine.EngineResult
import dev.hatchzip.app.engine.ErrorDetail
import dev.hatchzip.app.engine.ErrorKind
import dev.hatchzip.app.engine.NativeEngine
import dev.hatchzip.app.engine.RunId
import dev.hatchzip.app.ui.Bytes
import dev.hatchzip.app.ui.Message
import dev.hatchzip.app.ui.OpenFailed
import dev.hatchzip.app.ui.kindTexts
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
        assertEquals(Message.Text(R.string.error_damaged), detail(ErrorDetail.Damaged))
        assertEquals(Message.Text(R.string.error_refused_name), detail(ErrorDetail.RefusedName))
        assertEquals(Message.Text(R.string.error_unsupported), detail(ErrorDetail.Unsupported))
    }

    /** A kind added to the bridge before the app has text for it shows the core's English alone. */
    @Test
    fun aKindWithoutTextFallsBackToTheEnglish() {
        val fresh = ErrorKind.Mismatch
        assertNull(localized(EngineError(fresh, "English"), kindTexts - fresh))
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
        // A code from a newer bridge gives no detail: the kind and the English stay.
        assertEquals(
            EngineResult.Err(EngineError(ErrorKind.Io, "m")),
            finishing("""{"err":{"kind":"Io","message":"m","detail":{"code":"somethingNew"}}}"""),
        )
    }

    @Test
    fun openingKeepsTheSystemsEnglishUnderTheText() {
        val cause = SecurityException("No persistable permission grants found")
        assertEquals(Message.Text(R.string.open_read_only, detail = cause.message), openFailed(OpenFailed(R.string.open_read_only, cause)))
        assertEquals(Message.Text(R.string.open_failed, detail = "busy"), openFailed(java.io.IOException("busy")))
    }
}
