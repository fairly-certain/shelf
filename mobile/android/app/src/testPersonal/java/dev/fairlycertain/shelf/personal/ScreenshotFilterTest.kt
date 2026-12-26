package dev.fairlycertain.shelf.personal

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class ScreenshotFilterTest {
    private val nowMs = 1_766_752_000_000L
    private val nowSecs = nowMs / 1_000L

    @Test
    fun acceptsFreshScreenshotInPicturesScreenshots() {
        assertTrue(
            ScreenshotFilter.isScreenshotCandidate(
                relativePath = "Pictures/Screenshots/",
                displayName = "Screenshot_20261226-123800.png",
                isPending = 0,
                dateAddedSecs = nowSecs - 3L,
                nowMs = nowMs,
            ),
        )
    }

    @Test
    fun acceptsFreshScreenshotByRelativePathCaseInsensitive() {
        assertTrue(
            ScreenshotFilter.isScreenshotCandidate(
                relativePath = "DCIM/screenshots/",
                displayName = "capture.png",
                isPending = 0,
                dateAddedSecs = nowSecs - 1L,
                nowMs = nowMs,
            ),
        )
    }

    @Test
    fun acceptsFreshScreenshotByDisplayNamePrefix() {
        assertTrue(
            ScreenshotFilter.isScreenshotCandidate(
                relativePath = "Pictures/Captures/",
                displayName = "Screenshot_20261226.jpg",
                isPending = 0,
                dateAddedSecs = nowSecs - 5L,
                nowMs = nowMs,
            ),
        )
    }

    @Test
    fun rejectsPendingScreenshot() {
        assertFalse(
            ScreenshotFilter.isScreenshotCandidate(
                relativePath = "Pictures/Screenshots/",
                displayName = "Screenshot_20261226-123800.png",
                isPending = 1,
                dateAddedSecs = nowSecs - 1L,
                nowMs = nowMs,
            ),
        )
    }

    @Test
    fun rejectsOldScreenshotAtOrBeyondFifteenSeconds() {
        assertFalse(
            ScreenshotFilter.isScreenshotCandidate(
                relativePath = "Pictures/Screenshots/",
                displayName = "Screenshot_20261226-123800.png",
                isPending = 0,
                dateAddedSecs = nowSecs - 15L,
                nowMs = nowMs,
            ),
        )
        assertFalse(
            ScreenshotFilter.isScreenshotCandidate(
                relativePath = "Pictures/Screenshots/",
                displayName = "Screenshot_20261226-123800.png",
                isPending = 0,
                dateAddedSecs = nowSecs - 120L,
                nowMs = nowMs,
            ),
        )
    }

    @Test
    fun rejectsNonScreenshotPhoto() {
        assertFalse(
            ScreenshotFilter.isScreenshotCandidate(
                relativePath = "DCIM/Camera/",
                displayName = "IMG_20261226_123800.jpg",
                isPending = 0,
                dateAddedSecs = nowSecs - 1L,
                nowMs = nowMs,
            ),
        )
    }

    @Test
    fun rejectsInvalidOrFarFutureTimestamps() {
        assertFalse(
            ScreenshotFilter.isScreenshotCandidate(
                relativePath = "Pictures/Screenshots/",
                displayName = "Screenshot_invalid.png",
                isPending = 0,
                dateAddedSecs = 0L,
                nowMs = nowMs,
            ),
        )
        assertFalse(
            ScreenshotFilter.isScreenshotCandidate(
                relativePath = "Pictures/Screenshots/",
                displayName = "Screenshot_future.png",
                isPending = 0,
                dateAddedSecs = nowSecs + 30L,
                nowMs = nowMs,
            ),
        )
    }

    @Test
    fun seenMediaIdRingDeduplicatesAndEvictsOldest() {
        val ring = SeenMediaIdRing(capacity = 3)
        assertTrue(ring.markSeenIfNew(10L))
        assertFalse(ring.markSeenIfNew(10L))
        assertTrue(ring.markSeenIfNew(11L))
        assertTrue(ring.markSeenIfNew(12L))
        assertTrue(ring.contains(10L))

        assertTrue(ring.markSeenIfNew(13L))
        assertFalse(ring.contains(10L))
        assertTrue(ring.contains(11L))
        assertTrue(ring.contains(12L))
        assertTrue(ring.contains(13L))
    }

    @Test
    fun sanitizeFilenameStripsTraversalAndFallsBack() {
        assertEquals(
            "Screenshot_1.png",
            ScreenshotFilter.sanitizeFilename("../../Screenshot 1.png", 42L, "image/png"),
        )
        assertEquals(
            "screenshot-42.jpg",
            ScreenshotFilter.sanitizeFilename(null, 42L, "image/jpeg"),
        )
        assertEquals(
            "screenshot-42.webp",
            ScreenshotFilter.sanitizeFilename("...", 42L, "image/webp"),
        )
    }

    @Test
    fun notificationIdForMediaIsDeterministicAndInRange() {
        val id1 = ScreenshotFilter.notificationIdForMedia(123456L)
        val id2 = ScreenshotFilter.notificationIdForMedia(123456L)
        assertEquals(id1, id2)
        assertTrue(id1 >= ScreenshotFilter.NOTIFICATION_ID_BASE)
        assertTrue(id1 < ScreenshotFilter.NOTIFICATION_ID_BASE + ScreenshotFilter.NOTIFICATION_ID_RANGE)
    }

    @Test
    fun sanitizeFilenameNormalizesJpgAndGif() {
        assertEquals(
            "screenshot-7.jpg",
            ScreenshotFilter.sanitizeFilename(null, 7L, "image/jpg"),
        )
        assertEquals(
            "screenshot-8.gif",
            ScreenshotFilter.sanitizeFilename("", 8L, "image/gif"),
        )
    }

    @Test
    fun normalizeImageMimeNormalizesAliasesAndRejectsNonImages() {
        assertEquals("image/jpeg", ScreenshotFilter.normalizeImageMime("image/jpg"))
        assertEquals("image/jpeg", ScreenshotFilter.normalizeImageMime("IMAGE/JPG; charset=binary"))
        assertEquals("image/jpeg", ScreenshotFilter.normalizeImageMime("image/pjpeg"))
        assertEquals("image/png", ScreenshotFilter.normalizeImageMime("image/x-png"))
        assertEquals("image/bmp", ScreenshotFilter.normalizeImageMime("image/x-ms-bmp"))
        assertEquals("image/webp", ScreenshotFilter.normalizeImageMime(" image/webp "))
        assertNull(ScreenshotFilter.normalizeImageMime("text/plain"))
        assertNull(ScreenshotFilter.normalizeImageMime(""))
        assertNull(ScreenshotFilter.normalizeImageMime(null))
    }

    @Test
    fun sniffImageMimeDetectsStandardAndNonStandardMagicBytes() {
        val png = byteArrayOf(0x89.toByte(), 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A)
        assertEquals("image/png", ScreenshotFilter.sniffImageMime(png))

        val jpeg = byteArrayOf(0xFF.toByte(), 0xD8.toByte(), 0xFF.toByte(), 0xE0.toByte())
        assertEquals("image/jpeg", ScreenshotFilter.sniffImageMime(jpeg))

        val gif87 = "GIF87a".toByteArray(Charsets.US_ASCII)
        val gif89 = "GIF89a".toByteArray(Charsets.US_ASCII)
        assertEquals("image/gif", ScreenshotFilter.sniffImageMime(gif87))
        assertEquals("image/gif", ScreenshotFilter.sniffImageMime(gif89))

        val webp = "RIFF\u0000\u0000\u0000\u0000WEBP".toByteArray(Charsets.ISO_8859_1)
        assertEquals("image/webp", ScreenshotFilter.sniffImageMime(webp))

        val bmp = byteArrayOf('B'.code.toByte(), 'M'.code.toByte(), 0x00, 0x00)
        assertEquals("image/bmp", ScreenshotFilter.sniffImageMime(bmp))

        val heic = "\u0000\u0000\u0000\u0018ftypheic".toByteArray(Charsets.ISO_8859_1)
        val heif = "\u0000\u0000\u0000\u0018ftypmif1".toByteArray(Charsets.ISO_8859_1)
        val avif = "\u0000\u0000\u0000\u0018ftypavif".toByteArray(Charsets.ISO_8859_1)
        assertEquals("image/heic", ScreenshotFilter.sniffImageMime(heic))
        assertEquals("image/heif", ScreenshotFilter.sniffImageMime(heif))
        assertEquals("image/avif", ScreenshotFilter.sniffImageMime(avif))

        assertNull(ScreenshotFilter.sniffImageMime(byteArrayOf(0x01, 0x02, 0x03)))
        assertNull(ScreenshotFilter.sniffImageMime(png, length = 4))
    }

    @Test
    fun resolveImageMimePrefersMagicBytesThenNormalizedDeclared() {
        assertEquals("image/png", ScreenshotFilter.resolveImageMime("image/png", "image/jpeg"))
        assertEquals("image/jpeg", ScreenshotFilter.resolveImageMime(null, "image/jpg"))
        assertEquals("image/png", ScreenshotFilter.resolveImageMime(null, "application/octet-stream"))
        assertEquals("image/png", ScreenshotFilter.resolveImageMime(null, null))
    }

    @Test
    fun isStandardUploadMimeAcceptsOnlyWebFormats() {
        assertTrue(ScreenshotFilter.isStandardUploadMime("image/png"))
        assertTrue(ScreenshotFilter.isStandardUploadMime("image/jpeg"))
        assertTrue(ScreenshotFilter.isStandardUploadMime("image/webp"))
        assertTrue(ScreenshotFilter.isStandardUploadMime("image/gif"))
        assertFalse(ScreenshotFilter.isStandardUploadMime("image/jpg"))
        assertFalse(ScreenshotFilter.isStandardUploadMime("image/heic"))
        assertFalse(ScreenshotFilter.isStandardUploadMime("image/heif"))
        assertFalse(ScreenshotFilter.isStandardUploadMime("image/avif"))
        assertFalse(ScreenshotFilter.isStandardUploadMime("image/bmp"))
    }

    @Test
    fun replaceExtensionSwapsOrAppendsExtension() {
        assertEquals("Screenshot_1.jpg", ScreenshotFilter.replaceExtension("Screenshot_1.heic", "jpg"))
        assertEquals("capture.jpg", ScreenshotFilter.replaceExtension("capture", ".jpg"))
        assertEquals("photo.raw.jpg", ScreenshotFilter.replaceExtension("photo.raw.bmp", "jpg"))
    }
}
