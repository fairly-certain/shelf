package dev.fairlycertain.shelf.data

import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.test.runTest
import kotlinx.coroutines.withTimeoutOrNull
import org.json.JSONObject
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import java.io.BufferedReader
import java.io.IOException
import java.io.InputStreamReader
import java.net.InetAddress
import java.net.ServerSocket
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicReference
import kotlin.concurrent.thread

class ShelfApiClientTest {

    private fun testConfig(port: Int) = ShelfConfig(
        baseUrl = "http://127.0.0.1:$port",
        token = "shf_test_token",
        deviceName = "TestPhone",
    )

    @Test
    fun cleanSseEofTriggersOnFailure() {
        ServerSocket(0, 1, InetAddress.getByName("127.0.0.1")).use { server ->
            val serverThread = thread(isDaemon = true) {
                server.accept().use { socket ->
                    val reader = BufferedReader(InputStreamReader(socket.getInputStream(), Charsets.UTF_8))
                    drainHeaders(reader)
                    val response = buildString {
                        append("HTTP/1.1 200 OK\r\n")
                        append("Content-Type: text/event-stream\r\n")
                        append("Connection: close\r\n")
                        append("\r\n")
                        append(": keepalive\n\n")
                    }
                    socket.getOutputStream().write(response.toByteArray(Charsets.UTF_8))
                    socket.getOutputStream().flush()
                }
            }

            val client = ShelfApiClient(allowLoopbackHttp = true)
            val failureLatch = CountDownLatch(1)
            val failureRef = AtomicReference<Throwable?>()
            val revoked = AtomicBoolean(false)

            val source = client.openEventsStream(
                config = testConfig(server.localPort),
                lastEventId = null,
                onEvent = {},
                onRevoked = { revoked.set(true) },
                onFailure = { err ->
                    failureRef.set(err)
                    failureLatch.countDown()
                },
            )
            try {
                assertTrue("Expected clean SSE EOF to invoke onFailure", failureLatch.await(5, TimeUnit.SECONDS))
                assertTrue(failureRef.get() is IOException)
                assertFalse(revoked.get())
            } finally {
                source.cancel()
                serverThread.join(2_000)
            }
        }
    }

    @Test
    fun intentionalSseCancelDoesNotTriggerOnFailure() {
        val connectedLatch = CountDownLatch(1)
        val releaseServer = CountDownLatch(1)
        ServerSocket(0, 1, InetAddress.getByName("127.0.0.1")).use { server ->
            val serverThread = thread(isDaemon = true) {
                runCatching {
                    server.accept().use { socket ->
                        val reader = BufferedReader(InputStreamReader(socket.getInputStream(), Charsets.UTF_8))
                        drainHeaders(reader)
                        val response = buildString {
                            append("HTTP/1.1 200 OK\r\n")
                            append("Content-Type: text/event-stream\r\n")
                            append("Cache-Control: no-cache\r\n")
                            append("\r\n")
                            append(": open\n\n")
                        }
                        socket.getOutputStream().write(response.toByteArray(Charsets.UTF_8))
                        socket.getOutputStream().flush()
                        connectedLatch.countDown()
                        releaseServer.await(5, TimeUnit.SECONDS)
                    }
                }
            }

            val client = ShelfApiClient(allowLoopbackHttp = true)
            val failed = AtomicBoolean(false)
            val source = client.openEventsStream(
                config = testConfig(server.localPort),
                lastEventId = null,
                onEvent = {},
                onRevoked = {},
                onFailure = { failed.set(true) },
            )
            try {
                assertTrue("Server did not receive SSE connection", connectedLatch.await(5, TimeUnit.SECONDS))
                source.cancel()
                releaseServer.countDown()
                Thread.sleep(300)
                assertFalse("Intentional cancel must not trigger onFailure", failed.get())
            } finally {
                releaseServer.countDown()
                source.cancel()
                serverThread.join(2_000)
            }
        }
    }

    @Test
    fun sseHttp401TriggersOnRevoked() {
        ServerSocket(0, 1, InetAddress.getByName("127.0.0.1")).use { server ->
            val serverThread = thread(isDaemon = true) {
                server.accept().use { socket ->
                    val reader = BufferedReader(InputStreamReader(socket.getInputStream(), Charsets.UTF_8))
                    drainHeaders(reader)
                    val body = """{"error":"unauthorized","message":"revoked"}"""
                    val response = "HTTP/1.1 401 Unauthorized\r\n" +
                        "Content-Type: application/json\r\n" +
                        "Content-Length: ${body.toByteArray(Charsets.UTF_8).size}\r\n" +
                        "Connection: close\r\n\r\n" +
                        body
                    socket.getOutputStream().write(response.toByteArray(Charsets.UTF_8))
                    socket.getOutputStream().flush()
                }
            }

            val client = ShelfApiClient(allowLoopbackHttp = true)
            val revokedLatch = CountDownLatch(1)
            val forbidden = AtomicBoolean(false)
            val failed = AtomicBoolean(false)

            val source = client.openEventsStream(
                config = testConfig(server.localPort),
                lastEventId = null,
                onEvent = {},
                onRevoked = { revokedLatch.countDown() },
                onFailure = { failed.set(true) },
                onForbidden = { forbidden.set(true) },
            )
            try {
                assertTrue("Expected 401 to invoke onRevoked", revokedLatch.await(5, TimeUnit.SECONDS))
                assertFalse(forbidden.get())
                assertFalse(failed.get())
            } finally {
                source.cancel()
                serverThread.join(2_000)
            }
        }
    }

    @Test
    fun sseHttp403TriggersOnForbiddenNotOnRevoked() {
        ServerSocket(0, 1, InetAddress.getByName("127.0.0.1")).use { server ->
            val serverThread = thread(isDaemon = true) {
                server.accept().use { socket ->
                    val reader = BufferedReader(InputStreamReader(socket.getInputStream(), Charsets.UTF_8))
                    drainHeaders(reader)
                    val body = """{"error":"forbidden","message":"missing events:subscribe"}"""
                    val response = "HTTP/1.1 403 Forbidden\r\n" +
                        "Content-Type: application/json\r\n" +
                        "Content-Length: ${body.toByteArray(Charsets.UTF_8).size}\r\n" +
                        "Connection: close\r\n\r\n" +
                        body
                    socket.getOutputStream().write(response.toByteArray(Charsets.UTF_8))
                    socket.getOutputStream().flush()
                }
            }

            val client = ShelfApiClient(allowLoopbackHttp = true)
            val forbiddenLatch = CountDownLatch(1)
            val revoked = AtomicBoolean(false)
            val failed = AtomicBoolean(false)

            val source = client.openEventsStream(
                config = testConfig(server.localPort),
                lastEventId = null,
                onEvent = {},
                onRevoked = { revoked.set(true) },
                onFailure = { failed.set(true) },
                onForbidden = { forbiddenLatch.countDown() },
            )
            try {
                assertTrue("Expected 403 to invoke onForbidden", forbiddenLatch.await(5, TimeUnit.SECONDS))
                assertFalse(revoked.get())
                assertFalse(failed.get())
            } finally {
                source.cancel()
                serverThread.join(2_000)
            }
        }
    }

    @Test
    fun postTextClipSendsJsonWithUtf8AndSanitisedTitle() = runTest {
        val capturedHeaders = LinkedHashMap<String, String>()
        val capturedBody = AtomicReference<String>("")

        ServerSocket(0, 1, InetAddress.getByName("127.0.0.1")).use { server ->
            val serverThread = thread(isDaemon = true) {
                server.accept().use { socket ->
                    val input = socket.getInputStream()
                    val headerBytes = readHttpHeaderBytes(input)
                    val headerText = headerBytes.toString(Charsets.ISO_8859_1)
                    var contentLength = 0
                    for (line in headerText.split("\r\n").drop(1)) {
                        val idx = line.indexOf(':')
                        if (idx > 0) {
                            val name = line.substring(0, idx).trim().lowercase()
                            val value = line.substring(idx + 1).trim()
                            capturedHeaders[name] = value
                            if (name == "content-length") {
                                contentLength = value.toIntOrNull() ?: 0
                            }
                        }
                    }
                    val bodyBytes = ByteArray(contentLength)
                    var offset = 0
                    while (offset < contentLength) {
                        val read = input.read(bodyBytes, offset, contentLength - offset)
                        if (read == -1) break
                        offset += read
                    }
                    capturedBody.set(bodyBytes.toString(Charsets.UTF_8))

                    val respBody = """{"item":{"id":"id-1","short_id":"11111111","kind":"text","byte_size":24},"deduplicated":false,"listener_notified":true}"""
                    val response = "HTTP/1.1 200 OK\r\n" +
                        "Content-Type: application/json\r\n" +
                        "Content-Length: ${respBody.toByteArray(Charsets.UTF_8).size}\r\n" +
                        "Connection: close\r\n\r\n" +
                        respBody
                    socket.getOutputStream().write(response.toByteArray(Charsets.UTF_8))
                    socket.getOutputStream().flush()
                }
            }

            val client = ShelfApiClient(allowLoopbackHttp = true)
            val result = client.postTextClip(
                config = testConfig(server.localPort),
                text = "Dia dhuit ☘️ — áéíóú",
                title = "  Line 1\r\nLine 2\u0007 — Éire  ",
                url = "https://example.ie/note",
                save = true,
                idempotencyKey = "idem-utf8-1",
            )
            serverThread.join(2_000)

            assertTrue("Expected postTextClip success, got: ${result.exceptionOrNull()}", result.isSuccess)
            val contentType = capturedHeaders["content-type"].orEmpty()
            assertTrue("Expected JSON content type, got: $contentType", contentType.startsWith("application/json"))
            assertEquals("idem-utf8-1", capturedHeaders["x-shelf-idempotency-key"])
            assertNull("Title must not be sent as HTTP header", capturedHeaders["x-shelf-title"])
            assertNull("URL must not be sent as HTTP header", capturedHeaders["x-shelf-source-url"])

            val json = JSONObject(capturedBody.get())
            assertEquals("Dia dhuit ☘️ — áéíóú", json.getString("text"))
            assertEquals("Line 1Line 2 — Éire", json.getString("title"))
            assertEquals("https://example.ie/note", json.getString("url"))
            assertTrue(json.getBoolean("save"))
            assertEquals("idem-utf8-1", json.getString("idempotency_key"))
        }
    }

    @Test
    fun postTriggerRespectsRequireListenerFlag() = runTest {
        val capturedBodies = mutableListOf<String>()

        ServerSocket(0, 1, InetAddress.getByName("127.0.0.1")).use { server ->
            val serverThread = thread(isDaemon = true) {
                repeat(2) { idx ->
                    server.accept().use { socket ->
                        val input = socket.getInputStream()
                        val headerText = readHttpHeaderBytes(input).toString(Charsets.ISO_8859_1)
                        var contentLength = 0
                        for (line in headerText.split("\r\n").drop(1)) {
                            val colon = line.indexOf(':')
                            if (colon > 0 && line.substring(0, colon).trim().equals("content-length", true)) {
                                contentLength = line.substring(colon + 1).trim().toIntOrNull() ?: 0
                            }
                        }
                        val bodyBytes = ByteArray(contentLength)
                        var offset = 0
                        while (offset < contentLength) {
                            val read = input.read(bodyBytes, offset, contentLength - offset)
                            if (read == -1) break
                            offset += read
                        }
                        capturedBodies.add(bodyBytes.toString(Charsets.UTF_8))

                        val respBody = if (idx == 0) {
                            """{"recorded":false,"action":"ask_agent","item_id":"item-1","listener_notified":false,"active_listeners":[],"active_listener_count":0}"""
                        } else {
                            """{"recorded":true,"action":"ask_agent","item_id":"item-1","listener_notified":false,"active_listeners":[],"active_listener_count":0}"""
                        }
                        val response = "HTTP/1.1 200 OK\r\n" +
                            "Content-Type: application/json\r\n" +
                            "Content-Length: ${respBody.toByteArray(Charsets.UTF_8).size}\r\n" +
                            "Connection: close\r\n\r\n" +
                            respBody
                        socket.getOutputStream().write(response.toByteArray(Charsets.UTF_8))
                        socket.getOutputStream().flush()
                    }
                }
            }

            val client = ShelfApiClient(allowLoopbackHttp = true)
            val cfg = testConfig(server.localPort)
            val strictRes = client.postTrigger(
                config = cfg,
                action = "ask_agent",
                itemId = "item-1",
                requireListener = true,
            )
            val fallbackRes = client.postTrigger(
                config = cfg,
                action = "ask_agent",
                itemId = "item-1",
                requireListener = false,
            )
            serverThread.join(2_000)

            assertTrue("Expected strict trigger success", strictRes.isSuccess)
            val strictBody = strictRes.getOrThrow()
            assertFalse(strictBody.recorded)
            assertFalse(strictBody.listenerNotified)
            assertTrue(strictBody.activeListeners.isEmpty())
            assertEquals(0, strictBody.activeListenerCount)

            assertTrue("Expected fallback trigger success", fallbackRes.isSuccess)
            val fallbackBody = fallbackRes.getOrThrow()
            assertTrue(fallbackBody.recorded)
            assertEquals(0, fallbackBody.activeListenerCount)

            val strictReq = JSONObject(capturedBodies[0])
            assertTrue(strictReq.getBoolean("require_listener"))
            assertEquals("ask_agent", strictReq.getString("action"))
            assertEquals("item-1", strictReq.getString("item_id"))

            val fallbackReq = JSONObject(capturedBodies[1])
            assertFalse("require_listener must be omitted when false", fallbackReq.has("require_listener"))
            assertEquals("ask_agent", fallbackReq.getString("action"))
            assertEquals("item-1", fallbackReq.getString("item_id"))
        }
    }

    @Test
    fun timedOutPostTextAndImageClipsAbortPromptly() = runBlocking {
        ServerSocket(0, 2, InetAddress.getByName("127.0.0.1")).use { server ->
            val stopServer = AtomicBoolean(false)
            val serverThread = thread(isDaemon = true) {
                repeat(2) {
                    if (stopServer.get()) return@thread
                    runCatching {
                        server.accept().use { socket ->
                            val input = socket.getInputStream()
                            val headerText = readHttpHeaderBytes(input).toString(Charsets.ISO_8859_1)
                            var contentLength = 0
                            for (line in headerText.split("\r\n").drop(1)) {
                                val colon = line.indexOf(':')
                                if (colon > 0 && line.substring(0, colon).trim().equals("content-length", true)) {
                                    contentLength = line.substring(colon + 1).trim().toIntOrNull() ?: 0
                                }
                            }
                            var remaining = contentLength
                            val scratch = ByteArray(1024)
                            while (remaining > 0) {
                                val read = input.read(scratch, 0, minOf(scratch.size, remaining))
                                if (read == -1) break
                                remaining -= read
                            }
                            val deadline = System.currentTimeMillis() + 4_000L
                            while (!stopServer.get() && System.currentTimeMillis() < deadline) {
                                Thread.sleep(50)
                            }
                        }
                    }
                }
            }

            try {
                val client = ShelfApiClient(allowLoopbackHttp = true)
                val cfg = testConfig(server.localPort)

                val textStartNs = System.nanoTime()
                val textResult = withTimeoutOrNull(600L) {
                    client.postTextClip(
                        config = cfg,
                        text = "slow clip",
                        idempotencyKey = "idem-timeout-text",
                    )
                }
                val textElapsedMs = TimeUnit.NANOSECONDS.toMillis(System.nanoTime() - textStartNs)
                assertNull("Expected postTextClip timeout to return null", textResult)
                assertTrue("Expected postTextClip to abort in < 1500ms, took ${textElapsedMs}ms", textElapsedMs < 1_500L)

                val imageStartNs = System.nanoTime()
                val imageResult = withTimeoutOrNull(600L) {
                    client.postImageClip(
                        config = cfg,
                        bytes = byteArrayOf(0x89.toByte(), 0x50, 0x4E, 0x47),
                        mime = "image/png",
                        filename = "slow.png",
                        idempotencyKey = "idem-timeout-image",
                    )
                }
                val imageElapsedMs = TimeUnit.NANOSECONDS.toMillis(System.nanoTime() - imageStartNs)
                assertNull("Expected postImageClip timeout to return null", imageResult)
                assertTrue("Expected postImageClip to abort in < 1500ms, took ${imageElapsedMs}ms", imageElapsedMs < 1_500L)
            } finally {
                stopServer.set(true)
                runCatching { server.close() }
                serverThread.join(2_000)
            }
        }
    }

    @Test
    fun rejectsUnpairedSurrogatesWithoutMalformedInputException() = runBlocking {
        val client = ShelfApiClient(allowLoopbackHttp = true)
        val cfg = testConfig(1)
        for (bad in listOf("\uD800", "\uDC00")) {
            val res = client.postTextClip(cfg, text = "ok$bad", idempotencyKey = "idem-bad-utf16")
            assertTrue(res.isFailure)
            assertTrue(res.exceptionOrNull() is IllegalArgumentException)
            assertNull(ShelfApiClient.sanitizeTitle("hi$bad"))
        }
    }

    private fun drainHeaders(reader: BufferedReader) {
        while (true) {
            val line = reader.readLine() ?: break
            if (line.isEmpty()) break
        }
    }

    private fun readHttpHeaderBytes(input: java.io.InputStream): ByteArray {
        val out = java.io.ByteArrayOutputStream()
        var matched = 0
        val target = byteArrayOf('\r'.code.toByte(), '\n'.code.toByte(), '\r'.code.toByte(), '\n'.code.toByte())
        while (true) {
            val b = input.read()
            if (b == -1) break
            out.write(b)
            if (b.toByte() == target[matched]) {
                matched++
                if (matched == target.size) break
            } else {
                matched = if (b.toByte() == target[0]) 1 else 0
            }
        }
        return out.toByteArray()
    }
}
