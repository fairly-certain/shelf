import SwiftUI
import UIKit
import UniformTypeIdentifiers

/// Wraps Apple's native `UIPasteControl` so sending the system clipboard triggers
/// zero iOS "Allow Paste" permission banners.
struct PasteControlButton: UIViewRepresentable {
    var colorScheme: ColorScheme
    var pairingGenerationProvider: () -> UInt64
    var onPasteText: (String, UInt64) -> Void
    var onPasteImage: (Data, UInt64) -> Void
    var onError: (String) -> Void = { _ in }

    func makeCoordinator() -> Coordinator {
        Coordinator(
            pairingGenerationProvider: pairingGenerationProvider,
            onPasteText: onPasteText,
            onPasteImage: onPasteImage,
            onError: onError
        )
    }

    func makeUIView(context: Context) -> UIView {
        let container = PasteTargetView()
        container.backgroundColor = .clear
        container.maximumContentSizeCategory = .accessibilityMedium
        container.pasteConfiguration = UIPasteConfiguration(acceptableTypeIdentifiers: [
            UTType.plainText.identifier,
            UTType.url.identifier,
            UTType.image.identifier,
        ])
        container.pairingGenerationProvider = {
            context.coordinator.pairingGenerationProvider()
        }
        container.onPasteText = { text, gen in
            context.coordinator.onPasteText(text, gen)
        }
        container.onPasteImage = { data, gen in
            context.coordinator.onPasteImage(data, gen)
        }
        container.onError = { message in
            context.coordinator.onError(message)
        }

        let config = UIPasteControl.Configuration()
        config.displayMode = .iconAndLabel
        config.cornerStyle = .capsule
        let palette = ShelfPalette.tokens(for: colorScheme)
        config.baseBackgroundColor = Self.uiColor(argb: palette.primaryContainer)
        config.baseForegroundColor = Self.uiColor(argb: palette.onPrimaryContainer)

        let control = UIPasteControl(configuration: config)
        control.target = container
        control.translatesAutoresizingMaskIntoConstraints = false
        control.accessibilityLabel = "Paste"
        control.accessibilityHint = "Sends the current clipboard text, link, or image to your Shelf inbox."
        container.control = control
        container.addSubview(control)

        NSLayoutConstraint.activate([
            control.leadingAnchor.constraint(equalTo: container.leadingAnchor),
            control.trailingAnchor.constraint(equalTo: container.trailingAnchor),
            control.topAnchor.constraint(equalTo: container.topAnchor),
            control.bottomAnchor.constraint(equalTo: container.bottomAnchor),
            container.heightAnchor.constraint(greaterThanOrEqualToConstant: 44),
        ])

        return container
    }

    func updateUIView(_ uiView: UIView, context: Context) {
        context.coordinator.pairingGenerationProvider = pairingGenerationProvider
        context.coordinator.onPasteText = onPasteText
        context.coordinator.onPasteImage = onPasteImage
        context.coordinator.onError = onError
    }

    func sizeThatFits(_ proposal: ProposedViewSize, uiView: UIView, context: Context) -> CGSize? {
        guard let targetView = uiView as? PasteTargetView, let control = targetView.control else {
            return nil
        }
        return CGSize(
            width: proposal.width ?? UIView.noIntrinsicMetric,
            height: max(44, control.intrinsicContentSize.height)
        )
    }

    private static func uiColor(argb: UInt32) -> UIColor {
        let a = CGFloat((argb >> 24) & 0xFF) / 255.0
        let r = CGFloat((argb >> 16) & 0xFF) / 255.0
        let g = CGFloat((argb >> 8) & 0xFF) / 255.0
        let b = CGFloat(argb & 0xFF) / 255.0
        return UIColor(red: r, green: g, blue: b, alpha: a)
    }

    final class Coordinator {
        var pairingGenerationProvider: () -> UInt64
        var onPasteText: (String, UInt64) -> Void
        var onPasteImage: (Data, UInt64) -> Void
        var onError: (String) -> Void

        init(
            pairingGenerationProvider: @escaping () -> UInt64,
            onPasteText: @escaping (String, UInt64) -> Void,
            onPasteImage: @escaping (Data, UInt64) -> Void,
            onError: @escaping (String) -> Void
        ) {
            self.pairingGenerationProvider = pairingGenerationProvider
            self.onPasteText = onPasteText
            self.onPasteImage = onPasteImage
            self.onError = onError
        }
    }
}

private enum PasteCandidate {
    case image(NSItemProvider)
    case url(NSItemProvider)
    case plainText(NSItemProvider)
}

private final class PasteTargetView: UIView {
    var control: UIPasteControl?
    var pairingGenerationProvider: (() -> UInt64)?
    var onPasteText: ((String, UInt64) -> Void)?
    var onPasteImage: ((Data, UInt64) -> Void)?
    var onError: ((String) -> Void)?

    override func canPaste(_ itemProviders: [NSItemProvider]) -> Bool {
        itemProviders.contains { provider in
            provider.hasItemConformingToTypeIdentifier(UTType.image.identifier) ||
            provider.hasItemConformingToTypeIdentifier(UTType.url.identifier) ||
            provider.hasItemConformingToTypeIdentifier(UTType.plainText.identifier)
        }
    }

    override func paste(itemProviders: [NSItemProvider]) {
        // Capture pairing generation synchronously at tap time so a delayed provider load
        // can never upload clipboard content to a newer host after re-pairing.
        let capturedGen = pairingGenerationProvider?() ?? 0
        var candidates: [PasteCandidate] = []
        for provider in itemProviders {
            if provider.hasItemConformingToTypeIdentifier(UTType.image.identifier) {
                candidates.append(.image(provider))
            } else if provider.hasItemConformingToTypeIdentifier(UTType.url.identifier) {
                candidates.append(.url(provider))
            } else if provider.hasItemConformingToTypeIdentifier(UTType.plainText.identifier) {
                candidates.append(.plainText(provider))
            }
        }
        guard !candidates.isEmpty else {
            DispatchQueue.main.async { [weak self] in
                self?.onError?("Clipboard doesn't contain supported text, links, or images.")
            }
            return
        }
        loadNextCandidate(from: candidates, index: 0, capturedGen: capturedGen, lastError: nil)
    }

    private func loadNextCandidate(
        from candidates: [PasteCandidate],
        index: Int,
        capturedGen: UInt64,
        lastError: String?
    ) {
        guard index < candidates.count else {
            let message = lastError ?? "Couldn't read clipboard item."
            DispatchQueue.main.async { [weak self] in
                self?.onError?(message)
            }
            return
        }

        switch candidates[index] {
        case let .image(provider):
            provider.loadDataRepresentation(forTypeIdentifier: UTType.image.identifier) { [weak self] data, error in
                if let data, !data.isEmpty {
                    DispatchQueue.main.async {
                        self?.onPasteImage?(data, capturedGen)
                    }
                    return
                }
                let errText = error?.localizedDescription ?? "Couldn't read image from clipboard."
                self?.loadNextCandidate(from: candidates, index: index + 1, capturedGen: capturedGen, lastError: errText)
            }
        case let .url(provider):
            _ = provider.loadObject(ofClass: URL.self) { [weak self] url, error in
                if let url {
                    DispatchQueue.main.async {
                        self?.onPasteText?(url.absoluteString, capturedGen)
                    }
                    return
                }
                let errText = error?.localizedDescription ?? "Couldn't read link from clipboard."
                self?.loadNextCandidate(from: candidates, index: index + 1, capturedGen: capturedGen, lastError: errText)
            }
        case let .plainText(provider):
            _ = provider.loadObject(ofClass: String.self) { [weak self] text, error in
                if let text, !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                    DispatchQueue.main.async {
                        self?.onPasteText?(text, capturedGen)
                    }
                    return
                }
                let errText = error?.localizedDescription ?? "Couldn't read text from clipboard."
                self?.loadNextCandidate(from: candidates, index: index + 1, capturedGen: capturedGen, lastError: errText)
            }
        }
    }
}
