package dev.hatchzip.app.ui

import androidx.annotation.DrawableRes
import androidx.annotation.StringRes
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.selection.selectable
import androidx.compose.foundation.selection.selectableGroup
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.RadioButton
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.unit.dp
import dev.hatchzip.app.Pro
import dev.hatchzip.app.ProFeature
import dev.hatchzip.app.ProProblem
import dev.hatchzip.app.ProState
import dev.hatchzip.app.R

/**
 * What HatchZip Pro unlocks, its price from Play, Buy and Restore. Reached
 * from About and from a locked feature; nothing opens it by itself.
 */
@Composable
fun ProScreen(state: ProState, onBuy: () -> Unit, onRestore: () -> Unit, onBack: () -> Unit) {
    val colors = MaterialTheme.colorScheme
    Page(
        stringResource(R.string.pro_title),
        onBack = onBack,
        bottomBar = {
            if (!state.owned) {
                BottomActions {
                    BigButton(
                        text = state.price?.let { stringResource(R.string.pro_buy_price, it) } ?: stringResource(R.string.pro_buy),
                        onClick = onBuy,
                        icon = R.drawable.ic_bolt,
                        enabled = !state.busy && !state.pending && state.price != null,
                        busy = state.busy,
                    )
                    BigButton(
                        stringResource(R.string.pro_restore),
                        onRestore,
                        icon = R.drawable.ic_history,
                        emphasis = Emphasis.Outlined,
                        enabled = !state.busy,
                    )
                }
            }
        },
    ) { padding ->
        Body(padding) {
            Text(stringResource(R.string.pro_intro), style = MaterialTheme.typography.bodyLarge)
            Section {
                Text(stringResource(R.string.pro_unlocks), style = MaterialTheme.typography.titleMedium, modifier = Heading)
                Pro.unlocks.forEach { InfoRow(it.icon(), stringResource(it.line())) }
            }
            val status = when {
                state.owned -> R.drawable.ic_check_circle to R.string.pro_owned
                state.pending -> R.drawable.ic_history to R.string.pro_pending
                else -> null
            }
            if (status != null) {
                Section(color = colors.secondaryContainer) {
                    InfoRow(status.first, stringResource(status.second), modifier = Announced, color = colors.onSecondaryContainer)
                }
            }
            state.problem?.let {
                Section(color = colors.errorContainer) {
                    InfoRow(R.drawable.ic_error, stringResource(it.text()), modifier = Announced, tint = colors.error, color = colors.onErrorContainer)
                }
            }
            InfoRow(R.drawable.ic_lock, stringResource(R.string.pro_no_network), color = colors.onSurfaceVariant)
        }
    }
}

@DrawableRes
private fun ProFeature.icon(): Int = when (this) {
    ProFeature.Themes -> R.drawable.ic_palette
    ProFeature.Batch, ProFeature.Pack -> R.drawable.ic_inventory_2
    ProFeature.OpenWith, ProFeature.Share -> R.drawable.ic_folder_open
}

@StringRes
private fun ProFeature.line(): Int = when (this) {
    ProFeature.Themes -> R.string.pro_feature_themes
    ProFeature.Batch -> R.string.pro_feature_batch
    ProFeature.Pack -> R.string.pro_feature_pack
    ProFeature.OpenWith -> R.string.pro_feature_open_with
    ProFeature.Share -> R.string.pro_feature_share
}

@StringRes
private fun ProProblem.text(): Int = when (this) {
    ProProblem.Unavailable -> R.string.pro_unavailable
    ProProblem.Failed -> R.string.pro_failed
    ProProblem.NothingToRestore -> R.string.pro_nothing_to_restore
}

/**
 * Light or dark and an accent colour. [locked] (the Play build without Pro)
 * shows the choices greyed out over the default, with a way to Pro.
 */
@Composable
fun AppearanceScreen(
    appearance: Appearance,
    locked: Boolean,
    wallpaper: Boolean,
    onChange: (Appearance) -> Unit,
    onPro: () -> Unit,
    onBack: () -> Unit,
) {
    val shown = if (locked) Appearance.Default else appearance
    // Without wallpaper colours (Android 11) the default looks like Blue, and is listed as Blue.
    val accent = if (!wallpaper && shown.accent == Accent.Wallpaper) Accent.Blue else shown.accent
    Page(stringResource(R.string.appearance_title), onBack = onBack) { padding ->
        Body(padding) {
            if (locked) {
                Section(color = MaterialTheme.colorScheme.secondaryContainer) {
                    InfoRow(R.drawable.ic_bolt, stringResource(R.string.appearance_locked), color = MaterialTheme.colorScheme.onSecondaryContainer)
                    BigButton(stringResource(R.string.appearance_see_pro), onPro, emphasis = Emphasis.Filled)
                }
            }
            Section(Modifier.selectableGroup()) {
                Text(stringResource(R.string.appearance_theme), style = MaterialTheme.typography.titleMedium, modifier = Heading)
                ThemeMode.entries.forEach { mode ->
                    Choice(mode.label(), shown.mode == mode, enabled = !locked) { onChange(appearance.copy(mode = mode)) }
                }
            }
            Section(Modifier.selectableGroup()) {
                Text(stringResource(R.string.appearance_accent), style = MaterialTheme.typography.titleMedium, modifier = Heading)
                Accent.entries.filter { wallpaper || it != Accent.Wallpaper }.forEach { option ->
                    Choice(option.label(), accent == option, enabled = !locked) { onChange(appearance.copy(accent = option)) }
                }
            }
        }
    }
}

@Composable
private fun Choice(@StringRes label: Int, selected: Boolean, enabled: Boolean, onSelect: () -> Unit) {
    Row(
        Modifier
            .fillMaxWidth()
            .heightIn(min = 48.dp)
            .selectable(selected = selected, enabled = enabled, role = Role.RadioButton, onClick = onSelect),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        RadioButton(selected = selected, onClick = null, enabled = enabled)
        Spacer(Modifier.width(12.dp))
        Text(
            stringResource(label),
            style = MaterialTheme.typography.bodyLarge,
            color = if (enabled) MaterialTheme.colorScheme.onSurface else MaterialTheme.colorScheme.onSurfaceVariant,
        )
    }
}

@StringRes
private fun ThemeMode.label(): Int = when (this) {
    ThemeMode.System -> R.string.appearance_system
    ThemeMode.Light -> R.string.appearance_light
    ThemeMode.Dark -> R.string.appearance_dark
}

@StringRes
private fun Accent.label(): Int = when (this) {
    Accent.Wallpaper -> R.string.accent_wallpaper
    Accent.Blue -> R.string.accent_blue
    Accent.Violet -> R.string.accent_violet
    Accent.Slate -> R.string.accent_slate
}

/** A row that opens another screen: icon, title, a line under it, and a chevron. */
@Composable
internal fun NavRow(@DrawableRes icon: Int, title: String, subtitle: String, onClick: () -> Unit) {
    Row(
        Modifier
            .fillMaxWidth()
            .heightIn(min = 56.dp)
            .clickable(role = Role.Button, onClick = onClick)
            .padding(vertical = 8.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Icon(painterResource(icon), contentDescription = null, tint = MaterialTheme.colorScheme.primary, modifier = Modifier.size(20.dp))
        Spacer(Modifier.width(14.dp))
        Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
            Text(title, style = MaterialTheme.typography.titleSmall)
            Text(subtitle, style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
        }
        Icon(painterResource(R.drawable.ic_chevron_right), contentDescription = null, tint = MaterialTheme.colorScheme.onSurfaceVariant, modifier = Modifier.size(20.dp))
    }
}
