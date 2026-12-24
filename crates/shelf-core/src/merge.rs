//! How devices come to agree about a clip, whatever they hear and in whatever order.
//!
//! A clip's content never changes after it is captured, and any device's delete is final, so neither
//! needs a clock. That leaves what this module holds: the star, where the latest edit wins, and the
//! time of last use, where the latest time wins. A device gives each use a time later than any it
//! knows of, so the order comes out right although no two clocks agree.

use shelf_protocol::{DeviceId, Hlc, SyncOp, SyncOpKind};

/// How far after our own time another device may claim that a clip was used. A later claim comes from
/// a clock that is wrong, and is taken to mean now.
pub const TIME_ALLOWANCE_MS: u64 = 10 * 60 * 1_000;

/// The last time an edit may carry, some 9,000 years off. Every device ignores the star in an edit
/// said to be later, so a nonsense clock cannot leave a clip that nobody can star any more.
const LAST_WALL_MS: u64 = 1 << 48;

/// The parts of a clip that devices can change after it exists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Marks {
    pub is_saved: bool,
    /// Clock of the edit that decided `is_saved`.
    pub saved_at: Hlc,
    /// When the clip was last used, which decides its place in the list.
    pub used_ms: u64,
}

impl Default for Marks {
    /// Says nothing: any operation outranks it.
    fn default() -> Self {
        Self {
            is_saved: false,
            saved_at: Hlc::new(0, 0, DeviceId::new("")),
            used_ms: 0,
        }
    }
}

impl Marks {
    /// The star, or `unheard` when nobody has said anything about it yet.
    #[must_use]
    pub fn star_or(&self, unheard: bool) -> bool {
        if self.saved_at == Self::default().saved_at {
            unheard
        } else {
            self.is_saved
        }
    }

    /// Takes in one operation, heard at `now_ms`. Returns whether anything changed.
    ///
    /// The star comes out the same for any order and any number of repeats, and so does `used_ms`
    /// for every claim within [`TIME_ALLOWANCE_MS`]. A claim beyond that counts from when it was
    /// heard, which differs from device to device.
    ///
    /// Starring leaves `used_ms` alone, because it is not using.
    pub fn apply(&mut self, op: &SyncOp, now_ms: u64) -> bool {
        let (is_saved, used_ms) = match &op.kind {
            SyncOpKind::InsertItem { item } => (Some(item.is_saved), item.updated_at_ms),
            SyncOpKind::SetSaved { is_saved } => (Some(*is_saved), 0),
            SyncOpKind::Used { at_ms } => (None, *at_ms),
            SyncOpKind::TombstoneItem { .. } => (None, 0),
        };
        let mut changed = false;
        if let Some(is_saved) = is_saved
            && op.hlc > self.saved_at
            && op.hlc.wall_ms <= LAST_WALL_MS
        {
            self.is_saved = is_saved;
            self.saved_at = op.hlc.clone();
            changed = true;
        }
        let used_ms = if used_ms > now_ms.saturating_add(TIME_ALLOWANCE_MS) {
            now_ms
        } else {
            used_ms
        };
        if used_ms > self.used_ms {
            self.used_ms = used_ms;
            changed = true;
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shelf_protocol::ItemId;

    #[test]
    fn every_order_ends_the_same() {
        let op = |ms: u64, device: &str, kind| SyncOp {
            op_id: ItemId::from_unix_ms(ms, [0; 10]),
            hlc: Hlc::new(ms, 0, DeviceId::new(device)),
            item_id: ItemId::from_unix_ms(1, [0; 10]),
            kind,
        };
        let ops = [
            op(10, "mac", SyncOpKind::SetSaved { is_saved: true }),
            op(20, "mac", SyncOpKind::SetSaved { is_saved: false }),
            op(20, "linux", SyncOpKind::SetSaved { is_saved: true }),
            op(30, "linux", SyncOpKind::Used { at_ms: 5 }),
            op(5, "mac", SyncOpKind::Used { at_ms: u64::MAX }),
        ];
        // Five is prime, so every step visits all of them.
        for (start, step) in (0..5).flat_map(|start| (1..5).map(move |step| (start, step))) {
            let mut marks = Marks::default();
            for i in 0..10 {
                marks.apply(&ops[(start + i * step) % 5], 1_000);
            }
            // The tie at 20 goes to the device that sorts last.
            assert!(!marks.is_saved);
            assert_eq!(marks.saved_at, ops[1].hlc);
            assert_eq!(marks.used_ms, 1_000);
        }
    }
}
