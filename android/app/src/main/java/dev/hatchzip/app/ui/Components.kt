package dev.hatchzip.app.ui

import android.content.Context
import android.content.Intent
import android.net.Uri
import android.provider.DocumentsContract
import androidx.annotation.DrawableRes
import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.AnimatedVisibilityScope
import androidx.compose.animation.SharedTransitionScope
import androidx.compose.animation.core.animateFloatAsState
import androidx.compose.animation.expandVertically
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.animation.shrinkVertically
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ColumnScope
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.RowScope
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.material3.Button
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.FilledTonalButton
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.LocalContentColor
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Scaffold
import androidx.compose.material3.SnackbarHost
import androidx.compose.material3.SnackbarHostState
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TopAppBar
import androidx.compose.material3.TopAppBarDefaults
import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.runtime.Composable
import androidx.compose.runtime.compositionLocalOf
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.draw.rotate
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.input.nestedscroll.nestedScroll
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import dev.hatchzip.app.R

/** A title TalkBack lists among the headings, so a person can jump between them. */
internal val Heading = Modifier.semantics { heading() }

/** Text TalkBack reads out when it changes, after what it is saying. */
internal val Announced = Modifier.semantics { liveRegion = LiveRegionMode.Polite }

/** The widest a column of content gets, so tablets and landscape keep a readable line. */
internal val MaxContent = 600.dp

/** The shared-element scope of the screen transition, when there is one (not in screenshot tests). */
val LocalSharedScope = compositionLocalOf<SharedTransitionScope?> { null }

/** The transition the current screen is entering or leaving through. */
val LocalNavScope = compositionLocalOf<AnimatedVisibilityScope?> { null }

/**
 * Marks this element as the same object on two screens: during the screen
 * transition it travels from its place on one to its place on the other.
 */
@Composable
fun Modifier.shared(key: String): Modifier {
    if (LocalStill.current) return this
    val scope = LocalSharedScope.current ?: return this
    val nav = LocalNavScope.current ?: return this
    return with(scope) { this@shared.sharedElement(rememberSharedContentState(key), nav) }
}

/**
 * A screen: a pinned top app bar, an
 * optional back arrow, and a bottom bar for the screen's main action.
 */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
internal fun Page(
    title: String,
    onBack: (() -> Unit)? = null,
    brand: Boolean = false,
    actions: @Composable RowScope.() -> Unit = {},
    bottomBar: @Composable () -> Unit = {},
    snackbar: SnackbarHostState? = null,
    content: @Composable (PaddingValues) -> Unit,
) {
    val scroll = TopAppBarDefaults.pinnedScrollBehavior()
    val colors = TopAppBarDefaults.topAppBarColors(
        containerColor = MaterialTheme.colorScheme.surface,
        scrolledContainerColor = MaterialTheme.colorScheme.surfaceContainer,
    )
    val titleText: @Composable () -> Unit = {
        Row(verticalAlignment = Alignment.CenterVertically) {
            if (brand) {
                LogoMark(Modifier.size(32.dp))
                Spacer(Modifier.width(12.dp))
            }
            Text(title, modifier = Heading, maxLines = 1, overflow = TextOverflow.Ellipsis)
        }
    }
    val navigation: @Composable () -> Unit = {
        if (onBack != null) {
            IconButton(onClick = onBack) {
                Icon(painterResource(R.drawable.ic_arrow_back), contentDescription = stringResource(R.string.action_back))
            }
        }
    }
    Scaffold(
        modifier = Modifier.nestedScroll(scroll.nestedScrollConnection),
        topBar = {
            TopAppBar(title = titleText, navigationIcon = navigation, actions = actions, colors = colors, scrollBehavior = scroll)
        },
        bottomBar = bottomBar,
        snackbarHost = { snackbar?.let { SnackbarHost(it) } },
        containerColor = MaterialTheme.colorScheme.surface,
        content = content,
    )
}

/** The bar at the bottom holding a screen's main actions, above the navigation bar. */
@Composable
internal fun BottomActions(content: @Composable ColumnScope.() -> Unit) {
    Surface(
        color = MaterialTheme.colorScheme.surface,
    ) {
        Box(Modifier.fillMaxWidth().navigationBarsPadding(), contentAlignment = Alignment.Center) {
            Column(
                Modifier.widthIn(max = MaxContent).fillMaxWidth().padding(horizontal = 20.dp, vertical = 16.dp),
                verticalArrangement = Arrangement.spacedBy(10.dp),
                content = content,
            )
        }
    }
}

enum class Emphasis { Filled, Tonal, Outlined }

/** A full-width button, 56 dp tall, with an optional leading icon; [busy] swaps the icon for a spinner. */
@Composable
internal fun BigButton(
    text: String,
    onClick: () -> Unit,
    modifier: Modifier = Modifier,
    @DrawableRes icon: Int? = null,
    emphasis: Emphasis = Emphasis.Filled,
    enabled: Boolean = true,
    busy: Boolean = false,
) {
    val m = modifier.fillMaxWidth().heightIn(min = 56.dp)
    val padding = PaddingValues(horizontal = 24.dp, vertical = 12.dp)
    val inside: @Composable RowScope.() -> Unit = {
        if (busy) {
            CircularProgressIndicator(Modifier.size(20.dp), strokeWidth = 2.5.dp, color = LocalContentColor.current)
            Spacer(Modifier.width(12.dp))
        } else if (icon != null) {
            Icon(painterResource(icon), contentDescription = null, modifier = Modifier.size(20.dp))
            Spacer(Modifier.width(10.dp))
        }
        Text(text, style = MaterialTheme.typography.titleMedium)
    }
    when (emphasis) {
        Emphasis.Filled -> Button(onClick, m, enabled = enabled, contentPadding = padding, content = inside)
        Emphasis.Tonal -> FilledTonalButton(onClick, m, enabled = enabled, contentPadding = padding, content = inside)
        Emphasis.Outlined -> OutlinedButton(onClick, m, enabled = enabled, contentPadding = padding, content = inside)
    }
}

/** A rounded panel grouping related content. */
@Composable
internal fun Section(
    modifier: Modifier = Modifier,
    color: Color = MaterialTheme.colorScheme.surfaceContainerLow,
    content: @Composable ColumnScope.() -> Unit,
) {
    Surface(modifier.fillMaxWidth(), shape = MaterialTheme.shapes.large, color = color) {
        Column(Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(12.dp), content = content)
    }
}

/** An icon and a sentence, for notes, warnings and facts. */
@Composable
internal fun InfoRow(
    @DrawableRes icon: Int,
    text: String,
    modifier: Modifier = Modifier,
    tint: Color = MaterialTheme.colorScheme.primary,
    color: Color = MaterialTheme.colorScheme.onSurface,
) {
    // Not merged: the icon says nothing, and the text stays a node of its own that tests and TalkBack find.
    Row(modifier.fillMaxWidth(), verticalAlignment = Alignment.Top) {
        Icon(painterResource(icon), contentDescription = null, tint = tint, modifier = Modifier.padding(top = 1.dp).size(20.dp))
        Spacer(Modifier.width(14.dp))
        Text(text, style = MaterialTheme.typography.bodyMedium.contentDirection(), color = color, modifier = Modifier.weight(1f))
    }
}

/** A round tinted badge holding one icon. */
@Composable
internal fun IconBadge(@DrawableRes icon: Int, container: Color, content: Color, modifier: Modifier = Modifier, size: Int = 40) {
    Surface(modifier.size(size.dp), shape = CircleShape, color = container) {
        Box(contentAlignment = Alignment.Center) {
            Icon(painterResource(icon), contentDescription = null, tint = content, modifier = Modifier.size((size * 0.5f).dp))
        }
    }
}

/** A label above its value, read by TalkBack as one item ("Free, 12.8 GB"). */
@Composable
internal fun Fact(label: String, value: String, modifier: Modifier = Modifier) {
    Column(modifier.semantics(mergeDescendants = true) {}) {
        Text(label, style = MaterialTheme.typography.labelLarge, color = MaterialTheme.colorScheme.onSurfaceVariant)
        Text(value, style = MaterialTheme.typography.bodyLarge.contentDirection())
    }
}

/** A small pill of text, for a file type or a state. */
@Composable
internal fun Pill(text: String, container: Color = MaterialTheme.colorScheme.secondaryContainer, content: Color = MaterialTheme.colorScheme.onSecondaryContainer) {
    Surface(shape = CircleShape, color = container) {
        Text(
            text,
            style = MaterialTheme.typography.labelMedium.contentDirection(),
            color = content,
            modifier = Modifier.padding(horizontal = 10.dp, vertical = 3.dp),
        )
    }
}

/** The system's own English under a translated message, folded away until asked for. */
@Composable
internal fun Details(lines: List<String>) {
    if (lines.isEmpty()) return
    var open by rememberSaveable { mutableStateOf(false) }
    val turn by animateFloatAsState(if (open) 180f else 0f, label = "chevron")
    Column {
        Row(
            Modifier.clip(MaterialTheme.shapes.small).clickable { open = !open }.padding(vertical = 8.dp, horizontal = 4.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Text(stringResource(R.string.details), style = MaterialTheme.typography.labelLarge, color = MaterialTheme.colorScheme.primary)
            Spacer(Modifier.width(4.dp))
            Icon(
                painterResource(R.drawable.ic_expand_more),
                contentDescription = null,
                tint = MaterialTheme.colorScheme.primary,
                modifier = Modifier.size(20.dp).rotate(turn),
            )
        }
        AnimatedVisibility(open, enter = expandVertically() + fadeIn(), exit = shrinkVertically() + fadeOut()) {
            SelectionContainer {
                Text(
                    lines.joinToString("\n"),
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                    modifier = Modifier.padding(horizontal = 4.dp),
                )
            }
        }
    }
}

/**
 * The document URI of a folder on the phone's storage, which Android's Files
 * app opens: `primary:<path>` on internal storage, `<volume>:<path>` on an
 * SD card. Null for a path it doesn't know.
 */
internal fun folderDocumentUri(path: String): Uri? {
    val internal = "/storage/emulated/0/"
    val id = when {
        path.startsWith(internal) -> "primary:" + path.removePrefix(internal)
        path.startsWith("/storage/") -> {
            val rest = path.removePrefix("/storage/")
            val volume = rest.substringBefore('/')
            if (volume.isEmpty() || volume == "emulated") return null
            "$volume:" + rest.substringAfter('/', "")
        }
        else -> return null
    }
    return DocumentsContract.buildDocumentUri("com.android.externalstorage.documents", id)
}

/** Opens the folder at [path] in the Files app; false when there is none to open it. */
internal fun openFolder(context: Context, path: String): Boolean {
    val uri = folderDocumentUri(path) ?: return false
    return runCatching {
        context.startActivity(
            Intent(Intent.ACTION_VIEW)
                .setDataAndType(uri, DocumentsContract.Document.MIME_TYPE_DIR)
                .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK),
        )
    }.isSuccess
}

/**
 * HatchZip's logo (assets/icon/hatchzip.svg) on the launcher icon's light
 * tile, so the black box reads on a dark theme too. The only brand mark the
 * app draws; archives are shown as generic zip files.
 */
@Composable
fun LogoMark(modifier: Modifier = Modifier) {
    Box(
        modifier.clip(RoundedCornerShape(28)).background(LogoTile),
        contentAlignment = Alignment.Center,
    ) {
        Image(
            painterResource(R.drawable.hatchzip_logo),
            contentDescription = null,
            modifier = Modifier.fillMaxSize(0.64f),
        )
    }
}

/** The launcher icon's background (ic_launcher_background.xml). */
private val LogoTile = Color(0xFFFAFAFA)
