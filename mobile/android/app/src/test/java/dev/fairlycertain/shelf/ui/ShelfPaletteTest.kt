package dev.fairlycertain.shelf.ui

import org.junit.Assert.assertEquals
import org.junit.Assert.assertSame
import org.junit.Assert.assertTrue
import org.junit.Test

class ShelfPaletteTest {

    @Test
    fun darkPaletteTextPairsMeetFiveToOneContrast() {
        assertTextPairs(ShelfPalette.dark, "dark")
    }

    @Test
    fun lightPaletteTextPairsMeetFiveToOneContrast() {
        assertTextPairs(ShelfPalette.light, "light")
    }

    @Test
    fun darkPaletteOutlineMeetsThreePointTwoContrast() {
        assertOutlineContrast(ShelfPalette.dark, "dark")
    }

    @Test
    fun lightPaletteOutlineMeetsThreePointTwoContrast() {
        assertOutlineContrast(ShelfPalette.light, "light")
    }

    @Test
    fun surfaceContainerIsLighterThanBackgroundInBothThemes() {
        val darkCardLum = ShelfPalette.relativeLuminance(ShelfPalette.dark.surfaceContainer)
        val darkBgLum = ShelfPalette.relativeLuminance(ShelfPalette.dark.background)
        assertTrue(
            "dark surfaceContainer ($darkCardLum) must be strictly lighter than background ($darkBgLum)",
            darkCardLum > darkBgLum,
        )

        val lightCardLum = ShelfPalette.relativeLuminance(ShelfPalette.light.surfaceContainer)
        val lightBgLum = ShelfPalette.relativeLuminance(ShelfPalette.light.background)
        assertTrue(
            "light surfaceContainer ($lightCardLum) must be strictly lighter than background ($lightBgLum)",
            lightCardLum > lightBgLum,
        )
    }

    @Test
    fun forDarkThemeSelectsExpectedTokens() {
        assertSame(ShelfPalette.dark, ShelfPalette.forDarkTheme(true))
        assertSame(ShelfPalette.light, ShelfPalette.forDarkTheme(false))
    }

    @Test
    fun contrastRatioKnownValues() {
        assertEquals(21.0, ShelfPalette.contrastRatio(0xFF000000.toInt(), 0xFFFFFFFF.toInt()), 0.01)
        assertEquals(1.0, ShelfPalette.contrastRatio(0xFF777777.toInt(), 0xFF777777.toInt()), 0.001)
    }

    private fun assertTextPairs(palette: PaletteTokens, themeName: String) {
        val pairs = listOf(
            "onSurface/background" to (palette.onSurface to palette.background),
            "onSurface/surfaceContainer" to (palette.onSurface to palette.surfaceContainer),
            "onSurface/surfaceContainerLow" to (palette.onSurface to palette.surfaceContainerLow),
            "onSurface/surfaceContainerLowest" to (palette.onSurface to palette.surfaceContainerLowest),
            "onSurfaceVariant/background" to (palette.onSurfaceVariant to palette.background),
            "onSurfaceVariant/surfaceContainer" to (palette.onSurfaceVariant to palette.surfaceContainer),
            "onPrimary/primary" to (palette.onPrimary to palette.primary),
            "onPrimaryContainer/primaryContainer" to (palette.onPrimaryContainer to palette.primaryContainer),
            "onSecondary/secondary" to (palette.onSecondary to palette.secondary),
            "onSecondaryContainer/secondaryContainer" to (palette.onSecondaryContainer to palette.secondaryContainer),
            "onTertiaryContainer/tertiaryContainer" to (palette.onTertiaryContainer to palette.tertiaryContainer),
            "onError/error" to (palette.onError to palette.error),
            "onErrorContainer/errorContainer" to (palette.onErrorContainer to palette.errorContainer),
            "inverseOnSurface/inverseSurface" to (palette.inverseOnSurface to palette.inverseSurface),
            "inversePrimary/inverseSurface" to (palette.inversePrimary to palette.inverseSurface),
            "tertiary/surfaceContainer" to (palette.tertiary to palette.surfaceContainer),
        )
        for ((name, colors) in pairs) {
            val (fg, bg) = colors
            val ratio = ShelfPalette.contrastRatio(fg, bg)
            assertTrue(
                "$themeName $name contrast ${"%.2f".format(ratio)}:1 must be >= 5.0:1 " +
                    "(${hex(fg)} on ${hex(bg)})",
                ratio >= 5.0,
            )
        }
    }

    private fun assertOutlineContrast(palette: PaletteTokens, themeName: String) {
        val pairs = listOf(
            "outline/surfaceContainer" to (palette.outline to palette.surfaceContainer),
            "outline/background" to (palette.outline to palette.background),
        )
        for ((name, colors) in pairs) {
            val (fg, bg) = colors
            val ratio = ShelfPalette.contrastRatio(fg, bg)
            assertTrue(
                "$themeName $name contrast ${"%.2f".format(ratio)}:1 must be >= 3.2:1 " +
                    "(${hex(fg)} on ${hex(bg)})",
                ratio >= 3.2,
            )
        }
    }

    private fun hex(argb: Int): String = "#%06X".format(argb and 0xFFFFFF)
}
