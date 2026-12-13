package dev.hatchzip.app.ui

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.Card
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Scaffold
import androidx.compose.material3.SnackbarHost
import androidx.compose.material3.SnackbarHostState
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TopAppBar
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.produceState
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalUriHandler
import androidx.compose.ui.platform.UriHandler
import androidx.compose.ui.res.pluralStringResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.input.PasswordVisualTransformation
import androidx.compose.ui.unit.dp
import dev.hatchzip.app.R
import dev.hatchzip.app.engine.ErrorKind
import dev.hatchzip.app.engine.RunState
import dev.hatchzip.app.engine.UnfinishedRun
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext

@OptIn(ExperimentalMaterial3Api::class)
@Composable
private fun Page(
    title: String,
    actions: @Composable () -> Unit = {},
    snackbar: SnackbarHostState? = null,
    content: @Composable (PaddingValues) -> Unit,
) {
    Scaffold(
        topBar = { TopAppBar(title = { Text(title, modifier = Heading) }, actions = { actions() }) },
        snackbarHost = { snackbar?.let { SnackbarHost(it) } },
        content = content,
    )
}

/** A title TalkBack lists among the headings, so a person can jump between them. */
private val Heading = Modifier.semantics { heading() }

/** Text TalkBack reads out when it changes, after what it is saying. */
private val Announced = Modifier.semantics { liveRegion = LiveRegionMode.Polite }

@Composable
fun HomeScreen(
    state: HomeState,
    onPick: () -> Unit,
    onContinue: (UnfinishedRun) -> Unit,
    onRestore: (UnfinishedRun) -> Unit,
    onAbout: () -> Unit,
    onMessageShown: () -> Unit,
    onForget: (UnfinishedRun) -> Unit = {},
    onKeepRun: () -> Unit = {},
    onChooseFolder: () -> Unit = {},
    onSkipFolder: () -> Unit = {},
) {
    state.askFolder?.let { (name) ->
        AlertDialog(
            onDismissRequest = onSkipFolder,
            title = { Text(stringResource(R.string.split_folder_title, name)) },
            text = { Text(stringResource(R.string.split_folder_text)) },
            confirmButton = { TextButton(onClick = onChooseFolder) { Text(stringResource(R.string.split_folder_choose)) } },
            dismissButton = { TextButton(onClick = onSkipFolder) { Text(stringResource(R.string.split_folder_cancel)) } },
        )
    }
    state.forgetting?.let { run ->
        AlertDialog(
            onDismissRequest = onKeepRun,
            title = { Text(stringResource(R.string.forget_title, run.displayName)) },
            text = { Text(stringResource(R.string.forget_text)) },
            confirmButton = { TextButton(onClick = { onForget(run) }) { Text(stringResource(R.string.action_forget)) } },
            dismissButton = { TextButton(onClick = onKeepRun) { Text(stringResource(R.string.action_keep)) } },
        )
    }
    val snackbar = remember { SnackbarHostState() }
    val resources = LocalContext.current.resources
    LaunchedEffect(state.message) {
        state.message?.let {
            snackbar.showSnackbar(it.text(resources))
            onMessageShown()
        }
    }
    Page(stringResource(R.string.app_name), actions = { TextButton(onClick = onAbout) { Text(stringResource(R.string.home_about)) } }, snackbar = snackbar) { padding ->
        LazyColumn(
            modifier = Modifier.fillMaxSize().padding(padding),
            contentPadding = PaddingValues(16.dp),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            item {
                Text(
                    stringResource(R.string.home_intro),
                    style = MaterialTheme.typography.bodyLarge,
                )
            }
            item {
                Button(onClick = onPick, modifier = Modifier.fillMaxWidth()) { Text(stringResource(R.string.home_pick)) }
            }
            if (state.runs.isNotEmpty()) {
                item {
                    Text(
                        stringResource(R.string.home_unfinished),
                        style = MaterialTheme.typography.titleMedium,
                        modifier = Modifier.padding(top = 12.dp).then(Heading),
                    )
                }
                items(state.runs, key = { it.run.id }) { run ->
                    RunCard(run, onContinue = { onContinue(run) }, onRestore = { onRestore(run) })
                }
            }
        }
    }
}

@Composable
private fun RunCard(run: UnfinishedRun, onContinue: () -> Unit, onRestore: () -> Unit) {
    Card(modifier = Modifier.fillMaxWidth()) {
        Column(Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
            Text(run.displayName, style = MaterialTheme.typography.titleMedium, modifier = Heading)
            val fraction = if (run.bytesTotal > 0) run.bytesDone.toFloat() / run.bytesTotal else 0f
            Text(
                stringResource(R.string.run_out, formatBytes(run.bytesDone, appLocale()), formatBytes(run.bytesTotal, appLocale()), formatPercent(fraction, appLocale())),
                style = MaterialTheme.typography.bodyMedium,
            )
            Row(horizontalArrangement = Arrangement.spacedBy(8.dp), modifier = Modifier.padding(top = 8.dp)) {
                // Named by run, so "Continue" says which of several it is.
                val continueRun = stringResource(R.string.run_continue, run.displayName)
                val restoreRun = stringResource(R.string.run_restore, run.displayName)
                Button(onClick = onContinue, modifier = Modifier.semantics { contentDescription = continueRun }) {
                    Text(stringResource(R.string.action_continue))
                }
                OutlinedButton(onClick = onRestore, modifier = Modifier.semantics { contentDescription = restoreRun }) {
                    Text(stringResource(R.string.action_restore))
                }
            }
        }
    }
}

@Composable
fun CheckScreen(
    state: CheckState,
    onExtract: () -> Unit,
    onBack: () -> Unit,
    onPassword: (String) -> Unit = {},
    onChooseFolder: () -> Unit = {},
    onDefaultFolder: () -> Unit = {},
) {
    Page(stringResource(R.string.check_title)) { padding ->
        Column(
            modifier = Modifier.fillMaxSize().padding(padding).padding(16.dp).verticalScroll(rememberScrollState()),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            when (state) {
                CheckState.Loading -> Centered { CircularProgressIndicator() }
                is CheckState.Failed -> {
                    Text(state.name, style = MaterialTheme.typography.titleLarge, modifier = Heading)
                    Text(state.error.text(), style = MaterialTheme.typography.bodyLarge, modifier = Announced)
                    if (state.error.kind == ErrorKind.Refused || state.error.kind == ErrorKind.NotInPlace) {
                        Text(stringResource(R.string.check_nothing_changed), style = MaterialTheme.typography.bodyMedium)
                    }
                    OutlinedButton(onClick = onBack) { Text(stringResource(R.string.action_back)) }
                }
                is CheckState.NeedsPassword -> PasswordPrompt(state, onPassword, onBack)
                is CheckState.Ready -> {
                    val plan = state.plan
                    Text(state.archive.displayName, style = MaterialTheme.typography.titleLarge, modifier = Heading)
                    Fact(stringResource(R.string.check_size), formatBytes(state.archive.sizeBytes, appLocale()))
                    Fact(stringResource(R.string.check_output), plan.outputDir)
                    if (state.canChooseFolder) {
                        Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                            OutlinedButton(onClick = onChooseFolder, enabled = !state.choosingFolder && !state.starting) {
                                Text(stringResource(R.string.check_choose_folder))
                            }
                            if (state.folderChosen) {
                                OutlinedButton(onClick = onDefaultFolder, enabled = !state.choosingFolder && !state.starting) {
                                    Text(stringResource(R.string.check_default_folder))
                                }
                            }
                        }
                    }
                    if (state.outputGrantLost) {
                        Text(stringResource(R.string.check_output_grant_lost), style = MaterialTheme.typography.bodyMedium, color = MaterialTheme.colorScheme.error, modifier = Announced)
                    }
                    if (state.folderUnwritable) {
                        Text(stringResource(R.string.check_folder_unwritable), style = MaterialTheme.typography.bodyMedium, color = MaterialTheme.colorScheme.error, modifier = Announced)
                    }
                    state.folderNeeded?.let {
                        Text(stringResource(R.string.check_choose_that_folder, it), style = MaterialTheme.typography.bodyMedium, color = MaterialTheme.colorScheme.error, modifier = Announced)
                    }
                    state.folderError?.let { Text(it.text(), style = MaterialTheme.typography.bodyMedium, color = MaterialTheme.colorScheme.error, modifier = Announced) }
                    Fact(stringResource(R.string.check_needed), formatBytes(plan.neededBytes, appLocale()))
                    Fact(stringResource(R.string.check_free), formatBytes(plan.freeBytes, appLocale()))
                    Verdict(plan.fits, plan.shortBy)
                    if (plan.refusedNames.isNotEmpty()) {
                        Text(stringResource(R.string.check_refused_names), style = MaterialTheme.typography.bodyMedium)
                        plan.refusedNames.forEach { Text(it, style = MaterialTheme.typography.bodySmall) }
                    }
                    if (plan.renamedCount > 0) {
                        Text(
                            pluralStringResource(R.plurals.check_renamed_names, plan.renamedCount, plan.renamedCount),
                            style = MaterialTheme.typography.bodyMedium,
                        )
                        plan.renamedNames.forEach {
                            Text(
                                stringResource(R.string.check_renamed_name, it.from, it.to),
                                style = MaterialTheme.typography.bodySmall,
                            )
                        }
                    }
                    if (plan.solidBlockBound) {
                        Text(
                            stringResource(R.string.check_solid_block),
                            style = MaterialTheme.typography.bodyMedium,
                        )
                    }
                    if (state.sharedReadOnly) {
                        Text(stringResource(R.string.check_kept_shared), style = MaterialTheme.typography.bodyMedium)
                    }
                    if (plan.keptForOtherVolume) {
                        Text(stringResource(R.string.check_kept_other_volume), style = MaterialTheme.typography.bodyMedium)
                    }
                    if (plan.keptNotInPlace) {
                        Text(stringResource(R.string.check_kept_not_in_place), style = MaterialTheme.typography.bodyMedium)
                    }
                    if (plan.archiveKeptWhole) {
                        Text(stringResource(R.string.check_kept_whole), style = MaterialTheme.typography.bodyMedium)
                    }
                    Spacer(Modifier.height(8.dp))
                    Button(
                        onClick = onExtract,
                        enabled = plan.fits && !state.starting && !state.choosingFolder && !state.outputGrantLost,
                        modifier = Modifier.fillMaxWidth(),
                    ) { Text(stringResource(R.string.action_extract)) }
                    OutlinedButton(onClick = onBack, modifier = Modifier.fillMaxWidth()) { Text(stringResource(R.string.action_back)) }
                }
            }
        }
    }
}

@Composable
private fun PasswordPrompt(state: CheckState.NeedsPassword, onPassword: (String) -> Unit, onBack: () -> Unit) {
    // remember, never rememberSaveable: the password must not reach the
    // saved instance state, which outlives the process.
    var entered by remember(state.archive.handle) { mutableStateOf("") }
    val submit = { if (entered.isNotEmpty() && !state.checking) onPassword(entered) }
    Text(state.archive.displayName, style = MaterialTheme.typography.titleLarge, modifier = Heading)
    Text(
        stringResource(if (state.wrong) R.string.check_password_wrong else R.string.check_password_needed),
        style = MaterialTheme.typography.bodyLarge,
        modifier = Announced,
    )
    OutlinedTextField(
        value = entered,
        onValueChange = { entered = it },
        label = { Text(stringResource(R.string.check_password)) },
        singleLine = true,
        enabled = !state.checking,
        isError = state.wrong,
        visualTransformation = PasswordVisualTransformation(),
        keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Password, imeAction = ImeAction.Done),
        keyboardActions = KeyboardActions(onDone = { submit() }),
        modifier = Modifier.fillMaxWidth(),
    )
    if (state.checking) LinearProgressIndicator(modifier = Modifier.fillMaxWidth())
    Button(
        onClick = submit,
        enabled = entered.isNotEmpty() && !state.checking,
        modifier = Modifier.fillMaxWidth(),
    ) { Text(stringResource(R.string.action_continue)) }
    OutlinedButton(onClick = onBack, modifier = Modifier.fillMaxWidth()) { Text(stringResource(R.string.action_back)) }
}

@Composable
private fun Centered(content: @Composable () -> Unit) {
    Column(Modifier.fillMaxWidth().padding(32.dp), horizontalAlignment = Alignment.CenterHorizontally) { content() }
}

@Composable
private fun Fact(label: String, value: String) {
    // One stop for TalkBack: "Free space, 12.8 GB", not two.
    Column(Modifier.semantics(mergeDescendants = true) {}) {
        Text(label, style = MaterialTheme.typography.labelMedium, color = MaterialTheme.colorScheme.onSurfaceVariant)
        Text(value, style = MaterialTheme.typography.bodyLarge)
    }
}

@Composable
private fun Verdict(fits: Boolean, shortBy: Long) {
    val (text, color) = if (fits) {
        stringResource(R.string.check_fits) to MaterialTheme.colorScheme.primary
    } else if (shortBy > 0) {
        stringResource(R.string.check_needs_more, formatBytes(shortBy, appLocale())) to MaterialTheme.colorScheme.error
    } else {
        stringResource(R.string.check_cannot) to MaterialTheme.colorScheme.error
    }
    Text(text, style = MaterialTheme.typography.titleMedium, fontWeight = FontWeight.SemiBold, color = color, modifier = Announced)
}

@Composable
fun ProgressScreen(state: ProgressState, onPause: () -> Unit, onDone: () -> Unit) {
    val p = state.progress
    Page(stringResource(R.string.progress_title)) { padding ->
        Column(
            modifier = Modifier.fillMaxSize().padding(padding).padding(16.dp),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            Text(state.displayName, style = MaterialTheme.typography.titleLarge, modifier = Heading)
            LinearProgressIndicator(progress = { p.fraction }, modifier = Modifier.fillMaxWidth())
            Text(
                stringResource(R.string.progress_bytes, formatPercent(p.fraction, appLocale()), formatBytes(p.bytesDone, appLocale()), formatBytes(p.bytesTotal, appLocale())),
                style = MaterialTheme.typography.bodyLarge,
                modifier = Announced,
            )
            Text(pluralStringResource(R.plurals.progress_files, p.filesTotal.toPluralCount(), p.filesDone, p.filesTotal), style = MaterialTheme.typography.bodyMedium)
            Text(stringResource(R.string.progress_freed, formatBytes(p.bytesFreed, appLocale())), style = MaterialTheme.typography.bodyMedium)
            Text(stringResource(R.string.progress_into, state.outputDir), style = MaterialTheme.typography.bodySmall)
            Spacer(Modifier.height(8.dp))
            when (p.state) {
                RunState.Running -> OutlinedButton(
                    onClick = onPause,
                    enabled = !state.pausing,
                    modifier = Modifier.fillMaxWidth(),
                ) { Text(stringResource(if (state.pausing) R.string.action_pausing else R.string.action_pause)) }
                RunState.Paused -> {
                    Text(
                        stringResource(R.string.progress_paused),
                        style = MaterialTheme.typography.bodyMedium,
                    )
                    Button(onClick = onDone, modifier = Modifier.fillMaxWidth()) { Text(stringResource(R.string.action_done)) }
                }
                RunState.Finished -> {
                    Text(stringResource(R.string.progress_finished), style = MaterialTheme.typography.titleMedium, color = MaterialTheme.colorScheme.primary)
                    state.message?.let { Text(it.text(), style = MaterialTheme.typography.bodyMedium) }
                    Button(onClick = onDone, modifier = Modifier.fillMaxWidth()) { Text(stringResource(R.string.action_done)) }
                }
                RunState.Failed -> {
                    Text(stringResource(R.string.progress_stopped), style = MaterialTheme.typography.titleMedium, color = MaterialTheme.colorScheme.error)
                    p.error?.let { Text(it.text(), style = MaterialTheme.typography.bodyLarge) }
                    Text(
                        stringResource(R.string.progress_failed_hint),
                        style = MaterialTheme.typography.bodyMedium,
                    )
                    Button(onClick = onDone, modifier = Modifier.fillMaxWidth()) { Text(stringResource(R.string.action_done)) }
                }
            }
        }
    }
}

/** A plural form needs an Int; a count past it takes the same form as the largest Int. */
private fun Long.toPluralCount(): Int = coerceIn(0L, Int.MAX_VALUE.toLong()).toInt()

const val REPO_URL = "https://github.com/xevrion/hatchzip"
const val HATCH_URL = "https://github.com/Xnick417x/hatchzip-android"

/** Who ported HatchZip to Android first and ran the phone probes (docs/android.md). */
const val HATCH_AUTHOR = "@Xnick417x"

@Composable
fun AboutScreen(version: String, onLicenseTexts: () -> Unit, onBack: () -> Unit) {
    val uri = LocalUriHandler.current
    Page(stringResource(R.string.about_title)) { padding ->
        Column(
            modifier = Modifier
                .fillMaxSize()
                .padding(padding)
                .padding(16.dp)
                .verticalScroll(rememberScrollState()),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            Text(stringResource(R.string.app_name), style = MaterialTheme.typography.titleLarge, modifier = Heading)
            Text(stringResource(R.string.about_version, version), style = MaterialTheme.typography.bodyMedium)
            Text(stringResource(R.string.about_summary), style = MaterialTheme.typography.bodyLarge)
            Text(stringResource(R.string.about_permissions), style = MaterialTheme.typography.bodyLarge)
            Text(stringResource(R.string.about_license), style = MaterialTheme.typography.bodyMedium)
            TextButton(onClick = { open(uri, REPO_URL) }) { Text(REPO_URL.removePrefix("https://")) }

            Text(stringResource(R.string.about_thanks), style = MaterialTheme.typography.titleMedium, modifier = Heading)
            Text(stringResource(R.string.about_credits, HATCH_AUTHOR), style = MaterialTheme.typography.bodyLarge)
            TextButton(onClick = { open(uri, HATCH_URL) }) { Text(HATCH_URL.removePrefix("https://")) }

            Text(stringResource(R.string.about_licenses), style = MaterialTheme.typography.titleMedium, modifier = Heading)
            Text(stringResource(R.string.about_licenses_intro), style = MaterialTheme.typography.bodyMedium)
            Text(stringResource(R.string.about_rust), style = MaterialTheme.typography.titleSmall, modifier = Heading)
            RUST_CRATES.forEach { NoticeRow(it) }
            Text(stringResource(R.string.about_android_libs), style = MaterialTheme.typography.titleSmall, modifier = Heading)
            JAVA_LIBRARIES.forEach { NoticeRow(it) }
            OutlinedButton(onClick = onLicenseTexts) { Text(stringResource(R.string.about_license_texts)) }

            OutlinedButton(onClick = onBack) { Text(stringResource(R.string.action_back)) }
        }
    }
}

@Composable
private fun NoticeRow(notice: Notice) {
    Column(Modifier.semantics(mergeDescendants = true) {}) {
        Text(notice.name, style = MaterialTheme.typography.bodyMedium)
        Text(notice.license, style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
    }
}

/** A phone with no browser has nothing to open a link with; the link text stays readable. */
private fun open(uri: UriHandler, url: String) {
    runCatching { uri.openUri(url) }
}

/**
 * The licence texts from assets/licenses.txt (ci/licenses.py), one item per
 * library. The file is close to a megabyte, so it is read off the main thread.
 */
@Composable
fun LicenseTextsScreen() {
    val context = LocalContext.current
    val sections by produceState<List<String>?>(null) {
        value = withContext(Dispatchers.IO) {
            context.assets.open(LICENSE_TEXTS).bufferedReader().use { it.readText() }.split(Regex("\n(?=== )"))
        }
    }
    Page(stringResource(R.string.about_license_texts)) { padding ->
        val loaded = sections
        if (loaded == null) {
            Box(Modifier.fillMaxSize().padding(padding), contentAlignment = Alignment.Center) { CircularProgressIndicator() }
        } else {
            LazyColumn(
                modifier = Modifier.fillMaxSize().padding(padding),
                contentPadding = PaddingValues(16.dp),
                verticalArrangement = Arrangement.spacedBy(16.dp),
            ) {
                items(loaded) { Text(it.trim(), style = MaterialTheme.typography.bodySmall) }
            }
        }
    }
}

const val LICENSE_TEXTS = "licenses.txt"
