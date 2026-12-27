package dev.fairlycertain.shelf.ui

import android.content.ClipData
import android.content.Context
import android.content.Intent
import android.net.Uri
import androidx.core.content.FileProvider
import java.io.File
import java.util.Locale

object ClipboardFileShare {
    private const val CACHE_SUBDIR = "clipboard"
    private val SAFE_ID_RE = Regex("[^A-Za-z0-9_-]")

    fun authority(context: Context): String = "${context.packageName}.fileprovider"

    fun writeClipboardImage(
        context: Context,
        itemId: String,
        mime: String,
        bytes: ByteArray,
    ): Uri {
        val dir = File(context.cacheDir, CACHE_SUBDIR)
        if (!dir.exists() && !dir.mkdirs()) {
            throw IllegalStateException("Could not create clipboard image cache directory")
        }
        val safeId = itemId.replace(SAFE_ID_RE, "_").ifBlank { "image" }.take(64)
        val ext = extensionForMime(mime)
        val file = File(dir, "$safeId.$ext")
        file.writeBytes(bytes)
        // Clean old files after writing so lazy readers of earlier copies only lose stale ones
        // once a newer image replaces them.
        dir.listFiles()?.forEach { existing ->
            if (existing.absolutePath != file.absolutePath && existing.isFile) {
                existing.delete()
            }
        }
        return FileProvider.getUriForFile(context, authority(context), file)
    }

    fun clearClipboardImageCache(context: Context) {
        val dir = File(context.cacheDir, CACHE_SUBDIR)
        if (!dir.exists()) return
        dir.listFiles()?.forEach { entry ->
            entry.deleteRecursively()
        }
    }

    fun buildImageShareIntent(
        context: Context,
        uri: Uri,
        mime: String,
        title: String?,
    ): Intent {
        val label = title?.trim()?.takeIf { it.isNotEmpty() } ?: "Shelf image"
        val sendIntent = Intent(Intent.ACTION_SEND).apply {
            type = mime.ifBlank { "image/*" }
            putExtra(Intent.EXTRA_STREAM, uri)
            if (!title.isNullOrBlank()) {
                putExtra(Intent.EXTRA_SUBJECT, title.trim())
            }
            clipData = ClipData.newUri(context.contentResolver, label, uri)
            addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
        }
        return Intent.createChooser(sendIntent, label)
    }

    fun buildTextShareIntent(text: String, title: String?): Intent {
        val label = title?.trim()?.takeIf { it.isNotEmpty() } ?: "Share clip"
        val sendIntent = Intent(Intent.ACTION_SEND).apply {
            type = "text/plain"
            putExtra(Intent.EXTRA_TEXT, text)
            if (!title.isNullOrBlank()) {
                putExtra(Intent.EXTRA_SUBJECT, title.trim())
            }
        }
        return Intent.createChooser(sendIntent, label)
    }

    private fun extensionForMime(mime: String): String =
        when (mime.substringBefore(';').trim().lowercase(Locale.ROOT)) {
            "image/png" -> "png"
            "image/jpeg", "image/jpg" -> "jpg"
            "image/webp" -> "webp"
            "image/gif" -> "gif"
            else -> "png"
        }
}
