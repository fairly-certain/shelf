import SwiftUI

struct OnboardingView: View {
    @Bindable var viewModel: ShelfViewModel
    @State private var showManualInput = false
    @State private var showQrScanner = false

    var body: some View {
        NavigationStack {
            ScrollView {
                VStack(alignment: .leading, spacing: 20) {
                    VStack(alignment: .leading, spacing: 10) {
                        Text("Shelf")
                            .font(.largeTitle.weight(.semibold))
                            .foregroundStyle(ShelfPalette.onSurface)

                        Text("Pair this device with your computer's Shelf inbox to browse, search, and send clips over HTTPS.")
                            .font(.body)
                            .foregroundStyle(ShelfPalette.onSurfaceVariant)
                    }
                    .padding(.top, 24)

                    VStack(spacing: 12) {
                        Button {
                            showQrScanner = true
                        } label: {
                            Label("Scan pairing QR code", systemImage: "qrcode.viewfinder")
                                .font(.body.weight(.semibold))
                                .foregroundStyle(ShelfPalette.onPrimary)
                                .frame(maxWidth: .infinity)
                        }
                        .buttonStyle(.borderedProminent)
                        .controlSize(.large)
                        .tint(ShelfPalette.primary)
                        .disabled(viewModel.pairingBusy)

                        Button {
                            showManualInput.toggle()
                        } label: {
                            Text(showManualInput ? "Hide manual pairing link" : "Enter pairing link manually")
                                .font(.body.weight(.medium))
                                .frame(maxWidth: .infinity)
                        }
                        .buttonStyle(.bordered)
                        .controlSize(.large)
                    }

                    if showManualInput || viewModel.pairingError != nil {
                        VStack(alignment: .leading, spacing: 10) {
                            Text("Paste a shelf://inbox?url=...#token=... or https://...#token=... link from your desktop Shelf.")
                                .font(.footnote)
                                .foregroundStyle(ShelfPalette.onSurfaceVariant)

                            TextField("shelf://inbox?url=...", text: $viewModel.pairingInput, axis: .vertical)
                                .textInputAutocapitalization(.never)
                                .autocorrectionDisabled()
                                .lineLimit(2...4)
                                .padding(12)
                                .shelfCardChrome(cornerRadius: 10)

                            if let error = viewModel.pairingError {
                                Text(error)
                                    .font(.footnote)
                                    .foregroundStyle(ShelfPalette.error)
                            }

                            Button {
                                Task { await viewModel.pair(rawInput: viewModel.pairingInput) }
                            } label: {
                                if viewModel.pairingBusy {
                                    ProgressView()
                                        .tint(ShelfPalette.onPrimary)
                                        .frame(maxWidth: .infinity)
                                } else {
                                    Text("Connect")
                                        .font(.body.weight(.semibold))
                                        .foregroundStyle(ShelfPalette.onPrimary)
                                        .frame(maxWidth: .infinity)
                                }
                            }
                            .buttonStyle(.borderedProminent)
                            .controlSize(.large)
                            .tint(ShelfPalette.primary)
                            .disabled(viewModel.pairingBusy || viewModel.pairingInput.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                        }
                        .padding(14)
                        .shelfCardChrome(cornerRadius: 12, backgroundColor: ShelfPalette.surfaceLow)
                    }

                    VStack(alignment: .leading, spacing: 6) {
                        Text("Your pairing token stays exclusively in the iOS Keychain on this device and never syncs to iCloud.")
                            .font(.footnote)
                            .foregroundStyle(ShelfPalette.onSurfaceVariant)
                    }
                    .padding(.top, 8)
                }
                .padding(20)
                .frame(maxWidth: 520, alignment: .leading)
                .frame(maxWidth: .infinity)
            }
            .background(ShelfPalette.background)
            .sheet(isPresented: $showQrScanner) {
                QrScannerSheet(viewModel: viewModel)
            }
            .pairingConfirmationAlert(viewModel: viewModel)
        }
    }
}

struct PairingConfirmationAlertModifier: ViewModifier {
    @Bindable var viewModel: ShelfViewModel

    func body(content: Content) -> some View {
        let request = viewModel.pendingPairingConfirmation
        content.alert(
            request?.existingHost == nil ? "Connect to Shelf host?" : "Replace current pairing?",
            isPresented: Binding(
                get: { viewModel.pendingPairingConfirmation != nil },
                set: { presented in
                    if !presented { viewModel.cancelPendingPairing() }
                }
            ),
            presenting: request
        ) { req in
            Button(req.existingHost == nil ? "Connect" : "Replace pairing") {
                let confirmed = req
                Task { await viewModel.confirmPendingPairing(confirmed) }
            }
            Button("Cancel", role: .cancel) {
                viewModel.cancelPendingPairing()
            }
        } message: { req in
            let targetName = req.targetHost.displayName == "Your computer" ? "your computer" : req.targetHost.displayName
            if let existing = req.existingHost {
                let existingName = existing.displayName == "Your computer" ? "your computer" : existing.displayName
                Text("Connect to \(targetName) (\(req.targetHost.rawAddress)) and replace your current pairing with \(existingName)?")
            } else {
                Text("Connect this device to \(targetName) (\(req.targetHost.rawAddress))?")
            }
        }
    }
}

extension View {
    func pairingConfirmationAlert(viewModel: ShelfViewModel) -> some View {
        modifier(PairingConfirmationAlertModifier(viewModel: viewModel))
    }
}
