package dev.fairlycertain.shelf.ui

import android.content.ClipDescription
import android.content.ContentResolver
import android.content.Context
import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.graphics.ImageDecoder
import android.graphics.Matrix
import android.media.ExifInterface
import android.net.Uri
import android.os.Build
import java.io.ByteArrayOutputStream
import java.io.File
import java.io.FileOutputStream
import java.io.IOException
import java.security.MessageDigest
import java.util.UUID

data class PreparedMediaFile(
    val file: File,
    val mime: String,
    val filename: String,
    val byteSize: Long,
)

class MediaTooLargeException(message: String) : IOException(message)

object ClipMediaHelper {
    const val MAX_SHARE_STREAM_BYTES = 16L * 1024L * 1024L
    const val MAX_TEXT_URI_BYTES = 1_048_576
    const val MAX_SNAP_BYTES = 4 * 1024 * 1024
    const val MAX_SNAP_DIMENSION = 2048
    const val MAX_TRANSCODE_DIMENSION = 4096

    private val SUPPORTED_IMAGE_MIMES = setOf(
        "image/png",
        "image/jpeg",
        "image/webp",
        "image/gif",
    )

    private fun sensitiveExtraKey(): String =
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            ClipDescription.EXTRA_IS_SENSITIVE
        } else {
            "android.content.extra.IS_SENSITIVE"
        }

    fun isClipboardSensitive(description: ClipDescription?): Boolean =
        description?.extras?.getBoolean(sensitiveExtraKey(), false) == true

    fun isTextWithinLimit(text: String, maxBytes: Int = MAX_TEXT_URI_BYTES): Boolean {
        if (text.length > maxBytes) return false
        return text.toByteArray(Charsets.UTF_8).size <= maxBytes
    }

    fun normaliseImageMime(rawMime: String?): String? {
        val cleaned = rawMime?.substringBefore(';')?.trim()?.lowercase() ?: return null
        return when (cleaned) {
            "image/jpg" -> "image/jpeg"
            else -> cleaned.takeIf { it.isNotEmpty() }
        }
    }

    fun sniffImageMime(header: ByteArray, length: Int = header.size): String? {
        val n = minOf(header.size, length)
        if (n >= 8 &&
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
        if (n >= 3 &&
            header[0] == 0xFF.toByte() &&
            header[1] == 0xD8.toByte() &&
            header[2] == 0xFF.toByte()
        ) {
            return "image/jpeg"
        }
        if (n >= 12 &&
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
        if (n >= 6 &&
            header[0] == 'G'.code.toByte() &&
            header[1] == 'I'.code.toByte() &&
            header[2] == 'F'.code.toByte() &&
            header[3] == '8'.code.toByte() &&
            (header[4] == '7'.code.toByte() || header[4] == '9'.code.toByte()) &&
            header[5] == 'a'.code.toByte()
        ) {
            return "image/gif"
        }
        return null
    }

    fun readBoundedTextUri(
        context: Context,
        uri: Uri,
        maxBytes: Int = MAX_TEXT_URI_BYTES,
    ): String? = readBoundedTextUriResult(context, uri, maxBytes).getOrNull()

    fun readBoundedTextUriResult(
        context: Context,
        uri: Uri,
        maxBytes: Int = MAX_TEXT_URI_BYTES,
    ): Result<String> = runCatching {
        val scheme = uri.scheme?.lowercase()
        if (scheme != ContentResolver.SCHEME_CONTENT) {
            throw SecurityException("Only content:// text URIs are supported")
        }
        val stream = context.contentResolver.openInputStream(uri)
            ?: throw IOException("Unable to open shared text stream")
        val out = ByteArrayOutputStream()
        var total = 0
        stream.use { input ->
            val buffer = ByteArray(8 * 1024)
            while (true) {
                val read = input.read(buffer)
                if (read == -1) break
                total += read
                if (total > maxBytes) {
                    throw MediaTooLargeException("Shared text exceeds $maxBytes bytes limit")
                }
                out.write(buffer, 0, read)
            }
        }
        if (total == 0) {
            throw IOException("Shared text stream was empty")
        }
        out.toByteArray().toString(Charsets.UTF_8)
    }

    fun copyContentUriToTempFile(
        context: Context,
        uri: Uri,
        prefix: String = "share_",
        maxBytes: Long = MAX_SHARE_STREAM_BYTES,
    ): Result<PreparedMediaFile> = runCatching {
        val scheme = uri.scheme?.lowercase()
        if (scheme != ContentResolver.SCHEME_CONTENT) {
            throw SecurityException("Only content:// media URIs are supported")
        }
        val resolver = context.contentResolver
        val declaredMime = normaliseImageMime(resolver.getType(uri))
        val dir = File(context.cacheDir, "shelf_uploads").apply { mkdirs() }
        val rawFile = File(dir, "${prefix}${UUID.randomUUID()}.tmp")
        var total = 0L
        val header = ByteArray(16)
        var headerLen = 0
        try {
            val stream = resolver.openInputStream(uri)
                ?: throw IOException("Unable to open shared content stream")
            stream.use { input ->
                FileOutputStream(rawFile).use { output ->
                    val buffer = ByteArray(16 * 1024)
                    while (true) {
                        val read = input.read(buffer)
                        if (read == -1) break
                        if (headerLen < header.size) {
                            val copyLen = minOf(read, header.size - headerLen)
                            System.arraycopy(buffer, 0, header, headerLen, copyLen)
                            headerLen += copyLen
                        }
                        total += read
                        if (total > maxBytes) {
                            throw MediaTooLargeException("Shared media exceeds ${maxBytes / (1024 * 1024)} MiB limit")
                        }
                        output.write(buffer, 0, read)
                    }
                    output.flush()
                }
            }
        } catch (t: Throwable) {
            runCatching { rawFile.delete() }
            throw t
        }
        if (total == 0L) {
            runCatching { rawFile.delete() }
            throw IOException("Shared media stream was empty")
        }

        val sniffedMime = sniffImageMime(header, headerLen)
        if (sniffedMime != null && sniffedMime in SUPPORTED_IMAGE_MIMES) {
            val ext = extensionForSupportedMime(sniffedMime)
            val finalFile = File(dir, "${prefix}${UUID.randomUUID()}.$ext")
            val targetFile = if (rawFile.renameTo(finalFile)) finalFile else rawFile
            return@runCatching PreparedMediaFile(
                file = targetFile,
                mime = sniffedMime,
                filename = targetFile.name,
                byteSize = total,
            )
        }

        // Unsupported image format (e.g. HEIC, HEIF, AVIF, BMP) or mislabelled stream:
        // transcode to JPEG with bounded decode and clean up the raw temp file.
        if (declaredMime != null && !declaredMime.startsWith("image/") && sniffedMime == null) {
            runCatching { rawFile.delete() }
            throw IOException("Unsupported media type: $declaredMime")
        }
        try {
            transcodeFileToJpeg(
                sourceFile = rawFile,
                outputDir = dir,
                prefix = prefix,
                maxDimension = MAX_TRANSCODE_DIMENSION,
                maxBytes = maxBytes.coerceAtMost(Int.MAX_VALUE.toLong()).toInt(),
                initialQuality = 90,
            )
        } finally {
            runCatching { rawFile.delete() }
        }
    }

    fun compressJpegFile(
        sourceFile: File,
        cacheDir: File,
        maxDimension: Int = MAX_SNAP_DIMENSION,
        maxBytes: Int = MAX_SNAP_BYTES,
    ): Result<PreparedMediaFile> = runCatching {
        val dir = File(cacheDir, "shelf_uploads").apply { mkdirs() }
        transcodeFileToJpeg(
            sourceFile = sourceFile,
            outputDir = dir,
            prefix = "snap_${System.currentTimeMillis()}_",
            maxDimension = maxDimension,
            maxBytes = maxBytes,
            initialQuality = 90,
        )
    }

    private fun transcodeFileToJpeg(
        sourceFile: File,
        outputDir: File,
        prefix: String,
        maxDimension: Int,
        maxBytes: Int,
        initialQuality: Int,
    ): PreparedMediaFile {
        val decoded = decodeWithImageDecoder(sourceFile, maxDimension)
            ?: decodeWithBitmapFactory(sourceFile, maxDimension)
        try {
            val compressedBytes = compressToLimit(decoded, maxBytes, initialQuality)
            if (compressedBytes.size > maxBytes) {
                throw MediaTooLargeException("Transcoded image exceeds ${maxBytes / (1024 * 1024)} MiB limit")
            }
            val outFile = File(outputDir, "${prefix}${UUID.randomUUID().toString().take(8)}.jpg")
            FileOutputStream(outFile).use { it.write(compressedBytes) }
            return PreparedMediaFile(
                file = outFile,
                mime = "image/jpeg",
                filename = outFile.name,
                byteSize = compressedBytes.size.toLong(),
            )
        } finally {
            decoded.recycle()
        }
    }

    private fun decodeWithImageDecoder(sourceFile: File, maxDimension: Int): Bitmap? = runCatching {
        val source = ImageDecoder.createSource(sourceFile)
        ImageDecoder.decodeBitmap(source) { decoder, info, _ ->
            decoder.allocator = ImageDecoder.ALLOCATOR_SOFTWARE
            val w = info.size.width
            val h = info.size.height
            val longest = maxOf(w, h)
            if (longest > maxDimension) {
                val ratio = maxDimension.toFloat() / longest.toFloat()
                decoder.setTargetSize(
                    (w * ratio).toInt().coerceAtLeast(1),
                    (h * ratio).toInt().coerceAtLeast(1),
                )
            }
        }
    }.getOrNull()

    private fun decodeWithBitmapFactory(sourceFile: File, maxDimension: Int): Bitmap {
        val orientation = runCatching {
            ExifInterface(sourceFile.absolutePath)
                .getAttributeInt(ExifInterface.TAG_ORIENTATION, ExifInterface.ORIENTATION_NORMAL)
        }.getOrDefault(ExifInterface.ORIENTATION_NORMAL)

        val bounds = BitmapFactory.Options().apply { inJustDecodeBounds = true }
        BitmapFactory.decodeFile(sourceFile.absolutePath, bounds)
        if (bounds.outWidth <= 0 || bounds.outHeight <= 0) {
            throw IOException("Image could not be decoded")
        }

        val decodeOptions = BitmapFactory.Options().apply {
            inSampleSize = computeInSampleSize(bounds.outWidth, bounds.outHeight, maxDimension)
        }
        val decoded = BitmapFactory.decodeFile(sourceFile.absolutePath, decodeOptions)
            ?: throw IOException("Image decode returned null")

        val oriented = rotateIfNeeded(decoded, orientation)
        val scaled = scaleDownIfNeeded(oriented, maxDimension)
        if (scaled !== oriented && oriented !== decoded) {
            oriented.recycle()
        }
        if (oriented !== decoded && scaled !== decoded) {
            decoded.recycle()
        } else if (scaled !== decoded && oriented === decoded) {
            decoded.recycle()
        }
        return scaled
    }

    private fun extensionForSupportedMime(mime: String): String = when (mime) {
        "image/png" -> "png"
        "image/jpeg" -> "jpg"
        "image/webp" -> "webp"
        "image/gif" -> "gif"
        else -> "jpg"
    }

    fun deterministicTextKey(prefix: String, text: String, bucketMs: Long = 10_000L): String {
        val bucket = System.currentTimeMillis() / bucketMs
        val digest = sha256Hex("$prefix|$bucket|$text")
        return "${prefix}_${digest.take(24)}"
    }

    fun randomMediaKey(prefix: String = "media"): String = "${prefix}_${UUID.randomUUID()}"

    fun deterministicFileKey(prefix: String, file: File): String {
        val md = MessageDigest.getInstance("SHA-256")
        file.inputStream().use { input ->
            val buf = ByteArray(16 * 1024)
            while (true) {
                val n = input.read(buf)
                if (n <= 0) break
                md.update(buf, 0, n)
            }
        }
        val bucket = System.currentTimeMillis() / 10_000L
        md.update("|$bucket".toByteArray(Charsets.UTF_8))
        return "${prefix}_${bytesToHex(md.digest()).take(24)}"
    }

    private fun computeInSampleSize(width: Int, height: Int, maxDim: Int): Int {
        var sample = 1
        val longest = maxOf(width, height)
        while ((longest / sample) > maxDim * 2) {
            sample *= 2
        }
        return sample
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

    private fun scaleDownIfNeeded(bitmap: Bitmap, maxDim: Int): Bitmap {
        val longest = maxOf(bitmap.width, bitmap.height)
        if (longest <= maxDim) return bitmap
        val ratio = maxDim.toFloat() / longest.toFloat()
        val newW = (bitmap.width * ratio).toInt().coerceAtLeast(1)
        val newH = (bitmap.height * ratio).toInt().coerceAtLeast(1)
        return Bitmap.createScaledBitmap(bitmap, newW, newH, true)
    }

    private fun compressToLimit(bitmap: Bitmap, maxBytes: Int, initialQuality: Int = 90): ByteArray {
        val out = ByteArrayOutputStream()
        var quality = initialQuality
        while (quality >= 40) {
            out.reset()
            bitmap.compress(Bitmap.CompressFormat.JPEG, quality, out)
            if (out.size() <= maxBytes) {
                return out.toByteArray()
            }
            quality -= 10
        }
        return out.toByteArray()
    }

    private fun sha256Hex(value: String): String {
        val digest = MessageDigest.getInstance("SHA-256").digest(value.toByteArray(Charsets.UTF_8))
        return bytesToHex(digest)
    }

    private fun bytesToHex(bytes: ByteArray): String {
        val hex = "0123456789abcdef"
        val chars = CharArray(bytes.size * 2)
        for (i in bytes.indices) {
            val v = bytes[i].toInt() and 0xFF
            chars[i * 2] = hex[v ushr 4]
            chars[i * 2 + 1] = hex[v and 0x0F]
        }
        return String(chars)
    }
}
