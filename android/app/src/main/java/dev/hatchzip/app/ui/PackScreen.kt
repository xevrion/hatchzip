package dev.hatchzip.app.ui

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.selection.toggleable
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.pluralStringResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.Role
import dev.hatchzip.app.PackAction
import dev.hatchzip.app.PackController
import dev.hatchzip.app.PackState
import dev.hatchzip.app.R
import java.io.File

@Composable
internal fun PackCard(state: PackState, start: (PackAction) -> Unit, show: () -> Unit, pick: () -> Unit) {
    val job = state.job ?: return
    Section {
        Text(stringResource(R.string.pack_folder), style = MaterialTheme.typography.titleMedium)
        Text(state.work)
        when {
            state.running -> BigButton(stringResource(R.string.pack_progress), show)
            state.missingGrant != null && state.missingGrant == job.outputTree -> BigButton(stringResource(R.string.pack_regrant), pick)
            else -> {
                if (job.restoring == null) {
                    if (state.missingGrant != null) BigButton(stringResource(R.string.pack_regrant), pick)
                    else BigButton(stringResource(R.string.action_continue), { start(PackAction.Continue) })
                    BigButton(stringResource(R.string.pack_finish), { start(PackAction.Finish) }, emphasis = Emphasis.Tonal)
                }
                BigButton(stringResource(R.string.action_restore), { start(PackAction.Restore) }, emphasis = Emphasis.Outlined)
            }
        }
    }
}

@Composable
internal fun PackOption(label: Int, checked: Boolean, change: (Boolean) -> Unit) {
    Row(Modifier.fillMaxWidth().toggleable(checked, role = Role.Switch, onValueChange = change),
        horizontalArrangement = Arrangement.SpaceBetween, verticalAlignment = Alignment.CenterVertically) {
        Text(stringResource(label), Modifier.weight(1f))
        Switch(checked = checked, onCheckedChange = null)
    }
}

@Composable
internal fun PackScreen(
    state: PackState,
    controller: PackController,
    start: (PackAction) -> Unit,
    pick: () -> Unit,
    onDestination: () -> Unit,
    onBack: () -> Unit,
) {
    val job = state.job
    val locale = appLocale()
    val context = LocalContext.current
    Page(stringResource(R.string.pack_folder), onBack = onBack) { padding ->
        Body(padding) {
            state.problem?.let { Text(it, color = MaterialTheme.colorScheme.error) }
            if (state.busy) {
                LinearProgressIndicator(Modifier.fillMaxWidth())
                return@Body
            }
            if (job == null) return@Body
            Text(File(job.source).name, style = MaterialTheme.typography.headlineMedium)
            if (state.running || state.done || job.resume) {
                Text(job.restoring ?: if (state.done) job.archive else state.work)
            }
            if (state.missingGrant != null && !job.resume) {
                BigButton(stringResource(R.string.pack_regrant), pick)
                return@Body
            }
            val report = state.report
            if (state.running || state.done || job.resume) {
                Text(stringResource(when {
                    state.done -> R.string.progress_finished
                    state.running && job.restoring != null -> R.string.action_restore
                    state.running -> R.string.pack_progress
                    else -> R.string.progress_paused_title
                }), style = MaterialTheme.typography.titleLarge)
                if (state.running) {
                    if (job.restoring != null || job.count == 0) LinearProgressIndicator(Modifier.fillMaxWidth())
                    else LinearProgressIndicator(progress = { state.packed.toFloat() / job.count }, modifier = Modifier.fillMaxWidth())
                }
                Text(pluralStringResource(R.plurals.progress_files, job.count, state.packed, job.count))
                Text(stringResource(R.string.progress_freed, formatBytes(report?.optLong("freed") ?: 0L, locale)))
                if (state.done) {
                    Text(stringResource(R.string.pack_removed, report?.optInt("removed") ?: 0))
                    val both = report?.optInt("both") ?: 0
                    if (both > 0) Text(stringResource(R.string.pack_both, both))
                    if (job.restoring == null) Text(formatBytes(report?.optLong("size") ?: 0L, locale))
                    report?.optJSONArray("kept")?.let { kept ->
                        repeat(kept.length()) { i ->
                            val row = kept.getJSONArray(i)
                            val why = when (row.getString(1)) {
                                "changed" -> R.string.pack_changed
                                "delete" -> R.string.pack_delete_failed
                                else -> R.string.pack_missing
                            }
                            Text(stringResource(why, row.getString(0)))
                        }
                    }
                    BigButton(stringResource(R.string.action_open_folder), {
                        openFolder(context, job.restoring ?: File(job.archive).parent!!)
                    })
                    BigButton(stringResource(R.string.action_done), onBack, emphasis = Emphasis.Tonal)
                } else if (state.running) {
                    BigButton(stringResource(if (state.pausing) R.string.action_pausing else R.string.action_pause),
                        controller::pause, enabled = !state.pausing)
                } else PackCard(state, start, {}, pick)
                return@Body
            }
            Section {
                Text(stringResource(R.string.pack_files, job.count, formatBytes(job.bytes, locale)))
                if (job.skipped > 0) Text(stringResource(R.string.pack_skipped, job.skipped))
                Fact(stringResource(R.string.check_output), job.archive)
                TextButton(onClick = onDestination) { Text(stringResource(R.string.check_choose_folder)) }
                if (job.outputTree != null) TextButton(onClick = {
                    controller.options(job.remove, job.compress, defaultFolder = true)
                }) { Text(stringResource(R.string.check_default_folder)) }
                PackOption(R.string.pack_compress, job.compress) { controller.options(job.remove, it) }
                PackOption(R.string.pack_remove, job.remove) { controller.options(it, job.compress) }
            }
            Section {
                Fact(stringResource(R.string.check_free), formatBytes(state.free, locale))
                Fact(stringResource(R.string.check_needed), formatBytes(state.needed, locale))
                Text(if (state.free >= state.needed) stringResource(R.string.check_fits)
                    else stringResource(R.string.check_needs_more, formatBytes(state.needed - state.free, locale)))
            }
            if (job.remove) Section(color = MaterialTheme.colorScheme.errorContainer) {
                Text(stringResource(R.string.pack_warning))
            }
            BigButton(stringResource(if (job.remove) R.string.pack_and_remove else R.string.pack_keep),
                { start(PackAction.Continue) }, enabled = job.count > 0 && state.free >= state.needed)
        }
    }
}
