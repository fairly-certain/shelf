import Foundation

/// Strictly isolated routing for `shelf://action/*` quick-action URLs used by Controls,
/// Shortcuts, and the Action Button. Pairing links (`shelf://inbox?...`) are never parsed here.
public enum ShelfActionRoute: String, Codable, Equatable, Sendable {
    case snap
    case paste

    public var url: URL {
        URL(string: "shelf://action/\(rawValue)")!
    }

    public static func parse(_ url: URL) -> ShelfActionRoute? {
        guard url.scheme?.lowercased() == "shelf",
              url.host?.lowercased() == "action",
              url.user == nil,
              url.password == nil
        else {
            return nil
        }
        let segments = url.pathComponents.filter { $0 != "/" && !$0.isEmpty }
        guard segments.count == 1 else { return nil }
        return ShelfActionRoute(rawValue: segments[0].lowercased())
    }
}

public extension Notification.Name {
    static let shelfPendingActionDidEnqueue = Notification.Name("dev.fairlycertain.shelf.pending-action-did-enqueue")
}

/// Persists a single pending quick action across `AppIntent` execution and app foregrounding.
public enum ShelfActionQueue {
    public static func enqueue(_ action: ShelfActionRoute, defaults: UserDefaults = ShelfAppGroup.sharedDefaults()) {
        defaults.set(action.rawValue, forKey: ShelfAppGroup.pendingActionDefaultsKey)
    }

    public static func consume(defaults: UserDefaults = ShelfAppGroup.sharedDefaults()) -> ShelfActionRoute? {
        guard let raw = defaults.string(forKey: ShelfAppGroup.pendingActionDefaultsKey) else {
            return nil
        }
        defaults.removeObject(forKey: ShelfAppGroup.pendingActionDefaultsKey)
        return ShelfActionRoute(rawValue: raw.lowercased())
    }
}
