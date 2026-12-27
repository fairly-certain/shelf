package dev.fairlycertain.shelf.data

import dev.fairlycertain.shelf.ui.ListenerPresenceState
import dev.fairlycertain.shelf.ui.acceptsAction
import dev.fairlycertain.shelf.ui.formatAgentListenersSummary
import dev.fairlycertain.shelf.ui.formatTriggerSentMessage
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class ShelfJsonParserTest {

    @Test
    fun parsesMeResponse() {
        val json = """
            {
              "device": "OnePlus 13",
              "scope": "read-write",
              "capabilities": ["now:read", "search:read", "clip:write", "events:subscribe"],
              "max_age_secs": 86400
            }
        """.trimIndent()
        val me = ShelfJsonParser.parseMeResponse(json)
        assertEquals("OnePlus 13", me.device)
        assertEquals("read-write", me.scope)
        assertTrue(me.capabilities.contains("events:subscribe"))
        assertEquals(86_400L, me.maxAgeSecs)
        assertNull(me.triggerListeners)

        val emptyJson = """
            {
              "device": "OnePlus 13",
              "scope": "read-write",
              "capabilities": ["now:read", "trigger"],
              "max_age_secs": 86400,
              "trigger_listeners": []
            }
        """.trimIndent()
        val meEmpty = ShelfJsonParser.parseMeResponse(emptyJson)
        assertNotNull(meEmpty.triggerListeners)
        assertTrue(meEmpty.triggerListeners!!.isEmpty())
    }

    @Test
    fun parsesMeResponseWithTriggerListenersAndSkipsBlankNames() {
        val json = """
            {
              "device": "OnePlus 13",
              "scope": "read-write",
              "capabilities": ["now:read", "trigger"],
              "max_age_secs": 86400,
              "trigger_listeners": [
                { "name": "Claude", "actions": [] },
                { "name": "   ", "actions": ["ask_agent"] },
                { "name": "Codex", "actions": ["ask_agent", " "] }
              ]
            }
        """.trimIndent()
        val me = ShelfJsonParser.parseMeResponse(json)
        val listeners = me.triggerListeners
        assertNotNull(listeners)
        assertEquals(2, listeners!!.size)
        assertEquals(TriggerListenerInfo(name = "Claude", actions = emptyList()), listeners[0])
        assertEquals(TriggerListenerInfo(name = "Codex", actions = listOf("ask_agent")), listeners[1])
    }

    @Test
    fun parsesNowResponseWithItemAndNull() {
        val emptyJson = """
            {"device": "Moto", "scope": "read-write", "capabilities": ["now:read"], "item": null}
        """.trimIndent()
        val empty = ShelfJsonParser.parseNowResponse(emptyJson)
        assertEquals("Moto", empty.device)
        assertNull(empty.item)

        val filledJson = """
            {
              "device": "Moto",
              "scope": "read-write",
              "capabilities": ["now:read"],
              "item": {
                "id": "01950000-0000-7000-8000-000000000001",
                "short_id": "01950000",
                "kind": "text",
                "created_at_ms": 1700000001000,
                "updated_at_ms": 1700000002000,
                "title": "Greeting",
                "preview_text": "hello world",
                "text": "hello world",
                "truncated": false,
                "source_app": "Terminal",
                "site": null,
                "source_url": null,
                "is_saved": true,
                "has_thumbnail": false,
                "presence": "here",
                "mime": "text/plain",
                "byte_size": 11,
                "actor": {"kind": "human", "name": "MacBook"},
                "from_device": "macbook"
              }
            }
        """.trimIndent()
        val filled = ShelfJsonParser.parseNowResponse(filledJson)
        val item = filled.item
        assertNotNull(item)
        assertEquals("01950000", item!!.shortId)
        assertEquals("Greeting", item.title)
        assertEquals("hello world", item.text)
        assertEquals("MacBook", item.actor?.name)
        assertEquals("macbook", item.fromDevice)
        assertTrue(item.isSaved)
    }

    @Test
    fun parsesHybridSearchResponseWithExactAndMeaningHits() {
        val json = """
            {
              "count": 2,
              "has_more": true,
              "next_cursor": "cur_2",
              "meaning_status": "ok",
              "meaning_note": null,
              "items": [
                {
                  "id": "id-1",
                  "short_id": "11111111",
                  "kind": "text",
                  "created_at_ms": 100,
                  "updated_at_ms": 100,
                  "preview_text": "exact match",
                  "truncated": false,
                  "is_saved": false,
                  "has_thumbnail": false,
                  "presence": "here",
                  "mime": "text/plain",
                  "byte_size": 11,
                  "match_source": "exact"
                },
                {
                  "id": "id-2",
                  "short_id": "22222222",
                  "kind": "image",
                  "created_at_ms": 90,
                  "updated_at_ms": 90,
                  "preview_text": "OCR invoice",
                  "truncated": false,
                  "is_saved": false,
                  "has_thumbnail": true,
                  "presence": "here",
                  "mime": "image/png",
                  "byte_size": 4096,
                  "match_source": "meaning",
                  "score": 0.8425
                }
              ]
            }
        """.trimIndent()
        val res = ShelfJsonParser.parseSearchResponse(json)
        assertEquals(2, res.count)
        assertTrue(res.hasMore)
        assertEquals("cur_2", res.nextCursor)
        assertEquals("ok", res.meaningStatus)
        assertNull(res.meaningNote)
        assertEquals("exact", res.items[0].matchSource)
        assertNull(res.items[0].score)
        assertEquals("meaning", res.items[1].matchSource)
        assertEquals(0.8425, res.items[1].score!!, 0.0001)
    }

    @Test
    fun parsesSseStoredHandoffAndResetEvents() {
        val stored = ShelfJsonParser.parseSseEvent(
            eventType = "stored",
            sseId = "42",
            data = """{"seq":42,"event_id":"ev_1","at_ms":1700,"item_id":"id-9","kind":"stored","source":"desktop","actor_name":"Mac","device_id":"dev1"}""",
        )
        assertNotNull(stored)
        assertEquals(42L, stored!!.seq)
        assertEquals("stored", stored.eventType)
        assertEquals("ev_1", stored.eventId)
        assertEquals("id-9", stored.itemId)
        assertEquals("Mac", stored.actorName)

        val handoff = ShelfJsonParser.parseSseEvent(
            eventType = "handoff_offered",
            sseId = "43",
            data = """{"seq":43,"event_id":"ev_2","at_ms":1701,"item_id":"id-9","kind":"handoff_offered","source":"MacBook","actor_name":"OnePlus","device_id":"dev1"}""",
        )
        assertNotNull(handoff)
        assertEquals("handoff_offered", handoff!!.eventType)
        assertEquals("OnePlus", handoff.actorName)

        val reset = ShelfJsonParser.parseSseEvent(
            eventType = "reset",
            sseId = null,
            data = """{"reason":"lagged","current_seq":99}""",
        )
        assertNotNull(reset)
        assertEquals("reset", reset!!.eventType)
        assertNull(reset.seq)
        assertEquals(99L, reset.currentSeq)
    }

    @Test
    fun roundTripsConfigJson() {
        val original = ShelfConfig(
            baseUrl = "https://shelf-host.example.ts.net:8445",
            token = "shf_secret_token",
            deviceName = "OnePlus",
            capabilities = setOf("now:read", "clip:write"),
            maxAgeSecs = null,
            autoApplyDesktopCopies = false,
            autoUploadScreenshots = true,
            lastEventSeq = 123L,
            pairingId = "pair-uuid-1234",
            watchScreenshots = false,
            handoffTargetDevice = "WorkMac",
            backgroundSyncEnabled = false,
            notifyOnSyncedClips = true,
            notifyOnHandoffs = false,
        )
        val decoded = ShelfJsonParser.parseConfig(ShelfJsonParser.encodeConfig(original))
        assertEquals(original, decoded)
    }

    @Test
    fun parsesLegacyConfigMissingNewFields() {
        val legacyAutoOn = """
            {
              "base_url": "https://shelf.example.ts.net",
              "token": "shf_legacy",
              "device_name": "Pixel",
              "capabilities": ["now:read"],
              "max_age_secs": 3600,
              "auto_apply_desktop_copies": true,
              "auto_upload_screenshots": true,
              "last_event_seq": 7
            }
        """.trimIndent()
        val parsedOn = ShelfJsonParser.parseConfig(legacyAutoOn)
        assertTrue(parsedOn.pairingId.isNotBlank())
        assertTrue(parsedOn.watchScreenshots)
        assertEquals("MacBook", parsedOn.handoffTargetDevice)
        assertTrue(parsedOn.backgroundSyncEnabled)
        assertTrue(!parsedOn.notifyOnSyncedClips)
        assertTrue(parsedOn.notifyOnHandoffs)

        val legacyAutoOff = """
            {
              "base_url": "https://shelf.example.ts.net",
              "token": "shf_legacy",
              "auto_upload_screenshots": false
            }
        """.trimIndent()
        val parsedOff = ShelfJsonParser.parseConfig(legacyAutoOff)
        assertTrue(parsedOff.pairingId.isNotBlank())
        assertTrue(parsedOff.pairingId != parsedOn.pairingId)
        assertTrue(!parsedOff.watchScreenshots)
        assertEquals("MacBook", parsedOff.handoffTargetDevice)
        assertTrue(parsedOff.backgroundSyncEnabled)
        assertTrue(!parsedOff.notifyOnSyncedClips)
        assertTrue(parsedOff.notifyOnHandoffs)
    }

    @Test
    fun parsesHandfulMembersOnInboxItem() {
        val json = """
            {
              "id": "handful-1",
              "short_id": "hf111111",
              "kind": "handful",
              "created_at_ms": 1700000001000,
              "updated_at_ms": 1700000002000,
              "title": "Debug bundle",
              "preview_text": "Handful: Debug bundle (2 items)",
              "truncated": false,
              "is_saved": false,
              "has_thumbnail": false,
              "presence": "here",
              "mime": "text/plain",
              "byte_size": 120,
              "handful_members": [
                {
                  "item_id": "mem-1",
                  "short_id": "m1111111",
                  "role": "query",
                  "status": "ok",
                  "item": {
                    "id": "mem-1",
                    "short_id": "m1111111",
                    "kind": "text",
                    "created_at_ms": 1700000000000,
                    "updated_at_ms": 1700000000000,
                    "preview_text": "select 1",
                    "truncated": false,
                    "is_saved": false,
                    "has_thumbnail": false,
                    "presence": "here",
                    "mime": "text/plain",
                    "byte_size": 8
                  }
                },
                {
                  "item_id": "mem-2",
                  "short_id": "m2222222",
                  "role": null,
                  "status": "missing"
                }
              ]
            }
        """.trimIndent()
        val item = ShelfJsonParser.parseInboxItem(json)
        assertEquals(2, item.handfulMembers.size)
        assertEquals("mem-1", item.handfulMembers[0].itemId)
        assertEquals("m1111111", item.handfulMembers[0].shortId)
        assertEquals("query", item.handfulMembers[0].role)
        assertEquals("ok", item.handfulMembers[0].status)
        assertEquals("select 1", item.handfulMembers[0].item?.previewText)
        assertEquals("mem-2", item.handfulMembers[1].itemId)
        assertNull(item.handfulMembers[1].role)
        assertEquals("missing", item.handfulMembers[1].status)
        assertNull(item.handfulMembers[1].item)
    }

    @Test
    fun parsesTriggerResponse() {
        val legacyNotified = ShelfJsonParser.parseTriggerResponse("""{"listener_notified":true}""")
        assertTrue(legacyNotified.recorded)
        assertTrue(legacyNotified.listenerNotified)
        assertTrue(legacyNotified.activeListeners.isEmpty())
        assertNull(legacyNotified.activeListenerCount)

        val legacyQuiet = ShelfJsonParser.parseTriggerResponse("""{"listener_notified":false}""")
        assertTrue(legacyQuiet.recorded)
        assertTrue(!legacyQuiet.listenerNotified)
        assertNull(legacyQuiet.activeListenerCount)

        val legacyMinimal = ShelfJsonParser.parseTriggerResponse("""{"action":"ask_agent"}""")
        assertTrue(legacyMinimal.recorded)
        assertTrue(!legacyMinimal.listenerNotified)
        assertNull(legacyMinimal.activeListenerCount)

        val delivered = ShelfJsonParser.parseTriggerResponse(
            """
            {
              "recorded": true,
              "seq": 2,
              "event_id": "ev-1",
              "action": "ask_agent",
              "item_id": "01950000-0000-7000-8000-000000000001",
              "at_ms": 1700000000000,
              "listener_notified": true,
              "desktop_notified": false,
              "active_listeners": [
                { "name": "Claude", "actions": [] },
                { "name": "", "actions": ["ask_agent"] }
              ],
              "active_listener_count": 1
            }
            """.trimIndent(),
        )
        assertTrue(delivered.recorded)
        assertTrue(delivered.listenerNotified)
        assertEquals(1, delivered.activeListenerCount)
        assertEquals(listOf(TriggerListenerInfo(name = "Claude", actions = emptyList())), delivered.activeListeners)

        val noListener = ShelfJsonParser.parseTriggerResponse(
            """
            {
              "recorded": false,
              "action": "ask_agent",
              "item_id": "01950000-0000-7000-8000-000000000001",
              "listener_notified": false,
              "active_listeners": [],
              "active_listener_count": 0
            }
            """.trimIndent(),
        )
        assertTrue(!noListener.recorded)
        assertTrue(!noListener.listenerNotified)
        assertTrue(noListener.activeListeners.isEmpty())
        assertEquals(0, noListener.activeListenerCount)
    }

    @Test
    fun formatsTriggerSentMessagesAndListenerSummaries() {
        val claude = TriggerListenerInfo(name = "Claude")
        val claudeDup = TriggerListenerInfo(name = " Claude ")
        val codex = TriggerListenerInfo(name = "Codex")
        val aider = TriggerListenerInfo(name = "Aider")
        val blank = TriggerListenerInfo(name = "  ")
        val translateOnly = TriggerListenerInfo(name = "Translator", actions = listOf("translate"))
        val askOnly = TriggerListenerInfo(name = "AskBot", actions = listOf("ASK_AGENT"))

        assertTrue(claude.acceptsAction("ask_agent"))
        assertTrue(claude.acceptsAction("translate"))
        assertTrue(askOnly.acceptsAction("ask_agent"))
        assertFalse(askOnly.acceptsAction("translate"))
        assertFalse(translateOnly.acceptsAction("ask_agent"))
        assertTrue(translateOnly.acceptsAction("translate"))

        assertEquals(
            "Trigger saved. Claude is listening",
            formatTriggerSentMessage(listOf(claude), 1),
        )
        assertEquals(
            "Trigger saved. Claude is listening",
            formatTriggerSentMessage(listOf(claude, claudeDup, blank), 2),
        )
        assertEquals(
            "Trigger saved. Claude and Codex are listening",
            formatTriggerSentMessage(listOf(claude, codex), 2),
        )
        assertEquals(
            "Trigger saved. Claude and 2 others are listening",
            formatTriggerSentMessage(listOf(claude, codex, aider), 3),
        )
        assertEquals(
            "Trigger saved. 1 agent is listening",
            formatTriggerSentMessage(emptyList(), 1),
        )
        assertEquals(
            "Trigger saved. 3 agents are listening",
            formatTriggerSentMessage(listOf(blank), 3),
        )
        assertEquals(
            "Trigger saved. Listener status unavailable.",
            formatTriggerSentMessage(emptyList(), 0),
        )
        assertEquals(
            "Trigger saved. Listener status unavailable.",
            formatTriggerSentMessage(emptyList(), null),
        )

        assertEquals("Not checked", formatAgentListenersSummary(ListenerPresenceState.Unknown))
        assertEquals(
            "Unavailable",
            formatAgentListenersSummary(ListenerPresenceState.Unavailable("offline")),
        )
        assertEquals("None", formatAgentListenersSummary(ListenerPresenceState.Loaded(emptyList())))
        assertEquals(
            "None (offline)",
            formatAgentListenersSummary(ListenerPresenceState.Loaded(emptyList(), stale = true)),
        )
        assertEquals("None", formatAgentListenersSummary(ListenerPresenceState.Loaded(listOf(blank))))
        assertEquals(
            "Other actions only",
            formatAgentListenersSummary(ListenerPresenceState.Loaded(listOf(translateOnly))),
        )
        assertEquals(
            "Other actions only (offline)",
            formatAgentListenersSummary(
                ListenerPresenceState.Loaded(listOf(translateOnly), stale = true),
            ),
        )
        assertEquals(
            "AskBot",
            formatAgentListenersSummary(
                ListenerPresenceState.Loaded(listOf(translateOnly, askOnly)),
            ),
        )
        assertEquals(
            "Claude",
            formatAgentListenersSummary(ListenerPresenceState.Loaded(listOf(claude, claudeDup))),
        )
        assertEquals(
            "Claude +1",
            formatAgentListenersSummary(ListenerPresenceState.Loaded(listOf(claude, codex))),
        )
        assertEquals(
            "Claude +2 (offline)",
            formatAgentListenersSummary(
                ListenerPresenceState.Loaded(listOf(claude, codex, aider), stale = true),
            ),
        )
    }
}
