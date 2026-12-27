import AppIntents
import Foundation

public struct OpenShelfSnapIntent: AppIntent {
    public static let title: LocalizedStringResource = "Snap to Shelf"
    public static let description = IntentDescription("Opens Shelf directly to the Snap camera.")
    public static let openAppWhenRun: Bool = true

    public init() {}

    @MainActor
    public func perform() async throws -> some IntentResult {
        ShelfActionQueue.enqueue(.snap)
        NotificationCenter.default.post(name: .shelfPendingActionDidEnqueue, object: nil)
        return .result()
    }
}

public struct OpenShelfPasteIntent: AppIntent {
    public static let title: LocalizedStringResource = "Send to Shelf"
    public static let description = IntentDescription("Opens Shelf focused on Paste to send your clipboard.")
    public static let openAppWhenRun: Bool = true

    public init() {}

    @MainActor
    public func perform() async throws -> some IntentResult {
        ShelfActionQueue.enqueue(.paste)
        NotificationCenter.default.post(name: .shelfPendingActionDidEnqueue, object: nil)
        return .result()
    }
}

public struct AskAgentLatestClipIntent: AppIntent {
    public static let title: LocalizedStringResource = "Ask Agent About Latest Clip"
    public static let description = IntentDescription("Sends an ask_agent trigger for the latest clip in your Shelf inbox.")
    public static let openAppWhenRun: Bool = false

    public init() {}

    public func perform() async throws -> some IntentResult & ProvidesDialog {
        let configStore = ShelfConfigStore()
        let tokenStore = KeychainStore()

        guard let config = configStore.load() else {
            return .result(dialog: "Pair Shelf first.")
        }

        let token: String?
        do {
            token = try tokenStore.loadToken()
        } catch {
            return .result(dialog: "Couldn't access Keychain. Open Shelf to pair again.")
        }

        guard let token else {
            return .result(dialog: "Pair Shelf first.")
        }

        guard config.hasCapability("trigger") else {
            return .result(dialog: "This pairing doesn't have permission to ask an agent.")
        }

        let client = ExtensionInboxClient()
        let host = ExtensionInboxClient.friendlyHostName(baseUrl: config.baseUrl)

        do {
            guard let latest = try await client.fetchLatestClip(config: config, token: token) else {
                return .result(dialog: "Your Shelf inbox is empty.")
            }

            let trigger = try await client.postTrigger(
                config: config,
                token: token,
                action: "ask_agent",
                itemId: latest.id,
                detail: nil,
                requireListener: true
            )

            if trigger.recorded {
                let message = ExtensionInboxClient.formatTriggerSentMessage(
                    listeners: trigger.activeListeners,
                    count: trigger.activeListenerCount
                )
                let sentence = message.hasSuffix(".") ? message : "\(message)."
                return .result(dialog: IntentDialog(stringLiteral: sentence))
            }

            return .result(dialog: IntentDialog(stringLiteral: "No agent is listening on \(host)."))
        } catch {
            let message = ExtensionInboxClient.friendlyErrorMessage(error, hostLabel: host)
            return .result(dialog: IntentDialog(stringLiteral: message))
        }
    }
}

public struct ShelfShortcuts: AppShortcutsProvider {
    public static var appShortcuts: [AppShortcut] {
        AppShortcut(
            intent: AskAgentLatestClipIntent(),
            phrases: [
                "Ask agent about my latest clip in \(.applicationName)",
                "Ask agent in \(.applicationName)",
            ],
            shortTitle: "Ask Agent",
            systemImageName: "terminal"
        )
        AppShortcut(
            intent: OpenShelfSnapIntent(),
            phrases: [
                "Snap to \(.applicationName)",
                "Open \(.applicationName) camera",
            ],
            shortTitle: "Snap to Shelf",
            systemImageName: "camera"
        )
        AppShortcut(
            intent: OpenShelfPasteIntent(),
            phrases: [
                "Send clipboard to \(.applicationName)",
                "Paste to \(.applicationName)",
            ],
            shortTitle: "Send to Shelf",
            systemImageName: "doc.on.clipboard"
        )
    }
}
