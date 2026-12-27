package dev.fairlycertain.shelf.personal

import android.content.Context
import android.content.Intent
import android.content.res.ColorStateList
import android.content.res.Configuration
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.ColorFilter
import android.graphics.Paint
import android.graphics.Path
import android.graphics.PixelFormat
import android.graphics.Typeface
import android.graphics.drawable.Drawable
import android.graphics.drawable.GradientDrawable
import android.graphics.drawable.RippleDrawable
import android.inputmethodservice.InputMethodService
import android.text.TextUtils
import android.util.TypedValue
import android.view.Gravity
import android.view.HapticFeedbackConstants
import android.view.View
import android.view.ViewGroup
import android.view.inputmethod.EditorInfo
import android.view.inputmethod.InputMethodManager
import android.widget.HorizontalScrollView
import android.widget.ImageButton
import android.widget.ImageView
import android.widget.LinearLayout
import android.widget.TextView
import android.widget.Toast
import androidx.core.view.ViewCompat
import androidx.core.view.WindowInsetsCompat
import dev.fairlycertain.shelf.R
import dev.fairlycertain.shelf.ShelfApp
import dev.fairlycertain.shelf.data.ClipboardGuard
import dev.fairlycertain.shelf.data.InboxItem
import dev.fairlycertain.shelf.data.ShelfApiException
import dev.fairlycertain.shelf.ui.PaletteTokens
import dev.fairlycertain.shelf.ui.ShelfPalette
import dev.fairlycertain.shelf.ui.formatAge
import dev.fairlycertain.shelf.ui.formatProvenance
import dev.fairlycertain.shelf.ui.parseColourClip
import dev.fairlycertain.shelf.ui.toPlainLine
import dev.fairlycertain.shelf.ui.trimCommonIndent
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import java.util.concurrent.atomic.AtomicLong

/**
 * Clipboard-only secondary IME. Displays up to 12 recent Shelf text clips for 1-tap paste,
 * then immediately returns to the user's primary keyboard. Never observes or logs keystrokes.
 */
class ShelfClipboardImeService : InputMethodService() {
    private val imeScope = CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate)
    private val sessionGeneration = AtomicLong(0L)
    private var loadJob: Job? = null
    private var fetchClipJob: Job? = null
    private var cachedClips: List<InboxItem> = emptyList()
    private var cachedPairingId: String? = null

    private var statusContainer: LinearLayout? = null
    private var statusView: TextView? = null
    private var retryButton: TextView? = null
    private var rowsContainer: LinearLayout? = null
    private var scrollView: CappedHorizontalScrollView? = null

    private val shelfApp: ShelfApp
        get() = applicationContext as ShelfApp

    override fun onCreateInputView(): View {
        val colors = paletteForCurrentTheme()
        val baseHorizontalPadding = dp(10)
        val baseTopPadding = dp(4)
        val baseBottomPadding = dp(10)

        val root = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setBackgroundColor(colors.surface)
            layoutParams = ViewGroup.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT,
            )
            setPadding(baseHorizontalPadding, baseTopPadding, baseHorizontalPadding, baseBottomPadding)
        }

        // Android 15-17 edge-to-edge: pad bottom/sides for navigation bars so the IME isn't obscured.
        ViewCompat.setOnApplyWindowInsetsListener(root) { view, insets ->
            val navInsets = insets.getInsets(WindowInsetsCompat.Type.navigationBars())
            view.setPadding(
                baseHorizontalPadding + navInsets.left,
                baseTopPadding,
                baseHorizontalPadding + navInsets.right,
                baseBottomPadding + navInsets.bottom,
            )
            insets
        }
        ViewCompat.requestApplyInsets(root)

        val topBar = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            minimumHeight = dp(48)
            layoutParams = LinearLayout.LayoutParams(
                LinearLayout.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT,
            )
        }

        val backButton = buildIconBarButton(
            contentDesc = getString(R.string.personal_ime_back_to_keyboard),
            icon = BackArrowDrawable(colors.onSurface),
            colors = colors,
            onClick = { returnToPreviousKeyboard() },
        )
        topBar.addView(backButton)

        val title = TextView(this).apply {
            text = getString(R.string.app_name)
            setTextColor(colors.onSurface)
            setTextSize(TypedValue.COMPLEX_UNIT_SP, 15f)
            typeface = Typeface.create(Typeface.DEFAULT, 600, false)
            maxLines = 1
            ellipsize = TextUtils.TruncateAt.END
            setPadding(dp(4), 0, dp(8), 0)
        }
        topBar.addView(title)

        val spacer = View(this).apply {
            layoutParams = LinearLayout.LayoutParams(0, 1, 1f)
        }
        topBar.addView(spacer)

        val openAppButton = buildIconBarButton(
            contentDesc = getString(R.string.personal_ime_open_app),
            icon = OpenInNewDrawable(colors.onSurfaceVariant),
            colors = colors,
            onClick = { openShelfApp() },
        )
        topBar.addView(openAppButton)

        root.addView(topBar)

        val statusBox = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            gravity = Gravity.CENTER
            minimumHeight = dp(96)
            setPadding(dp(16), dp(20), dp(16), dp(20))
            layoutParams = LinearLayout.LayoutParams(
                LinearLayout.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT,
            )
        }

        val status = TextView(this).apply {
            text = getString(R.string.personal_ime_loading)
            setTextColor(colors.onSurfaceVariant)
            setTextSize(TypedValue.COMPLEX_UNIT_SP, 13f)
            gravity = Gravity.CENTER
            layoutParams = LinearLayout.LayoutParams(
                LinearLayout.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT,
            )
        }
        statusView = status
        statusBox.addView(status)

        val retry = TextView(this).apply {
            text = getString(R.string.action_retry)
            setTextColor(colors.onPrimary)
            setTextSize(TypedValue.COMPLEX_UNIT_SP, 13f)
            typeface = Typeface.create(Typeface.DEFAULT, 600, false)
            gravity = Gravity.CENTER
            minHeight = dp(40)
            visibility = View.GONE
            setPadding(dp(18), dp(8), dp(18), dp(8))
            isClickable = true
            isFocusable = true
            background = buildRippleBackground(
                fillColor = colors.primary,
                strokeColor = null,
                cornerRadiusPx = dp(20).toFloat(),
                rippleColor = colors.onPrimary,
                rippleAlpha = 0x26,
            )
            layoutParams = LinearLayout.LayoutParams(
                LinearLayout.LayoutParams.WRAP_CONTENT,
                ViewGroup.LayoutParams.WRAP_CONTENT,
            ).apply {
                topMargin = dp(12)
            }
            setOnClickListener {
                it.performHapticFeedback(HapticFeedbackConstants.KEYBOARD_TAP)
                loadRecentClips(silent = false)
            }
        }
        retryButton = retry
        statusBox.addView(retry)

        statusContainer = statusBox
        root.addView(statusBox)

        val strip = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            layoutParams = ViewGroup.LayoutParams(
                ViewGroup.LayoutParams.WRAP_CONTENT,
                ViewGroup.LayoutParams.WRAP_CONTENT,
            )
        }
        rowsContainer = strip

        val maxHeightPx = (resources.displayMetrics.heightPixels * MAX_STRIP_HEIGHT_RATIO).toInt()
        val hScroll = CappedHorizontalScrollView(this, maxHeightPx).apply {
            isHorizontalScrollBarEnabled = false
            visibility = View.GONE
            layoutParams = LinearLayout.LayoutParams(
                LinearLayout.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT,
            ).apply {
                topMargin = dp(6)
            }
            addView(strip)
        }
        scrollView = hScroll
        root.addView(hScroll)

        return root
    }

    override fun onStartInputView(info: EditorInfo?, restarting: Boolean) {
        super.onStartInputView(info, restarting)
        sessionGeneration.incrementAndGet()
        fetchClipJob?.cancel()
        scrollView?.visibility = View.GONE
        loadRecentClips(silent = false)
    }

    override fun onFinishInputView(finishingInput: Boolean) {
        sessionGeneration.incrementAndGet()
        loadJob?.cancel()
        fetchClipJob?.cancel()
        scrollView?.visibility = View.GONE
        rowsContainer?.removeAllViews()
        super.onFinishInputView(finishingInput)
    }

    override fun onDestroy() {
        imeScope.cancel()
        super.onDestroy()
    }

    private fun loadRecentClips(silent: Boolean) {
        loadJob?.cancel()
        fetchClipJob?.cancel()
        val loadSession = sessionGeneration.get()

        loadJob = imeScope.launch {
            val config = withContext(Dispatchers.IO) { shelfApp.credentialsStore.current() }
            if (sessionGeneration.get() != loadSession) return@launch
            if (config == null) {
                cachedClips = emptyList()
                cachedPairingId = null
                rowsContainer?.removeAllViews()
                showStatus(getString(R.string.personal_ime_not_paired), showRetry = false)
                return@launch
            }
            val canSearch = config.hasCapability("search:read")
            val canReadNow = config.hasCapability("now:read")
            if (!canSearch && !canReadNow) {
                cachedClips = emptyList()
                cachedPairingId = null
                rowsContainer?.removeAllViews()
                showStatus(getString(R.string.personal_ime_no_read_cap), showRetry = false)
                return@launch
            }
            if (cachedPairingId != config.pairingId) {
                cachedClips = emptyList()
                cachedPairingId = config.pairingId
                rowsContainer?.removeAllViews()
            }

            val hadMatchingCache = cachedClips.isNotEmpty()
            if (hadMatchingCache) {
                renderClips(cachedClips)
            } else if (!silent) {
                showStatus(getString(R.string.personal_ime_loading), showRetry = false)
            }

            val result = withContext(Dispatchers.IO) {
                if (canSearch) {
                    shelfApp.apiClient.search(
                        config = config,
                        query = "",
                        kind = null,
                        mode = "exact",
                        limit = MAX_CLIP_COUNT,
                    ).map { it.items }
                } else {
                    shelfApp.apiClient.getNow(config).map { listOfNotNull(it.item) }
                }
            }
            if (sessionGeneration.get() != loadSession) return@launch

            result.fold(
                onSuccess = { items ->
                    // GET /search omits item.text; accept text-compatible items with previewText too.
                    val textItems = items
                        .filter { isTextCompatibleItem(it) }
                        .take(MAX_CLIP_COUNT)
                    cachedPairingId = config.pairingId
                    cachedClips = textItems
                    if (textItems.isEmpty()) {
                        rowsContainer?.removeAllViews()
                        showStatus(getString(R.string.personal_ime_empty), showRetry = false)
                    } else {
                        renderClips(textItems)
                    }
                },
                onFailure = { err ->
                    val isAuthError = err is ShelfApiException && (err.isUnauthorized || err.isForbidden)
                    if (isAuthError) {
                        cachedClips = emptyList()
                        cachedPairingId = null
                        rowsContainer?.removeAllViews()
                        showStatus(getString(R.string.personal_ime_error), showRetry = true)
                    } else if (!hadMatchingCache) {
                        showStatus(getString(R.string.personal_ime_error), showRetry = true)
                    }
                },
            )
        }
    }

    private fun isTextCompatibleItem(item: InboxItem): Boolean =
        !item.kind.equals("image", ignoreCase = true) &&
            !item.kind.equals("file", ignoreCase = true) &&
            (!item.text.isNullOrEmpty() || item.previewText.isNotEmpty())

    private fun showStatus(message: String, showRetry: Boolean) {
        scrollView?.visibility = View.GONE
        statusView?.text = message
        retryButton?.visibility = if (showRetry) View.VISIBLE else View.GONE
        statusContainer?.visibility = View.VISIBLE
    }

    private fun restoreClipsIfAvailable() {
        if (cachedClips.isNotEmpty()) {
            statusContainer?.visibility = View.GONE
            scrollView?.visibility = View.VISIBLE
        }
    }

    private fun renderClips(items: List<InboxItem>) {
        val container = rowsContainer ?: return
        val colors = paletteForCurrentTheme()
        container.removeAllViews()

        val useSingleRow = resources.configuration.fontScale >= 1.5f || items.size <= 1
        val rowCount = if (useSingleRow) 1 else 2
        val rows = Array(rowCount) { rowIndex ->
            LinearLayout(this).apply {
                orientation = LinearLayout.HORIZONTAL
                layoutParams = LinearLayout.LayoutParams(
                    LinearLayout.LayoutParams.WRAP_CONTENT,
                    LinearLayout.LayoutParams.WRAP_CONTENT,
                ).apply {
                    if (rowIndex > 0) topMargin = dp(8)
                }
            }
        }

        items.forEachIndexed { index, item ->
            val targetRow = rows[index % rowCount]
            targetRow.addView(buildClipCard(item, colors))
        }

        rows.forEach { container.addView(it) }
        statusContainer?.visibility = View.GONE
        scrollView?.visibility = View.VISIBLE
    }

    private fun buildClipCard(item: InboxItem, colors: PaletteTokens): View {
        val isCode = item.kind.equals("code", ignoreCase = true)
        val isColour = item.kind.equals("colour", ignoreCase = true) ||
            item.kind.equals("color", ignoreCase = true)
        val rawBody = item.previewText.ifBlank { item.text.orEmpty() }
        val displayText = if (isCode) {
            trimCommonIndent(rawBody).trim()
        } else {
            rawBody.trim().replace('\n', ' ')
        }
        val parsedColour = if (isColour) parseColourClip(item.text ?: item.previewText) else null

        val provenance = formatProvenance(item, multiDevice = false).toPlainLine()
        val age = formatAge(item.updatedAtMs.takeIf { it > 0L } ?: item.createdAtMs)
        val footerText = listOfNotNull(
            provenance.takeIf { it.isNotBlank() },
            age.takeIf { it.isNotBlank() },
        ).joinToString(" · ")

        val baseWidthDp = if (resources.configuration.fontScale >= 1.3f) 220 else 188
        val cardWidthPx = dp(baseWidthDp.coerceIn(168, 240))

        return LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            background = buildRippleBackground(
                fillColor = colors.surfaceContainer,
                strokeColor = colors.outlineVariant,
                cornerRadiusPx = dp(10).toFloat(),
                rippleColor = colors.onSurface,
                rippleAlpha = 0x1F,
            )
            isClickable = true
            isFocusable = true
            setPadding(dp(12), dp(9), dp(12), dp(9))
            layoutParams = LinearLayout.LayoutParams(
                cardWidthPx,
                ViewGroup.LayoutParams.WRAP_CONTENT,
            ).apply {
                marginEnd = dp(8)
            }
            setOnClickListener {
                it.performHapticFeedback(HapticFeedbackConstants.KEYBOARD_TAP)
                handleClipTap(item)
            }

            if (parsedColour != null) {
                val swatchRow = LinearLayout(this@ShelfClipboardImeService).apply {
                    orientation = LinearLayout.HORIZONTAL
                    gravity = Gravity.CENTER_VERTICAL
                    layoutParams = LinearLayout.LayoutParams(
                        LinearLayout.LayoutParams.MATCH_PARENT,
                        ViewGroup.LayoutParams.WRAP_CONTENT,
                    )
                }
                val swatch = View(this@ShelfClipboardImeService).apply {
                    background = GradientDrawable().apply {
                        setColor(parsedColour.argb)
                        cornerRadius = dp(4).toFloat()
                        setStroke(dp(1), colors.outline)
                    }
                    layoutParams = LinearLayout.LayoutParams(dp(16), dp(16)).apply {
                        marginEnd = dp(8)
                    }
                }
                swatchRow.addView(swatch)

                val hexLabel = TextView(this@ShelfClipboardImeService).apply {
                    text = parsedColour.hexLabel
                    setTextColor(colors.onSurface)
                    setTextSize(TypedValue.COMPLEX_UNIT_SP, 13f)
                    typeface = Typeface.MONOSPACE
                    setLines(2)
                    gravity = Gravity.CENTER_VERTICAL
                    ellipsize = TextUtils.TruncateAt.END
                    layoutParams = LinearLayout.LayoutParams(
                        0,
                        ViewGroup.LayoutParams.WRAP_CONTENT,
                        1f,
                    )
                }
                swatchRow.addView(hexLabel)
                addView(swatchRow)
            } else {
                val body = TextView(this@ShelfClipboardImeService).apply {
                    text = displayText
                    setTextColor(colors.onSurface)
                    setTextSize(TypedValue.COMPLEX_UNIT_SP, if (isCode) 12.5f else 13f)
                    if (isCode) {
                        typeface = Typeface.MONOSPACE
                    }
                    setLines(2)
                    ellipsize = TextUtils.TruncateAt.END
                }
                addView(body)
            }

            val meta = TextView(this@ShelfClipboardImeService).apply {
                text = footerText
                setTextColor(colors.onSurfaceVariant)
                setTextSize(TypedValue.COMPLEX_UNIT_SP, 11f)
                fontFeatureSettings = "tnum"
                setLines(1)
                ellipsize = TextUtils.TruncateAt.END
                setPadding(0, dp(4), 0, 0)
            }
            addView(meta)
        }
    }

    private fun handleClipTap(item: InboxItem) {
        fetchClipJob?.cancel()
        val tapSession = sessionGeneration.get()
        fetchClipJob = imeScope.launch {
            val config = withContext(Dispatchers.IO) { shelfApp.credentialsStore.current() }
            if (sessionGeneration.get() != tapSession) {
                showBriefToast(R.string.personal_ime_session_changed)
                return@launch
            }
            if (config == null || config.pairingId != cachedPairingId) {
                cachedClips = emptyList()
                cachedPairingId = null
                rowsContainer?.removeAllViews()
                showStatus(getString(R.string.personal_ime_not_paired), showRetry = false)
                return@launch
            }

            val inlineText = item.text
            if (inlineText != null && item.presence == "here" && !item.truncated && inlineText.isNotEmpty()) {
                if (inlineText.toByteArray(Charsets.UTF_8).size > ClipboardGuard.MAX_CLIPBOARD_BYTES) {
                    restoreClipsIfAvailable()
                    showBriefToast("Could not load full clip.")
                } else {
                    commitClipAndReturn(inlineText, tapSession)
                }
                return@launch
            }

            showStatus(getString(R.string.personal_ime_fetching_clip), showRetry = false)
            val result = withContext(Dispatchers.IO) {
                shelfApp.apiClient.getItem(config, item.id)
            }
            if (sessionGeneration.get() != tapSession) {
                showBriefToast(R.string.personal_ime_session_changed)
                return@launch
            }

            result.fold(
                onSuccess = { fetched ->
                    val fullText = fetched.text
                    val isComplete = fullText != null &&
                        fetched.presence == "here" &&
                        !fetched.truncated &&
                        fullText.isNotEmpty() &&
                        fullText.toByteArray(Charsets.UTF_8).size <= ClipboardGuard.MAX_CLIPBOARD_BYTES
                    if (!isComplete) {
                        restoreClipsIfAvailable()
                        showBriefToast("Could not load full clip.")
                    } else {
                        commitClipAndReturn(fullText, tapSession)
                    }
                },
                onFailure = { err ->
                    val isAuthError = err is ShelfApiException && (err.isUnauthorized || err.isForbidden)
                    if (isAuthError) {
                        cachedClips = emptyList()
                        cachedPairingId = null
                        rowsContainer?.removeAllViews()
                        showStatus(getString(R.string.personal_ime_error), showRetry = true)
                    } else {
                        restoreClipsIfAvailable()
                        showBriefToast(R.string.personal_ime_fetch_failed)
                    }
                },
            )
        }
    }

    private fun buildIconBarButton(
        contentDesc: String,
        icon: Drawable,
        colors: PaletteTokens,
        onClick: () -> Unit,
    ): ImageButton {
        val rippleMask = GradientDrawable().apply {
            shape = GradientDrawable.OVAL
            setColor(Color.WHITE)
        }
        val rippleColor = withAlpha(colors.onSurface, 0x24)
        return ImageButton(this).apply {
            contentDescription = contentDesc
            setImageDrawable(icon)
            scaleType = ImageView.ScaleType.CENTER
            background = RippleDrawable(
                ColorStateList.valueOf(rippleColor),
                null,
                rippleMask,
            )
            layoutParams = LinearLayout.LayoutParams(dp(48), dp(48))
            setOnClickListener {
                it.performHapticFeedback(HapticFeedbackConstants.KEYBOARD_TAP)
                onClick()
            }
        }
    }

    private fun buildRippleBackground(
        fillColor: Int,
        strokeColor: Int?,
        cornerRadiusPx: Float,
        rippleColor: Int,
        rippleAlpha: Int,
    ): RippleDrawable {
        val content = GradientDrawable().apply {
            setColor(fillColor)
            cornerRadius = cornerRadiusPx
            if (strokeColor != null) {
                setStroke(dp(1), strokeColor)
            }
        }
        val mask = GradientDrawable().apply {
            setColor(Color.WHITE)
            cornerRadius = cornerRadiusPx
        }
        return RippleDrawable(
            ColorStateList.valueOf(withAlpha(rippleColor, rippleAlpha)),
            content,
            mask,
        )
    }

    private fun commitClipAndReturn(text: String, expectedSession: Long) {
        if (sessionGeneration.get() != expectedSession) {
            showBriefToast(R.string.personal_ime_session_changed)
            return
        }
        val ic = currentInputConnection
        val committed = ic != null && ic.commitText(text, 1)
        if (committed) {
            returnToPreviousKeyboard()
        } else {
            restoreClipsIfAvailable()
            showBriefToast(R.string.personal_ime_commit_failed)
        }
    }

    private fun showBriefToast(messageRes: Int) {
        Toast.makeText(this, getString(messageRes), Toast.LENGTH_SHORT).show()
    }

    private fun showBriefToast(message: String) {
        Toast.makeText(this, message, Toast.LENGTH_SHORT).show()
    }

    private fun returnToPreviousKeyboard() {
        val switched = switchToPreviousInputMethod()
        if (!switched) {
            getSystemService(InputMethodManager::class.java)?.showInputMethodPicker()
        }
    }

    private fun openShelfApp() {
        val launchIntent = packageManager.getLaunchIntentForPackage(packageName) ?: return
        launchIntent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_SINGLE_TOP)
        startActivity(launchIntent)
    }

    private fun paletteForCurrentTheme(): PaletteTokens {
        val nightMode = resources.configuration.uiMode and Configuration.UI_MODE_NIGHT_MASK
        val isDark = nightMode == Configuration.UI_MODE_NIGHT_YES
        return ShelfPalette.forDarkTheme(isDark)
    }

    private fun withAlpha(color: Int, alpha: Int): Int =
        (color and 0x00FFFFFF) or ((alpha and 0xFF) shl 24)

    private fun dp(value: Int): Int =
        TypedValue.applyDimension(
            TypedValue.COMPLEX_UNIT_DIP,
            value.toFloat(),
            resources.displayMetrics,
        ).toInt()

    private class CappedHorizontalScrollView(
        context: Context,
        private val maxHeightPx: Int,
    ) : HorizontalScrollView(context) {
        override fun onMeasure(widthMeasureSpec: Int, heightMeasureSpec: Int) {
            val cappedHeightSpec = if (maxHeightPx > 0) {
                MeasureSpec.makeMeasureSpec(maxHeightPx, MeasureSpec.AT_MOST)
            } else {
                heightMeasureSpec
            }
            super.onMeasure(widthMeasureSpec, cappedHeightSpec)
        }
    }

    private class BackArrowDrawable(tint: Int) : Drawable() {
        private val paint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
            color = tint
            style = Paint.Style.STROKE
            strokeWidth = 2f
            strokeCap = Paint.Cap.ROUND
            strokeJoin = Paint.Join.ROUND
        }
        private val path = Path()

        override fun draw(canvas: Canvas) {
            val b = bounds
            val cx = b.exactCenterX()
            val cy = b.exactCenterY()
            val size = minOf(b.width(), b.height()) * 0.42f
            paint.strokeWidth = (size * 0.14f).coerceAtLeast(1.5f)
            path.reset()
            path.moveTo(cx + size * 0.45f, cy)
            path.lineTo(cx - size * 0.45f, cy)
            path.moveTo(cx - size * 0.05f, cy - size * 0.4f)
            path.lineTo(cx - size * 0.45f, cy)
            path.lineTo(cx - size * 0.05f, cy + size * 0.4f)
            canvas.drawPath(path, paint)
        }

        override fun setAlpha(alpha: Int) {
            paint.alpha = alpha
        }

        override fun setColorFilter(colorFilter: ColorFilter?) {
            paint.colorFilter = colorFilter
        }

        @Deprecated("Deprecated in Java")
        override fun getOpacity(): Int = PixelFormat.TRANSLUCENT

        override fun getIntrinsicWidth(): Int = 24
        override fun getIntrinsicHeight(): Int = 24
    }

    private class OpenInNewDrawable(tint: Int) : Drawable() {
        private val paint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
            color = tint
            style = Paint.Style.STROKE
            strokeWidth = 2f
            strokeCap = Paint.Cap.ROUND
            strokeJoin = Paint.Join.ROUND
        }
        private val path = Path()

        override fun draw(canvas: Canvas) {
            val b = bounds
            val cx = b.exactCenterX()
            val cy = b.exactCenterY()
            val s = minOf(b.width(), b.height()) * 0.36f
            paint.strokeWidth = (s * 0.15f).coerceAtLeast(1.5f)
            path.reset()
            // Open box
            path.moveTo(cx, cy - s * 0.42f)
            path.lineTo(cx - s * 0.42f, cy - s * 0.42f)
            path.lineTo(cx - s * 0.42f, cy + s * 0.42f)
            path.lineTo(cx + s * 0.42f, cy + s * 0.42f)
            path.lineTo(cx + s * 0.42f, cy)
            // Arrow diagonal
            path.moveTo(cx - s * 0.08f, cy + s * 0.08f)
            path.lineTo(cx + s * 0.44f, cy - s * 0.44f)
            path.moveTo(cx + s * 0.14f, cy - s * 0.44f)
            path.lineTo(cx + s * 0.44f, cy - s * 0.44f)
            path.lineTo(cx + s * 0.44f, cy - s * 0.14f)
            canvas.drawPath(path, paint)
        }

        override fun setAlpha(alpha: Int) {
            paint.alpha = alpha
        }

        override fun setColorFilter(colorFilter: ColorFilter?) {
            paint.colorFilter = colorFilter
        }

        @Deprecated("Deprecated in Java")
        override fun getOpacity(): Int = PixelFormat.TRANSLUCENT

        override fun getIntrinsicWidth(): Int = 24
        override fun getIntrinsicHeight(): Int = 24
    }

    companion object {
        private const val MAX_CLIP_COUNT = 12
        private const val MAX_STRIP_HEIGHT_RATIO = 0.45f
    }
}
