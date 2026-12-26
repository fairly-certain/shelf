package dev.fairlycertain.shelf.ui

import androidx.compose.foundation.isSystemInDarkTheme
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Typography
import androidx.compose.material3.darkColorScheme
import androidx.compose.material3.lightColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.sp

private val LightColors = lightColorScheme(
    primary = Color(0xFF1F2421),
    onPrimary = Color(0xFFFAF9F6),
    primaryContainer = Color(0xFFE7EAE6),
    onPrimaryContainer = Color(0xFF161A18),
    secondary = Color(0xFF2C5E50),
    onSecondary = Color(0xFFFFFFFF),
    secondaryContainer = Color(0xFFDDEAE5),
    onSecondaryContainer = Color(0xFF16352C),
    tertiary = Color(0xFF5A5852),
    onTertiary = Color(0xFFFFFFFF),
    background = Color(0xFFFAF9F6),
    onBackground = Color(0xFF1A1A18),
    surface = Color(0xFFFAF9F6),
    onSurface = Color(0xFF1A1A18),
    surfaceVariant = Color(0xFFF1EFEA),
    onSurfaceVariant = Color(0xFF55534D),
    surfaceContainerLowest = Color(0xFFFFFFFF),
    surfaceContainerLow = Color(0xFFF6F5F1),
    surfaceContainer = Color(0xFFF1EFEA),
    surfaceContainerHigh = Color(0xFFEBE9E3),
    surfaceContainerHighest = Color(0xFFE4E1DA),
    outline = Color(0xFFCECBC3),
    outlineVariant = Color(0xFFE2E0DB),
    error = Color(0xFFA63228),
    onError = Color(0xFFFFFFFF),
    errorContainer = Color(0xFFF7E2DF),
    onErrorContainer = Color(0xFF5C1913),
)

private val DarkColors = darkColorScheme(
    primary = Color(0xFFEAE8E2),
    onPrimary = Color(0xFF171816),
    primaryContainer = Color(0xFF2A2C29),
    onPrimaryContainer = Color(0xFFEAE8E2),
    secondary = Color(0xFF7FB3A3),
    onSecondary = Color(0xFF0F261F),
    secondaryContainer = Color(0xFF1E3B33),
    onSecondaryContainer = Color(0xFFCDE5DD),
    tertiary = Color(0xFFB5B2AA),
    onTertiary = Color(0xFF22211E),
    background = Color(0xFF141413),
    onBackground = Color(0xFFECEAE4),
    surface = Color(0xFF141413),
    onSurface = Color(0xFFECEAE4),
    surfaceVariant = Color(0xFF222220),
    onSurfaceVariant = Color(0xFFAAA79F),
    surfaceContainerLowest = Color(0xFF10100F),
    surfaceContainerLow = Color(0xFF1A1A18),
    surfaceContainer = Color(0xFF20201E),
    surfaceContainerHigh = Color(0xFF272724),
    surfaceContainerHighest = Color(0xFF302F2C),
    outline = Color(0xFF474540),
    outlineVariant = Color(0xFF2E2D2A),
    error = Color(0xFFE07A70),
    onError = Color(0xFF3C0E0A),
    errorContainer = Color(0xFF531B16),
    onErrorContainer = Color(0xFFF9D6D2),
)

private val ShelfTypography = Typography(
    headlineSmall = TextStyle(
        fontFamily = FontFamily.SansSerif,
        fontWeight = FontWeight.SemiBold,
        fontSize = 22.sp,
        lineHeight = 28.sp,
        letterSpacing = (-0.2).sp,
    ),
    titleLarge = TextStyle(
        fontFamily = FontFamily.SansSerif,
        fontWeight = FontWeight.SemiBold,
        fontSize = 18.sp,
        lineHeight = 24.sp,
        letterSpacing = (-0.1).sp,
    ),
    titleMedium = TextStyle(
        fontFamily = FontFamily.SansSerif,
        fontWeight = FontWeight.Medium,
        fontSize = 15.sp,
        lineHeight = 20.sp,
    ),
    titleSmall = TextStyle(
        fontFamily = FontFamily.SansSerif,
        fontWeight = FontWeight.Medium,
        fontSize = 13.sp,
        lineHeight = 18.sp,
    ),
    bodyLarge = TextStyle(
        fontFamily = FontFamily.SansSerif,
        fontWeight = FontWeight.Normal,
        fontSize = 15.sp,
        lineHeight = 22.sp,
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
    ),
    labelLarge = TextStyle(
        fontFamily = FontFamily.SansSerif,
        fontWeight = FontWeight.Medium,
        fontSize = 13.sp,
        lineHeight = 18.sp,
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
    MaterialTheme(
        colorScheme = if (darkTheme) DarkColors else LightColors,
        typography = ShelfTypography,
        content = content,
    )
}
