package dev.fairlycertain.shelf.data

import android.content.ClipData
import android.content.ClipDescription
import android.content.ClipboardManager
import android.content.Context
import android.net.Uri
import android.os.Build
import android.os.PersistableBundle
import uniffi.shelf_mobile_ffi.ClipboardGuardHandle
import uniffi.shelf_mobile_ffi.ApplyDecision as FfiApplyDecision
import uniffi.shelf_mobile_ffi.LocalBoardSnapshot as FfiLocalBoardSnapshot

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
    data object SkipAgentOffer : ApplyDecision
    data class WriteFailed(val reason: String) : ApplyDecision
}

private fun LocalBoardSnapshot.toFfi(): FfiLocalBoardSnapshot = FfiLocalBoardSnapshot(
    isSensitive = isSensitive,
    timestampMs = timestampMs,
    isFromShelf = isFromShelf,
    currentText = currentText?.takeUnless(::hasUnpairedSurrogate),
    isBoardReadable = isBoardReadable,
)

private fun FfiApplyDecision.toApp(): ApplyDecision = when (this) {
    FfiApplyDecision.ApplySilently -> ApplyDecision.ApplySilently
    is FfiApplyDecision.ConfirmNotification -> ApplyDecision.ConfirmNotification(reason)
    FfiApplyDecision.SkipEcho -> ApplyDecision.SkipEcho
    FfiApplyDecision.SkipAgentOffer -> ApplyDecision.SkipAgentOffer
    is FfiApplyDecision.WriteFailed -> ApplyDecision.WriteFailed(reason)
}

class ClipboardGuard(
    private val clockMs: () -> Long = { System.currentTimeMillis() },
) {
    private val handle = ClipboardGuardHandle()

    @Synchronized
    fun decideItemApply(
        itemId: String,
        text: String,
        autoCopyEligible: Boolean,
        inReplyTo: String?,
        board: LocalBoardSnapshot,
    ): ApplyDecision {
        if (!autoCopyEligible || !inReplyTo.isNullOrBlank()) {
            return ApplyDecision.SkipAgentOffer
        }
        return decideDesktopApply(itemId, text, board)
    }

    @Synchronized
    fun decideDesktopApply(
        itemId: String,
        text: String,
        board: LocalBoardSnapshot,
    ): ApplyDecision {
        if (hasUnpairedSurrogate(itemId) || hasUnpairedSurrogate(text)) {
            return ApplyDecision.WriteFailed("invalid_unicode")
        }
        return handle.decideDesktopApply(itemId, text, board.toFfi(), clockMs()).toApp()
    }

    @Synchronized
    fun commitAppliedWrite(itemId: String, text: String, board: LocalBoardSnapshot) {
        if (hasUnpairedSurrogate(itemId) || hasUnpairedSurrogate(text)) {
            return
        }
        handle.commitAppliedWrite(itemId, text, board.toFfi(), clockMs())
    }

    @Synchronized
    fun recordConfirmedWrite(itemId: String, text: String, board: LocalBoardSnapshot) {
        if (hasUnpairedSurrogate(itemId) || hasUnpairedSurrogate(text)) {
            return
        }
        handle.recordConfirmedWrite(itemId, text, board.toFfi(), clockMs())
    }

    @Synchronized
    fun recordOutgoingCopy(text: String) {
        if (hasUnpairedSurrogate(text)) {
            return
        }
        handle.recordOutgoingCopy(text, clockMs())
    }

    @Synchronized
    fun shouldSuppressOutgoingCapture(
        text: String,
        isSensitive: Boolean,
        isFromShelf: Boolean,
    ): Boolean {
        if (hasUnpairedSurrogate(text)) {
            return true
        }
        return handle.shouldSuppressOutgoingCapture(text, isSensitive, isFromShelf, clockMs())
    }

    @Synchronized
    fun peekUndoText(
        currentBoardText: String?,
        currentBoardIsFromShelf: Boolean,
    ): String? {
        if (currentBoardText != null && hasUnpairedSurrogate(currentBoardText)) {
            return null
        }
        return handle.peekUndoText(currentBoardText, currentBoardIsFromShelf)
    }

    @Synchronized
    fun commitUndoRestore(restoredText: String) {
        if (hasUnpairedSurrogate(restoredText)) {
            return
        }
        handle.commitUndoRestore(restoredText, clockMs())
    }

    @Synchronized
    fun consumeUndoText(
        currentBoardText: String?,
        currentBoardIsFromShelf: Boolean,
    ): String? {
        if (currentBoardText != null && hasUnpairedSurrogate(currentBoardText)) {
            return null
        }
        return handle.consumeUndoText(currentBoardText, currentBoardIsFromShelf, clockMs())
    }

    @Synchronized
    fun isRecentEcho(text: String): Boolean {
        if (hasUnpairedSurrogate(text)) {
            return false
        }
        return handle.isRecentEcho(text, clockMs())
    }

    @Synchronized
    fun clearUndo() {
        handle.clearUndo()
    }

    @Synchronized
    fun canOfferUndo(): Boolean = handle.canOfferUndo()

    @Synchronized
    fun lastItemId(): String? = handle.lastItemId()

    companion object {
        const val EXTRA_SHELF_ORIGIN = "dev.fairlycertain.shelf.origin"
        const val EXTRA_SHELF_ITEM_ID = "dev.fairlycertain.shelf.item_id"
        const val LOCAL_RECENCY_GUARD_MS = 60_000L
        const val ECHO_SUPPRESSION_MS = 10_000L
        const val MAX_CLIPBOARD_BYTES = 262_144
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

    /** Auto-copy entry point for incoming items; always enforces agent-offer protection. */
    fun applyFromShelf(item: InboxItem, text: String): ApplyDecision =
        applyFromShelf(
            itemId = item.id,
            text = text,
            autoCopyEligible = item.autoCopyEligible,
            inReplyTo = item.inReplyTo,
            force = false,
        )

    /** Explicit user-initiated copy entry point (bypasses auto-copy eligibility guards). */
    fun applyFromShelfForced(itemId: String, text: String): ApplyDecision =
        applyFromShelf(
            itemId = itemId,
            text = text,
            autoCopyEligible = true,
            inReplyTo = null,
            force = true,
        )

    fun applyFromShelf(
        itemId: String,
        text: String,
        autoCopyEligible: Boolean,
        inReplyTo: String?,
        force: Boolean = false,
    ): ApplyDecision {
        if (!force && (!autoCopyEligible || !inReplyTo.isNullOrBlank())) {
            return ApplyDecision.SkipAgentOffer
        }
        if (text.toByteArray(Charsets.UTF_8).size > ClipboardGuard.MAX_CLIPBOARD_BYTES) {
            return ApplyDecision.WriteFailed("oversized")
        }
        val board = snapshotBoard(readCurrentText = true)
        if (!force) {
            val decision = guard.decideItemApply(itemId, text, autoCopyEligible, inReplyTo, board)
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
