import Foundation
import CoreGraphics
import CoreText
import ImageIO
import Vision

struct OcrLineResult: Codable {
    let path: String
    let text: String
    let word_count: Int
    let ms: Double
    let error: String?
}

struct WarmOutput: Codable {
    let warmed: Bool
    let ms: Double
}

func countWords(in text: String) -> Int {
    text.split { $0.isWhitespace || $0.isNewline }.count
}

func writeJSONLine<T: Encodable>(_ value: T, encoder: JSONEncoder) {
    do {
        let data = try encoder.encode(value)
        FileHandle.standardOutput.write(data)
        FileHandle.standardOutput.write(Data("\n".utf8))
        fflush(stdout)
    } catch {
        fputs("JSON encode error: \(error)\n", stderr)
        exit(1)
    }
}

func performOCR(cgImage: CGImage) throws -> String {
    let request = VNRecognizeTextRequest()
    request.recognitionLevel = .accurate
    request.usesLanguageCorrection = true
    let handler = VNImageRequestHandler(cgImage: cgImage, options: [:])
    try handler.perform([request])
    let observations = request.results ?? []
    var lines: [String] = []
    lines.reserveCapacity(observations.count)
    for obs in observations {
        if let candidate = obs.topCandidates(1).first {
            lines.append(candidate.string)
        }
    }
    return lines.joined(separator: "\n")
}

func makeWarmImage() -> CGImage? {
    let width = 128
    let height = 48
    let colorSpace = CGColorSpaceCreateDeviceRGB()
    let bitmapInfo = CGImageAlphaInfo.premultipliedLast.rawValue
    guard let ctx = CGContext(
        data: nil,
        width: width,
        height: height,
        bitsPerComponent: 8,
        bytesPerRow: width * 4,
        space: colorSpace,
        bitmapInfo: bitmapInfo
    ) else {
        return nil
    }
    ctx.setFillColor(red: 1, green: 1, blue: 1, alpha: 1)
    ctx.fill(CGRect(x: 0, y: 0, width: width, height: height))

    let font = CTFontCreateWithName("Helvetica" as CFString, 14, nil)
    let attrs: [CFString: Any] = [
        kCTFontAttributeName: font,
        kCTForegroundColorAttributeName: CGColor(red: 0, green: 0, blue: 0, alpha: 1)
    ]
    let attrString = CFAttributedStringCreate(nil, "Shelf warm 123" as CFString, attrs as CFDictionary)!
    let line = CTLineCreateWithAttributedString(attrString)
    ctx.textMatrix = .identity
    ctx.textPosition = CGPoint(x: 8, y: 18)
    CTLineDraw(line, ctx)
    return ctx.makeImage()
}

func runWarm(encoder: JSONEncoder) {
    let start = DispatchTime.now().uptimeNanoseconds
    guard let cgImage = makeWarmImage() else {
        fputs("failed to create synthetic warmup image\n", stderr)
        exit(1)
    }
    do {
        _ = try performOCR(cgImage: cgImage)
    } catch {
        fputs("Vision warmup failed: \(error.localizedDescription)\n", stderr)
        exit(1)
    }
    let ms = Double(DispatchTime.now().uptimeNanoseconds - start) / 1_000_000.0
    writeJSONLine(WarmOutput(warmed: true, ms: ms), encoder: encoder)
}

func processPath(_ path: String) -> OcrLineResult {
    let start = DispatchTime.now().uptimeNanoseconds
    let url = URL(fileURLWithPath: path)
    guard let source = CGImageSourceCreateWithURL(url as CFURL, nil),
          let cgImage = CGImageSourceCreateImageAtIndex(source, 0, nil) else {
        let ms = Double(DispatchTime.now().uptimeNanoseconds - start) / 1_000_000.0
        return OcrLineResult(path: path, text: "", word_count: 0, ms: ms, error: "failed_to_decode_image")
    }
    do {
        let text = try performOCR(cgImage: cgImage)
        let ms = Double(DispatchTime.now().uptimeNanoseconds - start) / 1_000_000.0
        return OcrLineResult(path: path, text: text, word_count: countWords(in: text), ms: ms, error: nil)
    } catch {
        let ms = Double(DispatchTime.now().uptimeNanoseconds - start) / 1_000_000.0
        return OcrLineResult(path: path, text: "", word_count: 0, ms: ms, error: error.localizedDescription)
    }
}

let encoder = JSONEncoder()
let args = Array(CommandLine.arguments.dropFirst())

if args.contains("--help") || args.contains("-h") {
    fputs("Usage: shelf-vision-ocr [--warm | <image1> [image2 ...] | < paths-on-stdin]\n", stderr)
    exit(0)
}

if args.contains("--warm") {
    runWarm(encoder: encoder)
    exit(0)
}

if !args.isEmpty {
    for path in args {
        autoreleasepool {
            writeJSONLine(processPath(path), encoder: encoder)
        }
    }
} else {
    let lineSeparators = CharacterSet(charactersIn: "\r\n")
    while let line = readLine(strippingNewline: true) {
        let trimmed = line.trimmingCharacters(in: lineSeparators)
        if trimmed.isEmpty {
            continue
        }
        autoreleasepool {
            writeJSONLine(processPath(trimmed), encoder: encoder)
        }
    }
}
