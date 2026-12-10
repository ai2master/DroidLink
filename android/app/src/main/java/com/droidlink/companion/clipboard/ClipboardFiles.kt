package com.droidlink.companion.clipboard

import java.io.File
import java.io.FileOutputStream

/**
 * Shared file safety helpers for clipboard receivers/activities.
 * Only files under the DroidLink-owned /data/local/tmp/.droidlink_* paths
 * are accepted, and writes are flushed to disk before the file is read back
 * by the desktop.
 */
internal object ClipboardFiles {
    private const val TEMP_PREFIX = "/data/local/tmp/.droidlink_"

    fun isAllowedPath(path: String): Boolean {
        return path.startsWith(TEMP_PREFIX) && !path.contains("..")
    }

    fun writeTextDurably(file: File, text: String) {
        FileOutputStream(file).use { out ->
            out.write(text.toByteArray(Charsets.UTF_8))
            out.flush()
            out.fd.sync()
        }
    }
}
