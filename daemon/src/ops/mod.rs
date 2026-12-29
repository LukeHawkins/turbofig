//! The four tool ops, shared by the MCP handler and the filesystem bridge.
//!
//! Each op resolves a target connection (`routing`), does one round trip
//! through the plugin (`plugin_call`), and shapes the result. `budget` holds
//! the context-firewall size warnings both reads and screenshots share.

mod budget;
mod execute;
mod screenshot;
mod selection;
mod span;
mod status;

use crate::lane::{enter_write, Admitted, Enter, LaneCell};
use crate::plugin_call::{busy_json, refusal_json};
use crate::state::MAX_RETRY_AFTER_MS;
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;

/// Per-call context shared by the plugin ops: how the call is routed, who
/// made it and how long it may run. Build it with `..Default::default()` so a
/// new field is a one-line change at each call site.
#[derive(Debug, Default, Clone, Copy)]
pub struct CallCtx<'a> {
    /// Routing key: the HTTP MCP session or the `POST /job` session. The file
    /// bridge has none.
    pub session_id: Option<&'a str>,
    /// Who made the call (`mcp:<id>`, `job:<id>` or a job's `client` role): the
    /// fair-queue key and the job-log name. `None` is the shared unnamed bucket.
    pub client: Option<&'a str>,
    /// Run budget of this one call. `None` means the daemon default
    /// (`TURBOFIG_REQUEST_TIMEOUT_MS`). A value is clamped to
    /// `MIN_CALL_TIMEOUT_MS..=MAX_CALL_TIMEOUT_MS` when it is used.
    pub timeout: Option<Duration>,
    /// Longest a write job may wait in the daemon for its file's write slot.
    /// `None` means `default_max_wait` for the job's run budget. A value is
    /// clamped to `MIN_CALL_TIMEOUT_MS..=MAX_CALL_TIMEOUT_MS` when it is used.
    pub max_wait: Option<Duration>,
}

/// The queue wait and the run budget of a default call share this total
/// (ms): wait + run stays under 95 s. With the grace (1 s) and the margin of
/// `turbofig js` (5 s) a caller has its answer within about 101 s, under the
/// 120 s an agent's shell tool allows one command. A job that outlives its
/// shell is killed there, runs later and gets retried (a duplicate).
pub const DEFAULT_WAIT_PLUS_RUN_MS: u64 = 95_000;

/// Shortest default queue wait (ms), however long the run budget is.
pub const MIN_DEFAULT_MAX_WAIT_MS: u64 = 5_000;

/// The queue wait of a write job that has no `maxWaitMs`: the 95 s total
/// minus its run budget `run`, and at least 5 s. With the default 30 s run
/// budget it is 65 s. A caller that sets `maxWaitMs` keeps its own value.
pub fn default_max_wait(run: Duration) -> Duration {
    Duration::from_millis(DEFAULT_WAIT_PLUS_RUN_MS)
        .saturating_sub(run)
        .max(Duration::from_millis(MIN_DEFAULT_MAX_WAIT_MS))
}

/// Smallest per-call run budget (ms).
pub const MIN_CALL_TIMEOUT_MS: u64 = 1_000;
/// Largest per-call run budget (ms). Same as the daemon-wide maximum.
pub const MAX_CALL_TIMEOUT_MS: u64 = crate::config::MAX_REQUEST_TIMEOUT_MS;

impl CallCtx<'_> {
    /// The run budget for this call: the clamped per-call value, else `default`.
    pub fn run_budget(&self, default: Duration) -> Duration {
        match self.timeout {
            Some(t) => t.clamp(
                Duration::from_millis(MIN_CALL_TIMEOUT_MS),
                Duration::from_millis(MAX_CALL_TIMEOUT_MS),
            ),
            None => default,
        }
    }

    /// The queue wait for this call: the clamped per-call value, else
    /// `default_max_wait(run)` for the call's run budget `run`.
    pub fn max_wait(&self, run: Duration) -> Duration {
        match self.max_wait {
            Some(t) => t.clamp(
                Duration::from_millis(MIN_CALL_TIMEOUT_MS),
                Duration::from_millis(MAX_CALL_TIMEOUT_MS),
            ),
            None => default_max_wait(run),
        }
    }

    /// The fairness key: the client label, or empty (the shared bucket of
    /// unnamed callers).
    pub(crate) fn client_key(&self) -> &str {
        self.client.unwrap_or("")
    }
}

/// Takes the file's one plugin slot for a job (DECISIONS #60): a write, a
/// screenshot or a selection read. The plugin runs every job in one queue and
/// stamps each deadline when the job arrives, so the daemon sends one job at
/// a time per file and the rest wait here, in the fair queue, with the run
/// budget still whole. On a free file this is one lock and no wait. `Err`
/// carries the reply for a job that never got the slot (queue wait past,
/// stalled, draining, queue full); the job was never sent.
pub(crate) async fn take_slot(
    cell: &Arc<LaneCell>,
    ctx: &CallCtx<'_>,
    budget: Duration,
) -> Result<Admitted, Value> {
    match enter_write(cell, ctx.client_key()) {
        Enter::Ready(a) => Ok(a),
        Enter::Wait(handle) => handle
            .wait(ctx.max_wait(budget))
            .await
            .map_err(refusal_json),
        Enter::Busy(depth) => Err(busy_json(depth, MAX_RETRY_AFTER_MS)),
        Enter::Refused(r) => Err(refusal_json(r)),
    }
}

/// A run budget in whole milliseconds, for the `timeoutMs` field of a plugin frame.
pub(crate) fn budget_ms(budget: Duration) -> u64 {
    budget.as_millis().min(u128::from(u64::MAX)) as u64
}

pub(crate) use execute::execute_reply;
pub use execute::run_execute;
pub use screenshot::run_screenshot;
pub use selection::run_get_selection;
pub use status::{run_files, run_status};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_budget_uses_the_default_and_clamps_a_per_call_value() {
        let default = Duration::from_secs(30);
        let with = |ms| CallCtx {
            timeout: Some(Duration::from_millis(ms)),
            ..Default::default()
        };
        assert_eq!(CallCtx::default().run_budget(default), default);
        assert_eq!(with(1).run_budget(default), Duration::from_millis(1_000));
        assert_eq!(with(45_000).run_budget(default), Duration::from_secs(45));
        assert_eq!(with(u64::MAX).run_budget(default), Duration::from_secs(600));
    }

    #[test]
    fn max_wait_uses_the_default_and_clamps_a_per_call_value() {
        let with = |ms| CallCtx {
            max_wait: Some(Duration::from_millis(ms)),
            ..Default::default()
        };
        let run = Duration::from_secs(30);
        assert_eq!(CallCtx::default().max_wait(run), Duration::from_secs(65));
        assert_eq!(with(10).max_wait(run), Duration::from_secs(1));
        assert_eq!(with(5_000).max_wait(run), Duration::from_secs(5));
        assert_eq!(with(u64::MAX).max_wait(run), Duration::from_secs(600));
    }

    #[test]
    fn the_default_wait_plus_run_stays_under_95_s_with_a_5_s_floor() {
        let s = Duration::from_secs;
        assert_eq!(default_max_wait(s(30)), s(65));
        assert_eq!(default_max_wait(s(60)), s(35));
        assert_eq!(default_max_wait(s(90)), s(5));
        assert_eq!(default_max_wait(s(95)), s(5), "the floor");
        assert_eq!(default_max_wait(s(600)), s(5), "no underflow");
        assert_eq!(default_max_wait(s(1)), s(94));
        for run in 1..=90 {
            assert!(s(run) + default_max_wait(s(run)) <= s(95));
        }
    }

    #[test]
    fn an_explicit_wait_keeps_its_value_whatever_the_run_budget() {
        let ctx = CallCtx {
            max_wait: Some(Duration::from_secs(120)),
            ..Default::default()
        };
        assert_eq!(
            ctx.max_wait(Duration::from_secs(60)),
            Duration::from_secs(120)
        );
    }
}
