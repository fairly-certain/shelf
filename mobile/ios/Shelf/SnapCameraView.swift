import ImageIO
import PhotosUI
import SwiftUI
import UIKit

/// Camera / photo capture sheet with explicit **Retake** and **Send** confirmation before upload.
struct SnapCameraView: View {
    let viewModel: ShelfViewModel
    @Environment(\.dismiss) private var dismiss

    @State private var capturedData: Data?
    @State private var previewImage: UIImage?
    @State private var decodingPreview = false
    @State private var selectedPhotoItem: PhotosPickerItem?
    @State private var showCameraPicker = false
    @State private var sending = false

    private var cameraAvailable: Bool {
        UIImagePickerController.isSourceTypeAvailable(.camera)
    }

    var body: some View {
        NavigationStack {
            VStack(spacing: 20) {
                if capturedData != nil {
                    Group {
                        if let previewImage {
                            Image(uiImage: previewImage)
                                .resizable()
                                .aspectRatio(contentMode: .fit)
                                .frame(maxWidth: .infinity, maxHeight: .infinity)
                                .clipShape(RoundedRectangle(cornerRadius: 12, style: .continuous))
                        } else if decodingPreview {
                            ProgressView()
                                .tint(ShelfPalette.primary)
                                .frame(maxWidth: .infinity, maxHeight: .infinity)
                        } else {
                            ContentUnavailableView(
                                "Preview unavailable",
                                systemImage: "photo",
                                description: Text("Couldn't decode that image. Try another photo.")
                            )
                        }
                    }
                    .padding(.horizontal, 16)

                    HStack(spacing: 12) {
                        Button {
                            self.capturedData = nil
                            self.previewImage = nil
                            self.selectedPhotoItem = nil
                            if cameraAvailable {
                                showCameraPicker = true
                            }
                        } label: {
                            Text("Retake")
                                .frame(maxWidth: .infinity)
                        }
                        .buttonStyle(.bordered)
                        .controlSize(.large)
                        .disabled(sending)

                        Button {
                            guard let dataToSend = capturedData else { return }
                            sending = true
                            Task {
                                await viewModel.snapAndSendImage(dataToSend)
                                sending = false
                                dismiss()
                            }
                        } label: {
                            if sending {
                                ProgressView()
                                    .tint(ShelfPalette.onPrimary)
                                    .frame(maxWidth: .infinity)
                            } else {
                                Text("Send")
                                    .font(.body.weight(.semibold))
                                    .foregroundStyle(ShelfPalette.onPrimary)
                                    .frame(maxWidth: .infinity)
                            }
                        }
                        .buttonStyle(.borderedProminent)
                        .controlSize(.large)
                        .tint(ShelfPalette.primary)
                        .disabled(sending || capturedData == nil)
                    }
                    .padding(.horizontal, 16)
                    .padding(.bottom, 16)
                } else {
                    Spacer()

                    Image(systemName: "camera")
                        .font(.largeTitle)
                        .foregroundStyle(ShelfPalette.onSurfaceVariant)

                    Text("Snap a photo or choose one from your library to send to \(viewModel.hostLabelInSentence).")
                        .font(.body)
                        .foregroundStyle(ShelfPalette.onSurfaceVariant)
                        .multilineTextAlignment(.center)
                        .padding(.horizontal, 32)

                    VStack(spacing: 12) {
                        if cameraAvailable {
                            Button {
                                showCameraPicker = true
                            } label: {
                                Label("Take photo", systemImage: "camera")
                                    .font(.body.weight(.semibold))
                                    .foregroundStyle(ShelfPalette.onPrimary)
                                    .frame(maxWidth: .infinity)
                            }
                            .buttonStyle(.borderedProminent)
                            .controlSize(.large)
                            .tint(ShelfPalette.primary)
                        }

                        PhotosPicker(selection: $selectedPhotoItem, matching: .images) {
                            Label("Choose from library", systemImage: "photo.on.rectangle")
                                .font(.body.weight(.medium))
                                .frame(maxWidth: .infinity)
                        }
                        .buttonStyle(.bordered)
                        .controlSize(.large)
                    }
                    .padding(.horizontal, 24)

                    Spacer()
                }
            }
            .background(ShelfPalette.background)
            .navigationTitle("Snap photo")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .topBarTrailing) {
                    Button("Cancel") { dismiss() }
                }
            }
            .sheet(isPresented: $showCameraPicker) {
                CameraPickerRepresentable { data in
                    setCapturedData(data)
                }
                .ignoresSafeArea()
            }
            .onChange(of: selectedPhotoItem) { _, newItem in
                guard let newItem else { return }
                Task {
                    if let data = try? await newItem.loadTransferable(type: Data.self) {
                        setCapturedData(data)
                    }
                }
            }
        }
    }

    private func setCapturedData(_ data: Data) {
        capturedData = data
        previewImage = nil
        decodingPreview = true
        Task {
            let decoded = await Self.decodePreviewThumbnail(from: data)
            guard capturedData == data else { return }
            previewImage = decoded
            decodingPreview = false
        }
    }

    private static func decodePreviewThumbnail(from data: Data) async -> UIImage? {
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
                kCGImageSourceThumbnailMaxPixelSize: 1600,
            ]
            guard let cgImage = CGImageSourceCreateThumbnailAtIndex(source, 0, opts as CFDictionary) else {
                return nil
            }
            return UIImage(cgImage: cgImage)
        }.value
    }
}

private struct CameraPickerRepresentable: UIViewControllerRepresentable {
    var onImagePicked: (Data) -> Void
    @Environment(\.dismiss) private var dismiss

    func makeCoordinator() -> Coordinator {
        Coordinator(onImagePicked: onImagePicked, dismiss: dismiss)
    }

    func makeUIViewController(context: Context) -> UIImagePickerController {
        let picker = UIImagePickerController()
        picker.sourceType = .camera
        picker.delegate = context.coordinator
        return picker
    }

    func updateUIViewController(_ uiViewController: UIImagePickerController, context: Context) {}

    final class Coordinator: NSObject, UINavigationControllerDelegate, UIImagePickerControllerDelegate {
        let onImagePicked: (Data) -> Void
        let dismiss: DismissAction

        init(onImagePicked: @escaping (Data) -> Void, dismiss: DismissAction) {
            self.onImagePicked = onImagePicked
            self.dismiss = dismiss
        }

        func imagePickerController(
            _ picker: UIImagePickerController,
            didFinishPickingMediaWithInfo info: [UIImagePickerController.InfoKey: Any]
        ) {
            let capturedImage = info[.originalImage] as? UIImage
            dismiss()
            guard let capturedImage else { return }
            Task.detached(priority: .userInitiated) { [onImagePicked] in
                guard let data = capturedImage.jpegData(compressionQuality: 0.9) else { return }
                await MainActor.run {
                    onImagePicked(data)
                }
            }
        }

        func imagePickerControllerDidCancel(_ picker: UIImagePickerController) {
            dismiss()
        }
    }
}
