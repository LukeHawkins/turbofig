//! Per-file lanes: the state one connected file needs on the per-job path.
//!
//! A lane is keyed by `fileKey`, not by connection: two windows on one file,
//! or a UI reconnect, share one lane. A connection that has not sent
//! `FILE_INFO` yet has its own private lane (an empty key) until it does.
//! Each lane holds its own pending-request map behind its own mutex, so a
//! reply on one file never waits for a lock that another file holds.
//!
//! Lock order, everywhere: the connection registry, then the `lanes` map,
//! then one lane. No code holds two lanes at once, and no lane lock is held
//! across an `.await`.

use serde_json::Value;
use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;
use tokio::sync::{mpsc, oneshot};

/// One pending request awaiting a plugin reply.
pub(crate) struct PendingEntry {
    /// The connection the request was sent on. A RESULT or STARTED frame is
    /// applied only when it arrives on this same connection (#33).
    pub conn_id: u64,
    pub registered_at: Instant,
    /// Set by a STARTED frame for this request.
    pub started: Arc<AtomicBool>,
    pub tx: oneshot::Sender<Value>,
}

/// The mutable state of one lane. See the module docs.
#[derive(Default)]
pub(crate) struct Lane {
    /// Set when the lane is removed. A request is never registered in a
    /// closed lane, so a caller racing a socket close gets "not connected".
    pub closed: bool,
    /// The live connections on this file, oldest first. The last one is
    /// the newest, which routing prefers.
    pub conns: Vec<(u64, mpsc::UnboundedSender<String>)>,
    /// Requests sent to a plugin on this file and not yet answered.
    pub pending: HashMap<u64, PendingEntry>,
    /// EXECUTE/SCREENSHOT jobs admitted and not yet finished.
    pub in_flight: usize,
    /// When the oldest still-admitted job was let through.
    pub oldest_admitted: Option<Instant>,
    /// When an admitted job last finished.
    pub last_completed: Option<Instant>,
}

impl Lane {
    /// Adds `conn_id`, keeping `conns` sorted by id.
    pub fn add_conn(&mut self, conn_id: u64, tx: mpsc::UnboundedSender<String>) {
        if self.conns.iter().any(|(id, _)| *id == conn_id) {
            return;
        }
        let at = self.conns.partition_point(|(id, _)| *id < conn_id);
        self.conns.insert(at, (conn_id, tx));
    }

    /// Removes `conn_id` and every pending entry it owns. Dropping an entry
    /// drops its sender, so its caller sees a disconnect.
    pub fn remove_conn(&mut self, conn_id: u64) {
        self.conns.retain(|(id, _)| *id != conn_id);
        self.pending.retain(|_, e| e.conn_id != conn_id);
    }

    /// Takes every pending entry `conn_id` owns out of this lane.
    pub fn take_pending_of(&mut self, conn_id: u64) -> Vec<(u64, PendingEntry)> {
        let ids: Vec<u64> = self
            .pending
            .iter()
            .filter(|(_, e)| e.conn_id == conn_id)
            .map(|(id, _)| *id)
            .collect();
        ids.into_iter()
            .filter_map(|id| self.pending.remove(&id).map(|e| (id, e)))
            .collect()
    }
}

/// A lane behind its own mutex.
pub(crate) struct LaneCell {
    /// The `fileKey`, or empty for a connection's private lane.
    pub key: String,
    inner: Mutex<Lane>,
}

impl LaneCell {
    pub fn new(key: String) -> Arc<Self> {
        Arc::new(Self {
            key,
            inner: Mutex::new(Lane::default()),
        })
    }

    /// Locks the lane. A poisoned lock is recovered: the lane data is still
    /// usable, and one panic must not fail every later job on the file.
    pub fn lock(&self) -> MutexGuard<'_, Lane> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(conn_id: u64) -> PendingEntry {
        let (tx, _rx) = oneshot::channel();
        PendingEntry {
            conn_id,
            registered_at: Instant::now(),
            started: Arc::new(AtomicBool::new(false)),
            tx,
        }
    }

    #[test]
    fn conns_stay_sorted_by_id_without_duplicates() {
        let mut lane = Lane::default();
        let (tx, _rx) = mpsc::unbounded_channel();
        lane.add_conn(7, tx.clone());
        lane.add_conn(3, tx.clone());
        lane.add_conn(9, tx.clone());
        lane.add_conn(7, tx);
        let ids: Vec<u64> = lane.conns.iter().map(|(id, _)| *id).collect();
        assert_eq!(ids, vec![3, 7, 9]);
    }

    #[test]
    fn removing_a_conn_drops_only_its_own_pending_entries() {
        let mut lane = Lane::default();
        let (tx, _rx) = mpsc::unbounded_channel();
        lane.add_conn(1, tx.clone());
        lane.add_conn(2, tx);
        lane.pending.insert(10, entry(1));
        lane.pending.insert(11, entry(2));
        lane.remove_conn(1);
        assert_eq!(lane.conns.len(), 1);
        assert!(lane.pending.contains_key(&11));
        assert!(!lane.pending.contains_key(&10));
    }

    #[test]
    fn take_pending_of_moves_only_that_conns_entries() {
        let mut lane = Lane::default();
        lane.pending.insert(10, entry(1));
        lane.pending.insert(11, entry(2));
        lane.pending.insert(12, entry(1));
        let mut taken: Vec<u64> = lane
            .take_pending_of(1)
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        taken.sort_unstable();
        assert_eq!(taken, vec![10, 12]);
        assert_eq!(lane.pending.len(), 1);
    }
}
