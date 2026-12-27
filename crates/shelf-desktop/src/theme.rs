//! Every size, space, radius, colour and type style Shelf uses, and how people-facing numbers are
//! written. Views take their values from here. A test fails on a literal anywhere else.
//!
//! `rune::Color` stores linear RGB, so colours are always built with `Color::srgb`.

use rune::{Color, Cx, TextStyle};
use rune_highlights::Token;
use shelf_protocol::ColourMeta;
use shelf_store::WallTime;

// Space. Things that belong together sit SNUG or NEAR. Groups are at least twice as far apart.
pub(crate) const SNUG: f32 = 4.0;
pub(crate) const NEAR: f32 = 8.0;
pub(crate) const APART: f32 = 16.0;
/// From the panel's edge to its content.
pub(crate) const EDGE: f32 = 20.0;
/// From a card's edge to everything on it.
pub(crate) const INSET: f32 = 16.0;
/// Between cards.
pub(crate) const CARD_GAP: f32 = 10.0;

// Radius.
pub(crate) const PANEL_RADIUS: f32 = 16.0;
pub(crate) const CARD_RADIUS: f32 = 12.0;
pub(crate) const CONTROL_RADIUS: f32 = 6.0;
/// The ring around the selected card, and the air between them.
pub(crate) const RING: f32 = 2.0;
pub(crate) const RING_GAP: f32 = 2.0;

// Sizes.
/// Height of the shelf docked at the bottom of the display.
pub(crate) const SHELF_HEIGHT: f32 = 364.0;
/// Height of the panel while a preview is open above the shelf.
pub(crate) const PREVIEW_HEIGHT: f32 = 700.0;
/// The least room above the shelf worth putting a preview in.
pub(crate) const PREVIEW_ROOM: f32 = 120.0;
/// Text in a preview stops here, so lines stay readable on a wide display.
pub(crate) const PREVIEW_MEASURE: f32 = 860.0;
/// Default desktop preview window width in logical points.
pub(crate) const DEFAULT_WIDTH: f32 = 1360.0;
/// Size of the bar that says one line after the shelf has gone.
pub(crate) const NOTICE_WIDTH: f32 = 440.0;
pub(crate) const NOTICE_HEIGHT: f32 = 52.0;
pub(crate) const BAR_HEIGHT: f32 = 28.0;
pub(crate) const SCOPE_BAR_HEIGHT: f32 = 24.0;
/// Above and below the text in the search box, which makes it as tall as the bar.
pub(crate) const SEARCH_PAD: f32 = 5.0;
pub(crate) const SEARCH_WIDTH: f32 = 300.0;
/// The search box never takes more of the bar than this, however large the text.
pub(crate) const SEARCH_SHARE: f32 = 0.35;
/// Inline removable filter chips inside the search well.
pub(crate) const CHIP_HEIGHT: f32 = 24.0;
pub(crate) const CHIP_PAD_X: f32 = 6.0;
/// Compact dot badge on Settings when an action needs attention.
pub(crate) const BADGE_DOT: f32 = 6.0;
/// Hairline vertical divider separating core tabs from quick filters.
pub(crate) const DIVIDER_HEIGHT: f32 = 16.0;
/// Small horizontal inset inside buttons/chips when tighter than `NEAR`.
pub(crate) const TIGHT: f32 = 6.0;
/// Subtle gap between compact micro-elements.
pub(crate) const MICRO_GAP: f32 = 2.0;
/// Vertical rail separating clip sessions >= 20 min apart in the strip.
pub(crate) const SESSION_DIVIDER_WIDTH: f32 = 32.0;
pub(crate) const SESSION_GAP_MS: u64 = 20 * 60 * 1_000;
/// Quiet divider width introducing similarity-ranked meaning hits after exact matches.
pub(crate) const MEANING_DIVIDER_WIDTH: f32 = 76.0;
/// Padding behind inline search match highlights.
pub(crate) const MATCH_BG_PAD: f32 = 1.5;
/// Minimum preview pane height above the strip, and per-line sizing metrics.
pub(crate) const PREVIEW_MIN_HEIGHT: f32 = 176.0;
pub(crate) const PREVIEW_LINE_HEIGHT: f32 = 18.0;
pub(crate) const PREVIEW_CHROME_HEIGHT: f32 = 108.0;
pub(crate) const PREVIEW_LINK_HEIGHT: f32 = 204.0;
pub(crate) const PREVIEW_WRAP_CHARS: usize = 88;
pub(crate) const PREVIEW_FORMAT_HEIGHT: f32 = 24.0;
/// Caret Stack compact vertical mode.
pub(crate) const STACK_WIDTH: f32 = 400.0;
pub(crate) const STACK_HEIGHT: f32 = 520.0;
pub(crate) const CARET_GAP: f32 = 6.0;
pub(crate) const STACK_ROW_HEIGHT: f32 = 32.0;
pub(crate) const STACK_LEAD: f32 = 20.0;
pub(crate) const STACK_CARD_INSET: f32 = 12.0;
pub(crate) const STACK_EXPANDED_MAX_HEIGHT: f32 = 172.0;
pub(crate) const STACK_EXPANDED_SHARE: f32 = 0.45;
pub(crate) const STACK_CODE_LINES: usize = 7;
pub(crate) const SETTINGS_RAIL_WIDTH: f32 = 152.0;
pub(crate) const SETTINGS_CANVAS_WIDTH: f32 = 640.0;
pub(crate) const SETTINGS_GAP: f32 = 24.0;
pub(crate) const SETTINGS_BLOCK_WIDTH: f32 =
    SETTINGS_RAIL_WIDTH + SETTINGS_GAP + SETTINGS_CANVAS_WIDTH;
pub(crate) const SETTINGS_BAR_GAP: f32 = 12.0;
pub(crate) const SETTINGS_RAIL_FROM: f32 = 600.0;
pub(crate) const SETTING_HEIGHT: f32 = 40.0;
pub(crate) const MENU_WIDTH: f32 = 230.0;
pub(crate) const MENU_SHADOW_Y: f32 = 8.0;
pub(crate) const MENU_SHADOW_BLUR: f32 = 24.0;
pub(crate) const MENU_SHADOW_ALPHA: f32 = 0.28;
pub(crate) const APP_ICON: f32 = 14.0;
pub(crate) const APP_ICON_RADIUS: f32 = 3.0;
/// Between an icon and the edge of the tile behind it.
pub(crate) const TILE_INSET: f32 = 2.0;
/// The site's icon beside its address in a preview.
pub(crate) const PAGE_ICON: f32 = 16.0;
pub(crate) const SWITCH_WIDTH: f32 = 34.0;
pub(crate) const SWITCH_HEIGHT: f32 = 20.0;
pub(crate) const HAIRLINE: f32 = 1.0;
/// Text that runs past its card fades out over this much.
pub(crate) const TEXT_FADE: f32 = 28.0;
/// Cards that run past the panel fade out over this much.
pub(crate) const STRIP_FADE: f32 = 24.0;
/// A picture whose bytes are elsewhere is shown at this strength.
pub(crate) const AWAY_DIM: f32 = 0.35;

// Card widths follow content between these.
/// Room for a site's name with its icon and age.
pub(crate) const CARD_MIN_WIDTH: f32 = 200.0;
pub(crate) const CARD_READING_WIDTH: f32 = 264.0;
pub(crate) const CARD_MAX_WIDTH: f32 = 360.0;
/// Height of a card at the shelf's normal height, for giving pictures their shape.
pub(crate) const PICTURE_HEIGHT: f32 = 208.0;
/// Maximum aspect-ratio mismatch allowed for cover-cropping preview images.
pub(crate) const PICTURE_CROP: f32 = 0.06;
/// Average width of a character of body text and of code.
pub(crate) const BODY_CHAR: f32 = 6.7;
pub(crate) const CODE_CHAR: f32 = 7.2;
/// The same for a site's name in the small line below a card.
pub(crate) const DETAIL_CHAR: f32 = 5.7;
/// A clip up to this long is set larger, at this average width.
pub(crate) const FEW_WORDS: usize = 60;
pub(crate) const FEW_WORDS_CHAR: f32 = 8.8;
/// Wrapped code lines indent continuations by this many columns across cards, previews, and Stack.
pub(crate) const CODE_HANGING_INDENT_COLS: u8 = 2;
/// Lines of text a card has room for, and what to keep so the last one can fade.
pub(crate) const CARD_LINES: usize = 10;
pub(crate) const CARD_TEXT_LINES: usize = CARD_LINES + 3;
pub(crate) const CARD_TEXT_CHARS: usize = 900;

const REGULAR: f32 = 400.0;
const STRONG: f32 = 600.0;

/// How wide a card is at normal text size, and whether larger text makes it wider.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct CardWidth {
    pub(crate) points: f32,
    pub(crate) grows: bool,
}

/// How the interface should look right now: theme, text size and the system's display settings.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Look {
    pub(crate) p: Palette,
    pub(crate) dark: bool,
    pub(crate) more_contrast: bool,
    /// Blur what is behind the panel. Off when the person asked for less transparency.
    pub(crate) see_through: bool,
    scale: f32,
}

impl Look {
    pub(crate) fn read<S>(cx: &Cx<S>) -> Self {
        let dark = cx.system_dark();
        let more_contrast = cx.system_increased_contrast();
        let see_through = !cx.system_reduced_transparency();
        Self {
            p: Palette::new(dark, more_contrast, see_through),
            dark,
            more_contrast,
            see_through,
            scale: cx.system_text_scale(),
        }
    }

    /// A length that grows with the text it holds.
    pub(crate) fn with_text(&self, points: f32) -> f32 {
        points * self.scale
    }

    pub(crate) fn card_width(&self, width: CardWidth) -> f32 {
        if width.grows {
            self.with_text(width.points)
        } else {
            width.points
        }
    }

    fn style(&self, size: f32, line: f32, weight: f32) -> TextStyle {
        TextStyle::new(size * self.scale, weight).lh(line * self.scale)
    }

    /// What was copied, and anything said in a sentence.
    pub(crate) fn body(&self) -> TextStyle {
        self.style(13.0, 18.0, REGULAR)
    }

    /// A clip of a few words, which has the room to be read from further away.
    pub(crate) fn few_words(&self) -> TextStyle {
        self.style(17.0, 24.0, REGULAR)
    }

    pub(crate) fn heading(&self) -> TextStyle {
        self.style(13.0, 18.0, STRONG)
    }

    pub(crate) fn code(&self) -> TextStyle {
        self.style(12.0, 18.0, REGULAR).mono()
    }

    /// Where it came from and when. Digits keep their width so ages line up.
    pub(crate) fn detail(&self) -> TextStyle {
        self.style(11.0, 16.0, REGULAR).features("'tnum' 1")
    }

    /// Compact bold label for badges, chips and counters.
    pub(crate) fn detail_strong(&self) -> TextStyle {
        self.style(11.0, 16.0, STRONG).features("'tnum' 1")
    }

    /// The first letter of a site that has no icon, on a tile as wide as `side`.
    pub(crate) fn tile_letter(&self, side: f32) -> TextStyle {
        self.style(side * 0.65, side, STRONG)
    }

    /// A colour's value on its swatch.
    pub(crate) fn display(&self) -> TextStyle {
        self.style(17.0, 22.0, STRONG).mono()
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Palette {
    pub(crate) panel: Color,
    pub(crate) panel_edge: Color,
    pub(crate) menu: Color,
    pub(crate) menu_shadow: Color,
    pub(crate) card: Color,
    pub(crate) card_hover: Color,
    pub(crate) card_press: Color,
    pub(crate) card_selected: Color,
    pub(crate) card_edge: Color,
    /// Recessed fill behind the search input well.
    pub(crate) search_well: Color,
    /// Behind a chosen filter and a hovered control.
    pub(crate) control: Color,
    pub(crate) control_hover: Color,
    /// Around the selected card.
    pub(crate) ring: Color,
    /// Quiet fill behind active scope chips.
    pub(crate) accent_wash: Color,
    /// Search term match highlights inside cards and preview.
    pub(crate) match_bg: Color,
    pub(crate) match_text: Color,
    /// Vertical session gap rule in the strip.
    pub(crate) session_rule: Color,
    pub(crate) text: Color,
    pub(crate) secondary: Color,
    pub(crate) tertiary: Color,
    pub(crate) accent: Color,
    pub(crate) danger: Color,
    pub(crate) star: Color,
    pub(crate) switch_on: Color,
    pub(crate) switch_off: Color,
    pub(crate) knob: Color,
}

impl Palette {
    pub(crate) fn new(dark: bool, more_contrast: bool, see_through: bool) -> Self {
        let white = |a: f32| Color::srgb(0xFF_FF_FF).alpha(a);
        let black = |a: f32| Color::srgb(0x00_00_00).alpha(a);
        let mut p = if dark {
            let accent = Color::srgb(0x7F_B4_FF);
            Self {
                panel: Color::srgb(0x1F_20_22),
                panel_edge: white(0.12),
                menu: Color::srgb(0x33_35_39),
                menu_shadow: black(MENU_SHADOW_ALPHA),
                card: Color::srgb(0x2B_2D_30),
                card_hover: Color::srgb(0x32_34_38),
                card_press: Color::srgb(0x27_29_2C),
                card_selected: Color::srgb(0x33_35_38),
                card_edge: white(0.07),
                search_well: Color::srgb(0x16_17_19),
                control: white(0.10),
                control_hover: white(0.06),
                ring: Color::srgb(0xF2_F2_F0),
                accent_wash: accent.alpha(0.12),
                match_bg: Color::srgb(0x4E_3D_12),
                match_text: Color::srgb(0xFF_E0_82),
                session_rule: white(0.14),
                text: Color::srgb(0xF2_F2_F0),
                secondary: Color::srgb(0xB9_BA_BB),
                tertiary: Color::srgb(0xA6_A8_AB),
                accent,
                danger: Color::srgb(0xFF_A3_9C),
                star: Color::srgb(0xFF_C5_3D),
                switch_on: Color::srgb(0x3D_7D_E0),
                switch_off: Color::srgb(0x7C_7E_82),
                knob: Color::srgb(0xFF_FF_FF),
            }
        } else {
            let accent = Color::srgb(0x15_4B_AC);
            Self {
                panel: Color::srgb(0xF1_F1_EE),
                panel_edge: black(0.12),
                menu: Color::srgb(0xFF_FF_FF),
                menu_shadow: black(MENU_SHADOW_ALPHA),
                card: Color::srgb(0xFF_FF_FF),
                card_hover: Color::srgb(0xFA_FA_F8),
                card_press: Color::srgb(0xF4_F4_F1),
                card_selected: Color::srgb(0xFF_FF_FF),
                card_edge: black(0.09),
                search_well: Color::srgb(0xE8_E8_E4),
                control: black(0.08),
                control_hover: black(0.05),
                ring: Color::srgb(0x1A_1B_1C),
                accent_wash: accent.alpha(0.12),
                match_bg: Color::srgb(0xFF_EC_9E),
                match_text: Color::srgb(0x1A_1B_1C),
                session_rule: black(0.14),
                text: Color::srgb(0x1A_1B_1C),
                secondary: Color::srgb(0x4C_4E_51),
                tertiary: Color::srgb(0x5B_5E_62),
                accent,
                danger: Color::srgb(0xAC_21_17),
                star: Color::srgb(0x8F_56_00),
                switch_on: Color::srgb(0x1F_66_D6),
                switch_off: Color::srgb(0x7C_7E_82),
                knob: Color::srgb(0xFF_FF_FF),
            }
        };
        if more_contrast {
            p.tertiary = p.secondary;
            p.secondary = p.text;
            let edge = if dark { white(0.55) } else { black(0.55) };
            p.panel_edge = edge;
            p.card_edge = edge;
            p.session_rule = edge;
            if dark {
                p.match_text = Color::srgb(0xFF_EE_AA);
            }
        } else if see_through {
            p.panel = p.panel.alpha(0.94);
        }
        p
    }
}

/// The radius that rounds a side `high` into a half circle.
pub(crate) fn pill(high: f32) -> f32 {
    high * 0.5
}

/// The colour a clip holds, without its transparency.
#[must_use]
pub(crate) fn swatch_fill(colour: &ColourMeta) -> Color {
    Color::srgb_u8(colour.r, colour.g, colour.b)
}

/// Black or white, whichever reads better on `fill`.
#[must_use]
pub(crate) fn text_on(fill: Color) -> Color {
    let (black, white) = (Color::srgb(0x00_00_00), Color::srgb(0xFF_FF_FF));
    if contrast(black, fill) >= contrast(white, fill) {
        black
    } else {
        white
    }
}

/// WCAG contrast between two opaque colours, from 1 to 21.
#[must_use]
pub(crate) fn contrast(a: Color, b: Color) -> f32 {
    // Rune's channels are already linear.
    let light = |c: Color| 0.2126 * c.r + 0.7152 * c.g + 0.0722 * c.b + 0.05;
    let (a, b) = (light(a), light(b));
    a.max(b) / a.min(b)
}

/// On which cards an icon is hard to make out. There it is drawn on a tile the colour of text.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Faint {
    on_dark: bool,
    on_light: bool,
}

impl Faint {
    /// From the dots of an icon: red, green, blue and opacity, in sRGB. An eighth of what there is to
    /// see has to stand out from the card, at 3 to 1.
    pub(crate) fn of(dots: &[[u8; 4]]) -> Self {
        let is_faint = |dark| {
            let card = Palette::new(dark, false, false).card;
            let seen = dots.iter().filter(|dot| dot[3] > 127);
            let stands_out = |dot: &&[u8; 4]| {
                contrast(Color::srgb_u8(dot[0], dot[1], dot[2]), card) >= ICON_CONTRAST
            };
            seen.clone().filter(stands_out).count() * 8 < seen.count()
        };
        Self {
            on_dark: is_faint(true),
            on_light: is_faint(false),
        }
    }

    pub(crate) const fn here(self, dark: bool) -> bool {
        if dark { self.on_dark } else { self.on_light }
    }
}

/// What WCAG asks of anything that is not text.
const ICON_CONTRAST: f32 = 3.0;

/// Maps a `rune-highlights` [`Token`] into a colour that reads on a card.
#[must_use]
pub(crate) fn syntax_color(token: Token, dark: bool) -> Option<Color> {
    if token == Token::NONE {
        return None;
    }
    // (name prefix, on dark, on light)
    const COLOURS: [(&str, u32, u32); 11] = [
        ("keyword", 0xD5_A6_FF, 0x7E_22_CE),
        ("string", 0x9C_D9_A8, 0x1B_6B_38),
        ("comment", 0xA0_A2_A5, 0x61_64_68),
        ("number", 0xF5_B3_7A, 0xA8_3A_0A),
        ("constant", 0xF5_B3_7A, 0xA8_3A_0A),
        ("function", 0x8C_BE_FF, 0x1D_4E_C0),
        ("type", 0xEB_CF_7F, 0x80_57_00),
        ("operator", 0xB9_BA_BB, 0x4C_4E_51),
        ("punctuation", 0xB9_BA_BB, 0x4C_4E_51),
        ("property", 0x83_D6_CC, 0x0B_66_60),
        ("attribute", 0x83_D6_CC, 0x0B_66_60),
    ];
    let name = token.name();
    COLOURS
        .iter()
        .find(|(prefix, ..)| name.starts_with(prefix))
        .map(|(_, on_dark, on_light)| Color::srgb(if dark { *on_dark } else { *on_light }))
}

/// How long ago, in as few words as still read as words: `now`, `3 min`, `2 hr`, `5 days`.
#[must_use]
pub(crate) fn format_age(then_ms: u64, now_ms: u64) -> String {
    const MINUTE: u64 = 60;
    const HOUR: u64 = 60 * MINUTE;
    const DAY: u64 = 24 * HOUR;
    let secs = now_ms.saturating_sub(then_ms) / 1_000;
    let several = |n: u64, one: &str, many: &str| {
        let n = n.max(1);
        format!("{n} {}", if n == 1 { one } else { many })
    };
    match secs {
        0..45 => "now".to_owned(),
        45..HOUR => several(secs / MINUTE, "min", "min"),
        HOUR..DAY => several(secs / HOUR, "hr", "hr"),
        DAY..2_592_000 => several(secs / DAY, "day", "days"),
        2_592_000..31_536_000 => several(secs / (30 * DAY), "month", "months"),
        _ => several(secs / (365 * DAY), "year", "years"),
    }
}

/// Compact vertical session gap label shown between clips separated by >= 20 minutes.
#[must_use]
pub(crate) fn format_session_gap(newer_ms: u64, older_ms: u64) -> String {
    let mins = newer_ms.saturating_sub(older_ms) / 60_000;
    match mins {
        0..60 => format!("{mins}m"),
        60..1_440 => format!("{}h", mins / 60),
        1_440..10_080 => format!("{}d", mins / 1_440),
        10_080..43_200 => format!("{}w", mins / 10_080),
        43_200..525_600 => format!("{}mo", (mins / 43_200).max(1)),
        _ => format!("{}y", (mins / 525_600).max(1)),
    }
}

/// Compact date span across a filtered result set (`Today`, `3d`, `2w`, `4mo`, `2y`).
#[must_use]
pub(crate) fn format_span(oldest_ms: u64, newest_ms: u64) -> String {
    let mins = newest_ms.saturating_sub(oldest_ms) / 60_000;
    match mins {
        0..1_440 => "Today".to_owned(),
        1_440..10_080 => format!("{}d", (mins / 1_440).max(1)),
        10_080..43_200 => format!("{}w", (mins / 10_080).max(1)),
        43_200..525_600 => format!("{}mo", (mins / 43_200).max(1)),
        _ => format!("{}y", (mins / 525_600).max(1)),
    }
}

/// When something was copied, the way people say it: `Today at 14:32`, `Tuesday at 9:05`,
/// `12 March 2025 at 14:32`.
#[must_use]
pub(crate) fn format_when(then: WallTime, now: WallTime) -> String {
    const DAYS: [&str; 7] = [
        "Saturday",
        "Sunday",
        "Monday",
        "Tuesday",
        "Wednesday",
        "Thursday",
        "Friday",
    ];
    const MONTHS: [&str; 12] = [
        "January",
        "February",
        "March",
        "April",
        "May",
        "June",
        "July",
        "August",
        "September",
        "October",
        "November",
        "December",
    ];
    let named = |names: &'static [&str], at: u32| {
        let at = usize::try_from(at).unwrap_or(usize::MAX);
        names.get(at).copied().unwrap_or_default()
    };
    let day = match now.day_number.checked_sub(then.day_number) {
        Some(0) => "Today".to_owned(),
        Some(1) => "Yesterday".to_owned(),
        Some(2..7) => named(&DAYS, then.day_number % 7).to_owned(),
        _ => {
            let month = named(&MONTHS, then.month.wrapping_sub(1));
            if then.year == now.year {
                format!("{} {month}", then.day)
            } else {
                format!("{} {month} {}", then.day, then.year)
            }
        }
    };
    format!("{day} at {}:{:02}", then.hour, then.minute)
}

/// The same, or anything that begins with it, further on in a sentence.
#[must_use]
pub(crate) fn in_a_sentence(when: &str) -> String {
    // Days and months keep their capital.
    match when.split(' ').next() {
        Some(first @ ("Today" | "Yesterday" | "First")) => {
            format!("{}{}", first.to_lowercase(), &when[first.len()..])
        }
        _ => when.to_owned(),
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

#[cfg(test)]
mod tests {
    use super::*;

    /// `top` painted over an opaque `under`. Rune blends in sRGB.
    fn over(top: Color, under: Color) -> Color {
        let mix = |a: f32, b: f32| {
            (a.powf(1.0 / 2.2) * top.a + b.powf(1.0 / 2.2) * (1.0 - top.a)).powf(2.2)
        };
        Color {
            r: mix(top.r, under.r),
            g: mix(top.g, under.g),
            b: mix(top.b, under.b),
            a: 1.0,
        }
    }

    #[test]
    fn all_text_reads_at_four_and_a_half_to_one() {
        const TOKENS: [&str; 11] = [
            "keyword",
            "string",
            "comment",
            "number",
            "constant",
            "function",
            "type",
            "operator",
            "punctuation",
            "property",
            "attribute",
        ];
        let behind = [Color::srgb(0x00_00_00), Color::srgb(0xFF_FF_FF)];
        for dark in [true, false] {
            for more_contrast in [true, false] {
                for see_through in [true, false] {
                    let p = Palette::new(dark, more_contrast, see_through);
                    let case = format!("dark={dark} more={more_contrast} see={see_through}");
                    let check = |what: &str, ink: Color, on: Color, least: f32| {
                        let got = contrast(ink, on);
                        assert!(got >= least, "{what} is {got:.2} to 1; {case}");
                    };
                    for card in [p.card, p.card_hover, p.card_press, p.card_selected] {
                        for (what, ink) in [
                            ("text", p.text),
                            ("secondary", p.secondary),
                            ("tertiary", p.tertiary),
                            ("accent", p.accent),
                        ] {
                            check(what, ink, card, 4.5);
                        }
                        check("star", p.star, card, 4.5);
                        check("danger", p.danger, card, 4.5);
                        check("secondary control", p.secondary, over(p.control, card), 4.5);
                        check("danger control", p.danger, over(p.control, card), 4.5);
                        check("ring", p.ring, card, 3.0);
                    }
                    check("match", p.match_text, p.match_bg, 4.5);
                    for (what, ink) in [
                        ("search text", p.text),
                        ("search secondary", p.secondary),
                        ("search tertiary", p.tertiary),
                        ("search accent", p.accent),
                    ] {
                        check(what, ink, p.search_well, 4.5);
                    }
                    check("search chip", p.text, over(p.control, p.search_well), 4.5);
                    for wall in behind {
                        let panel = over(p.panel, wall);
                        for fill in [panel, over(p.control, panel), over(p.control_hover, panel)] {
                            check("bar text", p.text, fill, 4.5);
                            check("bar secondary", p.secondary, fill, 4.5);
                            check("bar accent", p.accent, fill, 4.5);
                        }
                        check("accent wash", p.accent, over(p.accent_wash, panel), 4.5);
                        check("danger control", p.danger, over(p.control, panel), 4.5);
                        check("bar tertiary", p.tertiary, panel, 4.5);
                        check("switch", p.switch_on, panel, 3.0);
                        check("switch", p.switch_off, panel, 3.0);
                    }
                    for fill in [
                        p.menu,
                        over(p.control, p.menu),
                        over(p.control_hover, p.menu),
                    ] {
                        check("menu text", p.text, fill, 4.5);
                        check("menu keys", p.secondary, fill, 4.5);
                    }
                    check("knob", p.knob, p.switch_on, 3.0);
                    check("knob", p.knob, p.switch_off, 3.0);
                }
            }
            for name in TOKENS {
                let ink = syntax_color(Token::from_name(name).unwrap(), dark).unwrap();
                let card = Palette::new(dark, false, false).card;
                assert!(contrast(ink, card) >= 4.5, "{name}, dark={dark}");
            }
        }
    }

    #[test]
    fn every_icon_can_be_made_out_on_every_card() {
        let shades: Vec<u8> = (0..=255).step_by(17).collect();
        for dark in [true, false] {
            let p = Palette::new(dark, false, false);
            for &r in &shades {
                for &g in &shades {
                    for &b in &shades {
                        let mark = [r, g, b, 255];
                        // A mark on nothing, and dots too faint to count.
                        let faint = Faint::of(&[mark, [0, 0, 0, 0], [255, 255, 255, 90]]);
                        let behind = if faint.here(dark) { p.text } else { p.card };
                        let got = contrast(Color::srgb_u8(r, g, b), behind);
                        assert!(got >= 3.0, "{mark:?} is {got:.2} to 1, dark={dark}");
                    }
                }
            }
            assert!(contrast(p.text, p.card) >= 3.0, "the tile itself");
        }
        // A picture that carries its own ground is left as it is.
        let mut solid = vec![[43, 45, 48, 255]; 80];
        solid.extend([[250, 250, 250, 255]; 20]);
        assert_eq!(Faint::of(&solid), Faint::default());
    }

    #[test]
    fn text_reads_on_any_swatch() {
        for rgb in (0..0x01_00_00_00).step_by(0x01_35_7B) {
            let fill = Color::srgb(rgb);
            assert!(contrast(text_on(fill), fill) >= 4.5, "{rgb:06X}");
        }
    }

    #[test]
    fn views_take_every_value_from_here() {
        let views = [
            include_str!("ui.rs"),
            include_str!("ui/card.rs"),
            include_str!("ui/menu.rs"),
            include_str!("ui/preview.rs"),
            include_str!("ui/settings.rs"),
            include_str!("ui/stack.rs"),
        ];
        for line in views.iter().flat_map(|v| v.lines()) {
            let code = line.split("//").next().unwrap_or_default();
            assert!(!code.contains("Color::srgb"), "a colour of its own: {line}");
            assert!(
                !code.contains("TextStyle::"),
                "a type style of its own: {line}"
            );
            for word in code.split(|c: char| !(c.is_ascii_digit() || c == '.' || c == '_')) {
                let is_size = word.contains('.') && word.parse::<f32>().is_ok();
                assert!(
                    !is_size || matches!(word, "0.0" | "1.0" | "0.5"),
                    "a size of its own, {word}: {line}"
                );
            }
        }
    }

    #[test]
    fn numbers_are_written_for_people() {
        assert_eq!(format_count(999), "999");
        assert_eq!(format_count(1_234_567), "1,234,567");
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(482_304), "471 KB");
        assert_eq!(format_bytes(2_202_009), "2.1 MB");
        assert_eq!(format_progress(1024 * 1024, 42 * 1024 * 1024), "1 of 42 MB");
        let ago = |secs: u64| format_age(0, secs * 1_000);
        assert_eq!(ago(20), "now");
        assert_eq!(ago(50), "1 min");
        assert_eq!(ago(7_200), "2 hr");
        assert_eq!(ago(86_400), "1 day");
        assert_eq!(ago(86_400 * 400), "1 year");
    }

    #[test]
    fn format_session_gap_covers_all_units_including_years() {
        const MIN: u64 = 60_000;
        let base = 2_000_000_000_000u64;
        assert_eq!(format_session_gap(base, base - 25 * MIN), "25m");
        assert_eq!(format_session_gap(base, base - 3 * 60 * MIN), "3h");
        assert_eq!(format_session_gap(base, base - 2 * 1_440 * MIN), "2d");
        assert_eq!(format_session_gap(base, base - 3 * 10_080 * MIN), "3w");
        assert_eq!(format_session_gap(base, base - 5 * 43_200 * MIN), "5mo");
        assert_eq!(format_session_gap(base, base - 2 * 525_600 * MIN), "2y");
        // Huge multi-century delta formats in years rather than absurd months (e.g. 41617mo).
        assert_eq!(format_session_gap(3_468 * 525_600 * MIN + 1, 1), "3468y");
    }
}
