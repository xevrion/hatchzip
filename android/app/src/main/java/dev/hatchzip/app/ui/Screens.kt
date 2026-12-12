package dev.hatchzip.app.ui

import androidx.compose.foundation.layout.Arrangement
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
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.Card
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Scaffold
import androidx.compose.material3.SnackbarHost
import androidx.compose.material3.SnackbarHostState
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TopAppBar
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.remember
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalUriHandler
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import dev.hatchzip.app.engine.ErrorKind
import dev.hatchzip.app.engine.RunState
import dev.hatchzip.app.engine.UnfinishedRun

@OptIn(ExperimentalMaterial3Api::class)
@Composable
private fun Page(
    title: String,
    actions: @Composable () -> Unit = {},
    snackbar: SnackbarHostState? = null,
    content: @Composable (PaddingValues) -> Unit,
) {
    Scaffold(
        topBar = { TopAppBar(title = { Text(title) }, actions = { actions() }) },
        snackbarHost = { snackbar?.let { SnackbarHost(it) } },
        content = content,
    )
}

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
) {
    state.forgetting?.let { run ->
        AlertDialog(
            onDismissRequest = onKeepRun,
            title = { Text("${run.displayName} can't be restored") },
            text = {
                Text(
                    "It was being extracted in place, so part of it is already gone, and it can't be " +
                        "found as it was left. Forgetting the extraction can't be undone: what is left of " +
                        "the archive can no longer be recovered. The files already extracted stay in " +
                        "Download/HatchZip. If you moved the archive, put it back instead, and then restore it.",
                )
            },
            confirmButton = { TextButton(onClick = { onForget(run) }) { Text("Forget") } },
            dismissButton = { TextButton(onClick = onKeepRun) { Text("Keep") } },
        )
    }
    val snackbar = remember { SnackbarHostState() }
    LaunchedEffect(state.message) {
        state.message?.let {
            snackbar.showSnackbar(it)
            onMessageShown()
        }
    }
    Page("HatchZip", actions = { TextButton(onClick = onAbout) { Text("About") } }, snackbar = snackbar) { padding ->
        LazyColumn(
            modifier = Modifier.fillMaxSize().padding(padding),
            contentPadding = PaddingValues(16.dp),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            item {
                Text(
                    "Extract an archive in place: it shrinks as the files come out, so you only need space for the files.",
                    style = MaterialTheme.typography.bodyLarge,
                )
            }
            item {
                Button(onClick = onPick, modifier = Modifier.fillMaxWidth()) { Text("Pick an archive") }
            }
            if (state.runs.isNotEmpty()) {
                item {
                    Text(
                        "Unfinished",
                        style = MaterialTheme.typography.titleMedium,
                        modifier = Modifier.padding(top = 12.dp),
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
            Text(run.displayName, style = MaterialTheme.typography.titleMedium)
            val fraction = if (run.bytesTotal > 0) run.bytesDone.toFloat() / run.bytesTotal else 0f
            Text(
                "${formatBytes(run.bytesDone)} of ${formatBytes(run.bytesTotal)} out (${formatPercent(fraction)})",
                style = MaterialTheme.typography.bodyMedium,
            )
            Row(horizontalArrangement = Arrangement.spacedBy(8.dp), modifier = Modifier.padding(top = 8.dp)) {
                Button(onClick = onContinue) { Text("Continue") }
                OutlinedButton(onClick = onRestore) { Text("Restore") }
            }
        }
    }
}

@Composable
fun CheckScreen(state: CheckState, onExtract: () -> Unit, onBack: () -> Unit) {
    Page("Check") { padding ->
        Column(
            modifier = Modifier.fillMaxSize().padding(padding).padding(16.dp).verticalScroll(rememberScrollState()),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            when (state) {
                CheckState.Loading -> Centered { CircularProgressIndicator() }
                is CheckState.Failed -> {
                    Text(state.name, style = MaterialTheme.typography.titleLarge)
                    Text(state.error.message, style = MaterialTheme.typography.bodyLarge)
                    if (state.error.kind == ErrorKind.Refused || state.error.kind == ErrorKind.NotInPlace) {
                        Text("Nothing was changed.", style = MaterialTheme.typography.bodyMedium)
                    }
                    OutlinedButton(onClick = onBack) { Text("Back") }
                }
                is CheckState.Ready -> {
                    val plan = state.plan
                    Text(state.archive.displayName, style = MaterialTheme.typography.titleLarge)
                    Fact("Size", formatBytes(state.archive.sizeBytes))
                    Fact("Output", plan.outputDir)
                    Fact("Space needed", formatBytes(plan.neededBytes))
                    Fact("Free", formatBytes(plan.freeBytes))
                    Verdict(plan.fits, plan.shortBy)
                    if (plan.refusedNames.isNotEmpty()) {
                        Text("Android refuses these names, so nothing was changed:", style = MaterialTheme.typography.bodyMedium)
                        plan.refusedNames.forEach { Text(it, style = MaterialTheme.typography.bodySmall) }
                    }
                    if (plan.solidBlockBound) {
                        Text(
                            "One large block in this archive can only be freed once it is fully out.",
                            style = MaterialTheme.typography.bodyMedium,
                        )
                    }
                    if (plan.archiveKeptWhole) {
                        Text("This archive stays whole until the end.", style = MaterialTheme.typography.bodyMedium)
                    }
                    Spacer(Modifier.height(8.dp))
                    Button(
                        onClick = onExtract,
                        enabled = plan.fits && !state.starting,
                        modifier = Modifier.fillMaxWidth(),
                    ) { Text("Extract") }
                    OutlinedButton(onClick = onBack, modifier = Modifier.fillMaxWidth()) { Text("Back") }
                }
            }
        }
    }
}

@Composable
private fun Centered(content: @Composable () -> Unit) {
    Column(Modifier.fillMaxWidth().padding(32.dp), horizontalAlignment = Alignment.CenterHorizontally) { content() }
}

@Composable
private fun Fact(label: String, value: String) {
    Column {
        Text(label, style = MaterialTheme.typography.labelMedium, color = MaterialTheme.colorScheme.onSurfaceVariant)
        Text(value, style = MaterialTheme.typography.bodyLarge)
    }
}

@Composable
private fun Verdict(fits: Boolean, shortBy: Long) {
    val (text, color) = if (fits) {
        "Fits" to MaterialTheme.colorScheme.primary
    } else if (shortBy > 0) {
        "Needs ${formatBytes(shortBy)} more" to MaterialTheme.colorScheme.error
    } else {
        "Can't be extracted" to MaterialTheme.colorScheme.error
    }
    Text(text, style = MaterialTheme.typography.titleMedium, fontWeight = FontWeight.SemiBold, color = color)
}

@Composable
fun ProgressScreen(state: ProgressState, onPause: () -> Unit, onDone: () -> Unit) {
    val p = state.progress
    Page("Extracting") { padding ->
        Column(
            modifier = Modifier.fillMaxSize().padding(padding).padding(16.dp),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            Text(state.displayName, style = MaterialTheme.typography.titleLarge)
            LinearProgressIndicator(progress = { p.fraction }, modifier = Modifier.fillMaxWidth())
            Text(
                "${formatPercent(p.fraction)}, ${formatBytes(p.bytesDone)} of ${formatBytes(p.bytesTotal)}",
                style = MaterialTheme.typography.bodyLarge,
            )
            Text("${p.filesDone} of ${p.filesTotal} files", style = MaterialTheme.typography.bodyMedium)
            Text("${formatBytes(p.bytesFreed)} freed", style = MaterialTheme.typography.bodyMedium)
            Text("Into ${state.outputDir}", style = MaterialTheme.typography.bodySmall)
            Spacer(Modifier.height(8.dp))
            when (p.state) {
                RunState.Running -> OutlinedButton(
                    onClick = onPause,
                    enabled = !state.pausing,
                    modifier = Modifier.fillMaxWidth(),
                ) { Text(if (state.pausing) "Pausing" else "Pause") }
                RunState.Paused -> {
                    Text(
                        "Paused. Continue it from the start screen. Uninstalling the app now would lose the record of this run.",
                        style = MaterialTheme.typography.bodyMedium,
                    )
                    Button(onClick = onDone, modifier = Modifier.fillMaxWidth()) { Text("Done") }
                }
                RunState.Finished -> {
                    Text("Finished", style = MaterialTheme.typography.titleMedium, color = MaterialTheme.colorScheme.primary)
                    state.message?.let { Text(it, style = MaterialTheme.typography.bodyMedium) }
                    Button(onClick = onDone, modifier = Modifier.fillMaxWidth()) { Text("Done") }
                }
                RunState.Failed -> {
                    Text("Stopped", style = MaterialTheme.typography.titleMedium, color = MaterialTheme.colorScheme.error)
                    p.error?.let { Text(it.message, style = MaterialTheme.typography.bodyLarge) }
                    Text(
                        "What is already out is kept. Continue or restore the archive from the start screen.",
                        style = MaterialTheme.typography.bodyMedium,
                    )
                    Button(onClick = onDone, modifier = Modifier.fillMaxWidth()) { Text("Done") }
                }
            }
        }
    }
}

@Composable
fun AboutScreen(version: String, onBack: () -> Unit) {
    val uri = LocalUriHandler.current
    Page("About") { padding ->
        Column(
            modifier = Modifier.fillMaxSize().padding(padding).padding(16.dp).verticalScroll(rememberScrollState()),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            Text("HatchZip $version", style = MaterialTheme.typography.titleLarge)
            Text(
                "Extracts archives in place. No storage permission, no network access.",
                style = MaterialTheme.typography.bodyLarge,
            )
            TextButton(onClick = { uri.openUri("https://github.com/xevrion/hatchzip") }) {
                Text("github.com/xevrion/hatchzip")
            }
            Text("Thanks", style = MaterialTheme.typography.titleMedium)
            Text(
                "Hatch, an unofficial Android port of HatchZip by Xnick417x, showed early that the engine runs on " +
                    "Android. Xnick417x also ran the storage measurements this app is designed on.",
                style = MaterialTheme.typography.bodyLarge,
            )
            TextButton(onClick = { uri.openUri("https://github.com/Xnick417x/hatchzip-android") }) {
                Text("github.com/Xnick417x/hatchzip-android")
            }
            Text("Licensed under MIT or Apache-2.0.", style = MaterialTheme.typography.bodyMedium)
            OutlinedButton(onClick = onBack) { Text("Back") }
        }
    }
}
