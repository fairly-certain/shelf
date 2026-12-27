import ShelfMobileFFI
import SwiftUI
import UIKit

func displayTrimmedCode(_ text: String) -> String {
    let dedented = trimCommonIndent(code: text)
    var scalars = dedented.unicodeScalars
    while let last = scalars.last, last == "\n" || last == "\r" {
        scalars.removeLast()
    }
    return String(scalars)
}

struct ClipCardView: View {
    let item: InboxItem
    let viewModel: ShelfViewModel
    var isLead: Bool = false
    var isSelected: Bool = false
    let onTap: () -> Void
    let onCopy: () -> Void

    @State private var thumbData: Data?
    @Environment(\.colorSchemeContrast) private var contrast
    @Environment(\.dynamicTypeSize) private var dynamicTypeSize
    @ScaledMetric(relativeTo: .caption2) private var agentBadgeSize: CGFloat = 18

    private var provenance: FormattedProvenance {
        formatProvenance(
            item: item,
            multiDevice: viewModel.multiDevice,
            thisPhoneName: viewModel.config?.deviceName
        )
    }

    private var ageLabel: String {
        let nowMs = Int64(Date().timeIntervalSince1970 * 1000.0)
        return formatAge(timestampMs: item.updatedAtMs, nowMs: nowMs)
    }

    private var displayTitle: String? {
        sanitizeTitle(raw: item.title)
    }

    private var cardBackground: Color {
        if isSelected { return ShelfPalette.secondaryContainer }
        if isLead { return ShelfPalette.surfaceLow }
        return ShelfPalette.surfaceContainer
    }

    var body: some View {
        Button(action: onTap) {
            VStack(alignment: .leading, spacing: 10) {
                contentBody
                provenanceFooter
            }
            .padding(14)
            .frame(maxWidth: .infinity, alignment: .leading)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .shelfCardChrome(cornerRadius: 12, backgroundColor: cardBackground)
        .overlay {
            if isSelected {
                RoundedRectangle(cornerRadius: 12, style: .continuous)
                    .strokeBorder(ShelfPalette.primary, lineWidth: contrast == .increased ? 2 : 1)
            }
        }
        .accessibilityElement(children: .combine)
        .accessibilityHint("Double-tap to inspect this clip.")
        .contextMenu {
            Button(action: onCopy) {
                Label("Copy", systemImage: "doc.on.doc")
            }
            if viewModel.config?.hasCapability("handoff:offer") == true {
                Button {
                    Task { await viewModel.handoffItem(item) }
                } label: {
                    Label("Hand to \(viewModel.config?.handoffTargetDevice ?? "MacBook")", systemImage: "laptopcomputer.and.iphone")
                }
            }
            if viewModel.config?.hasCapability("trigger") == true {
                Button {
                    Task { await viewModel.askAgent(itemId: item.id) }
                } label: {
                    Label("Ask agent", systemImage: "terminal")
                }
            }
        }
        .task(id: item.id) {
            if item.kind.caseInsensitiveCompare("image") == .orderedSame || item.hasThumbnail {
                thumbData = await viewModel.loadThumbnail(itemId: item.id)
            }
        }
    }

    @ViewBuilder
    private var contentBody: some View {
        if let title = displayTitle, !title.isEmpty {
            Text(title)
                .font(.subheadline.weight(.semibold))
                .foregroundStyle(ShelfPalette.onSurface)
                .lineLimit(2)
        }

        if isHandfulItem(item: item) {
            Text(formatHandfulSubtitle(item: item) ?? item.previewText)
                .font(.body)
                .foregroundStyle(ShelfPalette.onSurfaceVariant)
                .lineLimit(2)
        } else {
            switch item.kind.lowercased() {
            case "code":
                let lines = displayTrimmedCode(item.text ?? item.previewText)
                    .components(separatedBy: "\n")
                let maxLines = isLead ? 8 : 5
                VStack(alignment: .leading, spacing: 2) {
                    ForEach(Array(lines.prefix(maxLines).enumerated()), id: \.offset) { _, line in
                        Text(line.isEmpty ? " " : line)
                            .lineLimit(1)
                            .truncationMode(.tail)
                    }
                }
                .font(.system(.footnote, design: .monospaced))
                .foregroundStyle(ShelfPalette.onSurface)
                .padding(10)
                .frame(maxWidth: .infinity, alignment: .leading)
                .background(ShelfPalette.surfaceLowest, in: RoundedRectangle(cornerRadius: 8, style: .continuous))

            case "link":
                let raw = item.sourceUrl ?? item.text ?? item.previewText
                if let formatted = formatLinkDisplay(rawUrl: raw) {
                    VStack(alignment: .leading, spacing: 2) {
                        Text(formatted.host)
                            .font(.subheadline.weight(.medium))
                            .foregroundStyle(ShelfPalette.primary)
                            .lineLimit(1)
                        if !formatted.path.isEmpty {
                            Text(formatted.path)
                                .font(.footnote)
                                .foregroundStyle(ShelfPalette.onSurfaceVariant)
                                .lineLimit(2)
                        }
                    }
                } else {
                    Text(raw)
                        .font(.body)
                        .foregroundStyle(ShelfPalette.primary)
                        .lineLimit(2)
                }

            case "colour", "color":
                let source = item.text ?? item.previewText
                if let parsed = parseColourClip(raw: source) {
                    HStack(spacing: 12) {
                        ColourSwatchView(parsed: parsed, size: 40)
                        VStack(alignment: .leading, spacing: 2) {
                            Text(parsed.hexLabel)
                                .font(.system(.subheadline, design: .monospaced).weight(.medium))
                                .foregroundStyle(ShelfPalette.onSurface)
                            Text(parsed.rgbLabel)
                                .font(.system(.caption, design: .monospaced))
                                .foregroundStyle(ShelfPalette.onSurfaceVariant)
                        }
                    }
                } else {
                    Text(source)
                        .font(.body)
                        .foregroundStyle(ShelfPalette.onSurface)
                        .lineLimit(3)
                }

            case "image":
                if let thumbData, let image = UIImage(data: thumbData) {
                    Image(uiImage: image)
                        .resizable()
                        .aspectRatio(contentMode: .fit)
                        .frame(maxWidth: .infinity, maxHeight: isLead ? 220 : 160, alignment: .leading)
                        .clipShape(RoundedRectangle(cornerRadius: 8, style: .continuous))
                } else {
                    HStack(spacing: 8) {
                        Image(systemName: "photo")
                            .foregroundStyle(ShelfPalette.onSurfaceVariant)
                        Text(formatByteSize(bytes: item.byteSize))
                            .font(.footnote)
                            .foregroundStyle(ShelfPalette.onSurfaceVariant)
                    }
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(12)
                    .background(ShelfPalette.surfaceLowest, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                }

            case "file":
                HStack(spacing: 10) {
                    Image(systemName: "doc")
                        .foregroundStyle(ShelfPalette.onSurfaceVariant)
                    VStack(alignment: .leading, spacing: 2) {
                        Text(item.previewText.isEmpty ? "File" : item.previewText)
                            .font(.subheadline)
                            .foregroundStyle(ShelfPalette.onSurface)
                            .lineLimit(2)
                        Text(formatByteSize(bytes: item.byteSize))
                            .font(.caption)
                            .foregroundStyle(ShelfPalette.onSurfaceVariant)
                    }
                }

            default:
                Text(item.previewText)
                    .font(.body)
                    .foregroundStyle(ShelfPalette.onSurface)
                    .lineLimit(isLead ? 6 : 4)
            }
        }
    }

    @ViewBuilder
    private var provenanceFooter: some View {
        if dynamicTypeSize.isAccessibilitySize {
            VStack(alignment: .leading, spacing: 4) {
                HStack(spacing: 6) {
                    if provenance.isAgent {
                        agentBadge
                    }
                    Text(provenanceLine)
                        .font(.caption)
                        .foregroundStyle(ShelfPalette.onSurfaceVariant)
                        .lineLimit(2)
                    if item.isSaved {
                        Image(systemName: "bookmark.fill")
                            .font(.caption2)
                            .foregroundStyle(ShelfPalette.primary)
                            .accessibilityLabel("Saved")
                    }
                }
                if !ageLabel.isEmpty {
                    Text(ageLabel)
                        .font(.caption)
                        .foregroundStyle(ShelfPalette.onSurfaceVariant)
                        .monospacedDigit()
                }
            }
        } else {
            HStack(spacing: 6) {
                if provenance.isAgent {
                    agentBadge
                }

                Text(provenanceLine)
                    .font(.caption)
                    .foregroundStyle(ShelfPalette.onSurfaceVariant)
                    .lineLimit(1)

                if item.isSaved {
                    Image(systemName: "bookmark.fill")
                        .font(.caption2)
                        .foregroundStyle(ShelfPalette.primary)
                        .accessibilityLabel("Saved")
                }

                Spacer(minLength: 8)

                if !ageLabel.isEmpty {
                    Text(ageLabel)
                        .font(.caption)
                        .foregroundStyle(ShelfPalette.onSurfaceVariant)
                        .monospacedDigit()
                }
            }
        }
    }

    private var agentBadge: some View {
        Text("A")
            .font(.caption2.weight(.bold))
            .foregroundStyle(ShelfPalette.onSurface)
            .frame(width: agentBadgeSize, height: agentBadgeSize)
            .background(ShelfPalette.surfaceHighest, in: RoundedRectangle(cornerRadius: 4, style: .continuous))
            .accessibilityLabel("Agent")
    }

    private var provenanceLine: String {
        var parts: [String] = []
        if !provenance.primary.isEmpty {
            parts.append(provenance.primary)
        }
        if let suffix = provenance.deviceSuffix, !suffix.isEmpty {
            parts.append(suffix)
        }
        return parts.joined(separator: " ")
    }
}

struct ColourSwatchView: View {
    let parsed: ParsedColour
    var size: CGFloat = 40

    var body: some View {
        ZStack {
            if parsed.hasAlpha {
                CheckerboardPattern()
                    .foregroundStyle(Color(white: 0.78))
                    .background(Color(white: 0.94))
            }
            Color(argb: parsed.argb)
        }
        .frame(width: size, height: size)
        .clipShape(RoundedRectangle(cornerRadius: 8, style: .continuous))
        .overlay {
            RoundedRectangle(cornerRadius: 8, style: .continuous)
                .strokeBorder(ShelfPalette.outlineVariant, lineWidth: 1)
        }
        .accessibilityHidden(true)
    }
}

private struct CheckerboardPattern: Shape {
    func path(in rect: CGRect) -> Path {
        var path = Path()
        let tile: CGFloat = 8
        let cols = Int(ceil(rect.width / tile))
        let rows = Int(ceil(rect.height / tile))
        for row in 0..<rows {
            for col in 0..<cols where (row + col).isMultiple(of: 2) {
                path.addRect(CGRect(
                    x: rect.minX + CGFloat(col) * tile,
                    y: rect.minY + CGFloat(row) * tile,
                    width: tile,
                    height: tile
                ))
            }
        }
        return path
    }
}
