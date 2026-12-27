package dev.fairlycertain.shelf.ui

import android.content.ClipboardManager
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.widget.Toast
import androidx.activity.ComponentActivity
import androidx.lifecycle.lifecycleScope
import dev.fairlycertain.shelf.R
import dev.fairlycertain.shelf.ShelfApp
import dev.fairlycertain.shelf.data.ClipUploadWorker
import dev.fairlycertain.shelf.data.ClipboardGuard
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import java.util.concurrent.atomic.AtomicBoolean

class TileCaptureActivity : ComponentActivity() {
    private val handled = AtomicBoolean(false)
    private val mainHandler = Handler(Looper.getMainLooper())
    private val focusTimeoutRunnable = Runnable {
        if (handled.compareAndSet(false, true)) {
            finish()
        }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        mainHandler.postDelayed(focusTimeoutRunnable, FOCUS_TIMEOUT_MS)
    }

    override fun onWindowFocusChanged(hasFocus: Boolean) {
        super.onWindowFocusChanged(hasFocus)
        if (!hasFocus) return
        if (!handled.compareAndSet(false, true)) return
        mainHandler.removeCallbacks(focusTimeoutRunnable)
        handleFocusedClipboardCapture()
    }

    override fun onDestroy() {
        mainHandler.removeCallbacks(focusTimeoutRunnable)
        super.onDestroy()
    }

    private fun handleFocusedClipboardCapture() {
        val app = applicationContext as ShelfApp
        val clipboard = getSystemService(ClipboardManager::class.java)
        val desc = clipboard?.primaryClipDescription
        if (ClipMediaHelper.isClipboardSensitive(desc)) {
            showToast(R.string.toast_sensitive_skipped)
            finish()
            return
        }
        val isFromShelf = desc?.extras?.getBoolean(ClipboardGuard.EXTRA_SHELF_ORIGIN, false) == true
        val clip = runCatching { clipboard?.primaryClip }.getOrNull()
        if (clip == null || clip.itemCount == 0) {
            showToast(R.string.toast_clipboard_empty)
            finish()
            return
        }
        if (isFromShelf) {
            showToast(R.string.toast_already_on_shelf)
            finish()
            return
        }

        val item = clip.getItemAt(0)
        val imageUri = item.uri?.takeIf { desc?.hasMimeType("image/*") == true }
        val text = item.text?.toString()

        lifecycleScope.launch {
            val config = app.credentialsStore.current()
            if (config == null) {
                showToast(R.string.toast_not_connected)
                finish()
                return@launch
            }

            if (imageUri != null) {
                val prepared = withContext(Dispatchers.IO) {
                    ClipMediaHelper.copyContentUriToTempFile(app, imageUri, prefix = "tile_")
                }
                prepared.fold(
                    onSuccess = { media ->
                        val key = withContext(Dispatchers.IO) {
                            ClipMediaHelper.deterministicFileKey("tile_img", media.file)
                        }
                        ClipUploadWorker.enqueueImage(
                            context = app,
                            filePath = media.file.absolutePath,
                            mime = media.mime,
                            filename = media.filename,
                            idempotencyKey = key,
                            pairingId = config.pairingId,
                        )
                        showToast(R.string.toast_sending)
                    },
                    onFailure = { err ->
                        showToast(
                            if (err is MediaTooLargeException) R.string.toast_share_too_large else R.string.toast_share_failed,
                        )
                    },
                )
            } else if (!text.isNullOrBlank()) {
                when {
                    !ClipMediaHelper.isTextWithinLimit(text) -> {
                        showToast(R.string.toast_text_too_large)
                    }
                    app.clipboardGuard.shouldSuppressOutgoingCapture(text, isSensitive = false, isFromShelf = false) -> {
                        showToast(R.string.toast_already_on_shelf)
                    }
                    else -> {
                        app.clipboardGuard.recordOutgoingCopy(text)
                        val key = ClipMediaHelper.deterministicTextKey("tile_txt", text)
                        try {
                            ClipUploadWorker.enqueueText(
                                context = app,
                                text = text,
                                idempotencyKey = key,
                                pairingId = config.pairingId,
                            )
                            showToast(R.string.toast_sending)
                        } catch (_: IllegalArgumentException) {
                            showToast(R.string.toast_text_too_large)
                        }
                    }
                }
            } else {
                showToast(R.string.toast_clipboard_empty)
            }
            finish()
        }
    }

    private fun showToast(resId: Int) {
        Toast.makeText(applicationContext, resId, Toast.LENGTH_SHORT).show()
    }

    companion object {
        private const val FOCUS_TIMEOUT_MS = 2_000L
    }
}
