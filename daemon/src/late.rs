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

/// Most jobs kept at once. The oldest goes first.
pub(crate) const MAX_ENTRIES: usize = 64;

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

    fn evict_to_fit(&mut self, extra_bytes: usize) {
        while self.map.len() >= MAX_ENTRIES || self.bytes + extra_bytes > MAX_BYTES {
            let Some(&oldest) = self.order.front() else {
                break;
            };
            self.remove(oldest);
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
            let Some(&oldest) = self.order.iter().find(|x| **x != keep) else {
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
    fn the_map_keeps_at_most_max_entries_and_drops_the_oldest() {
        let late = LateResults::default();
        for id in 0..(MAX_ENTRIES as u64 + 10) {
            late.expect(id, "fk");
        }
        assert_eq!(late.len(), MAX_ENTRIES);
        assert_eq!(late.lookup(0), Lookup::Unknown);
        assert_eq!(late.lookup(MAX_ENTRIES as u64 + 9), Lookup::Running);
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
