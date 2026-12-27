import Foundation
import Network
import Observation
import ShelfMobileFFI
import SwiftUI
import UIKit

enum FeedFilter: String, CaseIterable, Identifiable {
    case all = "All"
    case saved = "Saved"
    case code = "Code"
    case links = "Links"
    case images = "Images"
    case files = "Files"

    var id: String { rawValue }

    var kindParam: String? {
        switch self {
        case .all, .saved: return nil
        case .code: return "code"
        case .links: return "link"
        case .images: return "image"
        case .files: return "file"
        }
    }

    func effectiveQuery(for rawQuery: String) -> String {
        let trimmed = rawQuery.trimmingCharacters(in: .whitespacesAndNewlines)
        if self == .saved {
            return ["is:saved", trimmed].filter { !$0.isEmpty }.joined(separator: " ")
        }
        return trimmed
    }

    func matchesLocally(_ item: InboxItem, query: String) -> Bool {
        let kindMatch: Bool
        switch self {
        case .all:
            kindMatch = true
        case .saved:
            kindMatch = item.isSaved
        case .code:
            kindMatch = item.kind.caseInsensitiveCompare("code") == .orderedSame
        case .links:
            kindMatch = item.kind.caseInsensitiveCompare("link") == .orderedSame
        case .images:
            kindMatch = item.kind.caseInsensitiveCompare("image") == .orderedSame
        case .files:
            kindMatch = item.kind.caseInsensitiveCompare("file") == .orderedSame
        }
        guard kindMatch else { return false }
        let trimmed = query.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        guard !trimmed.isEmpty else { return true }
        let haystack = [
            item.title ?? "",
            item.previewText,
            item.text ?? "",
            item.site ?? "",
            item.sourceApp ?? "",
        ].joined(separator: " ").lowercased()
        return haystack.contains(trimmed)
    }
}

struct ToastMessage: Equatable, Identifiable {
    let id = UUID()
    let text: String
    let canUndo: Bool
}

struct PendingPairingRequest: Identifiable, Equatable {
    let id = UUID()
    let rawInput: String
    let credentials: PairingCredentials
    let targetHost: FriendlyHost
    let existingHost: FriendlyHost?
}

enum RootSheet: Identifiable, Equatable {
    case settings
    case snap
    case detail(InboxItem)
    case agentListeners
    case qrScanner

    var id: String {
        switch self {
        case .settings: return "settings"
        case .snap: return "snap"
        case let .detail(item): return "detail-\(item.id)"
        case .agentListeners: return "agentListeners"
        case .qrScanner: return "qrScanner"
        }
    }
}

enum ResolvedText: Equatable {
    case ok(String)
    case tooLarge
    case unavailable
    case cancelled
    case failed(String)
}

enum AskAgentOutcome: Equatable {
    case delivered
    case noListener(itemId: String, listeners: [TriggerListenerInfo])
    case failed
}

protocol PasteboardAccessing: AnyObject {
    var changeCount: Int { get }
    var readableString: String? { get }
    func setLocalText(_ text: String)
    func setLocalPng(_ data: Data)
}

final class SystemPasteboard: PasteboardAccessing {
    var changeCount: Int {
        UIPasteboard.general.changeCount
    }

    var readableString: String? {
        UIPasteboard.general.hasStrings ? UIPasteboard.general.string : nil
    }

    func setLocalText(_ text: String) {
        UIPasteboard.general.setItems(
            [[UIPasteboard.typeAutomatic: text]],
            options: [.localOnly: true]
        )
    }

    func setLocalPng(_ data: Data) {
        UIPasteboard.general.setItems(
            [["public.png": data]],
            options: [.localOnly: true]
        )
    }
}

@MainActor
@Observable
final class ShelfViewModel {
    static let pageSize: Int32 = 30
    static let imageCacheByteLimit = 24 * 1024 * 1024
    static let allowLoopbackHttp: Bool = {
        #if ALLOW_LOOPBACK_HTTP
        return true
        #else
        return false
        #endif
    }()

    // MARK: - Persistent stores & FFI handles
    @ObservationIgnored private let configStore: any ShelfConfigStoring
    @ObservationIgnored private let tokenStore: any TokenStoring
    @ObservationIgnored private let recentClipsCache: RecentClipsCache
    @ObservationIgnored private let clipboardGuard: ClipboardGuardHandle
    @ObservationIgnored private let client: (any ShelfInboxClientProtocol)?
    @ObservationIgnored private let pasteboard: any PasteboardAccessing
    @ObservationIgnored private let imageCache = NSCache<NSString, NSData>()

    // MARK: - Lifecycle & networking
    @ObservationIgnored private var sseHandle: SseStreamHandle?
    @ObservationIgnored private var reconnectTask: Task<Void, Never>?
    @ObservationIgnored private var reconnectAttempt = 0
    @ObservationIgnored private var pathMonitor: NWPathMonitor?
    @ObservationIgnored private let pathQueue = DispatchQueue(label: "dev.fairlycertain.shelf.netpath")
    @ObservationIgnored private var isNetworkAvailable = true
    @ObservationIgnored private var isForeground = true

    @ObservationIgnored private(set) var pairingGeneration: UInt64 = 0
    @ObservationIgnored private(set) var streamGeneration: UInt64 = 0
    @ObservationIgnored private(set) var searchGeneration: UInt64 = 0
    @ObservationIgnored private var listenerGeneration: UInt64 = 0

    @ObservationIgnored private var searchTask: Task<Void, Never>?
    @ObservationIgnored private var refreshTask: Task<Void, Never>?
    @ObservationIgnored private var toastDismissTask: Task<Void, Never>?
    @ObservationIgnored private var pendingActionObserver: NotificationObserverToken?
    @ObservationIgnored private var lastShelfWriteChangeCount: Int?
    @ObservationIgnored private var allLoadedItems: [InboxItem] = []
    @ObservationIgnored private(set) var erasedIds: Set<String> = []
    @ObservationIgnored private var demoMode = false

    // MARK: - Published state
    var config: ShelfConfig?
    var token: String?
    var nowItem: InboxItem?
    var nowLoading = false
    var searchItems: [InboxItem] = []
    var searchQuery = ""
    var exactWordsOnly = false
    var selectedFilter: FeedFilter = .all
    var searchLoading = false
    var isRefreshing = false
    var searchHasMore = false
    var searchCursor: String?
    var meaningNote: String?

    var offlineBannerMessage: String?
    var tokenRevoked = false
    var liveEventsForbidden = false
    var paginationError: String?

    var listenerPresence: ListenerPresenceState = .unknown
    var listenersRefreshing = false
    var listenersError: String?
    var pendingTriggerItemId: String?
    var pendingTriggerRequestId: String?
    var triggerActiveListeners: [TriggerListenerInfo]?

    var selectedItem: InboxItem?
    var activeRootSheet: RootSheet?
    var scrollToTopTrigger: UUID?
    var pasteHighlightTrigger: UUID?

    var pairingInput = ""
    var pairingError: String?
    var pairingBusy = false
    var pendingPairingConfirmation: PendingPairingRequest?

    var toast: ToastMessage?
    var canUndoLastCopy = false

    var isPaired: Bool { config != nil && token != nil }

    var hostLabel: String {
        guard let baseUrl = config?.baseUrl else { return "Your computer" }
        return friendlyHostDisplay(baseUrl: baseUrl).displayName
    }

    var hostLabelInSentence: String {
        hostLabel == "Your computer" ? "your computer" : hostLabel
    }

    var rawHostAddress: String {
        guard let baseUrl = config?.baseUrl else { return "" }
        return friendlyHostDisplay(baseUrl: baseUrl).rawAddress
    }

    var multiDevice: Bool {
        let devices = Set(searchItems.compactMap { $0.fromDevice?.trimmingCharacters(in: .whitespacesAndNewlines) }.filter { !$0.isEmpty })
        return devices.count > 1
    }

    var agentListenersSummary: String {
        formatAgentListenersSummary(state: listenerPresence)
    }

    var listenCommand: String {
        listenCommandText()
    }

    var currentBuildVersion: String {
        let short = Bundle.main.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String ?? "0.1.0"
        let build = Bundle.main.object(forInfoDictionaryKey: "CFBundleVersion") as? String ?? "1"
        return "\(short) (\(build))"
    }

    var currentBuildSHA: String {
        Bundle.main.object(forInfoDictionaryKey: "ShelfBuildSHA") as? String ?? "dev"
    }

    init(
        demoMode: Bool = false,
        configStore: (any ShelfConfigStoring)? = nil,
        tokenStore: (any TokenStoring)? = nil,
        recentClipsCache: RecentClipsCache? = nil,
        client: (any ShelfInboxClientProtocol)? = nil,
        pasteboard: any PasteboardAccessing = SystemPasteboard(),
        clipboardGuard: ClipboardGuardHandle = ClipboardGuardHandle(),
        autoStart: Bool = true
    ) {
        self.demoMode = demoMode
        self.clipboardGuard = clipboardGuard
        self.pasteboard = pasteboard
        imageCache.totalCostLimit = Self.imageCacheByteLimit

        #if DEBUG
        if demoMode {
            self.configStore = configStore ?? InMemoryConfigStore()
            self.tokenStore = tokenStore ?? InMemoryTokenStore()
            self.recentClipsCache = recentClipsCache ?? RecentClipsCache(fileURL: nil)
            self.client = nil
            loadDemoFixtures()
            return
        }
        #endif

        self.configStore = configStore ?? ShelfConfigStore()
        self.tokenStore = tokenStore ?? KeychainStore()
        self.recentClipsCache = recentClipsCache ?? RecentClipsCache()
        if let client {
            self.client = client
        } else {
            self.client = try? ShelfInboxClient(allowLoopbackHttp: Self.allowLoopbackHttp)
        }

        config = self.configStore.load()
        do {
            token = try self.tokenStore.loadToken()
        } catch {
            token = nil
            offlineBannerMessage = "Couldn't access Keychain. Please pair this device again."
        }

        if isPaired, let config {
            hydrateFromCache(forBaseUrl: config.baseUrl)
            if autoStart {
                startNetworkMonitor()
                refreshTask = Task { [weak self] in
                    guard let self else { return }
                    let pGen = self.pairingGeneration
                    await self.refreshAll(showSpinner: true)
                    guard !Task.isCancelled, self.pairingGeneration == pGen, self.isForeground, self.isPaired else { return }
                    self.startSseStream()
                }
            }
        }
        if autoStart {
            pendingActionObserver = NotificationObserverToken(name: .shelfPendingActionDidEnqueue) { [weak self] in
                Task { @MainActor [weak self] in
                    self?.consumePendingActionIfAny()
                }
            }
            consumePendingActionIfAny()
        }
    }

    #if DEBUG
    private func loadDemoFixtures() {
        config = DemoFixtures.config
        token = "shf_demo_only"
        nowItem = DemoFixtures.leadItem
        allLoadedItems = DemoFixtures.items
        searchItems = DemoFixtures.items
        listenerPresence = .loaded(listeners: DemoFixtures.listeners, stale: false)
        let data = DemoFixtures.sampleImageData
        imageCache.setObject(data as NSData, forKey: "thumb:demo-image-06" as NSString, cost: data.count)
        imageCache.setObject(data as NSData, forKey: "raw:demo-image-06" as NSString, cost: data.count)
    }
    #endif

    // MARK: - Pairing & Lifecycle

    func resetPairingScopedState() {
        stopSseStream()
        pairingGeneration &+= 1
        searchGeneration &+= 1
        listenerGeneration &+= 1
        searchTask?.cancel()
        searchTask = nil
        refreshTask?.cancel()
        refreshTask = nil
        toastDismissTask?.cancel()
        toastDismissTask = nil

        allLoadedItems = []
        searchItems = []
        nowItem = nil
        selectedItem = nil
        erasedIds.removeAll()
        imageCache.removeAllObjects()

        searchQuery = ""
        exactWordsOnly = false
        selectedFilter = .all
        searchCursor = nil
        searchHasMore = false
        searchLoading = false
        isRefreshing = false
        nowLoading = false
        meaningNote = nil
        paginationError = nil

        canUndoLastCopy = false
        lastShelfWriteChangeCount = nil
        clipboardGuard.clearUndo()

        listenerPresence = .unknown
        listenersRefreshing = false
        listenersError = nil
        pendingTriggerItemId = nil
        pendingTriggerRequestId = nil
        triggerActiveListeners = nil

        offlineBannerMessage = nil
        tokenRevoked = false
        liveEventsForbidden = false
        toast = nil

        recentClipsCache.clear()
    }

    func handleIncomingURL(_ url: URL) async {
        guard url.scheme?.lowercased() == "shelf" else { return }
        if let action = ShelfActionRoute.parse(url) {
            handleActionRoute(action)
            return
        }
        guard !pairingBusy else { return }
        pairingError = nil
        let credentials: PairingCredentials
        do {
            credentials = try parsePairingInput(raw: url.absoluteString, allowLoopbackHttp: Self.allowLoopbackHttp)
        } catch let error as MobileError {
            let msg = friendlyErrorMessage(error: error, hostLabel: "your computer")
            pairingError = msg
            if isPaired { showToast(msg, canUndo: false) }
            return
        } catch {
            let msg = "That doesn't look like a valid Shelf pairing link."
            pairingError = msg
            if isPaired { showToast(msg, canUndo: false) }
            return
        }

        let targetHost = friendlyHostDisplay(baseUrl: credentials.baseUrl)
        let existingHost = config.map { friendlyHostDisplay(baseUrl: $0.baseUrl) }
        pendingPairingConfirmation = PendingPairingRequest(
            rawInput: url.absoluteString,
            credentials: credentials,
            targetHost: targetHost,
            existingHost: existingHost
        )
    }

    func handleActionRoute(_ action: ShelfActionRoute) {
        guard isPaired else {
            showToast("Pair Shelf first to use quick actions.", canUndo: false)
            return
        }
        switch action {
        case .snap:
            activeRootSheet = .snap
        case .paste:
            activeRootSheet = nil
            scrollToTopTrigger = UUID()
            pasteHighlightTrigger = UUID()
            showToast("Tap Paste to send your clipboard.", canUndo: false)
        }
    }

    func confirmPendingPairing(_ request: PendingPairingRequest? = nil) async {
        guard let resolved = request ?? pendingPairingConfirmation, !pairingBusy else { return }
        pendingPairingConfirmation = nil
        await pair(rawInput: resolved.rawInput)
    }

    func cancelPendingPairing() {
        pendingPairingConfirmation = nil
    }

    func pair(rawInput: String) async {
        guard !pairingBusy else { return }
        pairingError = nil
        let credentials: PairingCredentials
        do {
            credentials = try parsePairingInput(raw: rawInput, allowLoopbackHttp: Self.allowLoopbackHttp)
        } catch let error as MobileError {
            pairingError = friendlyErrorMessage(error: error, hostLabel: "your computer")
            return
        } catch {
            pairingError = "That doesn't look like a valid Shelf pairing link."
            return
        }

        guard let client else {
            pairingError = "Couldn't initialise the Shelf network client."
            return
        }

        let rawHostDisplay = friendlyHostDisplay(baseUrl: credentials.baseUrl).displayName
        let hostDisplay = rawHostDisplay == "Your computer" ? "your computer" : rawHostDisplay
        let prePairGen = pairingGeneration
        pairingBusy = true
        defer { pairingBusy = false }

        do {
            let me = try await runCancellableIO { cancelToken in
                try client.getMe(baseUrl: credentials.baseUrl, token: credentials.token, cancelToken: cancelToken)
            }
            guard pairingGeneration == prePairGen else { return }

            let previousTarget = configStore.load()?.handoffTargetDevice
            let handoffTarget = (previousTarget?.isEmpty == false) ? previousTarget! : "MacBook"

            // Wipe every piece of host-A state, cache, undo state, and active SSE stream BEFORE
            // saving host-B credentials so nothing leaks across hosts.
            resetPairingScopedState()
            let postPairGen = pairingGeneration

            do {
                try tokenStore.saveToken(credentials.token)
            } catch {
                pairingError = "Couldn't save pairing token to Keychain."
                showToast("Couldn't save pairing token to Keychain.", canUndo: false)
                return
            }

            let updated = ShelfConfig(
                baseUrl: credentials.baseUrl,
                deviceName: me.device,
                capabilities: me.capabilities,
                maxAgeSecs: me.maxAgeSecs,
                handoffTargetDevice: handoffTarget,
                lastEventSeq: 0
            )
            configStore.save(updated)
            config = updated
            token = credentials.token
            pairingInput = ""
            pairingError = nil
            pendingPairingConfirmation = nil
            activeRootSheet = nil
            updateListeners(from: me)
            startNetworkMonitor()
            await refreshAll(showSpinner: true)
            guard !Task.isCancelled, pairingGeneration == postPairGen, isForeground, isPaired else { return }
            startSseStream()
        } catch is CancellationError {
            return
        } catch let error as MobileError {
            if case .Cancelled = error { return }
            guard pairingGeneration == prePairGen else { return }
            let msg = friendlyErrorMessage(error: error, hostLabel: hostDisplay)
            pairingError = msg
            if isPaired { showToast(msg, canUndo: false) }
        } catch {
            guard pairingGeneration == prePairGen else { return }
            let msg = "Can't reach \(hostDisplay). Check your connection and try again."
            pairingError = msg
            if isPaired { showToast(msg, canUndo: false) }
        }
    }

    @discardableResult
    func disconnect() -> Bool {
        stopSseStream()
        stopNetworkMonitor()
        resetPairingScopedState()

        do {
            try tokenStore.deleteToken()
        } catch {
            let msg = "Couldn't remove pairing token from Keychain. Try again."
            offlineBannerMessage = msg
            showToast(msg, canUndo: false)
            return false
        }

        configStore.clear()
        config = nil
        token = nil
        activeRootSheet = nil
        pendingPairingConfirmation = nil
        return true
    }

    func handleScenePhaseChange(_ phase: ScenePhase) {
        #if DEBUG
        if demoMode { return }
        #endif
        switch phase {
        case .active:
            isForeground = true
            reconcileUndoStateWithPasteboard()
            consumePendingActionIfAny()
            guard isPaired else { return }
            startNetworkMonitor()
            refreshTask?.cancel()
            refreshTask = Task { [weak self] in
                guard let self else { return }
                let pGen = self.pairingGeneration
                await self.refreshAll(showSpinner: false)
                guard !Task.isCancelled, self.pairingGeneration == pGen, self.isForeground, self.isPaired else { return }
                self.startSseStream()
            }
        case .background:
            isForeground = false
            stopSseStream()
        case .inactive:
            break
        @unknown default:
            break
        }
    }

    // MARK: - Network Monitor & SSE

    private func startNetworkMonitor() {
        guard pathMonitor == nil else { return }
        let monitor = NWPathMonitor()
        monitor.pathUpdateHandler = { [weak self] path in
            let satisfied = path.status == .satisfied
            Task { @MainActor [weak self] in
                guard let self else { return }
                let pGen = self.pairingGeneration
                let regained = satisfied && !self.isNetworkAvailable
                self.isNetworkAvailable = satisfied
                if !satisfied {
                    if self.offlineBannerMessage == nil {
                        self.offlineBannerMessage = "Offline — showing cached clips"
                    }
                    self.stopSseStream()
                } else if regained, self.isForeground, self.isPaired {
                    self.reconnectAttempt = 0
                    self.refreshTask?.cancel()
                    self.refreshTask = Task { [weak self] in
                        guard let self else { return }
                        await self.refreshAll(showSpinner: false)
                        guard !Task.isCancelled, self.pairingGeneration == pGen, self.isForeground, self.isPaired else { return }
                        self.startSseStream()
                    }
                }
            }
        }
        pathMonitor = monitor
        monitor.start(queue: pathQueue)
    }

    private func stopNetworkMonitor() {
        pathMonitor?.cancel()
        pathMonitor = nil
    }

    func startSseStream() {
        #if DEBUG
        if demoMode { return }
        #endif
        guard isForeground, isNetworkAvailable,
              let config, let token, let client,
              config.hasCapability("events:subscribe"),
              !tokenRevoked, !liveEventsForbidden
        else { return }

        stopSseStream()
        let sGen = streamGeneration
        let pGen = pairingGeneration
        let lastSeq = config.lastEventSeq > 0 ? config.lastEventSeq : nil
        let bridge = SseCallbackBridge(owner: self, streamGen: sGen, pairingGen: pGen)
        do {
            sseHandle = try client.openEventsStream(
                baseUrl: config.baseUrl,
                token: token,
                lastEventId: lastSeq,
                callback: bridge
            )
        } catch {
            scheduleSseReconnect(pairingGen: pGen)
        }
    }

    private func stopSseStream() {
        streamGeneration &+= 1
        reconnectTask?.cancel()
        reconnectTask = nil
        sseHandle?.cancel()
        sseHandle = nil
    }

    private func scheduleSseReconnect(pairingGen: UInt64) {
        guard pairingGen == pairingGeneration, isForeground, isNetworkAvailable, isPaired, !tokenRevoked, !liveEventsForbidden else { return }
        reconnectTask?.cancel()
        let delaysSeconds: [Double] = [1, 2, 5, 15, 30]
        let delaySec = delaysSeconds[min(reconnectAttempt, delaysSeconds.count - 1)]
        reconnectAttempt += 1
        reconnectTask = Task { [weak self] in
            try? await Task.sleep(for: .seconds(delaySec))
            guard !Task.isCancelled, let self, self.pairingGeneration == pairingGen else { return }
            self.startSseStream()
        }
    }

    fileprivate func handleSseOpen(streamGen: UInt64, pairingGen: UInt64) {
        guard streamGen == streamGeneration, pairingGen == pairingGeneration else { return }
        reconnectAttempt = 0
        if offlineBannerMessage != nil && isNetworkAvailable {
            offlineBannerMessage = nil
        }
    }

    fileprivate func handleSseEvent(_ event: SseEvent, streamGen: UInt64, pairingGen: UInt64) {
        guard streamGen == streamGeneration, pairingGen == pairingGeneration else { return }
        if let seq = event.seq, var cfg = config, seq > cfg.lastEventSeq {
            cfg.lastEventSeq = seq
            config = cfg
            configStore.save(cfg)
        } else if let currentSeq = event.currentSeq, event.eventType == "reset", var cfg = config {
            cfg.lastEventSeq = max(cfg.lastEventSeq, currentSeq)
            config = cfg
            configStore.save(cfg)
        }

        if event.eventType == "erased", let itemId = event.itemId {
            markItemErased(itemId)
            return
        }

        if event.eventType == "stored" || event.eventType == "reset" || event.eventType == "used" {
            Task { [weak self] in
                guard let self, self.pairingGeneration == pairingGen else { return }
                await self.refreshNow()
                guard self.pairingGeneration == pairingGen else { return }
                await self.runSearch(append: false, mergeHeadOnly: true)
            }
        }
    }

    fileprivate func handleSseRevoked(streamGen: UInt64, pairingGen: UInt64) {
        guard streamGen == streamGeneration, pairingGen == pairingGeneration else { return }
        tokenRevoked = true
        stopSseStream()
        offlineBannerMessage = "This device's pairing is no longer valid. Pair again to reconnect."
    }

    fileprivate func handleSseForbidden(streamGen: UInt64, pairingGen: UInt64) {
        guard streamGen == streamGeneration, pairingGen == pairingGeneration else { return }
        liveEventsForbidden = true
        stopSseStream()
    }

    fileprivate func handleSseFailure(_ error: MobileError, streamGen: UInt64, pairingGen: UInt64) {
        guard streamGen == streamGeneration, pairingGen == pairingGeneration else { return }
        if case .Unauthorized = error {
            handleSseRevoked(streamGen: streamGen, pairingGen: pairingGen)
            return
        }
        offlineBannerMessage = friendlyErrorMessage(error: error, hostLabel: hostLabelInSentence)
        scheduleSseReconnect(pairingGen: pairingGen)
    }

    // MARK: - Data Fetching & Filtering

    func refreshAll(showSpinner: Bool) async {
        #if DEBUG
        if demoMode { return }
        #endif
        let pGen = pairingGeneration
        if showSpinner { isRefreshing = true }
        defer {
            if showSpinner && pairingGeneration == pGen {
                isRefreshing = false
            }
        }
        await withTaskGroup(of: Void.self) { group in
            group.addTask { await self.refreshMe(surfaceError: false) }
            group.addTask { await self.refreshNow() }
            group.addTask { await self.runSearch(append: false, mergeHeadOnly: false) }
        }
    }

    func refreshMe(surfaceError: Bool) async {
        #if DEBUG
        if demoMode { return }
        #endif
        guard let configSnapshot = config, let tokenSnapshot = token, let client else { return }
        let pGen = pairingGeneration
        listenerGeneration &+= 1
        let gen = listenerGeneration
        listenersRefreshing = true
        if surfaceError { listenersError = nil }

        do {
            let me = try await runCancellableIO { cancelToken in
                try client.getMe(baseUrl: configSnapshot.baseUrl, token: tokenSnapshot, cancelToken: cancelToken)
            }
            guard pGen == pairingGeneration, gen == listenerGeneration else { return }
            listenersRefreshing = false
            listenersError = nil
            tokenRevoked = false
            // Merge into the latest stored config so handoffTargetDevice and monotonic lastEventSeq
            // are never clobbered by a stale snapshot.
            let current = config ?? configSnapshot
            var updated = current
            updated.deviceName = me.device
            updated.capabilities = me.capabilities
            updated.maxAgeSecs = me.maxAgeSecs
            updated.lastEventSeq = max(current.lastEventSeq, configSnapshot.lastEventSeq)
            config = updated
            configStore.save(updated)
            updateListeners(from: me)
        } catch is CancellationError {
            if pGen == pairingGeneration, gen == listenerGeneration {
                listenersRefreshing = false
            }
            return
        } catch let error as MobileError {
            guard pGen == pairingGeneration, gen == listenerGeneration else { return }
            listenersRefreshing = false
            if case .Cancelled = error { return }
            if case .Unauthorized = error {
                handleSseRevoked(streamGen: streamGeneration, pairingGen: pGen)
                return
            }
            let message = friendlyErrorMessage(error: error, hostLabel: hostLabelInSentence)
            if surfaceError { listenersError = message }
            switch listenerPresence {
            case let .loaded(listeners, _):
                listenerPresence = .loaded(listeners: listeners, stale: true)
            default:
                listenerPresence = .unavailable(detail: message)
            }
        } catch {
            guard pGen == pairingGeneration, gen == listenerGeneration else { return }
            listenersRefreshing = false
        }
    }

    private func updateListeners(from me: MeResponse) {
        if let listeners = me.triggerListeners {
            listenerPresence = .loaded(listeners: listeners, stale: false)
        } else {
            listenerPresence = .unavailable(detail: "Listener status isn't available on this host.")
        }
    }

    func refreshNow() async {
        #if DEBUG
        if demoMode { return }
        #endif
        guard let configSnapshot = config, let tokenSnapshot = token, let client,
              configSnapshot.hasCapability("now:read")
        else { return }
        let pGen = pairingGeneration
        nowLoading = true
        defer {
            if pairingGeneration == pGen {
                nowLoading = false
            }
        }
        do {
            let resp = try await runCancellableIO { cancelToken in
                try client.getNow(baseUrl: configSnapshot.baseUrl, token: tokenSnapshot, cancelToken: cancelToken)
            }
            guard pGen == pairingGeneration else { return }
            if let item = resp.item, !erasedIds.contains(item.id) {
                nowItem = item
            } else {
                nowItem = nil
            }
            offlineBannerMessage = nil
        } catch is CancellationError {
            return
        } catch let error as MobileError {
            guard pGen == pairingGeneration else { return }
            if case .Cancelled = error { return }
            if case .Unauthorized = error {
                handleSseRevoked(streamGen: streamGeneration, pairingGen: pGen)
            } else if offlineBannerMessage == nil {
                offlineBannerMessage = friendlyErrorMessage(error: error, hostLabel: hostLabelInSentence)
            }
        } catch {
            guard !Task.isCancelled, pGen == pairingGeneration else { return }
            if offlineBannerMessage == nil {
                offlineBannerMessage = "Can't reach \(hostLabelInSentence). Showing cached clips."
            }
        }
    }

    func selectFilter(_ filter: FeedFilter) {
        guard selectedFilter != filter else { return }
        selectedFilter = filter
        resetSearchStateAndNarrowLocally()

        #if DEBUG
        if demoMode { return }
        #endif

        if !isNetworkAvailable || offlineBannerMessage != nil {
            if offlineBannerMessage == nil {
                offlineBannerMessage = "Offline — showing cached clips"
            }
            return
        }

        launchFreshSearch()
    }

    func updateSearchQuery(_ query: String) {
        guard searchQuery != query else { return }
        searchQuery = query
        onSearchQueryChanged()
    }

    func onSearchQueryChanged() {
        searchGeneration &+= 1
        searchTask?.cancel()
        searchTask = nil
        searchCursor = nil
        searchHasMore = false
        paginationError = nil
        searchLoading = false
    }

    func submitSearch() {
        resetSearchStateAndNarrowLocally()
        #if DEBUG
        if demoMode { return }
        #endif
        if !isNetworkAvailable {
            offlineBannerMessage = "Offline — showing cached clips"
            return
        }
        launchFreshSearch()
    }

    func toggleExactWords() {
        exactWordsOnly.toggle()
        searchGeneration &+= 1
        searchTask?.cancel()
        searchTask = nil
        searchCursor = nil
        searchHasMore = false
        paginationError = nil
        searchLoading = false
        if !searchQuery.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            submitSearch()
        }
    }

    private func resetSearchStateAndNarrowLocally() {
        searchGeneration &+= 1
        searchTask?.cancel()
        searchTask = nil
        paginationError = nil
        searchCursor = nil
        searchHasMore = false
        searchLoading = false
        searchItems = allLoadedItems.filter {
            !erasedIds.contains($0.id) && selectedFilter.matchesLocally($0, query: searchQuery)
        }
    }

    private func launchFreshSearch() {
        searchTask?.cancel()
        searchTask = Task { [weak self] in
            await self?.runSearch(append: false, mergeHeadOnly: false)
        }
    }

    func loadMoreIfNeeded(currentItem: InboxItem) {
        guard searchHasMore, !searchLoading, searchCursor != nil else { return }
        guard let last = searchItems.last, last.id == currentItem.id else { return }
        searchTask?.cancel()
        searchTask = Task { [weak self] in
            await self?.runSearch(append: true, mergeHeadOnly: false)
        }
    }

    func runSearch(append: Bool, mergeHeadOnly: Bool) async {
        #if DEBUG
        if demoMode { return }
        #endif
        guard let configSnapshot = config, let tokenSnapshot = token, let client,
              configSnapshot.hasCapability("search:read")
        else { return }
        if append && searchLoading { return }

        let pGen = pairingGeneration
        let gen: UInt64
        if !append && !mergeHeadOnly {
            searchGeneration &+= 1
            gen = searchGeneration
            paginationError = nil
        } else {
            gen = searchGeneration
            if append { paginationError = nil }
        }

        let querySnapshotRaw = searchQuery
        let exactSnapshot = exactWordsOnly
        let filterSnapshot = selectedFilter
        let querySnapshot = filterSnapshot.effectiveQuery(for: querySnapshotRaw)
        let kindSnapshot = filterSnapshot.kindParam
        let modeSnapshot = (!querySnapshotRaw.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty && exactSnapshot)
            ? "exact"
            : "hybrid"
        let cursorSnapshot = append ? searchCursor : nil
        let limitSnapshot = Self.pageSize

        searchLoading = true
        do {
            let resp = try await runCancellableIO { cancelToken in
                try client.search(
                    baseUrl: configSnapshot.baseUrl,
                    token: tokenSnapshot,
                    query: querySnapshot,
                    kind: kindSnapshot,
                    mode: modeSnapshot,
                    limit: limitSnapshot,
                    cursor: cursorSnapshot,
                    cancelToken: cancelToken
                )
            }
            guard pGen == pairingGeneration,
                  gen == searchGeneration,
                  filterSnapshot == selectedFilter,
                  querySnapshotRaw == searchQuery,
                  exactSnapshot == exactWordsOnly
            else { return }

            searchLoading = false
            tokenRevoked = false
            offlineBannerMessage = nil

            let status = resp.meaningStatus?.trimmingCharacters(in: .whitespacesAndNewlines).lowercased() ?? ""
            if !status.isEmpty &&
                status != "ok" &&
                status != "ready" &&
                status != "available" &&
                !status.contains("no_vector") &&
                status != "empty"
            {
                meaningNote = "Showing exact matches only."
            } else {
                meaningNote = nil
            }

            let visible = resp.items.filter { !erasedIds.contains($0.id) }
            var byId = Dictionary(uniqueKeysWithValues: allLoadedItems.map { ($0.id, $0) })
            for item in visible { byId[item.id] = item }
            allLoadedItems = Array(byId.values)
                .filter { !erasedIds.contains($0.id) }
                .sorted { $0.updatedAtMs > $1.updatedAtMs }
            if filterSnapshot == .all && querySnapshotRaw.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                persistRecentCache()
            }

            if append {
                var seen = Set(searchItems.map(\.id))
                let appended = visible.filter { seen.insert($0.id).inserted }
                searchItems.append(contentsOf: appended)
                searchHasMore = resp.hasMore
                searchCursor = resp.nextCursor
            } else if mergeHeadOnly && searchItems.count > Int(Self.pageSize) {
                let headIds = Set(visible.map(\.id))
                searchItems = visible + searchItems.filter { !headIds.contains($0.id) }
            } else {
                searchItems = visible
                searchHasMore = resp.hasMore
                searchCursor = resp.nextCursor
            }
        } catch is CancellationError {
            if pGen == pairingGeneration, gen == searchGeneration {
                searchLoading = false
            }
            return
        } catch let error as MobileError {
            guard pGen == pairingGeneration,
                  gen == searchGeneration,
                  filterSnapshot == selectedFilter,
                  querySnapshotRaw == searchQuery,
                  exactSnapshot == exactWordsOnly
            else { return }
            searchLoading = false
            if case .Cancelled = error { return }
            if case .Unauthorized = error {
                handleSseRevoked(streamGen: streamGeneration, pairingGen: pGen)
                return
            }
            if append {
                paginationError = "Couldn't load more clips"
                return
            }
            searchCursor = nil
            searchHasMore = false
            searchItems = allLoadedItems.filter {
                !erasedIds.contains($0.id) && filterSnapshot.matchesLocally($0, query: querySnapshotRaw)
            }
            offlineBannerMessage = friendlyErrorMessage(error: error, hostLabel: hostLabelInSentence)
        } catch {
            guard !Task.isCancelled,
                  pGen == pairingGeneration,
                  gen == searchGeneration,
                  filterSnapshot == selectedFilter,
                  querySnapshotRaw == searchQuery,
                  exactSnapshot == exactWordsOnly
            else {
                if pGen == pairingGeneration, gen == searchGeneration {
                    searchLoading = false
                }
                return
            }
            searchLoading = false
            if append {
                paginationError = "Couldn't load more clips"
            } else {
                searchCursor = nil
                searchHasMore = false
                searchItems = allLoadedItems.filter {
                    !erasedIds.contains($0.id) && filterSnapshot.matchesLocally($0, query: querySnapshotRaw)
                }
                offlineBannerMessage = "Offline — showing cached clips"
            }
        }
    }

    func fetchFullItem(id: String) async -> InboxItem? {
        #if DEBUG
        if demoMode {
            return allLoadedItems.first { $0.id == id }
        }
        #endif
        guard !erasedIds.contains(id) else { return nil }
        guard let configSnapshot = config, let tokenSnapshot = token, let client else { return nil }
        let pGen = pairingGeneration
        do {
            let item = try await runCancellableIO { cancelToken in
                try client.getItem(baseUrl: configSnapshot.baseUrl, token: tokenSnapshot, itemId: id, cancelToken: cancelToken)
            }
            guard pGen == pairingGeneration, !erasedIds.contains(id) else { return nil }
            return item
        } catch let error as MobileError {
            guard pGen == pairingGeneration else { return nil }
            if isGoneError(error) {
                markItemErased(id)
            } else if case .Unauthorized = error {
                handleSseRevoked(streamGen: streamGeneration, pairingGen: pGen)
            }
            return nil
        } catch {
            return nil
        }
    }

    // MARK: - Image Cache & Media Loading

    func loadThumbnail(itemId: String) async -> Data? {
        guard !erasedIds.contains(itemId) else { return nil }
        let key = "thumb:\(itemId)" as NSString
        if let cached = imageCache.object(forKey: key) {
            return cached as Data
        }
        #if DEBUG
        if demoMode { return nil }
        #endif
        guard let configSnapshot = config, let tokenSnapshot = token, let client else { return nil }
        let pGen = pairingGeneration
        do {
            let data = try await runCancellableIO { cancelToken in
                try client.getThumbBytes(baseUrl: configSnapshot.baseUrl, token: tokenSnapshot, itemId: itemId, cancelToken: cancelToken)
            }
            guard pGen == pairingGeneration, !erasedIds.contains(itemId) else { return nil }
            imageCache.setObject(data as NSData, forKey: key, cost: data.count)
            return data
        } catch {
            return nil
        }
    }

    func loadRawImage(itemId: String) async -> Data? {
        guard !erasedIds.contains(itemId) else { return nil }
        let key = "raw:\(itemId)" as NSString
        if let cached = imageCache.object(forKey: key) {
            return cached as Data
        }
        #if DEBUG
        if demoMode { return nil }
        #endif
        guard let configSnapshot = config, let tokenSnapshot = token, let client else { return nil }
        let pGen = pairingGeneration
        do {
            let raw = try await runCancellableIO { cancelToken in
                try client.getRawBytes(baseUrl: configSnapshot.baseUrl, token: tokenSnapshot, itemId: itemId, cancelToken: cancelToken)
            }
            guard pGen == pairingGeneration, !erasedIds.contains(itemId) else { return nil }
            imageCache.setObject(raw.bytes as NSData, forKey: key, cost: raw.bytes.count)
            return raw.bytes
        } catch let error as MobileError {
            guard pGen == pairingGeneration else { return nil }
            if isGoneError(error) {
                markItemErased(itemId)
            }
            return nil
        } catch {
            return nil
        }
    }

    // MARK: - Strict Text Resolution, Sharing & Clipboard Undo

    func resolveFullText(for item: InboxItem) async -> ResolvedText {
        let pGen = pairingGeneration
        if erasedIds.contains(item.id) {
            return .unavailable
        }
        if hasCompleteInlineText(item: item), let text = item.text {
            return .ok(text)
        }
        #if DEBUG
        if demoMode {
            if let text = item.text {
                return .ok(text)
            }
            return isSafeTextPreviewFallback(item: item) ? .ok(item.previewText) : .unavailable
        }
        #endif
        guard let configSnapshot = config, let tokenSnapshot = token, let client else {
            return .failed("Not connected to Shelf.")
        }
        do {
            let fetched = try await runCancellableIO { cancelToken in
                try client.getItem(baseUrl: configSnapshot.baseUrl, token: tokenSnapshot, itemId: item.id, cancelToken: cancelToken)
            }
            guard pGen == pairingGeneration, !erasedIds.contains(item.id) else {
                return .unavailable
            }
            if isCompleteFetchedText(item: fetched), let fullText = fetched.text {
                return .ok(fullText)
            }
            if isSafeTextPreviewFallback(item: fetched) {
                return .ok(fetched.previewText)
            }
            if fetched.truncated {
                return .tooLarge
            }
            return .unavailable
        } catch is CancellationError {
            return .cancelled
        } catch let error as MobileError {
            if case .Cancelled = error { return .cancelled }
            guard pGen == pairingGeneration else { return .unavailable }
            if isGoneError(error) {
                markItemErased(item.id)
                return .unavailable
            }
            if case .Unauthorized = error {
                handleSseRevoked(streamGen: streamGeneration, pairingGen: pGen)
            }
            // Never copy stale cached preview text on fetch error.
            return .failed(friendlyErrorMessage(error: error, hostLabel: hostLabelInSentence))
        } catch {
            guard !Task.isCancelled, pGen == pairingGeneration else { return .cancelled }
            return .failed("Couldn't load the whole clip. Try again.")
        }
    }

    func resolvedTextErrorMessage(_ result: ResolvedText) -> String {
        switch result {
        case .ok, .cancelled: return ""
        case .tooLarge: return "Clip is too large to copy directly."
        case .unavailable: return "This clip is no longer available."
        case let .failed(message): return message
        }
    }

    func copyItem(_ item: InboxItem) async {
        let pGen = pairingGeneration
        if item.kind.caseInsensitiveCompare("image") == .orderedSame {
            await copyImage(itemId: item.id)
            return
        }
        let resolved = await resolveFullText(for: item)
        guard pGen == pairingGeneration else { return }
        switch resolved {
        case let .ok(text):
            guard !erasedIds.contains(item.id) else {
                showToast("This clip is no longer available.", canUndo: false)
                return
            }
            copyText(text, itemId: item.id)
        case .cancelled:
            return
        case .tooLarge, .unavailable, .failed:
            showToast(resolvedTextErrorMessage(resolved), canUndo: false)
        }
    }

    func copyItemById(_ itemId: String) async {
        let pGen = pairingGeneration
        if erasedIds.contains(itemId) {
            showToast("This clip is no longer available.", canUndo: false)
            return
        }
        #if DEBUG
        if demoMode {
            if let existing = allLoadedItems.first(where: { $0.id == itemId }) {
                await copyItem(existing)
                return
            }
            for item in allLoadedItems {
                if let member = item.handfulMembers.first(where: { $0.itemId == itemId }),
                   let memberItem = member.item,
                   let text = memberItem.text
                {
                    copyText(text, itemId: itemId)
                    return
                }
            }
            showToast("This clip is no longer available.", canUndo: false)
            return
        }
        #endif
        guard let configSnapshot = config, let tokenSnapshot = token, let client else {
            showToast("Not connected to Shelf.", canUndo: false)
            return
        }
        do {
            let fetched = try await runCancellableIO { cancelToken in
                try client.getItem(baseUrl: configSnapshot.baseUrl, token: tokenSnapshot, itemId: itemId, cancelToken: cancelToken)
            }
            guard pGen == pairingGeneration, !erasedIds.contains(itemId) else { return }
            await copyItem(fetched)
        } catch is CancellationError {
            return
        } catch let error as MobileError {
            if case .Cancelled = error { return }
            guard pGen == pairingGeneration else { return }
            if isGoneError(error) {
                markItemErased(itemId)
                showToast("This clip is no longer available.", canUndo: false)
            } else {
                showToast(friendlyErrorMessage(error: error, hostLabel: hostLabelInSentence), canUndo: false)
            }
        } catch {
            guard !Task.isCancelled, pGen == pairingGeneration else { return }
            showToast("Couldn't load the whole clip. Try again.", canUndo: false)
        }
    }

    func shareText(for item: InboxItem) async -> String? {
        let pGen = pairingGeneration
        let resolved = await resolveFullText(for: item)
        guard pGen == pairingGeneration else { return nil }
        switch resolved {
        case let .ok(text):
            return text
        case .cancelled:
            return nil
        case .tooLarge, .unavailable, .failed:
            showToast(resolvedTextErrorMessage(resolved), canUndo: false)
            return nil
        }
    }

    func shareImageTempURL(itemId: String, mime: String) async -> URL? {
        let pGen = pairingGeneration
        guard let data = await loadRawImage(itemId: itemId),
              pGen == pairingGeneration
        else {
            if pGen == pairingGeneration {
                showToast("Couldn't load image to share.", canUndo: false)
            }
            return nil
        }
        let ext: String
        switch mime.lowercased() {
        case "image/png": ext = "png"
        case "image/webp": ext = "webp"
        case "image/gif": ext = "gif"
        default: ext = "jpg"
        }
        let url = FileManager.default.temporaryDirectory
            .appendingPathComponent("shelf-share-\(UUID().uuidString).\(ext)")
        do {
            try data.write(to: url, options: .atomic)
            return url
        } catch {
            showToast("Couldn't prepare image to share.", canUndo: false)
            return nil
        }
    }

    func copyText(_ text: String, itemId: String = "manual", label: String = "Copied") {
        let nowMs = Int64(Date().timeIntervalSince1970 * 1000.0)
        let previousText = pasteboard.readableString
        let board = LocalBoardSnapshot(
            isSensitive: false,
            timestampMs: nowMs,
            isFromShelf: false,
            currentText: previousText,
            isBoardReadable: true
        )
        clipboardGuard.commitAppliedWrite(itemId: itemId, text: text, board: board, nowMs: nowMs)
        pasteboard.setLocalText(text)
        lastShelfWriteChangeCount = pasteboard.changeCount
        canUndoLastCopy = clipboardGuard.canOfferUndo() && previousText != nil && previousText != text
        showToast(label, canUndo: canUndoLastCopy)
    }

    func copyImage(itemId: String) async {
        let pGen = pairingGeneration
        guard !erasedIds.contains(itemId) else {
            showToast("That clip is no longer available.", canUndo: false)
            return
        }
        guard let data = await loadRawImage(itemId: itemId),
              pGen == pairingGeneration,
              !erasedIds.contains(itemId)
        else {
            if pGen == pairingGeneration {
                showToast(
                    erasedIds.contains(itemId) ? "That clip is no longer available." : "Couldn't copy image.",
                    canUndo: false
                )
            }
            return
        }
        let pngData = await Task.detached(priority: .userInitiated) {
            UIImage(data: data)?.pngData() ?? data
        }.value
        guard pGen == pairingGeneration, !erasedIds.contains(itemId) else {
            if pGen == pairingGeneration {
                showToast("That clip is no longer available.", canUndo: false)
            }
            return
        }
        pasteboard.setLocalPng(pngData)
        clearUndoState()
        showToast("Image copied", canUndo: false)
    }

    func reconcileUndoStateWithPasteboard() {
        guard let expected = lastShelfWriteChangeCount else {
            if canUndoLastCopy { clearUndoState() }
            return
        }
        if pasteboard.changeCount != expected {
            clearUndoState()
        }
    }

    func undoLastCopy() {
        guard let expected = lastShelfWriteChangeCount, pasteboard.changeCount == expected else {
            clearUndoState()
            showToast("Clipboard changed since copy", canUndo: false)
            return
        }
        let nowMs = Int64(Date().timeIntervalSince1970 * 1000.0)
        let current = pasteboard.readableString
        guard let restored = clipboardGuard.consumeUndoText(
            currentBoardText: current,
            currentBoardIsFromShelf: true,
            nowMs: nowMs
        ) else {
            clearUndoState()
            showToast("Clipboard changed since copy", canUndo: false)
            return
        }
        clipboardGuard.commitUndoRestore(restoredText: restored, nowMs: nowMs)
        pasteboard.setLocalText(restored)
        lastShelfWriteChangeCount = nil
        canUndoLastCopy = false
        showToast("Clipboard restored", canUndo: false)
    }

    private func clearUndoState() {
        lastShelfWriteChangeCount = nil
        canUndoLastCopy = false
        clipboardGuard.clearUndo()
    }

    // MARK: - Sending Clips (UIPasteControl & Snap Camera)

    func sendClipboardText(_ text: String, expectedPairingGeneration: UInt64? = nil) async {
        if let expected = expectedPairingGeneration, expected != pairingGeneration {
            return
        }
        let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return }
        #if DEBUG
        if demoMode {
            showToast("Sent to \(hostLabelInSentence)", canUndo: false)
            return
        }
        #endif
        guard let configSnapshot = config, let tokenSnapshot = token, let client else { return }
        let pGen = pairingGeneration
        let nowMs = Int64(Date().timeIntervalSince1970 * 1000.0)
        // Upload the original untrimmed text to preserve code indentation.
        clipboardGuard.recordOutgoingCopy(text: text, nowMs: nowMs)
        let urlField = (trimmed.hasPrefix("https://") || trimmed.hasPrefix("http://")) ? trimmed : nil
        let key = UUID().uuidString
        do {
            let resp = try await runCancellableIO { cancelToken in
                try client.postTextClip(
                    baseUrl: configSnapshot.baseUrl,
                    token: tokenSnapshot,
                    text: text,
                    title: nil,
                    urlField: urlField,
                    save: false,
                    idempotencyKey: key,
                    cancelToken: cancelToken
                )
            }
            guard pGen == pairingGeneration else { return }
            if let item = resp.item {
                nowItem = item
                allLoadedItems.removeAll { $0.id == item.id }
                allLoadedItems.insert(item, at: 0)
                if selectedFilter.matchesLocally(item, query: searchQuery) {
                    searchItems.removeAll { $0.id == item.id }
                    searchItems.insert(item, at: 0)
                }
                persistRecentCache()
            }
            showToast(resp.deduplicated ? "Already on \(hostLabelInSentence)" : "Sent to \(hostLabelInSentence)", canUndo: false)
        } catch is CancellationError {
            return
        } catch let error as MobileError {
            if case .Cancelled = error { return }
            guard pGen == pairingGeneration else { return }
            showToast(friendlyErrorMessage(error: error, hostLabel: hostLabelInSentence), canUndo: false)
        } catch {
            guard !Task.isCancelled, pGen == pairingGeneration else { return }
            showToast("Couldn't send clip to \(hostLabelInSentence).", canUndo: false)
        }
    }

    func sendClipboardImage(
        _ rawData: Data,
        filenameBase: String = "clip",
        expectedPairingGeneration: UInt64? = nil
    ) async {
        if let expected = expectedPairingGeneration, expected != pairingGeneration {
            return
        }
        await snapAndSendImage(rawData, filenameBase: filenameBase, expectedPairingGeneration: expectedPairingGeneration)
    }

    func snapAndSendImage(
        _ rawData: Data,
        filenameBase: String = "photo",
        expectedPairingGeneration: UInt64? = nil
    ) async {
        if let expected = expectedPairingGeneration, expected != pairingGeneration {
            return
        }
        let pGen = pairingGeneration
        let transcoded: TranscodedImage
        do {
            transcoded = try await Task.detached(priority: .userInitiated) {
                try ImageTranscoder.transcodeToJPEG(rawData, filenameBase: filenameBase)
            }.value
        } catch {
            guard pGen == pairingGeneration else { return }
            showToast(error.localizedDescription, canUndo: false)
            return
        }
        guard pGen == pairingGeneration else { return }

        #if DEBUG
        if demoMode {
            showToast("Photo sent to \(hostLabelInSentence)", canUndo: false)
            return
        }
        #endif

        guard let configSnapshot = config, let tokenSnapshot = token, let client else { return }
        let key = UUID().uuidString
        do {
            let resp = try await runCancellableIO { cancelToken in
                try client.postImageClip(
                    baseUrl: configSnapshot.baseUrl,
                    token: tokenSnapshot,
                    bytes: transcoded.data,
                    mime: transcoded.mime,
                    filename: transcoded.filename,
                    title: nil,
                    urlField: nil,
                    idempotencyKey: key,
                    cancelToken: cancelToken
                )
            }
            guard pGen == pairingGeneration else { return }
            if let item = resp.item {
                nowItem = item
                allLoadedItems.removeAll { $0.id == item.id }
                allLoadedItems.insert(item, at: 0)
                if selectedFilter.matchesLocally(item, query: searchQuery) {
                    searchItems.removeAll { $0.id == item.id }
                    searchItems.insert(item, at: 0)
                }
                persistRecentCache()
            }
            showToast("Sent image to \(hostLabelInSentence)", canUndo: false)
        } catch is CancellationError {
            return
        } catch let error as MobileError {
            if case .Cancelled = error { return }
            guard pGen == pairingGeneration else { return }
            showToast(friendlyErrorMessage(error: error, hostLabel: hostLabelInSentence), canUndo: false)
        } catch {
            guard !Task.isCancelled, pGen == pairingGeneration else { return }
            showToast("Couldn't upload image to \(hostLabelInSentence).", canUndo: false)
        }
    }

    // MARK: - Handoff & Agent Trigger

    func handoffItem(_ item: InboxItem) async {
        guard let configSnapshot = config, let tokenSnapshot = token, let client else { return }
        let pGen = pairingGeneration
        let target = configSnapshot.handoffTargetDevice.trimmingCharacters(in: .whitespacesAndNewlines)
        let destination = target.isEmpty ? "MacBook" : target
        #if DEBUG
        if demoMode {
            showToast("Handed to \(destination)", canUndo: false)
            return
        }
        #endif
        do {
            _ = try await runCancellableIO { cancelToken in
                try client.postHandoff(
                    baseUrl: configSnapshot.baseUrl,
                    token: tokenSnapshot,
                    itemId: item.id,
                    toDevice: destination,
                    ttlSecs: 300,
                    cancelToken: cancelToken
                )
            }
            guard pGen == pairingGeneration else { return }
            showToast("Handed to \(destination)", canUndo: false)
        } catch is CancellationError {
            return
        } catch let error as MobileError {
            if case .Cancelled = error { return }
            guard pGen == pairingGeneration else { return }
            showToast(friendlyErrorMessage(error: error, hostLabel: hostLabelInSentence), canUndo: false)
        } catch {
            guard !Task.isCancelled, pGen == pairingGeneration else { return }
            showToast("Couldn't hand off to \(destination).", canUndo: false)
        }
    }

    @discardableResult
    func askAgent(itemId: String, openRootSheetOnNoListener: Bool = true) async -> AskAgentOutcome {
        let requestId = UUID().uuidString
        #if DEBUG
        if demoMode {
            if openRootSheetOnNoListener {
                pendingTriggerItemId = itemId
                pendingTriggerRequestId = requestId
                triggerActiveListeners = []
                activeRootSheet = .agentListeners
            }
            return .noListener(itemId: itemId, listeners: [])
        }
        #endif
        guard let configSnapshot = config, let tokenSnapshot = token, let client else { return .failed }
        let pGen = pairingGeneration
        do {
            let resp = try await runCancellableIO { cancelToken in
                try client.postTrigger(
                    baseUrl: configSnapshot.baseUrl,
                    token: tokenSnapshot,
                    action: "ask_agent",
                    itemId: itemId,
                    detail: nil,
                    requireListener: true,
                    requestId: requestId,
                    cancelToken: cancelToken
                )
            }
            guard pGen == pairingGeneration else { return .failed }
            // Keep trigger's action-scoped listeners separate from global /me listenerPresence.
            if resp.recorded {
                pendingTriggerRequestId = nil
                let message = formatTriggerSentMessage(
                    listeners: resp.activeListeners,
                    count: resp.activeListenerCount
                )
                showToast(message, canUndo: false)
                return .delivered
            } else {
                if openRootSheetOnNoListener {
                    pendingTriggerItemId = itemId
                    pendingTriggerRequestId = requestId
                    triggerActiveListeners = resp.activeListeners
                    activeRootSheet = .agentListeners
                }
                return .noListener(itemId: itemId, listeners: resp.activeListeners)
            }
        } catch is CancellationError {
            return .failed
        } catch let error as MobileError {
            if case .Cancelled = error { return .failed }
            guard pGen == pairingGeneration else { return .failed }
            showToast(friendlyErrorMessage(error: error, hostLabel: hostLabelInSentence), canUndo: false)
            return .failed
        } catch {
            guard !Task.isCancelled, pGen == pairingGeneration else { return .failed }
            showToast("Couldn't reach \(hostLabelInSentence) to ask an agent.", canUndo: false)
            return .failed
        }
    }

    func saveTriggerAnyway(itemId: String) async {
        let retryRequestId = pendingTriggerRequestId ?? UUID().uuidString
        pendingTriggerItemId = nil
        pendingTriggerRequestId = nil
        triggerActiveListeners = nil
        if case .agentListeners = activeRootSheet {
            activeRootSheet = nil
        }
        #if DEBUG
        if demoMode {
            showToast("Trigger saved.", canUndo: false)
            return
        }
        #endif
        guard let configSnapshot = config, let tokenSnapshot = token, let client else { return }
        let pGen = pairingGeneration
        do {
            _ = try await runCancellableIO { cancelToken in
                try client.postTrigger(
                    baseUrl: configSnapshot.baseUrl,
                    token: tokenSnapshot,
                    action: "ask_agent",
                    itemId: itemId,
                    detail: nil,
                    requireListener: false,
                    requestId: retryRequestId,
                    cancelToken: cancelToken
                )
            }
            guard pGen == pairingGeneration else { return }
            showToast("Trigger saved.", canUndo: false)
        } catch is CancellationError {
            return
        } catch let error as MobileError {
            if case .Cancelled = error { return }
            guard pGen == pairingGeneration else { return }
            showToast(friendlyErrorMessage(error: error, hostLabel: hostLabelInSentence), canUndo: false)
        } catch {
            guard !Task.isCancelled, pGen == pairingGeneration else { return }
            showToast("Couldn't save trigger.", canUndo: false)
        }
    }

    func updateHandoffTarget(_ target: String) {
        guard var cfg = config else { return }
        let trimmed = target.trimmingCharacters(in: .whitespacesAndNewlines)
        cfg.handoffTargetDevice = trimmed.isEmpty ? "MacBook" : trimmed
        config = cfg
        configStore.save(cfg)
    }

    // MARK: - Helpers

    func showToast(_ text: String, canUndo: Bool) {
        toastDismissTask?.cancel()
        toast = ToastMessage(text: text, canUndo: canUndo)
        AccessibilityNotification.Announcement(text).post()
        toastDismissTask = Task { [weak self] in
            try? await Task.sleep(for: .seconds(canUndo ? 5 : 3))
            guard !Task.isCancelled else { return }
            self?.toast = nil
        }
    }

    private func isGoneError(_ error: MobileError) -> Bool {
        switch error {
        case .NotFound:
            return true
        case let .HttpError(status, _, _):
            return status == 410
        default:
            return false
        }
    }

    private func markItemErased(_ itemId: String) {
        erasedIds.insert(itemId)
        imageCache.removeObject(forKey: "thumb:\(itemId)" as NSString)
        imageCache.removeObject(forKey: "raw:\(itemId)" as NSString)
        allLoadedItems.removeAll { $0.id == itemId }
        searchItems.removeAll { $0.id == itemId }
        if nowItem?.id == itemId { nowItem = nil }
        if selectedItem?.id == itemId { selectedItem = nil }
        if case let .detail(item) = activeRootSheet, item.id == itemId {
            activeRootSheet = nil
        }
        persistRecentCache()
    }

    private func hydrateFromCache(forBaseUrl baseUrl: String) {
        let cached = recentClipsCache.load(forBaseUrl: baseUrl)
        guard !cached.isEmpty else { return }
        let items = cached.map { summary in
            InboxItem(
                id: summary.id,
                shortId: summary.shortId,
                kind: summary.kind,
                title: summary.title,
                previewText: summary.previewText,
                // Summaries are truncated offline peeks; mark incomplete so strict copy fetches full text.
                text: nil,
                truncated: true,
                mime: summary.kind.lowercased() == "image" ? "image/jpeg" : "text/plain",
                byteSize: 0,
                sourceApp: summary.sourceLabel,
                site: nil,
                sourceUrl: nil,
                fromDevice: nil,
                actor: summary.isAgent ? InboxActor(kind: "agent", name: summary.sourceLabel ?? "Agent") : nil,
                inReplyTo: nil,
                autoCopyEligible: !summary.isAgent,
                isSaved: summary.isSaved,
                hasThumbnail: false,
                presence: "here",
                createdAtMs: summary.updatedAtMs,
                updatedAtMs: summary.updatedAtMs,
                matchSource: nil,
                score: nil,
                handfulMembers: []
            )
        }
        allLoadedItems = items
        searchItems = items
    }

    private func consumePendingActionIfAny() {
        if let queued = ShelfActionQueue.consume() {
            handleActionRoute(queued)
        }
    }

    private func persistRecentCache() {
        guard let config else { return }
        let summaries = allLoadedItems
            .filter { item in
                item.presence.caseInsensitiveCompare("here") == .orderedSame
                    && item.kind.caseInsensitiveCompare("file") != .orderedSame
                    && (!item.previewText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
                        || !(item.title ?? "").trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
            }
            .prefix(RecentClipsCache.maxEntries)
            .map { item in
                let prov = formatProvenance(
                    item: item,
                    multiDevice: multiDevice,
                    thisPhoneName: config.deviceName
                )
                let previewTruncated = item.truncated
                    || item.previewText.count > RecentClipsCache.maxPreviewChars
                    || (item.byteSize > 0 && item.byteSize > Int64(item.previewText.utf8.count))
                let lowerKind = item.kind.lowercased()
                let verifiedExactText: String? = {
                    guard !item.truncated,
                          item.presence.caseInsensitiveCompare("here") == .orderedSame,
                          lowerKind != "image",
                          lowerKind != "file",
                          let text = item.text,
                          !text.isEmpty,
                          text.utf8.count <= RecentClipsCache.maxExactTextBytes
                    else {
                        return nil
                    }
                    return text
                }()
                return CachedClipSummary(
                    id: item.id,
                    shortId: item.shortId,
                    kind: item.kind,
                    title: item.title,
                    previewText: item.previewText,
                    sourceLabel: prov.primary.isEmpty ? nil : prov.primary,
                    isAgent: prov.isAgent,
                    isSaved: item.isSaved,
                    updatedAtMs: item.updatedAtMs,
                    isTruncated: previewTruncated,
                    exactText: verifiedExactText
                )
            }
        recentClipsCache.save(summaries, forBaseUrl: config.baseUrl)
    }

    private func runCancellableIO<T: Sendable>(
        _ work: @escaping @Sendable (RequestCancelToken) throws -> T
    ) async throws -> T {
        try Task.checkCancellation()
        let cancelToken = RequestCancelToken()
        let result: T = try await withTaskCancellationHandler {
            try await withCheckedThrowingContinuation { continuation in
                DispatchQueue.global(qos: .userInitiated).async {
                    do {
                        continuation.resume(returning: try work(cancelToken))
                    } catch let error as MobileError {
                        if case .Cancelled = error {
                            continuation.resume(throwing: CancellationError())
                        } else {
                            continuation.resume(throwing: error)
                        }
                    } catch {
                        continuation.resume(throwing: error)
                    }
                }
            }
        } onCancel: {
            cancelToken.cancel()
        }
        try Task.checkCancellation()
        return result
    }
}

private final class NotificationObserverToken: @unchecked Sendable {
    private let center: NotificationCenter
    private let token: any NSObjectProtocol

    init(
        center: NotificationCenter = .default,
        name: Notification.Name,
        queue: OperationQueue = .main,
        using block: @escaping @Sendable () -> Void
    ) {
        self.center = center
        self.token = center.addObserver(forName: name, object: nil, queue: queue) { _ in
            block()
        }
    }

    deinit {
        center.removeObserver(token)
    }
}

private final class SseCallbackBridge: SseEventCallback, @unchecked Sendable {
    private weak var owner: ShelfViewModel?
    private let streamGen: UInt64
    private let pairingGen: UInt64

    init(owner: ShelfViewModel, streamGen: UInt64, pairingGen: UInt64) {
        self.owner = owner
        self.streamGen = streamGen
        self.pairingGen = pairingGen
    }

    func onOpen() {
        Task { @MainActor [weak owner, streamGen, pairingGen] in
            owner?.handleSseOpen(streamGen: streamGen, pairingGen: pairingGen)
        }
    }

    func onEvent(event: SseEvent) {
        Task { @MainActor [weak owner, streamGen, pairingGen] in
            owner?.handleSseEvent(event, streamGen: streamGen, pairingGen: pairingGen)
        }
    }

    func onRevoked() {
        Task { @MainActor [weak owner, streamGen, pairingGen] in
            owner?.handleSseRevoked(streamGen: streamGen, pairingGen: pairingGen)
        }
    }

    func onForbidden() {
        Task { @MainActor [weak owner, streamGen, pairingGen] in
            owner?.handleSseForbidden(streamGen: streamGen, pairingGen: pairingGen)
        }
    }

    func onFailure(error: MobileError) {
        Task { @MainActor [weak owner, streamGen, pairingGen] in
            owner?.handleSseFailure(error, streamGen: streamGen, pairingGen: pairingGen)
        }
    }
}
