package dev.fairlycertain.shelf.data

import java.net.URI
import java.net.URLDecoder
import java.util.Locale

data class ParsedPairing(
    val baseUrl: String,
    val token: String,
)

object PairingUriParser {
    private const val TOKEN_PREFIX = "shf_"

    fun isLoopbackHost(host: String): Boolean {
        val normalised = host.trim().lowercase(Locale.ROOT)
        return normalised == "127.0.0.1" || normalised == "localhost"
    }

    fun isLoopbackUrl(rawUrl: String): Boolean {
        val uri = runCatching { URI(rawUrl.trim()) }.getOrNull() ?: return false
        val host = uri.host ?: return false
        return isLoopbackHost(host)
    }

    fun parsePairingInput(raw: String, allowLoopbackHttp: Boolean): Result<ParsedPairing> {
        val trimmed = raw.trim()
        if (trimmed.isEmpty()) {
            return Result.failure(IllegalArgumentException("Pairing URL must not be empty"))
        }
        if (trimmed.any { it.code < 0x20 || it.code == 0x7F }) {
            return Result.failure(IllegalArgumentException("Pairing URL must not contain control characters"))
        }

        val uri = runCatching { URI(trimmed) }.getOrElse {
            return Result.failure(IllegalArgumentException("Invalid pairing URL format"))
        }

        val scheme = uri.scheme?.lowercase(Locale.ROOT)
            ?: return Result.failure(IllegalArgumentException("Pairing URL must include https://"))
        val host = uri.host
            ?: return Result.failure(IllegalArgumentException("Pairing URL must include a host"))
        if (uri.rawUserInfo != null) {
            return Result.failure(IllegalArgumentException("Pairing URL must not include embedded credentials"))
        }

        when (scheme) {
            "https" -> Unit
            "http" -> {
                if (!allowLoopbackHttp || !isLoopbackHost(host)) {
                    return Result.failure(
                        IllegalArgumentException("HTTPS is required; plain HTTP is allowed only for loopback debug testing"),
                    )
                }
            }
            else -> return Result.failure(IllegalArgumentException("Unsupported URL scheme: $scheme"))
        }

        val query = uri.rawQuery
        if (!query.isNullOrEmpty()) {
            return Result.failure(
                IllegalArgumentException("Pairing token must be placed in the #fragment, never in the query string"),
            )
        }

        val fragment = uri.rawFragment
            ?: return Result.failure(IllegalArgumentException("Pairing URL must include #token=shf_..."))
        val token = extractTokenFromFragment(fragment)
            ?: return Result.failure(IllegalArgumentException("Pairing fragment is missing a valid token"))
        if (!token.startsWith(TOKEN_PREFIX) || token.length <= TOKEN_PREFIX.length) {
            return Result.failure(IllegalArgumentException("Shelf token must start with shf_"))
        }
        if (token.any { it.code !in 0x21..0x7E }) {
            return Result.failure(IllegalArgumentException("Shelf token contains invalid characters"))
        }

        val authority = if (uri.port != -1) "$host:${uri.port}" else host
        val path = (uri.rawPath ?: "").trimEnd('/')
        val baseUrl = "$scheme://$authority$path"
        return Result.success(ParsedPairing(baseUrl = baseUrl, token = token))
    }

    private fun extractTokenFromFragment(rawFragment: String): String? {
        for (part in rawFragment.split('&')) {
            val eqIdx = part.indexOf('=')
            if (eqIdx <= 0) continue
            val key = part.substring(0, eqIdx).trim()
            if (key == "token") {
                val rawValue = part.substring(eqIdx + 1)
                return runCatching { URLDecoder.decode(rawValue, "UTF-8") }.getOrNull()
            }
        }
        return null
    }
}
