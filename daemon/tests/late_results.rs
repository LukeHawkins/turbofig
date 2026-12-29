//! Late results and the write hold (DECISIONS #58).
//!
//! A write job that ends `started_unknown` may still run in the plugin. The
//! daemon holds the file's write slot until the plugin sends `LATE_RESULT`
//! (or a late plain `RESULT`), and keeps the real outcome for `status` to
//! look up by `requestId`. These tests drive `run_execute` against a fake
//! plugin that the test controls frame by frame.

mod common;

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;
use tokio_tungstenite::tungstenite::Message as Tt;

type Plugin = common::PluginWs;

async fn start() -> (Arc<turbofig::AppState>, Plugin, u16) {
    let (state, ws, port, _log) = start_with_log().await;
    (state, ws, port)
}

async fn start_with_log() -> (
    Arc<turbofig::AppState>,
    Plugin,
    u16,
    tokio::sync::mpsc::Receiver<turbofig::job_log::JobRecord>,
) {
    let (log_tx, log_rx) = turbofig::job_log::channel(64);
    let state =
        Arc::new(turbofig::AppState::with_timeout(Duration::from_secs(5)).with_job_log(log_tx));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let s = state.clone();
    tokio::spawn(async move {
        let _ = turbofig::serve_ws(listener, s).await;
    });
    let mut ws = common::connect_plugin(port, state.token()).await;
    let fi = json!({"type": "FILE_INFO", "fileKey": "fk", "name": "fk"});
    ws.send(Tt::Text(fi.to_string())).await.unwrap();
    common::wait_for_file_key(&state, "fk", common::WAIT_DEADLINE_MS).await;
    (state, ws, port, log_rx)
}

/// The next frame of `ws_type`, skipping heartbeats and other frames.
async fn next_frame(ws: &mut Plugin, ws_type: &str, within: Duration) -> Option<Value> {
    tokio::time::timeout(within, async {
        loop {
            let Some(Ok(Tt::Text(t))) = ws.next().await else {
                return None;
            };
            let v: Value = serde_json::from_str(&t).unwrap();
            if v["type"] == ws_type {
                return Some(v);
            }
        }
    })
    .await
    .unwrap_or(None)
}

async fn send(ws: &mut Plugin, v: Value) {
    ws.send(Tt::Text(v.to_string())).await.unwrap();
}

async fn status_of(state: &Arc<turbofig::AppState>, id: u64) -> Value {
    turbofig::run_status(state, None, None, Some(id)).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_next_write_waits_for_a_late_result_before_it_is_sent() {
    let (state, mut ws, _) = start().await;
    let s = state.clone();
    let first = tokio::spawn(async move {
        turbofig::run_execute(&s, &turbofig::CallCtx::default(), Some("fk"), "a").await
    });
    let exec1 = next_frame(&mut ws, "EXECUTE", Duration::from_secs(5))
        .await
        .expect("first EXECUTE");
    let id1 = exec1["requestId"].as_u64().unwrap();
    send(&mut ws, json!({"type": "STARTED", "requestId": id1})).await;
    send(
        &mut ws,
        json!({"type": "RESULT", "requestId": id1, "ok": false,
               "code": "started_unknown", "error": "deadline"}),
    )
    .await;
    let reply = first.await.unwrap();
    assert_eq!(reply["code"], "started_unknown");
    assert_eq!(reply["requestId"], id1, "the reply path carries the id");
    assert_eq!(status_of(&state, id1).await["job"], "running");

    // A second write queues, and nothing is sent while the first may run.
    let s = state.clone();
    let second = tokio::spawn(async move {
        turbofig::run_execute(&s, &turbofig::CallCtx::default(), Some("fk"), "b").await
    });
    assert!(
        next_frame(&mut ws, "EXECUTE", Duration::from_millis(400))
            .await
            .is_none(),
        "the second write must wait for the late result"
    );
    assert!(!second.is_finished());

    send(
        &mut ws,
        json!({"type": "LATE_RESULT", "requestId": id1, "ok": true, "result": "real"}),
    )
    .await;
    let exec2 = next_frame(&mut ws, "EXECUTE", Duration::from_secs(5))
        .await
        .expect("second EXECUTE after the late result");
    let id2 = exec2["requestId"].as_u64().unwrap();
    send(&mut ws, json!({"type": "STARTED", "requestId": id2})).await;
    send(
        &mut ws,
        json!({"type": "RESULT", "requestId": id2, "ok": true, "result": "b"}),
    )
    .await;
    assert_eq!(second.await.unwrap(), json!({"ok": true, "result": "b"}));

    let late = status_of(&state, id1).await;
    assert_eq!(late["job"], "done");
    assert_eq!(late["reply"], json!({"ok": true, "result": "real"}));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_old_plugin_late_plain_result_ends_the_hold_after_a_daemon_timeout() {
    let (state, mut ws, _) = start().await;
    let ctx = turbofig::CallCtx {
        timeout: Some(Duration::from_secs(1)),
        ..Default::default()
    };
    let s = state.clone();
    let first = tokio::spawn(async move { turbofig::run_execute(&s, &ctx, Some("fk"), "a").await });
    let exec1 = next_frame(&mut ws, "EXECUTE", Duration::from_secs(5))
        .await
        .expect("first EXECUTE");
    let id1 = exec1["requestId"].as_u64().unwrap();
    send(&mut ws, json!({"type": "STARTED", "requestId": id1})).await;
    // The stall probe at the run budget gets an answer: the thread is alive.
    let probe = next_frame(&mut ws, "STATUS", Duration::from_secs(5))
        .await
        .expect("STATUS probe");
    send(
        &mut ws,
        json!({"type": "RESULT", "requestId": probe["requestId"], "ok": true}),
    )
    .await;
    // No RESULT for the job: the daemon gives up on its own deadline.
    let reply = first.await.unwrap();
    assert_eq!(reply["code"], "started_unknown");
    assert_eq!(reply["requestId"], id1, "the timeout path carries the id");

    let s = state.clone();
    let second = tokio::spawn(async move {
        turbofig::run_execute(&s, &turbofig::CallCtx::default(), Some("fk"), "b").await
    });
    assert!(next_frame(&mut ws, "EXECUTE", Duration::from_millis(400))
        .await
        .is_none());
    // An old plugin sends a plain RESULT, no LATE_RESULT.
    send(
        &mut ws,
        json!({"type": "RESULT", "requestId": id1, "ok": true, "result": "old"}),
    )
    .await;
    let exec2 = next_frame(&mut ws, "EXECUTE", Duration::from_secs(5))
        .await
        .expect("second EXECUTE after the plain late RESULT");
    let id2 = exec2["requestId"].as_u64().unwrap();
    send(
        &mut ws,
        json!({"type": "RESULT", "requestId": id2, "ok": true}),
    )
    .await;
    assert_eq!(second.await.unwrap(), json!({"ok": true}));
    assert_eq!(
        status_of(&state, id1).await["reply"],
        json!({"ok": true, "result": "old"})
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_late_result_from_another_connection_is_ignored() {
    let (state, mut ws, port) = start().await;
    let s = state.clone();
    let first = tokio::spawn(async move {
        turbofig::run_execute(&s, &turbofig::CallCtx::default(), Some("fk"), "a").await
    });
    let exec1 = next_frame(&mut ws, "EXECUTE", Duration::from_secs(5))
        .await
        .unwrap();
    let id1 = exec1["requestId"].as_u64().unwrap();
    send(&mut ws, json!({"type": "STARTED", "requestId": id1})).await;
    send(
        &mut ws,
        json!({"type": "RESULT", "requestId": id1, "ok": false, "code": "started_unknown"}),
    )
    .await;
    first.await.unwrap();

    // A plugin on another file forges a late result for this job.
    let mut other = common::connect_plugin(port, state.token()).await;
    let fi = json!({"type": "FILE_INFO", "fileKey": "other", "name": "other"});
    other.send(Tt::Text(fi.to_string())).await.unwrap();
    common::wait_for_file_key(&state, "other", common::WAIT_DEADLINE_MS).await;
    send(
        &mut other,
        json!({"type": "LATE_RESULT", "requestId": id1, "ok": true, "result": "forged"}),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(status_of(&state, id1).await["job"], "running");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_read_started_unknown_carries_no_request_id() {
    let (state, mut ws, _) = start().await;
    let ctx = turbofig::CallCtx {
        timeout: Some(Duration::from_secs(1)),
        ..Default::default()
    };
    let s = state.clone();
    let read =
        tokio::spawn(
            async move { turbofig::run_get_selection(&s, &ctx, Some("fk"), None, None).await },
        );
    let req = next_frame(&mut ws, "GET_SELECTION", Duration::from_secs(5))
        .await
        .expect("GET_SELECTION");
    let id = req["requestId"].as_u64().unwrap();
    send(&mut ws, json!({"type": "STARTED", "requestId": id})).await;
    send(
        &mut ws,
        json!({"type": "RESULT", "requestId": id, "ok": false, "code": "started_unknown",
               "error": "deadline"}),
    )
    .await;
    let reply = read.await.unwrap();
    assert_eq!(reply["code"], "started_unknown");
    assert!(reply.get("requestId").is_none(), "a read is safe to retry");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_job_log_marks_a_started_unknown_write_with_hold() {
    let (state, mut ws, _, mut log) = start_with_log().await;
    let s = state.clone();
    let write = tokio::spawn(async move {
        turbofig::run_execute(&s, &turbofig::CallCtx::default(), Some("fk"), "a").await
    });
    let exec = next_frame(&mut ws, "EXECUTE", Duration::from_secs(5))
        .await
        .unwrap();
    let id = exec["requestId"].as_u64().unwrap();
    send(&mut ws, json!({"type": "STARTED", "requestId": id})).await;
    send(
        &mut ws,
        json!({"type": "RESULT", "requestId": id, "ok": false, "code": "started_unknown"}),
    )
    .await;
    write.await.unwrap();
    let rec = tokio::time::timeout(Duration::from_secs(5), log.recv())
        .await
        .expect("a record")
        .expect("open channel");
    assert_eq!(rec.code, "started_unknown");
    assert!(rec.hold);
    assert!(rec.to_line().contains("\"hold\":true"));
}
