package dev.fairlycertain.shelf.ui

import android.content.ClipData
import android.content.Context
import android.content.Intent
import android.net.Uri
import androidx.core.content.FileProvider
import java.io.File
import java.util.Locale
import java.util.UUID

object ClipboardFileShare {
    private const val CLIPBOARD_SUBDIR = "clipboard"
    private const val SHARE_SUBDIR = "share"
    private const val MAX_FILES_PER_DIR = 4
    private const val MAX_FILE_AGE_MS = 30L * 60L * 1_000L
    private val SAFE_ID_RE = Regex("[^A-Za-z0-9_-]")
    private val KNOWN_IMAGE_MIMES = setOf(
        "image/png",
        "image/jpeg",
        "image/webp",
        "image/gif",
    )

    fun authority(context: Context): String = "${context.packageName}.fileprovider"

    fun writeClipboardImage(
        context: Context,
        itemId: String,
        mime: String,
        bytes: ByteArray,
    ): Pair<Uri, String> = writeImageToSubdir(
        context = context,
        subdir = CLIPBOARD_SUBDIR,
        itemId = itemId,
        mime = mime,
        bytes = bytes,
    )

    fun writeShareImage(
        context: Context,
        itemId: String,
        mime: String,
        bytes: ByteArray,
    ): Pair<Uri, String> = writeImageToSubdir(
        context = context,
        subdir = SHARE_SUBDIR,
        itemId = itemId,
        mime = mime,
        bytes = bytes,
    )

    private fun writeImageToSubdir(
        context: Context,
        subdir: String,
        itemId: String,
        mime: String,
        bytes: ByteArray,
    ): Pair<Uri, String> {
        val resolvedMime = ClipMediaHelper.sniffImageMime(bytes)
            ?: ClipMediaHelper.normaliseImageMime(mime)?.takeIf { it in KNOWN_IMAGE_MIMES }
            ?: throw IllegalArgumentException("Unsupported image format")
        val dir = File(context.cacheDir, subdir)
        if (!dir.exists() && !dir.mkdirs()) {
            throw IllegalStateException("Could not create image cache directory")
        }
        val safeId = itemId.replace(SAFE_ID_RE, "_").ifBlank { "image" }.take(64)
        val ext = extensionForMime(resolvedMime)
        val file = File(dir, "${safeId}_${UUID.randomUUID().toString().take(8)}.$ext")
        file.writeBytes(bytes)
        pruneSubdir(dir, keepFile = file)
        val uri = FileProvider.getUriForFile(context, authority(context), file)
        return uri to resolvedMime
    }

    private fun pruneSubdir(dir: File, keepFile: File) {
        val now = System.currentTimeMillis()
        val files = dir.listFiles()
            ?.filter { it.isFile }
            ?.sortedByDescending { it.lastModified() }
            ?: return
        var kept = 0
        for (existing in files) {
            val isCurrent = existing.absolutePath == keepFile.absolutePath
            if (isCurrent) {
                kept += 1
                continue
            }
            val tooOld = (now - existing.lastModified()) > MAX_FILE_AGE_MS
            if (tooOld || kept >= MAX_FILES_PER_DIR) {
                existing.delete()
            } else {
                kept += 1
            }
        }
    }

    fun clearClipboardImageCache(context: Context) {
        for (subdir in listOf(CLIPBOARD_SUBDIR, SHARE_SUBDIR)) {
            val dir = File(context.cacheDir, subdir)
            if (!dir.exists()) continue
            dir.listFiles()?.forEach { entry ->
                entry.deleteRecursively()
            }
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
