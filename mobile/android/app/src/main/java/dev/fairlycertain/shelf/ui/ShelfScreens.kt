package dev.fairlycertain.shelf.ui

import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.Image
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawing
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.windowInsetsPadding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.toggleable
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.rounded.Send
import androidx.compose.material.icons.automirrored.rounded.Undo
import androidx.compose.material.icons.rounded.CameraAlt
import androidx.compose.material.icons.rounded.Close
import androidx.compose.material.icons.rounded.ContentCopy
import androidx.compose.material.icons.rounded.ContentPaste
import androidx.compose.material.icons.rounded.Edit
import androidx.compose.material.icons.rounded.Keyboard
import androidx.compose.material.icons.rounded.LaptopMac
import androidx.compose.material.icons.rounded.Notifications
import androidx.compose.material.icons.rounded.QrCodeScanner
import androidx.compose.material.icons.rounded.Refresh
import androidx.compose.material.icons.rounded.Search
import androidx.compose.material.icons.rounded.Settings
import androidx.compose.material.icons.rounded.Terminal
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.FilterChip
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.ModalBottomSheet
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Scaffold
import androidx.compose.material3.SegmentedButton
import androidx.compose.material3.SegmentedButtonDefaults
import androidx.compose.material3.SingleChoiceSegmentedButtonRow
import androidx.compose.material3.SnackbarHost
import androidx.compose.material3.SnackbarHostState
import androidx.compose.material3.Surface
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TopAppBar
import androidx.compose.material3.TopAppBarDefaults
import androidx.compose.material3.rememberModalBottomSheetState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import kotlinx.coroutines.delay
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.ImageBitmap
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import dev.fairlycertain.shelf.BuildConfig
import dev.fairlycertain.shelf.data.InboxItem
import dev.fairlycertain.shelf.data.ShelfConfig
import dev.fairlycertain.shelf.personal.PersonalFlavourEntry
import java.net.URI
import java.text.DateFormat
import java.util.Date

private data class KindOption(val label: String, val value: String?)

private val KIND_OPTIONS = listOf(
    KindOption("All", null),
    KindOption("Text", "text"),
    KindOption("Code", "code"),
    KindOption("Links", "link"),
    KindOption("Images", "image"),
)

@Composable
internal fun OnboardingScreen(
    pairingInput: String,
    onPairingInputChange: (String) -> Unit,
    errorMessage: String?,
    isConnecting: Boolean,
    onScanQr: () -> Unit,
    onConnect: () -> Unit,
) {
    Column(
        modifier = Modifier
            .fillMaxSize()
            .windowInsetsPadding(WindowInsets.safeDrawing)
            .imePadding()
            .verticalScroll(rememberScrollState())
            .padding(horizontal = 24.dp, vertical = 32.dp),
        verticalArrangement = Arrangement.spacedBy(20.dp),
    ) {
        Spacer(modifier = Modifier.height(16.dp))
        Text(
            text = "Connect to Shelf",
            style = MaterialTheme.typography.headlineSmall,
            color = MaterialTheme.colorScheme.onBackground,
        )
        Text(
            text = "Create a pairing link on your computer, then scan the QR code or paste the link below.",
            style = MaterialTheme.typography.bodyMedium,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
        )

        Surface(
            color = MaterialTheme.colorScheme.surfaceContainer,
            shape = RoundedCornerShape(10.dp),
            border = BorderStroke(1.dp, MaterialTheme.colorScheme.outlineVariant),
            modifier = Modifier.fillMaxWidth(),
        ) {
            SelectionContainer {
                Text(
                    text = "shelf inbox token create --name \"Phone\"",
                    style = MaterialTheme.typography.bodySmall.copy(fontFamily = FontFamily.Monospace),
                    color = MaterialTheme.colorScheme.onSurface,
                    modifier = Modifier.padding(horizontal = 14.dp, vertical = 12.dp),
                )
            }
        }

        Button(
            onClick = onScanQr,
            enabled = !isConnecting,
            modifier = Modifier.fillMaxWidth().height(48.dp),
            shape = RoundedCornerShape(10.dp),
        ) {
            Icon(
                imageVector = Icons.Rounded.QrCodeScanner,
                contentDescription = null,
                modifier = Modifier.size(18.dp),
            )
            Spacer(modifier = Modifier.width(8.dp))
            Text("Scan QR Code")
        }

        Row(
            modifier = Modifier.fillMaxWidth(),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            HorizontalDivider(modifier = Modifier.weight(1f), color = MaterialTheme.colorScheme.outlineVariant)
            Text(
                text = "or paste link",
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
            HorizontalDivider(modifier = Modifier.weight(1f), color = MaterialTheme.colorScheme.outlineVariant)
        }

        OutlinedTextField(
            value = pairingInput,
            onValueChange = onPairingInputChange,
            label = { Text("Setup URL") },
            placeholder = { Text("https://.../#token=shf_...") },
            singleLine = true,
            enabled = !isConnecting,
            isError = errorMessage != null,
            supportingText = if (errorMessage != null) {
                { Text(errorMessage) }
            } else {
                null
            },
            modifier = Modifier.fillMaxWidth(),
            shape = RoundedCornerShape(10.dp),
        )

        OutlinedButton(
            onClick = onConnect,
            enabled = !isConnecting && pairingInput.isNotBlank(),
            modifier = Modifier.fillMaxWidth().height(48.dp),
            shape = RoundedCornerShape(10.dp),
        ) {
            if (isConnecting) {
                CircularProgressIndicator(
                    modifier = Modifier.size(18.dp),
                    strokeWidth = 2.dp,
                )
                Spacer(modifier = Modifier.width(8.dp))
                Text("Connecting…")
            } else {
                Text("Connect")
            }
        }
    }
}

internal enum class MediaAccessStatus {
    FULL,
    PARTIAL,
    DENIED,
}

@Composable
internal fun PairingConfirmDialog(
    host: String,
    baseUrl: String,
    existingDeviceName: String?,
    isBusy: Boolean,
    onConfirm: () -> Unit,
    onDismiss: () -> Unit,
) {
    AlertDialog(
        onDismissRequest = { if (!isBusy) onDismiss() },
        title = { Text("Pair with $host?") },
        text = {
            Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                Text(
                    text = if (existingDeviceName != null) {
                        "This will replace your existing pairing (${existingDeviceName.ifBlank { "current device" }}) and cancel pending uploads."
                    } else {
                        "Connect this device to Shelf at $baseUrl?"
                    },
                    style = MaterialTheme.typography.bodyMedium,
                )
            }
        },
        confirmButton = {
            Button(
                onClick = onConfirm,
                enabled = !isBusy,
            ) {
                Text("Pair")
            }
        },
        dismissButton = {
            TextButton(
                onClick = onDismiss,
                enabled = !isBusy,
            ) {
                Text("Cancel")
            }
        },
    )
}

@Composable
internal fun PairingInvalidLinkDialog(
    message: String,
    onDismiss: () -> Unit,
) {
    AlertDialog(
        onDismissRequest = onDismiss,
        title = { Text("Invalid pairing link") },
        text = {
            Text(
                text = message,
                style = MaterialTheme.typography.bodyMedium,
            )
        },
        confirmButton = {
            TextButton(onClick = onDismiss) {
                Text("OK")
            }
        },
    )
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
internal fun ShelfMainScaffold(
    config: ShelfConfig,
    snackbarHostState: SnackbarHostState,
    tokenRevoked: Boolean,
    liveEventsForbidden: Boolean,
    nowItem: InboxItem?,
    nowLoading: Boolean,
    canUndo: Boolean,
    showTypeSend: Boolean,
    typedText: String,
    searchQuery: String,
    searchMode: String,
    selectedKind: String?,
    searchItems: List<InboxItem>,
    searchLoading: Boolean,
    searchError: String?,
    searchHasMore: Boolean,
    onLoadThumb: suspend (String) -> ImageBitmap?,
    onOpenSnap: () -> Unit,
    onOpenSettings: () -> Unit,
    onRefresh: () -> Unit,
    onReconnect: () -> Unit,
    onCopyItem: (InboxItem) -> Unit,
    onUndo: () -> Unit,
    onAskAgent: (InboxItem) -> Unit,
    onSendClipboard: () -> Unit,
    onToggleTypeSend: () -> Unit,
    onTypedTextChange: (String) -> Unit,
    onSendTypedText: () -> Unit,
    onSearchQueryChange: (String) -> Unit,
    onSearchModeChange: (String) -> Unit,
    onKindChange: (String?) -> Unit,
    onSelectItem: (InboxItem) -> Unit,
    onLoadMore: () -> Unit,
) {
    Scaffold(
        topBar = {
            TopAppBar(
                title = {
                    Column {
                        Text(
                            text = "Shelf",
                            style = MaterialTheme.typography.titleLarge,
                        )
                        if (config.deviceName.isNotBlank()) {
                            Text(
                                text = config.deviceName,
                                style = MaterialTheme.typography.bodySmall,
                                color = MaterialTheme.colorScheme.onSurfaceVariant,
                                maxLines = 1,
                                overflow = TextOverflow.Ellipsis,
                            )
                        }
                    }
                },
                actions = {
                    IconButton(onClick = onOpenSnap) {
                        Icon(
                            imageVector = Icons.Rounded.CameraAlt,
                            contentDescription = "Snap",
                        )
                    }
                    IconButton(onClick = onRefresh) {
                        Icon(
                            imageVector = Icons.Rounded.Refresh,
                            contentDescription = "Refresh",
                        )
                    }
                    IconButton(onClick = onOpenSettings) {
                        Icon(
                            imageVector = Icons.Rounded.Settings,
                            contentDescription = "Settings",
                        )
                    }
                },
                colors = TopAppBarDefaults.topAppBarColors(
                    containerColor = MaterialTheme.colorScheme.background,
                    titleContentColor = MaterialTheme.colorScheme.onBackground,
                ),
            )
        },
        snackbarHost = { SnackbarHost(snackbarHostState) },
        containerColor = MaterialTheme.colorScheme.background,
    ) { innerPadding ->
        LazyColumn(
            modifier = Modifier
                .fillMaxSize()
                .padding(innerPadding)
                .imePadding(),
            contentPadding = PaddingValues(horizontal = 16.dp, vertical = 12.dp),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            if (tokenRevoked) {
                item(key = "revoked_banner") {
                    Surface(
                        color = MaterialTheme.colorScheme.errorContainer,
                        shape = RoundedCornerShape(10.dp),
                        modifier = Modifier.fillMaxWidth(),
                    ) {
                        Row(
                            modifier = Modifier
                                .fillMaxWidth()
                                .padding(horizontal = 14.dp, vertical = 10.dp),
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.SpaceBetween,
                        ) {
                            Text(
                                text = "This device token was revoked.",
                                style = MaterialTheme.typography.bodySmall,
                                color = MaterialTheme.colorScheme.onErrorContainer,
                                modifier = Modifier.weight(1f),
                            )
                            TextButton(onClick = onReconnect) {
                                Text("Reconnect")
                            }
                        }
                    }
                }
            } else if (liveEventsForbidden) {
                item(key = "live_events_forbidden_info") {
                    Surface(
                        color = MaterialTheme.colorScheme.surfaceContainer,
                        shape = RoundedCornerShape(10.dp),
                        modifier = Modifier.fillMaxWidth(),
                    ) {
                        Text(
                            text = "Live updates aren't enabled for this token. Pull or tap refresh to update.",
                            style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                            modifier = Modifier.padding(horizontal = 14.dp, vertical = 10.dp),
                        )
                    }
                }
            }

            if (config.hasCapability("now:read")) {
                item(key = "now_card") {
                    NowCard(
                        item = nowItem,
                        isLoading = nowLoading,
                        canUndo = canUndo,
                        canTrigger = config.hasCapability("trigger"),
                        onLoadThumb = onLoadThumb,
                        onCopy = { nowItem?.let(onCopyItem) },
                        onUndo = onUndo,
                        onAskAgent = { nowItem?.let(onAskAgent) },
                        onOpenDetail = { nowItem?.let(onSelectItem) },
                    )
                }
            }

            if (config.hasCapability("clip:write")) {
                item(key = "quick_send") {
                    QuickSendSection(
                        showTypeSend = showTypeSend,
                        typedText = typedText,
                        onSendClipboard = onSendClipboard,
                        onToggleTypeSend = onToggleTypeSend,
                        onOpenSnap = onOpenSnap,
                        onTypedTextChange = onTypedTextChange,
                        onSendTypedText = onSendTypedText,
                    )
                }
            }

            if (config.hasCapability("search:read")) {
                item(key = "search_controls") {
                    SearchControlsSection(
                        query = searchQuery,
                        mode = searchMode,
                        selectedKind = selectedKind,
                        onQueryChange = onSearchQueryChange,
                        onModeChange = onSearchModeChange,
                        onKindChange = onKindChange,
                    )
                }

                if (searchLoading && searchItems.isEmpty()) {
                    item(key = "search_loading") {
                        LinearProgressIndicator(
                            modifier = Modifier.fillMaxWidth().padding(vertical = 8.dp),
                        )
                    }
                } else if (searchError != null && searchItems.isEmpty()) {
                    item(key = "search_error") {
                        Surface(
                            color = MaterialTheme.colorScheme.errorContainer,
                            shape = RoundedCornerShape(10.dp),
                            modifier = Modifier.fillMaxWidth(),
                        ) {
                            Text(
                                text = searchError,
                                style = MaterialTheme.typography.bodySmall,
                                color = MaterialTheme.colorScheme.onErrorContainer,
                                modifier = Modifier.padding(14.dp),
                            )
                        }
                    }
                } else if (searchItems.isEmpty()) {
                    item(key = "search_empty") {
                        Box(
                            modifier = Modifier
                                .fillMaxWidth()
                                .padding(vertical = 32.dp),
                            contentAlignment = Alignment.Center,
                        ) {
                            Text(
                                text = if (searchQuery.isBlank()) "No clips yet." else "No matching clips.",
                                style = MaterialTheme.typography.bodyMedium,
                                color = MaterialTheme.colorScheme.onSurfaceVariant,
                            )
                        }
                    }
                }

                items(items = searchItems, key = { it.id }) { item ->
                    HistoryClipCard(
                        item = item,
                        onLoadThumb = onLoadThumb,
                        onClick = { onSelectItem(item) },
                        onCopy = { onCopyItem(item) },
                    )
                }

                if (searchHasMore) {
                    item(key = "load_more") {
                        OutlinedButton(
                            onClick = onLoadMore,
                            enabled = !searchLoading,
                            modifier = Modifier.fillMaxWidth(),
                            shape = RoundedCornerShape(10.dp),
                        ) {
                            Text(if (searchLoading) "Loading…" else "Load more")
                        }
                    }
                }
            }
        }
    }
}

@Composable
private fun NowCard(
    item: InboxItem?,
    isLoading: Boolean,
    canUndo: Boolean,
    canTrigger: Boolean,
    onLoadThumb: suspend (String) -> ImageBitmap?,
    onCopy: () -> Unit,
    onUndo: () -> Unit,
    onAskAgent: () -> Unit,
    onOpenDetail: () -> Unit,
) {
    Surface(
        onClick = onOpenDetail,
        enabled = item != null,
        color = MaterialTheme.colorScheme.surfaceContainerLow,
        shape = RoundedCornerShape(12.dp),
        border = BorderStroke(1.dp, MaterialTheme.colorScheme.outlineVariant),
        modifier = Modifier.fillMaxWidth(),
    ) {
        Column(
            modifier = Modifier.padding(16.dp),
            verticalArrangement = Arrangement.spacedBy(10.dp),
        ) {
            Row(
                modifier = Modifier.fillMaxWidth(),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.SpaceBetween,
            ) {
                Text(
                    text = "Now",
                    style = MaterialTheme.typography.titleMedium,
                    color = MaterialTheme.colorScheme.onSurface,
                )
                if (isLoading) {
                    CircularProgressIndicator(
                        modifier = Modifier.size(16.dp),
                        strokeWidth = 2.dp,
                    )
                }
            }

            if (item == null) {
                Text(
                    text = "Nothing on Shelf yet.",
                    style = MaterialTheme.typography.bodyMedium,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            } else {
                if (item.hasThumbnail) {
                    ClipThumbnail(
                        itemId = item.id,
                        onLoadThumb = onLoadThumb,
                        modifier = Modifier
                            .fillMaxWidth()
                            .height(148.dp)
                            .clip(RoundedCornerShape(8.dp)),
                    )
                }
                val body = item.title?.takeIf { it.isNotBlank() && item.kind == "image" }
                    ?: item.previewText.ifBlank { item.text.orEmpty() }
                if (body.isNotBlank()) {
                    Text(
                        text = body,
                        style = if (item.kind == "code") {
                            MaterialTheme.typography.bodySmall.copy(fontFamily = FontFamily.Monospace)
                        } else {
                            MaterialTheme.typography.bodyLarge
                        },
                        color = MaterialTheme.colorScheme.onSurface,
                        maxLines = 4,
                        overflow = TextOverflow.Ellipsis,
                    )
                }

                val provenance = formatProvenance(item)
                if (provenance.isNotEmpty()) {
                    Text(
                        text = provenance,
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                }

                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    if (item.kind != "image" || !item.text.isNullOrBlank() || item.previewText.isNotBlank()) {
                        Button(
                            onClick = onCopy,
                            shape = RoundedCornerShape(8.dp),
                            contentPadding = PaddingValues(horizontal = 14.dp, vertical = 8.dp),
                        ) {
                            Icon(
                                imageVector = Icons.Rounded.ContentCopy,
                                contentDescription = null,
                                modifier = Modifier.size(16.dp),
                            )
                            Spacer(modifier = Modifier.width(6.dp))
                            Text("Copy")
                        }
                    }
                    if (canUndo) {
                        OutlinedButton(
                            onClick = onUndo,
                            shape = RoundedCornerShape(8.dp),
                            contentPadding = PaddingValues(horizontal = 12.dp, vertical = 8.dp),
                        ) {
                            Icon(
                                imageVector = Icons.AutoMirrored.Rounded.Undo,
                                contentDescription = null,
                                modifier = Modifier.size(16.dp),
                            )
                            Spacer(modifier = Modifier.width(6.dp))
                            Text("Undo")
                        }
                    }
                    if (canTrigger) {
                        OutlinedButton(
                            onClick = onAskAgent,
                            shape = RoundedCornerShape(8.dp),
                            contentPadding = PaddingValues(horizontal = 12.dp, vertical = 8.dp),
                        ) {
                            Icon(
                                imageVector = Icons.Rounded.Terminal,
                                contentDescription = null,
                                modifier = Modifier.size(16.dp),
                            )
                            Spacer(modifier = Modifier.width(6.dp))
                            Text("Ask Agent")
                        }
                    }
                }
            }
        }
    }
}

@Composable
private fun QuickSendSection(
    showTypeSend: Boolean,
    typedText: String,
    onSendClipboard: () -> Unit,
    onToggleTypeSend: () -> Unit,
    onOpenSnap: () -> Unit,
    onTypedTextChange: (String) -> Unit,
    onSendTypedText: () -> Unit,
) {
    Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
        Row(
            modifier = Modifier
                .fillMaxWidth()
                .horizontalScroll(rememberScrollState()),
            horizontalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            OutlinedButton(
                onClick = onSendClipboard,
                shape = RoundedCornerShape(8.dp),
                contentPadding = PaddingValues(horizontal = 12.dp, vertical = 8.dp),
            ) {
                Icon(
                    imageVector = Icons.Rounded.ContentPaste,
                    contentDescription = null,
                    modifier = Modifier.size(16.dp),
                )
                Spacer(modifier = Modifier.width(6.dp))
                Text("Send Clipboard")
            }
            OutlinedButton(
                onClick = onToggleTypeSend,
                shape = RoundedCornerShape(8.dp),
                contentPadding = PaddingValues(horizontal = 12.dp, vertical = 8.dp),
            ) {
                Icon(
                    imageVector = if (showTypeSend) Icons.Rounded.Close else Icons.Rounded.Edit,
                    contentDescription = null,
                    modifier = Modifier.size(16.dp),
                )
                Spacer(modifier = Modifier.width(6.dp))
                Text("Type & Send")
            }
            OutlinedButton(
                onClick = onOpenSnap,
                shape = RoundedCornerShape(8.dp),
                contentPadding = PaddingValues(horizontal = 12.dp, vertical = 8.dp),
            ) {
                Icon(
                    imageVector = Icons.Rounded.CameraAlt,
                    contentDescription = null,
                    modifier = Modifier.size(16.dp),
                )
                Spacer(modifier = Modifier.width(6.dp))
                Text("Snap Photo")
            }
        }

        if (showTypeSend) {
            Row(
                modifier = Modifier.fillMaxWidth(),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                OutlinedTextField(
                    value = typedText,
                    onValueChange = onTypedTextChange,
                    placeholder = { Text("Type a note or link…") },
                    maxLines = 3,
                    shape = RoundedCornerShape(10.dp),
                    modifier = Modifier.weight(1f),
                )
                Button(
                    onClick = onSendTypedText,
                    enabled = typedText.isNotBlank(),
                    shape = RoundedCornerShape(10.dp),
                    modifier = Modifier.height(52.dp),
                ) {
                    Icon(
                        imageVector = Icons.AutoMirrored.Rounded.Send,
                        contentDescription = "Send",
                        modifier = Modifier.size(18.dp),
                    )
                }
            }
        }
    }
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
private fun SearchControlsSection(
    query: String,
    mode: String,
    selectedKind: String?,
    onQueryChange: (String) -> Unit,
    onModeChange: (String) -> Unit,
    onKindChange: (String?) -> Unit,
) {
    Column(
        modifier = Modifier.padding(top = 4.dp),
        verticalArrangement = Arrangement.spacedBy(10.dp),
    ) {
        OutlinedTextField(
            value = query,
            onValueChange = onQueryChange,
            placeholder = { Text("Search clips…") },
            leadingIcon = {
                Icon(
                    imageVector = Icons.Rounded.Search,
                    contentDescription = null,
                )
            },
            trailingIcon = if (query.isNotEmpty()) {
                {
                    IconButton(onClick = { onQueryChange("") }) {
                        Icon(
                            imageVector = Icons.Rounded.Close,
                            contentDescription = "Clear search",
                        )
                    }
                }
            } else {
                null
            },
            singleLine = true,
            shape = RoundedCornerShape(10.dp),
            modifier = Modifier.fillMaxWidth(),
        )

        SingleChoiceSegmentedButtonRow(modifier = Modifier.fillMaxWidth()) {
            val modes = listOf("hybrid" to "Hybrid", "exact" to "Exact")
            modes.forEachIndexed { index, (value, label) ->
                SegmentedButton(
                    selected = mode == value,
                    onClick = { onModeChange(value) },
                    shape = SegmentedButtonDefaults.itemShape(index = index, count = modes.size),
                ) {
                    Text(label)
                }
            }
        }

        Row(
            modifier = Modifier
                .fillMaxWidth()
                .horizontalScroll(rememberScrollState()),
            horizontalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            KIND_OPTIONS.forEach { option ->
                FilterChip(
                    selected = selectedKind == option.value,
                    onClick = { onKindChange(option.value) },
                    label = { Text(option.label) },
                )
            }
        }
    }
}

@Composable
private fun HistoryClipCard(
    item: InboxItem,
    onLoadThumb: suspend (String) -> ImageBitmap?,
    onClick: () -> Unit,
    onCopy: () -> Unit,
) {
    Surface(
        onClick = onClick,
        color = MaterialTheme.colorScheme.surfaceContainerLowest,
        shape = RoundedCornerShape(10.dp),
        border = BorderStroke(1.dp, MaterialTheme.colorScheme.outlineVariant),
        modifier = Modifier.fillMaxWidth(),
    ) {
        Row(
            modifier = Modifier
                .fillMaxWidth()
                .padding(12.dp),
            verticalAlignment = Alignment.Top,
            horizontalArrangement = Arrangement.spacedBy(10.dp),
        ) {
            if (item.hasThumbnail) {
                ClipThumbnail(
                    itemId = item.id,
                    onLoadThumb = onLoadThumb,
                    modifier = Modifier
                        .size(56.dp)
                        .clip(RoundedCornerShape(6.dp)),
                )
            }

            Column(
                modifier = Modifier.weight(1f),
                verticalArrangement = Arrangement.spacedBy(4.dp),
            ) {
                val showTitle = !item.title.isNullOrBlank() && item.title != item.previewText
                if (showTitle) {
                    Text(
                        text = item.title.orEmpty(),
                        style = MaterialTheme.typography.titleSmall,
                        color = MaterialTheme.colorScheme.onSurface,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                }

                val preview = item.previewText.ifBlank { item.text.orEmpty() }
                if (preview.isNotBlank()) {
                    Text(
                        text = preview,
                        style = if (item.kind == "code") {
                            MaterialTheme.typography.bodySmall.copy(fontFamily = FontFamily.Monospace)
                        } else {
                            MaterialTheme.typography.bodyMedium
                        },
                        color = MaterialTheme.colorScheme.onSurface,
                        maxLines = 3,
                        overflow = TextOverflow.Ellipsis,
                    )
                } else if (item.kind == "image") {
                    Text(
                        text = item.mime,
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }

                Row(
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                ) {
                    if (item.matchSource == "meaning") {
                        Surface(
                            color = MaterialTheme.colorScheme.surfaceContainerHigh,
                            shape = RoundedCornerShape(4.dp),
                        ) {
                            Text(
                                text = "meaning",
                                style = MaterialTheme.typography.labelSmall,
                                color = MaterialTheme.colorScheme.onSurfaceVariant,
                                modifier = Modifier.padding(horizontal = 6.dp, vertical = 2.dp),
                            )
                        }
                    }
                    val meta = formatProvenance(item)
                    if (meta.isNotEmpty()) {
                        Text(
                            text = meta,
                            style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                        )
                    }
                }
            }

            if (item.kind != "image" || !item.text.isNullOrBlank() || item.previewText.isNotBlank()) {
                IconButton(
                    onClick = onCopy,
                    modifier = Modifier.size(36.dp),
                ) {
                    Icon(
                        imageVector = Icons.Rounded.ContentCopy,
                        contentDescription = "Copy",
                        modifier = Modifier.size(18.dp),
                        tint = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }
            }
        }
    }
}

@Composable
private fun ClipThumbnail(
    itemId: String,
    onLoadThumb: suspend (String) -> ImageBitmap?,
    modifier: Modifier = Modifier,
) {
    var bitmap by remember(itemId) { mutableStateOf<ImageBitmap?>(null) }
    LaunchedEffect(itemId) {
        bitmap = onLoadThumb(itemId)
    }
    val loaded = bitmap
    if (loaded != null) {
        Image(
            bitmap = loaded,
            contentDescription = "Clip thumbnail",
            contentScale = ContentScale.Crop,
            modifier = modifier,
        )
    } else {
        Surface(
            color = MaterialTheme.colorScheme.surfaceContainer,
            modifier = modifier,
        ) {}
    }
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
internal fun ClipDetailSheet(
    item: InboxItem,
    isLoadingFull: Boolean,
    canTrigger: Boolean,
    canHandoff: Boolean,
    handoffTarget: String,
    onLoadThumb: suspend (String) -> ImageBitmap?,
    onDismiss: () -> Unit,
    onCopy: () -> Unit,
    onHandToMac: () -> Unit,
    onAskAgent: () -> Unit,
) {
    val sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true)
    ModalBottomSheet(
        onDismissRequest = onDismiss,
        sheetState = sheetState,
        containerColor = MaterialTheme.colorScheme.surface,
    ) {
        Column(
            modifier = Modifier
                .fillMaxWidth()
                .verticalScroll(rememberScrollState())
                .padding(horizontal = 20.dp)
                .padding(bottom = 28.dp),
            verticalArrangement = Arrangement.spacedBy(14.dp),
        ) {
            Text(
                text = item.title?.takeIf { it.isNotBlank() } ?: item.kind.replaceFirstChar { it.uppercase() },
                style = MaterialTheme.typography.titleLarge,
            )

            if (item.hasThumbnail) {
                ClipThumbnail(
                    itemId = item.id,
                    onLoadThumb = onLoadThumb,
                    modifier = Modifier
                        .fillMaxWidth()
                        .heightIn(min = 140.dp, max = 260.dp)
                        .clip(RoundedCornerShape(10.dp)),
                )
            }

            if (isLoadingFull) {
                LinearProgressIndicator(modifier = Modifier.fillMaxWidth())
            }

            val content = item.text ?: item.previewText
            if (content.isNotBlank()) {
                Surface(
                    color = MaterialTheme.colorScheme.surfaceContainer,
                    shape = RoundedCornerShape(10.dp),
                    border = BorderStroke(1.dp, MaterialTheme.colorScheme.outlineVariant),
                    modifier = Modifier.fillMaxWidth(),
                ) {
                    SelectionContainer {
                        Text(
                            text = content,
                            style = if (item.kind == "code") {
                                MaterialTheme.typography.bodySmall.copy(fontFamily = FontFamily.Monospace)
                            } else {
                                MaterialTheme.typography.bodyMedium
                            },
                            modifier = Modifier.padding(14.dp),
                        )
                    }
                }
            }

            Surface(
                color = MaterialTheme.colorScheme.surfaceContainerLow,
                shape = RoundedCornerShape(10.dp),
                modifier = Modifier.fillMaxWidth(),
            ) {
                Column(
                    modifier = Modifier.padding(12.dp),
                    verticalArrangement = Arrangement.spacedBy(6.dp),
                ) {
                    DetailMetaRow("Actor", item.actor?.name?.takeIf { it.isNotBlank() })
                    DetailMetaRow("From device", item.fromDevice)
                    DetailMetaRow("App", item.sourceApp)
                    DetailMetaRow("Site", item.site)
                    DetailMetaRow("Created", formatTimestamp(item.createdAtMs))
                }
            }

            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .horizontalScroll(rememberScrollState()),
                horizontalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                if (content.isNotBlank()) {
                    Button(onClick = onCopy, shape = RoundedCornerShape(8.dp)) {
                        Icon(Icons.Rounded.ContentCopy, contentDescription = null, modifier = Modifier.size(16.dp))
                        Spacer(modifier = Modifier.width(6.dp))
                        Text("Copy")
                    }
                }
                if (canHandoff) {
                    OutlinedButton(onClick = onHandToMac, shape = RoundedCornerShape(8.dp)) {
                        Icon(Icons.Rounded.LaptopMac, contentDescription = null, modifier = Modifier.size(16.dp))
                        Spacer(modifier = Modifier.width(6.dp))
                        Text("Hand to ${handoffTarget.ifBlank { "MacBook" }}")
                    }
                }
                if (canTrigger) {
                    OutlinedButton(onClick = onAskAgent, shape = RoundedCornerShape(8.dp)) {
                        Icon(Icons.Rounded.Terminal, contentDescription = null, modifier = Modifier.size(16.dp))
                        Spacer(modifier = Modifier.width(6.dp))
                        Text("Ask Agent")
                    }
                }
            }
        }
    }
}

@Composable
private fun DetailMetaRow(label: String, value: String?) {
    if (value.isNullOrBlank()) return
    Row(
        modifier = Modifier.fillMaxWidth(),
        horizontalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        Text(
            text = label,
            style = MaterialTheme.typography.bodySmall,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
        Text(
            text = value,
            style = MaterialTheme.typography.bodySmall.copy(fontWeight = FontWeight.Medium),
            color = MaterialTheme.colorScheme.onSurface,
            textAlign = TextAlign.End,
            modifier = Modifier.weight(1f),
        )
    }
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
internal fun SettingsSheet(
    config: ShelfConfig,
    syncStatus: String,
    mediaAccessStatus: MediaAccessStatus,
    notificationsGranted: Boolean,
    onDismiss: () -> Unit,
    onToggleAutoApply: (Boolean) -> Unit,
    onTogglePersonalSync: (Boolean) -> Unit,
    onToggleNotifySyncedClips: (Boolean) -> Unit,
    onToggleNotifyHandoffs: (Boolean) -> Unit,
    onToggleWatchScreenshots: (Boolean) -> Unit,
    onToggleAutoScreenshots: (Boolean) -> Unit,
    onHandoffTargetChange: (String) -> Unit,
    onOpenImeSettings: () -> Unit,
    onOpenNotificationSettings: () -> Unit,
    onDisconnect: () -> Unit,
) {
    val sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true)
    val isPersonal = BuildConfig.IS_PERSONAL_FLAVOUR && PersonalFlavourEntry.isPersonalBuild
    var handoffDraft by remember(config.pairingId, config.handoffTargetDevice) {
        mutableStateOf(config.handoffTargetDevice)
    }

    LaunchedEffect(handoffDraft) {
        val trimmed = handoffDraft.trim()
        if (trimmed.isNotEmpty() && trimmed != config.handoffTargetDevice) {
            delay(350L)
            onHandoffTargetChange(trimmed)
        }
    }

    val hostLabel = remember(config.baseUrl) {
        runCatching { URI(config.baseUrl).host }.getOrNull() ?: config.baseUrl
    }
    val retentionLabel = remember(config.maxAgeSecs) {
        when (val secs = config.maxAgeSecs) {
            null -> "Full archive window"
            86_400L -> "24-hour rolling window"
            else -> "${secs / 3600L}h rolling window"
        }
    }

    ModalBottomSheet(
        onDismissRequest = {
            val trimmed = handoffDraft.trim()
            if (trimmed.isNotEmpty() && trimmed != config.handoffTargetDevice) {
                onHandoffTargetChange(trimmed)
            }
            onDismiss()
        },
        sheetState = sheetState,
        containerColor = MaterialTheme.colorScheme.surface,
    ) {
        Column(
            modifier = Modifier
                .fillMaxWidth()
                .verticalScroll(rememberScrollState())
                .padding(horizontal = 20.dp)
                .padding(bottom = 28.dp),
            verticalArrangement = Arrangement.spacedBy(14.dp),
        ) {
            Text(
                text = "Settings",
                style = MaterialTheme.typography.titleLarge,
            )

            Surface(
                color = MaterialTheme.colorScheme.surfaceContainerLow,
                shape = RoundedCornerShape(10.dp),
                modifier = Modifier.fillMaxWidth(),
            ) {
                Column(
                    modifier = Modifier.padding(14.dp),
                    verticalArrangement = Arrangement.spacedBy(8.dp),
                ) {
                    DetailMetaRow("Server", hostLabel)
                    DetailMetaRow("Device", config.deviceName.ifBlank { "Unnamed" })
                    DetailMetaRow("History window", retentionLabel)
                    DetailMetaRow("Sync status", syncStatus)
                    DetailMetaRow(
                        "Capabilities",
                        config.capabilities.sorted().joinToString(", ").ifBlank { "none" },
                    )
                }
            }

            OutlinedTextField(
                value = handoffDraft,
                onValueChange = { handoffDraft = it },
                label = { Text("Handoff target device") },
                placeholder = { Text("MacBook") },
                singleLine = true,
                shape = RoundedCornerShape(10.dp),
                modifier = Modifier.fillMaxWidth(),
            )

            SettingsSwitchRow(
                title = "Auto-apply desktop copies",
                subtitle = "Update clipboard while Shelf is open (skips sensitive items)",
                checked = config.autoApplyDesktopCopies,
                onCheckedChange = onToggleAutoApply,
            )

            if (isPersonal) {
                HorizontalDivider(color = MaterialTheme.colorScheme.outlineVariant)
                SettingsSwitchRow(
                    title = "Background Tailscale sync",
                    subtitle = "Keep listening when Shelf is closed",
                    checked = config.backgroundSyncEnabled,
                    onCheckedChange = onTogglePersonalSync,
                )
                SettingsSwitchRow(
                    title = "Notify on synced clips",
                    subtitle = "Show a quiet notice when a desktop clip syncs in the background",
                    checked = config.notifyOnSyncedClips,
                    onCheckedChange = onToggleNotifySyncedClips,
                )
                SettingsSwitchRow(
                    title = "Notify on handoffs",
                    subtitle = "Alert when a clip is explicitly handed to this phone",
                    checked = config.notifyOnHandoffs,
                    onCheckedChange = onToggleNotifyHandoffs,
                )
                SettingsSwitchRow(
                    title = "Watch screenshots (ask first)",
                    subtitle = "Prompt privately before uploading new screenshots",
                    checked = config.watchScreenshots,
                    onCheckedChange = onToggleWatchScreenshots,
                )
                SettingsSwitchRow(
                    title = "Auto-upload without asking",
                    subtitle = "Automatically send new screenshots to Shelf",
                    checked = config.autoUploadScreenshots,
                    onCheckedChange = onToggleAutoScreenshots,
                )
                when (mediaAccessStatus) {
                    MediaAccessStatus.PARTIAL -> {
                        Text(
                            text = "Limited photo access granted. Some new screenshots may be missed.",
                            style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                    }
                    MediaAccessStatus.DENIED -> if (config.watchScreenshots || config.autoUploadScreenshots) {
                        Text(
                            text = "Photo access is required to watch screenshots.",
                            style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.error,
                        )
                    }
                    MediaAccessStatus.FULL -> Unit
                }
                if (!notificationsGranted && (config.backgroundSyncEnabled || config.watchScreenshots)) {
                    Text(
                        text = "Notifications are disabled. Sync status and confirmation prompts won't appear.",
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }
                OutlinedButton(
                    onClick = onOpenImeSettings,
                    shape = RoundedCornerShape(8.dp),
                    modifier = Modifier.fillMaxWidth(),
                ) {
                    Icon(
                        imageVector = Icons.Rounded.Keyboard,
                        contentDescription = null,
                        modifier = Modifier.size(18.dp),
                    )
                    Spacer(modifier = Modifier.width(8.dp))
                    Text("Enable Keyboard Strip")
                }
            }

            OutlinedButton(
                onClick = onOpenNotificationSettings,
                shape = RoundedCornerShape(8.dp),
                modifier = Modifier.fillMaxWidth(),
            ) {
                Icon(
                    imageVector = Icons.Rounded.Notifications,
                    contentDescription = null,
                    modifier = Modifier.size(18.dp),
                )
                Spacer(modifier = Modifier.width(8.dp))
                Text("Notification channels")
            }

            HorizontalDivider(color = MaterialTheme.colorScheme.outlineVariant)

            OutlinedButton(
                onClick = onDisconnect,
                shape = RoundedCornerShape(8.dp),
                colors = ButtonDefaults.outlinedButtonColors(
                    contentColor = MaterialTheme.colorScheme.error,
                ),
                border = BorderStroke(1.dp, MaterialTheme.colorScheme.error.copy(alpha = 0.5f)),
                modifier = Modifier.fillMaxWidth(),
            ) {
                Text("Disconnect")
            }
        }
    }
}

@Composable
private fun SettingsSwitchRow(
    title: String,
    subtitle: String,
    checked: Boolean,
    onCheckedChange: (Boolean) -> Unit,
) {
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .toggleable(
                value = checked,
                role = Role.Switch,
                onValueChange = onCheckedChange,
            )
            .padding(vertical = 4.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        Column(modifier = Modifier.weight(1f)) {
            Text(
                text = title,
                style = MaterialTheme.typography.bodyLarge,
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
            onCheckedChange = null,
        )
    }
}

private fun formatProvenance(item: InboxItem): String = buildList {
    val sourceApp = item.sourceApp?.trim()?.takeIf { it.isNotEmpty() }
    val fromDevice = item.fromDevice?.trim()?.takeIf { it.isNotEmpty() }
    val actorName = item.actor?.name?.trim()?.takeIf { it.isNotEmpty() }
    sourceApp?.let(::add)
    fromDevice?.takeIf { !it.equals(sourceApp, ignoreCase = true) }?.let(::add)
    actorName
        ?.takeIf { !it.equals(sourceApp, ignoreCase = true) && !it.equals(fromDevice, ignoreCase = true) }
        ?.let(::add)
}.joinToString(" · ")

private fun formatTimestamp(ms: Long): String? {
    if (ms <= 0L) return null
    return runCatching {
        DateFormat.getDateTimeInstance(DateFormat.MEDIUM, DateFormat.SHORT).format(Date(ms))
    }.getOrNull()
}
