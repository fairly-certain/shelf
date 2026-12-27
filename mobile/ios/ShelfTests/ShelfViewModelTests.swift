import Foundation
@testable import Shelf
import ShelfMobileFFI
import XCTest

private final class FakeSseStreamHandle: SseStreamHandle, @unchecked Sendable {
    private let lock = NSLock()
    private var cancelledFlag = false

    init() {
        super.init(noHandle: .init())
    }

    required init(unsafeFromHandle handle: UInt64) {
        super.init(unsafeFromHandle: handle)
    }

    override func cancel() {
        lock.withLock { cancelledFlag = true }
    }

    override func isCancelled() -> Bool {
        lock.withLock { cancelledFlag }
    }
}

private final class FakePasteboard: PasteboardAccessing {
    var changeCount = 1
    var storedText: String? = "initial"

    var readableString: String? { storedText }

    func setLocalText(_ text: String) {
        storedText = text
        changeCount += 1
    }

    func setLocalPng(_ data: Data) {
        storedText = nil
        changeCount += 1
    }
}

private final class FakeShelfClient: ShelfInboxClientProtocol, @unchecked Sendable {
    private let lock = NSLock()

    var meHandler: @Sendable (String, String) throws -> MeResponse = { _, _ in
        MeResponse(
            device: "Test Device",
            scope: "read-write",
            capabilities: ["clip:write", "now:read", "search:read", "events:subscribe", "trigger", "handoff:offer"],
            maxAgeSecs: 86_400,
            triggerListeners: [TriggerListenerInfo(name: "claude", actions: ["ask_agent"])]
        )
    }
    var nowHandler: @Sendable (String, String) throws -> NowResponse = { _, _ in
        NowResponse(device: "Test Device", scope: "read-write", capabilities: [], item: nil)
    }
    var searchHandler: @Sendable (String, String, String, String?, String, Int32, String?) throws -> SearchResponse = { _, _, _, _, _, _, _ in
        SearchResponse(count: 0, items: [], hasMore: false, nextCursor: nil, meaningStatus: "ok", meaningNote: nil)
    }
    var getItemHandler: @Sendable (String, String, String) throws -> InboxItem = { _, _, _ in
        throw MobileError.NotFound(errorCode: "not_found", detail: "missing")
    }
    var triggerHandler: @Sendable (String, String, String, String?, String?, Bool, String?) throws -> TriggerResponse = { _, _, _, _, _, _, _ in
        TriggerResponse(recorded: false, seq: nil, eventId: nil, requestId: nil, deduplicated: false, listenerNotified: false, activeListeners: [], activeListenerCount: 0)
    }
    var postTextHandler: @Sendable (String, String, String, String?, String?, Bool, String) throws -> PostClipResponse = { _, _, text, _, _, _, _ in
        PostClipResponse(
            item: nil,
            id: "posted-1",
            shortId: "post-1",
            kind: "text",
            byteSize: Int64(text.utf8.count),
            deduplicated: false,
            listenerNotified: false
        )
    }
    var lastStreamHandle: FakeSseStreamHandle?
    var lastCallback: SseEventCallback?
    var openStreamCount = 0

    func getMe(baseUrl: String, token: String, cancelToken: RequestCancelToken?) throws -> MeResponse {
        try meHandler(baseUrl, token)
    }

    func getNow(baseUrl: String, token: String, cancelToken: RequestCancelToken?) throws -> NowResponse {
        try nowHandler(baseUrl, token)
    }

    func search(baseUrl: String, token: String, query: String, kind: String?, mode: String, limit: Int32, cursor: String?, cancelToken: RequestCancelToken?) throws -> SearchResponse {
        try searchHandler(baseUrl, token, query, kind, mode, limit, cursor)
    }

    func getItem(baseUrl: String, token: String, itemId: String, cancelToken: RequestCancelToken?) throws -> InboxItem {
        try getItemHandler(baseUrl, token, itemId)
    }

    func getRawBytes(baseUrl: String, token: String, itemId: String, cancelToken: RequestCancelToken?) throws -> RawClipData {
        throw MobileError.NotFound(errorCode: "not_found", detail: "missing")
    }

    func getThumbBytes(baseUrl: String, token: String, itemId: String, cancelToken: RequestCancelToken?) throws -> Data {
        throw MobileError.NotFound(errorCode: "not_found", detail: "missing")
    }

    func openEventsStream(baseUrl: String, token: String, lastEventId: Int64?, callback: SseEventCallback) throws -> SseStreamHandle {
        let handle = FakeSseStreamHandle()
        lock.withLock {
            openStreamCount += 1
            lastStreamHandle = handle
            lastCallback = callback
        }
        return handle
    }

    func postBatchClips(baseUrl: String, token: String, items: [BatchClipEntry], idempotencyKey: String, cancelToken: RequestCancelToken?) throws -> [String] {
        []
    }

    func postHandoff(baseUrl: String, token: String, itemId: String, toDevice: String, ttlSecs: Int32, cancelToken: RequestCancelToken?) throws -> HandoffOffer {
        throw MobileError.ServerError(status: 500, errorCode: nil, detail: "unused")
    }

    func postImageClip(baseUrl: String, token: String, bytes: Data, mime: String, filename: String, title: String?, urlField: String?, idempotencyKey: String, cancelToken: RequestCancelToken?) throws -> PostClipResponse {
        throw MobileError.ServerError(status: 500, errorCode: nil, detail: "unused")
    }

    func postTextClip(baseUrl: String, token: String, text: String, title: String?, urlField: String?, save: Bool, idempotencyKey: String, cancelToken: RequestCancelToken?) throws -> PostClipResponse {
        try postTextHandler(baseUrl, token, text, title, urlField, save, idempotencyKey)
    }

    func postTrigger(baseUrl: String, token: String, action: String, itemId: String?, detail: String?, requireListener: Bool, requestId: String?, cancelToken: RequestCancelToken?) throws -> TriggerResponse {
        try triggerHandler(baseUrl, token, action, itemId, detail, requireListener, requestId)
    }
}

private func makeItem(
    id: String,
    kind: String = "text",
    previewText: String = "preview",
    text: String? = "full text",
    truncated: Bool = false,
    sourceUrl: String? = nil,
    presence: String = "here"
) -> InboxItem {
    InboxItem(
        id: id,
        shortId: String(id.prefix(8)),
        kind: kind,
        title: "Title \(id)",
        previewText: previewText,
        text: text,
        truncated: truncated,
        mime: kind == "link" ? "text/uri-list" : "text/plain",
        byteSize: Int64((text ?? previewText).utf8.count),
        sourceApp: "Notes",
        site: nil,
        sourceUrl: sourceUrl,
        fromDevice: "MacBook",
        actor: InboxActor(kind: "human", name: "MacBook"),
        inReplyTo: nil,
        autoCopyEligible: true,
        isSaved: false,
        hasThumbnail: false,
        presence: presence,
        createdAtMs: 1_000,
        updatedAtMs: 1_000,
        matchSource: nil,
        score: nil,
        handfulMembers: []
    )
}

@MainActor
final class ShelfViewModelTests: XCTestCase {
    private var suiteName: String!
    private var defaults: UserDefaults!
    private var tempDir: URL!

    override func setUp() {
        super.setUp()
        suiteName = "dev.fairlycertain.shelf.tests.\(UUID().uuidString)"
        defaults = UserDefaults(suiteName: suiteName)!
        tempDir = FileManager.default.temporaryDirectory
            .appendingPathComponent("shelf-vm-test-\(UUID().uuidString)", isDirectory: true)
    }

    override func tearDown() {
        defaults.removePersistentDomain(forName: suiteName)
        try? FileManager.default.removeItem(at: tempDir)
        super.tearDown()
    }

    private func makeViewModel(
        client: FakeShelfClient,
        tokenStore: InMemoryTokenStore = InMemoryTokenStore(),
        pasteboard: FakePasteboard = FakePasteboard(),
        seedConfig: ShelfConfig? = nil
    ) -> (ShelfViewModel, RecentClipsCache, ShelfConfigStore) {
        let configStore = ShelfConfigStore(defaults: defaults, key: "config")
        if let seedConfig { configStore.save(seedConfig) }
        let cache = RecentClipsCache(fileURL: tempDir.appendingPathComponent("recent_clips_v1.json"))
        let vm = ShelfViewModel(
            demoMode: false,
            configStore: configStore,
            tokenStore: tokenStore,
            recentClipsCache: cache,
            client: client,
            pasteboard: pasteboard,
            autoStart: false
        )
        return (vm, cache, configStore)
    }

    func testRepairWipesPriorStateDetailUndoAndCancelsPreviousStream() async {
        let client = FakeShelfClient()
        let hostA = "https://host-a.example.ts.net:8445"
        let hostB = "https://host-b.example.ts.net:8445"
        let tokenStore = InMemoryTokenStore(initialToken: "shf_host_a")
        let pasteboard = FakePasteboard()
        let itemA = makeItem(id: "host-a-item", text: "secret from A")
        let (vm, cache, _) = makeViewModel(
            client: client,
            tokenStore: tokenStore,
            pasteboard: pasteboard,
            seedConfig: ShelfConfig(baseUrl: hostA, deviceName: "Phone", capabilities: ["events:subscribe", "now:read", "search:read"])
        )
        cache.save([
            CachedClipSummary(
                id: "host-a-item",
                shortId: "host-a-i",
                kind: "text",
                title: "A",
                previewText: "secret from A",
                sourceLabel: "MacA",
                isAgent: false,
                isSaved: false,
                updatedAtMs: 1_000
            ),
        ], forBaseUrl: hostA)
        vm.nowItem = itemA
        vm.selectedItem = itemA
        vm.searchItems = [itemA]
        vm.copyText("copied A", itemId: "host-a-item")
        XCTAssertTrue(vm.canUndoLastCopy)

        vm.startSseStream()
        let streamA = client.lastStreamHandle
        XCTAssertNotNil(streamA)

        // Host B lacks events:subscribe so no new stream opens.
        client.meHandler = { url, _ in
            if url == hostB {
                return MeResponse(
                    device: "Phone B",
                    scope: "read-write",
                    capabilities: ["now:read", "search:read"],
                    maxAgeSecs: 86_400,
                    triggerListeners: []
                )
            }
            throw MobileError.Unauthorized(errorCode: "unauthorized", detail: "wrong host")
        }

        let genBefore = vm.pairingGeneration
        await vm.pair(rawInput: "\(hostB)#token=shf_host_b")

        XCTAssertGreaterThan(vm.pairingGeneration, genBefore)
        XCTAssertEqual(streamA?.isCancelled(), true)
        XCTAssertEqual(vm.config?.baseUrl, hostB)
        XCTAssertNil(vm.nowItem)
        XCTAssertNil(vm.selectedItem)
        XCTAssertTrue(vm.searchItems.isEmpty)
        XCTAssertFalse(vm.canUndoLastCopy)
        XCTAssertTrue(cache.load(forBaseUrl: hostA).isEmpty)
        XCTAssertTrue(cache.load(forBaseUrl: hostB).isEmpty)
        XCTAssertEqual(try? tokenStore.loadToken(), "shf_host_b")
    }

    private func waitForSignal(_ semaphore: DispatchSemaphore, timeoutSeconds: TimeInterval = 2.0) async {
        await withCheckedContinuation { continuation in
            DispatchQueue.global(qos: .userInitiated).async {
                _ = semaphore.wait(timeout: .now() + timeoutSeconds)
                continuation.resume()
            }
        }
    }

    func testDisconnectIncrementsGenerationAndDropsLateAsyncResults() async {
        let client = FakeShelfClient()
        let entered = DispatchSemaphore(value: 0)
        let release = DispatchSemaphore(value: 0)
        client.nowHandler = { _, _ in
            entered.signal()
            release.wait()
            return NowResponse(
                device: "Phone",
                scope: "read-write",
                capabilities: ["now:read"],
                item: makeItem(id: "late-item", text: "should be dropped")
            )
        }
        let tokenStore = InMemoryTokenStore(initialToken: "shf_tok")
        let (vm, _, _) = makeViewModel(
            client: client,
            tokenStore: tokenStore,
            seedConfig: ShelfConfig(baseUrl: "https://host-a.example.ts.net:8445", deviceName: "Phone", capabilities: ["now:read"])
        )

        let genBefore = vm.pairingGeneration
        let fetchTask = Task { await vm.refreshNow() }
        await waitForSignal(entered)

        XCTAssertTrue(vm.disconnect())
        XCTAssertGreaterThan(vm.pairingGeneration, genBefore)
        release.signal()
        await fetchTask.value

        XCTAssertNil(vm.nowItem)
        XCTAssertNil(vm.config)
        XCTAssertNil(try? tokenStore.loadToken())
    }

    func testDeepLinkSetsPendingConfirmationWithoutOverwritingCredentials() async {
        let client = FakeShelfClient()
        let hostA = "https://host-a.example.ts.net:8445"
        let hostB = "https://host-b.example.ts.net:8445"
        let tokenStore = InMemoryTokenStore(initialToken: "shf_host_a")
        let (vm, _, _) = makeViewModel(
            client: client,
            tokenStore: tokenStore,
            seedConfig: ShelfConfig(baseUrl: hostA, deviceName: "Phone", capabilities: [])
        )

        let deepLink = URL(string: "shelf://inbox?url=\(hostB.addingPercentEncoding(withAllowedCharacters: .urlQueryAllowed)!)#token=shf_host_b")!
        await vm.handleIncomingURL(deepLink)

        XCTAssertNotNil(vm.pendingPairingConfirmation)
        XCTAssertEqual(vm.pendingPairingConfirmation?.credentials.baseUrl, hostB)
        XCTAssertEqual(vm.pendingPairingConfirmation?.existingHost?.displayName, friendlyHostDisplay(baseUrl: hostA).displayName)
        // Must NOT overwrite existing host until confirmed.
        XCTAssertEqual(vm.config?.baseUrl, hostA)
        XCTAssertEqual(try? tokenStore.loadToken(), "shf_host_a")

        vm.cancelPendingPairing()
        XCTAssertNil(vm.pendingPairingConfirmation)
        XCTAssertEqual(vm.config?.baseUrl, hostA)
    }

    func testOfflineFilterSwitchAdvancesSearchGenerationAndNarrowsImmediately() async {
        let client = FakeShelfClient()
        let entered = DispatchSemaphore(value: 0)
        let release = DispatchSemaphore(value: 0)
        let textItem = makeItem(id: "t1", kind: "text", previewText: "plain note")
        let linkItem = makeItem(id: "l1", kind: "link", previewText: "https://example.com", text: "https://example.com", sourceUrl: "https://example.com")

        client.searchHandler = { _, _, _, _, _, _, _ in
            entered.signal()
            release.wait()
            return SearchResponse(count: 2, items: [textItem, linkItem], hasMore: false, nextCursor: nil, meaningStatus: "ok", meaningNote: nil)
        }

        let (vm, _, _) = makeViewModel(
            client: client,
            tokenStore: InMemoryTokenStore(initialToken: "shf_tok"),
            seedConfig: ShelfConfig(baseUrl: "https://host-a.example.ts.net:8445", deviceName: "Phone", capabilities: ["search:read"])
        )
        // Seed offline cached items directly via cold-launch cache hydration.
        let cache = RecentClipsCache(fileURL: tempDir.appendingPathComponent("recent_clips_v1.json"))
        cache.save([
            CachedClipSummary(id: "t1", shortId: "t1", kind: "text", title: "Note", previewText: "plain note", sourceLabel: nil, isAgent: false, isSaved: false, updatedAtMs: 1),
            CachedClipSummary(id: "l1", shortId: "l1", kind: "link", title: "Link", previewText: "https://example.com", sourceLabel: nil, isAgent: false, isSaved: false, updatedAtMs: 2),
        ], forBaseUrl: "https://host-a.example.ts.net:8445")

        let (vm2, _, _) = makeViewModel(
            client: client,
            tokenStore: InMemoryTokenStore(initialToken: "shf_tok"),
            seedConfig: ShelfConfig(baseUrl: "https://host-a.example.ts.net:8445", deviceName: "Phone", capabilities: ["search:read"])
        )
        XCTAssertEqual(vm2.searchItems.count, 2)

        vm2.offlineBannerMessage = "Offline — showing cached clips"
        let genBefore = vm2.searchGeneration
        let searchTask = Task { await vm2.runSearch(append: false, mergeHeadOnly: false) }
        await waitForSignal(entered)

        vm2.selectFilter(.links)
        XCTAssertGreaterThan(vm2.searchGeneration, genBefore)
        XCTAssertEqual(vm2.searchItems.map(\.id), ["l1"])

        // Release stale search response; it must not overwrite narrowed Links view.
        release.signal()
        await searchTask.value
        XCTAssertEqual(vm2.searchItems.map(\.id), ["l1"])
        _ = vm
    }

    func testUndoRefusesToOverwriteWhenChangeCountChanged() {
        let client = FakeShelfClient()
        let pasteboard = FakePasteboard()
        pasteboard.storedText = "before"
        let (vm, _, _) = makeViewModel(client: client, pasteboard: pasteboard)

        vm.copyText("from shelf", itemId: "item-1")
        XCTAssertTrue(vm.canUndoLastCopy)
        XCTAssertEqual(pasteboard.storedText, "from shelf")

        // Simulate user copying something else in another app.
        pasteboard.storedText = "new user secret"
        pasteboard.changeCount += 1

        vm.undoLastCopy()
        XCTAssertEqual(pasteboard.storedText, "new user secret")
        XCTAssertFalse(vm.canUndoLastCopy)
        XCTAssertEqual(vm.toast?.text, "Clipboard changed since copy")
    }

    func testCopyDistinguishes404AndErrorFromPreviewFallback() async {
        let client = FakeShelfClient()
        let pasteboard = FakePasteboard()
        pasteboard.storedText = "untouched"
        let (vm, _, _) = makeViewModel(
            client: client,
            tokenStore: InMemoryTokenStore(initialToken: "shf_tok"),
            pasteboard: pasteboard,
            seedConfig: ShelfConfig(baseUrl: "https://host-a.example.ts.net:8445", deviceName: "Phone", capabilities: [])
        )

        // 404 marks erased and never copies cached preview.
        let missingItem = makeItem(id: "gone-404", previewText: "stale preview", text: nil, truncated: true)
        vm.searchItems = [missingItem]
        client.getItemHandler = { _, _, _ in
            throw MobileError.NotFound(errorCode: "not_found", detail: "erased")
        }
        await vm.copyItem(missingItem)
        XCTAssertTrue(vm.erasedIds.contains("gone-404"))
        XCTAssertTrue(vm.searchItems.isEmpty)
        XCTAssertEqual(pasteboard.storedText, "untouched")

        // Generic network error MUST NOT fall back to previewText even if short UTF-8.
        let errorItem = makeItem(id: "err-item", previewText: "short", text: nil, truncated: false)
        client.getItemHandler = { _, _, _ in
            throw MobileError.Network(kind: .timeout, detail: "timed out")
        }
        await vm.copyItem(errorItem)
        XCTAssertEqual(pasteboard.storedText, "untouched")
        XCTAssertFalse(vm.erasedIds.contains("err-item"))

        // Successful fetch that is still truncated returns tooLarge and never copies preview.
        let truncatedItem = makeItem(id: "big-item", previewText: "partial", text: nil, truncated: true)
        client.getItemHandler = { _, _, _ in
            makeItem(id: "big-item", previewText: "partial...", text: "partial", truncated: true)
        }
        let resolvedBig = await vm.resolveFullText(for: truncatedItem)
        XCTAssertEqual(resolvedBig, .tooLarge)
    }

    func testShareTextResolvesClipTextInsteadOfSourceUrlOnGoldenItem() async throws {
        let contractsDir = ProcessInfo.processInfo.environment["SHELF_CONTRACTS_DIR"].map { URL(fileURLWithPath: $0) }
            ?? URL(fileURLWithPath: #filePath)
                .deletingLastPathComponent()
                .deletingLastPathComponent()
                .deletingLastPathComponent()
                .deletingLastPathComponent()
                .appendingPathComponent("contracts/inbox-v2")
        let json = try String(contentsOf: contractsDir.appendingPathComponent("item_text.json"), encoding: .utf8)
        let goldenItem = try parseInboxItemJson(json: json)
        XCTAssertEqual(goldenItem.sourceUrl, "https://example.com/golden")
        XCTAssertEqual(goldenItem.text, "hello golden world")

        let client = FakeShelfClient()
        let (vm, _, _) = makeViewModel(
            client: client,
            tokenStore: InMemoryTokenStore(initialToken: "shf_tok"),
            seedConfig: ShelfConfig(baseUrl: "https://host-a.example.ts.net:8445", deviceName: "Phone", capabilities: [])
        )
        let shared = await vm.shareText(for: goldenItem)
        XCTAssertEqual(shared, "hello golden world")
        XCTAssertNotEqual(shared, goldenItem.sourceUrl)
    }

    func testSendClipboardTextPreservesIndentation() async {
        let client = FakeShelfClient()
        final class Capture: @unchecked Sendable { var text: String? }
        let captured = Capture()
        client.postTextHandler = { _, _, text, _, _, _, _ in
            captured.text = text
            return PostClipResponse(item: nil, id: "p1", shortId: "p1", kind: "text", byteSize: Int64(text.utf8.count), deduplicated: false, listenerNotified: false)
        }
        let (vm, _, _) = makeViewModel(
            client: client,
            tokenStore: InMemoryTokenStore(initialToken: "shf_tok"),
            seedConfig: ShelfConfig(baseUrl: "https://host-a.example.ts.net:8445", deviceName: "Phone", capabilities: ["clip:write"])
        )
        await vm.sendClipboardText("    func indented() {\n        return\n    }")
        XCTAssertEqual(captured.text, "    func indented() {\n        return\n    }")
    }

    func testAskAgentDoesNotOverwriteGlobalListenerPresence() async {
        let client = FakeShelfClient()
        client.triggerHandler = { _, _, _, _, _, _, _ in
            TriggerResponse(recorded: false, seq: nil, eventId: nil, requestId: nil, deduplicated: false, listenerNotified: false, activeListeners: [], activeListenerCount: 0)
        }
        let (vm, _, _) = makeViewModel(
            client: client,
            tokenStore: InMemoryTokenStore(initialToken: "shf_tok"),
            seedConfig: ShelfConfig(baseUrl: "https://host-a.example.ts.net:8445", deviceName: "Phone", capabilities: ["trigger"])
        )
        let existing = [TriggerListenerInfo(name: "watcher", actions: ["other_action"])]
        vm.listenerPresence = .loaded(listeners: existing, stale: false)

        let outcome = await vm.askAgent(itemId: "item-1", openRootSheetOnNoListener: false)
        XCTAssertEqual(outcome, .noListener(itemId: "item-1", listeners: []))
        XCTAssertEqual(vm.listenerPresence, .loaded(listeners: existing, stale: false))
    }

    func testSseRevokedCallbackDeliveredAfterBridgeReleased() async {
        let client = FakeShelfClient()
        let (vm, _, _) = makeViewModel(
            client: client,
            tokenStore: InMemoryTokenStore(initialToken: "shf_tok"),
            seedConfig: ShelfConfig(baseUrl: "https://host-a.example.ts.net:8445", deviceName: "Phone", capabilities: ["events:subscribe"])
        )
        vm.startSseStream()
        weak var weakCallback: AnyObject?
        do {
            let cb = client.lastCallback
            weakCallback = cb
            client.lastCallback = nil
            cb?.onRevoked()
        }
        // Bridge is released immediately like Rust dropping the callback after terminal event.
        XCTAssertNil(weakCallback)
        await Task.yield()
        try? await Task.sleep(for: .milliseconds(50))
        XCTAssertTrue(vm.tokenRevoked)
    }

    func testCancelledRefreshDoesNotSurfaceErrorOrClearPagination() async {
        let client = FakeShelfClient()
        client.meHandler = { _, _ in throw MobileError.Cancelled }
        client.nowHandler = { _, _ in throw MobileError.Cancelled }
        client.searchHandler = { _, _, _, _, _, _, _ in throw MobileError.Cancelled }

        let (vm, _, _) = makeViewModel(
            client: client,
            tokenStore: InMemoryTokenStore(initialToken: "shf_tok"),
            seedConfig: ShelfConfig(
                baseUrl: "https://host-a.example.ts.net:8445",
                deviceName: "Phone",
                capabilities: ["now:read", "search:read", "events:subscribe"]
            )
        )
        vm.searchCursor = "cursor-page-2"
        vm.searchHasMore = true
        let existingListeners = [TriggerListenerInfo(name: "claude", actions: [])]
        vm.listenerPresence = .loaded(listeners: existingListeners, stale: false)

        await vm.refreshAll(showSpinner: true)

        XCTAssertNil(vm.offlineBannerMessage)
        XCTAssertNil(vm.paginationError)
        XCTAssertNil(vm.toast)
        XCTAssertEqual(vm.searchCursor, "cursor-page-2")
        XCTAssertTrue(vm.searchHasMore)
        XCTAssertEqual(vm.listenerPresence, .loaded(listeners: existingListeners, stale: false))
    }
}
