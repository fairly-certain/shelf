package dev.fairlycertain.shelf.data

import dev.fairlycertain.shelf.BuildConfig
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.suspendCancellableCoroutine
import kotlinx.coroutines.withContext
import okhttp3.Call
import okhttp3.Callback
import okhttp3.HttpUrl.Companion.toHttpUrlOrNull
import okhttp3.MediaType.Companion.toMediaType
import okhttp3.MultipartBody
import okhttp3.OkHttpClient
import okhttp3.Request
import okhttp3.RequestBody.Companion.toRequestBody
import okhttp3.Response
import okhttp3.ResponseBody
import okhttp3.sse.EventSource
import okhttp3.sse.EventSourceListener
import okhttp3.sse.EventSources
import okio.Buffer
import okio.ForwardingSource
import okio.buffer
import org.json.JSONArray
import org.json.JSONObject
import java.io.IOException
import java.util.Base64
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicLong
import java.util.concurrent.atomic.AtomicReference
import kotlin.coroutines.resumeWithException

class ShelfApiException(
    val statusCode: Int,
    val errorCode: String?,
    override val message: String,
) : IOException(message) {
    val isUnauthorized: Boolean get() = statusCode == 401
    val isForbidden: Boolean get() = statusCode == 403
    val isRetryable: Boolean get() = statusCode == 408 || statusCode == 429 || statusCode >= 500
}

class ShelfApiClient(
    private val allowLoopbackHttp: Boolean = BuildConfig.ALLOW_LOOPBACK_HTTP,
) {
    private val httpClient: OkHttpClient = OkHttpClient.Builder()
        .connectTimeout(10, TimeUnit.SECONDS)
        .readTimeout(20, TimeUnit.SECONDS)
        .writeTimeout(30, TimeUnit.SECONDS)
        .followRedirects(false)
        .followSslRedirects(false)
        .build()

    private val watchdogExecutor = Executors.newSingleThreadScheduledExecutor { runnable ->
        Thread(runnable, "shelf-sse-watchdog").apply { isDaemon = true }
    }

    suspend fun getMe(baseUrl: String, token: String): Result<MeResponse> =
        withContext(Dispatchers.IO) {
            runCatching {
                val url = validatedBaseUrl(baseUrl).newBuilder().addPathSegment("me").build()
                val req = Request.Builder()
                    .url(url)
                    .header("Authorization", "Bearer $token")
                    .get()
                    .build()
                executeJson(req) { ShelfJsonParser.parseMeResponse(it) }
            }
        }

    suspend fun getNow(config: ShelfConfig): Result<NowResponse> =
        withContext(Dispatchers.IO) {
            runCatching {
                val url = validatedBaseUrl(config.baseUrl).newBuilder().addPathSegment("now").build()
                val req = authorizedBuilder(url.toString(), config.token).get().build()
                executeJson(req) { ShelfJsonParser.parseNowResponse(it) }
            }
        }

    suspend fun search(
        config: ShelfConfig,
        query: String,
        kind: String? = null,
        mode: String = "hybrid",
        limit: Int = 25,
        cursor: String? = null,
    ): Result<SearchResponse> = withContext(Dispatchers.IO) {
        runCatching {
            val urlBuilder = validatedBaseUrl(config.baseUrl).newBuilder()
                .addPathSegment("search")
                .addQueryParameter("q", query)
                .addQueryParameter("mode", mode)
                .addQueryParameter("limit", limit.toString())
            if (!kind.isNullOrBlank()) urlBuilder.addQueryParameter("kind", kind)
            if (!cursor.isNullOrBlank()) urlBuilder.addQueryParameter("cursor", cursor)
            val req = authorizedBuilder(urlBuilder.build().toString(), config.token).get().build()
            executeJson(req) { ShelfJsonParser.parseSearchResponse(it) }
        }
    }

    suspend fun getItem(config: ShelfConfig, itemId: String): Result<InboxItem> =
        withContext(Dispatchers.IO) {
            runCatching {
                val url = validatedBaseUrl(config.baseUrl).newBuilder()
                    .addPathSegment("item")
                    .addPathSegment(itemId)
                    .build()
                val req = authorizedBuilder(url.toString(), config.token).get().build()
                executeJson(req) { ShelfJsonParser.parseInboxItem(it) }
            }
        }

    suspend fun getThumbBytes(config: ShelfConfig, itemId: String): Result<ByteArray> =
        withContext(Dispatchers.IO) {
            runCatching {
                val url = validatedBaseUrl(config.baseUrl).newBuilder()
                    .addPathSegment("item")
                    .addPathSegment(itemId)
                    .addPathSegment("thumb")
                    .build()
                val req = authorizedBuilder(url.toString(), config.token).get().build()
                httpClient.newCall(req).awaitResponse().use { resp ->
                    ensureSuccess(resp)
                    val body = resp.body ?: throw IOException("Empty thumbnail response")
                    readBoundedBytes(body, MAX_THUMB_BYTES)
                }
            }
        }

    suspend fun getRawBytes(config: ShelfConfig, itemId: String): Result<Pair<String, ByteArray>> =
        withContext(Dispatchers.IO) {
            runCatching {
                val url = validatedBaseUrl(config.baseUrl).newBuilder()
                    .addPathSegment("item")
                    .addPathSegment(itemId)
                    .addPathSegment("raw")
                    .build()
                val req = authorizedBuilder(url.toString(), config.token).get().build()
                httpClient.newCall(req).awaitResponse().use { resp ->
                    ensureSuccess(resp)
                    val mime = resp.header("Content-Type")
                        ?.substringBefore(';')
                        ?.trim()
                        ?.ifEmpty { null }
                        ?: "application/octet-stream"
                    val body = resp.body ?: throw IOException("Empty raw clip response")
                    val bytes = readBoundedBytes(body, MAX_RAW_BYTES)
                    mime to bytes
                }
            }
        }

    suspend fun postTextClip(
        config: ShelfConfig,
        text: String,
        title: String? = null,
        url: String? = null,
        save: Boolean = false,
        idempotencyKey: String,
    ): Result<PostClipResponse> = withContext(Dispatchers.IO) {
        runCatching {
            val endpoint = validatedBaseUrl(config.baseUrl).newBuilder()
                .addPathSegment("clip")
                .build()
            val payload = JSONObject()
                .put("text", text)
                .put("idempotency_key", idempotencyKey)
            sanitizeTitle(title)?.let { payload.put("title", it) }
            url?.trim()?.takeIf { it.isNotEmpty() }?.let { payload.put("url", it) }
            if (save) payload.put("save", true)
            val req = authorizedBuilder(endpoint.toString(), config.token)
                .header("X-Shelf-Idempotency-Key", idempotencyKey)
                .post(payload.toString().toRequestBody(JSON_MEDIA_TYPE))
                .build()
            executeJson(req) { ShelfJsonParser.parsePostClipResponse(it) }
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
    ): Result<PostClipResponse> = withContext(Dispatchers.IO) {
        runCatching {
            val endpoint = validatedBaseUrl(config.baseUrl).newBuilder()
                .addPathSegment("clip")
                .build()
            val cleanTitle = sanitizeTitle(title)
            // Server multipart parser reads the binary part under field name "media".
            val multipart = MultipartBody.Builder()
                .setType(MultipartBody.FORM)
                .addFormDataPart("media", filename, bytes.toRequestBody(mime.toMediaType()))
                .addFormDataPart("idempotency_key", idempotencyKey)
                .apply {
                    if (cleanTitle != null) addFormDataPart("title", cleanTitle)
                    if (!url.isNullOrBlank()) addFormDataPart("url", url.trim())
                }
                .build()
            val req = authorizedBuilder(endpoint.toString(), config.token)
                .header("X-Shelf-Idempotency-Key", idempotencyKey)
                .post(multipart)
                .build()
            executeJson(req) { ShelfJsonParser.parsePostClipResponse(it) }
        }
    }

    suspend fun postBatchClips(
        config: ShelfConfig,
        items: List<BatchClipEntry>,
        idempotencyKey: String,
    ): Result<List<String>> = withContext(Dispatchers.IO) {
        runCatching {
            val endpoint = validatedBaseUrl(config.baseUrl).newBuilder()
                .addPathSegment("clip")
                .build()
            val jsonItems = JSONArray()
            for (entry in items) {
                val obj = JSONObject()
                when (entry) {
                    is BatchClipEntry.Text -> {
                        obj.put("text", entry.text)
                    }
                    is BatchClipEntry.Image -> {
                        obj.put("base64", Base64.getEncoder().encodeToString(entry.bytes))
                        obj.put("mime", entry.mime)
                    }
                }
                sanitizeTitle(entry.title)?.let { obj.put("title", it) }
                entry.url?.trim()?.takeIf { it.isNotEmpty() }?.let { obj.put("url", it) }
                if (entry.save) obj.put("save", true)
                jsonItems.put(obj)
            }
            val payload = JSONObject().put("items", jsonItems).toString()
            val req = authorizedBuilder(endpoint.toString(), config.token)
                .header("X-Shelf-Idempotency-Key", idempotencyKey)
                .post(payload.toRequestBody(JSON_MEDIA_TYPE))
                .build()
            executeJson(req) { ShelfJsonParser.parseBatchClipResponse(it) }
        }
    }

    suspend fun postTrigger(
        config: ShelfConfig,
        action: String,
        itemId: String? = null,
        detail: String? = null,
        requireListener: Boolean = false,
    ): Result<TriggerResponse> = withContext(Dispatchers.IO) {
        runCatching {
            val endpoint = validatedBaseUrl(config.baseUrl).newBuilder()
                .addPathSegment("trigger")
                .build()
            val body = JSONObject().put("action", action)
            if (!itemId.isNullOrBlank()) body.put("item_id", itemId)
            if (!detail.isNullOrBlank()) body.put("detail", detail)
            if (requireListener) body.put("require_listener", true)
            val req = authorizedBuilder(endpoint.toString(), config.token)
                .post(body.toString().toRequestBody(JSON_MEDIA_TYPE))
                .build()
            executeJson(req) { ShelfJsonParser.parseTriggerResponse(it) }
        }
    }

    suspend fun postHandoff(
        config: ShelfConfig,
        itemId: String,
        toDevice: String,
        ttlSecs: Int = 300,
    ): Result<HandoffOffer> = withContext(Dispatchers.IO) {
        runCatching {
            val endpoint = validatedBaseUrl(config.baseUrl).newBuilder()
                .addPathSegment("handoff")
                .build()
            val body = JSONObject()
                .put("item_id", itemId)
                .put("to_device", toDevice)
                .put("ttl_secs", ttlSecs)
            val req = authorizedBuilder(endpoint.toString(), config.token)
                .post(body.toString().toRequestBody(JSON_MEDIA_TYPE))
                .build()
            executeJson(req) { ShelfJsonParser.parseHandoffOffer(it) }
        }
    }

    fun openEventsStream(
        config: ShelfConfig,
        lastEventId: Long?,
        onEvent: (SseEvent) -> Unit,
        onRevoked: () -> Unit,
        onFailure: (Throwable?) -> Unit,
        onForbidden: (() -> Unit)? = null,
    ): EventSource {
        val url = validatedBaseUrl(config.baseUrl).newBuilder()
            .addPathSegment("events")
            .build()
        val lastActivityMs = AtomicLong(System.currentTimeMillis())
        val closed = AtomicBoolean(false)

        val streamClient = httpClient.newBuilder()
            .readTimeout(0, TimeUnit.MILLISECONDS)
            .pingInterval(SSE_HEARTBEAT_SECS, TimeUnit.SECONDS)
            .addNetworkInterceptor { chain ->
                val response = chain.proceed(chain.request())
                val body = response.body ?: return@addNetworkInterceptor response
                val touchedSource = object : ForwardingSource(body.source()) {
                    override fun read(sink: Buffer, byteCount: Long): Long {
                        val read = super.read(sink, byteCount)
                        if (read > 0L) {
                            lastActivityMs.set(System.currentTimeMillis())
                        }
                        return read
                    }
                }
                val wrapped = object : ResponseBody() {
                    override fun contentType() = body.contentType()
                    override fun contentLength() = body.contentLength()
                    override fun source() = touchedSource.buffer()
                }
                response.newBuilder().body(wrapped).build()
            }
            .build()

        val reqBuilder = Request.Builder()
            .url(url)
            .header("Authorization", "Bearer ${config.token}")
            .header("Accept", "text/event-stream")
            .get()
        if (lastEventId != null && lastEventId > 0L) {
            reqBuilder.header("Last-Event-ID", lastEventId.toString())
        }

        val delegateRef = AtomicReference<EventSource?>(null)
        val watchdogFuture = watchdogExecutor.scheduleWithFixedDelay(
            {
                if (closed.get()) return@scheduleWithFixedDelay
                val idleMs = System.currentTimeMillis() - lastActivityMs.get()
                if (idleMs > SSE_WATCHDOG_TIMEOUT_MS) {
                    if (closed.compareAndSet(false, true)) {
                        runCatching { delegateRef.get()?.cancel() }
                        onFailure(IOException("SSE stream stalled for ${idleMs}ms"))
                    }
                }
            },
            SSE_WATCHDOG_CHECK_SECS,
            SSE_WATCHDOG_CHECK_SECS,
            TimeUnit.SECONDS,
        )

        val delegate = EventSources.createFactory(streamClient).newEventSource(
            reqBuilder.build(),
            object : EventSourceListener() {
                override fun onOpen(eventSource: EventSource, response: Response) {
                    lastActivityMs.set(System.currentTimeMillis())
                }

                override fun onEvent(
                    eventSource: EventSource,
                    id: String?,
                    type: String?,
                    data: String,
                ) {
                    lastActivityMs.set(System.currentTimeMillis())
                    val parsed = runCatching { ShelfJsonParser.parseSseEvent(type, id, data) }.getOrNull()
                    if (parsed != null) {
                        onEvent(parsed)
                    }
                }

                override fun onClosed(eventSource: EventSource) {
                    watchdogFuture.cancel(false)
                    if (closed.compareAndSet(false, true)) {
                        onFailure(IOException("SSE stream closed by server"))
                    }
                }

                override fun onFailure(eventSource: EventSource, t: Throwable?, response: Response?) {
                    watchdogFuture.cancel(false)
                    if (!closed.compareAndSet(false, true)) {
                        return
                    }
                    val status = response?.code
                    when (status) {
                        401 -> onRevoked()
                        403 -> onForbidden?.invoke() ?: onFailure(
                            ShelfApiException(403, "forbidden", "Missing events:subscribe capability"),
                        )
                        else -> onFailure(t ?: status?.let { ShelfApiException(it, null, "SSE HTTP $it") })
                    }
                }
            },
        )
        delegateRef.set(delegate)
        return object : EventSource {
            override fun request(): Request = delegate.request()
            override fun cancel() {
                closed.set(true)
                watchdogFuture.cancel(false)
                delegate.cancel()
            }
        }
    }

    private fun validatedBaseUrl(raw: String) = run {
        val trimmed = raw.trim().trimEnd('/')
        val httpUrl = trimmed.toHttpUrlOrNull()
            ?: throw IllegalArgumentException("Invalid Shelf base URL: $raw")
        val scheme = httpUrl.scheme.lowercase()
        val allowed = scheme == "https" ||
            (scheme == "http" && allowLoopbackHttp && PairingUriParser.isLoopbackHost(httpUrl.host))
        if (!allowed) {
            throw SecurityException("Refusing non-HTTPS Shelf endpoint: $scheme://${httpUrl.host}")
        }
        httpUrl
    }

    private fun authorizedBuilder(url: String, token: String): Request.Builder =
        Request.Builder()
            .url(url)
            .header("Authorization", "Bearer $token")

    private suspend fun <T> executeJson(request: Request, parser: (String) -> T): T =
        httpClient.newCall(request).awaitResponse().use { resp ->
            ensureSuccess(resp)
            val body = resp.body ?: throw IOException("Empty response body")
            val bytes = readBoundedBytes(body, MAX_JSON_BYTES)
            parser(bytes.toString(Charsets.UTF_8))
        }

    private suspend fun Call.awaitResponse(): Response =
        suspendCancellableCoroutine { cont ->
            cont.invokeOnCancellation { cancel() }
            enqueue(object : Callback {
                override fun onFailure(call: Call, e: IOException) {
                    if (cont.isCancelled) return
                    cont.resumeWithException(e)
                }

                override fun onResponse(call: Call, response: Response) {
                    if (cont.isCancelled) {
                        response.close()
                        return
                    }
                    cont.resume(response) { _, res, _ ->
                        res.close()
                    }
                }
            })
        }

    private fun readBoundedBytes(body: ResponseBody, maxBytes: Long): ByteArray {
        val declared = body.contentLength()
        if (declared > maxBytes) {
            throw IOException("Response exceeded $maxBytes bytes")
        }
        val source = body.source()
        val buffer = Buffer()
        var total = 0L
        while (true) {
            val toRead = (maxBytes + 1L) - total
            val read = source.read(buffer, toRead)
            if (read == -1L) break
            total += read
            if (total > maxBytes) {
                throw IOException("Response exceeded $maxBytes bytes")
            }
        }
        return buffer.readByteArray()
    }

    private fun ensureSuccess(resp: Response) {
        if (resp.isSuccessful) return
        val raw = runCatching {
            val body = resp.body ?: return@runCatching ""
            readBoundedBytes(body, MAX_ERROR_BYTES).toString(Charsets.UTF_8)
        }.getOrNull().orEmpty()
        val (errCode, errMsg) = runCatching {
            val obj = JSONObject(raw)
            val code = if (obj.has("error") && !obj.isNull("error")) obj.getString("error") else null
            val msg = if (obj.has("message") && !obj.isNull("message")) obj.getString("message") else null
            code to msg
        }.getOrDefault(null to null)
        throw ShelfApiException(
            statusCode = resp.code,
            errorCode = errCode,
            message = errMsg ?: errCode ?: "HTTP ${resp.code}",
        )
    }

    companion object {
        private val JSON_MEDIA_TYPE = "application/json; charset=utf-8".toMediaType()
        private const val SSE_HEARTBEAT_SECS = 25L
        private const val SSE_WATCHDOG_CHECK_SECS = 15L
        private const val SSE_WATCHDOG_TIMEOUT_MS = 60_000L
        private const val MAX_JSON_BYTES = 4L * 1024L * 1024L
        private const val MAX_THUMB_BYTES = 2L * 1024L * 1024L
        private const val MAX_RAW_BYTES = 16L * 1024L * 1024L
        private const val MAX_ERROR_BYTES = 64L * 1024L
        private const val MAX_TITLE_CHARS = 200

        internal fun sanitizeTitle(raw: String?): String? {
            if (raw == null) return null
            val cleaned = buildString(raw.length) {
                for (ch in raw) {
                    if (ch.code >= 0x20 && ch.code != 0x7F) {
                        append(ch)
                    }
                }
            }.trim()
            if (cleaned.isEmpty()) return null
            return cleaned.take(MAX_TITLE_CHARS)
        }
    }
}
