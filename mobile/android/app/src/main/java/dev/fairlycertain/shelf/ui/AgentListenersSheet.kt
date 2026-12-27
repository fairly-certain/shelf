package dev.fairlycertain.shelf.ui

import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.FilledTonalButton
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.ModalBottomSheet
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.rememberModalBottomSheetState
import androidx.compose.runtime.Composable
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import dev.fairlycertain.shelf.data.TriggerListenerInfo

internal const val LISTEN_COMMAND = "shelf --agent claude events --follow --kind trigger --forever"

internal fun TriggerListenerInfo.acceptsAction(action: String): Boolean =
    actions.isEmpty() || actions.any { it.equals(action, ignoreCase = true) }

internal sealed interface ListenerPresenceState {
    data object Unknown : ListenerPresenceState
    data class Loaded(
        val listeners: List<TriggerListenerInfo>,
        val stale: Boolean = false,
    ) : ListenerPresenceState
    data class Unavailable(val message: String) : ListenerPresenceState
}

internal fun formatTriggerSentMessage(
    listeners: List<TriggerListenerInfo>,
    count: Int?,
): String {
    val distinct = listeners.map { it.name.trim() }.filter { it.isNotEmpty() }.distinct()
    return when {
        distinct.size == 1 -> "Trigger saved. ${distinct[0]} is listening"
        distinct.size == 2 -> "Trigger saved. ${distinct[0]} and ${distinct[1]} are listening"
        distinct.size >= 3 -> "Trigger saved. ${distinct[0]} and ${distinct.size - 1} others are listening"
        count != null && count > 0 -> {
            if (count == 1) "Trigger saved. 1 agent is listening"
            else "Trigger saved. $count agents are listening"
        }
        else -> "Trigger saved. Listener status unavailable."
    }
}

internal fun formatAgentListenersSummary(state: ListenerPresenceState): String = when (state) {
    ListenerPresenceState.Unknown -> "Not checked"
    is ListenerPresenceState.Unavailable -> "Unavailable"
    is ListenerPresenceState.Loaded -> {
        val named = state.listeners.filter { it.name.isNotBlank() }
        val distinctAsk = named
            .filter { it.acceptsAction("ask_agent") }
            .map { it.name.trim() }
            .distinct()
        val base = when {
            named.isEmpty() -> "None"
            distinctAsk.isEmpty() -> "Other actions only"
            distinctAsk.size == 1 -> distinctAsk[0]
            else -> "${distinctAsk[0]} +${distinctAsk.size - 1}"
        }
        if (state.stale) "$base (offline)" else base
    }
}

@Composable
private fun ListenerSetupCard(
    hostLabel: String,
    cardBorder: BorderStroke?,
) {
    Surface(
        shape = RoundedCornerShape(8.dp),
        color = MaterialTheme.colorScheme.surfaceContainerLowest,
        border = cardBorder,
        modifier = Modifier.fillMaxWidth(),
    ) {
        Column(
            modifier = Modifier
                .fillMaxWidth()
                .padding(14.dp),
            verticalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            Text(
                text = "Run this on $hostLabel, or have an MCP agent call shelf_wait:",
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
            SelectionContainer {
                Text(
                    text = LISTEN_COMMAND,
                    style = ShelfCodeTextStyle,
                    color = MaterialTheme.colorScheme.onSurface,
                    modifier = Modifier.fillMaxWidth(),
                )
            }
            Text(
                text = "Long-running tools can also register with shelf listeners register --name claude.",
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }
    }
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
internal fun AgentListenersSheet(
    hostLabel: String,
    presenceState: ListenerPresenceState,
    pendingItemId: String?,
    isRefreshing: Boolean,
    refreshError: String?,
    onCopyCommand: (String) -> Unit,
    onSaveTriggerAnyway: (String) -> Unit,
    onRefreshListeners: () -> Unit,
    onDismiss: () -> Unit,
) {
    val sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true)
    val fontScale = LocalDensity.current.fontScale
    val highContrast = LocalHighContrast.current
    val cardBorder = if (highContrast) {
        BorderStroke(1.dp, MaterialTheme.colorScheme.outline)
    } else {
        null
    }
    val tonalColors = ButtonDefaults.filledTonalButtonColors(
        containerColor = MaterialTheme.colorScheme.secondaryContainer,
        contentColor = MaterialTheme.colorScheme.onSecondaryContainer,
    )
    val showNoListenerMode = pendingItemId != null ||
        (presenceState is ListenerPresenceState.Loaded && presenceState.listeners.isEmpty())

    ModalBottomSheet(
        onDismissRequest = onDismiss,
        sheetState = sheetState,
        containerColor = MaterialTheme.colorScheme.surfaceContainerLow,
    ) {
        Column(modifier = Modifier.fillMaxWidth()) {
            Column(
                modifier = Modifier
                    .fillMaxWidth()
                    .weight(1f, fill = false)
                    .verticalScroll(rememberScrollState())
                    .padding(horizontal = 20.dp)
                    .padding(bottom = 16.dp),
                verticalArrangement = Arrangement.spacedBy(14.dp),
            ) {
                when {
                    showNoListenerMode -> {
                        Text(
                            text = "No agent is listening",
                            style = MaterialTheme.typography.titleLarge,
                            color = MaterialTheme.colorScheme.onSurface,
                        )
                        if (isRefreshing) {
                            LinearProgressIndicator(modifier = Modifier.fillMaxWidth())
                        }
                        if (!refreshError.isNullOrBlank()) {
                            Text(
                                text = refreshError,
                                style = MaterialTheme.typography.bodySmall,
                                color = MaterialTheme.colorScheme.error,
                            )
                        }
                        if (pendingItemId == null &&
                            presenceState is ListenerPresenceState.Loaded &&
                            presenceState.stale
                        ) {
                            Text(
                                text = "Last checked before connection was lost.",
                                style = MaterialTheme.typography.bodySmall,
                                color = MaterialTheme.colorScheme.onSurfaceVariant,
                            )
                        }
                        Text(
                            text = "Ask agent sends a clip to a coding agent or script listening on $hostLabel. Shelf stays neutral and does not run AI models on its own, so something needs to be listening on your computer first.",
                            style = MaterialTheme.typography.bodyMedium,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                        ListenerSetupCard(hostLabel = hostLabel, cardBorder = cardBorder)
                    }
                    presenceState is ListenerPresenceState.Unknown ||
                        presenceState is ListenerPresenceState.Unavailable -> {
                        val errorText = refreshError?.takeIf { it.isNotBlank() }
                            ?: (presenceState as? ListenerPresenceState.Unavailable)?.message
                        Text(
                            text = "Agent listeners",
                            style = MaterialTheme.typography.titleLarge,
                            color = MaterialTheme.colorScheme.onSurface,
                        )
                        if (isRefreshing) {
                            LinearProgressIndicator(modifier = Modifier.fillMaxWidth())
                        }
                        if (!errorText.isNullOrBlank()) {
                            Text(
                                text = errorText,
                                style = MaterialTheme.typography.bodySmall,
                                color = MaterialTheme.colorScheme.error,
                            )
                        }
                        val bodyText = when {
                            presenceState is ListenerPresenceState.Unavailable ->
                                "Couldn't check listeners on $hostLabel right now. Shelf stays neutral and does not run AI models on its own."
                            isRefreshing ->
                                "Checking which coding agents or scripts are listening on $hostLabel. Shelf stays neutral and does not run AI models on its own."
                            else ->
                                "Listener status on $hostLabel hasn't been checked yet. Shelf stays neutral and does not run AI models on its own."
                        }
                        Text(
                            text = bodyText,
                            style = MaterialTheme.typography.bodyMedium,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                        ListenerSetupCard(hostLabel = hostLabel, cardBorder = cardBorder)
                    }
                    presenceState is ListenerPresenceState.Loaded -> {
                        val listeners = presenceState.listeners
                        Text(
                            text = "Agent listeners",
                            style = MaterialTheme.typography.titleLarge,
                            color = MaterialTheme.colorScheme.onSurface,
                        )
                        if (isRefreshing) {
                            LinearProgressIndicator(modifier = Modifier.fillMaxWidth())
                        }
                        if (!refreshError.isNullOrBlank()) {
                            Text(
                                text = refreshError,
                                style = MaterialTheme.typography.bodySmall,
                                color = MaterialTheme.colorScheme.error,
                            )
                        }
                        Text(
                            text = "Active trigger listeners on $hostLabel:",
                            style = MaterialTheme.typography.bodyMedium,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                        if (presenceState.stale) {
                            Text(
                                text = "Showing last known listeners. Refresh when back online.",
                                style = MaterialTheme.typography.bodySmall,
                                color = MaterialTheme.colorScheme.onSurfaceVariant,
                            )
                        }
                        if (listeners.none { it.acceptsAction("ask_agent") }) {
                            Text(
                                text = "None of these listen for Ask agent.",
                                style = MaterialTheme.typography.bodySmall,
                                color = MaterialTheme.colorScheme.onSurfaceVariant,
                            )
                        }
                        Surface(
                            shape = RoundedCornerShape(8.dp),
                            color = MaterialTheme.colorScheme.surfaceContainerLowest,
                            border = cardBorder,
                            modifier = Modifier.fillMaxWidth(),
                        ) {
                            Column(modifier = Modifier.fillMaxWidth()) {
                                listeners.forEachIndexed { index, listener ->
                                    if (index > 0) {
                                        HorizontalDivider(color = MaterialTheme.colorScheme.outlineVariant)
                                    }
                                    Column(
                                        modifier = Modifier
                                            .fillMaxWidth()
                                            .padding(14.dp),
                                        verticalArrangement = Arrangement.spacedBy(2.dp),
                                    ) {
                                        Text(
                                            text = listener.name,
                                            style = MaterialTheme.typography.bodyLarge,
                                            color = MaterialTheme.colorScheme.onSurface,
                                        )
                                        Text(
                                            text = if (listener.actions.isEmpty()) {
                                                "All actions"
                                            } else {
                                                "Only: ${listener.actions.joinToString(", ")}"
                                            },
                                            style = MaterialTheme.typography.bodySmall,
                                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                                        )
                                    }
                                }
                            }
                        }
                        Text(
                            text = "Add another listener with shelf --agent <name> events --follow --kind trigger --forever.",
                            style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                    }
                }
            }

            Surface(
                color = MaterialTheme.colorScheme.surfaceContainerLow,
                modifier = Modifier.fillMaxWidth(),
            ) {
                Column(modifier = Modifier.fillMaxWidth()) {
                    HorizontalDivider(
                        thickness = 1.dp,
                        color = MaterialTheme.colorScheme.outlineVariant,
                    )
                    BoxWithConstraints(
                        modifier = Modifier
                            .fillMaxWidth()
                            .padding(horizontal = 20.dp, vertical = 12.dp)
                            .navigationBarsPadding(),
                    ) {
                        val stackButtons = fontScale > 1.2f || maxWidth < 360.dp || pendingItemId != null
                        val primaryLabel: String
                        val primaryEnabled: Boolean
                        val primaryClick: () -> Unit
                        val secondaryLabel: String
                        val secondaryEnabled: Boolean
                        val secondaryClick: () -> Unit

                        if (showNoListenerMode) {
                            primaryLabel = "Copy command"
                            primaryEnabled = true
                            primaryClick = { onCopyCommand(LISTEN_COMMAND) }
                            if (pendingItemId != null) {
                                secondaryLabel = "Save trigger anyway"
                                secondaryEnabled = true
                                secondaryClick = { onSaveTriggerAnyway(pendingItemId) }
                            } else {
                                secondaryLabel = "Refresh"
                                secondaryEnabled = !isRefreshing
                                secondaryClick = onRefreshListeners
                            }
                        } else {
                            primaryLabel = "Refresh"
                            primaryEnabled = !isRefreshing
                            primaryClick = onRefreshListeners
                            secondaryLabel = "Copy command"
                            secondaryEnabled = true
                            secondaryClick = { onCopyCommand(LISTEN_COMMAND) }
                        }

                        if (stackButtons) {
                            Column(
                                modifier = Modifier.fillMaxWidth(),
                                verticalArrangement = Arrangement.spacedBy(8.dp),
                            ) {
                                Button(
                                    onClick = primaryClick,
                                    enabled = primaryEnabled,
                                    modifier = Modifier
                                        .fillMaxWidth()
                                        .heightIn(min = 48.dp),
                                ) {
                                    Text(
                                        text = primaryLabel,
                                        maxLines = 2,
                                        overflow = TextOverflow.Ellipsis,
                                    )
                                }
                                FilledTonalButton(
                                    onClick = secondaryClick,
                                    enabled = secondaryEnabled,
                                    colors = tonalColors,
                                    modifier = Modifier
                                        .fillMaxWidth()
                                        .heightIn(min = 48.dp),
                                ) {
                                    Text(
                                        text = secondaryLabel,
                                        maxLines = 2,
                                        overflow = TextOverflow.Ellipsis,
                                    )
                                }
                            }
                        } else {
                            Row(
                                modifier = Modifier.fillMaxWidth(),
                                horizontalArrangement = Arrangement.spacedBy(10.dp),
                            ) {
                                Button(
                                    onClick = primaryClick,
                                    enabled = primaryEnabled,
                                    modifier = Modifier
                                        .weight(1f)
                                        .heightIn(min = 48.dp),
                                ) {
                                    Text(
                                        text = primaryLabel,
                                        maxLines = 1,
                                        overflow = TextOverflow.Ellipsis,
                                    )
                                }
                                FilledTonalButton(
                                    onClick = secondaryClick,
                                    enabled = secondaryEnabled,
                                    colors = tonalColors,
                                    modifier = Modifier
                                        .weight(1f)
                                        .heightIn(min = 48.dp),
                                ) {
                                    Text(
                                        text = secondaryLabel,
                                        maxLines = 1,
                                        overflow = TextOverflow.Ellipsis,
                                    )
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}
