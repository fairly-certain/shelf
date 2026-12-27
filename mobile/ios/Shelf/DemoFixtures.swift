#if DEBUG
import CoreGraphics
import Foundation
import ImageIO
import ShelfMobileFFI
import UniformTypeIdentifiers

enum DemoFixtures {
    static let config = ShelfConfig(
        baseUrl: "https://shelf-host.example.ts.net:8445",
        deviceName: "Demo iPhone",
        capabilities: [
            "clip:write",
            "now:read",
            "search:read",
            "events:subscribe",
            "trigger",
            "handoff:offer",
        ],
        maxAgeSecs: 86_400,
        handoffTargetDevice: "MacBook",
        lastEventSeq: 42
    )

    static let nowMs: Int64 = Int64(Date().timeIntervalSince1970 * 1000.0)

    static let sampleImageData: Data = {
        let width = 640
        let height = 400
        let colorSpace = CGColorSpace(name: CGColorSpace.sRGB)!
        let ctx = CGContext(
            data: nil,
            width: width,
            height: height,
            bitsPerComponent: 8,
            bytesPerRow: width * 4,
            space: colorSpace,
            bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
        )!
        ctx.setFillColor(CGColor(colorSpace: colorSpace, components: [0.16, 0.24, 0.34, 1.0])!)
        ctx.fill(CGRect(x: 0, y: 0, width: width, height: height))

        // Crisp architectural geometry instead of decorative blobs
        ctx.setFillColor(CGColor(colorSpace: colorSpace, components: [0.95, 0.95, 0.94, 0.92])!)
        ctx.fill(CGRect(x: 56, y: 244, width: 528, height: 32))
        ctx.setFillColor(CGColor(colorSpace: colorSpace, components: [0.73, 0.73, 0.73, 0.92])!)
        ctx.fill(CGRect(x: 56, y: 184, width: 340, height: 32))
        ctx.setFillColor(CGColor(colorSpace: colorSpace, components: [0.50, 0.71, 1.0, 0.95])!)
        ctx.fill(CGRect(x: 56, y: 124, width: 420, height: 24))

        let image = ctx.makeImage()!
        let output = NSMutableData()
        let dest = CGImageDestinationCreateWithData(output, UTType.png.identifier as CFString, 1, nil)!
        CGImageDestinationAddImage(dest, image, nil)
        CGImageDestinationFinalize(dest)
        return output as Data
    }()

    static let leadItem = InboxItem(
        id: "demo-text-01",
        shortId: "d1a9f0c4",
        kind: "text",
        title: "Release notes draft",
        previewText: "iOS & iPadOS adaptive shell shipped with native UIPasteControl, offline filter narrowing, and full Keychain token isolation.",
        text: "iOS & iPadOS adaptive shell shipped with native UIPasteControl, offline filter narrowing, and full Keychain token isolation.\n\nNo background clipboard polling is promised on iOS. Foreground SSE reconnects automatically when connectivity returns.",
        truncated: false,
        mime: "text/plain",
        byteSize: 242,
        sourceApp: "Notes",
        site: nil,
        sourceUrl: nil,
        fromDevice: "MacBook",
        actor: InboxActor(kind: "human", name: "MacBook"),
        inReplyTo: nil,
        autoCopyEligible: true,
        isSaved: true,
        hasThumbnail: false,
        presence: "here",
        createdAtMs: nowMs - 45_000,
        updatedAtMs: nowMs - 45_000,
        matchSource: nil,
        score: nil,
        handfulMembers: []
    )

    static let items: [InboxItem] = [
        leadItem,
        InboxItem(
            id: "demo-code-02",
            shortId: "c2b8e1d5",
            kind: "code",
            title: "Backoff schedule",
            previewText: "    let delays: [Duration] = [.seconds(1), .seconds(2), .seconds(5), .seconds(15), .seconds(30)]",
            text: "    let delays: [Duration] = [\n        .seconds(1),\n        .seconds(2),\n        .seconds(5),\n        .seconds(15),\n        .seconds(30),\n    ]\n    let delay = delays[min(attempt, delays.count - 1)]",
            truncated: false,
            mime: "text/plain",
            byteSize: 196,
            sourceApp: "Agent · Claude",
            site: nil,
            sourceUrl: nil,
            fromDevice: "MacBook",
            actor: InboxActor(kind: "agent", name: "Claude"),
            inReplyTo: nil,
            autoCopyEligible: false,
            isSaved: false,
            hasThumbnail: false,
            presence: "here",
            createdAtMs: nowMs - 8 * 60_000,
            updatedAtMs: nowMs - 8 * 60_000,
            matchSource: "exact",
            score: 0.94,
            handfulMembers: []
        ),
        InboxItem(
            id: "demo-link-03",
            shortId: "b3c7d2e6",
            kind: "link",
            title: "Apple UIPasteControl documentation",
            previewText: "https://developer.apple.com/documentation/uikit/uipastecontrol",
            text: "https://developer.apple.com/documentation/uikit/uipastecontrol",
            truncated: false,
            mime: "text/uri-list",
            byteSize: 62,
            sourceApp: "Safari",
            site: "developer.apple.com",
            sourceUrl: "https://developer.apple.com/documentation/uikit/uipastecontrol",
            fromDevice: "MacBook",
            actor: InboxActor(kind: "human", name: "MacBook"),
            inReplyTo: nil,
            autoCopyEligible: true,
            isSaved: true,
            hasThumbnail: false,
            presence: "here",
            createdAtMs: nowMs - 34 * 60_000,
            updatedAtMs: nowMs - 34 * 60_000,
            matchSource: nil,
            score: nil,
            handfulMembers: []
        ),
        InboxItem(
            id: "demo-colour-04",
            shortId: "a4d6c3f7",
            kind: "colour",
            title: "Primary accent with alpha",
            previewText: "#7FB4FFCC",
            text: "#7FB4FFCC",
            truncated: false,
            mime: "text/plain",
            byteSize: 9,
            sourceApp: "Design System",
            site: nil,
            sourceUrl: nil,
            fromDevice: "MacBook",
            actor: InboxActor(kind: "human", name: "MacBook"),
            inReplyTo: nil,
            autoCopyEligible: true,
            isSaved: false,
            hasThumbnail: false,
            presence: "here",
            createdAtMs: nowMs - 2 * 3_600_000,
            updatedAtMs: nowMs - 2 * 3_600_000,
            matchSource: nil,
            score: nil,
            handfulMembers: []
        ),
        InboxItem(
            id: "demo-handful-05",
            shortId: "95e5b4a8",
            kind: "handful",
            title: "Bug repro bundle",
            previewText: "Handful: Bug repro bundle (2 items) 1. [log] e1f2a3b4 (ok) 2. [note] f5e6d7c8 (ok)",
            text: "Handful: Bug repro bundle (2 items)\n1. [log] e1f2a3b4 (ok)\n2. [note] f5e6d7c8 (ok)\n",
            truncated: false,
            mime: "text/plain",
            byteSize: 82,
            sourceApp: "Demo iPhone",
            site: nil,
            sourceUrl: nil,
            fromDevice: "Demo iPhone",
            actor: InboxActor(kind: "human", name: "Demo iPhone"),
            inReplyTo: nil,
            autoCopyEligible: true,
            isSaved: false,
            hasThumbnail: false,
            presence: "here",
            createdAtMs: nowMs - 5 * 3_600_000,
            updatedAtMs: nowMs - 5 * 3_600_000,
            matchSource: nil,
            score: nil,
            handfulMembers: [
                HandfulMember(
                    itemId: "demo-member-1",
                    shortId: "e1f2a3b4",
                    role: "log",
                    status: "ok",
                    item: HandfulMemberItem(
                        id: "demo-member-1",
                        shortId: "e1f2a3b4",
                        kind: "text",
                        title: "SSE reconnect trace",
                        previewText: "reconnected after 2s backoff at seq 42",
                        text: "reconnected after 2s backoff at seq 42",
                        truncated: false,
                        mime: "text/plain",
                        byteSize: 38,
                        sourceApp: "Demo iPhone",
                        site: nil,
                        sourceUrl: nil,
                        fromDevice: "Demo iPhone",
                        actor: InboxActor(kind: "human", name: "Demo iPhone"),
                        inReplyTo: nil,
                        autoCopyEligible: true,
                        isSaved: false,
                        hasThumbnail: false,
                        presence: "here",
                        createdAtMs: nowMs - 5 * 3_600_000,
                        updatedAtMs: nowMs - 5 * 3_600_000,
                        matchSource: nil,
                        score: nil
                    )
                ),
                HandfulMember(
                    itemId: "demo-member-2",
                    shortId: "f5e6d7c8",
                    role: "note",
                    status: "ok",
                    item: HandfulMemberItem(
                        id: "demo-member-2",
                        shortId: "f5e6d7c8",
                        kind: "text",
                        title: "Repro steps",
                        previewText: "Toggle Airplane Mode, switch filter to Links, confirm single offline banner.",
                        text: "Toggle Airplane Mode, switch filter to Links, confirm single offline banner.",
                        truncated: false,
                        mime: "text/plain",
                        byteSize: 76,
                        sourceApp: "Demo iPhone",
                        site: nil,
                        sourceUrl: nil,
                        fromDevice: "Demo iPhone",
                        actor: InboxActor(kind: "human", name: "Demo iPhone"),
                        inReplyTo: nil,
                        autoCopyEligible: true,
                        isSaved: false,
                        hasThumbnail: false,
                        presence: "here",
                        createdAtMs: nowMs - 5 * 3_600_000,
                        updatedAtMs: nowMs - 5 * 3_600_000,
                        matchSource: nil,
                        score: nil
                    )
                ),
            ]
        ),
        InboxItem(
            id: "demo-image-06",
            shortId: "86f4a5b9",
            kind: "image",
            title: "Shelf icon geometry",
            previewText: "640x400 PNG",
            text: nil,
            truncated: false,
            mime: "image/png",
            byteSize: Int64(sampleImageData.count),
            sourceApp: "Preview",
            site: nil,
            sourceUrl: nil,
            fromDevice: "MacBook",
            actor: InboxActor(kind: "human", name: "MacBook"),
            inReplyTo: nil,
            autoCopyEligible: true,
            isSaved: false,
            hasThumbnail: true,
            presence: "here",
            createdAtMs: nowMs - 86_400_000,
            updatedAtMs: nowMs - 86_400_000,
            matchSource: nil,
            score: nil,
            handfulMembers: []
        ),
    ]

    static let listeners: [TriggerListenerInfo] = [
        TriggerListenerInfo(name: "claude", actions: ["ask_agent"]),
    ]
}
#endif
