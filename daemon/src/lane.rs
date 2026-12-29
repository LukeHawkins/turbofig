//! Per-file lanes: the state one connected file needs on the per-job path.
//!
//! A lane is keyed by `fileKey`, not by connection: two windows on one file,
//! or a UI reconnect, share one lane. A connection that has not sent
//! `FILE_INFO` yet has its own private lane (an empty key) until it does.
//! Each lane holds its own pending-request map behind its own mutex, so a
//! reply on one file never waits for a lock that another file holds.
//!
//! The lane also owns the file's write queue (DECISIONS #56). The daemon
//! sends one `EXECUTE` at a time per file. A caller that finds the write
//! slot taken waits in the daemon, in a `FairQueue`: FIFO for one client,
//! one job per client in turn between clients. The slot is a `WriteTicket`
//! (RAII). Dropping it frees the slot and hands a new ticket to the next
//! waiter. A grant carries the ticket itself, so a waiter that is gone
//! before it reads its grant still frees the slot when the grant drops.
//!
//! Lock order, everywhere: the connection registry, then the `lanes` map,
//! then one lane. No code holds two lanes at once, and no lane lock is held
//! across an `.await`.

use serde_json::Value;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot};

/// Most write jobs that may wait on one file. A memory bound only: under
/// normal use the queue stays far below it.
pub(crate) const MAX_QUEUED_PER_FILE: usize = 256;

/// One pending request awaiting a plugin reply.
pub(crate) struct PendingEntry {
    /// The connection the request was sent on. A RESULT or STARTED frame is
    /// applied only when it arrives on this same connection (#33).
    pub conn_id: u64,
    pub registered_at: Instant,
    /// Set by a STARTED frame for this request.
    pub started: Arc<AtomicBool>,
    /// `Some(longest hold)` for a write job (`EXECUTE`). When such a job ends
    /// `started_unknown`, the file's write slot is held (see `Hold`).
    pub hold_max: Option<Duration>,
    pub tx: oneshot::Sender<Value>,
}

/// Longest the write slot stays held after a `started_unknown` (the smaller
/// of the job's run budget and this).
pub(crate) const HOLD_CAP: Duration = Duration::from_secs(60);

/// A hold on a file's write slot. A write job ended `started_unknown`, so it
/// may still run in the plugin. No new write job is sent until the hold ends,
/// which only `LATE_RESULT`, a late plain `RESULT` for `id`, or the hold's
/// own time limit does (DECISIONS #58). A plugin whose main thread answers
/// again does not end it: that proves nothing about the earlier job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Hold {
    /// The request id of the job that may still run.
    pub id: u64,
}

/// Why a queued write job was answered without being sent. In every case
/// the job never reached the plugin, so a retry is safe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Refusal {
    /// The caller's queue deadline passed.
    MaxWait(Duration),
    /// The file's plugin stopped answering (`not_started`, `lane_stalled`).
    Stalled,
    /// The daemon began an upgrade drain (`not_started`, `draining`).
    Draining,
    /// The file closed and no window reconnected in time.
    Disconnected,
}

/// What a waiter receives from the lane.
pub(crate) enum Grant {
    /// The write slot, and the connection to send on (the file's newest).
    Go(Admitted),
    /// Answer the caller without sending.
    Fail(Refusal),
}

/// A granted write slot and its target connection.
pub(crate) struct Admitted {
    pub ticket: WriteTicket,
    pub conn_id: u64,
    pub tx: mpsc::UnboundedSender<String>,
}

/// One caller waiting for the write slot.
struct Waiter {
    id: u64,
    tx: oneshot::Sender<Grant>,
}

/// Waiting callers: one FIFO per client, served one job per client in turn.
/// An unnamed client is the empty key, so all unnamed callers share one
/// FIFO bucket.
#[derive(Default)]
pub(crate) struct FairQueue {
    buckets: HashMap<String, VecDeque<Waiter>>,
    /// Clients with a waiting job, in serving order.
    ring: VecDeque<String>,
    len: usize,
}

impl FairQueue {
    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    fn push(&mut self, client: &str, w: Waiter) {
        match self.buckets.get_mut(client) {
            Some(q) => q.push_back(w),
            None => {
                self.buckets.insert(client.to_owned(), VecDeque::from([w]));
                self.ring.push_back(client.to_owned());
            }
        }
        self.len += 1;
    }

    /// The next waiter in round-robin order.
    fn pop(&mut self) -> Option<Waiter> {
        let client = self.ring.pop_front()?;
        let q = self.buckets.get_mut(&client)?;
        let w = q.pop_front();
        if q.is_empty() {
            self.buckets.remove(&client);
        } else {
            self.ring.push_back(client);
        }
        if w.is_some() {
            self.len -= 1;
        }
        w
    }

    /// Removes the waiter `id` of `client`. False when it is no longer
    /// queued (it was granted or answered).
    fn remove(&mut self, client: &str, id: u64) -> bool {
        let Some(q) = self.buckets.get_mut(client) else {
            return false;
        };
        let Some(at) = q.iter().position(|w| w.id == id) else {
            return false;
        };
        q.remove(at);
        self.len -= 1;
        if q.is_empty() {
            self.buckets.remove(client);
            self.ring.retain(|c| c != client);
        }
        true
    }

    /// Takes every waiter out, in no particular order.
    fn drain(&mut self) -> Vec<Waiter> {
        self.ring.clear();
        self.len = 0;
        self.buckets.drain().flat_map(|(_, q)| q).collect()
    }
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
    /// True while a write job holds the slot (a `WriteTicket` exists).
    pub write_busy: bool,
    /// Callers waiting for the write slot.
    pub queue: FairQueue,
    next_waiter: u64,
    /// Bumped each time the last connection leaves, so a reconnect-grace
    /// timer from an earlier gap never closes the lane.
    pub orphan_epoch: u64,
    /// Set when a write job ran past its run budget and the plugin did not
    /// answer a `STATUS` probe (its main thread is blocked). While set, new
    /// write jobs are refused at once and nothing is granted. Any frame
    /// from the plugin, or a new connection, clears it.
    pub stalled: bool,
    /// Set after a write job ended `started_unknown`. While set, nothing is
    /// granted and a new write job waits. See `Hold`.
    pub hold: Option<Hold>,
    /// SCREENSHOT jobs admitted and not yet finished.
    pub reads_out: usize,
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

    /// Write jobs sent or waiting (for status and the `busy` depth).
    pub fn writes(&self) -> usize {
        self.queue.len() + usize::from(self.write_busy)
    }

    /// Answers every waiter with `reason` and empties the queue.
    pub fn fail_waiters(&mut self, reason: Refusal) {
        for w in self.queue.drain() {
            let _ = w.tx.send(Grant::Fail(reason));
        }
    }

    /// Marks the lane stalled and answers every waiter `lane_stalled`. The
    /// running job is not touched: a stall never fails a job that was sent.
    pub fn mark_stalled(&mut self) {
        self.stalled = true;
        self.fail_waiters(Refusal::Stalled);
    }

    /// Closes the lane: no new request or waiter, and every waiter is
    /// answered as disconnected.
    pub fn close(&mut self) {
        self.closed = true;
        self.fail_waiters(Refusal::Disconnected);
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

/// Hands the free write slot to the next live waiter. Call with the lane
/// locked. Does nothing while the slot is taken, the lane is closed, or no
/// connection is live (a reconnect gap): the waiters keep their place.
pub(crate) fn pump(cell: &Arc<LaneCell>, lane: &mut Lane) {
    if lane.closed || lane.write_busy || lane.stalled || lane.hold.is_some() {
        return;
    }
    let Some((conn_id, tx)) = lane.conns.last().cloned() else {
        return;
    };
    while let Some(w) = lane.queue.pop() {
        lane.write_busy = true;
        let grant = Grant::Go(Admitted {
            ticket: WriteTicket {
                lane: Some(cell.clone()),
            },
            conn_id,
            tx: tx.clone(),
        });
        match w.tx.send(grant) {
            Ok(()) => return,
            // The waiter is gone: take the ticket back without running its
            // drop (the lane is locked here) and try the next one.
            Err(Grant::Go(mut a)) => {
                a.ticket.lane = None;
                lane.write_busy = false;
            }
            Err(Grant::Fail(_)) => lane.write_busy = false,
        }
    }
}

/// Holds `cell`'s write slot after job `id` ended `started_unknown`, for at
/// most `max`. Call with the lane locked. The slot stays out of reach until
/// `end_hold` runs for `id` (a late result) or the timer below fires. Needs a
/// tokio runtime for the timer; with none (a sync unit test) the hold has no
/// time limit.
pub(crate) fn start_hold(cell: &Arc<LaneCell>, lane: &mut Lane, id: u64, max: Duration) {
    lane.hold = Some(Hold { id });
    if let Ok(rt) = tokio::runtime::Handle::try_current() {
        let cell = cell.clone();
        rt.spawn(async move {
            tokio::time::sleep(max).await;
            let mut lane = cell.lock();
            end_hold(&cell, &mut lane, id);
        });
    }
}

/// Ends the hold when it belongs to job `id`, and hands the slot to the next
/// waiter. Call with the lane locked. True when a hold ended.
pub(crate) fn end_hold(cell: &Arc<LaneCell>, lane: &mut Lane, id: u64) -> bool {
    if lane.hold.is_some_and(|h| h.id == id) {
        lane.hold = None;
        pump(cell, lane);
        true
    } else {
        false
    }
}

/// The file's write slot. Dropping it frees the slot and grants it to the
/// next waiter.
pub(crate) struct WriteTicket {
    lane: Option<Arc<LaneCell>>,
}

impl Drop for WriteTicket {
    fn drop(&mut self) {
        if let Some(cell) = self.lane.take() {
            let mut lane = cell.lock();
            lane.write_busy = false;
            lane.last_completed = Some(Instant::now());
            pump(&cell, &mut lane);
        }
    }
}

/// The result of asking for the write slot.
pub(crate) enum Enter {
    /// The slot was free: no wait, no channel.
    Ready(Admitted),
    /// The slot is taken: wait on the handle.
    Wait(WaitHandle),
    /// The file's queue is full (a memory bound). Carries the depth.
    Busy(usize),
    /// Answered at once without queueing.
    Refused(Refusal),
}

/// Asks `cell` for its write slot on behalf of `client` (empty: unnamed).
/// Never awaits. On a free lane this is one lock and no allocation.
pub(crate) fn enter_write(cell: &Arc<LaneCell>, client: &str) -> Enter {
    let mut lane = cell.lock();
    if lane.closed {
        return Enter::Refused(Refusal::Disconnected);
    }
    if lane.stalled {
        return Enter::Refused(Refusal::Stalled);
    }
    if !lane.write_busy && lane.hold.is_none() && lane.queue.is_empty() {
        if let Some((conn_id, tx)) = lane.conns.last().cloned() {
            lane.write_busy = true;
            return Enter::Ready(Admitted {
                ticket: WriteTicket {
                    lane: Some(cell.clone()),
                },
                conn_id,
                tx,
            });
        }
    }
    if lane.queue.len() >= MAX_QUEUED_PER_FILE {
        return Enter::Busy(lane.writes());
    }
    lane.next_waiter += 1;
    let id = lane.next_waiter;
    let (tx, rx) = oneshot::channel();
    lane.queue.push(client, Waiter { id, tx });
    Enter::Wait(WaitHandle {
        cell: cell.clone(),
        client: client.to_owned(),
        id,
        rx: Some(rx),
    })
}

/// A caller's place in the write queue. Dropping it (a timeout, or the
/// caller's future dropped) leaves the queue at once; a grant that already
/// arrived is dropped, which frees the slot for the next waiter.
pub(crate) struct WaitHandle {
    cell: Arc<LaneCell>,
    client: String,
    id: u64,
    rx: Option<oneshot::Receiver<Grant>>,
}

impl WaitHandle {
    /// Waits for the slot for at most `max_wait`.
    pub async fn wait(mut self, max_wait: Duration) -> Result<Admitted, Refusal> {
        let started = Instant::now();
        let Some(rx) = self.rx.as_mut() else {
            return Err(Refusal::Disconnected);
        };
        let outcome = tokio::time::timeout(max_wait, rx).await;
        match outcome {
            Ok(Ok(Grant::Go(a))) => {
                self.rx = None;
                Ok(a)
            }
            Ok(Ok(Grant::Fail(r))) => {
                self.rx = None;
                Err(r)
            }
            // The lane dropped the waiter without an answer (closed).
            Ok(Err(_)) => {
                self.rx = None;
                Err(Refusal::Disconnected)
            }
            // Drop leaves the queue, or frees a grant that raced the deadline.
            Err(_) => Err(Refusal::MaxWait(started.elapsed())),
        }
    }
}

impl Drop for WaitHandle {
    fn drop(&mut self) {
        let Some(mut rx) = self.rx.take() else {
            return;
        };
        let removed = self.cell.lock().queue.remove(&self.client, self.id);
        if !removed {
            // Popped already: its grant was sent under the lane lock, so it
            // is in the channel now. Dropping it here (lane unlocked) frees
            // the slot for the next waiter.
            drop(rx.try_recv());
        }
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
            hold_max: None,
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

    /// A named lane with one live connection.
    fn live_lane() -> (Arc<LaneCell>, mpsc::UnboundedReceiver<String>) {
        let cell = LaneCell::new("fk".to_owned());
        let (tx, rx) = mpsc::unbounded_channel();
        cell.lock().add_conn(1, tx);
        (cell, rx)
    }

    fn ready(e: Enter) -> Admitted {
        match e {
            Enter::Ready(a) => a,
            _ => panic!("expected the slot at once"),
        }
    }

    fn waiting(e: Enter) -> WaitHandle {
        match e {
            Enter::Wait(h) => h,
            _ => panic!("expected to wait"),
        }
    }

    #[test]
    fn an_idle_lane_grants_without_awaiting() {
        // `enter_write` is not async: on a free lane it returns the slot
        // with no channel and no wake.
        let (cell, _rx) = live_lane();
        let a = ready(enter_write(&cell, ""));
        assert_eq!(a.conn_id, 1);
        assert!(cell.lock().write_busy);
        drop(a);
        assert!(!cell.lock().write_busy);
        assert!(cell.lock().last_completed.is_some());
    }

    /// Takes the grant a handle already holds, without waiting.
    fn granted(h: &mut WaitHandle) -> Option<Admitted> {
        match h.rx.as_mut()?.try_recv() {
            Ok(Grant::Go(a)) => {
                h.rx = None;
                Some(a)
            }
            _ => None,
        }
    }

    #[test]
    fn round_robin_serves_one_job_per_client_in_turn() {
        let (cell, _rx) = live_lane();
        let running = ready(enter_write(&cell, "a"));
        // a queues 3 jobs, then b 2, then c 1.
        let mut order: Vec<(&str, WaitHandle)> = Vec::new();
        for c in ["a", "a", "a", "b", "b", "c"] {
            order.push((c, waiting(enter_write(&cell, c))));
        }
        assert_eq!(cell.lock().queue.len(), 6);
        let mut served = Vec::new();
        let mut slot = running;
        for _ in 0..6 {
            drop(slot);
            let (c, h) = order
                .iter_mut()
                .find(|(_, h)| h.rx.as_ref().is_some_and(|rx| !rx.is_empty()))
                .expect("one waiter holds the grant");
            served.push(*c);
            slot = granted(h).expect("grant");
        }
        assert_eq!(served, vec!["a", "b", "c", "a", "b", "a"]);
        drop(slot);
        assert!(!cell.lock().write_busy);
    }

    #[test]
    fn unnamed_clients_share_one_fifo_bucket() {
        let (cell, _rx) = live_lane();
        let slot = ready(enter_write(&cell, ""));
        let mut h1 = waiting(enter_write(&cell, ""));
        let mut h2 = waiting(enter_write(&cell, ""));
        let mut named = waiting(enter_write(&cell, "n"));
        drop(slot);
        let s = granted(&mut h1).expect("first unnamed caller first");
        drop(s);
        let s = granted(&mut named).expect("then the named client's turn");
        drop(s);
        assert!(granted(&mut h2).is_some(), "then the second unnamed caller");
    }

    #[test]
    fn a_dropped_waiter_leaves_the_counts_at_once_and_is_never_granted() {
        let (cell, _rx) = live_lane();
        let slot = ready(enter_write(&cell, ""));
        let gone = waiting(enter_write(&cell, "x"));
        let mut next = waiting(enter_write(&cell, "y"));
        assert_eq!(cell.lock().writes(), 3);
        drop(gone);
        assert_eq!(cell.lock().writes(), 2, "the leaver no longer counts");
        drop(slot);
        assert!(granted(&mut next).is_some());
    }

    #[test]
    fn a_grant_dropped_before_it_is_read_frees_the_slot() {
        // The grant owns the ticket: a waiter that leaves after the slot was
        // handed to it must pass the slot on, never leak it.
        let (cell, _rx) = live_lane();
        let slot = ready(enter_write(&cell, ""));
        let first = waiting(enter_write(&cell, "a"));
        let mut second = waiting(enter_write(&cell, "b"));
        drop(slot); // `first` now holds the ticket in its channel.
        assert!(cell.lock().write_busy);
        drop(first);
        assert!(granted(&mut second).is_some(), "the slot moved on");
    }

    #[test]
    fn a_receiver_gone_at_grant_time_is_skipped() {
        let (cell, _rx) = live_lane();
        let slot = ready(enter_write(&cell, ""));
        let mut gone = waiting(enter_write(&cell, "a"));
        let mut next = waiting(enter_write(&cell, "b"));
        // Close the receiver without leaving the queue (an aborted task
        // whose drop has not run yet).
        gone.rx.as_mut().unwrap().close();
        drop(slot);
        assert!(granted(&mut next).is_some());
        gone.rx = None;
    }

    #[tokio::test(start_paused = true)]
    async fn a_waiter_past_its_max_wait_is_refused_and_leaves_the_queue() {
        let (cell, _rx) = live_lane();
        let _slot = ready(enter_write(&cell, ""));
        let h = waiting(enter_write(&cell, ""));
        let r = h.wait(Duration::from_secs(5)).await;
        assert!(matches!(r, Err(Refusal::MaxWait(_))), "{:?}", r.err());
        assert_eq!(cell.lock().queue.len(), 0);
    }

    #[tokio::test]
    async fn a_waiter_gets_the_slot_and_the_newest_connection() {
        let (cell, _rx) = live_lane();
        let slot = ready(enter_write(&cell, ""));
        let h = waiting(enter_write(&cell, ""));
        let (tx2, _rx2) = mpsc::unbounded_channel();
        cell.lock().add_conn(5, tx2);
        drop(slot);
        let a = h.wait(Duration::from_secs(5)).await.expect("granted");
        assert_eq!(a.conn_id, 5, "a grant targets the newest window");
    }

    #[tokio::test]
    async fn closing_the_lane_answers_every_waiter_disconnected() {
        let (cell, _rx) = live_lane();
        let _slot = ready(enter_write(&cell, ""));
        let h = waiting(enter_write(&cell, "a"));
        cell.lock().close();
        assert_eq!(
            h.wait(Duration::from_secs(5)).await.err(),
            Some(Refusal::Disconnected)
        );
        assert!(matches!(
            enter_write(&cell, ""),
            Enter::Refused(Refusal::Disconnected)
        ));
    }

    #[tokio::test]
    async fn fail_waiters_answers_with_the_reason() {
        let (cell, _rx) = live_lane();
        let _slot = ready(enter_write(&cell, ""));
        let h = waiting(enter_write(&cell, "a"));
        cell.lock().fail_waiters(Refusal::Draining);
        assert_eq!(
            h.wait(Duration::from_secs(5)).await.err(),
            Some(Refusal::Draining)
        );
    }

    #[test]
    fn a_full_queue_is_busy() {
        let (cell, _rx) = live_lane();
        let _slot = ready(enter_write(&cell, ""));
        let handles: Vec<WaitHandle> = (0..MAX_QUEUED_PER_FILE)
            .map(|_| waiting(enter_write(&cell, "")))
            .collect();
        match enter_write(&cell, "other") {
            Enter::Busy(depth) => assert_eq!(depth, MAX_QUEUED_PER_FILE + 1),
            _ => panic!("expected busy"),
        }
        drop(handles);
        assert_eq!(cell.lock().queue.len(), 0);
    }

    #[test]
    fn waiters_keep_their_place_while_no_connection_is_live() {
        let (cell, _rx) = live_lane();
        let slot = ready(enter_write(&cell, ""));
        let mut h = waiting(enter_write(&cell, ""));
        cell.lock().remove_conn(1);
        drop(slot);
        assert!(granted(&mut h).is_none(), "no window: nothing to send to");
        assert!(!cell.lock().write_busy);
        let (tx, _rx2) = mpsc::unbounded_channel();
        let mut lane = cell.lock();
        lane.add_conn(2, tx);
        pump(&cell, &mut lane);
        drop(lane);
        assert_eq!(granted(&mut h).map(|a| a.conn_id), Some(2));
    }

    #[tokio::test]
    async fn a_stall_fails_every_waiter_refuses_new_ones_and_keeps_the_running_slot() {
        let (cell, _rx) = live_lane();
        let running = ready(enter_write(&cell, ""));
        let h1 = waiting(enter_write(&cell, "a"));
        let h2 = waiting(enter_write(&cell, "b"));
        cell.lock().mark_stalled();
        for h in [h1, h2] {
            assert_eq!(
                h.wait(Duration::from_secs(5)).await.err(),
                Some(Refusal::Stalled)
            );
        }
        assert!(matches!(
            enter_write(&cell, ""),
            Enter::Refused(Refusal::Stalled)
        ));
        assert!(cell.lock().write_busy, "the running job keeps its slot");
        drop(running);
        assert!(!cell.lock().write_busy);
        cell.lock().stalled = false;
        assert!(matches!(enter_write(&cell, ""), Enter::Ready(_)));
    }
}
