//! The one line Shelf uses to say something: what just happened, and the way out of it.

use crate::worker::{NotKept, Purpose};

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
/// How long it takes to have read one.
const READ_MS: u64 = 2_000;

/// Why a clip did not reach the clipboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WhyNot {
    Refused,
    /// Erased between choosing it and using it.
    Deleted,
    /// Its bytes are not on this device.
    NotHere,
    /// Plain text was asked of a clip that has none.
    NoPlainText,
    /// Something else was copied while its content was on the way.
    Overtaken,
}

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
    /// The clip is on the clipboard, as asked.
    Copied,
    /// It will be, once its content is here.
    CopiesOnArrival,
    /// A clip could not be pasted or copied.
    NotDone(Purpose, WhyNot),
    /// A copy, or part of one, did not make it into the history.
    NotKept(NotKept),

    /// A fetch finished too late to paste by itself.
    Landed,
    /// The other device no longer has it, or has a different version by now.
    CannotFetch,
    /// A clip that was wanted could not be fetched this time.
    FetchFailed(String),
    /// A star, a delete or an undo that the history did not take in.
    NotSaved(String),
    /// The clip to star, open or bring back was deleted by something other than this shelf.
    Gone,
    /// The person went on before the clip a key was for had been found.
    NotFoundInTime,
    /// The strip is not up to date, because the history could not be read.
    CannotRead(String),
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
            Self::Copied => "Copied.".to_owned(),
            Self::CopiesOnArrival => "Copies as soon as it is here.".to_owned(),
            Self::NotDone(purpose, why) => {
                let what = match purpose {
                    Purpose::Paste => "pasted",
                    Purpose::Copy => "copied",
                };
                let why = match why {
                    WhyNot::Refused => "The clipboard did not accept this clip.",
                    WhyNot::Deleted => "This clip has been deleted.",
                    WhyNot::NotHere => "This clip’s content is not on this computer.",
                    WhyNot::NoPlainText => "This clip has no plain text.",
                    WhyNot::Overtaken => "Something else was copied first.",
                };
                format!("Not {what}. {why}")
            }
            Self::NotKept(why) => not_kept(why),
            Self::Landed => "It is here now. Press Return to paste.".to_owned(),
            Self::CannotFetch => {
                format!("This clip can no longer be fetched. {DELETE_KEYS} removes it.")
            }
            Self::FetchFailed(why) => format!("This clip could not be fetched. {why}"),
            Self::NotSaved(why) => format!("That change was not saved: {why}."),
            Self::Gone => "That clip is gone. It was deleted elsewhere.".to_owned(),
            Self::NotFoundInTime => {
                "That key did nothing. Its clip had not been found yet.".to_owned()
            }
            Self::CannotRead(why) => {
                format!("The history cannot be read right now. Trying again. {why}")
            }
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

    /// Whether it may go after being up for `up_ms`. What reports a loss has to be read first.
    pub(crate) const fn may_go(&self, up_ms: u64) -> bool {
        match self {
            Self::Fatal(_) => false,
            Self::NotKept(_) | Self::NotSaved(_) | Self::Gone => up_ms >= READ_MS,
            _ => true,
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
