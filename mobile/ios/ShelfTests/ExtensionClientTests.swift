import Foundation
@testable import Shelf
import XCTest

private final class StubURLProtocol: URLProtocol, @unchecked Sendable {
    nonisolated(unsafe) static var handler: ((URLRequest) throws -> (HTTPURLResponse, Data))?
    nonisolated(unsafe) static var chunkHandler: ((URLRequest) throws -> (HTTPURLResponse, [Data]))?
    nonisolated(unsafe) static var redirectHandler: ((URLRequest) -> (HTTPURLResponse, URLRequest)?)?
    nonisolated(unsafe) static var requestedURLs: [URL] = []

    override class func canInit(with request: URLRequest) -> Bool {
        true
    }

    override class func canonicalRequest(for request: URLRequest) -> URLRequest {
        request
    }

    override func startLoading() {
        if let url = request.url {
            Self.requestedURLs.append(url)
        }
        if let redirectHandler = Self.redirectHandler,
           let (redirectResponse, nextRequest) = redirectHandler(request)
        {
            client?.urlProtocol(self, wasRedirectedTo: nextRequest, redirectResponse: redirectResponse)
            client?.urlProtocol(self, didReceive: redirectResponse, cacheStoragePolicy: .notAllowed)
            client?.urlProtocolDidFinishLoading(self)
            return
        }
        if let chunkHandler = Self.chunkHandler {
            do {
                let (response, chunks) = try chunkHandler(request)
                client?.urlProtocol(self, didReceive: response, cacheStoragePolicy: .notAllowed)
                for chunk in chunks {
                    client?.urlProtocol(self, didLoad: chunk)
                }
                client?.urlProtocolDidFinishLoading(self)
            } catch {
                client?.urlProtocol(self, didFailWithError: error)
            }
            return
        }
        guard let handler = Self.handler else {
            client?.urlProtocol(self, didFailWithError: URLError(.badServerResponse))
            return
        }
        do {
            let (response, data) = try handler(request)
            client?.urlProtocol(self, didReceive: response, cacheStoragePolicy: .notAllowed)
            client?.urlProtocol(self, didLoad: data)
            client?.urlProtocolDidFinishLoading(self)
        } catch {
            client?.urlProtocol(self, didFailWithError: error)
        }
    }

    override func stopLoading() {}
}

private final class StubBundle: Bundle, @unchecked Sendable {
    private let overrides: [String: Any]

    init(overrides: [String: Any]) {
        self.overrides = overrides
        super.init()
    }

    override func object(forInfoDictionaryKey key: String) -> Any? {
        overrides[key]
    }
}

final class ExtensionClientTests: XCTestCase {
    private func contractsDirectory() throws -> URL {
        if let env = ProcessInfo.processInfo.environment["SHELF_CONTRACTS_DIR"],
           !env.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
        {
            return URL(fileURLWithPath: env, isDirectory: true)
        }
        let thisFile = URL(fileURLWithPath: #filePath)
        return thisFile
            .deletingLastPathComponent() // ShelfTests
            .deletingLastPathComponent() // ios
            .deletingLastPathComponent() // mobile
            .deletingLastPathComponent() // repo root
            .appendingPathComponent("contracts/inbox-v2", isDirectory: true)
    }

    private func loadContractData(_ filename: String) throws -> Data {
        try Data(contentsOf: contractsDirectory().appendingPathComponent(filename))
    }

    func testValidateBaseURLRejectsHostileInputs() throws {
        let validHTTPS = try ExtensionInboxClient.validateBaseURL(
            "https://shelf-host.example.ts.net:8445/",
            allowLoopbackHttp: false
        )
        XCTAssertEqual(validHTTPS.absoluteString, "https://shelf-host.example.ts.net:8445")

        // Non-HTTPS rejected in release mode (and for non-loopback even when loopback HTTP is allowed).
        XCTAssertThrowsError(
            try ExtensionInboxClient.validateBaseURL("http://127.0.0.1:8445", allowLoopbackHttp: false)
        )
        XCTAssertThrowsError(
            try ExtensionInboxClient.validateBaseURL("http://shelf-host.example.ts.net:8445", allowLoopbackHttp: true)
        )

        // Loopback HTTP allowed strictly when opted in.
        let validLoopback = try ExtensionInboxClient.validateBaseURL("http://localhost:8445", allowLoopbackHttp: true)
        XCTAssertEqual(validLoopback.absoluteString, "http://localhost:8445")

        // Userinfo, query, fragment, and control chars rejected.
        XCTAssertThrowsError(
            try ExtensionInboxClient.validateBaseURL("https://user:pass@shelf-host.example.ts.net:8445", allowLoopbackHttp: false)
        )
        XCTAssertThrowsError(
            try ExtensionInboxClient.validateBaseURL("https://@shelf-host.example.ts.net:8445", allowLoopbackHttp: false)
        )
        XCTAssertThrowsError(
            try ExtensionInboxClient.validateBaseURL("https://shelf-host.example.ts.net:8445?token=shf_x", allowLoopbackHttp: false)
        )
        XCTAssertThrowsError(
            try ExtensionInboxClient.validateBaseURL("https://shelf-host.example.ts.net:8445#frag", allowLoopbackHttp: false)
        )
        XCTAssertThrowsError(
            try ExtensionInboxClient.validateBaseURL("https://shelf-host.example.ts.net:8445\n", allowLoopbackHttp: false)
        )
        XCTAssertThrowsError(
            try ExtensionInboxClient.validateBaseURL("https://shelf-host.example.ts.net:8445\r", allowLoopbackHttp: false)
        )
        XCTAssertThrowsError(
            try ExtensionInboxClient.validateBaseURL("\thttps://shelf-host.example.ts.net:8445", allowLoopbackHttp: false)
        )
    }

    func testNoRedirectDelegateReturnsNil() {
        let delegate = NoRedirectSessionDelegate()
        let session = URLSession(configuration: .ephemeral)
        defer { session.invalidateAndCancel() }
        let url = URL(string: "https://shelf-host.example.ts.net:8445/clip")!
        let task = session.dataTask(with: url)
        let response = HTTPURLResponse(url: url, statusCode: 302, httpVersion: "HTTP/1.1", headerFields: ["Location": "https://evil.example/steal"])!
        let redirected = URLRequest(url: URL(string: "https://evil.example/steal")!)

        var captured: URLRequest? = redirected
        let expectation = expectation(description: "redirect completion")
        delegate.urlSession(session, task: task, willPerformHTTPRedirection: response, newRequest: redirected) { req in
            captured = req
            expectation.fulfill()
        }
        wait(for: [expectation], timeout: 1.0)
        XCTAssertNil(captured)
    }

    func testContractGoldenParsing() throws {
        let postClip = try ExtensionInboxClient.parsePostClipResponse(loadContractData("post_clip.json"))
        XCTAssertFalse(postClip.deduplicated)
        XCTAssertFalse(postClip.listenerNotified)
        XCTAssertEqual(postClip.itemId, "019b5786-a300-70ac-bfdc-9dbf084c5b70")
        XCTAssertEqual(postClip.item?.title, "Golden note")

        let handoff = try ExtensionInboxClient.parseHandoffResponse(loadContractData("handoff.json"))
        XCTAssertEqual(handoff.offerId, "off_e8890ff7392f")
        XCTAssertEqual(handoff.toDevice, "MacBook")
        XCTAssertEqual(handoff.status, "offered")
        XCTAssertEqual(handoff.expiresAtMs - handoff.createdAtMs, 300_000)

        let delivered = try ExtensionInboxClient.parseTriggerResponse(loadContractData("trigger_delivered.json"))
        XCTAssertTrue(delivered.recorded)
        XCTAssertEqual(delivered.activeListenerCount, 1)
        XCTAssertEqual(delivered.activeListeners.first?.name, "Contract Agent")

        let noListener = try ExtensionInboxClient.parseTriggerResponse(loadContractData("trigger_no_listener.json"))
        XCTAssertFalse(noListener.recorded)
        XCTAssertEqual(noListener.activeListenerCount, 0)
        XCTAssertTrue(noListener.activeListeners.isEmpty)

        let search = try ExtensionInboxClient.parseSearchResponse(loadContractData("search.json"))
        XCTAssertEqual(search.count, 1)
        XCTAssertEqual(search.items.first?.id, "019b5786-a300-70ac-bfdc-9dbf084c5b70")

        let now = try ExtensionInboxClient.parseNowResponse(loadContractData("now.json"))
        XCTAssertEqual(now.item?.previewText, "hello golden world")
        XCTAssertEqual(now.device, "Contract Phone")
    }

    func testBuildImageMultipartUsesMediaField() {
        let fakeJPEG = Data([0xFF, 0xD8, 0xFF, 0xE0, 0x01, 0x02])
        let body = ExtensionInboxClient.buildImageMultipartBody(
            jpegData: fakeJPEG,
            filename: "bad\"name/here.jpg",
            title: "Snap\nTitle",
            idempotencyKey: "idem-123",
            boundary: "ShelfTestBoundary"
        )
        let text = String(decoding: body, as: UTF8.self)
        XCTAssertTrue(text.contains("Content-Disposition: form-data; name=\"media\"; filename=\"badnamehere.jpg\""))
        XCTAssertTrue(text.contains("Content-Type: image/jpeg"))
        XCTAssertTrue(text.contains("name=\"idempotency_key\"\r\n\r\nidem-123"))
        XCTAssertTrue(text.contains("name=\"title\"\r\n\r\nSnapTitle"))
        XCTAssertTrue(text.hasSuffix("--ShelfTestBoundary--\r\n"))
        XCTAssertNotNil(body.range(of: fakeJPEG))
    }

    func testFormatTriggerSentMessageParity() {
        let one = [ExtensionTriggerListenerInfo(name: "claude")]
        let two = [ExtensionTriggerListenerInfo(name: "claude"), ExtensionTriggerListenerInfo(name: "codex")]
        let three = [
            ExtensionTriggerListenerInfo(name: "claude"),
            ExtensionTriggerListenerInfo(name: "codex"),
            ExtensionTriggerListenerInfo(name: "gemini"),
        ]
        XCTAssertEqual(
            ExtensionInboxClient.formatTriggerSentMessage(listeners: one, count: 1),
            "Trigger saved. claude is listening"
        )
        XCTAssertEqual(
            ExtensionInboxClient.formatTriggerSentMessage(listeners: two, count: 2),
            "Trigger saved. claude and codex are listening"
        )
        XCTAssertEqual(
            ExtensionInboxClient.formatTriggerSentMessage(listeners: three, count: 3),
            "Trigger saved. claude and 2 others are listening"
        )
        XCTAssertEqual(
            ExtensionInboxClient.formatTriggerSentMessage(listeners: [], count: 1),
            "Trigger saved. 1 agent is listening"
        )
        XCTAssertEqual(
            ExtensionInboxClient.formatTriggerSentMessage(listeners: [], count: 0),
            "Trigger saved. Listener status unavailable."
        )
    }

    func testClientRejectsRedirectAndOversizedResponses() async {
        defer {
            StubURLProtocol.handler = nil
            StubURLProtocol.chunkHandler = nil
            StubURLProtocol.redirectHandler = nil
            StubURLProtocol.requestedURLs = []
        }

        let config = URLSessionConfiguration.ephemeral
        config.protocolClasses = [StubURLProtocol.self]
        let client = ExtensionInboxClient(allowLoopbackHttp: false, configuration: config)
        let shelfConfig = ShelfConfig(
            baseUrl: "https://shelf-host.example.ts.net:8445",
            deviceName: "Test iPad",
            capabilities: ["now:read", "search:read", "clip:write"]
        )

        // Real URLSession redirect refusal through willPerformHTTPRedirection delegate callback.
        StubURLProtocol.requestedURLs = []
        StubURLProtocol.redirectHandler = { request in
            let url = request.url!
            guard url.host == "shelf-host.example.ts.net" else { return nil }
            let evilURL = URL(string: "https://other.example/leak")!
            let resp = HTTPURLResponse(
                url: url,
                statusCode: 302,
                httpVersion: "HTTP/1.1",
                headerFields: ["Location": evilURL.absoluteString]
            )!
            return (resp, URLRequest(url: evilURL))
        }

        do {
            _ = try await client.fetchLatestClip(config: shelfConfig, token: "shf_test123")
            XCTFail("Expected redirect to be refused")
        } catch let error as ExtensionClientError {
            XCTAssertEqual(error, .redirectRefused)
        } catch {
            XCTFail("Unexpected error: \(error)")
        }
        XCTAssertFalse(StubURLProtocol.requestedURLs.contains { $0.host == "other.example" })
        StubURLProtocol.redirectHandler = nil

        // Serial chunk reassembly preserves exact order across multiple didLoad callbacks.
        StubURLProtocol.chunkHandler = { request in
            let resp = HTTPURLResponse(url: request.url!, statusCode: 200, httpVersion: "HTTP/1.1", headerFields: nil)!
            let parts = [
                #"{"device":"Mac","#,
                ##" "item":{"id":"chunk-1","short_id":"chunk1","kind":"colour","preview_text":"#AABBCC","##,
                ##""text":"#abc","truncated":false,"presence":"here","byte_size":4,"created_at_ms":1,"updated_at_ms":2}}"##,
            ]
            return (resp, parts.map { Data($0.utf8) })
        }

        do {
            let latest = try await client.fetchLatestClip(config: shelfConfig, token: "shf_test123")
            XCTAssertEqual(latest?.id, "chunk-1")
            XCTAssertEqual(latest?.previewText, "#AABBCC")
            XCTAssertEqual(latest?.exactText, "#abc")
            XCTAssertEqual(latest?.hasVerifiedExactText, true)
        } catch {
            XCTFail("Unexpected chunked fetch error: \(error)")
        }

        // Cumulative streaming byte cap rejects multi-chunk responses exceeding maxJsonBytes.
        StubURLProtocol.chunkHandler = { request in
            let resp = HTTPURLResponse(url: request.url!, statusCode: 200, httpVersion: "HTTP/1.1", headerFields: nil)!
            let half = (ExtensionInboxClient.maxJsonBytes / 2) + 128
            return (resp, [Data(repeating: 0x41, count: half), Data(repeating: 0x42, count: half)])
        }

        do {
            _ = try await client.fetchLatestClip(config: shelfConfig, token: "shf_test123")
            XCTFail("Expected oversized response error")
        } catch let error as ExtensionClientError {
            if case .responseTooLarge = error {
                // Expected.
            } else {
                XCTFail("Expected responseTooLarge, got \(error)")
            }
        } catch {
            XCTFail("Unexpected error: \(error)")
        }
    }

    func testRecentClipSummaryExactTextNeverSubstitutesPreview() throws {
        // Normalised colour preview must not leak into exactText.
        let colourJSON = Data(
            ##"{"id":"c1","short_id":"c1","kind":"colour","preview_text":"#AABBCC","text":"#abc","truncated":false,"presence":"here","byte_size":4,"created_at_ms":1,"updated_at_ms":2}"##.utf8
        )
        let colourItem = try ExtensionInboxClient.parseItemResponse(colourJSON)
        let colourSummary = colourItem.toRecentSummary()
        XCTAssertEqual(colourSummary.previewText, "#AABBCC")
        XCTAssertEqual(colourSummary.exactText, "#abc")
        XCTAssertTrue(colourSummary.hasVerifiedExactText)

        // Missing text field must yield nil exactText (never fall back to preview_text).
        let previewOnlyJSON = Data(
            #"{"id":"p1","short_id":"p1","kind":"text","preview_text":"normalised preview","truncated":false,"presence":"here","byte_size":18,"created_at_ms":1,"updated_at_ms":2}"#.utf8
        )
        let previewOnlySummary = try ExtensionInboxClient.parseItemResponse(previewOnlyJSON).toRecentSummary()
        XCTAssertEqual(previewOnlySummary.exactText, nil)
        XCTAssertFalse(previewOnlySummary.hasVerifiedExactText)

        // Truncated, oversize (>4096 bytes), absent, image, and file items must never populate exactText.
        let truncatedJSON = Data(
            #"{"id":"t1","short_id":"t1","kind":"text","preview_text":"hi","text":"hi","truncated":true,"presence":"here","byte_size":2,"created_at_ms":1,"updated_at_ms":2}"#.utf8
        )
        XCTAssertNil(try ExtensionInboxClient.parseItemResponse(truncatedJSON).toRecentSummary().exactText)

        let oversizeText = String(repeating: "a", count: RecentClipsCache.maxExactTextBytes + 1)
        let oversizeJSON = Data(
            #"{"id":"o1","short_id":"o1","kind":"text","preview_text":"aaa","text":"\#(oversizeText)","truncated":false,"presence":"here","byte_size":4097,"created_at_ms":1,"updated_at_ms":2}"#.utf8
        )
        XCTAssertNil(try ExtensionInboxClient.parseItemResponse(oversizeJSON).toRecentSummary().exactText)

        // Legacy cache entry without exactText decodes cleanly as nil.
        let legacyJSON = Data(
            #"{"id":"l1","shortId":"l1","kind":"text","title":null,"previewText":"legacy","sourceLabel":null,"isAgent":false,"isSaved":false,"updatedAtMs":1}"#.utf8
        )
        let legacy = try JSONDecoder().decode(RecentClipSummary.self, from: legacyJSON)
        XCTAssertNil(legacy.exactText)
        XCTAssertFalse(legacy.hasVerifiedExactText)
    }

    func testAppGroupIdentifierSupportsInfoPlistOverride() {
        let custom = StubBundle(overrides: ["ShelfAppGroup": "group.com.custom.shelf"])
        XCTAssertEqual(ShelfAppGroup.resolvedAppGroupIdentifier(bundle: custom), "group.com.custom.shelf")

        let empty = StubBundle(overrides: ["ShelfAppGroup": "  "])
        XCTAssertEqual(ShelfAppGroup.resolvedAppGroupIdentifier(bundle: empty), ShelfAppGroup.defaultAppGroupIdentifier)

        let unexpanded = StubBundle(overrides: ["ShelfAppGroup": "$(SHELF_APP_GROUP)"])
        XCTAssertEqual(ShelfAppGroup.resolvedAppGroupIdentifier(bundle: unexpanded), ShelfAppGroup.defaultAppGroupIdentifier)

        let missing = StubBundle(overrides: [:])
        XCTAssertEqual(ShelfAppGroup.resolvedAppGroupIdentifier(bundle: missing), ShelfAppGroup.defaultAppGroupIdentifier)
    }

    func testActionRouteIsolationFromPairingURLs() {
        XCTAssertEqual(ShelfActionRoute.parse(URL(string: "shelf://action/snap")!), .snap)
        XCTAssertEqual(ShelfActionRoute.parse(URL(string: "shelf://action/paste")!), .paste)
        XCTAssertNil(ShelfActionRoute.parse(URL(string: "shelf://action/unknown")!))
        XCTAssertNil(ShelfActionRoute.parse(URL(string: "shelf://inbox?url=https%3A%2F%2Fexample.com#token=shf_abc")!))
        XCTAssertNil(ShelfActionRoute.parse(URL(string: "shelf://action/snap/extra")!))
        XCTAssertNil(ShelfActionRoute.parse(URL(string: "https://action/snap")!))
    }

    func testKeychainAccessGroupResolutionRequiresPrefixAndSharedContainer() {
        let bundle = Bundle(for: ExtensionClientTests.self)
        // Without shared container access, always resolves to nil so dev builds and unit tests keep working.
        XCTAssertNil(ShelfAppGroup.resolvedKeychainAccessGroup(bundle: bundle, hasSharedContainer: false))
    }
}
