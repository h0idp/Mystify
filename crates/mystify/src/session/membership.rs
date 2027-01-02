//! Saved state for an open collection. A local library snapshot is only a fallback:
//! the item might be in a folder that has never been opened on this device.
use std::collections::HashMap;
use std::time::{Duration, Instant};

const FRESH_FOR: Duration = Duration::from_secs(15);
const RETRY_AFTER: Duration = Duration::from_secs(5);

enum Check {
    Pending(u64),
    WaitUntil(Instant),
}

struct Entry {
    saved: Option<bool>,
    check: Check,
}

#[derive(Default)]
pub(crate) struct Membership(HashMap<String, Entry>);

impl Membership {
    pub fn get(&self, uri: &str) -> Option<&bool> {
        self.0.get(uri)?.saved.as_ref()
    }

    /// Optimistic edits and rollbacks supersede any older check for the same item.
    pub fn insert(&mut self, uri: String, saved: bool) -> Option<bool> {
        let check = Check::WaitUntil(Instant::now() + FRESH_FOR);
        self.0.insert(uri, Entry { saved: Some(saved), check }).and_then(|old| old.saved)
    }

    pub fn begin(&mut self, uri: &str, revision: u64, now: Instant) -> bool {
        if let Some(entry) = self.0.get_mut(uri) {
            match entry.check {
                Check::Pending(rev) if rev == revision => return false,
                Check::WaitUntil(until) if now < until => return false,
                _ => entry.check = Check::Pending(revision),
            }
        } else {
            self.0.insert(uri.into(), Entry { saved: None, check: Check::Pending(revision) });
        }
        true
    }

    /// Only confirmed changes warrant an extra sidebar refresh. The first lookup
    /// might just identify an item in a folder outside the root listing.
    pub fn finish(&mut self, uri: &str, revision: u64, result: Option<bool>, now: Instant) -> bool {
        let Some(entry) = self.0.get_mut(uri) else { return false };
        if !matches!(entry.check, Check::Pending(rev) if rev == revision) {
            return false;
        }
        let Some(saved) = result else {
            entry.check = Check::WaitUntil(now + RETRY_AFTER);
            return false;
        };
        entry.check = Check::WaitUntil(now + FRESH_FOR);
        entry.saved.replace(saved).is_some_and(|old| old != saved)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const URI: &str = "spotify:playlist:test";

    #[test]
    fn refreshes_both_directions_without_duplicate_requests() {
        let mut cache = Membership::default();
        let mut now = Instant::now();
        for saved in [false, true, false] {
            assert!(cache.begin(URI, 0, now));
            assert!(!cache.begin(URI, 0, now + FRESH_FOR));
            let previous = cache.get(URI).copied();
            assert_eq!(cache.finish(URI, 0, Some(saved), now), previous.is_some());
            assert_eq!(cache.get(URI), Some(&saved));
            assert!(!cache.begin(URI, 0, now + FRESH_FOR - Duration::from_millis(1)));
            now += FRESH_FOR;
        }
    }

    #[test]
    fn checks_are_independent_and_stable_values_do_not_reload_the_sidebar() {
        let mut cache = Membership::default();
        let other = "spotify:album:other";
        let now = Instant::now();
        assert!(cache.begin(URI, 0, now));
        assert!(cache.begin(other, 0, now));
        assert!(!cache.finish(other, 0, Some(true), now));
        assert_eq!(cache.get(URI), None);
        assert!(cache.begin(other, 0, now + FRESH_FOR));
        assert!(!cache.finish(other, 0, Some(true), now + FRESH_FOR));
        assert!(!cache.finish(other, 0, Some(false), now + FRESH_FOR));
        assert_eq!(cache.get(other), Some(&true));
    }

    #[test]
    fn failures_leave_unknown_or_confirmed_values_alone_and_allow_retry() {
        let mut cache = Membership::default();
        let now = Instant::now();
        assert!(cache.begin(URI, 0, now));
        cache.finish(URI, 0, None, now);
        assert_eq!(cache.get(URI), None);
        assert!(!cache.begin(URI, 0, now));
        let retry = now + RETRY_AFTER;
        assert!(cache.begin(URI, 0, retry));
        cache.finish(URI, 0, Some(true), retry);
        assert!(cache.begin(URI, 0, retry + FRESH_FOR));
        cache.finish(URI, 0, None, retry + FRESH_FOR);
        assert_eq!(cache.get(URI), Some(&true));
    }

    #[test]
    fn superseded_replies_cannot_change_a_newer_check_or_local_edit() {
        let mut cache = Membership::default();
        let now = Instant::now();
        assert!(cache.begin(URI, 1, now));
        assert!(cache.begin(URI, 2, now));
        cache.finish(URI, 1, Some(false), now);
        assert_eq!(cache.get(URI), None);
        assert!(!cache.begin(URI, 2, now));
        cache.insert(URI.into(), true);
        cache.finish(URI, 2, Some(false), now);
        assert_eq!(cache.get(URI), Some(&true));
        assert_eq!(cache.insert(URI.into(), false), Some(true));
        assert_eq!(cache.get(URI), Some(&false));
    }
}
