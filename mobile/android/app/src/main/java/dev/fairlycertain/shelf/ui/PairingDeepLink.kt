package dev.fairlycertain.shelf.ui

import dev.fairlycertain.shelf.data.PairingUriParser
import dev.fairlycertain.shelf.data.ParsedPairing
import java.net.URI
import java.net.URLDecoder
import java.util.Locale

object PairingDeepLink {
    private const val SCHEME_SHELF = "shelf"
    private const val HOST_INBOX = "inbox"

    fun resolvePairingInput(raw: String, allowLoopbackHttp: Boolean): Result<ParsedPairing> {
        val trimmed = raw.trim()
        if (trimmed.isEmpty()) {
            return Result.failure(IllegalArgumentException("Pairing URL must not be empty"))
        }
        val uri = runCatching { URI(trimmed) }.getOrNull()
        val scheme = uri?.scheme?.lowercase(Locale.ROOT)
        if (scheme == SCHEME_SHELF) {
            return unwrapShelfScheme(uri, allowLoopbackHttp)
        }
        return PairingUriParser.parsePairingInput(trimmed, allowLoopbackHttp)
    }

    private fun unwrapShelfScheme(uri: URI, allowLoopbackHttp: Boolean): Result<ParsedPairing> {
        val host = uri.host?.lowercase(Locale.ROOT)
        if (host != HOST_INBOX) {
            return Result.failure(IllegalArgumentException("Unsupported shelf:// host: ${host ?: "none"}"))
        }
        val rawQuery = uri.rawQuery
            ?: return Result.failure(IllegalArgumentException("shelf://inbox link must include url=..."))
        val targetUrl = extractSingleQueryParam(rawQuery, "url")
            ?: return Result.failure(IllegalArgumentException("shelf://inbox link is missing a valid url parameter"))
        val trimmedTarget = targetUrl.trim().trimEnd('/')
        if (trimmedTarget.contains('#') || trimmedTarget.contains('?')) {
            return Result.failure(
                IllegalArgumentException("Target server URL must not include a query string or fragment"),
            )
        }
        val fragment = uri.rawFragment
            ?: return Result.failure(IllegalArgumentException("Pairing URL must include #token=shf_..."))
        return PairingUriParser.parsePairingInput("$trimmedTarget#$fragment", allowLoopbackHttp)
    }

    private fun extractSingleQueryParam(rawQuery: String, targetKey: String): String? {
        var found: String? = null
        for (part in rawQuery.split('&')) {
            if (part.isEmpty()) continue
            val eqIdx = part.indexOf('=')
            if (eqIdx <= 0) continue
            val key = part.substring(0, eqIdx).trim()
            if (key == targetKey) {
                if (found != null) return null
                val rawValue = part.substring(eqIdx + 1)
                found = runCatching { URLDecoder.decode(rawValue, "UTF-8") }.getOrNull() ?: return null
            } else {
                // Reject unexpected query parameters (e.g. token passed in query string).
                return null
            }
        }
        return found
    }
}
