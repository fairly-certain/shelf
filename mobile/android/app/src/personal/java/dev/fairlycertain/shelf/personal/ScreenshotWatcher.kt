package dev.fairlycertain.shelf.personal

import android.Manifest
import android.app.Notification
import android.app.PendingIntent
import android.content.ContentResolver
import android.content.ContentUris
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.database.ContentObserver
import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.graphics.Matrix
import android.media.ExifInterface
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.provider.MediaStore
import android.util.Log
import androidx.core.app.NotificationCompat
import androidx.core.app.NotificationManagerCompat
import androidx.core.content.ContextCompat
import dev.fairlycertain.shelf.R
import dev.fairlycertain.shelf.ShelfApp
import dev.fairlycertain.shelf.data.ClipUploadWorker
import dev.fairlycertain.shelf.ui.ShelfPalette
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.delay
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.launch
import java.io.ByteArrayOutputStream
import java.io.File
import java.io.IOException
import kotlin.coroutines.coroutineContext

/**
 * Pure JVM helper logic for screenshot candidate filtering, MIME normalisation/sniffing,
 * deduplication, and naming.
 */
object ScreenshotFilter {
    const val MAX_AGE_MS = 15_000L
    const val MAX_FUTURE_SKEW_MS = 5_000L
    const val MAX_IMAGE_BYTES = 16L * 1024L * 1024L
    const val NOTIFICATION_ID_BASE = 3000
    const val NOTIFICATION_ID_RANGE = 100_000

    private val STANDARD_UPLOAD_MIMES = setOf(
        "image/png",
        "image/jpeg",
        "image/webp",
        "image/gif",
    )

    private val HEIC_BRANDS = setOf(
        "heic",
        "heix",
        "hevc",
        "hevx",
        "heim",
        "heis",
        "hevm",
        "hevs",
    )

    private val HEIF_BRANDS = setOf("mif1", "msf1")
    private val AVIF_BRANDS = setOf("avif", "avis")

    fun isScreenshotCandidate(
        relativePath: String?,
        displayName: String?,
        isPending: Int,
        dateAddedSecs: Long,
        nowMs: Long,
        maxAgeMs: Long = MAX_AGE_MS,
    ): Boolean {
        if (isPending != 0) return false
        if (dateAddedSecs <= 0L) return false

        val matchesPath = relativePath?.contains("Screenshots", ignoreCase = true) == true
        val matchesName = displayName?.startsWith("Screenshot", ignoreCase = true) == true
        if (!matchesPath && !matchesName) return false

        val ageMs = nowMs - (dateAddedSecs * 1_000L)
        return ageMs >= -MAX_FUTURE_SKEW_MS && ageMs < maxAgeMs
    }

    fun normalizeImageMime(rawMime: String?): String? {
        val cleaned = rawMime?.substringBefore(';')?.trim()?.lowercase()
        if (cleaned.isNullOrEmpty() || !cleaned.startsWith("image/")) return null
        return when (cleaned) {
            "image/jpg", "image/pjpeg" -> "image/jpeg"
            "image/x-png" -> "image/png"
            "image/x-ms-bmp" -> "image/bmp"
            else -> cleaned
        }
    }

    fun sniffImageMime(header: ByteArray, length: Int = header.size): String? {
        val len = length.coerceAtMost(header.size)
        if (len >= 8 &&
            header[0] == 0x89.toByte() &&
            header[1] == 0x50.toByte() &&
            header[2] == 0x4E.toByte() &&
            header[3] == 0x47.toByte() &&
            header[4] == 0x0D.toByte() &&
            header[5] == 0x0A.toByte() &&
            header[6] == 0x1A.toByte() &&
            header[7] == 0x0A.toByte()
        ) {
            return "image/png"
        }

        if (len >= 3 &&
            header[0] == 0xFF.toByte() &&
            header[1] == 0xD8.toByte() &&
            header[2] == 0xFF.toByte()
        ) {
            return "image/jpeg"
        }

        if (len >= 6 &&
            header[0] == 'G'.code.toByte() &&
            header[1] == 'I'.code.toByte() &&
            header[2] == 'F'.code.toByte() &&
            header[3] == '8'.code.toByte() &&
            (header[4] == '7'.code.toByte() || header[4] == '9'.code.toByte()) &&
            header[5] == 'a'.code.toByte()
        ) {
            return "image/gif"
        }

        if (len >= 12 &&
            header[0] == 'R'.code.toByte() &&
            header[1] == 'I'.code.toByte() &&
            header[2] == 'F'.code.toByte() &&
            header[3] == 'F'.code.toByte() &&
            header[8] == 'W'.code.toByte() &&
            header[9] == 'E'.code.toByte() &&
            header[10] == 'B'.code.toByte() &&
            header[11] == 'P'.code.toByte()
        ) {
            return "image/webp"
        }

        if (len >= 2 &&
            header[0] == 'B'.code.toByte() &&
            header[1] == 'M'.code.toByte()
        ) {
            return "image/bmp"
        }

        if (len >= 12 &&
            header[4] == 'f'.code.toByte() &&
            header[5] == 't'.code.toByte() &&
            header[6] == 'y'.code.toByte() &&
            header[7] == 'p'.code.toByte()
        ) {
            val brand = String(header, 8, 4, Charsets.US_ASCII).lowercase()
            return when {
                brand in HEIC_BRANDS -> "image/heic"
                brand in HEIF_BRANDS -> "image/heif"
                brand in AVIF_BRANDS -> "image/avif"
                else -> null
            }
        }

        return null
    }

    fun isStandardUploadMime(mime: String): Boolean = mime in STANDARD_UPLOAD_MIMES

    fun resolveImageMime(sniffedMime: String?, declaredMime: String?): String =
        sniffedMime ?: normalizeImageMime(declaredMime) ?: "image/png"

    fun notificationIdForMedia(mediaId: Long): Int {
        val positive = mediaId and 0x7FFF_FFFFL
        return NOTIFICATION_ID_BASE + (positive % NOTIFICATION_ID_RANGE.toLong()).toInt()
    }

    fun sanitizeFilename(displayName: String?, mediaId: Long, mime: String?): String {
        val cleaned = displayName
            ?.substringAfterLast('/')
            ?.substringAfterLast('\\')
            ?.replace(Regex("[^A-Za-z0-9._-]"), "_")
            ?.trim('.', '_')
            ?.takeIf { it.isNotEmpty() }
        if (cleaned != null) return cleaned
        val ext = when (normalizeImageMime(mime)) {
            "image/jpeg" -> "jpg"
            "image/webp" -> "webp"
            "image/gif" -> "gif"
            else -> "png"
        }
        return "screenshot-$mediaId.$ext"
    }

    fun replaceExtension(filename: String, newExt: String): String {
        val cleanExt = newExt.trimStart('.')
        val base = filename.substringBeforeLast('.', missingDelimiterValue = filename)
            .ifEmpty { filename }
        return "$base.$cleanExt"
    }
}

class SeenMediaIdRing(private val capacity: Int = 64) {
    init {
        require(capacity > 0) { "capacity must be positive" }
    }

    private val queue = ArrayDeque<Long>(capacity)
    private val set = HashSet<Long>(capacity)

    @Synchronized
    fun markSeenIfNew(mediaId: Long): Boolean {
        if (set.contains(mediaId)) return false
        addInternal(mediaId)
        return true
    }

    @Synchronized
    fun markSeen(mediaId: Long) {
        if (set.contains(mediaId)) return
        addInternal(mediaId)
    }

    @Synchronized
    fun contains(mediaId: Long): Boolean = set.contains(mediaId)

    private fun addInternal(mediaId: Long) {
        while (queue.size >= capacity) {
            val evicted = queue.removeFirst()
            set.remove(evicted)
        }
        queue.addLast(mediaId)
        set.add(mediaId)
    }
}

data class TempImageFile(
    val file: File,
    val mime: String,
    val filename: String,
)

class ScreenshotWatcher(
    context: Context,
    private val scope: CoroutineScope,
) {
    private val appContext = context.applicationContext
    private val shelfApp = appContext as ShelfApp
    private var registered = false
    private var watcherJob: Job? = null
    @Volatile
    private var scanTrigger: Channel<Unit>? = null

    private val observer = object : ContentObserver(Handler(Looper.getMainLooper())) {
        override fun onChange(selfChange: Boolean, uri: Uri?) {
            scheduleScan()
        }
    }

    @Synchronized
    fun start() {
        if (registered) return
        if (!hasMediaPermission(appContext)) return
        val channel = Channel<Unit>(capacity = Channel.CONFLATED)
        scanTrigger = channel
        watcherJob = scope.launch(Dispatchers.IO) {
            for (ignored in channel) {
                delay(SCAN_DEBOUNCE_MS)
                scanRecentScreenshots()
            }
        }
        try {
            appContext.contentResolver.registerContentObserver(
                MediaStore.Images.Media.EXTERNAL_CONTENT_URI,
                true,
                observer,
            )
            registered = true
        } catch (e: SecurityException) {
            Log.w(TAG, "Unable to register screenshot observer: ${e.message}")
            watcherJob?.cancel()
            watcherJob = null
            channel.close()
            scanTrigger = null
        }
    }

    @Synchronized
    fun stop() {
        if (!registered) return
        runCatching { appContext.contentResolver.unregisterContentObserver(observer) }
        scanTrigger?.close()
        scanTrigger = null
        watcherJob?.cancel()
        watcherJob = null
        registered = false
    }

    private fun scheduleScan() {
        // Conflated trigger coalesces rapid bursts without cancelling an in-flight scan.
        scanTrigger?.trySend(Unit)
    }

    private suspend fun scanRecentScreenshots() {
        val initialConfig = shelfApp.credentialsStore.current() ?: return
        if (!initialConfig.watchScreenshots && !initialConfig.autoUploadScreenshots) return

        val projection = arrayOf(
            MediaStore.Images.Media._ID,
            MediaStore.Images.Media.RELATIVE_PATH,
            MediaStore.Images.Media.DISPLAY_NAME,
            MediaStore.Images.Media.MIME_TYPE,
            MediaStore.Images.Media.IS_PENDING,
            MediaStore.Images.Media.DATE_ADDED,
            MediaStore.Images.Media.SIZE,
        )
        val queryArgs = Bundle().apply {
            putString(
                ContentResolver.QUERY_ARG_SQL_SORT_ORDER,
                "${MediaStore.Images.Media.DATE_ADDED} DESC",
            )
            putInt(ContentResolver.QUERY_ARG_LIMIT, RECENT_QUERY_LIMIT)
        }
        val nowMs = System.currentTimeMillis()
        val candidates = ArrayList<ScreenshotCandidate>()
        try {
            appContext.contentResolver.query(
                MediaStore.Images.Media.EXTERNAL_CONTENT_URI,
                projection,
                queryArgs,
                null,
            )?.use { cursor ->
                val idCol = cursor.getColumnIndexOrThrow(MediaStore.Images.Media._ID)
                val relPathCol = cursor.getColumnIndexOrThrow(MediaStore.Images.Media.RELATIVE_PATH)
                val nameCol = cursor.getColumnIndexOrThrow(MediaStore.Images.Media.DISPLAY_NAME)
                val mimeCol = cursor.getColumnIndexOrThrow(MediaStore.Images.Media.MIME_TYPE)
                val pendingCol = cursor.getColumnIndexOrThrow(MediaStore.Images.Media.IS_PENDING)
                val addedCol = cursor.getColumnIndexOrThrow(MediaStore.Images.Media.DATE_ADDED)
                val sizeCol = cursor.getColumnIndexOrThrow(MediaStore.Images.Media.SIZE)

                while (cursor.moveToNext()) {
                    val mediaId = cursor.getLong(idCol)
                    if (seenRing.contains(mediaId)) continue

                    val relativePath = cursor.getString(relPathCol)
                    val displayName = cursor.getString(nameCol)
                    val mime = cursor.getString(mimeCol)?.takeIf { it.isNotBlank() } ?: "image/png"
                    val isPending = cursor.getInt(pendingCol)
                    val dateAddedSecs = cursor.getLong(addedCol)
                    val byteSize = cursor.getLong(sizeCol)

                    if (byteSize <= 0L || byteSize > ScreenshotFilter.MAX_IMAGE_BYTES) continue
                    val matches = ScreenshotFilter.isScreenshotCandidate(
                        relativePath = relativePath,
                        displayName = displayName,
                        isPending = isPending,
                        dateAddedSecs = dateAddedSecs,
                        nowMs = nowMs,
                    )
                    if (!matches) continue

                    val itemUri = ContentUris.withAppendedId(
                        MediaStore.Images.Media.EXTERNAL_CONTENT_URI,
                        mediaId,
                    )
                    candidates.add(
                        ScreenshotCandidate(
                            mediaId = mediaId,
                            uri = itemUri,
                            displayName = displayName,
                            mime = mime,
                        ),
                    )
                }
            }
        } catch (e: SecurityException) {
            Log.w(TAG, "Screenshot query denied: ${e.message}")
            return
        } catch (e: RuntimeException) {
            Log.w(TAG, "Screenshot query failed: ${e.message}")
            return
        }

        if (candidates.isEmpty()) return

        // Process oldest-to-newest so rapid bursts preserve capture order.
        for (candidate in candidates.asReversed()) {
            coroutineContext.ensureActive()

            // Re-read consent immediately before each candidate.
            val config = shelfApp.credentialsStore.current() ?: return
            if (!config.watchScreenshots && !config.autoUploadScreenshots) return

            if (!seenRing.markSeenIfNew(candidate.mediaId)) continue

            if (config.autoUploadScreenshots) {
                enqueueScreenshotUpload(candidate, initialPairingId = config.pairingId)
            } else {
                // Privacy invariant: never silently upload screenshots without auto-upload opt-in.
                postConfirmNotification(candidate)
            }
        }
    }

    private suspend fun enqueueScreenshotUpload(
        candidate: ScreenshotCandidate,
        initialPairingId: String,
    ) {
        val result = copyContentUriToTempFile(
            context = appContext,
            uri = candidate.uri,
            displayName = candidate.displayName,
            mime = candidate.mime,
            mediaId = candidate.mediaId,
        )
        result.fold(
            onSuccess = { temp ->
                // Re-verify consent & pairing after disk copy/transcode before enqueueing upload.
                val latestConfig = try {
                    shelfApp.credentialsStore.current()
                } catch (e: Throwable) {
                    runCatching { temp.file.delete() }
                    throw e
                }
                if (latestConfig == null ||
                    !latestConfig.autoUploadScreenshots ||
                    latestConfig.pairingId != initialPairingId
                ) {
                    runCatching { temp.file.delete() }
                    return
                }
                ClipUploadWorker.enqueueImage(
                    context = appContext,
                    filePath = temp.file.absolutePath,
                    mime = temp.mime,
                    filename = temp.filename,
                    idempotencyKey = "ss-${candidate.mediaId}",
                    pairingId = latestConfig.pairingId,
                    title = temp.filename,
                    isAutoScreenshot = true,
                )
            },
            onFailure = { err ->
                Log.w(TAG, "Auto-upload screenshot copy failed for ${candidate.mediaId}: ${err.message}")
            },
        )
    }

    private fun postConfirmNotification(candidate: ScreenshotCandidate) {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU &&
            ContextCompat.checkSelfPermission(appContext, Manifest.permission.POST_NOTIFICATIONS) !=
            PackageManager.PERMISSION_GRANTED
        ) {
            return
        }

        val notificationId = ScreenshotFilter.notificationIdForMedia(candidate.mediaId)
        val sendIntent = Intent(appContext, ScreenshotConfirmReceiver::class.java).apply {
            action = ScreenshotConfirmReceiver.ACTION_SEND_SCREENSHOT
            putExtra(ScreenshotConfirmReceiver.EXTRA_MEDIA_ID, candidate.mediaId)
            putExtra(ScreenshotConfirmReceiver.EXTRA_URI, candidate.uri.toString())
            putExtra(ScreenshotConfirmReceiver.EXTRA_DISPLAY_NAME, candidate.displayName)
            putExtra(ScreenshotConfirmReceiver.EXTRA_MIME, candidate.mime)
            putExtra(ScreenshotConfirmReceiver.EXTRA_NOTIFICATION_ID, notificationId)
        }
        val sendPending = PendingIntent.getBroadcast(
            appContext,
            notificationId * 10 + 1,
            sendIntent,
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )

        val dismissIntent = Intent(appContext, ScreenshotConfirmReceiver::class.java).apply {
            action = ScreenshotConfirmReceiver.ACTION_SKIP_SCREENSHOT
            putExtra(ScreenshotConfirmReceiver.EXTRA_MEDIA_ID, candidate.mediaId)
            putExtra(ScreenshotConfirmReceiver.EXTRA_NOTIFICATION_ID, notificationId)
        }
        val dismissPending = PendingIntent.getBroadcast(
            appContext,
            notificationId * 10 + 2,
            dismissIntent,
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )

        val publicNotification: Notification = NotificationCompat.Builder(
            appContext,
            ShelfApp.CHANNEL_SCREENSHOTS,
        )
            .setSmallIcon(R.drawable.ic_notification_shelf)
            .setColor(ShelfPalette.light.primary)
            .setContentTitle(appContext.getString(R.string.personal_clip_public_title))
            .setContentText(appContext.getString(R.string.personal_screenshot_public_body))
            .build()

        // Generic private notification: never include screenshot thumbnails or previews.
        val notification = NotificationCompat.Builder(appContext, ShelfApp.CHANNEL_SCREENSHOTS)
            .setSmallIcon(R.drawable.ic_notification_shelf)
            .setColor(ShelfPalette.light.primary)
            .setContentTitle(appContext.getString(R.string.personal_screenshot_prompt_title))
            .setContentText(appContext.getString(R.string.personal_screenshot_prompt_body))
            .setPriority(NotificationCompat.PRIORITY_DEFAULT)
            .setAutoCancel(true)
            .setVisibility(NotificationCompat.VISIBILITY_PRIVATE)
            .setPublicVersion(publicNotification)
            .addAction(
                0,
                appContext.getString(R.string.personal_action_send),
                sendPending,
            )
            .addAction(
                0,
                appContext.getString(R.string.personal_action_dismiss),
                dismissPending,
            )
            .build()

        try {
            NotificationManagerCompat.from(appContext).notify(notificationId, notification)
        } catch (e: SecurityException) {
            Log.w(TAG, "Screenshot prompt notification denied: ${e.message}")
        }
    }

    private data class ScreenshotCandidate(
        val mediaId: Long,
        val uri: Uri,
        val displayName: String?,
        val mime: String,
    )

    companion object {
        private const val TAG = "ScreenshotWatcher"
        private const val RECENT_QUERY_LIMIT = 20
        private const val SCAN_DEBOUNCE_MS = 300L
        private const val MAGIC_HEADER_BYTES = 32
        private val seenRing = SeenMediaIdRing(capacity = 128)

        fun markIgnored(mediaId: Long) {
            seenRing.markSeen(mediaId)
        }

        fun hasMediaPermission(context: Context): Boolean {
            val permission = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                Manifest.permission.READ_MEDIA_IMAGES
            } else {
                Manifest.permission.READ_EXTERNAL_STORAGE
            }
            return ContextCompat.checkSelfPermission(context, permission) ==
                PackageManager.PERMISSION_GRANTED
        }

        fun copyContentUriToTempFile(
            context: Context,
            uri: Uri,
            displayName: String?,
            mime: String?,
            mediaId: Long,
        ): Result<TempImageFile> = runCatching {
            if (!uri.scheme.equals("content", ignoreCase = true)) {
                throw SecurityException("Refusing non-content screenshot URI scheme: ${uri.scheme}")
            }
            val declaredMime = ScreenshotFilter.normalizeImageMime(mime)
                ?: ScreenshotFilter.normalizeImageMime(context.contentResolver.getType(uri))
            val cacheDir = File(context.cacheDir, "pending_uploads").apply { mkdirs() }
            val tempFile = File.createTempFile("shelf_ss_${mediaId}_", ".tmp", cacheDir)

            val header = ByteArray(MAGIC_HEADER_BYTES)
            var headerLen = 0
            try {
                val input = context.contentResolver.openInputStream(uri)
                    ?: throw IOException("Unable to open screenshot stream")
                input.use { inStream ->
                    tempFile.outputStream().use { outStream ->
                        val buffer = ByteArray(16 * 1024)
                        var total = 0L
                        while (true) {
                            val read = inStream.read(buffer)
                            if (read < 0) break
                            if (headerLen < MAGIC_HEADER_BYTES) {
                                val toCopy = minOf(read, MAGIC_HEADER_BYTES - headerLen)
                                System.arraycopy(buffer, 0, header, headerLen, toCopy)
                                headerLen += toCopy
                            }
                            total += read
                            if (total > ScreenshotFilter.MAX_IMAGE_BYTES) {
                                throw IOException("Screenshot exceeds 16 MiB limit")
                            }
                            outStream.write(buffer, 0, read)
                        }
                        if (total <= 0L) {
                            throw IOException("Screenshot file is empty")
                        }
                    }
                }
            } catch (e: Throwable) {
                runCatching { tempFile.delete() }
                throw e
            }

            val sniffedMime = ScreenshotFilter.sniffImageMime(header, headerLen)
            val resolvedMime = ScreenshotFilter.resolveImageMime(sniffedMime, declaredMime)
            val safeName = ScreenshotFilter.sanitizeFilename(displayName, mediaId, resolvedMime)

            if (ScreenshotFilter.isStandardUploadMime(resolvedMime)) {
                TempImageFile(file = tempFile, mime = resolvedMime, filename = safeName)
            } else {
                // Transcode non-standard formats (e.g. HEIC/HEIF/AVIF/BMP) to JPEG.
                try {
                    val jpegFile = transcodeToJpeg(tempFile, cacheDir, mediaId)
                    val jpegName = ScreenshotFilter.replaceExtension(safeName, "jpg")
                    TempImageFile(file = jpegFile, mime = "image/jpeg", filename = jpegName)
                } finally {
                    runCatching { tempFile.delete() }
                }
            }
        }

        private fun transcodeToJpeg(sourceFile: File, cacheDir: File, mediaId: Long): File {
            val orientation = runCatching {
                ExifInterface(sourceFile.absolutePath)
                    .getAttributeInt(ExifInterface.TAG_ORIENTATION, ExifInterface.ORIENTATION_NORMAL)
            }.getOrDefault(ExifInterface.ORIENTATION_NORMAL)

            val decoded = BitmapFactory.decodeFile(sourceFile.absolutePath)
                ?: throw IOException("Unable to decode screenshot for JPEG transcode")

            val oriented = rotateIfNeeded(decoded, orientation)
            if (oriented !== decoded) {
                decoded.recycle()
            }

            val outBytes = ByteArrayOutputStream()
            try {
                var quality = 92
                while (quality >= 60) {
                    outBytes.reset()
                    if (!oriented.compress(Bitmap.CompressFormat.JPEG, quality, outBytes)) {
                        throw IOException("JPEG compression failed")
                    }
                    if (outBytes.size().toLong() <= ScreenshotFilter.MAX_IMAGE_BYTES) {
                        break
                    }
                    quality -= 8
                }
            } finally {
                oriented.recycle()
            }

            val bytes = outBytes.toByteArray()
            if (bytes.isEmpty() || bytes.size.toLong() > ScreenshotFilter.MAX_IMAGE_BYTES) {
                throw IOException("Transcoded JPEG screenshot exceeds 16 MiB limit or is empty")
            }

            val outFile = File.createTempFile("shelf_ss_${mediaId}_", ".jpg", cacheDir)
            try {
                outFile.outputStream().use { it.write(bytes) }
            } catch (e: Throwable) {
                runCatching { outFile.delete() }
                throw e
            }
            return outFile
        }

        private fun rotateIfNeeded(bitmap: Bitmap, orientation: Int): Bitmap {
            val degrees = when (orientation) {
                ExifInterface.ORIENTATION_ROTATE_90 -> 90f
                ExifInterface.ORIENTATION_ROTATE_180 -> 180f
                ExifInterface.ORIENTATION_ROTATE_270 -> 270f
                else -> 0f
            }
            if (degrees == 0f) return bitmap
            val matrix = Matrix().apply { postRotate(degrees) }
            return Bitmap.createBitmap(bitmap, 0, 0, bitmap.width, bitmap.height, matrix, true)
        }
    }
}
