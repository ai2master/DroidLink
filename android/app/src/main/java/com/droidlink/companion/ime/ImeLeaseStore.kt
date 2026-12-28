package com.droidlink.companion.ime

import android.content.Context

/**
 * Persistent host-input lease. Stored on device so an unexpected USB or
 * desktop disconnect can still be recovered by DroidLinkIME.
 */
class ImeLeaseStore(context: Context) {
    private val prefs = context.applicationContext.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)

    @Synchronized
    fun prepare(originalIme: String?, token: String, ttlMs: Long, nowElapsedMs: Long) {
        if (!ImeLeasePolicy.isValidToken(token)) return

        val requestedOriginal = ImeLeasePolicy.normalizeImeId(originalIme)
        val existingOriginal = ImeLeasePolicy.normalizeImeId(prefs.getString(KEY_ORIGINAL_IME, null))
        val storedOriginal = requestedOriginal ?: existingOriginal

        val editor = prefs.edit()
            .putBoolean(KEY_ACTIVE, true)
            .putString(KEY_TOKEN, token)
            .putLong(KEY_TTL_MS, ImeLeasePolicy.clampTtl(ttlMs))
            .putLong(KEY_LAST_SEEN_ELAPSED, nowElapsedMs)
        if (storedOriginal != null) {
            editor.putString(KEY_ORIGINAL_IME, storedOriginal)
        } else {
            editor.remove(KEY_ORIGINAL_IME)
        }
        editor.apply()
    }

    @Synchronized
    fun heartbeat(token: String, ttlMs: Long, nowElapsedMs: Long): Boolean {
        if (!ImeLeasePolicy.isValidToken(token)) return false
        if (!prefs.getBoolean(KEY_ACTIVE, false)) return false
        if (prefs.getString(KEY_TOKEN, null) != token) return false

        prefs.edit()
            .putLong(KEY_LAST_SEEN_ELAPSED, nowElapsedMs)
            .putLong(KEY_TTL_MS, ImeLeasePolicy.clampTtl(ttlMs))
            .apply()
        return true
    }

    /**
     * Clear the lease when [token] is null/blank or matches the stored token.
     * Returns true when a lease was cleared.
     */
    @Synchronized
    fun clear(token: String? = null): Boolean {
        if (!prefs.getBoolean(KEY_ACTIVE, false) &&
            prefs.getString(KEY_ORIGINAL_IME, null) == null &&
            prefs.getString(KEY_TOKEN, null) == null
        ) {
            return false
        }
        val storedToken = prefs.getString(KEY_TOKEN, null)
        if (!token.isNullOrBlank() && storedToken != token) return false

        prefs.edit().clear().apply()
        return true
    }

    @Synchronized
    fun clearAll() {
        prefs.edit().clear().apply()
    }

    @Synchronized
    fun isActive(): Boolean = prefs.getBoolean(KEY_ACTIVE, false)

    @Synchronized
    fun originalIme(): String? = prefs.getString(KEY_ORIGINAL_IME, null)

    @Synchronized
    fun token(): String? = prefs.getString(KEY_TOKEN, null)

    @Synchronized
    fun ttlMs(): Long = prefs.getLong(KEY_TTL_MS, ImeLeasePolicy.DEFAULT_TTL_MS)

    @Synchronized
    fun lastSeenElapsedMs(): Long = prefs.getLong(KEY_LAST_SEEN_ELAPSED, -1L)

    @Synchronized
    fun shouldRestore(nowElapsedMs: Long): Boolean {
        return ImeLeasePolicy.shouldRestore(
            active = prefs.getBoolean(KEY_ACTIVE, false),
            lastSeenElapsedMs = prefs.getLong(KEY_LAST_SEEN_ELAPSED, -1L),
            nowElapsedMs = nowElapsedMs,
            ttlMs = prefs.getLong(KEY_TTL_MS, ImeLeasePolicy.DEFAULT_TTL_MS),
        )
    }

    companion object {
        const val PREFS_NAME = "droidlink_ime_lease"

        private const val KEY_ORIGINAL_IME = "original_ime"
        private const val KEY_ACTIVE = "lease_active"
        private const val KEY_TOKEN = "session_token"
        private const val KEY_TTL_MS = "ttl_ms"
        private const val KEY_LAST_SEEN_ELAPSED = "last_seen_elapsed"
    }
}
