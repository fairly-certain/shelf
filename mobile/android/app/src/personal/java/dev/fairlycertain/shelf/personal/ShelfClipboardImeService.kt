package dev.fairlycertain.shelf.personal

import android.content.Intent
import android.content.res.Configuration
import android.graphics.Color
import android.graphics.Typeface
import android.graphics.drawable.GradientDrawable
import android.inputmethodservice.InputMethodService
import android.text.TextUtils
import android.util.TypedValue
import android.view.Gravity
import android.view.View
import android.view.ViewGroup
import android.view.inputmethod.EditorInfo
import android.view.inputmethod.InputMethodManager
import android.widget.HorizontalScrollView
import android.widget.LinearLayout
import android.widget.TextView
import android.widget.Toast
import androidx.core.view.ViewCompat
import androidx.core.view.WindowInsetsCompat
import dev.fairlycertain.shelf.R
import dev.fairlycertain.shelf.ShelfApp
import dev.fairlycertain.shelf.data.InboxItem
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
    private var hasRenderedClips = false

    private var statusView: TextView? = null
    private var rowsContainer: LinearLayout? = null
    private var scrollView: HorizontalScrollView? = null

    private val shelfApp: ShelfApp
        get() = applicationContext as ShelfApp

    override fun onCreateInputView(): View {
        val colors = paletteForCurrentTheme()
        val baseHorizontalPadding = dp(10)
        val baseTopPadding = dp(8)
        val baseBottomPadding = dp(12)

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
            layoutParams = LinearLayout.LayoutParams(
                LinearLayout.LayoutParams.MATCH_PARENT,
                dp(40),
            )
        }

        val title = TextView(this).apply {
            text = getString(R.string.app_name)
            setTextColor(colors.onSurface)
            setTextSize(TypedValue.COMPLEX_UNIT_SP, 15f)
            typeface = Typeface.DEFAULT_BOLD
            setPadding(dp(4), 0, dp(8), 0)
        }
        topBar.addView(title)

        val spacer = View(this).apply {
            layoutParams = LinearLayout.LayoutParams(0, 1, 1f)
        }
        topBar.addView(spacer)

        val refreshButton = buildBarButton(
            label = getString(R.string.personal_ime_refresh),
            colors = colors,
            onClick = { loadRecentClips() },
        )
        topBar.addView(refreshButton)

        val searchButton = buildBarButton(
            label = getString(R.string.personal_ime_search),
            colors = colors,
            onClick = { openShelfApp() },
        )
        topBar.addView(searchButton)

        val backButton = buildBarButton(
            label = getString(R.string.personal_ime_back_to_keyboard),
            colors = colors,
            emphasize = true,
            onClick = { returnToPreviousKeyboard() },
        )
        topBar.addView(backButton)

        root.addView(topBar)

        val status = TextView(this).apply {
            text = getString(R.string.personal_ime_loading)
            setTextColor(colors.onSurfaceMuted)
            setTextSize(TypedValue.COMPLEX_UNIT_SP, 13f)
            gravity = Gravity.CENTER
            layoutParams = LinearLayout.LayoutParams(
                LinearLayout.LayoutParams.MATCH_PARENT,
                dp(116),
            )
        }
        statusView = status
        root.addView(status)

        val strip = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            layoutParams = ViewGroup.LayoutParams(
                ViewGroup.LayoutParams.WRAP_CONTENT,
                ViewGroup.LayoutParams.WRAP_CONTENT,
            )
        }
        rowsContainer = strip

        val hScroll = HorizontalScrollView(this).apply {
            isHorizontalScrollBarEnabled = false
            visibility = View.GONE
            layoutParams = LinearLayout.LayoutParams(
                LinearLayout.LayoutParams.MATCH_PARENT,
                LinearLayout.LayoutParams.WRAP_CONTENT,
            ).apply {
                topMargin = dp(8)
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
        loadRecentClips()
    }

    override fun onFinishInputView(finishingInput: Boolean) {
        sessionGeneration.incrementAndGet()
        loadJob?.cancel()
        fetchClipJob?.cancel()
        super.onFinishInputView(finishingInput)
    }

    override fun onDestroy() {
        imeScope.cancel()
        super.onDestroy()
    }

    private fun loadRecentClips() {
        loadJob?.cancel()
        fetchClipJob?.cancel()
        hasRenderedClips = false
        val loadSession = sessionGeneration.get()
        showStatus(getString(R.string.personal_ime_loading))

        loadJob = imeScope.launch {
            val config = withContext(Dispatchers.IO) { shelfApp.credentialsStore.current() }
            if (sessionGeneration.get() != loadSession) return@launch
            if (config == null) {
                showStatus(getString(R.string.personal_ime_not_paired))
                return@launch
            }
            val canSearch = config.hasCapability("search:read")
            val canReadNow = config.hasCapability("now:read")
            if (!canSearch && !canReadNow) {
                showStatus(getString(R.string.personal_ime_no_read_cap))
                return@launch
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
                    if (textItems.isEmpty()) {
                        showStatus(getString(R.string.personal_ime_empty))
                    } else {
                        renderClips(textItems)
                    }
                },
                onFailure = {
                    showStatus(getString(R.string.personal_ime_error))
                },
            )
        }
    }

    private fun isTextCompatibleItem(item: InboxItem): Boolean =
        !item.kind.equals("image", ignoreCase = true) &&
            !item.kind.equals("file", ignoreCase = true) &&
            (!item.text.isNullOrEmpty() || item.previewText.isNotEmpty())

    private fun showStatus(message: String) {
        scrollView?.visibility = View.GONE
        statusView?.apply {
            text = message
            visibility = View.VISIBLE
        }
    }

    private fun restoreClipsIfAvailable() {
        if (hasRenderedClips) {
            statusView?.visibility = View.GONE
            scrollView?.visibility = View.VISIBLE
        }
    }

    private fun renderClips(items: List<InboxItem>) {
        val container = rowsContainer ?: return
        val colors = paletteForCurrentTheme()
        container.removeAllViews()

        val rowCount = if (items.size > 1) 2 else 1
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
        hasRenderedClips = true
        statusView?.visibility = View.GONE
        scrollView?.visibility = View.VISIBLE
    }

    private fun buildClipCard(item: InboxItem, colors: Palette): View {
        val displayText = item.previewText
            .ifBlank { item.text.orEmpty() }
            .trim()
            .replace('\n', ' ')
        val metaText = listOfNotNull(
            item.title?.takeIf { it.isNotBlank() },
            item.fromDevice?.takeIf { it.isNotBlank() },
        ).joinToString(" · ")

        val bg = GradientDrawable().apply {
            setColor(colors.card)
            cornerRadius = dp(8).toFloat()
            setStroke(dp(1), colors.border)
        }

        return LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            background = bg
            isClickable = true
            isFocusable = true
            setPadding(dp(10), dp(8), dp(10), dp(8))
            layoutParams = LinearLayout.LayoutParams(dp(192), dp(64)).apply {
                marginEnd = dp(8)
            }
            setOnClickListener {
                handleClipTap(item)
            }

            val body = TextView(this@ShelfClipboardImeService).apply {
                text = displayText
                setTextColor(colors.onSurface)
                setTextSize(TypedValue.COMPLEX_UNIT_SP, 13f)
                maxLines = if (metaText.isNotEmpty()) 1 else 2
                ellipsize = TextUtils.TruncateAt.END
            }
            addView(body)

            if (metaText.isNotEmpty()) {
                val meta = TextView(this@ShelfClipboardImeService).apply {
                    text = metaText
                    setTextColor(colors.onSurfaceMuted)
                    setTextSize(TypedValue.COMPLEX_UNIT_SP, 11f)
                    maxLines = 1
                    ellipsize = TextUtils.TruncateAt.END
                    setPadding(0, dp(3), 0, 0)
                }
                addView(meta)
            }
        }
    }

    private fun handleClipTap(item: InboxItem) {
        fetchClipJob?.cancel()
        val tapSession = sessionGeneration.get()
        val inlineText = item.text
        if (inlineText != null && !item.truncated) {
            commitClipAndReturn(inlineText, tapSession)
            return
        }

        showStatus(getString(R.string.personal_ime_fetching_clip))
        fetchClipJob = imeScope.launch {
            val config = withContext(Dispatchers.IO) { shelfApp.credentialsStore.current() }
            if (sessionGeneration.get() != tapSession) {
                showBriefToast(R.string.personal_ime_session_changed)
                return@launch
            }
            if (config == null) {
                showStatus(getString(R.string.personal_ime_not_paired))
                return@launch
            }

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
                    if (fullText.isNullOrEmpty()) {
                        restoreClipsIfAvailable()
                        showBriefToast(R.string.personal_ime_fetch_failed)
                    } else {
                        commitClipAndReturn(fullText, tapSession)
                    }
                },
                onFailure = {
                    restoreClipsIfAvailable()
                    showBriefToast(R.string.personal_ime_fetch_failed)
                },
            )
        }
    }

    private fun buildBarButton(
        label: String,
        colors: Palette,
        emphasize: Boolean = false,
        onClick: () -> Unit,
    ): TextView {
        val bg = GradientDrawable().apply {
            setColor(if (emphasize) colors.accentSurface else Color.TRANSPARENT)
            cornerRadius = dp(6).toFloat()
            if (!emphasize) {
                setStroke(dp(1), colors.border)
            }
        }
        return TextView(this).apply {
            text = label
            setTextColor(if (emphasize) colors.accentText else colors.onSurface)
            setTextSize(TypedValue.COMPLEX_UNIT_SP, 12f)
            typeface = if (emphasize) Typeface.DEFAULT_BOLD else Typeface.DEFAULT
            gravity = Gravity.CENTER
            background = bg
            isClickable = true
            isFocusable = true
            setPadding(dp(10), dp(6), dp(10), dp(6))
            layoutParams = LinearLayout.LayoutParams(
                LinearLayout.LayoutParams.WRAP_CONTENT,
                dp(32),
            ).apply {
                marginStart = dp(6)
            }
            setOnClickListener { onClick() }
        }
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

    private fun paletteForCurrentTheme(): Palette {
        val nightMode = resources.configuration.uiMode and Configuration.UI_MODE_NIGHT_MASK
        val isDark = nightMode == Configuration.UI_MODE_NIGHT_YES
        return if (isDark) {
            Palette(
                surface = Color.parseColor("#181A1F"),
                card = Color.parseColor("#23262E"),
                border = Color.parseColor("#323640"),
                onSurface = Color.parseColor("#F1F3F5"),
                onSurfaceMuted = Color.parseColor("#A0A7B4"),
                accentSurface = Color.parseColor("#E6ECF5"),
                accentText = Color.parseColor("#181A1F"),
            )
        } else {
            Palette(
                surface = Color.parseColor("#ECEEF2"),
                card = Color.parseColor("#FFFFFF"),
                border = Color.parseColor("#D5D9E2"),
                onSurface = Color.parseColor("#1A1D24"),
                onSurfaceMuted = Color.parseColor("#5F6673"),
                accentSurface = Color.parseColor("#1F2430"),
                accentText = Color.parseColor("#FFFFFF"),
            )
        }
    }

    private fun dp(value: Int): Int =
        TypedValue.applyDimension(
            TypedValue.COMPLEX_UNIT_DIP,
            value.toFloat(),
            resources.displayMetrics,
        ).toInt()

    private data class Palette(
        val surface: Int,
        val card: Int,
        val border: Int,
        val onSurface: Int,
        val onSurfaceMuted: Int,
        val accentSurface: Int,
        val accentText: Int,
    )

    companion object {
        private const val MAX_CLIP_COUNT = 12
    }
}
