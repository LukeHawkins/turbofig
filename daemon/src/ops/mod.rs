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

use std::time::Duration;

/// Per-call context shared by the plugin ops: how the call is routed, who
/// made it and how long it may run. Build it with `..Default::default()` so a
/// new field is a one-line change at each call site.
#[derive(Debug, Default, Clone, Copy)]
pub struct CallCtx<'a> {
    /// Routing key: the HTTP MCP session or the `POST /job` session. The file
    /// bridge has none.
    pub session_id: Option<&'a str>,
    /// Who made the call, for the job log (`mcp:<id>` or `job:<id>`).
    pub client: Option<&'a str>,
    /// Run budget of this one call. `None` means the daemon default
    /// (`TURBOFIG_REQUEST_TIMEOUT_MS`). A value is clamped to
    /// `MIN_CALL_TIMEOUT_MS..=MAX_CALL_TIMEOUT_MS` when it is used.
    pub timeout: Option<Duration>,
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
}

/// A run budget in whole milliseconds, for the `timeoutMs` field of a plugin frame.
pub(crate) fn budget_ms(budget: Duration) -> u64 {
    budget.as_millis().min(u128::from(u64::MAX)) as u64
}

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
}
