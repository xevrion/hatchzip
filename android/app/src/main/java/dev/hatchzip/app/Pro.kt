package dev.hatchzip.app

import android.app.Activity
import kotlinx.coroutines.flow.StateFlow

/** Something HatchZip Pro can unlock in the Play build. */
enum class ProFeature {
    /** Light or dark regardless of the system, and an accent colour (Appearance). */
    Themes,

    /** Extracting several archives in one go, as a queue (QueueController). Continuing one never needs Pro. */
    Batch,

    /** Making archives on Android. Not built yet. */
    Pack,

    /** Taking an archive from another app's "Open with". */
    OpenWith,

    /** Taking an archive from another app's share sheet. */
    Share,
}

/**
 * What HatchZip Pro unlocks, the one place that says so. The Play build
 * checks [allows]; the GitHub and F-Droid build owns Pro from the start
 * (src/free), so every check passes there.
 */
object Pro {
    /** The product id in Play Console: a one-time, non-consumable product. */
    const val PRODUCT_ID = "pro"

    /**
     * Locked until Pro is bought, in the order the Pro screen lists them.
     * Pack joins once it exists. Open with and Share stay free
     * for now (an open question for Yash); adding them here is all it
     * takes to put them behind Pro.
     */
    val unlocks: List<ProFeature> = listOf(ProFeature.Batch, ProFeature.Themes)

    fun allows(feature: ProFeature, owned: Boolean): Boolean = owned || feature !in unlocks
}

/** Where Pro stands, as the Pro screen shows it. */
data class ProState(
    /** Bought, or the free build. Read from the local cache first, so it holds offline. */
    val owned: Boolean,
    /** False in the free build, which has nothing to sell and no Pro screen. */
    val sells: Boolean,
    /** Play's formatted price for this person's country, once Play has answered. */
    val price: String? = null,
    /** Paid with a method that clears later (cash, some bank transfers). */
    val pending: Boolean = false,
    /** A purchase or restore is under way. */
    val busy: Boolean = false,
    val problem: ProProblem? = null,
)

enum class ProProblem {
    /** No Play Store on the phone, or it can't sell here. */
    Unavailable,

    /** Play answered with an error, or could not be reached. */
    Failed,

    /** A restore found no purchase on this Google account. */
    NothingToRestore,
}

/** Pro's ownership and purchase, behind one interface the flavors provide (createProStore). */
interface ProStore {
    val state: StateFlow<ProState>

    /** Opens Play's purchase sheet for [Pro.PRODUCT_ID]. */
    fun buy(activity: Activity)

    /** Asks Play again what this account owns. */
    fun restore()

    /** The problem was shown. */
    fun problemShown()
}
