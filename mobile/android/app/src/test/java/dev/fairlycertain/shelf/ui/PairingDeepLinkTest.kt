package dev.fairlycertain.shelf.ui

import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

class PairingDeepLinkTest {
    @Test
    fun parsesHttpsFragmentLink() {
        val result = PairingDeepLink.resolvePairingInput(
            "https://mac.tailnet.ts.net:8443/#token=shf_abc123",
            allowLoopbackHttp = false,
        )
        assertTrue(result.isSuccess)
        val parsed = result.getOrThrow()
        assertEquals("https://mac.tailnet.ts.net:8443", parsed.baseUrl)
        assertEquals("shf_abc123", parsed.token)
    }

    @Test
    fun parsesShelfInboxDeepLink() {
        val result = PairingDeepLink.resolvePairingInput(
            "shelf://inbox?url=https%3A%2F%2Fmac.tailnet.ts.net%3A8443#token=shf_xyz789",
            allowLoopbackHttp = false,
        )
        assertTrue(result.isSuccess)
        val parsed = result.getOrThrow()
        assertEquals("https://mac.tailnet.ts.net:8443", parsed.baseUrl)
        assertEquals("shf_xyz789", parsed.token)
    }

    @Test
    fun parsesLoopbackOnlyWhenAllowed() {
        val link = "http://127.0.0.1:4199/#token=shf_local"
        assertTrue(PairingDeepLink.resolvePairingInput(link, allowLoopbackHttp = false).isFailure)
        assertTrue(PairingDeepLink.resolvePairingInput(link, allowLoopbackHttp = true).isSuccess)
    }

    @Test
    fun rejectsShelfLinkWithTokenInQuery() {
        val result = PairingDeepLink.resolvePairingInput(
            "shelf://inbox?url=https%3A%2F%2Fmac.tailnet.ts.net&token=shf_bad#token=shf_good",
            allowLoopbackHttp = false,
        )
        assertTrue(result.isFailure)
    }

    @Test
    fun rejectsShelfLinkWithWrongHost() {
        val result = PairingDeepLink.resolvePairingInput(
            "shelf://other?url=https%3A%2F%2Fmac.tailnet.ts.net#token=shf_abc",
            allowLoopbackHttp = false,
        )
        assertTrue(result.isFailure)
    }

    @Test
    fun sniffsSupportedImageMagicBytesAndNormalisesJpg() {
        assertEquals("image/jpeg", ClipMediaHelper.normaliseImageMime("image/jpg"))
        assertEquals("image/jpeg", ClipMediaHelper.normaliseImageMime("IMAGE/JPG; charset=binary"))
        assertEquals("image/png", ClipMediaHelper.sniffImageMime(byteArrayOf(0x89.toByte(), 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A)))
        assertEquals("image/jpeg", ClipMediaHelper.sniffImageMime(byteArrayOf(0xFF.toByte(), 0xD8.toByte(), 0xFF.toByte(), 0xE0.toByte())))
        assertEquals("image/webp", ClipMediaHelper.sniffImageMime("RIFF1234WEBP".toByteArray(Charsets.US_ASCII)))
        assertEquals("image/gif", ClipMediaHelper.sniffImageMime("GIF89a".toByteArray(Charsets.US_ASCII)))
        assertEquals(null, ClipMediaHelper.sniffImageMime(byteArrayOf(0x00, 0x00, 0x00, 0x18, 'f'.code.toByte(), 't'.code.toByte(), 'y'.code.toByte(), 'p'.code.toByte())))
    }

    @Test
    fun enforcesTextClipSizeLimit() {
        assertTrue(ClipMediaHelper.isTextWithinLimit("hello"))
        assertTrue(ClipMediaHelper.isTextWithinLimit("a".repeat(ClipMediaHelper.MAX_TEXT_URI_BYTES)))
        assertTrue(!ClipMediaHelper.isTextWithinLimit("a".repeat(ClipMediaHelper.MAX_TEXT_URI_BYTES + 1)))
        // Multi-byte UTF-8 characters exceed byte limit even when char count is below it.
        assertTrue(!ClipMediaHelper.isTextWithinLimit("€".repeat((ClipMediaHelper.MAX_TEXT_URI_BYTES / 3) + 1)))
    }

    @Test
    fun rejectsUnpairedSurrogatesWithoutThrowing() {
        for (bad in listOf("\uD800", "\uDC00")) {
            val res = PairingDeepLink.resolvePairingInput(
                "https://mac.tailnet.ts.net:8443/#token=shf_$bad",
                allowLoopbackHttp = true,
            )
            assertTrue(res.isFailure)
            assertTrue(res.exceptionOrNull() is IllegalArgumentException)
        }
    }
}
