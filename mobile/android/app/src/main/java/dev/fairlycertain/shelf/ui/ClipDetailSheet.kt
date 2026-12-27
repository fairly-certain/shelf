package dev.fairlycertain.shelf.ui

import android.content.Context
import android.text.format.DateFormat
import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.gestures.detectTransformGestures
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.rounded.InsertDriveFile
import androidx.compose.material.icons.rounded.ChevronRight
import androidx.compose.material.icons.rounded.Close
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.FilledTonalButton
import androidx.compose.material3.FilterChip
import androidx.compose.material3.FilterChipDefaults
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.ModalBottomSheet
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.rememberModalBottomSheetState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.alpha
import androidx.compose.ui.draw.clip
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.ImageBitmap
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.Dialog
import androidx.compose.ui.window.DialogProperties
import dev.fairlycertain.shelf.data.InboxItem
import dev.fairlycertain.shelf.data.ShelfConfig
import java.text.SimpleDateFormat
import java.util.Calendar
import java.util.Date
import java.util.Locale

@OptIn(ExperimentalMaterial3Api::class)
@Composable
internal fun ClipDetailSheet(
    item: InboxItem,
    config: ShelfConfig,
    isLoadingFull: Boolean,
    multiDevice: Boolean,
    onLoadThumb: suspend (String) -> ImageBitmap?,
    onLoadRawImage: suspend (String) -> ImageBitmap?,
    onDismiss: () -> Unit,
    onAction: (InboxItem, ClipActionKind) -> Unit,
    onOpenMember: (InboxItem) -> Unit,
) {
    val sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true)
    val context = LocalContext.current
    val configuration = LocalConfiguration.current
    val fontScale = LocalDensity.current.fontScale
    val kind = item.kind.lowercase(Locale.ROOT)
    val isHandful = remember(item) { isHandfulItem(item) }
    val isAway = item.presence != "here"
    val content = (item.text ?: item.previewText).trim()
    val plan = remember(item, config) { clipActions(item, config) }
    val maxImageHeight = (configuration.screenHeightDp.dp * 0.45f).coerceAtLeast(180.dp)

    var thumbBitmap by remember(item.id) { mutableStateOf<ImageBitmap?>(null) }
    var fullBitmap by remember(item.id) { mutableStateOf<ImageBitmap?>(null) }
    var showFullScreenImage by rememberSaveable(item.id) { mutableStateOf(false) }
    var wrapCodeLines by rememberSaveable(item.id) { mutableStateOf(true) }

    if (item.hasThumbnail || kind == "image") {
        LaunchedEffect(item.id) {
            thumbBitmap = onLoadThumb(item.id)
        }
        if (kind == "image" && !isAway) {
            LaunchedEffect(item.id) {
                fullBitmap = onLoadRawImage(item.id)
            }
        }
    }

    val displayedImage = fullBitmap ?: thumbBitmap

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
                if (kind == "code" && content.isNotEmpty()) {
                    Row(
                        modifier = Modifier.fillMaxWidth(),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(12.dp),
                    ) {
                        Text(
                            text = clipDisplayTitle(item),
                            style = MaterialTheme.typography.titleLarge,
                            color = MaterialTheme.colorScheme.onSurface,
                            maxLines = 2,
                            overflow = TextOverflow.Ellipsis,
                            modifier = Modifier.weight(1f),
                        )
                        FilterChip(
                            selected = wrapCodeLines,
                            onClick = { wrapCodeLines = !wrapCodeLines },
                            label = {
                                Text(
                                    text = "Wrap lines",
                                    maxLines = 1,
                                    modifier = Modifier.padding(vertical = 6.dp),
                                )
                            },
                            colors = FilterChipDefaults.filterChipColors(
                                selectedContainerColor = MaterialTheme.colorScheme.secondaryContainer,
                                selectedLabelColor = MaterialTheme.colorScheme.onSecondaryContainer,
                                selectedLeadingIconColor = MaterialTheme.colorScheme.onSecondaryContainer,
                            ),
                        )
                    }
                } else {
                    Text(
                        text = clipDisplayTitle(item),
                        style = MaterialTheme.typography.titleLarge,
                        color = MaterialTheme.colorScheme.onSurface,
                        maxLines = 2,
                        overflow = TextOverflow.Ellipsis,
                    )
                }

                if (isLoadingFull) {
                    LinearProgressIndicator(modifier = Modifier.fillMaxWidth())
                }

                when {
                    isHandful -> {
                        if (item.handfulMembers.isNotEmpty()) {
                            Column(modifier = Modifier.fillMaxWidth()) {
                                item.handfulMembers.forEachIndexed { index, member ->
                                    if (index > 0) {
                                        HorizontalDivider(color = MaterialTheme.colorScheme.outlineVariant)
                                    }
                                    val memberItem = member.item
                                    val available = member.status == "ok" && memberItem != null
                                    Row(
                                        modifier = Modifier
                                            .fillMaxWidth()
                                            .heightIn(min = 56.dp)
                                            .let { base ->
                                                if (available) {
                                                    base.clickable { onOpenMember(memberItem) }
                                                } else {
                                                    base
                                                }
                                            }
                                            .padding(vertical = 10.dp),
                                        verticalAlignment = Alignment.CenterVertically,
                                        horizontalArrangement = Arrangement.spacedBy(12.dp),
                                    ) {
                                        val roleLabel = member.role?.trim()?.takeIf { it.isNotEmpty() }
                                        Column(
                                            modifier = Modifier.weight(1f),
                                            verticalArrangement = Arrangement.spacedBy(2.dp),
                                        ) {
                                            if (roleLabel != null) {
                                                Text(
                                                    text = roleLabel,
                                                    style = MaterialTheme.typography.bodySmall,
                                                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                                                    maxLines = 1,
                                                    overflow = TextOverflow.Ellipsis,
                                                )
                                            }
                                            Text(
                                                text = if (available) {
                                                    memberItem.title?.trim()?.takeIf { it.isNotEmpty() }
                                                        ?: memberItem.previewText.trim().ifEmpty {
                                                            clipDisplayTitle(memberItem)
                                                        }
                                                } else {
                                                    "No longer available"
                                                },
                                                style = MaterialTheme.typography.bodyMedium.copy(
                                                    fontWeight = FontWeight.Medium,
                                                ),
                                                color = if (available) {
                                                    MaterialTheme.colorScheme.onSurface
                                                } else {
                                                    MaterialTheme.colorScheme.onSurfaceVariant
                                                },
                                                maxLines = 2,
                                                overflow = TextOverflow.Ellipsis,
                                            )
                                        }
                                        if (available) {
                                            Icon(
                                                imageVector = Icons.Rounded.ChevronRight,
                                                contentDescription = null,
                                                tint = MaterialTheme.colorScheme.onSurfaceVariant,
                                                modifier = Modifier.size(20.dp),
                                            )
                                        }
                                    }
                                }
                            }
                        } else if (content.isNotEmpty()) {
                            SelectionContainer {
                                Text(
                                    text = content,
                                    style = MaterialTheme.typography.bodyMedium,
                                    color = MaterialTheme.colorScheme.onSurface,
                                )
                            }
                        }
                    }
                    kind == "image" -> {
                        BoxWithConstraints(
                            modifier = Modifier.fillMaxWidth(),
                            contentAlignment = Alignment.Center,
                        ) {
                            val surfaceModifier = if (displayedImage != null && displayedImage.height > 0) {
                                val ratio = (displayedImage.width.toFloat() / displayedImage.height.toFloat())
                                    .coerceIn(0.4f, 2.6f)
                                val fittedHeight = maxWidth / ratio
                                val (targetW, targetH) = if (fittedHeight > maxImageHeight) {
                                    (maxImageHeight * ratio).coerceAtMost(maxWidth) to maxImageHeight
                                } else {
                                    maxWidth to fittedHeight
                                }
                                Modifier
                                    .width(targetW)
                                    .height(targetH)
                            } else {
                                Modifier
                                    .fillMaxWidth()
                                    .height(160.dp)
                            }
                            Surface(
                                shape = RoundedCornerShape(8.dp),
                                color = MaterialTheme.colorScheme.surfaceContainerLowest,
                                modifier = surfaceModifier
                                    .clip(RoundedCornerShape(8.dp))
                                    .let { base ->
                                        if (displayedImage != null) {
                                            base.clickable { showFullScreenImage = true }
                                        } else {
                                            base
                                        }
                                    },
                            ) {
                                if (displayedImage != null) {
                                    Image(
                                        bitmap = displayedImage,
                                        contentDescription = item.title?.takeIf { it.isNotBlank() } ?: "Image preview",
                                        contentScale = ContentScale.Fit,
                                        modifier = Modifier
                                            .fillMaxSize()
                                            .alpha(if (isAway) 0.35f else 1f),
                                    )
                                }
                            }
                        }
                    }
                    kind == "code" -> {
                        if (content.isNotEmpty()) {
                            Surface(
                                shape = RoundedCornerShape(8.dp),
                                color = MaterialTheme.colorScheme.surfaceContainerLowest,
                                modifier = Modifier.fillMaxWidth(),
                            ) {
                                SelectionContainer {
                                    Text(
                                        text = content,
                                        style = ShelfCodeTextStyle,
                                        color = MaterialTheme.colorScheme.onSurface,
                                        softWrap = wrapCodeLines,
                                        modifier = if (wrapCodeLines) {
                                            Modifier
                                                .fillMaxWidth()
                                                .padding(14.dp)
                                        } else {
                                            Modifier
                                                .fillMaxWidth()
                                                .horizontalScroll(rememberScrollState())
                                                .padding(14.dp)
                                        },
                                    )
                                }
                            }
                        }
                    }
                    kind == "colour" || kind == "color" -> {
                        val parsed = remember(content) { parseColourClip(content) }
                        if (parsed != null) {
                            Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                                ColourSwatch(
                                    parsed = parsed,
                                    cornerRadius = 8.dp,
                                    modifier = Modifier
                                        .fillMaxWidth()
                                        .height(72.dp),
                                )
                                Text(
                                    text = parsed.hexLabel,
                                    style = ShelfCodeTextStyle.copy(
                                        fontSize = MaterialTheme.typography.titleMedium.fontSize,
                                        lineHeight = MaterialTheme.typography.titleMedium.lineHeight,
                                        fontWeight = FontWeight.SemiBold,
                                    ),
                                    color = MaterialTheme.colorScheme.onSurface,
                                )
                                Text(
                                    text = parsed.rgbLabel,
                                    style = MaterialTheme.typography.bodySmall,
                                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                                )
                            }
                        } else if (content.isNotEmpty()) {
                            SelectionContainer {
                                Text(
                                    text = content,
                                    style = MaterialTheme.typography.bodyLarge,
                                    color = MaterialTheme.colorScheme.onSurface,
                                )
                            }
                        }
                    }
                    kind == "link" -> {
                        val url = content.ifEmpty { item.sourceUrl?.trim().orEmpty() }
                        if (url.isNotEmpty()) {
                            SelectionContainer {
                                Text(
                                    text = url,
                                    style = MaterialTheme.typography.bodyLarge,
                                    color = MaterialTheme.colorScheme.primary,
                                    modifier = if (!isAway && plan.primary == ClipActionKind.OPEN_LINK) {
                                        Modifier.clickable { onAction(item, ClipActionKind.OPEN_LINK) }
                                    } else {
                                        Modifier
                                    },
                                )
                            }
                        }
                    }
                    kind == "file" -> {
                        Row(
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.spacedBy(12.dp),
                        ) {
                            Box(
                                contentAlignment = Alignment.Center,
                                modifier = Modifier
                                    .size(44.dp)
                                    .clip(RoundedCornerShape(8.dp))
                                    .background(MaterialTheme.colorScheme.surfaceContainerLowest),
                            ) {
                                Icon(
                                    imageVector = Icons.AutoMirrored.Rounded.InsertDriveFile,
                                    contentDescription = null,
                                    tint = MaterialTheme.colorScheme.onSurfaceVariant,
                                    modifier = Modifier.size(22.dp),
                                )
                            }
                            Column(verticalArrangement = Arrangement.spacedBy(2.dp)) {
                                if (item.mime.isNotBlank()) {
                                    Text(
                                        text = item.mime,
                                        style = MaterialTheme.typography.bodyMedium,
                                        color = MaterialTheme.colorScheme.onSurface,
                                    )
                                }
                                if (item.byteSize > 0L) {
                                    Text(
                                        text = formatByteSize(item.byteSize),
                                        style = MaterialTheme.typography.bodySmall,
                                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                                    )
                                }
                            }
                        }
                    }
                    else -> {
                        if (content.isNotEmpty()) {
                            SelectionContainer {
                                Text(
                                    text = content,
                                    style = MaterialTheme.typography.bodyLarge,
                                    color = MaterialTheme.colorScheme.onSurface,
                                )
                            }
                        }
                    }
                }

                // Two calm facts lines (no boxed table).
                Column(verticalArrangement = Arrangement.spacedBy(2.dp)) {
                    ProvenanceText(
                        item = item,
                        multiDevice = multiDevice,
                        thisPhoneName = config.deviceName,
                    )
                    val factLineTwo = remember(item, context) {
                        buildDetailFactLineTwo(context, item)
                    }
                    if (factLineTwo.isNotEmpty()) {
                        Text(
                            text = factLineTwo,
                            style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                    }
                }

                if (plan.rows.isNotEmpty()) {
                    Column(modifier = Modifier.fillMaxWidth()) {
                        HorizontalDivider(color = MaterialTheme.colorScheme.outlineVariant)
                        plan.rows.forEachIndexed { index, action ->
                            if (index > 0) {
                                HorizontalDivider(color = MaterialTheme.colorScheme.outlineVariant)
                            }
                            Row(
                                modifier = Modifier
                                    .fillMaxWidth()
                                    .heightIn(min = 56.dp)
                                    .clickable { onAction(item, action) }
                                    .padding(vertical = 12.dp),
                                verticalAlignment = Alignment.CenterVertically,
                                horizontalArrangement = Arrangement.spacedBy(14.dp),
                            ) {
                                Icon(
                                    imageVector = clipActionIcon(action),
                                    contentDescription = null,
                                    tint = MaterialTheme.colorScheme.onSurfaceVariant,
                                    modifier = Modifier.size(20.dp),
                                )
                                Text(
                                    text = clipActionLabel(action, config),
                                    style = MaterialTheme.typography.bodyLarge,
                                    color = MaterialTheme.colorScheme.onSurface,
                                    maxLines = 2,
                                    overflow = TextOverflow.Ellipsis,
                                    modifier = Modifier.weight(1f),
                                )
                            }
                        }
                    }
                }
            }

            if (plan.primary != null || plan.secondary != null) {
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
                            val stackButtons = fontScale > 1.3f ||
                                maxWidth < 320.dp ||
                                plan.primary == ClipActionKind.HANDOFF ||
                                plan.secondary == ClipActionKind.HANDOFF
                            val primary = plan.primary
                            val secondary = plan.secondary
                            val tonalColors = ButtonDefaults.filledTonalButtonColors(
                                containerColor = MaterialTheme.colorScheme.secondaryContainer,
                                contentColor = MaterialTheme.colorScheme.onSecondaryContainer,
                            )

                            if (primary != null && secondary != null) {
                                if (stackButtons) {
                                    Column(
                                        modifier = Modifier.fillMaxWidth(),
                                        verticalArrangement = Arrangement.spacedBy(8.dp),
                                    ) {
                                        Button(
                                            onClick = { onAction(item, primary) },
                                            modifier = Modifier
                                                .fillMaxWidth()
                                                .heightIn(min = 48.dp),
                                        ) {
                                            Icon(
                                                imageVector = clipActionIcon(primary),
                                                contentDescription = null,
                                                modifier = Modifier.size(18.dp),
                                            )
                                            Spacer(modifier = Modifier.width(6.dp))
                                            Text(
                                                text = clipActionLabel(primary, config),
                                                maxLines = 2,
                                                overflow = TextOverflow.Ellipsis,
                                            )
                                        }
                                        FilledTonalButton(
                                            onClick = { onAction(item, secondary) },
                                            colors = tonalColors,
                                            modifier = Modifier
                                                .fillMaxWidth()
                                                .heightIn(min = 48.dp),
                                        ) {
                                            Icon(
                                                imageVector = clipActionIcon(secondary),
                                                contentDescription = null,
                                                modifier = Modifier.size(18.dp),
                                            )
                                            Spacer(modifier = Modifier.width(6.dp))
                                            Text(
                                                text = clipActionLabel(secondary, config),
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
                                            onClick = { onAction(item, primary) },
                                            modifier = Modifier
                                                .weight(1f)
                                                .heightIn(min = 48.dp),
                                        ) {
                                            Icon(
                                                imageVector = clipActionIcon(primary),
                                                contentDescription = null,
                                                modifier = Modifier.size(18.dp),
                                            )
                                            Spacer(modifier = Modifier.width(6.dp))
                                            Text(
                                                text = clipActionLabel(primary, config),
                                                maxLines = 1,
                                                overflow = TextOverflow.Ellipsis,
                                            )
                                        }
                                        FilledTonalButton(
                                            onClick = { onAction(item, secondary) },
                                            colors = tonalColors,
                                            modifier = Modifier
                                                .weight(1f)
                                                .heightIn(min = 48.dp),
                                        ) {
                                            Icon(
                                                imageVector = clipActionIcon(secondary),
                                                contentDescription = null,
                                                modifier = Modifier.size(18.dp),
                                            )
                                            Spacer(modifier = Modifier.width(6.dp))
                                            Text(
                                                text = clipActionLabel(secondary, config),
                                                maxLines = 1,
                                                overflow = TextOverflow.Ellipsis,
                                            )
                                        }
                                    }
                                }
                            } else if (primary != null) {
                                Button(
                                    onClick = { onAction(item, primary) },
                                    modifier = Modifier
                                        .fillMaxWidth()
                                        .heightIn(min = 48.dp),
                                ) {
                                    Icon(
                                        imageVector = clipActionIcon(primary),
                                        contentDescription = null,
                                        modifier = Modifier.size(18.dp),
                                    )
                                    Spacer(modifier = Modifier.width(6.dp))
                                    Text(
                                        text = clipActionLabel(primary, config),
                                        maxLines = 2,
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

    if (showFullScreenImage && displayedImage != null) {
        FullScreenZoomImageDialog(
            bitmap = displayedImage,
            contentDescription = item.title?.takeIf { it.isNotBlank() } ?: "Full image",
            onDismiss = { showFullScreenImage = false },
        )
    }
}

@Composable
private fun FullScreenZoomImageDialog(
    bitmap: ImageBitmap,
    contentDescription: String,
    onDismiss: () -> Unit,
) {
    var scale by remember { mutableFloatStateOf(1f) }
    var offset by remember { mutableStateOf(Offset.Zero) }

    Dialog(
        onDismissRequest = onDismiss,
        properties = DialogProperties(
            usePlatformDefaultWidth = false,
            decorFitsSystemWindows = false,
        ),
    ) {
        BoxWithConstraints(
            modifier = Modifier
                .fillMaxSize()
                .background(Color.Black)
                .pointerInput(Unit) {
                    detectTransformGestures { _, pan, zoom, _ ->
                        val newScale = (scale * zoom).coerceIn(1f, 5f)
                        scale = newScale
                        if (newScale <= 1f) {
                            offset = Offset.Zero
                        } else {
                            val maxX = (size.width * (newScale - 1f)) / 2f
                            val maxY = (size.height * (newScale - 1f)) / 2f
                            offset = Offset(
                                x = (offset.x + pan.x).coerceIn(-maxX, maxX),
                                y = (offset.y + pan.y).coerceIn(-maxY, maxY),
                            )
                        }
                    }
                },
        ) {
            Image(
                bitmap = bitmap,
                contentDescription = contentDescription,
                contentScale = ContentScale.Fit,
                modifier = Modifier
                    .fillMaxSize()
                    .graphicsLayer(
                        scaleX = scale,
                        scaleY = scale,
                        translationX = offset.x,
                        translationY = offset.y,
                    ),
            )

            IconButton(
                onClick = onDismiss,
                modifier = Modifier
                    .align(Alignment.TopStart)
                    .statusBarsPadding()
                    .padding(12.dp)
                    .size(48.dp)
                    .background(Color.Black.copy(alpha = 0.56f), shape = CircleShape),
            ) {
                Icon(
                    imageVector = Icons.Rounded.Close,
                    contentDescription = "Close",
                    tint = Color.White,
                )
            }
        }
    }
}

private fun buildDetailFactLineTwo(context: Context, item: InboxItem): String {
    val parts = ArrayList<String>(3)
    val ts = item.updatedAtMs.takeIf { it > 0L } ?: item.createdAtMs
    if (ts > 0L) {
        parts.add(formatDetailDateTime(context, ts))
    }
    if (isHandfulItem(item)) {
        val memberCount = item.handfulMembers.size
        if (memberCount > 0) {
            parts.add(if (memberCount == 1) "1 clip" else "$memberCount clips")
        }
    } else if (item.kind.equals("image", ignoreCase = true) && item.previewText.isNotBlank()) {
        parts.add(item.previewText.trim())
    } else if (item.byteSize > 0L) {
        parts.add(formatByteSize(item.byteSize))
    }
    if (item.presence != "here") {
        parts.add("On another computer")
    }
    return parts.joinToString(" · ")
}

private fun formatDetailDateTime(context: Context, timestampMs: Long): String {
    val locale = Locale.getDefault()
    val timePattern = if (DateFormat.is24HourFormat(context)) "HH:mm" else "h:mm a"
    val timeText = SimpleDateFormat(timePattern, locale).format(Date(timestampMs))

    val nowCal = Calendar.getInstance()
    val itemCal = Calendar.getInstance().apply { timeInMillis = timestampMs }
    val sameYear = nowCal.get(Calendar.YEAR) == itemCal.get(Calendar.YEAR)
    val dayDiff = nowCal.get(Calendar.DAY_OF_YEAR) - itemCal.get(Calendar.DAY_OF_YEAR)

    return when {
        sameYear && dayDiff == 0 -> "Today at $timeText"
        sameYear && dayDiff == 1 -> "Yesterday at $timeText"
        sameYear -> "${SimpleDateFormat("MMM d", locale).format(Date(timestampMs))} at $timeText"
        else -> "${SimpleDateFormat("MMM d, yyyy", locale).format(Date(timestampMs))} at $timeText"
    }
}
