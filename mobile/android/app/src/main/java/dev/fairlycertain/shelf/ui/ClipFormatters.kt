package dev.fairlycertain.shelf.ui

import dev.fairlycertain.shelf.data.InboxItem
import dev.fairlycertain.shelf.data.ShelfApiException
import dev.fairlycertain.shelf.data.ShelfConfig
import dev.fairlycertain.shelf.data.toFfi
import uniffi.shelf_mobile_ffi.MobileException
import uniffi.shelf_mobile_ffi.NetworkErrorKind
import uniffi.shelf_mobile_ffi.formatProvenancePlainLine
import uniffi.shelf_mobile_ffi.friendlyErrorMessage
import java.net.ConnectException
import java.net.SocketTimeoutException
import java.net.UnknownHostException
import javax.net.ssl.SSLException
import uniffi.shelf_mobile_ffi.ClipActionKind as FfiClipActionKind
import uniffi.shelf_mobile_ffi.FormattedProvenance as FfiFormattedProvenance
import uniffi.shelf_mobile_ffi.clipActions as ffiClipActions
import uniffi.shelf_mobile_ffi.formatAge as ffiFormatAge
import uniffi.shelf_mobile_ffi.formatByteSize as ffiFormatByteSize
import uniffi.shelf_mobile_ffi.formatHandfulSubtitle as ffiFormatHandfulSubtitle
import uniffi.shelf_mobile_ffi.formatLinkDisplay as ffiFormatLinkDisplay
import uniffi.shelf_mobile_ffi.formatProvenance as ffiFormatProvenance
import uniffi.shelf_mobile_ffi.friendlyHostDisplay as ffiFriendlyHostDisplay
import uniffi.shelf_mobile_ffi.hasCompleteInlineText as ffiHasCompleteInlineText
import uniffi.shelf_mobile_ffi.isCompleteFetchedText as ffiIsCompleteFetchedText
import uniffi.shelf_mobile_ffi.isHandfulItem as ffiIsHandfulItem
import uniffi.shelf_mobile_ffi.isSafeTextPreviewFallback as ffiIsSafeTextPreviewFallback
import uniffi.shelf_mobile_ffi.kindNotificationLabel as ffiKindNotificationLabel
import uniffi.shelf_mobile_ffi.parseColourClip as ffiParseColourClip
import uniffi.shelf_mobile_ffi.parseHandfulSummary as ffiParseHandfulSummary
import uniffi.shelf_mobile_ffi.trimCommonIndent as ffiTrimCommonIndent

fun formatAge(timestampMs: Long, nowMs: Long = System.currentTimeMillis()): String =
    ffiFormatAge(timestampMs, nowMs)

data class FormattedProvenance(
    val primary: String,
    val isAgent: Boolean,
    val deviceSuffix: String?,
)

fun FormattedProvenance.toPlainLine(): String = formatProvenancePlainLine(
    FfiFormattedProvenance(
        primary = primary,
        isAgent = isAgent,
        deviceSuffix = deviceSuffix,
    ),
)

fun formatProvenance(
    item: InboxItem,
    multiDevice: Boolean = false,
    thisPhoneName: String? = null,
): FormattedProvenance {
    val result = ffiFormatProvenance(item.toFfi(), multiDevice, thisPhoneName)
    return FormattedProvenance(
        primary = result.primary,
        isAgent = result.isAgent,
        deviceSuffix = result.deviceSuffix,
    )
}

data class ParsedColour(
    val argb: Int,
    val hexLabel: String,
    val rgbLabel: String,
    val hasAlpha: Boolean,
)

fun parseColourClip(raw: String): ParsedColour? {
    val parsed = ffiParseColourClip(raw) ?: return null
    return ParsedColour(
        argb = parsed.argb.toInt(),
        hexLabel = parsed.hexLabel,
        rgbLabel = parsed.rgbLabel,
        hasAlpha = parsed.hasAlpha,
    )
}

data class ParsedHandfulSummary(
    val count: Int,
    val roles: List<String>,
)

fun parseHandfulSummary(previewText: String): ParsedHandfulSummary? {
    val parsed = ffiParseHandfulSummary(previewText) ?: return null
    return ParsedHandfulSummary(count = parsed.count, roles = parsed.roles)
}

fun formatHandfulSubtitle(item: InboxItem): String? = ffiFormatHandfulSubtitle(item.toFfi())

fun trimCommonIndent(code: String): String = ffiTrimCommonIndent(code)

fun formatByteSize(bytes: Long): String = ffiFormatByteSize(bytes)

data class FormattedLink(
    val host: String,
    val path: String,
)

fun formatLinkDisplay(rawUrl: String): FormattedLink? {
    val parsed = ffiFormatLinkDisplay(rawUrl) ?: return null
    return FormattedLink(host = parsed.host, path = parsed.path)
}

fun isSafeTextPreviewFallback(item: InboxItem): Boolean = ffiIsSafeTextPreviewFallback(item.toFfi())

fun isHandfulItem(item: InboxItem): Boolean = ffiIsHandfulItem(item.toFfi())

fun hasCompleteInlineText(item: InboxItem): Boolean = ffiHasCompleteInlineText(item.toFfi())

fun isCompleteFetchedText(item: InboxItem): Boolean = ffiIsCompleteFetchedText(item.toFfi())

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

private fun FfiClipActionKind.toApp(): ClipActionKind = when (this) {
    FfiClipActionKind.COPY_TEXT -> ClipActionKind.COPY_TEXT
    FfiClipActionKind.COPY_LINK -> ClipActionKind.COPY_LINK
    FfiClipActionKind.COPY_IMAGE -> ClipActionKind.COPY_IMAGE
    FfiClipActionKind.COPY_HEX -> ClipActionKind.COPY_HEX
    FfiClipActionKind.COPY_RGB -> ClipActionKind.COPY_RGB
    FfiClipActionKind.COPY_LIST -> ClipActionKind.COPY_LIST
    FfiClipActionKind.OPEN_LINK -> ClipActionKind.OPEN_LINK
    FfiClipActionKind.SHARE_TEXT -> ClipActionKind.SHARE_TEXT
    FfiClipActionKind.SHARE_IMAGE -> ClipActionKind.SHARE_IMAGE
    FfiClipActionKind.HANDOFF -> ClipActionKind.HANDOFF
    FfiClipActionKind.ASK_AGENT -> ClipActionKind.ASK_AGENT
}

data class ClipActionPlan(
    val primary: ClipActionKind?,
    val secondary: ClipActionKind?,
    val rows: List<ClipActionKind>,
)

fun clipActions(item: InboxItem, config: ShelfConfig): ClipActionPlan {
    val plan = ffiClipActions(item.toFfi(), config.capabilities.toList())
    return ClipActionPlan(
        primary = plan.primary?.toApp(),
        secondary = plan.secondary?.toApp(),
        rows = plan.rows.map { it.toApp() },
    )
}

data class FriendlyHost(
    val displayName: String,
    val rawAddress: String,
)

fun friendlyHostDisplay(baseUrl: String): FriendlyHost {
    val host = ffiFriendlyHostDisplay(baseUrl)
    return FriendlyHost(displayName = host.displayName, rawAddress = host.rawAddress)
}

fun friendlyNetworkError(err: Throwable?, hostLabel: String): String {
    val mobileError = when {
        err is MobileException -> err
        err?.cause is MobileException -> err.cause as MobileException
        err is ShelfApiException -> when {
            err.isUnauthorized -> MobileException.Unauthorized(err.errorCode, err.message)
            err.isForbidden -> MobileException.Forbidden(err.errorCode, err.message)
            err.statusCode == 404 -> MobileException.NotFound(err.errorCode, err.message)
            err.statusCode == 429 -> MobileException.RateLimited(err.errorCode, err.message)
            err.statusCode >= 500 -> MobileException.ServerException(
                err.statusCode.toUShort(),
                err.errorCode,
                err.message,
            )
            else -> MobileException.HttpException(
                err.statusCode.toUShort(),
                err.errorCode,
                err.message,
            )
        }
        err is UnknownHostException -> MobileException.Network(NetworkErrorKind.DNS, err.message.orEmpty())
        err is ConnectException -> MobileException.Network(NetworkErrorKind.CONNECT, err.message.orEmpty())
        err is SocketTimeoutException -> MobileException.Network(NetworkErrorKind.TIMEOUT, err.message.orEmpty())
        err is SSLException -> MobileException.Network(NetworkErrorKind.TLS, err.message.orEmpty())
        else -> MobileException.Network(NetworkErrorKind.OTHER, err?.message.orEmpty())
    }
    return friendlyErrorMessage(mobileError, hostLabel)
}

fun kindNotificationLabel(kind: String): String = ffiKindNotificationLabel(kind)
