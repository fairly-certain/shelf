package dev.fairlycertain.shelf.personal

import android.app.Activity
import android.content.Context
import android.content.Intent
import android.provider.Settings
import android.util.Log
import android.view.inputmethod.InputMethodManager
import androidx.core.content.ContextCompat

object PersonalFlavourEntry {
    private const val TAG = "PersonalFlavourEntry"

    val isPersonalBuild: Boolean = true

    fun startSyncService(context: Context) {
        val intent = Intent(context.applicationContext, ShelfSyncService::class.java).apply {
            action = ShelfSyncService.ACTION_START
        }
        try {
            ContextCompat.startForegroundService(context.applicationContext, intent)
        } catch (e: RuntimeException) {
            Log.w(TAG, "Unable to start ShelfSyncService: ${e.message}")
        }
    }

    fun stopSyncService(context: Context) {
        val intent = Intent(context.applicationContext, ShelfSyncService::class.java)
        try {
            context.applicationContext.stopService(intent)
        } catch (e: RuntimeException) {
            Log.w(TAG, "Unable to stop ShelfSyncService: ${e.message}")
        }
    }

    fun isSyncServiceRunning(context: Context): Boolean = ShelfSyncService.isRunning

    fun requestReconnectNow(context: Context) {
        if (!ShelfSyncService.isRunning) return
        val intent = Intent(context.applicationContext, ShelfSyncService::class.java).apply {
            action = ShelfSyncService.ACTION_RECONNECT_NOW
        }
        try {
            context.applicationContext.startService(intent)
        } catch (e: RuntimeException) {
            Log.w(TAG, "Unable to nudge ShelfSyncService reconnect: ${e.message}")
        }
    }

    fun syncScreenshotWatcher(context: Context, enabled: Boolean) {
        if (!ShelfSyncService.isRunning) return
        val intent = Intent(context.applicationContext, ShelfSyncService::class.java).apply {
            action = ShelfSyncService.ACTION_SYNC_SCREENSHOT_WATCHER
            putExtra(ShelfSyncService.EXTRA_ENABLED, enabled)
        }
        try {
            context.applicationContext.startService(intent)
        } catch (e: RuntimeException) {
            Log.w(TAG, "Unable to update screenshot watcher state: ${e.message}")
        }
    }

    fun isImeEnabled(context: Context): Boolean {
        val imm = context.getSystemService(InputMethodManager::class.java) ?: return false
        return imm.enabledInputMethodList.any { it.packageName == context.packageName }
    }

    fun openImeSettings(context: Context) {
        val intent = Intent(Settings.ACTION_INPUT_METHOD_SETTINGS).apply {
            if (context !is Activity) {
                addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
            }
        }
        try {
            context.startActivity(intent)
        } catch (e: RuntimeException) {
            Log.w(TAG, "Unable to open input method settings: ${e.message}")
        }
    }
}
