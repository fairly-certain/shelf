package dev.fairlycertain.shelf

import android.app.Application
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.util.LruCache
import dev.fairlycertain.shelf.data.AndroidClipboardBridge
import dev.fairlycertain.shelf.data.ClipboardGuard
import dev.fairlycertain.shelf.data.HostHealthTracker
import dev.fairlycertain.shelf.data.InboxItem
import dev.fairlycertain.shelf.data.SecureCredentialsStore
import dev.fairlycertain.shelf.data.ShelfApiClient
import dev.fairlycertain.shelf.data.ShelfHostEndpoint
import dev.fairlycertain.shelf.data.SseEvent
import dev.fairlycertain.shelf.personal.PersonalFlavourEntry
import dev.fairlycertain.shelf.ui.friendlyHostDisplay
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.flow.MutableSharedFlow
import kotlinx.coroutines.flow.MutableStateFlow

data class PendingClipEntry(
    val pairingId: String,
    val text: String,
)

data class CachedFeedSnapshot(
    val nowItem: InboxItem? = null,
    val searchItems: List<InboxItem> = emptyList(),
    val updatedAtMs: Long = 0L,
)

data class HostFailoverEvent(
    val fromHostLabel: String,
    val toHostLabel: String,
    val toBaseUrl: String,
    val atMs: Long = System.currentTimeMillis(),
)

class ShelfApp : Application() {
    val appScope: CoroutineScope = CoroutineScope(SupervisorJob() + Dispatchers.IO)
    val pendingClipCache: LruCache<String, PendingClipEntry> = LruCache(32)
    val liveEvents: MutableSharedFlow<SseEvent> = MutableSharedFlow(extraBufferCapacity = 64)
    val failoverEvents: MutableSharedFlow<HostFailoverEvent> = MutableSharedFlow(extraBufferCapacity = 8)
    val cachedFeed: MutableStateFlow<CachedFeedSnapshot> = MutableStateFlow(CachedFeedSnapshot())

    lateinit var credentialsStore: SecureCredentialsStore
        private set
    lateinit var hostHealthTracker: HostHealthTracker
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
        hostHealthTracker = HostHealthTracker()
        apiClient = ShelfApiClient(
            allowLoopbackHttp = BuildConfig.ALLOW_LOOPBACK_HTTP,
            healthTracker = hostHealthTracker,
            onHostFailover = ::handleHostFailover,
        )
        clipboardGuard = ClipboardGuard()
        clipboardBridge = AndroidClipboardBridge(this, clipboardGuard)
        if (BuildConfig.IS_PERSONAL_FLAVOUR && PersonalFlavourEntry.isPersonalBuild) {
            createNotificationChannels()
        }
    }

    suspend fun handleHostFailover(fromBaseUrl: String, toHost: ShelfHostEndpoint) {
        val fromKey = HostHealthTracker.normalizeHostUrl(fromBaseUrl)
        val toKey = HostHealthTracker.normalizeHostUrl(toHost.baseUrl)
        if (fromKey == toKey) return
        var promoted = false
        credentialsStore.update { cur ->
            if (HostHealthTracker.normalizeHostUrl(cur.baseUrl) == toKey) {
                cur
            } else {
                promoted = true
                cur.withActiveHost(toHost.baseUrl)
            }
        }
        if (promoted) {
            val fromName = friendlyHostDisplay(fromBaseUrl).displayName
            val toName = friendlyHostDisplay(toHost.baseUrl).displayName
            hostHealthTracker.updateSyncStatus {
                it.copy(
                    activeBaseUrl = toHost.baseUrl,
                    switchedFromHost = fromName,
                )
            }
            failoverEvents.tryEmit(
                HostFailoverEvent(
                    fromHostLabel = fromName,
                    toHostLabel = toName,
                    toBaseUrl = toHost.baseUrl,
                ),
            )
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
