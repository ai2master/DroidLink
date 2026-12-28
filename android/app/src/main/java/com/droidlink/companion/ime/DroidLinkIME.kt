package com.droidlink.companion.ime

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.graphics.Color
import android.inputmethodservice.InputMethodService
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.provider.Settings
import android.util.Log
import android.view.Gravity
import android.view.KeyEvent
import android.view.View
import android.view.inputmethod.InputConnection
import android.view.inputmethod.InputMethodManager
import android.widget.Button
import android.widget.LinearLayout
import android.widget.TextView
import android.widget.Toast
import com.droidlink.companion.R
import java.util.Base64

/**
 * DroidLink Input Method Service for Chinese/CJK text input via ADB.
 *
 * This IME enables typing Chinese and other Unicode characters from the desktop
 * by receiving text via ADB broadcasts and committing it directly to input fields.
 *
 * Supported actions:
 * - com.droidlink.INPUT_TEXT: Commit text (supports all Unicode)
 * - com.droidlink.INPUT_KEY: Send key event (Enter, Backspace, etc.)
 * - com.droidlink.INPUT_BACKSPACE: Send N backspace key events
 * - com.droidlink.INPUT_ENTER: Send Enter key event
 * - com.droidlink.INPUT_CLEAR: Clear composition
 */
class DroidLinkIME : InputMethodService() {

    companion object {
        private const val TAG = "DroidLinkIME"

        // Broadcast actions
        private const val ACTION_INPUT_TEXT = "com.droidlink.INPUT_TEXT"
        private const val ACTION_INPUT_KEY = "com.droidlink.INPUT_KEY"
        private const val ACTION_INPUT_BACKSPACE = "com.droidlink.INPUT_BACKSPACE"
        private const val ACTION_INPUT_ENTER = "com.droidlink.INPUT_ENTER"
        private const val ACTION_INPUT_CLEAR = "com.droidlink.INPUT_CLEAR"

        private const val ACTION_USB_STATE = "android.hardware.usb.action.USB_STATE"
        private const val EXTRA_USB_CONNECTED = "connected"
        private const val WATCHDOG_INTERVAL_MS = 2_000L
        private const val RESTORE_VERIFY_DELAY_MS = 400L

        // Static reference to active InputConnection
        @Volatile
        private var activeIC: InputConnection? = null
    }

    private lateinit var leaseStore: ImeLeaseStore
    private lateinit var imeManager: InputMethodManager
    private val mainHandler = Handler(Looper.getMainLooper())
    private var textReceiver: BroadcastReceiver? = null
    private var systemReceiver: BroadcastReceiver? = null
    private var restoreTarget: String? = null
    private var restoreToken: String? = null

    private val leaseWatchdog = object : Runnable {
        override fun run() {
            if (leaseStore.shouldRestore(SystemClock.elapsedRealtime())) {
                restoreOriginalIme(manual = false)
            }
            mainHandler.postDelayed(this, WATCHDOG_INTERVAL_MS)
        }
    }

    override fun onCreate() {
        super.onCreate()
        Log.i(TAG, "DroidLink IME created")
        leaseStore = ImeLeaseStore(applicationContext)
        imeManager = getSystemService(Context.INPUT_METHOD_SERVICE) as InputMethodManager

        // Register broadcast receiver for text input
        val filter = IntentFilter().apply {
            addAction(ACTION_INPUT_TEXT)
            addAction(ACTION_INPUT_KEY)
            addAction(ACTION_INPUT_BACKSPACE)
            addAction(ACTION_INPUT_ENTER)
            addAction(ACTION_INPUT_CLEAR)
        }

        textReceiver = object : BroadcastReceiver() {
            override fun onReceive(context: Context?, intent: Intent?) {
                when (intent?.action) {
                    ACTION_INPUT_TEXT -> handleInputText(intent)
                    ACTION_INPUT_KEY -> handleInputKey(intent)
                    ACTION_INPUT_BACKSPACE -> handleBackspace(intent)
                    ACTION_INPUT_ENTER -> handleEnter()
                    ACTION_INPUT_CLEAR -> handleClear()
                }
            }
        }

        registerReceiver(
            textReceiver,
            filter,
            "android.permission.DUMP",
            null,
            Context.RECEIVER_EXPORTED,
        )
        Log.i(TAG, "Broadcast receiver registered")

        val systemFilter = IntentFilter().apply {
            addAction(Intent.ACTION_POWER_DISCONNECTED)
            addAction(ACTION_USB_STATE)
        }
        systemReceiver = object : BroadcastReceiver() {
            override fun onReceive(context: Context?, intent: Intent?) {
                when (intent?.action) {
                    Intent.ACTION_POWER_DISCONNECTED -> restoreOnHostGone()
                    ACTION_USB_STATE -> {
                        if (intent?.getBooleanExtra(EXTRA_USB_CONNECTED, true) == false) {
                            restoreOnHostGone()
                        }
                    }
                }
            }
        }
        registerReceiver(
            systemReceiver,
            systemFilter,
            null,
            null,
            Context.RECEIVER_EXPORTED,
        )

        mainHandler.postDelayed(leaseWatchdog, WATCHDOG_INTERVAL_MS)
    }

    override fun onDestroy() {
        val target = restoreTarget
        val token = restoreToken
        if (target != null) {
            if (currentDefaultIme() == target) {
                leaseStore.clear(token)
            } else {
                verifyRestoreAfterDestroy(target, token)
            }
        }
        restoreTarget = null
        restoreToken = null
        mainHandler.removeCallbacksAndMessages(null)
        try {
            systemReceiver?.let { unregisterReceiver(it) }
        } catch (e: Exception) {
            Log.e(TAG, "Error unregistering system receiver", e)
        }
        super.onDestroy()
        try {
            textReceiver?.let { unregisterReceiver(it) }
        } catch (e: Exception) {
            Log.e(TAG, "Error unregistering receiver", e)
        }
        activeIC = null
        Log.i(TAG, "DroidLink IME destroyed")
    }

    override fun onEvaluateInputViewShown(): Boolean = true

    override fun onCreateInputView(): View {
        // Create a minimal banner view showing IME is active
        val layout = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            gravity = Gravity.CENTER
            setBackgroundColor(Color.parseColor("#1890ff"))
            setPadding(16, 8, 16, 8)
            layoutParams = LinearLayout.LayoutParams(
                LinearLayout.LayoutParams.MATCH_PARENT,
                LinearLayout.LayoutParams.WRAP_CONTENT
            )
        }

        val titleText = TextView(this).apply {
            text = getString(R.string.ime_banner)
            textSize = 14f
            setTextColor(Color.WHITE)
            gravity = Gravity.CENTER
        }

        val hintText = TextView(this).apply {
            text = "支持中文、日文、韩文、Emoji 等所有 Unicode 字符"
            textSize = 11f
            setTextColor(Color.parseColor("#e6f7ff"))
            gravity = Gravity.CENTER
        }

        val restoreButton = Button(this).apply {
            text = getString(R.string.ime_restore)
            textSize = 12f
            setOnClickListener { restoreOriginalIme(manual = true) }
        }

        layout.addView(titleText)
        layout.addView(hintText)
        layout.addView(restoreButton)

        return layout
    }

    private fun currentDefaultIme(): String? {
        return ImeLeasePolicy.normalizeImeId(
            Settings.Secure.getString(contentResolver, Settings.Secure.DEFAULT_INPUT_METHOD)
        )
    }

    private fun restoreOnHostGone() {
        if (leaseStore.isActive()) {
            restoreOriginalIme(manual = false)
        }
    }

    private fun restoreOriginalIme(manual: Boolean) {
        if (!leaseStore.isActive()) {
            if (manual) Toast.makeText(this, R.string.ime_restore_unavailable, Toast.LENGTH_SHORT).show()
            return
        }
        if (restoreTarget != null) return

        val candidates = imeManager.enabledInputMethodList.map { it.id }
        val target = ImeLeasePolicy.chooseRestoreIme(candidates, leaseStore.originalIme())
        if (target == null) {
            Log.w(TAG, "No alternative enabled IME available for restore")
            if (manual) Toast.makeText(this, R.string.ime_restore_unavailable, Toast.LENGTH_SHORT).show()
            return
        }

        restoreTarget = target
        restoreToken = leaseStore.token()
        try {
            switchInputMethod(target)
        } catch (e: Exception) {
            restoreTarget = null
            restoreToken = null
            Log.e(TAG, "Failed to request IME switch to $target", e)
            return
        }

        mainHandler.postDelayed({
            val pending = restoreTarget
            val pendingToken = restoreToken
            if (pending != null && currentDefaultIme() == pending) {
                leaseStore.clear(pendingToken)
                Log.i(TAG, "Restored original IME: $pending")
            } else {
                Log.w(TAG, "IME restore not confirmed yet: target=${pending ?: "none"}")
            }
            restoreTarget = null
            restoreToken = null
        }, RESTORE_VERIFY_DELAY_MS)
    }

    private fun verifyRestoreAfterDestroy(target: String, token: String?) {
        val appContext = applicationContext
        Thread {
            try {
                Thread.sleep(RESTORE_VERIFY_DELAY_MS)
                val current = Settings.Secure.getString(
                    appContext.contentResolver,
                    Settings.Secure.DEFAULT_INPUT_METHOD,
                )
                if (ImeLeasePolicy.normalizeImeId(current) == target) {
                    ImeLeaseStore(appContext).clear(token)
                    Log.i(TAG, "Restored original IME after service destroy: $target")
                }
            } catch (e: Exception) {
                Log.w(TAG, "Failed to verify IME restore after destroy", e)
            }
        }.start()
    }

    private fun isDirectTextEvent(event: KeyEvent): Boolean {
        if (event.action != KeyEvent.ACTION_DOWN) return false
        if (event.isCtrlPressed || event.isAltPressed || event.isMetaPressed) return false
        return event.unicodeChar in 0x20..0x7E
    }

    override fun onKeyDown(keyCode: Int, event: KeyEvent): Boolean {
        if (isDirectTextEvent(event)) {
            val ic = currentInputConnection ?: activeIC
            if (ic != null) {
                ic.commitText(event.unicodeChar.toChar().toString(), 1)
                return true
            }
        }
        return super.onKeyDown(keyCode, event)
    }

    override fun onKeyUp(keyCode: Int, event: KeyEvent): Boolean {
        if (event.action == KeyEvent.ACTION_UP &&
            !event.isCtrlPressed && !event.isAltPressed && !event.isMetaPressed &&
            event.unicodeChar in 0x20..0x7E
        ) {
            return true
        }
        return super.onKeyUp(keyCode, event)
    }

    override fun onStartInput(attribute: android.view.inputmethod.EditorInfo?, restarting: Boolean) {
        super.onStartInput(attribute, restarting)
        activeIC = currentInputConnection
        Log.d(TAG, "Input started, restarting=$restarting")
    }

    override fun onStartInputView(info: android.view.inputmethod.EditorInfo?, restarting: Boolean) {
        super.onStartInputView(info, restarting)
        activeIC = currentInputConnection
        Log.d(TAG, "Input view started")
    }

    override fun onFinishInput() {
        super.onFinishInput()
        activeIC = null
        Log.d(TAG, "Input finished")
    }

    override fun onBindInput() {
        super.onBindInput()
        activeIC = currentInputConnection
        Log.d(TAG, "Input bound")
    }

    override fun onUnbindInput() {
        super.onUnbindInput()
        activeIC = null
        Log.d(TAG, "Input unbound")
    }

    /**
     * Handle INPUT_TEXT action: commit text to input field.
     * Supports base64-encoded text for safe shell transmission.
     */
    private fun handleInputText(intent: Intent) {
        val ic = activeIC ?: run {
            Log.w(TAG, "No input connection available")
            return
        }

        try {
            val text = when {
                // Try base64-encoded text first (safer for shell)
                intent.hasExtra("text_b64") -> {
                    val encoded = intent.getStringExtra("text_b64") ?: return
                    val decoded = Base64.getDecoder().decode(encoded)
                    String(decoded, Charsets.UTF_8)
                }
                // Fall back to plain text
                intent.hasExtra("text") -> {
                    intent.getStringExtra("text") ?: return
                }
                else -> {
                    Log.w(TAG, "No text extra in INPUT_TEXT intent")
                    return
                }
            }

            if (text.isEmpty()) {
                Log.w(TAG, "Empty text received")
                return
            }

            // Commit the text to the input field
            ic.commitText(text, 1)
            Log.i(TAG, "Committed text: ${text.length} chars")
        } catch (e: Exception) {
            Log.e(TAG, "Error handling INPUT_TEXT", e)
        }
    }

    /**
     * Handle INPUT_KEY action: send key event.
     */
    private fun handleInputKey(intent: Intent) {
        val ic = activeIC ?: run {
            Log.w(TAG, "No input connection available")
            return
        }

        try {
            val keyCode = intent.getIntExtra("keyCode", -1)
            if (keyCode == -1) {
                Log.w(TAG, "No keyCode extra in INPUT_KEY intent")
                return
            }

            ic.sendKeyEvent(KeyEvent(KeyEvent.ACTION_DOWN, keyCode))
            ic.sendKeyEvent(KeyEvent(KeyEvent.ACTION_UP, keyCode))
            Log.i(TAG, "Sent key event: $keyCode")
        } catch (e: Exception) {
            Log.e(TAG, "Error handling INPUT_KEY", e)
        }
    }

    /**
     * Handle INPUT_BACKSPACE action: send N backspace key events.
     */
    private fun handleBackspace(intent: Intent) {
        val ic = activeIC ?: run {
            Log.w(TAG, "No input connection available")
            return
        }

        try {
            val count = intent.getIntExtra("count", 1)
            repeat(count) {
                ic.sendKeyEvent(KeyEvent(KeyEvent.ACTION_DOWN, KeyEvent.KEYCODE_DEL))
                ic.sendKeyEvent(KeyEvent(KeyEvent.ACTION_UP, KeyEvent.KEYCODE_DEL))
            }
            Log.i(TAG, "Sent $count backspace events")
        } catch (e: Exception) {
            Log.e(TAG, "Error handling INPUT_BACKSPACE", e)
        }
    }

    /**
     * Handle INPUT_ENTER action: send Enter key event.
     */
    private fun handleEnter() {
        val ic = activeIC ?: run {
            Log.w(TAG, "No input connection available")
            return
        }

        try {
            ic.sendKeyEvent(KeyEvent(KeyEvent.ACTION_DOWN, KeyEvent.KEYCODE_ENTER))
            ic.sendKeyEvent(KeyEvent(KeyEvent.ACTION_UP, KeyEvent.KEYCODE_ENTER))
            Log.i(TAG, "Sent Enter key event")
        } catch (e: Exception) {
            Log.e(TAG, "Error handling INPUT_ENTER", e)
        }
    }

    /**
     * Handle INPUT_CLEAR action: clear composition.
     */
    private fun handleClear() {
        val ic = activeIC ?: run {
            Log.w(TAG, "No input connection available")
            return
        }

        try {
            ic.finishComposingText()
            Log.i(TAG, "Cleared composition")
        } catch (e: Exception) {
            Log.e(TAG, "Error handling INPUT_CLEAR", e)
        }
    }
}
