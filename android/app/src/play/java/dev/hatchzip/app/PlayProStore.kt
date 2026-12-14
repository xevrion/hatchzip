package dev.hatchzip.app

import android.app.Activity
import android.content.Context
import com.android.billingclient.api.AcknowledgePurchaseParams
import com.android.billingclient.api.BillingClient
import com.android.billingclient.api.BillingClient.BillingResponseCode
import com.android.billingclient.api.BillingClientStateListener
import com.android.billingclient.api.BillingFlowParams
import com.android.billingclient.api.BillingResult
import com.android.billingclient.api.PendingPurchasesParams
import com.android.billingclient.api.ProductDetails
import com.android.billingclient.api.Purchase
import com.android.billingclient.api.QueryProductDetailsParams
import com.android.billingclient.api.QueryPurchasesParams
import kotlin.coroutines.resume
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.MainScope
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.suspendCancellableCoroutine

/**
 * The Play build's Pro: [ProBilling] on the real Play Billing Library.
 *
 * The library talks to the Play Store app over Binder (IPC); the purchase
 * itself goes through Play's own network access. The app has no INTERNET
 * permission (src/play/AndroidManifest.xml removes the one the library's
 * datatransport dependency declares), which only stops the library's own
 * event logging.
 */
internal class PlayProStore(context: Context) : ProStore {
    private val port: PlayBillingPort = PlayBillingPort(context.applicationContext) { code, purchases -> billing.purchasesUpdated(code, purchases) }
    private val billing: ProBilling = ProBilling(port, PrefsProCache(context.applicationContext), MainScope())

    override val state: StateFlow<ProState> = billing.state

    init {
        billing.start()
    }

    override fun buy(activity: Activity) = billing.buy { port.launch(activity) }

    override fun restore() = billing.restore()

    override fun problemShown() = billing.problemShown()
}

internal fun createProStore(context: Context): ProStore = PlayProStore(context)

/** Ownership in the app's own preferences: it outlives the process, and backup is off (allowBackup). */
private class PrefsProCache(context: Context) : ProCache {
    private val prefs = context.getSharedPreferences("pro", Context.MODE_PRIVATE)

    override var owned: Boolean
        get() = prefs.getBoolean(KEY, false)
        set(value) = prefs.edit().putBoolean(KEY, value).apply()

    private companion object {
        const val KEY = "owned"
    }
}

private class PlayBillingPort(
    context: Context,
    onPurchases: (BillingCode, List<OwnedPurchase>) -> Unit,
) : BillingPort {
    private val client = BillingClient.newBuilder(context)
        .setListener { result, purchases -> onPurchases(code(result), purchases.orEmpty().map(::owned)) }
        .enablePendingPurchases(PendingPurchasesParams.newBuilder().enableOneTimeProducts().build())
        .enableAutoServiceReconnection()
        .build()

    /** The last product details, which launchBillingFlow needs. */
    private var details: ProductDetails? = null

    // One connection attempt at a time; later callers wait for the same one.
    private var connecting: CompletableDeferred<BillingCode>? = null

    override suspend fun connect(): BillingCode {
        if (client.isReady) return BillingCode.Ok
        connecting?.let { return it.await() }
        val attempt = CompletableDeferred<BillingCode>().also { connecting = it }
        client.startConnection(object : BillingClientStateListener {
            override fun onBillingSetupFinished(result: BillingResult) {
                attempt.complete(code(result))
            }

            override fun onBillingServiceDisconnected() {
                attempt.complete(BillingCode.Error)
            }
        })
        return attempt.await().also { connecting = null }
    }

    override suspend fun price(productId: String): String? {
        val params = QueryProductDetailsParams.newBuilder()
            .setProductList(
                listOf(
                    QueryProductDetailsParams.Product.newBuilder()
                        .setProductId(productId)
                        .setProductType(BillingClient.ProductType.INAPP)
                        .build(),
                ),
            )
            .build()
        val found = suspendCancellableCoroutine { done ->
            client.queryProductDetailsAsync(params) { result, list ->
                done.resume(if (result.responseCode == BillingResponseCode.OK) list.productDetailsList.firstOrNull() else null)
            }
        }
        if (found != null) details = found
        return found?.oneTimePurchaseOfferDetails?.formattedPrice
    }

    override suspend fun purchases(): Purchases {
        val params = QueryPurchasesParams.newBuilder().setProductType(BillingClient.ProductType.INAPP).build()
        return suspendCancellableCoroutine { done ->
            client.queryPurchasesAsync(params) { result, list -> done.resume(Purchases(code(result), list.map(::owned))) }
        }
    }

    override suspend fun acknowledge(token: String): BillingCode {
        val params = AcknowledgePurchaseParams.newBuilder().setPurchaseToken(token).build()
        return suspendCancellableCoroutine { done -> client.acknowledgePurchase(params) { done.resume(code(it)) } }
    }

    suspend fun launch(activity: Activity): BillingCode {
        val product = details ?: run {
            price(Pro.PRODUCT_ID)
            details
        } ?: return BillingCode.Unavailable
        val params = BillingFlowParams.newBuilder()
            .setProductDetailsParamsList(
                listOf(BillingFlowParams.ProductDetailsParams.newBuilder().setProductDetails(product).build()),
            )
            .build()
        return code(client.launchBillingFlow(activity, params))
    }

    private fun owned(purchase: Purchase) = OwnedPurchase(
        products = purchase.products,
        token = purchase.purchaseToken,
        // UNSPECIFIED_STATE is treated like pending: never a grant.
        pending = purchase.purchaseState != Purchase.PurchaseState.PURCHASED,
        acknowledged = purchase.isAcknowledged,
    )

    private fun code(result: BillingResult) = when (result.responseCode) {
        BillingResponseCode.OK -> BillingCode.Ok
        BillingResponseCode.USER_CANCELED -> BillingCode.Canceled
        BillingResponseCode.ITEM_ALREADY_OWNED -> BillingCode.AlreadyOwned
        BillingResponseCode.BILLING_UNAVAILABLE,
        BillingResponseCode.FEATURE_NOT_SUPPORTED,
        BillingResponseCode.ITEM_UNAVAILABLE,
        -> BillingCode.Unavailable
        else -> BillingCode.Error
    }
}
