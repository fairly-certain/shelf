//! How much another machine may put on this one's disk without anyone here asking for it.

use shelf_protocol::ItemId;

use crate::wire::EAGER_TEXT_MAX_BYTES;

const MIB: u64 = 1024 * 1024;

/// Ceilings that ordinary use never meets: the most text one copy can hold is
/// [`EAGER_TEXT_MAX_BYTES`] in each of a few formats, and a pass normally carries a clip or two.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Limits {
    /// Content fetched by itself for one clip.
    pub(crate) clip_bytes: u64,
    /// Pieces fetched by themselves for one clip.
    pub(crate) clip_parts: u32,
    /// Content fetched by itself for the clips of one batch.
    pub(crate) batch_bytes: u64,
    /// Everything received in one pass. Must leave room for a full batch and its frame, so that
    /// every pass gets further than the one before.
    pub(crate) pass_bytes: u64,
}

impl Limits {
    pub(crate) const ORDINARY: Self = Self {
        clip_bytes: 2 * EAGER_TEXT_MAX_BYTES,
        clip_parts: 1_000,
        batch_bytes: 4 * EAGER_TEXT_MAX_BYTES,
        pass_bytes: 1024 * MIB,
    };
}

/// Whether to fetch one more piece without being asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Take {
    Now,
    /// It stays on the other machine until someone opens the clip.
    WhenAsked,
    /// This pass has taken enough. The next one starts from the same batch.
    NextPass,
}

/// What is left of [`Limits`] during one pass.
#[derive(Debug)]
pub(crate) struct Budget {
    limits: Limits,
    pass_left: u64,
    batch_left: u64,
    clip: Option<ItemId>,
    clip_left: u64,
    parts_left: u32,
}

impl Budget {
    pub(crate) const fn new(limits: Limits) -> Self {
        Self {
            limits,
            pass_left: limits.pass_bytes,
            batch_left: 0,
            clip: None,
            clip_left: 0,
            parts_left: 0,
        }
    }

    /// Starts on the next batch, whose own frame held `frame_bytes`.
    pub(crate) fn start_batch(&mut self, frame_bytes: u64) {
        self.pass_left = self.pass_left.saturating_sub(frame_bytes);
        self.batch_left = self.limits.batch_bytes;
        self.clip = None;
    }

    /// Decides about a piece of `clip`. Pieces of one clip come together.
    pub(crate) fn take(&mut self, clip: ItemId, bytes: u64) -> Take {
        if self.clip != Some(clip) {
            self.clip = Some(clip);
            self.clip_left = self.limits.clip_bytes;
            self.parts_left = self.limits.clip_parts;
        }
        if bytes > self.clip_left || bytes > self.batch_left || self.parts_left == 0 {
            return Take::WhenAsked;
        }
        if bytes > self.pass_left {
            return Take::NextPass;
        }
        self.clip_left -= bytes;
        self.batch_left -= bytes;
        self.pass_left -= bytes;
        self.parts_left -= 1;
        Take::Now
    }

    /// Whether to leave the rest for the next pass.
    pub(crate) const fn is_spent(&self) -> bool {
        self.pass_left == 0
    }
}
