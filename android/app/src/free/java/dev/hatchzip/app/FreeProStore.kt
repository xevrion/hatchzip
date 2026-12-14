package dev.hatchzip.app

import android.app.Activity
import android.content.Context
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow

/**
 * The GitHub and F-Droid build: nothing to sell, no billing library, and
 * everything Pro unlocks is on from the first start.
 */
internal object FreeProStore : ProStore {
    private val owned = MutableStateFlow(ProState(owned = true, sells = false))
    override val state: StateFlow<ProState> = owned.asStateFlow()

    override fun buy(activity: Activity) = Unit

    override fun restore() = Unit

    override fun problemShown() = Unit
}

@Suppress("UNUSED_PARAMETER")
internal fun createProStore(context: Context): ProStore = FreeProStore
