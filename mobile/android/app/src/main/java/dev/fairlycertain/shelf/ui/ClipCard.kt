package dev.fairlycertain.shelf.ui

import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.Canvas
import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.rounded.InsertDriveFile
import androidx.compose.material.icons.automirrored.rounded.OpenInNew
import androidx.compose.material.icons.automirrored.rounded.Undo
import androidx.compose.material.icons.rounded.ContentCopy
import androidx.compose.material.icons.rounded.LaptopMac
import androidx.compose.material.icons.rounded.Share
import androidx.compose.material.icons.rounded.Star
import androidx.compose.material.icons.rounded.Terminal
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.FilledTonalButton
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.compositionLocalOf
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.graphics.luminance
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.alpha
import androidx.compose.ui.draw.clip
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.Size
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.ImageBitmap
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.text.SpanStyle
import androidx.compose.ui.text.buildAnnotatedString
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.text.withStyle
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import dev.fairlycertain.shelf.data.InboxItem
import dev.fairlycertain.shelf.data.ShelfConfig
import java.util.Locale

internal fun clipActionLabel(action: ClipActionKind, config: ShelfConfig): String = when (action) {
    ClipActionKind.COPY_TEXT -> "Copy"
    ClipActionKind.COPY_LINK -> "Copy link"
    ClipActionKind.COPY_IMAGE -> "Copy image"
    ClipActionKind.COPY_HEX -> "Copy hex"
    ClipActionKind.COPY_RGB -> "Copy RGB"
    ClipActionKind.COPY_LIST -> "Copy list"
    ClipActionKind.OPEN_LINK -> "Open link"
    ClipActionKind.SHARE_TEXT -> "Share"
    ClipActionKind.SHARE_IMAGE -> "Share image"
    ClipActionKind.HANDOFF -> "Hand to ${config.handoffTargetDevice.ifBlank { "MacBook" }}"
    ClipActionKind.ASK_AGENT -> "Ask agent"
}

internal fun clipActionIcon(action: ClipActionKind): ImageVector = when (action) {
    ClipActionKind.COPY_TEXT,
    ClipActionKind.COPY_LINK,
    ClipActionKind.COPY_IMAGE,
    ClipActionKind.COPY_HEX,
    ClipActionKind.COPY_RGB,
    ClipActionKind.COPY_LIST,
    -> Icons.Rounded.ContentCopy
    ClipActionKind.OPEN_LINK -> Icons.AutoMirrored.Rounded.OpenInNew
    ClipActionKind.SHARE_TEXT,
    ClipActionKind.SHARE_IMAGE,
    -> Icons.Rounded.Share
    ClipActionKind.HANDOFF -> Icons.Rounded.LaptopMac
    ClipActionKind.ASK_AGENT -> Icons.Rounded.Terminal
}

internal fun ClipActionKind.isQuickCopyAction(): Boolean =
    this == ClipActionKind.COPY_TEXT ||
        this == ClipActionKind.COPY_LINK ||
        this == ClipActionKind.COPY_IMAGE ||
        this == ClipActionKind.COPY_HEX

internal fun clipDisplayTitle(item: InboxItem): String =
    item.title?.trim()?.takeIf { it.isNotEmpty() }
        ?: item.kind.replaceFirstChar { it.uppercase(Locale.ROOT) }

internal val LocalClockNowMs = compositionLocalOf { System.currentTimeMillis() }

private fun distinctTitle(item: InboxItem, body: String): String? {
    val title = item.title?.trim()?.takeIf { it.isNotEmpty() } ?: return null
    val trimmedBody = body.trim()
    return if (title.equals(trimmedBody, ignoreCase = true)) null else title
}

private fun distinctLinkTitle(item: InboxItem, url: String): String? {
    val title = distinctTitle(item, url) ?: return null
    val host = formatLinkDisplay(url)?.host
    return if (host != null && title.equals(host, ignoreCase = true)) null else title
}

private fun clipTimestampMs(item: InboxItem): Long =
    item.updatedAtMs.takeIf { it > 0L } ?: item.createdAtMs

@Composable
internal fun ClipThumbView(
    itemId: String,
    contentDescription: String,
    onLoadThumb: suspend (String) -> ImageBitmap?,
    contentScale: ContentScale = ContentScale.Crop,
    alpha: Float = 1f,
    modifier: Modifier = Modifier,
) {
    var bitmap by remember(itemId) { mutableStateOf<ImageBitmap?>(null) }
    LaunchedEffect(itemId) {
        bitmap = onLoadThumb(itemId)
    }
    val loaded = bitmap
    val shape = RoundedCornerShape(8.dp)
    Box(
        modifier = modifier
            .clip(shape)
            .background(MaterialTheme.colorScheme.surfaceContainerLowest)
            .border(width = 1.dp, color = MaterialTheme.colorScheme.outlineVariant, shape = shape),
    ) {
        if (loaded != null) {
            Image(
                bitmap = loaded,
                contentDescription = contentDescription,
                contentScale = contentScale,
                modifier = Modifier
                    .matchParentSize()
                    .alpha(alpha),
            )
        }
    }
}

@Composable
internal fun ColourSwatch(
    parsed: ParsedColour,
    modifier: Modifier = Modifier,
    cornerRadius: Dp = 8.dp,
) {
    val shape = RoundedCornerShape(cornerRadius)
    val isLightTheme = MaterialTheme.colorScheme.background.luminance() > 0.5f
    val checkerLight = if (isLightTheme) Color(0xFFFFFFFF) else Color(0xFF2B2D30)
    val checkerDark = if (isLightTheme) Color(0xFFC8CAC6) else Color(0xFF3E4147)
    val outlineColor = MaterialTheme.colorScheme.outline
    val swatchColor = remember(parsed.argb) { Color(parsed.argb) }

    Box(
        modifier = modifier
            .clip(shape)
            .border(width = 1.dp, color = outlineColor, shape = shape),
    ) {
        Canvas(modifier = Modifier.matchParentSize()) {
            if (parsed.hasAlpha) {
                val cell = 6.dp.toPx().coerceAtLeast(4f)
                val cols = (size.width / cell).toInt() + 1
                val rows = (size.height / cell).toInt() + 1
                for (r in 0 until rows) {
                    for (c in 0 until cols) {
                        val color = if ((r + c) % 2 == 0) checkerLight else checkerDark
                        drawRect(
                            color = color,
                            topLeft = Offset(c * cell, r * cell),
                            size = Size(cell, cell),
                        )
                    }
                }
            }
            drawRect(color = swatchColor)
        }
    }
}

@Composable
internal fun ProvenanceText(
    item: InboxItem,
    multiDevice: Boolean,
    thisPhoneName: String?,
    modifier: Modifier = Modifier,
) {
    val prov = remember(item.sourceApp, item.site, item.fromDevice, item.actor, multiDevice, thisPhoneName) {
        formatProvenance(
            item = item,
            multiDevice = multiDevice,
            thisPhoneName = thisPhoneName,
        )
    }
    val mutedColor = MaterialTheme.colorScheme.onSurfaceVariant
    val text = remember(prov, mutedColor) {
        buildAnnotatedString {
            if (prov.primary.isNotEmpty()) {
                withStyle(SpanStyle(color = mutedColor)) {
                    append(prov.primary)
                }
            }
            if (prov.isAgent && !prov.primary.equals("Agent", ignoreCase = true)) {
                if (length > 0) append("  ")
                withStyle(SpanStyle(color = mutedColor, fontWeight = FontWeight.SemiBold)) {
                    append("Agent")
                }
            }
            if (!prov.deviceSuffix.isNullOrBlank()) {
                if (length > 0) {
                    withStyle(SpanStyle(color = mutedColor)) {
                        append(" · ")
                    }
                }
                withStyle(SpanStyle(color = mutedColor)) {
                    append(prov.deviceSuffix)
                }
            }
        }
    }
    Text(
        text = text,
        style = MaterialTheme.typography.bodySmall,
        maxLines = 1,
        overflow = TextOverflow.Ellipsis,
        modifier = modifier,
    )
}

@Composable
internal fun LinkDisplayText(
    rawUrl: String,
    maxLines: Int = 2,
    modifier: Modifier = Modifier,
) {
    val parsed = remember(rawUrl) { formatLinkDisplay(rawUrl) }
    val hostColor = MaterialTheme.colorScheme.onSurface
    val pathColor = MaterialTheme.colorScheme.onSurfaceVariant
    val annotated = remember(parsed, rawUrl, hostColor, pathColor) {
        buildAnnotatedString {
            if (parsed != null) {
                withStyle(SpanStyle(color = hostColor, fontWeight = FontWeight.Medium)) {
                    append(parsed.host)
                }
                if (parsed.path.isNotEmpty()) {
                    withStyle(SpanStyle(color = pathColor)) {
                        append(parsed.path)
                    }
                }
            } else {
                withStyle(SpanStyle(color = hostColor)) {
                    append(rawUrl.trim())
                }
            }
        }
    }
    Text(
        text = annotated,
        style = MaterialTheme.typography.bodyMedium,
        maxLines = maxLines,
        overflow = TextOverflow.Ellipsis,
        modifier = modifier,
    )
}

@Composable
private fun CardFooterRow(
    item: InboxItem,
    multiDevice: Boolean,
    thisPhoneName: String?,
    modifier: Modifier = Modifier,
) {
    val nowMs = LocalClockNowMs.current
    val ageLabel = remember(item.updatedAtMs, item.createdAtMs, nowMs) {
        formatAge(clipTimestampMs(item), nowMs = nowMs)
    }
    Row(
        modifier = modifier.fillMaxWidth(),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(8.dp),
    ) {
        ProvenanceText(
            item = item,
            multiDevice = multiDevice,
            thisPhoneName = thisPhoneName,
            modifier = Modifier.weight(1f),
        )
        Row(
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(4.dp),
        ) {
            if (item.isSaved) {
                Icon(
                    imageVector = Icons.Rounded.Star,
                    contentDescription = "Saved",
                    tint = MaterialTheme.colorScheme.tertiary,
                    modifier = Modifier.size(14.dp),
                )
            }
            if (ageLabel.isNotEmpty()) {
                Text(
                    text = ageLabel,
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                    maxLines = 1,
                )
            }
        }
    }
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
internal fun LeadClipCard(
    item: InboxItem,
    config: ShelfConfig,
    canUndoLead: Boolean,
    multiDevice: Boolean,
    onLoadThumb: suspend (String) -> ImageBitmap?,
    onSelect: () -> Unit,
    onAction: (ClipActionKind) -> Unit,
    onUndo: () -> Unit,
    modifier: Modifier = Modifier,
) {
    val highContrast = LocalHighContrast.current
    val plan = remember(item, config) { clipActions(item, config) }
    val kind = item.kind.lowercase(Locale.ROOT)
    val isHandful = remember(item) { isHandfulItem(item) }
    val rawBody = (item.text ?: item.previewText).trim()
    val isAway = item.presence != "here"

    Surface(
        onClick = onSelect,
        shape = RoundedCornerShape(12.dp),
        color = MaterialTheme.colorScheme.surfaceContainer,
        border = if (highContrast) BorderStroke(1.dp, MaterialTheme.colorScheme.outline) else null,
        modifier = modifier.fillMaxWidth(),
    ) {
        Column(
            modifier = Modifier.padding(16.dp),
            verticalArrangement = Arrangement.spacedBy(10.dp),
        ) {
            when {
                isHandful -> {
                    val subtitle = remember(item) { formatHandfulSubtitle(item) }
                    Text(
                        text = item.title?.trim()?.takeIf { it.isNotEmpty() } ?: "Bundle",
                        style = MaterialTheme.typography.titleSmall,
                        color = MaterialTheme.colorScheme.onSurface,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                    Text(
                        text = subtitle ?: rawBody,
                        style = MaterialTheme.typography.bodyMedium,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                        maxLines = 3,
                        overflow = TextOverflow.Ellipsis,
                    )
                }
                kind == "image" -> {
                    if (item.hasThumbnail) {
                        ClipThumbView(
                            itemId = item.id,
                            contentDescription = item.title?.takeIf { it.isNotBlank() } ?: "Image clip",
                            onLoadThumb = onLoadThumb,
                            contentScale = ContentScale.Fit,
                            alpha = if (isAway) 0.35f else 1f,
                            modifier = Modifier
                                .fillMaxWidth()
                                .heightIn(min = 120.dp, max = 200.dp),
                        )
                    }
                    item.title?.trim()?.takeIf { it.isNotEmpty() }?.let { title ->
                        Text(
                            text = title,
                            style = MaterialTheme.typography.titleSmall,
                            color = MaterialTheme.colorScheme.onSurface,
                            maxLines = 2,
                            overflow = TextOverflow.Ellipsis,
                        )
                    }
                    val meta = item.previewText.trim().ifEmpty {
                        if (item.byteSize > 0L) formatByteSize(item.byteSize) else ""
                    }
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
                kind == "colour" || kind == "color" -> {
                    val parsed = remember(rawBody) { parseColourClip(rawBody) }
                    if (parsed != null) {
                        Row(
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.spacedBy(12.dp),
                        ) {
                            ColourSwatch(
                                parsed = parsed,
                                modifier = Modifier.size(44.dp),
                            )
                            Column(verticalArrangement = Arrangement.spacedBy(2.dp)) {
                                Text(
                                    text = parsed.hexLabel,
                                    style = ShelfCodeTextStyle.copy(fontWeight = FontWeight.SemiBold),
                                    color = MaterialTheme.colorScheme.onSurface,
                                    maxLines = 1,
                                )
                                Text(
                                    text = parsed.rgbLabel,
                                    style = MaterialTheme.typography.bodySmall,
                                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                                    maxLines = 1,
                                )
                            }
                        }
                    } else if (rawBody.isNotEmpty()) {
                        Text(
                            text = rawBody,
                            style = MaterialTheme.typography.bodyLarge,
                            color = MaterialTheme.colorScheme.onSurface,
                            maxLines = 6,
                            overflow = TextOverflow.Ellipsis,
                        )
                    }
                }
                kind == "code" -> {
                    distinctTitle(item, rawBody)?.let { title ->
                        Text(
                            text = title,
                            style = MaterialTheme.typography.titleSmall,
                            color = MaterialTheme.colorScheme.onSurface,
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                        )
                    }
                    val trimmedCode = remember(rawBody) { trimCommonIndent(rawBody) }
                    val isMultiLine = remember(trimmedCode) { trimmedCode.contains('\n') }
                    Surface(
                        shape = RoundedCornerShape(8.dp),
                        color = MaterialTheme.colorScheme.surfaceContainerLowest,
                        modifier = Modifier.fillMaxWidth(),
                    ) {
                        Text(
                            text = trimmedCode,
                            style = ShelfCodeTextStyle,
                            color = MaterialTheme.colorScheme.onSurface,
                            softWrap = !isMultiLine,
                            maxLines = 6,
                            overflow = if (isMultiLine) TextOverflow.Clip else TextOverflow.Ellipsis,
                            modifier = Modifier.padding(horizontal = 10.dp, vertical = 8.dp),
                        )
                    }
                }
                kind == "link" -> {
                    val url = rawBody.ifEmpty { item.sourceUrl?.trim().orEmpty() }
                    distinctLinkTitle(item, url)?.let { title ->
                        Text(
                            text = title,
                            style = MaterialTheme.typography.titleSmall,
                            color = MaterialTheme.colorScheme.onSurface,
                            maxLines = 2,
                            overflow = TextOverflow.Ellipsis,
                        )
                    }
                    if (url.isNotEmpty()) {
                        LinkDisplayText(rawUrl = url, maxLines = 3)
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
                                .size(40.dp)
                                .clip(RoundedCornerShape(8.dp))
                                .background(MaterialTheme.colorScheme.surfaceContainerLowest),
                        ) {
                            Icon(
                                imageVector = Icons.AutoMirrored.Rounded.InsertDriveFile,
                                contentDescription = null,
                                tint = MaterialTheme.colorScheme.onSurfaceVariant,
                                modifier = Modifier.size(20.dp),
                            )
                        }
                        Column(
                            modifier = Modifier.weight(1f),
                            verticalArrangement = Arrangement.spacedBy(2.dp),
                        ) {
                            Text(
                                text = item.title?.trim()?.takeIf { it.isNotEmpty() } ?: rawBody.ifEmpty { "File" },
                                style = MaterialTheme.typography.titleSmall,
                                color = MaterialTheme.colorScheme.onSurface,
                                maxLines = 2,
                                overflow = TextOverflow.Ellipsis,
                            )
                            if (item.byteSize > 0L) {
                                Text(
                                    text = formatByteSize(item.byteSize),
                                    style = MaterialTheme.typography.bodySmall,
                                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                                    maxLines = 1,
                                )
                            }
                        }
                    }
                }
                else -> {
                    distinctTitle(item, rawBody)?.let { title ->
                        Text(
                            text = title,
                            style = MaterialTheme.typography.titleSmall,
                            color = MaterialTheme.colorScheme.onSurface,
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                        )
                    }
                    if (rawBody.isNotEmpty()) {
                        Text(
                            text = rawBody,
                            style = MaterialTheme.typography.bodyLarge,
                            color = MaterialTheme.colorScheme.onSurface,
                            maxLines = 6,
                            overflow = TextOverflow.Ellipsis,
                        )
                    }
                }
            }

            if (isAway) {
                Text(
                    text = "On another computer",
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }

            CardFooterRow(
                item = item,
                multiDevice = multiDevice,
                thisPhoneName = config.deviceName,
            )

            val showAskAgent = plan.primary != ClipActionKind.ASK_AGENT &&
                (plan.secondary == ClipActionKind.ASK_AGENT || ClipActionKind.ASK_AGENT in plan.rows)
            if (plan.primary != null || canUndoLead || showAskAgent) {
                FlowRow(
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                    verticalArrangement = Arrangement.spacedBy(8.dp),
                ) {
                    plan.primary?.let { primary ->
                        Button(
                            onClick = { onAction(primary) },
                            modifier = Modifier.heightIn(min = 48.dp),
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
                    }
                    if (canUndoLead) {
                        FilledTonalButton(
                            onClick = onUndo,
                            colors = ButtonDefaults.filledTonalButtonColors(
                                containerColor = MaterialTheme.colorScheme.secondaryContainer,
                                contentColor = MaterialTheme.colorScheme.onSecondaryContainer,
                            ),
                            modifier = Modifier.heightIn(min = 48.dp),
                        ) {
                            Icon(
                                imageVector = Icons.AutoMirrored.Rounded.Undo,
                                contentDescription = null,
                                modifier = Modifier.size(18.dp),
                            )
                            Spacer(modifier = Modifier.width(6.dp))
                            Text("Undo", maxLines = 1)
                        }
                    }
                    if (showAskAgent) {
                        TextButton(
                            onClick = { onAction(ClipActionKind.ASK_AGENT) },
                            modifier = Modifier.heightIn(min = 48.dp),
                        ) {
                            Text(
                                text = clipActionLabel(ClipActionKind.ASK_AGENT, config),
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

@Composable
internal fun HistoryClipCard(
    item: InboxItem,
    config: ShelfConfig,
    multiDevice: Boolean,
    onLoadThumb: suspend (String) -> ImageBitmap?,
    onSelect: () -> Unit,
    onAction: (ClipActionKind) -> Unit,
    modifier: Modifier = Modifier,
) {
    val highContrast = LocalHighContrast.current
    val kind = item.kind.lowercase(Locale.ROOT)
    val isHandful = remember(item) { isHandfulItem(item) }
    val isAway = item.presence != "here"
    val rawBody = (item.text ?: item.previewText).trim()
    val plan = remember(item, config) { clipActions(item, config) }
    val quickCopyAction = (
        plan.primary?.takeIf { it.isQuickCopyAction() }
            ?: plan.secondary?.takeIf { it == ClipActionKind.COPY_LINK }
        )?.takeIf { !isAway && kind != "file" }
    val parsedColour = remember(kind, rawBody) {
        if (kind == "colour" || kind == "color") parseColourClip(rawBody) else null
    }

    Surface(
        onClick = onSelect,
        shape = RoundedCornerShape(12.dp),
        color = MaterialTheme.colorScheme.surfaceContainer,
        border = if (highContrast) BorderStroke(1.dp, MaterialTheme.colorScheme.outline) else null,
        modifier = modifier.fillMaxWidth(),
    ) {
        val hasQuickCopy = quickCopyAction != null
        Box(modifier = Modifier.fillMaxWidth()) {
            Column(
                modifier = Modifier
                    .fillMaxWidth()
                    .padding(horizontal = 16.dp, vertical = 12.dp),
                verticalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                Row(
                    modifier = Modifier
                        .fillMaxWidth()
                        .padding(end = if (hasQuickCopy) 44.dp else 0.dp),
                    verticalAlignment = Alignment.Top,
                    horizontalArrangement = Arrangement.spacedBy(12.dp),
                ) {
                when {
                    kind == "image" && item.hasThumbnail -> {
                        ClipThumbView(
                            itemId = item.id,
                            contentDescription = item.title?.takeIf { it.isNotBlank() } ?: "Image clip",
                            onLoadThumb = onLoadThumb,
                            contentScale = ContentScale.Crop,
                            alpha = if (isAway) 0.35f else 1f,
                            modifier = Modifier.size(width = 96.dp, height = 72.dp),
                        )
                    }
                    parsedColour != null -> {
                        ColourSwatch(
                            parsed = parsedColour,
                            modifier = Modifier.size(40.dp),
                        )
                    }
                    kind == "file" -> {
                        Box(
                            contentAlignment = Alignment.Center,
                            modifier = Modifier
                                .size(40.dp)
                                .clip(RoundedCornerShape(8.dp))
                                .background(MaterialTheme.colorScheme.surfaceContainerLowest),
                        ) {
                            Icon(
                                imageVector = Icons.AutoMirrored.Rounded.InsertDriveFile,
                                contentDescription = null,
                                tint = MaterialTheme.colorScheme.onSurfaceVariant,
                                modifier = Modifier.size(20.dp),
                            )
                        }
                    }
                }

                Column(
                    modifier = Modifier.weight(1f),
                    verticalArrangement = Arrangement.spacedBy(4.dp),
                ) {
                    when {
                        isHandful -> {
                            val subtitle = remember(item) { formatHandfulSubtitle(item) }
                            Text(
                                text = item.title?.trim()?.takeIf { it.isNotEmpty() } ?: "Bundle",
                                style = MaterialTheme.typography.titleSmall,
                                color = MaterialTheme.colorScheme.onSurface,
                                maxLines = 1,
                                overflow = TextOverflow.Ellipsis,
                            )
                            Text(
                                text = subtitle ?: rawBody,
                                style = MaterialTheme.typography.bodySmall,
                                color = MaterialTheme.colorScheme.onSurfaceVariant,
                                maxLines = 1,
                                overflow = TextOverflow.Ellipsis,
                            )
                        }
                        kind == "image" -> {
                            val imageTitle = item.title?.trim()?.takeIf { it.isNotEmpty() }
                            if (imageTitle != null) {
                                Text(
                                    text = imageTitle,
                                    style = MaterialTheme.typography.titleSmall,
                                    color = MaterialTheme.colorScheme.onSurface,
                                    maxLines = 2,
                                    overflow = TextOverflow.Ellipsis,
                                )
                            } else {
                                Text(
                                    text = "Image",
                                    style = MaterialTheme.typography.titleSmall,
                                    color = MaterialTheme.colorScheme.onSurface,
                                    maxLines = 1,
                                )
                            }
                            val meta = item.previewText.trim().ifEmpty {
                                if (item.byteSize > 0L) formatByteSize(item.byteSize) else ""
                            }
                            if (meta.isNotEmpty()) {
                                Text(
                                    text = meta,
                                    style = MaterialTheme.typography.bodySmall,
                                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                                    maxLines = 2,
                                    overflow = TextOverflow.Ellipsis,
                                )
                            }
                        }
                        parsedColour != null -> {
                            Text(
                                text = parsedColour.hexLabel,
                                style = ShelfCodeTextStyle.copy(fontWeight = FontWeight.SemiBold),
                                color = MaterialTheme.colorScheme.onSurface,
                                maxLines = 1,
                            )
                            Text(
                                text = parsedColour.rgbLabel,
                                style = MaterialTheme.typography.bodySmall,
                                color = MaterialTheme.colorScheme.onSurfaceVariant,
                                maxLines = 1,
                            )
                        }
                        kind == "code" -> {
                            distinctTitle(item, rawBody)?.let { title ->
                                Text(
                                    text = title,
                                    style = MaterialTheme.typography.titleSmall,
                                    color = MaterialTheme.colorScheme.onSurface,
                                    maxLines = 1,
                                    overflow = TextOverflow.Ellipsis,
                                )
                            }
                            val trimmedCode = remember(rawBody) { trimCommonIndent(rawBody) }
                            val isMultiLine = remember(trimmedCode) { trimmedCode.contains('\n') }
                            Surface(
                                shape = RoundedCornerShape(8.dp),
                                color = MaterialTheme.colorScheme.surfaceContainerLowest,
                                modifier = Modifier.fillMaxWidth(),
                            ) {
                                Text(
                                    text = trimmedCode,
                                    style = ShelfCodeTextStyle,
                                    color = MaterialTheme.colorScheme.onSurface,
                                    softWrap = !isMultiLine,
                                    maxLines = 4,
                                    overflow = if (isMultiLine) TextOverflow.Clip else TextOverflow.Ellipsis,
                                    modifier = Modifier.padding(horizontal = 10.dp, vertical = 8.dp),
                                )
                            }
                        }
                        kind == "link" -> {
                            val url = rawBody.ifEmpty { item.sourceUrl?.trim().orEmpty() }
                            distinctLinkTitle(item, url)?.let { title ->
                                Text(
                                    text = title,
                                    style = MaterialTheme.typography.titleSmall,
                                    color = MaterialTheme.colorScheme.onSurface,
                                    maxLines = 1,
                                    overflow = TextOverflow.Ellipsis,
                                )
                            }
                            if (url.isNotEmpty()) {
                                LinkDisplayText(rawUrl = url, maxLines = 2)
                            }
                        }
                        kind == "file" -> {
                            Text(
                                text = item.title?.trim()?.takeIf { it.isNotEmpty() } ?: rawBody.ifEmpty { "File" },
                                style = MaterialTheme.typography.titleSmall,
                                color = MaterialTheme.colorScheme.onSurface,
                                maxLines = 2,
                                overflow = TextOverflow.Ellipsis,
                            )
                            if (item.byteSize > 0L) {
                                Text(
                                    text = formatByteSize(item.byteSize),
                                    style = MaterialTheme.typography.bodySmall,
                                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                                    maxLines = 1,
                                )
                            }
                        }
                        else -> {
                            distinctTitle(item, rawBody)?.let { title ->
                                Text(
                                    text = title,
                                    style = MaterialTheme.typography.titleSmall,
                                    color = MaterialTheme.colorScheme.onSurface,
                                    maxLines = 1,
                                    overflow = TextOverflow.Ellipsis,
                                )
                            }
                            if (rawBody.isNotEmpty()) {
                                Text(
                                    text = rawBody,
                                    style = if (rawBody.length <= 60) {
                                        MaterialTheme.typography.bodyLarge
                                    } else {
                                        MaterialTheme.typography.bodyMedium
                                    },
                                    color = MaterialTheme.colorScheme.onSurface,
                                    maxLines = 3,
                                    overflow = TextOverflow.Ellipsis,
                                )
                            }
                        }
                    }

                    if (isAway) {
                        Text(
                            text = "On another computer",
                            style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                            maxLines = 1,
                        )
                    }
                }
            }

            CardFooterRow(
                item = item,
                multiDevice = multiDevice,
                thisPhoneName = config.deviceName,
            )
        }

        if (quickCopyAction != null) {
            val quickDesc = when (quickCopyAction) {
                ClipActionKind.COPY_IMAGE -> "Copy image"
                ClipActionKind.COPY_HEX -> "Copy hex"
                ClipActionKind.COPY_LINK -> "Copy link"
                else -> {
                    val title = item.title?.trim()?.takeIf { it.isNotEmpty() && it.length <= 40 }
                    if (title != null) "Copy $title" else "Copy clip"
                }
            }
            IconButton(
                onClick = { onAction(quickCopyAction) },
                modifier = Modifier
                    .align(Alignment.TopEnd)
                    .padding(top = 2.dp, end = 4.dp)
                    .size(48.dp),
            ) {
                Icon(
                    imageVector = Icons.Rounded.ContentCopy,
                    contentDescription = quickDesc,
                    tint = MaterialTheme.colorScheme.onSurfaceVariant,
                    modifier = Modifier.size(20.dp),
                )
            }
        }
        }
    }
}
