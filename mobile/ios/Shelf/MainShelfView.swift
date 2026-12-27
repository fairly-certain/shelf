import ShelfMobileFFI
import SwiftUI

struct MainShelfView: View {
    @Bindable var viewModel: ShelfViewModel
    @Environment(\.horizontalSizeClass) private var horizontalSizeClass
    @Environment(\.colorScheme) private var colorScheme
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @FocusState private var searchFieldFocused: Bool
    @State private var pasteHighlighted = false

    private var isRegularWidth: Bool {
        horizontalSizeClass == .regular
    }

    var body: some View {
        Group {
            if isRegularWidth {
                regularSplitShell
            } else {
                compactSingleColumnShell
            }
        }
        .background(ShelfPalette.background.ignoresSafeArea())
        .shelfToast(viewModel: viewModel)
        .sheet(item: $viewModel.activeRootSheet, onDismiss: {
            viewModel.pendingTriggerItemId = nil
            viewModel.pendingTriggerRequestId = nil
            viewModel.triggerActiveListeners = nil
        }) { sheet in
            switch sheet {
            case .settings:
                SettingsView(viewModel: viewModel)
            case .snap:
                SnapCameraView(viewModel: viewModel)
            case let .detail(item):
                NavigationStack {
                    ClipDetailView(item: item, viewModel: viewModel, showsCloseButton: true)
                        .id(item.id)
                }
            case .agentListeners:
                AgentListenersSheet(
                    viewModel: viewModel,
                    pendingItemId: viewModel.pendingTriggerItemId,
                    actionScopedListeners: viewModel.triggerActiveListeners
                )
            case .qrScanner:
                QrScannerSheet(viewModel: viewModel)
            }
        }
        .pairingConfirmationAlert(viewModel: viewModel)
        // Hidden keyboard shortcut anchors for iPad hardware keyboards.
        .background {
            VStack {
                Button("Find") {
                    searchFieldFocused = true
                }
                .keyboardShortcut("f", modifiers: .command)

                Button("Refresh") {
                    Task { await viewModel.refreshAll(showSpinner: true) }
                }
                .keyboardShortcut("r", modifiers: .command)

                Button("Copy selected") {
                    if let target = viewModel.selectedItem ?? viewModel.nowItem {
                        Task { await viewModel.copyItem(target) }
                    }
                }
                .keyboardShortcut("c", modifiers: .command)
            }
            .frame(width: 0, height: 0)
            .opacity(0.001)
            .accessibilityHidden(true)
        }
    }

    private var compactSingleColumnShell: some View {
        NavigationStack {
            feedColumn(selectInPlace: false)
                .navigationTitle("Shelf")
                .navigationBarTitleDisplayMode(.inline)
                .toolbar { toolbarContent }
        }
    }

    private var regularSplitShell: some View {
        NavigationSplitView {
            feedColumn(selectInPlace: true)
                .navigationTitle("Shelf")
                .navigationBarTitleDisplayMode(.inline)
                .toolbar { toolbarContent }
                .navigationSplitViewColumnWidth(min: 340, ideal: 400, max: 480)
        } detail: {
            NavigationStack {
                if let selected = viewModel.selectedItem ?? viewModel.nowItem {
                    ClipDetailView(item: selected, viewModel: viewModel, showsCloseButton: false)
                        .id(selected.id)
                } else {
                    ContentUnavailableView(
                        "No clip selected",
                        systemImage: "doc.on.clipboard",
                        description: Text("Select a clip from your feed to inspect or send it.")
                    )
                    .background(ShelfPalette.background)
                }
            }
        }
        .navigationSplitViewStyle(.balanced)
    }

    @ToolbarContentBuilder
    private var toolbarContent: some ToolbarContent {
        ToolbarItem(placement: .topBarLeading) {
            Button {
                viewModel.activeRootSheet = .snap
            } label: {
                Image(systemName: "camera")
                    .frame(minWidth: 44, minHeight: 44)
            }
            .accessibilityLabel("Snap photo")
            .accessibilityHint("Take or choose a photo to send to Shelf.")
        }

        ToolbarItem(placement: .topBarTrailing) {
            Button {
                viewModel.activeRootSheet = .settings
            } label: {
                Image(systemName: "gearshape")
                    .frame(minWidth: 44, minHeight: 44)
            }
            .accessibilityLabel("Settings")
        }
    }

    private func feedColumn(selectInPlace: Bool) -> some View {
        ScrollViewReader { scrollProxy in
            ScrollView {
                LazyVStack(alignment: .leading, spacing: 12) {
                    headerActionsRow
                        .id("feed-top")
                        .padding(.top, 4)

                searchBar

                filterChipStrip

                if let banner = viewModel.offlineBannerMessage {
                    statusBanner(banner)
                }

                if let note = viewModel.meaningNote {
                    Text(note)
                        .font(.footnote)
                        .foregroundStyle(ShelfPalette.onSurfaceVariant)
                        .padding(.horizontal, 4)
                }

                if viewModel.selectedFilter == .all &&
                    viewModel.searchQuery.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty,
                   let nowItem = viewModel.nowItem
                {
                    VStack(alignment: .leading, spacing: 6) {
                        Text("Now")
                            .font(.subheadline.weight(.semibold))
                            .foregroundStyle(ShelfPalette.onSurfaceVariant)
                            .padding(.horizontal, 2)

                        ClipCardView(
                            item: nowItem,
                            viewModel: viewModel,
                            isLead: true,
                            isSelected: selectInPlace && (viewModel.selectedItem?.id ?? viewModel.nowItem?.id) == nowItem.id,
                            onTap: { openClip(nowItem, selectInPlace: selectInPlace) },
                            onCopy: { Task { await viewModel.copyItem(nowItem) } }
                        )
                    }
                }

                if viewModel.searchItems.isEmpty && !viewModel.searchLoading {
                    emptyStateView
                        .padding(.top, 28)
                } else {
                    let feedItems = feedItemsExcludingDuplicateLead()
                    ForEach(feedItems, id: \.id) { item in
                        ClipCardView(
                            item: item,
                            viewModel: viewModel,
                            isLead: false,
                            isSelected: selectInPlace && viewModel.selectedItem?.id == item.id,
                            onTap: { openClip(item, selectInPlace: selectInPlace) },
                            onCopy: { Task { await viewModel.copyItem(item) } }
                        )
                        .onAppear {
                            viewModel.loadMoreIfNeeded(currentItem: item)
                        }
                    }
                }

                if viewModel.searchLoading {
                    HStack {
                        Spacer()
                        ProgressView()
                            .tint(ShelfPalette.primary)
                        Spacer()
                    }
                    .padding(.vertical, 12)
                } else if let paginationError = viewModel.paginationError {
                    Button {
                        if let last = viewModel.searchItems.last {
                            viewModel.loadMoreIfNeeded(currentItem: last)
                        }
                    } label: {
                        Text("\(paginationError). Tap to retry.")
                            .font(.footnote)
                            .foregroundStyle(ShelfPalette.error)
                            .frame(maxWidth: .infinity, minHeight: 44)
                    }
                }
            }
        .padding(.horizontal, 16)
        .padding(.bottom, 24)
            }
            .background(ShelfPalette.background)
            .refreshable {
                await viewModel.refreshAll(showSpinner: false)
            }
            .onChange(of: viewModel.scrollToTopTrigger) { _, _ in
                if reduceMotion {
                    scrollProxy.scrollTo("feed-top", anchor: .top)
                } else {
                    withAnimation(.easeInOut(duration: 0.25)) {
                        scrollProxy.scrollTo("feed-top", anchor: .top)
                    }
                }
            }
            .onChange(of: viewModel.pasteHighlightTrigger) { _, trigger in
                guard trigger != nil else { return }
                pasteHighlighted = true
                Task {
                    try? await Task.sleep(for: .seconds(2.5))
                    if viewModel.pasteHighlightTrigger == trigger {
                        pasteHighlighted = false
                    }
                }
            }
        }
    }

    private func openClip(_ item: InboxItem, selectInPlace: Bool) {
        viewModel.selectedItem = item
        if !selectInPlace {
            viewModel.activeRootSheet = .detail(item)
        }
    }

    private func feedItemsExcludingDuplicateLead() -> [InboxItem] {
        guard viewModel.selectedFilter == .all,
              viewModel.searchQuery.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty,
              let leadId = viewModel.nowItem?.id
        else {
            return viewModel.searchItems
        }
        return viewModel.searchItems.filter { $0.id != leadId }
    }

    private var headerActionsRow: some View {
        HStack(spacing: 12) {
            PasteControlButton(
                colorScheme: colorScheme,
                pairingGenerationProvider: { viewModel.pairingGeneration },
                onPasteText: { text, gen in
                    Task { await viewModel.sendClipboardText(text, expectedPairingGeneration: gen) }
                },
                onPasteImage: { data, gen in
                    Task { await viewModel.sendClipboardImage(data, expectedPairingGeneration: gen) }
                },
                onError: { message in
                    viewModel.showToast(message, canUndo: false)
                }
            )
            .id(colorScheme)
            .frame(maxWidth: .infinity, minHeight: 44)
            .overlay {
                if pasteHighlighted {
                    Capsule()
                        .strokeBorder(ShelfPalette.primary, lineWidth: 2)
                        .allowsHitTesting(false)
                }
            }

            if viewModel.canUndoLastCopy {
                Button {
                    viewModel.undoLastCopy()
                } label: {
                    Label("Undo", systemImage: "arrow.uturn.backward")
                        .font(.subheadline.weight(.medium))
                        .foregroundStyle(ShelfPalette.onSecondaryContainer)
                        .padding(.horizontal, 14)
                        .frame(minHeight: 44)
                        .background(ShelfPalette.secondaryContainer, in: Capsule())
                }
                .accessibilityHint("Restores the previous clipboard text.")
            }
        }
    }

    private var searchBar: some View {
        HStack(spacing: 8) {
            Image(systemName: "magnifyingglass")
                .foregroundStyle(ShelfPalette.onSurfaceVariant)
                .accessibilityHidden(true)

            TextField(
                "Search clips",
                text: $viewModel.searchQuery,
                prompt: Text("Search clips").foregroundStyle(ShelfPalette.onSurfaceVariant)
            )
                .textInputAutocapitalization(.never)
                .autocorrectionDisabled()
                .submitLabel(.search)
                .focused($searchFieldFocused)
                .onChange(of: viewModel.searchQuery) { _, _ in
                    viewModel.onSearchQueryChanged()
                }
                .onSubmit {
                    viewModel.submitSearch()
                }
                .accessibilityLabel("Search clips")

            if !viewModel.searchQuery.isEmpty {
                Button {
                    viewModel.searchQuery = ""
                    viewModel.submitSearch()
                } label: {
                    Image(systemName: "xmark.circle.fill")
                        .foregroundStyle(ShelfPalette.onSurfaceVariant)
                        .frame(minWidth: 44, minHeight: 44)
                        .contentShape(Rectangle())
                }
                .accessibilityLabel("Clear search")
            }

            Button {
                viewModel.toggleExactWords()
            } label: {
                Text("Exact")
                    .font(.caption.weight(.medium))
                    .foregroundStyle(viewModel.exactWordsOnly ? ShelfPalette.onPrimaryContainer : ShelfPalette.onSurfaceVariant)
                    .padding(.horizontal, 10)
                    .padding(.vertical, 6)
                    .frame(minHeight: 32)
                    .background(
                        viewModel.exactWordsOnly ? ShelfPalette.primaryContainer : ShelfPalette.surfaceHighest,
                        in: Capsule()
                    )
            }
            .frame(minHeight: 44)
            .accessibilityLabel("Exact words only")
            .accessibilityAddTraits(viewModel.exactWordsOnly ? .isSelected : [])
        }
        .padding(.horizontal, 12)
        .frame(minHeight: 44)
        .shelfCardChrome(cornerRadius: 10, backgroundColor: ShelfPalette.surfaceContainer)
    }

    private var filterChipStrip: some View {
        ScrollView(.horizontal, showsIndicators: false) {
            HStack(spacing: 8) {
                ForEach(FeedFilter.allCases) { filter in
                    let isSelected = viewModel.selectedFilter == filter
                    Button {
                        viewModel.selectFilter(filter)
                    } label: {
                        Text(filter.rawValue)
                            .font(.subheadline.weight(isSelected ? .semibold : .regular))
                            .foregroundStyle(isSelected ? ShelfPalette.onPrimaryContainer : ShelfPalette.onSurface)
                            .padding(.horizontal, 14)
                            .padding(.vertical, 8)
                            .frame(minHeight: 44)
                            .background(
                                isSelected ? ShelfPalette.primaryContainer : ShelfPalette.surfaceContainer,
                                in: Capsule()
                            )
                            .overlay {
                                Capsule()
                                    .strokeBorder(
                                        isSelected ? ShelfPalette.primary : ShelfPalette.outlineVariant,
                                        lineWidth: isSelected ? 1 : 0.5
                                    )
                            }
                    }
                    .buttonStyle(.plain)
                    .accessibilityAddTraits(isSelected ? .isSelected : [])
                }
            }
            .padding(.vertical, 2)
        }
        .contentMargins(.horizontal, 16, for: .scrollContent)
        .padding(.horizontal, -16)
    }

    private func statusBanner(_ message: String) -> some View {
        HStack(spacing: 10) {
            Image(systemName: viewModel.tokenRevoked ? "exclamationmark.triangle.fill" : "wifi.slash")
                .foregroundStyle(viewModel.tokenRevoked ? ShelfPalette.onErrorContainer : ShelfPalette.onSurface)
                .accessibilityHidden(true)

            Text(message)
                .font(.footnote)
                .foregroundStyle(viewModel.tokenRevoked ? ShelfPalette.onErrorContainer : ShelfPalette.onSurface)
                .frame(maxWidth: .infinity, alignment: .leading)

            if viewModel.tokenRevoked {
                Button("Pair") {
                    viewModel.disconnect()
                }
                .font(.footnote.weight(.semibold))
                .foregroundStyle(ShelfPalette.onErrorContainer)
                .frame(minHeight: 44)
            } else {
                Button("Retry") {
                    Task { await viewModel.refreshAll(showSpinner: true) }
                }
                .font(.footnote.weight(.semibold))
                .foregroundStyle(ShelfPalette.primary)
                .frame(minHeight: 44)
            }
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 4)
        .background(
            viewModel.tokenRevoked ? ShelfPalette.errorContainer : ShelfPalette.surfaceHigh,
            in: RoundedRectangle(cornerRadius: 10, style: .continuous)
        )
        .overlay {
            RoundedRectangle(cornerRadius: 10, style: .continuous)
                .strokeBorder(
                    viewModel.tokenRevoked ? ShelfPalette.error : ShelfPalette.outlineVariant,
                    lineWidth: 0.5
                )
        }
        .accessibilityElement(children: .combine)
    }

    private var emptyStateView: some View {
        VStack(spacing: 8) {
            Text(emptyMessage)
                .font(.body)
                .foregroundStyle(ShelfPalette.onSurfaceVariant)
                .multilineTextAlignment(.center)
        }
        .frame(maxWidth: .infinity)
        .padding(.vertical, 24)
    }

    private var emptyMessage: String {
        if !viewModel.searchQuery.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            return "No matching clips."
        }
        switch viewModel.selectedFilter {
        case .all: return "No clips yet. Tap Paste to add one."
        case .saved: return "No saved clips yet."
        case .code: return "No code clips yet."
        case .links: return "No links yet."
        case .images: return "No images yet."
        case .files: return "No files yet."
        }
    }

}

struct ShelfToastModifier: ViewModifier {
    let viewModel: ShelfViewModel
    var isEnabled: Bool = true
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    func body(content: Content) -> some View {
        content
            .safeAreaInset(edge: .bottom, spacing: 0) {
                if isEnabled, let toast = viewModel.toast {
                    toastBar(toast)
                        .padding(.horizontal, 16)
                        .padding(.bottom, 10)
                        .transition(reduceMotion ? .opacity : .move(edge: .bottom).combined(with: .opacity))
                }
            }
            .animation(reduceMotion ? nil : .easeInOut(duration: 0.2), value: viewModel.toast?.id)
    }

    private func toastBar(_ toast: ToastMessage) -> some View {
        HStack(spacing: 12) {
            Text(toast.text)
                .font(.subheadline)
                .foregroundStyle(Color(argb: ShelfPalette.dark.onSurface))
                .frame(maxWidth: .infinity, alignment: .leading)

            if toast.canUndo {
                Button("Undo") {
                    viewModel.undoLastCopy()
                }
                .font(.subheadline.weight(.semibold))
                .foregroundStyle(Color(argb: ShelfPalette.dark.primary))
                .frame(minHeight: 44)
            }
        }
        .padding(.horizontal, 16)
        .frame(minHeight: 48)
        .background(Color(argb: ShelfPalette.dark.surfaceContainerHighest), in: RoundedRectangle(cornerRadius: 12, style: .continuous))
        .accessibilityElement(children: .combine)
    }
}

extension View {
    func shelfToast(viewModel: ShelfViewModel, isEnabled: Bool = true) -> some View {
        modifier(ShelfToastModifier(viewModel: viewModel, isEnabled: isEnabled))
    }
}
