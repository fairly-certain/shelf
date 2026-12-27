import Foundation

/// Lightweight summary of a recent non-sensitive clip cached in the App Group container
/// for offline peek and Phase M2 keyboard extension reuse.
public struct CachedClipSummary: Codable, Equatable, Identifiable, Sendable {
    public let id: String
    public let shortId: String
    public let kind: String
    public let title: String?
    public let previewText: String
    public let sourceLabel: String?
    public let isAgent: Bool
    public let isSaved: Bool
    public let updatedAtMs: Int64
    public let isTruncated: Bool?
    public let exactText: String?

    public init(
        id: String,
        shortId: String,
        kind: String,
        title: String?,
        previewText: String,
        sourceLabel: String?,
        isAgent: Bool,
        isSaved: Bool,
        updatedAtMs: Int64,
        isTruncated: Bool? = nil,
        exactText: String? = nil
    ) {
        self.id = id
        self.shortId = shortId
        self.kind = kind
        self.title = title
        self.previewText = previewText
        self.sourceLabel = sourceLabel
        self.isAgent = isAgent
        self.isSaved = isSaved
        self.updatedAtMs = updatedAtMs
        self.isTruncated = isTruncated
        self.exactText = exactText
    }

    public var hasVerifiedExactText: Bool {
        exactText != nil
    }

    public var likelyTruncated: Bool {
        if let isTruncated {
            return isTruncated
        }
        return previewText.count >= RecentClipsCache.maxPreviewChars
    }
}

private struct CachedClipsEnvelope: Codable, Sendable {
    let baseUrl: String
    let entries: [CachedClipSummary]
}

public final class RecentClipsCache: @unchecked Sendable {
    public static let maxEntries = 25
    public static let maxPreviewChars = 160
    public static let maxExactTextBytes = 4096

    private let fileURL: URL?
    private let lock = NSLock()
    private let encoder = JSONEncoder()
    private let decoder = JSONDecoder()

    public init(fileURL: URL? = ShelfAppGroup.sharedContainerURL()?.appendingPathComponent(ShelfAppGroup.recentClipsFilename)) {
        self.fileURL = fileURL
    }

    public func load(forBaseUrl baseUrl: String) -> [CachedClipSummary] {
        let normalizedTarget = Self.normalizeBaseUrl(baseUrl)
        return lock.withLock {
            guard let fileURL,
                  let data = try? Data(contentsOf: fileURL),
                  let envelope = try? decoder.decode(CachedClipsEnvelope.self, from: data),
                  Self.normalizeBaseUrl(envelope.baseUrl) == normalizedTarget
            else {
                return []
            }
            return Array(envelope.entries.prefix(Self.maxEntries))
        }
    }

    public func save(_ items: [CachedClipSummary], forBaseUrl baseUrl: String) {
        let normalizedTarget = Self.normalizeBaseUrl(baseUrl)
        lock.withLock {
            guard let fileURL else { return }
            let trimmed = items
                .filter { Self.isEligibleSummary($0) }
                .prefix(Self.maxEntries)
                .map { entry -> CachedClipSummary in
                    let wasClipped = entry.previewText.count > Self.maxPreviewChars
                    let preview = wasClipped
                        ? String(entry.previewText.prefix(Self.maxPreviewChars))
                        : entry.previewText
                    let truncatedFlag: Bool? = wasClipped ? true : entry.isTruncated
                    let lowerKind = entry.kind.lowercased()
                    let verifiedExact: String? = {
                        guard lowerKind != "image",
                              lowerKind != "file",
                              let candidate = entry.exactText,
                              !candidate.isEmpty,
                              candidate.utf8.count <= Self.maxExactTextBytes
                        else {
                            return nil
                        }
                        return candidate
                    }()
                    return CachedClipSummary(
                        id: entry.id,
                        shortId: entry.shortId,
                        kind: entry.kind,
                        title: entry.title,
                        previewText: preview,
                        sourceLabel: entry.sourceLabel,
                        isAgent: entry.isAgent,
                        isSaved: entry.isSaved,
                        updatedAtMs: entry.updatedAtMs,
                        isTruncated: truncatedFlag,
                        exactText: verifiedExact
                    )
                }

            let dir = fileURL.deletingLastPathComponent()
            let dirExisted = FileManager.default.fileExists(atPath: dir.path)
            try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
            if !dirExisted {
                Self.excludeFromBackup(dir)
            }

            let envelope = CachedClipsEnvelope(baseUrl: normalizedTarget, entries: Array(trimmed))
            guard let data = try? encoder.encode(envelope) else { return }
            do {
                try data.write(to: fileURL, options: [.atomic, .completeFileProtectionUntilFirstUserAuthentication])
                Self.excludeFromBackup(fileURL)
            } catch {
                // Best-effort offline peek cache; never fail active flows on write failure.
            }
        }
    }

    public func clear() {
        lock.withLock {
            guard let fileURL else { return }
            try? FileManager.default.removeItem(at: fileURL)
        }
    }

    private static func normalizeBaseUrl(_ url: String) -> String {
        url.trimmingCharacters(in: .whitespacesAndNewlines)
            .trimmingCharacters(in: CharacterSet(charactersIn: "/"))
    }

    private static func isEligibleSummary(_ entry: CachedClipSummary) -> Bool {
        if entry.kind.caseInsensitiveCompare("file") == .orderedSame {
            return false
        }
        let hasSummary = !entry.previewText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
            || !(entry.title ?? "").trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
        return hasSummary
    }

    private static func excludeFromBackup(_ url: URL) {
        var mutableURL = url
        var values = URLResourceValues()
        values.isExcludedFromBackup = true
        try? mutableURL.setResourceValues(values)
    }
}
