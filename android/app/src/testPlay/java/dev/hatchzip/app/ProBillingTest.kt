package dev.hatchzip.app

import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.test.TestScope
import kotlinx.coroutines.test.advanceUntilIdle
import kotlinx.coroutines.test.runTest
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

/** A Play Billing stand-in: answers from fields, and records what it was asked. */
private class FakePort : BillingPort {
    var connectCode = BillingCode.Ok
    var price: String? = "₹149.00"
    var owned: List<OwnedPurchase> = emptyList()
    var queryCode = BillingCode.Ok
    val acknowledged = mutableListOf<String>()
    var acknowledgeCode = BillingCode.Ok

    override suspend fun connect() = connectCode

    override suspend fun price(productId: String) = price.takeIf { productId == Pro.PRODUCT_ID }

    override suspend fun purchases() = Purchases(queryCode, owned)

    override suspend fun acknowledge(token: String): BillingCode {
        acknowledged += token
        return acknowledgeCode
    }
}

private class MemoryCache(override var owned: Boolean = false) : ProCache

private fun pro(token: String = "t1", pending: Boolean = false, acknowledged: Boolean = false) =
    OwnedPurchase(listOf(Pro.PRODUCT_ID), token, pending, acknowledged)

@OptIn(ExperimentalCoroutinesApi::class)
class ProBillingTest {
    private val port = FakePort()
    private val cache = MemoryCache()

    private fun TestScope.billing() = ProBilling(port, cache, this)

    @Test
    fun notOwned() = runTest {
        val billing = billing().apply { start() }
        advanceUntilIdle()
        val state = billing.state.value
        assertFalse(state.owned)
        assertTrue(state.sells)
        assertEquals("₹149.00", state.price)
        assertNull(state.problem)
        assertFalse(cache.owned)
    }

    @Test
    fun ownedOnStartIsCachedAndAcknowledged() = runTest {
        port.owned = listOf(pro(acknowledged = false))
        val billing = billing().apply { start() }
        advanceUntilIdle()
        assertTrue(billing.state.value.owned)
        assertTrue(cache.owned)
        assertEquals(listOf("t1"), port.acknowledged)
    }

    @Test
    fun anAcknowledgedPurchaseIsNotAcknowledgedAgain() = runTest {
        port.owned = listOf(pro(acknowledged = true))
        billing().start()
        advanceUntilIdle()
        assertTrue(cache.owned)
        assertEquals(emptyList<String>(), port.acknowledged)
    }

    @Test
    fun aFailedAcknowledgementStillGrantsAndIsTriedOnTheNextStart() = runTest {
        port.owned = listOf(pro())
        port.acknowledgeCode = BillingCode.Error
        billing().start()
        advanceUntilIdle()
        assertTrue(cache.owned)
        billing().start()
        advanceUntilIdle()
        assertEquals(listOf("t1", "t1"), port.acknowledged)
    }

    @Test
    fun otherProductsDoNotGrantPro() = runTest {
        port.owned = listOf(OwnedPurchase(listOf("something_else"), "t9", pending = false, acknowledged = true))
        val billing = billing().apply { start() }
        advanceUntilIdle()
        assertFalse(billing.state.value.owned)
    }

    @Test
    fun pendingIsNotOwned() = runTest {
        port.owned = listOf(pro(pending = true))
        val billing = billing().apply { start() }
        advanceUntilIdle()
        val state = billing.state.value
        assertFalse(state.owned)
        assertTrue(state.pending)
        assertFalse(cache.owned)
        assertEquals("a pending purchase is never acknowledged", emptyList<String>(), port.acknowledged)
    }

    @Test
    fun pendingThenPurchased() = runTest {
        val billing = billing().apply { start() }
        advanceUntilIdle()
        billing.purchasesUpdated(BillingCode.Ok, listOf(pro(pending = true)))
        advanceUntilIdle()
        assertTrue(billing.state.value.pending)
        assertFalse(billing.state.value.owned)
        // Play calls the listener again once the payment clears.
        billing.purchasesUpdated(BillingCode.Ok, listOf(pro()))
        advanceUntilIdle()
        assertTrue(billing.state.value.owned)
        assertFalse(billing.state.value.pending)
        assertEquals(listOf("t1"), port.acknowledged)
    }

    @Test
    fun buyGrantsAndAcknowledges() = runTest {
        val billing = billing().apply { start() }
        advanceUntilIdle()
        var launched = 0
        billing.buy {
            launched++
            BillingCode.Ok
        }
        advanceUntilIdle()
        assertEquals(1, launched)
        assertTrue("busy while the sheet is open", billing.state.value.busy)
        billing.purchasesUpdated(BillingCode.Ok, listOf(pro()))
        advanceUntilIdle()
        assertTrue(billing.state.value.owned)
        assertFalse(billing.state.value.busy)
        assertTrue(cache.owned)
        assertEquals(listOf("t1"), port.acknowledged)
    }

    @Test
    fun cancelledPurchaseChangesNothing() = runTest {
        val billing = billing().apply { start() }
        advanceUntilIdle()
        billing.buy { BillingCode.Ok }
        advanceUntilIdle()
        billing.purchasesUpdated(BillingCode.Canceled, emptyList())
        advanceUntilIdle()
        val state = billing.state.value
        assertFalse(state.owned)
        assertFalse(state.busy)
        assertNull(state.problem)
    }

    @Test
    fun alreadyOwnedRestores() = runTest {
        val billing = billing().apply { start() }
        advanceUntilIdle()
        port.owned = listOf(pro(acknowledged = true))
        billing.buy { BillingCode.AlreadyOwned }
        advanceUntilIdle()
        assertTrue(billing.state.value.owned)
        assertFalse(billing.state.value.busy)
    }

    @Test
    fun buyWithoutPlayShowsUnavailable() = runTest {
        port.connectCode = BillingCode.Unavailable
        val billing = billing().apply { start() }
        advanceUntilIdle()
        assertNull("no problem shown on start", billing.state.value.problem)
        var launched = false
        billing.buy {
            launched = true
            BillingCode.Ok
        }
        advanceUntilIdle()
        assertFalse(launched)
        assertEquals(ProProblem.Unavailable, billing.state.value.problem)
        assertFalse(billing.state.value.busy)
        billing.problemShown()
        assertNull(billing.state.value.problem)
    }

    @Test
    fun restoreFindsAPurchase() = runTest {
        val billing = billing().apply { start() }
        advanceUntilIdle()
        port.owned = listOf(pro())
        billing.restore()
        advanceUntilIdle()
        assertTrue(billing.state.value.owned)
        assertNull(billing.state.value.problem)
    }

    @Test
    fun restoreWithNothingSaysSo() = runTest {
        val billing = billing().apply { restore() }
        advanceUntilIdle()
        assertEquals(ProProblem.NothingToRestore, billing.state.value.problem)
        assertFalse(billing.state.value.busy)
    }

    @Test
    fun restoreWhenPlayFailsSaysSo() = runTest {
        port.queryCode = BillingCode.Error
        val billing = billing().apply { restore() }
        advanceUntilIdle()
        assertEquals(ProProblem.Failed, billing.state.value.problem)
    }

    /** No working Play Store (an emulator without it): the query, not the connection, says so. */
    @Test
    fun restoreWithoutPlaySaysUnavailable() = runTest {
        port.queryCode = BillingCode.Unavailable
        val billing = billing().apply { restore() }
        advanceUntilIdle()
        assertEquals(ProProblem.Unavailable, billing.state.value.problem)
        assertFalse(billing.state.value.busy)
    }

    @Test
    fun cachedOwnershipHoldsOffline() = runTest {
        cache.owned = true
        port.connectCode = BillingCode.Error
        val billing = billing()
        assertTrue("read from the cache before Play answers", billing.state.value.owned)
        billing.start()
        advanceUntilIdle()
        assertTrue(billing.state.value.owned)
        assertTrue(cache.owned)
    }

    @Test
    fun cachedOwnershipHoldsWhenTheQueryFails() = runTest {
        cache.owned = true
        port.owned = emptyList()
        port.queryCode = BillingCode.Error
        val billing = billing().apply { start() }
        advanceUntilIdle()
        assertTrue(billing.state.value.owned)
        assertTrue(cache.owned)
    }

    @Test
    fun aRefundClearsTheCache() = runTest {
        cache.owned = true
        port.owned = emptyList()
        val billing = billing().apply { start() }
        advanceUntilIdle()
        assertFalse(billing.state.value.owned)
        assertFalse(cache.owned)
    }
}

/** About lists what the Play build adds; the groups come from `gradle dependencies --configuration playReleaseRuntimeClasspath`. */
class StoreLibrariesTest {
    @Test
    fun billingIsListed() {
        val groups = dev.hatchzip.app.ui.STORE_LIBRARIES.map { it.name }
        assertTrue("com.android.billingclient" in groups)
        assertTrue("com.google.android.gms" in groups)
    }
}
