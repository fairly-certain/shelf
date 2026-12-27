package dev.fairlycertain.shelf.ui

import android.app.NotificationManager
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.widget.Toast
import dev.fairlycertain.shelf.R
import dev.fairlycertain.shelf.ShelfApp
import dev.fairlycertain.shelf.data.ApplyDecision
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

class ClipboardNotificationReceiver : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent) {
        val app = context.applicationContext as? ShelfApp ?: return
        val notificationId = intent.getIntExtra(EXTRA_NOTIFICATION_ID, NO_NOTIFICATION_ID)
        val notificationManager = context.getSystemService(NotificationManager::class.java)

        when (intent.action) {
            ACTION_APPLY_CLIP -> {
                val itemId = intent.getStringExtra(EXTRA_ITEM_ID).orEmpty()
                if (itemId.isBlank()) {
                    cancelNotification(notificationManager, notificationId)
                    return
                }
                val intentPairingId = intent.getStringExtra(EXTRA_PAIRING_ID)

                val pendingResult = goAsync()
                app.appScope.launch {
                    try {
                        val config = app.credentialsStore.current()
                        if (config == null) {
                            app.pendingClipCache.evictAll()
                            withContext(Dispatchers.Main) {
                                Toast.makeText(app, R.string.toast_not_connected, Toast.LENGTH_SHORT).show()
                            }
                            return@launch
                        }
                        if (intentPairingId != null && intentPairingId != config.pairingId) {
                            app.pendingClipCache.remove(itemId)
                            return@launch
                        }
                        val cached = app.pendingClipCache.get(itemId)
                        if (cached != null) {
                            app.pendingClipCache.remove(itemId)
                            if (cached.pairingId == config.pairingId && cached.text.isNotEmpty()) {
                                withContext(Dispatchers.Main) {
                                    val decision = app.clipboardBridge.applyFromShelf(
                                        itemId = itemId,
                                        text = cached.text,
                                        force = true,
                                    )
                                    showApplyResultToast(app, decision)
                                }
                                return@launch
                            }
                        }
                        val item = app.apiClient.getItem(config, itemId).getOrNull()
                        val text = item?.text
                        if (item == null || item.presence != "here" || item.truncated || text.isNullOrEmpty()) {
                            withContext(Dispatchers.Main) {
                                Toast.makeText(app, R.string.toast_clip_fetch_failed, Toast.LENGTH_SHORT).show()
                            }
                            return@launch
                        }
                        withContext(Dispatchers.Main) {
                            val decision = app.clipboardBridge.applyFromShelf(
                                itemId = itemId,
                                text = text,
                                force = true,
                            )
                            showApplyResultToast(app, decision)
                        }
                    } finally {
                        cancelNotification(notificationManager, notificationId)
                        pendingResult.finish()
                    }
                }
            }

            ACTION_UNDO_CLIP -> {
                val restored = app.clipboardBridge.undoLastApply()
                val messageRes = if (restored) R.string.toast_undo_ok else R.string.toast_undo_stale
                Toast.makeText(app, messageRes, Toast.LENGTH_SHORT).show()
                cancelNotification(notificationManager, notificationId)
            }

            ACTION_DISMISS_CLIP -> {
                val itemId = intent.getStringExtra(EXTRA_ITEM_ID)
                if (!itemId.isNullOrBlank()) {
                    app.pendingClipCache.remove(itemId)
                }
                cancelNotification(notificationManager, notificationId)
            }
        }
    }

    private fun showApplyResultToast(context: Context, decision: ApplyDecision) {
        val messageRes = if (decision is ApplyDecision.WriteFailed) {
            R.string.toast_clipboard_write_failed
        } else {
            R.string.toast_copied
        }
        Toast.makeText(context, messageRes, Toast.LENGTH_SHORT).show()
    }

    private fun cancelNotification(manager: NotificationManager?, notificationId: Int) {
        if (manager != null && notificationId != NO_NOTIFICATION_ID) {
            manager.cancel(notificationId)
        }
    }

    companion object {
        const val ACTION_APPLY_CLIP = "dev.fairlycertain.shelf.action.APPLY_CLIP"
        const val ACTION_UNDO_CLIP = "dev.fairlycertain.shelf.action.UNDO_CLIP"
        const val ACTION_DISMISS_CLIP = "dev.fairlycertain.shelf.action.DISMISS_CLIP"

        const val EXTRA_ITEM_ID = "item_id"
        const val EXTRA_PAIRING_ID = "pairing_id"
        const val EXTRA_NOTIFICATION_ID = "notification_id"

        const val NO_NOTIFICATION_ID = Int.MIN_VALUE
    }
}
