import Foundation

/// Alias matching `CachedClipSummary` so extensions share one lightweight summary type.
public typealias RecentClipSummary = CachedClipSummary

public enum ExtensionClientError: Error, Equatable, LocalizedError, Sendable {
    case invalidURL(String)
    case insecureEndpoint(String)
    case invalidToken
    case invalidInput(String)
    case redirectRefused
    case unauthorized
    case forbidden
    case notFound
    case gone
    case rateLimited
    case serverError(status: Int, detail: String)
    case httpError(status: Int, detail: String)
    case responseTooLarge(actual: Int, limit: Int)
    case truncatedOrUnavailable(String)
    case network(String)
    case parse(String)

    public var errorDescription: String? {
        switch self {
        case let .invalidURL(detail): return detail
        case let .insecureEndpoint(detail): return detail
        case .invalidToken: return "This device's pairing token is invalid."
        case let .invalidInput(detail): return detail
        case .redirectRefused: return "Refused an unexpected redirect from the server."
        case .unauthorized: return "This device's pairing is no longer valid. Pair again in Shelf."
        case .forbidden: return "This pairing doesn't have permission for that action."
        case .notFound: return "That clip is no longer available."
        case .gone: return "That clip is no longer available."
        case .rateLimited: return "Your computer is busy right now. Try again in a moment."
        case let .serverError(_, detail):
            return detail.isEmpty ? "Your computer had an error. Try again in a moment." : detail
        case let .httpError(status, detail):
            return detail.isEmpty ? "Request failed (HTTP \(status))." : detail
        case .responseTooLarge:
            return "The server returned a response that was too large to open safely."
        case let .truncatedOrUnavailable(detail):
            return detail
        case let .network(detail):
            return detail.isEmpty ? "Can't reach Shelf. Check your connection and try again." : detail
        case let .parse(detail):
            return detail.isEmpty ? "Couldn't read the server response." : detail
        }
    }
}

public struct ExtensionActor: Codable, Equatable, Sendable {
    public let kind: String
    public let name: String

    public init(kind: String, name: String) {
        self.kind = kind
        self.name = name
    }
}

public struct ExtensionTriggerListenerInfo: Codable, Equatable, Sendable {
    public let name: String
    public let actions: [String]

    enum CodingKeys: String, CodingKey {
        case name
        case actions
    }

    public init(name: String, actions: [String] = []) {
        self.name = name
        self.actions = actions
    }

    public init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        self.name = try container.decode(String.self, forKey: .name)
        self.actions = try container.decodeIfPresent([String].self, forKey: .actions) ?? []
    }
}

public struct ExtensionInboxItem: Codable, Equatable, Sendable {
    public let id: String
    public let shortId: String
    public let kind: String
    public let title: String?
    public let previewText: String
    public let text: String?
    public let truncated: Bool
    public let mime: String
    public let byteSize: Int64
    public let sourceApp: String?
    public let site: String?
    public let sourceUrl: String?
    public let fromDevice: String?
    public let actor: ExtensionActor?
    public let isSaved: Bool
    public let hasThumbnail: Bool
    public let presence: String
    public let createdAtMs: Int64
    public let updatedAtMs: Int64

    enum CodingKeys: String, CodingKey {
        case id
        case shortId = "short_id"
        case kind
        case title
        case previewText = "preview_text"
        case text
        case truncated
        case mime
        case byteSize = "byte_size"
        case sourceApp = "source_app"
        case site
        case sourceUrl = "source_url"
        case fromDevice = "from_device"
        case actor
        case isSaved = "is_saved"
        case hasThumbnail = "has_thumbnail"
        case presence
        case createdAtMs = "created_at_ms"
        case updatedAtMs = "updated_at_ms"
    }

    public init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        self.id = try container.decode(String.self, forKey: .id)
        self.shortId = try container.decodeIfPresent(String.self, forKey: .shortId) ?? String(self.id.prefix(12))
        self.kind = try container.decodeIfPresent(String.self, forKey: .kind) ?? "text"
        self.title = try container.decodeIfPresent(String.self, forKey: .title)
        self.previewText = try container.decodeIfPresent(String.self, forKey: .previewText) ?? ""
        self.text = try container.decodeIfPresent(String.self, forKey: .text)
        self.truncated = try container.decodeIfPresent(Bool.self, forKey: .truncated) ?? false
        self.mime = try container.decodeIfPresent(String.self, forKey: .mime) ?? "text/plain"
        self.byteSize = try container.decodeIfPresent(Int64.self, forKey: .byteSize) ?? 0
        self.sourceApp = try container.decodeIfPresent(String.self, forKey: .sourceApp)
        self.site = try container.decodeIfPresent(String.self, forKey: .site)
        self.sourceUrl = try container.decodeIfPresent(String.self, forKey: .sourceUrl)
        self.fromDevice = try container.decodeIfPresent(String.self, forKey: .fromDevice)
        self.actor = try container.decodeIfPresent(ExtensionActor.self, forKey: .actor)
        self.isSaved = try container.decodeIfPresent(Bool.self, forKey: .isSaved) ?? false
        self.hasThumbnail = try container.decodeIfPresent(Bool.self, forKey: .hasThumbnail) ?? false
        self.presence = try container.decodeIfPresent(String.self, forKey: .presence) ?? "here"
        self.createdAtMs = try container.decodeIfPresent(Int64.self, forKey: .createdAtMs) ?? 0
        self.updatedAtMs = try container.decodeIfPresent(Int64.self, forKey: .updatedAtMs) ?? self.createdAtMs
    }

    public var hasCompleteText: Bool {
        presence.caseInsensitiveCompare("here") == .orderedSame
            && !truncated
            && (text?.isEmpty == false)
    }

    public func toRecentSummary() -> RecentClipSummary {
        let isAgent = actor?.kind.caseInsensitiveCompare("agent") == .orderedSame
            || (sourceApp?.lowercased().hasPrefix("agent · ") == true)
        let sourceLabel: String? = {
            if isAgent {
                if let name = actor?.name.trimmingCharacters(in: .whitespacesAndNewlines), !name.isEmpty {
                    return name
                }
            }
            if let site = site?.trimmingCharacters(in: .whitespacesAndNewlines), !site.isEmpty {
                return site
            }
            if let app = sourceApp?.trimmingCharacters(in: .whitespacesAndNewlines), !app.isEmpty {
                return app
            }
            return actor?.name.trimmingCharacters(in: .whitespacesAndNewlines).nonEmpty
        }()
        let summaryPreview = previewText.isEmpty ? (text ?? "") : previewText
        let previewIncomplete = truncated
            || summaryPreview.count > RecentClipsCache.maxPreviewChars
            || (byteSize > 0 && byteSize > Int64(summaryPreview.utf8.count))
        let lowerKind = kind.lowercased()
        let verifiedExactText: String? = {
            guard !truncated,
                  presence.caseInsensitiveCompare("here") == .orderedSame,
                  lowerKind != "image",
                  lowerKind != "file",
                  let text,
                  !text.isEmpty,
                  text.utf8.count <= RecentClipsCache.maxExactTextBytes
            else {
                return nil
            }
            return text
        }()
        return RecentClipSummary(
            id: id,
            shortId: shortId,
            kind: kind,
            title: title,
            previewText: String(summaryPreview.prefix(RecentClipsCache.maxPreviewChars)),
            sourceLabel: sourceLabel,
            isAgent: isAgent,
            isSaved: isSaved,
            updatedAtMs: updatedAtMs,
            isTruncated: previewIncomplete,
            exactText: verifiedExactText
        )
    }
}

public struct ExtensionPostClipResult: Decodable, Equatable, Sendable {
    public let deduplicated: Bool
    public let listenerNotified: Bool
    public let item: ExtensionInboxItem?
    public let rawId: String?

    public var itemId: String? {
        item?.id ?? rawId
    }

    enum CodingKeys: String, CodingKey {
        case deduplicated
        case listenerNotified = "listener_notified"
        case item
        case id
    }

    public init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        self.deduplicated = try container.decodeIfPresent(Bool.self, forKey: .deduplicated) ?? false
        self.listenerNotified = try container.decodeIfPresent(Bool.self, forKey: .listenerNotified) ?? false
        self.item = try container.decodeIfPresent(ExtensionInboxItem.self, forKey: .item)
        self.rawId = try container.decodeIfPresent(String.self, forKey: .id)
    }
}

public struct ExtensionHandoffResult: Decodable, Equatable, Sendable {
    public let offerId: String
    public let itemId: String
    public let fromDevice: String
    public let toDevice: String
    public let status: String
    public let createdAtMs: Int64
    public let updatedAtMs: Int64
    public let expiresAtMs: Int64

    enum CodingKeys: String, CodingKey {
        case offerId = "offer_id"
        case itemId = "item_id"
        case fromDevice = "from_device"
        case toDevice = "to_device"
        case status
        case createdAtMs = "created_at_ms"
        case updatedAtMs = "updated_at_ms"
        case expiresAtMs = "expires_at_ms"
    }
}

public struct ExtensionTriggerResult: Decodable, Equatable, Sendable {
    public let action: String
    public let itemId: String?
    public let recorded: Bool
    public let listenerNotified: Bool
    public let desktopNotified: Bool
    public let activeListeners: [ExtensionTriggerListenerInfo]
    public let activeListenerCount: Int?

    enum CodingKeys: String, CodingKey {
        case action
        case itemId = "item_id"
        case recorded
        case listenerNotified = "listener_notified"
        case desktopNotified = "desktop_notified"
        case activeListeners = "active_listeners"
        case activeListenerCount = "active_listener_count"
    }

    public init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        self.action = try container.decodeIfPresent(String.self, forKey: .action) ?? "ask_agent"
        self.itemId = try container.decodeIfPresent(String.self, forKey: .itemId)
        self.recorded = try container.decodeIfPresent(Bool.self, forKey: .recorded) ?? false
        self.listenerNotified = try container.decodeIfPresent(Bool.self, forKey: .listenerNotified) ?? false
        self.desktopNotified = try container.decodeIfPresent(Bool.self, forKey: .desktopNotified) ?? false
        self.activeListeners = try container.decodeIfPresent([ExtensionTriggerListenerInfo].self, forKey: .activeListeners) ?? []
        self.activeListenerCount = try container.decodeIfPresent(Int.self, forKey: .activeListenerCount)
    }
}

public struct ExtensionSearchResult: Decodable, Equatable, Sendable {
    public let items: [ExtensionInboxItem]
    public let count: Int
    public let hasMore: Bool
    public let nextCursor: String?

    enum CodingKeys: String, CodingKey {
        case items
        case count
        case hasMore = "has_more"
        case nextCursor = "next_cursor"
    }

    public init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        self.items = try container.decodeIfPresent([ExtensionInboxItem].self, forKey: .items) ?? []
        self.count = try container.decodeIfPresent(Int.self, forKey: .count) ?? self.items.count
        self.hasMore = try container.decodeIfPresent(Bool.self, forKey: .hasMore) ?? false
        self.nextCursor = try container.decodeIfPresent(String.self, forKey: .nextCursor)
    }
}

public struct ExtensionNowResult: Decodable, Equatable, Sendable {
    public let item: ExtensionInboxItem?
    public let device: String?
    public let scope: String?
    public let capabilities: [String]?
}

/// Refuses every HTTP redirect so bearer tokens never leak to a redirect target.
public final class NoRedirectSessionDelegate: NSObject, URLSessionTaskDelegate, Sendable {
    public override init() {
        super.init()
    }

    public func urlSession(
        _ session: URLSession,
        task: URLSessionTask,
        willPerformHTTPRedirection response: HTTPURLResponse,
        newRequest request: URLRequest,
        completionHandler: @escaping (URLRequest?) -> Void
    ) {
        completionHandler(nil)
    }
}

/// Streams responses on a serial delegate queue while enforcing hard byte limits and refusing all HTTP redirects.
private final class BoundedSessionExecutor: NSObject, URLSessionDataDelegate, @unchecked Sendable {
    private final class TaskState {
        let maxBytes: Int
        var response: HTTPURLResponse?
        var data = Data()
        var overflowed = false
        let continuation: CheckedContinuation<(HTTPURLResponse, Data), Error>

        init(maxBytes: Int, continuation: CheckedContinuation<(HTTPURLResponse, Data), Error>) {
            self.maxBytes = maxBytes
            self.continuation = continuation
        }
    }

    private let lock = NSLock()
    private var tasks: [Int: TaskState] = [:]
    private var session: URLSession!

    init(configuration: URLSessionConfiguration) {
        super.init()
        let queue = OperationQueue()
        queue.name = "dev.fairlycertain.shelf.ext-http"
        queue.maxConcurrentOperationCount = 1
        self.session = URLSession(configuration: configuration, delegate: self, delegateQueue: queue)
    }

    func finishTasksAndInvalidate() {
        session.finishTasksAndInvalidate()
    }

    static let shared: BoundedSessionExecutor = {
        let config = URLSessionConfiguration.ephemeral
        config.timeoutIntervalForRequest = ExtensionInboxClient.requestTimeoutSeconds
        config.timeoutIntervalForResource = ExtensionInboxClient.resourceTimeoutSeconds
        config.httpCookieStorage = nil
        config.httpShouldSetCookies = false
        config.requestCachePolicy = .reloadIgnoringLocalCacheData
        config.urlCache = nil
        return BoundedSessionExecutor(configuration: config)
    }()

    private final class CancellationFlag: @unchecked Sendable {
        var cancelled = false
    }

    func perform(request: URLRequest, maxBytes: Int) async throws -> (HTTPURLResponse, Data) {
        let task = session.dataTask(with: request)
        let taskId = task.taskIdentifier
        let cancelFlag = CancellationFlag()
        return try await withTaskCancellationHandler {
            try await withCheckedThrowingContinuation { continuation in
                let shouldResumeTask = lock.withLock { () -> Bool in
                    if cancelFlag.cancelled {
                        return false
                    }
                    tasks[taskId] = TaskState(maxBytes: maxBytes, continuation: continuation)
                    return true
                }
                if shouldResumeTask {
                    task.resume()
                } else {
                    continuation.resume(throwing: CancellationError())
                }
            }
        } onCancel: {
            let pendingState = lock.withLock { () -> TaskState? in
                cancelFlag.cancelled = true
                return tasks.removeValue(forKey: taskId)
            }
            task.cancel()
            pendingState?.continuation.resume(throwing: CancellationError())
        }
    }

    func urlSession(
        _ session: URLSession,
        task: URLSessionTask,
        willPerformHTTPRedirection response: HTTPURLResponse,
        newRequest request: URLRequest,
        completionHandler: @escaping (URLRequest?) -> Void
    ) {
        completionHandler(nil)
    }

    func urlSession(
        _ session: URLSession,
        dataTask: URLSessionDataTask,
        didReceive response: URLResponse,
        completionHandler: @escaping (URLSession.ResponseDisposition) -> Void
    ) {
        guard let http = response as? HTTPURLResponse else {
            completionHandler(.cancel)
            return
        }
        guard let state = lock.withLock({ tasks[dataTask.taskIdentifier] }) else {
            completionHandler(.cancel)
            return
        }
        let maxAllowed = http.statusCode >= 200 && http.statusCode < 300
            ? state.maxBytes
            : ExtensionInboxClient.maxErrorBytes

        if http.expectedContentLength > 0 && http.expectedContentLength > Int64(maxAllowed) {
            let removed = lock.withLock { tasks.removeValue(forKey: dataTask.taskIdentifier) }
            removed?.continuation.resume(
                throwing: ExtensionClientError.responseTooLarge(
                    actual: Int(min(http.expectedContentLength, Int64(Int.max))),
                    limit: maxAllowed
                )
            )
            completionHandler(.cancel)
            return
        }

        // Serial delegateQueue guarantees single-threaded mutation of TaskState.
        state.response = http
        completionHandler(.allow)
    }

    func urlSession(_ session: URLSession, dataTask: URLSessionDataTask, didReceive data: Data) {
        guard let state = lock.withLock({ tasks[dataTask.taskIdentifier] }), !state.overflowed else {
            return
        }
        // Serial delegateQueue allows mutating state.data directly in place without struct copying.
        let isError = (state.response?.statusCode ?? 200) >= 300
        let limit = isError ? ExtensionInboxClient.maxErrorBytes : state.maxBytes
        let nextSize = state.data.count + data.count
        if nextSize > limit {
            state.overflowed = true
            let removed = lock.withLock { tasks.removeValue(forKey: dataTask.taskIdentifier) }
            dataTask.cancel()
            removed?.continuation.resume(throwing: ExtensionClientError.responseTooLarge(actual: nextSize, limit: limit))
            return
        }
        state.data.append(data)
    }

    func urlSession(_ session: URLSession, task: URLSessionTask, didCompleteWithError error: Error?) {
        guard let state = lock.withLock({ tasks.removeValue(forKey: task.taskIdentifier) }) else {
            return
        }
        if let error {
            let nsError = error as NSError
            if nsError.domain == NSURLErrorDomain && nsError.code == NSURLErrorTimedOut {
                state.continuation.resume(throwing: ExtensionClientError.network("The server took too long to respond."))
            } else {
                state.continuation.resume(throwing: ExtensionClientError.network(nsError.localizedDescription))
            }
            return
        }
        guard let response = state.response else {
            state.continuation.resume(throwing: ExtensionClientError.network("No HTTP response received."))
            return
        }
        state.continuation.resume(returning: (response, state.data))
    }
}

/// Breaks the `URLSession -> delegate` retain cycle for non-shared test executors.
private final class SessionExecutorOwner: @unchecked Sendable {
    let executor: BoundedSessionExecutor
    private let invalidatesOnDeinit: Bool

    init(executor: BoundedSessionExecutor, invalidatesOnDeinit: Bool) {
        self.executor = executor
        self.invalidatesOnDeinit = invalidatesOnDeinit
    }

    deinit {
        if invalidatesOnDeinit {
            executor.finishTasksAndInvalidate()
        }
    }
}

/// Lean, pure-Swift HTTP client shared by iOS extensions (`Share`, `Keyboard`, `Controls`)
/// so extensions never link the 21 MB `ShelfMobileFFI` Rust runtime.
public struct ExtensionInboxClient: Sendable {
    public static let maxJsonBytes = 4 * 1024 * 1024
    public static let maxErrorBytes = 64 * 1024
    public static let maxBaseURLBytes = 8192
    public static let maxTitleChars = 200
    public static let requestTimeoutSeconds: TimeInterval = 10
    public static let resourceTimeoutSeconds: TimeInterval = 30
    public static let defaultAllowLoopbackHttp: Bool = {
        #if DEBUG
        return true
        #else
        return false
        #endif
    }()

    public let allowLoopbackHttp: Bool
    private let executorOwner: SessionExecutorOwner
    private let redirectDelegate = NoRedirectSessionDelegate()

    public init(allowLoopbackHttp: Bool = ExtensionInboxClient.defaultAllowLoopbackHttp) {
        self.allowLoopbackHttp = allowLoopbackHttp
        self.executorOwner = SessionExecutorOwner(
            executor: BoundedSessionExecutor.shared,
            invalidatesOnDeinit: false
        )
    }

    /// Initializer allowing custom `URLSessionConfiguration` (for `URLProtocol` unit tests).
    public init(
        allowLoopbackHttp: Bool = ExtensionInboxClient.defaultAllowLoopbackHttp,
        configuration: URLSessionConfiguration
    ) {
        let cfg = configuration.copy() as? URLSessionConfiguration ?? configuration
        cfg.timeoutIntervalForRequest = Self.requestTimeoutSeconds
        cfg.timeoutIntervalForResource = Self.resourceTimeoutSeconds
        cfg.httpCookieStorage = nil
        cfg.httpShouldSetCookies = false
        cfg.requestCachePolicy = .reloadIgnoringLocalCacheData
        cfg.urlCache = nil
        self.allowLoopbackHttp = allowLoopbackHttp
        self.executorOwner = SessionExecutorOwner(
            executor: BoundedSessionExecutor(configuration: cfg),
            invalidatesOnDeinit: true
        )
    }

    /// Validates a configured Shelf server base URL strictly.
    public static func validateBaseURL(_ raw: String, allowLoopbackHttp: Bool) throws -> URL {
        guard raw.utf8.count <= maxBaseURLBytes else {
            throw ExtensionClientError.invalidURL("Server URL exceeds \(maxBaseURLBytes) bytes.")
        }
        guard !hasControlChars(raw) else {
            throw ExtensionClientError.invalidURL("Server URL must not contain control characters.")
        }
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else {
            throw ExtensionClientError.invalidURL("Server URL must not be empty.")
        }
        guard !trimmed.contains("?"), !trimmed.contains("#") else {
            throw ExtensionClientError.invalidURL("Server URL must not include a query string or fragment.")
        }
        guard trimmed.contains("://"), let url = URL(string: trimmed) else {
            throw ExtensionClientError.invalidURL("Invalid server URL format.")
        }
        guard let scheme = url.scheme?.lowercased(), !scheme.isEmpty else {
            throw ExtensionClientError.invalidURL("Server URL must include a scheme.")
        }
        guard let host = url.host, !host.isEmpty else {
            throw ExtensionClientError.invalidURL("Server URL must include a host.")
        }
        if hasEmbeddedCredentials(raw: trimmed, url: url) {
            throw ExtensionClientError.invalidURL("Server URL must not include embedded credentials.")
        }

        switch scheme {
        case "https":
            break
        case "http":
            guard allowLoopbackHttp && isLoopbackHost(host) else {
                throw ExtensionClientError.insecureEndpoint("HTTPS is required to connect to Shelf.")
            }
        default:
            throw ExtensionClientError.invalidURL("Unsupported URL scheme: \(scheme)")
        }

        if let query = url.query, !query.isEmpty {
            throw ExtensionClientError.invalidURL("Server URL must not include a query string.")
        }
        if url.fragment != nil {
            throw ExtensionClientError.invalidURL("Server URL must not include a fragment.")
        }

        guard var components = URLComponents(url: url, resolvingAgainstBaseURL: false) else {
            throw ExtensionClientError.invalidURL("Invalid server URL format.")
        }
        while components.path.hasSuffix("/") && components.path.count > 1 {
            components.path.removeLast()
        }
        if components.path == "/" {
            components.path = ""
        }
        guard let normalized = components.url else {
            throw ExtensionClientError.invalidURL("Invalid server URL format.")
        }
        return normalized
    }

    public static func isLoopbackHost(_ host: String) -> Bool {
        let normalized = host.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        return normalized == "127.0.0.1" || normalized == "localhost"
    }

    public static func hasControlChars(_ value: String) -> Bool {
        value.unicodeScalars.contains { $0.value < 0x20 || $0.value == 0x7F }
    }

    private static func hasEmbeddedCredentials(raw: String, url: URL) -> Bool {
        if url.user != nil || url.password != nil {
            return true
        }
        guard let schemeRange = raw.range(of: "://") else { return false }
        let afterScheme = raw[schemeRange.upperBound...]
        let endIdx = afterScheme.firstIndex { $0 == "/" || $0 == "?" || $0 == "#" } ?? afterScheme.endIndex
        return afterScheme[..<endIdx].contains("@")
    }

    private static func validateToken(_ token: String) throws -> String {
        guard !token.isEmpty else {
            throw ExtensionClientError.invalidToken
        }
        let valid = token.utf8.allSatisfy { $0 >= 0x21 && $0 <= 0x7E }
        guard valid else {
            throw ExtensionClientError.invalidToken
        }
        return token
    }

    private static func validateHeaderValue(_ value: String, label: String) throws -> String {
        guard !value.isEmpty, value.utf8.allSatisfy({ $0 >= 0x20 && $0 <= 0x7E }) else {
            throw ExtensionClientError.invalidInput("\(label) contains invalid characters.")
        }
        return value
    }

    private func endpointURL(
        baseUrl: String,
        pathSegments: [String],
        queryItems: [URLQueryItem] = []
    ) throws -> URL {
        let base = try Self.validateBaseURL(baseUrl, allowLoopbackHttp: allowLoopbackHttp)
        guard var components = URLComponents(url: base, resolvingAgainstBaseURL: false) else {
            throw ExtensionClientError.invalidURL("Invalid server URL format.")
        }
        let allowed = CharacterSet.urlPathAllowed.subtracting(CharacterSet(charactersIn: "/?#"))
        var encodedSegments: [String] = []
        for segment in pathSegments {
            guard !segment.isEmpty, segment != ".", segment != "..",
                  let encoded = segment.addingPercentEncoding(withAllowedCharacters: allowed)
            else {
                throw ExtensionClientError.invalidInput("Invalid path segment.")
            }
            encodedSegments.append(encoded)
        }
        let basePath = components.percentEncodedPath.trimmingCharacters(in: CharacterSet(charactersIn: "/"))
        let suffix = encodedSegments.joined(separator: "/")
        if basePath.isEmpty {
            components.percentEncodedPath = "/\(suffix)"
        } else {
            components.percentEncodedPath = "/\(basePath)/\(suffix)"
        }
        if !queryItems.isEmpty {
            components.queryItems = queryItems
        }
        guard let url = components.url else {
            throw ExtensionClientError.invalidURL("Couldn't construct endpoint URL.")
        }
        return url
    }

    // MARK: - API Methods

    public func postTextClip(
        config: ShelfConfig,
        token: String,
        text: String,
        title: String? = nil,
        url: String? = nil,
        idempotencyKey: String = UUID().uuidString
    ) async throws -> ExtensionPostClipResult {
        let endpoint = try endpointURL(baseUrl: config.baseUrl, pathSegments: ["clip"])
        let cleanToken = try Self.validateToken(token)
        let idem = try Self.validateHeaderValue(idempotencyKey, label: "idempotency_key")

        var payload: [String: Any] = [
            "text": text,
            "idempotency_key": idem,
        ]
        if let cleanTitle = Self.sanitizeTitle(title) {
            payload["title"] = cleanTitle
        }
        if let trimmedUrl = url?.trimmingCharacters(in: .whitespacesAndNewlines), !trimmedUrl.isEmpty {
            payload["url"] = trimmedUrl
        }
        let body = try JSONSerialization.data(withJSONObject: payload, options: [])

        var request = URLRequest(url: endpoint, timeoutInterval: Self.requestTimeoutSeconds)
        request.httpMethod = "POST"
        request.setValue("Bearer \(cleanToken)", forHTTPHeaderField: "Authorization")
        request.setValue(idem, forHTTPHeaderField: "X-Shelf-Idempotency-Key")
        request.setValue("application/json; charset=utf-8", forHTTPHeaderField: "Content-Type")
        request.httpBody = body

        let data = try await executeJSON(request: request)
        return try Self.parsePostClipResponse(data)
    }

    public func postImageClip(
        config: ShelfConfig,
        token: String,
        jpegData: Data,
        filename: String,
        title: String? = nil,
        idempotencyKey: String = UUID().uuidString
    ) async throws -> ExtensionPostClipResult {
        guard !jpegData.isEmpty else {
            throw ExtensionClientError.invalidInput("Image data is empty.")
        }
        let endpoint = try endpointURL(baseUrl: config.baseUrl, pathSegments: ["clip"])
        let cleanToken = try Self.validateToken(token)
        let idem = try Self.validateHeaderValue(idempotencyKey, label: "idempotency_key")
        let boundary = "ShelfExt-\(UUID().uuidString.replacingOccurrences(of: "-", with: ""))"
        let body = Self.buildImageMultipartBody(
            jpegData: jpegData,
            filename: filename,
            title: title,
            idempotencyKey: idem,
            boundary: boundary
        )

        var request = URLRequest(url: endpoint, timeoutInterval: Self.resourceTimeoutSeconds)
        request.httpMethod = "POST"
        request.setValue("Bearer \(cleanToken)", forHTTPHeaderField: "Authorization")
        request.setValue(idem, forHTTPHeaderField: "X-Shelf-Idempotency-Key")
        request.setValue("multipart/form-data; boundary=\(boundary)", forHTTPHeaderField: "Content-Type")
        request.httpBody = body

        let data = try await executeJSON(request: request)
        return try Self.parsePostClipResponse(data)
    }

    public func postHandoff(
        config: ShelfConfig,
        token: String,
        itemId: String,
        toDevice: String,
        ttlSecs: Int = 300
    ) async throws -> ExtensionHandoffResult {
        let endpoint = try endpointURL(baseUrl: config.baseUrl, pathSegments: ["handoff"])
        let cleanToken = try Self.validateToken(token)
        let target = toDevice.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !itemId.isEmpty, !target.isEmpty else {
            throw ExtensionClientError.invalidInput("Missing clip ID or target device.")
        }

        let payload: [String: Any] = [
            "item_id": itemId,
            "to_device": target,
            "ttl_secs": max(1, ttlSecs),
        ]
        let body = try JSONSerialization.data(withJSONObject: payload, options: [])

        var request = URLRequest(url: endpoint, timeoutInterval: Self.requestTimeoutSeconds)
        request.httpMethod = "POST"
        request.setValue("Bearer \(cleanToken)", forHTTPHeaderField: "Authorization")
        request.setValue("application/json; charset=utf-8", forHTTPHeaderField: "Content-Type")
        request.httpBody = body

        let data = try await executeJSON(request: request)
        return try Self.parseHandoffResponse(data)
    }

    public func postTrigger(
        config: ShelfConfig,
        token: String,
        action: String,
        itemId: String? = nil,
        detail: String? = nil,
        requireListener: Bool = true,
        requestId: String? = nil
    ) async throws -> ExtensionTriggerResult {
        let endpoint = try endpointURL(baseUrl: config.baseUrl, pathSegments: ["trigger"])
        let cleanToken = try Self.validateToken(token)

        var payload: [String: Any] = ["action": action]
        if let id = itemId?.trimmingCharacters(in: .whitespacesAndNewlines), !id.isEmpty {
            payload["item_id"] = id
        }
        if let d = detail?.trimmingCharacters(in: .whitespacesAndNewlines), !d.isEmpty {
            payload["detail"] = d
        }
        if requireListener {
            payload["require_listener"] = true
        }
        let cleanRequestId: String? = {
            guard let trimmed = requestId?.trimmingCharacters(in: .whitespacesAndNewlines),
                  !trimmed.isEmpty
            else { return nil }
            return trimmed
        }()
        if let cleanRequestId {
            payload["request_id"] = cleanRequestId
        }
        let body = try JSONSerialization.data(withJSONObject: payload, options: [])

        var request = URLRequest(url: endpoint, timeoutInterval: Self.requestTimeoutSeconds)
        request.httpMethod = "POST"
        request.setValue("Bearer \(cleanToken)", forHTTPHeaderField: "Authorization")
        request.setValue("application/json; charset=utf-8", forHTTPHeaderField: "Content-Type")
        if let cleanRequestId {
            request.setValue(cleanRequestId, forHTTPHeaderField: "Idempotency-Key")
        }
        request.httpBody = body

        let data = try await executeJSON(request: request)
        return try Self.parseTriggerResponse(data)
    }

    public func fetchRecentClips(
        config: ShelfConfig,
        token: String,
        limit: Int = RecentClipsCache.maxEntries
    ) async throws -> [RecentClipSummary] {
        let cappedLimit = max(1, min(limit, 50))
        let endpoint = try endpointURL(
            baseUrl: config.baseUrl,
            pathSegments: ["search"],
            queryItems: [
                URLQueryItem(name: "q", value: ""),
                URLQueryItem(name: "mode", value: "exact"),
                URLQueryItem(name: "limit", value: "\(cappedLimit)"),
            ]
        )
        let cleanToken = try Self.validateToken(token)

        var request = URLRequest(url: endpoint, timeoutInterval: Self.requestTimeoutSeconds)
        request.httpMethod = "GET"
        request.setValue("Bearer \(cleanToken)", forHTTPHeaderField: "Authorization")

        let data = try await executeJSON(request: request)
        let search = try Self.parseSearchResponse(data)
        return search.items
            .filter { $0.presence.caseInsensitiveCompare("here") == .orderedSame }
            .map { $0.toRecentSummary() }
    }

    public func fetchLatestClip(
        config: ShelfConfig,
        token: String
    ) async throws -> RecentClipSummary? {
        let endpoint = try endpointURL(baseUrl: config.baseUrl, pathSegments: ["now"])
        let cleanToken = try Self.validateToken(token)

        var request = URLRequest(url: endpoint, timeoutInterval: Self.requestTimeoutSeconds)
        request.httpMethod = "GET"
        request.setValue("Bearer \(cleanToken)", forHTTPHeaderField: "Authorization")

        let data = try await executeJSON(request: request)
        let now = try Self.parseNowResponse(data)
        return now.item?.toRecentSummary()
    }

    /// Fetches the complete text of `itemId`. Rejects truncated or absent items so extensions
    /// never silently insert partial clips.
    public func fetchCompleteText(
        config: ShelfConfig,
        token: String,
        itemId: String
    ) async throws -> String {
        let endpoint = try endpointURL(baseUrl: config.baseUrl, pathSegments: ["item", itemId])
        let cleanToken = try Self.validateToken(token)

        var request = URLRequest(url: endpoint, timeoutInterval: Self.requestTimeoutSeconds)
        request.httpMethod = "GET"
        request.setValue("Bearer \(cleanToken)", forHTTPHeaderField: "Authorization")

        let data = try await executeJSON(request: request)
        let item = try Self.parseItemResponse(data)
        guard item.presence.caseInsensitiveCompare("here") == .orderedSame else {
            throw ExtensionClientError.truncatedOrUnavailable("This clip is no longer available here.")
        }
        guard !item.truncated else {
            throw ExtensionClientError.truncatedOrUnavailable("Clip is too large to insert directly.")
        }
        guard let text = item.text, !text.isEmpty else {
            throw ExtensionClientError.truncatedOrUnavailable("Open Shelf to copy this clip.")
        }
        return text
    }

    // MARK: - Multipart & Wire Parsing Helpers

    /// Builds RFC 2046 multipart/form-data body using field name `"media"` to match Shelf server.
    public static func buildImageMultipartBody(
        jpegData: Data,
        filename: String,
        title: String?,
        idempotencyKey: String,
        boundary: String
    ) -> Data {
        var body = Data()
        let safeFilename = sanitizeFilename(filename)
        body.appendUTF8("--\(boundary)\r\n")
        body.appendUTF8("Content-Disposition: form-data; name=\"media\"; filename=\"\(safeFilename)\"\r\n")
        body.appendUTF8("Content-Type: image/jpeg\r\n\r\n")
        body.append(jpegData)
        body.appendUTF8("\r\n")

        body.appendUTF8("--\(boundary)\r\n")
        body.appendUTF8("Content-Disposition: form-data; name=\"idempotency_key\"\r\n\r\n")
        body.appendUTF8("\(idempotencyKey)\r\n")

        if let cleanTitle = sanitizeTitle(title) {
            body.appendUTF8("--\(boundary)\r\n")
            body.appendUTF8("Content-Disposition: form-data; name=\"title\"\r\n\r\n")
            body.appendUTF8("\(cleanTitle)\r\n")
        }

        body.appendUTF8("--\(boundary)--\r\n")
        return body
    }

    public static func parsePostClipResponse(_ data: Data) throws -> ExtensionPostClipResult {
        try decode(ExtensionPostClipResult.self, from: data)
    }

    public static func parseHandoffResponse(_ data: Data) throws -> ExtensionHandoffResult {
        try decode(ExtensionHandoffResult.self, from: data)
    }

    public static func parseTriggerResponse(_ data: Data) throws -> ExtensionTriggerResult {
        try decode(ExtensionTriggerResult.self, from: data)
    }

    public static func parseSearchResponse(_ data: Data) throws -> ExtensionSearchResult {
        try decode(ExtensionSearchResult.self, from: data)
    }

    public static func parseNowResponse(_ data: Data) throws -> ExtensionNowResult {
        try decode(ExtensionNowResult.self, from: data)
    }

    public static func parseItemResponse(_ data: Data) throws -> ExtensionInboxItem {
        try decode(ExtensionInboxItem.self, from: data)
    }

    private static func decode<T: Decodable>(_ type: T.Type, from data: Data) throws -> T {
        do {
            return try JSONDecoder().decode(T.self, from: data)
        } catch {
            throw ExtensionClientError.parse("Couldn't decode response: \(error.localizedDescription)")
        }
    }

    // MARK: - Formatting Parity

    /// Matches Rust `format_trigger_sent_message` so extensions do not link `ShelfMobileFFI`.
    public static func formatTriggerSentMessage(
        listeners: [ExtensionTriggerListenerInfo],
        count: Int?
    ) -> String {
        var distinct: [String] = []
        for listener in listeners {
            let trimmed = listener.name.trimmingCharacters(in: .whitespacesAndNewlines)
            if !trimmed.isEmpty && !distinct.contains(trimmed) {
                distinct.append(trimmed)
            }
        }
        switch distinct.count {
        case 1:
            return "Trigger saved. \(distinct[0]) is listening"
        case 2:
            return "Trigger saved. \(distinct[0]) and \(distinct[1]) are listening"
        case let n where n >= 3:
            return "Trigger saved. \(distinct[0]) and \(n - 1) others are listening"
        default:
            switch count {
            case 1: return "Trigger saved. 1 agent is listening"
            case let c? where c > 1: return "Trigger saved. \(c) agents are listening"
            default: return "Trigger saved. Listener status unavailable."
            }
        }
    }

    public static func friendlyHostName(baseUrl: String) -> String {
        let trimmed = baseUrl.trimmingCharacters(in: .whitespacesAndNewlines)
        guard let host = URL(string: trimmed)?.host, !host.isEmpty else {
            return "your computer"
        }
        if isLoopbackHost(host) || host.contains(":") || isIPv4Literal(host) {
            return "your computer"
        }
        let short = host.split(separator: ".").first.map(String.init) ?? host
        return short.isEmpty ? "your computer" : short
    }

    public static func friendlyErrorMessage(_ error: Error, hostLabel: String) -> String {
        let target = hostLabel.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
            ? "your computer"
            : hostLabel
        guard let clientError = error as? ExtensionClientError else {
            return "Can't reach \(target). Check your connection and try again."
        }
        switch clientError {
        case .unauthorized:
            return "This device's pairing is no longer valid. Pair again in Shelf."
        case .forbidden:
            return "This pairing doesn't have permission for that action."
        case .notFound, .gone:
            return "That clip is no longer available on \(target)."
        case .rateLimited:
            return "\(target) is busy right now. Try again in a moment."
        case .serverError:
            return "\(target) had an error. Try again in a moment."
        case .insecureEndpoint:
            return "HTTPS is required to connect to Shelf."
        case .redirectRefused:
            return "Refused an unexpected redirect from \(target)."
        case .responseTooLarge:
            return "\(target) returned a response that was too large to open safely."
        case let .truncatedOrUnavailable(detail):
            return detail
        case .invalidToken:
            return "This device's pairing token is invalid."
        case let .invalidURL(detail), let .invalidInput(detail), let .parse(detail):
            return detail
        case let .httpError(_, detail):
            return detail.isEmpty ? "Can't reach \(target). Try again." : detail
        case let .network(detail):
            return detail.isEmpty ? "Can't reach \(target). Check your connection and try again." : detail
        }
    }

    public static func sanitizeTitle(_ raw: String?) -> String? {
        guard let raw else { return nil }
        let cleaned = String(raw.unicodeScalars.filter { $0.value >= 0x20 && $0.value != 0x7F })
            .trimmingCharacters(in: .whitespacesAndNewlines)
        guard !cleaned.isEmpty else { return nil }
        return String(cleaned.prefix(maxTitleChars))
    }

    public static func sanitizeFilename(_ raw: String) -> String {
        let cleaned = String(
            raw.unicodeScalars.filter {
                $0.value >= 0x20 && $0.value != 0x7F
                    && $0 != "\"" && $0 != "\\" && $0 != "/"
            }
        ).trimmingCharacters(in: .whitespacesAndNewlines)
        return cleaned.isEmpty ? "photo.jpg" : cleaned
    }

    public static func formatByteSize(_ bytes: Int) -> String {
        let safe = max(0, bytes)
        if safe < 1024 {
            return "\(safe) B"
        } else if safe < 1_048_576 {
            let kb = Double(safe) / 1024.0
            if kb < 10.0 {
                return "\(trimDecimal(kb)) KB"
            }
            return "\(Int(kb.rounded())) KB"
        } else {
            return "\(trimDecimal(Double(safe) / 1_048_576.0)) MB"
        }
    }

    // MARK: - Internal Request Execution

    private func executeJSON(request: URLRequest) async throws -> Data {
        _ = redirectDelegate
        let (response, data) = try await executorOwner.executor.perform(request: request, maxBytes: Self.maxJsonBytes)
        let status = response.statusCode
        if (300..<400).contains(status) {
            throw ExtensionClientError.redirectRefused
        }
        guard (200..<300).contains(status) else {
            let detail = Self.extractErrorDetail(from: data)
            switch status {
            case 401: throw ExtensionClientError.unauthorized
            case 403: throw ExtensionClientError.forbidden
            case 404: throw ExtensionClientError.notFound
            case 410: throw ExtensionClientError.gone
            case 429: throw ExtensionClientError.rateLimited
            case 500..<600: throw ExtensionClientError.serverError(status: status, detail: detail)
            default: throw ExtensionClientError.httpError(status: status, detail: detail)
            }
        }
        return data
    }

    private static func extractErrorDetail(from data: Data) -> String {
        guard !data.isEmpty else { return "" }
        let capped = data.count > maxErrorBytes ? data.prefix(maxErrorBytes) : data[...]
        if let json = try? JSONSerialization.jsonObject(with: Data(capped)) as? [String: Any] {
            if let message = json["error"] as? String {
                return message.trimmingCharacters(in: .whitespacesAndNewlines)
            }
            if let message = json["message"] as? String {
                return message.trimmingCharacters(in: .whitespacesAndNewlines)
            }
        }
        return ""
    }

    private static func isIPv4Literal(_ host: String) -> Bool {
        let parts = host.split(separator: ".")
        return parts.count == 4 && parts.allSatisfy { !$0.isEmpty && $0.count <= 3 && $0.allSatisfy(\.isNumber) }
    }

    private static func trimDecimal(_ value: Double) -> String {
        let formatted = String(format: "%.1f", value)
        return formatted.hasSuffix(".0") ? String(formatted.dropLast(2)) : formatted
    }
}

private extension Data {
    mutating func appendUTF8(_ string: String) {
        append(Data(string.utf8))
    }
}

private extension String {
    var nonEmpty: String? {
        isEmpty ? nil : self
    }
}
