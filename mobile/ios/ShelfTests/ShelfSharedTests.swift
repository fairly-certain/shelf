import CoreGraphics
import Foundation
import ImageIO
@testable import Shelf
import ShelfMobileFFI
import UniformTypeIdentifiers
import XCTest

final class ShelfSharedTests: XCTestCase {
    func testPaletteMeetsWCAGAAContrast() {
        let dark = ShelfPalette.dark
        let light = ShelfPalette.light

        // Primary & muted text on card containers and background must be >= 4.5:1.
        XCTAssertGreaterThanOrEqual(
            ShelfPalette.contrastRatio(foreground: dark.onSurface, background: dark.surfaceContainer),
            4.5
        )
        XCTAssertGreaterThanOrEqual(
            ShelfPalette.contrastRatio(foreground: dark.onSurfaceVariant, background: dark.surfaceContainer),
            4.5
        )
        XCTAssertGreaterThanOrEqual(
            ShelfPalette.contrastRatio(foreground: dark.onSurface, background: dark.background),
            4.5
        )
        XCTAssertGreaterThanOrEqual(
            ShelfPalette.contrastRatio(foreground: light.onSurface, background: light.surfaceContainer),
            4.5
        )
        XCTAssertGreaterThanOrEqual(
            ShelfPalette.contrastRatio(foreground: light.onSurfaceVariant, background: light.surfaceContainer),
            4.5
        )
        XCTAssertGreaterThanOrEqual(
            ShelfPalette.contrastRatio(foreground: light.onSurface, background: light.background),
            4.5
        )
        XCTAssertGreaterThanOrEqual(
            ShelfPalette.contrastRatio(foreground: light.onPrimary, background: light.primary),
            4.5
        )
        XCTAssertGreaterThanOrEqual(
            ShelfPalette.contrastRatio(foreground: dark.onPrimary, background: dark.primary),
            4.5
        )
    }

    func testParsePairingInputDirectDeepLinkAndHostileRejection() throws {
        let direct = try parsePairingInput(
            raw: "https://shelf-host.example.ts.net:8445#token=shf_fake12345",
            allowLoopbackHttp: false
        )
        XCTAssertEqual(direct.baseUrl, "https://shelf-host.example.ts.net:8445")
        XCTAssertEqual(direct.token, "shf_fake12345")

        let deepLink = try parsePairingInput(
            raw: "shelf://inbox?url=https%3A%2F%2Fshelf-host.example.ts.net%3A8445#token=shf_fake67890",
            allowLoopbackHttp: false
        )
        XCTAssertEqual(deepLink.baseUrl, "https://shelf-host.example.ts.net:8445")
        XCTAssertEqual(deepLink.token, "shf_fake67890")

        // Plain HTTP to non-loopback must always be rejected.
        XCTAssertThrowsError(
            try parsePairingInput(
                raw: "http://shelf-host.example.ts.net:8445#token=shf_fake12345",
                allowLoopbackHttp: true
            )
        )

        // Loopback HTTP allowed only when explicitly opted in (Debug builds).
        XCTAssertThrowsError(
            try parsePairingInput(
                raw: "http://127.0.0.1:8445#token=shf_fake12345",
                allowLoopbackHttp: false
            )
        )
        let loopback = try parsePairingInput(
            raw: "http://127.0.0.1:8445#token=shf_fake12345",
            allowLoopbackHttp: true
        )
        XCTAssertEqual(loopback.baseUrl, "http://127.0.0.1:8445")

        // Hostile / invalid scheme & missing token rejected.
        XCTAssertThrowsError(
            try parsePairingInput(
                raw: "javascript:alert(1)#token=shf_fake12345",
                allowLoopbackHttp: true
            )
        )
        XCTAssertThrowsError(
            try parsePairingInput(
                raw: "shelf://other?url=https%3A%2F%2Fshelf-host.example.ts.net#token=shf_fake12345",
                allowLoopbackHttp: false
            )
        )
        XCTAssertThrowsError(
            try parsePairingInput(
                raw: "https://shelf-host.example.ts.net:8445",
                allowLoopbackHttp: false
            )
        )
    }

    func testClipboardGuardEchoUndoAndClockRollback() {
        let guardHandle = ClipboardGuardHandle()
        let board = LocalBoardSnapshot(
            isSensitive: false,
            timestampMs: 10_000,
            isFromShelf: false,
            currentText: "previous text",
            isBoardReadable: true
        )

        guardHandle.commitAppliedWrite(
            itemId: "item-1",
            text: "from shelf",
            board: board,
            nowMs: 10_000
        )
        XCTAssertTrue(guardHandle.isRecentEcho(text: "from shelf", nowMs: 11_000))
        XCTAssertTrue(guardHandle.canOfferUndo())

        // Clock rollback should not crash or lose echo safety unexpectedly.
        XCTAssertFalse(guardHandle.isRecentEcho(text: "unrelated", nowMs: 5_000))

        let restored = guardHandle.consumeUndoText(
            currentBoardText: "from shelf",
            currentBoardIsFromShelf: true,
            nowMs: 12_000
        )
        XCTAssertEqual(restored, "previous text")
        XCTAssertFalse(guardHandle.canOfferUndo())
    }

    func testRecentClipsCacheCapScopingAndBackupExclusion() throws {
        let tempDir = FileManager.default.temporaryDirectory
            .appendingPathComponent("shelf-cache-test-\(UUID().uuidString)", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: tempDir) }

        let cacheFile = tempDir.appendingPathComponent("recent_clips_v1.json")
        let cache = RecentClipsCache(fileURL: cacheFile)
        var entries = (0..<40).map { idx in
            CachedClipSummary(
                id: "id-\(idx)",
                shortId: "s\(idx)",
                kind: "text",
                title: "Clip \(idx)",
                previewText: String(repeating: "x", count: 400),
                sourceLabel: "MacBook",
                isAgent: idx.isMultiple(of: 2),
                isSaved: idx == 0,
                updatedAtMs: Int64(1_000 + idx)
            )
        }
        entries.insert(
            CachedClipSummary(
                id: "file-excluded",
                shortId: "f0",
                kind: "file",
                title: "Secret.pdf",
                previewText: "Secret.pdf",
                sourceLabel: "MacBook",
                isAgent: false,
                isSaved: false,
                updatedAtMs: 9_999
            ),
            at: 0
        )
        cache.save(entries, forBaseUrl: "https://host-a.example.ts.net:8445")

        let loaded = cache.load(forBaseUrl: "https://host-a.example.ts.net:8445")
        XCTAssertEqual(loaded.count, RecentClipsCache.maxEntries)
        XCTAssertEqual(loaded.first?.id, "id-0")
        XCTAssertEqual(loaded.first?.previewText.count, 160)
        XCTAssertFalse(loaded.contains { $0.kind == "file" })

        // Different host must never see host A's cached clips.
        XCTAssertTrue(cache.load(forBaseUrl: "https://host-b.example.ts.net:8445").isEmpty)

        // Cache file and newly created parent dir must be excluded from backup.
        let fileValues = try cacheFile.resourceValues(forKeys: [.isExcludedFromBackupKey])
        XCTAssertEqual(fileValues.isExcludedFromBackup, true)
        let dirValues = try tempDir.resourceValues(forKeys: [.isExcludedFromBackupKey])
        XCTAssertEqual(dirValues.isExcludedFromBackup, true)

        cache.clear()
        XCTAssertTrue(cache.load(forBaseUrl: "https://host-a.example.ts.net:8445").isEmpty)
    }

    func testImageTranscoderDownsamplesBoundedJPEG() throws {
        let width = 3000
        let height = 2000
        let colorSpace = CGColorSpace(name: CGColorSpace.sRGB)!
        guard let ctx = CGContext(
            data: nil,
            width: width,
            height: height,
            bitsPerComponent: 8,
            bytesPerRow: width * 4,
            space: colorSpace,
            bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
        ) else {
            XCTFail("Failed to allocate CGContext")
            return
        }
        ctx.setFillColor(CGColor(colorSpace: colorSpace, components: [0.1, 0.3, 0.6, 1.0])!)
        ctx.fill(CGRect(x: 0, y: 0, width: width, height: height))
        guard let cgImage = ctx.makeImage() else {
            XCTFail("Failed to create CGImage")
            return
        }
        let pngData = NSMutableData()
        guard let dest = CGImageDestinationCreateWithData(
            pngData,
            UTType.png.identifier as CFString,
            1,
            nil
        ) else {
            XCTFail("Failed to create CGImageDestination")
            return
        }
        CGImageDestinationAddImage(dest, cgImage, nil)
        XCTAssertTrue(CGImageDestinationFinalize(dest))

        let result = try ImageTranscoder.transcodeToJPEG(
            pngData as Data,
            maxDimension: 1024,
            maxBytes: 512 * 1024,
            filenameBase: "snap/test"
        )
        XCTAssertEqual(result.mime, "image/jpeg")
        XCTAssertEqual(result.filename, "snap-test.jpg")
        XCTAssertLessThanOrEqual(max(result.width, result.height), 1024)
        XCTAssertLessThanOrEqual(result.data.count, 512 * 1024)
        XCTAssertGreaterThan(result.data.count, 0)
    }

    func testTriggerAndListenerFormatters() {
        let one = [TriggerListenerInfo(name: "claude", actions: ["ask_agent"])]
        let two = [
            TriggerListenerInfo(name: "claude", actions: ["ask_agent"]),
            TriggerListenerInfo(name: "codex", actions: []),
        ]
        XCTAssertEqual(
            formatTriggerSentMessage(listeners: one, count: 1),
            "Trigger saved. claude is listening"
        )
        XCTAssertEqual(
            formatTriggerSentMessage(listeners: two, count: 2),
            "Trigger saved. claude and codex are listening"
        )
        XCTAssertEqual(
            formatTriggerSentMessage(listeners: [], count: 0),
            "Trigger saved. Listener status unavailable."
        )
        XCTAssertEqual(formatAgentListenersSummary(state: .unknown), "Not checked")
        XCTAssertEqual(
            formatAgentListenersSummary(state: .unavailable(detail: "offline")),
            "Unavailable"
        )
        XCTAssertEqual(
            formatAgentListenersSummary(state: .loaded(listeners: [], stale: false)),
            "None"
        )
        XCTAssertEqual(
            formatAgentListenersSummary(state: .loaded(listeners: one, stale: false)),
            "claude"
        )
        XCTAssertEqual(
            formatAgentListenersSummary(state: .loaded(listeners: two, stale: true)),
            "claude +1 (offline)"
        )
    }

    func testKeychainStoreRoundTripOnAdHocSignedHost() throws {
        let store = KeychainStore(
            service: "dev.fairlycertain.shelf.tests.\(UUID().uuidString)",
            account: "bearer-token"
        )
        defer { try? store.deleteToken() }

        XCTAssertNil(try store.loadToken())
        try store.saveToken("shf_test_roundtrip_1")
        XCTAssertEqual(try store.loadToken(), "shf_test_roundtrip_1")
        try store.saveToken("shf_test_roundtrip_2")
        XCTAssertEqual(try store.loadToken(), "shf_test_roundtrip_2")
        try store.deleteToken()
        XCTAssertNil(try store.loadToken())
    }
}
