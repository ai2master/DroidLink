package com.droidlink.companion.ime

/**
 * Pure lease and IME-selection rules shared by the Android service, receiver,
 * and JVM unit tests. Keep this class free of Android framework dependencies.
 */
object ImeLeasePolicy {
    const val DROIDLINK_IME_ID = "com.droidlink.companion/.ime.DroidLinkIME"
    const val DEFAULT_TTL_MS = 12_000L
    const val MIN_TTL_MS = 2_000L
    const val MAX_TTL_MS = 60_000L

    private val IME_ID_PATTERN = Regex("^[A-Za-z0-9_./$]+$")

    fun clampTtl(requestedMs: Long): Long {
        if (requestedMs <= 0L) return DEFAULT_TTL_MS
        return requestedMs.coerceIn(MIN_TTL_MS, MAX_TTL_MS)
    }

    fun normalizeImeId(raw: String?): String? {
        val value = raw?.trim()?.lineSequence()?.firstOrNull()?.trim().orEmpty()
        return if (isValidImeId(value)) value else null
    }

    fun isValidImeId(value: String?): Boolean {
        if (value.isNullOrBlank() || value.length > 256) return false
        if (value == DROIDLINK_IME_ID) return false
        if (!value.contains('/')) return false
        return IME_ID_PATTERN.matches(value)
    }

    fun isValidToken(token: String?): Boolean {
        return !token.isNullOrBlank() && token.length <= 128
    }

    fun isLeaseActive(
        active: Boolean,
        lastSeenElapsedMs: Long,
        nowElapsedMs: Long,
        ttlMs: Long,
    ): Boolean {
        if (!active || lastSeenElapsedMs < 0L) return false
        val safeTtl = clampTtl(ttlMs)
        if (nowElapsedMs < lastSeenElapsedMs) return false
        return nowElapsedMs - lastSeenElapsedMs <= safeTtl
    }

    fun shouldRestore(
        active: Boolean,
        lastSeenElapsedMs: Long,
        nowElapsedMs: Long,
        ttlMs: Long,
    ): Boolean {
        return active && !isLeaseActive(active, lastSeenElapsedMs, nowElapsedMs, ttlMs)
    }

    /**
     * Prefer the previously saved original IME when it is still enabled.
     * Otherwise fall back to the first enabled IME that is not DroidLinkIME.
     */
    fun chooseRestoreIme(candidates: List<String>, savedImeId: String?): String? {
        val valid = candidates.mapNotNull(::normalizeImeId).distinct()
        val saved = normalizeImeId(savedImeId)
        if (saved != null && valid.contains(saved)) return saved
        return valid.firstOrNull()
    }
}
