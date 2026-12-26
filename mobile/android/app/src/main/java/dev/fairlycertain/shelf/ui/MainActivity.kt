package dev.fairlycertain.shelf.ui

import android.Manifest
import android.app.Activity
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.graphics.BitmapFactory
import android.os.Build
import android.os.Bundle
import android.provider.Settings
import android.util.LruCache
import android.widget.Toast
import androidx.activity.ComponentActivity
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.SnackbarHostState
import androidx.compose.material3.SnackbarResult
import androidx.compose.material3.Surface
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.ImageBitmap
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalResources
import androidx.core.content.ContextCompat
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.lifecycle.repeatOnLifecycle
import dev.fairlycertain.shelf.BuildConfig
import dev.fairlycertain.shelf.R
import dev.fairlycertain.shelf.ShelfApp
import dev.fairlycertain.shelf.data.ApplyDecision
import dev.fairlycertain.shelf.data.ClipUploadWorker
import dev.fairlycertain.shelf.data.InboxItem
import dev.fairlycertain.shelf.data.ShelfApiException
import dev.fairlycertain.shelf.data.ShelfConfig
import dev.fairlycertain.shelf.data.SseEvent
import dev.fairlycertain.shelf.personal.PersonalFlavourEntry
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.map
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import okhttp3.sse.EventSource
import java.net.URI
import java.util.UUID

class MainActivity : ComponentActivity() {
    private var pendingConfirmationUri by mutableStateOf<String?>(null)
    private var launchIntentConsumed = false

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        enableEdgeToEdge()
        if (savedInstanceState != null) {
            pendingConfirmationUri = savedInstanceState.getString(KEY_PENDING_URI)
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
        outState.putBoolean(KEY_LAUNCH_CONSUMED, launchIntentConsumed)
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        setIntent(intent)
        captureDeepLink(intent)
    }

    private fun captureDeepLink(intent: Intent?) {
        val data = intent?.dataString ?: return
        if (data.isNotBlank()) {
            launchIntentConsumed = true
            pendingConfirmationUri = data
        }
    }

    companion object {
        private const val KEY_PENDING_URI = "pending_confirmation_uri"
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
    onOpenQrScanner: (androidx.activity.result.ActivityResultLauncher<Intent>) -> Unit,
    onOpenSnapCamera: () -> Unit,
) {
    val context = LocalContext.current
    val resources = LocalResources.current
    val scope = rememberCoroutineScope()
    val configState by remember(app) {
        app.credentialsStore.configFlow.map<ShelfConfig?, ConfigLoadState> { ConfigLoadState.Loaded(it) }
    }.collectAsState(initial = ConfigLoadState.Loading)

    var pairingInput by remember { mutableStateOf("") }
    var pairingError by remember { mutableStateOf<String?>(null) }
    var pairingBusy by remember { mutableStateOf(false) }

    suspend fun connectWithRawInput(raw: String, showToastOnErrorWhenPaired: Boolean = false) {
        pairingError = null
        val parsed = PairingDeepLink.resolvePairingInput(
            raw = raw,
            allowLoopbackHttp = BuildConfig.ALLOW_LOOPBACK_HTTP,
        ).getOrElse { err ->
            val msg = err.message ?: "Invalid pairing URL"
            pairingError = msg
            if (showToastOnErrorWhenPaired) {
                Toast.makeText(context, msg, Toast.LENGTH_SHORT).show()
            }
            return
        }

        pairingBusy = true
        val meResult = try {
            app.apiClient.getMe(parsed.baseUrl, parsed.token)
        } finally {
            pairingBusy = false
        }

        meResult.fold(
            onSuccess = { me ->
                val previousConfig = app.credentialsStore.current()
                if (previousConfig != null) {
                    ClipUploadWorker.cancelAllUploads(context)
                }
                val saved = ShelfConfig(
                    baseUrl = parsed.baseUrl,
                    token = parsed.token,
                    deviceName = me.device,
                    capabilities = me.capabilities,
                    maxAgeSecs = me.maxAgeSecs,
                    autoApplyDesktopCopies = true,
                    watchScreenshots = false,
                    autoUploadScreenshots = false,
                    handoffTargetDevice = previousConfig?.handoffTargetDevice?.ifBlank { "MacBook" } ?: "MacBook",
                    backgroundSyncEnabled = previousConfig?.backgroundSyncEnabled ?: true,
                    notifyOnSyncedClips = previousConfig?.notifyOnSyncedClips ?: false,
                    notifyOnHandoffs = previousConfig?.notifyOnHandoffs ?: true,
                    lastEventSeq = 0L,
                    pairingId = UUID.randomUUID().toString(),
                )
                app.credentialsStore.save(saved)
                pairingInput = ""
                pairingError = null
                DirectShareShortcuts.publish(context)
                if (BuildConfig.IS_PERSONAL_FLAVOUR && PersonalFlavourEntry.isPersonalBuild && saved.backgroundSyncEnabled) {
                    PersonalFlavourEntry.startSyncService(context)
                }
            },
            onFailure = { err ->
                val msg = err.message ?: "Could not connect to Shelf"
                pairingError = msg
                if (showToastOnErrorWhenPaired) {
                    Toast.makeText(context, msg, Toast.LENGTH_SHORT).show()
                }
            },
        )
    }

    val qrLauncher = rememberLauncherForActivityResult(
        contract = ActivityResultContracts.StartActivityForResult(),
    ) { result ->
        if (result.resultCode == Activity.RESULT_OK) {
            val scanned = result.data?.getStringExtra(QrScannerActivity.EXTRA_SCANNED_URI)
            if (!scanned.isNullOrBlank()) {
                pairingInput = scanned
                scope.launch { connectWithRawInput(scanned) }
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
                    onPairingInputChange = {
                        pairingInput = it
                        pairingError = null
                    },
                    errorMessage = pairingError,
                    isConnecting = pairingBusy,
                    onScanQr = { onOpenQrScanner(qrLauncher) },
                    onConnect = { scope.launch { connectWithRawInput(pairingInput) } },
                )
            } else {
                ConnectedShelfScreen(
                    app = app,
                    config = config,
                    onOpenSnapCamera = onOpenSnapCamera,
                    onDisconnect = {
                        scope.launch {
                            if (BuildConfig.IS_PERSONAL_FLAVOUR && PersonalFlavourEntry.isPersonalBuild) {
                                PersonalFlavourEntry.stopSyncService(context)
                                PersonalFlavourEntry.syncScreenshotWatcher(context, false)
                            }
                            ClipUploadWorker.cancelAllUploads(context)
                            DirectShareShortcuts.clear(context)
                            app.credentialsStore.clear()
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
                            message = err.message ?: "Invalid pairing URL",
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
    onOpenSnapCamera: () -> Unit,
    onDisconnect: () -> Unit,
) {
    val context = LocalContext.current
    val resources = LocalResources.current
    val lifecycleOwner = LocalLifecycleOwner.current
    val scope = rememberCoroutineScope()
    val snackbarHostState = remember { SnackbarHostState() }
    val isPersonal = BuildConfig.IS_PERSONAL_FLAVOUR && PersonalFlavourEntry.isPersonalBuild

    // Memory-bounded thumbnail cache capped at 16 MiB (entries sized in KiB).
    val thumbCache = remember(config.pairingId) {
        object : LruCache<String, ByteArray>(THUMB_CACHE_MAX_KIB) {
            override fun sizeOf(key: String, value: ByteArray): Int =
                maxOf(1, value.size / 1024)
        }
    }
    var nowItem by remember(config.pairingId) { mutableStateOf<InboxItem?>(null) }
    var nowLoading by remember(config.pairingId) { mutableStateOf(false) }

    var searchQuery by remember(config.pairingId) { mutableStateOf("") }
    var searchMode by remember(config.pairingId) { mutableStateOf("hybrid") }
    var selectedKind by remember(config.pairingId) { mutableStateOf<String?>(null) }
    var searchItems by remember(config.pairingId) { mutableStateOf<List<InboxItem>>(emptyList()) }
    var searchHasMore by remember(config.pairingId) { mutableStateOf(false) }
    var searchCursor by remember(config.pairingId) { mutableStateOf<String?>(null) }
    var searchLoading by remember(config.pairingId) { mutableStateOf(false) }
    var searchError by remember(config.pairingId) { mutableStateOf<String?>(null) }

    var syncStatus by remember(config.pairingId) { mutableStateOf("Connecting…") }
    var tokenRevoked by remember(config.pairingId) { mutableStateOf(false) }
    var liveEventsForbidden by remember(config.pairingId) { mutableStateOf(false) }
    var personalSyncRunning by remember(config.pairingId) {
        mutableStateOf(if (isPersonal) PersonalFlavourEntry.isSyncServiceRunning(context) else false)
    }
    var canUndo by remember { mutableStateOf(app.clipboardBridge.guard.canOfferUndo()) }
    var refreshTrigger by remember { mutableIntStateOf(0) }

    var mediaAccessStatus by remember { mutableStateOf(readMediaAccessStatus(context)) }
    var notificationsGranted by remember { mutableStateOf(areNotificationsGranted(context)) }
    var pendingScreenshotEnableMode by remember { mutableStateOf<String?>(null) }

    var selectedItem by remember(config.pairingId) { mutableStateOf<InboxItem?>(null) }
    var detailItem by remember(config.pairingId) { mutableStateOf<InboxItem?>(null) }
    var detailLoading by remember(config.pairingId) { mutableStateOf(false) }
    var showSettings by remember { mutableStateOf(false) }
    var showTypeSend by remember { mutableStateOf(false) }
    var typedText by remember { mutableStateOf("") }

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

    suspend fun applyScreenshotToggle(mode: String, status: MediaAccessStatus) {
        if (status == MediaAccessStatus.DENIED) {
            snackbarHostState.showSnackbar(resources.getString(R.string.toast_media_permission_needed))
            return
        }
        val enableAuto = mode == SCREENSHOT_MODE_AUTO
        app.credentialsStore.update {
            it.copy(
                backgroundSyncEnabled = true,
                watchScreenshots = true,
                autoUploadScreenshots = if (enableAuto) true else it.autoUploadScreenshots,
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
            snackbarHostState.showSnackbar(resources.getString(R.string.toast_media_permission_partial))
        }
    }

    // Ensure the personal foreground sync service restarts after app updates, process restarts, or reboots.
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
            // Wait briefly for onStartCommand to enter foreground so foreground SSE yields to the service.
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
            scope.launch { applyScreenshotToggle(mode, status) }
        }
    }

    fun requestScreenshotEnable(mode: String) {
        val status = readMediaAccessStatus(context)
        mediaAccessStatus = status
        if (status == MediaAccessStatus.FULL) {
            scope.launch { applyScreenshotToggle(mode, status) }
        } else {
            pendingScreenshotEnableMode = mode
            mediaPermissionLauncher.launch(mediaPermissionForApi())
        }
    }

    // Refresh runtime permission status when returning from system Settings.
    DisposableEffect(lifecycleOwner, context) {
        val observer = LifecycleEventObserver { _, event ->
            if (event == Lifecycle.Event.ON_RESUME) {
                mediaAccessStatus = readMediaAccessStatus(context)
                notificationsGranted = areNotificationsGranted(context)
                if (isPersonal) {
                    personalSyncRunning = PersonalFlavourEntry.isSyncServiceRunning(context)
                }
            }
        }
        lifecycleOwner.lifecycle.addObserver(observer)
        onDispose { lifecycleOwner.lifecycle.removeObserver(observer) }
    }

    suspend fun loadNow() {
        if (!config.hasCapability("now:read")) return
        nowLoading = true
        val res = app.apiClient.getNow(config)
        nowLoading = false
        res.fold(
            onSuccess = {
                nowItem = it.item
                tokenRevoked = false
            },
            onFailure = { err ->
                if (err is ShelfApiException && err.isUnauthorized) {
                    tokenRevoked = true
                }
            },
        )
    }

    suspend fun loadSearch(append: Boolean = false) {
        if (!config.hasCapability("search:read")) return
        searchLoading = true
        if (!append) searchError = null
        val res = app.apiClient.search(
            config = config,
            query = searchQuery.trim(),
            kind = selectedKind,
            mode = searchMode,
            limit = 25,
            cursor = if (append) searchCursor else null,
        )
        searchLoading = false
        res.fold(
            onSuccess = { resp ->
                searchItems = if (append) {
                    (searchItems + resp.items).distinctBy { it.id }
                } else {
                    resp.items
                }
                searchHasMore = resp.hasMore
                searchCursor = resp.nextCursor
                tokenRevoked = false
            },
            onFailure = { err ->
                if (err is ShelfApiException && err.isUnauthorized) {
                    tokenRevoked = true
                } else if (err is ShelfApiException && err.isForbidden && !append) {
                    searchError = "Search isn't enabled for this token."
                } else if (!append) {
                    searchError = err.message ?: "Failed to load history"
                }
            },
        )
    }

    suspend fun copyItem(item: InboxItem) {
        val textToCopy = if (item.truncated || (item.text.isNullOrBlank() && item.kind != "image")) {
            val fetched = app.apiClient.getItem(config, item.id).getOrNull()
            fetched?.text ?: fetched?.previewText ?: item.text ?: item.previewText
        } else {
            item.text ?: item.previewText
        }
        if (textToCopy.isBlank()) {
            snackbarHostState.showSnackbar("No text content to copy")
            return
        }
        val decision = app.clipboardBridge.applyFromShelf(item.id, textToCopy, force = true)
        canUndo = app.clipboardBridge.guard.canOfferUndo()
        if (decision is ApplyDecision.WriteFailed) {
            snackbarHostState.showSnackbar(resources.getString(R.string.toast_clipboard_write_failed))
            return
        }
        val result = snackbarHostState.showSnackbar(
            message = resources.getString(R.string.toast_copied),
            actionLabel = if (canUndo) "Undo" else null,
            withDismissAction = true,
        )
        if (result == SnackbarResult.ActionPerformed) {
            val restored = app.clipboardBridge.undoLastApply()
            canUndo = app.clipboardBridge.guard.canOfferUndo()
            snackbarHostState.showSnackbar(
                if (restored) "Restored previous clipboard" else "Clipboard already changed",
            )
        }
    }

    suspend fun loadThumb(itemId: String): ImageBitmap? {
        thumbCache.get(itemId)?.let { cachedBytes ->
            val decoded = withContext(Dispatchers.Default) {
                BitmapFactory.decodeByteArray(cachedBytes, 0, cachedBytes.size)?.asImageBitmap()
            }
            if (decoded != null) return decoded
            thumbCache.remove(itemId)
        }
        val bytes = app.apiClient.getThumbBytes(config, itemId).getOrNull() ?: return null
        val bitmap = withContext(Dispatchers.Default) {
            BitmapFactory.decodeByteArray(bytes, 0, bytes.size)?.asImageBitmap()
        } ?: return null
        thumbCache.put(itemId, bytes)
        return bitmap
    }

    suspend fun handleIncomingStoredEvent(itemId: String) {
        if (!config.autoApplyDesktopCopies) return
        val item = app.apiClient.getItem(config, itemId).getOrNull() ?: return
        val text = item.text ?: return
        if (text.isEmpty() || item.kind == "image") return
        val decision = app.clipboardBridge.applyFromShelf(item.id, text, force = false)
        canUndo = app.clipboardBridge.guard.canOfferUndo()
        when (decision) {
            ApplyDecision.ApplySilently -> {
                val res = snackbarHostState.showSnackbar(
                    message = "Copied from ${item.fromDevice ?: "Shelf"}",
                    actionLabel = if (canUndo) "Undo" else null,
                )
                if (res == SnackbarResult.ActionPerformed) {
                    val restored = app.clipboardBridge.undoLastApply()
                    canUndo = app.clipboardBridge.guard.canOfferUndo()
                    snackbarHostState.showSnackbar(
                        if (restored) "Restored previous clipboard" else "Clipboard already changed",
                    )
                }
            }
            is ApplyDecision.ConfirmNotification -> {
                val res = snackbarHostState.showSnackbar(
                    message = "New clip from ${item.fromDevice ?: "Shelf"}",
                    actionLabel = "Copy",
                )
                if (res == SnackbarResult.ActionPerformed) {
                    val forced = app.clipboardBridge.applyFromShelf(item.id, text, force = true)
                    canUndo = app.clipboardBridge.guard.canOfferUndo()
                    snackbarHostState.showSnackbar(
                        if (forced is ApplyDecision.WriteFailed) {
                            resources.getString(R.string.toast_clipboard_write_failed)
                        } else {
                            resources.getString(R.string.toast_copied)
                        },
                    )
                }
            }
            is ApplyDecision.WriteFailed -> {
                snackbarHostState.showSnackbar(resources.getString(R.string.toast_clipboard_write_failed))
            }
            ApplyDecision.SkipEcho -> Unit
        }
    }

    suspend fun handleLiveEvent(
        event: SseEvent,
        sourceIsService: Boolean,
        scheduleRefresh: () -> Unit,
    ) {
        when (event.eventType) {
            "reset" -> {
                if (!sourceIsService) {
                    val resetSeq = event.currentSeq ?: 0L
                    app.credentialsStore.update { it.copy(lastEventSeq = resetSeq) }
                }
                scheduleRefresh()
            }
            "erased" -> {
                if (!sourceIsService && event.seq != null) {
                    app.credentialsStore.update { cur ->
                        if (event.seq > cur.lastEventSeq) cur.copy(lastEventSeq = event.seq) else cur
                    }
                }
                val erasedId = event.itemId
                if (!erasedId.isNullOrBlank()) {
                    if (nowItem?.id == erasedId) {
                        nowItem = null
                    }
                    searchItems = searchItems.filterNot { it.id == erasedId }
                }
                scheduleRefresh()
            }
            "used" -> {
                if (!sourceIsService && event.seq != null) {
                    app.credentialsStore.update { cur ->
                        if (event.seq > cur.lastEventSeq) cur.copy(lastEventSeq = event.seq) else cur
                    }
                }
                scheduleRefresh()
            }
            "stored", "handoff_offered" -> {
                if (!sourceIsService && event.seq != null) {
                    app.credentialsStore.update { cur ->
                        if (event.seq > cur.lastEventSeq) cur.copy(lastEventSeq = event.seq) else cur
                    }
                }
                scheduleRefresh()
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

    // Refresh Now on start and manual refresh
    LaunchedEffect(config.baseUrl, config.token, config.pairingId, refreshTrigger) {
        loadNow()
    }

    // Load search on start, manual refresh, filter changes, and debounced query edits
    LaunchedEffect(config.baseUrl, config.token, config.pairingId, refreshTrigger, searchQuery, searchMode, selectedKind) {
        if (searchQuery.isNotBlank()) {
            delay(220L)
        }
        loadSearch(append = false)
    }

    // Load full clip when detail sheet opens for a truncated item
    LaunchedEffect(selectedItem?.id) {
        val current = selectedItem
        if (current == null) {
            detailItem = null
            detailLoading = false
            return@LaunchedEffect
        }
        detailItem = current
        if (current.truncated || (current.text == null && current.kind != "image")) {
            detailLoading = true
            app.apiClient.getItem(config, current.id).onSuccess { full ->
                detailItem = full
            }
            detailLoading = false
        }
    }

    // Always collect app.liveEvents while active so background ShelfSyncService events refresh UI immediately.
    LaunchedEffect(app, config.pairingId, lifecycleOwner) {
        var serviceRefreshJob: Job? = null
        lifecycleOwner.lifecycle.repeatOnLifecycle(Lifecycle.State.STARTED) {
            app.liveEvents.collect { event ->
                syncStatus = "Live"
                handleLiveEvent(
                    event = event,
                    sourceIsService = true,
                    scheduleRefresh = {
                        serviceRefreshJob?.cancel()
                        serviceRefreshJob = scope.launch {
                            delay(120L)
                            loadNow()
                            loadSearch(append = false)
                        }
                    },
                )
            }
        }
    }

    // Lifecycle-aware foreground SSE connection (only when permitted and ShelfSyncService is not owning it).
    DisposableEffect(
        config.baseUrl,
        config.token,
        config.pairingId,
        config.autoApplyDesktopCopies,
        config.capabilities,
        personalSyncRunning,
        lifecycleOwner,
    ) {
        val canSubscribe = config.hasCapability("events:subscribe")
        var activeSource: EventSource? = null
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

        fun scheduleForegroundRefresh() {
            eventRefreshJob?.cancel()
            eventRefreshJob = scope.launch {
                delay(120L)
                loadNow()
                loadSearch(append = false)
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
                val source = app.apiClient.openEventsStream(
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
                            syncStatus = "Token revoked"
                        }
                    },
                    onFailure = {
                        scope.launch {
                            if (!started) return@launch
                            syncStatus = "Reconnecting…"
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
                            syncStatus = "Live updates disabled for this token"
                        }
                    },
                )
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
                    startStream()
                }
                Lifecycle.Event.ON_STOP -> {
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

    ShelfMainScaffold(
        config = config,
        snackbarHostState = snackbarHostState,
        tokenRevoked = tokenRevoked,
        liveEventsForbidden = liveEventsForbidden,
        nowItem = nowItem,
        nowLoading = nowLoading,
        canUndo = canUndo,
        showTypeSend = showTypeSend,
        typedText = typedText,
        searchQuery = searchQuery,
        searchMode = searchMode,
        selectedKind = selectedKind,
        searchItems = searchItems,
        searchLoading = searchLoading,
        searchError = searchError,
        searchHasMore = searchHasMore,
        onLoadThumb = ::loadThumb,
        onOpenSnap = onOpenSnapCamera,
        onOpenSettings = { showSettings = true },
        onRefresh = { refreshTrigger += 1 },
        onReconnect = onDisconnect,
        onCopyItem = { item -> scope.launch { copyItem(item) } },
        onUndo = {
            scope.launch {
                val restored = app.clipboardBridge.undoLastApply()
                canUndo = app.clipboardBridge.guard.canOfferUndo()
                snackbarHostState.showSnackbar(
                    if (restored) "Restored previous clipboard" else "Clipboard already changed",
                )
            }
        },
        onAskAgent = { item ->
            scope.launch {
                val res = app.apiClient.postTrigger(config, action = "ask_agent", itemId = item.id)
                snackbarHostState.showSnackbar(
                    if (res.isSuccess) "Sent to agent" else (res.exceptionOrNull()?.message ?: "Trigger failed"),
                )
            }
        },
        onSendClipboard = {
            scope.launch {
                val board = app.clipboardBridge.snapshotBoard(readCurrentText = true)
                when {
                    board.isSensitive -> snackbarHostState.showSnackbar("Sensitive clipboard skipped")
                    board.isFromShelf -> snackbarHostState.showSnackbar("Already on Shelf")
                    board.currentText.isNullOrBlank() -> snackbarHostState.showSnackbar("Clipboard is empty")
                    !ClipMediaHelper.isTextWithinLimit(board.currentText) -> {
                        snackbarHostState.showSnackbar(resources.getString(R.string.toast_text_too_large))
                    }
                    app.clipboardGuard.shouldSuppressOutgoingCapture(
                        board.currentText,
                        isSensitive = false,
                        isFromShelf = false,
                    ) -> snackbarHostState.showSnackbar("Already on Shelf")
                    else -> {
                        val text = board.currentText
                        app.clipboardGuard.recordOutgoingCopy(text)
                        val key = ClipMediaHelper.deterministicTextKey("app_clip", text)
                        val sent = app.apiClient.postTextClip(config, text = text, idempotencyKey = key)
                        if (sent.isSuccess) {
                            snackbarHostState.showSnackbar("Sent to Shelf")
                            refreshTrigger += 1
                        } else {
                            try {
                                ClipUploadWorker.enqueueText(
                                    context = app,
                                    text = text,
                                    idempotencyKey = key,
                                    pairingId = config.pairingId,
                                )
                                snackbarHostState.showSnackbar("Queued for Shelf")
                            } catch (_: IllegalArgumentException) {
                                snackbarHostState.showSnackbar(resources.getString(R.string.toast_text_too_large))
                            }
                        }
                    }
                }
            }
        },
        onToggleTypeSend = { showTypeSend = !showTypeSend },
        onTypedTextChange = { typedText = it },
        onSendTypedText = {
            val text = typedText.trim()
            if (text.isNotEmpty()) {
                scope.launch {
                    if (!ClipMediaHelper.isTextWithinLimit(text)) {
                        snackbarHostState.showSnackbar(resources.getString(R.string.toast_text_too_large))
                        return@launch
                    }
                    app.clipboardGuard.recordOutgoingCopy(text)
                    val key = ClipMediaHelper.deterministicTextKey("app_typed", text)
                    typedText = ""
                    showTypeSend = false
                    val sent = app.apiClient.postTextClip(config, text = text, idempotencyKey = key)
                    if (sent.isSuccess) {
                        snackbarHostState.showSnackbar("Sent to Shelf")
                        refreshTrigger += 1
                    } else {
                        try {
                            ClipUploadWorker.enqueueText(
                                context = app,
                                text = text,
                                idempotencyKey = key,
                                pairingId = config.pairingId,
                            )
                            snackbarHostState.showSnackbar("Queued for Shelf")
                        } catch (_: IllegalArgumentException) {
                            snackbarHostState.showSnackbar(resources.getString(R.string.toast_text_too_large))
                        }
                    }
                }
            }
        },
        onSearchQueryChange = { searchQuery = it },
        onSearchModeChange = { searchMode = it },
        onKindChange = { selectedKind = it },
        onSelectItem = { selectedItem = it },
        onLoadMore = { scope.launch { loadSearch(append = true) } },
    )

    if (selectedItem != null) {
        val currentDetail = detailItem ?: selectedItem!!
        val handoffTarget = config.handoffTargetDevice.ifBlank { "MacBook" }
        ClipDetailSheet(
            item = currentDetail,
            isLoadingFull = detailLoading,
            canTrigger = config.hasCapability("trigger"),
            canHandoff = config.hasCapability("handoff:offer"),
            handoffTarget = handoffTarget,
            onLoadThumb = ::loadThumb,
            onDismiss = { selectedItem = null },
            onCopy = {
                scope.launch {
                    copyItem(currentDetail)
                    selectedItem = null
                }
            },
            onHandToMac = {
                scope.launch {
                    val res = app.apiClient.postHandoff(
                        config = config,
                        itemId = currentDetail.id,
                        toDevice = handoffTarget,
                    )
                    snackbarHostState.showSnackbar(
                        if (res.isSuccess) "Handed off to $handoffTarget" else (res.exceptionOrNull()?.message ?: "Handoff failed"),
                    )
                    selectedItem = null
                }
            },
            onAskAgent = {
                scope.launch {
                    val res = app.apiClient.postTrigger(config, action = "ask_agent", itemId = currentDetail.id)
                    snackbarHostState.showSnackbar(
                        if (res.isSuccess) "Sent to agent" else (res.exceptionOrNull()?.message ?: "Trigger failed"),
                    )
                    selectedItem = null
                }
            },
        )
    }

    if (showSettings) {
        SettingsSheet(
            config = config,
            syncStatus = syncStatus,
            mediaAccessStatus = mediaAccessStatus,
            notificationsGranted = notificationsGranted,
            onDismiss = { showSettings = false },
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
                if (enabled) {
                    maybeRequestNotificationsPermission()
                }
            },
            onToggleNotifyHandoffs = { enabled ->
                scope.launch {
                    app.credentialsStore.update { it.copy(notifyOnHandoffs = enabled) }
                }
                if (enabled) {
                    maybeRequestNotificationsPermission()
                }
            },
            onToggleWatchScreenshots = { enabled ->
                if (enabled) {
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
            onToggleAutoScreenshots = { enabled ->
                if (enabled) {
                    requestScreenshotEnable(SCREENSHOT_MODE_AUTO)
                } else {
                    scope.launch {
                        var keepWatching = false
                        app.credentialsStore.update {
                            keepWatching = it.watchScreenshots
                            it.copy(autoUploadScreenshots = false)
                        }
                        ClipUploadWorker.cancelAutoScreenshotUploads(context)
                        if (isPersonal) {
                            PersonalFlavourEntry.syncScreenshotWatcher(
                                context = context,
                                enabled = keepWatching,
                            )
                        }
                    }
                }
            },
            onHandoffTargetChange = { target ->
                scope.launch {
                    app.credentialsStore.update {
                        it.copy(handoffTargetDevice = target.ifBlank { "MacBook" })
                    }
                }
            },
            onOpenImeSettings = {
                if (isPersonal) {
                    PersonalFlavourEntry.openImeSettings(context)
                }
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
}

private const val THUMB_CACHE_MAX_KIB = 16 * 1024
private const val SCREENSHOT_MODE_WATCH = "watch"
private const val SCREENSHOT_MODE_AUTO = "auto"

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
