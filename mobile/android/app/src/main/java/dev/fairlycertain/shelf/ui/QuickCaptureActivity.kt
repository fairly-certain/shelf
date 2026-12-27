package dev.fairlycertain.shelf.ui

import android.content.Intent
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.widget.Toast
import androidx.activity.ComponentActivity
import androidx.lifecycle.lifecycleScope
import dev.fairlycertain.shelf.R
import dev.fairlycertain.shelf.ShelfApp
import dev.fairlycertain.shelf.data.ClipUploadWorker
import dev.fairlycertain.shelf.data.ShelfConfig
import dev.fairlycertain.shelf.data.TriggerResponse
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeoutOrNull
import java.util.UUID

class QuickCaptureActivity : ComponentActivity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        when (intent?.action) {
            Intent.ACTION_PROCESS_TEXT -> {
                handleProcessText(intent)
            }
            Intent.ACTION_SEND -> {
                handleSendSingle(intent)
            }
            Intent.ACTION_SEND_MULTIPLE -> {
                handleSendMultiple(intent)
            }
            else -> finish()
        }
    }

    private fun handleProcessText(intent: Intent) {
        val text = intent.getCharSequenceExtra(Intent.EXTRA_PROCESS_TEXT)?.toString()
        if (text.isNullOrBlank()) {
            showToast(R.string.toast_nothing_to_send)
            finish()
            return
        }
        val askAgent = isAskAgentAlias(intent)
        val app = applicationContext as ShelfApp

        lifecycleScope.launch {
            val config = app.credentialsStore.current()
            if (config == null) {
                showToast(R.string.toast_not_connected)
                finish()
                return@launch
            }
            if (!ClipMediaHelper.isTextWithinLimit(text)) {
                showToast(R.string.toast_text_too_large)
                finish()
                return@launch
            }
            app.clipboardGuard.recordOutgoingCopy(text)
            val key = ClipMediaHelper.deterministicTextKey("proctext", text)

            if (askAgent) {
                val upload = withTimeoutOrNull(QUICK_UPLOAD_TIMEOUT_MS) {
                    app.apiClient.postTextClip(
                        config = config,
                        text = text,
                        idempotencyKey = key,
                    )
                }
                val itemId = upload?.getOrNull()?.id
                if (itemId != null) {
                    val requestId = UUID.randomUUID().toString()
                    val triggerResult = withTimeoutOrNull(QUICK_UPLOAD_TIMEOUT_MS) {
                        app.apiClient.postTrigger(
                            config = config,
                            action = "ask_agent",
                            itemId = itemId,
                            requireListener = true,
                            requestId = requestId,
                        )
                    }
                    showToast(askAgentToastMessage(triggerResult?.getOrNull()))
                } else {
                    showToast(safeEnqueueText(app, config, text, key))
                }
            } else {
                showToast(safeEnqueueText(app, config, text, key, successRes = R.string.toast_sent))
            }
            finish()
        }
    }

    private fun handleSendSingle(intent: Intent) {
        val shortcutId = intent.getStringExtra(Intent.EXTRA_SHORTCUT_ID) ?: DirectShareShortcuts.ID_SHELF
        val subject = intent.getStringExtra(Intent.EXTRA_SUBJECT)?.takeIf { it.isNotBlank() }
        val mimeType = intent.type?.substringBefore(';')?.trim()?.lowercase().orEmpty()
        val streamUri = intent.parcelableExtraCompat<Uri>(Intent.EXTRA_STREAM)
        val sharedText = intent.getCharSequenceExtra(Intent.EXTRA_TEXT)?.toString()
        val app = applicationContext as ShelfApp

        lifecycleScope.launch {
            val config = app.credentialsStore.current()
            if (config == null) {
                showToast(R.string.toast_not_connected)
                finish()
                return@launch
            }

            if (streamUri != null) {
                val resolvedMime = withContext(Dispatchers.IO) {
                    ClipMediaHelper.normaliseImageMime(app.contentResolver.getType(streamUri))
                }
                val isTextStream = mimeType.startsWith("text/") || resolvedMime?.startsWith("text/") == true
                val isImageStream = mimeType.startsWith("image/") ||
                    resolvedMime?.startsWith("image/") == true ||
                    (!isTextStream && sharedText.isNullOrBlank())

                if (isTextStream) {
                    val readResult = withContext(Dispatchers.IO) {
                        ClipMediaHelper.readBoundedTextUriResult(app, streamUri)
                    }
                    readResult.fold(
                        onSuccess = { text ->
                            if (text.isBlank()) {
                                showToast(R.string.toast_nothing_to_send)
                            } else {
                                app.clipboardGuard.recordOutgoingCopy(text)
                                val key = ClipMediaHelper.deterministicTextKey("share_txt_uri", text)
                                showToast(dispatchTextWithShortcut(app, config, text, key, subject, shortcutId))
                            }
                        },
                        onFailure = { err ->
                            showToast(
                                if (err is MediaTooLargeException) R.string.toast_text_too_large else R.string.toast_share_failed,
                            )
                        },
                    )
                } else if (isImageStream) {
                    // Copy content:// URI BEFORE calling finish() so temporary read grant is still valid.
                    val prepared = withContext(Dispatchers.IO) {
                        ClipMediaHelper.copyContentUriToTempFile(app, streamUri)
                    }
                    prepared.fold(
                        onSuccess = { media ->
                            val key = withContext(Dispatchers.IO) {
                                ClipMediaHelper.deterministicFileKey("share_img", media.file)
                            }
                            val toastRes = dispatchImageWithShortcut(app, config, media, key, subject, shortcutId)
                            showToast(toastRes)
                        },
                        onFailure = { err ->
                            showToast(
                                if (err is MediaTooLargeException) R.string.toast_share_too_large else R.string.toast_share_failed,
                            )
                        },
                    )
                } else if (!sharedText.isNullOrBlank()) {
                    if (!ClipMediaHelper.isTextWithinLimit(sharedText)) {
                        showToast(R.string.toast_text_too_large)
                    } else {
                        app.clipboardGuard.recordOutgoingCopy(sharedText)
                        val key = ClipMediaHelper.deterministicTextKey("share_txt", sharedText)
                        showToast(dispatchTextWithShortcut(app, config, sharedText, key, subject, shortcutId))
                    }
                } else {
                    showToast(R.string.toast_nothing_to_send)
                }
            } else if (!sharedText.isNullOrBlank()) {
                if (!ClipMediaHelper.isTextWithinLimit(sharedText)) {
                    showToast(R.string.toast_text_too_large)
                } else {
                    app.clipboardGuard.recordOutgoingCopy(sharedText)
                    val key = ClipMediaHelper.deterministicTextKey("share_txt", sharedText)
                    showToast(dispatchTextWithShortcut(app, config, sharedText, key, subject, shortcutId))
                }
            } else {
                showToast(R.string.toast_nothing_to_send)
            }
            finish()
        }
    }

    private fun handleSendMultiple(intent: Intent) {
        val shortcutId = intent.getStringExtra(Intent.EXTRA_SHORTCUT_ID) ?: DirectShareShortcuts.ID_SHELF
        val subject = intent.getStringExtra(Intent.EXTRA_SUBJECT)?.takeIf { it.isNotBlank() }
        val mimeType = intent.type?.substringBefore(';')?.trim()?.lowercase().orEmpty()
        val uris = intent.parcelableArrayListExtraCompat<Uri>(Intent.EXTRA_STREAM).orEmpty()
            .take(MAX_MULTI_SHARE_ITEMS)
        val texts = intent.getCharSequenceArrayListExtra(Intent.EXTRA_TEXT).orEmpty()
            .map { it.toString() }
            .filter { it.isNotBlank() }
            .take(MAX_MULTI_SHARE_ITEMS)
        val app = applicationContext as ShelfApp

        lifecycleScope.launch {
            val config = app.credentialsStore.current()
            if (config == null) {
                showToast(R.string.toast_not_connected)
                finish()
                return@launch
            }

            var enqueuedCount = 0
            var lastItemId: String? = null
            var hitTooLarge = false
            var hitTextTooLarge = false

            if (uris.isNotEmpty()) {
                for ((idx, uri) in uris.withIndex()) {
                    val resolvedMime = withContext(Dispatchers.IO) {
                        ClipMediaHelper.normaliseImageMime(app.contentResolver.getType(uri))
                    }
                    val isTextStream = mimeType.startsWith("text/") || resolvedMime?.startsWith("text/") == true
                    if (isTextStream) {
                        val readResult = withContext(Dispatchers.IO) {
                            ClipMediaHelper.readBoundedTextUriResult(app, uri)
                        }
                        readResult.fold(
                            onSuccess = { text ->
                                if (text.isNotBlank()) {
                                    app.clipboardGuard.recordOutgoingCopy(text)
                                    val key = ClipMediaHelper.deterministicTextKey("share_mtxt_$idx", text)
                                    if (idx == uris.lastIndex && shortcutId != DirectShareShortcuts.ID_SHELF) {
                                        lastItemId = withTimeoutOrNull(QUICK_UPLOAD_TIMEOUT_MS) {
                                            app.apiClient.postTextClip(
                                                config = config,
                                                text = text,
                                                title = subject,
                                                idempotencyKey = key,
                                            ).getOrNull()?.id
                                        }
                                        if (lastItemId == null) {
                                            val res = safeEnqueueText(app, config, text, key, title = subject)
                                            if (res == R.string.toast_text_too_large) {
                                                hitTextTooLarge = true
                                            } else {
                                                enqueuedCount += 1
                                            }
                                        } else {
                                            enqueuedCount += 1
                                        }
                                    } else {
                                        val res = safeEnqueueText(
                                            app,
                                            config,
                                            text,
                                            key,
                                            title = subject,
                                            successRes = R.string.toast_sent,
                                        )
                                        if (res == R.string.toast_text_too_large) {
                                            hitTextTooLarge = true
                                        } else {
                                            enqueuedCount += 1
                                        }
                                    }
                                }
                            },
                            onFailure = { err ->
                                if (err is MediaTooLargeException) hitTextTooLarge = true
                            },
                        )
                    } else {
                        val copied = withContext(Dispatchers.IO) {
                            ClipMediaHelper.copyContentUriToTempFile(app, uri, prefix = "share_${idx}_")
                        }
                        copied.fold(
                            onSuccess = { media ->
                                val key = withContext(Dispatchers.IO) {
                                    ClipMediaHelper.deterministicFileKey("share_mimg_$idx", media.file)
                                }
                                if (idx == uris.lastIndex && shortcutId != DirectShareShortcuts.ID_SHELF) {
                                    val bytes = withContext(Dispatchers.IO) {
                                        runCatching { media.file.readBytes() }.getOrNull()
                                    }
                                    if (bytes != null) {
                                        lastItemId = withTimeoutOrNull(QUICK_UPLOAD_TIMEOUT_MS) {
                                            app.apiClient.postImageClip(
                                                config = config,
                                                bytes = bytes,
                                                mime = media.mime,
                                                filename = media.filename,
                                                title = subject,
                                                idempotencyKey = key,
                                            ).getOrNull()?.id
                                        }
                                    }
                                    if (lastItemId != null) {
                                        withContext(Dispatchers.IO) { runCatching { media.file.delete() } }
                                    } else {
                                        ClipUploadWorker.enqueueImage(
                                            context = app,
                                            filePath = media.file.absolutePath,
                                            mime = media.mime,
                                            filename = media.filename,
                                            idempotencyKey = key,
                                            pairingId = config.pairingId,
                                            title = subject,
                                        )
                                    }
                                } else {
                                    ClipUploadWorker.enqueueImage(
                                        context = app,
                                        filePath = media.file.absolutePath,
                                        mime = media.mime,
                                        filename = media.filename,
                                        idempotencyKey = key,
                                        pairingId = config.pairingId,
                                        title = subject,
                                    )
                                }
                                enqueuedCount += 1
                            },
                            onFailure = { err ->
                                if (err is MediaTooLargeException) hitTooLarge = true
                            },
                        )
                    }
                }
            } else if (texts.isNotEmpty()) {
                val combined = texts.joinToString("\n\n")
                if (!ClipMediaHelper.isTextWithinLimit(combined)) {
                    showToast(R.string.toast_text_too_large)
                } else {
                    app.clipboardGuard.recordOutgoingCopy(combined)
                    val key = ClipMediaHelper.deterministicTextKey("share_mtxt", combined)
                    showToast(dispatchTextWithShortcut(app, config, combined, key, subject, shortcutId))
                }
                finish()
                return@launch
            }

            val finalItemId = lastItemId
            if (enqueuedCount == 0) {
                showToast(
                    when {
                        hitTextTooLarge -> R.string.toast_text_too_large
                        hitTooLarge -> R.string.toast_share_too_large
                        else -> R.string.toast_nothing_to_send
                    },
                )
            } else if (finalItemId != null && shortcutId != DirectShareShortcuts.ID_SHELF) {
                showToast(performFollowUpAction(app, config, finalItemId, shortcutId))
            } else {
                showToast(R.string.toast_sent)
            }
            finish()
        }
    }

    private suspend fun dispatchTextWithShortcut(
        app: ShelfApp,
        config: ShelfConfig,
        text: String,
        key: String,
        title: String?,
        shortcutId: String,
    ): ToastMessage {
        if (!ClipMediaHelper.isTextWithinLimit(text)) {
            return ToastMessage.Res(R.string.toast_text_too_large)
        }
        if (shortcutId == DirectShareShortcuts.ID_SHELF) {
            return ToastMessage.Res(
                safeEnqueueText(app, config, text, key, title = title, successRes = R.string.toast_sent),
            )
        }
        val uploadedId = withTimeoutOrNull(QUICK_UPLOAD_TIMEOUT_MS) {
            app.apiClient.postTextClip(
                config = config,
                text = text,
                title = title,
                idempotencyKey = key,
            ).getOrNull()?.id
        }
        return if (uploadedId != null) {
            performFollowUpAction(app, config, uploadedId, shortcutId)
        } else {
            ToastMessage.Res(
                safeEnqueueText(app, config, text, key, title = title, successRes = R.string.toast_queued),
            )
        }
    }

    private fun safeEnqueueText(
        app: ShelfApp,
        config: ShelfConfig,
        text: String,
        idempotencyKey: String,
        title: String? = null,
        successRes: Int = R.string.toast_queued,
    ): Int = try {
        ClipUploadWorker.enqueueText(
            context = app,
            text = text,
            idempotencyKey = idempotencyKey,
            pairingId = config.pairingId,
            title = title,
        )
        successRes
    } catch (_: IllegalArgumentException) {
        R.string.toast_text_too_large
    }

    private suspend fun dispatchImageWithShortcut(
        app: ShelfApp,
        config: ShelfConfig,
        media: PreparedMediaFile,
        key: String,
        title: String?,
        shortcutId: String,
    ): ToastMessage {
        if (shortcutId == DirectShareShortcuts.ID_SHELF) {
            ClipUploadWorker.enqueueImage(
                context = app,
                filePath = media.file.absolutePath,
                mime = media.mime,
                filename = media.filename,
                idempotencyKey = key,
                pairingId = config.pairingId,
                title = title,
            )
            return ToastMessage.Res(R.string.toast_sent)
        }
        val bytes = withContext(Dispatchers.IO) { runCatching { media.file.readBytes() }.getOrNull() }
        val uploadedId = if (bytes != null) {
            withTimeoutOrNull(QUICK_UPLOAD_TIMEOUT_MS) {
                app.apiClient.postImageClip(
                    config = config,
                    bytes = bytes,
                    mime = media.mime,
                    filename = media.filename,
                    title = title,
                    idempotencyKey = key,
                ).getOrNull()?.id
            }
        } else {
            null
        }
        return if (uploadedId != null) {
            withContext(Dispatchers.IO) { runCatching { media.file.delete() } }
            performFollowUpAction(app, config, uploadedId, shortcutId)
        } else {
            ClipUploadWorker.enqueueImage(
                context = app,
                filePath = media.file.absolutePath,
                mime = media.mime,
                filename = media.filename,
                idempotencyKey = key,
                pairingId = config.pairingId,
                title = title,
            )
            ToastMessage.Res(R.string.toast_queued)
        }
    }

    private suspend fun performFollowUpAction(
        app: ShelfApp,
        config: ShelfConfig,
        itemId: String,
        shortcutId: String,
    ): ToastMessage = when (shortcutId) {
        DirectShareShortcuts.ID_HAND_TO_MAC -> {
            val target = config.handoffTargetDevice.ifBlank { DEFAULT_HANDOFF_TARGET }
            val ok = withTimeoutOrNull(QUICK_UPLOAD_TIMEOUT_MS) {
                app.apiClient.postHandoff(config, itemId = itemId, toDevice = target).isSuccess
            } ?: false
            ToastMessage.Res(if (ok) R.string.toast_handed_off else R.string.toast_sent)
        }
        DirectShareShortcuts.ID_SEND_TO_AGENT -> {
            val requestId = UUID.randomUUID().toString()
            val triggerResult = withTimeoutOrNull(QUICK_UPLOAD_TIMEOUT_MS) {
                app.apiClient.postTrigger(
                    config = config,
                    action = "ask_agent",
                    itemId = itemId,
                    requireListener = true,
                    requestId = requestId,
                )
            }
            askAgentToastMessage(triggerResult?.getOrNull())
        }
        else -> ToastMessage.Res(R.string.toast_sent)
    }

    private fun askAgentToastMessage(response: TriggerResponse?): ToastMessage {
        if (response == null) return ToastMessage.Res(R.string.toast_sent)
        return when {
            !response.recorded && response.activeListenerCount == 0 ->
                ToastMessage.Res(R.string.toast_saved_no_agent_listening)
            response.activeListenerCount != null && response.activeListenerCount > 0 ->
                ToastMessage.Text(
                    formatTriggerSentMessage(response.activeListeners, response.activeListenerCount),
                )
            response.activeListenerCount == 0 ->
                ToastMessage.Res(R.string.toast_saved_no_agent_listening)
            else ->
                ToastMessage.Res(R.string.toast_trigger_saved_status_unknown)
        }
    }

    private fun isAskAgentAlias(intent: Intent): Boolean {
        val component = intent.component ?: return false
        if (component.className.endsWith("AskAgentProcessTextAlias")) return true
        return runCatching {
            val info = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                packageManager.getActivityInfo(
                    component,
                    PackageManager.ComponentInfoFlags.of(PackageManager.GET_META_DATA.toLong()),
                )
            } else {
                @Suppress("DEPRECATION")
                packageManager.getActivityInfo(component, PackageManager.GET_META_DATA)
            }
            info.metaData?.getBoolean(META_ASK_AGENT, false) == true
        }.getOrDefault(false)
    }

    private fun showToast(resId: Int) {
        Toast.makeText(applicationContext, resId, Toast.LENGTH_SHORT).show()
    }

    private fun showToast(message: ToastMessage) {
        when (message) {
            is ToastMessage.Res -> showToast(message.id)
            is ToastMessage.Text -> Toast.makeText(applicationContext, message.value, Toast.LENGTH_SHORT).show()
        }
    }

    private sealed interface ToastMessage {
        data class Res(val id: Int) : ToastMessage
        data class Text(val value: String) : ToastMessage
    }

    private inline fun <reified T : android.os.Parcelable> Intent.parcelableExtraCompat(key: String): T? =
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            getParcelableExtra(key, T::class.java)
        } else {
            @Suppress("DEPRECATION")
            getParcelableExtra(key)
        }

    private inline fun <reified T : android.os.Parcelable> Intent.parcelableArrayListExtraCompat(
        key: String,
    ): ArrayList<T>? =
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            getParcelableArrayListExtra(key, T::class.java)
        } else {
            @Suppress("DEPRECATION")
            getParcelableArrayListExtra(key)
        }

    companion object {
        private const val META_ASK_AGENT = "dev.fairlycertain.shelf.ASK_AGENT"
        private const val DEFAULT_HANDOFF_TARGET = "MacBook"
        private const val MAX_MULTI_SHARE_ITEMS = 12
        private const val QUICK_UPLOAD_TIMEOUT_MS = 2_500L
    }
}
