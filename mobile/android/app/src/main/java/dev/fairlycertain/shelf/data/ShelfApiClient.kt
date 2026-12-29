package dev.fairlycertain.shelf.data

import dev.fairlycertain.shelf.BuildConfig
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Runnable
import kotlinx.coroutines.suspendCancellableCoroutine
import kotlin.coroutines.resume
import uniffi.shelf_mobile_ffi.MobileException
import uniffi.shelf_mobile_ffi.RequestCancelToken
import uniffi.shelf_mobile_ffi.ShelfInboxClient
import uniffi.shelf_mobile_ffi.SseEventCallback
import uniffi.shelf_mobile_ffi.BatchClipEntry as FfiBatchClipEntry
import uniffi.shelf_mobile_ffi.SseEvent as FfiSseEvent
import uniffi.shelf_mobile_ffi.sanitizeTitle as ffiSanitizeTitle
import java.io.IOException
import java.util.concurrent.atomic.AtomicBoolean

class ShelfApiException(
    val statusCode: Int,
    val errorCode: String?,
    override val message: String,
) : IOException(message) {
    val isUnauthorized: Boolean get() = statusCode == 401
    val isForbidden: Boolean get() = statusCode == 403
    val isRetryable: Boolean get() = statusCode == 408 || statusCode == 429 || statusCode >= 500
}

interface ShelfEventStream {
    fun cancel()
}

private object SharedFfiClients {
    @Volatile
    private var strictClient: ShelfInboxClient? = null

    @Volatile
    private var loopbackClient: ShelfInboxClient? = null

    @Synchronized
    fun get(allowLoopbackHttp: Boolean): ShelfInboxClient {
        val existing = if (allowLoopbackHttp) loopbackClient else strictClient
        if (existing != null) return existing
        val created = ShelfInboxClient(allowLoopbackHttp)
        if (allowLoopbackHttp) {
            loopbackClient = created
        } else {
            strictClient = created
        }
        return created
    }
}

class ShelfApiClient(
    private val allowLoopbackHttp: Boolean = BuildConfig.ALLOW_LOOPBACK_HTTP,
    private val healthTracker: HostHealthTracker? = null,
    private val onHostFailover: (suspend (fromBaseUrl: String, toHost: ShelfHostEndpoint) -> Unit)? = null,
) {
    private val ffiClient: ShelfInboxClient by lazy { SharedFfiClients.get(allowLoopbackHttp) }

    suspend fun getMe(baseUrl: String, token: String): Result<MeResponse> =
        executeTracked(baseUrl) {
            executeCancellable { cancelToken ->
                validateUnicode(baseUrl, token)
                ffiClient.getMe(baseUrl, token, cancelToken).toApp()
            }
        }

    suspend fun getNow(config: ShelfConfig): Result<NowResponse> =
        executeWithFailover(config, requiredCapability = "now:read") { host ->
            executeCancellable { cancelToken ->
                validateUnicode(host.baseUrl, host.token)
                ffiClient.getNow(host.baseUrl, host.token, cancelToken).toApp()
            }
        }

    suspend fun search(
        config: ShelfConfig,
        query: String,
        kind: String? = null,
        mode: String = "hybrid",
        limit: Int = 25,
        cursor: String? = null,
    ): Result<SearchResponse> = executeWithFailover(
        config = config,
        requiredCapability = "search:read",
        // Cursors are host-specific; only fail over on first page.
        allowFailover = cursor == null,
    ) { host ->
        executeCancellable { cancelToken ->
            validateUnicode(host.baseUrl, host.token, query, kind, mode, cursor)
            ffiClient.search(
                baseUrl = host.baseUrl,
                token = host.token,
                query = query,
                kind = kind,
                mode = mode,
                limit = limit,
                cursor = cursor,
                cancelToken = cancelToken,
            ).toApp()
        }
    }

    suspend fun getItem(config: ShelfConfig, itemId: String): Result<InboxItem> =
        executeWithFailover(config) { host ->
            executeCancellable { cancelToken ->
                validateUnicode(host.baseUrl, host.token, itemId)
                ffiClient.getItem(host.baseUrl, host.token, itemId, cancelToken).toApp()
            }
        }

    suspend fun getThumbBytes(config: ShelfConfig, itemId: String): Result<ByteArray> =
        executeWithFailover(config) { host ->
            executeCancellable { cancelToken ->
                validateUnicode(host.baseUrl, host.token, itemId)
                ffiClient.getThumbBytes(host.baseUrl, host.token, itemId, cancelToken)
            }
        }

    suspend fun getRawBytes(config: ShelfConfig, itemId: String): Result<Pair<String, ByteArray>> =
        executeWithFailover(config) { host ->
            executeCancellable { cancelToken ->
                validateUnicode(host.baseUrl, host.token, itemId)
                val raw = ffiClient.getRawBytes(host.baseUrl, host.token, itemId, cancelToken)
                raw.mime to raw.bytes
            }
        }

    suspend fun postTextClip(
        config: ShelfConfig,
        text: String,
        title: String? = null,
        url: String? = null,
        save: Boolean = false,
        idempotencyKey: String,
    ): Result<PostClipResponse> = executeWithFailover(config, requiredCapability = "clip:write") { host ->
        executeCancellable { cancelToken ->
            validateUnicode(host.baseUrl, host.token, text, title, url, idempotencyKey)
            ffiClient.postTextClip(
                baseUrl = host.baseUrl,
                token = host.token,
                text = text,
                title = title,
                urlField = url,
                save = save,
                idempotencyKey = idempotencyKey,
                cancelToken = cancelToken,
            ).toApp()
        }
    }

    suspend fun postImageClip(
        config: ShelfConfig,
        bytes: ByteArray,
        mime: String,
        filename: String,
        title: String? = null,
        url: String? = null,
        idempotencyKey: String,
    ): Result<PostClipResponse> = executeWithFailover(config, requiredCapability = "clip:write") { host ->
        executeCancellable { cancelToken ->
            validateUnicode(host.baseUrl, host.token, mime, filename, title, url, idempotencyKey)
            ffiClient.postImageClip(
                baseUrl = host.baseUrl,
                token = host.token,
                bytes = bytes,
                mime = mime,
                filename = filename,
                title = title,
                urlField = url,
                idempotencyKey = idempotencyKey,
                cancelToken = cancelToken,
            ).toApp()
        }
    }

    suspend fun postBatchClips(
        config: ShelfConfig,
        items: List<BatchClipEntry>,
        idempotencyKey: String,
    ): Result<List<String>> = executeWithFailover(config, requiredCapability = "clip:write") { host ->
        executeCancellable { cancelToken ->
            validateUnicode(host.baseUrl, host.token, idempotencyKey)
            val ffiItems = items.map { entry ->
                when (entry) {
                    is BatchClipEntry.Text -> {
                        validateUnicode(entry.text, entry.title, entry.url)
                        FfiBatchClipEntry.Text(
                            text = entry.text,
                            title = entry.title,
                            url = entry.url,
                            save = entry.save,
                        )
                    }
                    is BatchClipEntry.Image -> {
                        validateUnicode(entry.mime, entry.title, entry.url)
                        FfiBatchClipEntry.Image(
                            bytes = entry.bytes,
                            mime = entry.mime,
                            title = entry.title,
                            url = entry.url,
                            save = entry.save,
                        )
                    }
                }
            }
            ffiClient.postBatchClips(
                baseUrl = host.baseUrl,
                token = host.token,
                items = ffiItems,
                idempotencyKey = idempotencyKey,
                cancelToken = cancelToken,
            )
        }
    }

    suspend fun postTrigger(
        config: ShelfConfig,
        action: String,
        itemId: String? = null,
        detail: String? = null,
        requireListener: Boolean = false,
        requestId: String? = null,
    ): Result<TriggerResponse> = executeWithFailover(config, requiredCapability = "trigger") { host ->
        executeCancellable { cancelToken ->
            validateUnicode(host.baseUrl, host.token, action, itemId, detail, requestId)
            ffiClient.postTrigger(
                baseUrl = host.baseUrl,
                token = host.token,
                action = action,
                itemId = itemId,
                detail = detail,
                requireListener = requireListener,
                requestId = requestId,
                cancelToken = cancelToken,
            ).toApp()
        }
    }

    suspend fun postHandoff(
        config: ShelfConfig,
        itemId: String,
        toDevice: String,
        ttlSecs: Int = 300,
    ): Result<HandoffOffer> = executeWithFailover(config, requiredCapability = "handoff:offer") { host ->
        executeCancellable { cancelToken ->
            validateUnicode(host.baseUrl, host.token, itemId, toDevice)
            ffiClient.postHandoff(
                baseUrl = host.baseUrl,
                token = host.token,
                itemId = itemId,
                toDevice = toDevice,
                ttlSecs = ttlSecs,
                cancelToken = cancelToken,
            ).toApp()
        }
    }

    fun openEventsStream(
        config: ShelfConfig,
        lastEventId: Long?,
        onEvent: (SseEvent) -> Unit,
        onRevoked: () -> Unit,
        onFailure: (Throwable?) -> Unit,
        onForbidden: (() -> Unit)? = null,
    ): ShelfEventStream {
        validateUnicode(config.baseUrl, config.token)
        val closed = AtomicBoolean(false)
        val callback = object : SseEventCallback {
            override fun onOpen() = Unit

            override fun onEvent(event: FfiSseEvent) {
                if (closed.get()) return
                onEvent(event.toApp())
            }

            override fun onRevoked() {
                if (closed.compareAndSet(false, true)) {
                    onRevoked()
                }
            }

            override fun onForbidden() {
                if (closed.compareAndSet(false, true)) {
                    onForbidden?.invoke() ?: onFailure(
                        ShelfApiException(403, "forbidden", "Missing events:subscribe capability"),
                    )
                }
            }

            override fun onFailure(error: MobileException) {
                if (closed.compareAndSet(false, true)) {
                    onFailure(mapMobileException(error))
                }
            }
        }
        val handle = try {
            ffiClient.openEventsStream(
                baseUrl = config.baseUrl,
                token = config.token,
                lastEventId = lastEventId,
                callback = callback,
            )
        } catch (e: MobileException) {
            throw mapMobileException(e)
        }
        return object : ShelfEventStream {
            override fun cancel() {
                closed.set(true)
                runCatching { handle.cancel() }
                runCatching { handle.close() }
            }
        }
    }

    private suspend fun <T> executeTracked(
        baseUrl: String,
        block: suspend () -> Result<T>,
    ): Result<T> {
        val startMs = System.currentTimeMillis()
        val result = block()
        val elapsedMs = (System.currentTimeMillis() - startMs).coerceAtLeast(0L)
        result.fold(
            onSuccess = { healthTracker?.recordSuccess(baseUrl, elapsedMs) },
            onFailure = { err -> healthTracker?.recordFailure(baseUrl, err) },
        )
        return result
    }

    private suspend fun <T> executeWithFailover(
        config: ShelfConfig,
        requiredCapability: String? = null,
        allowFailover: Boolean = true,
        block: suspend (ShelfHostEndpoint) -> Result<T>,
    ): Result<T> {
        val candidates = if (allowFailover) {
            healthTracker?.orderedHostsForRequest(config, requiredCapability)
                ?: config.allHosts()
        } else {
            listOf(config.activeHost())
        }
        val activeKey = HostHealthTracker.normalizeHostUrl(config.baseUrl)
        var primaryFailure: Throwable? = null
        var lastFailure: Throwable? = null

        for ((index, host) in candidates.withIndex()) {
            val startMs = System.currentTimeMillis()
            val result = block(host)
            val elapsedMs = (System.currentTimeMillis() - startMs).coerceAtLeast(0L)
            if (result.isSuccess) {
                healthTracker?.recordSuccess(host.baseUrl, elapsedMs)
                if (HostHealthTracker.normalizeHostUrl(host.baseUrl) != activeKey) {
                    runCatching { onHostFailover?.invoke(config.baseUrl, host) }
                }
                return result
            }
            val err = result.exceptionOrNull()
            if (err is CancellationException) throw err
            healthTracker?.recordFailure(host.baseUrl, err)
            if (HostHealthTracker.normalizeHostUrl(host.baseUrl) == activeKey && primaryFailure == null) {
                primaryFailure = err
            }
            lastFailure = err
            val hasMore = index + 1 < candidates.size
            if (!hasMore || !HostHealthTracker.isFailoverEligible(err)) {
                return result
            }
        }

        return Result.failure(
            primaryFailure ?: lastFailure ?: IOException("No paired Shelf computers are reachable"),
        )
    }

    private suspend fun <T> executeCancellable(block: (RequestCancelToken) -> T): Result<T> =
        suspendCancellableCoroutine { cont ->
            val cancelToken = RequestCancelToken()
            val tokenLock = Any()
            var closed = false
            val closeTokenOnce = {
                synchronized(tokenLock) {
                    if (!closed) {
                        closed = true
                        runCatching { cancelToken.close() }
                    }
                }
            }
            cont.invokeOnCancellation {
                synchronized(tokenLock) {
                    if (!closed) {
                        cancelToken.cancel()
                    }
                }
            }
            Dispatchers.IO.dispatch(
                cont.context,
                Runnable {
                    try {
                        if (!cont.isActive) {
                            synchronized(tokenLock) {
                                if (!closed) {
                                    cancelToken.cancel()
                                }
                            }
                            return@Runnable
                        }
                        val value = block(cancelToken)
                        if (cont.isActive) {
                            cont.resume(Result.success(value))
                        }
                    } catch (e: MobileException.Cancelled) {
                        if (cont.isActive) {
                            cont.cancel(CancellationException(e.message ?: "Request cancelled", e))
                        }
                    } catch (e: CancellationException) {
                        if (cont.isActive) {
                            cont.cancel(e)
                        }
                    } catch (e: MobileException) {
                        if (cont.isActive) {
                            cont.resume(Result.failure(mapMobileException(e)))
                        }
                    } catch (t: Throwable) {
                        if (cont.isActive) {
                            cont.resume(Result.failure(t))
                        }
                    } finally {
                        closeTokenOnce()
                    }
                },
            )
        }

    private fun validateUnicode(vararg values: String?) {
        for (value in values) {
            if (value != null && hasUnpairedSurrogate(value)) {
                throw IllegalArgumentException("Input contains invalid Unicode characters")
            }
        }
    }

    companion object {
        internal fun sanitizeTitle(raw: String?): String? =
            raw?.takeUnless(::hasUnpairedSurrogate)?.let { ffiSanitizeTitle(it) }

        internal fun mapMobileException(error: MobileException): Throwable = when (error) {
            is MobileException.InvalidInput -> IllegalArgumentException(error.detail)
            is MobileException.InsecureEndpoint -> SecurityException(error.detail)
            is MobileException.Unauthorized -> ShelfApiException(401, error.errorCode, error.detail)
            is MobileException.Forbidden -> ShelfApiException(403, error.errorCode, error.detail)
            is MobileException.NotFound -> ShelfApiException(404, error.errorCode, error.detail)
            is MobileException.RateLimited -> ShelfApiException(429, error.errorCode, error.detail)
            is MobileException.ServerException -> ShelfApiException(error.status.toInt(), error.errorCode, error.detail)
            is MobileException.HttpException -> ShelfApiException(error.status.toInt(), error.errorCode, error.detail)
            is MobileException.Network -> IOException(error.detail, error)
            is MobileException.ResponseTooLarge -> IOException(error.detail, error)
            is MobileException.Parse -> IOException(error.detail, error)
            is MobileException.Cancelled -> CancellationException(error.message ?: "Request cancelled")
        }
    }
}
