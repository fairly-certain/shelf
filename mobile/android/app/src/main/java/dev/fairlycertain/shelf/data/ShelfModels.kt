package dev.fairlycertain.shelf.data

import org.json.JSONArray
import org.json.JSONObject
import uniffi.shelf_mobile_ffi.parseBatchClipResponseJson
import uniffi.shelf_mobile_ffi.parseHandoffOfferJson
import uniffi.shelf_mobile_ffi.parseInboxItemJson
import uniffi.shelf_mobile_ffi.parseMeResponseJson
import uniffi.shelf_mobile_ffi.parseNowResponseJson
import uniffi.shelf_mobile_ffi.parsePostClipResponseJson
import uniffi.shelf_mobile_ffi.parseSearchResponseJson
import uniffi.shelf_mobile_ffi.parseSseEventJson
import uniffi.shelf_mobile_ffi.parseTriggerResponseJson
import java.util.UUID
import uniffi.shelf_mobile_ffi.HandfulMember as FfiHandfulMember
import uniffi.shelf_mobile_ffi.HandfulMemberItem as FfiHandfulMemberItem
import uniffi.shelf_mobile_ffi.HandoffOffer as FfiHandoffOffer
import uniffi.shelf_mobile_ffi.InboxActor as FfiInboxActor
import uniffi.shelf_mobile_ffi.InboxItem as FfiInboxItem
import uniffi.shelf_mobile_ffi.MeResponse as FfiMeResponse
import uniffi.shelf_mobile_ffi.NowResponse as FfiNowResponse
import uniffi.shelf_mobile_ffi.PostClipResponse as FfiPostClipResponse
import uniffi.shelf_mobile_ffi.SearchResponse as FfiSearchResponse
import uniffi.shelf_mobile_ffi.SseEvent as FfiSseEvent
import uniffi.shelf_mobile_ffi.TriggerListenerInfo as FfiTriggerListenerInfo
import uniffi.shelf_mobile_ffi.TriggerResponse as FfiTriggerResponse

data class ShelfHostEndpoint(
    val baseUrl: String,
    val token: String,
    val deviceName: String = "",
    val capabilities: Set<String> = emptySet(),
    val maxAgeSecs: Long? = 86_400L,
    val lastEventSeq: Long = 0L,
    val pairingId: String = UUID.randomUUID().toString(),
) {
    fun hasCapability(capability: String): Boolean = capabilities.contains(capability)
}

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
    val backupHosts: List<ShelfHostEndpoint> = emptyList(),
) {
    fun hasCapability(capability: String): Boolean = capabilities.contains(capability)

    fun activeHost(): ShelfHostEndpoint = ShelfHostEndpoint(
        baseUrl = baseUrl,
        token = token,
        deviceName = deviceName,
        capabilities = capabilities,
        maxAgeSecs = maxAgeSecs,
        lastEventSeq = lastEventSeq,
        pairingId = pairingId,
    )

    fun allHosts(): List<ShelfHostEndpoint> {
        val seen = LinkedHashSet<String>()
        val result = ArrayList<ShelfHostEndpoint>(1 + backupHosts.size)
        val active = activeHost()
        seen.add(HostHealthTracker.normalizeHostUrl(active.baseUrl))
        result.add(active)
        for (backup in backupHosts) {
            val key = HostHealthTracker.normalizeHostUrl(backup.baseUrl)
            if (key.isNotEmpty() && seen.add(key)) {
                result.add(backup)
            }
        }
        return result
    }

    fun hasPairingId(id: String): Boolean =
        id.isNotBlank() && allHosts().any { it.pairingId == id }

    fun forHost(endpoint: ShelfHostEndpoint): ShelfConfig = copy(
        baseUrl = endpoint.baseUrl,
        token = endpoint.token,
        deviceName = endpoint.deviceName,
        capabilities = endpoint.capabilities,
        maxAgeSecs = endpoint.maxAgeSecs,
        lastEventSeq = endpoint.lastEventSeq,
        pairingId = endpoint.pairingId,
    )

    fun withEndpoint(endpoint: ShelfHostEndpoint, makeActive: Boolean = false): ShelfConfig {
        val targetKey = HostHealthTracker.normalizeHostUrl(endpoint.baseUrl)
        val activeKey = HostHealthTracker.normalizeHostUrl(baseUrl)
        if (targetKey == activeKey) {
            return copy(
                baseUrl = endpoint.baseUrl,
                token = endpoint.token,
                deviceName = endpoint.deviceName,
                capabilities = endpoint.capabilities,
                maxAgeSecs = endpoint.maxAgeSecs,
                lastEventSeq = endpoint.lastEventSeq,
                pairingId = endpoint.pairingId,
            )
        }
        val remainingBackups = backupHosts.filterNot {
            HostHealthTracker.normalizeHostUrl(it.baseUrl) == targetKey
        }
        return if (makeActive) {
            copy(
                baseUrl = endpoint.baseUrl,
                token = endpoint.token,
                deviceName = endpoint.deviceName,
                capabilities = endpoint.capabilities,
                maxAgeSecs = endpoint.maxAgeSecs,
                lastEventSeq = endpoint.lastEventSeq,
                pairingId = endpoint.pairingId,
                backupHosts = listOf(activeHost()) + remainingBackups,
            )
        } else {
            copy(backupHosts = remainingBackups + endpoint)
        }
    }

    fun withActiveHost(targetBaseUrl: String): ShelfConfig {
        val targetKey = HostHealthTracker.normalizeHostUrl(targetBaseUrl)
        if (targetKey == HostHealthTracker.normalizeHostUrl(baseUrl)) return this
        val target = backupHosts.firstOrNull {
            HostHealthTracker.normalizeHostUrl(it.baseUrl) == targetKey
        } ?: return this
        val remaining = backupHosts.filterNot {
            HostHealthTracker.normalizeHostUrl(it.baseUrl) == targetKey
        }
        return copy(
            baseUrl = target.baseUrl,
            token = target.token,
            deviceName = target.deviceName,
            capabilities = target.capabilities,
            maxAgeSecs = target.maxAgeSecs,
            lastEventSeq = target.lastEventSeq,
            pairingId = target.pairingId,
            backupHosts = listOf(activeHost()) + remaining,
        )
    }

    fun withoutHost(targetBaseUrl: String): ShelfConfig? {
        val targetKey = HostHealthTracker.normalizeHostUrl(targetBaseUrl)
        if (targetKey == HostHealthTracker.normalizeHostUrl(baseUrl)) {
            val next = backupHosts.firstOrNull() ?: return null
            return copy(
                baseUrl = next.baseUrl,
                token = next.token,
                deviceName = next.deviceName,
                capabilities = next.capabilities,
                maxAgeSecs = next.maxAgeSecs,
                lastEventSeq = next.lastEventSeq,
                pairingId = next.pairingId,
                backupHosts = backupHosts.drop(1),
            )
        }
        return copy(
            backupHosts = backupHosts.filterNot {
                HostHealthTracker.normalizeHostUrl(it.baseUrl) == targetKey
            },
        )
    }

    fun withUpdatedHost(
        targetBaseUrl: String,
        transform: (ShelfHostEndpoint) -> ShelfHostEndpoint,
    ): ShelfConfig {
        val targetKey = HostHealthTracker.normalizeHostUrl(targetBaseUrl)
        if (targetKey == HostHealthTracker.normalizeHostUrl(baseUrl)) {
            val updated = transform(activeHost())
            return copy(
                baseUrl = updated.baseUrl,
                token = updated.token,
                deviceName = updated.deviceName,
                capabilities = updated.capabilities,
                maxAgeSecs = updated.maxAgeSecs,
                lastEventSeq = updated.lastEventSeq,
                pairingId = updated.pairingId,
            )
        }
        return copy(
            backupHosts = backupHosts.map { backup ->
                if (HostHealthTracker.normalizeHostUrl(backup.baseUrl) == targetKey) {
                    transform(backup)
                } else {
                    backup
                }
            },
        )
    }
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
    val inReplyTo: String? = null,
    val autoCopyEligible: Boolean = true,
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
    val seq: Long? = null,
    val eventId: String? = null,
    val requestId: String? = null,
    val deduplicated: Boolean = false,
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

internal fun FfiInboxActor.toApp(): InboxActor = InboxActor(
    kind = kind,
    name = name,
)

internal fun FfiHandfulMemberItem.toApp(): InboxItem = InboxItem(
    id = id,
    shortId = shortId,
    kind = kind,
    title = title,
    previewText = previewText,
    text = text,
    truncated = truncated,
    mime = mime,
    byteSize = byteSize,
    sourceApp = sourceApp,
    site = site,
    sourceUrl = sourceUrl,
    fromDevice = fromDevice,
    actor = actor?.toApp(),
    inReplyTo = inReplyTo,
    autoCopyEligible = autoCopyEligible,
    isSaved = isSaved,
    hasThumbnail = hasThumbnail,
    presence = presence,
    createdAtMs = createdAtMs,
    updatedAtMs = updatedAtMs,
    matchSource = matchSource,
    score = score,
    handfulMembers = emptyList(),
)

internal fun FfiHandfulMember.toApp(): HandfulMember = HandfulMember(
    itemId = itemId,
    shortId = shortId,
    role = role,
    status = status,
    item = item?.toApp(),
)

internal fun FfiInboxItem.toApp(): InboxItem = InboxItem(
    id = id,
    shortId = shortId,
    kind = kind,
    title = title,
    previewText = previewText,
    text = text,
    truncated = truncated,
    mime = mime,
    byteSize = byteSize,
    sourceApp = sourceApp,
    site = site,
    sourceUrl = sourceUrl,
    fromDevice = fromDevice,
    actor = actor?.toApp(),
    inReplyTo = inReplyTo,
    autoCopyEligible = autoCopyEligible,
    isSaved = isSaved,
    hasThumbnail = hasThumbnail,
    presence = presence,
    createdAtMs = createdAtMs,
    updatedAtMs = updatedAtMs,
    matchSource = matchSource,
    score = score,
    handfulMembers = handfulMembers.map { it.toApp() },
)

internal fun FfiTriggerListenerInfo.toApp(): TriggerListenerInfo = TriggerListenerInfo(
    name = name,
    actions = actions,
)

internal fun FfiTriggerResponse.toApp(): TriggerResponse = TriggerResponse(
    recorded = recorded,
    seq = seq,
    eventId = eventId,
    requestId = requestId,
    deduplicated = deduplicated,
    listenerNotified = listenerNotified,
    activeListeners = activeListeners.map { it.toApp() },
    activeListenerCount = activeListenerCount,
)

internal fun FfiMeResponse.toApp(): MeResponse = MeResponse(
    device = device,
    scope = scope,
    capabilities = capabilities.toCollection(LinkedHashSet()),
    maxAgeSecs = maxAgeSecs,
    triggerListeners = triggerListeners?.map { it.toApp() },
)

internal fun FfiNowResponse.toApp(): NowResponse = NowResponse(
    device = device,
    scope = scope,
    capabilities = capabilities.toCollection(LinkedHashSet()),
    item = item?.toApp(),
)

internal fun FfiSearchResponse.toApp(): SearchResponse = SearchResponse(
    count = count,
    items = items.map { it.toApp() },
    hasMore = hasMore,
    nextCursor = nextCursor,
    meaningStatus = meaningStatus,
    meaningNote = meaningNote,
)

internal fun FfiPostClipResponse.toApp(): PostClipResponse = PostClipResponse(
    item = item?.toApp(),
    id = id,
    shortId = shortId,
    kind = kind,
    byteSize = byteSize,
    deduplicated = deduplicated,
    listenerNotified = listenerNotified,
)

internal fun FfiHandoffOffer.toApp(): HandoffOffer = HandoffOffer(
    offerId = offerId,
    itemId = itemId,
    fromDevice = fromDevice,
    toDevice = toDevice,
    status = status,
    createdAtMs = createdAtMs,
    updatedAtMs = updatedAtMs,
    expiresAtMs = expiresAtMs,
)

internal fun FfiSseEvent.toApp(): SseEvent = SseEvent(
    seq = seq,
    eventType = eventType,
    eventId = eventId,
    itemId = itemId,
    source = source,
    actorName = actorName,
    deviceId = deviceId,
    atMs = atMs,
    currentSeq = currentSeq,
)

internal fun InboxActor.toFfi(): FfiInboxActor = FfiInboxActor(
    kind = kind,
    name = name,
)

internal fun InboxItem.toFfiMemberItem(): FfiHandfulMemberItem = FfiHandfulMemberItem(
    id = id,
    shortId = shortId,
    kind = kind,
    title = title,
    previewText = previewText,
    text = text,
    truncated = truncated,
    mime = mime,
    byteSize = byteSize,
    sourceApp = sourceApp,
    site = site,
    sourceUrl = sourceUrl,
    fromDevice = fromDevice,
    actor = actor?.toFfi(),
    inReplyTo = inReplyTo,
    autoCopyEligible = autoCopyEligible,
    isSaved = isSaved,
    hasThumbnail = hasThumbnail,
    presence = presence,
    createdAtMs = createdAtMs,
    updatedAtMs = updatedAtMs,
    matchSource = matchSource,
    score = score,
)

internal fun HandfulMember.toFfi(): FfiHandfulMember = FfiHandfulMember(
    itemId = itemId,
    shortId = shortId,
    role = role,
    status = status,
    item = item?.toFfiMemberItem(),
)

internal fun InboxItem.toFfi(): FfiInboxItem = FfiInboxItem(
    id = id,
    shortId = shortId,
    kind = kind,
    title = title,
    previewText = previewText,
    text = text,
    truncated = truncated,
    mime = mime,
    byteSize = byteSize,
    sourceApp = sourceApp,
    site = site,
    sourceUrl = sourceUrl,
    fromDevice = fromDevice,
    actor = actor?.toFfi(),
    inReplyTo = inReplyTo,
    autoCopyEligible = autoCopyEligible,
    isSaved = isSaved,
    hasThumbnail = hasThumbnail,
    presence = presence,
    createdAtMs = createdAtMs,
    updatedAtMs = updatedAtMs,
    matchSource = matchSource,
    score = score,
    handfulMembers = handfulMembers.map { it.toFfi() },
)

internal fun TriggerListenerInfo.toFfi(): FfiTriggerListenerInfo = FfiTriggerListenerInfo(
    name = name,
    actions = actions,
)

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
        if (config.backupHosts.isNotEmpty()) {
            val backups = JSONArray()
            for (backup in config.backupHosts) {
                val entry = JSONObject()
                entry.put("base_url", backup.baseUrl)
                entry.put("token", backup.token)
                entry.put("device_name", backup.deviceName)
                entry.put("capabilities", JSONArray(backup.capabilities.sorted()))
                if (backup.maxAgeSecs != null) {
                    entry.put("max_age_secs", backup.maxAgeSecs)
                } else {
                    entry.put("max_age_secs", JSONObject.NULL)
                }
                entry.put("last_event_seq", backup.lastEventSeq)
                entry.put("pairing_id", backup.pairingId)
                backups.put(entry)
            }
            obj.put("backup_hosts", backups)
        }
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
        val baseUrl = obj.getString("base_url")
        val primaryKey = HostHealthTracker.normalizeHostUrl(baseUrl)
        val seenKeys = LinkedHashSet<String>().apply { add(primaryKey) }
        val backupHosts = buildList {
            val arr = obj.optJSONArray("backup_hosts")
            if (arr != null) {
                for (i in 0 until arr.length()) {
                    val entry = arr.optJSONObject(i) ?: continue
                    val backupUrl = entry.optNullableString("base_url")?.takeIf { it.isNotBlank() } ?: continue
                    val backupToken = entry.optNullableString("token")?.takeIf { it.isNotBlank() } ?: continue
                    val key = HostHealthTracker.normalizeHostUrl(backupUrl)
                    if (!seenKeys.add(key)) continue
                    add(
                        ShelfHostEndpoint(
                            baseUrl = backupUrl,
                            token = backupToken,
                            deviceName = entry.optString("device_name", ""),
                            capabilities = entry.optStringSet("capabilities"),
                            maxAgeSecs = entry.optNullableLong("max_age_secs"),
                            lastEventSeq = entry.optLong("last_event_seq", 0L),
                            pairingId = entry.optNullableString("pairing_id")
                                ?.takeIf { it.isNotBlank() }
                                ?: UUID.randomUUID().toString(),
                        ),
                    )
                }
            }
        }
        return ShelfConfig(
            baseUrl = baseUrl,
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
            backupHosts = backupHosts,
        )
    }

    fun parseMeResponse(json: String): MeResponse = parseMeResponseJson(json).toApp()

    fun parseNowResponse(json: String): NowResponse = parseNowResponseJson(json).toApp()

    fun parseSearchResponse(json: String): SearchResponse = parseSearchResponseJson(json).toApp()

    fun parseInboxItem(json: String): InboxItem = parseInboxItemJson(json).toApp()

    fun parseInboxItem(obj: JSONObject): InboxItem = parseInboxItem(obj.toString())

    fun parseTriggerResponse(json: String): TriggerResponse = parseTriggerResponseJson(json).toApp()

    fun parsePostClipResponse(json: String): PostClipResponse = parsePostClipResponseJson(json).toApp()

    fun parseBatchClipResponse(json: String): List<String> = parseBatchClipResponseJson(json)

    fun parseHandoffOffer(json: String): HandoffOffer = parseHandoffOfferJson(json).toApp()

    fun parseSseEvent(eventType: String?, sseId: String?, data: String): SseEvent? =
        parseSseEventJson(eventType, sseId, data)?.toApp()

    private fun JSONObject.optNullableString(key: String): String? =
        if (!has(key) || isNull(key)) null else getString(key)

    private fun JSONObject.optNullableLong(key: String): Long? =
        if (!has(key) || isNull(key)) null else getLong(key)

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
