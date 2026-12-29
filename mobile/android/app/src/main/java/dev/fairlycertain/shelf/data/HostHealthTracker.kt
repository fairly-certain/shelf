package dev.fairlycertain.shelf.data

import dev.fairlycertain.shelf.ui.friendlyHostDisplay
import dev.fairlycertain.shelf.ui.friendlyNetworkError
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update
import uniffi.shelf_mobile_ffi.MobileException
import uniffi.shelf_mobile_ffi.redactTokens
import java.io.IOException
import java.text.SimpleDateFormat
import java.util.Date
import java.util.Locale
import java.util.TimeZone

enum class HostStatus {
    UNKNOWN,
    HEALTHY,
    DEGRADED,
    UNREACHABLE,
    UNAUTHORIZED,
}

data class HostHealthSnapshot(
    val baseUrl: String,
    val status: HostStatus = HostStatus.UNKNOWN,
    val lastSuccessMs: Long? = null,
    val lastFailureMs: Long? = null,
    val lastLatencyMs: Long? = null,
    val lastHttpStatus: Int? = null,
    val lastErrorCode: String? = null,
    val lastErrorSummary: String? = null,
    val lastErrorDetail: String? = null,
    val consecutiveFailures: Int = 0,
    val cooldownUntilMs: Long = 0L,
) {
    fun isInCooldown(nowMs: Long = System.currentTimeMillis()): Boolean =
        cooldownUntilMs > nowMs
}

enum class SyncConnectionPhase {
    IDLE,
    CONNECTING,
    CONNECTED,
    RECONNECTING,
    FORBIDDEN,
    REVOKED,
    NO_EVENTS_CAP,
}

data class SyncServiceStatus(
    val phase: SyncConnectionPhase = SyncConnectionPhase.IDLE,
    val activeBaseUrl: String? = null,
    val connectedSinceMs: Long? = null,
    val lastErrorSummary: String? = null,
    val lastHttpStatus: Int? = null,
    val lastErrorDetail: String? = null,
    val retryAtMs: Long? = null,
    val consecutiveFailures: Int = 0,
    val switchedFromHost: String? = null,
)

class HostHealthTracker(
    private val clockMs: () -> Long = System::currentTimeMillis,
) {
    private val _hostHealth = MutableStateFlow<Map<String, HostHealthSnapshot>>(emptyMap())
    val hostHealth: StateFlow<Map<String, HostHealthSnapshot>> = _hostHealth.asStateFlow()

    private val _syncStatus = MutableStateFlow(SyncServiceStatus())
    val syncStatus: StateFlow<SyncServiceStatus> = _syncStatus.asStateFlow()

    fun snapshotFor(baseUrl: String): HostHealthSnapshot? =
        _hostHealth.value[normalizeHostUrl(baseUrl)]

    fun recordSuccess(baseUrl: String, latencyMs: Long? = null) {
        val key = normalizeHostUrl(baseUrl)
        val now = clockMs()
        _hostHealth.update { current ->
            val existing = current[key]
            current + (
                key to HostHealthSnapshot(
                    baseUrl = baseUrl,
                    status = HostStatus.HEALTHY,
                    lastSuccessMs = now,
                    lastFailureMs = existing?.lastFailureMs,
                    lastLatencyMs = latencyMs ?: existing?.lastLatencyMs,
                    lastHttpStatus = 200,
                    lastErrorCode = null,
                    lastErrorSummary = null,
                    lastErrorDetail = null,
                    consecutiveFailures = 0,
                    cooldownUntilMs = 0L,
                )
            )
        }
    }

    fun recordFailure(baseUrl: String, error: Throwable?, hostLabel: String? = null) {
        if (error is CancellationException) return
        val key = normalizeHostUrl(baseUrl)
        val now = clockMs()
        val label = hostLabel?.takeIf { it.isNotBlank() } ?: run {
            val display = friendlyHostDisplay(baseUrl).displayName
            if (display == "Your computer") "your computer" else display
        }
        val httpStatus = extractHttpStatus(error)
        val errorCode = extractErrorCode(error)
        val status = when {
            httpStatus == 401 -> HostStatus.UNAUTHORIZED
            httpStatus == 429 -> HostStatus.DEGRADED
            httpStatus != null && httpStatus in 400..499 -> HostStatus.DEGRADED
            else -> HostStatus.UNREACHABLE
        }
        val summary = friendlyNetworkError(error, label)
        val detail = formatTechnicalDetail(error, httpStatus, errorCode)

        _hostHealth.update { current ->
            val existing = current[key]
            val failures = (existing?.consecutiveFailures ?: 0) + 1
            val cooldownMs = when (status) {
                HostStatus.UNAUTHORIZED -> UNAUTHORIZED_COOLDOWN_MS
                HostStatus.UNREACHABLE -> COOLDOWN_STEPS_MS[(failures - 1).coerceIn(0, COOLDOWN_STEPS_MS.lastIndex)]
                HostStatus.DEGRADED -> if (httpStatus == 429) COOLDOWN_STEPS_MS[0] else 0L
                HostStatus.UNKNOWN, HostStatus.HEALTHY -> 0L
            }
            current + (
                key to HostHealthSnapshot(
                    baseUrl = baseUrl,
                    status = status,
                    lastSuccessMs = existing?.lastSuccessMs,
                    lastFailureMs = now,
                    lastLatencyMs = existing?.lastLatencyMs,
                    lastHttpStatus = httpStatus,
                    lastErrorCode = errorCode,
                    lastErrorSummary = summary,
                    lastErrorDetail = detail,
                    consecutiveFailures = failures,
                    cooldownUntilMs = if (cooldownMs > 0L) now + cooldownMs else 0L,
                )
            )
        }
    }

    fun updateSyncStatus(transform: (SyncServiceStatus) -> SyncServiceStatus) {
        _syncStatus.update(transform)
    }

    fun clearHost(baseUrl: String) {
        val key = normalizeHostUrl(baseUrl)
        _hostHealth.update { it - key }
    }

    fun clearAll() {
        _hostHealth.value = emptyMap()
        _syncStatus.value = SyncServiceStatus()
    }

    /**
     * Orders paired hosts for a request:
     * 1. Hosts not in cooldown and not unauthorized (active host first).
     * 2. Hosts in cooldown (soonest expiry first) so requests still attempt recovery if all hosts failed.
     * 3. Unauthorized hosts last.
     */
    fun orderedHostsForRequest(
        config: ShelfConfig,
        requiredCapability: String? = null,
    ): List<ShelfHostEndpoint> {
        val all = config.allHosts()
        if (all.size <= 1) return all

        val capabilityFiltered = if (requiredCapability != null) {
            val capable = all.filter { it.hasCapability(requiredCapability) }
            capable.ifEmpty { all }
        } else {
            all
        }
        if (capabilityFiltered.size <= 1) return capabilityFiltered

        val now = clockMs()
        val snapshots = _hostHealth.value
        val ready = mutableListOf<ShelfHostEndpoint>()
        val cooling = mutableListOf<Pair<ShelfHostEndpoint, Long>>()
        val unauthorized = mutableListOf<ShelfHostEndpoint>()

        for (host in capabilityFiltered) {
            val snap = snapshots[normalizeHostUrl(host.baseUrl)]
            when {
                snap?.status == HostStatus.UNAUTHORIZED -> unauthorized.add(host)
                snap != null && snap.isInCooldown(now) -> cooling.add(host to snap.cooldownUntilMs)
                else -> ready.add(host)
            }
        }
        cooling.sortBy { it.second }
        return ready + cooling.map { it.first } + unauthorized
    }

    fun formatDiagnosticsReport(
        config: ShelfConfig,
        appVersion: String,
    ): String {
        val now = clockMs()
        val sync = _syncStatus.value
        val healthMap = _hostHealth.value
        return buildString {
            appendLine("Shelf Android Diagnostics")
            appendLine("Version: $appVersion")
            appendLine("Generated: ${formatUtcTimestamp(now)}")
            appendLine("Device: ${config.deviceName.ifBlank { "Unnamed" }}")
            appendLine("Background sync enabled: ${config.backgroundSyncEnabled}")
            appendLine("Sync state: ${sync.phase.name}")
            sync.activeBaseUrl?.let { appendLine("Sync host: ${friendlyHostDisplay(it).rawAddress}") }
            sync.lastHttpStatus?.let { appendLine("Sync last HTTP: $it") }
            sync.lastErrorDetail?.let { appendLine("Sync last error: ${redactTokens(it)}") }
            sync.switchedFromHost?.let { appendLine("Last failover from: $it") }
            appendLine()
            appendLine("Paired computers (${config.allHosts().size}):")
            config.allHosts().forEachIndexed { index, host ->
                val display = friendlyHostDisplay(host.baseUrl)
                val role = if (index == 0) "active" else "backup"
                val snap = healthMap[normalizeHostUrl(host.baseUrl)]
                appendLine("- ${display.displayName} (${display.rawAddress}) [$role]")
                appendLine("  status: ${snap?.status?.name ?: HostStatus.UNKNOWN.name}")
                snap?.lastLatencyMs?.let { appendLine("  latency: ${it}ms") }
                snap?.lastHttpStatus?.let { appendLine("  last_http: $it") }
                snap?.lastErrorCode?.let { appendLine("  last_code: ${redactTokens(it)}") }
                snap?.lastErrorDetail?.let { appendLine("  last_error: ${redactTokens(it)}") }
                snap?.lastSuccessMs?.let { appendLine("  last_ok: ${formatUtcTimestamp(it)}") }
                snap?.lastFailureMs?.let { appendLine("  last_fail: ${formatUtcTimestamp(it)}") }
                appendLine("  capabilities: ${host.capabilities.sorted().joinToString(", ").ifEmpty { "none" }}")
            }
        }.trimEnd()
    }

    companion object {
        private val COOLDOWN_STEPS_MS = longArrayOf(15_000L, 30_000L, 60_000L)
        private const val UNAUTHORIZED_COOLDOWN_MS = 120_000L

        fun normalizeHostUrl(raw: String): String =
            raw.trim().trimEnd('/').lowercase(Locale.ROOT)

        fun isFailoverEligible(error: Throwable?): Boolean = when (error) {
            null -> false
            is CancellationException -> false
            is IllegalArgumentException -> false
            is SecurityException -> false
            is ShelfApiException -> error.isRetryable || error.isUnauthorized
            is MobileException.ServerException -> true
            is MobileException.RateLimited -> true
            is MobileException.Unauthorized -> true
            is MobileException.Network -> true
            is IOException -> true
            else -> false
        }

        fun extractHttpStatus(error: Throwable?): Int? = when (error) {
            is ShelfApiException -> error.statusCode
            is MobileException.ServerException -> error.status.toInt()
            is MobileException.HttpException -> error.status.toInt()
            is MobileException.Unauthorized -> 401
            is MobileException.Forbidden -> 403
            is MobileException.NotFound -> 404
            is MobileException.RateLimited -> 429
            else -> (error?.cause as? ShelfApiException)?.statusCode
        }

        fun extractErrorCode(error: Throwable?): String? = when (error) {
            is ShelfApiException -> error.errorCode
            is MobileException.ServerException -> error.errorCode
            is MobileException.HttpException -> error.errorCode
            is MobileException.Unauthorized -> error.errorCode
            is MobileException.Forbidden -> error.errorCode
            is MobileException.NotFound -> error.errorCode
            is MobileException.RateLimited -> error.errorCode
            else -> null
        }

        fun formatTechnicalDetail(
            error: Throwable?,
            httpStatus: Int? = extractHttpStatus(error),
            errorCode: String? = extractErrorCode(error),
        ): String {
            val rawMessage = error?.message?.trim().orEmpty()
            val cleanedMessage = if (rawMessage.isNotEmpty()) redactTokens(rawMessage) else ""
            return when {
                httpStatus != null && !errorCode.isNullOrBlank() ->
                    "HTTP $httpStatus (${redactTokens(errorCode)})"
                httpStatus != null ->
                    "HTTP $httpStatus"
                error is MobileException.Network ->
                    "${error.kind.name}: ${redactTokens(error.detail)}"
                error?.cause is MobileException.Network -> {
                    val net = error.cause as MobileException.Network
                    "${net.kind.name}: ${redactTokens(net.detail)}"
                }
                cleanedMessage.isNotEmpty() ->
                    "${error?.javaClass?.simpleName ?: "Error"}: $cleanedMessage"
                error != null ->
                    error.javaClass.simpleName
                else ->
                    "Unknown error"
            }
        }

        private fun formatUtcTimestamp(epochMs: Long): String {
            val sdf = SimpleDateFormat("yyyy-MM-dd'T'HH:mm:ss'Z'", Locale.US)
            sdf.timeZone = TimeZone.getTimeZone("UTC")
            return sdf.format(Date(epochMs))
        }
    }
}
