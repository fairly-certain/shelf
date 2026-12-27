import CoreGraphics
import Foundation
import ImageIO
import UniformTypeIdentifiers
#if canImport(UIKit)
import UIKit
#endif

public enum ImageTranscoderError: Error, Equatable, LocalizedError {
    case invalidImageData
    case encodeFailed
    case exceedsMaxBytes(actual: Int, limit: Int)
    case inputTooLarge(actual: Int64, limit: Int64)

    public var errorDescription: String? {
        switch self {
        case .invalidImageData:
            return "Couldn't read that image."
        case .encodeFailed:
            return "Couldn't prepare that image for upload."
        case let .exceedsMaxBytes(actual, limit):
            return "Image is too large (\(actual) bytes; limit is \(limit) bytes)."
        case let .inputTooLarge(actual, limit):
            return "That image is too large to share (\(actual) bytes; limit is \(limit) bytes)."
        }
    }
}

public struct TranscodedImage: Sendable, Equatable {
    public let data: Data
    public let mime: String
    public let width: Int
    public let height: Int
    public let filename: String
}

/// Bounded `ImageIO` EXIF-aware downsampler and JPEG encoder.
///
/// Decodes straight to the target pixel budget via `CGImageSourceCreateThumbnailAtIndex`,
/// avoiding full-resolution bitmap allocations in RAM.
public enum ImageTranscoder {
    public static let defaultMaxDimension = 2048
    public static let defaultMaxBytes = 16 * 1024 * 1024
    public static let defaultPreviewMaxDimension = 480

    public static func transcodeToJPEG(
        _ inputData: Data,
        maxDimension: Int = defaultMaxDimension,
        maxBytes: Int = defaultMaxBytes,
        filenameBase: String = "photo"
    ) throws -> TranscodedImage {
        guard !inputData.isEmpty,
              let source = CGImageSourceCreateWithData(inputData as CFData, [
                kCGImageSourceShouldCache: false,
              ] as CFDictionary),
              CGImageSourceGetCount(source) > 0
        else {
            throw ImageTranscoderError.invalidImageData
        }

        return try encodeThumbnail(
            from: source,
            filenameBase: filenameBase,
            maxDimension: maxDimension,
            maxBytes: maxBytes
        )
    }

    /// Downsamples and encodes an image directly from disk without loading the full raw file into RAM.
    public static func transcodeFileToJPEG(
        at url: URL,
        filenameBase: String = "photo",
        maxDimension: Int = defaultMaxDimension,
        maxBytes: Int = defaultMaxBytes
    ) throws -> TranscodedImage {
        guard let source = CGImageSourceCreateWithURL(url as CFURL, [
            kCGImageSourceShouldCache: false,
        ] as CFDictionary),
              CGImageSourceGetCount(source) > 0
        else {
            throw ImageTranscoderError.invalidImageData
        }

        return try encodeThumbnail(
            from: source,
            filenameBase: filenameBase,
            maxDimension: maxDimension,
            maxBytes: maxBytes
        )
    }

    #if canImport(UIKit)
    /// Builds a lightweight EXIF-oriented preview thumbnail directly from disk.
    public static func thumbnailPreviewFromFile(
        at url: URL,
        maxDimension: Int = defaultPreviewMaxDimension
    ) -> UIImage? {
        guard let source = CGImageSourceCreateWithURL(url as CFURL, [
            kCGImageSourceShouldCache: false,
        ] as CFDictionary),
              CGImageSourceGetCount(source) > 0
        else {
            return nil
        }

        let targetMaxDim = max(32, maxDimension)
        let thumbnailOptions: [CFString: Any] = [
            kCGImageSourceCreateThumbnailFromImageAlways: true,
            kCGImageSourceShouldCacheImmediately: true,
            kCGImageSourceCreateThumbnailWithTransform: true,
            kCGImageSourceThumbnailMaxPixelSize: targetMaxDim,
        ]

        guard let cgImage = CGImageSourceCreateThumbnailAtIndex(
            source,
            0,
            thumbnailOptions as CFDictionary
        ) else {
            return nil
        }
        return UIImage(cgImage: cgImage)
    }
    #endif

    private static func encodeThumbnail(
        from source: CGImageSource,
        filenameBase: String,
        maxDimension: Int,
        maxBytes: Int
    ) throws -> TranscodedImage {
        let targetMaxDim = max(64, maxDimension)
        let thumbnailOptions: [CFString: Any] = [
            kCGImageSourceCreateThumbnailFromImageAlways: true,
            kCGImageSourceShouldCacheImmediately: true,
            kCGImageSourceCreateThumbnailWithTransform: true,
            kCGImageSourceThumbnailMaxPixelSize: targetMaxDim,
        ]

        guard let cgImage = CGImageSourceCreateThumbnailAtIndex(
            source,
            0,
            thumbnailOptions as CFDictionary
        ) else {
            throw ImageTranscoderError.invalidImageData
        }

        let qualities: [CGFloat] = [0.85, 0.72, 0.58, 0.42]
        for quality in qualities {
            let encoded: Data = try autoreleasepool {
                let output = NSMutableData()
                guard let destination = CGImageDestinationCreateWithData(
                    output,
                    UTType.jpeg.identifier as CFString,
                    1,
                    nil
                ) else {
                    throw ImageTranscoderError.encodeFailed
                }
                let props: [CFString: Any] = [
                    kCGImageDestinationLossyCompressionQuality: quality,
                ]
                CGImageDestinationAddImage(destination, cgImage, props as CFDictionary)
                guard CGImageDestinationFinalize(destination) else {
                    throw ImageTranscoderError.encodeFailed
                }
                return output as Data
            }

            if encoded.count <= maxBytes {
                let sanitized = filenameBase
                    .trimmingCharacters(in: .whitespacesAndNewlines)
                    .replacingOccurrences(of: "/", with: "-")
                let stem = sanitized.isEmpty ? "photo" : sanitized
                return TranscodedImage(
                    data: encoded,
                    mime: "image/jpeg",
                    width: cgImage.width,
                    height: cgImage.height,
                    filename: "\(stem).jpg"
                )
            }
        }

        throw ImageTranscoderError.exceedsMaxBytes(actual: maxBytes + 1, limit: maxBytes)
    }
}
