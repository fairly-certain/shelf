package dev.fairlycertain.shelf.personal

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.util.Log
import android.widget.Toast
import androidx.core.app.NotificationManagerCompat
import dev.fairlycertain.shelf.R
import dev.fairlycertain.shelf.ShelfApp
import dev.fairlycertain.shelf.data.ClipUploadWorker
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

class ScreenshotConfirmReceiver : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent) {
        val notificationId = intent.getIntExtra(EXTRA_NOTIFICATION_ID, -1)
        if (notificationId >= 0) {
            NotificationManagerCompat.from(context).cancel(notificationId)
        }
        val mediaId = intent.getLongExtra(EXTRA_MEDIA_ID, -1L)

        when (intent.action) {
            ACTION_SKIP_SCREENSHOT -> {
                if (mediaId > 0L) {
                    ScreenshotWatcher.markIgnored(mediaId)
                }
            }
            ACTION_SEND_SCREENSHOT -> {
                val uriRaw = intent.getStringExtra(EXTRA_URI)
                if (mediaId <= 0L || uriRaw.isNullOrBlank()) {
                    Log.w(TAG, "Missing screenshot extras for send action")
                    return
                }
                val uri = Uri.parse(uriRaw)
                val displayName = intent.getStringExtra(EXTRA_DISPLAY_NAME)
                val mime = intent.getStringExtra(EXTRA_MIME)
                val appContext = context.applicationContext
                val app = appContext as? ShelfApp ?: return
                val pendingResult = goAsync()

                CoroutineScope(Dispatchers.IO).launch {
                    try {
                        val config = app.credentialsStore.current()
                        if (config == null) {
                            Log.w(TAG, "Ignoring screenshot send: device is no longer paired")
                            withContext(Dispatchers.Main) {
                                Toast.makeText(
                                    appContext,
                                    appContext.getString(R.string.toast_not_connected),
                                    Toast.LENGTH_SHORT,
                                ).show()
                            }
                            return@launch
                        }

                        val copyResult = ScreenshotWatcher.copyContentUriToTempFile(
                            context = appContext,
                            uri = uri,
                            displayName = displayName,
                            mime = mime,
                            mediaId = mediaId,
                        )
                        copyResult.fold(
                            onSuccess = { temp ->
                                val latestConfig = app.credentialsStore.current()
                                if (latestConfig == null || latestConfig.pairingId != config.pairingId) {
                                    runCatching { temp.file.delete() }
                                    Log.w(TAG, "Aborting screenshot upload: pairing changed during copy")
                                    return@launch
                                }
                                ClipUploadWorker.enqueueImage(
                                    context = appContext,
                                    filePath = temp.file.absolutePath,
                                    mime = temp.mime,
                                    filename = temp.filename,
                                    idempotencyKey = "ss-$mediaId",
                                    pairingId = latestConfig.pairingId,
                                    title = temp.filename,
                                    isAutoScreenshot = false,
                                )
                                withContext(Dispatchers.Main) {
                                    Toast.makeText(
                                        appContext,
                                        appContext.getString(R.string.personal_screenshot_sending_toast),
                                        Toast.LENGTH_SHORT,
                                    ).show()
                                }
                            },
                            onFailure = { err ->
                                Log.w(TAG, "Failed to read screenshot $mediaId: ${err.message}")
                                withContext(Dispatchers.Main) {
                                    Toast.makeText(
                                        appContext,
                                        appContext.getString(R.string.personal_screenshot_failed_toast),
                                        Toast.LENGTH_SHORT,
                                    ).show()
                                }
                            },
                        )
                    } finally {
                        pendingResult.finish()
                    }
                }
            }
        }
    }

    companion object {
        private const val TAG = "ScreenshotConfirmRcvr"

        const val ACTION_SEND_SCREENSHOT =
            "dev.fairlycertain.shelf.personal.action.SEND_SCREENSHOT"
        const val ACTION_SKIP_SCREENSHOT =
            "dev.fairlycertain.shelf.personal.action.SKIP_SCREENSHOT"

        const val EXTRA_MEDIA_ID = "media_id"
        const val EXTRA_URI = "uri"
        const val EXTRA_DISPLAY_NAME = "display_name"
        const val EXTRA_MIME = "mime"
        const val EXTRA_NOTIFICATION_ID = "notification_id"
    }
}
