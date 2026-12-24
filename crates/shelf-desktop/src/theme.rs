//! Visual design tokens, sRGB-correct translucent dark/light palettes, syntax highlighting
//! colours, and human-friendly formatting helpers for Shelf.
//!
//! Note: `rune::Color { r, g, b, a }` stores linear RGB; always construct colours with
//! `Color::srgb` / `Color::srgb_u8` / `Color::srgba_u8` so hex values render accurately on Metal.

use rune::Color;
use rune_highlights::Token;

/// Bottom-docked shelf height in logical points (matches classic full-width shelf ergonomics).
pub(crate) const SHELF_HEIGHT: f32 = 336.0;
/// Default desktop preview window width in logical points.
pub(crate) const DEFAULT_WIDTH: f32 = 1360.0;
/// Size of the bar that says one line after the shelf has gone.
pub(crate) const NOTICE_WIDTH: f32 = 440.0;
pub(crate) const NOTICE_HEIGHT: f32 = 52.0;
/// Width of each clipboard card in the horizontal strip.
pub(crate) const CARD_WIDTH: f32 = 252.0;
/// Height of each clipboard card in the horizontal strip.
pub(crate) const CARD_HEIGHT: f32 = 244.0;
/// Horizontal spacing between cards.
pub(crate) const CARD_GAP: f32 = 12.0;
/// Corner radius for cards.
pub(crate) const CARD_RADIUS: f32 = 14.0;

/// Colour palette tuned for macOS frosted glass (`SystemMaterial::Popover`).
#[derive(Debug, Clone, Copy)]
pub(crate) struct Palette {
    pub(crate) backdrop_tint: Color,
    pub(crate) top_border: Color,
    pub(crate) card_bg: Color,
    pub(crate) card_bg_selected: Color,
    pub(crate) card_border: Color,
    pub(crate) card_border_selected: Color,
    pub(crate) code_bg: Color,
    pub(crate) search_bg: Color,
    pub(crate) search_border: Color,
    pub(crate) chip_bg: Color,
    pub(crate) chip_bg_active: Color,
    pub(crate) text: Color,
    pub(crate) text_secondary: Color,
    pub(crate) text_muted: Color,
    pub(crate) accent: Color,
    pub(crate) agent_accent: Color,
    pub(crate) agent_pill_bg: Color,
    pub(crate) star_gold: Color,
    pub(crate) pill_bg: Color,
    pub(crate) modal_scrim: Color,
    pub(crate) modal_bg: Color,
    pub(crate) toggle_on_bg: Color,
    pub(crate) toggle_on_fg: Color,
}

impl Palette {
    /// Returns Shelf's dark or light palette in accurate sRGB -> linear colour space.
    #[must_use]
    pub(crate) fn for_mode(dark: bool) -> Self {
        if dark {
            Self {
                backdrop_tint: Color::srgb(0x11_13_18).alpha(0.86),
                top_border: Color::srgb(0xFF_FF_FF).alpha(0.11),
                card_bg: Color::srgb(0x19_1C_24).alpha(0.95),
                card_bg_selected: Color::srgb(0x1E_23_2E).alpha(0.98),
                card_border: Color::srgb(0xFF_FF_FF).alpha(0.09),
                card_border_selected: Color::srgb(0x3B_82_F6).alpha(0.95),
                code_bg: Color::srgb(0x12_15_1C).alpha(0.98),
                search_bg: Color::srgb(0x17_1A_22).alpha(0.92),
                search_border: Color::srgb(0xFF_FF_FF).alpha(0.14),
                chip_bg: Color::srgb(0xFF_FF_FF).alpha(0.06),
                chip_bg_active: Color::srgb(0x3B_82_F6).alpha(0.22),
                text: Color::srgb(0xF3_F5_F9),
                text_secondary: Color::srgb(0xB4_BC_CA),
                text_muted: Color::srgb(0x7E_87_96),
                accent: Color::srgb(0x60_A5_FA),
                agent_accent: Color::srgb(0xA7_8B_FA),
                agent_pill_bg: Color::srgb(0x8B_5C_F6).alpha(0.22),
                star_gold: Color::srgb(0xFB_BF_24),
                pill_bg: Color::srgb(0xFF_FF_FF).alpha(0.09),
                modal_scrim: Color::srgb(0x06_08_0D).alpha(0.72),
                modal_bg: Color::srgb(0x17_1A_22).alpha(0.98),
                toggle_on_bg: Color::srgb(0x3B_82_F6).alpha(0.25),
                toggle_on_fg: Color::srgb(0x93_C5_FD),
            }
        } else {
            Self {
                backdrop_tint: Color::srgb(0xF2_F4_F8).alpha(0.88),
                top_border: Color::srgb(0x00_00_00).alpha(0.10),
                card_bg: Color::srgb(0xFF_FF_FF).alpha(0.96),
                card_bg_selected: Color::srgb(0xF8_FA_FF),
                card_border: Color::srgb(0x00_00_00).alpha(0.09),
                card_border_selected: Color::srgb(0x25_63_EB),
                code_bg: Color::srgb(0xF5_F7_FA),
                search_bg: Color::srgb(0xFF_FF_FF).alpha(0.95),
                search_border: Color::srgb(0x00_00_00).alpha(0.13),
                chip_bg: Color::srgb(0x00_00_00).alpha(0.05),
                chip_bg_active: Color::srgb(0x25_63_EB).alpha(0.14),
                text: Color::srgb(0x11_18_27),
                text_secondary: Color::srgb(0x4B_55_63),
                text_muted: Color::srgb(0x6B_72_80),
                accent: Color::srgb(0x25_63_EB),
                agent_accent: Color::srgb(0x7C_3A_ED),
                agent_pill_bg: Color::srgb(0x7C_3A_ED).alpha(0.13),
                star_gold: Color::srgb(0xD9_77_06),
                pill_bg: Color::srgb(0x00_00_00).alpha(0.06),
                modal_scrim: Color::srgb(0x0F_17_2A).alpha(0.38),
                modal_bg: Color::srgb(0xFF_FF_FF).alpha(0.98),
                toggle_on_bg: Color::srgb(0x25_63_EB).alpha(0.14),
                toggle_on_fg: Color::srgb(0x1D_4E_D8),
            }
        }
    }
}

/// Converts a stored `0xAARRGGBB` sRGB accent into an accurate `rune::Color`.
#[must_use]
pub(crate) fn color_from_argb(argb: u32) -> Color {
    let r = ((argb >> 16) & 0xff) as u8;
    let g = ((argb >> 8) & 0xff) as u8;
    let b = (argb & 0xff) as u8;
    Color::srgb_u8(r, g, b)
}

/// Converts a stored `0xAARRGGBB` accent into a tasteful translucent card header tint.
#[must_use]
pub(crate) fn header_tint(accent_argb: Option<u32>, is_agent: bool, dark: bool) -> Color {
    let base = if let Some(argb) = accent_argb {
        color_from_argb(argb)
    } else if is_agent {
        Palette::for_mode(dark).agent_accent
    } else {
        Palette::for_mode(dark).accent
    };
    base.alpha(if dark { 0.20 } else { 0.12 })
}

/// Maps a `rune-highlights` [`Token`] into an sRGB-calibrated syntax colour.
#[must_use]
pub(crate) fn syntax_color(token: Token, dark: bool) -> Option<Color> {
    if token == Token::NONE {
        return None;
    }
    let name = token.name();
    let c = if dark {
        match name {
            n if n.starts_with("keyword") => Color::srgb(0xC0_84_FC),
            n if n.starts_with("string") => Color::srgb(0x86_EF_AC),
            n if n.starts_with("comment") => Color::srgb(0x6B_72_80),
            n if n.starts_with("number") || n.starts_with("constant") => Color::srgb(0xFD_BA_74),
            n if n.starts_with("function") => Color::srgb(0x60_A5_FA),
            n if n.starts_with("type") => Color::srgb(0xFD_E0_47),
            n if n.starts_with("operator") || n.starts_with("punctuation") => {
                Color::srgb(0x94_A3_B8)
            }
            n if n.starts_with("property") || n.starts_with("attribute") => Color::srgb(0x5E_EA_D4),
            _ => Color::srgb(0xE2_E8_F0),
        }
    } else {
        match name {
            n if n.starts_with("keyword") => Color::srgb(0x7E_22_CE),
            n if n.starts_with("string") => Color::srgb(0x15_80_3D),
            n if n.starts_with("comment") => Color::srgb(0x6B_72_80),
            n if n.starts_with("number") || n.starts_with("constant") => Color::srgb(0xC2_41_0C),
            n if n.starts_with("function") => Color::srgb(0x1D_4E_D8),
            n if n.starts_with("type") => Color::srgb(0xA1_62_07),
            n if n.starts_with("property") || n.starts_with("attribute") => Color::srgb(0x0F_76_6E),
            _ => Color::srgb(0x1F_29_37),
        }
    };
    Some(c)
}

/// Formats an item timestamp relative to `now_ms`.
#[must_use]
pub(crate) fn format_relative_time(item_ms: u64, now_ms: u64) -> String {
    let diff_secs = now_ms.saturating_sub(item_ms) / 1_000;
    if diff_secs < 45 {
        "Just now".to_owned()
    } else if diff_secs < 3_600 {
        format!("{}m ago", diff_secs / 60)
    } else if diff_secs < 86_400 {
        format!("{}h ago", diff_secs / 3_600)
    } else if diff_secs < 86_400 * 30 {
        format!("{}d ago", diff_secs / 86_400)
    } else {
        format!("{}mo ago", (diff_secs / (86_400 * 30)).max(1))
    }
}

/// Formats an integer with thousands commas (`23095` -> `"23,095"`).
#[must_use]
pub(crate) fn format_count(n: u64) -> String {
    let digits = n.to_string();
    let len = digits.len();
    let mut out = String::with_capacity(len + len / 3);
    for (idx, ch) in digits.chars().enumerate() {
        if idx > 0 && (len - idx).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];

/// The largest unit `bytes` fills at least once, and how many bytes one of it is.
fn unit_for(bytes: u64) -> (&'static str, f64) {
    let mut size = 1.0;
    let mut name = UNITS[0];
    for unit in &UNITS[1..] {
        if bytes as f64 / size < 1_024.0 {
            break;
        }
        size *= 1_024.0;
        name = unit;
    }
    (name, size)
}

/// Up to one decimal, and none once it stops mattering: `2.1`, `18`, `471`.
fn short(value: f64) -> String {
    if value < 9.95 && value.fract() >= 0.05 {
        format!("{value:.1}")
    } else {
        format!("{value:.0}")
    }
}

/// Progress in one unit, so the two numbers compare: `18 of 42 MB`.
#[must_use]
pub(crate) fn format_progress(received: u64, total: u64) -> String {
    let (unit, size) = unit_for(total);
    format!(
        "{} of {} {unit}",
        short(received as f64 / size),
        short(total as f64 / size)
    )
}

/// Formats a byte count (`412 B`, `18 KB`, `2.1 MB`).
#[must_use]
pub(crate) fn format_bytes(bytes: u64) -> String {
    let (unit, size) = unit_for(bytes);
    format!("{} {unit}", short(bytes as f64 / size))
}
