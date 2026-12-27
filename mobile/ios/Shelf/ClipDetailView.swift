import ImageIO
import ShelfMobileFFI
import SwiftUI
import UIKit

private enum ClipDetailSheet: Identifiable {
    case fullImage(UIImage)
    case member(HandfulMember)
    case agentListeners(itemId: String, listeners: [TriggerListenerInfo])

    var id: String {
        switch self {
        case .fullImage: return "fullImage"
        case let .member(member): return "member-\(member.itemId)"
        case let .agentListeners(itemId, _): return "agentListeners-\(itemId)"
        }
    }
}

struct ClipDetailView: View {
    let item: InboxItem
    let viewModel: ShelfViewModel
    let showsCloseButton: Bool

    @Environment(\.dismiss) private var dismiss
    @Environment(\.dynamicTypeSize) private var dynamicTypeSize
    @State private var fullItem: InboxItem?
    @State private var loadedForItemId: String?
    @State private var imageData: Data?
    @State private var previewImage: UIImage?
    @State private var wrapCode = true
    @State private var initializedWrapPreference = false
    @State private var activeDetailSheet: ClipDetailSheet?

    private var activeItem: InboxItem {
        if loadedForItemId == item.id, let fullItem, fullItem.id == item.id {
            return fullItem
        }
        return item
    }

    private var actionPlan: ClipActionPlan {
        clipActions(item: activeItem, capabilities: viewModel.config?.capabilities ?? [])
    }

    private var provenance: FormattedProvenance {
        formatProvenance(
            item: activeItem,
            multiDevice: viewModel.multiDevice,
            thisPhoneName: viewModel.config?.deviceName
        )
    }

    private var parsedColour: ParsedColour? {
        guard activeItem.kind.lowercased() == "colour" || activeItem.kind.lowercased() == "color" else {
            return nil
        }
        return parseColourClip(raw: activeItem.text ?? activeItem.previewText)
    }

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 18) {
                if let title = sanitizeTitle(raw: activeItem.title), !title.isEmpty {
                    Text(title)
                        .font(.title3.weight(.semibold))
                        .foregroundStyle(ShelfPalette.onSurface)
                }

                contentSection

                primaryActionButtons

                if !actionPlan.rows.isEmpty {
                    secondaryActionRows
                }

                metadataFooter
            }
            .padding(16)
            .frame(maxWidth: .infinity, alignment: .leading)
        }
        .background(ShelfPalette.background)
        .shelfToast(viewModel: viewModel, isEnabled: showsCloseButton)
        .navigationTitle(kindNotificationLabel(kind: activeItem.kind))
        .navigationBarTitleDisplayMode(.inline)
        .onAppear {
            if !initializedWrapPreference {
                initializedWrapPreference = true
                wrapCode = !dynamicTypeSize.isAccessibilitySize
            }
        }
        .toolbar {
            if showsCloseButton {
                ToolbarItem(placement: .topBarTrailing) {
                    Button("Done") { dismiss() }
                        .frame(minHeight: 44)
                }
            }
        }
        .task(id: item.id) {
            let targetId = item.id
            fullItem = nil
            imageData = nil
            previewImage = nil
            activeDetailSheet = nil
            loadedForItemId = targetId

            if item.kind.caseInsensitiveCompare("image") == .orderedSame {
                let raw = await viewModel.loadRawImage(itemId: targetId)
                guard !Task.isCancelled, loadedForItemId == targetId else { return }
                let resolvedData: Data?
                if let raw {
                    resolvedData = raw
                } else {
                    resolvedData = await viewModel.loadThumbnail(itemId: targetId)
                }
                guard !Task.isCancelled, loadedForItemId == targetId else { return }
                imageData = resolvedData
                if let resolvedData {
                    let decoded = await Self.decodePreview(from: resolvedData)
                    guard !Task.isCancelled, loadedForItemId == targetId else { return }
                    previewImage = decoded
                }
            } else if (isHandfulItem(item: item) && item.handfulMembers.isEmpty)
                || item.truncated
                || item.text == nil
            {
                let fetched = await viewModel.fetchFullItem(id: targetId)
                guard !Task.isCancelled,
                      loadedForItemId == targetId,
                      (fetched == nil || fetched?.id == targetId)
                else { return }
                fullItem = fetched
            }
        }
        .sheet(item: $activeDetailSheet) { sheet in
            switch sheet {
            case let .fullImage(uiImage):
                ZoomableImageSheet(image: uiImage)
            case let .member(member):
                NavigationStack {
                    MemberDetailSheet(member: member, viewModel: viewModel)
                }
            case let .agentListeners(itemId, listeners):
                AgentListenersSheet(
                    viewModel: viewModel,
                    pendingItemId: itemId,
                    actionScopedListeners: listeners
                )
            }
        }
    }

    @ViewBuilder
    private var contentSection: some View {
        if isHandfulItem(item: activeItem) {
            handfulSection
        } else if let colour = parsedColour {
            VStack(alignment: .leading, spacing: 14) {
                ColourSwatchView(parsed: colour, size: 96)
                Text(colour.hexLabel)
                    .font(.system(.title3, design: .monospaced).weight(.semibold))
                    .foregroundStyle(ShelfPalette.onSurface)
                    .textSelection(.enabled)
                Text(colour.rgbLabel)
                    .font(.system(.body, design: .monospaced))
                    .foregroundStyle(ShelfPalette.onSurfaceVariant)
                    .textSelection(.enabled)
            }
            .padding(16)
            .frame(maxWidth: .infinity, alignment: .leading)
            .shelfCardChrome(cornerRadius: 12)
        } else if activeItem.kind.caseInsensitiveCompare("image") == .orderedSame {
            if let previewImage {
                Button {
                    activeDetailSheet = .fullImage(previewImage)
                } label: {
                    Image(uiImage: previewImage)
                        .resizable()
                        .aspectRatio(contentMode: .fit)
                        .frame(maxWidth: .infinity)
                        .clipShape(RoundedRectangle(cornerRadius: 12, style: .continuous))
                }
                .buttonStyle(.plain)
                .accessibilityLabel("Inspect full-screen image")
            } else {
                ProgressView()
                    .frame(maxWidth: .infinity, minHeight: 160)
                    .shelfCardChrome(cornerRadius: 12)
            }
        } else if activeItem.kind.caseInsensitiveCompare("code") == .orderedSame {
            VStack(alignment: .leading, spacing: 10) {
                HStack {
                    Spacer()
                    Toggle("Wrap lines", isOn: $wrapCode)
                        .font(.footnote)
                        .foregroundStyle(ShelfPalette.onSurfaceVariant)
                        .fixedSize()
                        .tint(ShelfPalette.primary)
                }

                let codeText = displayTrimmedCode(activeItem.text ?? activeItem.previewText)
                if wrapCode {
                    Text(codeText)
                        .font(.system(.footnote, design: .monospaced))
                        .foregroundStyle(ShelfPalette.onSurface)
                        .textSelection(.enabled)
                        .frame(maxWidth: .infinity, alignment: .leading)
                } else {
                    ScrollView(.horizontal, showsIndicators: true) {
                        Text(codeText)
                            .font(.system(.footnote, design: .monospaced))
                            .foregroundStyle(ShelfPalette.onSurface)
                            .textSelection(.enabled)
                            .fixedSize(horizontal: true, vertical: false)
                    }
                }
            }
            .padding(14)
            .shelfCardChrome(cornerRadius: 12, backgroundColor: ShelfPalette.surfaceLowest)
        } else {
            Text(activeItem.text ?? activeItem.previewText)
                .font(.body)
                .foregroundStyle(ShelfPalette.onSurface)
                .textSelection(.enabled)
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(14)
                .shelfCardChrome(cornerRadius: 12)
        }
    }

    private var handfulSection: some View {
        VStack(alignment: .leading, spacing: 10) {
            Text(formatHandfulSubtitle(item: activeItem) ?? "Bundle")
                .font(.subheadline.weight(.medium))
                .foregroundStyle(ShelfPalette.onSurfaceVariant)

            if activeItem.handfulMembers.isEmpty {
                HStack {
                    ProgressView()
                        .tint(ShelfPalette.primary)
                    Text("Loading bundle members...")
                        .font(.footnote)
                        .foregroundStyle(ShelfPalette.onSurfaceVariant)
                }
                .padding(14)
                .frame(maxWidth: .infinity, alignment: .leading)
                .shelfCardChrome(cornerRadius: 12)
            } else {
                VStack(spacing: 0) {
                    ForEach(Array(activeItem.handfulMembers.enumerated()), id: \.element.itemId) { index, member in
                        if index > 0 {
                            Divider()
                                .overlay(ShelfPalette.outlineVariant)
                        }
                        Button {
                            activeDetailSheet = .member(member)
                        } label: {
                            HStack(spacing: 12) {
                                VStack(alignment: .leading, spacing: 3) {
                                    Text(member.role?.capitalized ?? member.shortId)
                                        .font(.subheadline.weight(.medium))
                                        .foregroundStyle(ShelfPalette.onSurface)
                                    Text(member.status.lowercased() == "ok"
                                         ? (member.item?.previewText ?? "Clip")
                                         : member.status.capitalized)
                                        .font(.footnote)
                                        .foregroundStyle(ShelfPalette.onSurfaceVariant)
                                        .lineLimit(2)
                                }
                                Spacer()
                                Image(systemName: "chevron.right")
                                    .font(.caption)
                                    .foregroundStyle(ShelfPalette.onSurfaceVariant)
                            }
                            .padding(14)
                            .frame(maxWidth: .infinity, minHeight: 44, alignment: .leading)
                            .contentShape(Rectangle())
                        }
                        .buttonStyle(.plain)
                    }
                }
                .shelfCardChrome(cornerRadius: 12)
            }
        }
    }

    @ViewBuilder
    private var primaryActionButtons: some View {
        VStack(spacing: 10) {
            if let primary = actionPlan.primary {
                actionButton(for: primary, isPrimary: true)
            }
            if let secondary = actionPlan.secondary {
                actionButton(for: secondary, isPrimary: false)
            }
        }
    }

    private var secondaryActionRows: some View {
        VStack(spacing: 0) {
            ForEach(Array(actionPlan.rows.enumerated()), id: \.offset) { index, kind in
                if index > 0 {
                    Divider()
                        .overlay(ShelfPalette.outlineVariant)
                }
                actionRow(for: kind)
            }
        }
        .shelfCardChrome(cornerRadius: 12)
    }

    private func actionButton(for kind: ClipActionKind, isPrimary: Bool) -> some View {
        Button {
            perform(action: kind)
        } label: {
            Label(actionTitle(for: kind), systemImage: actionIcon(for: kind))
                .font(.body.weight(.semibold))
                .foregroundStyle(isPrimary ? ShelfPalette.onPrimary : ShelfPalette.onSecondaryContainer)
                .frame(maxWidth: .infinity)
        }
        .buttonStyle(.borderedProminent)
        .controlSize(.large)
        .tint(isPrimary ? ShelfPalette.primary : ShelfPalette.secondaryContainer)
    }

    private func actionRow(for kind: ClipActionKind) -> some View {
        Button {
            perform(action: kind)
        } label: {
            HStack(spacing: 12) {
                Image(systemName: actionIcon(for: kind))
                    .foregroundStyle(ShelfPalette.primary)
                    .frame(width: 22)
                Text(actionTitle(for: kind))
                    .foregroundStyle(ShelfPalette.onSurface)
                Spacer()
            }
            .padding(.horizontal, 14)
            .frame(maxWidth: .infinity, minHeight: 48)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
    }

    private func actionTitle(for kind: ClipActionKind) -> String {
        switch kind {
        case .copyText: return "Copy text"
        case .copyLink: return "Copy link"
        case .copyImage: return "Copy image"
        case .copyHex: return "Copy hex"
        case .copyRgb: return "Copy RGB"
        case .copyList: return "Copy list"
        case .openLink: return "Open link"
        case .shareText: return "Share"
        case .shareImage: return "Share image"
        case .handoff: return "Hand to \(viewModel.config?.handoffTargetDevice ?? "MacBook")"
        case .askAgent: return "Ask agent"
        }
    }

    private func actionIcon(for kind: ClipActionKind) -> String {
        switch kind {
        case .copyText, .copyLink, .copyHex, .copyRgb, .copyList: return "doc.on.doc"
        case .copyImage: return "photo.on.rectangle"
        case .openLink: return "safari"
        case .shareText, .shareImage: return "square.and.arrow.up"
        case .handoff: return "laptopcomputer.and.iphone"
        case .askAgent: return "terminal"
        }
    }

    private func resolvedOpenLinkURL(for item: InboxItem) -> URL? {
        let candidates: [String?] = item.kind.caseInsensitiveCompare("link") == .orderedSame
            ? [item.text, item.previewText, item.sourceUrl]
            : [item.text, item.previewText]
        for candidate in candidates {
            guard let raw = candidate?.trimmingCharacters(in: .whitespacesAndNewlines),
                  !raw.isEmpty,
                  let url = URL(string: raw),
                  let scheme = url.scheme?.lowercased(),
                  scheme == "https" || scheme == "http"
            else { continue }
            return url
        }
        return nil
    }

    private func perform(action: ClipActionKind) {
        let targetItem = activeItem
        let targetId = targetItem.id
        switch action {
        case .copyText, .copyLink, .copyList:
            Task { await viewModel.copyItem(targetItem) }
        case .copyImage:
            Task { await viewModel.copyImage(itemId: targetId) }
        case .copyHex:
            if let hex = parsedColour?.hexLabel {
                viewModel.copyText(hex, itemId: targetId, label: "Copied \(hex)")
            }
        case .copyRgb:
            if let rgb = parsedColour?.rgbLabel {
                viewModel.copyText(rgb, itemId: targetId, label: "Copied \(rgb)")
            }
        case .openLink:
            if let url = resolvedOpenLinkURL(for: targetItem) {
                UIApplication.shared.open(url)
            } else {
                viewModel.showToast("Couldn't open that link.", canUndo: false)
            }
        case .shareText:
            Task {
                guard let resolvedText = await viewModel.shareText(for: targetItem),
                      loadedForItemId == targetId
                else { return }
                presentActivitySheet(items: [resolvedText], tempFileURL: nil)
            }
        case .shareImage:
            Task {
                guard let fileURL = await viewModel.shareImageTempURL(itemId: targetId, mime: targetItem.mime),
                      loadedForItemId == targetId
                else { return }
                presentActivitySheet(items: [fileURL], tempFileURL: fileURL)
            }
        case .handoff:
            Task { await viewModel.handoffItem(targetItem) }
        case .askAgent:
            Task {
                let outcome = await viewModel.askAgent(itemId: targetId, openRootSheetOnNoListener: false)
                guard loadedForItemId == targetId else { return }
                if case let .noListener(itemId, listeners) = outcome {
                    activeDetailSheet = .agentListeners(itemId: itemId, listeners: listeners)
                }
            }
        }
    }

    private func presentActivitySheet(items: [Any], tempFileURL: URL?) {
        guard let scene = UIApplication.shared.connectedScenes.first as? UIWindowScene,
              let root = scene.windows.first(where: \.isKeyWindow)?.rootViewController
        else {
            if let tempFileURL { try? FileManager.default.removeItem(at: tempFileURL) }
            return
        }
        var top = root
        while let presented = top.presentedViewController {
            top = presented
        }
        let vc = UIActivityViewController(activityItems: items, applicationActivities: nil)
        if let tempFileURL {
            vc.completionWithItemsHandler = { _, _, _, _ in
                try? FileManager.default.removeItem(at: tempFileURL)
            }
        }
        if let popover = vc.popoverPresentationController {
            popover.sourceView = top.view
            let bounds = top.view.bounds
            popover.sourceRect = CGRect(x: bounds.midX, y: bounds.midY, width: 1, height: 1)
            popover.permittedArrowDirections = []
        }
        top.present(vc, animated: true)
    }

    private var metadataFooter: some View {
        VStack(alignment: .leading, spacing: 6) {
            Divider().overlay(ShelfPalette.outlineVariant)
            Text(formatProvenancePlainLine(provenance: provenance))
                .font(.footnote)
                .foregroundStyle(ShelfPalette.onSurfaceVariant)
            Text("\(formatByteSize(bytes: activeItem.byteSize)) · \(activeItem.mime) · \(activeItem.shortId)")
                .font(.system(.caption, design: .monospaced))
                .foregroundStyle(ShelfPalette.onSurfaceVariant)
        }
        .padding(.top, 4)
    }

    private static func decodePreview(from data: Data) async -> UIImage? {
        await Task.detached(priority: .userInitiated) {
            guard let source = CGImageSourceCreateWithData(data as CFData, [kCGImageSourceShouldCache: false] as CFDictionary),
                  CGImageSourceGetCount(source) > 0
            else {
                return nil
            }
            let opts: [CFString: Any] = [
                kCGImageSourceCreateThumbnailFromImageAlways: true,
                kCGImageSourceShouldCacheImmediately: true,
                kCGImageSourceCreateThumbnailWithTransform: true,
                kCGImageSourceThumbnailMaxPixelSize: 2048,
            ]
            guard let cgImage = CGImageSourceCreateThumbnailAtIndex(source, 0, opts as CFDictionary) else {
                return nil
            }
            return UIImage(cgImage: cgImage)
        }.value
    }
}

extension InboxItem: @retroactive Identifiable {}

extension HandfulMember: @retroactive Identifiable {
    public var id: String { itemId }
}

private struct MemberDetailSheet: View {
    let member: HandfulMember
    let viewModel: ShelfViewModel
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 14) {
                Text(member.role?.capitalized ?? "Clip")
                    .font(.headline)
                    .foregroundStyle(ShelfPalette.onSurface)

                Text(
                    member.status.lowercased() == "ok"
                        ? (member.item?.text ?? member.item?.previewText ?? "Ready to copy")
                        : "Status: \(member.status)"
                )
                .font(.body)
                .foregroundStyle(ShelfPalette.onSurface)
                .textSelection(.enabled)
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(14)
                .shelfCardChrome(cornerRadius: 12)

                if member.status.lowercased() == "ok" {
                    Button {
                        Task { await viewModel.copyItemById(member.itemId) }
                    } label: {
                        Label("Copy", systemImage: "doc.on.doc")
                            .font(.body.weight(.semibold))
                            .foregroundStyle(ShelfPalette.onPrimary)
                            .frame(maxWidth: .infinity)
                    }
                    .buttonStyle(.borderedProminent)
                    .controlSize(.large)
                    .tint(ShelfPalette.primary)
                }
            }
            .padding(16)
        }
        .background(ShelfPalette.background)
        .shelfToast(viewModel: viewModel)
        .navigationTitle(member.shortId)
        .navigationBarTitleDisplayMode(.inline)
        .toolbar {
            ToolbarItem(placement: .topBarTrailing) {
                Button("Done") { dismiss() }
            }
        }
    }
}

private struct ZoomableImageSheet: View {
    let image: UIImage
    @Environment(\.dismiss) private var dismiss
    @State private var scale: CGFloat = 1.0

    var body: some View {
        NavigationStack {
            GeometryReader { geo in
                ScrollView([.horizontal, .vertical]) {
                    Image(uiImage: image)
                        .resizable()
                        .aspectRatio(contentMode: .fit)
                        .frame(width: geo.size.width * scale, height: geo.size.height * scale)
                        .gesture(
                            MagnifyGesture()
                                .onChanged { value in
                                    scale = min(max(1.0, value.magnification), 4.0)
                                }
                        )
                }
            }
            .background(Color.black.ignoresSafeArea())
            .toolbar {
                ToolbarItem(placement: .topBarTrailing) {
                    Button("Done") { dismiss() }
                        .tint(.white)
                }
            }
        }
    }
}
