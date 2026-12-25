//! What can be done with a card, for its menu.

use rune::{PopupItem, PopupMenu, Shortcut};
use shelf_protocol::ItemId;

use crate::away::Whereabouts;
use crate::model::CardItem;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Action {
    Paste,
    PastePlain,
    Copy,
    CopyPlain,
    OpenPage,
    Star,
    Unstar,
    Delete,
}

impl Action {
    const ALL: [Self; 8] = [
        Self::Paste,
        Self::PastePlain,
        Self::Copy,
        Self::CopyPlain,
        Self::OpenPage,
        Self::Star,
        Self::Unstar,
        Self::Delete,
    ];

    pub(crate) const fn title(self) -> &'static str {
        match self {
            Self::Paste => "Paste",
            Self::PastePlain => "Paste as plain text",
            Self::Copy => "Copy",
            Self::CopyPlain => "Copy as plain text",
            Self::OpenPage => "Open page",
            Self::Star => "Star",
            Self::Unstar => "Unstar",
            Self::Delete => "Delete",
        }
    }

    pub(crate) fn from_title(title: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|a| a.title() == title)
    }

    /// The keys that do the same without the menu.
    pub(crate) fn keys(self) -> Option<Shortcut> {
        let keys = match self {
            Self::Paste => "enter",
            Self::PastePlain => "shift+enter",
            Self::Copy => "mod+c",
            Self::CopyPlain => return None,
            Self::OpenPage => "mod+o",
            Self::Star | Self::Unstar => "mod+s",
            // Works with or without a search in the box.
            Self::Delete => "mod+shift+backspace",
        };
        keys.parse().ok()
    }

    /// Names its entry in the menu Shelf draws.
    pub(crate) fn key(self) -> String {
        format!("menu/{}", self.title())
    }

    /// Whether a line goes above this one: pasting a clip, taking it elsewhere, keeping it, and
    /// losing it are apart.
    pub(crate) const fn starts_group(self) -> bool {
        matches!(self, Self::Copy | Self::Star | Self::Unstar | Self::Delete)
    }
}

/// A card's open menu. It keeps the clip it was opened on, whatever happens to the list.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct CardMenu {
    pub(crate) id: ItemId,
    pub(crate) actions: Vec<Action>,
    /// Where Shelf draws it, on systems without a menu of their own.
    pub(crate) drawn_at: Option<(f32, f32)>,
    /// The entry the keyboard is on.
    pub(crate) lit: Option<usize>,
}

impl CardMenu {
    /// Lists what applies to `card`.
    pub(crate) fn new(card: &CardItem, place: Whereabouts<'_>) -> Self {
        let reachable = match place {
            Whereabouts::Gone(_) | Whereabouts::Changed(_) => false,
            Whereabouts::Away(away) => away.device.is_some(),
            _ => true,
        };
        let actions = Action::ALL
            .into_iter()
            .filter(|action| match action {
                Action::Paste | Action::Copy => reachable,
                Action::PastePlain | Action::CopyPlain => reachable && card.plain_differs,
                Action::OpenPage => card.page.is_some(),
                Action::Star => !card.is_saved,
                Action::Unstar => card.is_saved,
                Action::Delete => true,
            })
            .collect();
        Self {
            id: card.id,
            actions,
            drawn_at: None,
            lit: None,
        }
    }

    /// The same entries for the system to show.
    pub(crate) fn native(&self) -> PopupMenu {
        let mut menu = PopupMenu::new();
        for (at, action) in self.actions.iter().enumerate() {
            if at > 0 && action.starts_group() {
                menu = menu.separator();
            }
            let mut item = PopupItem::new(action.title(), action.title());
            if let Some(keys) = action.keys() {
                item = item.key_equivalent(keys);
            }
            menu = menu.item(item);
        }
        menu
    }

    /// Moves to the next or previous entry, going round at the ends.
    pub(crate) fn step(&mut self, down: bool) {
        let count = self.actions.len();
        if count > 0 {
            self.lit = Some(match self.lit {
                None if down => 0,
                None => count - 1,
                Some(at) if down => (at + 1) % count,
                Some(at) => (at + count - 1) % count,
            });
        }
    }

    pub(crate) fn lit_action(&self) -> Option<Action> {
        self.lit.and_then(|at| self.actions.get(at).copied())
    }
}
