import ShelfMobileFFI
import SwiftUI

struct AgentListenersSheet: View {
    let viewModel: ShelfViewModel
    var pendingItemId: String? = nil
    var actionScopedListeners: [TriggerListenerInfo]? = nil
    @Environment(\.dismiss) private var dismiss
    @Environment(\.dynamicTypeSize) private var dynamicTypeSize

    private var effectivePendingItemId: String? {
        pendingItemId ?? viewModel.pendingTriggerItemId
    }

    private var effectivePresence: ListenerPresenceState {
        if let scoped = actionScopedListeners {
            return .loaded(listeners: scoped, stale: false)
        }
        return viewModel.listenerPresence
    }

    private var showNoListenerMode: Bool {
        if effectivePendingItemId != nil { return true }
        if case let .loaded(listeners, _) = effectivePresence, listeners.isEmpty {
            return true
        }
        return false
    }

    var body: some View {
        NavigationStack {
            ScrollView {
                VStack(alignment: .leading, spacing: 14) {
                    if viewModel.listenersRefreshing {
                        ProgressView()
                            .frame(maxWidth: .infinity, alignment: .leading)
                    }

                    if let error = viewModel.listenersError, !error.isEmpty {
                        Text(error)
                            .font(.footnote)
                            .foregroundStyle(ShelfPalette.error)
                    }

                    sheetContent
                }
                .padding(20)
                .frame(maxWidth: .infinity, alignment: .leading)
            }
            .background(ShelfPalette.surfaceLow)
            .navigationTitle(showNoListenerMode ? "No agent is listening" : "Agent listeners")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .topBarTrailing) {
                    Button("Done") { dismiss() }
                }
            }
            .shelfToast(viewModel: viewModel)
            .safeAreaInset(edge: .bottom, spacing: 0) {
                footerButtons
            }
        }
        .presentationDetents(dynamicTypeSize.isAccessibilitySize ? [.large] : [.medium, .large])
    }

    @ViewBuilder
    private var sheetContent: some View {
        if showNoListenerMode {
            if effectivePendingItemId == nil,
               case let .loaded(_, stale) = effectivePresence,
               stale
            {
                Text("Last checked before connection was lost.")
                    .font(.footnote)
                    .foregroundStyle(ShelfPalette.onSurfaceVariant)
            }

            if let scoped = actionScopedListeners, !scoped.isEmpty {
                Text("Other listeners are connected, but none accept Ask agent.")
                    .font(.footnote)
                    .foregroundStyle(ShelfPalette.onSurfaceVariant)
            }

            Text("Ask agent needs a coding agent or script listening on \(viewModel.hostLabelInSentence).")
                .font(.body)
                .foregroundStyle(ShelfPalette.onSurfaceVariant)

            setupCard

            Text("Shelf stays neutral and does not run AI models on its own.")
                .font(.footnote)
                .foregroundStyle(ShelfPalette.onSurfaceVariant)

            if let pendingId = effectivePendingItemId {
                Button {
                    Task {
                        await viewModel.saveTriggerAnyway(itemId: pendingId)
                        dismiss()
                    }
                } label: {
                    Text("Save trigger anyway")
                        .font(.body.weight(.medium))
                        .frame(maxWidth: .infinity)
                }
                .buttonStyle(.bordered)
                .controlSize(.large)
            } else {
                Button {
                    Task { await viewModel.refreshMe(surfaceError: true) }
                } label: {
                    Text("Refresh")
                        .font(.body.weight(.medium))
                        .frame(maxWidth: .infinity)
                }
                .buttonStyle(.bordered)
                .controlSize(.large)
                .disabled(viewModel.listenersRefreshing)
            }
        } else {
            switch effectivePresence {
            case .unknown:
                Text("Listener status on \(viewModel.hostLabelInSentence) hasn't been checked yet. Shelf stays neutral and does not run AI models on its own.")
                    .font(.body)
                    .foregroundStyle(ShelfPalette.onSurfaceVariant)
                setupCard

            case let .unavailable(detail):
                Text(detail)
                    .font(.footnote)
                    .foregroundStyle(ShelfPalette.error)
                Text("Couldn't check listeners on \(viewModel.hostLabelInSentence) right now. Shelf stays neutral and does not run AI models on its own.")
                    .font(.body)
                    .foregroundStyle(ShelfPalette.onSurfaceVariant)
                setupCard

            case let .loaded(listeners, stale):
                Text("Active trigger listeners on \(viewModel.hostLabelInSentence):")
                    .font(.body)
                    .foregroundStyle(ShelfPalette.onSurfaceVariant)

                if stale {
                    Text("Showing last known listeners. Refresh when back online.")
                        .font(.footnote)
                        .foregroundStyle(ShelfPalette.onSurfaceVariant)
                }

                if listeners.noneAcceptAskAgent {
                    Text("None of these listen for Ask agent.")
                        .font(.footnote)
                        .foregroundStyle(ShelfPalette.onSurfaceVariant)
                }

                VStack(spacing: 0) {
                    ForEach(Array(listeners.enumerated()), id: \.offset) { index, listener in
                        if index > 0 {
                            Divider().overlay(ShelfPalette.outlineVariant)
                        }
                        VStack(alignment: .leading, spacing: 2) {
                            Text(listener.name)
                                .font(.body)
                                .foregroundStyle(ShelfPalette.onSurface)
                            Text(
                                listener.actions.isEmpty
                                    ? "All actions"
                                    : "Only: \(listener.actions.joined(separator: ", "))"
                            )
                            .font(.footnote)
                            .foregroundStyle(ShelfPalette.onSurfaceVariant)
                        }
                        .padding(14)
                        .frame(maxWidth: .infinity, alignment: .leading)
                    }
                }
                .shelfCardChrome(cornerRadius: 10, backgroundColor: ShelfPalette.surfaceLowest)

                Text("Add another listener with shelf --agent <name> events --follow --kind trigger --forever.")
                    .font(.footnote)
                    .foregroundStyle(ShelfPalette.onSurfaceVariant)

                Button {
                    viewModel.copyText(viewModel.listenCommand, label: "Command copied")
                } label: {
                    Text("Copy command")
                        .font(.body.weight(.medium))
                        .frame(maxWidth: .infinity)
                }
                .buttonStyle(.bordered)
                .controlSize(.large)
            }
        }
    }

    private var setupCard: some View {
        VStack(alignment: .leading, spacing: 8) {
            Text("Run this on \(viewModel.hostLabelInSentence), or have an MCP agent call shelf_wait:")
                .font(.footnote)
                .foregroundStyle(ShelfPalette.onSurfaceVariant)

            Text(viewModel.listenCommand)
                .font(.system(.footnote, design: .monospaced))
                .foregroundStyle(ShelfPalette.onSurface)
                .textSelection(.enabled)
                .frame(maxWidth: .infinity, alignment: .leading)

            Text("Long-running tools can also register with shelf listeners register --name claude.")
                .font(.footnote)
                .foregroundStyle(ShelfPalette.onSurfaceVariant)
        }
        .padding(14)
        .shelfCardChrome(cornerRadius: 10, backgroundColor: ShelfPalette.surfaceLowest)
    }

    private var footerButtons: some View {
        VStack(spacing: 0) {
            Divider().overlay(ShelfPalette.outlineVariant)
            Group {
                if showNoListenerMode {
                    Button {
                        viewModel.copyText(viewModel.listenCommand, label: "Command copied")
                    } label: {
                        Text("Copy command")
                            .font(.body.weight(.semibold))
                            .foregroundStyle(ShelfPalette.onPrimary)
                            .frame(maxWidth: .infinity)
                    }
                    .buttonStyle(.borderedProminent)
                    .controlSize(.large)
                    .tint(ShelfPalette.primary)
                } else {
                    Button {
                        Task { await viewModel.refreshMe(surfaceError: true) }
                    } label: {
                        Text("Refresh")
                            .font(.body.weight(.semibold))
                            .foregroundStyle(ShelfPalette.onPrimary)
                            .frame(maxWidth: .infinity)
                    }
                    .buttonStyle(.borderedProminent)
                    .controlSize(.large)
                    .tint(ShelfPalette.primary)
                    .disabled(viewModel.listenersRefreshing)
                }
            }
            .padding(.horizontal, 20)
            .padding(.vertical, 12)
        }
        .background(ShelfPalette.surfaceLow)
    }
}

private extension Array where Element == TriggerListenerInfo {
    var noneAcceptAskAgent: Bool {
        !contains { listenerAcceptsAction(listener: $0, action: "ask_agent") }
    }
}
