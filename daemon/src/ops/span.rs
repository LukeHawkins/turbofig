//! `JobSpan`: times one plugin job and writes its record to the job log.
//!
//! With the log off the span is inert: no allocation, no clock read after
//! `start`. With the log on, `finish` builds one `JobRecord` and calls
//! `JobLogTx::record`, which never waits. A span dropped without `finish`
//! (the caller's future was dropped) records `"code":"cancelled"`.

use crate::job_log::{JobLogTx, JobRecord};
use crate::state::AppState;
use serde_json::Value;
use std::time::Instant;

struct Live {
    tx: JobLogTx,
    op: &'static str,
    file: String,
    client: Option<String>,
    entered: Instant,
    sent: Option<Instant>,
    id: u64,
    in_bytes: u64,
    out_bytes: u64,
    img_bytes: u64,
    hold: bool,
}

pub(crate) struct JobSpan(Option<Live>);

/// The record `code` for a reply: `ok`, the reply's own `code`, or `error`.
fn code_of(reply: &Value) -> &str {
    if reply.get("ok").and_then(Value::as_bool).unwrap_or(false) {
        "ok"
    } else {
        reply.get("code").and_then(Value::as_str).unwrap_or("error")
    }
}

impl JobSpan {
    /// Starts a span. `entered` is when the op was entered, so `queueMs`
    /// covers routing and admission as well as any later queue.
    pub(crate) fn start(
        state: &AppState,
        op: &'static str,
        file: &str,
        client: Option<&str>,
        entered: Instant,
        in_bytes: u64,
    ) -> Self {
        Self(state.job_log().map(|tx| Live {
            tx: tx.clone(),
            op,
            file: file.to_owned(),
            client: client.map(str::to_owned),
            entered,
            sent: None,
            id: 0,
            in_bytes,
            out_bytes: 0,
            img_bytes: 0,
            hold: false,
        }))
    }

    /// Marks the moment the request goes to the plugin.
    pub(crate) fn sent(&mut self) {
        if let Some(l) = &mut self.0 {
            l.sent = Some(Instant::now());
        }
    }

    pub(crate) fn set_id(&mut self, id: u64) {
        if let Some(l) = &mut self.0 {
            l.id = id;
        }
    }

    pub(crate) fn set_out(&mut self, bytes: usize) {
        if let Some(l) = &mut self.0 {
            l.out_bytes = bytes as u64;
        }
    }

    pub(crate) fn set_img(&mut self, bytes: usize) {
        if let Some(l) = &mut self.0 {
            l.img_bytes = bytes as u64;
        }
    }

    /// Marks that the job ended `started_unknown`, so the file's write slot
    /// is held after it.
    pub(crate) fn set_hold(&mut self) {
        if let Some(l) = &mut self.0 {
            l.hold = true;
        }
    }

    /// Writes the record for `reply`.
    pub(crate) fn finish(mut self, reply: &Value) {
        if let Some(l) = self.0.take() {
            emit(l, code_of(reply));
        }
    }
}

impl Drop for JobSpan {
    fn drop(&mut self) {
        if let Some(l) = self.0.take() {
            emit(l, "cancelled");
        }
    }
}

fn emit(l: Live, code: &str) {
    let now = Instant::now();
    let sent = l.sent.unwrap_or(now);
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    l.tx.record(JobRecord {
        ts,
        op: l.op,
        file: l.file,
        client: l.client,
        id: l.id,
        queue_ms: sent.saturating_duration_since(l.entered).as_millis() as u64,
        run_ms: now.saturating_duration_since(sent).as_millis() as u64,
        code: code.to_owned(),
        in_bytes: l.in_bytes,
        out_bytes: l.out_bytes,
        img_bytes: l.img_bytes,
        hold: l.hold,
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_code_is_ok_the_reply_code_or_error() {
        assert_eq!(code_of(&json!({"ok": true})), "ok");
        assert_eq!(code_of(&json!({"ok": false, "code": "busy"})), "busy");
        assert_eq!(code_of(&json!({"ok": false, "error": "x"})), "error");
    }

    #[test]
    fn a_span_with_the_log_off_is_inert() {
        let state = AppState::with_timeout(std::time::Duration::from_millis(100));
        let mut span = JobSpan::start(&state, "execute", "fk", None, Instant::now(), 1);
        span.sent();
        span.set_out(5);
        assert!(span.0.is_none());
        span.finish(&json!({"ok": true}));
    }
}
