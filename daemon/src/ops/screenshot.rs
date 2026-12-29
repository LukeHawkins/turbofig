//! `turbofig_screenshot`: capture a PNG screenshot of a Figma node.

use crate::image;
use crate::ops::budget::{inline_screenshot_warning, with_warning};
use crate::ops::span::JobSpan;
use crate::ops::{budget_ms, take_slot, CallCtx};
use crate::plugin_call::{
    call_plugin, idempotency_error_json, plugin_disconnected_json, plugin_error_json, CallOutcome,
};
use crate::routing::{resolve_route_graced, route_error_to_json};
use crate::state::AppState;
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use serde_json::{json, Value};
use std::sync::Arc;

/// Documented valid range for the `scale` export factor. Figma itself only
/// supports this range; anything outside it is clamped rather than sent on
/// to the plugin, in both the MCP and the filesystem-bridge paths (they both
/// call this one function).
const MIN_SCALE: f64 = 0.1;
const MAX_SCALE: f64 = 4.0;

/// Capture a PNG screenshot of a Figma node and return a JSON value.
///
/// No plugin connected -> `{"ok":false,"code":"plugin_disconnected","error":"..."}`.
/// Plugin replies with ok:false -> `{"ok":false,"code":"...","error":"..."}`.
/// Timeout or mid-call disconnect -> `code":"not_started"`/`"started_unknown"`
///   (see `plugin_call::idempotency_error_json`).
/// The file's one plugin slot is taken -> the call waits in the daemon's fair
///   queue (`ops::take_slot`, DECISIONS #60), then runs with its whole run
///   budget. A queue past its wait, or full, answers `not_started` (with a
///   `reason`) or `busy` without reaching the plugin.
/// On success with return_mode "inline": returns `{"ok":true,"w":w,"h":h,"png":<base64>}`.
/// On success with return_mode "file": decodes base64, writes to
///   `output_dir/<requestId>-<base36 millis>.png`, returns `{"ok":true,"path":"...","w":w,"h":h}`.
///
/// Reused by both `turbofig_screenshot` (MCP) and the filesystem bridge.
/// `scale` is clamped to `[0.1, 4.0]` before it ever reaches the plugin.
#[allow(clippy::too_many_arguments)]
pub async fn run_screenshot(
    state: &Arc<AppState>,
    ctx: &CallCtx<'_>,
    file_key: Option<&str>,
    scale: f64,
    node_id: Option<&str>,
    return_mode: &str,
    output_dir: Option<&std::path::Path>,
    max_dim: u32,
    full_res: bool,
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

    let mut span = JobSpan::start(state, "screenshot", &fk, ctx.client, entered, 0);
    let budget = ctx.run_budget(state.request_timeout);
    // The file's one plugin slot (DECISIONS #60): a screenshot waits behind a
    // running write, and a write never waits behind reads in the plugin.
    let admitted = match take_slot(&cell, ctx, budget).await {
        Ok(a) => a,
        Err(reply) => {
            span.finish(&reply);
            return reply;
        }
    };
    let slot = admitted.ticket;
    let (conn_id, tx) = (admitted.conn_id, admitted.tx);
    // The job body runs in a block so each early `return` is the reply the
    // span records.
    let reply = async {
        let scale = scale.clamp(MIN_SCALE, MAX_SCALE);
        let max_dim = max_dim.max(1);
        let request = screenshot_frame(
            scale,
            node_id,
            session_id,
            budget_ms(budget),
            max_dim,
            full_res,
        );

        span.sent();
        let (id, outcome) = call_plugin(state, conn_id, &tx, request, budget).await;
        // The plugin is free now. Decode, resize and the file write need no
        // slot, so the file's next job must not wait for them.
        drop(slot);
        span.set_id(id);

        let reply = match outcome {
            CallOutcome::Reply(reply) => reply,
            CallOutcome::Disconnected(started) => return idempotency_error_json(started, None),
            CallOutcome::NotConnected => return plugin_disconnected_json(),
            CallOutcome::TimedOut(started) => return idempotency_error_json(started, None),
        };

        if !reply.get("ok").and_then(|v| v.as_bool()).unwrap_or(false) {
            return plugin_error_json(&reply, "screenshot failed", None);
        }
        let Some(png_b64) = reply.get("png").and_then(|v| v.as_str()) else {
            return json!({"ok": false, "error": "screenshot failed"});
        };
        // Read plugin-reported dims as f64: node dimensions can be fractional,
        // and as_u64 would silently truncate a fractional value to 0.
        let plugin_w = reply.get("w").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let plugin_h = reply.get("h").and_then(|v| v.as_f64()).unwrap_or(0.0);

        let raw_bytes = match B64.decode(png_b64) {
            Ok(b) => b,
            Err(_) => return json!({"ok": false, "error": "invalid base64 png"}),
        };

        span.set_img(raw_bytes.len());
        // Peek the header only; a full decode is needed only when a resize is
        // actually required.
        let probed = image::probe_dims(&raw_bytes);
        let needs_resize = !full_res && probed.map(|(w, h)| w.max(h) > max_dim).unwrap_or(false);

        // `resized` is true only when the bytes in `final_bytes` differ from the
        // plugin's original PNG, so the inline path below knows whether it can
        // reuse the plugin's own base64 verbatim or must re-encode.
        let (final_bytes, w, h, resized): (Vec<u8>, Value, Value, bool) = if needs_resize {
            // The expensive path: full pixel decode + resize + PNG re-encode.
            // Run it on a blocking thread so it never stalls the async runtime.
            // The bytes move in and come back, so there is no multi-MB clone.
            match tokio::task::spawn_blocking(move || {
                let (out, rw, rh) = image::resize_png(&raw_bytes, max_dim);
                (out, rw, rh, raw_bytes)
            })
            .await
            {
                Ok((resized_bytes, rw, rh, _)) if !(rw == 0 && rh == 0) => {
                    (resized_bytes, json!(rw), json!(rh), true)
                }
                // resize_png failed to decode: keep the untouched input and the
                // plugin's own reported dims.
                Ok((_, _, _, orig)) => (orig, json!(plugin_w), json!(plugin_h), false),
                Err(_) => return json!({"ok": false, "error": "screenshot resize task failed"}),
            }
        } else {
            // No resize needed: pass the bytes through untouched. Dims come from
            // the cheap header probe, falling back to the plugin's own report
            // when the payload was not a decodable PNG (test stubs).
            match probed {
                Some((w, h)) => (raw_bytes, json!(w), json!(h), false),
                None => (raw_bytes, json!(plugin_w), json!(plugin_h), false),
            }
        };

        if return_mode == "inline" {
            let (out_b64, len) = if resized {
                let s = B64.encode(&final_bytes);
                let len = s.len();
                (s, len)
            } else {
                // Reuse the plugin's own base64 verbatim: no decode, no
                // re-encode, no extra allocation beyond this one Value::String.
                (png_b64.to_owned(), png_b64.len())
            };
            span.set_out(len);
            let resp = json!({"ok": true, "w": w, "h": h, "png": out_b64});
            with_warning(resp, inline_screenshot_warning(len))
        } else {
            let Some(dir) = output_dir else {
                return json!({"ok": false, "error": "file mode needs an output dir"});
            };
            if let Err(e) = tokio::fs::create_dir_all(dir).await {
                return json!({"ok": false, "error": format!("write failed: {e}")});
            }
            // Name the file by the (randomly started, monotonic) request id plus
            // base36 millis, never by a restart-local counter alone. A short
            // suffix is added when the name is taken, so calls in the same
            // millisecond and daemon restarts never overwrite an old file.
            let stem = screenshot_stem(id);
            let path = match write_unique(dir, &stem, &final_bytes).await {
                Ok(p) => p,
                Err(e) => return json!({"ok": false, "error": format!("write failed: {e}")}),
            };
            json!({"ok": true, "path": path.to_string_lossy(), "w": w, "h": h})
        }
    }
    .await;
    span.finish(&reply);
    reply
}

/// Build the outbound SCREENSHOT frame. `maxDim` goes to the plugin only when
/// the consumer did not ask for full resolution, so the plugin can cap its
/// export scale. The daemon still downscales as a fallback for old plugins.
fn screenshot_frame(
    scale: f64,
    node_id: Option<&str>,
    session_id: Option<&str>,
    timeout_ms: u64,
    max_dim: u32,
    full_res: bool,
) -> Value {
    let mut frame = json!({
        "type": "SCREENSHOT",
        "scale": scale,
        "nodeId": node_id,
        "sessionId": session_id.unwrap_or(""),
        "timeoutMs": timeout_ms
    });
    if !full_res {
        frame["maxDim"] = json!(max_dim);
    }
    frame
}

/// `<id>-<base36 millis>`: short, and unique across restarts.
fn screenshot_stem(id: impl std::fmt::Display) -> String {
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    format!("{id}-{}", base36(millis))
}

fn base36(mut n: u128) -> String {
    const DIGITS: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    if n == 0 {
        return "0".to_owned();
    }
    let mut out = Vec::new();
    while n > 0 {
        out.push(DIGITS[(n % 36) as usize]);
        n /= 36;
    }
    out.reverse();
    String::from_utf8(out).unwrap_or_default()
}

/// Write `bytes` to `dir/<stem>.png`. If the name exists, try `<stem>-1.png`,
/// `<stem>-2.png`, and so on. Never overwrites a file.
async fn write_unique(
    dir: &std::path::Path,
    stem: &str,
    bytes: &[u8],
) -> std::io::Result<std::path::PathBuf> {
    use tokio::io::AsyncWriteExt;
    for n in 0..1000u32 {
        let name = if n == 0 {
            format!("{stem}.png")
        } else {
            format!("{stem}-{}.png", base36(u128::from(n)))
        };
        let path = dir.join(name);
        // Mode 0600: a screenshot can show private design content.
        match tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .await
        {
            Ok(mut f) => {
                if let Err(e) = f.write_all(bytes).await {
                    let _ = tokio::fs::remove_file(&path).await;
                    return Err(e);
                }
                if let Err(e) = f.flush().await {
                    let _ = tokio::fs::remove_file(&path).await;
                    return Err(e);
                }
                return Ok(path);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "no free screenshot file name",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn per_call_timeout_reaches_the_plugin_and_is_clamped() {
        use std::time::Duration;
        for (asked, sent) in [(None, 500), (Some(9_000), 9_000), (Some(5), 1_000)] {
            let state = Arc::new(AppState::with_timeout(Duration::from_millis(500)));
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
            let conn = state.add_connection(tx);
            state.set_connection_info(conn, "fk1".to_owned(), "File 1".to_owned());
            let state2 = state.clone();
            let plugin = tokio::spawn(async move {
                let msg = rx.recv().await.expect("frame");
                let req: Value = serde_json::from_str(&msg).expect("frame json");
                let id = req["requestId"].as_u64().expect("requestId");
                state2.resolve(id, conn, json!({"ok": false, "error": "stop"}));
                req
            });
            let ctx = CallCtx {
                timeout: asked.map(Duration::from_millis),
                ..Default::default()
            };
            let _ = run_screenshot(&state, &ctx, None, 1.0, None, "file", None, 800, false).await;
            let frame = plugin.await.expect("plugin task");
            assert_eq!(frame["timeoutMs"], json!(sent), "{asked:?}");
        }
    }

    #[test]
    fn frame_carries_max_dim_by_default() {
        let f = screenshot_frame(2.0, Some("1:2"), None, 5000, 800, false);
        assert_eq!(f["maxDim"], json!(800));
        assert_eq!(f["type"], json!("SCREENSHOT"));
    }

    #[test]
    fn frame_omits_max_dim_with_full_res() {
        let f = screenshot_frame(2.0, None, None, 5000, 1200, true);
        assert!(f.get("maxDim").is_none(), "{f}");
    }

    #[test]
    fn base36_encodes() {
        assert_eq!(base36(0), "0");
        assert_eq!(base36(35), "z");
        assert_eq!(base36(36), "10");
    }

    #[tokio::test]
    async fn same_stem_twice_gets_distinct_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let stem = "7-abc";
        let a = write_unique(dir.path(), stem, b"one").await.expect("a");
        let b = write_unique(dir.path(), stem, b"two").await.expect("b");
        assert_ne!(a, b);
        assert_eq!(b.file_name().and_then(|n| n.to_str()), Some("7-abc-1.png"));
        assert_eq!(std::fs::read(&a).expect("read a"), b"one");
        assert_eq!(std::fs::read(&b).expect("read b"), b"two");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn screenshot_png_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("tempdir");
        let p = write_unique(dir.path(), "9-x", b"png")
            .await
            .expect("write");
        let mode = std::fs::metadata(&p).expect("meta").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[tokio::test]
    async fn the_slot_is_free_while_the_screenshot_is_resized() {
        use std::io::Cursor;
        use std::time::Duration;
        let state = Arc::new(AppState::with_timeout(Duration::from_secs(10)));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let conn = state.add_connection(tx);
        state.set_connection_info(conn, "fk1".to_owned(), "File 1".to_owned());
        let cell = state.lane_of(conn).expect("lane");
        // A large blank PNG: the resize to 100 px takes a while.
        let mut png = Vec::new();
        ::image::DynamicImage::ImageRgba8(::image::RgbaImage::new(3000, 3000))
            .write_to(&mut Cursor::new(&mut png), ::image::ImageFormat::Png)
            .expect("encode PNG");
        let b64 = B64.encode(&png);
        let call = {
            let state = state.clone();
            tokio::spawn(async move {
                run_screenshot(
                    &state,
                    &CallCtx::default(),
                    None,
                    1.0,
                    None,
                    "inline",
                    None,
                    100,
                    false,
                )
                .await
            })
        };
        let frame = rx.recv().await.expect("frame");
        let req: Value = serde_json::from_str(&frame).expect("frame json");
        assert!(cell.lock().write_busy, "the slot is taken while it runs");
        let id = req["requestId"].as_u64().expect("requestId");
        state.resolve(
            id,
            conn,
            json!({"ok": true, "png": b64, "w": 3000, "h": 3000}),
        );
        let mut freed_early = false;
        while !call.is_finished() {
            if !cell.lock().write_busy {
                freed_early = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        let reply = call.await.expect("screenshot task");
        assert_eq!(reply["ok"], json!(true), "{reply}");
        assert!(freed_early, "the slot stayed held through the resize");
    }

    #[test]
    fn stem_is_short() {
        let s = screenshot_stem(123456789u64);
        assert!(s.len() <= 9 + 1 + 9, "{s}");
    }
}
