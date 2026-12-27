package dev.fairlycertain.shelf

import android.app.Application
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.util.LruCache
import dev.fairlycertain.shelf.data.AndroidClipboardBridge
import dev.fairlycertain.shelf.data.ClipboardGuard
import dev.fairlycertain.shelf.data.SecureCredentialsStore
import dev.fairlycertain.shelf.data.ShelfApiClient
import dev.fairlycertain.shelf.data.SseEvent
import dev.fairlycertain.shelf.personal.PersonalFlavourEntry
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.flow.MutableSharedFlow

data class PendingClipEntry(
    val pairingId: String,
    val text: String,
)

class ShelfApp : Application() {
    val appScope: CoroutineScope = CoroutineScope(SupervisorJob() + Dispatchers.IO)
    val pendingClipCache: LruCache<String, PendingClipEntry> = LruCache(32)
    val liveEvents: MutableSharedFlow<SseEvent> = MutableSharedFlow(extraBufferCapacity = 64)

    lateinit var credentialsStore: SecureCredentialsStore
        private set
    lateinit var apiClient: ShelfApiClient
        private set
    lateinit var clipboardGuard: ClipboardGuard
        private set
    lateinit var clipboardBridge: AndroidClipboardBridge
        private set

    override fun onCreate() {
        super.onCreate()
        credentialsStore = SecureCredentialsStore(this)
        apiClient = ShelfApiClient(allowLoopbackHttp = BuildConfig.ALLOW_LOOPBACK_HTTP)
        clipboardGuard = ClipboardGuard()
        clipboardBridge = AndroidClipboardBridge(this, clipboardGuard)
        if (BuildConfig.IS_PERSONAL_FLAVOUR && PersonalFlavourEntry.isPersonalBuild) {
            createNotificationChannels()
        }
    }

    private fun createNotificationChannels() {
        val manager = getSystemService(NotificationManager::class.java) ?: return
        val syncChannel = NotificationChannel(
            CHANNEL_SYNC,
            getString(R.string.channel_sync_name),
            NotificationManager.IMPORTANCE_LOW,
        ).apply {
            description = getString(R.string.channel_sync_desc)
            lockscreenVisibility = Notification.VISIBILITY_PRIVATE
            setShowBadge(false)
        }
        val syncedClipsChannel = NotificationChannel(
            CHANNEL_SYNCED_CLIPS,
            getString(R.string.channel_synced_clips_name),
            NotificationManager.IMPORTANCE_LOW,
        ).apply {
            description = getString(R.string.channel_synced_clips_desc)
            lockscreenVisibility = Notification.VISIBILITY_PRIVATE
            setShowBadge(false)
        }
        val handoffChannel = NotificationChannel(
            CHANNEL_HANDOFF,
            getString(R.string.channel_handoff_name),
            NotificationManager.IMPORTANCE_HIGH,
        ).apply {
            description = getString(R.string.channel_handoff_desc)
            lockscreenVisibility = Notification.VISIBILITY_PRIVATE
        }
        val screenshotsChannel = NotificationChannel(
            CHANNEL_SCREENSHOTS,
            getString(R.string.channel_screenshots_name),
            NotificationManager.IMPORTANCE_DEFAULT,
        ).apply {
            description = getString(R.string.channel_screenshots_desc)
            lockscreenVisibility = Notification.VISIBILITY_PRIVATE
        }
        manager.createNotificationChannels(
            listOf(syncChannel, syncedClipsChannel, handoffChannel, screenshotsChannel),
        )
    }

    companion object {
        const val CHANNEL_SYNC = "shelf_sync"
        const val CHANNEL_SYNCED_CLIPS = "shelf_synced_clips"
        const val CHANNEL_HANDOFF = "shelf_handoff"
        const val CHANNEL_SCREENSHOTS = "shelf_screenshots"
    }
}
