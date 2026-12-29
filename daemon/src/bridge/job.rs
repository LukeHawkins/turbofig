//! Typed bridge job parsing.
//!
//! The bridge used to read each job's fields by hand with its own defaults,
//! duplicating the MCP parameter structs. This reuses those same structs
//! behind one `#[serde(tag = "op")]` enum, so a job with a bad field (a
//! typo'd `return` mode, a non-numeric `depth`) fails to parse the same way
//! an MCP tool call would, instead of silently taking a wrong default.
//!
//! `Job` also derives `Serialize`: the stdio MCP proxy (`proxy.rs`) builds a
//! `Job` value straight from its own tool parameters and serializes it to
//! send to `POST /job`, rather than hand-assembling the same `{"op":...}`
//! shape as a second, driftable copy.

use crate::mcp::{ExecuteParams, ScreenshotParams, SelectionParams, StatusParams};
use serde::{Deserialize, Serialize};

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub(crate) enum Job {
    Status(StatusParams),
    Execute(ExecuteParams),
    GetSelection(SelectionParams),
    Screenshot(ScreenshotParams),
    /// The connected files, read from the daemon's registry with no plugin
    /// round trip (`turbofig js --guide` uses it; `status` pings a plugin).
    Files,
}

/// Longest `client` label a job may carry.
const MAX_CLIENT_LEN: usize = 64;

/// True for a `client` label: 1 to 64 printable ASCII characters.
fn client_is_valid(c: &str) -> bool {
    !c.is_empty() && c.len() <= MAX_CLIENT_LEN && c.bytes().all(|b| (0x20..0x7f).contains(&b))
}

impl Job {
    /// Parse a job from the raw JSON value read off disk.
    pub(crate) fn parse(raw: &serde_json::Value) -> Result<Job, String> {
        let job = Job::deserialize(raw).map_err(|e| format!("invalid job: {e}"))?;
        let client = match &job {
            Job::Execute(p) => p.client.as_deref(),
            Job::Screenshot(p) => p.client.as_deref(),
            _ => None,
        };
        if client.is_some_and(|c| !client_is_valid(c)) {
            return Err(
                "invalid job: client must be 1 to 64 printable ASCII characters".to_owned(),
            );
        }
        Ok(job)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_execute_job() {
        let job = Job::parse(&json!({"op": "execute", "code": "return 1;"})).expect("parse");
        assert!(matches!(job, Job::Execute(_)));
    }

    #[test]
    fn parses_status_job_with_no_file_key() {
        let job = Job::parse(&json!({"op": "status"})).expect("parse");
        assert!(matches!(job, Job::Status(_)));
    }

    #[test]
    fn parses_status_job_with_a_request_id_and_keeps_it_out_of_a_plain_one() {
        let job = Job::parse(&json!({"op": "status", "requestId": 42})).expect("parse");
        let Job::Status(p) = job else {
            panic!("expected Status");
        };
        assert_eq!(p.request_id, Some(42));
        let plain = serde_json::to_value(Job::parse(&json!({"op": "status"})).unwrap()).unwrap();
        assert_eq!(plain, json!({"op": "status", "fileKey": null}));
    }

    #[test]
    fn parses_get_selection_job() {
        let job = Job::parse(&json!({"op": "get_selection", "depth": 2})).expect("parse");
        assert!(matches!(job, Job::GetSelection(_)));
    }

    #[test]
    fn parses_screenshot_job_with_defaults() {
        let job = Job::parse(&json!({"op": "screenshot"})).expect("parse");
        match job {
            Job::Screenshot(p) => {
                assert_eq!(p.scale, 1.0);
                assert_eq!(p.max_dim, 800);
                assert!(!p.full_res);
            }
            _ => panic!("expected Screenshot"),
        }
    }

    #[test]
    fn parses_the_files_job() {
        let job = Job::parse(&json!({"op": "files"})).expect("parse");
        assert!(matches!(job, Job::Files));
    }

    #[test]
    fn rejects_an_unknown_op() {
        assert!(Job::parse(&json!({"op": "delete_everything"})).is_err());
    }

    #[test]
    fn rejects_a_typo_in_return_mode() {
        // A typo'd return mode must fail to parse, not silently fall back
        // to file mode.
        let err = Job::parse(&json!({"op": "screenshot", "return": "inlin"}))
            .expect_err("typo must fail to parse");
        assert!(err.contains("invalid job"));
    }

    #[test]
    fn parses_execute_with_timeout_ms() {
        match Job::parse(&json!({"op": "execute", "code": "1", "timeoutMs": 90000})).unwrap() {
            Job::Execute(p) => assert_eq!(p.timeout_ms, Some(90_000)),
            _ => panic!("expected Execute"),
        }
        match Job::parse(&json!({"op": "screenshot", "timeoutMs": 5000})).unwrap() {
            Job::Screenshot(p) => assert_eq!(p.timeout_ms, Some(5_000)),
            _ => panic!("expected Screenshot"),
        }
        match Job::parse(&json!({"op": "execute", "code": "1"})).unwrap() {
            Job::Execute(p) => assert_eq!(p.timeout_ms, None),
            _ => panic!("expected Execute"),
        }
    }

    #[test]
    fn rejects_a_non_numeric_timeout_ms() {
        for bad in [json!("30000"), json!(-1), json!(1.5)] {
            let job = json!({"op": "execute", "code": "1", "timeoutMs": bad});
            assert!(Job::parse(&job).is_err(), "{job}");
        }
    }

    #[test]
    fn a_job_without_a_timeout_serializes_without_the_field() {
        let job = Job::parse(&json!({"op": "execute", "code": "1"})).unwrap();
        let text = serde_json::to_string(&job).unwrap();
        assert!(!text.contains("timeoutMs"), "{text}");
    }

    #[test]
    fn a_screenshot_or_selection_job_may_carry_max_wait_ms() {
        // `turbofig js --shot` and a hand-written job send it; the daemon
        // must read it, not drop it.
        for op in ["screenshot", "get_selection"] {
            let job = Job::parse(&json!({"op": op, "maxWaitMs": 7000})).unwrap();
            let got = match job {
                Job::Screenshot(p) => p.max_wait_ms,
                Job::GetSelection(p) => p.max_wait_ms,
                _ => panic!("unexpected op"),
            };
            assert_eq!(got, Some(7_000), "{op}");
        }
    }

    #[test]
    fn parses_client_and_max_wait_and_checks_the_client() {
        match Job::parse(
            &json!({"op": "execute", "code": "1", "client": "builder", "maxWaitMs": 5000}),
        )
        .unwrap()
        {
            Job::Execute(p) => {
                assert_eq!(p.client.as_deref(), Some("builder"));
                assert_eq!(p.max_wait_ms, Some(5_000));
            }
            _ => panic!("expected Execute"),
        }
        for bad in [
            json!(""),
            json!("a\nb"),
            json!("x".repeat(65)),
            json!("caf\u{e9}"),
            json!(7),
        ] {
            let job = json!({"op": "execute", "code": "1", "client": bad});
            assert!(Job::parse(&job).is_err(), "{job}");
        }
        let job = json!({"op": "screenshot", "client": ""});
        assert!(Job::parse(&job).is_err());
        assert!(
            Job::parse(&json!({"op": "execute", "code": "1", "client": "x".repeat(64)})).is_ok()
        );
    }

    #[test]
    fn rejects_execute_without_code() {
        assert!(Job::parse(&json!({"op": "execute"})).is_err());
    }
}
