package dev.fairlycertain.shelf.ui

import android.app.UiModeManager
import android.os.Build
import androidx.compose.foundation.isSystemInDarkTheme
import androidx.compose.material3.ColorScheme
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Typography
import androidx.compose.material3.darkColorScheme
import androidx.compose.material3.lightColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.remember
import androidx.compose.runtime.staticCompositionLocalOf
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.sp

val LocalHighContrast = staticCompositionLocalOf { false }

val ShelfCodeTextStyle = TextStyle(
    fontFamily = FontFamily.Monospace,
    fontWeight = FontWeight.Normal,
    fontSize = 13.sp,
    lineHeight = 18.sp,
)

private val LightColors: ColorScheme = ShelfPalette.light.let { p ->
    lightColorScheme(
        primary = Color(p.primary),
        onPrimary = Color(p.onPrimary),
        primaryContainer = Color(p.primaryContainer),
        onPrimaryContainer = Color(p.onPrimaryContainer),
        secondary = Color(p.secondary),
        onSecondary = Color(p.onSecondary),
        secondaryContainer = Color(p.secondaryContainer),
        onSecondaryContainer = Color(p.onSecondaryContainer),
        tertiary = Color(p.tertiary),
        onTertiary = Color(p.onTertiary),
        tertiaryContainer = Color(p.tertiaryContainer),
        onTertiaryContainer = Color(p.onTertiaryContainer),
        background = Color(p.background),
        onBackground = Color(p.onSurface),
        surface = Color(p.surface),
        onSurface = Color(p.onSurface),
        surfaceVariant = Color(p.surfaceContainerLowest),
        onSurfaceVariant = Color(p.onSurfaceVariant),
        surfaceContainerLowest = Color(p.surfaceContainerLowest),
        surfaceContainerLow = Color(p.surfaceContainerLow),
        surfaceContainer = Color(p.surfaceContainer),
        surfaceContainerHigh = Color(p.surfaceContainerHigh),
        surfaceContainerHighest = Color(p.surfaceContainerHighest),
        outline = Color(p.outline),
        outlineVariant = Color(p.outlineVariant),
        error = Color(p.error),
        onError = Color(p.onError),
        errorContainer = Color(p.errorContainer),
        onErrorContainer = Color(p.onErrorContainer),
        inverseSurface = Color(p.inverseSurface),
        inverseOnSurface = Color(p.inverseOnSurface),
        inversePrimary = Color(p.inversePrimary),
    )
}

private val DarkColors: ColorScheme = ShelfPalette.dark.let { p ->
    darkColorScheme(
        primary = Color(p.primary),
        onPrimary = Color(p.onPrimary),
        primaryContainer = Color(p.primaryContainer),
        onPrimaryContainer = Color(p.onPrimaryContainer),
        secondary = Color(p.secondary),
        onSecondary = Color(p.onSecondary),
        secondaryContainer = Color(p.secondaryContainer),
        onSecondaryContainer = Color(p.onSecondaryContainer),
        tertiary = Color(p.tertiary),
        onTertiary = Color(p.onTertiary),
        tertiaryContainer = Color(p.tertiaryContainer),
        onTertiaryContainer = Color(p.onTertiaryContainer),
        background = Color(p.background),
        onBackground = Color(p.onSurface),
        surface = Color(p.surface),
        onSurface = Color(p.onSurface),
        surfaceVariant = Color(p.surfaceContainerLowest),
        onSurfaceVariant = Color(p.onSurfaceVariant),
        surfaceContainerLowest = Color(p.surfaceContainerLowest),
        surfaceContainerLow = Color(p.surfaceContainerLow),
        surfaceContainer = Color(p.surfaceContainer),
        surfaceContainerHigh = Color(p.surfaceContainerHigh),
        surfaceContainerHighest = Color(p.surfaceContainerHighest),
        outline = Color(p.outline),
        outlineVariant = Color(p.outlineVariant),
        error = Color(p.error),
        onError = Color(p.onError),
        errorContainer = Color(p.errorContainer),
        onErrorContainer = Color(p.onErrorContainer),
        inverseSurface = Color(p.inverseSurface),
        inverseOnSurface = Color(p.inverseOnSurface),
        inversePrimary = Color(p.inversePrimary),
    )
}

private val ShelfTypography = Typography(
    headlineSmall = TextStyle(
        fontFamily = FontFamily.SansSerif,
        fontWeight = FontWeight.SemiBold,
        fontSize = 24.sp,
        lineHeight = 32.sp,
    ),
    titleLarge = TextStyle(
        fontFamily = FontFamily.SansSerif,
        fontWeight = FontWeight.SemiBold,
        fontSize = 20.sp,
        lineHeight = 28.sp,
    ),
    titleMedium = TextStyle(
        fontFamily = FontFamily.SansSerif,
        fontWeight = FontWeight.Medium,
        fontSize = 16.sp,
        lineHeight = 20.sp,
    ),
    titleSmall = TextStyle(
        fontFamily = FontFamily.SansSerif,
        fontWeight = FontWeight.SemiBold,
        fontSize = 14.sp,
        lineHeight = 20.sp,
    ),
    bodyLarge = TextStyle(
        fontFamily = FontFamily.SansSerif,
        fontWeight = FontWeight.Normal,
        fontSize = 16.sp,
        lineHeight = 24.sp,
    ),
    bodyMedium = TextStyle(
        fontFamily = FontFamily.SansSerif,
        fontWeight = FontWeight.Normal,
        fontSize = 14.sp,
        lineHeight = 20.sp,
    ),
    bodySmall = TextStyle(
        fontFamily = FontFamily.SansSerif,
        fontWeight = FontWeight.Normal,
        fontSize = 12.sp,
        lineHeight = 16.sp,
        fontFeatureSettings = "tnum",
    ),
    labelLarge = TextStyle(
        fontFamily = FontFamily.SansSerif,
        fontWeight = FontWeight.Medium,
        fontSize = 14.sp,
        lineHeight = 20.sp,
    ),
    labelMedium = TextStyle(
        fontFamily = FontFamily.SansSerif,
        fontWeight = FontWeight.Medium,
        fontSize = 12.sp,
        lineHeight = 16.sp,
    ),
    labelSmall = TextStyle(
        fontFamily = FontFamily.SansSerif,
        fontWeight = FontWeight.Medium,
        fontSize = 11.sp,
        lineHeight = 14.sp,
    ),
)

@Composable
fun ShelfTheme(
    darkTheme: Boolean = isSystemInDarkTheme(),
    content: @Composable () -> Unit,
) {
    val context = LocalContext.current
    val configuration = LocalConfiguration.current
    val highContrast = remember(context, configuration) {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
            (context.getSystemService(UiModeManager::class.java)?.contrast ?: 0f) > 0f
        } else {
            false
        }
    }

    CompositionLocalProvider(LocalHighContrast provides highContrast) {
        MaterialTheme(
            colorScheme = if (darkTheme) DarkColors else LightColors,
            typography = ShelfTypography,
            content = content,
        )
    }
}
