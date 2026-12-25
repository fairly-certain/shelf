//! Decoded pictures held for the strip, letting go of the least recently shown first.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use rune::{Image, ImageCache};
use shelf_protocol::ContentHash;

use crate::theme::Faint;

#[derive(Debug)]
struct Held {
    image: Image,
    faint: Faint,
    shown_at: u64,
}

/// Maximum number of missing picture hashes remembered across hides.
const MAX_ABSENT: usize = 512;

/// A bounded set of decoded pictures. One instance holds thumbnails, another app icons.
#[derive(Debug)]
pub(crate) struct Pictures {
    held: HashMap<ContentHash, Held>,
    /// Asked for and not answered yet, so a scroll does not ask twice.
    asked: HashSet<ContentHash>,
    /// The store has no such picture. Asking again would not help.
    absent: HashSet<ContentHash>,
    capacity: usize,
    now: u64,
}

impl Pictures {
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            held: HashMap::new(),
            asked: HashSet::new(),
            absent: HashSet::new(),
            capacity,
            now: 0,
        }
    }

    pub(crate) fn get(&self, hash: ContentHash) -> Option<&Image> {
        self.held.get(&hash).map(|h| &h.image)
    }

    /// Whether there is nothing to wait for: it is here, or there is none.
    pub(crate) fn is_settled(&self, hash: &ContentHash) -> bool {
        self.held.contains_key(hash) || self.absent.contains(hash)
    }

    /// An icon, and on which cards it needs something behind it.
    pub(crate) fn icon(&self, hash: ContentHash) -> Option<(&Image, Faint)> {
        self.held.get(&hash).map(|h| (&h.image, h.faint))
    }

    /// Marks `on_screen` as in use and returns the ones that still need loading.
    pub(crate) fn want(
        &mut self,
        on_screen: impl IntoIterator<Item = ContentHash>,
    ) -> Vec<ContentHash> {
        self.now += 1;
        let mut missing = Vec::new();
        for hash in on_screen {
            if let Some(held) = self.held.get_mut(&hash) {
                held.shown_at = self.now;
            } else if !self.absent.contains(&hash) && self.asked.insert(hash) {
                missing.push(hash);
            }
        }
        missing
    }

    /// Takes the answer to [`Self::want`]. `None` means the store has no such picture.
    pub(crate) fn admit(
        &mut self,
        cache: &ImageCache,
        hash: ContentHash,
        picture: Option<(Arc<[u8]>, Faint)>,
    ) {
        self.asked.remove(&hash);
        match picture {
            Some((bytes, faint)) => self.insert(hash, cache.load(bytes), faint),
            None => {
                if self.absent.len() >= MAX_ABSENT {
                    self.absent.clear();
                }
                self.absent.insert(hash);
            }
        }
    }

    pub(crate) fn insert(&mut self, hash: ContentHash, image: Image, faint: Faint) {
        let shown_at = self.now;
        self.held.insert(
            hash,
            Held {
                image,
                faint,
                shown_at,
            },
        );
        while self.held.len() > self.capacity {
            let oldest = self
                .held
                .iter()
                .filter(|(_, h)| h.shown_at < self.now)
                .min_by_key(|(_, h)| h.shown_at)
                .map(|(hash, _)| *hash);
            // Everything left is on screen now. A very wide display may hold more than capacity.
            let Some(oldest) = oldest else { break };
            self.held.remove(&oldest);
        }
    }

    /// Lets go of everything except `keep`.
    ///
    /// Keeps known-absent hashes (bounded to [`MAX_ABSENT`]) so missing thumbnails/icons do not
    /// trigger an async worker round-trip on every reopen.
    pub(crate) fn keep_only(&mut self, keep: &HashSet<ContentHash>) {
        self.held.retain(|hash, _| keep.contains(hash));
        self.held.shrink_to_fit();
        self.asked.clear();
        if self.absent.len() > MAX_ABSENT / 2 {
            self.absent.retain(|hash| keep.contains(hash));
            self.absent.shrink_to_fit();
        }
    }

    /// Forgets known-absent hashes after a store mutation where new pictures may have arrived.
    pub(crate) fn clear_absent(&mut self) {
        self.absent.clear();
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.held.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shelf_core::hash_bytes;

    #[test]
    fn the_least_recently_shown_picture_goes_first_and_shown_ones_never_go() {
        let cache = ImageCache::new(Arc::new(|| {}));
        let h: Vec<ContentHash> = (0u8..5).map(|n| hash_bytes(&[n])).collect();
        let px = |cache: &ImageCache| cache.rgba(1, 1, Arc::<[u8]>::from(vec![0u8; 4]));
        let mut p = Pictures::new(3);
        for hash in &h[..3] {
            assert_eq!(p.want([*hash]), [*hash]);
            p.insert(*hash, px(&cache), Faint::default());
        }
        assert!(p.want([h[0]]).is_empty(), "already held");
        p.want([h[3]]);
        p.insert(h[3], px(&cache), Faint::default());
        assert!(p.get(h[1]).is_none(), "1 was shown longest ago");
        assert!(p.get(h[0]).is_some() && p.get(h[2]).is_some());

        p.want(h.iter().copied());
        for hash in &h {
            p.insert(*hash, px(&cache), Faint::default());
        }
        assert_eq!(p.len(), 5, "all five are on screen");
    }

    #[test]
    fn absent_hashes_survive_keep_only_and_clear_on_mutation() {
        let cache = ImageCache::new(Arc::new(|| {}));
        let missing = hash_bytes(b"missing-thumb");
        let keep_hash = hash_bytes(b"present-thumb");
        let mut keep = HashSet::new();
        keep.insert(keep_hash);

        let mut p = Pictures::new(4);
        assert_eq!(p.want([missing]), [missing]);
        p.admit(&cache, missing, None);
        assert!(p.is_settled(&missing));

        p.keep_only(&keep);
        assert!(p.is_settled(&missing), "absent hash survives keep_only");
        assert!(
            p.want([missing]).is_empty(),
            "must not re-ask worker for known-absent picture after hide"
        );

        p.clear_absent();
        assert!(!p.is_settled(&missing));
        assert_eq!(p.want([missing]), [missing]);
    }
}
