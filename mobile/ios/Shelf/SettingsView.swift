import SwiftUI

private enum SettingsSheet: Identifiable {
    case qrScanner
    case agentListeners

    var id: String {
        switch self {
        case .qrScanner: return "qrScanner"
        case .agentListeners: return "agentListeners"
        }
    }
}

struct SettingsView: View {
    @Bindable var viewModel: ShelfViewModel
    @Environment(\.dismiss) private var dismiss
    @State private var handoffTargetDraft = ""
    @State private var didLoadHandoffTarget = false
    @State private var showDisconnectConfirm = false
    @State private var activeSheet: SettingsSheet?

    private func commitHandoffTarget() {
        guard didLoadHandoffTarget else { return }
        viewModel.updateHandoffTarget(handoffTargetDraft)
    }

    var body: some View {
        NavigationStack {
            Form {
                Section("Connection") {
                    LabeledContent("Host", value: viewModel.hostLabel)
                    if !viewModel.rawHostAddress.isEmpty && viewModel.rawHostAddress != viewModel.hostLabel {
                        LabeledContent("Address", value: viewModel.rawHostAddress)
                    }
                    LabeledContent("Device", value: viewModel.config?.deviceName ?? "This device")
                    Button("Re-pair via QR") {
                        activeSheet = .qrScanner
                    }
                    .disabled(viewModel.pairingBusy)
                }
                .listRowBackground(ShelfPalette.surfaceContainer)

                Section("Agent listeners") {
                    Button {
                        activeSheet = .agentListeners
                    } label: {
                        HStack {
                            Text("Status")
                                .foregroundStyle(ShelfPalette.onSurface)
                            Spacer()
                            Text(viewModel.agentListenersSummary)
                                .foregroundStyle(ShelfPalette.onSurfaceVariant)
                            Image(systemName: "chevron.right")
                                .font(.footnote.weight(.semibold))
                                .foregroundStyle(ShelfPalette.onSurfaceVariant)
                        }
                        .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                }
                .listRowBackground(ShelfPalette.surfaceContainer)

                Section("Handoff target") {
                    LabeledContent("Send to") {
                        TextField("MacBook", text: $handoffTargetDraft)
                            .multilineTextAlignment(.trailing)
                            .textInputAutocapitalization(.words)
                            .autocorrectionDisabled()
                            .submitLabel(.done)
                            .onSubmit {
                                commitHandoffTarget()
                            }
                    }
                }
                .listRowBackground(ShelfPalette.surfaceContainer)

                Section {
                } header: {
                    Text("Clipboard")
                } footer: {
                    Text("iOS does not allow background clipboard polling. Use Paste on the main screen to send without paste prompts.")
                }

                Section("About") {
                    LabeledContent("Version", value: viewModel.currentBuildVersion)
                    LabeledContent("Build", value: viewModel.currentBuildSHA)
                }
                .listRowBackground(ShelfPalette.surfaceContainer)

                Section {
                    Button("Disconnect", role: .destructive) {
                        showDisconnectConfirm = true
                    }
                }
                .listRowBackground(ShelfPalette.surfaceContainer)
            }
            .scrollContentBackground(.hidden)
            .background(ShelfPalette.background)
            .shelfToast(viewModel: viewModel)
            .navigationTitle("Settings")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .topBarTrailing) {
                    Button("Done") {
                        commitHandoffTarget()
                        dismiss()
                    }
                }
            }
            .onAppear {
                handoffTargetDraft = viewModel.config?.handoffTargetDevice ?? "MacBook"
                didLoadHandoffTarget = true
            }
            .onDisappear {
                commitHandoffTarget()
            }
            .sheet(item: $activeSheet) { sheet in
                switch sheet {
                case .qrScanner:
                    QrScannerSheet(viewModel: viewModel)
                case .agentListeners:
                    AgentListenersSheet(viewModel: viewModel)
                }
            }
            .confirmationDialog(
                "Disconnect from \(viewModel.hostLabelInSentence)?",
                isPresented: $showDisconnectConfirm,
                titleVisibility: .visible
            ) {
                Button("Disconnect", role: .destructive) {
                    if viewModel.disconnect() {
                        dismiss()
                    }
                }
                Button("Cancel", role: .cancel) {}
            } message: {
                Text("This removes the pairing token from Keychain and clears cached clips on this device.")
            }
        }
    }
}
