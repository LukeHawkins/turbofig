//! Integration test for the daemon's own startup log rotation
//! (`spawn::rotate_daemon_log_and_reopen_std_streams`), exercised only under
//! `TURBOFIG_SUPERVISED=1`: a real compiled binary, with its stdout/stderr
//! pre-pointed at an oversize `daemon.log`, exactly as launchd's plist
//! `StandardOutPath`/`StandardErrorPath` would. `spawn_detached_daemon`'s own
//! rotation (the parent-side path) already has unit coverage in `spawn.rs`;
//! this is the daemon-side path, which needs a real process because it
//! `dup2`s its own stdout/stderr.

mod common;

use common::{spawn_supervised_daemon, stop_daemon, wait_for_health};

const LOG_ROTATE_THRESHOLD_BYTES: u64 = 5 * 1024 * 1024;

#[tokio::test]
async fn a_supervised_daemon_rotates_its_oversize_log_and_keeps_logging_to_the_fresh_one() {
    let _serial = common::serial_process_test().await;
    let home = tempfile::tempdir().expect("temp home");
    let (mcp_port, ws_port) = common::free_port_pair();
    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    std::fs::create_dir_all(home.path()).expect("create home");
    let log_path = home.path().join("daemon.log");
    let oversize = vec![b'o'; (LOG_ROTATE_THRESHOLD_BYTES + 1) as usize];
    std::fs::write(&log_path, &oversize).expect("seed an oversize log");

    let mut daemon = spawn_supervised_daemon(home.path(), mcp_port, ws_port);
    wait_for_health(&client, mcp_port).await;

    let rotated_len = std::fs::metadata(home.path().join("daemon.log.1"))
        .expect("the oversize log must have been rotated to daemon.log.1")
        .len();
    assert_eq!(
        rotated_len,
        oversize.len() as u64,
        "the rotated generation must carry the full old content"
    );

    let fresh_log =
        std::fs::read_to_string(&log_path).expect("a fresh daemon.log must exist after rotation");
    assert!(
        fresh_log.len() < oversize.len(),
        "the fresh log must not still be the oversize one"
    );
    assert!(
        fresh_log.contains("turbofig MCP listening on"),
        "the daemon's own startup lines must land in the fresh log, proving stdout was \
         reopened onto it rather than still writing into the renamed-away daemon.log.1: {fresh_log:?}"
    );

    stop_daemon(&client, mcp_port, home.path()).await;
    let _ = daemon.wait().await;
}

const JOB_LOG_ROTATE_THRESHOLD_BYTES: u64 = 10 * 1024 * 1024;

#[tokio::test]
async fn the_daemon_writes_jobs_log_and_rotates_it() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message as Tt;

    let _serial = common::serial_process_test().await;
    let home = tempfile::tempdir().expect("temp home");
    let (mcp_port, ws_port) = common::free_port_pair();
    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    // An oversize jobs.log from an earlier run is rotated at start.
    let log_path = home.path().join("jobs.log");
    let oversize = vec![b'o'; (JOB_LOG_ROTATE_THRESHOLD_BYTES + 1) as usize];
    std::fs::write(&log_path, &oversize).expect("seed an oversize jobs.log");

    let mut daemon = common::spawn_daemon(home.path(), mcp_port, ws_port, None);
    wait_for_health(&client, mcp_port).await;

    let rotated = std::fs::metadata(home.path().join("jobs.log.1"))
        .expect("the oversize jobs.log must have been rotated to jobs.log.1");
    assert_eq!(rotated.len(), oversize.len() as u64);

    // One plugin job through the file bridge.
    let token = std::fs::read_to_string(home.path().join("token")).expect("token");
    let mut plugin = common::connect_plugin(ws_port, token.trim()).await;
    plugin
        .send(Tt::Text(
            serde_json::json!({"type": "FILE_INFO", "fileKey": "abc", "name": "Private Name"})
                .to_string(),
        ))
        .await
        .expect("FILE_INFO");
    tokio::spawn(async move {
        while let Some(Ok(Tt::Text(text))) = plugin.next().await {
            let v: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
            if v["type"] == "EXECUTE" {
                let reply = serde_json::json!({
                    "type": "RESULT", "requestId": v["requestId"], "ok": true, "result": 42
                });
                let _ = plugin.send(Tt::Text(reply.to_string())).await;
            }
        }
    });
    let inbox = home.path().join("inbox");
    let job =
        serde_json::json!({"op": "execute", "code": "return 'private code';", "fileKey": "abc"});
    // A short wait for the plugin to register before the job is routed.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    std::fs::write(inbox.join("j1.json"), job.to_string()).expect("write job");
    let result = common::poll_file(&home.path().join("outbox").join("j1.json"), 10_000).await;
    assert!(result.contains("\"ok\":true"), "{result}");

    // The writer flushes within about 1 s.
    let text = loop {
        let text = std::fs::read_to_string(&log_path).unwrap_or_default();
        if text.contains('\n') {
            break text;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    };
    let line: serde_json::Value = serde_json::from_str(text.lines().next().unwrap()).expect("json");
    assert_eq!(line["op"], "execute");
    assert_eq!(line["file"], "abc");
    assert_eq!(line["code"], "ok");
    assert!(line["inBytes"].as_u64().unwrap() > 0);
    assert!(
        !text.contains("private code") && !text.contains("Private Name"),
        "{text}"
    );

    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(&log_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);

    stop_daemon(&client, mcp_port, home.path()).await;
    let _ = daemon.wait().await;
}
