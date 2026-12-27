package dev.fairlycertain.shelf.data

import uniffi.shelf_mobile_ffi.MobileException
import uniffi.shelf_mobile_ffi.isLoopbackHost as ffiIsLoopbackHost
import uniffi.shelf_mobile_ffi.isLoopbackUrl as ffiIsLoopbackUrl
import uniffi.shelf_mobile_ffi.parsePairingInput as ffiParsePairingInput

data class ParsedPairing(
    val baseUrl: String,
    val token: String,
)

internal fun hasUnpairedSurrogate(text: String): Boolean {
    var i = 0
    while (i < text.length) {
        val ch = text[i]
        if (Character.isHighSurrogate(ch)) {
            if (i + 1 >= text.length || !Character.isLowSurrogate(text[i + 1])) {
                return true
            }
            i += 2
        } else if (Character.isLowSurrogate(ch)) {
            return true
        } else {
            i += 1
        }
    }
    return false
}

object PairingUriParser {
    fun isLoopbackHost(host: String): Boolean =
        !hasUnpairedSurrogate(host) && ffiIsLoopbackHost(host)

    fun isLoopbackUrl(rawUrl: String): Boolean =
        !hasUnpairedSurrogate(rawUrl) && ffiIsLoopbackUrl(rawUrl)

    fun parsePairingInput(raw: String, allowLoopbackHttp: Boolean): Result<ParsedPairing> {
        if (hasUnpairedSurrogate(raw)) {
            return Result.failure(IllegalArgumentException("Pairing URL contains invalid Unicode characters"))
        }
        val trimmed = raw.trim()
        if (trimmed.startsWith("shelf:", ignoreCase = true)) {
            return Result.failure(IllegalArgumentException("Unsupported URL scheme: shelf"))
        }
        return try {
            val parsed = ffiParsePairingInput(trimmed, allowLoopbackHttp)
            Result.success(ParsedPairing(baseUrl = parsed.baseUrl, token = parsed.token))
        } catch (e: MobileException.InvalidInput) {
            Result.failure(IllegalArgumentException(e.detail))
        } catch (e: MobileException.InsecureEndpoint) {
            Result.failure(IllegalArgumentException(e.detail))
        } catch (e: MobileException) {
            Result.failure(IllegalArgumentException(e.message ?: "Invalid pairing URL"))
        }
    }
}
