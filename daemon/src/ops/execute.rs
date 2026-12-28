//! `turbofig_execute`: run JavaScript in the Figma plugin context.

use crate::ops::budget::{read_budget_warning, with_warning};
use crate::ops::{budget_ms, CallCtx};
use crate::plugin_call::{
    busy_json, call_plugin, idempotency_error_json, plugin_disconnected_json, CallOutcome,
};
use crate::routing::{resolve_route_graced, route_error_to_json};
use crate::state::{try_admit, AppState};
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
/// No plugin connected -> `{"ok":false,"code":"plugin_disconnected","error":"no plugin connected"}`.
/// Plugin replies -> pass the RESULT through, plus the plugin's own `code`
///   when it is `ok:false` (default `"script_error"` if the plugin sent none).
/// Timeout or mid-call disconnect -> `code":"not_started"` when no STARTED
///   frame ever arrived for this job, `"started_unknown"` when one did (see
///   `plugin_call::idempotency_error_json`).
/// Lane already at the admission-control cap -> `code":"busy"` with a
///   `queueDepth` and a `retryAfterMs` hint, without ever reaching the
///   plugin (see `state::try_admit`).
///
/// Reused by both `turbofig_execute` (MCP) and the filesystem bridge.
pub async fn run_execute(
    state: &Arc<AppState>,
    ctx: &CallCtx<'_>,
    file_key: Option<&str>,
    code: &str,
) -> Value {
    let session_id = ctx.session_id;
    let (conn_id, tx, _, _) = match resolve_route_graced(state, session_id, file_key).await {
        Ok(r) => r,
        Err(e) => return route_error_to_json(e),
    };

    let _admit = match try_admit(state, conn_id) {
        Ok(guard) => guard,
        Err(busy) => return busy_json(busy.queue_depth, busy.retry_after_ms),
    };

    let budget = ctx.run_budget(state.request_timeout);
    let request = json!({
        "type": "EXECUTE",
        "code": code,
        "sessionId": session_id.unwrap_or(""),
        "timeoutMs": budget_ms(budget)
    });
    let wait = budget + EXECUTE_GRACE;
    let (_, outcome) = call_plugin(state, conn_id, &tx, request, wait).await;

    match outcome {
        CallOutcome::Reply(reply) => {
            if reply.get("ok").and_then(|v| v.as_bool()).unwrap_or(false) {
                let result = reply.get("result").cloned().unwrap_or(Value::Null);
                let len = serde_json::to_string(&result).map(|s| s.len()).unwrap_or(0);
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
    }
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
}
