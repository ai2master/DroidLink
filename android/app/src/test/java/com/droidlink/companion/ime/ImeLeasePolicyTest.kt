package com.droidlink.companion.ime

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class ImeLeasePolicyTest {
    @Test
    fun normalizesAndRejectsInvalidImeIds() {
        assertEquals(
            "com.example/.ime.Keyboard",
            ImeLeasePolicy.normalizeImeId("  com.example/.ime.Keyboard\n"),
        )
        assertNull(ImeLeasePolicy.normalizeImeId(null))
        assertNull(ImeLeasePolicy.normalizeImeId("not-an-ime"))
        assertNull(ImeLeasePolicy.normalizeImeId(ImeLeasePolicy.DROIDLINK_IME_ID))
        assertNull(ImeLeasePolicy.normalizeImeId("com.example/.ime Keyboard"))
    }

    @Test
    fun clampsLeaseTtlToSafeBounds() {
        assertEquals(ImeLeasePolicy.DEFAULT_TTL_MS, ImeLeasePolicy.clampTtl(0))
        assertEquals(ImeLeasePolicy.MIN_TTL_MS, ImeLeasePolicy.clampTtl(1))
        assertEquals(ImeLeasePolicy.MAX_TTL_MS, ImeLeasePolicy.clampTtl(600_000))
    }

    @Test
    fun leaseExpiresAfterTtlAndWhenElapsedClockGoesBackwards() {
        assertTrue(ImeLeasePolicy.isLeaseActive(true, 1_000, 13_000, 12_000))
        assertFalse(ImeLeasePolicy.isLeaseActive(true, 1_000, 13_001, 12_000))
        assertFalse(ImeLeasePolicy.isLeaseActive(true, 1_000, 999, 12_000))
        assertFalse(ImeLeasePolicy.isLeaseActive(false, 1_000, 2_000, 12_000))
    }

    @Test
    fun shouldRestoreOnlyForAnExpiredActiveLease() {
        assertTrue(ImeLeasePolicy.shouldRestore(true, 1_000, 20_000, 12_000))
        assertFalse(ImeLeasePolicy.shouldRestore(true, 1_000, 5_000, 12_000))
        assertFalse(ImeLeasePolicy.shouldRestore(false, 1_000, 20_000, 12_000))
    }

    @Test
    fun prefersSavedImeThenFallsBackToAnotherEnabledIme() {
        val candidates = listOf(
            ImeLeasePolicy.DROIDLINK_IME_ID,
            "com.example/.ime.First",
            "com.example/.ime.Saved",
        )

        assertEquals(
            "com.example/.ime.Saved",
            ImeLeasePolicy.chooseRestoreIme(candidates, "com.example/.ime.Saved"),
        )
        assertEquals(
            "com.example/.ime.First",
            ImeLeasePolicy.chooseRestoreIme(candidates, "com.example/.ime.Missing"),
        )
        assertNull(ImeLeasePolicy.chooseRestoreIme(listOf(ImeLeasePolicy.DROIDLINK_IME_ID), null))
    }
}
