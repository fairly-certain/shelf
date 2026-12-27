package dev.fairlycertain.shelf.ui

import kotlin.math.max
import kotlin.math.min
import kotlin.math.pow

/**
 * Shared ARGB palette tokens for Shelf Android.
 *
 * Intentionally contains zero Compose or Android framework imports so View-based surfaces such as
 * `ShelfClipboardImeService` and JVM unit tests read the exact same source of truth as
 * `ShelfTheme`.
 */
data class PaletteTokens(
    val background: Int,
    val surface: Int,
    val surfaceContainerLowest: Int,
    val surfaceContainerLow: Int,
    val surfaceContainer: Int,
    val surfaceContainerHigh: Int,
    val surfaceContainerHighest: Int,
    val onSurface: Int,
    val onSurfaceVariant: Int,
    val primary: Int,
    val onPrimary: Int,
    val primaryContainer: Int,
    val onPrimaryContainer: Int,
    val secondary: Int,
    val onSecondary: Int,
    val secondaryContainer: Int,
    val onSecondaryContainer: Int,
    val tertiary: Int,
    val onTertiary: Int,
    val tertiaryContainer: Int,
    val onTertiaryContainer: Int,
    val outline: Int,
    val outlineVariant: Int,
    val error: Int,
    val onError: Int,
    val errorContainer: Int,
    val onErrorContainer: Int,
    val inverseSurface: Int,
    val inverseOnSurface: Int,
    val inversePrimary: Int,
)

object ShelfPalette {
    val dark: PaletteTokens = PaletteTokens(
        background = 0xFF1F2022.toInt(),
        surface = 0xFF1F2022.toInt(),
        surfaceContainerLowest = 0xFF161719.toInt(),
        surfaceContainerLow = 0xFF26282B.toInt(),
        surfaceContainer = 0xFF2B2D30.toInt(),
        surfaceContainerHigh = 0xFF333538.toInt(),
        surfaceContainerHighest = 0xFF3D3F43.toInt(),
        onSurface = 0xFFF2F2F0.toInt(),
        onSurfaceVariant = 0xFFB9BABB.toInt(),
        primary = 0xFF7FB4FF.toInt(),
        onPrimary = 0xFF0B2247.toInt(),
        primaryContainer = 0xFF2A3C57.toInt(),
        onPrimaryContainer = 0xFFD3E3FF.toInt(),
        secondary = 0xFFB9BABB.toInt(),
        onSecondary = 0xFF1F2022.toInt(),
        secondaryContainer = 0xFF323E4E.toInt(),
        onSecondaryContainer = 0xFF7FB4FF.toInt(),
        tertiary = 0xFFFFC53D.toInt(),
        onTertiary = 0xFF1F2022.toInt(),
        tertiaryContainer = 0xFF4E3D12.toInt(),
        onTertiaryContainer = 0xFFFFE082.toInt(),
        outline = 0xFF8B8E93.toInt(),
        outlineVariant = 0xFF3F4145.toInt(),
        error = 0xFFFFA39C.toInt(),
        onError = 0xFF4A0D08.toInt(),
        errorContainer = 0xFF5A1F1B.toInt(),
        onErrorContainer = 0xFFFFDAD6.toInt(),
        inverseSurface = 0xFFF2F2F0.toInt(),
        inverseOnSurface = 0xFF1A1B1C.toInt(),
        inversePrimary = 0xFF154BAC.toInt(),
    )

    val light: PaletteTokens = PaletteTokens(
        background = 0xFFF1F1EE.toInt(),
        surface = 0xFFF1F1EE.toInt(),
        surfaceContainerLowest = 0xFFE8E8E4.toInt(),
        surfaceContainerLow = 0xFFF7F7F5.toInt(),
        surfaceContainer = 0xFFFFFFFF.toInt(),
        surfaceContainerHigh = 0xFFFFFFFF.toInt(),
        surfaceContainerHighest = 0xFFE4E4E0.toInt(),
        onSurface = 0xFF1A1B1C.toInt(),
        onSurfaceVariant = 0xFF4C4E51.toInt(),
        primary = 0xFF154BAC.toInt(),
        onPrimary = 0xFFFFFFFF.toInt(),
        primaryContainer = 0xFFD7E3FA.toInt(),
        onPrimaryContainer = 0xFF0B2F70.toInt(),
        secondary = 0xFF4C4E51.toInt(),
        onSecondary = 0xFFFFFFFF.toInt(),
        secondaryContainer = 0xFFD7DDE6.toInt(),
        onSecondaryContainer = 0xFF154BAC.toInt(),
        tertiary = 0xFF8F5600.toInt(),
        onTertiary = 0xFFFFFFFF.toInt(),
        tertiaryContainer = 0xFFFFEC9E.toInt(),
        onTertiaryContainer = 0xFF1A1B1C.toInt(),
        outline = 0xFF74777C.toInt(),
        outlineVariant = 0xFFD6D7D3.toInt(),
        error = 0xFFAC2117.toInt(),
        onError = 0xFFFFFFFF.toInt(),
        errorContainer = 0xFFFBE3E0.toInt(),
        onErrorContainer = 0xFF6B140D.toInt(),
        inverseSurface = 0xFF2B2D30.toInt(),
        inverseOnSurface = 0xFFF2F2F0.toInt(),
        inversePrimary = 0xFF7FB4FF.toInt(),
    )

    fun forDarkTheme(isDark: Boolean): PaletteTokens = if (isDark) dark else light

    /** Returns the WCAG relative luminance (0.0 to 1.0) of an opaque sRGB ARGB colour. */
    fun relativeLuminance(argb: Int): Double {
        val r = linearizeChannel(((argb ushr 16) and 0xFF) / 255.0)
        val g = linearizeChannel(((argb ushr 8) and 0xFF) / 255.0)
        val b = linearizeChannel((argb and 0xFF) / 255.0)
        return 0.2126 * r + 0.7152 * g + 0.0722 * b
    }

    /** Returns the WCAG 2.x contrast ratio (1.0 to 21.0) between two opaque ARGB colours. */
    fun contrastRatio(fgArgb: Int, bgArgb: Int): Double {
        val l1 = relativeLuminance(fgArgb)
        val l2 = relativeLuminance(bgArgb)
        return (max(l1, l2) + 0.05) / (min(l1, l2) + 0.05)
    }

    private fun linearizeChannel(srgb: Double): Double =
        if (srgb <= 0.04045) srgb / 12.92 else ((srgb + 0.055) / 1.055).pow(2.4)
}
