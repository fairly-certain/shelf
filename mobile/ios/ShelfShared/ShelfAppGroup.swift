import Foundation

public enum ShelfAppGroup {
    public static let appGroupIdentifier = "group.dev.fairlycertain.shelf"
    public static let keychainAccessGroupSuffix = "dev.fairlycertain.shelf"
    public static let configDefaultsKey = "shelf.config.v1"
    public static let recentClipsFilename = "recent_clips_v1.json"

    /// Returns the App Group container URL when entitled, otherwise falls back to Application Support.
    public static func sharedContainerURL() -> URL? {
        if let groupURL = FileManager.default.containerURL(
            forSecurityApplicationGroupIdentifier: appGroupIdentifier
        ) {
            return groupURL
        }
        return FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask).first
    }

    /// Returns App Group `UserDefaults` when available, falling back to `.standard`.
    public static func sharedDefaults() -> UserDefaults {
        if FileManager.default.containerURL(
            forSecurityApplicationGroupIdentifier: appGroupIdentifier
        ) != nil,
           let groupDefaults = UserDefaults(suiteName: appGroupIdentifier)
        {
            return groupDefaults
        }
        return .standard
    }
}

/// Non-secret pairing & preference state. Pairing tokens are stored exclusively in `KeychainStore`.
public struct ShelfConfig: Codable, Equatable, Sendable {
    public var baseUrl: String
    public var deviceName: String
    public var capabilities: [String]
    public var maxAgeSecs: Int64?
    public var handoffTargetDevice: String
    public var lastEventSeq: Int64

    public init(
        baseUrl: String,
        deviceName: String,
        capabilities: [String],
        maxAgeSecs: Int64? = nil,
        handoffTargetDevice: String = "MacBook",
        lastEventSeq: Int64 = 0
    ) {
        self.baseUrl = baseUrl
        self.deviceName = deviceName
        self.capabilities = capabilities
        self.maxAgeSecs = maxAgeSecs
        self.handoffTargetDevice = handoffTargetDevice
        self.lastEventSeq = lastEventSeq
    }

    public func hasCapability(_ capability: String) -> Bool {
        capabilities.contains { $0.caseInsensitiveCompare(capability) == .orderedSame }
    }
}

public protocol ShelfConfigStoring: Sendable {
    func load() -> ShelfConfig?
    func save(_ config: ShelfConfig)
    func clear()
}

public final class InMemoryConfigStore: ShelfConfigStoring, @unchecked Sendable {
    private let lock = NSLock()
    private var stored: ShelfConfig?

    public init(initial: ShelfConfig? = nil) {
        self.stored = initial
    }

    public func load() -> ShelfConfig? {
        lock.withLock { stored }
    }

    public func save(_ config: ShelfConfig) {
        lock.withLock { stored = config }
    }

    public func clear() {
        lock.withLock { stored = nil }
    }
}

public final class ShelfConfigStore: ShelfConfigStoring, @unchecked Sendable {
    private let defaults: UserDefaults
    private let key: String
    private let encoder = JSONEncoder()
    private let decoder = JSONDecoder()

    public init(
        defaults: UserDefaults = ShelfAppGroup.sharedDefaults(),
        key: String = ShelfAppGroup.configDefaultsKey
    ) {
        self.defaults = defaults
        self.key = key
    }

    public func load() -> ShelfConfig? {
        guard let data = defaults.data(forKey: key) else { return nil }
        return try? decoder.decode(ShelfConfig.self, from: data)
    }

    public func save(_ config: ShelfConfig) {
        guard let data = try? encoder.encode(config) else { return }
        defaults.set(data, forKey: key)
    }

    public func clear() {
        defaults.removeObject(forKey: key)
    }
}
