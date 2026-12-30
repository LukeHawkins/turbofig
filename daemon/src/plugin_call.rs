//! The one send/await/timeout/cancel path shared by all four plugin ops.
//!
//! `run_status`, `run_execute`, `run_get_selection`, and `run_screenshot` in
//! `ops/` all do the same round trip: register a pending request tied to a
//! connection, send a JSON frame, wait for the matching RESULT (or a
//! timeout), and clean up either way. This module is that one path, so the
//! pending-map bookkeeping lives in exactly one place.

use crate::state::AppState;
use serde_json::Value;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};

/// Outcome of a plugin round trip.
pub(crate) enum CallOutcome {
    /// The plugin replied before the timeout.
    Reply(Value),
    /// The plugin's connection closed before it replied. Carries whether the
    /// job may have run: a STARTED frame arrived, or it is a write job that
    /// was sent. A read with no STARTED is safe to retry.
    Disconnected(bool),
    /// No reply arrived within the allotted wait. Carries the same started
    /// flag as `Disconnected`, for the same reason.
    TimedOut(bool),
    /// The connection closed between picking the route and registering the
    /// pending request (or the send itself failed). The job was never sent,
    /// so there is no idempotency question here: it is always safe to retry.
    NotConnected,
}

/// Builds the caller-facing JSON for a timed-out or disconnected call.
/// `started` is the outcome's own flag (see `CallOutcome::TimedOut`/`Disconnected`).
///
/// This is the one place `not_started`/`started_unknown` text and codes are
/// built, shared by `ops::run_execute`, `ops::run_get_selection`, and
/// `ops::run_screenshot`, so a caller on any transport (MCP, `POST /job`, the
/// filesystem bridge) sees the same wording and the same machine-readable
/// `code` for the same situation.
///
/// A write job's `started_unknown` reply carries `request_id`: the caller can
/// ask `status` for the job's late result with it instead of retrying. A read
/// passes `None`: it is always safe to retry, so it has no late result.
pub(crate) fn idempotency_error_json(started: bool, request_id: Option<u64>) -> Value {
    if started {
        let mut v = serde_json::json!({
            "ok": false,
            "code": "started_unknown",
            "error": "started, may have run: check before retry"
        });
        if let Some(id) = request_id {
            v["requestId"] = Value::from(id);
        }
        v
    } else {
        serde_json::json!({
            "ok": false,
            "code": "not_started",
            "error": "did not start, safe to retry"
        })
    }
}

/// Builds the caller-facing JSON for a plugin reply with `ok:false`: its
/// `error` (or `default_error`) and `code` (default `script_error`). A
/// `started_unknown` reply from the plugin also carries `request_id` when one
/// is given, like the daemon's own `started_unknown` (see
/// `idempotency_error_json`).
pub(crate) fn plugin_error_json(
    reply: &Value,
    default_error: &str,
    request_id: Option<u64>,
) -> Value {
    let error = reply
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or(default_error);
    let code = reply
        .get("code")
        .and_then(Value::as_str)
        .unwrap_or("script_error");
    let mut v = serde_json::json!({"ok": false, "error": error, "code": code});
    if let (true, Some(id)) = (code == "started_unknown", request_id) {
        v["requestId"] = Value::from(id);
    }
    v
}

/// Builds the caller-facing JSON for `CallOutcome::NotConnected`: the
/// connection closed before the request was ever sent, so there is no
/// idempotency question, only "nothing reached the plugin".
pub(crate) fn plugin_disconnected_json() -> Value {
    serde_json::json!({
        "ok": false,
        "code": "plugin_disconnected",
        "error": "plugin not connected"
    })
}

/// Builds the caller-facing JSON for a queued write job that was answered
/// without being sent (`lane::Refusal`). Every case is safe to retry: the
/// job never reached the plugin. `reason` tells the caller why.
pub(crate) fn refusal_json(r: crate::lane::Refusal) -> Value {
    use crate::lane::Refusal;
    let (reason, error) = match r {
        Refusal::MaxWait(waited) => (
            "max_wait",
            format!(
                "waited {} s in the queue; did not run; safe to retry",
                waited.as_secs()
            ),
        ),
        Refusal::Stalled => (
            "lane_stalled",
            "Figma main thread blocked; did not run; safe to retry".to_owned(),
        ),
        Refusal::Draining => (
            "draining",
            "daemon is restarting; did not run; safe to retry".to_owned(),
        ),
        Refusal::Disconnected => return plugin_disconnected_json(),
    };
    serde_json::json!({
        "ok": false,
        "code": "not_started",
        "reason": reason,
        "error": error
    })
}

/// Builds the caller-facing JSON for a full queue (`lane::enter_write`).
/// `queue_depth` is how many jobs are already out or queued on the lane that
/// rejected this one; `retry_after_ms` is the daemon's own backoff hint.
pub(crate) fn busy_json(queue_depth: usize, retry_after_ms: u64) -> Value {
    serde_json::json!({
        "ok": false,
        "code": "busy",
        "error": "too many jobs in flight",
        "queueDepth": queue_depth,
        "retryAfterMs": retry_after_ms
    })
}

/// Removes a pending entry from `state` when dropped, unless it was already
/// resolved or cancelled. This cleans up the pending map promptly when the
/// calling future itself is dropped (e.g. an MCP client disconnects
/// mid-call), instead of waiting out the full request timeout.
struct PendingGuard {
    state: Arc<AppState>,
    conn_id: u64,
    id: u64,
    active: bool,
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        if self.active {
            self.state.cancel_pending(self.conn_id, self.id);
        }
    }
}

/// The outcome when `mark_sent` found the entry gone. A reply already in `rx`
/// is the plugin's answer to a job that ran. With none, the connection closed
/// after the frame was sent, so the plugin may have the job: the caller gets
/// `Disconnected(true)` (`started_unknown`). While the file's lane is still
/// open (the reconnect grace), the write hold is set as for a UI reconnect.
fn outcome_when_mark_sent_failed(
    state: &AppState,
    lane: Option<&Arc<crate::lane::LaneCell>>,
    id: u64,
    max: Duration,
    rx: &mut oneshot::Receiver<Value>,
) -> CallOutcome {
    match rx.try_recv() {
        Ok(reply) => CallOutcome::Reply(reply),
        Err(_) => {
            if let Some(cell) = lane {
                state.hold_sent_after_close(cell, id, max);
            }
            CallOutcome::Disconnected(true)
        }
    }
}

/// Register a pending request for `conn_id`, send `request` (with
/// `"requestId"` inserted) over `tx`, then wait up to `wait` for the
/// plugin's reply.
///
/// Returns the allocated request id (callers that need it, e.g. to report a
/// timeout, read it off the id field) alongside the outcome.
pub(crate) async fn call_plugin(
    state: &Arc<AppState>,
    conn_id: u64,
    tx: &mpsc::UnboundedSender<String>,
    request: Value,
    wait: Duration,
) -> (u64, CallOutcome) {
    call_plugin_with(state, conn_id, tx, request, wait, |_| {}).await
}

/// `call_plugin` with a hook that runs between the send and `mark_sent`, with
/// the request id. Tests use it to put a reply or a disconnect into that gap,
/// which no real caller can hit on demand. `call_plugin` passes a no-op.
async fn call_plugin_with(
    state: &Arc<AppState>,
    conn_id: u64,
    tx: &mpsc::UnboundedSender<String>,
    mut request: Value,
    wait: Duration,
    after_send: impl FnOnce(u64),
) -> (u64, CallOutcome) {
    // A write job (`EXECUTE`) may hold the file's write slot after a
    // `started_unknown`, for as long as its run budget allows.
    let hold_max = (request.get("type").and_then(Value::as_str) == Some("EXECUTE")).then(|| {
        request
            .get("timeoutMs")
            .and_then(Value::as_u64)
            .map_or(Duration::ZERO, Duration::from_millis)
    });
    let Some((id, mut rx, started)) = state.register_pending_kind(conn_id, hold_max) else {
        return (0, CallOutcome::NotConnected);
    };
    if let Some(obj) = request.as_object_mut() {
        obj.insert("requestId".to_owned(), Value::from(id));
    }

    let mut guard = PendingGuard {
        state: state.clone(),
        conn_id,
        id,
        active: true,
    };

    // The lane is read before the send: the connection may be gone by the
    // time `mark_sent` fails, and the hold belongs to the file's lane.
    let lane = hold_max.and_then(|_| state.lane_of(conn_id));
    if tx.send(request.to_string()).is_err() {
        // guard drops here and cancels the just-registered pending entry.
        return (id, CallOutcome::NotConnected);
    }
    // A write job that was sent counts as started from now on, whether or not
    // a STARTED frame ever arrives (DECISIONS #61). A plugin that blocks its
    // main thread cannot post STARTED before the job ends, yet the job runs.
    // Only the plugin's own `not_started` reply proves a job did not run.
    // The mark is set under the lane lock. If it fails, either the connection
    // closed between the send and now (no hold, no late-result entry), or the
    // plugin already replied and `resolve` took the entry. A waiting reply
    // wins: the job ran, so the caller must see its outcome. With no reply,
    // the frame was sent, so the job may run: `started_unknown`.
    after_send(id);
    if let Some(max) = hold_max {
        if !state.mark_sent(id, conn_id) {
            guard.active = false;
            return (
                id,
                outcome_when_mark_sent_failed(state, lane.as_ref(), id, max, &mut rx),
            );
        }
    }

    let outcome = match tokio::time::timeout(wait, rx).await {
        Ok(Ok(reply)) => {
            guard.active = false; // resolve() already removed the entry
            CallOutcome::Reply(reply)
        }
        Ok(Err(_)) => {
            guard.active = false; // the sender side dropped; nothing left to cancel
            CallOutcome::Disconnected(started.load(Ordering::SeqCst))
        }
        Err(_elapsed) => CallOutcome::TimedOut(started.load(Ordering::SeqCst)), // guard cancels on drop below
    };
    (id, outcome)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Poll `condition` until it returns true, or panic with `msg` once
    /// `deadline_ms` elapses. Replaces a fixed "give it a moment" sleep with
    /// a wait on the actual state change, so a slow CI runner gets more time
    /// but a fast one does not wait longer than it needs to.
    async fn wait_until<F: FnMut() -> bool>(mut condition: F, deadline_ms: u64, msg: &str) {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(deadline_ms);
        loop {
            if condition() {
                return;
            }
            if tokio::time::Instant::now() >= deadline {
                panic!("Timed out waiting for: {msg}");
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// A keyed connection and its lane. The hook of `call_plugin_with` puts
    /// an event into the gap between the send and `mark_sent`.
    fn keyed_conn() -> (
        Arc<AppState>,
        u64,
        mpsc::UnboundedSender<String>,
        mpsc::UnboundedReceiver<String>,
        Arc<crate::lane::LaneCell>,
    ) {
        let state = Arc::new(AppState::with_timeout(Duration::from_millis(200)));
        let (tx, out) = mpsc::unbounded_channel::<String>();
        let conn = state.add_connection(tx.clone());
        state.set_connection_info(conn, "fk".to_owned(), "File".to_owned());
        let cell = state.lane_of(conn).expect("lane");
        (state, conn, tx, out, cell)
    }

    fn write_job() -> Value {
        json!({"type": "EXECUTE", "timeoutMs": 30000})
    }

    #[tokio::test]
    async fn call_plugin_returns_a_reply_that_arrives_before_mark_sent() {
        let (state, conn, tx, _out, _cell) = keyed_conn();
        let s2 = state.clone();
        let (_id, outcome) = call_plugin_with(
            &state,
            conn,
            &tx,
            write_job(),
            Duration::from_millis(200),
            move |id| s2.resolve(id, conn, json!({"ok": true, "result": 7})),
        )
        .await;
        match outcome {
            CallOutcome::Reply(v) => assert_eq!(v["result"], json!(7)),
            _ => panic!("the waiting reply must reach the caller"),
        }
    }

    #[tokio::test]
    async fn call_plugin_gives_started_unknown_and_a_hold_when_the_open_lane_loses_its_connection()
    {
        // A queued waiter keeps the lane open for the reconnect grace.
        let (state, conn, tx, _out, cell) = keyed_conn();
        let _waiter = {
            cell.lock().write_busy = true;
            crate::lane::enter_write(&cell, "other")
        };
        let s2 = state.clone();
        let (id, outcome) = call_plugin_with(
            &state,
            conn,
            &tx,
            write_job(),
            Duration::from_millis(200),
            move |_| s2.remove_connection(conn),
        )
        .await;
        assert!(matches!(outcome, CallOutcome::Disconnected(true)));
        assert!(!cell.lock().closed);
        assert_eq!(cell.lock().hold, Some(crate::lane::Hold { id }));
        assert_eq!(state.late.lookup(id), crate::late::Lookup::Running);
    }

    #[tokio::test]
    async fn call_plugin_gives_started_unknown_and_no_hold_when_the_lane_closes() {
        let (state, conn, tx, _out, cell) = keyed_conn();
        let s2 = state.clone();
        let (id, outcome) = call_plugin_with(
            &state,
            conn,
            &tx,
            write_job(),
            Duration::from_millis(200),
            move |_| s2.remove_connection(conn),
        )
        .await;
        assert!(matches!(outcome, CallOutcome::Disconnected(true)));
        assert!(cell.lock().closed);
        assert_eq!(cell.lock().hold, None);
        assert_eq!(state.late.lookup(id), crate::late::Lookup::Unknown);
    }

    #[tokio::test]
    async fn call_plugin_keeps_not_connected_for_a_write_that_was_never_sent() {
        let (state, conn, tx, out, cell) = keyed_conn();
        drop(out); // the send fails
        let (_id, outcome) =
            call_plugin(&state, conn, &tx, write_job(), Duration::from_millis(200)).await;
        assert!(matches!(outcome, CallOutcome::NotConnected));
        assert_eq!(cell.lock().hold, None);
    }

    #[tokio::test]
    async fn call_plugin_reports_not_connected_for_a_closed_connection() {
        let state = Arc::new(AppState::with_timeout(Duration::from_millis(100)));
        let (tx, _rx) = mpsc::unbounded_channel::<String>();
        let (_id, outcome) = call_plugin(
            &state,
            999,
            &tx,
            json!({"type": "STATUS"}),
            state.request_timeout,
        )
        .await;
        assert!(matches!(outcome, CallOutcome::NotConnected));
    }

    #[tokio::test]
    async fn call_plugin_times_out_when_the_plugin_never_replies() {
        let state = Arc::new(AppState::with_timeout(Duration::from_millis(50)));
        let (tx, _rx) = mpsc::unbounded_channel::<String>();
        let conn_id = state.add_connection(tx.clone());
        let (_id, outcome) = call_plugin(
            &state,
            conn_id,
            &tx,
            json!({"type": "STATUS"}),
            Duration::from_millis(50),
        )
        .await;
        assert!(matches!(outcome, CallOutcome::TimedOut(false)));
    }

    #[tokio::test]
    async fn call_plugin_times_out_with_started_true_once_a_started_frame_arrived() {
        // A STARTED frame arriving before the daemon-side wait elapses must
        // flip the timeout outcome's started flag, so the caller can tell
        // "may have run" from "never ran" even though neither ever gets a
        // RESULT.
        let state = Arc::new(AppState::with_timeout(Duration::from_millis(200)));
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let conn_id = state.add_connection(tx.clone());

        let state2 = state.clone();
        tokio::spawn(async move {
            if let Some(msg) = rx.recv().await {
                let req: Value = serde_json::from_str(&msg).expect("parse frame");
                let id = req["requestId"].as_u64().expect("requestId");
                state2.mark_started(id, conn_id);
                // Never sends a RESULT: the call must time out.
            }
        });

        let (_id, outcome) = call_plugin(
            &state,
            conn_id,
            &tx,
            json!({"type": "EXECUTE"}),
            Duration::from_millis(100),
        )
        .await;
        assert!(matches!(outcome, CallOutcome::TimedOut(true)));
    }

    #[tokio::test]
    async fn dropping_the_calling_future_cancels_its_pending_entry() {
        // A caller that drops its own future mid-call (e.g. an MCP client
        // disconnect) must not leak a pending entry until the full timeout
        // elapses: PendingGuard must clean it up immediately on drop.
        let state = Arc::new(AppState::with_timeout(Duration::from_secs(30)));
        let (tx, _rx) = mpsc::unbounded_channel::<String>();
        let conn_id = state.add_connection(tx.clone());

        let state_for_task = state.clone();
        let handle = tokio::spawn(async move {
            // Never replied to, and the timeout is long: this only returns
            // if the task is aborted first.
            call_plugin(
                &state_for_task,
                conn_id,
                &tx,
                json!({"type": "STATUS"}),
                Duration::from_secs(30),
            )
            .await
        });

        // Wait for the task to register its pending entry, then abort it
        // before it ever gets a reply or times out.
        wait_until(
            || state.pending_len() == 1,
            5000,
            "the call to register a pending entry",
        )
        .await;
        handle.abort();
        let _ = handle.await;

        // Aborting drops the task's future, which must drop the PendingGuard.
        wait_until(
            || state.pending_len() == 0,
            5000,
            "the pending entry to be cancelled promptly, not left until the 30s timeout",
        )
        .await;
    }

    #[tokio::test]
    async fn call_plugin_returns_the_reply() {
        let state = Arc::new(AppState::with_timeout(Duration::from_millis(200)));
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let conn_id = state.add_connection(tx.clone());

        let state2 = state.clone();
        tokio::spawn(async move {
            if let Some(msg) = rx.recv().await {
                let req: Value = serde_json::from_str(&msg).expect("parse frame");
                let id = req["requestId"].as_u64().expect("requestId");
                state2.resolve(id, conn_id, json!({"ok": true}));
            }
        });

        let (_id, outcome) = call_plugin(
            &state,
            conn_id,
            &tx,
            json!({"type": "STATUS"}),
            Duration::from_millis(200),
        )
        .await;
        match outcome {
            CallOutcome::Reply(v) => assert_eq!(v["ok"], json!(true)),
            _ => panic!("expected a reply"),
        }
    }

    #[test]
    fn idempotency_error_json_not_started_carries_the_not_started_code() {
        let v = idempotency_error_json(false, Some(5));
        assert_eq!(v["ok"], json!(false));
        assert_eq!(v["code"], json!("not_started"));
        assert_eq!(v["error"], json!("did not start, safe to retry"));
        assert!(v.get("requestId").is_none(), "no id on a not_started reply");
    }

    #[test]
    fn a_read_started_unknown_has_no_request_id() {
        let v = idempotency_error_json(true, None);
        assert_eq!(v["code"], json!("started_unknown"));
        assert!(v.get("requestId").is_none());
        let p = plugin_error_json(
            &json!({"ok": false, "error": "slow", "code": "started_unknown"}),
            "x",
            None,
        );
        assert!(p.get("requestId").is_none());
    }

    #[test]
    fn idempotency_error_json_started_carries_the_started_unknown_code() {
        let v = idempotency_error_json(true, Some(42));
        assert_eq!(v["code"], json!("started_unknown"));
        assert_eq!(v["requestId"], json!(42));
        assert_eq!(
            v["error"],
            json!("started, may have run: check before retry")
        );
    }

    #[test]
    fn a_plugin_error_carries_the_request_id_only_for_started_unknown() {
        let plain = plugin_error_json(&json!({"ok": false, "error": "boom"}), "x", Some(9));
        assert_eq!(
            plain,
            json!({"ok": false, "error": "boom", "code": "script_error"})
        );
        let unknown = plugin_error_json(
            &json!({"ok": false, "error": "late", "code": "started_unknown"}),
            "x",
            Some(9),
        );
        assert_eq!(unknown["requestId"], json!(9));
        let default = plugin_error_json(&json!({"ok": false}), "eval failed", Some(9));
        assert_eq!(default["error"], json!("eval failed"));
    }

    #[test]
    fn plugin_disconnected_json_carries_its_code() {
        let v = plugin_disconnected_json();
        assert_eq!(v["ok"], json!(false));
        assert_eq!(v["code"], json!("plugin_disconnected"));
    }

    #[test]
    fn refusal_json_says_not_started_with_a_reason() {
        use crate::lane::Refusal;
        let v = refusal_json(Refusal::MaxWait(Duration::from_millis(60_400)));
        assert_eq!(v["code"], json!("not_started"));
        assert_eq!(v["reason"], json!("max_wait"));
        assert_eq!(
            v["error"],
            json!("waited 60 s in the queue; did not run; safe to retry")
        );
        assert_eq!(
            refusal_json(Refusal::Stalled)["reason"],
            json!("lane_stalled")
        );
        assert_eq!(refusal_json(Refusal::Draining)["reason"], json!("draining"));
        assert_eq!(
            refusal_json(Refusal::Disconnected),
            plugin_disconnected_json()
        );
    }

    #[test]
    fn busy_json_carries_queue_depth_and_retry_after() {
        let v = busy_json(3, 750);
        assert_eq!(v["ok"], json!(false));
        assert_eq!(v["code"], json!("busy"));
        assert_eq!(v["error"], json!("too many jobs in flight"));
        assert_eq!(v["queueDepth"], json!(3));
        assert_eq!(v["retryAfterMs"], json!(750));
    }
}
