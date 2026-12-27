package dev.fairlycertain.shelf.ui

import dev.fairlycertain.shelf.data.ParsedPairing
import dev.fairlycertain.shelf.data.hasUnpairedSurrogate
import uniffi.shelf_mobile_ffi.MobileException
import uniffi.shelf_mobile_ffi.parsePairingInput as ffiParsePairingInput

object PairingDeepLink {
    fun resolvePairingInput(raw: String, allowLoopbackHttp: Boolean): Result<ParsedPairing> {
        if (hasUnpairedSurrogate(raw)) {
            return Result.failure(IllegalArgumentException("Pairing URL contains invalid Unicode characters"))
        }
        return try {
            val parsed = ffiParsePairingInput(raw, allowLoopbackHttp)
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
