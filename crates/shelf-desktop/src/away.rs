//! Clips whose content is on another device: what the card says about them.

use shelf_protocol::FetchState;

use crate::theme::{format_bytes, format_progress};

/// Set on a card whose content is not all on this device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Away {
    /// The device it was copied on, as the person named it. `None` when no device is paired.
    pub(crate) device: Option<String>,
    /// What fetching it would transfer, or `0` when that was not recorded.
    pub(crate) missing_bytes: u64,
}

/// Where a clip's content is, as far as anyone knows right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Whereabouts<'a> {
    Here,
    Away(&'a Away),
    Coming {
        received_bytes: u64,
        total_bytes: u64,
    },
    Offline {
        away: &'a Away,
        /// The person asked for it, so it is fetched when the device is back.
        wanted: bool,
    },
    Gone(&'a Away),
    Changed(&'a Away),
    Failed(&'a str),
}

impl<'a> Whereabouts<'a> {
    pub(crate) fn of(away: Option<&'a Away>, fetch: Option<&'a FetchState>, wanted: bool) -> Self {
        let Some(away) = away else {
            return Self::Here;
        };
        match fetch {
            Some(FetchState::Fetching {
                received_bytes,
                total_bytes,
            }) => Self::Coming {
                received_bytes: *received_bytes,
                total_bytes: *total_bytes,
            },
            Some(FetchState::Offline) => Self::Offline { away, wanted },
            Some(FetchState::Gone) => Self::Gone(away),
            Some(FetchState::Changed) => Self::Changed(away),
            Some(FetchState::Failed { message }) => Self::Failed(message),
            None | Some(FetchState::Done | FetchState::Cancelled) => Self::Away(away),
        }
    }

    /// The share that has arrived, from 0 to 1.
    pub(crate) fn progress(self) -> f32 {
        match self {
            Self::Here => 1.0,
            Self::Coming {
                received_bytes,
                total_bytes,
            } if total_bytes > 0 => {
                (received_bytes as f64 / total_bytes as f64).clamp(0.0, 1.0) as f32
            }
            _ => 0.0,
        }
    }

    /// What the card says, or `None` for a clip that is simply here.
    pub(crate) fn line(self) -> Option<String> {
        let on = |away: &Away| away.device.clone().unwrap_or_default();
        Some(match self {
            Self::Here => return None,
            Self::Away(away) => match (&away.device, away.missing_bytes) {
                (None, _) => "Not on this computer".to_owned(),
                (Some(device), 0) => format!("On {device}"),
                (Some(device), bytes) => format!("On {device}, {}", format_bytes(bytes)),
            },
            Self::Coming { total_bytes: 0, .. } => "Asking for it…".to_owned(),
            Self::Coming {
                received_bytes,
                total_bytes,
            } => format_progress(received_bytes, total_bytes),
            Self::Offline { away, wanted } => {
                let device = on(away);
                if wanted {
                    format!("{device} is offline. Will fetch when it is back")
                } else {
                    format!("{device} is offline")
                }
            }
            Self::Gone(away) => format!("No longer on {}", on(away)),
            Self::Changed(away) => format!("Edited on {} since", on(away)),
            Self::Failed(message) => message.to_owned(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_state_says_what_it_means() {
        let away = Away {
            device: Some("MacBook".to_owned()),
            missing_bytes: 42 * 1024 * 1024,
        };
        let say = |fetch: Option<FetchState>, wanted| {
            Whereabouts::of(Some(&away), fetch.as_ref(), wanted)
                .line()
                .unwrap()
        };
        assert_eq!(say(None, false), "On MacBook, 42 MB");
        assert_eq!(say(Some(FetchState::Cancelled), false), "On MacBook, 42 MB");
        assert_eq!(
            say(
                Some(FetchState::Fetching {
                    received_bytes: 18 * 1024 * 1024,
                    total_bytes: 42 * 1024 * 1024
                }),
                false
            ),
            "18 of 42 MB"
        );
        assert_eq!(say(Some(FetchState::Offline), false), "MacBook is offline");
        assert_eq!(say(Some(FetchState::Gone), false), "No longer on MacBook");
        assert_eq!(
            say(Some(FetchState::Changed), false),
            "Edited on MacBook since"
        );
        assert_eq!(Whereabouts::of(None, None, false).line(), None);
    }
}
