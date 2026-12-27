package dev.fairlycertain.shelf.data

import org.junit.Assert.assertEquals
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
        assertTrue(ShelfJsonParser.parseTriggerResponse("""{"listener_notified":true}""").listenerNotified)
        assertTrue(!ShelfJsonParser.parseTriggerResponse("""{"listener_notified":false}""").listenerNotified)
        assertTrue(!ShelfJsonParser.parseTriggerResponse("""{"action":"ask_agent"}""").listenerNotified)
    }
}
