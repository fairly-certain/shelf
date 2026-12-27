import Foundation
import ShelfMobileFFI
import XCTest

final class WireContractGoldenTests: XCTestCase {
    private static let expectedFiles: [String] = [
        "handoff.json",
        "item_handful.json",
        "item_text.json",
        "me.json",
        "now.json",
        "post_batch_handful.json",
        "post_clip.json",
        "search.json",
        "sse_events.json",
        "trigger_delivered.json",
        "trigger_no_listener.json",
    ]

    private func contractsDirectory() throws -> URL {
        if let env = ProcessInfo.processInfo.environment["SHELF_CONTRACTS_DIR"],
           !env.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
        {
            return URL(fileURLWithPath: env, isDirectory: true)
        }
        // mobile/ios/ShelfTests/WireContractGoldenTests.swift -> ../../../contracts/inbox-v2
        let thisFile = URL(fileURLWithPath: #filePath)
        return thisFile
            .deletingLastPathComponent() // ShelfTests
            .deletingLastPathComponent() // ios
            .deletingLastPathComponent() // mobile
            .deletingLastPathComponent() // repo root
            .appendingPathComponent("contracts/inbox-v2", isDirectory: true)
    }

    private func loadContract(_ filename: String) throws -> String {
        let dir = try contractsDirectory()
        let url = dir.appendingPathComponent(filename)
        return try String(contentsOf: url, encoding: .utf8)
    }

    func testAllElevenContractFilesPresent() throws {
        let dir = try contractsDirectory()
        let contents = try FileManager.default
            .contentsOfDirectory(atPath: dir.path)
            .filter { $0.hasSuffix(".json") }
            .sorted()
        XCTAssertEqual(contents, Self.expectedFiles)
    }

    func testMeContract() throws {
        let me = try parseMeResponseJson(json: try loadContract("me.json"))
        XCTAssertEqual(me.device, "Contract Phone")
        XCTAssertEqual(me.scope, "read-write")
        XCTAssertEqual(me.maxAgeSecs, 86_400)
        XCTAssertTrue(me.capabilities.contains("handoff:offer"))
        XCTAssertEqual(me.triggerListeners?.count, 1)
        XCTAssertEqual(me.triggerListeners?.first?.name, "Contract Agent")
    }

    func testNowContract() throws {
        let now = try parseNowResponseJson(json: try loadContract("now.json"))
        XCTAssertEqual(now.device, "Contract Phone")
        XCTAssertEqual(now.scope, "read-write")
        XCTAssertEqual(now.item?.id, "019b5786-a300-70ac-bfdc-9dbf084c5b70")
        XCTAssertEqual(now.item?.previewText, "hello golden world")
        XCTAssertEqual(now.item?.text, "hello golden world")
        XCTAssertEqual(now.item?.site, "example.com")
    }

    func testSearchContract() throws {
        let search = try parseSearchResponseJson(json: try loadContract("search.json"))
        XCTAssertEqual(search.count, 1)
        XCTAssertFalse(search.hasMore)
        XCTAssertNil(search.nextCursor)
        XCTAssertEqual(search.items.count, 1)
        XCTAssertEqual(search.items.first?.matchSource, "exact")
    }

    func testItemTextContract() throws {
        let item = try parseInboxItemJson(json: try loadContract("item_text.json"))
        XCTAssertEqual(item.id, "019b5786-a300-70ac-bfdc-9dbf084c5b70")
        XCTAssertEqual(item.shortId, "019b5786-a30")
        XCTAssertEqual(item.kind, "text")
        XCTAssertEqual(item.mime, "text/plain")
        XCTAssertEqual(item.byteSize, 18)
        XCTAssertEqual(item.title, "Golden note")
        XCTAssertEqual(item.sourceUrl, "https://example.com/golden")
        XCTAssertEqual(item.actor?.kind, "human")
        XCTAssertEqual(item.actor?.name, "Contract Phone")
        XCTAssertFalse(item.truncated)
    }

    func testItemHandfulContract() throws {
        let item = try parseInboxItemJson(json: try loadContract("item_handful.json"))
        XCTAssertTrue(isHandfulItem(item: item))
        XCTAssertEqual(item.handfulMembers.count, 2)
        XCTAssertEqual(item.handfulMembers[0].role, "log")
        XCTAssertEqual(item.handfulMembers[0].status, "ok")
        XCTAssertEqual(item.handfulMembers[0].item?.previewText, "golden log entry")
        XCTAssertEqual(item.handfulMembers[1].role, "note")
        XCTAssertEqual(item.handfulMembers[1].status, "missing")
        XCTAssertNil(item.handfulMembers[1].item)
        XCTAssertEqual(formatHandfulSubtitle(item: item), "2 clips · log, note")
    }

    func testPostClipContract() throws {
        let resp = try parsePostClipResponseJson(json: try loadContract("post_clip.json"))
        XCTAssertFalse(resp.deduplicated)
        XCTAssertFalse(resp.listenerNotified)
        XCTAssertEqual(resp.id, "019b5786-a300-70ac-bfdc-9dbf084c5b70")
        XCTAssertEqual(resp.item?.title, "Golden note")
        XCTAssertEqual(resp.byteSize, 18)
    }

    func testPostBatchHandfulContract() throws {
        let ids = try parseBatchClipResponseJson(json: try loadContract("post_batch_handful.json"))
        XCTAssertEqual(ids.count, 2)
        XCTAssertEqual(ids[0], "019b5786-a6e8-707b-b395-edd6a2925b0e")
        XCTAssertEqual(ids[1], "019b5786-a6e8-771e-8957-b14b52f679ce")
    }

    func testHandoffContract() throws {
        let offer = try parseHandoffOfferJson(json: try loadContract("handoff.json"))
        XCTAssertEqual(offer.offerId, "off_e8890ff7392f")
        XCTAssertEqual(offer.itemId, "019b5786-a300-70ac-bfdc-9dbf084c5b70")
        XCTAssertEqual(offer.fromDevice, "Contract Phone")
        XCTAssertEqual(offer.toDevice, "MacBook")
        XCTAssertEqual(offer.status, "offered")
        XCTAssertEqual(offer.expiresAtMs - offer.createdAtMs, 300_000)
    }

    func testTriggerDeliveredAndNoListenerContracts() throws {
        let delivered = try parseTriggerResponseJson(json: try loadContract("trigger_delivered.json"))
        XCTAssertTrue(delivered.recorded)
        XCTAssertEqual(delivered.activeListenerCount, 1)
        XCTAssertEqual(delivered.activeListeners.first?.name, "Contract Agent")

        let noListener = try parseTriggerResponseJson(json: try loadContract("trigger_no_listener.json"))
        XCTAssertFalse(noListener.recorded)
        XCTAssertEqual(noListener.activeListenerCount, 0)
        XCTAssertTrue(noListener.activeListeners.isEmpty)
    }

    func testSseEventsContract() throws {
        struct RawSseFrame: Decodable {
            let event: String?
            let id: String?
            let data: String
        }
        let raw = try loadContract("sse_events.json")
        let frames = try JSONDecoder().decode([RawSseFrame].self, from: Data(raw.utf8))
        XCTAssertEqual(frames.count, 5)

        let events = try frames.compactMap { frame in
            try parseSseEventJson(
                eventType: frame.event,
                sseId: frame.id,
                data: frame.data
            )
        }
        XCTAssertEqual(events.count, 5)
        XCTAssertEqual(events[0].eventType, "stored")
        XCTAssertEqual(events[0].seq, 1)
        XCTAssertEqual(events[1].eventType, "used")
        XCTAssertEqual(events[1].seq, 10)
        XCTAssertEqual(events[2].eventType, "erased")
        XCTAssertEqual(events[2].seq, 11)
        XCTAssertEqual(events[3].eventType, "handoff_offered")
        XCTAssertEqual(events[3].seq, 9)
        XCTAssertEqual(events[4].eventType, "reset")
        XCTAssertEqual(events[4].currentSeq, 0)
    }
}
