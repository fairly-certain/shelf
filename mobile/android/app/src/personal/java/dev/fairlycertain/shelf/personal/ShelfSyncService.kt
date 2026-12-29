package dev.fairlycertain.shelf.personal

import android.Manifest
import android.app.Notification
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Intent
import android.content.pm.PackageManager
import android.content.pm.ServiceInfo
import android.net.ConnectivityManager
import android.net.Network
import android.net.NetworkCapabilities
import android.os.Build
import android.os.IBinder
import android.util.Log
import androidx.core.app.NotificationCompat
import androidx.core.app.NotificationManagerCompat
import androidx.core.app.ServiceCompat
import androidx.core.content.ContextCompat
import dev.fairlycertain.shelf.PendingClipEntry
import dev.fairlycertain.shelf.R
import dev.fairlycertain.shelf.ShelfApp
import dev.fairlycertain.shelf.data.ApplyDecision
import dev.fairlycertain.shelf.data.HostHealthTracker
import dev.fairlycertain.shelf.data.InboxItem
import dev.fairlycertain.shelf.data.ShelfApiException
import dev.fairlycertain.shelf.data.ShelfConfig
import dev.fairlycertain.shelf.data.ShelfEventStream
import dev.fairlycertain.shelf.data.ShelfHostEndpoint
import dev.fairlycertain.shelf.data.SseEvent
import dev.fairlycertain.shelf.data.SyncConnectionPhase
import dev.fairlycertain.shelf.data.SyncServiceStatus
import dev.fairlycertain.shelf.ui.ClipboardNotificationReceiver
import dev.fairlycertain.shelf.ui.ShelfPalette
import dev.fairlycertain.shelf.ui.friendlyHostDisplay
import dev.fairlycertain.shelf.ui.friendlyNetworkError
import dev.fairlycertain.shelf.ui.kindNotificationLabel
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.delay
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeoutOrNull
import java.io.IOException
import java.net.URI
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger

class ShelfSyncService : Service() {
    private val serviceScope = CoroutineScope(SupervisorJob() + Dispatchers.IO)
    private var sseJob: Job? = null
    private var configWatchJob: Job? = null
    private var screenshotWatcher: ScreenshotWatcher? = null
    private var lastStreamKey: StreamKey? = null
    private var networkCallback: ConnectivityManager.NetworkCallback? = null
    private val reconnectWakeup = Channel<Unit>(capacity = Channel.CONFLATED)

    @Volatile
    private var parkedForForbiddenKey: StreamKey? = null

    @Volatile
    private var activeEventSource: ShelfEventStream? = null

    @Volatile
    private var isForeground = false

    @Volatile
    private var isStopping = false

    private val notificationIdSeq = AtomicInteger(CLIP_NOTIFICATION_BASE_ID)

    private val shelfApp: ShelfApp
        get() = applicationContext as ShelfApp

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onCreate() {
        super.onCreate()
        screenshotWatcher = ScreenshotWatcher(this, serviceScope)
        registerNetworkCallback()
        startConfigWatcher()
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (intent?.action == ACTION_STOP) {
            stopCleanly()
            return START_NOT_STICKY
        }

        if (!isForeground && !enterForeground(getString(R.string.personal_sync_connecting))) {
            isStopping = true
            isRunning = false
            stopSelf()
            return START_NOT_STICKY
        }

        when (intent?.action) {
            ACTION_SYNC_SCREENSHOT_WATCHER -> {
                val hintEnabled = intent.getBooleanExtra(EXTRA_ENABLED, false)
                if (!hintEnabled) {
                    applyScreenshotWatcherState(false)
                }
                syncScreenshotWatcherFromConfig()
                ensureSseLoopStarted()
            }
            ACTION_RECONNECT_NOW -> {
                reconnectWakeup.trySend(Unit)
                ensureSseLoopStarted()
            }
            else -> {
                syncScreenshotWatcherFromConfig()
                ensureSseLoopStarted()
            }
        }
        return START_STICKY
    }

    override fun onDestroy() {
        isStopping = true
        isRunning = false
        isForeground = false
        unregisterNetworkCallback()
        runCatching { activeEventSource?.cancel() }
        activeEventSource = null
        screenshotWatcher?.stop()
        screenshotWatcher = null
        shelfApp.hostHealthTracker.updateSyncStatus { SyncServiceStatus(phase = SyncConnectionPhase.IDLE) }
        serviceScope.cancel()
        super.onDestroy()
    }

    private fun registerNetworkCallback() {
        val cm = getSystemService(ConnectivityManager::class.java) ?: return
        val callback = object : ConnectivityManager.NetworkCallback() {
            override fun onAvailable(network: Network) {
                reconnectWakeup.trySend(Unit)
            }

            override fun onCapabilitiesChanged(network: Network, networkCapabilities: NetworkCapabilities) {
                if (networkCapabilities.hasCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET) ||
                    networkCapabilities.hasTransport(NetworkCapabilities.TRANSPORT_VPN)
                ) {
                    reconnectWakeup.trySend(Unit)
                }
            }
        }
        runCatching {
            cm.registerDefaultNetworkCallback(callback)
            networkCallback = callback
        }.onFailure { err ->
            Log.w(TAG, "Unable to register network callback: ${err.message}")
        }
    }

    private fun unregisterNetworkCallback() {
        val callback = networkCallback ?: return
        networkCallback = null
        val cm = getSystemService(ConnectivityManager::class.java) ?: return
        runCatching { cm.unregisterNetworkCallback(callback) }
    }

    private fun enterForeground(statusText: String): Boolean {
        val notification = buildSyncNotification(statusText)
        return try {
            ServiceCompat.startForeground(
                this,
                NOTIFICATION_ID_SYNC,
                notification,
                ServiceInfo.FOREGROUND_SERVICE_TYPE_CONNECTED_DEVICE,
            )
            isForeground = true
            isRunning = true
            true
        } catch (e: SecurityException) {
            Log.w(TAG, "Cannot start connectedDevice foreground service: ${e.message}")
            false
        } catch (e: IllegalStateException) {
            // Also catches ForegroundServiceStartNotAllowedException (API 31+) safely on API 30.
            Log.w(TAG, "Foreground service start disallowed (${e.javaClass.simpleName}): ${e.message}")
            false
        }
    }

    private fun startConfigWatcher() {
        configWatchJob?.cancel()
        configWatchJob = serviceScope.launch {
            shelfApp.credentialsStore.configFlow.collect { config ->
                if (config == null) {
                    Log.i(TAG, "Shelf credentials cleared; stopping sync service")
                    clearPairingCacheAndClipNotifications()
                    stopCleanly()
                    return@collect
                }

                val shouldWatch = config.watchScreenshots || config.autoUploadScreenshots
                applyScreenshotWatcherState(shouldWatch)
                if (!config.notifyOnSyncedClips) {
                    NotificationManagerCompat.from(this@ShelfSyncService).cancel(NOTIFICATION_ID_SYNCED_CLIP)
                }

                val newStreamKey = StreamKey(
                    pairingId = config.pairingId,
                    baseUrl = config.baseUrl,
                    token = config.token,
                    hasEventsCap = config.hasCapability(CAP_EVENTS_SUBSCRIBE),
                    capabilities = config.capabilities,
                )
                val previousKey = lastStreamKey
                lastStreamKey = newStreamKey

                if (previousKey != null && previousKey != newStreamKey) {
                    parkedForForbiddenKey = null
                    clearPairingCacheAndClipNotifications()
                    restartSseLoop()
                }
            }
        }
    }

    private fun syncScreenshotWatcherFromConfig() {
        serviceScope.launch {
            val config = shelfApp.credentialsStore.current()
            val shouldWatch = config != null && (config.watchScreenshots || config.autoUploadScreenshots)
            applyScreenshotWatcherState(shouldWatch)
        }
    }

    private fun restartSseLoop() {
        sseJob?.cancel()
        sseJob = null
        runCatching { activeEventSource?.cancel() }
        activeEventSource = null
        if (isForeground && !isStopping) {
            ensureSseLoopStarted()
        }
    }

    private fun ensureSseLoopStarted() {
        if (sseJob?.isActive == true || isStopping) return
        sseJob = serviceScope.launch {
            var backoffIdx = 0
            while (isActive && !isStopping) {
                val config = shelfApp.credentialsStore.current()
                if (config == null) {
                    clearPairingCacheAndClipNotifications()
                    stopCleanly()
                    return@launch
                }

                val streamKey = StreamKey(
                    pairingId = config.pairingId,
                    baseUrl = config.baseUrl,
                    token = config.token,
                    hasEventsCap = config.hasCapability(CAP_EVENTS_SUBSCRIBE),
                    capabilities = config.capabilities,
                )

                if (!streamKey.hasEventsCap) {
                    Log.i(TAG, "Token lacks $CAP_EVENTS_SUBSCRIBE capability; parking SSE loop")
                    shelfApp.hostHealthTracker.updateSyncStatus {
                        it.copy(
                            phase = SyncConnectionPhase.NO_EVENTS_CAP,
                            activeBaseUrl = config.baseUrl,
                            lastErrorSummary = "Live updates aren't enabled for this pairing.",
                        )
                    }
                    updateSyncNotification(getString(R.string.personal_sync_no_events_cap))
                    return@launch
                }

                if (parkedForForbiddenKey == streamKey) {
                    Log.i(TAG, "SSE previously denied (403) for current token; staying parked")
                    shelfApp.hostHealthTracker.updateSyncStatus {
                        it.copy(
                            phase = SyncConnectionPhase.FORBIDDEN,
                            activeBaseUrl = config.baseUrl,
                            lastHttpStatus = 403,
                            lastErrorSummary = "Live updates are disabled for this pairing.",
                        )
                    }
                    updateSyncNotification(getString(R.string.personal_sync_forbidden))
                    return@launch
                }

                val attemptStartMs = System.currentTimeMillis()
                val outcomeDeferred = CompletableDeferred<StreamOutcome>()
                val finished = AtomicBoolean(false)
                val sawEvent = AtomicBoolean(false)

                val eventChannel = Channel<SseEvent>(capacity = SSE_EVENT_CHANNEL_CAPACITY)
                val consumerJob = launch {
                    for (event in eventChannel) {
                        handleSseEvent(event)
                    }
                }

                if (backoffIdx == 0) {
                    shelfApp.hostHealthTracker.updateSyncStatus {
                        it.copy(
                            phase = SyncConnectionPhase.CONNECTING,
                            activeBaseUrl = config.baseUrl,
                            retryAtMs = null,
                        )
                    }
                }
                val statusLabel = if (backoffIdx == 0) {
                    getString(R.string.personal_sync_connecting)
                } else {
                    getString(R.string.personal_sync_reconnecting)
                }
                updateSyncNotification(statusLabel)

                val source = try {
                    shelfApp.apiClient.openEventsStream(
                        config = config,
                        lastEventId = config.lastEventSeq.takeIf { it > 0L },
                        onEvent = { event ->
                            if (sawEvent.compareAndSet(false, true)) {
                                shelfApp.hostHealthTracker.recordSuccess(config.baseUrl)
                                shelfApp.hostHealthTracker.updateSyncStatus {
                                    it.copy(
                                        phase = SyncConnectionPhase.CONNECTED,
                                        activeBaseUrl = config.baseUrl,
                                        connectedSinceMs = System.currentTimeMillis(),
                                        lastErrorSummary = null,
                                        lastHttpStatus = 200,
                                        lastErrorDetail = null,
                                        retryAtMs = null,
                                        consecutiveFailures = 0,
                                    )
                                }
                                updateSyncNotification(connectedStatusText(config))
                            }
                            shelfApp.liveEvents.tryEmit(event)
                            val sendResult = eventChannel.trySend(event)
                            if (sendResult.isFailure && !sendResult.isClosed) {
                                Log.w(TAG, "SSE event channel full; reconnecting from last acknowledged seq")
                                if (finished.compareAndSet(false, true)) {
                                    outcomeDeferred.complete(
                                        StreamOutcome.Failed(IOException("SSE event buffer overflow")),
                                    )
                                }
                            }
                        },
                        onRevoked = {
                            if (finished.compareAndSet(false, true)) {
                                outcomeDeferred.complete(StreamOutcome.Revoked)
                            }
                        },
                        onFailure = { err ->
                            if (finished.compareAndSet(false, true)) {
                                outcomeDeferred.complete(StreamOutcome.Failed(err))
                            }
                        },
                        onForbidden = {
                            if (finished.compareAndSet(false, true)) {
                                outcomeDeferred.complete(StreamOutcome.Forbidden(streamKey))
                            }
                        },
                    )
                } catch (e: CancellationException) {
                    eventChannel.close()
                    consumerJob.cancel()
                    throw e
                } catch (e: Throwable) {
                    Log.w(TAG, "Failed to open SSE stream: ${e.message}")
                    if (finished.compareAndSet(false, true)) {
                        outcomeDeferred.complete(StreamOutcome.Failed(e))
                    }
                    null
                }
                activeEventSource = source

                val outcome = try {
                    var result: StreamOutcome? = null
                    var markedHealthy = false
                    while (result == null && isActive && !isStopping) {
                        result = withTimeoutOrNull(HEALTH_CHECK_INTERVAL_MS) {
                            outcomeDeferred.await()
                        }
                        if (result == null && !markedHealthy) {
                            val aliveMs = System.currentTimeMillis() - attemptStartMs
                            if (aliveMs >= HEALTHY_CONNECTION_MS) {
                                markedHealthy = true
                                backoffIdx = 0
                                shelfApp.hostHealthTracker.recordSuccess(config.baseUrl)
                                shelfApp.hostHealthTracker.updateSyncStatus {
                                    it.copy(
                                        phase = SyncConnectionPhase.CONNECTED,
                                        activeBaseUrl = config.baseUrl,
                                        connectedSinceMs = System.currentTimeMillis(),
                                        lastErrorSummary = null,
                                        lastHttpStatus = 200,
                                        lastErrorDetail = null,
                                        retryAtMs = null,
                                        consecutiveFailures = 0,
                                    )
                                }
                                updateSyncNotification(connectedStatusText(config))
                            }
                        }
                    }
                    result ?: StreamOutcome.Stopped
                } finally {
                    runCatching { source?.cancel() }
                    if (activeEventSource === source) {
                        activeEventSource = null
                    }
                    eventChannel.close()
                    consumerJob.cancel()
                }

                when (outcome) {
                    StreamOutcome.Revoked -> {
                        val revokedErr = ShelfApiException(401, "unauthorized", "Pairing token revoked")
                        shelfApp.hostHealthTracker.recordFailure(config.baseUrl, revokedErr)
                        val backup = findHealthyBackupHost(config)
                        if (backup != null) {
                            Log.w(TAG, "Active host token revoked (401); failing over to ${backup.baseUrl}")
                            shelfApp.handleHostFailover(config.baseUrl, backup)
                            backoffIdx = 0
                            continue
                        }
                        Log.w(TAG, "Shelf token revoked (401); stopping sync service")
                        shelfApp.hostHealthTracker.updateSyncStatus {
                            it.copy(
                                phase = SyncConnectionPhase.REVOKED,
                                activeBaseUrl = config.baseUrl,
                                lastHttpStatus = 401,
                                lastErrorSummary = "This phone's pairing is no longer valid. Pair again to reconnect.",
                                lastErrorDetail = "HTTP 401",
                            )
                        }
                        postRevokedNotification()
                        stopCleanly()
                        return@launch
                    }
                    is StreamOutcome.Forbidden -> {
                        val backup = findHealthyBackupHost(config)
                        if (backup != null) {
                            Log.w(TAG, "Active host SSE forbidden (403); failing over to ${backup.baseUrl}")
                            shelfApp.handleHostFailover(config.baseUrl, backup)
                            backoffIdx = 0
                            continue
                        }
                        Log.w(TAG, "Shelf SSE forbidden (403); parking without revoking token")
                        parkedForForbiddenKey = outcome.key
                        shelfApp.hostHealthTracker.updateSyncStatus {
                            it.copy(
                                phase = SyncConnectionPhase.FORBIDDEN,
                                activeBaseUrl = config.baseUrl,
                                lastHttpStatus = 403,
                                lastErrorSummary = "Live updates aren't enabled for this pairing.",
                                lastErrorDetail = "HTTP 403",
                            )
                        }
                        updateSyncNotification(getString(R.string.personal_sync_forbidden))
                        return@launch
                    }
                    StreamOutcome.Stopped -> {
                        return@launch
                    }
                    is StreamOutcome.Failed -> {
                        val hostLabel = friendlyHostDisplay(config.baseUrl).displayName
                        shelfApp.hostHealthTracker.recordFailure(config.baseUrl, outcome.cause, hostLabel)
                        val aliveMs = System.currentTimeMillis() - attemptStartMs
                        if (sawEvent.get() || aliveMs >= HEALTHY_CONNECTION_MS) {
                            backoffIdx = 0
                        }

                        val backup = findHealthyBackupHost(config)
                        if (backup != null) {
                            Log.i(TAG, "Failing over live sync from ${config.baseUrl} to ${backup.baseUrl}")
                            shelfApp.handleHostFailover(config.baseUrl, backup)
                            backoffIdx = 0
                            continue
                        }

                        val delayMs = BACKOFF_STEPS_MS[backoffIdx]
                        backoffIdx = (backoffIdx + 1).coerceAtMost(BACKOFF_STEPS_MS.lastIndex)
                        val httpStatus = HostHealthTracker.extractHttpStatus(outcome.cause)
                        val detail = HostHealthTracker.formatTechnicalDetail(outcome.cause, httpStatus)
                        val friendly = friendlyNetworkError(outcome.cause, hostLabel)
                        val retryAtMs = System.currentTimeMillis() + delayMs

                        shelfApp.hostHealthTracker.updateSyncStatus { cur ->
                            cur.copy(
                                phase = SyncConnectionPhase.RECONNECTING,
                                activeBaseUrl = config.baseUrl,
                                lastErrorSummary = friendly,
                                lastHttpStatus = httpStatus,
                                lastErrorDetail = detail,
                                retryAtMs = retryAtMs,
                                consecutiveFailures = cur.consecutiveFailures + 1,
                            )
                        }
                        Log.w(
                            TAG,
                            "SSE disconnected ($detail); retrying in ${delayMs}ms",
                        )
                        val notifTitle = if (httpStatus != null) {
                            "Shelf reconnecting (HTTP $httpStatus)…"
                        } else {
                            getString(R.string.personal_sync_reconnecting)
                        }
                        val notifSubtitle = "$hostLabel · $detail"
                        updateSyncNotification(notifTitle, notifSubtitle)
                        waitForRetryOrWakeup(delayMs)
                    }
                }
            }
        }
    }

    private suspend fun handleSseEvent(event: SseEvent) {
        if (event.eventType == "reset") {
            val resetSeq = (event.currentSeq ?: 0L).coerceAtLeast(0L)
            Log.i(TAG, "SSE reset received; overwriting lastEventSeq=$resetSeq")
            resetEventSeq(resetSeq)
            return
        }

        val seq = event.seq ?: event.currentSeq
        val config = shelfApp.credentialsStore.current() ?: return

        val processedOk = when (event.eventType) {
            "stored" -> handleStoredEvent(config, event)
            "handoff_offered" -> handleHandoffOfferedEvent(config, event)
            "erased" -> {
                event.itemId?.takeIf { it.isNotBlank() }?.let { erasedId ->
                    shelfApp.pendingClipCache.remove(erasedId)
                }
                true
            }
            "used" -> true
            else -> true
        }

        if (processedOk && seq != null && seq > 0L) {
            advanceEventSeq(seq)
        }
    }

    private suspend fun handleStoredEvent(
        config: ShelfConfig,
        event: SseEvent,
    ): Boolean {
        val itemId = event.itemId?.takeIf { it.isNotBlank() } ?: return true

        // Ignore clips uploaded by this device itself.
        if (!event.actorName.isNullOrBlank() &&
            config.deviceName.isNotBlank() &&
            event.actorName == config.deviceName
        ) {
            return true
        }
        if (!canReadItems(config)) return true
        if (!config.autoApplyDesktopCopies) return true

        val fetchResult = fetchItemOrLog(config, itemId)
        val item = when (fetchResult) {
            is FetchResult.Success -> fetchResult.item
            FetchResult.Gone -> return true
            FetchResult.Failed,
            FetchResult.Unauthorized,
            FetchResult.Forbidden,
            -> return false
        }
        // Never clobber the user's live clipboard with a staged agent offer or reply.
        if (!item.autoCopyEligible || !item.inReplyTo.isNullOrBlank()) {
            Log.i(TAG, "Skipping automatic clipboard write for staged agent offer ${item.id}")
            return true
        }
        val text = item.text ?: return true
        if (text.isEmpty()) return true

        val decision = withContext(Dispatchers.Main.immediate) {
            shelfApp.clipboardBridge.applyFromShelf(item, text)
        }
        val sourceDevice = item.fromDevice?.takeIf { it.isNotBlank() } ?: "Desktop"
        when (decision) {
            ApplyDecision.ApplySilently -> {
                if (config.notifyOnSyncedClips) {
                    postAppliedNotification(
                        sourceDevice = sourceDevice,
                        itemId = item.id,
                        itemKind = item.kind,
                    )
                }
            }
            is ApplyDecision.ConfirmNotification -> {
                if (config.notifyOnSyncedClips) {
                    postConfirmCopyNotification(
                        pairingId = config.pairingId,
                        sourceDevice = sourceDevice,
                        itemId = item.id,
                        itemKind = item.kind,
                        text = text,
                        channelId = ShelfApp.CHANNEL_SYNCED_CLIPS,
                        notificationId = NOTIFICATION_ID_SYNCED_CLIP,
                        quiet = true,
                    )
                }
            }
            ApplyDecision.SkipEcho,
            ApplyDecision.SkipAgentOffer,
            -> Unit
            is ApplyDecision.WriteFailed -> {
                Log.w(TAG, "Automatic clipboard write failed for ${item.id}: ${decision.reason}")
                if (config.notifyOnSyncedClips) {
                    postWriteFailedNotification(
                        title = "${kindNotificationLabel(item.kind)} from $sourceDevice",
                        itemId = item.id,
                        channelId = ShelfApp.CHANNEL_SYNCED_CLIPS,
                        notificationId = NOTIFICATION_ID_SYNCED_CLIP,
                        quiet = true,
                    )
                }
            }
        }
        return true
    }

    private suspend fun handleHandoffOfferedEvent(
        config: ShelfConfig,
        event: SseEvent,
    ): Boolean {
        val itemId = event.itemId?.takeIf { it.isNotBlank() } ?: return true

        // Skip notifications for handoff offers created by this device itself.
        if (config.deviceName.isNotBlank() &&
            (event.source == config.deviceName || event.actorName == config.deviceName)
        ) {
            return true
        }
        if (!config.notifyOnHandoffs) return true

        val fallbackDevice = event.actorName?.takeIf { it.isNotBlank() } ?: "Desktop"
        if (!canReadItems(config)) {
            postOpenAppClipNotification(
                sourceDevice = fallbackDevice,
                itemId = itemId,
                itemKind = "",
            )
            return true
        }

        val fetchResult = fetchItemOrLog(config, itemId)
        val item = when (fetchResult) {
            is FetchResult.Success -> fetchResult.item
            FetchResult.Gone -> {
                postOpenAppClipNotification(
                    sourceDevice = fallbackDevice,
                    itemId = itemId,
                    itemKind = "",
                )
                return true
            }
            FetchResult.Forbidden -> {
                postOpenAppClipNotification(
                    sourceDevice = fallbackDevice,
                    itemId = itemId,
                    itemKind = "",
                )
                return false
            }
            FetchResult.Unauthorized,
            FetchResult.Failed,
            -> return false
        }

        val sourceDevice = event.actorName?.takeIf { it.isNotBlank() }
            ?: item.fromDevice?.takeIf { it.isNotBlank() }
            ?: "Desktop"
        val text = item.text
        if (!text.isNullOrEmpty()) {
            postConfirmCopyNotification(
                pairingId = config.pairingId,
                sourceDevice = sourceDevice,
                itemId = item.id,
                itemKind = item.kind,
                text = text,
            )
        } else {
            postOpenAppClipNotification(
                sourceDevice = sourceDevice,
                itemId = item.id,
                itemKind = item.kind,
            )
        }
        return true
    }

    private suspend fun fetchItemOrLog(config: ShelfConfig, itemId: String): FetchResult =
        shelfApp.apiClient.getItem(config, itemId).fold(
            onSuccess = { FetchResult.Success(it) },
            onFailure = { err ->
                if (err is ShelfApiException) {
                    when {
                        err.isUnauthorized -> {
                            Log.w(TAG, "Item fetch unauthorized (401); stopping sync service")
                            postRevokedNotification()
                            stopCleanly()
                            FetchResult.Unauthorized
                        }
                        err.isForbidden -> {
                            Log.w(TAG, "Item fetch forbidden (403) for $itemId; not revoking token")
                            FetchResult.Forbidden
                        }
                        err.statusCode == 404 || err.statusCode == 410 -> {
                            Log.i(TAG, "Item $itemId no longer exists (${err.statusCode})")
                            FetchResult.Gone
                        }
                        else -> {
                            Log.w(TAG, "Failed to fetch item $itemId (${err.statusCode}): ${err.message}")
                            FetchResult.Failed
                        }
                    }
                } else {
                    Log.w(TAG, "Failed to fetch item $itemId: ${err.message}")
                    FetchResult.Failed
                }
            },
        )

    private suspend fun advanceEventSeq(seq: Long) {
        shelfApp.credentialsStore.update { current ->
            if (seq > current.lastEventSeq) current.copy(lastEventSeq = seq) else current
        }
    }

    private suspend fun resetEventSeq(newSeq: Long) {
        shelfApp.credentialsStore.update { current ->
            current.copy(lastEventSeq = newSeq.coerceAtLeast(0L))
        }
    }

    private fun canReadItems(config: ShelfConfig): Boolean =
        config.hasCapability("now:read") || config.hasCapability("search:read")

    private fun applyScreenshotWatcherState(enabled: Boolean) {
        val watcher = screenshotWatcher ?: return
        if (enabled && ScreenshotWatcher.hasMediaPermission(this)) {
            watcher.start()
        } else {
            watcher.stop()
        }
    }

    private fun clearPairingCacheAndClipNotifications() {
        shelfApp.pendingClipCache.evictAll()
        val manager = getSystemService(NotificationManager::class.java) ?: return
        runCatching {
            manager.cancel(NOTIFICATION_ID_SYNCED_CLIP)
            for (active in manager.activeNotifications) {
                val id = active.id
                if (id == NOTIFICATION_ID_SYNCED_CLIP || id in CLIP_NOTIFICATION_BASE_ID..CLIP_NOTIFICATION_MAX_ID) {
                    manager.cancel(id)
                }
            }
        }
    }

    private fun stopCleanly() {
        isStopping = true
        isRunning = false
        runCatching { activeEventSource?.cancel() }
        activeEventSource = null
        screenshotWatcher?.stop()
        sseJob?.cancel()
        configWatchJob?.cancel()
        if (isForeground) {
            isForeground = false
            ServiceCompat.stopForeground(this, ServiceCompat.STOP_FOREGROUND_REMOVE)
        }
        stopSelf()
    }

    private fun connectedStatusText(config: ShelfConfig): String {
        val host = runCatching {
            URI(config.baseUrl).host?.takeIf { it.isNotBlank() }
        }.getOrNull()
        return if (host != null) {
            getString(R.string.personal_sync_connected_host, host)
        } else {
            getString(R.string.personal_sync_connected)
        }
    }

    private suspend fun findHealthyBackupHost(config: ShelfConfig): ShelfHostEndpoint? {
        if (config.backupHosts.isEmpty()) return null
        for (backup in config.backupHosts) {
            if (!backup.hasCapability(CAP_EVENTS_SUBSCRIBE)) continue
            val probe = shelfApp.apiClient.getMe(backup.baseUrl, backup.token)
            val me = probe.getOrNull() ?: continue
            if (me.capabilities.contains(CAP_EVENTS_SUBSCRIBE)) {
                return backup.copy(
                    deviceName = me.device.ifBlank { backup.deviceName },
                    capabilities = me.capabilities,
                    maxAgeSecs = me.maxAgeSecs,
                )
            }
        }
        return null
    }

    private suspend fun waitForRetryOrWakeup(delayMs: Long) {
        while (reconnectWakeup.tryReceive().isSuccess) {
            // Drain stale wakeups before waiting.
        }
        withTimeoutOrNull(delayMs) {
            reconnectWakeup.receive()
        }
    }

    private fun buildSyncNotification(statusText: String, subText: String? = null): Notification {
        val publicNotification = NotificationCompat.Builder(this, ShelfApp.CHANNEL_SYNC)
            .setSmallIcon(R.drawable.ic_notification_shelf)
            .setColor(ShelfPalette.light.primary)
            .setContentTitle(getString(R.string.personal_clip_public_title))
            .setContentText(getString(R.string.personal_sync_public_text))
            .setPriority(NotificationCompat.PRIORITY_LOW)
            .setOngoing(true)
            .setSilent(true)
            .build()

        val builder = NotificationCompat.Builder(this, ShelfApp.CHANNEL_SYNC)
            .setSmallIcon(R.drawable.ic_notification_shelf)
            .setColor(ShelfPalette.light.primary)
            .setContentTitle(statusText)
            .setPriority(NotificationCompat.PRIORITY_LOW)
            .setCategory(NotificationCompat.CATEGORY_SERVICE)
            .setOngoing(true)
            .setOnlyAlertOnce(true)
            .setSilent(true)
            .setVisibility(NotificationCompat.VISIBILITY_PRIVATE)
            .setPublicVersion(publicNotification)
        if (!subText.isNullOrBlank()) {
            builder.setContentText(subText)
        }

        launchAppPendingIntent()?.let { builder.setContentIntent(it) }
        return builder.build()
    }

    private fun updateSyncNotification(statusText: String, subText: String? = null) {
        if (!isForeground || !isRunning || isStopping) return
        val manager = getSystemService(NotificationManager::class.java) ?: return
        try {
            manager.notify(NOTIFICATION_ID_SYNC, buildSyncNotification(statusText, subText))
        } catch (e: SecurityException) {
            Log.w(TAG, "Unable to update sync notification: ${e.message}")
        }
    }

    private fun postAppliedNotification(
        sourceDevice: String,
        itemId: String,
        itemKind: String,
    ) {
        if (!hasNotificationPermission()) return
        val notificationId = NOTIFICATION_ID_SYNCED_CLIP
        val canUndo = shelfApp.clipboardBridge.guard.canOfferUndo()

        val contentText = if (canUndo) {
            "Tap Undo to restore your previous clipboard."
        } else {
            getString(R.string.personal_clip_applied_body)
        }

        val builder = NotificationCompat.Builder(this, ShelfApp.CHANNEL_SYNCED_CLIPS)
            .setSmallIcon(R.drawable.ic_notification_shelf)
            .setColor(ShelfPalette.light.primary)
            .setContentTitle("${kindNotificationLabel(itemKind)} copied from $sourceDevice")
            .setContentText(contentText)
            .setPriority(NotificationCompat.PRIORITY_LOW)
            .setOnlyAlertOnce(true)
            .setSilent(true)
            .setAutoCancel(true)
            .setVisibility(NotificationCompat.VISIBILITY_PRIVATE)
            .setPublicVersion(buildSyncedClipPublicNotification())

        if (canUndo) {
            val undoIntent = Intent(ClipboardNotificationReceiver.ACTION_UNDO_CLIP)
                .setPackage(packageName)
                .putExtra(ClipboardNotificationReceiver.EXTRA_NOTIFICATION_ID, notificationId)
            val undoPending = PendingIntent.getBroadcast(
                this,
                requestCode(notificationId, RC_OFFSET_UNDO),
                undoIntent,
                PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
            )
            builder.addAction(
                0,
                getString(R.string.personal_action_undo),
                undoPending,
            )
        }

        openItemPendingIntent(itemId, notificationId)?.let { builder.setContentIntent(it) }
        postNotificationSafely(notificationId, builder.build())
    }

    private fun postConfirmCopyNotification(
        pairingId: String,
        sourceDevice: String,
        itemId: String,
        itemKind: String,
        text: String,
        channelId: String = ShelfApp.CHANNEL_HANDOFF,
        notificationId: Int = nextClipNotificationId(),
        quiet: Boolean = false,
    ) {
        if (!hasNotificationPermission()) return
        // Never place clip plaintext in PendingIntent extras; pass only itemId, pairingId + notificationId.
        shelfApp.pendingClipCache.put(itemId, PendingClipEntry(pairingId = pairingId, text = text))

        val applyIntent = Intent(ClipboardNotificationReceiver.ACTION_APPLY_CLIP)
            .setPackage(packageName)
            .putExtra(ClipboardNotificationReceiver.EXTRA_ITEM_ID, itemId)
            .putExtra(ClipboardNotificationReceiver.EXTRA_PAIRING_ID, pairingId)
            .putExtra(ClipboardNotificationReceiver.EXTRA_NOTIFICATION_ID, notificationId)
        val applyPending = PendingIntent.getBroadcast(
            this,
            requestCode(notificationId, RC_OFFSET_APPLY),
            applyIntent,
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )

        val openPending = openItemPendingIntent(itemId, notificationId)

        val builder = NotificationCompat.Builder(this, channelId)
            .setSmallIcon(R.drawable.ic_notification_shelf)
            .setColor(ShelfPalette.light.primary)
            .setContentTitle("${kindNotificationLabel(itemKind)} from $sourceDevice")
            .setContentText("Ready to copy")
            .setPriority(if (quiet) NotificationCompat.PRIORITY_LOW else NotificationCompat.PRIORITY_HIGH)
            .setOnlyAlertOnce(quiet)
            .setSilent(quiet)
            .setAutoCancel(true)
            .setVisibility(NotificationCompat.VISIBILITY_PRIVATE)
            .setPublicVersion(
                if (channelId == ShelfApp.CHANNEL_SYNCED_CLIPS) {
                    buildSyncedClipPublicNotification()
                } else {
                    buildClipPublicNotification()
                },
            )
            .addAction(
                0,
                getString(R.string.personal_action_copy),
                applyPending,
            )

        if (openPending != null) {
            builder.addAction(
                0,
                getString(R.string.personal_action_open),
                openPending,
            )
            builder.setContentIntent(openPending)
        }
        postNotificationSafely(notificationId, builder.build())
    }

    private fun postWriteFailedNotification(
        title: String,
        itemId: String,
        channelId: String = ShelfApp.CHANNEL_HANDOFF,
        notificationId: Int = nextClipNotificationId(),
        quiet: Boolean = false,
    ) {
        if (!hasNotificationPermission()) return
        val openPending = openItemPendingIntent(itemId, notificationId)

        val builder = NotificationCompat.Builder(this, channelId)
            .setSmallIcon(R.drawable.ic_notification_shelf)
            .setColor(ShelfPalette.light.primary)
            .setContentTitle(title)
            .setContentText(getString(R.string.personal_clip_write_failed_body))
            .setPriority(if (quiet) NotificationCompat.PRIORITY_LOW else NotificationCompat.PRIORITY_DEFAULT)
            .setOnlyAlertOnce(quiet)
            .setSilent(quiet)
            .setAutoCancel(true)
            .setVisibility(NotificationCompat.VISIBILITY_PRIVATE)
            .setPublicVersion(
                if (channelId == ShelfApp.CHANNEL_SYNCED_CLIPS) {
                    buildSyncedClipPublicNotification()
                } else {
                    buildClipPublicNotification()
                },
            )

        if (openPending != null) {
            builder.addAction(
                0,
                getString(R.string.personal_action_open),
                openPending,
            )
            builder.setContentIntent(openPending)
        }
        postNotificationSafely(notificationId, builder.build())
    }

    private fun postOpenAppClipNotification(
        sourceDevice: String,
        itemId: String,
        itemKind: String,
    ) {
        if (!hasNotificationPermission()) return
        val notificationId = nextClipNotificationId()
        val openPending = openItemPendingIntent(itemId, notificationId)

        val builder = NotificationCompat.Builder(this, ShelfApp.CHANNEL_HANDOFF)
            .setSmallIcon(R.drawable.ic_notification_shelf)
            .setColor(ShelfPalette.light.primary)
            .setContentTitle("${kindNotificationLabel(itemKind)} from $sourceDevice")
            .setContentText("Open Shelf to view")
            .setPriority(NotificationCompat.PRIORITY_HIGH)
            .setAutoCancel(true)
            .setVisibility(NotificationCompat.VISIBILITY_PRIVATE)
            .setPublicVersion(buildClipPublicNotification())

        if (openPending != null) {
            builder.addAction(
                0,
                getString(R.string.personal_action_open),
                openPending,
            )
            builder.setContentIntent(openPending)
        }
        postNotificationSafely(notificationId, builder.build())
    }

    private fun postRevokedNotification() {
        if (!hasNotificationPermission()) return
        val builder = NotificationCompat.Builder(this, ShelfApp.CHANNEL_HANDOFF)
            .setSmallIcon(android.R.drawable.stat_notify_error)
            .setColor(ShelfPalette.light.error)
            .setContentTitle(getString(R.string.personal_sync_revoked_title))
            .setContentText(getString(R.string.personal_sync_revoked_body))
            .setPriority(NotificationCompat.PRIORITY_DEFAULT)
            .setAutoCancel(true)
            .setVisibility(NotificationCompat.VISIBILITY_PRIVATE)
            .setPublicVersion(buildClipPublicNotification())
        launchAppPendingIntent()?.let { builder.setContentIntent(it) }
        postNotificationSafely(NOTIFICATION_ID_REVOKED, builder.build())
    }

    private fun buildClipPublicNotification(): Notification =
        NotificationCompat.Builder(this, ShelfApp.CHANNEL_HANDOFF)
            .setSmallIcon(R.drawable.ic_notification_shelf)
            .setColor(ShelfPalette.light.primary)
            .setContentTitle(getString(R.string.personal_clip_public_title))
            .setContentText(getString(R.string.personal_clip_public_body))
            .build()

    private fun buildSyncedClipPublicNotification(): Notification =
        NotificationCompat.Builder(this, ShelfApp.CHANNEL_SYNCED_CLIPS)
            .setSmallIcon(R.drawable.ic_notification_shelf)
            .setColor(ShelfPalette.light.primary)
            .setContentTitle(getString(R.string.personal_clip_public_title))
            .setContentText(getString(R.string.personal_clip_public_body))
            .build()

    private fun openItemPendingIntent(itemId: String, notificationId: Int): PendingIntent? {
        val launchIntent = packageManager.getLaunchIntentForPackage(packageName) ?: return null
        launchIntent.addFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_CLEAR_TOP)
        // Reference-only deep link: never pass clip plaintext in Intent extras.
        launchIntent.putExtra(EXTRA_OPEN_ITEM_ID, itemId)
        return PendingIntent.getActivity(
            this,
            requestCode(notificationId, RC_OFFSET_OPEN),
            launchIntent,
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )
    }

    private fun launchAppPendingIntent(): PendingIntent? {
        val launchIntent = packageManager.getLaunchIntentForPackage(packageName) ?: return null
        launchIntent.addFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_CLEAR_TOP)
        return PendingIntent.getActivity(
            this,
            RC_OPEN_APP,
            launchIntent,
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )
    }

    private fun hasNotificationPermission(): Boolean {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.TIRAMISU) return true
        return ContextCompat.checkSelfPermission(
            this,
            Manifest.permission.POST_NOTIFICATIONS,
        ) == PackageManager.PERMISSION_GRANTED
    }

    private fun postNotificationSafely(id: Int, notification: Notification) {
        try {
            NotificationManagerCompat.from(this).notify(id, notification)
        } catch (e: SecurityException) {
            Log.w(TAG, "Notification permission denied for id=$id: ${e.message}")
        }
    }

    private fun nextClipNotificationId(): Int {
        val next = notificationIdSeq.getAndIncrement()
        return if (next >= CLIP_NOTIFICATION_MAX_ID) {
            notificationIdSeq.set(CLIP_NOTIFICATION_BASE_ID)
            CLIP_NOTIFICATION_BASE_ID
        } else {
            next
        }
    }

    private fun requestCode(notificationId: Int, offset: Int): Int =
        notificationId * 10 + offset

    private data class StreamKey(
        val pairingId: String,
        val baseUrl: String,
        val token: String,
        val hasEventsCap: Boolean,
        val capabilities: Set<String>,
    )

    private sealed interface StreamOutcome {
        data object Revoked : StreamOutcome
        data class Forbidden(val key: StreamKey) : StreamOutcome
        data object Stopped : StreamOutcome
        data class Failed(val cause: Throwable?) : StreamOutcome
    }

    private sealed interface FetchResult {
        data class Success(val item: InboxItem) : FetchResult
        data object Gone : FetchResult
        data object Unauthorized : FetchResult
        data object Forbidden : FetchResult
        data object Failed : FetchResult
    }

    companion object {
        private const val TAG = "ShelfSyncService"
        private const val CAP_EVENTS_SUBSCRIBE = "events:subscribe"

        const val ACTION_START = "dev.fairlycertain.shelf.personal.action.START_SYNC"
        const val ACTION_STOP = "dev.fairlycertain.shelf.personal.action.STOP_SYNC"
        const val ACTION_SYNC_SCREENSHOT_WATCHER =
            "dev.fairlycertain.shelf.personal.action.SYNC_SCREENSHOT_WATCHER"
        const val ACTION_RECONNECT_NOW =
            "dev.fairlycertain.shelf.personal.action.RECONNECT_NOW"
        const val EXTRA_ENABLED = "enabled"
        const val EXTRA_OPEN_ITEM_ID = "dev.fairlycertain.shelf.extra.OPEN_ITEM_ID"

        private const val NOTIFICATION_ID_SYNC = 1001
        private const val NOTIFICATION_ID_REVOKED = 1002
        private const val NOTIFICATION_ID_SYNCED_CLIP = 1003
        private const val CLIP_NOTIFICATION_BASE_ID = 2000
        private const val CLIP_NOTIFICATION_MAX_ID = 2999
        private const val RC_OPEN_APP = 100
        private const val RC_OFFSET_APPLY = 1
        private const val RC_OFFSET_UNDO = 2
        private const val RC_OFFSET_OPEN = 3

        private const val SSE_EVENT_CHANNEL_CAPACITY = 128
        private const val HEALTH_CHECK_INTERVAL_MS = 5_000L
        private const val HEALTHY_CONNECTION_MS = 10_000L
        private val BACKOFF_STEPS_MS = longArrayOf(2_000L, 5_000L, 15_000L, 30_000L)

        @Volatile
        var isRunning: Boolean = false
            private set
    }
}
