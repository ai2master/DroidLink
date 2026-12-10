package com.droidlink.companion.data

import android.Manifest
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.util.Log
import androidx.core.content.ContextCompat
import com.droidlink.companion.CompanionVersion
import com.droidlink.companion.providers.CallLogProvider
import com.droidlink.companion.providers.ContactProvider
import com.droidlink.companion.providers.SmsProvider
import com.google.gson.GsonBuilder
import java.io.File
import java.io.FileOutputStream
import java.util.concurrent.Executors

/**
 * Handles data export requests from the desktop app via ADB broadcast commands.
 * All communication is pure ADB over USB - no TCP/HTTP involved.
 *
 * 细粒度权限检查：每个导出操作独立检查所需权限。
 * 如果权限未授予，返回明确的错误信息而不是崩溃。
 * Granular permission check: each export operation independently checks required permission.
 * Returns clear error message if permission not granted instead of crashing.
 *
 * Pattern:
 * 1. Desktop sends: adb shell am broadcast -a com.droidlink.EXPORT_CONTACTS --es output_path /data/local/tmp/.droidlink_contacts.json
 * 2. This receiver checks permission, queries ContentProviders and writes JSON to the specified file
 * 3. Desktop retrieves: adb pull /data/local/tmp/.droidlink_contacts.json
 */
class DataExportReceiver : BroadcastReceiver() {

    companion object {
        private const val TAG = "DataExportReceiver"
        const val ACTION_EXPORT_CONTACTS = "com.droidlink.EXPORT_CONTACTS"
        const val ACTION_EXPORT_MESSAGES = "com.droidlink.EXPORT_MESSAGES"
        const val ACTION_EXPORT_CALLLOGS = "com.droidlink.EXPORT_CALLLOGS"
        const val ACTION_EXPORT_CHANGES = "com.droidlink.EXPORT_CHANGES"

        private val EXPORT_EXECUTOR = Executors.newSingleThreadExecutor { runnable ->
            Thread(runnable, "droidlink-export").apply { isDaemon = true }
        }
    }

    private val gson = GsonBuilder()
        .disableHtmlEscaping()
        .create()

    override fun onReceive(context: Context?, intent: Intent?) {
        if (context == null || intent == null) {
            Log.w(TAG, "Null context or intent")
            return
        }

        // ContentProvider queries can take several seconds for large message or
        // call-log stores. Keep the broadcast alive while doing the work off the
        // main thread instead of risking the 10s broadcast timeout.
        val pendingResult = goAsync()
        val outputPath = intent.getStringExtra("output_path")
        val since = intent.getLongExtra("since", 0L)
        val action = intent.action

        EXPORT_EXECUTOR.execute {
            try {
                if (outputPath != null && !isAllowedPath(outputPath)) {
                    Log.e(TAG, "Rejected output path: $outputPath")
                    return@execute
                }
                when (action) {
                    ACTION_EXPORT_CONTACTS -> handleExportContacts(context, outputPath)
                    ACTION_EXPORT_MESSAGES -> handleExportMessages(context, outputPath)
                    ACTION_EXPORT_CALLLOGS -> handleExportCallLogs(context, outputPath)
                    ACTION_EXPORT_CHANGES -> handleExportChanges(context, outputPath, since)
                    else -> Log.w(TAG, "Unknown action: $action")
                }
            } finally {
                pendingResult.finish()
            }
        }
    }

    private fun isAllowedPath(path: String): Boolean {
        return path.startsWith("/data/local/tmp/.droidlink_") && !path.contains("..")
    }

    private fun writeJson(path: String, json: String) {
        FileOutputStream(File(path)).use { out ->
            out.write(json.toByteArray(Charsets.UTF_8))
            out.flush()
            out.fd.sync()
        }
    }

    private fun handleExportContacts(context: Context, outputPath: String?) {
        val path = outputPath ?: "/data/local/tmp/.droidlink_contacts.json"
        // 检查联系人权限 / Check contacts permission
        if (!hasPermission(context, Manifest.permission.READ_CONTACTS)) {
            writePermissionError(path, "READ_CONTACTS")
            return
        }
        try {
            val provider = ContactProvider(context)
            val contacts = provider.getAllContacts()
            val json = gson.toJson(contacts)
            writeJson(path, json)
            Log.i(TAG, "Exported ${contacts.size} contacts to $path")
        } catch (e: Exception) {
            Log.e(TAG, "Error exporting contacts", e)
            writeError(path, e)
        }
    }

    private fun handleExportMessages(context: Context, outputPath: String?) {
        val path = outputPath ?: "/data/local/tmp/.droidlink_messages.json"
        // 检查短信权限 / Check SMS permission
        if (!hasPermission(context, Manifest.permission.READ_SMS)) {
            writePermissionError(path, "READ_SMS")
            return
        }
        try {
            val provider = SmsProvider(context)
            val messages = provider.getAllMessages()
            val json = gson.toJson(messages)
            writeJson(path, json)
            Log.i(TAG, "Exported ${messages.size} messages to $path")
        } catch (e: Exception) {
            Log.e(TAG, "Error exporting messages", e)
            writeError(path, e)
        }
    }

    private fun handleExportCallLogs(context: Context, outputPath: String?) {
        val path = outputPath ?: "/data/local/tmp/.droidlink_calllogs.json"
        // 检查通话记录权限 / Check call log permission
        if (!hasPermission(context, Manifest.permission.READ_CALL_LOG)) {
            writePermissionError(path, "READ_CALL_LOG")
            return
        }
        try {
            val provider = CallLogProvider(context)
            val callLogs = provider.getAllCallLogs()
            val json = gson.toJson(callLogs)
            writeJson(path, json)
            Log.i(TAG, "Exported ${callLogs.size} call logs to $path")
        } catch (e: Exception) {
            Log.e(TAG, "Error exporting call logs", e)
            writeError(path, e)
        }
    }

    /**
     * 处理 EXPORT_CHANGES 请求：返回自 since 以来各类型的变化数量 + 协议版本号
     * Handle EXPORT_CHANGES request: return per-type change counts since a timestamp
     * plus the protocol version.
     *
     * Desktop 调用路径 / Desktop call path:
     *   adb shell am broadcast -a com.droidlink.EXPORT_CHANGES \
     *     --es output_path '/data/local/tmp/.droidlink_changes.json' \
     *     --el since 1700000000000 \
     *     -n com.droidlink.companion/.data.DataExportReceiver
     *
     * 输出 JSON 格式 / Output JSON format:
     *   {
     *     "contacts": 1,           // 自 since 以来变化的联系人数量 / changed contact count
     *     "messages": 0,           // 自 since 以来变化的短信数量 / changed SMS count
     *     "callLogs": 1,
     *     "protocolVersion": 1     // 协议版本号 / protocol version number
     *   }
     *
     * @see CompanionVersion.PROTOCOL_VERSION - 协议版本常量定义
     *                                          Protocol version constant definition
     */
    private fun handleExportChanges(context: Context, outputPath: String?, since: Long) {
        val path = outputPath ?: "/data/local/tmp/.droidlink_changes.json"
        try {
            // Long.MAX_VALUE is the desktop's "protocol version only" probe;
            // avoid loading every record just to report zero changes.
            val contacts: Int
            val messages: Int
            val callLogs: Int
            if (since == Long.MAX_VALUE) {
                contacts = 0
                messages = 0
                callLogs = 0
            } else {
                contacts = if (hasPermission(context, Manifest.permission.READ_CONTACTS)) {
                    ContactProvider(context).getContactsChangedSince(since).size
                } else {
                    0
                }
                messages = if (hasPermission(context, Manifest.permission.READ_SMS)) {
                    SmsProvider(context).getMessagesChangedSince(since).size
                } else {
                    0
                }
                callLogs = if (hasPermission(context, Manifest.permission.READ_CALL_LOG)) {
                    CallLogProvider(context).getCallLogsChangedSince(since).size
                } else {
                    0
                }
            }

            val changeSummary = mapOf(
                "contacts" to contacts,
                "messages" to messages,
                "callLogs" to callLogs,
                "protocolVersion" to CompanionVersion.PROTOCOL_VERSION
            )

            val json = gson.toJson(changeSummary)
            writeJson(path, json)
            Log.i(TAG, "Exported change summary to $path (protocol v${CompanionVersion.PROTOCOL_VERSION})")
        } catch (e: Exception) {
            Log.e(TAG, "Error exporting changes", e)
            writeError(path, e)
        }
    }

    private fun hasPermission(context: Context, permission: String): Boolean {
        return ContextCompat.checkSelfPermission(context, permission) == PackageManager.PERMISSION_GRANTED
    }

    private fun writePermissionError(path: String, permissionName: String) {
        try {
            val error = mapOf(
                "error" to "PERMISSION_DENIED",
                "permission" to permissionName,
                "message" to "Permission $permissionName not granted. Please grant it in the DroidLink Companion app."
            )
            writeJson(path, gson.toJson(error))
            Log.w(TAG, "Permission $permissionName not granted, wrote error to $path")
        } catch (writeError: Exception) {
            Log.e(TAG, "Failed to write permission error file", writeError)
        }
    }

    private fun writeError(path: String, e: Exception) {
        try {
            val error = mapOf("error" to (e.message ?: "Unknown error"))
            writeJson(path, gson.toJson(error))
        } catch (writeError: Exception) {
            Log.e(TAG, "Failed to write error file", writeError)
        }
    }
}
