package dev.fairlycertain.shelf.ui

import android.Manifest
import android.app.Activity
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.graphics.BitmapFactory
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.provider.Settings
import android.util.LruCache
import android.widget.Toast
import androidx.activity.ComponentActivity
import androidx.activity.compose.BackHandler
import androidx.activity.compose.PredictiveBackHandler
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.animation.AnimatedContent
import androidx.compose.animation.core.tween
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.animation.slideInHorizontally
import androidx.compose.animation.slideOutHorizontally
import androidx.compose.animation.togetherWith
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.SnackbarDuration
import androidx.compose.material3.SnackbarHostState
import androidx.compose.material3.SnackbarResult
import androidx.compose.material3.Surface
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableLongStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.ImageBitmap
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalResources
import androidx.core.content.ContextCompat
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.lifecycle.repeatOnLifecycle
import dev.fairlycertain.shelf.BuildConfig
import dev.fairlycertain.shelf.CachedFeedSnapshot
import dev.fairlycertain.shelf.R
import dev.fairlycertain.shelf.ShelfApp
import dev.fairlycertain.shelf.data.ApplyDecision
import dev.fairlycertain.shelf.data.ClipUploadWorker
import dev.fairlycertain.shelf.data.HostHealthTracker
import dev.fairlycertain.shelf.data.HostStatus
import dev.fairlycertain.shelf.data.InboxItem
import dev.fairlycertain.shelf.data.ShelfApiException
import dev.fairlycertain.shelf.data.ShelfConfig
import dev.fairlycertain.shelf.data.ShelfEventStream
import dev.fairlycertain.shelf.data.ShelfHostEndpoint
import dev.fairlycertain.shelf.data.SseEvent
import dev.fairlycertain.shelf.data.SyncConnectionPhase
import dev.fairlycertain.shelf.personal.PersonalFlavourEntry
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.map
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import java.net.URI
import java.util.Locale
import java.util.UUID
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicLong

class MainActivity : ComponentActivity() {
    private var pendingConfirmationUri by mutableStateOf<String?>(null)
    private var pendingOpenItemId by mutableStateOf<String?>(null)
    private var launchIntentConsumed = false

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        enableEdgeToEdge()
        if (savedInstanceState != null) {
            pendingConfirmationUri = savedInstanceState.getString(KEY_PENDING_URI)
            pendingOpenItemId = savedInstanceState.getString(KEY_PENDING_OPEN_ITEM_ID)
            launchIntentConsumed = savedInstanceState.getBoolean(KEY_LAUNCH_CONSUMED, false)
        }
        if (savedInstanceState == null || !launchIntentConsumed) {
            captureDeepLink(intent)
        }

        val app = applicationContext as ShelfApp
        setContent {
            ShelfTheme {
                Surface(
                    modifier = Modifier.fillMaxSize(),
                    color = MaterialTheme.colorScheme.background,
                ) {
                    ShelfRoot(
                        app = app,
                        pendingConfirmationUri = pendingConfirmationUri,
                        onPendingConfirmationCleared = { pendingConfirmationUri = null },
                        pendingOpenItemId = pendingOpenItemId,
                        onPendingOpenItemIdConsumed = { pendingOpenItemId = null },
                        onOpenQrScanner = { launcher ->
                            launcher.launch(Intent(this, QrScannerActivity::class.java))
                        },
                        onOpenSnapCamera = {
                            startActivity(Intent(this, SnapCameraActivity::class.java))
                        },
                    )
                }
            }
        }
    }

    override fun onSaveInstanceState(outState: Bundle) {
        super.onSaveInstanceState(outState)
        outState.putString(KEY_PENDING_URI, pendingConfirmationUri)
        outState.putString(KEY_PENDING_OPEN_ITEM_ID, pendingOpenItemId)
        outState.putBoolean(KEY_LAUNCH_CONSUMED, launchIntentConsumed)
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        setIntent(intent)
        captureDeepLink(intent)
    }

    private fun captureDeepLink(intent: Intent?) {
        val openItemId = intent?.getStringExtra(EXTRA_OPEN_ITEM_ID)?.takeIf { it.isNotBlank() }
        if (openItemId != null) {
            launchIntentConsumed = true
            pendingOpenItemId = openItemId
            intent.removeExtra(EXTRA_OPEN_ITEM_ID)
        }
        val data = intent?.dataString ?: return
        if (data.isNotBlank()) {
            launchIntentConsumed = true
            pendingConfirmationUri = data
        }
    }

    companion object {
        const val EXTRA_OPEN_ITEM_ID = "dev.fairlycertain.shelf.extra.OPEN_ITEM_ID"
        private const val KEY_PENDING_URI = "pending_confirmation_uri"
        private const val KEY_PENDING_OPEN_ITEM_ID = "pending_open_item_id"
        private const val KEY_LAUNCH_CONSUMED = "launch_intent_consumed"
    }
}

internal sealed interface ConfigLoadState {
    data object Loading : ConfigLoadState
    data class Loaded(val config: ShelfConfig?) : ConfigLoadState
}

@Composable
private fun ShelfRoot(
    app: ShelfApp,
    pendingConfirmationUri: String?,
    onPendingConfirmationCleared: () -> Unit,
    pendingOpenItemId: String?,
    onPendingOpenItemIdConsumed: () -> Unit,
    onOpenQrScanner: (androidx.activity.result.ActivityResultLauncher<Intent>) -> Unit,
    onOpenSnapCamera: () -> Unit,
) {
    val context = LocalContext.current
    val scope = rememberCoroutineScope()
    val configState by remember(app) {
        app.credentialsStore.configFlow.map<ShelfConfig?, ConfigLoadState> { ConfigLoadState.Loaded(it) }
    }.collectAsState(initial = ConfigLoadState.Loading)

    var pairingInput by rememberSaveable { mutableStateOf("") }
    var pairingError by rememberSaveable { mutableStateOf<String?>(null) }
    var showManualPairingInput by rememberSaveable { mutableStateOf(false) }
    var showReconnectManualDialog by rememberSaveable { mutableStateOf(false) }
    var pairingAddAsBackup by rememberSaveable { mutableStateOf(false) }
    var pairingBusy by remember { mutableStateOf(false) }
    val latestConfigState by rememberUpdatedState(configState)

    suspend fun connectWithRawInput(
        raw: String,
        showToastOnErrorWhenPaired: Boolean = false,
        addAsBackup: Boolean = pairingAddAsBackup,
    ) {
        pairingError = null
        val parsed = PairingDeepLink.resolvePairingInput(
            raw = raw,
            allowLoopbackHttp = BuildConfig.ALLOW_LOOPBACK_HTTP,
        ).getOrElse { err ->
            val msg = err.message ?: "That doesn't look like a valid Shelf pairing link."
            pairingError = msg
            showManualPairingInput = true
            if (showToastOnErrorWhenPaired) {
                Toast.makeText(context, msg, Toast.LENGTH_SHORT).show()
            }
            return
        }

        val hostLabel = runCatching { URI(parsed.baseUrl).host }.getOrNull() ?: parsed.baseUrl
        pairingBusy = true
        val meResult = try {
            app.apiClient.getMe(parsed.baseUrl, parsed.token)
        } finally {
            pairingBusy = false
        }

        meResult.fold(
            onSuccess = { me ->
                val previousConfig = app.credentialsStore.current()
                val newEndpoint = ShelfHostEndpoint(
                    baseUrl = parsed.baseUrl,
                    token = parsed.token,
                    deviceName = me.device,
                    capabilities = me.capabilities,
                    maxAgeSecs = me.maxAgeSecs,
                    lastEventSeq = 0L,
                    pairingId = UUID.randomUUID().toString(),
                )
                val saved = if (previousConfig != null) {
                    val alreadyHasHost = previousConfig.allHosts().any {
                        HostHealthTracker.normalizeHostUrl(it.baseUrl) ==
                            HostHealthTracker.normalizeHostUrl(parsed.baseUrl)
                    }
                    if (addAsBackup && !alreadyHasHost) {
                        previousConfig.withEndpoint(newEndpoint, makeActive = false)
                    } else {
                        previousConfig.withEndpoint(newEndpoint, makeActive = true)
                    }
                } else {
                    ShelfConfig(
                        baseUrl = newEndpoint.baseUrl,
                        token = newEndpoint.token,
                        deviceName = newEndpoint.deviceName,
                        capabilities = newEndpoint.capabilities,
                        maxAgeSecs = newEndpoint.maxAgeSecs,
                        autoApplyDesktopCopies = true,
                        watchScreenshots = false,
                        autoUploadScreenshots = false,
                        handoffTargetDevice = "MacBook",
                        backgroundSyncEnabled = true,
                        notifyOnSyncedClips = false,
                        notifyOnHandoffs = true,
                        lastEventSeq = 0L,
                        pairingId = newEndpoint.pairingId,
                    )
                }
                app.credentialsStore.save(saved)
                pairingInput = ""
                pairingError = null
                pairingAddAsBackup = false
                showManualPairingInput = false
                showReconnectManualDialog = false
                DirectShareShortcuts.publish(context, saved.handoffTargetDevice)
                if (BuildConfig.IS_PERSONAL_FLAVOUR && PersonalFlavourEntry.isPersonalBuild && saved.backgroundSyncEnabled) {
                    PersonalFlavourEntry.startSyncService(context)
                }
                if (previousConfig != null) {
                    val label = friendlyHostDisplay(parsed.baseUrl).displayName
                    val notice = if (addAsBackup) "Added backup computer: $label" else "Connected to $label"
                    Toast.makeText(context, notice, Toast.LENGTH_SHORT).show()
                }
            },
            onFailure = { err ->
                val msg = friendlyNetworkError(err, hostLabel)
                pairingError = msg
                showManualPairingInput = true
                if (showToastOnErrorWhenPaired) {
                    Toast.makeText(context, msg, Toast.LENGTH_SHORT).show()
                }
            },
        )
    }

    val qrLauncher = rememberLauncherForActivityResult(
        contract = ActivityResultContracts.StartActivityForResult(),
    ) { result ->
        val pasteRequested = result.data?.getBooleanExtra(QrScannerActivity.EXTRA_PASTE_REQUESTED, false) == true
        if (pasteRequested) {
            val hasExisting = (latestConfigState as? ConfigLoadState.Loaded)?.config != null
            if (hasExisting) {
                pairingError = null
                showReconnectManualDialog = true
            } else {
                showManualPairingInput = true
            }
            return@rememberLauncherForActivityResult
        }
        if (result.resultCode == Activity.RESULT_OK) {
            val scanned = result.data?.getStringExtra(QrScannerActivity.EXTRA_SCANNED_URI)
            if (!scanned.isNullOrBlank()) {
                pairingInput = scanned
                scope.launch { connectWithRawInput(scanned, showToastOnErrorWhenPaired = true) }
            }
        }
    }

    when (val state = configState) {
        ConfigLoadState.Loading -> {
            Box(
                modifier = Modifier.fillMaxSize(),
                contentAlignment = Alignment.Center,
            ) {
                CircularProgressIndicator(color = MaterialTheme.colorScheme.primary)
            }
        }

        is ConfigLoadState.Loaded -> {
            val config = state.config
            if (config == null) {
                OnboardingScreen(
                    pairingInput = pairingInput,
                    onPairingInputChange = { pairingInput = it },
                    errorMessage = pairingError,
                    isConnecting = pairingBusy,
                    showManualInput = showManualPairingInput,
                    onShowManualInputChange = { showManualPairingInput = it },
                    onSetError = { pairingError = it },
                    onScanQr = { onOpenQrScanner(qrLauncher) },
                    onConnect = { raw -> scope.launch { connectWithRawInput(raw) } },
                )
            } else {
                ConnectedShelfScreen(
                    app = app,
                    config = config,
                    pendingOpenItemId = pendingOpenItemId,
                    onPendingOpenItemIdConsumed = onPendingOpenItemIdConsumed,
                    onOpenSnapCamera = onOpenSnapCamera,
                    onPairAgain = {
                        pairingAddAsBackup = false
                        onOpenQrScanner(qrLauncher)
                    },
                    onAddBackupHost = {
                        pairingAddAsBackup = true
                        onOpenQrScanner(qrLauncher)
                    },
                    onDisconnect = {
                        scope.launch {
                            if (BuildConfig.IS_PERSONAL_FLAVOUR && PersonalFlavourEntry.isPersonalBuild) {
                                PersonalFlavourEntry.stopSyncService(context)
                                PersonalFlavourEntry.syncScreenshotWatcher(context, false)
                            }
                            ClipUploadWorker.cancelAllUploads(context)
                            app.pendingClipCache.evictAll()
                            app.cachedFeed.value = CachedFeedSnapshot()
                            app.hostHealthTracker.clearAll()
                            ClipboardFileShare.clearClipboardImageCache(context)
                            DirectShareShortcuts.clear(context)
                            app.credentialsStore.clear()
                        }
                    },
                )
            }

            if (config != null && showReconnectManualDialog) {
                ManualPairingDialog(
                    pairingInput = pairingInput,
                    onPairingInputChange = {
                        pairingInput = it
                        pairingError = null
                    },
                    errorMessage = pairingError,
                    isConnecting = pairingBusy,
                    onConnect = {
                        if (pairingInput.isBlank()) {
                            pairingError = "Paste or type a pairing link first."
                        } else {
                            scope.launch { connectWithRawInput(pairingInput) }
                        }
                    },
                    onDismiss = {
                        if (!pairingBusy) {
                            pairingError = null
                            pairingAddAsBackup = false
                            showReconnectManualDialog = false
                        }
                    },
                )
            }

            if (pendingConfirmationUri != null) {
                val parsedResult = remember(pendingConfirmationUri) {
                    PairingDeepLink.resolvePairingInput(
                        raw = pendingConfirmationUri,
                        allowLoopbackHttp = BuildConfig.ALLOW_LOOPBACK_HTTP,
                    )
                }
                parsedResult.fold(
                    onSuccess = { parsed ->
                        val host = remember(parsed.baseUrl) {
                            runCatching { URI(parsed.baseUrl).host }.getOrNull() ?: parsed.baseUrl
                        }
                        PairingConfirmDialog(
                            host = host,
                            baseUrl = parsed.baseUrl,
                            existingDeviceName = config?.deviceName,
                            isBusy = pairingBusy,
                            onConfirm = {
                                val raw = pendingConfirmationUri
                                onPendingConfirmationCleared()
                                scope.launch {
                                    connectWithRawInput(
                                        raw = raw,
                                        showToastOnErrorWhenPaired = config != null,
                                    )
                                }
                            },
                            onDismiss = onPendingConfirmationCleared,
                        )
                    },
                    onFailure = { err ->
                        PairingInvalidLinkDialog(
                            message = err.message ?: "That doesn't look like a valid Shelf pairing link.",
                            onDismiss = onPendingConfirmationCleared,
                        )
                    },
                )
            }
        }
    }
}

@Composable
private fun ConnectedShelfScreen(
    app: ShelfApp,
    config: ShelfConfig,
    pendingOpenItemId: String?,
    onPendingOpenItemIdConsumed: () -> Unit,
    onOpenSnapCamera: () -> Unit,
    onPairAgain: () -> Unit,
    onAddBackupHost: () -> Unit,
    onDisconnect: () -> Unit,
) {
    val context = LocalContext.current
    val resources = LocalResources.current
    val lifecycleOwner = LocalLifecycleOwner.current
    val scope = rememberCoroutineScope()
    val snackbarHostState = remember { SnackbarHostState() }
    val isPersonal = BuildConfig.IS_PERSONAL_FLAVOUR && PersonalFlavourEntry.isPersonalBuild
    val latestAutoApply by rememberUpdatedState(config.autoApplyDesktopCopies)
    val hostLabel = remember(config.baseUrl) {
        val display = friendlyHostDisplay(config.baseUrl).displayName
        if (display == "Your computer") "your computer" else display
    }
    val hostHealth by app.hostHealthTracker.hostHealth.collectAsState()
    val serviceSyncStatus by app.hostHealthTracker.syncStatus.collectAsState()
    val initialCached = remember { app.cachedFeed.value }

    // Memory-bounded decoded ImageBitmap thumbnail cache capped at 16 MiB (entries sized in KiB).
    val thumbCache = remember {
        object : LruCache<String, ImageBitmap>(THUMB_CACHE_MAX_KIB) {
            override fun sizeOf(key: String, value: ImageBitmap): Int =
                maxOf(1, (value.width * value.height * 4) / 1024)
        }
    }
    var nowItem by remember { mutableStateOf(initialCached.nowItem) }
    var nowLoading by remember { mutableStateOf(false) }

    var searchQuery by rememberSaveable { mutableStateOf("") }
    var exactWordsOnly by rememberSaveable { mutableStateOf(false) }
    var selectedFilterName by rememberSaveable { mutableStateOf(FeedFilter.ALL.name) }
    val selectedFilter = remember(selectedFilterName) {
        FeedFilter.entries.firstOrNull { it.name == selectedFilterName } ?: FeedFilter.ALL
    }
    var searchItems by remember { mutableStateOf(initialCached.searchItems) }
    var loadedQuery by remember { mutableStateOf("") }
    var searchHasMore by remember { mutableStateOf(false) }
    var searchCursor by remember { mutableStateOf<String?>(null) }
    var searchLoading by remember { mutableStateOf(false) }
    var isRefreshing by remember { mutableStateOf(false) }
    var searchError by remember { mutableStateOf<String?>(null) }
    var paginationError by remember { mutableStateOf<String?>(null) }
    var meaningNote by remember { mutableStateOf<String?>(null) }
    val searchGeneration = remember { AtomicLong(0L) }
    val erasedIds = remember { LinkedHashSet<String>() }
    val stoppedSinceLastStart = remember { AtomicBoolean(false) }
    var lastRefreshSuccessMs by remember { mutableLongStateOf(initialCached.updatedAtMs) }
    var refreshFailed by remember { mutableStateOf(false) }
    var lastRefreshError by remember { mutableStateOf<String?>(null) }
    var lastRefreshDetail by remember { mutableStateOf<String?>(null) }
    var isTestingConnection by remember { mutableStateOf(false) }

    var syncStatus by remember { mutableStateOf("Connecting…") }
    var tokenRevoked by remember { mutableStateOf(false) }
    var liveEventsForbidden by remember { mutableStateOf(false) }
    var personalSyncRunning by remember {
        mutableStateOf(if (isPersonal) PersonalFlavourEntry.isSyncServiceRunning(context) else false)
    }
    var canUndo by remember { mutableStateOf(app.clipboardBridge.guard.canOfferUndo()) }
    var refreshTrigger by remember { mutableIntStateOf(0) }

    var mediaAccessStatus by remember { mutableStateOf(readMediaAccessStatus(context)) }
    var notificationsGranted by remember { mutableStateOf(areNotificationsGranted(context)) }
    var imeEnabled by remember {
        mutableStateOf(if (isPersonal) PersonalFlavourEntry.isImeEnabled(context) else false)
    }
    var pendingScreenshotEnableMode by rememberSaveable { mutableStateOf<String?>(null) }

    var selectedItemId by rememberSaveable { mutableStateOf<String?>(null) }
    var detailItem by remember { mutableStateOf<InboxItem?>(null) }
    var detailLoading by remember { mutableStateOf(false) }
    var listenerPresence by remember {
        mutableStateOf<ListenerPresenceState>(ListenerPresenceState.Unknown)
    }
    val meRefreshGeneration = remember { AtomicLong(0L) }
    var showAgentListenersSheet by rememberSaveable { mutableStateOf(false) }
    var agentSheetPendingItemId by rememberSaveable { mutableStateOf<String?>(null) }
    var agentSheetPendingRequestId by rememberSaveable { mutableStateOf<String?>(null) }
    var refreshingListenersCount by remember { mutableStateOf(0) }
    var listenerRefreshError by remember { mutableStateOf<String?>(null) }
    var showSettings by rememberSaveable { mutableStateOf(false) }
    var showTypeSheet by rememberSaveable { mutableStateOf(false) }
    var typedText by rememberSaveable { mutableStateOf("") }
    var isSendingTyped by remember { mutableStateOf(false) }
    var snackbarJob by remember { mutableStateOf<Job?>(null) }
    var predictiveBackProgress by remember { mutableFloatStateOf(0f) }

    val knownDevices = remember(nowItem, searchItems, config.deviceName) {
        buildList {
            nowItem?.fromDevice?.let(::add)
            searchItems.forEach { item -> item.fromDevice?.let(::add) }
        }
            .map { it.trim() }
            .filter { it.isNotEmpty() && !it.equals(config.deviceName, ignoreCase = true) }
            .distinct()
    }
    val multiDevice = remember(nowItem, searchItems) {
        buildSet {
            nowItem?.fromDevice?.trim()?.takeIf { it.isNotEmpty() }?.let(::add)
            searchItems.forEach { item ->
                item.fromDevice?.trim()?.takeIf { it.isNotEmpty() }?.let(::add)
            }
        }.size > 1
    }
    val effectiveSyncStatus = remember(isPersonal, personalSyncRunning, serviceSyncStatus, syncStatus) {
        if (isPersonal && personalSyncRunning) {
            when (serviceSyncStatus.phase) {
                SyncConnectionPhase.CONNECTED -> "Connected"
                SyncConnectionPhase.CONNECTING -> "Connecting…"
                SyncConnectionPhase.RECONNECTING -> {
                    val code = serviceSyncStatus.lastHttpStatus
                    if (code != null) "Reconnecting (HTTP $code)…" else "Reconnecting…"
                }
                SyncConnectionPhase.FORBIDDEN -> "Live updates disabled for this pairing"
                SyncConnectionPhase.REVOKED -> "Pairing revoked"
                SyncConnectionPhase.NO_EVENTS_CAP -> "Live updates not enabled"
                SyncConnectionPhase.IDLE -> syncStatus
            }
        } else {
            syncStatus
        }
    }
    val activeHostSnap = hostHealth[HostHealthTracker.normalizeHostUrl(config.baseUrl)]
    val fallbackHost = remember(config.backupHosts, hostHealth) {
        config.backupHosts.firstOrNull { backup ->
            val snap = hostHealth[HostHealthTracker.normalizeHostUrl(backup.baseUrl)]
            snap?.status != HostStatus.UNAUTHORIZED
        } ?: config.backupHosts.firstOrNull()
    }
    val fallbackHostName = remember(fallbackHost?.baseUrl) {
        fallbackHost?.let { friendlyHostDisplay(it.baseUrl).displayName }
    }
    val connectionNotice = if (refreshFailed && (searchItems.isNotEmpty() || nowItem != null) && lastRefreshSuccessMs > 0L) {
        val age = formatAge(lastRefreshSuccessMs)
        val suffix = if (age == "now" || age.isEmpty()) {
            "Showing clips from just now."
        } else {
            "Showing clips from $age ago."
        }
        val reason = lastRefreshError ?: "Can't reach $hostLabel."
        "$reason $suffix"
    } else {
        null
    }
    val connectionDetail = remember(lastRefreshDetail, activeHostSnap, serviceSyncStatus, config.baseUrl) {
        val rawAddr = friendlyHostDisplay(config.baseUrl).rawAddress
        val detail = lastRefreshDetail
            ?: activeHostSnap?.takeIf {
                it.status == HostStatus.UNREACHABLE || it.status == HostStatus.UNAUTHORIZED
            }?.lastErrorDetail
            ?: serviceSyncStatus.takeIf { it.phase == SyncConnectionPhase.RECONNECTING }?.lastErrorDetail
        detail?.let { "$it · $rawAddr" }
    }
    val canUndoLead = canUndo && nowItem != null && app.clipboardBridge.guard.lastItemId() == nowItem?.id

    fun markErased(itemId: String) {
        if (itemId.isBlank()) return
        erasedIds.remove(itemId)
        erasedIds.add(itemId)
        while (erasedIds.size > MAX_ERASED_IDS) {
            val iterator = erasedIds.iterator()
            if (iterator.hasNext()) {
                iterator.next()
                iterator.remove()
            }
        }
        if (nowItem?.id == itemId) nowItem = null
        searchItems = searchItems.filterNot { it.id == itemId }
        app.cachedFeed.value = app.cachedFeed.value.let { snap ->
            snap.copy(
                nowItem = snap.nowItem?.takeUnless { it.id == itemId },
                searchItems = snap.searchItems.filterNot { it.id == itemId },
            )
        }
        if (selectedItemId == itemId) {
            selectedItemId = null
            detailItem = null
        } else if (detailItem?.id == itemId) {
            detailItem = null
        }
        if (agentSheetPendingItemId == itemId) {
            agentSheetPendingItemId = null
            agentSheetPendingRequestId = null
            showAgentListenersSheet = false
        }
    }

    fun showSnackbarMessage(
        message: String,
        actionLabel: String? = null,
        durationMs: Long = SNACKBAR_SHORT_TIMEOUT_MS,
        onAction: (() -> Unit)? = null,
    ) {
        snackbarJob?.cancel()
        snackbarHostState.currentSnackbarData?.dismiss()
        snackbarJob = scope.launch {
            val timeout = launch {
                delay(durationMs)
                snackbarHostState.currentSnackbarData?.dismiss()
            }
            val result = try {
                snackbarHostState.showSnackbar(
                    message = message,
                    actionLabel = actionLabel,
                    duration = if (actionLabel != null) SnackbarDuration.Indefinite else SnackbarDuration.Short,
                )
            } finally {
                timeout.cancel()
            }
            if (result == SnackbarResult.ActionPerformed) {
                onAction?.invoke()
            }
        }
    }

    val notificationPermissionLauncher = rememberLauncherForActivityResult(
        contract = ActivityResultContracts.RequestPermission(),
    ) { granted ->
        notificationsGranted = granted
    }

    fun maybeRequestNotificationsPermission() {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU && !areNotificationsGranted(context)) {
            notificationPermissionLauncher.launch(Manifest.permission.POST_NOTIFICATIONS)
        }
    }

    suspend fun applyScreenshotMode(mode: String, status: MediaAccessStatus) {
        if (status == MediaAccessStatus.DENIED) {
            showSnackbarMessage(resources.getString(R.string.toast_media_permission_needed))
            return
        }
        val enableAuto = mode == SCREENSHOT_MODE_AUTO
        app.credentialsStore.update {
            it.copy(
                backgroundSyncEnabled = true,
                watchScreenshots = true,
                autoUploadScreenshots = enableAuto,
            )
        }
        if (isPersonal) {
            if (PersonalFlavourEntry.isSyncServiceRunning(context)) {
                PersonalFlavourEntry.syncScreenshotWatcher(context, enabled = true)
            } else {
                PersonalFlavourEntry.startSyncService(context)
            }
            personalSyncRunning = PersonalFlavourEntry.isSyncServiceRunning(context)
        }
        maybeRequestNotificationsPermission()
        if (status == MediaAccessStatus.PARTIAL) {
            showSnackbarMessage(resources.getString(R.string.toast_media_permission_partial))
        }
    }

    // Consume notification deep link opening a specific clip directly.
    LaunchedEffect(pendingOpenItemId, config.pairingId) {
        if (!pendingOpenItemId.isNullOrBlank()) {
            selectedItemId = pendingOpenItemId
            onPendingOpenItemIdConsumed()
        }
    }

    // Ensure personal foreground sync service restarts after app updates, process restarts, or reboots.
    LaunchedEffect(
        config.pairingId,
        config.backgroundSyncEnabled,
        config.watchScreenshots,
        config.autoUploadScreenshots,
    ) {
        if (!isPersonal) return@LaunchedEffect
        val shouldRun = config.backgroundSyncEnabled || config.watchScreenshots || config.autoUploadScreenshots
        if (shouldRun && !PersonalFlavourEntry.isSyncServiceRunning(context)) {
            PersonalFlavourEntry.startSyncService(context)
            repeat(10) {
                if (PersonalFlavourEntry.isSyncServiceRunning(context)) return@repeat
                delay(100L)
            }
        }
        personalSyncRunning = PersonalFlavourEntry.isSyncServiceRunning(context)
    }

    val mediaPermissionLauncher = rememberLauncherForActivityResult(
        contract = ActivityResultContracts.RequestPermission(),
    ) {
        val status = readMediaAccessStatus(context)
        mediaAccessStatus = status
        val mode = pendingScreenshotEnableMode
        pendingScreenshotEnableMode = null
        if (mode != null) {
            scope.launch { applyScreenshotMode(mode, status) }
        }
    }

    fun requestScreenshotEnable(mode: String) {
        val status = readMediaAccessStatus(context)
        mediaAccessStatus = status
        if (status == MediaAccessStatus.FULL) {
            scope.launch { applyScreenshotMode(mode, status) }
        } else {
            pendingScreenshotEnableMode = mode
            mediaPermissionLauncher.launch(mediaPermissionForApi())
        }
    }

    // Refresh runtime permission and IME status when returning from system Settings.
    DisposableEffect(lifecycleOwner, context) {
        val observer = LifecycleEventObserver { _, event ->
            if (event == Lifecycle.Event.ON_RESUME) {
                mediaAccessStatus = readMediaAccessStatus(context)
                notificationsGranted = areNotificationsGranted(context)
                if (isPersonal) {
                    personalSyncRunning = PersonalFlavourEntry.isSyncServiceRunning(context)
                    imeEnabled = PersonalFlavourEntry.isImeEnabled(context)
                }
            }
        }
        lifecycleOwner.lifecycle.addObserver(observer)
        onDispose { lifecycleOwner.lifecycle.removeObserver(observer) }
    }

    fun effectiveQueryFor(rawQuery: String, filter: FeedFilter): String {
        val trimmed = rawQuery.trim()
        return if (filter == FeedFilter.SAVED) {
            listOf("is:saved", trimmed).filter { it.isNotEmpty() }.joinToString(" ")
        } else {
            trimmed
        }
    }

    fun kindFor(filter: FeedFilter): String? = when (filter) {
        FeedFilter.ALL, FeedFilter.SAVED -> null
        FeedFilter.CODE -> "code"
        FeedFilter.LINKS -> "link"
        FeedFilter.IMAGES -> "image"
        FeedFilter.FILES -> "file"
    }

    suspend fun refreshMeStatus(surfaceError: Boolean = false) {
        val myGen = meRefreshGeneration.incrementAndGet()
        refreshingListenersCount += 1
        if (surfaceError) {
            listenerRefreshError = null
        }
        val res = try {
            app.apiClient.getMe(config.baseUrl, config.token)
        } finally {
            refreshingListenersCount = (refreshingListenersCount - 1).coerceAtLeast(0)
        }
        if (myGen != meRefreshGeneration.get()) {
            return
        }
        res.fold(
            onSuccess = { me ->
                val listeners = me.triggerListeners
                listenerPresence = if (listeners != null) {
                    ListenerPresenceState.Loaded(listeners, stale = false)
                } else {
                    ListenerPresenceState.Unavailable(
                        "Update Shelf on $hostLabel to see active listeners.",
                    )
                }
                listenerRefreshError = null
                tokenRevoked = false
                if (config.capabilities != me.capabilities || config.maxAgeSecs != me.maxAgeSecs) {
                    app.credentialsStore.update { cur ->
                        if (cur.capabilities != me.capabilities || cur.maxAgeSecs != me.maxAgeSecs) {
                            cur.copy(capabilities = me.capabilities, maxAgeSecs = me.maxAgeSecs)
                        } else {
                            cur
                        }
                    }
                }
            },
            onFailure = { err ->
                if (err is CancellationException) throw err
                val current = listenerPresence
                listenerPresence = if (current is ListenerPresenceState.Loaded) {
                    ListenerPresenceState.Loaded(current.listeners, stale = true)
                } else {
                    ListenerPresenceState.Unavailable(friendlyNetworkError(err, hostLabel))
                }
                if (err is ShelfApiException && err.isUnauthorized) {
                    tokenRevoked = true
                }
                if (surfaceError) {
                    listenerRefreshError = friendlyNetworkError(err, hostLabel)
                }
            },
        )
    }

    suspend fun loadNow() {
        if (!config.hasCapability("now:read")) return
        nowLoading = true
        val res = app.apiClient.getNow(config)
        nowLoading = false
        res.fold(
            onSuccess = {
                val incoming = it.item
                val nextNow = if (incoming != null && incoming.id in erasedIds) null else incoming
                nowItem = nextNow
                tokenRevoked = false
                val nowMs = System.currentTimeMillis()
                lastRefreshSuccessMs = nowMs
                refreshFailed = false
                lastRefreshError = null
                lastRefreshDetail = null
                app.cachedFeed.value = app.cachedFeed.value.copy(
                    nowItem = nextNow,
                    updatedAtMs = nowMs,
                )
            },
            onFailure = { err ->
                if (err is ShelfApiException && err.isUnauthorized) {
                    tokenRevoked = true
                } else {
                    refreshFailed = true
                    lastRefreshError = friendlyNetworkError(err, hostLabel)
                    lastRefreshDetail = HostHealthTracker.formatTechnicalDetail(err)
                }
            },
        )
    }

    suspend fun loadSearch(append: Boolean = false, mergeHeadOnly: Boolean = false) {
        if (!config.hasCapability("search:read")) return
        if (append && searchLoading) return
        val gen = if (!append && !mergeHeadOnly) {
            paginationError = null
            searchError = null
            searchGeneration.incrementAndGet()
        } else {
            if (append) paginationError = null
            searchGeneration.get()
        }
        val querySnapshot = effectiveQueryFor(searchQuery, selectedFilter)
        val kindSnapshot = kindFor(selectedFilter)
        val modeSnapshot = if (searchQuery.isNotBlank() && exactWordsOnly) "exact" else "hybrid"
        val cursorSnapshot = if (append) searchCursor else null

        searchLoading = true
        val res = app.apiClient.search(
            config = config,
            query = querySnapshot,
            kind = kindSnapshot,
            mode = modeSnapshot,
            limit = SEARCH_PAGE_SIZE,
            cursor = cursorSnapshot,
        )
        if (gen != searchGeneration.get()) return
        searchLoading = false
        res.fold(
            onSuccess = { resp ->
                tokenRevoked = false
                refreshFailed = false
                lastRefreshError = null
                lastRefreshDetail = null
                val nowMs = System.currentTimeMillis()
                lastRefreshSuccessMs = nowMs
                meaningNote = resp.meaningStatus
                    ?.trim()
                    ?.lowercase(Locale.ROOT)
                    ?.takeIf { status ->
                        status.isNotEmpty() &&
                            status != "ok" &&
                            status != "ready" &&
                            status != "available" &&
                            status != "no_vectors" &&
                            status != "no_vectors_indexed" &&
                            status != "empty" &&
                            !status.contains("no_vector")
                    }
                    ?.let { "Showing exact matches only." }
                val filtered = resp.items.filterNot { it.id in erasedIds }
                val updatedItems = when {
                    append -> (searchItems + filtered).distinctBy { it.id }.filterNot { it.id in erasedIds }
                    mergeHeadOnly && searchItems.size > SEARCH_PAGE_SIZE -> {
                        val headIds = filtered.mapTo(HashSet()) { it.id }
                        (filtered + searchItems.filterNot { it.id in headIds }).filterNot { it.id in erasedIds }
                    }
                    else -> filtered
                }
                searchItems = updatedItems
                if (searchQuery.isBlank() && selectedFilter == FeedFilter.ALL) {
                    app.cachedFeed.value = app.cachedFeed.value.copy(
                        searchItems = updatedItems.take(SEARCH_PAGE_SIZE),
                        updatedAtMs = nowMs,
                    )
                }
                if (!mergeHeadOnly || searchItems.size <= SEARCH_PAGE_SIZE) {
                    searchHasMore = resp.hasMore
                    searchCursor = resp.nextCursor
                }
                loadedQuery = searchQuery.trim()
                searchError = null
                if (append) paginationError = null
            },
            onFailure = { err ->
                if (err is ShelfApiException && err.isUnauthorized) {
                    tokenRevoked = true
                } else if (append) {
                    paginationError = "Couldn't load more clips"
                } else if (err is ShelfApiException && err.isForbidden) {
                    searchItems = emptyList()
                    searchCursor = null
                    searchHasMore = false
                    searchError = "Search isn't enabled for this pairing."
                } else {
                    refreshFailed = true
                    val friendly = friendlyNetworkError(err, hostLabel)
                    lastRefreshError = friendly
                    lastRefreshDetail = HostHealthTracker.formatTechnicalDetail(err)
                    if (!mergeHeadOnly && searchQuery.trim() != loadedQuery) {
                        searchItems = emptyList()
                        searchCursor = null
                        searchHasMore = false
                    }
                    if (searchItems.isEmpty()) {
                        searchError = friendly
                    } else {
                        searchError = null
                    }
                }
            },
        )
    }

    suspend fun resolveFullText(item: InboxItem): ResolvedText {
        if (item.id in erasedIds) return ResolvedText.Unavailable
        if (hasCompleteInlineText(item)) return ResolvedText.Ok(item.text!!)
        val result = app.apiClient.getItem(config, item.id)
        return result.fold(
            onSuccess = { fetched ->
                when {
                    isCompleteFetchedText(fetched) -> ResolvedText.Ok(fetched.text!!)
                    fetched.truncated -> ResolvedText.TooLarge
                    else -> ResolvedText.Unavailable
                }
            },
            onFailure = { err ->
                if (err is ShelfApiException && (err.statusCode == 404 || err.statusCode == 410)) {
                    markErased(item.id)
                    ResolvedText.Unavailable
                } else if (isSafeTextPreviewFallback(item)) {
                    ResolvedText.Ok(item.previewText)
                } else {
                    ResolvedText.Failed
                }
            },
        )
    }

    fun resolvedTextErrorMessage(result: ResolvedText): String = when (result) {
        ResolvedText.TooLarge -> "Clip is too large to copy in full"
        ResolvedText.Unavailable -> "This clip is no longer available"
        ResolvedText.Failed -> "Couldn't load the whole clip. Try again."
        is ResolvedText.Ok -> ""
    }

    suspend fun copyTextStrict(item: InboxItem, label: String = resources.getString(R.string.toast_copied)) {
        val resolved = resolveFullText(item)
        if (resolved !is ResolvedText.Ok) {
            showSnackbarMessage(resolvedTextErrorMessage(resolved))
            return
        }
        val textToCopy = resolved.text
        val decision = app.clipboardBridge.applyFromShelfForced(item.id, textToCopy)
        canUndo = app.clipboardBridge.guard.canOfferUndo()
        if (decision is ApplyDecision.WriteFailed) {
            showSnackbarMessage(resources.getString(R.string.toast_clipboard_write_failed))
            return
        }
        if (canUndo || Build.VERSION.SDK_INT < Build.VERSION_CODES.TIRAMISU) {
            showSnackbarMessage(
                message = label,
                actionLabel = if (canUndo) "Undo" else null,
                durationMs = UNDO_SNACKBAR_TIMEOUT_MS,
                onAction = {
                    scope.launch {
                        val restored = app.clipboardBridge.undoLastApply()
                        canUndo = app.clipboardBridge.guard.canOfferUndo()
                        showSnackbarMessage(
                            if (restored) "Restored previous clipboard" else "Clipboard already changed",
                        )
                    }
                },
            )
        }
    }

    suspend fun copyLiteralText(itemId: String, value: String, label: String) {
        val decision = app.clipboardBridge.applyFromShelfForced(itemId, value)
        canUndo = app.clipboardBridge.guard.canOfferUndo()
        if (decision is ApplyDecision.WriteFailed) {
            showSnackbarMessage(resources.getString(R.string.toast_clipboard_write_failed))
            return
        }
        if (canUndo || Build.VERSION.SDK_INT < Build.VERSION_CODES.TIRAMISU) {
            showSnackbarMessage(
                message = label,
                actionLabel = if (canUndo) "Undo" else null,
                durationMs = UNDO_SNACKBAR_TIMEOUT_MS,
                onAction = {
                    scope.launch {
                        val restored = app.clipboardBridge.undoLastApply()
                        canUndo = app.clipboardBridge.guard.canOfferUndo()
                        showSnackbarMessage(
                            if (restored) "Restored previous clipboard" else "Clipboard already changed",
                        )
                    }
                },
            )
        }
    }

    suspend fun copyImageStrict(item: InboxItem) {
        val (mime, bytes) = app.apiClient.getRawBytes(config, item.id).getOrElse { err ->
            if (err is ShelfApiException && (err.statusCode == 404 || err.statusCode == 410)) {
                markErased(item.id)
                showSnackbarMessage("This clip is no longer available")
            } else {
                showSnackbarMessage("Couldn't load image. Try again.")
            }
            return
        }
        val (uri, _) = runCatching {
            withContext(Dispatchers.IO) {
                ClipboardFileShare.writeClipboardImage(context, item.id, mime, bytes)
            }
        }.getOrElse {
            showSnackbarMessage("Couldn't load image. Try again.")
            return
        }
        val decision = app.clipboardBridge.applyImageFromShelf(item.id, uri)
        canUndo = app.clipboardBridge.guard.canOfferUndo()
        if (decision is ApplyDecision.WriteFailed) {
            showSnackbarMessage("Couldn't copy image. Try again.")
        } else if (Build.VERSION.SDK_INT < Build.VERSION_CODES.TIRAMISU) {
            showSnackbarMessage("Image copied to clipboard")
        }
    }

    suspend fun shareTextStrict(item: InboxItem) {
        val resolved = resolveFullText(item)
        if (resolved !is ResolvedText.Ok) {
            showSnackbarMessage(resolvedTextErrorMessage(resolved))
            return
        }
        val intent = ClipboardFileShare.buildTextShareIntent(resolved.text, item.title)
        runCatching { context.startActivity(intent) }.onFailure {
            showSnackbarMessage("Couldn't open share menu.")
        }
    }

    suspend fun shareImageStrict(item: InboxItem) {
        val (mime, bytes) = app.apiClient.getRawBytes(config, item.id).getOrElse { err ->
            if (err is ShelfApiException && (err.statusCode == 404 || err.statusCode == 410)) {
                markErased(item.id)
                showSnackbarMessage("This clip is no longer available")
            } else {
                showSnackbarMessage("Couldn't load image. Try again.")
            }
            return
        }
        val (uri, resolvedMime) = runCatching {
            withContext(Dispatchers.IO) {
                ClipboardFileShare.writeShareImage(context, item.id, mime, bytes)
            }
        }.getOrElse {
            showSnackbarMessage("Couldn't load image. Try again.")
            return
        }
        val intent = ClipboardFileShare.buildImageShareIntent(context, uri, resolvedMime, item.title)
        runCatching { context.startActivity(intent) }.onFailure {
            showSnackbarMessage("Couldn't open share menu.")
        }
    }

    suspend fun openLink(item: InboxItem) {
        val resolved = resolveFullText(item)
        val raw = when (resolved) {
            is ResolvedText.Ok -> resolved.text.trim().ifEmpty { item.sourceUrl?.trim().orEmpty() }
            ResolvedText.TooLarge -> {
                showSnackbarMessage(resolvedTextErrorMessage(resolved))
                return
            }
            ResolvedText.Unavailable -> {
                if (item.id !in erasedIds && !item.sourceUrl.isNullOrBlank()) {
                    item.sourceUrl.trim()
                } else {
                    showSnackbarMessage(resolvedTextErrorMessage(resolved))
                    return
                }
            }
            ResolvedText.Failed -> {
                showSnackbarMessage(resolvedTextErrorMessage(resolved))
                return
            }
        }
        val schemeBeforeSlash = raw.substringBefore('/').substringBefore('?').substringBefore('#')
        val hasScheme = schemeBeforeSlash.contains(':')
        val parsedScheme = if (hasScheme) runCatching { Uri.parse(raw).scheme?.lowercase(Locale.ROOT) }.getOrNull() else null
        val normalized = when {
            parsedScheme == "https" || parsedScheme == "http" -> raw
            !hasScheme && raw.isNotEmpty() && !raw.any { it.isWhitespace() } -> "https://$raw"
            else -> ""
        }
        if (normalized.isEmpty()) {
            showSnackbarMessage("No link to open.")
            return
        }
        val intent = Intent(Intent.ACTION_VIEW, Uri.parse(normalized))
        runCatching { context.startActivity(intent) }.onFailure {
            showSnackbarMessage("Couldn't open link.")
        }
    }

    fun performAction(item: InboxItem, action: ClipActionKind) {
        val target = config.handoffTargetDevice.ifBlank { "MacBook" }
        scope.launch {
            when (action) {
                ClipActionKind.COPY_TEXT -> copyTextStrict(item)
                ClipActionKind.COPY_LINK -> copyTextStrict(item, label = "Link copied")
                ClipActionKind.COPY_LIST -> copyTextStrict(item, label = "List copied")
                ClipActionKind.COPY_HEX -> {
                    val parsed = parseColourClip(item.text ?: item.previewText)
                    if (parsed != null) {
                        copyLiteralText(item.id, parsed.hexLabel, "Copied ${parsed.hexLabel}")
                    } else {
                        copyTextStrict(item)
                    }
                }
                ClipActionKind.COPY_RGB -> {
                    val parsed = parseColourClip(item.text ?: item.previewText)
                    if (parsed != null) {
                        copyLiteralText(item.id, parsed.rgbLabel, "Copied ${parsed.rgbLabel}")
                    } else {
                        copyTextStrict(item)
                    }
                }
                ClipActionKind.COPY_IMAGE -> copyImageStrict(item)
                ClipActionKind.SHARE_TEXT -> shareTextStrict(item)
                ClipActionKind.SHARE_IMAGE -> shareImageStrict(item)
                ClipActionKind.OPEN_LINK -> openLink(item)
                ClipActionKind.HANDOFF -> {
                    val res = app.apiClient.postHandoff(config, item.id, target)
                    showSnackbarMessage(
                        if (res.isSuccess) {
                            "Offered to $target for 5 minutes"
                        } else {
                            friendlyNetworkError(res.exceptionOrNull(), hostLabel)
                        },
                    )
                }
                ClipActionKind.ASK_AGENT -> {
                    val requestId = UUID.randomUUID().toString()
                    val res = app.apiClient.postTrigger(
                        config = config,
                        action = "ask_agent",
                        itemId = item.id,
                        requireListener = true,
                        requestId = requestId,
                    )
                    res.fold(
                        onSuccess = { response ->
                            when {
                                !response.recorded && response.activeListenerCount == 0 -> {
                                    selectedItemId = null
                                    listenerRefreshError = null
                                    agentSheetPendingItemId = item.id
                                    agentSheetPendingRequestId = requestId
                                    showAgentListenersSheet = true
                                }
                                response.activeListenerCount != null && response.activeListenerCount > 0 -> {
                                    showSnackbarMessage(
                                        formatTriggerSentMessage(
                                            response.activeListeners,
                                            response.activeListenerCount,
                                        ),
                                    )
                                }
                                response.activeListenerCount == 0 -> {
                                    showSnackbarMessage("Trigger saved. No agent is listening.")
                                }
                                else -> {
                                    showSnackbarMessage("Trigger saved. Listener status unavailable.")
                                }
                            }
                        },
                        onFailure = { err ->
                            if (err is ShelfApiException && (err.statusCode == 404 || err.statusCode == 410)) {
                                markErased(item.id)
                                showSnackbarMessage("This clip is no longer available")
                            } else {
                                showSnackbarMessage(friendlyNetworkError(err, hostLabel))
                            }
                        },
                    )
                }
            }
        }
    }

    suspend fun loadThumb(itemId: String): ImageBitmap? {
        thumbCache.get(itemId)?.let { return it }
        val bytes = app.apiClient.getThumbBytes(config, itemId).getOrNull() ?: return null
        val bitmap = withContext(Dispatchers.Default) {
            decodeBoundedImageBitmap(bytes, maxDim = THUMB_MAX_DIMENSION)
        } ?: return null
        thumbCache.put(itemId, bitmap)
        return bitmap
    }

    suspend fun loadRawImage(itemId: String): ImageBitmap? {
        val (_, bytes) = app.apiClient.getRawBytes(config, itemId).getOrNull() ?: return null
        return withContext(Dispatchers.Default) {
            decodeBoundedImageBitmap(bytes, maxDim = RAW_IMAGE_MAX_DIMENSION)
        }
    }

    suspend fun handleIncomingStoredEvent(itemId: String) {
        if (!latestAutoApply || itemId in erasedIds) return
        val item = app.apiClient.getItem(config, itemId).getOrElse { err ->
            if (err is ShelfApiException && (err.statusCode == 404 || err.statusCode == 410)) {
                markErased(itemId)
            }
            return
        }
        // Never clobber the user's live clipboard with a staged agent offer or reply.
        if (!item.autoCopyEligible || !item.inReplyTo.isNullOrBlank()) return
        val text = item.text ?: return
        if (text.isEmpty() || item.kind == "image") return
        val decision = app.clipboardBridge.applyFromShelf(item, text)
        canUndo = app.clipboardBridge.guard.canOfferUndo()
        when (decision) {
            ApplyDecision.ApplySilently -> {
                showSnackbarMessage(
                    message = "Copied from ${item.fromDevice ?: "Shelf"}",
                    actionLabel = if (canUndo) "Undo" else null,
                    durationMs = UNDO_SNACKBAR_TIMEOUT_MS,
                    onAction = {
                        scope.launch {
                            val restored = app.clipboardBridge.undoLastApply()
                            canUndo = app.clipboardBridge.guard.canOfferUndo()
                            showSnackbarMessage(
                                if (restored) "Restored previous clipboard" else "Clipboard already changed",
                            )
                        }
                    },
                )
            }
            is ApplyDecision.ConfirmNotification -> {
                showSnackbarMessage(
                    message = "New clip from ${item.fromDevice ?: "Shelf"}",
                    actionLabel = "Copy",
                    durationMs = UNDO_SNACKBAR_TIMEOUT_MS,
                    onAction = {
                        scope.launch {
                            val forced = app.clipboardBridge.applyFromShelfForced(item.id, text)
                            canUndo = app.clipboardBridge.guard.canOfferUndo()
                            showSnackbarMessage(
                                if (forced is ApplyDecision.WriteFailed) {
                                    resources.getString(R.string.toast_clipboard_write_failed)
                                } else {
                                    resources.getString(R.string.toast_copied)
                                },
                            )
                        }
                    },
                )
            }
            is ApplyDecision.WriteFailed -> {
                showSnackbarMessage(resources.getString(R.string.toast_clipboard_write_failed))
            }
            ApplyDecision.SkipEcho,
            ApplyDecision.SkipAgentOffer,
            -> Unit
        }
    }

    suspend fun handleLiveEvent(
        event: SseEvent,
        sourceIsService: Boolean,
        scheduleRefresh: (mergeHeadOnly: Boolean) -> Unit,
    ) {
        canUndo = app.clipboardBridge.guard.canOfferUndo()
        when (event.eventType) {
            "reset" -> {
                if (!sourceIsService) {
                    val resetSeq = event.currentSeq ?: 0L
                    app.credentialsStore.update { it.copy(lastEventSeq = resetSeq) }
                }
                scheduleRefresh(false)
            }
            "erased" -> {
                if (!sourceIsService && event.seq != null) {
                    app.credentialsStore.update { cur ->
                        if (event.seq > cur.lastEventSeq) cur.copy(lastEventSeq = event.seq) else cur
                    }
                }
                val erasedId = event.itemId
                if (!erasedId.isNullOrBlank()) {
                    markErased(erasedId)
                }
                scheduleRefresh(true)
            }
            "used" -> {
                if (!sourceIsService && event.seq != null) {
                    app.credentialsStore.update { cur ->
                        if (event.seq > cur.lastEventSeq) cur.copy(lastEventSeq = event.seq) else cur
                    }
                }
                scheduleRefresh(true)
            }
            "stored", "handoff_offered" -> {
                if (!sourceIsService && event.seq != null) {
                    app.credentialsStore.update { cur ->
                        if (event.seq > cur.lastEventSeq) cur.copy(lastEventSeq = event.seq) else cur
                    }
                }
                scheduleRefresh(true)
                if (!sourceIsService && event.eventType == "stored" && !event.itemId.isNullOrBlank()) {
                    val fromOtherDevice = event.deviceId != config.deviceName &&
                        event.source != config.deviceName &&
                        event.source != "mobile"
                    if (fromOtherDevice) {
                        handleIncomingStoredEvent(event.itemId)
                    }
                }
            }
            else -> {
                if (!sourceIsService && event.seq != null) {
                    app.credentialsStore.update { cur ->
                        if (event.seq > cur.lastEventSeq) cur.copy(lastEventSeq = event.seq) else cur
                    }
                }
            }
        }
    }

    // Refresh Now and /me status on start and manual refresh
    LaunchedEffect(config.baseUrl, config.token, config.pairingId, refreshTrigger) {
        launch { refreshMeStatus() }
        loadNow()
    }

    // Refresh /me listener status when opening Settings
    LaunchedEffect(showSettings) {
        if (showSettings) {
            refreshMeStatus()
        }
    }

    // Load search on start, manual refresh, filter changes, and debounced query edits
    LaunchedEffect(
        config.baseUrl,
        config.token,
        config.pairingId,
        refreshTrigger,
        searchQuery,
        exactWordsOnly,
        selectedFilter,
    ) {
        searchGeneration.incrementAndGet()
        paginationError = null
        if (searchQuery.isNotBlank()) {
            delay(220L)
        }
        loadSearch(append = false, mergeHeadOnly = false)
        isRefreshing = false
    }

    // Resolve and load full detail clip by ID (survives rotation / theme change)
    LaunchedEffect(selectedItemId, config.pairingId) {
        val targetId = selectedItemId
        if (targetId == null) {
            detailItem = null
            detailLoading = false
            return@LaunchedEffect
        }
        val cached = nowItem?.takeIf { it.id == targetId }
            ?: searchItems.firstOrNull { it.id == targetId }
        detailItem = cached
        val needsFetch = cached == null ||
            cached.truncated ||
            (cached.text == null && cached.kind != "image") ||
            (isHandfulItem(cached) && cached.handfulMembers.isEmpty())
        if (needsFetch) {
            detailLoading = true
            app.apiClient.getItem(config, targetId).fold(
                onSuccess = { full ->
                    if (selectedItemId == targetId && targetId !in erasedIds) {
                        detailItem = full
                    }
                },
                onFailure = { err ->
                    if (err is ShelfApiException && (err.statusCode == 404 || err.statusCode == 410)) {
                        markErased(targetId)
                        showSnackbarMessage("This clip was deleted")
                    } else if (cached == null && selectedItemId == targetId) {
                        selectedItemId = null
                        showSnackbarMessage("Couldn't load that clip.")
                    }
                },
            )
            detailLoading = false
        } else {
            detailLoading = false
        }
    }

    // Surface automatic host failover notifications to the user.
    LaunchedEffect(app, lifecycleOwner) {
        lifecycleOwner.lifecycle.repeatOnLifecycle(Lifecycle.State.STARTED) {
            app.failoverEvents.collect { event ->
                showSnackbarMessage(
                    "Switched to ${event.toHostLabel} (${event.fromHostLabel} unavailable)",
                )
            }
        }
    }

    // Always collect app.liveEvents while active so background ShelfSyncService events refresh UI immediately.
    LaunchedEffect(app, config.pairingId, lifecycleOwner) {
        var serviceRefreshJob: Job? = null
        lifecycleOwner.lifecycle.repeatOnLifecycle(Lifecycle.State.STARTED) {
            app.liveEvents.collect { event ->
                syncStatus = "Live"
                canUndo = app.clipboardBridge.guard.canOfferUndo()
                handleLiveEvent(
                    event = event,
                    sourceIsService = true,
                    scheduleRefresh = { mergeHead ->
                        serviceRefreshJob?.cancel()
                        serviceRefreshJob = scope.launch {
                            delay(120L)
                            loadNow()
                            loadSearch(append = false, mergeHeadOnly = mergeHead && searchItems.size > SEARCH_PAGE_SIZE)
                        }
                    },
                )
            }
        }
    }

    // Lifecycle-aware foreground SSE connection (autoApplyDesktopCopies intentionally excluded from keys).
    DisposableEffect(
        config.baseUrl,
        config.token,
        config.pairingId,
        config.capabilities,
        personalSyncRunning,
        lifecycleOwner,
    ) {
        val canSubscribe = config.hasCapability("events:subscribe")
        var activeSource: ShelfEventStream? = null
        var connectJob: Job? = null
        var retryJob: Job? = null
        var eventRefreshJob: Job? = null
        var started = false
        var backoffMs = 2_000L

        fun stopStream() {
            connectJob?.cancel()
            connectJob = null
            retryJob?.cancel()
            retryJob = null
            eventRefreshJob?.cancel()
            eventRefreshJob = null
            activeSource?.cancel()
            activeSource = null
        }

        fun scheduleForegroundRefresh(mergeHead: Boolean) {
            eventRefreshJob?.cancel()
            eventRefreshJob = scope.launch {
                delay(120L)
                loadNow()
                loadSearch(append = false, mergeHeadOnly = mergeHead && searchItems.size > SEARCH_PAGE_SIZE)
            }
        }

        fun startStream() {
            stopStream()
            if (!started) return
            if (!canSubscribe) {
                syncStatus = "Live updates not enabled"
                return
            }
            val serviceOwnsStream = isPersonal && PersonalFlavourEntry.isSyncServiceRunning(context)
            personalSyncRunning = serviceOwnsStream
            if (serviceOwnsStream) {
                syncStatus = "Live (background)"
                return
            }
            syncStatus = "Live"
            connectJob = scope.launch {
                val freshLastSeq = app.credentialsStore.current()?.lastEventSeq ?: 0L
                if (!started || !isActive) return@launch
                val source = try {
                    app.apiClient.openEventsStream(
                        config = config,
                        lastEventId = freshLastSeq.takeIf { it > 0L },
                        onEvent = { event ->
                            backoffMs = 2_000L
                            scope.launch {
                                liveEventsForbidden = false
                                syncStatus = "Live"
                                handleLiveEvent(
                                    event = event,
                                    sourceIsService = false,
                                    scheduleRefresh = ::scheduleForegroundRefresh,
                                )
                            }
                        },
                        onRevoked = {
                            scope.launch {
                                tokenRevoked = true
                                syncStatus = "Pairing revoked"
                            }
                        },
                        onFailure = { err ->
                            scope.launch {
                                if (!started) return@launch
                                app.hostHealthTracker.recordFailure(config.baseUrl, err, hostLabel)
                                val backup = config.backupHosts.firstOrNull { b ->
                                    b.hasCapability("events:subscribe") &&
                                        app.apiClient.getMe(b.baseUrl, b.token).isSuccess
                                }
                                if (backup != null) {
                                    app.handleHostFailover(config.baseUrl, backup)
                                    return@launch
                                }
                                val code = HostHealthTracker.extractHttpStatus(err)
                                syncStatus = if (code != null) "Reconnecting (HTTP $code)…" else "Reconnecting…"
                                val waitMs = backoffMs
                                backoffMs = (backoffMs * 2L).coerceAtMost(15_000L)
                                retryJob = scope.launch {
                                    delay(waitMs)
                                    if (started) startStream()
                                }
                            }
                        },
                        onForbidden = {
                            scope.launch {
                                liveEventsForbidden = true
                                syncStatus = "Live updates disabled for this pairing"
                            }
                        },
                    )
                } catch (e: CancellationException) {
                    throw e
                } catch (_: Throwable) {
                    if (!started || !isActive) return@launch
                    syncStatus = "Reconnecting…"
                    val waitMs = backoffMs
                    backoffMs = (backoffMs * 2L).coerceAtMost(15_000L)
                    retryJob = scope.launch {
                        delay(waitMs)
                        if (started) startStream()
                    }
                    return@launch
                }
                if (!started || !isActive) {
                    source.cancel()
                } else {
                    activeSource = source
                }
            }
        }

        val observer = LifecycleEventObserver { _, event ->
            when (event) {
                Lifecycle.Event.ON_START -> {
                    started = true
                    canUndo = app.clipboardBridge.guard.canOfferUndo()
                    if (stoppedSinceLastStart.getAndSet(false)) {
                        scope.launch {
                            loadNow()
                            loadSearch(append = false, mergeHeadOnly = searchItems.size > SEARCH_PAGE_SIZE)
                            val openId = selectedItemId
                            if (openId != null) {
                                app.apiClient.getItem(config, openId).fold(
                                    onSuccess = { full ->
                                        if (selectedItemId == openId && openId !in erasedIds) {
                                            detailItem = full
                                        }
                                    },
                                    onFailure = { err ->
                                        if (err is ShelfApiException && (err.statusCode == 404 || err.statusCode == 410)) {
                                            markErased(openId)
                                            showSnackbarMessage("This clip was deleted")
                                        }
                                    },
                                )
                            }
                        }
                    }
                    startStream()
                }
                Lifecycle.Event.ON_STOP -> {
                    stoppedSinceLastStart.set(true)
                    started = false
                    stopStream()
                    syncStatus = if (isPersonal && PersonalFlavourEntry.isSyncServiceRunning(context)) {
                        "Live (background)"
                    } else {
                        "Paused in background"
                    }
                }
                else -> Unit
            }
        }
        lifecycleOwner.lifecycle.addObserver(observer)
        if (lifecycleOwner.lifecycle.currentState.isAtLeast(Lifecycle.State.STARTED)) {
            started = true
            startStream()
        }

        onDispose {
            started = false
            lifecycleOwner.lifecycle.removeObserver(observer)
            stopStream()
        }
    }

    // Predictive back gesture for full-screen Settings destination.
    PredictiveBackHandler(enabled = showSettings) { progressFlow ->
        try {
            progressFlow.collect { backEvent ->
                predictiveBackProgress = backEvent.progress
            }
            predictiveBackProgress = 0f
            showSettings = false
        } catch (_: CancellationException) {
            predictiveBackProgress = 0f
        }
    }

    // Reset active search/filter on Back before exiting app.
    BackHandler(enabled = !showSettings && (searchQuery.isNotEmpty() || selectedFilter != FeedFilter.ALL)) {
        searchQuery = ""
        exactWordsOnly = false
        selectedFilterName = FeedFilter.ALL.name
    }

    AnimatedContent(
        targetState = showSettings,
        transitionSpec = {
            if (targetState) {
                (slideInHorizontally(animationSpec = tween(220)) { it / 4 } + fadeIn(tween(180))) togetherWith
                    (slideOutHorizontally(animationSpec = tween(220)) { -it / 8 } + fadeOut(tween(160)))
            } else {
                (slideInHorizontally(animationSpec = tween(220)) { -it / 8 } + fadeIn(tween(180))) togetherWith
                    (slideOutHorizontally(animationSpec = tween(220)) { it / 4 } + fadeOut(tween(160)))
            }
        },
        label = "shelf_root_destination",
    ) { inSettings ->
        if (inSettings) {
            Box(
                modifier = Modifier
                    .fillMaxSize()
                    .graphicsLayer {
                        val p = predictiveBackProgress
                        scaleX = 1f - (p * 0.04f)
                        scaleY = 1f - (p * 0.04f)
                        translationX = p * size.width * 0.12f
                    },
            ) {
                SettingsScreen(
                    config = config,
                    snackbarHostState = snackbarHostState,
                    syncStatus = effectiveSyncStatus,
                    hostHealth = hostHealth,
                    serviceSyncStatus = serviceSyncStatus,
                    isTestingConnection = isTestingConnection,
                    knownDevices = knownDevices,
                    listenerPresence = listenerPresence,
                    mediaAccessStatus = mediaAccessStatus,
                    notificationsGranted = notificationsGranted,
                    imeEnabled = imeEnabled,
                    onBack = {
                        predictiveBackProgress = 0f
                        showSettings = false
                    },
                    onOpenAgentListeners = {
                        agentSheetPendingItemId = null
                        agentSheetPendingRequestId = null
                        listenerRefreshError = null
                        showAgentListenersSheet = true
                        scope.launch { refreshMeStatus(surfaceError = true) }
                    },
                    onAddBackupHost = onAddBackupHost,
                    onSwitchHost = { targetBaseUrl ->
                        scope.launch {
                            app.credentialsStore.update { it.withActiveHost(targetBaseUrl) }
                            val name = friendlyHostDisplay(targetBaseUrl).displayName
                            showSnackbarMessage("Switched to $name")
                            if (isPersonal) {
                                PersonalFlavourEntry.requestReconnectNow(context)
                            }
                            refreshTrigger += 1
                        }
                    },
                    onRemoveHost = { targetBaseUrl ->
                        scope.launch {
                            val name = friendlyHostDisplay(targetBaseUrl).displayName
                            val updated = app.credentialsStore.current()?.withoutHost(targetBaseUrl)
                            app.hostHealthTracker.clearHost(targetBaseUrl)
                            if (updated == null) {
                                showSettings = false
                                onDisconnect()
                            } else {
                                app.credentialsStore.save(updated)
                                showSnackbarMessage("Removed $name")
                                refreshTrigger += 1
                            }
                        }
                    },
                    onTestConnections = {
                        if (isTestingConnection) return@SettingsScreen
                        scope.launch {
                            isTestingConnection = true
                            try {
                                val hosts = config.allHosts()
                                var okCount = 0
                                for (endpoint in hosts) {
                                    val res = app.apiClient.getMe(endpoint.baseUrl, endpoint.token)
                                    res.onSuccess { me ->
                                        okCount += 1
                                        app.credentialsStore.update { cur ->
                                            cur.withUpdatedHost(endpoint.baseUrl) { existing ->
                                                existing.copy(
                                                    deviceName = me.device.ifBlank { existing.deviceName },
                                                    capabilities = me.capabilities,
                                                    maxAgeSecs = me.maxAgeSecs,
                                                )
                                            }
                                        }
                                    }
                                }
                                if (isPersonal) {
                                    PersonalFlavourEntry.requestReconnectNow(context)
                                }
                                val summary = when {
                                    okCount == hosts.size && hosts.size == 1 ->
                                        "${friendlyHostDisplay(hosts[0].baseUrl).displayName} is reachable"
                                    okCount == hosts.size ->
                                        "All ${hosts.size} computers are reachable"
                                    okCount > 0 ->
                                        "$okCount of ${hosts.size} computers reachable"
                                    else ->
                                        "No paired computers responded"
                                }
                                showSnackbarMessage(summary)
                            } finally {
                                isTestingConnection = false
                            }
                        }
                    },
                    onCopyDiagnostics = {
                        val report = app.hostHealthTracker.formatDiagnosticsReport(
                            config = config,
                            appVersion = BuildConfig.VERSION_NAME,
                        )
                        val clipboard = context.getSystemService(ClipboardManager::class.java)
                        clipboard?.setPrimaryClip(ClipData.newPlainText("Shelf diagnostics", report))
                        if (clipboard != null) {
                            showSnackbarMessage("Diagnostics copied")
                        }
                    },
                    onToggleAutoApply = { enabled ->
                        scope.launch {
                            app.credentialsStore.update { it.copy(autoApplyDesktopCopies = enabled) }
                        }
                    },
                    onTogglePersonalSync = { enabled ->
                        if (isPersonal) {
                            scope.launch {
                                if (enabled) {
                                    app.credentialsStore.update { it.copy(backgroundSyncEnabled = true) }
                                    maybeRequestNotificationsPermission()
                                    PersonalFlavourEntry.startSyncService(context)
                                } else {
                                    app.credentialsStore.update {
                                        it.copy(
                                            backgroundSyncEnabled = false,
                                            watchScreenshots = false,
                                            autoUploadScreenshots = false,
                                        )
                                    }
                                    ClipUploadWorker.cancelAutoScreenshotUploads(context)
                                    PersonalFlavourEntry.syncScreenshotWatcher(context, enabled = false)
                                    PersonalFlavourEntry.stopSyncService(context)
                                }
                                personalSyncRunning = enabled
                            }
                        }
                    },
                    onToggleNotifySyncedClips = { enabled ->
                        scope.launch {
                            app.credentialsStore.update { it.copy(notifyOnSyncedClips = enabled) }
                        }
                        if (enabled) maybeRequestNotificationsPermission()
                    },
                    onToggleNotifyHandoffs = { enabled ->
                        scope.launch {
                            app.credentialsStore.update { it.copy(notifyOnHandoffs = enabled) }
                        }
                        if (enabled) maybeRequestNotificationsPermission()
                    },
                    onSelectScreenshotMode = { watch, autoUpload ->
                        if (autoUpload) {
                            requestScreenshotEnable(SCREENSHOT_MODE_AUTO)
                        } else if (watch) {
                            requestScreenshotEnable(SCREENSHOT_MODE_WATCH)
                        } else {
                            scope.launch {
                                app.credentialsStore.update {
                                    it.copy(
                                        watchScreenshots = false,
                                        autoUploadScreenshots = false,
                                    )
                                }
                                ClipUploadWorker.cancelAutoScreenshotUploads(context)
                                if (isPersonal) {
                                    PersonalFlavourEntry.syncScreenshotWatcher(context, enabled = false)
                                }
                            }
                        }
                    },
                    onHandoffTargetChange = { target ->
                        val clean = target.trim().ifBlank { "MacBook" }
                        scope.launch {
                            app.credentialsStore.update { it.copy(handoffTargetDevice = clean) }
                            DirectShareShortcuts.publish(context, clean)
                        }
                    },
                    onOpenImeSettings = {
                        if (isPersonal) {
                            PersonalFlavourEntry.openImeSettings(context)
                        }
                    },
                    onRequestNotifications = {
                        maybeRequestNotificationsPermission()
                    },
                    onOpenNotificationSettings = {
                        openAppNotificationSettings(context)
                    },
                    onDisconnect = {
                        showSettings = false
                        onDisconnect()
                    },
                )
            }
        } else {
            ShelfMainScreen(
                config = config,
                snackbarHostState = snackbarHostState,
                tokenRevoked = tokenRevoked,
                liveEventsForbidden = liveEventsForbidden,
                connectionNotice = connectionNotice,
                connectionDetail = connectionDetail,
                nowItem = nowItem,
                nowLoading = nowLoading,
                canUndoLead = canUndoLead,
                searchQuery = searchQuery,
                exactWordsOnly = exactWordsOnly,
                selectedFilter = selectedFilter,
                searchItems = searchItems,
                searchLoading = searchLoading,
                isRefreshing = isRefreshing,
                searchError = searchError,
                paginationError = paginationError,
                meaningNote = meaningNote,
                searchHasMore = searchHasMore,
                multiDevice = multiDevice,
                fallbackHostName = fallbackHostName,
                onLoadThumb = ::loadThumb,
                onOpenSettings = { showSettings = true },
                onRefresh = {
                    isRefreshing = true
                    paginationError = null
                    searchGeneration.incrementAndGet()
                    if (isPersonal) {
                        PersonalFlavourEntry.requestReconnectNow(context)
                    }
                    refreshTrigger += 1
                },
                onSwitchToFallbackHost = fallbackHost?.let { backup ->
                    {
                        scope.launch {
                            app.credentialsStore.update { it.withActiveHost(backup.baseUrl) }
                            val name = friendlyHostDisplay(backup.baseUrl).displayName
                            showSnackbarMessage("Switched to $name")
                            if (isPersonal) {
                                PersonalFlavourEntry.requestReconnectNow(context)
                            }
                            refreshTrigger += 1
                        }
                    }
                },
                onPairAgain = onPairAgain,
                onAction = ::performAction,
                onUndo = {
                    scope.launch {
                        val restored = app.clipboardBridge.undoLastApply()
                        canUndo = app.clipboardBridge.guard.canOfferUndo()
                        showSnackbarMessage(
                            if (restored) "Restored previous clipboard" else "Clipboard already changed",
                        )
                    }
                },
                onSendClipboard = {
                    scope.launch {
                        val board = app.clipboardBridge.snapshotBoard(readCurrentText = true)
                        when {
                            board.isSensitive -> showSnackbarMessage("Sensitive clipboard skipped")
                            board.isFromShelf -> showSnackbarMessage("Already on Shelf")
                            board.currentImageUri != null -> {
                                val prepared = withContext(Dispatchers.IO) {
                                    ClipMediaHelper.copyContentUriToTempFile(
                                        context = app,
                                        uri = board.currentImageUri,
                                        prefix = "app_clip_",
                                    )
                                }.getOrElse {
                                    showSnackbarMessage("Couldn't read image from clipboard.")
                                    return@launch
                                }
                                val key = withContext(Dispatchers.IO) {
                                    ClipMediaHelper.deterministicFileKey("app_clip", prepared.file)
                                }
                                val bytes = withContext(Dispatchers.IO) {
                                    runCatching { prepared.file.readBytes() }.getOrNull()
                                }
                                if (bytes == null) {
                                    runCatching { prepared.file.delete() }
                                    showSnackbarMessage("Couldn't read image from clipboard.")
                                    return@launch
                                }
                                val sent = app.apiClient.postImageClip(
                                    config = config,
                                    bytes = bytes,
                                    mime = prepared.mime,
                                    filename = prepared.filename,
                                    idempotencyKey = key,
                                )
                                if (sent.isSuccess) {
                                    runCatching { prepared.file.delete() }
                                    showSnackbarMessage(resources.getString(R.string.toast_photo_sent))
                                    refreshTrigger += 1
                                } else {
                                    ClipUploadWorker.enqueueImage(
                                        context = app,
                                        filePath = prepared.file.absolutePath,
                                        mime = prepared.mime,
                                        filename = prepared.filename,
                                        idempotencyKey = key,
                                        pairingId = config.pairingId,
                                    )
                                    showSnackbarMessage(resources.getString(R.string.toast_photo_queued))
                                }
                            }
                            board.currentText.isNullOrBlank() -> showSnackbarMessage("Clipboard is empty")
                            !ClipMediaHelper.isTextWithinLimit(board.currentText) -> {
                                showSnackbarMessage(resources.getString(R.string.toast_text_too_large))
                            }
                            app.clipboardGuard.shouldSuppressOutgoingCapture(
                                board.currentText,
                                isSensitive = false,
                                isFromShelf = false,
                            ) -> showSnackbarMessage("Already on Shelf")
                            else -> {
                                val text = board.currentText
                                app.clipboardGuard.recordOutgoingCopy(text)
                                val key = ClipMediaHelper.deterministicTextKey("app_clip", text)
                                val sent = app.apiClient.postTextClip(config, text = text, idempotencyKey = key)
                                if (sent.isSuccess) {
                                    showSnackbarMessage("Sent to Shelf")
                                    refreshTrigger += 1
                                } else {
                                    try {
                                        ClipUploadWorker.enqueueText(
                                            context = app,
                                            text = text,
                                            idempotencyKey = key,
                                            pairingId = config.pairingId,
                                        )
                                        showSnackbarMessage("Queued for Shelf")
                                    } catch (_: IllegalArgumentException) {
                                        showSnackbarMessage(resources.getString(R.string.toast_text_too_large))
                                    }
                                }
                            }
                        }
                    }
                },
                onOpenTypeSheet = { showTypeSheet = true },
                onOpenSnap = onOpenSnapCamera,
                onSearchQueryChange = {
                    searchGeneration.incrementAndGet()
                    paginationError = null
                    searchQuery = it
                },
                onToggleExactWords = {
                    searchGeneration.incrementAndGet()
                    paginationError = null
                    exactWordsOnly = !exactWordsOnly
                },
                onFilterChange = { filter ->
                    searchGeneration.incrementAndGet()
                    paginationError = null
                    searchError = null
                    searchCursor = null
                    searchHasMore = false
                    selectedFilterName = filter.name
                    searchItems = searchItems.filter { itemMatchesFilter(it, filter) }
                },
                onSelectItem = { item -> selectedItemId = item.id },
                onLoadMore = { scope.launch { loadSearch(append = true) } },
            )
        }
    }

    if (showTypeSheet) {
        TypeSendSheet(
            text = typedText,
            isSending = isSendingTyped,
            onTextChange = { typedText = it },
            onSend = {
                val text = typedText.trim()
                if (text.isEmpty() || isSendingTyped) return@TypeSendSheet
                scope.launch {
                    if (!ClipMediaHelper.isTextWithinLimit(text)) {
                        showSnackbarMessage(resources.getString(R.string.toast_text_too_large))
                        return@launch
                    }
                    isSendingTyped = true
                    app.clipboardGuard.recordOutgoingCopy(text)
                    val key = ClipMediaHelper.deterministicTextKey("app_typed", text)
                    val sent = app.apiClient.postTextClip(config, text = text, idempotencyKey = key)
                    isSendingTyped = false
                    typedText = ""
                    showTypeSheet = false
                    if (sent.isSuccess) {
                        showSnackbarMessage("Sent to Shelf")
                        refreshTrigger += 1
                    } else {
                        try {
                            ClipUploadWorker.enqueueText(
                                context = app,
                                text = text,
                                idempotencyKey = key,
                                pairingId = config.pairingId,
                            )
                            showSnackbarMessage("Queued for Shelf")
                        } catch (_: IllegalArgumentException) {
                            showSnackbarMessage(resources.getString(R.string.toast_text_too_large))
                        }
                    }
                }
            },
            onDismiss = { showTypeSheet = false },
        )
    }

    val openItem = detailItem
    if (selectedItemId != null && openItem != null) {
        ClipDetailSheet(
            item = openItem,
            config = config,
            isLoadingFull = detailLoading,
            multiDevice = multiDevice,
            onLoadThumb = ::loadThumb,
            onLoadRawImage = ::loadRawImage,
            onDismiss = { selectedItemId = null },
            onAction = { actionItem, action ->
                selectedItemId = null
                performAction(actionItem, action)
            },
            onOpenMember = { member ->
                selectedItemId = member.id
            },
        )
    }

    if (showAgentListenersSheet) {
        AgentListenersSheet(
            hostLabel = hostLabel,
            presenceState = listenerPresence,
            pendingItemId = agentSheetPendingItemId,
            isRefreshing = refreshingListenersCount > 0,
            refreshError = listenerRefreshError,
            onCopyCommand = { cmd ->
                val clipboard = context.getSystemService(ClipboardManager::class.java)
                clipboard?.setPrimaryClip(ClipData.newPlainText("Shelf command", cmd))
                showAgentListenersSheet = false
                agentSheetPendingItemId = null
                agentSheetPendingRequestId = null
                listenerRefreshError = null
                if (clipboard != null) {
                    showSnackbarMessage("Command copied")
                }
            },
            onSaveTriggerAnyway = { pendingId ->
                val retryRequestId = agentSheetPendingRequestId ?: UUID.randomUUID().toString()
                showAgentListenersSheet = false
                agentSheetPendingItemId = null
                agentSheetPendingRequestId = null
                listenerRefreshError = null
                scope.launch {
                    val res = app.apiClient.postTrigger(
                        config = config,
                        action = "ask_agent",
                        itemId = pendingId,
                        requireListener = false,
                        requestId = retryRequestId,
                    )
                    res.fold(
                        onSuccess = { response ->
                            val msg = if (
                                response.activeListenerCount != null &&
                                response.activeListenerCount > 0
                            ) {
                                formatTriggerSentMessage(
                                    response.activeListeners,
                                    response.activeListenerCount,
                                )
                            } else {
                                "Trigger saved for later"
                            }
                            showSnackbarMessage(msg)
                        },
                        onFailure = { err ->
                            if (err is ShelfApiException && (err.statusCode == 404 || err.statusCode == 410)) {
                                markErased(pendingId)
                                showSnackbarMessage("This clip is no longer available")
                            } else {
                                showSnackbarMessage(friendlyNetworkError(err, hostLabel))
                            }
                        },
                    )
                }
            },
            onRefreshListeners = {
                scope.launch { refreshMeStatus(surfaceError = true) }
            },
            onDismiss = {
                showAgentListenersSheet = false
                agentSheetPendingItemId = null
                agentSheetPendingRequestId = null
                listenerRefreshError = null
            },
        )
    }
}

private sealed interface ResolvedText {
    data class Ok(val text: String) : ResolvedText
    data object TooLarge : ResolvedText
    data object Unavailable : ResolvedText
    data object Failed : ResolvedText
}

private const val MAX_ERASED_IDS = 256
private const val THUMB_CACHE_MAX_KIB = 16 * 1024
private const val THUMB_MAX_DIMENSION = 640
private const val RAW_IMAGE_MAX_DIMENSION = 2048
private const val SEARCH_PAGE_SIZE = 25
private const val SNACKBAR_SHORT_TIMEOUT_MS = 3_000L
private const val UNDO_SNACKBAR_TIMEOUT_MS = 5_000L
private const val SCREENSHOT_MODE_WATCH = "watch"
private const val SCREENSHOT_MODE_AUTO = "auto"

private fun decodeBoundedImageBitmap(bytes: ByteArray, maxDim: Int): ImageBitmap? {
    val bounds = BitmapFactory.Options().apply { inJustDecodeBounds = true }
    BitmapFactory.decodeByteArray(bytes, 0, bytes.size, bounds)
    if (bounds.outWidth <= 0 || bounds.outHeight <= 0) return null
    var sample = 1
    val longest = maxOf(bounds.outWidth, bounds.outHeight)
    while ((longest / sample) > maxDim * 2) {
        sample *= 2
    }
    val options = BitmapFactory.Options().apply { inSampleSize = sample }
    return BitmapFactory.decodeByteArray(bytes, 0, bytes.size, options)?.asImageBitmap()
}

private fun itemMatchesFilter(item: InboxItem, filter: FeedFilter): Boolean = when (filter) {
    FeedFilter.ALL -> true
    FeedFilter.SAVED -> item.isSaved
    FeedFilter.CODE -> item.kind.equals("code", ignoreCase = true)
    FeedFilter.LINKS -> item.kind.equals("link", ignoreCase = true)
    FeedFilter.IMAGES -> item.kind.equals("image", ignoreCase = true)
    FeedFilter.FILES -> item.kind.equals("file", ignoreCase = true)
}

private fun areNotificationsGranted(context: Context): Boolean =
    Build.VERSION.SDK_INT < Build.VERSION_CODES.TIRAMISU ||
        ContextCompat.checkSelfPermission(context, Manifest.permission.POST_NOTIFICATIONS) ==
        PackageManager.PERMISSION_GRANTED

private fun openAppNotificationSettings(context: Context) {
    val intent = Intent(Settings.ACTION_APP_NOTIFICATION_SETTINGS).apply {
        putExtra(Settings.EXTRA_APP_PACKAGE, context.packageName)
        if (context !is Activity) {
            addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
        }
    }
    runCatching { context.startActivity(intent) }
}

private fun mediaPermissionForApi(): String =
    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
        Manifest.permission.READ_MEDIA_IMAGES
    } else {
        Manifest.permission.READ_EXTERNAL_STORAGE
    }

private fun readMediaAccessStatus(context: Context): MediaAccessStatus {
    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
        val full = ContextCompat.checkSelfPermission(context, Manifest.permission.READ_MEDIA_IMAGES) ==
            PackageManager.PERMISSION_GRANTED
        if (full) return MediaAccessStatus.FULL
        val partial = ContextCompat.checkSelfPermission(
            context,
            Manifest.permission.READ_MEDIA_VISUAL_USER_SELECTED,
        ) == PackageManager.PERMISSION_GRANTED
        return if (partial) MediaAccessStatus.PARTIAL else MediaAccessStatus.DENIED
    }
    val granted = ContextCompat.checkSelfPermission(context, mediaPermissionForApi()) ==
        PackageManager.PERMISSION_GRANTED
    return if (granted) MediaAccessStatus.FULL else MediaAccessStatus.DENIED
}
