//! Pure data, storage, and cross-device sync contracts for Shelf.
//!
//! Zero OS, UI, SQLite, or async runtime dependencies so macOS, Linux, iOS, Android, CLI tools,
//! and headless tests share one identical type layer.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use thiserror::Error;

pub mod formats;
pub mod handful;

pub use formats::{HANDFUL_MIME, HANDFUL_UTI};
pub use handful::{
    HANDFUL_SCHEMA_VERSION, HandfulManifest, HandfulMember, HandfulPlainSummary,
    MAX_HANDFUL_MEMBERS, MAX_HANDFUL_ROLE_LEN, render_handful_plain_text, validate_handful_role,
};

/// Parse errors for protocol identifiers and digests.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum ProtocolError {
    /// Identifier or digest hex string had an invalid length or character.
    #[error("invalid hex encoding for {kind}: expected {expected_len} hex chars")]
    InvalidHex {
        /// Human-readable type name.
        kind: &'static str,
        /// Expected hexadecimal character count.
        expected_len: usize,
    },
    /// Unknown content kind string.
    #[error("unknown content kind: {0}")]
    UnknownContentKind(String),
    /// Unknown code language string or alias.
    #[error("unknown code language: {0}")]
    UnknownCodeLanguage(String),
}

/// Globally unique, time-ordered clipboard item identifier (RFC 9562 UUIDv7).
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ItemId(pub [u8; 16]);

impl ItemId {
    /// Builds a UUIDv7 from a Unix timestamp in milliseconds and 10 random bytes.
    #[must_use]
    pub fn from_unix_ms(unix_ms: u64, rand_bytes: [u8; 10]) -> Self {
        let mut bytes = [0u8; 16];
        let ts = unix_ms.to_be_bytes();
        bytes[0..6].copy_from_slice(&ts[2..8]);
        bytes[6] = 0x70 | (rand_bytes[0] & 0x0f);
        bytes[7] = rand_bytes[1];
        bytes[8] = 0x80 | (rand_bytes[2] & 0x3f);
        bytes[9..16].copy_from_slice(&rand_bytes[3..10]);
        Self(bytes)
    }

    /// Extracts the 48-bit Unix millisecond timestamp encoded in this UUIDv7.
    #[must_use]
    pub fn timestamp_ms(&self) -> u64 {
        let mut buf = [0u8; 8];
        buf[2..8].copy_from_slice(&self.0[0..6]);
        u64::from_be_bytes(buf)
    }

    /// Extracts the 48-bit Unix millisecond timestamp only if this identifier is an RFC 9562
    /// UUIDv7 (version nibble `7` and variant bits `0b10`). Legacy Paste-migrated UUIDv4 or
    /// arbitrary random IDs return `None`.
    #[must_use]
    pub fn checked_timestamp_ms(&self) -> Option<u64> {
        ((self.0[6] >> 4) == 7 && (self.0[8] >> 6) == 0b10).then(|| self.timestamp_ms())
    }

    /// Formats as a standard lowercase hyphenated UUID string.
    #[must_use]
    pub fn to_uuid_string(&self) -> String {
        let b = &self.0;
        format!(
            "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
            b[0],
            b[1],
            b[2],
            b[3],
            b[4],
            b[5],
            b[6],
            b[7],
            b[8],
            b[9],
            b[10],
            b[11],
            b[12],
            b[13],
            b[14],
            b[15]
        )
    }
}

impl fmt::Debug for ItemId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ItemId({})", self.to_uuid_string())
    }
}

impl fmt::Display for ItemId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_uuid_string())
    }
}

impl FromStr for ItemId {
    type Err = ProtocolError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let clean: String = s.chars().filter(|&c| c != '-').collect();
        let bytes = decode_hex_array::<16>(&clean, "ItemId")?;
        Ok(Self(bytes))
    }
}

/// Stable cryptographic device identifier (e.g. `local:<uuid>`, `ed25519:<hex>`, `p256:<hex>`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct DeviceId(pub String);

impl DeviceId {
    /// Creates a new device identifier.
    #[must_use]
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    /// Returns the string slice of this device identifier.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for DeviceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Hybrid Logical Clock timestamp for deterministic multi-device ordering and sync merge.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Hlc {
    /// Monotonic wall-clock milliseconds since Unix epoch.
    pub wall_ms: u64,
    /// Tie-breaking logical counter within the same millisecond.
    pub counter: u16,
    /// Stable device identifier breaking concurrent ties deterministically.
    pub device_id: DeviceId,
}

impl Hlc {
    /// Creates a fresh clock starting at `wall_ms`.
    #[must_use]
    pub const fn new(wall_ms: u64, counter: u16, device_id: DeviceId) -> Self {
        Self {
            wall_ms,
            counter,
            device_id,
        }
    }

    /// The reading for an event at `now_ms` that comes after this one. When the counter is full it
    /// moves to the next millisecond: two events must never get the same reading, or one of them is
    /// ignored elsewhere.
    #[must_use]
    pub fn tick(&self, now_ms: u64) -> Self {
        let (wall_ms, counter) = if now_ms > self.wall_ms {
            (now_ms, 0)
        } else if let Some(next) = self.counter.checked_add(1) {
            (self.wall_ms, next)
        } else {
            (self.wall_ms.saturating_add(1), 0)
        };
        Self::new(wall_ms, counter, self.device_id.clone())
    }
}

/// Content-addressed BLAKE3 32-byte digest for deduplicated blobs, icons, and thumbnails.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ContentHash(pub [u8; 32]);

impl ContentHash {
    /// Returns the 64-character lowercase hexadecimal digest.
    #[must_use]
    pub fn to_hex(&self) -> String {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut out = String::with_capacity(64);
        for byte in self.0 {
            out.push(char::from(HEX[usize::from(byte >> 4)]));
            out.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
        out
    }
}

impl fmt::Debug for ContentHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ContentHash({}..)", &self.to_hex()[..12])
    }
}

impl fmt::Display for ContentHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl FromStr for ContentHash {
    type Err = ProtocolError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let bytes = decode_hex_array::<32>(s.trim(), "ContentHash")?;
        Ok(Self(bytes))
    }
}

fn decode_hex_array<const N: usize>(
    hex: &str,
    kind: &'static str,
) -> Result<[u8; N], ProtocolError> {
    let expected_len = N * 2;
    if hex.len() != expected_len {
        return Err(ProtocolError::InvalidHex { kind, expected_len });
    }
    let raw = hex.as_bytes();
    let mut out = [0u8; N];
    for i in 0..N {
        let hi = hex_nibble(raw[i * 2]).ok_or(ProtocolError::InvalidHex { kind, expected_len })?;
        let lo =
            hex_nibble(raw[i * 2 + 1]).ok_or(ProtocolError::InvalidHex { kind, expected_len })?;
        out[i] = (hi << 4) | lo;
    }
    Ok(out)
}

const fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// High-level visual and semantic category recognised for a clipboard item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContentKind {
    /// Plain or formatted text.
    Text,
    /// Source code, shell command, config, SQL, diff, or stack trace.
    Code,
    /// Web or URI link.
    Link,
    /// Raster or vector image.
    Image,
    /// One or more local filesystem paths.
    File,
    /// Colour literal (`#hex`, `rgb()`, `hsl()`, `oklch()`).
    Colour,
}

impl ContentKind {
    /// Canonical lowercase storage tag for SQLite and search queries.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Code => "code",
            Self::Link => "link",
            Self::Image => "image",
            Self::File => "file",
            Self::Colour => "colour",
        }
    }
}

impl fmt::Display for ContentKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ContentKind {
    type Err = ProtocolError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let trimmed = s.trim();
        match trimmed {
            "text" | "txt" => return Ok(Self::Text),
            "code" | "snippet" => return Ok(Self::Code),
            "link" | "links" | "url" | "urls" => return Ok(Self::Link),
            "image" | "images" | "img" => return Ok(Self::Image),
            "file" | "files" => return Ok(Self::File),
            "colour" | "colours" | "color" | "colors" => return Ok(Self::Colour),
            _ => {}
        }
        if trimmed.eq_ignore_ascii_case("text") || trimmed.eq_ignore_ascii_case("txt") {
            Ok(Self::Text)
        } else if trimmed.eq_ignore_ascii_case("code") || trimmed.eq_ignore_ascii_case("snippet") {
            Ok(Self::Code)
        } else if trimmed.eq_ignore_ascii_case("link")
            || trimmed.eq_ignore_ascii_case("links")
            || trimmed.eq_ignore_ascii_case("url")
            || trimmed.eq_ignore_ascii_case("urls")
        {
            Ok(Self::Link)
        } else if trimmed.eq_ignore_ascii_case("image")
            || trimmed.eq_ignore_ascii_case("images")
            || trimmed.eq_ignore_ascii_case("img")
        {
            Ok(Self::Image)
        } else if trimmed.eq_ignore_ascii_case("file") || trimmed.eq_ignore_ascii_case("files") {
            Ok(Self::File)
        } else if trimmed.eq_ignore_ascii_case("colour")
            || trimmed.eq_ignore_ascii_case("colours")
            || trimmed.eq_ignore_ascii_case("color")
            || trimmed.eq_ignore_ascii_case("colors")
        {
            Ok(Self::Colour)
        } else {
            Err(ProtocolError::UnknownContentKind(
                trimmed.to_ascii_lowercase(),
            ))
        }
    }
}

/// Recognised programming, query, markup, or diagnostic language for code cards.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CodeLanguage {
    Rust,
    TypeScript,
    JavaScript,
    Python,
    Swift,
    Go,
    Sql,
    Json,
    Yaml,
    Toml,
    Shell,
    Diff,
    Html,
    Css,
    Markdown,
    StackTrace,
    Generic,
}

impl CodeLanguage {
    /// Canonical lowercase storage tag for SQLite and search queries.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Rust => "rust",
            Self::TypeScript => "typescript",
            Self::JavaScript => "javascript",
            Self::Python => "python",
            Self::Swift => "swift",
            Self::Go => "go",
            Self::Sql => "sql",
            Self::Json => "json",
            Self::Yaml => "yaml",
            Self::Toml => "toml",
            Self::Shell => "shell",
            Self::Diff => "diff",
            Self::Html => "html",
            Self::Css => "css",
            Self::Markdown => "markdown",
            Self::StackTrace => "stack_trace",
            Self::Generic => "generic",
        }
    }

    /// Human-friendly badge label rendered on code cards.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Rust => "Rust",
            Self::TypeScript => "TypeScript",
            Self::JavaScript => "JavaScript",
            Self::Python => "Python",
            Self::Swift => "Swift",
            Self::Go => "Go",
            Self::Sql => "SQL",
            Self::Json => "JSON",
            Self::Yaml => "YAML",
            Self::Toml => "TOML",
            Self::Shell => "Shell",
            Self::Diff => "Diff",
            Self::Html => "HTML",
            Self::Css => "CSS",
            Self::Markdown => "Markdown",
            Self::StackTrace => "Trace",
            Self::Generic => "Code",
        }
    }
}

impl fmt::Display for CodeLanguage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for CodeLanguage {
    type Err = ProtocolError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let trimmed = s.trim();
        match trimmed {
            "rs" | "rust" => return Ok(Self::Rust),
            "ts" | "typescript" => return Ok(Self::TypeScript),
            "js" | "javascript" => return Ok(Self::JavaScript),
            "py" | "python" => return Ok(Self::Python),
            "swift" => return Ok(Self::Swift),
            "go" | "golang" => return Ok(Self::Go),
            "sql" => return Ok(Self::Sql),
            "json" => return Ok(Self::Json),
            "yaml" | "yml" => return Ok(Self::Yaml),
            "toml" => return Ok(Self::Toml),
            "sh" | "bash" | "zsh" | "shell" => return Ok(Self::Shell),
            "diff" | "patch" => return Ok(Self::Diff),
            "html" => return Ok(Self::Html),
            "css" => return Ok(Self::Css),
            "md" | "markdown" => return Ok(Self::Markdown),
            "trace" | "stacktrace" | "stack_trace" => return Ok(Self::StackTrace),
            "generic" | "code" => return Ok(Self::Generic),
            _ => {}
        }
        let eq = |lit: &str| trimmed.eq_ignore_ascii_case(lit);
        if eq("rs") || eq("rust") {
            Ok(Self::Rust)
        } else if eq("ts") || eq("typescript") {
            Ok(Self::TypeScript)
        } else if eq("js") || eq("javascript") {
            Ok(Self::JavaScript)
        } else if eq("py") || eq("python") {
            Ok(Self::Python)
        } else if eq("swift") {
            Ok(Self::Swift)
        } else if eq("go") || eq("golang") {
            Ok(Self::Go)
        } else if eq("sql") {
            Ok(Self::Sql)
        } else if eq("json") {
            Ok(Self::Json)
        } else if eq("yaml") || eq("yml") {
            Ok(Self::Yaml)
        } else if eq("toml") {
            Ok(Self::Toml)
        } else if eq("sh") || eq("bash") || eq("zsh") || eq("shell") {
            Ok(Self::Shell)
        } else if eq("diff") || eq("patch") {
            Ok(Self::Diff)
        } else if eq("html") {
            Ok(Self::Html)
        } else if eq("css") {
            Ok(Self::Css)
        } else if eq("md") || eq("markdown") {
            Ok(Self::Markdown)
        } else if eq("trace") || eq("stacktrace") || eq("stack_trace") {
            Ok(Self::StackTrace)
        } else if eq("generic") || eq("code") {
            Ok(Self::Generic)
        } else {
            Err(ProtocolError::UnknownCodeLanguage(
                trimmed.to_ascii_lowercase(),
            ))
        }
    }
}

/// Recognised image container format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImageFormat {
    Png,
    Jpeg,
    Webp,
    Tiff,
    Heic,
    Gif,
    Bmp,
    Svg,
    Unknown,
}

impl ImageFormat {
    /// Uppercase badge string for image cards.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Png => "PNG",
            Self::Jpeg => "JPEG",
            Self::Webp => "WEBP",
            Self::Tiff => "TIFF",
            Self::Heic => "HEIC",
            Self::Gif => "GIF",
            Self::Bmp => "BMP",
            Self::Svg => "SVG",
            Self::Unknown => "IMG",
        }
    }
}

/// Lightweight structured token hint surfaced as a pill on plain-text cards.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TokenHint {
    Uuid,
    Jwt,
    Email,
    IpAddress,
    UnixTimestamp,
    GitSha,
    FilePath,
}

/// Parsed sRGB + alpha colour metadata with perceptual contrast and format conversions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColourMeta {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
    /// Original copied string (e.g. `#364962` or `oklch(0.65 0.15 240)`).
    pub original: String,
}

impl ColourMeta {
    /// Formats as `#RRGGBB` (opaque) or `#RRGGBBAA` (translucent).
    #[must_use]
    pub fn to_hex(&self) -> String {
        if self.a == 255 {
            format!("#{:02X}{:02X}{:02X}", self.r, self.g, self.b)
        } else {
            format!("#{:02X}{:02X}{:02X}{:02X}", self.r, self.g, self.b, self.a)
        }
    }

    /// Formats as CSS `rgb(r, g, b)` or `rgba(r, g, b, a)`.
    #[must_use]
    pub fn to_rgb_css(&self) -> String {
        if self.a == 255 {
            format!("rgb({}, {}, {})", self.r, self.g, self.b)
        } else {
            let alpha = f64::from(self.a) / 255.0;
            format!("rgba({}, {}, {}, {:.2})", self.r, self.g, self.b, alpha)
        }
    }

    /// Formats as CSS `hsl(h, s%, l%)`.
    #[must_use]
    pub fn to_hsl_css(&self) -> String {
        let r = f64::from(self.r) / 255.0;
        let g = f64::from(self.g) / 255.0;
        let b = f64::from(self.b) / 255.0;
        let max = r.max(g).max(b);
        let min = r.min(g).min(b);
        let l = (max + min) / 2.0;
        let delta = max - min;
        let (h, s) = if delta.abs() < 1e-9 {
            (0.0, 0.0)
        } else {
            let s = delta / (1.0 - (2.0 * l - 1.0).abs());
            let mut h = if (max - r).abs() < 1e-9 {
                ((g - b) / delta) % 6.0
            } else if (max - g).abs() < 1e-9 {
                (b - r) / delta + 2.0
            } else {
                (r - g) / delta + 4.0
            };
            h *= 60.0;
            if h < 0.0 {
                h += 360.0;
            }
            (h, s)
        };
        if self.a == 255 {
            format!("hsl({:.0}, {:.0}%, {:.0}%)", h, s * 100.0, l * 100.0)
        } else {
            let alpha = f64::from(self.a) / 255.0;
            format!(
                "hsla({:.0}, {:.0}%, {:.0}%, {:.2})",
                h,
                s * 100.0,
                l * 100.0,
                alpha
            )
        }
    }

    /// Formats as CSS `oklch(L C H)` using Björn Ottosson's Oklab transform.
    #[must_use]
    pub fn to_oklch_css(&self) -> String {
        let lr = srgb_to_linear(f64::from(self.r) / 255.0);
        let lg = srgb_to_linear(f64::from(self.g) / 255.0);
        let lb = srgb_to_linear(f64::from(self.b) / 255.0);

        let l = (0.412_221_470_8 * lr + 0.536_332_536_3 * lg + 0.051_445_992_9 * lb).cbrt();
        let m = (0.211_903_498_2 * lr + 0.680_699_545_1 * lg + 0.107_396_956_6 * lb).cbrt();
        let s = (0.088_302_461_9 * lr + 0.281_718_837_6 * lg + 0.629_978_700_5 * lb).cbrt();

        let ok_l = 0.210_454_255_3 * l + 0.793_617_785_0 * m - 0.004_072_046_8 * s;
        let ok_a = 1.977_998_495_1 * l - 2.428_592_205_0 * m + 0.450_593_709_9 * s;
        let ok_b = 0.025_904_037_1 * l + 0.782_771_766_2 * m - 0.808_675_766_0 * s;

        let c = ok_a.hypot(ok_b);
        let mut h = ok_b.atan2(ok_a).to_degrees();
        if h < 0.0 {
            h += 360.0;
        }
        if c < 1e-4 {
            h = 0.0;
        }

        if self.a == 255 {
            format!("oklch({ok_l:.3} {c:.3} {h:.1})")
        } else {
            let alpha = f64::from(self.a) / 255.0;
            format!("oklch({ok_l:.3} {c:.3} {h:.1} / {alpha:.2})")
        }
    }

    /// Returns `true` when dark foreground text provides better WCAG contrast on this swatch.
    #[must_use]
    pub fn is_light(&self) -> bool {
        let lr = srgb_to_linear(f64::from(self.r) / 255.0);
        let lg = srgb_to_linear(f64::from(self.g) / 255.0);
        let lb = srgb_to_linear(f64::from(self.b) / 255.0);
        let luminance = 0.2126 * lr + 0.7152 * lg + 0.0722 * lb;
        luminance > 0.32
    }
}

fn srgb_to_linear(c: f64) -> f64 {
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

/// Metadata extracted for code and structured text cards.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodeMeta {
    pub language: CodeLanguage,
    pub line_count: u32,
    pub char_count: u32,
}

/// Metadata extracted for URL / deep-link cards.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkMeta {
    pub url: String,
    pub scheme: String,
    pub host: String,
    pub path_preview: String,
    pub title: Option<String>,
}

/// Metadata extracted for image cards.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageMeta {
    pub width: u32,
    pub height: u32,
    pub format: ImageFormat,
    pub byte_size: u64,
    pub thumb_hash: Option<ContentHash>,
}

/// Single local filesystem path copied onto the pasteboard.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEntry {
    pub path: String,
    pub file_name: String,
    pub extension: Option<String>,
    pub is_dir: bool,
    pub byte_size: Option<u64>,
    /// Last-modified time (Unix ms) observed at the moment of copying, so a later fetch from
    /// another device can tell "unchanged" from "edited since".
    #[serde(default)]
    pub modified_at_ms: Option<u64>,
}

/// Metadata extracted for single or multi-file copy cards.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileMeta {
    pub entries: Vec<FileEntry>,
    pub thumb_hash: Option<ContentHash>,
}

/// Metadata extracted for plain/rich text cards.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextMeta {
    pub char_count: u32,
    pub word_count: u32,
    pub line_count: u32,
    pub token_hint: Option<TokenHint>,
}

/// Structured type-specific metadata stored alongside every `ClipItem`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ItemDetails {
    Text(TextMeta),
    Code(CodeMeta),
    Link(LinkMeta),
    Image(ImageMeta),
    File(FileMeta),
    Colour(ColourMeta),
}

impl ItemDetails {
    /// Returns the matching top-level [`ContentKind`].
    #[must_use]
    pub const fn kind(&self) -> ContentKind {
        match self {
            Self::Text(_) => ContentKind::Text,
            Self::Code(_) => ContentKind::Code,
            Self::Link(_) => ContentKind::Link,
            Self::Image(_) => ContentKind::Image,
            Self::File(_) => ContentKind::File,
            Self::Colour(_) => ContentKind::Colour,
        }
    }

    /// Digest of the preview picture kept in `thumbs/`, for images and files that have one.
    #[must_use]
    pub const fn thumb_hash(&self) -> Option<ContentHash> {
        match self {
            Self::Image(meta) => meta.thumb_hash,
            Self::File(meta) => meta.thumb_hash,
            _ => None,
        }
    }
}

/// Single pasteboard representation stored in the content-addressed blob store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepresentationMeta {
    /// Apple UTI (e.g. `public.utf8-plain-text`, `public.png`, `public.file-url`).
    pub uti: String,
    /// Standard MIME type (e.g. `text/plain`, `image/png`, `text/uri-list`).
    pub mime: String,
    /// BLAKE3 digest pointing to the Zstd blob in `blobs/` (or lazy remote peer blob).
    pub blob_hash: ContentHash,
    /// Uncompressed payload size in bytes.
    pub byte_size: u64,
    /// Index of the pasteboard item this representation belonged to, so a multi-item copy (three
    /// files in Finder) is written back as three items rather than flattened into one.
    #[serde(default)]
    pub item_index: u32,
}

/// Source application captured alongside a clipboard entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceAppMeta {
    pub bundle_id: String,
    pub name: String,
    /// Optional ARGB header tint matching Paste's quick colour-coded visual scan.
    pub accent_argb: Option<u32>,
    /// Optional content-addressed PNG/WebP icon hash.
    pub icon_hash: Option<ContentHash>,
}

/// Local-only window, document, repository, or page context captured alongside a clip.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceContext {
    /// Title of the frontmost window when the clip was copied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_title: Option<String>,
    /// Active document path reported by the source application.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub document_path: Option<String>,
    /// Git repository name inferred from the active document path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_repo: Option<String>,
    /// Git branch name inferred from the active repository `HEAD`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_branch: Option<String>,
    /// Web page title when copied from a browser.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page_title: Option<String>,
}

impl SourceContext {
    /// Returns `true` when no context fields are populated.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.window_title.is_none()
            && self.document_path.is_none()
            && self.git_repo.is_none()
            && self.git_branch.is_none()
            && self.page_title.is_none()
    }
}

/// Kind of local lifecycle event recorded in the append-only `clip_events` trail.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClipEventKind {
    Copied,
    CopiedAgain,
    Pasted,
    CopiedOut,
    AgentRead,
    SearchMiss,
}

impl ClipEventKind {
    /// Canonical lowercase storage tag for SQLite.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Copied => "copied",
            Self::CopiedAgain => "copied_again",
            Self::Pasted => "pasted",
            Self::CopiedOut => "copied_out",
            Self::AgentRead => "agent_read",
            Self::SearchMiss => "search_miss",
        }
    }
}

impl fmt::Display for ClipEventKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Single local-only lifecycle event attached to a clip (or search miss when `item_id` is `None`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipEvent {
    pub at_ms: u64,
    pub item_id: Option<ItemId>,
    pub kind: ClipEventKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_bundle_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Aggregated paste and destination trail summary for a clip card or preview passport.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipTrailSummary {
    pub paste_count: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_pasted_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recent_targets: Vec<String>,
}

/// Canonical persisted clipboard item shared across local store, UI, migrator, and sync.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipItem {
    pub id: ItemId,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    pub origin_device: DeviceId,
    pub kind: ContentKind,
    pub details: ItemDetails,
    pub title: Option<String>,
    /// Bounded snippet shown directly on the card (no disk blob read needed while scrolling).
    pub preview_text: String,
    /// Normalised searchable body indexed into FTS5.
    pub search_text: String,
    /// Canonical BLAKE3 hash used for deduplication and sync identity.
    pub content_hash: ContentHash,
    pub source_app: Option<SourceAppMeta>,
    /// Address of the page the clip was copied from, when the browser recorded one. Provenance
    /// only: it never decides what kind of clip this is.
    #[serde(default)]
    pub source_url: Option<String>,
    pub representations: Vec<RepresentationMeta>,
    /// Simple v1 Saved / Starred flag (`⌘S`).
    pub is_saved: bool,
    /// True for sensitive/device-bound items that must never leave this device during sync.
    pub is_local_only: bool,
    /// When the clip was hidden by a delete that can still be undone (Unix ms). An erased clip has
    /// no `ClipItem` at all.
    pub deleted_at_ms: Option<u64>,
}

/// Whether the full content of a clip is on this device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "presence", rename_all = "snake_case")]
pub enum ItemPresence {
    /// Every representation (and, for file clips, every copied file) can be pasted now.
    Here,
    /// Only metadata and a thumbnail are here. `missing_bytes` is what a fetch would transfer, or
    /// `0` when the size was not recorded.
    Remote { missing_bytes: u64 },
}

/// Progress or outcome of pulling a clip's full content from the device that has it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum FetchState {
    /// Bytes are arriving. `total_bytes` is `0` until the peer has answered.
    Fetching {
        received_bytes: u64,
        total_bytes: u64,
    },
    /// Everything arrived and was verified. The clip can be pasted.
    Done,
    /// The device that has it did not answer. Trying again later may work.
    Offline,
    /// The device answered and no longer has it (deleted, moved, or erased).
    Gone,
    /// The original file still exists but was edited after it was copied.
    Changed,
    /// The user cancelled.
    Cancelled,
    /// Anything else, with a message fit to show a person.
    Failed { message: String },
}

/// Who produced a clipboard entry or occurrence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActorKind {
    /// Human copy or local CLI invocation without agent attribution.
    Human,
    /// Coding or desktop agent acting on a user's behalf.
    Agent,
}

impl ActorKind {
    /// Canonical lowercase storage tag.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Human => "human",
            Self::Agent => "agent",
        }
    }
}

impl fmt::Display for ActorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ActorKind {
    type Err = ProtocolError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "human" => Ok(Self::Human),
            "agent" => Ok(Self::Agent),
            other => Err(ProtocolError::UnknownContentKind(other.to_owned())),
        }
    }
}

/// Honest attestation strength for an actor claim (never claims cryptographic verification of a
/// same-UID local caller).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActorAttestation {
    /// Directly observed by Shelf desktop capture or local OS peer.
    Observed,
    /// Claimed by a harness environment variable (`T3CODE_THREAD_ID`, `CLAUDE_CODE_SESSION_ID`,
    /// `CODEX_THREAD_ID`, `AI_AGENT`).
    HarnessClaimed,
    /// Self-declared by the caller via `--agent` or MCP client metadata.
    SelfDeclared,
    /// Received over peer sync and asserted by a remote device.
    PeerAsserted,
}

impl ActorAttestation {
    /// Canonical lowercase storage tag.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Observed => "observed",
            Self::HarnessClaimed => "harness_claimed",
            Self::SelfDeclared => "self_declared",
            Self::PeerAsserted => "peer_asserted",
        }
    }

    /// Plain-text wording for UI previews and CLI output. Never uses "verified".
    #[must_use]
    pub fn plain_label(self, peer_name: Option<&str>) -> String {
        match self {
            Self::Observed => "observed on this machine".to_owned(),
            Self::HarnessClaimed => "claimed by harness".to_owned(),
            Self::SelfDeclared => "self-declared".to_owned(),
            Self::PeerAsserted => match peer_name.filter(|s| !s.trim().is_empty()) {
                Some(peer) => format!("reported by {peer}"),
                None => "reported by peer".to_owned(),
            },
        }
    }
}

impl fmt::Display for ActorAttestation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ActorAttestation {
    type Err = ProtocolError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "observed" => Ok(Self::Observed),
            "harness_claimed" => Ok(Self::HarnessClaimed),
            "self_declared" => Ok(Self::SelfDeclared),
            "peer_asserted" => Ok(Self::PeerAsserted),
            other => Err(ProtocolError::UnknownContentKind(other.to_owned())),
        }
    }
}

/// Actor identity attached to a clip or append-only occurrence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActorMeta {
    pub kind: ActorKind,
    pub attestation: ActorAttestation,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundle_id: Option<String>,
}

/// Kind of content fingerprint stored in [`SourceRef`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceRefKind {
    FileSha256,
    GitBlobOid,
    Url,
}

/// Content-fingerprinted reference used for staleness checks (survives `HEAD` movement when the
/// underlying bytes are unchanged).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceRef {
    pub kind: SourceRefKind,
    /// Relative repo path, local file path, or URL.
    pub target: String,
    /// Hex digest (SHA-256 or Git blob OID).
    pub digest: String,
}

/// Sync-safe structured provenance metadata recorded alongside an actor occurrence.
/// Private window titles and arbitrary local paths stay in local-only `item_context`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipProvenance {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_short: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dirty: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_reply_to: Option<ItemId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub derived_from: Option<ItemId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_ref: Option<SourceRef>,
}

impl ClipProvenance {
    /// Returns `true` when no provenance fields are populated.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.repo.is_none()
            && self.branch.is_none()
            && self.commit_short.is_none()
            && self.dirty.is_none()
            && self.thread_id.is_none()
            && self.in_reply_to.is_none()
            && self.derived_from.is_none()
            && self.file_name.is_none()
            && self.source_ref.is_none()
    }
}

/// Read-time content staleness verdict computed from [`SourceRef`] fingerprints.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StalenessVerdict {
    /// Target content matches the recorded fingerprint (even if `HEAD` moved).
    Fresh,
    /// Target exists and its bytes differ from the recorded fingerprint.
    Stale,
    /// Target file is missing or moved.
    Missing,
    /// No verifiable fingerprint or target could not be inspected.
    Unverifiable,
}

impl StalenessVerdict {
    /// Canonical lowercase storage/wire tag.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Fresh => "fresh",
            Self::Stale => "stale",
            Self::Missing => "missing",
            Self::Unverifiable => "unverifiable",
        }
    }
}

impl fmt::Display for StalenessVerdict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Append-only provenance occurrence row recorded on every `put` or dedup hit so a second actor
/// never overwrites the first actor's provenance while sharing content-addressed blobs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemOccurrence {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<i64>,
    pub item_id: ItemId,
    pub at_ms: u64,
    pub origin_device: DeviceId,
    pub actor: ActorMeta,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<ClipProvenance>,
}

/// Append-only mutation recorded in `sync_ops` for Phase 6 sovereign E2EE peer sync.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncOp {
    pub op_id: ItemId,
    pub hlc: Hlc,
    pub item_id: ItemId,
    pub kind: SyncOpKind,
}

/// Typed journal payload for [`SyncOp`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum SyncOpKind {
    InsertItem {
        item: Box<ClipItem>,
    },
    TombstoneItem {
        deleted_at_ms: u64,
    },
    SetSaved {
        is_saved: bool,
    },
    /// The same content was copied again, which moves the clip to the top.
    Used {
        at_ms: u64,
    },
    /// Rename or clear a clip's title independently of star and recency.
    SetTitle {
        title: Option<String>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn item_id_uuidv7_round_trips_timestamp_and_string() {
        let ts = 1_766_586_000_123u64;
        let id = ItemId::from_unix_ms(ts, [1, 2, 3, 4, 5, 6, 7, 8, 9, 10]);
        assert_eq!(id.timestamp_ms(), ts);
        assert_eq!(id.0[6] >> 4, 7);
        assert_eq!(id.0[8] >> 6, 2);

        let formatted = id.to_string();
        assert_eq!(formatted.len(), 36);
        let parsed: ItemId = formatted.parse().unwrap();
        assert_eq!(parsed, id);
    }

    #[test]
    fn content_hash_hex_round_trips() {
        let mut raw = [0u8; 32];
        raw[0] = 0xab;
        raw[31] = 0x0f;
        let hash = ContentHash(raw);
        let parsed: ContentHash = hash.to_hex().parse().unwrap();
        assert_eq!(parsed, hash);
    }

    #[test]
    fn an_hlc_never_repeats_or_goes_back() {
        for counter in [0, 5, u16::MAX] {
            let clock = Hlc::new(1000, counter, DeviceId::new("dev-a"));
            for now_ms in [0, 999, 1000, 1001] {
                assert!(clock.tick(now_ms) > clock, "{clock:?} at {now_ms}");
            }
        }
    }

    #[test]
    fn colour_conversions_and_contrast_are_accurate() {
        let white = ColourMeta {
            r: 255,
            g: 255,
            b: 255,
            a: 255,
            original: "#ffffff".into(),
        };
        assert_eq!(white.to_hex(), "#FFFFFF");
        assert_eq!(white.to_rgb_css(), "rgb(255, 255, 255)");
        assert_eq!(white.to_hsl_css(), "hsl(0, 0%, 100%)");
        assert_eq!(white.to_oklch_css(), "oklch(1.000 0.000 0.0)");
        assert!(white.is_light());

        let navy = ColourMeta {
            r: 15,
            g: 23,
            b: 42,
            a: 255,
            original: "#0f172a".into(),
        };
        assert!(!navy.is_light());
    }

    #[test]
    fn sync_op_json_round_trip() {
        let op = SyncOp {
            op_id: ItemId::from_unix_ms(1_700_000_000_000, [9; 10]),
            hlc: Hlc::new(1_700_000_000_000, 0, DeviceId::new("mac-1")),
            item_id: ItemId::from_unix_ms(1_700_000_000_000, [1; 10]),
            kind: SyncOpKind::SetSaved { is_saved: true },
        };
        let encoded = serde_json::to_string(&op).unwrap();
        let decoded: SyncOp = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, op);

        for title in [Some("Quarterly notes".to_owned()), None] {
            let title_op = SyncOp {
                kind: SyncOpKind::SetTitle { title },
                ..op.clone()
            };
            let enc = serde_json::to_string(&title_op).unwrap();
            let dec: SyncOp = serde_json::from_str(&enc).unwrap();
            assert_eq!(dec, title_op);
        }
    }

    #[test]
    fn code_language_parses_common_aliases() {
        let cases = [
            ("rs", CodeLanguage::Rust),
            ("Rust", CodeLanguage::Rust),
            ("ts", CodeLanguage::TypeScript),
            ("typescript", CodeLanguage::TypeScript),
            ("js", CodeLanguage::JavaScript),
            ("javascript", CodeLanguage::JavaScript),
            ("py", CodeLanguage::Python),
            ("python", CodeLanguage::Python),
            ("swift", CodeLanguage::Swift),
            ("go", CodeLanguage::Go),
            ("golang", CodeLanguage::Go),
            ("sql", CodeLanguage::Sql),
            ("json", CodeLanguage::Json),
            ("yaml", CodeLanguage::Yaml),
            ("yml", CodeLanguage::Yaml),
            ("toml", CodeLanguage::Toml),
            ("sh", CodeLanguage::Shell),
            ("bash", CodeLanguage::Shell),
            ("zsh", CodeLanguage::Shell),
            ("shell", CodeLanguage::Shell),
            ("diff", CodeLanguage::Diff),
            ("patch", CodeLanguage::Diff),
            ("html", CodeLanguage::Html),
            ("css", CodeLanguage::Css),
            ("md", CodeLanguage::Markdown),
            ("markdown", CodeLanguage::Markdown),
            ("trace", CodeLanguage::StackTrace),
            ("stacktrace", CodeLanguage::StackTrace),
            ("stack_trace", CodeLanguage::StackTrace),
            ("generic", CodeLanguage::Generic),
            ("code", CodeLanguage::Generic),
        ];
        for (input, expected) in cases {
            assert_eq!(input.parse::<CodeLanguage>().unwrap(), expected, "{input}");
        }
        assert!("brainfuck".parse::<CodeLanguage>().is_err());
    }

    #[test]
    fn source_context_and_clip_event_round_trip() {
        let empty = SourceContext::default();
        assert!(empty.is_empty());
        assert_eq!(serde_json::to_string(&empty).unwrap(), "{}");

        let ctx = SourceContext {
            window_title: Some("lib.rs — shelf".into()),
            document_path: Some("/repo/crates/shelf-protocol/src/lib.rs".into()),
            git_repo: Some("shelf".into()),
            git_branch: Some("main".into()),
            page_title: None,
        };
        assert!(!ctx.is_empty());
        let decoded_ctx: SourceContext =
            serde_json::from_str(&serde_json::to_string(&ctx).unwrap()).unwrap();
        assert_eq!(decoded_ctx, ctx);

        let ev = ClipEvent {
            at_ms: 1_700_000_000_000,
            item_id: Some(ItemId::from_unix_ms(1_700_000_000_000, [2; 10])),
            kind: ClipEventKind::Pasted,
            app_bundle_id: Some("dev.zed.Zed".into()),
            app_name: Some("Zed".into()),
            detail: None,
        };
        let decoded_ev: ClipEvent =
            serde_json::from_str(&serde_json::to_string(&ev).unwrap()).unwrap();
        assert_eq!(decoded_ev, ev);
        assert_eq!(ClipEventKind::CopiedAgain.as_str(), "copied_again");
    }

    #[test]
    fn provenance_types_and_honest_attestation_labels_round_trip() {
        let prov = ClipProvenance {
            repo: Some("shelf".into()),
            branch: Some("main".into()),
            commit_short: Some("cb73b96".into()),
            dirty: Some(false),
            thread_id: Some("thread-1".into()),
            in_reply_to: None,
            derived_from: None,
            file_name: Some("lib.rs".into()),
            source_ref: Some(SourceRef {
                kind: SourceRefKind::GitBlobOid,
                target: "crates/shelf-protocol/src/lib.rs".into(),
                digest: "0123456789abcdef0123456789abcdef01234567".into(),
            }),
        };
        assert!(!prov.is_empty());
        assert!(ClipProvenance::default().is_empty());
        let decoded: ClipProvenance =
            serde_json::from_str(&serde_json::to_string(&prov).unwrap()).unwrap();
        assert_eq!(decoded, prov);

        assert_eq!(
            ActorAttestation::Observed.plain_label(None),
            "observed on this machine"
        );
        assert_eq!(
            ActorAttestation::HarnessClaimed.plain_label(None),
            "claimed by harness"
        );
        assert_eq!(
            ActorAttestation::SelfDeclared.plain_label(None),
            "self-declared"
        );
        assert_eq!(
            ActorAttestation::PeerAsserted.plain_label(Some("MacBook")),
            "reported by MacBook"
        );
        assert_eq!(
            ActorAttestation::PeerAsserted.plain_label(None),
            "reported by peer"
        );
        for att in [
            ActorAttestation::Observed,
            ActorAttestation::HarnessClaimed,
            ActorAttestation::SelfDeclared,
            ActorAttestation::PeerAsserted,
        ] {
            let label = att.plain_label(Some("MacBook"));
            assert!(!label.to_ascii_lowercase().contains("verified"));
            assert_eq!(att.as_str().parse::<ActorAttestation>().unwrap(), att);
        }
        assert_eq!(StalenessVerdict::Fresh.as_str(), "fresh");
        assert_eq!(StalenessVerdict::Stale.as_str(), "stale");
        assert_eq!(StalenessVerdict::Missing.as_str(), "missing");
        assert_eq!(StalenessVerdict::Unverifiable.as_str(), "unverifiable");
    }

    #[test]
    fn checked_timestamp_ms_accepts_only_uuidv7() {
        let ts = 1_766_586_000_000u64;
        let v7 = ItemId::from_unix_ms(ts, [0x12; 10]);
        assert_eq!(v7.checked_timestamp_ms(), Some(ts));
        assert_eq!(v7.timestamp_ms(), ts);

        // UUIDv4 (version nibble 4) with random high bytes resembling a Paste-migrated ID.
        let mut v4_bytes = [
            0x62, 0x39, 0x45, 0xAA, 0xBB, 0xCC, 0x40, 0x11, 0x80, 0x22, 0x33, 0x44, 0x55, 0x66,
            0x77, 0x88,
        ];
        let v4 = ItemId(v4_bytes);
        assert_eq!(v4.checked_timestamp_ms(), None);

        // Version nibble 0 and 15 must also return None.
        v4_bytes[6] = 0x0f;
        assert_eq!(ItemId(v4_bytes).checked_timestamp_ms(), None);
        v4_bytes[6] = 0xf0;
        assert_eq!(ItemId(v4_bytes).checked_timestamp_ms(), None);

        // Version nibble 7 with a non-RFC-9562 variant must also return None.
        let mut bad_variant = v7.0;
        bad_variant[8] &= 0x3f;
        assert_eq!(ItemId(bad_variant).checked_timestamp_ms(), None);
    }
}
