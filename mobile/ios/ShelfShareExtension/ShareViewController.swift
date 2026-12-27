import Foundation
import ImageIO
import Observation
import SwiftUI
import UIKit
import UniformTypeIdentifiers

private enum SharedPayload: Sendable {
    case text(String, title: String?)
    case url(URL, title: String?)
    case image(data: Data, filename: String, width: Int, height: Int, previewData: Data?)

    var byteSize: Int {
        switch self {
        case let .text(text, _): return text.utf8.count
        case let .url(url, _): return url.absoluteString.utf8.count
        case let .image(data, _, _, _, _): return data.count
        }
    }

    var kindLabel: String {
        switch self {
        case .text: return "Text"
        case .url: return "Link"
        case .image: return "Image"
        }
    }

    var systemImage: String {
        switch self {
        case .text: return "doc.text"
        case .url: return "link"
        case .image: return "photo"
        }
    }
}

@MainActor
@Observable
private final class ShareExtensionViewModel {
    private let client = ExtensionInboxClient()
    private let configStore = ShelfConfigStore()
    private let tokenStore = KeychainStore()
    private let idempotencyKey = UUID().uuidString

    var config: ShelfConfig?
    var token: String?
    var keychainError: String?
    var loadingItem = true
    var payload: SharedPayload?
    var loadError: String?

    var busy = false
    var progressMessage: String?
    var statusMessage: String?
    var errorMessage: String?
    var noListenerHost: String?
    var uploadedItemId: String?

    var isPaired: Bool {
        config != nil && token != nil
    }

    var hostLabel: String {
        guard let baseUrl = config?.baseUrl else { return "your computer" }
        return ExtensionInboxClient.friendlyHostName(baseUrl: baseUrl)
    }

    var handoffTarget: String {
        let raw = config?.handoffTargetDevice.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        return raw.isEmpty ? "MacBook" : raw
    }

    var canHandoff: Bool {
        config?.hasCapability("handoff:offer") == true
    }

    var canAskAgent: Bool {
        config?.hasCapability("trigger") == true
    }

    var onFinish: (() -> Void)?
    var onCancel: (() -> Void)?

    init() {
        config = configStore.load()
        do {
            token = try tokenStore.loadToken()
        } catch {
            token = nil
            keychainError = "Couldn't read pairing credentials. Open Shelf to pair again."
        }
    }

    func loadInputItems(_ inputItems: [Any]?) async {
        loadingItem = true
        loadError = nil
        defer { loadingItem = false }

        guard let items = inputItems as? [NSExtensionItem] else {
            loadError = "Nothing supported was shared."
            return
        }

        let providers = items.flatMap { $0.attachments ?? [] }
        let titleHint = items.compactMap { $0.attributedTitle?.string ?? $0.attributedContentText?.string }.first

        // Prefer image -> web URL -> plain text.
        if let imageProvider = providers.first(where: { $0.hasItemConformingToTypeIdentifier(UTType.image.identifier) }) {
            do {
                let transcoded = try await Self.loadAndTranscodeImage(from: imageProvider)
                payload = .image(
                    data: transcoded.image.data,
                    filename: transcoded.image.filename,
                    width: transcoded.image.width,
                    height: transcoded.image.height,
                    previewData: transcoded.previewData
                )
            } catch {
                loadError = error.localizedDescription
            }
            return
        }

        if let urlProvider = providers.first(where: { $0.hasItemConformingToTypeIdentifier(UTType.url.identifier) }) {
            do {
                if let url = try await Self.loadURL(from: urlProvider) {
                    let cleanTitle = ExtensionInboxClient.sanitizeTitle(titleHint)
                    payload = .url(url, title: cleanTitle == url.absoluteString ? nil : cleanTitle)
                    return
                }
            } catch {
                loadError = error.localizedDescription
                return
            }
        }

        if let textProvider = providers.first(where: { $0.hasItemConformingToTypeIdentifier(UTType.plainText.identifier) }) {
            do {
                if let text = try await Self.loadText(from: textProvider),
                   !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
                {
                    guard text.utf8.count <= Self.maxTextBytes else {
                        loadError = "That text is too large to share (limit is 1 MB)."
                        return
                    }
                    payload = .text(text, title: nil)
                    return
                }
            } catch {
                loadError = error.localizedDescription
                return
            }
        }

        loadError = "Shelf supports sharing text, links, and images."
    }

    func sendToShelf() async {
        guard !busy, let config, let token, let payload else { return }
        busy = true
        statusMessage = nil
        errorMessage = nil
        noListenerHost = nil
        if case .image = payload {
            progressMessage = "Uploading image to \(hostLabel)…"
        } else {
            progressMessage = "Sending to \(hostLabel)…"
        }
        defer {
            busy = false
            progressMessage = nil
        }

        do {
            let itemId = try await uploadInlineIfNeeded(config: config, token: token, payload: payload)
            uploadedItemId = itemId
            progressMessage = nil
            statusMessage = "Sent to \(hostLabel)"
            try? await Task.sleep(for: .milliseconds(250))
            onFinish?()
        } catch {
            errorMessage = ExtensionInboxClient.friendlyErrorMessage(error, hostLabel: hostLabel)
        }
    }

    func handoffToDevice() async {
        guard !busy, let config, let token, let payload else { return }
        busy = true
        statusMessage = nil
        errorMessage = nil
        noListenerHost = nil
        progressMessage = "Handing to \(handoffTarget)…"
        defer {
            busy = false
            progressMessage = nil
        }

        do {
            let itemId = try await uploadInlineIfNeeded(config: config, token: token, payload: payload)
            uploadedItemId = itemId
            _ = try await client.postHandoff(
                config: config,
                token: token,
                itemId: itemId,
                toDevice: handoffTarget,
                ttlSecs: 300
            )
            progressMessage = nil
            statusMessage = "Handed to \(handoffTarget)"
            try? await Task.sleep(for: .milliseconds(300))
            onFinish?()
        } catch {
            errorMessage = ExtensionInboxClient.friendlyErrorMessage(error, hostLabel: hostLabel)
        }
    }

    func askAgent() async {
        guard !busy, let config, let token, let payload else { return }
        busy = true
        statusMessage = nil
        errorMessage = nil
        noListenerHost = nil
        progressMessage = "Sending to agent on \(hostLabel)…"
        defer {
            busy = false
            progressMessage = nil
        }

        do {
            let itemId = try await uploadInlineIfNeeded(config: config, token: token, payload: payload)
            uploadedItemId = itemId
            let trigger = try await client.postTrigger(
                config: config,
                token: token,
                action: "ask_agent",
                itemId: itemId,
                detail: nil,
                requireListener: true
            )
            if trigger.recorded {
                progressMessage = nil
                statusMessage = ExtensionInboxClient.formatTriggerSentMessage(
                    listeners: trigger.activeListeners,
                    count: trigger.activeListenerCount
                )
                try? await Task.sleep(for: .milliseconds(450))
                onFinish?()
            } else {
                noListenerHost = hostLabel
            }
        } catch {
            errorMessage = ExtensionInboxClient.friendlyErrorMessage(error, hostLabel: hostLabel)
        }
    }

    func saveTriggerAnyway() async {
        guard !busy, let config, let token, let itemId = uploadedItemId else { return }
        busy = true
        statusMessage = nil
        errorMessage = nil
        noListenerHost = nil
        progressMessage = "Saving trigger…"
        defer {
            busy = false
            progressMessage = nil
        }

        do {
            _ = try await client.postTrigger(
                config: config,
                token: token,
                action: "ask_agent",
                itemId: itemId,
                detail: nil,
                requireListener: false
            )
            statusMessage = "Trigger saved."
            try? await Task.sleep(for: .milliseconds(300))
            onFinish?()
        } catch {
            errorMessage = ExtensionInboxClient.friendlyErrorMessage(error, hostLabel: hostLabel)
        }
    }

    private func uploadInlineIfNeeded(
        config: ShelfConfig,
        token: String,
        payload: SharedPayload
    ) async throws -> String {
        if let existing = uploadedItemId {
            return existing
        }
        let result: ExtensionPostClipResult
        switch payload {
        case let .text(text, title):
            result = try await client.postTextClip(
                config: config,
                token: token,
                text: text,
                title: title,
                url: nil,
                idempotencyKey: idempotencyKey
            )
        case let .url(url, title):
            result = try await client.postTextClip(
                config: config,
                token: token,
                text: url.absoluteString,
                title: title,
                url: url.absoluteString,
                idempotencyKey: idempotencyKey
            )
        case let .image(data, filename, _, _, _):
            result = try await client.postImageClip(
                config: config,
                token: token,
                jpegData: data,
                filename: filename,
                title: nil,
                idempotencyKey: idempotencyKey
            )
        }
        guard let itemId = result.itemId, !itemId.isEmpty else {
            throw ExtensionClientError.parse("Server didn't return a clip ID.")
        }
        return itemId
    }

    // MARK: - Bounded Provider Loading

    private nonisolated static let maxInputImageBytes: Int64 = 64 * 1024 * 1024
    private nonisolated static let maxTextBytes = 1_048_576
    private nonisolated static let maxPreviewDimension = 480

    private struct TranscodedShareImage: Sendable {
        let image: TranscodedImage
        let previewData: Data?
    }

    /// Streams and downsamples directly from the temporary file provided by `loadFileRepresentation`
    /// before the callback returns, avoiding full raw-image allocations inside the Share Extension ceiling.
    private static func loadAndTranscodeImage(from provider: NSItemProvider) async throws -> TranscodedShareImage {
        try await withCheckedThrowingContinuation { continuation in
            provider.loadFileRepresentation(forTypeIdentifier: UTType.image.identifier) { url, error in
                if let error {
                    continuation.resume(throwing: error)
                    return
                }
                guard let url else {
                    continuation.resume(throwing: ExtensionClientError.invalidInput("Couldn't read that image."))
                    return
                }
                do {
                    let values = try url.resourceValues(forKeys: [.fileSizeKey])
                    let resolvedSize: Int64?
                    if let fileSize = values.fileSize {
                        resolvedSize = Int64(fileSize)
                    } else if let attrs = try? FileManager.default.attributesOfItem(atPath: url.path),
                              let attrSize = attrs[.size] as? NSNumber {
                        resolvedSize = attrSize.int64Value
                    } else {
                        resolvedSize = nil
                    }
                    guard let byteCount = resolvedSize, byteCount > 0 else {
                        throw ExtensionClientError.invalidInput("Couldn't verify that image's file size.")
                    }
                    guard byteCount <= maxInputImageBytes else {
                        throw ImageTranscoderError.inputTooLarge(actual: byteCount, limit: maxInputImageBytes)
                    }
                    let result: TranscodedShareImage = try autoreleasepool {
                        let jpeg = try ImageTranscoder.transcodeFileToJPEG(
                            at: url,
                            filenameBase: "shared-image",
                            maxDimension: 2048,
                            maxBytes: 12 * 1024 * 1024
                        )
                        let preview = ImageTranscoder.thumbnailPreviewFromFile(
                            at: url,
                            maxDimension: maxPreviewDimension
                        )?.jpegData(compressionQuality: 0.72)
                        return TranscodedShareImage(image: jpeg, previewData: preview)
                    }
                    continuation.resume(returning: result)
                } catch {
                    continuation.resume(throwing: error)
                }
            }
        }
    }

    private static func loadURL(from provider: NSItemProvider) async throws -> URL? {
        try await withCheckedThrowingContinuation { continuation in
            _ = provider.loadObject(ofClass: URL.self) { url, error in
                if let error {
                    continuation.resume(throwing: error)
                } else {
                    continuation.resume(returning: url)
                }
            }
        }
    }

    private static func loadText(from provider: NSItemProvider) async throws -> String? {
        try await withCheckedThrowingContinuation { continuation in
            _ = provider.loadObject(ofClass: String.self) { text, error in
                if let error {
                    continuation.resume(throwing: error)
                } else {
                    continuation.resume(returning: text)
                }
            }
        }
    }
}

private struct ShareSheetView: View {
    @Bindable var viewModel: ShareExtensionViewModel

    var body: some View {
        NavigationStack {
            VStack(alignment: .leading, spacing: 16) {
                if !viewModel.isPaired {
                    unpairedState
                } else if viewModel.loadingItem {
                    HStack(spacing: 10) {
                        ProgressView()
                            .tint(ShelfPalette.primary)
                        Text("Preparing item…")
                            .font(.body)
                            .foregroundStyle(ShelfPalette.onSurfaceVariant)
                    }
                    .frame(maxWidth: .infinity, alignment: .center)
                    .padding(.vertical, 32)
                } else if let loadError = viewModel.loadError {
                    Text(loadError)
                        .font(.body)
                        .foregroundStyle(ShelfPalette.onSurfaceVariant)
                        .frame(maxWidth: .infinity, alignment: .leading)
                } else if let payload = viewModel.payload {
                    previewCard(for: payload)

                    if let progress = viewModel.progressMessage {
                        HStack(spacing: 8) {
                            ProgressView()
                                .tint(ShelfPalette.primary)
                            Text(progress)
                                .font(.subheadline)
                                .foregroundStyle(ShelfPalette.onSurfaceVariant)
                        }
                    } else if let status = viewModel.statusMessage {
                        Label(status, systemImage: "checkmark.circle.fill")
                            .font(.subheadline)
                            .foregroundStyle(ShelfPalette.primary)
                    }

                    if let noListenerHost = viewModel.noListenerHost {
                        VStack(alignment: .leading, spacing: 10) {
                            Text("No agent is listening on \(noListenerHost).")
                                .font(.subheadline)
                                .foregroundStyle(ShelfPalette.onSurface)
                            Button("Save trigger anyway") {
                                Task { await viewModel.saveTriggerAnyway() }
                            }
                            .buttonStyle(.bordered)
                            .disabled(viewModel.busy)
                        }
                        .padding(12)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .shelfCardChrome(cornerRadius: 10, backgroundColor: ShelfPalette.surfaceLow)
                    }

                    if let error = viewModel.errorMessage {
                        Text(error)
                            .font(.footnote)
                            .foregroundStyle(ShelfPalette.error)
                    }

                    actionButtons
                }

                Spacer(minLength: 0)
            }
            .padding(16)
            .background(ShelfPalette.background.ignoresSafeArea())
            .navigationTitle("Shelf")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Cancel") {
                        viewModel.onCancel?()
                    }
                    .disabled(viewModel.busy)
                }
            }
        }
        .tint(ShelfPalette.primary)
    }

    private var unpairedState: some View {
        VStack(alignment: .leading, spacing: 12) {
            Text(viewModel.keychainError ?? "Open Shelf to pair this device first.")
                .font(.body)
                .foregroundStyle(ShelfPalette.onSurface)
            Button("Close") {
                viewModel.onCancel?()
            }
            .buttonStyle(.borderedProminent)
            .frame(maxWidth: .infinity, minHeight: 44)
        }
        .padding(16)
        .shelfCardChrome(cornerRadius: 12, backgroundColor: ShelfPalette.surfaceContainer)
    }

    private func previewCard(for payload: SharedPayload) -> some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack {
                Label(payload.kindLabel, systemImage: payload.systemImage)
                    .font(.subheadline.weight(.medium))
                    .foregroundStyle(ShelfPalette.onSurfaceVariant)
                Spacer()
                Text(ExtensionInboxClient.formatByteSize(payload.byteSize))
                    .font(.caption)
                    .foregroundStyle(ShelfPalette.onSurfaceVariant)
            }

            switch payload {
            case let .text(text, _):
                Text(text)
                    .font(.body)
                    .foregroundStyle(ShelfPalette.onSurface)
                    .lineLimit(5)
            case let .url(url, title):
                if let title, !title.isEmpty {
                    Text(title)
                        .font(.body.weight(.medium))
                        .foregroundStyle(ShelfPalette.onSurface)
                        .lineLimit(2)
                }
                Text(url.absoluteString)
                    .font(.footnote)
                    .foregroundStyle(ShelfPalette.primary)
                    .lineLimit(3)
            case let .image(_, _, width, height, previewData):
                HStack(spacing: 12) {
                    if let previewData, let uiImage = UIImage(data: previewData) {
                        Image(uiImage: uiImage)
                            .resizable()
                            .scaledToFill()
                            .frame(width: 68, height: 68)
                            .clipShape(RoundedRectangle(cornerRadius: 8, style: .continuous))
                    }
                    Text("\(width) × \(height) JPEG")
                        .font(.subheadline)
                        .foregroundStyle(ShelfPalette.onSurface)
                }
            }
        }
        .padding(14)
        .frame(maxWidth: .infinity, alignment: .leading)
        .shelfCardChrome(cornerRadius: 12, backgroundColor: ShelfPalette.surfaceContainer)
    }

    private var actionButtons: some View {
        VStack(spacing: 10) {
            Button {
                Task { await viewModel.sendToShelf() }
            } label: {
                HStack {
                    if viewModel.busy {
                        ProgressView()
                            .tint(ShelfPalette.onPrimary)
                    }
                    Text("Send to Shelf")
                        .font(.body.weight(.semibold))
                }
                .frame(maxWidth: .infinity, minHeight: 46)
            }
            .buttonStyle(.borderedProminent)
            .disabled(viewModel.busy)

            if viewModel.canHandoff || viewModel.canAskAgent {
                HStack(spacing: 10) {
                    if viewModel.canHandoff {
                        Button {
                            Task { await viewModel.handoffToDevice() }
                        } label: {
                            Text("Hand to \(viewModel.handoffTarget)")
                                .font(.subheadline.weight(.medium))
                                .frame(maxWidth: .infinity, minHeight: 42)
                        }
                        .buttonStyle(.bordered)
                        .disabled(viewModel.busy)
                    }

                    if viewModel.canAskAgent {
                        Button {
                            Task { await viewModel.askAgent() }
                        } label: {
                            Text("Ask agent")
                                .font(.subheadline.weight(.medium))
                                .frame(maxWidth: .infinity, minHeight: 42)
                        }
                        .buttonStyle(.bordered)
                        .disabled(viewModel.busy)
                    }
                }
            }
        }
    }
}

final class ShareViewController: UIViewController {
    private let viewModel = ShareExtensionViewModel()
    private var hostingController: UIHostingController<ShareSheetView>?

    override func viewDidLoad() {
        super.viewDidLoad()

        viewModel.onFinish = { [weak self] in
            self?.extensionContext?.completeRequest(returningItems: nil, completionHandler: nil)
        }
        viewModel.onCancel = { [weak self] in
            let cancelError = NSError(domain: NSCocoaErrorDomain, code: NSUserCancelledError)
            self?.extensionContext?.cancelRequest(withError: cancelError)
        }

        let hosting = UIHostingController(rootView: ShareSheetView(viewModel: viewModel))
        addChild(hosting)
        hosting.view.translatesAutoresizingMaskIntoConstraints = false
        view.addSubview(hosting.view)
        NSLayoutConstraint.activate([
            hosting.view.leadingAnchor.constraint(equalTo: view.leadingAnchor),
            hosting.view.trailingAnchor.constraint(equalTo: view.trailingAnchor),
            hosting.view.topAnchor.constraint(equalTo: view.topAnchor),
            hosting.view.bottomAnchor.constraint(equalTo: view.bottomAnchor),
        ])
        hosting.didMove(toParent: self)
        hostingController = hosting

        let items = extensionContext?.inputItems
        Task { @MainActor [weak self] in
            await self?.viewModel.loadInputItems(items)
        }
    }
}
