package dev.fairlycertain.shelf.data

import android.content.ClipData
import android.content.ClipDescription
import android.content.ClipboardManager
import android.content.Context
import android.net.Uri
import android.os.Build
import android.os.PersistableBundle
import java.security.MessageDigest

data class LocalBoardSnapshot(
    val isSensitive: Boolean,
    val timestampMs: Long,
    val isFromShelf: Boolean,
    val currentText: String?,
    val isBoardReadable: Boolean = true,
    val currentImageUri: Uri? = null,
)

sealed interface ApplyDecision {
    data object ApplySilently : ApplyDecision
    data class ConfirmNotification(val reason: String) : ApplyDecision
    data object SkipEcho : ApplyDecision
    data class WriteFailed(val reason: String) : ApplyDecision
}

class ClipboardGuard(
    private val clockMs: () -> Long = { System.currentTimeMillis() },
) {
    private val echoRing = ArrayDeque<EchoEntry>()
    private var beforeImageText: String? = null
    private var lastWrittenDigest: String? = null
    private var lastWrittenItemId: String? = null

    @Synchronized
    fun decideDesktopApply(
        itemId: String,
        text: String,
        board: LocalBoardSnapshot,
    ): ApplyDecision {
        if (text.toByteArray(Charsets.UTF_8).size > MAX_CLIPBOARD_BYTES) {
            return ApplyDecision.WriteFailed("oversized")
        }
        val now = clockMs()
        pruneEchoRing(now)
        val digest = sha256Hex(text)
        if (echoRing.any { it.digest == digest }) {
            return ApplyDecision.SkipEcho
        }
        if (!board.isBoardReadable) {
            return ApplyDecision.ConfirmNotification("background_unreadable")
        }
        if (board.isSensitive) {
            return ApplyDecision.ConfirmNotification("sensitive_clipboard")
        }
        if (!board.isFromShelf && board.timestampMs > 0L && (now - board.timestampMs) < LOCAL_RECENCY_GUARD_MS) {
            return ApplyDecision.ConfirmNotification("recent_local_copy")
        }
        return ApplyDecision.ApplySilently
    }

    @Synchronized
    fun commitAppliedWrite(itemId: String, text: String, board: LocalBoardSnapshot) {
        val now = clockMs()
        pruneEchoRing(now)
        val digest = sha256Hex(text)
        beforeImageText = if (board.isBoardReadable && !board.isSensitive && !board.isFromShelf) {
            board.currentText
        } else {
            null
        }
        lastWrittenDigest = digest
        lastWrittenItemId = itemId
        echoRing.addLast(EchoEntry(digest = digest, recordedAtMs = now))
    }

    @Synchronized
    fun recordConfirmedWrite(itemId: String, text: String, board: LocalBoardSnapshot) {
        commitAppliedWrite(itemId, text, board)
    }

    @Synchronized
    fun recordOutgoingCopy(text: String) {
        val now = clockMs()
        pruneEchoRing(now)
        echoRing.addLast(EchoEntry(digest = sha256Hex(text), recordedAtMs = now))
    }

    @Synchronized
    fun shouldSuppressOutgoingCapture(
        text: String,
        isSensitive: Boolean,
        isFromShelf: Boolean,
    ): Boolean {
        if (isSensitive || isFromShelf) return true
        val now = clockMs()
        pruneEchoRing(now)
        val digest = sha256Hex(text)
        return echoRing.any { it.digest == digest }
    }

    @Synchronized
    fun peekUndoText(
        currentBoardText: String?,
        currentBoardIsFromShelf: Boolean,
    ): String? {
        val expectedDigest = lastWrittenDigest ?: return null
        val restore = beforeImageText ?: return null
        val matchesOurWrite = (currentBoardText != null && sha256Hex(currentBoardText) == expectedDigest) ||
            (currentBoardText == null && currentBoardIsFromShelf)
        return if (matchesOurWrite) restore else null
    }

    @Synchronized
    fun commitUndoRestore(restoredText: String) {
        beforeImageText = null
        lastWrittenDigest = null
        lastWrittenItemId = null
        val now = clockMs()
        pruneEchoRing(now)
        echoRing.addLast(EchoEntry(digest = sha256Hex(restoredText), recordedAtMs = now))
    }

    @Synchronized
    fun consumeUndoText(
        currentBoardText: String?,
        currentBoardIsFromShelf: Boolean,
    ): String? {
        val expectedDigest = lastWrittenDigest ?: return null
        val restore = beforeImageText
        val matchesOurWrite = (currentBoardText != null && sha256Hex(currentBoardText) == expectedDigest) ||
            (currentBoardText == null && currentBoardIsFromShelf)
        beforeImageText = null
        lastWrittenDigest = null
        lastWrittenItemId = null
        if (!matchesOurWrite || restore == null) {
            return null
        }
        val now = clockMs()
        pruneEchoRing(now)
        echoRing.addLast(EchoEntry(digest = sha256Hex(restore), recordedAtMs = now))
        return restore
    }

    @Synchronized
    fun isRecentEcho(text: String): Boolean {
        pruneEchoRing(clockMs())
        val digest = sha256Hex(text)
        return echoRing.any { it.digest == digest }
    }

    @Synchronized
    fun clearUndo() {
        beforeImageText = null
        lastWrittenDigest = null
        lastWrittenItemId = null
    }

    @Synchronized
    fun canOfferUndo(): Boolean = beforeImageText != null && lastWrittenDigest != null

    @Synchronized
    fun lastItemId(): String? = lastWrittenItemId

    private fun pruneEchoRing(nowMs: Long) {
        while (echoRing.isNotEmpty() && (nowMs - echoRing.first().recordedAtMs) >= ECHO_SUPPRESSION_MS) {
            echoRing.removeFirst()
        }
    }

    private data class EchoEntry(
        val digest: String,
        val recordedAtMs: Long,
    )

    companion object {
        const val EXTRA_SHELF_ORIGIN = "dev.fairlycertain.shelf.origin"
        const val EXTRA_SHELF_ITEM_ID = "dev.fairlycertain.shelf.item_id"
        const val LOCAL_RECENCY_GUARD_MS = 60_000L
        const val ECHO_SUPPRESSION_MS = 10_000L
        const val MAX_CLIPBOARD_BYTES = 262_144

        internal fun sha256Hex(text: String): String {
            val digest = MessageDigest.getInstance("SHA-256").digest(text.toByteArray(Charsets.UTF_8))
            val chars = CharArray(digest.size * 2)
            val hex = "0123456789abcdef"
            for (i in digest.indices) {
                val v = digest[i].toInt() and 0xFF
                chars[i * 2] = hex[v ushr 4]
                chars[i * 2 + 1] = hex[v and 0x0F]
            }
            return String(chars)
        }
    }
}

class AndroidClipboardBridge(
    context: Context,
    val guard: ClipboardGuard,
) {
    private val appContext: Context = context.applicationContext
    private val clipboard: ClipboardManager =
        appContext.getSystemService(ClipboardManager::class.java)

    fun snapshotBoard(readCurrentText: Boolean = true): LocalBoardSnapshot {
        val desc = runCatching { clipboard.primaryClipDescription }.getOrNull()
        val isBoardReadable = desc != null
        val extras = desc?.extras
        val isSensitive = extras?.getBoolean(SENSITIVE_EXTRA_KEY, false) == true
        val isFromShelf = extras?.getBoolean(ClipboardGuard.EXTRA_SHELF_ORIGIN, false) == true
        val timestampMs = desc?.timestamp ?: 0L
        val currentText: String?
        val currentImageUri: Uri?
        if (isBoardReadable && readCurrentText && !isSensitive) {
            val isImageMime = desc?.hasMimeType("image/*") == true
            val firstItem = runCatching {
                val clip = clipboard.primaryClip
                if (clip != null && clip.itemCount > 0) clip.getItemAt(0) else null
            }.getOrNull()
            currentText = firstItem?.text?.toString()
            currentImageUri = firstItem?.uri?.takeIf { isImageMime }
        } else {
            currentText = null
            currentImageUri = null
        }
        return LocalBoardSnapshot(
            isSensitive = isSensitive,
            timestampMs = timestampMs,
            isFromShelf = isFromShelf,
            currentText = currentText,
            isBoardReadable = isBoardReadable,
            currentImageUri = currentImageUri,
        )
    }

    fun applyFromShelf(itemId: String, text: String, force: Boolean = false): ApplyDecision {
        if (text.toByteArray(Charsets.UTF_8).size > ClipboardGuard.MAX_CLIPBOARD_BYTES) {
            return ApplyDecision.WriteFailed("oversized")
        }
        val board = snapshotBoard(readCurrentText = true)
        if (!force) {
            val decision = guard.decideDesktopApply(itemId, text, board)
            if (decision !is ApplyDecision.ApplySilently) {
                return decision
            }
        }
        try {
            writeClipWithOrigin(itemId, text)
        } catch (e: RuntimeException) {
            return ApplyDecision.WriteFailed(e.javaClass.simpleName)
        }
        guard.commitAppliedWrite(itemId, text, board)
        return ApplyDecision.ApplySilently
    }

    fun applyImageFromShelf(itemId: String, uri: Uri): ApplyDecision {
        try {
            val clip = ClipData.newUri(appContext.contentResolver, "Shelf", uri)
            clip.description.extras = PersistableBundle().apply {
                putBoolean(ClipboardGuard.EXTRA_SHELF_ORIGIN, true)
                putString(ClipboardGuard.EXTRA_SHELF_ITEM_ID, itemId)
            }
            clipboard.setPrimaryClip(clip)
        } catch (e: RuntimeException) {
            return ApplyDecision.WriteFailed(e.javaClass.simpleName)
        }
        guard.clearUndo()
        return ApplyDecision.ApplySilently
    }

    fun undoLastApply(): Boolean {
        val board = snapshotBoard(readCurrentText = true)
        val restore = guard.peekUndoText(board.currentText, board.isFromShelf) ?: return false
        return try {
            writeClipWithOrigin(itemId = "undo", text = restore)
            guard.commitUndoRestore(restore)
            true
        } catch (_: RuntimeException) {
            false
        }
    }

    private fun writeClipWithOrigin(itemId: String, text: String) {
        val clip = ClipData.newPlainText("Shelf", text)
        clip.description.extras = PersistableBundle().apply {
            putBoolean(ClipboardGuard.EXTRA_SHELF_ORIGIN, true)
            putString(ClipboardGuard.EXTRA_SHELF_ITEM_ID, itemId)
        }
        clipboard.setPrimaryClip(clip)
    }

    companion object {
        private val SENSITIVE_EXTRA_KEY: String =
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                ClipDescription.EXTRA_IS_SENSITIVE
            } else {
                "android.content.extra.IS_SENSITIVE"
            }
    }
}
