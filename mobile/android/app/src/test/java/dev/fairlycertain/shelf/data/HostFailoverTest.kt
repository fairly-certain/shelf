package dev.fairlycertain.shelf.data

import kotlinx.coroutines.runBlocking
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import java.io.BufferedReader
import java.io.InputStreamReader
import java.net.InetAddress
import java.net.ServerSocket
import java.util.concurrent.atomic.AtomicInteger
import java.util.concurrent.atomic.AtomicLong
import java.util.concurrent.atomic.AtomicReference
import kotlin.concurrent.thread

class HostFailoverTest {

    @Test
    fun shelfConfigMultiHostRoundTripAndOperations() {
        val primary = ShelfConfig(
            baseUrl = "https://linux.example.ts.net:8445",
            token = "shf_primary_tok",
            deviceName = "OnePlus",
            capabilities = setOf("now:read", "search:read", "clip:write", "events:subscribe"),
            lastEventSeq = 42L,
            pairingId = "pair-linux",
        )
        val macEndpoint = ShelfHostEndpoint(
            baseUrl = "https://mac.example.ts.net:8445",
            token = "shf_backup_tok",
            deviceName = "OnePlus",
            capabilities = setOf("now:read", "search:read", "clip:write", "events:subscribe"),
            lastEventSeq = 7L,
            pairingId = "pair-mac",
        )

        val withBackup = primary.withEndpoint(macEndpoint, makeActive = false)
        assertEquals(2, withBackup.allHosts().size)
        assertTrue(withBackup.hasPairingId("pair-linux"))
        assertTrue(withBackup.hasPairingId("pair-mac"))
        assertFalse(withBackup.hasPairingId("pair-other"))

        val encoded = ShelfJsonParser.encodeConfig(withBackup)
        val decoded = ShelfJsonParser.parseConfig(encoded)
        assertEquals(withBackup.baseUrl, decoded.baseUrl)
        assertEquals(1, decoded.backupHosts.size)
        assertEquals(macEndpoint.baseUrl, decoded.backupHosts[0].baseUrl)
        assertEquals(7L, decoded.backupHosts[0].lastEventSeq)
        assertEquals("pair-mac", decoded.backupHosts[0].pairingId)

        val promoted = decoded.withActiveHost(macEndpoint.baseUrl)
        assertEquals(macEndpoint.baseUrl, promoted.baseUrl)
        assertEquals(7L, promoted.lastEventSeq)
        assertEquals(1, promoted.backupHosts.size)
        assertEquals(primary.baseUrl, promoted.backupHosts[0].baseUrl)
        assertEquals(42L, promoted.backupHosts[0].lastEventSeq)

        val afterRemoveActive = promoted.withoutHost(macEndpoint.baseUrl)
        assertNotNull(afterRemoveActive)
        assertEquals(primary.baseUrl, afterRemoveActive!!.baseUrl)
        assertTrue(afterRemoveActive.backupHosts.isEmpty())

        assertNull(afterRemoveActive.withoutHost(primary.baseUrl))
    }

    @Test
    fun healthTrackerOrdersHealthyHostBeforeCooledDownAndRedactsTokens() {
        val now = AtomicLong(1_000_000L)
        val tracker = HostHealthTracker(clockMs = { now.get() })
        val config = ShelfConfig(
            baseUrl = "https://linux.example.ts.net:8445",
            token = "shf_secret_linux_123456",
            deviceName = "OnePlus",
            capabilities = setOf("now:read", "search:read"),
            backupHosts = listOf(
                ShelfHostEndpoint(
                    baseUrl = "https://mac.example.ts.net:8445",
                    token = "shf_secret_mac_654321",
                    deviceName = "OnePlus",
                    capabilities = setOf("now:read", "search:read"),
                ),
            ),
        )

        tracker.recordFailure(
            config.baseUrl,
            ShelfApiException(502, null, "Bearer shf_secret_linux_123456 got HTTP 502"),
            "linux",
        )
        val ordered = tracker.orderedHostsForRequest(config, requiredCapability = "now:read")
        assertEquals("https://mac.example.ts.net:8445", ordered[0].baseUrl)
        assertEquals("https://linux.example.ts.net:8445", ordered[1].baseUrl)

        val report = tracker.formatDiagnosticsReport(config, appVersion = "0.1.0")
        assertTrue(report.contains("HTTP 502"))
        assertTrue(report.contains("linux.example.ts.net"))
        assertTrue(report.contains("mac.example.ts.net"))
        assertFalse("Diagnostics must never leak bearer tokens", report.contains("shf_secret_linux_123456"))
        assertFalse("Diagnostics must never leak backup tokens", report.contains("shf_secret_mac_654321"))
    }

    @Test
    fun apiClientFailsOverFromHttp502PrimaryToHealthyBackupHost() = runBlocking {
        val primaryHits = AtomicInteger(0)
        val backupHits = AtomicInteger(0)
        val failoverTo = AtomicReference<String?>(null)

        ServerSocket(0, 4, InetAddress.getByName("127.0.0.1")).use { primaryServer ->
            ServerSocket(0, 4, InetAddress.getByName("127.0.0.1")).use { backupServer ->
                val primaryThread = thread(isDaemon = true) {
                    runCatching {
                        while (!primaryServer.isClosed) {
                            primaryServer.accept().use { socket ->
                                primaryHits.incrementAndGet()
                                drainHeaders(BufferedReader(InputStreamReader(socket.getInputStream(), Charsets.UTF_8)))
                                val resp = "HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                socket.getOutputStream().write(resp.toByteArray(Charsets.UTF_8))
                                socket.getOutputStream().flush()
                            }
                        }
                    }
                }
                val backupThread = thread(isDaemon = true) {
                    runCatching {
                        while (!backupServer.isClosed) {
                            backupServer.accept().use { socket ->
                                backupHits.incrementAndGet()
                                drainHeaders(BufferedReader(InputStreamReader(socket.getInputStream(), Charsets.UTF_8)))
                                val body = """{"device":"OnePlus","scope":"full","capabilities":["now:read","search:read"],"item":null}"""
                                val resp = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: ${body.length}\r\nConnection: close\r\n\r\n$body"
                                socket.getOutputStream().write(resp.toByteArray(Charsets.UTF_8))
                                socket.getOutputStream().flush()
                            }
                        }
                    }
                }

                try {
                    val tracker = HostHealthTracker()
                    val client = ShelfApiClient(
                        allowLoopbackHttp = true,
                        healthTracker = tracker,
                        onHostFailover = { _, toHost -> failoverTo.set(toHost.baseUrl) },
                    )
                    val config = ShelfConfig(
                        baseUrl = "http://127.0.0.1:${primaryServer.localPort}",
                        token = "shf_primary_tok",
                        deviceName = "OnePlus",
                        capabilities = setOf("now:read", "search:read"),
                        backupHosts = listOf(
                            ShelfHostEndpoint(
                                baseUrl = "http://127.0.0.1:${backupServer.localPort}",
                                token = "shf_backup_tok",
                                deviceName = "OnePlus",
                                capabilities = setOf("now:read", "search:read"),
                            ),
                        ),
                    )

                    val first = client.getNow(config)
                    assertTrue("Expected failover to backup host to succeed: ${first.exceptionOrNull()}", first.isSuccess)
                    assertEquals("http://127.0.0.1:${backupServer.localPort}", failoverTo.get())
                    assertEquals(1, primaryHits.get())
                    assertEquals(1, backupHits.get())
                    assertEquals(HostStatus.UNREACHABLE, tracker.snapshotFor(config.baseUrl)?.status)
                    assertEquals(502, tracker.snapshotFor(config.baseUrl)?.lastHttpStatus)
                    assertEquals(HostStatus.HEALTHY, tracker.snapshotFor(config.backupHosts[0].baseUrl)?.status)

                    // Second call should go straight to healthy backup because primary is in cooldown.
                    val second = client.getNow(config)
                    assertTrue(second.isSuccess)
                    assertEquals(1, primaryHits.get())
                    assertEquals(2, backupHits.get())
                } finally {
                    primaryServer.close()
                    backupServer.close()
                    primaryThread.join(1_000)
                    backupThread.join(1_000)
                }
            }
        }
    }

    private fun drainHeaders(reader: BufferedReader) {
        while (true) {
            val line = reader.readLine() ?: break
            if (line.isEmpty()) break
        }
    }
}
