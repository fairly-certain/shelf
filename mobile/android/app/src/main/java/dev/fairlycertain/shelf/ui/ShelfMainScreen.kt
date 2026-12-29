package dev.fairlycertain.shelf.ui

import android.os.Build
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.WindowInsetsSides
import androidx.compose.foundation.layout.consumeWindowInsets
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.ime
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.navigationBars
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.only
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawing
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.layout.windowInsetsPadding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.itemsIndexed
import androidx.compose.foundation.lazy.rememberLazyListState
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.rounded.CameraAlt
import androidx.compose.material.icons.rounded.Close
import androidx.compose.material.icons.rounded.ContentPaste
import androidx.compose.material.icons.rounded.Edit
import androidx.compose.material.icons.rounded.Search
import androidx.compose.material.icons.rounded.Settings
import androidx.compose.material3.Button
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.FilledTonalIconButton
import androidx.compose.material3.FilterChip
import androidx.compose.material3.FilterChipDefaults
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.IconButtonDefaults
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.ModalBottomSheet
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Snackbar
import androidx.compose.material3.SnackbarHost
import androidx.compose.material3.SnackbarHostState
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TextField
import androidx.compose.material3.TextFieldDefaults
import androidx.compose.material3.pulltorefresh.PullToRefreshBox
import androidx.compose.material3.pulltorefresh.PullToRefreshDefaults
import androidx.compose.material3.pulltorefresh.rememberPullToRefreshState
import androidx.compose.material3.rememberModalBottomSheetState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.derivedStateOf
import androidx.compose.runtime.getValue
import androidx.compose.runtime.produceState
import androidx.compose.runtime.remember
import kotlinx.coroutines.delay
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.ImageBitmap
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalFocusManager
import androidx.compose.ui.semantics.CustomAccessibilityAction
import androidx.compose.ui.semantics.customActions
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import dev.fairlycertain.shelf.data.InboxItem
import dev.fairlycertain.shelf.data.ShelfConfig

internal enum class FeedFilter(
    val label: String,
    val kindParam: String?,
    val savedOnly: Boolean,
) {
    ALL("All", null, false),
    SAVED("Saved", null, true),
    CODE("Code", "code", false),
    LINKS("Links", "link", false),
    IMAGES("Images", "image", false),
    FILES("Files", "file", false),
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
internal fun ShelfMainScreen(
    config: ShelfConfig,
    snackbarHostState: SnackbarHostState,
    tokenRevoked: Boolean,
    liveEventsForbidden: Boolean,
    connectionNotice: String?,
    connectionDetail: String?,
    nowItem: InboxItem?,
    nowLoading: Boolean,
    canUndoLead: Boolean,
    searchQuery: String,
    exactWordsOnly: Boolean,
    selectedFilter: FeedFilter,
    searchItems: List<InboxItem>,
    searchLoading: Boolean,
    isRefreshing: Boolean,
    searchError: String?,
    paginationError: String?,
    meaningNote: String?,
    searchHasMore: Boolean,
    multiDevice: Boolean,
    fallbackHostName: String?,
    onLoadThumb: suspend (String) -> ImageBitmap?,
    onOpenSettings: () -> Unit,
    onRefresh: () -> Unit,
    onSwitchToFallbackHost: (() -> Unit)?,
    onPairAgain: () -> Unit,
    onAction: (InboxItem, ClipActionKind) -> Unit,
    onUndo: () -> Unit,
    onSendClipboard: () -> Unit,
    onOpenTypeSheet: () -> Unit,
    onOpenSnap: () -> Unit,
    onSearchQueryChange: (String) -> Unit,
    onToggleExactWords: () -> Unit,
    onFilterChange: (FeedFilter) -> Unit,
    onSelectItem: (InboxItem) -> Unit,
    onLoadMore: () -> Unit,
) {
    val focusManager = LocalFocusManager.current
    val density = LocalDensity.current
    val isImeVisible = WindowInsets.ime.getBottom(density) > 0
    val clockNowMs by produceState(initialValue = System.currentTimeMillis()) {
        while (true) {
            delay(30_000L)
            value = System.currentTimeMillis()
        }
    }
    val listState = rememberLazyListState()
    val pullState = rememberPullToRefreshState()

    val showLeadClip = config.hasCapability("now:read") &&
        searchQuery.isBlank() &&
        selectedFilter == FeedFilter.ALL &&
        nowItem != null

    val displayedItems = remember(searchItems, showLeadClip, nowItem?.id) {
        if (showLeadClip) {
            searchItems.filter { it.id != nowItem.id }
        } else {
            searchItems
        }
    }

    val firstMeaningIndex = remember(displayedItems, searchQuery, exactWordsOnly) {
        if (searchQuery.isNotBlank() && !exactWordsOnly) {
            displayedItems.indexOfFirst { it.matchSource == "meaning" }
        } else {
            -1
        }
    }

    val shouldLoadMore by remember(searchHasMore, searchLoading, searchError, paginationError, displayedItems.size) {
        derivedStateOf {
            if (!searchHasMore || searchLoading || searchError != null || paginationError != null || displayedItems.isEmpty()) {
                false
            } else {
                val lastVisible = listState.layoutInfo.visibleItemsInfo.lastOrNull()?.index ?: -1
                val totalItems = listState.layoutInfo.totalItemsCount
                totalItems > 0 && lastVisible >= totalItems - 6
            }
        }
    }

    LaunchedEffect(shouldLoadMore, displayedItems.size) {
        if (shouldLoadMore) {
            onLoadMore()
        }
    }

    val chipColors = FilterChipDefaults.filterChipColors(
        selectedContainerColor = MaterialTheme.colorScheme.secondaryContainer,
        selectedLabelColor = MaterialTheme.colorScheme.onSecondaryContainer,
        selectedLeadingIconColor = MaterialTheme.colorScheme.onSecondaryContainer,
    )

    CompositionLocalProvider(LocalClockNowMs provides clockNowMs) {
    Scaffold(
        containerColor = MaterialTheme.colorScheme.background,
        snackbarHost = {
            SnackbarHost(hostState = snackbarHostState) { data ->
                Snackbar(
                    snackbarData = data,
                    modifier = if (data.visuals.actionLabel != null && Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                        Modifier.padding(bottom = 32.dp)
                    } else {
                        Modifier
                    },
                )
            }
        },
        topBar = {
            Surface(
                color = MaterialTheme.colorScheme.background,
                modifier = Modifier.fillMaxWidth(),
            ) {
                Box(
                    modifier = Modifier
                        .fillMaxWidth()
                        .windowInsetsPadding(
                            WindowInsets.safeDrawing.only(
                                WindowInsetsSides.Top + WindowInsetsSides.Horizontal,
                            ),
                        ),
                    contentAlignment = Alignment.TopCenter,
                ) {
                    Column(
                        modifier = Modifier
                            .widthIn(max = 640.dp)
                            .fillMaxWidth(),
                    ) {
                        Row(
                            modifier = Modifier
                                .fillMaxWidth()
                                .padding(start = 16.dp, end = 8.dp, top = 8.dp, bottom = 4.dp),
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.spacedBy(4.dp),
                        ) {
                            TextField(
                                value = searchQuery,
                                onValueChange = onSearchQueryChange,
                                modifier = Modifier
                                    .weight(1f)
                                    .heightIn(min = 52.dp),
                                shape = CircleShape,
                                singleLine = true,
                                placeholder = {
                                    Text(
                                        text = "Search clips",
                                        maxLines = 1,
                                        overflow = TextOverflow.Ellipsis,
                                    )
                                },
                                leadingIcon = {
                                    Icon(
                                        imageVector = Icons.Rounded.Search,
                                        contentDescription = null,
                                        tint = MaterialTheme.colorScheme.onSurfaceVariant,
                                    )
                                },
                                trailingIcon = if (searchQuery.isNotEmpty()) {
                                    {
                                        IconButton(onClick = { onSearchQueryChange("") }) {
                                            Icon(
                                                imageVector = Icons.Rounded.Close,
                                                contentDescription = "Clear search",
                                            )
                                        }
                                    }
                                } else {
                                    null
                                },
                                colors = TextFieldDefaults.colors(
                                    focusedContainerColor = MaterialTheme.colorScheme.surfaceContainerLowest,
                                    unfocusedContainerColor = MaterialTheme.colorScheme.surfaceContainerLowest,
                                    disabledContainerColor = MaterialTheme.colorScheme.surfaceContainerLowest,
                                    focusedIndicatorColor = Color.Transparent,
                                    unfocusedIndicatorColor = Color.Transparent,
                                    disabledIndicatorColor = Color.Transparent,
                                    errorIndicatorColor = Color.Transparent,
                                ),
                                keyboardOptions = KeyboardOptions(imeAction = ImeAction.Search),
                                keyboardActions = KeyboardActions(
                                    onSearch = { focusManager.clearFocus() },
                                ),
                            )

                            IconButton(
                                onClick = onOpenSettings,
                                modifier = Modifier.size(48.dp),
                            ) {
                                Icon(
                                    imageVector = Icons.Rounded.Settings,
                                    contentDescription = "Settings",
                                    tint = MaterialTheme.colorScheme.onSurfaceVariant,
                                )
                            }
                        }

                        Row(
                            modifier = Modifier
                                .fillMaxWidth()
                                .horizontalScroll(rememberScrollState())
                                .padding(horizontal = 16.dp, vertical = 4.dp),
                            horizontalArrangement = Arrangement.spacedBy(8.dp),
                            verticalAlignment = Alignment.CenterVertically,
                        ) {
                            if (searchQuery.isNotBlank()) {
                                FilterChip(
                                    selected = exactWordsOnly,
                                    onClick = onToggleExactWords,
                                    label = {
                                        Text(
                                            text = "Exact words",
                                            maxLines = 1,
                                            modifier = Modifier.padding(vertical = 6.dp),
                                        )
                                    },
                                    colors = chipColors,
                                )
                            }
                            FeedFilter.entries.forEach { filter ->
                                FilterChip(
                                    selected = selectedFilter == filter,
                                    onClick = { onFilterChange(filter) },
                                    label = {
                                        Text(
                                            text = filter.label,
                                            maxLines = 1,
                                            modifier = Modifier.padding(vertical = 6.dp),
                                        )
                                    },
                                    colors = chipColors,
                                )
                            }
                        }

                        if (searchLoading && (displayedItems.isNotEmpty() || showLeadClip)) {
                            LinearProgressIndicator(
                                modifier = Modifier
                                    .fillMaxWidth()
                                    .height(2.dp),
                            )
                        }
                    }
                }
            }
        },
        bottomBar = {
            if (config.hasCapability("clip:write") && !isImeVisible) {
                Surface(
                    color = MaterialTheme.colorScheme.surfaceContainer,
                    modifier = Modifier.fillMaxWidth(),
                ) {
                    Column(
                        modifier = Modifier.fillMaxWidth(),
                        horizontalAlignment = Alignment.CenterHorizontally,
                    ) {
                        HorizontalDivider(
                            thickness = 1.dp,
                            color = MaterialTheme.colorScheme.outlineVariant,
                        )
                        Box(
                            modifier = Modifier
                                .fillMaxWidth()
                                .windowInsetsPadding(WindowInsets.navigationBars)
                                .windowInsetsPadding(
                                    WindowInsets.safeDrawing.only(WindowInsetsSides.Horizontal),
                                ),
                            contentAlignment = Alignment.Center,
                        ) {
                            Row(
                                modifier = Modifier
                                    .widthIn(max = 640.dp)
                                    .fillMaxWidth()
                                    .padding(horizontal = 16.dp, vertical = 10.dp),
                                horizontalArrangement = Arrangement.spacedBy(10.dp),
                                verticalAlignment = Alignment.CenterVertically,
                            ) {
                                Button(
                                    onClick = onSendClipboard,
                                    modifier = Modifier
                                        .weight(1f)
                                        .heightIn(min = 48.dp),
                                ) {
                                    Icon(
                                        imageVector = Icons.Rounded.ContentPaste,
                                        contentDescription = null,
                                        modifier = Modifier.size(18.dp),
                                    )
                                    Spacer(modifier = Modifier.width(8.dp))
                                    Text(
                                        text = "Send clipboard",
                                        maxLines = 1,
                                        overflow = TextOverflow.Ellipsis,
                                    )
                                }

                                val tonalColors = IconButtonDefaults.filledTonalIconButtonColors(
                                    containerColor = MaterialTheme.colorScheme.secondaryContainer,
                                    contentColor = MaterialTheme.colorScheme.onSecondaryContainer,
                                )

                                FilledTonalIconButton(
                                    onClick = onOpenTypeSheet,
                                    colors = tonalColors,
                                    modifier = Modifier.size(48.dp),
                                ) {
                                    Icon(
                                        imageVector = Icons.Rounded.Edit,
                                        contentDescription = "Type a note",
                                    )
                                }

                                FilledTonalIconButton(
                                    onClick = onOpenSnap,
                                    colors = tonalColors,
                                    modifier = Modifier.size(48.dp),
                                ) {
                                    Icon(
                                        imageVector = Icons.Rounded.CameraAlt,
                                        contentDescription = "Send a photo",
                                    )
                                }
                            }
                        }
                    }
                }
            }
        },
    ) { innerPadding ->
        PullToRefreshBox(
            isRefreshing = isRefreshing,
            onRefresh = onRefresh,
            state = pullState,
            indicator = {
                PullToRefreshDefaults.Indicator(
                    state = pullState,
                    isRefreshing = isRefreshing,
                    modifier = Modifier
                        .align(Alignment.TopCenter)
                        .padding(top = innerPadding.calculateTopPadding()),
                )
            },
            modifier = Modifier
                .fillMaxSize()
                .consumeWindowInsets(innerPadding)
                .imePadding(),
        ) {
            Box(
                modifier = Modifier
                    .fillMaxSize()
                    .windowInsetsPadding(
                        WindowInsets.safeDrawing.only(WindowInsetsSides.Horizontal),
                    ),
                contentAlignment = Alignment.TopCenter,
            ) {
                LazyColumn(
                    state = listState,
                    contentPadding = PaddingValues(
                        start = 16.dp,
                        end = 16.dp,
                        top = innerPadding.calculateTopPadding() + 8.dp,
                        bottom = innerPadding.calculateBottomPadding() + 16.dp,
                    ),
                    verticalArrangement = Arrangement.spacedBy(8.dp),
                    modifier = Modifier
                        .widthIn(max = 640.dp)
                        .fillMaxSize()
                        .semantics {
                            customActions = listOf(
                                CustomAccessibilityAction("Refresh") {
                                    onRefresh()
                                    true
                                },
                            )
                        },
                ) {
                    if (tokenRevoked) {
                        item(key = "banner-token-revoked") {
                            Surface(
                                shape = RoundedCornerShape(12.dp),
                                color = MaterialTheme.colorScheme.errorContainer,
                                modifier = Modifier.fillMaxWidth(),
                            ) {
                                Row(
                                    modifier = Modifier
                                        .fillMaxWidth()
                                        .padding(start = 16.dp, end = 8.dp, top = 8.dp, bottom = 8.dp),
                                    verticalAlignment = Alignment.CenterVertically,
                                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                                ) {
                                    Text(
                                        text = "This device token was revoked.",
                                        style = MaterialTheme.typography.bodyMedium,
                                        color = MaterialTheme.colorScheme.onErrorContainer,
                                        modifier = Modifier.weight(1f),
                                    )
                                    TextButton(onClick = onPairAgain) {
                                        Text(
                                            text = "Pair again",
                                            color = MaterialTheme.colorScheme.onErrorContainer,
                                            maxLines = 1,
                                        )
                                    }
                                }
                            }
                        }
                    }

                    val hasVisibleClips = displayedItems.isNotEmpty() || showLeadClip
                    if (connectionNotice != null && !tokenRevoked && hasVisibleClips) {
                        item(key = "banner-connection") {
                            Surface(
                                shape = RoundedCornerShape(12.dp),
                                color = MaterialTheme.colorScheme.surfaceContainerLow,
                                modifier = Modifier.fillMaxWidth(),
                            ) {
                                Column(
                                    modifier = Modifier
                                        .fillMaxWidth()
                                        .padding(start = 16.dp, end = 8.dp, top = 10.dp, bottom = 6.dp),
                                    verticalArrangement = Arrangement.spacedBy(4.dp),
                                ) {
                                    Text(
                                        text = connectionNotice,
                                        style = MaterialTheme.typography.bodySmall,
                                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                                    )
                                    if (!connectionDetail.isNullOrBlank()) {
                                        Text(
                                            text = connectionDetail,
                                            style = MaterialTheme.typography.labelSmall,
                                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                                        )
                                    }
                                    Row(
                                        modifier = Modifier.fillMaxWidth(),
                                        horizontalArrangement = Arrangement.End,
                                        verticalAlignment = Alignment.CenterVertically,
                                    ) {
                                        if (fallbackHostName != null && onSwitchToFallbackHost != null) {
                                            TextButton(onClick = onSwitchToFallbackHost) {
                                                Text("Use $fallbackHostName", maxLines = 1)
                                            }
                                        } else {
                                            TextButton(onClick = onOpenSettings) {
                                                Text("Settings", maxLines = 1)
                                            }
                                        }
                                        TextButton(onClick = onRefresh) {
                                            Text("Try again", maxLines = 1)
                                        }
                                    }
                                }
                            }
                        }
                    }

                    if (liveEventsForbidden && !tokenRevoked) {
                        item(key = "banner-live-events") {
                            Text(
                                text = "Live updates aren't enabled for this token. Pull down to refresh.",
                                style = MaterialTheme.typography.bodySmall,
                                color = MaterialTheme.colorScheme.onSurfaceVariant,
                                modifier = Modifier
                                    .fillMaxWidth()
                                    .padding(horizontal = 4.dp, vertical = 2.dp),
                            )
                        }
                    }

                    if (meaningNote != null && searchQuery.isNotBlank() && !exactWordsOnly) {
                        item(key = "banner-meaning-note") {
                            Text(
                                text = meaningNote,
                                style = MaterialTheme.typography.bodySmall,
                                color = MaterialTheme.colorScheme.onSurfaceVariant,
                                modifier = Modifier
                                    .fillMaxWidth()
                                    .padding(vertical = 2.dp),
                            )
                        }
                    }

                    if (searchError != null && (!hasVisibleClips || connectionNotice == null)) {
                        val listEmpty = displayedItems.isEmpty() && !showLeadClip
                        item(key = "banner-search-error") {
                            val bannerContentColor = if (listEmpty) {
                                MaterialTheme.colorScheme.onErrorContainer
                            } else {
                                MaterialTheme.colorScheme.onSurfaceVariant
                            }
                            Surface(
                                shape = RoundedCornerShape(12.dp),
                                color = if (listEmpty) {
                                    MaterialTheme.colorScheme.errorContainer
                                } else {
                                    MaterialTheme.colorScheme.surfaceContainerLow
                                },
                                modifier = Modifier.fillMaxWidth(),
                            ) {
                                Column(
                                    modifier = Modifier
                                        .fillMaxWidth()
                                        .padding(start = 16.dp, end = 8.dp, top = 10.dp, bottom = 6.dp),
                                    verticalArrangement = Arrangement.spacedBy(4.dp),
                                ) {
                                    Text(
                                        text = searchError,
                                        style = MaterialTheme.typography.bodyMedium,
                                        color = bannerContentColor,
                                    )
                                    if (!connectionDetail.isNullOrBlank()) {
                                        Text(
                                            text = connectionDetail,
                                            style = MaterialTheme.typography.labelSmall,
                                            color = bannerContentColor.copy(alpha = 0.85f),
                                        )
                                    }
                                    Row(
                                        modifier = Modifier.fillMaxWidth(),
                                        horizontalArrangement = Arrangement.End,
                                        verticalAlignment = Alignment.CenterVertically,
                                    ) {
                                        if (fallbackHostName != null && onSwitchToFallbackHost != null) {
                                            TextButton(onClick = onSwitchToFallbackHost) {
                                                Text(
                                                    text = "Use $fallbackHostName",
                                                    color = if (listEmpty) bannerContentColor else MaterialTheme.colorScheme.primary,
                                                    maxLines = 1,
                                                )
                                            }
                                        } else {
                                            TextButton(onClick = onOpenSettings) {
                                                Text(
                                                    text = "Settings",
                                                    color = if (listEmpty) bannerContentColor else MaterialTheme.colorScheme.primary,
                                                    maxLines = 1,
                                                )
                                            }
                                        }
                                        TextButton(onClick = onRefresh) {
                                            Text(
                                                text = "Try again",
                                                color = if (listEmpty) bannerContentColor else MaterialTheme.colorScheme.primary,
                                                maxLines = 1,
                                            )
                                        }
                                    }
                                }
                            }
                        }
                    }

                    if (showLeadClip) {
                        item(key = "lead-${nowItem.id}") {
                            LeadClipCard(
                                item = nowItem,
                                config = config,
                                canUndoLead = canUndoLead,
                                multiDevice = multiDevice,
                                onLoadThumb = onLoadThumb,
                                onSelect = { onSelectItem(nowItem) },
                                onAction = { action -> onAction(nowItem, action) },
                                onUndo = onUndo,
                            )
                        }
                    }

                    if ((searchLoading || nowLoading) && displayedItems.isEmpty() && !showLeadClip) {
                        item(key = "initial-loading") {
                            LinearProgressIndicator(
                                modifier = Modifier
                                    .fillMaxWidth()
                                    .padding(vertical = 12.dp),
                            )
                        }
                    } else if (!searchLoading && !nowLoading && searchError == null && displayedItems.isEmpty() && !showLeadClip) {
                        item(key = "empty-state") {
                            val emptyMessage = when {
                                searchQuery.isNotBlank() -> "No matching clips."
                                selectedFilter == FeedFilter.SAVED -> "No saved clips yet."
                                selectedFilter != FeedFilter.ALL -> "No matching clips."
                                else -> "No clips yet."
                            }
                            Text(
                                text = emptyMessage,
                                style = MaterialTheme.typography.bodyMedium,
                                color = MaterialTheme.colorScheme.onSurfaceVariant,
                                textAlign = TextAlign.Center,
                                modifier = Modifier
                                    .fillMaxWidth()
                                    .padding(horizontal = 24.dp, vertical = 48.dp),
                            )
                        }
                    }

                    itemsIndexed(
                        items = displayedItems,
                        key = { _, item -> item.id },
                    ) { index, item ->
                        if (index == firstMeaningIndex && index >= 0) {
                            Row(
                                modifier = Modifier
                                    .fillMaxWidth()
                                    .padding(vertical = 6.dp),
                                verticalAlignment = Alignment.CenterVertically,
                                horizontalArrangement = Arrangement.spacedBy(12.dp),
                            ) {
                                HorizontalDivider(
                                    modifier = Modifier.weight(1f),
                                    color = MaterialTheme.colorScheme.outlineVariant,
                                )
                                Text(
                                    text = "By meaning",
                                    style = MaterialTheme.typography.bodySmall,
                                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                                    maxLines = 1,
                                )
                                HorizontalDivider(
                                    modifier = Modifier.weight(1f),
                                    color = MaterialTheme.colorScheme.outlineVariant,
                                )
                            }
                        }

                        HistoryClipCard(
                            item = item,
                            config = config,
                            multiDevice = multiDevice,
                            onLoadThumb = onLoadThumb,
                            onSelect = { onSelectItem(item) },
                            onAction = { action -> onAction(item, action) },
                        )
                    }

                    if (searchLoading && displayedItems.isNotEmpty()) {
                        item(key = "paging-spinner") {
                            Box(
                                contentAlignment = Alignment.Center,
                                modifier = Modifier
                                    .fillMaxWidth()
                                    .padding(vertical = 12.dp),
                            ) {
                                CircularProgressIndicator(
                                    modifier = Modifier.size(24.dp),
                                    strokeWidth = 2.dp,
                                )
                            }
                        }
                    } else if (paginationError != null && displayedItems.isNotEmpty()) {
                        item(key = "paging-error") {
                            Row(
                                modifier = Modifier
                                    .fillMaxWidth()
                                    .padding(horizontal = 4.dp, vertical = 8.dp),
                                verticalAlignment = Alignment.CenterVertically,
                                horizontalArrangement = Arrangement.Center,
                            ) {
                                Text(
                                    text = paginationError,
                                    style = MaterialTheme.typography.bodySmall,
                                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                                )
                                Spacer(modifier = Modifier.width(4.dp))
                                TextButton(onClick = onLoadMore) {
                                    Text("Try again", maxLines = 1)
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    }
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
internal fun TypeSendSheet(
    text: String,
    isSending: Boolean,
    onTextChange: (String) -> Unit,
    onSend: () -> Unit,
    onDismiss: () -> Unit,
) {
    val sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true)
    val focusRequester = remember { FocusRequester() }

    LaunchedEffect(Unit) {
        focusRequester.requestFocus()
    }

    ModalBottomSheet(
        onDismissRequest = onDismiss,
        sheetState = sheetState,
        containerColor = MaterialTheme.colorScheme.surfaceContainerLow,
    ) {
        Column(
            modifier = Modifier
                .fillMaxWidth()
                .imePadding()
                .navigationBarsPadding()
                .padding(horizontal = 20.dp)
                .padding(bottom = 20.dp),
            verticalArrangement = Arrangement.spacedBy(14.dp),
        ) {
            Text(
                text = "Send a note",
                style = MaterialTheme.typography.titleLarge,
                color = MaterialTheme.colorScheme.onSurface,
            )

            OutlinedTextField(
                value = text,
                onValueChange = onTextChange,
                placeholder = { Text("Type a note or link…") },
                enabled = !isSending,
                minLines = 3,
                maxLines = 8,
                modifier = Modifier
                    .fillMaxWidth()
                    .focusRequester(focusRequester),
                shape = RoundedCornerShape(8.dp),
            )

            Button(
                onClick = onSend,
                enabled = !isSending && text.isNotBlank(),
                modifier = Modifier
                    .fillMaxWidth()
                    .heightIn(min = 48.dp),
            ) {
                if (isSending) {
                    CircularProgressIndicator(
                        modifier = Modifier.size(18.dp),
                        strokeWidth = 2.dp,
                        color = MaterialTheme.colorScheme.onPrimary,
                    )
                    Spacer(modifier = Modifier.width(8.dp))
                    Text("Sending…")
                } else {
                    Text("Send to Shelf")
                }
            }
        }
    }
}
