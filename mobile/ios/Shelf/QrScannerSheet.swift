import SwiftUI
import VisionKit

struct QrScannerSheet: View {
    let viewModel: ShelfViewModel
    @Environment(\.dismiss) private var dismiss
    @State private var scanError: String?

    var body: some View {
        NavigationStack {
            Group {
                if DataScannerViewController.isSupported && DataScannerViewController.isAvailable {
                    QrDataScannerRepresentable { code in
                        guard !viewModel.pairingBusy else { return }
                        dismiss()
                        Task {
                            await viewModel.pair(rawInput: code)
                        }
                    } onError: { message in
                        scanError = message
                    }
                    .ignoresSafeArea(edges: .bottom)
                } else {
                    VStack(spacing: 12) {
                        Image(systemName: "qrcode.viewfinder")
                            .font(.largeTitle)
                            .foregroundStyle(ShelfPalette.onSurfaceVariant)
                        Text("Camera scanner unavailable")
                            .font(.headline)
                            .foregroundStyle(ShelfPalette.onSurface)
                        Text("Use a physical device with camera access, or close this sheet and enter your shelf://inbox pairing link manually.")
                            .font(.body)
                            .foregroundStyle(ShelfPalette.onSurfaceVariant)
                            .multilineTextAlignment(.center)
                    }
                    .padding(24)
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
                    .background(ShelfPalette.background)
                }
            }
            .overlay(alignment: .bottom) {
                if let scanError {
                    Text(scanError)
                        .font(.footnote)
                        .foregroundStyle(ShelfPalette.onErrorContainer)
                        .padding(12)
                        .background(ShelfPalette.errorContainer, in: RoundedRectangle(cornerRadius: 10))
                        .padding(16)
                }
            }
            .navigationTitle("Scan QR code")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .topBarTrailing) {
                    Button("Close") { dismiss() }
                }
            }
        }
    }
}

private struct QrDataScannerRepresentable: UIViewControllerRepresentable {
    var onCodeScanned: (String) -> Void
    var onError: (String) -> Void

    func makeCoordinator() -> Coordinator {
        Coordinator(onCodeScanned: onCodeScanned, onError: onError)
    }

    func makeUIViewController(context: Context) -> DataScannerViewController {
        let scanner = DataScannerViewController(
            recognizedDataTypes: [.barcode(symbologies: [.qr])],
            qualityLevel: .balanced,
            recognizesMultipleItems: false,
            isHighFrameRateTrackingEnabled: false,
            isHighlightingEnabled: true
        )
        scanner.delegate = context.coordinator
        do {
            try scanner.startScanning()
        } catch {
            onError("Couldn't start the camera scanner.")
        }
        return scanner
    }

    func updateUIViewController(_ uiViewController: DataScannerViewController, context: Context) {}

    static func dismantleUIViewController(_ uiViewController: DataScannerViewController, coordinator: Coordinator) {
        uiViewController.stopScanning()
    }

    final class Coordinator: NSObject, DataScannerViewControllerDelegate {
        let onCodeScanned: (String) -> Void
        let onError: (String) -> Void
        private var didEmit = false

        init(onCodeScanned: @escaping (String) -> Void, onError: @escaping (String) -> Void) {
            self.onCodeScanned = onCodeScanned
            self.onError = onError
        }

        func dataScanner(
            _ dataScanner: DataScannerViewController,
            didAdd addedItems: [RecognizedItem],
            allItems: [RecognizedItem]
        ) {
            guard !didEmit else { return }
            for item in addedItems {
                if case let .barcode(barcode) = item,
                   let payload = barcode.payloadStringValue,
                   !payload.isEmpty
                {
                    didEmit = true
                    dataScanner.stopScanning()
                    onCodeScanned(payload)
                    return
                }
            }
        }
    }
}
