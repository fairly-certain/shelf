package dev.fairlycertain.shelf.personal

import android.content.Context

object PersonalFlavourEntry {
    val isPersonalBuild: Boolean = false

    fun startSyncService(context: Context) = Unit

    fun stopSyncService(context: Context) = Unit

    fun isSyncServiceRunning(context: Context): Boolean = false

    fun requestReconnectNow(context: Context) = Unit

    fun syncScreenshotWatcher(context: Context, enabled: Boolean) = Unit

    fun isImeEnabled(context: Context): Boolean = false

    fun openImeSettings(context: Context) = Unit
}
