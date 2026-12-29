package dev.fairlycertain.shelf.ui

import android.Manifest
import android.app.Activity
import android.content.Context
import android.os.Build
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ColumnScope
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.consumeWindowInsets
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.navigationBars
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.layout.windowInsetsPadding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.selectable
import androidx.compose.foundation.selection.selectableGroup
import androidx.compose.foundation.selection.toggleable
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.rounded.ArrowBack
import androidx.compose.material.icons.rounded.ChevronRight
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.RadioButton
import androidx.compose.material3.Scaffold
import androidx.compose.material3.SnackbarHost
import androidx.compose.material3.SnackbarHostState
import androidx.compose.material3.Surface
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TopAppBar
import androidx.compose.material3.TopAppBarDefaults
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.alpha
import androidx.compose.ui.input.nestedscroll.nestedScroll
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.core.app.ActivityCompat
import dev.fairlycertain.shelf.BuildConfig
import dev.fairlycertain.shelf.data.HostHealthSnapshot
import dev.fairlycertain.shelf.data.HostHealthTracker
import dev.fairlycertain.shelf.data.HostStatus
import dev.fairlycertain.shelf.data.ShelfConfig
import dev.fairlycertain.shelf.data.ShelfHostEndpoint
import dev.fairlycertain.shelf.data.SyncServiceStatus
import dev.fairlycertain.shelf.personal.PersonalFlavourEntry

internal enum class MediaAccessStatus {
    FULL,
    PARTIAL,
    DENIED,
}

private const val SETTINGS_UI_PREFS = "shelf_ui_prefs"
private const val KEY_ASKED_NOTIFICATIONS_ONCE = "asked_notifications_once"

private enum class ScreenshotModeOption(
    val label: String,
    val note: String?,
) {
    OFF(
        label = "Off",
        note = null,
    ),
    ASK(
        label = "Ask first",
        note = "Asks before each upload. Also turns on Stay connected.",
    ),
    AUTO(
        label = "Send automatically",
        note = "Sends new screenshots right away. Also turns on Stay connected.",
    ),
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
internal fun SettingsScreen(
    config: ShelfConfig,
    snackbarHostState: SnackbarHostState,
    syncStatus: String,
    hostHealth: Map<String, HostHealthSnapshot>,
    serviceSyncStatus: SyncServiceStatus,
    isTestingConnection: Boolean,
    knownDevices: List<String>,
    listenerPresence: ListenerPresenceState,
    mediaAccessStatus: MediaAccessStatus,
    notificationsGranted: Boolean,
    imeEnabled: Boolean,
    onBack: () -> Unit,
    onOpenAgentListeners: () -> Unit,
    onAddBackupHost: () -> Unit,
    onSwitchHost: (String) -> Unit,
    onRemoveHost: (String) -> Unit,
    onTestConnections: () -> Unit,
    onCopyDiagnostics: () -> Unit,
    onToggleAutoApply: (Boolean) -> Unit,
    onTogglePersonalSync: (Boolean) -> Unit,
    onToggleNotifySyncedClips: (Boolean) -> Unit,
    onToggleNotifyHandoffs: (Boolean) -> Unit,
    onSelectScreenshotMode: (watch: Boolean, autoUpload: Boolean) -> Unit,
    onHandoffTargetChange: (String) -> Unit,
    onOpenImeSettings: () -> Unit,
    onRequestNotifications: () -> Unit,
    onOpenNotificationSettings: () -> Unit,
    onDisconnect: () -> Unit,
) {
    val isPersonal = BuildConfig.IS_PERSONAL_FLAVOUR && PersonalFlavourEntry.isPersonalBuild
    val highContrast = LocalHighContrast.current
    val groupBorder = if (highContrast) {
        BorderStroke(1.dp, MaterialTheme.colorScheme.outline)
    } else {
        null
    }

    val context = LocalContext.current
    val uiPrefs = remember(context) {
        context.applicationContext.getSharedPreferences(SETTINGS_UI_PREFS, Context.MODE_PRIVATE)
    }
    var showHandoffDialog by rememberSaveable { mutableStateOf(false) }
    var showScreenshotDialog by rememberSaveable { mutableStateOf(false) }
    var showDisconnectDialog by rememberSaveable { mutableStateOf(false) }
    var hostPendingRemove by rememberSaveable { mutableStateOf<String?>(null) }
    var askedNotificationsOnce by remember {
        mutableStateOf(uiPrefs.getBoolean(KEY_ASKED_NOTIFICATIONS_ONCE, false))
    }

    val scrollBehavior = TopAppBarDefaults.pinnedScrollBehavior()
    val friendlyHost = remember(config.baseUrl) {
        friendlyHostDisplay(config.baseUrl)
    }
    val allHosts = remember(config.baseUrl, config.backupHosts) {
        config.allHosts()
    }
    val historyLabel = remember(config.maxAgeSecs) {
        when (val secs = config.maxAgeSecs) {
            null -> "Everything"
            86_400L -> "Last 24 hours, plus saved clips"
            else -> "Last ${secs / 3600L} hours, plus saved clips"
        }
    }
    val connectionSummary = remember(syncStatus) {
        when {
            syncStatus.isBlank() ||
                syncStatus.equals("Live", ignoreCase = true) ||
                syncStatus.equals("Connected", ignoreCase = true) -> "Connected"
            else -> syncStatus
        }
    }
    val currentHandoffTarget = config.handoffTargetDevice.ifBlank { "MacBook" }
    val missingCapabilityMessages = remember(config.capabilities) {
        buildList {
            if (!config.hasCapability("search:read")) {
                add("This pairing can't search history. Pair again to add it.")
            }
            if (!config.hasCapability("clip:write")) {
                add("This pairing can't send clips. Pair again to add it.")
            }
            if (!config.hasCapability("now:read")) {
                add("This pairing can't view the latest clip. Pair again to add it.")
            }
        }
    }
    val currentScreenshotMode = when {
        config.autoUploadScreenshots -> ScreenshotModeOption.AUTO
        config.watchScreenshots -> ScreenshotModeOption.ASK
        else -> ScreenshotModeOption.OFF
    }

    Scaffold(
        modifier = Modifier.nestedScroll(scrollBehavior.nestedScrollConnection),
        snackbarHost = { SnackbarHost(hostState = snackbarHostState) },
        topBar = {
            Column {
                TopAppBar(
                    title = {
                        Text(
                            text = "Settings",
                            style = MaterialTheme.typography.titleLarge,
                        )
                    },
                    navigationIcon = {
                        IconButton(onClick = onBack) {
                            Icon(
                                imageVector = Icons.AutoMirrored.Rounded.ArrowBack,
                                contentDescription = "Back",
                            )
                        }
                    },
                    colors = TopAppBarDefaults.topAppBarColors(
                        containerColor = MaterialTheme.colorScheme.background,
                        scrolledContainerColor = MaterialTheme.colorScheme.surfaceContainer,
                        titleContentColor = MaterialTheme.colorScheme.onBackground,
                        navigationIconContentColor = MaterialTheme.colorScheme.onBackground,
                    ),
                    scrollBehavior = scrollBehavior,
                )
                if (scrollBehavior.state.overlappedFraction > 0.01f) {
                    HorizontalDivider(
                        thickness = 1.dp,
                        color = MaterialTheme.colorScheme.outlineVariant,
                    )
                }
            }
        },
        containerColor = MaterialTheme.colorScheme.background,
        contentWindowInsets = WindowInsets.navigationBars,
    ) { innerPadding ->
        Box(
            modifier = Modifier
                .fillMaxSize()
                .consumeWindowInsets(innerPadding),
            contentAlignment = Alignment.TopCenter,
        ) {
            LazyColumn(
                modifier = Modifier
                    .fillMaxSize()
                    .widthIn(max = 640.dp)
                    .imePadding(),
                contentPadding = PaddingValues(
                    start = 16.dp,
                    end = 16.dp,
                    top = innerPadding.calculateTopPadding() + 8.dp,
                    bottom = innerPadding.calculateBottomPadding() + 24.dp,
                ),
                verticalArrangement = Arrangement.spacedBy(16.dp),
            ) {
                item(key = "connection") {
                    SettingsSection(
                        title = "Connection",
                        border = groupBorder,
                    ) {
                        allHosts.forEachIndexed { index, endpoint ->
                            if (index > 0) {
                                SettingsDivider()
                            }
                            val isActive = index == 0
                            val hostDisplay = remember(endpoint.baseUrl) {
                                friendlyHostDisplay(endpoint.baseUrl)
                            }
                            val snap = hostHealth[HostHealthTracker.normalizeHostUrl(endpoint.baseUrl)]
                            val hostStatusText = formatHostStatusLine(
                                isActive = isActive,
                                activeSummary = connectionSummary,
                                snap = snap,
                                syncStatus = if (isActive) serviceSyncStatus else null,
                            )
                            val errorLine = snap?.takeIf {
                                it.status == HostStatus.UNREACHABLE ||
                                    it.status == HostStatus.UNAUTHORIZED ||
                                    it.status == HostStatus.DEGRADED
                            }?.let { failed ->
                                failed.lastErrorSummary ?: failed.lastErrorDetail
                            } ?: if (isActive) serviceSyncStatus.lastErrorSummary else null

                            HostConnectionRow(
                                displayName = hostDisplay.displayName,
                                rawAddress = hostDisplay.rawAddress,
                                statusLine = hostStatusText,
                                errorDetail = errorLine,
                                isActive = isActive,
                                canRemove = allHosts.size > 1,
                                onUse = { onSwitchHost(endpoint.baseUrl) },
                                onRemove = { hostPendingRemove = endpoint.baseUrl },
                            )
                        }
                        SettingsDivider()
                        SettingsNavRow(
                            title = "Add backup computer",
                            subtitle = if (allHosts.size == 1) {
                                "Pair a second computer so Shelf switches over automatically if this one is offline"
                            } else {
                                "Add another computer for automatic failover"
                            },
                            value = null,
                            onClick = onAddBackupHost,
                        )
                        SettingsDivider()
                        SettingsNavRow(
                            title = if (isTestingConnection) "Testing connection…" else "Test connection",
                            subtitle = if (allHosts.size > 1) {
                                "Check all ${allHosts.size} paired computers now"
                            } else {
                                "Check ${friendlyHost.displayName} now"
                            },
                            value = null,
                            onClick = { if (!isTestingConnection) onTestConnections() },
                        )
                        SettingsDivider()
                        SettingsNavRow(
                            title = "Copy diagnostics",
                            subtitle = "Copies redacted connection status and recent errors",
                            value = null,
                            onClick = onCopyDiagnostics,
                        )
                        SettingsDivider()
                        SettingsInfoRow(
                            headline = "This phone",
                            supporting = config.deviceName.ifBlank { "Unnamed" },
                        )
                        SettingsDivider()
                        SettingsInfoRow(
                            headline = "History",
                            supporting = historyLabel,
                        )
                        if (config.hasCapability("trigger")) {
                            SettingsDivider()
                            SettingsNavRow(
                                title = "Agent listeners",
                                subtitle = null,
                                value = formatAgentListenersSummary(listenerPresence),
                                onClick = onOpenAgentListeners,
                            )
                        }
                        missingCapabilityMessages.forEach { warning ->
                            SettingsDivider()
                            Text(
                                text = warning,
                                style = MaterialTheme.typography.bodySmall,
                                color = MaterialTheme.colorScheme.error,
                                modifier = Modifier
                                    .fillMaxWidth()
                                    .padding(horizontal = 16.dp, vertical = 12.dp),
                            )
                        }
                    }
                }

                item(key = "clipboard") {
                    SettingsSection(
                        title = "Clipboard",
                        border = groupBorder,
                    ) {
                        SettingsSwitchRow(
                            title = "Copy desktop clips to this phone",
                            subtitle = if (isPersonal) {
                                "Updates clipboard while Shelf is open. In the background, Shelf offers a Copy button instead."
                            } else {
                                "Updates your clipboard while Shelf is open. Skips sensitive clips."
                            },
                            checked = config.autoApplyDesktopCopies,
                            enabled = true,
                            onCheckedChange = onToggleAutoApply,
                        )
                        SettingsDivider()
                        SettingsNavRow(
                            title = "Hand clips to",
                            subtitle = null,
                            value = currentHandoffTarget,
                            onClick = { showHandoffDialog = true },
                        )
                    }
                }

                if (isPersonal) {
                    if (!notificationsGranted) {
                        item(key = "notifications_off") {
                            val shouldShowRationale = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                                (context as? Activity)?.let { activity ->
                                    ActivityCompat.shouldShowRequestPermissionRationale(
                                        activity,
                                        Manifest.permission.POST_NOTIFICATIONS,
                                    )
                                } ?: false
                            } else {
                                false
                            }
                            val showAllowButton = Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU &&
                                (!askedNotificationsOnce || shouldShowRationale)

                            SettingsSection(
                                title = "Notifications",
                                border = groupBorder,
                            ) {
                                Column(
                                    modifier = Modifier
                                        .fillMaxWidth()
                                        .padding(horizontal = 16.dp, vertical = 14.dp),
                                    verticalArrangement = Arrangement.spacedBy(10.dp),
                                ) {
                                    Text(
                                        text = "Notifications are off",
                                        style = MaterialTheme.typography.titleMedium,
                                        color = MaterialTheme.colorScheme.onSurface,
                                    )
                                    Text(
                                        text = "Allow notifications for connection status, clips handed to you, and screenshot prompts.",
                                        style = MaterialTheme.typography.bodySmall,
                                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                                    )
                                    if (showAllowButton) {
                                        Button(
                                            onClick = {
                                                askedNotificationsOnce = true
                                                uiPrefs.edit().putBoolean(KEY_ASKED_NOTIFICATIONS_ONCE, true).apply()
                                                onRequestNotifications()
                                            },
                                        ) {
                                            Text("Allow")
                                        }
                                    } else {
                                        Button(onClick = onOpenNotificationSettings) {
                                            Text("Open settings")
                                        }
                                    }
                                }
                            }
                        }
                    }

                    item(key = "background") {
                        SettingsSection(
                            title = "Background",
                            border = groupBorder,
                        ) {
                            SettingsSwitchRow(
                                title = "Stay connected when Shelf is closed",
                                subtitle = "Keeps live sync running in the background",
                                checked = config.backgroundSyncEnabled,
                                enabled = true,
                                onCheckedChange = onTogglePersonalSync,
                            )
                            SettingsDivider()
                            SettingsSwitchRow(
                                title = "Show desktop clips",
                                subtitle = "Quiet notice when a desktop clip arrives",
                                checked = config.notifyOnSyncedClips,
                                enabled = config.backgroundSyncEnabled,
                                onCheckedChange = onToggleNotifySyncedClips,
                            )
                            SettingsDivider()
                            SettingsSwitchRow(
                                title = "Show clips handed to me",
                                subtitle = "Alert when a clip is handed to this phone",
                                checked = config.notifyOnHandoffs,
                                enabled = config.backgroundSyncEnabled,
                                onCheckedChange = onToggleNotifyHandoffs,
                            )
                        }
                    }

                    item(key = "screenshots") {
                        SettingsSection(
                            title = "Screenshots",
                            border = groupBorder,
                        ) {
                            val screenshotWarning = when (mediaAccessStatus) {
                                MediaAccessStatus.PARTIAL ->
                                    "Limited photo access granted. Some new screenshots may be missed."
                                MediaAccessStatus.DENIED -> if (currentScreenshotMode != ScreenshotModeOption.OFF) {
                                    "Photo access is required to watch new screenshots."
                                } else {
                                    null
                                }
                                MediaAccessStatus.FULL -> null
                            }
                            SettingsNavRow(
                                title = "New screenshots",
                                subtitle = screenshotWarning,
                                subtitleIsError = mediaAccessStatus == MediaAccessStatus.DENIED &&
                                    currentScreenshotMode != ScreenshotModeOption.OFF,
                                value = currentScreenshotMode.label,
                                onClick = { showScreenshotDialog = true },
                            )
                        }
                    }

                    item(key = "keyboard") {
                        SettingsSection(
                            title = "Keyboard",
                            border = groupBorder,
                        ) {
                            SettingsNavRow(
                                title = "Shelf keyboard",
                                subtitle = "Paste recent Shelf clips from any app",
                                value = if (imeEnabled) "On" else "Off",
                                onClick = onOpenImeSettings,
                            )
                        }
                    }

                    if (notificationsGranted) {
                        item(key = "notifications") {
                            SettingsSection(
                                title = "Notifications",
                                border = groupBorder,
                            ) {
                                SettingsNavRow(
                                    title = "Notification settings",
                                    subtitle = null,
                                    value = null,
                                    onClick = onOpenNotificationSettings,
                                )
                            }
                        }
                    }
                }

                item(key = "disconnect") {
                    Column(
                        modifier = Modifier.fillMaxWidth(),
                        verticalArrangement = Arrangement.spacedBy(16.dp),
                    ) {
                        Surface(
                            color = MaterialTheme.colorScheme.surfaceContainer,
                            shape = RoundedCornerShape(12.dp),
                            border = groupBorder,
                            modifier = Modifier.fillMaxWidth(),
                        ) {
                            Box(
                                modifier = Modifier
                                    .fillMaxWidth()
                                    .clickable(
                                        role = Role.Button,
                                        onClick = { showDisconnectDialog = true },
                                    )
                                    .heightIn(min = 52.dp)
                                    .padding(horizontal = 16.dp, vertical = 14.dp),
                                contentAlignment = Alignment.CenterStart,
                            ) {
                                Text(
                                    text = "Disconnect",
                                    style = MaterialTheme.typography.titleMedium,
                                    color = MaterialTheme.colorScheme.error,
                                )
                            }
                        }

                        Text(
                            text = "Shelf ${BuildConfig.VERSION_NAME}",
                            style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                            textAlign = TextAlign.Center,
                            modifier = Modifier
                                .fillMaxWidth()
                                .windowInsetsPadding(WindowInsets(0, 0, 0, 0)),
                        )
                    }
                }
            }
        }
    }

    if (showHandoffDialog) {
        HandoffTargetDialog(
            currentTarget = currentHandoffTarget,
            knownDevices = knownDevices,
            onSave = { target ->
                showHandoffDialog = false
                onHandoffTargetChange(target)
            },
            onDismiss = { showHandoffDialog = false },
        )
    }

    if (showScreenshotDialog) {
        ScreenshotModeDialog(
            currentMode = currentScreenshotMode,
            onSelect = { selected ->
                showScreenshotDialog = false
                when (selected) {
                    ScreenshotModeOption.OFF -> onSelectScreenshotMode(false, false)
                    ScreenshotModeOption.ASK -> onSelectScreenshotMode(true, false)
                    ScreenshotModeOption.AUTO -> onSelectScreenshotMode(true, true)
                }
            },
            onDismiss = { showScreenshotDialog = false },
        )
    }

    val pendingRemoveUrl = hostPendingRemove
    if (pendingRemoveUrl != null) {
        val pendingDisplay = remember(pendingRemoveUrl) {
            friendlyHostDisplay(pendingRemoveUrl)
        }
        AlertDialog(
            onDismissRequest = { hostPendingRemove = null },
            containerColor = MaterialTheme.colorScheme.surfaceContainerHigh,
            title = { Text("Remove ${pendingDisplay.displayName}?") },
            text = {
                Text(
                    text = "This phone will stop using ${pendingDisplay.rawAddress}. Your other paired computer stays connected.",
                    style = MaterialTheme.typography.bodyMedium,
                )
            },
            confirmButton = {
                Button(
                    onClick = {
                        hostPendingRemove = null
                        onRemoveHost(pendingRemoveUrl)
                    },
                    colors = ButtonDefaults.buttonColors(
                        containerColor = MaterialTheme.colorScheme.error,
                        contentColor = MaterialTheme.colorScheme.onError,
                    ),
                ) {
                    Text("Remove")
                }
            },
            dismissButton = {
                TextButton(onClick = { hostPendingRemove = null }) {
                    Text("Cancel")
                }
            },
        )
    }

    if (showDisconnectDialog) {
        val disconnectTitle = if (friendlyHost.displayName == "Your computer") {
            "Disconnect from your computer?"
        } else {
            "Disconnect from ${friendlyHost.displayName}?"
        }
        AlertDialog(
            onDismissRequest = { showDisconnectDialog = false },
            containerColor = MaterialTheme.colorScheme.surfaceContainerHigh,
            title = { Text(disconnectTitle) },
            text = {
                Text(
                    text = "This phone forgets the pairing and cancels waiting uploads. Clips on your computer stay. To remove this phone there too, open Settings, then Devices on your computer.",
                    style = MaterialTheme.typography.bodyMedium,
                )
            },
            confirmButton = {
                Button(
                    onClick = {
                        showDisconnectDialog = false
                        onDisconnect()
                    },
                    colors = ButtonDefaults.buttonColors(
                        containerColor = MaterialTheme.colorScheme.error,
                        contentColor = MaterialTheme.colorScheme.onError,
                    ),
                ) {
                    Text("Disconnect")
                }
            },
            dismissButton = {
                TextButton(onClick = { showDisconnectDialog = false }) {
                    Text("Cancel")
                }
            },
        )
    }
}

@Composable
private fun SettingsSection(
    title: String,
    border: BorderStroke?,
    content: @Composable ColumnScope.() -> Unit,
) {
    Column(modifier = Modifier.fillMaxWidth()) {
        Text(
            text = title,
            style = MaterialTheme.typography.titleSmall,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
            modifier = Modifier.padding(start = 16.dp, bottom = 6.dp),
        )
        Surface(
            color = MaterialTheme.colorScheme.surfaceContainer,
            shape = RoundedCornerShape(12.dp),
            border = border,
            modifier = Modifier.fillMaxWidth(),
        ) {
            Column(content = content)
        }
    }
}

@Composable
private fun SettingsDivider() {
    HorizontalDivider(
        modifier = Modifier.padding(horizontal = 16.dp),
        color = MaterialTheme.colorScheme.outlineVariant,
    )
}

@Composable
private fun SettingsInfoRow(
    headline: String,
    supporting: String,
) {
    Column(
        modifier = Modifier
            .fillMaxWidth()
            .padding(horizontal = 16.dp, vertical = 14.dp),
        verticalArrangement = Arrangement.spacedBy(2.dp),
    ) {
        Text(
            text = headline,
            style = MaterialTheme.typography.titleMedium,
            color = MaterialTheme.colorScheme.onSurface,
        )
        Text(
            text = supporting,
            style = MaterialTheme.typography.bodySmall,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
    }
}

@Composable
private fun SettingsNavRow(
    title: String,
    subtitle: String?,
    value: String?,
    subtitleIsError: Boolean = false,
    onClick: () -> Unit,
) {
    val stackValue = LocalDensity.current.fontScale > 1.3f && !value.isNullOrBlank()
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .clickable(role = Role.Button, onClick = onClick)
            .heightIn(min = 52.dp)
            .padding(horizontal = 16.dp, vertical = 12.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        Column(
            modifier = Modifier.weight(1f),
            verticalArrangement = Arrangement.spacedBy(2.dp),
        ) {
            Text(
                text = title,
                style = MaterialTheme.typography.titleMedium,
                color = MaterialTheme.colorScheme.onSurface,
                maxLines = 2,
                overflow = TextOverflow.Ellipsis,
            )
            if (stackValue) {
                Text(
                    text = value,
                    style = MaterialTheme.typography.bodyMedium,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
            if (!subtitle.isNullOrBlank()) {
                Text(
                    text = subtitle,
                    style = MaterialTheme.typography.bodySmall,
                    color = if (subtitleIsError) {
                        MaterialTheme.colorScheme.error
                    } else {
                        MaterialTheme.colorScheme.onSurfaceVariant
                    },
                )
            }
        }
        if (!stackValue && !value.isNullOrBlank()) {
            Text(
                text = value,
                style = MaterialTheme.typography.bodyMedium,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
                textAlign = TextAlign.End,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
                modifier = Modifier.widthIn(max = 148.dp),
            )
        }
        Icon(
            imageVector = Icons.Rounded.ChevronRight,
            contentDescription = null,
            tint = MaterialTheme.colorScheme.onSurfaceVariant,
        )
    }
}

@Composable
private fun SettingsSwitchRow(
    title: String,
    subtitle: String,
    checked: Boolean,
    enabled: Boolean,
    onCheckedChange: (Boolean) -> Unit,
) {
    val contentAlpha = if (enabled) 1f else 0.5f
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .toggleable(
                value = checked,
                enabled = enabled,
                role = Role.Switch,
                onValueChange = onCheckedChange,
            )
            .padding(horizontal = 16.dp, vertical = 12.dp)
            .alpha(contentAlpha),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        Column(
            modifier = Modifier.weight(1f),
            verticalArrangement = Arrangement.spacedBy(2.dp),
        ) {
            Text(
                text = title,
                style = MaterialTheme.typography.titleMedium,
                color = MaterialTheme.colorScheme.onSurface,
            )
            Text(
                text = subtitle,
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }
        Switch(
            checked = checked,
            enabled = enabled,
            onCheckedChange = null,
        )
    }
}

@Composable
private fun HandoffTargetDialog(
    currentTarget: String,
    knownDevices: List<String>,
    onSave: (String) -> Unit,
    onDismiss: () -> Unit,
) {
    val options = remember(knownDevices, currentTarget) {
        val base = LinkedHashSet<String>()
        knownDevices.map { it.trim() }.filter { it.isNotEmpty() }.forEach(base::add)
        if (base.isEmpty()) base.add("MacBook")
        base.add(currentTarget.ifBlank { "MacBook" })
        base.toList()
    }
    var selectedOption by rememberSaveable(currentTarget) {
        mutableStateOf(currentTarget.ifBlank { "MacBook" })
    }
    var useCustom by rememberSaveable { mutableStateOf(false) }
    var customText by rememberSaveable { mutableStateOf("") }
    var customError by rememberSaveable { mutableStateOf<String?>(null) }

    AlertDialog(
        onDismissRequest = onDismiss,
        containerColor = MaterialTheme.colorScheme.surfaceContainerHigh,
        title = { Text("Hand clips to") },
        text = {
            Column(
                modifier = Modifier
                    .fillMaxWidth()
                    .verticalScroll(rememberScrollState())
                    .imePadding()
                    .selectableGroup(),
            ) {
                options.forEach { device ->
                    val selected = !useCustom && selectedOption == device
                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .selectable(
                                selected = selected,
                                role = Role.RadioButton,
                                onClick = {
                                    useCustom = false
                                    selectedOption = device
                                    customError = null
                                },
                            )
                            .heightIn(min = 48.dp)
                            .padding(vertical = 4.dp),
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        RadioButton(selected = selected, onClick = null)
                        Spacer(modifier = Modifier.width(8.dp))
                        Text(
                            text = device,
                            style = MaterialTheme.typography.bodyLarge,
                            color = MaterialTheme.colorScheme.onSurface,
                        )
                    }
                }
                Row(
                    modifier = Modifier
                        .fillMaxWidth()
                        .selectable(
                            selected = useCustom,
                            role = Role.RadioButton,
                            onClick = { useCustom = true },
                        )
                        .heightIn(min = 48.dp)
                        .padding(vertical = 4.dp),
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    RadioButton(selected = useCustom, onClick = null)
                    Spacer(modifier = Modifier.width(8.dp))
                    Text(
                        text = "Other…",
                        style = MaterialTheme.typography.bodyLarge,
                        color = MaterialTheme.colorScheme.onSurface,
                    )
                }
                if (useCustom) {
                    OutlinedTextField(
                        value = customText,
                        onValueChange = {
                            customText = it
                            customError = null
                        },
                        label = { Text("Device name") },
                        placeholder = { Text("MacBook") },
                        singleLine = true,
                        isError = customError != null,
                        supportingText = customError?.let { msg -> { Text(msg) } },
                        modifier = Modifier
                            .fillMaxWidth()
                            .padding(top = 8.dp),
                    )
                }
            }
        },
        confirmButton = {
            Button(
                onClick = {
                    val chosen = if (useCustom) customText.trim() else selectedOption.trim()
                    if (chosen.isEmpty()) {
                        customError = "Enter a device name."
                    } else {
                        onSave(chosen)
                    }
                },
            ) {
                Text("Save")
            }
        },
        dismissButton = {
            TextButton(onClick = onDismiss) {
                Text("Cancel")
            }
        },
    )
}

@Composable
private fun ScreenshotModeDialog(
    currentMode: ScreenshotModeOption,
    onSelect: (ScreenshotModeOption) -> Unit,
    onDismiss: () -> Unit,
) {
    AlertDialog(
        onDismissRequest = onDismiss,
        containerColor = MaterialTheme.colorScheme.surfaceContainerHigh,
        title = { Text("New screenshots") },
        text = {
            Column(
                modifier = Modifier
                    .fillMaxWidth()
                    .verticalScroll(rememberScrollState())
                    .selectableGroup(),
            ) {
                ScreenshotModeOption.entries.forEach { option ->
                    val selected = option == currentMode
                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .selectable(
                                selected = selected,
                                role = Role.RadioButton,
                                onClick = { onSelect(option) },
                            )
                            .heightIn(min = 48.dp)
                            .padding(vertical = 6.dp),
                        verticalAlignment = Alignment.Top,
                    ) {
                        RadioButton(
                            selected = selected,
                            onClick = null,
                        )
                        Spacer(modifier = Modifier.width(8.dp))
                        Column(
                            modifier = Modifier
                                .weight(1f)
                                .padding(top = 2.dp),
                            verticalArrangement = Arrangement.spacedBy(2.dp),
                        ) {
                            Text(
                                text = option.label,
                                style = MaterialTheme.typography.bodyLarge,
                                color = MaterialTheme.colorScheme.onSurface,
                            )
                            if (option.note != null) {
                                Text(
                                    text = option.note,
                                    style = MaterialTheme.typography.bodySmall,
                                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                                )
                            }
                        }
                    }
                }
            }
        },
        confirmButton = {
            TextButton(onClick = onDismiss) {
                Text("Close")
            }
        },
    )
}

private fun formatHostStatusLine(
    isActive: Boolean,
    activeSummary: String,
    snap: HostHealthSnapshot?,
    syncStatus: SyncServiceStatus?,
): String {
    val latencySuffix = snap?.lastLatencyMs?.let { " · ${it}ms" }.orEmpty()
    if (isActive) {
        val base = when {
            snap?.status == HostStatus.UNAUTHORIZED -> "Pairing revoked (HTTP 401)"
            snap?.status == HostStatus.UNREACHABLE && snap.lastHttpStatus != null ->
                "Unreachable (HTTP ${snap.lastHttpStatus})"
            snap?.status == HostStatus.UNREACHABLE -> "Unreachable"
            activeSummary.isNotBlank() -> activeSummary
            else -> "Connected"
        }
        val failoverNote = syncStatus?.switchedFromHost
            ?.takeIf { it.isNotBlank() && snap?.status == HostStatus.HEALTHY }
            ?.let { " · failover from $it" }
            .orEmpty()
        return "$base$latencySuffix$failoverNote"
    }
    return when (snap?.status) {
        HostStatus.HEALTHY -> "Backup · Ready$latencySuffix"
        HostStatus.UNAUTHORIZED -> "Backup · Pairing revoked (HTTP 401)"
        HostStatus.UNREACHABLE -> if (snap.lastHttpStatus != null) {
            "Backup · Unreachable (HTTP ${snap.lastHttpStatus})"
        } else {
            "Backup · Unreachable"
        }
        HostStatus.DEGRADED -> if (snap.lastHttpStatus != null) {
            "Backup · Error (HTTP ${snap.lastHttpStatus})"
        } else {
            "Backup · Degraded"
        }
        HostStatus.UNKNOWN, null -> "Backup · Standby"
    }
}

@Composable
private fun HostConnectionRow(
    displayName: String,
    rawAddress: String,
    statusLine: String,
    errorDetail: String?,
    isActive: Boolean,
    canRemove: Boolean,
    onUse: () -> Unit,
    onRemove: () -> Unit,
) {
    Column(
        modifier = Modifier
            .fillMaxWidth()
            .padding(horizontal = 16.dp, vertical = 12.dp),
        verticalArrangement = Arrangement.spacedBy(4.dp),
    ) {
        Row(
            modifier = Modifier.fillMaxWidth(),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            Column(
                modifier = Modifier.weight(1f),
                verticalArrangement = Arrangement.spacedBy(2.dp),
            ) {
                Text(
                    text = displayName,
                    style = MaterialTheme.typography.titleMedium,
                    color = MaterialTheme.colorScheme.onSurface,
                )
                Text(
                    text = "$statusLine · $rawAddress",
                    style = MaterialTheme.typography.bodySmall,
                    color = if (errorDetail != null) {
                        MaterialTheme.colorScheme.error
                    } else {
                        MaterialTheme.colorScheme.onSurfaceVariant
                    },
                )
            }
            if (!isActive) {
                TextButton(onClick = onUse) {
                    Text("Use", maxLines = 1)
                }
            }
            if (canRemove) {
                TextButton(onClick = onRemove) {
                    Text(
                        text = "Remove",
                        color = MaterialTheme.colorScheme.error,
                        maxLines = 1,
                    )
                }
            }
        }
        if (!errorDetail.isNullOrBlank()) {
            Text(
                text = errorDetail,
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.error,
            )
        }
    }
}
