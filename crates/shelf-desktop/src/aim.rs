//! Which clip a key is about. Every key that does something to a clip goes through here.
//!
//! A key is bound when it is pressed, and never again: to the clip the person saw, or to a place in
//! the answer they are waiting for. It is never bound to whatever happens to be selected later.
//!
//! - The ring, moved there by the person: that clip.
//! - The ring, where it was put: also that clip, if the strip answers what is being asked.
//! - A number: the clip that has it on screen, if the strip answers what is being asked.
//! - Something new was typed, or another filter picked, and the strip still shows the old answer:
//!   the first clip, or the one with that number, in the answer to come.
//! - End was pressed and the last clip has not been loaded: the last clip.
//! - Return or ⌘C within [`SEEN_MS`] of opening, before the strip has caught up: the newest clip.
//!   Nobody can have read the strip yet, and who copies, opens and presses Return means that copy.
//!   Deleting and starring are not like that. They always go by what is on screen. If the clip that
//!   had the ring is deleted before the strip catches up, it is the one that was meant after all.
//!
//! Every key is done as soon as its clip is known and its card is loaded, in the order they were
//! pressed. Asking something else while a key waits drops it, because its answer will never come.
//! A key held down acts once.

use shelf_protocol::ItemId;

/// How long the shelf has to be up before its first card counts as seen.
pub(crate) const SEEN_MS: u64 = 250;

/// What a key does to a clip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Act {
    Paste { plain: bool },
    Copy,
    ToggleStar,
    Delete,
    OpenMenu,
    OpenPage,
}

impl Act {
    /// Means the newest clip when pressed too soon to have seen which one that is.
    const fn may_be_blind(self) -> bool {
        matches!(self, Self::Paste { .. } | Self::Copy)
    }

    /// Would come as a surprise once the person has moved on.
    pub(crate) const fn is_for_now(self) -> bool {
        matches!(self, Self::Paste { .. } | Self::OpenMenu | Self::OpenPage)
    }
}

/// How a key points at a clip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Pointer {
    Ring,
    /// Counted from 0.
    Number(usize),
}

/// What a key was bound to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Aim {
    Clip(ItemId),
    /// The clip in this place, counted from 0, of the answer to come.
    Nth(usize),
    /// The first clip of the answer to come, unless the one that had the ring is deleted first.
    Newest {
        ringed: Option<ItemId>,
    },
    /// The last clip, once everything before it has been listed.
    Last,
}

/// What the person had in front of them when the key was pressed.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Seen {
    /// The clip with the ring.
    pub(crate) ringed: Option<ItemId>,
    /// The person put the ring there.
    pub(crate) chose: bool,
    /// The strip shows the answer to something else than what is being asked now.
    pub(crate) is_outdated: bool,
    /// The strip has yet to catch up, and has been up for less than [`SEEN_MS`].
    pub(crate) is_unread: bool,
    /// On the way to the last clip.
    pub(crate) seeking_end: bool,
}

impl Seen {
    /// Binds a key, or `None` if it points at nothing. `numbered` finds the clip with a number.
    pub(crate) fn aim(
        self,
        act: Act,
        pointer: Pointer,
        numbered: impl Fn(usize) -> Option<ItemId>,
    ) -> Option<Aim> {
        match pointer {
            Pointer::Ring if self.seeking_end => Some(Aim::Last),
            Pointer::Ring if self.chose => self.ringed.map(Aim::Clip),
            Pointer::Ring if self.is_outdated => Some(Aim::Nth(0)),
            Pointer::Ring if self.is_unread && act.may_be_blind() => Some(Aim::Newest {
                ringed: self.ringed,
            }),
            Pointer::Ring => self.ringed.map(Aim::Clip),
            Pointer::Number(at) if self.is_outdated => Some(Aim::Nth(at)),
            Pointer::Number(at) => numbered(at).map(Aim::Clip),
        }
    }
}
