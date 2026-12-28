//! `turbofig_get_selection`: return the current Figma selection, shaped.

use crate::ops::budget::{read_budget_warning, with_warning};
use crate::ops::span::JobSpan;
use crate::ops::CallCtx;
use crate::plugin_call::{
    call_plugin, idempotency_error_json, plugin_disconnected_json, CallOutcome,
};
use crate::routing::{resolve_route_graced, route_error_to_json};
use crate::state::AppState;
use serde_json::{json, Value};
use std::sync::Arc;

/// Send GET_SELECTION to the target plugin and return the result as a JSON value.
///
/// No plugin connected -> `{"ok":false,"code":"plugin_disconnected","error":"..."}`.
/// Plugin replies with ok:true -> `{"ok":true,"selection":[...]}`.
/// Plugin replies with ok:false -> `{"ok":false,"code":"...","error":"..."}`.
/// Mid-call disconnect or timeout -> `code":"not_started"`/`"started_unknown"`
///   (see `plugin_call::idempotency_error_json`). Read-only, so either is
///   always safe to retry regardless of which one comes back.
///
/// GET_SELECTION never goes through admission control (`state::try_admit`):
/// a read must never queue behind a saturated EXECUTE/SCREENSHOT lane.
///
/// `fields` adds named node properties to each item beyond the base seven.
/// `depth` controls child traversal (0 = top-level only, clamped to 5).
/// Omit both for the compact default shape. Depth is clamped daemon-side
/// before the request reaches the plugin.
///
/// Reused by both `turbofig_get_selection` (MCP) and the filesystem bridge.
pub async fn run_get_selection(
    state: &Arc<AppState>,
    ctx: &CallCtx<'_>,
    file_key: Option<&str>,
    fields: Option<&[String]>,
    depth: Option<u32>,
) -> Value {
    let entered = std::time::Instant::now();
    let session_id = ctx.session_id;
    let (conn_id, tx, fk, _) = match resolve_route_graced(state, session_id, file_key).await {
        Ok(r) => r,
        Err(e) => return route_error_to_json(e),
    };

    let mut span = JobSpan::start(state, "get_selection", &fk, ctx.client, entered, 0);
    let timeout_ms = state.request_timeout.as_millis().min(u128::from(u64::MAX)) as u64;
    let mut request = json!({
        "type": "GET_SELECTION",
        "sessionId": session_id.unwrap_or(""),
        "timeoutMs": timeout_ms
    });
    if let Some(f) = fields {
        request["fields"] = json!(f);
    }
    if let Some(d) = depth {
        request["depth"] = json!(d.min(5));
    }

    span.sent();
    let (id, outcome) = call_plugin(state, conn_id, &tx, request, state.request_timeout).await;
    span.set_id(id);

    let reply = match outcome {
        CallOutcome::Reply(reply) => {
            if reply.get("ok").and_then(|v| v.as_bool()).unwrap_or(false) {
                let selection = reply
                    .get("selection")
                    .cloned()
                    .unwrap_or_else(|| Value::Array(vec![]));
                let len = serde_json::to_string(&selection)
                    .map(|s| s.len())
                    .unwrap_or(0);
                span.set_out(len);
                let resp = json!({"ok": true, "selection": selection});
                with_warning(resp, read_budget_warning(len))
            } else {
                let error = reply
                    .get("error")
                    .and_then(|v| v.as_str())
                    .unwrap_or("get_selection failed")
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
