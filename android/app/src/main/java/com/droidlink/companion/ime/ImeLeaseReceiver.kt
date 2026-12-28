package com.droidlink.companion.ime

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.os.SystemClock
import android.util.Log

/**
 * ADB-only host lease endpoint. The manifest restricts callers to
 * android.permission.DUMP, which normal user apps cannot hold.
 */
class ImeLeaseReceiver : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent) {
        val store = ImeLeaseStore(context)
        val now = SystemClock.elapsedRealtime()

        when (intent.action) {
            ACTION_PREPARE -> {
                val token = intent.getStringExtra(EXTRA_TOKEN).orEmpty()
                if (!ImeLeasePolicy.isValidToken(token)) {
                    Log.w(TAG, "Ignoring IME_PREPARE without a valid token")
                    return
                }
                val originalIme = intent.getStringExtra(EXTRA_ORIGINAL_IME)
                val ttlMs = intent.getLongExtra(EXTRA_TTL_MS, ImeLeasePolicy.DEFAULT_TTL_MS)
                store.prepare(originalIme, token, ttlMs, now)
                Log.i(TAG, "Prepared IME lease")
            }

            ACTION_HEARTBEAT -> {
                val token = intent.getStringExtra(EXTRA_TOKEN).orEmpty()
                val ttlMs = intent.getLongExtra(EXTRA_TTL_MS, ImeLeasePolicy.DEFAULT_TTL_MS)
                if (!store.heartbeat(token, ttlMs, now)) {
                    Log.w(TAG, "Ignored IME heartbeat (inactive or token mismatch)")
                }
            }

            ACTION_CLEAR -> {
                val token = intent.getStringExtra(EXTRA_TOKEN)
                val cleared = store.clear(token)
                Log.i(TAG, "IME lease clear requested: cleared=$cleared")
            }
        }
    }

    companion object {
        private const val TAG = "ImeLeaseReceiver"

        const val ACTION_PREPARE = "com.droidlink.IME_PREPARE"
        const val ACTION_HEARTBEAT = "com.droidlink.IME_HEARTBEAT"
        const val ACTION_CLEAR = "com.droidlink.IME_CLEAR"

        const val EXTRA_ORIGINAL_IME = "originalIme"
        const val EXTRA_TOKEN = "token"
        const val EXTRA_TTL_MS = "ttlMs"
    }
}
