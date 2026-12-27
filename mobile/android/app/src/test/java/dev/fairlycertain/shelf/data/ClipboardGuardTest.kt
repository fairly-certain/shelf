package dev.fairlycertain.shelf.data

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class ClipboardGuardTest {

    @Test
    fun sensitiveClipboardRequiresConfirmation() {
        var now = 100_000L
        val guard = ClipboardGuard(clockMs = { now })
        val board = LocalBoardSnapshot(
            isSensitive = true,
            timestampMs = 1_000L,
            isFromShelf = false,
            currentText = "secret-password",
        )
        val decision = guard.decideDesktopApply("item-1", "from-desktop", board)
        assertEquals(ApplyDecision.ConfirmNotification("sensitive_clipboard"), decision)
        assertFalse(guard.canOfferUndo())
    }

    @Test
    fun recentLocalCopyUnder60SecondsRequiresConfirmation() {
        var now = 100_000L
        val guard = ClipboardGuard(clockMs = { now })
        val board = LocalBoardSnapshot(
            isSensitive = false,
            timestampMs = now - 59_999L,
            isFromShelf = false,
            currentText = "fresh-local",
        )
        val decision = guard.decideDesktopApply("item-1", "from-desktop", board)
        assertEquals(ApplyDecision.ConfirmNotification("recent_local_copy"), decision)
    }

    @Test
    fun localCopyAtOrOlderThan60SecondsAppliesSilently() {
        var now = 100_000L
        val guard = ClipboardGuard(clockMs = { now })
        val board = LocalBoardSnapshot(
            isSensitive = false,
            timestampMs = now - 60_000L,
            isFromShelf = false,
            currentText = "old-local",
        )
        val decision = guard.decideDesktopApply("item-1", "from-desktop", board)
        assertEquals(ApplyDecision.ApplySilently, decision)
        assertFalse(guard.canOfferUndo())
        guard.commitAppliedWrite("item-1", "from-desktop", board)
        assertTrue(guard.canOfferUndo())
    }

    @Test
    fun unreadableBoardRequiresConfirmationWithoutMutatingUndoState() {
        var now = 100_000L
        val guard = ClipboardGuard(clockMs = { now })
        val board = LocalBoardSnapshot(
            isSensitive = false,
            timestampMs = 0L,
            isFromShelf = false,
            currentText = null,
            isBoardReadable = false,
        )
        val decision = guard.decideDesktopApply("item-unreadable", "from-desktop", board)
        assertEquals(ApplyDecision.ConfirmNotification("background_unreadable"), decision)
        assertFalse(guard.canOfferUndo())
        assertFalse(guard.isRecentEcho("from-desktop"))
        assertNull(guard.lastItemId())
    }

    @Test
    fun oversizedClipboardTextReturnsWriteFailed() {
        val guard = ClipboardGuard(clockMs = { 100_000L })
        val board = LocalBoardSnapshot(
            isSensitive = false,
            timestampMs = 0L,
            isFromShelf = false,
            currentText = "small",
            isBoardReadable = true,
        )
        val oversized = "a".repeat(ClipboardGuard.MAX_CLIPBOARD_BYTES + 1)
        val decision = guard.decideDesktopApply("item-big", oversized, board)
        assertEquals(ApplyDecision.WriteFailed("oversized"), decision)
        assertFalse(guard.canOfferUndo())
    }

    @Test
    fun decideDesktopApplyDoesNotCommitUntilCommitAppliedWrite() {
        var now = 100_000L
        val guard = ClipboardGuard(clockMs = { now })
        val board = LocalBoardSnapshot(
            isSensitive = false,
            timestampMs = now - 120_000L,
            isFromShelf = false,
            currentText = "prior",
            isBoardReadable = true,
        )
        assertEquals(ApplyDecision.ApplySilently, guard.decideDesktopApply("item-pending", "new-text", board))
        assertFalse(guard.canOfferUndo())
        assertFalse(guard.isRecentEcho("new-text"))
        assertNull(guard.lastItemId())

        guard.commitAppliedWrite("item-pending", "new-text", board)
        assertTrue(guard.canOfferUndo())
        assertTrue(guard.isRecentEcho("new-text"))
        assertEquals("item-pending", guard.lastItemId())
    }

    @Test
    fun peekUndoTextLeavesStateIntactUntilCommitUndoRestore() {
        var now = 200_000L
        val guard = ClipboardGuard(clockMs = { now })
        val board = LocalBoardSnapshot(
            isSensitive = false,
            timestampMs = now - 90_000L,
            isFromShelf = false,
            currentText = "prior-local-text",
            isBoardReadable = true,
        )
        assertEquals(ApplyDecision.ApplySilently, guard.decideDesktopApply("item-42", "desktop-text", board))
        guard.commitAppliedWrite("item-42", "desktop-text", board)

        val peeked = guard.peekUndoText(currentBoardText = "desktop-text", currentBoardIsFromShelf = true)
        assertEquals("prior-local-text", peeked)
        // Must still be intact if the subsequent write failed before committing.
        assertTrue(guard.canOfferUndo())
        assertEquals("item-42", guard.lastItemId())
        assertEquals("prior-local-text", guard.peekUndoText("desktop-text", true))

        guard.commitUndoRestore(peeked!!)
        assertFalse(guard.canOfferUndo())
        assertNull(guard.lastItemId())
        assertTrue(guard.shouldSuppressOutgoingCapture("prior-local-text", isSensitive = false, isFromShelf = false))
    }

    @Test
    fun twentyAlternatingDesktopAndPhoneCopiesHaveZeroEchoLoops() {
        var now = 1_000_000L
        val guard = ClipboardGuard(clockMs = { now })
        var boardText = "initial"
        var boardFromShelf = false
        var boardTs = now - 120_000L

        for (i in 1..20) {
            now += 1_000L
            if (i % 2 == 1) {
                // Desktop sends a new clip to the phone.
                val text = "desktop-clip-$i"
                val snapshot = LocalBoardSnapshot(
                    isSensitive = false,
                    timestampMs = boardTs,
                    isFromShelf = boardFromShelf,
                    currentText = boardText,
                )
                val decision = guard.decideDesktopApply("d-$i", text, snapshot)
                assertEquals("Step $i desktop apply should be silent", ApplyDecision.ApplySilently, decision)
                guard.commitAppliedWrite("d-$i", text, snapshot)
                boardText = text
                boardFromShelf = true
                boardTs = now

                // Clipboard listener fires for our own write — must be suppressed both with and without origin flag.
                assertTrue(guard.shouldSuppressOutgoingCapture(text, isSensitive = false, isFromShelf = true))
                assertTrue(guard.shouldSuppressOutgoingCapture(text, isSensitive = false, isFromShelf = false))
                // Re-delivery of same SSE event within 10s must skip as echo.
                assertEquals(ApplyDecision.SkipEcho, guard.decideDesktopApply("d-$i", text, snapshot))
            } else {
                // User copies on phone; outgoing capture proceeds, then SSE echoes it back.
                val text = "phone-clip-$i"
                assertFalse(guard.shouldSuppressOutgoingCapture(text, isSensitive = false, isFromShelf = false))
                guard.recordOutgoingCopy(text)
                boardText = text
                boardFromShelf = false
                boardTs = now

                val snapshot = LocalBoardSnapshot(
                    isSensitive = false,
                    timestampMs = boardTs,
                    isFromShelf = boardFromShelf,
                    currentText = boardText,
                )
                // Server SSE echoes the phone's own clip back — must skip with zero loop.
                assertEquals("Step $i phone echo must be skipped", ApplyDecision.SkipEcho, guard.decideDesktopApply("p-$i", text, snapshot))
                // Advance time past the 60s local recency guard so the next odd desktop copy applies silently.
                now += ClipboardGuard.LOCAL_RECENCY_GUARD_MS
            }
        }
    }

    @Test
    fun undoRestoresPriorTextAndSuppressesEcho() {
        var now = 200_000L
        val guard = ClipboardGuard(clockMs = { now })
        val board = LocalBoardSnapshot(
            isSensitive = false,
            timestampMs = now - 90_000L,
            isFromShelf = false,
            currentText = "prior-local-text",
        )
        assertEquals(ApplyDecision.ApplySilently, guard.decideDesktopApply("item-42", "desktop-text", board))
        guard.commitAppliedWrite("item-42", "desktop-text", board)

        val restored = guard.consumeUndoText(currentBoardText = "desktop-text", currentBoardIsFromShelf = true)
        assertEquals("prior-local-text", restored)
        assertFalse(guard.canOfferUndo())
        // Restoring the prior text must not bounce back as an outgoing copy.
        assertTrue(guard.shouldSuppressOutgoingCapture("prior-local-text", isSensitive = false, isFromShelf = false))
    }

    @Test
    fun undoRefusesToOverwriteWhenUserCopiedSomethingNew() {
        var now = 200_000L
        val guard = ClipboardGuard(clockMs = { now })
        val board = LocalBoardSnapshot(
            isSensitive = false,
            timestampMs = now - 90_000L,
            isFromShelf = false,
            currentText = "prior-local-text",
        )
        assertEquals(ApplyDecision.ApplySilently, guard.decideDesktopApply("item-42", "desktop-text", board))
        guard.commitAppliedWrite("item-42", "desktop-text", board)

        val restored = guard.consumeUndoText(currentBoardText = "newer-user-copy", currentBoardIsFromShelf = false)
        assertNull(restored)
        assertFalse(guard.canOfferUndo())
    }

    @Test
    fun sensitiveOutgoingCopyIsAlwaysSuppressed() {
        val guard = ClipboardGuard(clockMs = { 10_000L })
        assertTrue(guard.shouldSuppressOutgoingCapture("otp-123456", isSensitive = true, isFromShelf = false))
    }

    @Test
    fun clearUndoClearsBeforeImageDigestAndItemId() {
        var now = 300_000L
        val guard = ClipboardGuard(clockMs = { now })
        val board = LocalBoardSnapshot(
            isSensitive = false,
            timestampMs = now - 90_000L,
            isFromShelf = false,
            currentText = "prior-text",
        )
        guard.commitAppliedWrite("item-99", "desktop-text", board)
        assertTrue(guard.canOfferUndo())
        assertEquals("item-99", guard.lastItemId())

        guard.clearUndo()
        assertFalse(guard.canOfferUndo())
        assertNull(guard.lastItemId())
        assertNull(guard.peekUndoText("desktop-text", currentBoardIsFromShelf = true))
    }

    @Test
    fun handlesUnpairedSurrogatesConservativelyWithoutThrowing() {
        for (bad in listOf("\uD800", "\uDC00")) {
            val guard = ClipboardGuard(clockMs = { 500_000L })
            val badBoard = LocalBoardSnapshot(
                isSensitive = false,
                timestampMs = 400_000L,
                isFromShelf = false,
                currentText = "prior$bad",
            )
            // Valid incoming clip with corrupt local board text succeeds without crashing and does not save corrupt undo text.
            assertEquals(ApplyDecision.ApplySilently, guard.decideDesktopApply("item-ok", "valid-clip", badBoard))
            guard.commitAppliedWrite("item-ok", "valid-clip", badBoard)
            assertFalse(guard.canOfferUndo())

            // Corrupt incoming clip fails conservatively and never crashes.
            assertEquals(
                ApplyDecision.WriteFailed("invalid_unicode"),
                guard.decideDesktopApply("item-bad", "bad$bad", badBoard),
            )
            guard.commitAppliedWrite("item-bad", "bad$bad", badBoard)
            guard.recordConfirmedWrite("item-bad", "bad$bad", badBoard)
            guard.recordOutgoingCopy("bad$bad")
            assertTrue(guard.shouldSuppressOutgoingCapture("bad$bad", isSensitive = false, isFromShelf = false))
            assertFalse(guard.isRecentEcho("bad$bad"))
            assertNull(guard.peekUndoText("bad$bad", currentBoardIsFromShelf = true))
            assertNull(guard.consumeUndoText("bad$bad", currentBoardIsFromShelf = true))
            guard.commitUndoRestore("bad$bad")
        }
    }
}
