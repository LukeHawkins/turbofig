//! `turbofig_execute`: run JavaScript in the Figma plugin context.

use crate::ops::budget::{read_budget_warning, with_warning};
use crate::ops::span::JobSpan;
use crate::ops::{budget_ms, take_slot, CallCtx};
use crate::plugin_call::{
    call_plugin, idempotency_error_json, plugin_disconnected_json, plugin_error_json, CallOutcome,
};
use crate::routing::{resolve_route_graced, route_error_to_json};
use crate::state::AppState;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;

/// How much longer than the daemon's own request timeout to wait for an
/// EXECUTE reply. The plugin receives the daemon's timeout as `timeoutMs`
/// and is expected to give up and reply `ok:false` at that point itself; the
/// daemon waits a little past that so the plugin's own "I gave up" reply
/// (which is more informative than a bare daemon-side timeout) usually wins
/// the race.
const EXECUTE_GRACE: Duration = Duration::from_millis(1_000);

/// How long the plugin has to answer the `STATUS` probe a write job gets
/// once it runs past its run budget. Shorter than `EXECUTE_GRACE`, so the
/// verdict lands before the daemon gives up on the job itself.
pub(crate) const STALL_PROBE_WINDOW: Duration = Duration::from_millis(500);

/// Sends `request` and waits `budget + EXECUTE_GRACE` for the reply. When
/// the job is still out at `budget` (its expected time), the daemon sends a
/// `STATUS` probe: the plugin answers it outside its job queue, so only a
/// blocked main thread misses it. No answer within `STALL_PROBE_WINDOW`
/// marks the lane stalled, which answers every waiter `lane_stalled` at
/// once. The running job itself is never failed by the stall: it keeps
/// waiting for its own reply or timeout. Old plugins answer `STATUS` too.
async fn call_with_stall_probe(
    state: &Arc<AppState>,
    cell: &crate::lane::LaneCell,
    conn_id: u64,
    tx: &tokio::sync::mpsc::UnboundedSender<String>,
    request: Value,
    budget: Duration,
) -> (u64, CallOutcome) {
    let call = call_plugin(state, conn_id, tx, request, budget + EXECUTE_GRACE);
    tokio::pin!(call);
    tokio::select! {
        biased;
        r = &mut call => return r,
        () = tokio::time::sleep(budget) => {}
    }
    let probe = call_plugin(
        state,
        conn_id,
        tx,
        json!({"type": "STATUS"}),
        STALL_PROBE_WINDOW,
    );
    tokio::pin!(probe);
    tokio::select! {
        biased;
        r = &mut call => return r,
        (_, outcome) = &mut probe => {
            if matches!(outcome, CallOutcome::TimedOut(_)) {
                if let Some(r) = stall_unless_answered(cell, &mut call) {
                    return r;
                }
            }
        }
    }
    call.await
}

/// Marks the lane stalled, then checks once whether the job's own reply
/// arrived before the mark. A reply clears the stall under the lane lock
/// (`AppState::resolve`) and hands the value over in the same step, so a reply
/// that came first is ready now. It proves the main thread runs: the stall
/// ends at once, or no later frame would clear it and every job would get
/// `lane_stalled`. Returns that reply.
fn stall_unless_answered<F>(cell: &crate::lane::LaneCell, call: &mut F) -> Option<F::Output>
where
    F: std::future::Future<Output = (u64, CallOutcome)> + Unpin,
{
    cell.lock().mark_stalled();
    let answered = futures_util::FutureExt::now_or_never(call)?;
    if matches!(answered.1, CallOutcome::Reply(_)) {
        cell.lock().stalled = false;
    }
    Some(answered)
}

/// Shapes a plugin reply to an `execute` job (a `RESULT`, or the `LATE_RESULT`
/// of a job that ended after its deadline) into the caller-facing reply.
/// Returns it with the serialized length of the result.
///
/// A success has `ok` and, unless the result is null, `result`, plus the
/// size warning when the result is large. A failure has `ok`, `error` and
/// `code`.
pub(crate) fn execute_reply(reply: &Value) -> (Value, usize) {
    if reply.get("ok").and_then(|v| v.as_bool()).unwrap_or(false) {
        let result = reply.get("result").cloned().unwrap_or(Value::Null);
        let len = serde_json::to_string(&result).map(|s| s.len()).unwrap_or(0);
        let resp = if result.is_null() {
            json!({"ok": true})
        } else {
            json!({"ok": true, "result": result})
        };
        (with_warning(resp, read_budget_warning(len)), len)
    } else {
        (plugin_error_json(reply, "eval failed", None), 0)
    }
}

/// Send `code` to the target plugin and return the result as a JSON value.
///
/// `ctx.timeout` sets this call's run budget (clamped to 1 s to 10 min); the
/// daemon default applies when it is `None`.
///
/// The daemon sends one EXECUTE at a time per file (DECISIONS #56). On a
/// free file the job goes out at once, with no wait and no channel. Else it
/// waits in the file's fair queue (`lane.rs`, keyed by `ctx.client`) for at
/// most `ctx.max_wait(budget)`. The run budget starts when the job is sent, so a
/// job that waited keeps its full budget.
///
/// No plugin connected -> `{"ok":false,"code":"plugin_disconnected","error":"no plugin connected"}`.
/// Plugin replies -> pass the RESULT through, plus the plugin's own `code`
///   when it is `ok:false` (default `"script_error"` if the plugin sent none).
/// Timeout or mid-call disconnect -> `code":"not_started"` when no STARTED
///   frame ever arrived for this job, `"started_unknown"` when one did (see
///   `plugin_call::idempotency_error_json`). A `started_unknown` reply carries
///   the `requestId`. The job may still run, so the file's write slot is held
///   until its late result, or a time limit (DECISIONS #58, `late.rs`).
/// Queue answered without sending -> `code":"not_started"` with a `reason`
///   (`max_wait`, `lane_stalled`, `draining`), or `plugin_disconnected`
///   when the file closed (see `plugin_call::refusal_json`).
/// File queue full (a memory bound) -> `code":"busy"` with a `queueDepth`
///   and a `retryAfterMs` hint, without ever reaching the plugin.
///
/// Reused by both `turbofig_execute` (MCP) and the filesystem bridge.
pub async fn run_execute(
    state: &Arc<AppState>,
    ctx: &CallCtx<'_>,
    file_key: Option<&str>,
    code: &str,
) -> Value {
    let entered = std::time::Instant::now();
    let session_id = ctx.session_id;
    let (conn_id, _, fk, _) = match resolve_route_graced(state, session_id, file_key).await {
        Ok(r) => r,
        Err(e) => return route_error_to_json(e),
    };

    let Some(cell) = state.lane_of(conn_id) else {
        return plugin_disconnected_json();
    };
    let mut span = JobSpan::start(
        state,
        "execute",
        &fk,
        ctx.client,
        entered,
        code.len() as u64,
    );
    let budget = ctx.run_budget(state.request_timeout);
    let admitted = match take_slot(&cell, ctx, budget).await {
        Ok(a) => a,
        Err(reply) => {
            span.finish(&reply);
            return reply;
        }
    };
    // Held until the reply: dropping it frees the slot for the next waiter.
    let _slot = admitted.ticket;
    let (conn_id, tx) = (admitted.conn_id, admitted.tx);

    let request = json!({
        "type": "EXECUTE",
        "code": code,
        "sessionId": session_id.unwrap_or(""),
        "timeoutMs": budget_ms(budget)
    });
    span.sent();
    let (id, outcome) = call_with_stall_probe(state, &cell, conn_id, &tx, request, budget).await;
    span.set_id(id);

    let reply = match outcome {
        CallOutcome::Reply(reply) => {
            let (resp, len) = execute_reply(&reply);
            if resp["ok"] == json!(true) {
                span.set_out(len);
                resp
            } else {
                plugin_error_json(&reply, "eval failed", Some(id))
            }
        }
        CallOutcome::Disconnected(started) => idempotency_error_json(started, Some(id)),
        CallOutcome::NotConnected => plugin_disconnected_json(),
        CallOutcome::TimedOut(started) => idempotency_error_json(started, Some(id)),
    };
    // A `started_unknown` job may still run: the daemon holds the file's write
    // slot and keeps its late result (see `late.rs`). The log says so.
    if reply.get("code") == Some(&json!("started_unknown")) {
        span.set_hold();
    }
    span.finish(&reply);
    reply
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::sync::mpsc;

    async fn run_with_reply(reply: Value) -> Value {
        let state = Arc::new(AppState::with_timeout(Duration::from_millis(500)));
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let conn = state.add_connection(tx);
        state.set_connection_info(conn, "fk1".to_owned(), "File 1".to_owned());
        let state2 = state.clone();
        tokio::spawn(async move {
            if let Some(msg) = rx.recv().await {
                let req: Value = serde_json::from_str(&msg).expect("frame");
                let id = req["requestId"].as_u64().expect("requestId");
                state2.resolve(id, conn, reply);
            }
        });
        run_execute(&state, &CallCtx::default(), None, "return null").await
    }

    #[tokio::test]
    async fn null_result_replies_ok_without_a_result_key() {
        let v = run_with_reply(json!({"ok": true, "result": null})).await;
        assert_eq!(v, json!({"ok": true}));
    }

    #[tokio::test]
    async fn missing_result_replies_ok_without_a_result_key() {
        let v = run_with_reply(json!({"ok": true})).await;
        assert_eq!(v, json!({"ok": true}));
    }

    #[tokio::test]
    async fn non_null_result_keeps_the_result_key() {
        let v = run_with_reply(json!({"ok": true, "result": 0})).await;
        assert_eq!(v, json!({"ok": true, "result": 0}));
    }

    /// Run one execute with `ctx` against a plugin that records the EXECUTE
    /// frame and replies ok. Returns that frame.
    async fn frame_for(ctx: CallCtx<'static>) -> Value {
        let state = Arc::new(AppState::with_timeout(Duration::from_millis(500)));
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let conn = state.add_connection(tx);
        state.set_connection_info(conn, "fk1".to_owned(), "File 1".to_owned());
        let state2 = state.clone();
        let plugin = tokio::spawn(async move {
            let msg = rx.recv().await.expect("frame");
            let req: Value = serde_json::from_str(&msg).expect("frame json");
            let id = req["requestId"].as_u64().expect("requestId");
            state2.resolve(id, conn, json!({"ok": true}));
            req
        });
        let reply = run_execute(&state, &ctx, None, "return 1").await;
        assert_eq!(reply, json!({"ok": true}));
        plugin.await.expect("plugin task")
    }

    #[tokio::test]
    async fn per_call_timeout_reaches_the_plugin_as_timeout_ms() {
        let ctx = CallCtx {
            timeout: Some(Duration::from_millis(7_000)),
            ..Default::default()
        };
        assert_eq!(frame_for(ctx).await["timeoutMs"], json!(7_000));
    }

    #[tokio::test]
    async fn no_per_call_timeout_keeps_the_daemon_default() {
        assert_eq!(frame_for(CallCtx::default()).await["timeoutMs"], json!(500));
    }

    #[tokio::test]
    async fn per_call_timeout_is_clamped() {
        for (asked, sent) in [(10, 1_000), (999, 1_000), (3_600_000, 600_000)] {
            let ctx = CallCtx {
                timeout: Some(Duration::from_millis(asked)),
                ..Default::default()
            };
            assert_eq!(frame_for(ctx).await["timeoutMs"], json!(sent), "{asked}");
        }
    }

    #[tokio::test]
    async fn a_short_per_call_timeout_ends_the_wait_early() {
        // The plugin never answers: the 1 s budget plus 1 s grace ends the
        // call well before the 30 s daemon default.
        let state = Arc::new(AppState::with_timeout(Duration::from_secs(30)));
        let (tx, _rx) = mpsc::unbounded_channel::<String>();
        let conn = state.add_connection(tx);
        state.set_connection_info(conn, "fk1".to_owned(), "File 1".to_owned());
        let ctx = CallCtx {
            timeout: Some(Duration::from_millis(1)),
            ..Default::default()
        };
        let started = std::time::Instant::now();
        let v = run_execute(&state, &ctx, None, "return 1").await;
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(v["ok"], json!(false));
    }

    fn logged_state() -> (Arc<AppState>, mpsc::Receiver<crate::job_log::JobRecord>) {
        let (log_tx, log_rx) = crate::job_log::channel(16);
        let state =
            Arc::new(AppState::with_timeout(Duration::from_millis(300)).with_job_log(log_tx));
        (state, log_rx)
    }

    #[tokio::test]
    async fn a_finished_job_emits_a_record_with_code_and_bytes() {
        let (state, mut log_rx) = logged_state();
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let conn = state.add_connection(tx);
        state.set_connection_info(conn, "fk1".to_owned(), "Secret File Name".to_owned());
        let state2 = state.clone();
        tokio::spawn(async move {
            let msg = rx.recv().await.expect("frame");
            let req: Value = serde_json::from_str(&msg).expect("frame json");
            let id = req["requestId"].as_u64().expect("requestId");
            state2.resolve(id, conn, json!({"ok": true, "result": "abcdef"}));
        });
        let ctx = CallCtx {
            client: Some("job:7f3a"),
            ..Default::default()
        };
        let code = "return 'top secret code';";
        let v = run_execute(&state, &ctx, None, code).await;
        assert_eq!(v["ok"], json!(true));

        let rec = log_rx.try_recv().expect("one record");
        assert!(log_rx.try_recv().is_err(), "exactly one record");
        assert_eq!(rec.op, "execute");
        assert_eq!(rec.file, "fk1");
        assert_eq!(rec.client.as_deref(), Some("job:7f3a"));
        assert_eq!(rec.code, "ok");
        assert_eq!(rec.in_bytes, code.len() as u64);
        assert_eq!(rec.out_bytes, "\"abcdef\"".len() as u64);
        assert_ne!(rec.id, 0);
        // The line carries neither the code text nor the file name.
        let line = rec.to_line();
        assert!(!line.contains("secret"), "{line}");
        assert!(!line.contains("Secret File Name"), "{line}");

        // A failed job logs the reply's code.
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let conn = state.add_connection(tx);
        state.set_connection_info(conn, "fk2".to_owned(), "F2".to_owned());
        let state3 = state.clone();
        tokio::spawn(async move {
            let msg = rx.recv().await.expect("frame");
            let req: Value = serde_json::from_str(&msg).expect("frame json");
            let id = req["requestId"].as_u64().expect("requestId");
            state3.resolve(
                id,
                conn,
                json!({"ok": false, "error": "boom", "code": "script_error"}),
            );
        });
        let _ = run_execute(&state, &CallCtx::default(), Some("fk2"), "x").await;
        let rec = log_rx.try_recv().expect("second record");
        assert_eq!(rec.code, "script_error");
        assert_eq!(rec.client, None);
    }

    #[tokio::test]
    async fn a_dropped_call_logs_cancelled() {
        let (state, mut log_rx) = logged_state();
        let (tx, _rx) = mpsc::unbounded_channel::<String>();
        let conn = state.add_connection(tx);
        state.set_connection_info(conn, "fk1".to_owned(), "File 1".to_owned());
        // The plugin never answers; drop the call after 50 ms.
        let _ = tokio::time::timeout(
            Duration::from_millis(50),
            run_execute(&state, &CallCtx::default(), Some("fk1"), "return 1"),
        )
        .await;
        let rec = log_rx.try_recv().expect("a cancelled record");
        assert_eq!(rec.code, "cancelled");
        assert_eq!(rec.file, "fk1");
    }

    #[tokio::test]
    async fn a_timed_out_job_logs_its_reply_code() {
        let (state, mut log_rx) = logged_state();
        let (tx, _rx) = mpsc::unbounded_channel::<String>();
        let conn = state.add_connection(tx);
        state.set_connection_info(conn, "fk1".to_owned(), "File 1".to_owned());
        let v = run_execute(&state, &CallCtx::default(), Some("fk1"), "return 1").await;
        let rec = log_rx.try_recv().expect("a record");
        assert_eq!(rec.code, v["code"].as_str().unwrap());
        assert!(rec.run_ms >= 100, "run_ms {}", rec.run_ms);
    }

    #[tokio::test]
    async fn a_reply_that_beat_the_stall_mark_ends_the_stall() {
        let state = Arc::new(AppState::with_timeout(Duration::from_secs(5)));
        let (conn, _rx) = plugin_on(&state, "fk1");
        let cell = state.lane_of(conn).expect("lane");
        // The job's reply is already in when the probe's timeout is handled.
        let mut answered = std::pin::pin!(std::future::ready((
            7u64,
            CallOutcome::Reply(json!({"ok": true}))
        )));
        let got = stall_unless_answered(&cell, &mut answered);
        assert!(matches!(got, Some((7, CallOutcome::Reply(_)))));
        assert!(!cell.lock().stalled, "the reply proves the thread runs");
        assert!(matches!(
            crate::lane::enter_write(&cell, ""),
            crate::lane::Enter::Ready(_)
        ));
        // No reply yet: the stall stands until a frame clears it.
        let mut pending = std::pin::pin!(std::future::pending::<(u64, CallOutcome)>());
        assert!(stall_unless_answered(&cell, &mut pending).is_none());
        assert!(cell.lock().stalled);
    }

    #[tokio::test]
    async fn a_state_without_a_job_log_still_runs_jobs() {
        let v = run_with_reply(json!({"ok": true})).await;
        assert_eq!(v, json!({"ok": true}));
    }

    /// A named connection whose frames go to the returned receiver.
    fn plugin_on(state: &Arc<AppState>, fk: &str) -> (u64, mpsc::UnboundedReceiver<String>) {
        let (tx, rx) = mpsc::unbounded_channel::<String>();
        let conn = state.add_connection(tx);
        state.set_connection_info(conn, fk.to_owned(), fk.to_owned());
        (conn, rx)
    }

    fn request_id(frame: &str) -> u64 {
        let v: Value = serde_json::from_str(frame).expect("frame json");
        v["requestId"].as_u64().expect("requestId")
    }

    async fn wait_for_queued(state: &Arc<AppState>, conn: u64, n: usize) {
        for _ in 0..2_000 {
            if state.queue_stats(conn).queued == n {
                return;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        panic!("queue never reached {n}");
    }

    #[tokio::test]
    async fn write_jobs_go_out_one_at_a_time_and_each_gets_its_full_budget() {
        // A 300 ms budget and jobs of 200 ms: sent all at once, the third
        // would start 400 ms after it arrived. One at a time, each job's
        // budget starts when it is sent, so all three finish ok.
        let state = Arc::new(AppState::with_timeout(Duration::from_millis(300)));
        let (conn, mut rx) = plugin_on(&state, "fk1");
        let state2 = state.clone();
        let plugin = tokio::spawn(async move {
            let mut seen = 0;
            while let Some(frame) = rx.recv().await {
                // No second frame may arrive before this job is answered.
                assert!(rx.is_empty(), "a second write was sent while one ran");
                tokio::time::sleep(Duration::from_millis(200)).await;
                assert!(rx.is_empty(), "a second write was sent while one ran");
                state2.resolve(request_id(&frame), conn, json!({"ok": true}));
                seen += 1;
                if seen == 3 {
                    return;
                }
            }
        });
        let calls: Vec<_> = (0..3)
            .map(|i| {
                let state = state.clone();
                tokio::spawn(async move {
                    let client = format!("c{i}");
                    let ctx = CallCtx {
                        client: Some(&client),
                        ..Default::default()
                    };
                    run_execute(&state, &ctx, None, "return 1").await
                })
            })
            .collect();
        for c in calls {
            assert_eq!(c.await.unwrap(), json!({"ok": true}));
        }
        plugin.await.unwrap();
        assert_eq!(state.queue_stats(conn).queued, 0);
    }

    #[tokio::test]
    async fn a_reconnect_takes_over_the_queued_jobs() {
        // Must-change 2: the UI reconnects (a new connection, same fileKey).
        // The job that waited is sent to the new connection, not failed.
        let state = Arc::new(AppState::with_timeout(Duration::from_secs(5)));
        let (conn1, mut rx1) = plugin_on(&state, "fk1");
        let running = {
            let state = state.clone();
            tokio::spawn(async move { run_execute(&state, &CallCtx::default(), None, "1").await })
        };
        rx1.recv().await.expect("first job sent");
        let queued = {
            let state = state.clone();
            tokio::spawn(
                async move { run_execute(&state, &CallCtx::default(), Some("fk1"), "2").await },
            )
        };
        wait_for_queued(&state, conn1, 1).await;
        state.remove_connection(conn1);
        // The running job's caller learns of the close. It was sent, and the
        // lane stays open for the reconnect: the plugin may hold the job, so
        // the reply is `started_unknown`, never "safe to retry".
        let lost = running.await.unwrap();
        assert_eq!(lost["code"], json!("started_unknown"));
        let lost_id = lost["requestId"].as_u64().expect("requestId");
        let (conn2, mut rx2) = plugin_on(&state, "fk1");
        // The write slot is held until the lost job's late result.
        state.late_result(lost_id, conn2, &json!({"ok": true, "result": 1}));
        let frame = rx2
            .recv()
            .await
            .expect("the queued job goes to the new window");
        assert!(frame.contains("\"code\":\"2\""), "{frame}");
        state.resolve(request_id(&frame), conn2, json!({"ok": true, "result": 2}));
        assert_eq!(queued.await.unwrap(), json!({"ok": true, "result": 2}));
    }

    #[tokio::test(start_paused = true)]
    async fn a_sent_write_with_no_started_frame_is_started_unknown_and_holds_the_lane() {
        // A plugin that blocks its main thread inside the job cannot post
        // `STARTED` before the job ends, yet the job runs. A job that was sent
        // and has no `STARTED` and no `RESULT` by its deadline is
        // `started_unknown`, never "safe to retry" (DECISIONS #61).
        let state = Arc::new(AppState::with_timeout(Duration::from_millis(200)));
        let (conn, mut rx) = plugin_on(&state, "fk1");
        let first = spawn_exec(&state, "c1", "block");
        let sent = rx.recv().await.expect("first job sent");
        assert_eq!(frame_type(&sent), "EXECUTE");
        let id = request_id(&sent);
        let second = spawn_exec(&state, "c2", "next");
        wait_for_queued(&state, conn, 1).await;
        // The plugin answers the liveness probe but never `STARTED`.
        let probe = rx.recv().await.expect("a STATUS probe at the budget");
        assert_eq!(frame_type(&probe), "STATUS");
        state.resolve(request_id(&probe), conn, json!({"ok": true}));

        let v = first.await.unwrap();
        assert_eq!(v["code"], json!("started_unknown"), "{v}");
        assert_eq!(v["requestId"], json!(id), "{v}");
        assert_eq!(state.late.lookup(id), crate::late::Lookup::Running);
        // The next write waits for the hold: nothing is sent.
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(
            rx.try_recv().is_err(),
            "the next write ran beside the old one"
        );

        // The late result ends the hold and can be looked up by id.
        state.resolve(id, conn, json!({"ok": true, "result": "late"}));
        let frame = rx.recv().await.expect("the next write goes out");
        assert!(frame.contains("\"code\":\"next\""), "{frame}");
        assert_eq!(
            state.late.lookup(id),
            crate::late::Lookup::Done(json!({"ok": true, "result": "late"}))
        );
        state.resolve(request_id(&frame), conn, json!({"ok": true}));
        assert_eq!(second.await.unwrap(), json!({"ok": true}));
    }

    #[tokio::test(start_paused = true)]
    async fn queued_jobs_fail_as_disconnected_when_no_window_returns() {
        let state = Arc::new(AppState::with_timeout(Duration::from_secs(5)));
        let (conn1, mut rx1) = plugin_on(&state, "fk1");
        let _running = {
            let state = state.clone();
            tokio::spawn(async move { run_execute(&state, &CallCtx::default(), None, "1").await })
        };
        rx1.recv().await.expect("first job sent");
        let queued = {
            let state = state.clone();
            tokio::spawn(
                async move { run_execute(&state, &CallCtx::default(), Some("fk1"), "2").await },
            )
        };
        wait_for_queued(&state, conn1, 1).await;
        state.remove_connection(conn1);
        let v = queued.await.unwrap();
        assert_eq!(v["code"], json!("plugin_disconnected"), "{v}");
    }

    #[tokio::test]
    async fn a_drain_answers_queued_jobs_not_started_draining() {
        // Must-change 6: a queued job never sent is answered at once.
        let state = Arc::new(AppState::with_timeout(Duration::from_secs(5)));
        let (conn, mut rx) = plugin_on(&state, "fk1");
        let running = {
            let state = state.clone();
            tokio::spawn(async move { run_execute(&state, &CallCtx::default(), None, "1").await })
        };
        let frame = rx.recv().await.expect("first job sent");
        let queued = {
            let state = state.clone();
            tokio::spawn(
                async move { run_execute(&state, &CallCtx::default(), Some("fk1"), "2").await },
            )
        };
        wait_for_queued(&state, conn, 1).await;
        assert!(state.try_begin_draining());
        let v = queued.await.unwrap();
        assert_eq!(v["code"], json!("not_started"));
        assert_eq!(v["reason"], json!("draining"));
        // The running job is not touched by the drain.
        state.resolve(request_id(&frame), conn, json!({"ok": true}));
        assert_eq!(running.await.unwrap(), json!({"ok": true}));
        assert!(rx.try_recv().is_err(), "the queued job was never sent");
    }

    #[tokio::test]
    async fn a_queued_job_past_its_max_wait_is_not_started_and_never_sent() {
        let state = Arc::new(AppState::with_timeout(Duration::from_secs(5)));
        let (_conn, mut rx) = plugin_on(&state, "fk1");
        let _running = {
            let state = state.clone();
            tokio::spawn(async move { run_execute(&state, &CallCtx::default(), None, "1").await })
        };
        rx.recv().await.expect("first job sent");
        let ctx = CallCtx {
            max_wait: Some(Duration::from_millis(1_000)),
            ..Default::default()
        };
        let v = run_execute(&state, &ctx, Some("fk1"), "2").await;
        assert_eq!(v["code"], json!("not_started"));
        assert_eq!(v["reason"], json!("max_wait"));
        assert!(rx.try_recv().is_err(), "the job was never sent");
    }

    #[tokio::test(start_paused = true)]
    async fn the_default_queue_wait_is_95_s_minus_the_run_budget_with_a_5_s_floor() {
        // A 30 s budget waits 65 s; a 90 s budget waits the 5 s floor, so
        // wait plus run stays near the 120 s an agent's shell allows.
        for (run_s, want_s) in [(30u64, 65u64), (60, 35), (90, 5)] {
            let state = Arc::new(AppState::with_timeout(Duration::from_secs(5)));
            let (_conn, mut rx) = plugin_on(&state, "fk1");
            let ctx = CallCtx {
                timeout: Some(Duration::from_secs(run_s)),
                ..Default::default()
            };
            // The running job has a long budget, so no stall probe fires.
            let long = CallCtx {
                timeout: Some(Duration::from_secs(600)),
                ..Default::default()
            };
            let _running = {
                let state = state.clone();
                tokio::spawn(async move { run_execute(&state, &long, None, "1").await })
            };
            rx.recv().await.expect("first job sent");
            let t0 = tokio::time::Instant::now();
            let v = run_execute(&state, &ctx, Some("fk1"), "2").await;
            let waited = t0.elapsed();
            assert_eq!(v["reason"], json!("max_wait"), "run budget {run_s} s");
            assert!(
                waited >= Duration::from_secs(want_s)
                    && waited < Duration::from_secs(want_s) + Duration::from_millis(500),
                "run budget {run_s} s waited {waited:?}, want {want_s} s"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_explicit_max_wait_keeps_its_value_with_a_long_run_budget() {
        let state = Arc::new(AppState::with_timeout(Duration::from_secs(5)));
        let (_conn, mut rx) = plugin_on(&state, "fk1");
        let ctx = CallCtx {
            timeout: Some(Duration::from_secs(90)),
            max_wait: Some(Duration::from_secs(20)),
            ..Default::default()
        };
        let long = CallCtx {
            timeout: Some(Duration::from_secs(600)),
            ..Default::default()
        };
        let _running = {
            let state = state.clone();
            tokio::spawn(async move { run_execute(&state, &long, None, "1").await })
        };
        rx.recv().await.expect("first job sent");
        let t0 = tokio::time::Instant::now();
        let v = run_execute(&state, &ctx, Some("fk1"), "2").await;
        assert_eq!(v["reason"], json!("max_wait"));
        let waited = t0.elapsed();
        assert!(waited >= Duration::from_secs(20) && waited < Duration::from_millis(20_500));
    }

    #[tokio::test]
    async fn reads_wait_for_a_running_write_and_go_out_one_at_a_time() {
        // DECISIONS #60: every plugin job takes the file's one slot. A read
        // sent beside a write would run in the plugin's queue ahead of the
        // next write and eat its deadline. Here the write runs first, then
        // the selection read, then the screenshot, one frame at a time.
        use crate::ops::{run_get_selection, run_screenshot};
        let state = Arc::new(AppState::with_timeout(Duration::from_secs(5)));
        let (conn, mut rx) = plugin_on(&state, "fk1");
        let write = {
            let state = state.clone();
            tokio::spawn(async move { run_execute(&state, &CallCtx::default(), None, "1").await })
        };
        let first = rx.recv().await.expect("the write is sent");
        assert_eq!(frame_type(&first), "EXECUTE");
        let selection = {
            let state = state.clone();
            tokio::spawn(async move {
                run_get_selection(&state, &CallCtx::default(), Some("fk1"), None, None).await
            })
        };
        wait_for_queued(&state, conn, 1).await;
        let shot = {
            let state = state.clone();
            tokio::spawn(async move {
                run_screenshot(
                    &state,
                    &CallCtx::default(),
                    Some("fk1"),
                    1.0,
                    None,
                    "inline",
                    None,
                    800,
                    false,
                )
                .await
            })
        };
        wait_for_queued(&state, conn, 2).await;
        assert!(rx.try_recv().is_err(), "no read is sent beside the write");

        state.resolve(request_id(&first), conn, json!({"ok": true}));
        assert_eq!(write.await.unwrap(), json!({"ok": true}));
        let second = rx.recv().await.expect("the selection read is sent next");
        assert_eq!(frame_type(&second), "GET_SELECTION");
        assert!(rx.try_recv().is_err(), "the screenshot waits for the read");
        state.resolve(
            request_id(&second),
            conn,
            json!({"ok": true, "selection": []}),
        );
        assert_eq!(
            selection.await.unwrap(),
            json!({"ok": true, "selection": []})
        );
        let third = rx.recv().await.expect("the screenshot is sent last");
        assert_eq!(frame_type(&third), "SCREENSHOT");
        state.resolve(
            request_id(&third),
            conn,
            json!({"ok": true, "png": "AAAA", "w": 10, "h": 10}),
        );
        assert_eq!(shot.await.unwrap()["ok"], json!(true));
        assert_eq!(state.queue_stats(conn).in_flight, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_read_past_its_queue_wait_is_not_started_and_never_sent() {
        let state = Arc::new(AppState::with_timeout(Duration::from_secs(90)));
        let (_conn, mut rx) = plugin_on(&state, "fk1");
        let _running = {
            let state = state.clone();
            tokio::spawn(async move { run_execute(&state, &CallCtx::default(), None, "1").await })
        };
        rx.recv().await.expect("the write is sent");
        let v = crate::ops::run_get_selection(&state, &CallCtx::default(), Some("fk1"), None, None)
            .await;
        // The default wait for a 90 s budget is the 5 s floor.
        assert_eq!(v["code"], json!("not_started"));
        assert_eq!(v["reason"], json!("max_wait"));
        assert!(rx.try_recv().is_err(), "the read was never sent");
    }

    fn frame_type(frame: &str) -> String {
        let v: Value = serde_json::from_str(frame).expect("frame json");
        v["type"].as_str().unwrap_or("").to_owned()
    }

    /// A plugin whose first EXECUTE starts (STARTED) and never ends. With
    /// `answer_status` it answers STATUS (a free main thread); without, it
    /// answers nothing (a blocked main thread). Later EXECUTEs succeed.
    /// Returns the ids of the STATUS frames it saw.
    fn hanging_plugin(
        state: &Arc<AppState>,
        conn: u64,
        mut rx: mpsc::UnboundedReceiver<String>,
        answer_status: bool,
    ) -> tokio::task::JoinHandle<Vec<u64>> {
        let state = state.clone();
        tokio::spawn(async move {
            let mut first = true;
            let mut statuses = Vec::new();
            while let Some(frame) = rx.recv().await {
                let id = request_id(&frame);
                match frame_type(&frame).as_str() {
                    "STATUS" => {
                        statuses.push(id);
                        if answer_status {
                            state.resolve(id, conn, json!({"ok": true}));
                        }
                    }
                    "EXECUTE" if first => {
                        first = false;
                        state.mark_started(id, conn);
                    }
                    "EXECUTE" => state.resolve(id, conn, json!({"ok": true, "result": "late"})),
                    _ => {}
                }
                if frame.contains("\"code\":\"stop\"") {
                    break;
                }
            }
            statuses
        })
    }

    fn spawn_exec(
        state: &Arc<AppState>,
        client: &'static str,
        code: &'static str,
    ) -> tokio::task::JoinHandle<Value> {
        let state = state.clone();
        tokio::spawn(async move {
            let ctx = CallCtx {
                client: Some(client),
                ..Default::default()
            };
            run_execute(&state, &ctx, Some("fk1"), code).await
        })
    }

    #[tokio::test(start_paused = true)]
    async fn a_blocked_main_thread_fails_the_queue_lane_stalled_but_never_the_running_job() {
        let state = Arc::new(AppState::with_timeout(Duration::from_millis(300)));
        let (conn, mut rx) = plugin_on(&state, "fk1");
        let running = spawn_exec(&state, "r", "1");
        let first = rx.recv().await.expect("the first job is sent");
        state.mark_started(request_id(&first), conn);
        let a = spawn_exec(&state, "a", "2");
        let b = spawn_exec(&state, "b", "3");
        wait_for_queued(&state, conn, 2).await;

        // The main thread is blocked: nothing answers, not even STATUS.
        for q in [a, b] {
            let v = q.await.unwrap();
            assert_eq!(v["code"], json!("not_started"), "{v}");
            assert_eq!(v["reason"], json!("lane_stalled"), "{v}");
        }
        let probe = rx.recv().await.expect("a STATUS probe was sent");
        assert_eq!(frame_type(&probe), "STATUS");
        assert!(state.named_connections_json()[0]["stalled"] == json!(true));

        // A new job during the stall is refused at once and never sent.
        let v = run_execute(&state, &CallCtx::default(), Some("fk1"), "4").await;
        assert_eq!(v["reason"], json!("lane_stalled"));
        assert!(rx.try_recv().is_err(), "nothing was sent during the stall");

        // The running job is not failed by the stall: it ends on its own
        // timeout, and it had started.
        assert_eq!(running.await.unwrap()["code"], json!("started_unknown"));

        // The main thread recovers: its late STATUS reply ends the stall.
        state.resolve(request_id(&probe), conn, json!({"ok": true}));
        assert!(state.named_connections_json()[0].get("stalled").is_none());
        let next = spawn_exec(&state, "a", "5");
        let frame = rx.recv().await.expect("sent after the stall ends");
        state.resolve(request_id(&frame), conn, json!({"ok": true}));
        assert_eq!(next.await.unwrap(), json!({"ok": true}));
    }

    #[tokio::test(start_paused = true)]
    async fn a_long_job_with_a_free_main_thread_never_stalls_the_queue() {
        // The job awaits (an export, a font load): the main thread answers
        // the probe, so the queued job waits its turn and then runs.
        let state = Arc::new(AppState::with_timeout(Duration::from_millis(300)));
        let (conn, rx) = plugin_on(&state, "fk1");
        let plugin = hanging_plugin(&state, conn, rx, true);
        let running = spawn_exec(&state, "r", "1");
        wait_for_queued(&state, conn, 0).await;
        let queued = spawn_exec(&state, "a", "2");
        assert_eq!(running.await.unwrap()["code"], json!("started_unknown"));
        assert_eq!(
            queued.await.unwrap(),
            json!({"ok": true, "result": "late"}),
            "the queued job ran after the long one"
        );
        assert!(state.named_connections_json()[0].get("stalled").is_none());
        let _ = spawn_exec(&state, "s", "stop").await;
        let statuses = plugin.await.unwrap();
        assert_eq!(statuses.len(), 1, "one probe, sent at the run budget");
    }

    #[tokio::test]
    async fn a_job_that_ends_in_time_sends_no_probe() {
        let state = Arc::new(AppState::with_timeout(Duration::from_millis(500)));
        let (conn, mut rx) = plugin_on(&state, "fk1");
        let call = spawn_exec(&state, "r", "1");
        let frame = rx.recv().await.unwrap();
        state.resolve(request_id(&frame), conn, json!({"ok": true}));
        assert_eq!(call.await.unwrap(), json!({"ok": true}));
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert!(
            rx.try_recv().is_err(),
            "no STATUS probe after an on-time job"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_new_window_ends_a_stall() {
        let state = Arc::new(AppState::with_timeout(Duration::from_millis(300)));
        let (conn1, rx1) = plugin_on(&state, "fk1");
        let _plugin = hanging_plugin(&state, conn1, rx1, false);
        let running = spawn_exec(&state, "r", "1");
        assert_eq!(running.await.unwrap()["code"], json!("started_unknown"));
        assert_eq!(state.named_connections_json()[0]["stalled"], json!(true));
        let (conn2, mut rx2) = plugin_on(&state, "fk1");
        let next = spawn_exec(&state, "a", "2");
        let frame = rx2.recv().await.expect("the new window gets the job");
        state.resolve(request_id(&frame), conn2, json!({"ok": true}));
        assert_eq!(next.await.unwrap(), json!({"ok": true}));
    }
}
