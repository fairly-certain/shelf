package dev.fairlycertain.shelf.data

import dev.fairlycertain.shelf.ui.PairingDeepLink
import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import java.io.File

class WireContractGoldenTest {
    private val uuidRegex = Regex("^[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}$")

    private fun contractsDir(): File {
        val fromProp = System.getProperty("shelf.contractsDir")
            ?.takeIf { it.isNotBlank() }
            ?.let(::File)
        val candidates = buildList {
            if (fromProp != null) add(fromProp)
            add(File("../../contracts/inbox-v2"))
            add(File("../../../contracts/inbox-v2"))
        }
        return candidates.firstOrNull { it.isDirectory }
            ?: error("Could not locate contracts/inbox-v2 (tried: ${candidates.joinToString { it.path }})")
    }

    private fun loadFixture(name: String): String =
        File(contractsDir(), name).readText(Charsets.UTF_8)

    private fun assertHyphenatedUuid(value: String, label: String) {
        assertTrue("$label must be a hyphenated UUID string, got: $value", uuidRegex.matches(value))
    }

    @Test
    fun goldenMeResponse() {
        val me = ShelfJsonParser.parseMeResponse(loadFixture("me.json"))
        assertTrue("device must be non-empty", me.device.isNotBlank())
        assertTrue(
            "capabilities must include events:subscribe",
            me.capabilities.contains("events:subscribe"),
        )
        assertTrue(
            "capabilities must include handoff:offer",
            me.capabilities.contains("handoff:offer"),
        )
        assertNotNull("me.json must include trigger_listeners", me.triggerListeners)
        assertTrue(
            "trigger_listeners must parse cleanly without blank names",
            me.triggerListeners!!.all { it.name.isNotBlank() },
        )
    }

    @Test
    fun goldenTriggerDeliveredResponse() {
        val resp = ShelfJsonParser.parseTriggerResponse(loadFixture("trigger_delivered.json"))
        assertTrue("delivered trigger must have recorded=true", resp.recorded)
        assertNotNull("delivered trigger must include active_listener_count", resp.activeListenerCount)
        assertTrue("delivered trigger must have active_listener_count > 0", resp.activeListenerCount!! > 0)
        assertTrue("delivered trigger must include active_listeners", resp.activeListeners.isNotEmpty())
    }

    @Test
    fun goldenTriggerNoListenerResponse() {
        val resp = ShelfJsonParser.parseTriggerResponse(loadFixture("trigger_no_listener.json"))
        assertFalse("no-listener trigger must have recorded=false", resp.recorded)
        assertFalse("no-listener trigger must have listener_notified=false", resp.listenerNotified)
        assertNotNull("no-listener trigger must include active_listener_count", resp.activeListenerCount)
        assertTrue("no-listener trigger must have active_listener_count == 0", resp.activeListenerCount == 0)
        assertTrue("no-listener trigger must have empty active_listeners", resp.activeListeners.isEmpty())
    }

    @Test
    fun goldenNowResponse() {
        val now = ShelfJsonParser.parseNowResponse(loadFixture("now.json"))
        val item = now.item
        assertNotNull("now.item must be non-null", item)
        assertFalse("now.item.text must be non-empty", item!!.text.isNullOrEmpty())
    }

    @Test
    fun goldenSearchResponseOmitsFullTextAndPopulatesPreview() {
        val res = ShelfJsonParser.parseSearchResponse(loadFixture("search.json"))
        assertTrue("search items must be non-empty", res.items.isNotEmpty())
        assertNull("search items must omit full text", res.items[0].text)
        assertTrue("search items[0].previewText must be non-empty", res.items[0].previewText.isNotEmpty())
    }

    @Test
    fun goldenItemText() {
        val item = ShelfJsonParser.parseInboxItem(loadFixture("item_text.json"))
        assertHyphenatedUuid(item.id, "item_text.id")
        assertFalse("item_text.text must be non-empty", item.text.isNullOrEmpty())
    }

    @Test
    fun goldenItemHandfulUsesUuidStringMembersAndStatuses() {
        val raw = loadFixture("item_handful.json")
        val item = ShelfJsonParser.parseInboxItem(raw)
        assertHyphenatedUuid(item.id, "item_handful.id")

        val members = JSONObject(raw).getJSONArray("handful_members")
        assertTrue("handful_members must be non-empty", members.length() > 0)
        val statuses = mutableSetOf<String>()
        for (i in 0 until members.length()) {
            val member = members.getJSONObject(i)
            val rawItemId = member.get("item_id")
            assertTrue(
                "handful_members[$i].item_id must be a String UUID, not ${rawItemId::class.java.simpleName}",
                rawItemId is String,
            )
            assertHyphenatedUuid(rawItemId as String, "handful_members[$i].item_id")
            statuses.add(member.getString("status"))
        }
        assertTrue("handful_members must include 'ok' status", statuses.contains("ok"))
        assertTrue("handful_members must include 'missing' status", statuses.contains("missing"))
    }

    @Test
    fun goldenPostClipResponse() {
        val post = ShelfJsonParser.parsePostClipResponse(loadFixture("post_clip.json"))
        assertTrue("post_clip.id must be non-empty", post.id.isNotBlank())
        assertTrue("post_clip.shortId must be non-empty", post.shortId.isNotBlank())
    }

    @Test
    fun goldenPostBatchHandfulResponse() {
        val raw = loadFixture("post_batch_handful.json")
        val ids = ShelfJsonParser.parseBatchClipResponse(raw)
        assertTrue("batch clip item IDs must be non-empty", ids.isNotEmpty())
        ids.forEachIndexed { idx, id ->
            assertHyphenatedUuid(id, "batch items[$idx].item.id")
        }
        val handful = JSONObject(raw).getJSONObject("handful")
        val handfulItem = handful.getJSONObject("item")
        val handfulId = handfulItem.getString("id")
        assertHyphenatedUuid(handfulId, "handful.item.id")
        val handfulText = handfulItem.getString("text")
        val handfulPreview = handfulItem.getString("preview_text")
        assertFalse(
            "handful.item.text must not leak member text 'golden log entry'",
            handfulText.contains("golden log entry"),
        )
        assertFalse(
            "handful.item.text must not leak member text 'golden note entry'",
            handfulText.contains("golden note entry"),
        )
        assertFalse(
            "handful.item.preview_text must not leak member text 'golden log entry'",
            handfulPreview.contains("golden log entry"),
        )
        assertFalse(
            "handful.item.preview_text must not leak member text 'golden note entry'",
            handfulPreview.contains("golden note entry"),
        )
        val members = handful.getJSONArray("members")
        assertTrue("handful.members must be non-empty", members.length() > 0)
        for (i in 0 until members.length()) {
            val rawItemId = members.getJSONObject(i).get("item_id")
            assertTrue(
                "handful.members[$i].item_id must be a String UUID, not ${rawItemId::class.java.simpleName}",
                rawItemId is String,
            )
            assertHyphenatedUuid(rawItemId as String, "handful.members[$i].item_id")
        }
    }

    @Test
    fun goldenHandoffOffer() {
        val offer = ShelfJsonParser.parseHandoffOffer(loadFixture("handoff.json"))
        assertTrue("offerId must be non-empty", offer.offerId.isNotBlank())
        assertHyphenatedUuid(offer.itemId, "handoff.item_id")
        assertTrue("toDevice must be non-empty", offer.toDevice.isNotBlank())
        assertTrue("status must be non-empty", offer.status.isNotBlank())
    }

    @Test
    fun goldenSseEvents() {
        val arr = JSONArray(loadFixture("sse_events.json"))
        val seenTypes = mutableSetOf<String>()
        var resetCurrentSeq: Long? = null
        for (i in 0 until arr.length()) {
            val entry = arr.getJSONObject(i)
            val eventName = if (entry.has("event") && !entry.isNull("event")) entry.getString("event") else null
            val sseId = if (entry.has("id") && !entry.isNull("id")) entry.get("id").toString() else null
            val data = entry.getString("data")
            val parsed = ShelfJsonParser.parseSseEvent(eventName, sseId, data)
            assertNotNull("sse_events[$i] must parse cleanly", parsed)
            seenTypes.add(parsed!!.eventType)
            if (parsed.eventType == "reset") {
                resetCurrentSeq = parsed.currentSeq
            }
        }
        for (expected in listOf("stored", "used", "erased", "handoff_offered", "reset")) {
            assertTrue("sse_events must cover '$expected'", seenTypes.contains(expected))
        }
        assertNotNull("reset SSE event must parse currentSeq", resetCurrentSeq)
    }

    @Test
    fun pairingParsersHandleLargeInputsQuickly() {
        val repeatedParams = "&a=b".repeat(25_000)
        val largeQuery = "shelf://inbox?url=https%3A%2F%2Fx.test$repeatedParams#token=shf_abc123"
        val largeFragment = "https://x.test/#token=shf_abc123&x=1$repeatedParams"
        val largeDeepLinkFragment = "shelf://inbox?url=https%3A%2F%2Fx.test#token=shf_abc123&x=1$repeatedParams"
        val boundedParams = "&a=b".repeat(1_500)
        val validLargeFragment = "https://x.test/#token=shf_abc123&x=1$boundedParams"
        val validLargeDeepLinkFragment = "shelf://inbox?url=https%3A%2F%2Fx.test#token=shf_abc123&x=1$boundedParams"

        val startNanos = System.nanoTime()
        val r1 = PairingDeepLink.resolvePairingInput(largeQuery, allowLoopbackHttp = false)
        val r2 = PairingUriParser.parsePairingInput(largeQuery, allowLoopbackHttp = false)
        val r3 = PairingUriParser.parsePairingInput(largeFragment, allowLoopbackHttp = false)
        val r4 = PairingDeepLink.resolvePairingInput(largeDeepLinkFragment, allowLoopbackHttp = false)
        val r5 = PairingUriParser.parsePairingInput(validLargeFragment, allowLoopbackHttp = false)
        val r6 = PairingDeepLink.resolvePairingInput(validLargeDeepLinkFragment, allowLoopbackHttp = false)
        val elapsedMs = (System.nanoTime() - startNanos) / 1_000_000L

        assertTrue("query bloat must be rejected", r1.isFailure)
        assertTrue("shelf:// must be rejected by PairingUriParser", r2.isFailure)
        assertTrue("over-8KiB fragment must be rejected by shelf-mobile-ffi cap", r3.isFailure)
        assertTrue("over-8KiB deep-link fragment must be rejected by shelf-mobile-ffi cap", r4.isFailure)
        assertTrue("valid near-cap fragment should parse", r5.isSuccess)
        assertTrue("valid near-cap deep-link fragment should parse", r6.isSuccess)
        assertTrue("pairing parser stress must finish in < 500 ms (took ${elapsedMs} ms)", elapsedMs < 500L)
    }

    @Test
    fun pairingParsersRejectMalformedAndHostileInputs() {
        val hostile = listOf(
            "shelf://inbox?url=https%3A%2F%2Fx.test%ZZ#token=shf_123",
            "shelf://inbox?url=https%3A%2F%2Fx.test%#token=shf_123",
            "https://x.test/#token=shf_%ZZ",
            "https://x.test/#token=shf_123%",
            "https://x.test/\u0000#token=shf_123",
            "https://x.test/\r\n#token=shf_123",
            "shelf://inbox?url=https://x.test&token=shf_123#token=shf_123",
            "shelf://inbox?url=https://x.test&url=https://evil.test#token=shf_123",
            "javascript:alert(1)#token=shf_123",
            "file:///etc/passwd#token=shf_123",
            "http://example.com/#token=shf_123",
        )
        for (input in hostile) {
            assertTrue(
                "PairingDeepLink must reject hostile input: $input",
                PairingDeepLink.resolvePairingInput(input, allowLoopbackHttp = false).isFailure,
            )
            assertTrue(
                "PairingUriParser must reject hostile input: $input",
                PairingUriParser.parsePairingInput(input, allowLoopbackHttp = false).isFailure,
            )
        }
    }
}
