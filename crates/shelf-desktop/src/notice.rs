//! The one line Shelf uses to say something: what just happened, and the way out of it.

use crate::worker::NotKept;

#[cfg(target_os = "macos")]
const PASTE_KEYS: &str = "⌘V";
#[cfg(not(target_os = "macos"))]
const PASTE_KEYS: &str = "Ctrl+V";
#[cfg(target_os = "macos")]
const UNDO_KEYS: &str = "⌘Z";
#[cfg(target_os = "macos")]
const DELETE_KEYS: &str = "⌘⌫";
#[cfg(not(target_os = "macos"))]
const DELETE_KEYS: &str = "Ctrl+⌫";
#[cfg(not(target_os = "macos"))]
const UNDO_KEYS: &str = "Ctrl+Z";

/// How long a deleted clip can be brought back.
pub(crate) const UNDO_WINDOW_MS: u64 = 10_000;
/// How long other notices stay.
const NOTICE_MS: u64 = 6_000;

/// Something worth telling the person.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Notice {
    Deleted,
    /// The clip is on the clipboard, but the app it was meant for did not come forward.
    PasteYourself,
    /// The clip is on the clipboard, but the system has not allowed Shelf to press keys.
    MayNotPressKeys,
    /// The keys were pressed while a password field, or a terminal guarding its input, may have
    /// swallowed them.
    SecureInput,
    ClipboardRefused,
    /// A copy, or part of one, did not make it into the history.
    NotKept(NotKept),
    /// The clip was erased between choosing it and pasting it.
    ClipIsGone,
    /// Its bytes are not on this device.
    NothingToPaste,
    /// A fetch finished too late to paste by itself.
    Landed,
    /// The other device no longer has it, or has a different version by now.
    CannotFetch,
    /// Paste without formatting was asked of a clip that has no text.
    NoPlainText,
    /// Shelf cannot work at all.
    Fatal(String),
}

impl Notice {
    pub(crate) fn text(&self) -> String {
        match self {
            Self::Deleted => format!("Deleted. {UNDO_KEYS} brings it back."),
            Self::PasteYourself | Self::MayNotPressKeys => {
                format!("Copied. Press {PASTE_KEYS} to paste.")
            }
            Self::SecureInput => {
                format!("Pasted while secure input is on. If nothing appeared, press {PASTE_KEYS}.")
            }
            Self::ClipboardRefused => {
                "Not pasted. The clipboard did not accept this clip.".to_owned()
            }
            Self::ClipIsGone => "Not pasted. This clip has been deleted.".to_owned(),
            Self::NothingToPaste => {
                "Not pasted. This clip’s content is not on this computer.".to_owned()
            }
            Self::NotKept(why) => not_kept(why),
            Self::Landed => "It is here now. Press Return to paste.".to_owned(),
            Self::CannotFetch => {
                format!("This clip can no longer be fetched. {DELETE_KEYS} removes it.")
            }
            Self::NoPlainText => "Not pasted. This clip has no plain text.".to_owned(),
            Self::Fatal(message) => message.clone(),
        }
    }

    /// The button beside the text, if the person can fix the cause.
    pub(crate) const fn action(&self) -> Option<&'static str> {
        match self {
            Self::MayNotPressKeys if cfg!(target_os = "macos") => Some("Allow direct paste"),
            _ => None,
        }
    }

    /// How long it stays, or `None` for good.
    pub(crate) const fn lasts_ms(&self) -> Option<u64> {
        match self {
            Self::Deleted => Some(UNDO_WINDOW_MS),
            Self::Fatal(_) => None,
            _ => Some(NOTICE_MS),
        }
    }
}

fn not_kept(why: &NotKept) -> String {
    let from = |app: &Option<String>| app.clone().unwrap_or_else(|| "The app".to_owned());
    match why {
        NotKept::TooLarge => "Not all of that copy was kept. It is too large.".to_owned(),
        NotKept::TooSlow { app } => {
            format!(
                "Not all of that copy was kept. {} took too long.",
                from(app)
            )
        }
        NotKept::Denied => "That copy was not kept. The system did not allow it.".to_owned(),
        NotKept::Nothing { app } => {
            format!(
                "That copy was not kept. {} gave nothing to keep.",
                from(app)
            )
        }
        NotKept::DiskFull => "That copy was not kept. The disk is full.".to_owned(),
        NotKept::Busy => "That copy was not kept. The history was busy.".to_owned(),
        NotKept::Other(err) => format!("That copy was not kept. {err}"),
    }
}
