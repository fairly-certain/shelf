package dev.fairlycertain.shelf.data

import android.content.Context
import androidx.work.BackoffPolicy
import androidx.work.Constraints
import androidx.work.CoroutineWorker
import androidx.work.Data
import androidx.work.ExistingWorkPolicy
import androidx.work.NetworkType
import androidx.work.OneTimeWorkRequestBuilder
import androidx.work.WorkManager
import androidx.work.WorkerParameters
import dev.fairlycertain.shelf.ShelfApp
import java.io.File
import java.util.concurrent.TimeUnit

class ClipUploadWorker(
    appContext: Context,
    params: WorkerParameters,
) : CoroutineWorker(appContext, params) {

    override suspend fun doWork(): Result {
        val filePath = inputData.getString(KEY_FILE_PATH)
        val tempFile = filePath?.let(::File)

        val type = inputData.getString(KEY_TYPE) ?: run {
            deleteQuietly(tempFile)
            return Result.failure()
        }
        val idempotencyKey = inputData.getString(KEY_IDEMPOTENCY_KEY) ?: run {
            deleteQuietly(tempFile)
            return Result.failure()
        }
        if (runAttemptCount >= MAX_RETRY_ATTEMPTS) {
            deleteQuietly(tempFile)
            return Result.failure()
        }

        val app = applicationContext as? ShelfApp ?: run {
            deleteQuietly(tempFile)
            return Result.failure()
        }
        val config = app.credentialsStore.current() ?: run {
            deleteQuietly(tempFile)
            return Result.failure()
        }

        val expectedPairingId = inputData.getString(KEY_PAIRING_ID)
        if (expectedPairingId.isNullOrBlank() || !config.hasPairingId(expectedPairingId)) {
            deleteQuietly(tempFile)
            return Result.failure()
        }

        val isAutoScreenshot = inputData.getBoolean(KEY_IS_AUTO_SCREENSHOT, false)
        if (isAutoScreenshot && !config.autoUploadScreenshots) {
            deleteQuietly(tempFile)
            return Result.failure()
        }

        val outcome = when (type) {
            TYPE_TEXT -> {
                val text = if (tempFile != null) {
                    if (!tempFile.exists()) {
                        return Result.failure()
                    }
                    val bytes = runCatching { tempFile.readBytes() }.getOrElse {
                        return Result.retry()
                    }
                    if (bytes.size > MAX_TEXT_UPLOAD_BYTES) {
                        deleteQuietly(tempFile)
                        return Result.failure()
                    }
                    bytes.toString(Charsets.UTF_8)
                } else {
                    val legacyText = inputData.getString(KEY_TEXT) ?: return Result.failure()
                    if (legacyText.toByteArray(Charsets.UTF_8).size > MAX_TEXT_UPLOAD_BYTES) {
                        return Result.failure()
                    }
                    legacyText
                }
                app.apiClient.postTextClip(
                    config = config,
                    text = text,
                    title = inputData.getString(KEY_TITLE),
                    url = inputData.getString(KEY_URL),
                    save = inputData.getBoolean(KEY_SAVE, false),
                    idempotencyKey = idempotencyKey,
                )
            }
            TYPE_IMAGE -> {
                val file = tempFile ?: return Result.failure()
                if (!file.exists()) return Result.failure()
                val bytes = runCatching { file.readBytes() }.getOrElse {
                    return Result.retry()
                }
                val mime = inputData.getString(KEY_MIME) ?: "image/png"
                val filename = inputData.getString(KEY_FILENAME) ?: file.name
                app.apiClient.postImageClip(
                    config = config,
                    bytes = bytes,
                    mime = mime,
                    filename = filename,
                    title = inputData.getString(KEY_TITLE),
                    url = inputData.getString(KEY_URL),
                    idempotencyKey = idempotencyKey,
                )
            }
            else -> {
                deleteQuietly(tempFile)
                return Result.failure()
            }
        }

        return outcome.fold(
            onSuccess = {
                deleteQuietly(tempFile)
                Result.success()
            },
            onFailure = { err ->
                val permanent = (err is ShelfApiException && !err.isRetryable) ||
                    err is IllegalArgumentException ||
                    err is SecurityException
                if (permanent) {
                    deleteQuietly(tempFile)
                    Result.failure()
                } else {
                    Result.retry()
                }
            },
        )
    }

    private fun deleteQuietly(file: File?) {
        if (file != null && file.exists()) {
            runCatching { file.delete() }
        }
    }

    companion object {
        const val MAX_TEXT_UPLOAD_BYTES = 1_048_576
        const val MAX_RETRY_ATTEMPTS = 5
        const val TAG_UPLOAD = "shelf_upload"
        const val TAG_AUTO_SCREENSHOT = "shelf_auto_screenshot"

        const val KEY_TYPE = "type"
        const val KEY_IDEMPOTENCY_KEY = "idempotency_key"
        const val KEY_PAIRING_ID = "pairing_id"
        const val KEY_IS_AUTO_SCREENSHOT = "is_auto_screenshot"
        const val KEY_TEXT = "text"
        const val KEY_TITLE = "title"
        const val KEY_URL = "url"
        const val KEY_SAVE = "save"
        const val KEY_FILE_PATH = "file_path"
        const val KEY_MIME = "mime"
        const val KEY_FILENAME = "filename"

        private const val TYPE_TEXT = "text"
        private const val TYPE_IMAGE = "image"
        private const val MAX_TITLE_CHARS = 200
        private const val MAX_URL_CHARS = 2048

        private val CACHE_DIRS = listOf(
            "shelf_uploads",
            "shelf_snaps",
            "shelf_screenshots",
            "shelf_shares",
        )

        fun uploadsDir(context: Context): File =
            File(context.applicationContext.cacheDir, "shelf_uploads").apply { mkdirs() }

        fun enqueueText(
            context: Context,
            text: String,
            idempotencyKey: String,
            pairingId: String,
            title: String? = null,
            url: String? = null,
            save: Boolean = false,
        ) {
            val bytes = text.toByteArray(Charsets.UTF_8)
            if (bytes.size > MAX_TEXT_UPLOAD_BYTES) {
                throw IllegalArgumentException("Text clip exceeds 1 MiB limit")
            }
            val file = File(uploadsDir(context), "txt_${sanitizeFilename(idempotencyKey)}.utf8")
            val tmpFile = File(file.parentFile, "${file.name}.tmp")
            tmpFile.writeBytes(bytes)
            if (!tmpFile.renameTo(file)) {
                file.writeBytes(bytes)
                runCatching { tmpFile.delete() }
            }
            val data = Data.Builder()
                .putString(KEY_TYPE, TYPE_TEXT)
                .putString(KEY_IDEMPOTENCY_KEY, idempotencyKey)
                .putString(KEY_PAIRING_ID, pairingId)
                .putString(KEY_FILE_PATH, file.absolutePath)
                .putString(KEY_TITLE, truncateTitle(title))
                .putString(KEY_URL, truncateUrl(url))
                .putBoolean(KEY_SAVE, save)
                .build()
            enqueueUnique(context, idempotencyKey, data, isAutoScreenshot = false)
        }

        fun enqueueImage(
            context: Context,
            filePath: String,
            mime: String,
            filename: String,
            idempotencyKey: String,
            pairingId: String,
            title: String? = null,
            url: String? = null,
            isAutoScreenshot: Boolean = false,
        ) {
            val data = Data.Builder()
                .putString(KEY_TYPE, TYPE_IMAGE)
                .putString(KEY_IDEMPOTENCY_KEY, idempotencyKey)
                .putString(KEY_PAIRING_ID, pairingId)
                .putBoolean(KEY_IS_AUTO_SCREENSHOT, isAutoScreenshot)
                .putString(KEY_FILE_PATH, filePath)
                .putString(KEY_MIME, mime)
                .putString(KEY_FILENAME, filename)
                .putString(KEY_TITLE, truncateTitle(title))
                .putString(KEY_URL, truncateUrl(url))
                .build()
            enqueueUnique(context, idempotencyKey, data, isAutoScreenshot = isAutoScreenshot)
        }

        fun cancelAllUploads(context: Context) {
            val appCtx = context.applicationContext
            WorkManager.getInstance(appCtx).cancelAllWorkByTag(TAG_UPLOAD)
            for (name in CACHE_DIRS) {
                val dir = File(appCtx.cacheDir, name)
                if (dir.exists()) {
                    runCatching { dir.deleteRecursively() }
                }
            }
        }

        fun cancelAutoScreenshotUploads(context: Context) {
            WorkManager.getInstance(context.applicationContext)
                .cancelAllWorkByTag(TAG_AUTO_SCREENSHOT)
        }

        private fun enqueueUnique(
            context: Context,
            idempotencyKey: String,
            data: Data,
            isAutoScreenshot: Boolean,
        ) {
            val constraints = Constraints.Builder()
                .setRequiredNetworkType(NetworkType.CONNECTED)
                .build()
            val builder = OneTimeWorkRequestBuilder<ClipUploadWorker>()
                .setConstraints(constraints)
                .setBackoffCriteria(BackoffPolicy.EXPONENTIAL, 15, TimeUnit.SECONDS)
                .addTag(TAG_UPLOAD)
                .setInputData(data)
            if (isAutoScreenshot) {
                builder.addTag(TAG_AUTO_SCREENSHOT)
            }
            WorkManager.getInstance(context.applicationContext)
                .enqueueUniqueWork(
                    "shelf_upload_$idempotencyKey",
                    ExistingWorkPolicy.KEEP,
                    builder.build(),
                )
        }

        private fun sanitizeFilename(raw: String): String {
            val cleaned = raw.replace(Regex("[^A-Za-z0-9._-]"), "_").take(96)
            return cleaned.ifEmpty { "clip" }
        }

        private fun truncateTitle(raw: String?): String? {
            if (raw == null) return null
            return raw.filter { it.code >= 0x20 && it.code != 0x7F }
                .trim()
                .take(MAX_TITLE_CHARS)
                .ifEmpty { null }
        }

        private fun truncateUrl(raw: String?): String? {
            if (raw == null) return null
            return raw.trim().take(MAX_URL_CHARS).ifEmpty { null }
        }
    }
}
