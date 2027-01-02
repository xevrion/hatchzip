package dev.hatchzip.app.ui

import android.content.Intent
import android.provider.Settings
import android.view.HapticFeedbackConstants
import androidx.compose.animation.AnimatedContent
import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.EnterTransition
import androidx.compose.animation.ExitTransition
import androidx.compose.animation.core.Animatable
import androidx.compose.animation.core.FastOutSlowInEasing
import androidx.compose.animation.core.Spring
import androidx.compose.animation.core.spring
import androidx.compose.animation.core.tween
import androidx.compose.animation.expandVertically
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.animation.scaleIn
import androidx.compose.animation.shrinkVertically
import androidx.compose.animation.togetherWith
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ColumnScope
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.aspectRatio
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.SnackbarHostState
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.produceState
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.StrokeCap
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalUriHandler
import androidx.compose.ui.platform.LocalView
import androidx.compose.ui.platform.UriHandler
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.res.pluralStringResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.input.PasswordVisualTransformation
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import dev.hatchzip.app.ProState
import dev.hatchzip.app.Queue
import dev.hatchzip.app.R
import dev.hatchzip.app.engine.ErrorKind
import dev.hatchzip.app.engine.Progress
import dev.hatchzip.app.engine.RunState
import dev.hatchzip.app.engine.UnfinishedRun
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import java.util.Locale

/** A scrolling column of screen content, centred and no wider than [MaxContent]. */
@Composable
internal fun Body(padding: PaddingValues, content: @Composable ColumnScope.() -> Unit) {
    Box(
        Modifier.fillMaxSize().padding(padding).verticalScroll(rememberScrollState()),
        contentAlignment = Alignment.TopCenter,
    ) {
        Column(
            Modifier.widthIn(max = MaxContent).fillMaxWidth().padding(horizontal = 16.dp, vertical = 8.dp),
            verticalArrangement = Arrangement.spacedBy(16.dp),
            content = content,
        )
    }
}

// Start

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
    onRestorePassword: (String) -> Unit = {},
    onCancelRestorePassword: () -> Unit = {},
    /** A queue that started and is not cleared yet: going, paused or finished. */
    queue: Queue? = null,
    onOpenQueue: () -> Unit = {},
    onContinueQueue: () -> Unit = {},
    onSeePro: () -> Unit = {},
    onDismissPro: () -> Unit = {},
    onPack: (() -> Unit)? = null,
    packActions: (@Composable () -> Unit)? = null,
) {
    state.askPro?.let { count ->
        AlertDialog(
            onDismissRequest = onDismissPro,
            icon = { Icon(painterResource(R.drawable.ic_inventory_2), contentDescription = null) },
            title = { Text(stringResource(R.string.queue_pro_title)) },
            text = { Text(pluralStringResource(R.plurals.queue_pro_text, count, count)) },
            confirmButton = { TextButton(onClick = onSeePro) { Text(stringResource(R.string.queue_pro_see)) } },
            dismissButton = { TextButton(onClick = onDismissPro) { Text(stringResource(R.string.action_cancel)) } },
        )
    }
    state.askPassword?.let { ask -> RestorePasswordDialog(ask, onRestorePassword, onCancelRestorePassword) }
    state.askFolder?.let { (name) ->
        AlertDialog(
            onDismissRequest = onSkipFolder,
            icon = { Icon(painterResource(R.drawable.ic_folder_open), contentDescription = null) },
            title = { Text(stringResource(R.string.split_folder_title, name)) },
            text = { Text(stringResource(R.string.split_folder_text)) },
            confirmButton = { TextButton(onClick = onChooseFolder) { Text(stringResource(R.string.split_folder_choose)) } },
            dismissButton = { TextButton(onClick = onSkipFolder) { Text(stringResource(R.string.split_folder_cancel)) } },
        )
    }
    state.forgetting?.let { run ->
        AlertDialog(
            onDismissRequest = onKeepRun,
            icon = { Icon(painterResource(R.drawable.ic_error), contentDescription = null) },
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
    Page(
        title = stringResource(R.string.app_name),
        brand = true,
        actions = {
            IconButton(onClick = onAbout) {
                Icon(painterResource(R.drawable.ic_info), contentDescription = stringResource(R.string.home_about))
            }
        },
        snackbar = snackbar,
        bottomBar = {
            BottomActions {
                onPack?.let {
                    BigButton(stringResource(R.string.pack_folder), it, icon = R.drawable.ic_inventory_2,
                        emphasis = Emphasis.Tonal, enabled = !state.opening)
                }
                BigButton(
                    stringResource(R.string.home_pick),
                    onPick,
                    icon = R.drawable.ic_folder_zip,
                    enabled = !state.opening,
                    busy = state.opening,
                )
            }
        },
    ) { padding ->
        LazyColumn(
            modifier = Modifier.fillMaxSize(),
            contentPadding = PaddingValues(
                start = 16.dp,
                end = 16.dp,
                top = padding.calculateTopPadding() + 4.dp,
                bottom = padding.calculateBottomPadding() + 16.dp,
            ),
            verticalArrangement = Arrangement.spacedBy(16.dp),
            horizontalAlignment = Alignment.CenterHorizontally,
        ) {
            val width = Modifier.widthIn(max = MaxContent).fillMaxWidth()
            // A fixed first item: the list keeps its first visible item in
            // place, so runs listed a moment after the hero would otherwise
            // be inserted above the screen, out of sight.
            item(key = "top") { Spacer(Modifier.height(1.dp)) }
            if (packActions != null) item(key = "pack") { packActions() }
            if (queue != null && queue.started) {
                item(key = "queue") {
                    QueueCard(queue, onOpenQueue, onContinueQueue, if (LocalStill.current) width else width.animateItem())
                }
            }
            if (state.runs.isNotEmpty()) {
                item(key = "unfinished") {
                    Text(
                        stringResource(R.string.home_unfinished),
                        style = MaterialTheme.typography.titleMedium,
                        color = MaterialTheme.colorScheme.primary,
                        modifier = width.padding(start = 4.dp, top = 4.dp).then(Heading),
                    )
                }
                items(state.runs, key = { it.run.id }) { run ->
                    RunCard(
                        run,
                        onContinue = { onContinue(run) },
                        onRestore = { onRestore(run) },
                        modifier = if (LocalStill.current) width else width.animateItem(),
                    )
                }
            } else if (queue?.started != true) {
                item(key = "hero") { Hero(width) }
            }
            item(key = "how") { HowItWorks(width) }
        }
    }
}

/** A queue on the Start screen: where it stands, and Continue for a paused one. */
@Composable
private fun QueueCard(queue: Queue, onOpen: () -> Unit, onContinue: () -> Unit, modifier: Modifier = Modifier) {
    val colors = MaterialTheme.colorScheme
    Surface(onClick = onOpen, modifier = modifier, shape = MaterialTheme.shapes.extraLarge, color = colors.surfaceContainerHigh) {
        Column(Modifier.padding(20.dp), verticalArrangement = Arrangement.spacedBy(14.dp)) {
            Row(verticalAlignment = Alignment.CenterVertically) {
                IconBadge(R.drawable.ic_inventory_2, colors.primaryContainer, colors.onPrimaryContainer, size = 44)
                Spacer(Modifier.width(16.dp))
                Column(Modifier.weight(1f)) {
                    Text(
                        stringResource(
                            when {
                                queue.finished -> R.string.queue_finished_title
                                queue.paused -> R.string.queue_paused_title
                                else -> R.string.progress_title
                            },
                        ),
                        style = MaterialTheme.typography.titleMedium,
                        modifier = Heading,
                    )
                    Text(
                        stringResource(R.string.queue_position, queue.position, queue.total),
                        style = MaterialTheme.typography.bodyMedium.tabular(),
                        color = colors.onSurfaceVariant,
                    )
                }
            }
            FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                Pill(pluralStringResource(R.plurals.queue_count_extracted, queue.extracted, queue.extracted), colors.tertiaryContainer, colors.onTertiaryContainer)
                if (queue.skipped > 0) {
                    Pill(pluralStringResource(R.plurals.queue_count_skipped, queue.skipped, queue.skipped), colors.errorContainer, colors.onErrorContainer)
                }
            }
            if (queue.waitingToContinue) {
                Button(onClick = onContinue, contentPadding = PaddingValues(8.dp), modifier = Modifier.fillMaxWidth().heightIn(min = 48.dp)) {
                    Icon(painterResource(R.drawable.ic_play_arrow), contentDescription = null, modifier = Modifier.size(18.dp))
                    Spacer(Modifier.width(8.dp))
                    Text(stringResource(R.string.action_continue))
                }
            } else {
                OutlinedButton(onClick = onOpen, contentPadding = PaddingValues(8.dp), modifier = Modifier.fillMaxWidth().heightIn(min = 48.dp)) {
                    Text(stringResource(R.string.queue_open))
                }
            }
        }
    }
}

@Composable
private fun Hero(modifier: Modifier) {
    Column(modifier.padding(horizontal = 8.dp), verticalArrangement = Arrangement.spacedBy(16.dp)) {
        InPlaceHero(stringResource(R.string.home_hero_description), Modifier.fillMaxWidth())
        Text(
            stringResource(R.string.home_hero_title),
            style = MaterialTheme.typography.displaySmall,
            modifier = Heading,
        )
        Text(
            stringResource(R.string.home_intro),
            style = MaterialTheme.typography.bodyLarge,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
    }
}

@Composable
private fun HowItWorks(modifier: Modifier) {
    val colors = MaterialTheme.colorScheme
    Column(modifier.padding(8.dp), verticalArrangement = Arrangement.spacedBy(12.dp)) {
        Text(stringResource(R.string.home_how), style = MaterialTheme.typography.titleMedium, modifier = Heading)
        Step(R.drawable.ic_folder_zip, stringResource(R.string.home_step_pick), colors.primaryContainer, colors.onPrimaryContainer)
        Step(R.drawable.ic_hard_drive, stringResource(R.string.home_step_check), colors.secondaryContainer, colors.onSecondaryContainer)
        Step(R.drawable.ic_unarchive, stringResource(R.string.home_step_extract), colors.tertiaryContainer, colors.onTertiaryContainer)
    }
}

@Composable
private fun Step(icon: Int, text: String, container: androidx.compose.ui.graphics.Color, content: androidx.compose.ui.graphics.Color) {
    Row(Modifier.semantics(mergeDescendants = true) {}, verticalAlignment = Alignment.CenterVertically) {
        IconBadge(icon, container, content)
        Spacer(Modifier.width(16.dp))
        Text(text, style = MaterialTheme.typography.bodyLarge, modifier = Modifier.weight(1f))
    }
}

@Composable
private fun RunCard(run: UnfinishedRun, onContinue: () -> Unit, onRestore: () -> Unit, modifier: Modifier = Modifier) {
    val fraction = if (run.bytesTotal > 0) run.bytesDone.toFloat() / run.bytesTotal else 0f
    Surface(modifier, shape = MaterialTheme.shapes.extraLarge, color = MaterialTheme.colorScheme.surfaceContainerHigh) {
        Column(Modifier.padding(20.dp), verticalArrangement = Arrangement.spacedBy(14.dp)) {
            Row(verticalAlignment = Alignment.CenterVertically) {
                Crate(1f - fraction, Modifier.size(44.dp).shared("crate:${run.displayName}"))
                Spacer(Modifier.width(16.dp))
                Column(Modifier.weight(1f)) {
                    Text(
                        run.displayName,
                        style = MaterialTheme.typography.titleMedium,
                        maxLines = 2,
                        overflow = TextOverflow.Ellipsis,
                        modifier = Heading,
                    )
                    Text(
                        stringResource(R.string.run_out, formatBytes(run.bytesDone, appLocale()), formatBytes(run.bytesTotal, appLocale()), formatPercent(fraction, appLocale())),
                        style = MaterialTheme.typography.bodyMedium,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                    // Space given back is its own number: a kept archive, or a
                    // solid block not cut yet, frees nothing while files come out.
                    if (run.bytesFreed > 0) {
                        Text(
                            stringResource(R.string.progress_freed, formatBytes(run.bytesFreed, appLocale())),
                            style = MaterialTheme.typography.bodyMedium,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                    }
                }
            }
            LinearProgressIndicator(
                progress = { fraction },
                modifier = Modifier.fillMaxWidth().height(8.dp),
                strokeCap = StrokeCap.Round,
            )
            val stack = LocalDensity.current.fontScale > 1.25f
            FlowRow(
                horizontalArrangement = Arrangement.spacedBy(8.dp),
                verticalArrangement = Arrangement.spacedBy(8.dp),
                maxItemsInEachRow = if (stack) 1 else 2,
            ) {
                // Named by run, so "Continue" says which of several it is.
                val continueRun = stringResource(R.string.run_continue, run.displayName)
                val restoreRun = stringResource(R.string.run_restore, run.displayName)
                Button(
                    onClick = onContinue,
                    contentPadding = PaddingValues(8.dp),
                    modifier = Modifier.weight(1f).heightIn(min = 48.dp).semantics { contentDescription = continueRun },
                ) {
                    Icon(painterResource(R.drawable.ic_play_arrow), contentDescription = null, modifier = Modifier.size(18.dp))
                    Spacer(Modifier.width(8.dp))
                    Text(stringResource(R.string.action_continue))
                }
                OutlinedButton(
                    onClick = onRestore,
                    contentPadding = PaddingValues(8.dp),
                    modifier = Modifier.weight(1f).heightIn(min = 48.dp).semantics { contentDescription = restoreRun },
                ) {
                    Icon(painterResource(R.drawable.ic_history), contentDescription = null, modifier = Modifier.size(18.dp))
                    Spacer(Modifier.width(8.dp))
                    Text(stringResource(R.string.action_restore))
                }
            }
        }
    }
}

// Check

/** The archive at the top of Check and of the run: its crate, name, type and size. */
@Composable
private fun ArchiveHeader(name: String, size: Long?, kept: Boolean = false) {
    Row(verticalAlignment = Alignment.CenterVertically) {
        Box {
            Crate(1f, Modifier.size(60.dp).shared("crate:$name"))
            if (kept) {
                IconBadge(
                    R.drawable.ic_lock,
                    MaterialTheme.colorScheme.inverseSurface,
                    MaterialTheme.colorScheme.inverseOnSurface,
                    modifier = Modifier.align(Alignment.BottomEnd),
                    size = 28,
                )
            }
        }
        Spacer(Modifier.width(12.dp))
        Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(6.dp)) {
            Text(name, style = MaterialTheme.typography.headlineSmall, maxLines = 3, overflow = TextOverflow.Ellipsis, modifier = Heading)
            Row(verticalAlignment = Alignment.CenterVertically) {
                kindOf(name)?.let {
                    Pill(it)
                    Spacer(Modifier.width(8.dp))
                }
                if (size != null) {
                    Text(formatBytes(size, appLocale()), style = MaterialTheme.typography.bodyMedium.tabular(), color = MaterialTheme.colorScheme.onSurfaceVariant)
                }
            }
        }
    }
}

/** The archive's type from its name, as people know it: ZIP, 7Z, TAR.GZ. */
private fun kindOf(name: String): String? {
    val lower = name.lowercase(Locale.ROOT)
    val ext = listOf("tar.gz", "tar.bz2", "tar.xz", "tar.zst").firstOrNull { lower.endsWith(".$it") }
        ?: lower.substringAfterLast('.', "").takeIf { it.isNotEmpty() && it.length <= 4 && it != lower }
    return ext?.uppercase(Locale.ROOT)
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
    val context = LocalContext.current
    Page(
        title = stringResource(R.string.check_title),
        onBack = onBack,
        bottomBar = {
            when (state) {
                is CheckState.Ready -> BottomActions {
                    val plan = state.plan
                    if (!plan.fits && plan.shortBy > 0) {
                        BigButton(
                            stringResource(R.string.check_free_up),
                            onClick = {
                                runCatching {
                                    context.startActivity(Intent(Settings.ACTION_INTERNAL_STORAGE_SETTINGS).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK))
                                }
                            },
                            icon = R.drawable.ic_cleaning_services,
                            emphasis = Emphasis.Tonal,
                        )
                    }
                    BigButton(
                        stringResource(R.string.action_extract),
                        onExtract,
                        icon = R.drawable.ic_unarchive,
                        enabled = plan.fits && !state.starting && !state.choosingFolder && !state.outputGrantLost,
                        busy = state.starting,
                    )
                }
                is CheckState.Failed -> BottomActions {
                    BigButton(stringResource(R.string.action_back), onBack, emphasis = Emphasis.Tonal)
                }
                else -> {}
            }
        },
    ) { padding ->
        Body(padding) {
            when (state) {
                CheckState.Loading -> Box(Modifier.fillMaxWidth().height(320.dp), contentAlignment = Alignment.Center) {
                    CircularProgressIndicator()
                }
                is CheckState.Failed -> Refused(state)
                is CheckState.NeedsPassword -> PasswordPrompt(state, onPassword)
                is CheckState.Ready -> Ready(state, onChooseFolder, onDefaultFolder)
            }
        }
    }
}

@Composable
private fun ColumnScope.Refused(state: CheckState.Failed) {
    val res = LocalContext.current.resources
    val lines = Message.Failed(state.error).lines({ it.resolve(res) }, { res.getString(it) })
    ArchiveHeader(state.name, size = null)
    Section(color = MaterialTheme.colorScheme.errorContainer) {
        IconBadge(R.drawable.ic_error, MaterialTheme.colorScheme.error, MaterialTheme.colorScheme.onError, size = 48)
        Text(
            lines.firstOrNull().orEmpty(),
            style = MaterialTheme.typography.titleLarge,
            color = MaterialTheme.colorScheme.onErrorContainer,
            modifier = Announced,
        )
        if (state.error.kind == ErrorKind.Refused || state.error.kind == ErrorKind.NotInPlace) {
            InfoRow(
                R.drawable.ic_check_circle,
                stringResource(R.string.check_nothing_changed),
                tint = MaterialTheme.colorScheme.onErrorContainer,
                color = MaterialTheme.colorScheme.onErrorContainer,
            )
        }
    }
    Details(lines.drop(1))
}

@Composable
private fun ColumnScope.Ready(state: CheckState.Ready, onChooseFolder: () -> Unit, onDefaultFolder: () -> Unit) {
    val plan = state.plan
    val locale = appLocale()
    val colors = MaterialTheme.colorScheme
    val kept = state.sharedReadOnly || plan.keptForOtherVolume || plan.keptNotInPlace
    ArchiveHeader(state.archive.displayName, state.archive.sizeBytes, kept)

    // The verdict, and the space it rests on.
    Section {
        val (verdict, tone) = when {
            plan.fits -> stringResource(R.string.check_fits) to colors.tertiary
            plan.shortBy > 0 -> stringResource(R.string.check_needs_more, formatBytes(plan.shortBy, locale)) to colors.error
            else -> stringResource(R.string.check_cannot) to colors.error
        }
        Row(verticalAlignment = Alignment.CenterVertically) {
            Icon(
                painterResource(if (plan.fits) R.drawable.ic_check_circle else R.drawable.ic_error),
                contentDescription = null,
                tint = tone,
                modifier = Modifier.size(28.dp),
            )
            Spacer(Modifier.width(12.dp))
            Text(verdict, style = MaterialTheme.typography.headlineSmall, color = tone, modifier = Announced)
        }
        val scale = maxOf(plan.freeBytes, plan.neededBytes, plan.normalNeedsBytes, 1L).toFloat()
        SpaceBar(
            stringResource(R.string.check_compare_hatchzip),
            formatBytes(plan.neededBytes, locale),
            plan.neededBytes / scale,
            if (plan.fits) colors.primary else colors.error,
            prominent = true,
        )
        if (plan.normalNeedsBytes > plan.neededBytes) {
            SpaceBar(
                stringResource(R.string.check_compare_other),
                formatBytes(plan.normalNeedsBytes, locale),
                plan.normalNeedsBytes / scale,
                colors.outline,
            )
        }
        SpaceBar(stringResource(R.string.check_free), formatBytes(plan.freeBytes, locale), plan.freeBytes / scale, colors.tertiary)
    }

    // Keep the path visible even on short displays.
    Column(Modifier.padding(horizontal = 4.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
        Row(verticalAlignment = Alignment.Top) {
            IconBadge(R.drawable.ic_folder_open, colors.secondaryContainer, colors.onSecondaryContainer)
            Spacer(Modifier.width(16.dp))
            Fact(stringResource(R.string.check_output), plan.outputDir, Modifier.weight(1f))
        }
        if (state.canChooseFolder) {
            FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                OutlinedButton(onClick = onChooseFolder, enabled = !state.choosingFolder && !state.starting) {
                    Text(stringResource(R.string.check_choose_folder))
                }
                if (state.folderChosen) {
                    TextButton(onClick = onDefaultFolder, enabled = !state.choosingFolder && !state.starting) {
                        Text(stringResource(R.string.check_default_folder))
                    }
                }
            }
        }
        val problem = colors.error
        if (state.outputGrantLost) InfoRow(R.drawable.ic_error, stringResource(R.string.check_output_grant_lost), Announced, problem)
        if (state.folderUnwritable) InfoRow(R.drawable.ic_error, stringResource(R.string.check_folder_unwritable), Announced, problem)
        state.folderNeeded?.let { InfoRow(R.drawable.ic_error, stringResource(R.string.check_choose_that_folder, it), Announced, problem) }
        state.folderError?.let { InfoRow(R.drawable.ic_error, it.text(), Announced, problem) }
    }

    // What happens to the archive, said every time.
    Section(color = if (kept) colors.secondaryContainer else colors.primaryContainer) {
        InfoRow(
            if (kept) R.drawable.ic_lock else R.drawable.ic_unarchive,
            stringResource(if (kept) R.string.check_archive_kept else R.string.check_archive_removed),
            tint = if (kept) colors.onSecondaryContainer else colors.onPrimaryContainer,
            color = if (kept) colors.onSecondaryContainer else colors.onPrimaryContainer,
        )
        // What a phone switching off halfway means, said once the archive is about
        // to be used up: when it doesn't fit, what is in the way matters more.
        if (!kept && plan.fits) {
            InfoRow(
                R.drawable.ic_history,
                stringResource(R.string.check_crash_safety),
                tint = colors.onPrimaryContainer,
                color = colors.onPrimaryContainer,
            )
        }
    }
    val notes = buildList {
        if (plan.solidBlockBound) add(stringResource(R.string.check_solid_block))
        if (plan.fileBoundBytes > 0 && plan.shortBy > 0) {
            val size = formatBytes(plan.fileBoundBytes, locale)
            val short = formatBytes(plan.shortBy, locale)
            add(
                if (plan.fileBoundParts > 1) {
                    pluralStringResource(R.plurals.check_file_bound_parts, plan.fileBoundParts, size, plan.fileBoundParts, short)
                } else {
                    stringResource(R.string.check_file_bound, size, short)
                },
            )
        }
        if (state.sharedReadOnly) add(stringResource(R.string.check_kept_shared))
        if (plan.keptForOtherVolume) add(stringResource(R.string.check_kept_other_volume))
        if (plan.keptNotInPlace) add(stringResource(R.string.check_kept_not_in_place))
        if (plan.archiveKeptWhole) add(stringResource(R.string.check_kept_whole))
    }
    if (notes.isNotEmpty() || plan.refusedNames.isNotEmpty() || plan.renamedCount > 0) {
        Section {
            notes.forEach { InfoRow(R.drawable.ic_info, it) }
            if (plan.renamedCount > 0) {
                InfoRow(R.drawable.ic_info, pluralStringResource(R.plurals.check_renamed_names, plan.renamedCount, plan.renamedCount))
                plan.renamedNames.forEach {
                    Text(
                        stringResource(R.string.check_renamed_name, it.from, it.to),
                        style = MaterialTheme.typography.bodySmall,
                        color = colors.onSurfaceVariant,
                        modifier = Modifier.padding(start = 34.dp),
                    )
                }
            }
            if (plan.refusedNames.isNotEmpty()) {
                InfoRow(R.drawable.ic_error, stringResource(R.string.check_refused_names), tint = colors.error)
                plan.refusedNames.forEach {
                    Text(it, style = MaterialTheme.typography.bodySmall, color = colors.onSurfaceVariant, modifier = Modifier.padding(start = 34.dp))
                }
            }
        }
    }
}

/** Asks for the password a run's restore needs, as [PasswordPrompt] does for a new run. */
@Composable
private fun RestorePasswordDialog(ask: RestorePassword, onPassword: (String) -> Unit, onCancel: () -> Unit) {
    // remember, never rememberSaveable: the password must not reach the
    // saved instance state, which outlives the process.
    var entered by remember(ask) { mutableStateOf("") }
    val submit = { if (entered.isNotEmpty()) onPassword(entered) }
    AlertDialog(
        onDismissRequest = onCancel,
        icon = { Icon(painterResource(R.drawable.ic_lock), contentDescription = null) },
        title = { Text(stringResource(R.string.restore_password_title, ask.run.displayName)) },
        text = {
            Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                Text(
                    stringResource(if (ask.wrong) R.string.check_password_wrong else R.string.check_password_needed),
                    color = if (ask.wrong) MaterialTheme.colorScheme.error else MaterialTheme.colorScheme.onSurface,
                    modifier = Announced,
                )
                OutlinedTextField(
                    value = entered,
                    onValueChange = { entered = it },
                    label = { Text(stringResource(R.string.check_password)) },
                    singleLine = true,
                    isError = ask.wrong,
                    visualTransformation = PasswordVisualTransformation(),
                    keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Password, imeAction = ImeAction.Done),
                    keyboardActions = KeyboardActions(onDone = { submit() }),
                    shape = MaterialTheme.shapes.medium,
                    modifier = Modifier.fillMaxWidth(),
                )
            }
        },
        confirmButton = {
            TextButton(onClick = submit, enabled = entered.isNotEmpty()) { Text(stringResource(R.string.action_continue)) }
        },
        dismissButton = { TextButton(onClick = onCancel) { Text(stringResource(R.string.split_folder_cancel)) } },
    )
}

@Composable
private fun ColumnScope.PasswordPrompt(state: CheckState.NeedsPassword, onPassword: (String) -> Unit) {
    // remember, never rememberSaveable: the password must not reach the
    // saved instance state, which outlives the process.
    var entered by remember(state.archive.handle) { mutableStateOf("") }
    val submit = { if (entered.isNotEmpty() && !state.checking) onPassword(entered) }
    ArchiveHeader(state.archive.displayName, state.archive.sizeBytes)
    Section {
        Row(verticalAlignment = Alignment.CenterVertically) {
            IconBadge(R.drawable.ic_lock, MaterialTheme.colorScheme.primaryContainer, MaterialTheme.colorScheme.onPrimaryContainer)
            Spacer(Modifier.width(16.dp))
            Text(
                stringResource(if (state.wrong) R.string.check_password_wrong else R.string.check_password_needed),
                style = MaterialTheme.typography.titleMedium,
                color = if (state.wrong) MaterialTheme.colorScheme.error else MaterialTheme.colorScheme.onSurface,
                modifier = Modifier.weight(1f).then(Announced),
            )
        }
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
            shape = MaterialTheme.shapes.medium,
            modifier = Modifier.fillMaxWidth(),
        )
        AnimatedVisibility(state.checking, enter = expandVertically() + fadeIn(), exit = shrinkVertically() + fadeOut()) {
            LinearProgressIndicator(modifier = Modifier.fillMaxWidth(), strokeCap = StrokeCap.Round)
        }
        BigButton(
            stringResource(R.string.action_continue),
            onClick = submit,
            icon = R.drawable.ic_lock,
            enabled = entered.isNotEmpty() && !state.checking,
        )
    }
}

// The run

/** Which panel the run screen shows: running and paused share one. */
private enum class Panel { Going, Finished, Failed }

private fun panelOf(state: RunState) = when (state) {
    RunState.Running, RunState.Paused -> Panel.Going
    RunState.Finished -> Panel.Finished
    RunState.Failed -> Panel.Failed
}

@Composable
fun ProgressScreen(state: ProgressState, onPause: () -> Unit, onDone: () -> Unit) {
    val p = state.progress
    val context = LocalContext.current
    val title = stringResource(
        when (p.state) {
            RunState.Running -> R.string.progress_title
            RunState.Paused -> R.string.progress_paused_title
            RunState.Finished -> R.string.progress_finished
            RunState.Failed -> R.string.progress_stopped
        },
    )
    Page(
        title = title,
        onBack = onDone,
        bottomBar = {
            BottomActions {
                when (p.state) {
                    RunState.Running -> BigButton(
                        stringResource(if (state.pausing) R.string.action_pausing else R.string.action_pause),
                        onPause,
                        icon = R.drawable.ic_pause,
                        emphasis = Emphasis.Tonal,
                        enabled = !state.pausing,
                        busy = state.pausing,
                    )
                    RunState.Finished -> {
                        if (folderDocumentUri(state.outputDir) != null) {
                            BigButton(
                                stringResource(R.string.action_open_folder),
                                onClick = { openFolder(context, state.outputDir) },
                                icon = R.drawable.ic_folder_open,
                            )
                            BigButton(stringResource(R.string.action_done), onDone, emphasis = Emphasis.Tonal)
                        } else {
                            BigButton(stringResource(R.string.action_done), onDone)
                        }
                    }
                    RunState.Paused, RunState.Failed -> BigButton(stringResource(R.string.action_done), onDone)
                }
            }
        },
    ) { padding ->
        Body(padding) {
            val still = LocalStill.current
            AnimatedContent(
                targetState = panelOf(p.state),
                transitionSpec = {
                    if (still) {
                        EnterTransition.None togetherWith ExitTransition.None
                    } else {
                        val settle = scaleIn(spring(stiffness = Spring.StiffnessMediumLow), initialScale = 0.92f)
                        (fadeIn(tween(240, delayMillis = 80)) + settle) togetherWith fadeOut(tween(120))
                    }
                },
                label = "panel",
            ) { panel ->
                Column(verticalArrangement = Arrangement.spacedBy(16.dp), horizontalAlignment = Alignment.CenterHorizontally) {
                    when (panel) {
                        Panel.Going -> Going(state)
                        Panel.Finished -> Finished(state)
                        Panel.Failed -> Stopped(state)
                    }
                }
            }
        }
    }
}

/** What is left of the archive: from its size when known, else in step with the files out. */
private fun archiveLeft(p: Progress, archiveBytes: Long): Long =
    if (archiveBytes > 0) (archiveBytes - p.bytesFreed).coerceAtLeast(0) else ((1f - p.fraction) * p.bytesTotal).toLong()

@Composable
private fun Going(state: ProgressState) {
    val p = state.progress
    val locale = appLocale()
    val colors = MaterialTheme.colorScheme
    val left = archiveLeft(p, state.archiveBytes)
    val whole = if (state.archiveBytes > 0) state.archiveBytes else p.bytesTotal
    val remaining = if (whole > 0) left.toFloat() / whole else 1f
    val paused = p.state == RunState.Paused
    Text(
        state.displayName,
        style = MaterialTheme.typography.titleLarge,
        textAlign = TextAlign.Center,
        maxLines = 2,
        overflow = TextOverflow.Ellipsis,
        modifier = Modifier.fillMaxWidth().then(Heading),
    )
    if (paused) {
        Section(color = colors.secondaryContainer) {
            InfoRow(R.drawable.ic_pause, stringResource(R.string.progress_paused), tint = colors.onSecondaryContainer, color = colors.onSecondaryContainer)
        }
    }
    val largeText = LocalDensity.current.fontScale > 1.3f
    ProgressRing(
        fraction = p.fraction,
        remaining = remaining,
        moving = !paused && !state.pausing,
        color = if (paused) colors.outline else colors.primary,
        modifier = Modifier.widthIn(max = 360.dp).fillMaxWidth(if (largeText) 1f else 0.73f).aspectRatio(1f),
        crateModifier = Modifier.shared("crate:${state.displayName}"),
    )
    Text(
        stringResource(R.string.progress_amount, formatBytes(p.bytesDone, locale), formatBytes(p.bytesTotal, locale)),
        style = MaterialTheme.typography.bodyLarge.tabular(),
        color = colors.onSurfaceVariant,
        textAlign = TextAlign.Center,
        modifier = Announced,
    )
    Section {
        val scale = maxOf(whole, p.bytesTotal, 1L).toFloat()
        SpaceBar(stringResource(R.string.label_archive), formatBytes(left, locale), left / scale, colors.primary)
        SpaceBar(stringResource(R.string.label_files), formatBytes(p.bytesDone, locale), p.bytesDone / scale, colors.tertiary)
        FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
            Pill(pluralStringResource(R.plurals.progress_files, p.filesTotal.toPluralCount(), p.filesDone, p.filesTotal))
            Pill(stringResource(R.string.progress_freed, formatBytes(p.bytesFreed, locale)), colors.tertiaryContainer, colors.onTertiaryContainer)
        }
    }
    Where(state.outputDir)
}

@Composable
private fun Where(outputDir: String) {
    InfoRow(
        R.drawable.ic_folder_open,
        stringResource(R.string.progress_into, outputDir),
        tint = MaterialTheme.colorScheme.onSurfaceVariant,
        color = MaterialTheme.colorScheme.onSurfaceVariant,
        modifier = Modifier.padding(horizontal = 4.dp),
    )
}

@Composable
private fun Finished(state: ProgressState) {
    val p = state.progress
    val locale = appLocale()
    val colors = MaterialTheme.colorScheme
    val view = LocalView.current
    val still = LocalStill.current
    LaunchedEffect(Unit) { if (!still) view.performHapticFeedback(HapticFeedbackConstants.CONFIRM) }
    // Leave room for the destination above both actions on short phones.
    val compact = LocalConfiguration.current.screenHeightDp < 700
    SuccessBadge(Modifier.size(if (compact) 88.dp else 144.dp))
    Text(
        pluralStringResource(R.plurals.progress_files_out, p.filesTotal.toPluralCount(), p.filesTotal),
        style = MaterialTheme.typography.displaySmall.tabular(),
        textAlign = TextAlign.Center,
        modifier = Announced,
    )
    Text(
        state.displayName,
        style = MaterialTheme.typography.titleMedium,
        color = colors.onSurfaceVariant,
        textAlign = TextAlign.Center,
        maxLines = 2,
        overflow = TextOverflow.Ellipsis,
        modifier = Modifier.fillMaxWidth().then(Heading),
    )
    Section {
        Where(state.outputDir)
        when {
            p.archiveEmptied -> InfoRow(
                R.drawable.ic_unarchive,
                stringResource(R.string.progress_archive_removed),
                modifier = Modifier.padding(horizontal = 4.dp),
            )
            p.bytesFreed == 0L -> InfoRow(
                R.drawable.ic_lock,
                stringResource(R.string.progress_archive_kept),
                modifier = Modifier.padding(horizontal = 4.dp),
                tint = colors.secondary,
            )
        }
    }
    if (p.bytesFreed > 0) {
        val count = remember { Animatable(if (still) 1f else 0f) }
        LaunchedEffect(p.bytesFreed) { if (!still) count.animateTo(1f, tween(1100, delayMillis = 350, easing = FastOutSlowInEasing)) }
        Section(color = colors.tertiaryContainer) {
            Column(Modifier.fillMaxWidth().semantics(mergeDescendants = true) {}, horizontalAlignment = Alignment.CenterHorizontally) {
                Text(stringResource(R.string.progress_got_back), style = MaterialTheme.typography.labelLarge, color = colors.onTertiaryContainer)
                Text(
                    formatBytes((p.bytesFreed * count.value.toDouble()).toLong(), locale),
                    style = MaterialTheme.typography.displayMedium.tabular(),
                    color = colors.onTertiaryContainer,
                )
            }
        }
    }
    state.message?.let { InfoRow(R.drawable.ic_info, it.text()) }
}

@Composable
private fun Stopped(state: ProgressState) {
    val p = state.progress
    val colors = MaterialTheme.colorScheme
    val res = LocalContext.current.resources
    val lines = p.error?.let { e -> Message.Failed(e).lines({ it.resolve(res) }, { res.getString(it) }) }.orEmpty()
    IconBadge(R.drawable.ic_error, colors.errorContainer, colors.onErrorContainer, size = 112)
    Text(
        state.displayName,
        style = MaterialTheme.typography.titleMedium,
        textAlign = TextAlign.Center,
        maxLines = 2,
        overflow = TextOverflow.Ellipsis,
        modifier = Modifier.fillMaxWidth().then(Heading),
    )
    Section {
        lines.firstOrNull()?.let { Text(it, style = MaterialTheme.typography.bodyLarge, modifier = Announced) }
        InfoRow(R.drawable.ic_check_circle, stringResource(R.string.progress_failed_hint))
        Details(lines.drop(1))
    }
    Where(state.outputDir)
}

/** A plural form needs an Int; a count past it takes the same form as the largest Int. */
private fun Long.toPluralCount(): Int = coerceIn(0L, Int.MAX_VALUE.toLong()).toInt()

// About

const val REPO_URL = "https://github.com/xevrion/hatchzip"

/** Who ported HatchZip to Android first and ran the phone probes (docs/android.md). */
const val HATCH_AUTHOR = "Xnick417x"

@Composable
fun AboutScreen(
    version: String,
    onLicenseTexts: () -> Unit,
    onBack: () -> Unit,
    pro: ProState = ProState(owned = true, sells = false),
    onAppearance: () -> Unit = {},
    onPro: () -> Unit = {},
) {
    val uri = LocalUriHandler.current
    val colors = MaterialTheme.colorScheme
    Page(stringResource(R.string.about_title), onBack = onBack) { padding ->
        Body(padding) {
            Row(verticalAlignment = Alignment.CenterVertically) {
                LogoMark(Modifier.size(64.dp))
                Spacer(Modifier.width(16.dp))
                Column {
                    Text(stringResource(R.string.app_name), style = MaterialTheme.typography.headlineSmall, modifier = Heading)
                    Text(stringResource(R.string.about_version, version), style = MaterialTheme.typography.bodyMedium, color = colors.onSurfaceVariant)
                }
            }
            Section {
                NavRow(R.drawable.ic_palette, stringResource(R.string.appearance_title), stringResource(R.string.appearance_summary), onAppearance)
                if (pro.sells) {
                    val line = if (pro.owned) R.string.pro_summary_owned else R.string.pro_summary
                    NavRow(R.drawable.ic_bolt, stringResource(R.string.pro_title), stringResource(line), onPro)
                }
            }
            Section {
                InfoRow(R.drawable.ic_unarchive, stringResource(R.string.about_summary))
                InfoRow(R.drawable.ic_lock, stringResource(R.string.about_permissions))
                InfoRow(R.drawable.ic_description, stringResource(R.string.about_license))
                TextButton(onClick = { open(uri, REPO_URL) }) { Text(REPO_URL.removePrefix("https://")) }
            }
            Column(Modifier.padding(8.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                Row(verticalAlignment = Alignment.CenterVertically) {
                    Icon(painterResource(R.drawable.ic_favorite), contentDescription = null, tint = colors.primary, modifier = Modifier.size(20.dp))
                    Spacer(Modifier.width(12.dp))
                    Text(stringResource(R.string.about_thanks), style = MaterialTheme.typography.titleMedium, modifier = Heading)
                }
                Text(stringResource(R.string.about_credits, HATCH_AUTHOR), style = MaterialTheme.typography.bodyLarge)
            }
            Column(Modifier.padding(8.dp), verticalArrangement = Arrangement.spacedBy(12.dp)) {
                Text(stringResource(R.string.about_licenses), style = MaterialTheme.typography.titleMedium, modifier = Heading)
                Text(stringResource(R.string.about_licenses_intro), style = MaterialTheme.typography.bodyMedium, color = colors.onSurfaceVariant)
                Text(stringResource(R.string.about_rust), style = MaterialTheme.typography.titleSmall, color = colors.primary, modifier = Heading)
                RUST_CRATES.forEach { NoticeRow(it) }
                Text(stringResource(R.string.about_android_libs), style = MaterialTheme.typography.titleSmall, color = colors.primary, modifier = Heading)
                (JAVA_LIBRARIES + STORE_LIBRARIES).forEach { NoticeRow(it) }
                BigButton(stringResource(R.string.about_license_texts), onLicenseTexts, icon = R.drawable.ic_description, emphasis = Emphasis.Outlined)
                // Play asks for the policy inside the app too. A browser opens
                // it; the app itself still has no internet permission.
                val context = LocalContext.current
                BigButton(
                    stringResource(R.string.about_privacy),
                    { openPrivacyPolicy(context) },
                    icon = R.drawable.ic_lock,
                    emphasis = Emphasis.Outlined,
                )
            }
        }
    }
}

const val PRIVACY_URL = "https://hatchzip.dev/privacy.html"

/** An ACTION_VIEW on the policy page; a phone with no browser does nothing. */
private fun openPrivacyPolicy(context: android.content.Context) {
    runCatching {
        context.startActivity(Intent(Intent.ACTION_VIEW, android.net.Uri.parse(PRIVACY_URL)).addCategory(Intent.CATEGORY_BROWSABLE))
    }
}

@Composable
private fun NoticeRow(notice: Notice) {
    Row(Modifier.fillMaxWidth().semantics(mergeDescendants = true) {}, verticalAlignment = Alignment.CenterVertically) {
        Text(notice.name, style = MaterialTheme.typography.bodyMedium, modifier = Modifier.weight(1f))
        Spacer(Modifier.width(12.dp))
        Text(notice.license, style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant, textAlign = TextAlign.End)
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
fun LicenseTextsScreen(onBack: () -> Unit = {}) {
    val context = LocalContext.current
    val sections by produceState<List<String>?>(null) {
        value = withContext(Dispatchers.IO) {
            context.assets.open(LICENSE_TEXTS).bufferedReader().use { it.readText() }.split(Regex("\n(?=== )"))
        }
    }
    Page(stringResource(R.string.about_license_texts), onBack = onBack) { padding ->
        val loaded = sections
        if (loaded == null) {
            Box(Modifier.fillMaxSize().padding(padding), contentAlignment = Alignment.Center) { CircularProgressIndicator() }
        } else {
            LazyColumn(
                modifier = Modifier.fillMaxSize().padding(padding),
                contentPadding = PaddingValues(16.dp),
                verticalArrangement = Arrangement.spacedBy(12.dp),
            ) {
                items(loaded) {
                    Surface(shape = MaterialTheme.shapes.large, color = MaterialTheme.colorScheme.surfaceContainerLow) {
                        Text(it.trim(), style = MaterialTheme.typography.bodySmall, modifier = Modifier.padding(16.dp))
                    }
                }
            }
        }
    }
}

const val LICENSE_TEXTS = "licenses.txt"
