//! `turbofig_execute`: run JavaScript in the Figma plugin context.

use crate::lane::{enter_write, Enter};
use crate::ops::budget::{read_budget_warning, with_warning};
use crate::ops::span::JobSpan;
use crate::ops::{budget_ms, CallCtx};
use crate::plugin_call::{
    busy_json, call_plugin, idempotency_error_json, plugin_disconnected_json, refusal_json,
    CallOutcome,
};
use crate::routing::{resolve_route_graced, route_error_to_json};
use crate::state::{AppState, MAX_RETRY_AFTER_MS};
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

/// Send `code` to the target plugin and return the result as a JSON value.
///
/// `ctx.timeout` sets this call's run budget (clamped to 1 s to 10 min); the
/// daemon default applies when it is `None`.
///
/// The daemon sends one EXECUTE at a time per file (DECISIONS #56). On a
/// free file the job goes out at once, with no wait and no channel. Else it
/// waits in the file's fair queue (`lane.rs`, keyed by `ctx.client`) for at
/// most `ctx.max_wait()`. The run budget starts when the job is sent, so a
/// job that waited keeps its full budget.
///
/// No plugin connected -> `{"ok":false,"code":"plugin_disconnected","error":"no plugin connected"}`.
/// Plugin replies -> pass the RESULT through, plus the plugin's own `code`
///   when it is `ok:false` (default `"script_error"` if the plugin sent none).
/// Timeout or mid-call disconnect -> `code":"not_started"` when no STARTED
///   frame ever arrived for this job, `"started_unknown"` when one did (see
///   `plugin_call::idempotency_error_json`).
/// Queue answered without sending -> `code":"not_started"` with a `reason`
///   (`max_wait`, `draining`), or `plugin_disconnected`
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
    let admitted = match enter_write(&cell, ctx.client_key()) {
        Enter::Ready(a) => a,
        Enter::Wait(handle) => match handle.wait(ctx.max_wait()).await {
            Ok(a) => a,
            Err(r) => {
                let reply = refusal_json(r);
                span.finish(&reply);
                return reply;
            }
        },
        Enter::Busy(depth) => {
            let reply = busy_json(depth, MAX_RETRY_AFTER_MS);
            span.finish(&reply);
            return reply;
        }
        Enter::Refused(r) => {
            let reply = refusal_json(r);
            span.finish(&reply);
            return reply;
        }
    };
    // Held until the reply: dropping it frees the slot for the next waiter.
    let _slot = admitted.ticket;
    let (conn_id, tx) = (admitted.conn_id, admitted.tx);

    let budget = ctx.run_budget(state.request_timeout);
    let request = json!({
        "type": "EXECUTE",
        "code": code,
        "sessionId": session_id.unwrap_or(""),
        "timeoutMs": budget_ms(budget)
    });
    let wait = budget + EXECUTE_GRACE;
    span.sent();
    let (id, outcome) = call_plugin(state, conn_id, &tx, request, wait).await;
    span.set_id(id);

    let reply = match outcome {
        CallOutcome::Reply(reply) => {
            if reply.get("ok").and_then(|v| v.as_bool()).unwrap_or(false) {
                let result = reply.get("result").cloned().unwrap_or(Value::Null);
                let len = serde_json::to_string(&result).map(|s| s.len()).unwrap_or(0);
                span.set_out(len);
                let resp = if result.is_null() {
                    json!({"ok": true})
                } else {
                    json!({"ok": true, "result": result})
                };
                with_warning(resp, read_budget_warning(len))
            } else {
                let error = reply
                    .get("error")
                    .and_then(|v| v.as_str())
                    .unwrap_or("eval failed")
                    .to_owned();
                let code = reply
                    .get("code")
                    .and_then(|v| v.as_str())
                    .unwrap_or("script_error")
                    .to_owned();
                json!({"ok": false, "error": error, "code": code})
            }
        }
        CallOutcome::Disconnected(started) => idempotency_error_json(started),
        CallOutcome::NotConnected => plugin_disconnected_json(),
        CallOutcome::TimedOut(started) => idempotency_error_json(started),
    };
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
        // The running job's caller learns of the close; it never started.
        assert_eq!(running.await.unwrap()["code"], json!("not_started"));
        let (conn2, mut rx2) = plugin_on(&state, "fk1");
        let frame = rx2
            .recv()
            .await
            .expect("the queued job goes to the new window");
        assert!(frame.contains("\"code\":\"2\""), "{frame}");
        state.resolve(request_id(&frame), conn2, json!({"ok": true, "result": 2}));
        assert_eq!(queued.await.unwrap(), json!({"ok": true, "result": 2}));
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
}
