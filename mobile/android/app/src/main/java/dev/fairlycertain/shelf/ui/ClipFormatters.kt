package dev.fairlycertain.shelf.ui

import dev.fairlycertain.shelf.data.InboxItem
import dev.fairlycertain.shelf.data.ShelfApiException
import dev.fairlycertain.shelf.data.ShelfConfig
import java.net.ConnectException
import java.net.SocketTimeoutException
import java.net.URI
import java.net.UnknownHostException
import java.util.Locale
import javax.net.ssl.SSLException
import kotlin.math.abs
import kotlin.math.roundToInt
import kotlin.math.roundToLong

private const val AGENT_SOURCE_PREFIX = "Agent · "

private val IPV4_LITERAL_RE = Regex("^\\d{1,3}(\\.\\d{1,3}){3}$")
private val HEX_COLOR_RE = Regex("^#([0-9a-fA-F]{3}|[0-9a-fA-F]{4}|[0-9a-fA-F]{6}|[0-9a-fA-F]{8})$")
private val RGB_COLOR_RE = Regex(
    "^rgba?\\(\\s*(\\d{1,3})\\s*,\\s*(\\d{1,3})\\s*,\\s*(\\d{1,3})(?:\\s*,\\s*([0-9]*\\.?[0-9]+%?))?\\s*\\)$",
    RegexOption.IGNORE_CASE,
)
private val HSL_COLOR_RE = Regex(
    "^hsla?\\(\\s*(-?[0-9]*\\.?[0-9]+)\\s*,\\s*([0-9]*\\.?[0-9]+)%\\s*,\\s*([0-9]*\\.?[0-9]+)%(?:\\s*,\\s*([0-9]*\\.?[0-9]+%?))?\\s*\\)$",
    RegexOption.IGNORE_CASE,
)

private val HANDFUL_HEADER_RE = Regex("^Handful(?::\\s+.+?)?\\s+\\((\\d+)\\s+items?\\)(?:\\s|$)")
private val HANDFUL_LINE_ENTRY_RE = Regex(
    "^(\\d+)\\.\\s+(?:\\[([^\\]]+)\\]\\s+[^\\s]+(?:\\s+\\([^)]*\\)|\\s+-\\s+.*)?|[^\\s]+\\s+\\([^)]*\\))$",
)
private val HANDFUL_INLINE_ENTRY_RE = Regex(
    "(\\d+)\\.\\s+(?:\\[([^\\]]+)\\]\\s+[^\\s]+(?:\\s+\\([^)]*\\))?|[^\\s]+\\s+\\([^)]*\\))",
)

fun formatAge(timestampMs: Long, nowMs: Long = System.currentTimeMillis()): String {
    if (timestampMs <= 0L) return ""
    val diffMs = nowMs - timestampMs
    if (diffMs < 60_000L) return "now"
    val secs = diffMs / 1_000L
    if (secs < 3_600L) return "${secs / 60L} min"
    if (secs < 86_400L) return "${secs / 3_600L} hr"
    val days = secs / 86_400L
    return when {
        days == 1L -> "1 day"
        days < 7L -> "$days days"
        days < 30L -> "${days / 7L} wk"
        days < 365L -> "${days / 30L} mo"
        else -> "${days / 365L} yr"
    }
}

data class FormattedProvenance(
    val primary: String,
    val isAgent: Boolean,
    val deviceSuffix: String?,
)

fun FormattedProvenance.toPlainLine(): String = buildList {
    if (primary.isNotEmpty()) add(primary)
    if (isAgent && !primary.equals("Agent", ignoreCase = true)) add("Agent")
    if (!deviceSuffix.isNullOrBlank()) add(deviceSuffix)
}.joinToString(" · ")

fun formatProvenance(
    item: InboxItem,
    multiDevice: Boolean = false,
    thisPhoneName: String? = null,
): FormattedProvenance {
    val rawSource = item.sourceApp?.trimStart().orEmpty()
    val hasAgentPrefix = rawSource.startsWith(AGENT_SOURCE_PREFIX, ignoreCase = true)
    val strippedSource = if (hasAgentPrefix) {
        rawSource.substring(AGENT_SOURCE_PREFIX.length).trim()
    } else {
        rawSource.trim()
    }
    val actorName = item.actor?.name?.trim()?.takeIf { it.isNotEmpty() }
    val isAgent = hasAgentPrefix || item.actor?.kind.equals("agent", ignoreCase = true)
    val site = item.site?.trim()?.takeIf { it.isNotEmpty() }

    val primary = if (isAgent) {
        actorName ?: strippedSource.ifEmpty { null } ?: "Agent"
    } else {
        site ?: strippedSource.ifEmpty { null } ?: actorName.orEmpty()
    }

    val rawDevice = item.fromDevice?.trim()?.takeIf { it.isNotEmpty() }
    val deviceLabel = rawDevice?.let { dev ->
        if (!thisPhoneName.isNullOrBlank() && dev.equals(thisPhoneName.trim(), ignoreCase = true)) {
            "This phone"
        } else {
            dev
        }
    }

    val deviceSuffix = when {
        deviceLabel == null -> null
        primary.isEmpty() -> deviceLabel
        multiDevice &&
            !deviceLabel.equals(primary, ignoreCase = true) &&
            !rawDevice.equals(primary, ignoreCase = true) -> "on $deviceLabel"
        else -> null
    }

    return FormattedProvenance(
        primary = primary,
        isAgent = isAgent,
        deviceSuffix = deviceSuffix,
    )
}

data class ParsedColour(
    val argb: Int,
    val hexLabel: String,
    val rgbLabel: String,
    val hasAlpha: Boolean,
)

fun parseColourClip(raw: String): ParsedColour? {
    val trimmed = raw.trim()
    if (trimmed.isEmpty()) return null

    HEX_COLOR_RE.matchEntire(trimmed)?.let { match ->
        val hex = match.groupValues[1]
        val (r, g, b, a) = when (hex.length) {
            3 -> intArrayOf(
                expandHexNibble(hex[0]),
                expandHexNibble(hex[1]),
                expandHexNibble(hex[2]),
                255,
            )
            4 -> intArrayOf(
                expandHexNibble(hex[0]),
                expandHexNibble(hex[1]),
                expandHexNibble(hex[2]),
                expandHexNibble(hex[3]),
            )
            6 -> intArrayOf(
                hex.substring(0, 2).toInt(16),
                hex.substring(2, 4).toInt(16),
                hex.substring(4, 6).toInt(16),
                255,
            )
            // CSS #RRGGBBAA order, never Android #AARRGGBB.
            8 -> intArrayOf(
                hex.substring(0, 2).toInt(16),
                hex.substring(2, 4).toInt(16),
                hex.substring(4, 6).toInt(16),
                hex.substring(6, 8).toInt(16),
            )
            else -> return null
        }
        return buildParsedColour(r, g, b, a)
    }

    RGB_COLOR_RE.matchEntire(trimmed)?.let { match ->
        val isRgba = trimmed.startsWith("rgba", ignoreCase = true)
        val alphaRaw = match.groupValues[4]
        if (isRgba && alphaRaw.isEmpty()) return null
        if (!isRgba && alphaRaw.isNotEmpty()) return null
        val r = match.groupValues[1].toIntOrNull()?.takeIf { it in 0..255 } ?: return null
        val g = match.groupValues[2].toIntOrNull()?.takeIf { it in 0..255 } ?: return null
        val b = match.groupValues[3].toIntOrNull()?.takeIf { it in 0..255 } ?: return null
        val a = if (alphaRaw.isEmpty()) 255 else parseCssAlpha(alphaRaw) ?: return null
        return buildParsedColour(r, g, b, a)
    }

    HSL_COLOR_RE.matchEntire(trimmed)?.let { match ->
        val isHsla = trimmed.startsWith("hsla", ignoreCase = true)
        val alphaRaw = match.groupValues[4]
        if (isHsla && alphaRaw.isEmpty()) return null
        if (!isHsla && alphaRaw.isNotEmpty()) return null
        val hRaw = match.groupValues[1].toDoubleOrNull() ?: return null
        val sPct = match.groupValues[2].toDoubleOrNull()?.takeIf { it in 0.0..100.0 } ?: return null
        val lPct = match.groupValues[3].toDoubleOrNull()?.takeIf { it in 0.0..100.0 } ?: return null
        val a = if (alphaRaw.isEmpty()) 255 else parseCssAlpha(alphaRaw) ?: return null
        val (r, g, b) = hslToRgb(hRaw, sPct / 100.0, lPct / 100.0)
        return buildParsedColour(r, g, b, a)
    }

    return null
}

private fun expandHexNibble(ch: Char): Int {
    val v = ch.digitToInt(16)
    return (v shl 4) or v
}

private fun parseCssAlpha(raw: String): Int? {
    val value = if (raw.endsWith("%")) {
        val pct = raw.dropLast(1).toDoubleOrNull() ?: return null
        if (pct !in 0.0..100.0) return null
        pct / 100.0
    } else {
        val num = raw.toDoubleOrNull() ?: return null
        if (num !in 0.0..1.0) return null
        num
    }
    return (value * 255.0).roundToInt().coerceIn(0, 255)
}

private fun hslToRgb(hueDeg: Double, sat: Double, light: Double): Triple<Int, Int, Int> {
    val h = ((hueDeg % 360.0) + 360.0) % 360.0
    val c = (1.0 - abs(2.0 * light - 1.0)) * sat
    val x = c * (1.0 - abs((h / 60.0) % 2.0 - 1.0))
    val m = light - c / 2.0
    val (r1, g1, b1) = when {
        h < 60.0 -> Triple(c, x, 0.0)
        h < 120.0 -> Triple(x, c, 0.0)
        h < 180.0 -> Triple(0.0, c, x)
        h < 240.0 -> Triple(0.0, x, c)
        h < 300.0 -> Triple(x, 0.0, c)
        else -> Triple(c, 0.0, x)
    }
    return Triple(
        ((r1 + m) * 255.0).roundToInt().coerceIn(0, 255),
        ((g1 + m) * 255.0).roundToInt().coerceIn(0, 255),
        ((b1 + m) * 255.0).roundToInt().coerceIn(0, 255),
    )
}

private fun buildParsedColour(r: Int, g: Int, b: Int, a: Int): ParsedColour {
    val argb = (a shl 24) or (r shl 16) or (g shl 8) or b
    val hasAlpha = a < 255
    val hexLabel = if (hasAlpha) {
        String.format(Locale.ROOT, "#%02X%02X%02X%02X", r, g, b, a)
    } else {
        String.format(Locale.ROOT, "#%02X%02X%02X", r, g, b)
    }
    val rgbLabel = if (hasAlpha) {
        String.format(Locale.ROOT, "rgba(%d, %d, %d, %.2f)", r, g, b, a / 255.0)
    } else {
        "rgb($r, $g, $b)"
    }
    return ParsedColour(
        argb = argb,
        hexLabel = hexLabel,
        rgbLabel = rgbLabel,
        hasAlpha = hasAlpha,
    )
}

data class ParsedHandfulSummary(
    val count: Int,
    val roles: List<String>,
)

fun parseHandfulSummary(previewText: String): ParsedHandfulSummary? {
    val trimmed = previewText.trim()
    val headerMatch = HANDFUL_HEADER_RE.find(trimmed) ?: return null
    val count = headerMatch.groupValues[1].toIntOrNull() ?: return null
    if (count < 0) return null

    val remainder = trimmed.substring(headerMatch.range.last + 1).trim()
    if (remainder.isEmpty()) {
        return ParsedHandfulSummary(count = count, roles = emptyList())
    }

    val isMultiline = remainder.contains('\n')
    val roles = ArrayList<String>()
    if (isMultiline) {
        val lines = remainder.lines().map { it.trim() }.filter { it.isNotEmpty() }
        for (line in lines) {
            val match = HANDFUL_LINE_ENTRY_RE.matchEntire(line) ?: return null
            val role = match.groupValues[2].trim()
            if (role.isNotEmpty()) roles.add(role)
        }
    } else {
        if (!remainder.startsWith("1.")) return null
        val matches = HANDFUL_INLINE_ENTRY_RE.findAll(remainder).toList()
        if (matches.isEmpty()) return null
        var expectedStart = 0
        for (match in matches) {
            val gap = remainder.substring(expectedStart, match.range.first)
            if (gap.isNotBlank()) return null
            val role = match.groupValues[2].trim()
            if (role.isNotEmpty()) roles.add(role)
            expectedStart = match.range.last + 1
        }
        val trailing = remainder.substring(expectedStart)
        if (trailing.isNotBlank()) return null
    }
    return ParsedHandfulSummary(count = count, roles = roles)
}

fun formatHandfulSubtitle(item: InboxItem): String? {
    val (count, roles) = if (item.handfulMembers.isNotEmpty()) {
        item.handfulMembers.size to item.handfulMembers.mapNotNull { member ->
            member.role?.trim()?.takeIf { it.isNotEmpty() }
        }
    } else {
        val parsed = item.text?.let(::parseHandfulSummary)
            ?: parseHandfulSummary(item.previewText)
            ?: return null
        parsed.count to parsed.roles
    }
    val countLabel = if (count == 1) "1 clip" else "$count clips"
    return if (roles.isNotEmpty()) {
        "$countLabel · ${roles.joinToString(", ")}"
    } else {
        countLabel
    }
}

fun trimCommonIndent(code: String): String {
    if (code.isEmpty()) return code
    val expandedLines = code.split('\n').map { line ->
        buildString(line.length) {
            for (ch in line) {
                if (ch == '\t') append("  ") else append(ch)
            }
        }
    }
    val minIndent = expandedLines
        .filter { it.isNotBlank() }
        .minOfOrNull { line -> line.indexOfFirst { it != ' ' }.let { if (it < 0) line.length else it } }
        ?: 0
    if (minIndent == 0) return expandedLines.joinToString("\n")
    return expandedLines.joinToString("\n") { line ->
        if (line.isBlank()) "" else line.substring(minIndent.coerceAtMost(line.length))
    }
}

fun formatByteSize(bytes: Long): String {
    val safe = bytes.coerceAtLeast(0L)
    return when {
        safe < 1_024L -> "$safe B"
        safe < 1_048_576L -> {
            val kb = safe / 1_024.0
            if (kb < 10.0) "${formatTrimmedDecimal(kb)} KB" else "${kb.roundToLong()} KB"
        }
        safe < 1_073_741_824L -> "${formatTrimmedDecimal(safe / 1_048_576.0)} MB"
        else -> "${formatTrimmedDecimal(safe / 1_073_741_824.0)} GB"
    }
}

private fun formatTrimmedDecimal(value: Double): String {
    val formatted = String.format(Locale.ROOT, "%.1f", value)
    return formatted.removeSuffix(".0")
}

data class FormattedLink(
    val host: String,
    val path: String,
)

fun formatLinkDisplay(rawUrl: String): FormattedLink? {
    val trimmed = rawUrl.trim()
    if (trimmed.isEmpty() || trimmed.any { it.isWhitespace() }) return null
    val hadScheme = trimmed.startsWith("https://", ignoreCase = true) ||
        trimmed.startsWith("http://", ignoreCase = true)
    val withoutScheme = when {
        trimmed.startsWith("https://", ignoreCase = true) -> trimmed.substring("https://".length)
        trimmed.startsWith("http://", ignoreCase = true) -> trimmed.substring("http://".length)
        else -> trimmed
    }
    if (withoutScheme.isEmpty()) return null
    val splitIdx = withoutScheme.indexOfFirst { it == '/' || it == '?' || it == '#' }
    val host = (if (splitIdx >= 0) withoutScheme.substring(0, splitIdx) else withoutScheme).trim()
    if (host.isEmpty()) return null
    if (!hadScheme && !host.contains('.') && !host.startsWith("localhost", ignoreCase = true)) {
        return null
    }
    val rawPath = if (splitIdx >= 0) withoutScheme.substring(splitIdx) else ""
    val path = if (rawPath == "/") "" else rawPath
    return FormattedLink(host = host, path = path)
}

fun isSafeTextPreviewFallback(item: InboxItem): Boolean =
    item.kind != "image" &&
        item.kind != "file" &&
        item.presence == "here" &&
        item.previewText.isNotEmpty() &&
        item.byteSize > 0L &&
        item.previewText.toByteArray(Charsets.UTF_8).size.toLong() == item.byteSize

fun isHandfulItem(item: InboxItem): Boolean =
    item.kind.equals("handful", ignoreCase = true) ||
        item.handfulMembers.isNotEmpty() ||
        parseHandfulSummary(item.previewText) != null

fun hasCompleteInlineText(item: InboxItem): Boolean =
    item.kind != "image" &&
        item.kind != "file" &&
        item.presence == "here" &&
        !item.truncated &&
        !item.text.isNullOrEmpty()

fun isCompleteFetchedText(item: InboxItem): Boolean =
    item.presence == "here" && !item.truncated && !item.text.isNullOrEmpty()

enum class ClipActionKind {
    COPY_TEXT,
    COPY_LINK,
    COPY_IMAGE,
    COPY_HEX,
    COPY_RGB,
    COPY_LIST,
    OPEN_LINK,
    SHARE_TEXT,
    SHARE_IMAGE,
    HANDOFF,
    ASK_AGENT,
}

data class ClipActionPlan(
    val primary: ClipActionKind?,
    val secondary: ClipActionKind?,
    val rows: List<ClipActionKind>,
)

fun clipActions(item: InboxItem, config: ShelfConfig): ClipActionPlan {
    val canHandoff = config.hasCapability("handoff:offer")
    val canTrigger = config.hasCapability("trigger")
    val remoteActions = buildList {
        if (canHandoff) add(ClipActionKind.HANDOFF)
        if (canTrigger) add(ClipActionKind.ASK_AGENT)
    }
    val pool = if (item.presence != "here") {
        remoteActions
    } else if (isHandfulItem(item)) {
        remoteActions + ClipActionKind.COPY_LIST
    } else {
        when (item.kind.lowercase(Locale.ROOT)) {
            "link" -> listOf(
                ClipActionKind.OPEN_LINK,
                ClipActionKind.COPY_LINK,
                ClipActionKind.SHARE_TEXT,
            ) + remoteActions
            "image" -> listOf(
                ClipActionKind.COPY_IMAGE,
                ClipActionKind.SHARE_IMAGE,
            ) + remoteActions
            "colour", "color" -> {
                val colourSource = item.text ?: item.previewText
                if (parseColourClip(colourSource) != null) {
                    listOf(
                        ClipActionKind.COPY_HEX,
                        ClipActionKind.COPY_RGB,
                        ClipActionKind.SHARE_TEXT,
                    ) + remoteActions
                } else {
                    listOf(
                        ClipActionKind.COPY_TEXT,
                        ClipActionKind.SHARE_TEXT,
                    ) + remoteActions
                }
            }
            "file" -> remoteActions
            else -> listOf(
                ClipActionKind.COPY_TEXT,
                ClipActionKind.SHARE_TEXT,
            ) + remoteActions
        }
    }
    return ClipActionPlan(
        primary = pool.getOrNull(0),
        secondary = pool.getOrNull(1),
        rows = if (pool.size > 2) pool.drop(2) else emptyList(),
    )
}

data class FriendlyHost(
    val displayName: String,
    val rawAddress: String,
)

fun friendlyHostDisplay(baseUrl: String): FriendlyHost {
    val host = runCatching { URI(baseUrl).host }.getOrNull()?.takeIf { it.isNotBlank() }
        ?: baseUrl.trim()
    val isLiteralOrLocalhost = IPV4_LITERAL_RE.matches(host) ||
        host.contains(':') ||
        host.equals("localhost", ignoreCase = true)
    val displayName = if (isLiteralOrLocalhost) {
        "Your computer"
    } else {
        host.substringBefore('.').ifBlank { host }
    }
    return FriendlyHost(
        displayName = displayName,
        rawAddress = host,
    )
}

fun friendlyNetworkError(err: Throwable?, hostLabel: String): String {
    val target = hostLabel.trim().ifEmpty { "your computer" }
    return when (err) {
        is ShelfApiException -> when {
            err.isUnauthorized -> "This phone's pairing is no longer valid. Pair again to reconnect."
            err.isForbidden -> "This pairing doesn't have permission for that action."
            err.statusCode == 404 -> "That clip is no longer available on $target."
            err.statusCode == 429 -> "$target is busy right now. Try again in a moment."
            err.statusCode >= 500 -> "$target had an error. Try again in a moment."
            else -> err.message.ifBlank { "Can't reach $target. Try again." }
        }
        is UnknownHostException -> "Can't reach $target. Check Tailscale is on for this phone, then try again."
        is ConnectException -> "Can't connect to $target. Check Shelf is running there and Tailscale is on."
        is SocketTimeoutException -> "$target took too long to respond. Try again."
        is SSLException -> "Couldn't verify a secure connection to $target. Check your phone's date and time, then try again."
        null -> "Can't reach $target. Try again."
        else -> "Can't reach $target. Check your connection and try again."
    }
}

fun kindNotificationLabel(kind: String): String = when (kind.lowercase(Locale.ROOT)) {
    "link" -> "Link"
    "image" -> "Image"
    "code" -> "Code"
    "colour", "color" -> "Colour"
    "file" -> "File"
    "handful" -> "Bundle"
    else -> "Clip"
}
