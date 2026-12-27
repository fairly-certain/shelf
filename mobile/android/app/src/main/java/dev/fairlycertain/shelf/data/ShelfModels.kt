package dev.fairlycertain.shelf.data

import org.json.JSONArray
import org.json.JSONObject
import java.util.UUID

data class ShelfConfig(
    val baseUrl: String,
    val token: String,
    val deviceName: String = "",
    val capabilities: Set<String> = emptySet(),
    val maxAgeSecs: Long? = 86_400L,
    val autoApplyDesktopCopies: Boolean = true,
    val autoUploadScreenshots: Boolean = false,
    val lastEventSeq: Long = 0L,
    val pairingId: String = UUID.randomUUID().toString(),
    val watchScreenshots: Boolean = false,
    val handoffTargetDevice: String = "MacBook",
    val backgroundSyncEnabled: Boolean = true,
    val notifyOnSyncedClips: Boolean = false,
    val notifyOnHandoffs: Boolean = true,
) {
    fun hasCapability(capability: String): Boolean = capabilities.contains(capability)
}

data class InboxActor(
    val kind: String,
    val name: String,
)

data class HandfulMember(
    val itemId: String,
    val shortId: String,
    val role: String?,
    val status: String,
    val item: InboxItem?,
)

data class InboxItem(
    val id: String,
    val shortId: String,
    val kind: String,
    val title: String?,
    val previewText: String,
    val text: String?,
    val truncated: Boolean,
    val mime: String,
    val byteSize: Long,
    val sourceApp: String?,
    val site: String?,
    val sourceUrl: String?,
    val fromDevice: String?,
    val actor: InboxActor?,
    val isSaved: Boolean,
    val hasThumbnail: Boolean,
    val presence: String,
    val createdAtMs: Long,
    val updatedAtMs: Long,
    val matchSource: String? = null,
    val score: Double? = null,
    val handfulMembers: List<HandfulMember> = emptyList(),
)

data class TriggerListenerInfo(
    val name: String,
    val actions: List<String> = emptyList(),
)

data class TriggerResponse(
    val recorded: Boolean = true,
    val listenerNotified: Boolean,
    val activeListeners: List<TriggerListenerInfo> = emptyList(),
    val activeListenerCount: Int? = null,
)

data class MeResponse(
    val device: String,
    val scope: String,
    val capabilities: Set<String>,
    val maxAgeSecs: Long?,
    val triggerListeners: List<TriggerListenerInfo>? = null,
)

data class NowResponse(
    val device: String,
    val scope: String,
    val capabilities: Set<String>,
    val item: InboxItem?,
)

data class SearchResponse(
    val count: Int,
    val items: List<InboxItem>,
    val hasMore: Boolean,
    val nextCursor: String?,
    val meaningStatus: String? = null,
    val meaningNote: String? = null,
)

data class PostClipResponse(
    val item: InboxItem?,
    val id: String,
    val shortId: String,
    val kind: String,
    val byteSize: Long,
    val deduplicated: Boolean,
    val listenerNotified: Boolean,
)

data class HandoffOffer(
    val offerId: String,
    val itemId: String,
    val fromDevice: String,
    val toDevice: String,
    val status: String,
    val createdAtMs: Long,
    val updatedAtMs: Long,
    val expiresAtMs: Long,
)

data class SseEvent(
    val seq: Long?,
    val eventType: String,
    val eventId: String?,
    val itemId: String?,
    val source: String?,
    val actorName: String?,
    val deviceId: String?,
    val atMs: Long?,
    val currentSeq: Long?,
)

sealed interface BatchClipEntry {
    val title: String?
    val url: String?
    val save: Boolean

    data class Text(
        val text: String,
        override val title: String? = null,
        override val url: String? = null,
        override val save: Boolean = false,
    ) : BatchClipEntry

    data class Image(
        val bytes: ByteArray,
        val mime: String,
        override val title: String? = null,
        override val url: String? = null,
        override val save: Boolean = false,
    ) : BatchClipEntry
}

object ShelfJsonParser {
    fun encodeConfig(config: ShelfConfig): String {
        val obj = JSONObject()
        obj.put("base_url", config.baseUrl)
        obj.put("token", config.token)
        obj.put("device_name", config.deviceName)
        obj.put("capabilities", JSONArray(config.capabilities.sorted()))
        if (config.maxAgeSecs != null) {
            obj.put("max_age_secs", config.maxAgeSecs)
        } else {
            obj.put("max_age_secs", JSONObject.NULL)
        }
        obj.put("auto_apply_desktop_copies", config.autoApplyDesktopCopies)
        obj.put("auto_upload_screenshots", config.autoUploadScreenshots)
        obj.put("last_event_seq", config.lastEventSeq)
        obj.put("pairing_id", config.pairingId)
        obj.put("watch_screenshots", config.watchScreenshots)
        obj.put("handoff_target_device", config.handoffTargetDevice)
        obj.put("background_sync_enabled", config.backgroundSyncEnabled)
        obj.put("notify_on_synced_clips", config.notifyOnSyncedClips)
        obj.put("notify_on_handoffs", config.notifyOnHandoffs)
        return obj.toString()
    }

    fun parseConfig(json: String): ShelfConfig {
        val obj = JSONObject(json)
        val autoUploadScreenshots = obj.optBoolean("auto_upload_screenshots", false)
        val pairingId = obj.optNullableString("pairing_id")
            ?.takeIf { it.isNotBlank() }
            ?: UUID.randomUUID().toString()
        val watchScreenshots = if (obj.has("watch_screenshots") && !obj.isNull("watch_screenshots")) {
            obj.optBoolean("watch_screenshots", autoUploadScreenshots)
        } else {
            autoUploadScreenshots
        }
        val handoffTargetDevice = obj.optNullableString("handoff_target_device")
            ?.takeIf { it.isNotBlank() }
            ?: "MacBook"
        val backgroundSyncEnabled = obj.optBoolean("background_sync_enabled", true)
        val notifyOnSyncedClips = obj.optBoolean("notify_on_synced_clips", false)
        val notifyOnHandoffs = obj.optBoolean("notify_on_handoffs", true)
        return ShelfConfig(
            baseUrl = obj.getString("base_url"),
            token = obj.getString("token"),
            deviceName = obj.optString("device_name", ""),
            capabilities = obj.optStringSet("capabilities"),
            maxAgeSecs = obj.optNullableLong("max_age_secs"),
            autoApplyDesktopCopies = obj.optBoolean("auto_apply_desktop_copies", true),
            autoUploadScreenshots = autoUploadScreenshots,
            lastEventSeq = obj.optLong("last_event_seq", 0L),
            pairingId = pairingId,
            watchScreenshots = watchScreenshots,
            handoffTargetDevice = handoffTargetDevice,
            backgroundSyncEnabled = backgroundSyncEnabled,
            notifyOnSyncedClips = notifyOnSyncedClips,
            notifyOnHandoffs = notifyOnHandoffs,
        )
    }

    fun parseMeResponse(json: String): MeResponse {
        val obj = JSONObject(json)
        val triggerListeners = if (obj.has("trigger_listeners") && !obj.isNull("trigger_listeners")) {
            obj.optTriggerListeners("trigger_listeners")
        } else {
            null
        }
        return MeResponse(
            device = obj.getString("device"),
            scope = obj.optString("scope", ""),
            capabilities = obj.optStringSet("capabilities"),
            maxAgeSecs = obj.optNullableLong("max_age_secs"),
            triggerListeners = triggerListeners,
        )
    }

    fun parseNowResponse(json: String): NowResponse {
        val obj = JSONObject(json)
        val itemObj = if (obj.has("item") && !obj.isNull("item")) obj.getJSONObject("item") else null
        return NowResponse(
            device = obj.optString("device", ""),
            scope = obj.optString("scope", ""),
            capabilities = obj.optStringSet("capabilities"),
            item = itemObj?.let(::parseInboxItem),
        )
    }

    fun parseSearchResponse(json: String): SearchResponse {
        val obj = JSONObject(json)
        val itemsArr = obj.optJSONArray("items") ?: JSONArray()
        val items = ArrayList<InboxItem>(itemsArr.length())
        for (i in 0 until itemsArr.length()) {
            items.add(parseInboxItem(itemsArr.getJSONObject(i)))
        }
        return SearchResponse(
            count = obj.optInt("count", items.size),
            items = items,
            hasMore = obj.optBoolean("has_more", false),
            nextCursor = obj.optNullableString("next_cursor"),
            meaningStatus = obj.optNullableString("meaning_status"),
            meaningNote = obj.optNullableString("meaning_note"),
        )
    }

    fun parseInboxItem(json: String): InboxItem = parseInboxItem(JSONObject(json))

    fun parseInboxItem(obj: JSONObject): InboxItem {
        val actorObj = if (obj.has("actor") && !obj.isNull("actor")) obj.getJSONObject("actor") else null
        val actor = actorObj?.let {
            InboxActor(
                kind = it.optString("kind", ""),
                name = it.optString("name", ""),
            )
        }
        val membersArr = if (obj.has("handful_members") && !obj.isNull("handful_members")) {
            obj.optJSONArray("handful_members")
        } else {
            null
        }
        val handfulMembers = if (membersArr != null) {
            buildList(membersArr.length()) {
                for (i in 0 until membersArr.length()) {
                    val m = membersArr.optJSONObject(i) ?: continue
                    val memberItemObj = if (m.has("item") && !m.isNull("item")) m.getJSONObject("item") else null
                    add(
                        HandfulMember(
                            itemId = m.getString("item_id"),
                            shortId = m.optString("short_id", ""),
                            role = m.optNullableString("role"),
                            status = m.optString("status", "missing"),
                            item = memberItemObj?.let(::parseInboxItem),
                        ),
                    )
                }
            }
        } else {
            emptyList()
        }
        return InboxItem(
            id = obj.getString("id"),
            shortId = obj.optString("short_id", ""),
            kind = obj.optString("kind", "text"),
            title = obj.optNullableString("title"),
            previewText = obj.optString("preview_text", ""),
            text = obj.optNullableString("text"),
            truncated = obj.optBoolean("truncated", false),
            mime = obj.optNullableString("mime") ?: "application/octet-stream",
            byteSize = obj.optLong("byte_size", 0L),
            sourceApp = obj.optNullableString("source_app"),
            site = obj.optNullableString("site"),
            sourceUrl = obj.optNullableString("source_url"),
            fromDevice = obj.optNullableString("from_device"),
            actor = actor,
            isSaved = obj.optBoolean("is_saved", false),
            hasThumbnail = obj.optBoolean("has_thumbnail", false),
            presence = obj.optString("presence", "here"),
            createdAtMs = obj.optLong("created_at_ms", 0L),
            updatedAtMs = obj.optLong("updated_at_ms", 0L),
            matchSource = obj.optNullableString("match_source"),
            score = obj.optNullableDouble("score"),
            handfulMembers = handfulMembers,
        )
    }

    fun parseTriggerResponse(json: String): TriggerResponse {
        val obj = JSONObject(json)
        return TriggerResponse(
            recorded = if (obj.has("recorded") && !obj.isNull("recorded")) {
                obj.optBoolean("recorded", true)
            } else {
                true
            },
            listenerNotified = obj.optBoolean("listener_notified", false),
            activeListeners = obj.optTriggerListeners("active_listeners"),
            activeListenerCount = obj.optNullableInt("active_listener_count"),
        )
    }

    fun parsePostClipResponse(json: String): PostClipResponse {
        val obj = JSONObject(json)
        val itemObj = obj.getJSONObject("item")
        val fullItem = if (itemObj.has("preview_text") || itemObj.has("created_at_ms")) {
            parseInboxItem(itemObj)
        } else {
            null
        }
        return PostClipResponse(
            item = fullItem,
            id = itemObj.getString("id"),
            shortId = itemObj.optString("short_id", ""),
            kind = itemObj.optString("kind", "text"),
            byteSize = itemObj.optLong("byte_size", 0L),
            deduplicated = obj.optBoolean("deduplicated", false),
            listenerNotified = obj.optBoolean("listener_notified", false),
        )
    }

    fun parseBatchClipResponse(json: String): List<String> {
        val obj = JSONObject(json)
        val arr = obj.optJSONArray("items") ?: JSONArray()
        val ids = ArrayList<String>(arr.length())
        for (i in 0 until arr.length()) {
            val entry = arr.getJSONObject(i)
            if (entry.has("item") && !entry.isNull("item")) {
                ids.add(entry.getJSONObject("item").getString("id"))
            }
        }
        return ids
    }

    fun parseHandoffOffer(json: String): HandoffOffer {
        val obj = JSONObject(json)
        return HandoffOffer(
            offerId = obj.getString("offer_id"),
            itemId = obj.getString("item_id"),
            fromDevice = obj.optString("from_device", ""),
            toDevice = obj.optString("to_device", ""),
            status = obj.optString("status", "pending"),
            createdAtMs = obj.optLong("created_at_ms", 0L),
            updatedAtMs = obj.optLong("updated_at_ms", 0L),
            expiresAtMs = obj.optLong("expires_at_ms", 0L),
        )
    }

    fun parseSseEvent(eventType: String?, sseId: String?, data: String): SseEvent? {
        val trimmed = data.trim()
        if (trimmed.isEmpty()) return null
        val obj = JSONObject(trimmed)
        val seq = obj.optNullableLong("seq") ?: sseId?.trim()?.toLongOrNull()
        val resolvedType = eventType?.trim()?.takeIf { it.isNotEmpty() }
            ?: obj.optNullableString("kind")
            ?: "event"
        return SseEvent(
            seq = seq,
            eventType = resolvedType,
            eventId = obj.optNullableString("event_id"),
            itemId = obj.optNullableString("item_id"),
            source = obj.optNullableString("source"),
            actorName = obj.optNullableString("actor_name"),
            deviceId = obj.optNullableString("device_id"),
            atMs = obj.optNullableLong("at_ms"),
            currentSeq = obj.optNullableLong("current_seq"),
        )
    }

    private fun JSONObject.optNullableString(key: String): String? =
        if (!has(key) || isNull(key)) null else getString(key)

    private fun JSONObject.optNullableLong(key: String): Long? =
        if (!has(key) || isNull(key)) null else getLong(key)

    private fun JSONObject.optNullableInt(key: String): Int? =
        if (!has(key) || isNull(key)) null else getInt(key)

    private fun JSONObject.optNullableDouble(key: String): Double? =
        if (!has(key) || isNull(key)) null else getDouble(key)

    private fun JSONObject.optTriggerListeners(key: String): List<TriggerListenerInfo> {
        if (!has(key) || isNull(key)) return emptyList()
        val arr = optJSONArray(key) ?: return emptyList()
        val out = ArrayList<TriggerListenerInfo>(arr.length())
        for (i in 0 until arr.length()) {
            val entry = arr.optJSONObject(i) ?: continue
            val name = entry.optNullableString("name")?.trim()?.takeIf { it.isNotEmpty() } ?: continue
            val actionsArr = if (entry.has("actions") && !entry.isNull("actions")) {
                entry.optJSONArray("actions")
            } else {
                null
            }
            val actions = if (actionsArr != null) {
                buildList(actionsArr.length()) {
                    for (j in 0 until actionsArr.length()) {
                        val action = actionsArr.optString(j, "").trim()
                        if (action.isNotEmpty()) add(action)
                    }
                }
            } else {
                emptyList()
            }
            out.add(TriggerListenerInfo(name = name, actions = actions))
        }
        return out
    }

    private fun JSONObject.optStringSet(key: String): Set<String> {
        if (!has(key) || isNull(key)) return emptySet()
        val arr = optJSONArray(key) ?: return emptySet()
        val out = LinkedHashSet<String>(arr.length())
        for (i in 0 until arr.length()) {
            val value = arr.optString(i, "")
            if (value.isNotEmpty()) out.add(value)
        }
        return out
    }
}
