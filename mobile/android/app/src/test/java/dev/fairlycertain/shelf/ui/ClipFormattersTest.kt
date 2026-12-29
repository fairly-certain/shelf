package dev.fairlycertain.shelf.ui

import dev.fairlycertain.shelf.data.HandfulMember
import dev.fairlycertain.shelf.data.InboxActor
import dev.fairlycertain.shelf.data.InboxItem
import dev.fairlycertain.shelf.data.ShelfApiException
import dev.fairlycertain.shelf.data.ShelfConfig
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import java.net.ConnectException
import java.net.SocketTimeoutException
import java.net.UnknownHostException
import javax.net.ssl.SSLException

class ClipFormattersTest {

    private fun sampleItem(
        id: String = "id-1",
        kind: String = "text",
        title: String? = null,
        previewText: String = "hello",
        text: String? = null,
        truncated: Boolean = false,
        byteSize: Long = 5L,
        sourceApp: String? = null,
        site: String? = null,
        fromDevice: String? = null,
        actor: InboxActor? = null,
        presence: String = "here",
        handfulMembers: List<HandfulMember> = emptyList(),
    ) = InboxItem(
        id = id,
        shortId = "11111111",
        kind = kind,
        title = title,
        previewText = previewText,
        text = text,
        truncated = truncated,
        mime = "text/plain",
        byteSize = byteSize,
        sourceApp = sourceApp,
        site = site,
        sourceUrl = null,
        fromDevice = fromDevice,
        actor = actor,
        isSaved = false,
        hasThumbnail = false,
        presence = presence,
        createdAtMs = 1_700_000_000_000L,
        updatedAtMs = 1_700_000_000_000L,
        handfulMembers = handfulMembers,
    )

    private fun configWith(vararg caps: String) = ShelfConfig(
        baseUrl = "https://shelf.example.ts.net",
        token = "shf_test_token",
        deviceName = "Pixel 9a",
        capabilities = caps.toSet(),
    )

    @Test
    fun formatAgeCoversBucketsAndFutureSkew() {
        val now = 1_800_000_000_000L
        assertEquals("", formatAge(0L, now))
        assertEquals("now", formatAge(now + 10_000L, now))
        assertEquals("now", formatAge(now - 59_000L, now))
        assertEquals("1 min", formatAge(now - 60_000L, now))
        assertEquals("3 min", formatAge(now - 3L * 60_000L, now))
        assertEquals("2 hr", formatAge(now - 2L * 3_600_000L, now))
        assertEquals("1 day", formatAge(now - 86_400_000L, now))
        assertEquals("5 days", formatAge(now - 5L * 86_400_000L, now))
        assertEquals("3 wk", formatAge(now - 21L * 86_400_000L, now))
        assertEquals("4 mo", formatAge(now - 120L * 86_400_000L, now))
        assertEquals("2 yr", formatAge(now - 730L * 86_400_000L, now))
    }

    @Test
    fun formatProvenanceDeduplicatesAgentsUsesSiteAndFormatsDevices() {
        val codex = formatProvenance(
            sampleItem(
                sourceApp = "Agent · codex",
                actor = InboxActor(kind = "agent", name = "codex"),
                fromDevice = "MacBook",
            ),
        )
        assertEquals("codex", codex.primary)
        assertTrue(codex.isAgent)
        assertNull(codex.deviceSuffix)
        assertEquals("codex · Agent", codex.toPlainLine())

        val t3code = formatProvenance(
            sampleItem(
                sourceApp = "Agent · cli",
                actor = InboxActor(kind = "agent", name = "t3code"),
            ),
        )
        assertEquals("t3code", t3code.primary)
        assertTrue(t3code.isAgent)
        assertEquals("t3code · Agent", t3code.toPlainLine())

        val agentNoName = formatProvenance(
            sampleItem(sourceApp = "agent · ", actor = InboxActor(kind = "agent", name = "")),
        )
        assertEquals("Agent", agentNoName.primary)
        assertTrue(agentNoName.isAgent)
        assertEquals("Agent", agentNoName.toPlainLine())

        val webClip = formatProvenance(
            sampleItem(
                sourceApp = "Safari",
                site = "github.com",
                fromDevice = "MacBook",
            ),
            multiDevice = true,
            thisPhoneName = "Pixel 9a",
        )
        assertEquals("github.com", webClip.primary)
        assertFalse(webClip.isAgent)
        assertEquals("on MacBook", webClip.deviceSuffix)
        assertEquals("github.com · on MacBook", webClip.toPlainLine())

        val thisPhoneOnly = formatProvenance(
            sampleItem(fromDevice = "Pixel 9a"),
            multiDevice = false,
            thisPhoneName = "Pixel 9a",
        )
        assertEquals("", thisPhoneOnly.primary)
        assertEquals("This phone", thisPhoneOnly.deviceSuffix)
        assertEquals("This phone", thisPhoneOnly.toPlainLine())

        val thisPhoneMulti = formatProvenance(
            sampleItem(sourceApp = "Notes", fromDevice = "Pixel 9a"),
            multiDevice = true,
            thisPhoneName = "Pixel 9a",
        )
        assertEquals("Notes", thisPhoneMulti.primary)
        assertEquals("on This phone", thisPhoneMulti.deviceSuffix)
    }

    @Test
    fun parseColourClipHandlesCssFormatsAndRejectsInvalidInputs() {
        val whiteShort = parseColourClip("#FFF")
        assertNotNull(whiteShort)
        assertEquals(0xFFFFFFFF.toInt(), whiteShort!!.argb)
        assertEquals("#FFFFFF", whiteShort.hexLabel)
        assertEquals("rgb(255, 255, 255)", whiteShort.rgbLabel)
        assertFalse(whiteShort.hasAlpha)

        val blue = parseColourClip(" #2563eb ")
        assertNotNull(blue)
        assertEquals(0xFF2563EB.toInt(), blue!!.argb)
        assertEquals("#2563EB", blue.hexLabel)
        assertEquals("rgb(37, 99, 235)", blue.rgbLabel)
        assertFalse(blue.hasAlpha)

        val white = parseColourClip("#FFFFFF")
        assertEquals(0xFFFFFFFF.toInt(), white!!.argb)

        val black = parseColourClip("#000000")
        assertEquals(0xFF000000.toInt(), black!!.argb)

        // CSS #RRGGBBAA order: alpha must be 0x80, NOT R=0x25, G=0x63... with A=0x25!
        val blueAlpha = parseColourClip("#2563EB80")
        assertNotNull(blueAlpha)
        assertEquals(0x802563EB.toInt(), blueAlpha!!.argb)
        assertTrue(blueAlpha.hasAlpha)
        assertEquals("#2563EB80", blueAlpha.hexLabel)
        assertEquals("rgba(37, 99, 235, 0.50)", blueAlpha.rgbLabel)

        val shortAlpha = parseColourClip("#F088")
        assertNotNull(shortAlpha)
        assertEquals(0x88FF0088.toInt(), shortAlpha!!.argb)
        assertTrue(shortAlpha.hasAlpha)

        val rgb = parseColourClip("rgb(37, 99, 235)")
        assertNotNull(rgb)
        assertEquals("#2563EB", rgb!!.hexLabel)
        assertEquals("rgb(37, 99, 235)", rgb.rgbLabel)

        val rgba = parseColourClip("rgba(37, 99, 235, 0.5)")
        assertNotNull(rgba)
        assertTrue(rgba!!.hasAlpha)
        assertEquals(128, (rgba.argb ushr 24) and 0xFF)

        val hsl = parseColourClip("hsl(221, 83%, 53%)")
        assertNotNull(hsl)
        assertEquals("#2463EB", hsl!!.hexLabel)
        assertFalse(hsl.hasAlpha)

        assertNull(parseColourClip(""))
        assertNull(parseColourClip("#12345"))
        assertNull(parseColourClip("rgb(300, 0, 0)"))
        assertNull(parseColourClip("rgba(10, 20, 30)"))
        assertNull(parseColourClip("hsl(221, 120%, 50%)"))
        assertNull(parseColourClip("not a colour"))
        assertNull(parseColourClip("#2563EB trailing"))
    }

    @Test
    fun parseHandfulSummaryAndSubtitle() {
        val multiline = """
            Handful: Incident (2 items)
            1. [query] 01234567 (ok)
            2. [patch] 89abcdef (ok)
        """.trimIndent()
        val parsed = parseHandfulSummary(multiline)
        assertNotNull(parsed)
        assertEquals(2, parsed!!.count)
        assertEquals(listOf("query", "patch"), parsed.roles)

        val singleLine = "Handful: Mixed age (2 items) 1. [log] abc12345 (ok) 2. [url] def67890 (ok)"
        val parsedInline = parseHandfulSummary(singleLine)
        assertNotNull(parsedInline)
        assertEquals(2, parsedInline!!.count)
        assertEquals(listOf("log", "url"), parsedInline.roles)

        val noRoles = "Handful: Quick stack (3 items)\n1. aaa11111 (text)\n2. bbb22222 (image)\n3. ccc33333 (link)"
        val parsedNoRoles = parseHandfulSummary(noRoles)
        assertNotNull(parsedNoRoles)
        assertEquals(3, parsedNoRoles!!.count)
        assertTrue(parsedNoRoles.roles.isEmpty())

        assertNull(parseHandfulSummary("Just a normal note with (2 items)"))
        assertNull(parseHandfulSummary("Handful: Bad (2 items)\nrandom prose"))

        val withMembers = sampleItem(
            kind = "handful",
            previewText = "unparseable",
            handfulMembers = listOf(
                HandfulMember("a", "1111", "query", "ok", null),
                HandfulMember("b", "2222", "patch", "ok", null),
            ),
        )
        assertEquals("2 clips · query, patch", formatHandfulSubtitle(withMembers))
        assertEquals("3 clips", formatHandfulSubtitle(sampleItem(kind = "handful", previewText = noRoles)))
    }

    @Test
    fun trimCommonIndentAndByteSizeAndLinkDisplay() {
        val indented = "    fun foo() {\n\t\t\treturn 1\n\n    }"
        assertEquals("fun foo() {\n  return 1\n\n}", trimCommonIndent(indented))

        assertEquals("0 B", formatByteSize(0))
        assertEquals("420 B", formatByteSize(420))
        assertEquals("14 KB", formatByteSize(14_336))
        assertEquals("1.4 MB", formatByteSize(1_468_006))

        assertEquals(FormattedLink("github.com", "/openai/codex"), formatLinkDisplay("https://github.com/openai/codex"))
        assertEquals(FormattedLink("example.ie", ""), formatLinkDisplay("http://example.ie/"))
        assertEquals(FormattedLink("example.ie", "?q=1"), formatLinkDisplay("https://example.ie?q=1"))
        assertNull(formatLinkDisplay("not a url"))
    }

    @Test
    fun previewFallbackAndInlineTextTruthRules() {
        val exactUtf8 = sampleItem(previewText = "é", byteSize = 2L)
        assertTrue(isSafeTextPreviewFallback(exactUtf8))

        val truncated = sampleItem(previewText = "hello", byteSize = 500L)
        assertFalse(isSafeTextPreviewFallback(truncated))

        val image = sampleItem(kind = "image", previewText = "PNG", byteSize = 3L)
        assertFalse(isSafeTextPreviewFallback(image))
        assertFalse(hasCompleteInlineText(sampleItem(kind = "image", text = "PNG", truncated = false)))

        val file = sampleItem(kind = "file", previewText = "a.pdf", byteSize = 5L)
        assertFalse(isSafeTextPreviewFallback(file))
        assertFalse(hasCompleteInlineText(sampleItem(kind = "file", text = "a.pdf", truncated = false)))

        val away = sampleItem(previewText = "hello", byteSize = 5L, presence = "remote")
        assertFalse(isSafeTextPreviewFallback(away))
        assertFalse(hasCompleteInlineText(sampleItem(text = "hello", truncated = false, presence = "remote")))

        assertTrue(hasCompleteInlineText(sampleItem(text = "full", truncated = false)))
        assertFalse(hasCompleteInlineText(sampleItem(text = "part", truncated = true)))

        assertTrue(isCompleteFetchedText(sampleItem(kind = "text", text = "full", truncated = false)))
        assertTrue(isCompleteFetchedText(sampleItem(kind = "code", text = "val x = 1", truncated = false)))
        assertFalse(isCompleteFetchedText(sampleItem(kind = "text", text = "part", truncated = true)))
        assertFalse(isCompleteFetchedText(sampleItem(kind = "text", text = "", truncated = false)))
        assertFalse(isCompleteFetchedText(sampleItem(kind = "text", text = null, truncated = false)))
        assertFalse(isCompleteFetchedText(sampleItem(kind = "text", text = "full", truncated = false, presence = "remote")))
    }

    @Test
    fun handfulDetectionAndActionsWorkForTextKindHandfuls() {
        val summaryText = "Handful: Incident (2 items)\n1. [query] 01234567 (ok)\n2. [patch] 89abcdef (ok)"
        val textKindBySummary = sampleItem(kind = "text", previewText = summaryText)
        assertTrue(isHandfulItem(textKindBySummary))

        val textKindByMembers = sampleItem(
            kind = "text",
            previewText = "bundle preview",
            handfulMembers = listOf(
                HandfulMember("a", "1111", "query", "ok", null),
            ),
        )
        assertTrue(isHandfulItem(textKindByMembers))
        assertTrue(isHandfulItem(sampleItem(kind = "handful", previewText = "plain")))
        assertFalse(isHandfulItem(sampleItem(kind = "text", previewText = "Just a regular note")))

        val noCapsActions = clipActions(textKindBySummary, configWith())
        assertEquals(ClipActionKind.COPY_LIST, noCapsActions.primary)
        assertNull(noCapsActions.secondary)
        assertTrue(noCapsActions.rows.isEmpty())

        val fullCapsActions = clipActions(textKindByMembers, configWith("handoff:offer", "trigger"))
        assertEquals(ClipActionKind.HANDOFF, fullCapsActions.primary)
        assertEquals(ClipActionKind.ASK_AGENT, fullCapsActions.secondary)
        assertEquals(listOf(ClipActionKind.COPY_LIST), fullCapsActions.rows)
    }

    @Test
    fun clipActionsFollowKindCapabilitiesAndPresence() {
        val fullCaps = configWith("handoff:offer", "trigger")
        val noCaps = configWith()

        val textFull = clipActions(sampleItem(kind = "text"), fullCaps)
        assertEquals(ClipActionKind.COPY_TEXT, textFull.primary)
        assertEquals(ClipActionKind.SHARE_TEXT, textFull.secondary)
        assertEquals(listOf(ClipActionKind.HANDOFF, ClipActionKind.ASK_AGENT), textFull.rows)

        val linkFull = clipActions(sampleItem(kind = "link"), fullCaps)
        assertEquals(ClipActionKind.OPEN_LINK, linkFull.primary)
        assertEquals(ClipActionKind.COPY_LINK, linkFull.secondary)
        assertEquals(listOf(ClipActionKind.SHARE_TEXT, ClipActionKind.HANDOFF, ClipActionKind.ASK_AGENT), linkFull.rows)

        val imageFull = clipActions(sampleItem(kind = "image"), fullCaps)
        assertEquals(ClipActionKind.COPY_IMAGE, imageFull.primary)
        assertEquals(ClipActionKind.SHARE_IMAGE, imageFull.secondary)
        assertEquals(listOf(ClipActionKind.HANDOFF, ClipActionKind.ASK_AGENT), imageFull.rows)

        val colourValid = clipActions(sampleItem(kind = "colour", previewText = "#2563EB"), fullCaps)
        assertEquals(ClipActionKind.COPY_HEX, colourValid.primary)
        assertEquals(ClipActionKind.COPY_RGB, colourValid.secondary)
        assertEquals(listOf(ClipActionKind.SHARE_TEXT, ClipActionKind.HANDOFF, ClipActionKind.ASK_AGENT), colourValid.rows)

        val colourInvalid = clipActions(sampleItem(kind = "colour", previewText = "sky blue"), fullCaps)
        assertEquals(ClipActionKind.COPY_TEXT, colourInvalid.primary)
        assertEquals(ClipActionKind.SHARE_TEXT, colourInvalid.secondary)

        val handfulNoCaps = clipActions(sampleItem(kind = "handful"), noCaps)
        assertEquals(ClipActionKind.COPY_LIST, handfulNoCaps.primary)
        assertNull(handfulNoCaps.secondary)
        assertTrue(handfulNoCaps.rows.isEmpty())

        val handfulFull = clipActions(sampleItem(kind = "handful"), fullCaps)
        assertEquals(ClipActionKind.HANDOFF, handfulFull.primary)
        assertEquals(ClipActionKind.ASK_AGENT, handfulFull.secondary)
        assertEquals(listOf(ClipActionKind.COPY_LIST), handfulFull.rows)

        val fileOnlyTrigger = clipActions(sampleItem(kind = "file"), configWith("trigger"))
        assertEquals(ClipActionKind.ASK_AGENT, fileOnlyTrigger.primary)
        assertNull(fileOnlyTrigger.secondary)

        val awayFull = clipActions(sampleItem(kind = "text", presence = "remote"), fullCaps)
        assertEquals(ClipActionKind.HANDOFF, awayFull.primary)
        assertEquals(ClipActionKind.ASK_AGENT, awayFull.secondary)
        assertTrue(awayFull.rows.isEmpty())

        val awayNoCaps = clipActions(sampleItem(kind = "image", presence = "remote"), noCaps)
        assertNull(awayNoCaps.primary)
        assertNull(awayNoCaps.secondary)
        assertTrue(awayNoCaps.rows.isEmpty())
    }

    @Test
    fun friendlyHostDisplayFormatsLoopbackLiteralsAndDnsNames() {
        assertEquals(
            FriendlyHost(displayName = "Your computer", rawAddress = "127.0.0.1"),
            friendlyHostDisplay("http://127.0.0.1:8787"),
        )
        assertEquals(
            FriendlyHost(displayName = "Your computer", rawAddress = "localhost"),
            friendlyHostDisplay("http://localhost:8787/inbox"),
        )
        assertEquals(
            FriendlyHost(displayName = "Your computer", rawAddress = "[::1]"),
            friendlyHostDisplay("http://[::1]:8787"),
        )
        assertEquals(
            FriendlyHost(displayName = "workstation", rawAddress = "workstation.example.ts.net"),
            friendlyHostDisplay("https://workstation.example.ts.net"),
        )
        assertEquals(
            FriendlyHost(displayName = "macbook", rawAddress = "macbook"),
            friendlyHostDisplay("https://macbook"),
        )
    }

    @Test
    fun friendlyErrorsAndNotificationLabels() {
        assertTrue(friendlyNetworkError(UnknownHostException(), "MacBook").contains("Tailscale"))
        assertTrue(friendlyNetworkError(ConnectException(), "MacBook").contains("MacBook"))
        assertTrue(friendlyNetworkError(SocketTimeoutException(), "MacBook").contains("too long"))
        assertTrue(friendlyNetworkError(SSLException("boom"), "MacBook").contains("secure connection"))
        assertTrue(
            friendlyNetworkError(ShelfApiException(401, "unauthorized", "revoked"), "MacBook").contains("Pair again"),
        )
        val err502 = friendlyNetworkError(ShelfApiException(502, null, "HTTP 502"), "actuallymaybe-linux")
        assertTrue("Expected HTTP 502 status in message: $err502", err502.contains("HTTP 502"))
        assertTrue("Expected shelf inbox hint in message: $err502", err502.contains("shelf inbox"))
        assertTrue(
            friendlyNetworkError(ShelfApiException(503, null, "HTTP 503"), "MacBook").contains("HTTP 503"),
        )
        assertTrue(
            friendlyNetworkError(ShelfApiException(504, null, "HTTP 504"), "MacBook").contains("HTTP 504"),
        )
        assertTrue(
            friendlyNetworkError(ShelfApiException(500, null, "HTTP 500"), "MacBook").contains("HTTP 500"),
        )
        assertEquals("Bundle", kindNotificationLabel("handful"))
        assertEquals("Colour", kindNotificationLabel("color"))
        assertEquals("Clip", kindNotificationLabel("text"))
    }
}
