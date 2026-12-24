//! Pure data, storage, and cross-device sync contracts for Shelf.
//!
//! Zero OS, UI, SQLite, or async runtime dependencies so macOS, Linux, iOS, Android, CLI tools,
//! and headless tests share one identical type layer.

use serde::{Deserialize, Serialize};

/// Globally unique, time-ordered clipboard item identifier (UUIDv7 bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ItemId(pub [u8; 16]);

/// Stable cryptographic device identifier for multi-device origin tracking and sync.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DeviceId(pub String);

/// Content-addressed BLAKE3 digest for deduplicated blobs and thumbnails.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ContentHash(pub [u8; 32]);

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_kind_equality_is_reflexive() {
        assert_eq!(ContentKind::Colour, ContentKind::Colour);
        assert_ne!(ContentKind::Code, ContentKind::Text);
    }
}
