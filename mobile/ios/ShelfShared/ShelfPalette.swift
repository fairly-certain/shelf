import SwiftUI
#if canImport(UIKit)
import UIKit
#endif

/// Shared ARGB palette tokens matching `ShelfPalette.kt` on Android for Dark & Light parity.
public struct ShelfPaletteTokens: Sendable, Equatable {
    public let background: UInt32
    public let surface: UInt32
    public let surfaceContainerLowest: UInt32
    public let surfaceContainerLow: UInt32
    public let surfaceContainer: UInt32
    public let surfaceContainerHigh: UInt32
    public let surfaceContainerHighest: UInt32
    public let onSurface: UInt32
    public let onSurfaceVariant: UInt32
    public let primary: UInt32
    public let onPrimary: UInt32
    public let primaryContainer: UInt32
    public let onPrimaryContainer: UInt32
    public let secondary: UInt32
    public let onSecondary: UInt32
    public let secondaryContainer: UInt32
    public let onSecondaryContainer: UInt32
    public let tertiary: UInt32
    public let onTertiary: UInt32
    public let tertiaryContainer: UInt32
    public let onTertiaryContainer: UInt32
    public let outline: UInt32
    public let outlineVariant: UInt32
    public let error: UInt32
    public let onError: UInt32
    public let errorContainer: UInt32
    public let onErrorContainer: UInt32
    public let inverseSurface: UInt32
    public let inverseOnSurface: UInt32
    public let inversePrimary: UInt32
}

public enum ShelfPalette {
    public static let dark = ShelfPaletteTokens(
        background: 0xFF1F2022,
        surface: 0xFF1F2022,
        surfaceContainerLowest: 0xFF161719,
        surfaceContainerLow: 0xFF26282B,
        surfaceContainer: 0xFF2B2D30,
        surfaceContainerHigh: 0xFF333538,
        surfaceContainerHighest: 0xFF3D3F43,
        onSurface: 0xFFF2F2F0,
        onSurfaceVariant: 0xFFB9BABB,
        primary: 0xFF7FB4FF,
        onPrimary: 0xFF0B2247,
        primaryContainer: 0xFF2A3C57,
        onPrimaryContainer: 0xFFD3E3FF,
        secondary: 0xFFB9BABB,
        onSecondary: 0xFF1F2022,
        secondaryContainer: 0xFF323E4E,
        onSecondaryContainer: 0xFF7FB4FF,
        tertiary: 0xFFFFC53D,
        onTertiary: 0xFF1F2022,
        tertiaryContainer: 0xFF4E3D12,
        onTertiaryContainer: 0xFFFFE082,
        outline: 0xFF8B8E93,
        outlineVariant: 0xFF3F4145,
        error: 0xFFFFA39C,
        onError: 0xFF4A0D08,
        errorContainer: 0xFF5A1F1B,
        onErrorContainer: 0xFFFFDAD6,
        inverseSurface: 0xFFF2F2F0,
        inverseOnSurface: 0xFF1A1B1C,
        inversePrimary: 0xFF154BAC
    )

    public static let light = ShelfPaletteTokens(
        background: 0xFFF1F1EE,
        surface: 0xFFF1F1EE,
        surfaceContainerLowest: 0xFFE8E8E4,
        surfaceContainerLow: 0xFFF7F7F5,
        surfaceContainer: 0xFFFFFFFF,
        surfaceContainerHigh: 0xFFFFFFFF,
        surfaceContainerHighest: 0xFFE4E4E0,
        onSurface: 0xFF1A1B1C,
        onSurfaceVariant: 0xFF4C4E51,
        primary: 0xFF154BAC,
        onPrimary: 0xFFFFFFFF,
        primaryContainer: 0xFFD7E3FA,
        onPrimaryContainer: 0xFF0B2F70,
        secondary: 0xFF4C4E51,
        onSecondary: 0xFFFFFFFF,
        secondaryContainer: 0xFFD7DDE6,
        onSecondaryContainer: 0xFF154BAC,
        tertiary: 0xFF8F5600,
        onTertiary: 0xFFFFFFFF,
        tertiaryContainer: 0xFFFFEC9E,
        onTertiaryContainer: 0xFF1A1B1C,
        outline: 0xFF74777C,
        outlineVariant: 0xFFD6D7D3,
        error: 0xFFAC2117,
        onError: 0xFFFFFFFF,
        errorContainer: 0xFFFBE3E0,
        onErrorContainer: 0xFF6B140D,
        inverseSurface: 0xFF2B2D30,
        inverseOnSurface: 0xFFF2F2F0,
        inversePrimary: 0xFF7FB4FF
    )

    public static func tokens(for colorScheme: ColorScheme) -> ShelfPaletteTokens {
        colorScheme == .dark ? dark : light
    }

    public static func color(argb: UInt32) -> Color {
        let a = Double((argb >> 24) & 0xFF) / 255.0
        let r = Double((argb >> 16) & 0xFF) / 255.0
        let g = Double((argb >> 8) & 0xFF) / 255.0
        let b = Double(argb & 0xFF) / 255.0
        return Color(.sRGB, red: r, green: g, blue: b, opacity: a)
    }

    /// Returns WCAG relative luminance (0.0...1.0) of an opaque sRGB ARGB value.
    public static func relativeLuminance(_ argb: UInt32) -> Double {
        let r = linearizeChannel(Double((argb >> 16) & 0xFF) / 255.0)
        let g = linearizeChannel(Double((argb >> 8) & 0xFF) / 255.0)
        let b = linearizeChannel(Double(argb & 0xFF) / 255.0)
        return 0.2126 * r + 0.7152 * g + 0.0722 * b
    }

    /// Returns WCAG 2.x contrast ratio (1.0...21.0) between two opaque ARGB colours.
    public static func contrastRatio(foreground: UInt32, background: UInt32) -> Double {
        let l1 = relativeLuminance(foreground)
        let l2 = relativeLuminance(background)
        return (max(l1, l2) + 0.05) / (min(l1, l2) + 0.05)
    }

    private static func linearizeChannel(_ srgb: Double) -> Double {
        if srgb <= 0.04045 {
            return srgb / 12.92
        }
        return pow((srgb + 0.055) / 1.055, 2.4)
    }

    #if canImport(UIKit)
    public static func dynamicColor(light lightArgb: UInt32, dark darkArgb: UInt32) -> Color {
        Color(uiColor: UIColor { traits in
            let argb = traits.userInterfaceStyle == .dark ? darkArgb : lightArgb
            let a = CGFloat((argb >> 24) & 0xFF) / 255.0
            let r = CGFloat((argb >> 16) & 0xFF) / 255.0
            let g = CGFloat((argb >> 8) & 0xFF) / 255.0
            let b = CGFloat(argb & 0xFF) / 255.0
            return UIColor(red: r, green: g, blue: b, alpha: a)
        })
    }

    public static let background = dynamicColor(light: light.background, dark: dark.background)
    public static let surface = dynamicColor(light: light.surface, dark: dark.surface)
    public static let surfaceLowest = dynamicColor(light: light.surfaceContainerLowest, dark: dark.surfaceContainerLowest)
    public static let surfaceLow = dynamicColor(light: light.surfaceContainerLow, dark: dark.surfaceContainerLow)
    public static let surfaceContainer = dynamicColor(light: light.surfaceContainer, dark: dark.surfaceContainer)
    public static let surfaceHigh = dynamicColor(light: light.surfaceContainerHigh, dark: dark.surfaceContainerHigh)
    public static let surfaceHighest = dynamicColor(light: light.surfaceContainerHighest, dark: dark.surfaceContainerHighest)
    public static let onSurface = dynamicColor(light: light.onSurface, dark: dark.onSurface)
    public static let onSurfaceVariant = dynamicColor(light: light.onSurfaceVariant, dark: dark.onSurfaceVariant)
    public static let primary = dynamicColor(light: light.primary, dark: dark.primary)
    public static let onPrimary = dynamicColor(light: light.onPrimary, dark: dark.onPrimary)
    public static let primaryContainer = dynamicColor(light: light.primaryContainer, dark: dark.primaryContainer)
    public static let onPrimaryContainer = dynamicColor(light: light.onPrimaryContainer, dark: dark.onPrimaryContainer)
    public static let secondaryContainer = dynamicColor(light: light.secondaryContainer, dark: dark.secondaryContainer)
    public static let onSecondaryContainer = dynamicColor(light: light.onSecondaryContainer, dark: dark.onSecondaryContainer)
    public static let outline = dynamicColor(light: light.outline, dark: dark.outline)
    public static let outlineVariant = dynamicColor(light: light.outlineVariant, dark: dark.outlineVariant)
    public static let error = dynamicColor(light: light.error, dark: dark.error)
    public static let onError = dynamicColor(light: light.onError, dark: dark.onError)
    public static let errorContainer = dynamicColor(light: light.errorContainer, dark: dark.errorContainer)
    public static let onErrorContainer = dynamicColor(light: light.onErrorContainer, dark: dark.onErrorContainer)
    #endif
}

public extension Color {
    init(argb: UInt32) {
        self = ShelfPalette.color(argb: argb)
    }
}

/// Applies a crisp 1pt outline border when Increased Contrast is enabled, or a subtle hairline otherwise.
public struct ShelfCardChrome: ViewModifier {
    @Environment(\.colorSchemeContrast) private var contrast
    var cornerRadius: CGFloat = 12
    var backgroundColor: Color = ShelfPalette.surfaceContainer

    public init(cornerRadius: CGFloat = 12, backgroundColor: Color = ShelfPalette.surfaceContainer) {
        self.cornerRadius = cornerRadius
        self.backgroundColor = backgroundColor
    }

    public func body(content: Content) -> some View {
        content
            .background(backgroundColor, in: RoundedRectangle(cornerRadius: cornerRadius, style: .continuous))
            .overlay {
                RoundedRectangle(cornerRadius: cornerRadius, style: .continuous)
                    .strokeBorder(
                        contrast == .increased ? ShelfPalette.outline : ShelfPalette.outlineVariant,
                        lineWidth: contrast == .increased ? 1.5 : 0.5
                    )
            }
    }
}

public extension View {
    func shelfCardChrome(cornerRadius: CGFloat = 12, backgroundColor: Color = ShelfPalette.surfaceContainer) -> some View {
        modifier(ShelfCardChrome(cornerRadius: cornerRadius, backgroundColor: backgroundColor))
    }
}
