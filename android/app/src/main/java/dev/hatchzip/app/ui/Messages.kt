package dev.hatchzip.app.ui

import android.content.res.Resources
import androidx.annotation.StringRes
import androidx.compose.runtime.Composable
import androidx.compose.ui.platform.LocalContext
import dev.hatchzip.app.R
import dev.hatchzip.app.engine.EngineError
import dev.hatchzip.app.engine.ErrorDetail
import dev.hatchzip.app.engine.ErrorKind

/**
 * Text for the person, kept typed until it is shown so it comes out in the
 * app's language. The core's English never decides what is said: it only
 * goes under the translated text, so nothing it says is lost.
 */
sealed interface Message {
    /** A string resource and its arguments; [detail], English from the system, goes under it. */
    data class Text(@StringRes val id: Int, val args: List<Any> = emptyList(), val detail: String? = null) : Message

    /** An engine error, followed by the sentence [then] when there is one. */
    data class Failed(val error: EngineError, @StringRes val then: Int? = null) : Message
}

/** Opening a document failed; [text] says why in the app's language. */
class OpenFailed(
    @StringRes val text: Int,
    cause: Throwable? = null,
    val args: List<Any> = emptyList(),
) : IllegalStateException(cause)

/** What the app says when opening [e] failed, with the system's English under it. */
fun openFailed(e: Throwable): Message.Text = when (e) {
    is OpenFailed -> Message.Text(e.text, e.args, detail = e.cause?.message)
    else -> Message.Text(R.string.open_failed, detail = e.message)
}

/** What the app says for each kind. A kind missing here shows the core's English alone. */
internal val kindTexts: Map<ErrorKind, Int> = mapOf(
    ErrorKind.NotInPlace to R.string.error_not_in_place,
    ErrorKind.Refused to R.string.error_refused,
    ErrorKind.NotEnoughSpace to R.string.error_no_space,
    ErrorKind.Mismatch to R.string.error_mismatch,
    ErrorKind.Io to R.string.error_io,
    ErrorKind.Internal to R.string.error_internal,
)

/** The app's own text for [error]: by its detail code first, then by its kind; null when it has none. */
internal fun localized(error: EngineError, kinds: Map<ErrorKind, Int> = kindTexts): Message.Text? =
    when (val d = error.detail) {
        is ErrorDetail.NoSpace -> d.more?.let { Message.Text(R.string.error_no_space_more, listOf(Bytes(it))) }
            ?: Message.Text(R.string.error_no_space)
        ErrorDetail.PasswordNeeded -> Message.Text(R.string.error_password_needed)
        ErrorDetail.WrongPassword -> Message.Text(R.string.error_wrong_password)
        is ErrorDetail.MissingPart -> Message.Text(R.string.error_missing_part, listOf(d.name))
        // A picked .rar whose set goes on in its .r00, which is likely right
        // next to it: picking that opens the whole set through its folder.
        is ErrorDetail.NextVolume -> Message.Text(R.string.error_missing_rar_volume, listOf(d.name))
        ErrorDetail.Damaged -> Message.Text(R.string.error_damaged)
        ErrorDetail.RefusedName -> Message.Text(R.string.error_refused_name)
        ErrorDetail.CaseClash -> Message.Text(R.string.error_case_clash)
        ErrorDetail.Unsupported -> Message.Text(R.string.error_unsupported)
        ErrorDetail.AllExtracted -> Message.Text(R.string.error_all_extracted)
        ErrorDetail.SplitCannotRestore -> Message.Text(R.string.error_split_cannot_restore)
        ErrorDetail.UnknownKind -> return null
        null -> null
    } ?: kinds[error.kind]?.let { Message.Text(it) }

/** A byte count, formatted when shown. */
data class Bytes(val count: Long)

fun Message.Text.resolve(res: Resources): String {
    val locale = res.appLocale()
    return res.getString(id, *args.map { if (it is Bytes) formatBytes(it.count, locale) else it }.toTypedArray())
}

/**
 * The whole message as one string, for a snackbar, a notification or a
 * screen: the translated text, then the English on its own line.
 */
fun Message.text(res: Resources): String = lines({ it.resolve(res) }, { res.getString(it) }).joinToString("\n")

/** The lines of a message, top to bottom; [text] and [string] look up the resources. */
internal fun Message.lines(text: (Message.Text) -> String, string: (Int) -> String): List<String> = when (this) {
    is Message.Text -> listOfNotNull(text(this), detail)
    is Message.Failed -> listOfNotNull(localized(error)?.let(text), then?.let(string), error.message)
}

@Composable
fun Message.text(): String = text(LocalContext.current.resources)

@Composable
fun EngineError.text(): String = Message.Failed(this).text()
