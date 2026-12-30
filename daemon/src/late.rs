//! Late results: the real outcome of an `execute` job that ended after its
//! deadline (DECISIONS #58).
//!
//! A job that ends `started_unknown` may still be running in the plugin. The
//! daemon records the job here (`expect`, state `Running`). When the plugin
//! sends the real outcome (`LATE_RESULT`, or a late plain `RESULT`), the entry
//! becomes `Done` and a caller can read it with `status` and the `requestId`
//! from the `started_unknown` reply, instead of retrying a job that may have
//! run.
//!
//! One mutex guards one small map, and each call holds it for a map access
//! only. The map is bounded by entry count, total reply bytes and age. A job
//! that ends in time never touches it, so the ordinary path pays nothing.

use serde_json::Value;
use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Most jobs kept at once. The oldest finished job goes first. A job still
/// `Running` may hold its file's write slot (a `LATE_RESULT` must find it),
/// so it stays until `HARD_MAX_ENTRIES`.
pub(crate) const MAX_ENTRIES: usize = 64;

/// The most entries the map ever holds, `Running` ones included. Only more
/// than this many files held at once reach it; the oldest goes then.
pub(crate) const HARD_MAX_ENTRIES: usize = 256;

/// Most bytes of stored replies. The oldest entry goes first.
pub(crate) const MAX_BYTES: usize = 32 * 1024 * 1024;

/// How long an entry lives.
pub(crate) const MAX_AGE: Duration = Duration::from_secs(10 * 60);

/// What a lookup finds.
#[derive(Debug, PartialEq)]
pub(crate) enum Lookup {
    /// No result yet: the job may still be running.
    Running,
    /// The job's real reply, shaped like an `execute` reply.
    Done(Value),
    /// Not known: never recorded, or evicted by age or size.
    Unknown,
}

enum Slot {
    Running,
    Done { reply: Value, bytes: usize },
}

struct Entry {
    /// The file the job ran on. A late result counts only from a connection
    /// on this file (a UI reconnect keeps the same file).
    file_key: String,
    at: Instant,
    slot: Slot,
}

#[derive(Default)]
struct Inner {
    map: HashMap<u64, Entry>,
    /// Ids, oldest first.
    order: VecDeque<u64>,
    bytes: usize,
}

impl Inner {
    fn remove(&mut self, id: u64) {
        if let Some(e) = self.map.remove(&id) {
            if let Slot::Done { bytes, .. } = e.slot {
                self.bytes -= bytes;
            }
            self.order.retain(|x| *x != id);
        }
    }

    fn prune(&mut self, now: Instant) {
        while let Some(&oldest) = self.order.front() {
            let aged = self
                .map
                .get(&oldest)
                .is_none_or(|e| now.saturating_duration_since(e.at) >= MAX_AGE);
            if !aged {
                break;
            }
            self.remove(oldest);
        }
    }

    /// The oldest entry that holds a reply, other than `keep`.
    fn oldest_done_except(&self, keep: Option<u64>) -> Option<u64> {
        self.order.iter().copied().find(|id| {
            Some(*id) != keep
                && matches!(
                    self.map.get(id),
                    Some(Entry {
                        slot: Slot::Done { .. },
                        ..
                    })
                )
        })
    }

    /// The oldest `Running` entry older than `HOLD_CAP`. No lane can still
    /// be held by it: a hold ends by then. An old 0.2.1 plugin or a lost
    /// frame never sends `LATE_RESULT`, so such an entry only fills the map.
    fn oldest_expired_running(&self, now: Instant) -> Option<u64> {
        self.order.iter().copied().find(|id| {
            matches!(
                self.map.get(id),
                Some(Entry { slot: Slot::Running, at, .. })
                    if now.saturating_duration_since(*at) >= crate::lane::HOLD_CAP
            )
        })
    }

    fn evict_to_fit(&mut self, extra_bytes: usize) {
        let now = Instant::now();
        while self.map.len() >= MAX_ENTRIES || self.bytes + extra_bytes > MAX_BYTES {
            // An expired `Running` entry goes first: it can hold nothing and
            // must not push out a reply that has arrived. Another `Running`
            // entry may still hold a lane: it goes only past the hard cap.
            let victim = self
                .oldest_expired_running(now)
                .or_else(|| self.oldest_done_except(None))
                .or_else(|| {
                    (self.map.len() >= HARD_MAX_ENTRIES)
                        .then(|| self.order.front().copied())
                        .flatten()
                });
            let Some(victim) = victim else {
                break;
            };
            self.remove(victim);
        }
    }
}

/// The bounded map of late results. See the module docs.
#[derive(Default)]
pub(crate) struct LateResults {
    inner: Mutex<Inner>,
}

impl LateResults {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Records that job `id` on `file_key` ended `started_unknown` and may
    /// still run.
    pub fn expect(&self, id: u64, file_key: &str) {
        let now = Instant::now();
        let mut g = self.lock();
        g.prune(now);
        g.remove(id);
        g.evict_to_fit(0);
        g.map.insert(
            id,
            Entry {
                file_key: file_key.to_owned(),
                at: now,
                slot: Slot::Running,
            },
        );
        g.order.push_back(id);
    }

    /// Stores the real reply of job `id`. True when the job was `Running`
    /// and `file_key` is its file: only then does the reply count (an
    /// unknown id, a foreign file or a repeat is dropped).
    pub fn complete(&self, id: u64, file_key: &str, reply: Value) -> bool {
        // The size is measured before the lock: a reply can be large.
        let bytes = reply.to_string().len();
        let now = Instant::now();
        let mut g = self.lock();
        g.prune(now);
        let ok = matches!(
            g.map.get(&id),
            Some(Entry { file_key: f, slot: Slot::Running, .. }) if f == file_key
        );
        if !ok {
            return false;
        }
        // Keep the entry's place in the age order, but make room first.
        g.evict_to_fit_keeping(id, bytes);
        let Some(e) = g.map.get_mut(&id) else {
            // A reply larger than the whole budget evicted itself.
            return true;
        };
        e.slot = Slot::Done { reply, bytes };
        g.bytes += bytes;
        true
    }

    /// What is known about job `id`.
    pub fn lookup(&self, id: u64) -> Lookup {
        let now = Instant::now();
        let mut g = self.lock();
        g.prune(now);
        match g.map.get(&id) {
            None => Lookup::Unknown,
            Some(Entry {
                slot: Slot::Running,
                ..
            }) => Lookup::Running,
            Some(Entry {
                slot: Slot::Done { reply, .. },
                ..
            }) => Lookup::Done(reply.clone()),
        }
    }

    /// Entries held (for tests).
    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.lock().map.len()
    }
}

impl Inner {
    /// Evicts the oldest entries other than `keep` until `extra_bytes` fit.
    /// An entry larger than the whole budget is dropped itself.
    fn evict_to_fit_keeping(&mut self, keep: u64, extra_bytes: usize) {
        if extra_bytes > MAX_BYTES {
            self.remove(keep);
            return;
        }
        while self.bytes + extra_bytes > MAX_BYTES {
            // Only a stored reply frees bytes.
            let Some(oldest) = self.oldest_done_except(Some(keep)) else {
                break;
            };
            self.remove(oldest);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_running_entry_is_not_evicted_while_the_map_is_full() {
        let late = LateResults::default();
        for id in 1..=MAX_ENTRIES as u64 {
            late.expect(id, "fk");
        }
        // A finished job goes first, whatever its age.
        assert!(late.complete(2, "fk", json!({"ok": true})));
        late.expect(1000, "fk");
        assert_eq!(late.lookup(2), Lookup::Unknown);
        assert_eq!(late.lookup(1), Lookup::Running, "the oldest still runs");
        // All running: nothing is evicted, so every hold keeps its entry.
        late.expect(1001, "fk");
        assert_eq!(late.lookup(1), Lookup::Running);
        assert_eq!(late.lookup(1001), Lookup::Running);
        assert!(late.complete(1, "fk", json!({"ok": true, "result": 9})));
    }

    #[test]
    fn the_map_stays_bounded_even_when_every_entry_runs() {
        let late = LateResults::default();
        for id in 1..=(HARD_MAX_ENTRIES as u64 * 2) {
            late.expect(id, "fk");
        }
        assert!(late.len() <= HARD_MAX_ENTRIES, "{}", late.len());
        assert_eq!(
            late.lookup(HARD_MAX_ENTRIES as u64 * 2),
            Lookup::Running,
            "the newest is kept"
        );
    }

    #[test]
    fn an_unknown_id_is_unknown() {
        assert_eq!(LateResults::default().lookup(1), Lookup::Unknown);
    }

    #[test]
    fn a_job_runs_then_completes_and_the_reply_is_readable() {
        let late = LateResults::default();
        late.expect(7, "fk");
        assert_eq!(late.lookup(7), Lookup::Running);
        assert!(late.complete(7, "fk", json!({"ok": true, "result": 1})));
        assert_eq!(
            late.lookup(7),
            Lookup::Done(json!({"ok": true, "result": 1}))
        );
    }

    #[test]
    fn a_result_for_an_unknown_job_or_another_file_is_dropped() {
        let late = LateResults::default();
        assert!(!late.complete(9, "fk", json!({"ok": true})));
        assert_eq!(late.len(), 0, "a forged id stores nothing");
        late.expect(9, "fk");
        assert!(!late.complete(9, "other", json!({"ok": true})));
        assert_eq!(late.lookup(9), Lookup::Running);
    }

    #[test]
    fn a_second_result_for_a_done_job_is_dropped() {
        let late = LateResults::default();
        late.expect(1, "fk");
        assert!(late.complete(1, "fk", json!({"ok": true, "result": "first"})));
        assert!(!late.complete(1, "fk", json!({"ok": true, "result": "second"})));
        assert_eq!(
            late.lookup(1),
            Lookup::Done(json!({"ok": true, "result": "first"}))
        );
    }

    #[test]
    fn the_map_keeps_at_most_max_entries_and_drops_the_oldest_finished_job() {
        let late = LateResults::default();
        for id in 0..(MAX_ENTRIES as u64 + 10) {
            late.expect(id, "fk");
            // Each job finishes at once, so every one can be evicted.
            assert!(late.complete(id, "fk", json!({"ok": true})));
        }
        assert_eq!(late.len(), MAX_ENTRIES);
        assert_eq!(late.lookup(0), Lookup::Unknown);
        assert_eq!(
            late.lookup(MAX_ENTRIES as u64 + 9),
            Lookup::Done(json!({"ok": true}))
        );
    }

    #[test]
    fn stored_replies_stay_under_the_byte_cap_and_the_oldest_goes_first() {
        let late = LateResults::default();
        let big = "x".repeat(MAX_BYTES / 3 + 1024);
        for id in 1..=4 {
            late.expect(id, "fk");
            assert!(late.complete(id, "fk", json!({"ok": true, "result": big})));
        }
        assert!(late.lock().bytes <= MAX_BYTES);
        assert_eq!(late.lookup(1), Lookup::Unknown, "the oldest was evicted");
        assert!(matches!(late.lookup(4), Lookup::Done(_)));
    }

    #[test]
    fn a_reply_over_the_whole_budget_is_not_stored() {
        let late = LateResults::default();
        late.expect(1, "fk");
        let huge = "x".repeat(MAX_BYTES + 1);
        assert!(late.complete(1, "fk", json!({"ok": true, "result": huge})));
        assert_eq!(late.lookup(1), Lookup::Unknown);
        assert_eq!(late.lock().bytes, 0);
    }

    #[test]
    fn an_expired_running_entry_goes_before_an_arrived_reply() {
        let late = LateResults::default();
        // 64 jobs that never send a late result, all older than HOLD_CAP.
        for id in 1..=MAX_ENTRIES as u64 {
            late.expect(id, "fk");
            late.lock().map.get_mut(&id).unwrap().at =
                Instant::now() - crate::lane::HOLD_CAP - Duration::from_secs(1);
        }
        // Job 1 gets its late result, then a new job arrives.
        assert!(late.complete(1, "fk", json!({"ok": true})));
        late.expect(1000, "fk");
        assert_eq!(late.lookup(1), Lookup::Done(json!({"ok": true})));
        assert_eq!(late.lookup(2), Lookup::Unknown);
        assert_eq!(late.lookup(1000), Lookup::Running);
    }

    #[test]
    fn a_young_running_entry_is_kept_before_a_reply_goes() {
        let late = LateResults::default();
        for id in 1..=MAX_ENTRIES as u64 {
            late.expect(id, "fk");
        }
        assert!(late.complete(1, "fk", json!({"ok": true})));
        late.expect(1000, "fk");
        assert_eq!(late.lookup(1), Lookup::Unknown);
        assert_eq!(late.lookup(2), Lookup::Running);
    }

    #[test]
    fn an_old_entry_is_pruned() {
        let late = LateResults::default();
        late.expect(1, "fk");
        late.lock().map.get_mut(&1).unwrap().at = Instant::now()
            .checked_sub(MAX_AGE + Duration::from_secs(1))
            .unwrap();
        assert_eq!(late.lookup(1), Lookup::Unknown);
        assert_eq!(late.len(), 0);
    }
}
