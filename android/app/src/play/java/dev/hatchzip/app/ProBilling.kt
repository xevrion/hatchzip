package dev.hatchzip.app

import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock

/** Play's answer, reduced to what the app does something different for. */
enum class BillingCode { Ok, Canceled, AlreadyOwned, Unavailable, Error }

/** A purchase query's answer. */
data class Purchases(val code: BillingCode, val list: List<OwnedPurchase> = emptyList())

/** A purchase as Play reports it. */
data class OwnedPurchase(
    val products: List<String>,
    val token: String,
    val pending: Boolean,
    val acknowledged: Boolean,
)

/**
 * The parts of Play Billing [ProBilling] uses, so the tests can stand in a
 * fake. PlayBillingPort is the real one.
 */
interface BillingPort {
    suspend fun connect(): BillingCode

    /** Play's formatted price for the product, or null if it has none (not set up, or not sold here). */
    suspend fun price(productId: String): String?

    /** Every one-time purchase this account has; the list means nothing unless the code is Ok. */
    suspend fun purchases(): Purchases

    suspend fun acknowledge(token: String): BillingCode
}

/** Where ownership is remembered between starts, so Pro works with no Play Store reachable. */
interface ProCache {
    var owned: Boolean
}

/**
 * Pro's purchase and ownership on Play. Ownership is cached and read first,
 * then checked with Play on start ([start]) and on Restore.
 *
 * A purchase grants Pro once Play says PURCHASED, not while it is pending,
 * and is acknowledged then (Play refunds one left unacknowledged for three
 * days); an acknowledgement that fails is tried again on the next start.
 * When Play answers a query and the list has no purchased `pro` (refunded
 * or revoked), the cache is cleared. When Play can't be reached, the cache
 * stands.
 */
class ProBilling(
    private val port: BillingPort,
    private val cache: ProCache,
    private val scope: CoroutineScope,
) {
    private val mutable = MutableStateFlow(ProState(owned = cache.owned, sells = true))
    val state: StateFlow<ProState> = mutable.asStateFlow()

    // Restore and the start check must not interleave their acknowledgements.
    private val lock = Mutex()

    fun start() {
        scope.launch { check(userAsked = false) }
    }

    fun restore() {
        scope.launch { check(userAsked = true) }
    }

    /**
     * Opens the purchase sheet through [launch] (BillingClient.launchBillingFlow
     * needs the activity, which this class never holds). The result comes
     * back through [purchasesUpdated].
     */
    fun buy(launch: suspend () -> BillingCode) {
        if (mutable.value.owned || mutable.value.busy) return
        mutable.update { it.copy(busy = true, problem = null) }
        scope.launch {
            val code = lock.withLock {
                val connected = port.connect()
                if (connected != BillingCode.Ok) connected else launch()
            }
            when (code) {
                // The sheet is open; purchasesUpdated ends the busy state.
                BillingCode.Ok -> Unit
                BillingCode.AlreadyOwned -> check(userAsked = false)
                else -> mutable.update { it.copy(busy = false, problem = problemOf(code)) }
            }
        }
    }

    /** The PurchasesUpdatedListener's answer to a purchase sheet. */
    fun purchasesUpdated(code: BillingCode, purchases: List<OwnedPurchase>) {
        scope.launch {
            when (code) {
                BillingCode.Ok -> lock.withLock { apply(purchases, complete = false) }
                BillingCode.Canceled -> Unit
                // Bought before, on this account: Play's query says so.
                BillingCode.AlreadyOwned -> check(userAsked = false)
                else -> mutable.update { it.copy(problem = problemOf(code)) }
            }
            mutable.update { it.copy(busy = false) }
        }
    }

    fun problemShown() = mutable.update { it.copy(problem = null) }

    private suspend fun check(userAsked: Boolean) {
        if (userAsked) mutable.update { it.copy(busy = true, problem = null) }
        lock.withLock {
            val connected = port.connect()
            if (connected != BillingCode.Ok) {
                // Offline or no Play Store: the cached answer stands.
                mutable.update { it.copy(busy = false, problem = if (userAsked) problemOf(connected) else null) }
                return
            }
            val price = port.price(Pro.PRODUCT_ID)
            if (price != null) mutable.update { it.copy(price = price) }
            val purchases = port.purchases()
            if (purchases.code != BillingCode.Ok) {
                mutable.update { it.copy(busy = false, problem = if (userAsked) problemOf(purchases.code) else null) }
                return
            }
            apply(purchases.list, complete = true)
            mutable.update {
                it.copy(busy = false, problem = if (userAsked && !it.owned && !it.pending) ProProblem.NothingToRestore else null)
            }
        }
    }

    /**
     * [complete] is a query's whole list, where a missing purchase means
     * there is none; a purchase sheet's answer lists only what it bought.
     */
    private suspend fun apply(purchases: List<OwnedPurchase>, complete: Boolean) {
        val pro = purchases.filter { Pro.PRODUCT_ID in it.products }
        val bought = pro.filter { !it.pending }
        val pending = bought.isEmpty() && pro.any { it.pending }
        when {
            bought.isNotEmpty() -> {
                cache.owned = true
                mutable.update { it.copy(owned = true, pending = false) }
                for (purchase in bought.filter { !it.acknowledged }) port.acknowledge(purchase.token)
            }
            complete -> {
                cache.owned = false
                mutable.update { it.copy(owned = false, pending = pending) }
            }
            else -> mutable.update { it.copy(pending = pending || it.pending) }
        }
    }

    private fun problemOf(code: BillingCode) =
        if (code == BillingCode.Unavailable) ProProblem.Unavailable else ProProblem.Failed
}
