//! Simulated scale test: many agents on one file, and 20 files at once.
//!
//! Each fake plugin behaves like the real one (`plugin/src/code.ts`): one
//! FIFO queue, a deadline stamped when a job arrives (`timeoutMs`, DECISIONS
//! #36), `not_started` for a job that expired in the queue, `STARTED` then a
//! race between the job and its remaining time (`started_unknown` when the
//! time runs out first), and `STATUS` answered at once, outside the queue.
//! A job's run time comes from its code (`//d=<ms>`), so a scenario sets a
//! realistic mix of short and long jobs.
//!
//! A mixed scenario sends screenshots and selection reads on the same file
//! as the writes: the plugin runs every job in its one queue and stamps each
//! deadline on arrival, so a read ahead of a write eats the write's budget.
//!
//! A third scenario blocks one file's main thread for good (the job starts
//! and never ends, and `STATUS` goes unanswered): its queued callers must
//! get `not_started` with reason `lane_stalled` soon after the running job
//! passes its run budget, and the other files must not notice.
//!
//! Each client sends its jobs one after another, like an agent: it waits
//! `retryAfterMs` and resends on `busy`, resends on `not_started` (safe), and
//! moves on after `started_unknown` (an agent must check first).
//!
//! The tests print one `SCALE` line per scenario (run with `--nocapture`)
//! and assert: every job ends ok with its own token (the daemon sends one
//! write job at a time per file, so a job never runs out of time in the
//! plugin queue: zero `busy`, `not_started` and `started_unknown`), turns
//! are fair (while every client of a file still has work, their finished
//! counts differ by at most 2), no request leaks and no connection drops.
//! Timing bounds are loose on purpose: a slow CI runner must not fail them.

mod common;

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message as Tt;

/// The daemon's run budget in these tests. Small, so a few long jobs
/// queued in the plugin are enough to run a later job out of time.
const RUN_BUDGET: Duration = Duration::from_millis(400);
/// Most resends of one job before the client gives up on it.
const MAX_ATTEMPTS: usize = 400;

/// A fake plugin's job: request id, deadline, run time, and the fields its
/// `ok` reply carries (the token of a write, the png of a screenshot).
struct FakeJob {
    id: u64,
    deadline: tokio::time::Instant,
    run: Duration,
    fields: Value,
    /// A write: when its deadline wins, it keeps running and sends
    /// `LATE_RESULT` when it ends, like the real plugin (a read never does).
    late: bool,
}

/// A screenshot's run time in the fake plugin when it is downscaled
/// (`maxDim`): about 2 s of the real 30 s budget, at this test's scale.
const SHOT_SMALL: Duration = Duration::from_millis(30);
/// A full-resolution screenshot: about 7 s of the real 30 s budget.
const SHOT_FULL: Duration = Duration::from_millis(100);
/// A selection read: under 1 s of the real 30 s budget.
const SELECTION_READ: Duration = Duration::from_millis(10);

/// The run time a job's code asks for (`//d=<ms>` on the first line).
fn run_of(code: &str) -> Duration {
    code.strip_prefix("//d=")
        .and_then(|rest| rest.split('\n').next())
        .and_then(|ms| ms.parse().ok())
        .map(Duration::from_millis)
        .unwrap_or(Duration::ZERO)
}

/// The token a job's code returns (between the first and last quote).
fn token_of(code: &str) -> String {
    let a = code.find('"').map(|i| i + 1).unwrap_or(0);
    let b = code.rfind('"').unwrap_or(code.len());
    code.get(a..b).unwrap_or_default().to_owned()
}

/// Starts a WS server on a fresh state with the given admission cap and a
/// job log channel. Returns the port, the state and the log receiver.
async fn start_stack(
    max_inflight: usize,
) -> (
    u16,
    Arc<turbofig::AppState>,
    mpsc::Receiver<turbofig::job_log::JobRecord>,
) {
    let (log_tx, log_rx) = turbofig::job_log::channel(200_000);
    let state = Arc::new(
        turbofig::AppState::with_timeout_and_max_inflight(RUN_BUDGET, max_inflight)
            .with_job_log(log_tx),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind WS port");
    let port = listener.local_addr().expect("addr").port();
    let ws_state = state.clone();
    tokio::spawn(async move {
        turbofig::serve_ws(listener, ws_state)
            .await
            .expect("serve_ws");
    });
    (port, state, log_rx)
}

/// Connects a fake plugin for `file_key` that models the real plugin queue.
async fn connect_fake_plugin(port: u16, state: &Arc<turbofig::AppState>, file_key: &str) {
    connect_fake_plugin_with(port, state, file_key, false).await;
}

/// `connect_fake_plugin`; with `blocks`, the first job starts (STARTED) and
/// then holds the main thread for good: no reply, no STATUS answer.
async fn connect_fake_plugin_with(
    port: u16,
    state: &Arc<turbofig::AppState>,
    file_key: &str,
    blocks: bool,
) {
    let ws = common::connect_plugin(port, state.token()).await;
    let (mut sink, mut stream) = ws.split();
    sink.send(Tt::Text(
        json!({"type": "FILE_INFO", "fileKey": file_key, "name": file_key}).to_string(),
    ))
    .await
    .expect("send FILE_INFO");
    common::wait_for_file_key(state, file_key, common::WAIT_DEADLINE_MS).await;

    // One writer owns the sink; the reader and the queue runner send to it.
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Value>();
    tokio::spawn(async move {
        while let Some(v) = out_rx.recv().await {
            if sink.send(Tt::Text(v.to_string())).await.is_err() {
                break;
            }
        }
    });

    // The plugin's single FIFO queue.
    let (job_tx, mut job_rx) = mpsc::unbounded_channel::<FakeJob>();
    let runner_out = out_tx.clone();
    let blocked = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let runner_blocked = blocked.clone();
    tokio::spawn(async move {
        while let Some(job) = job_rx.recv().await {
            if blocks {
                let _ = runner_out.send(json!({"type": "STARTED", "requestId": job.id}));
                runner_blocked.store(true, std::sync::atomic::Ordering::SeqCst);
                std::future::pending::<()>().await;
            }
            if tokio::time::Instant::now() >= job.deadline {
                let _ = runner_out.send(json!({
                    "type": "RESULT", "requestId": job.id, "ok": false,
                    "code": "not_started", "error": "expired in the queue"
                }));
                continue;
            }
            let _ = runner_out.send(json!({"type": "STARTED", "requestId": job.id}));
            let began = tokio::time::Instant::now();
            let reply = tokio::select! {
                _ = tokio::time::sleep(job.run) => {
                    let mut ok = json!({"type": "RESULT", "requestId": job.id, "ok": true});
                    for (k, v) in job.fields.as_object().into_iter().flatten() {
                        ok[k] = v.clone();
                    }
                    ok
                }
                _ = tokio::time::sleep_until(job.deadline) => {
                    if job.late {
                        // The job outlives its deadline and ends later.
                        let rest = job.run.saturating_sub(began.elapsed());
                        let out = runner_out.clone();
                        let mut late = json!({
                            "type": "LATE_RESULT", "requestId": job.id, "ok": true
                        });
                        for (k, v) in job.fields.as_object().into_iter().flatten() {
                            late[k] = v.clone();
                        }
                        tokio::spawn(async move {
                            tokio::time::sleep(rest).await;
                            let _ = out.send(late);
                        });
                    }
                    json!({
                        "type": "RESULT", "requestId": job.id, "ok": false,
                        "code": "started_unknown", "error": "job timed out"
                    })
                }
            };
            let _ = runner_out.send(reply);
        }
    });

    tokio::spawn(async move {
        while let Some(Ok(Tt::Text(text))) = stream.next().await {
            let Ok(frame) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            let Some(id) = frame.get("requestId").and_then(Value::as_u64) else {
                continue;
            };
            if blocked.load(std::sync::atomic::Ordering::SeqCst) {
                continue;
            }
            match frame.get("type").and_then(Value::as_str) {
                Some("STATUS") => {
                    let _ = out_tx.send(json!({"type": "RESULT", "requestId": id, "ok": true}));
                }
                Some("EXECUTE") => {
                    let code = frame.get("code").and_then(Value::as_str).unwrap_or("");
                    let ms = frame
                        .get("timeoutMs")
                        .and_then(Value::as_u64)
                        .unwrap_or(30_000);
                    let _ = job_tx.send(FakeJob {
                        id,
                        deadline: tokio::time::Instant::now() + Duration::from_millis(ms),
                        run: run_of(code),
                        fields: json!({"result": token_of(code)}),
                        late: true,
                    });
                }
                // Reads go in the same queue as writes, with a deadline
                // stamped on arrival, like the real plugin (`code.ts`).
                Some("SCREENSHOT") => {
                    let ms = frame
                        .get("timeoutMs")
                        .and_then(Value::as_u64)
                        .unwrap_or(30_000);
                    // `maxDim` is sent only when the caller did not ask for
                    // full resolution.
                    let run = if frame.get("maxDim").is_some() {
                        SHOT_SMALL
                    } else {
                        SHOT_FULL
                    };
                    let _ = job_tx.send(FakeJob {
                        id,
                        deadline: tokio::time::Instant::now() + Duration::from_millis(ms),
                        run,
                        fields: json!({"png": "AAAA", "w": 10, "h": 10}),
                        late: false,
                    });
                }
                Some("GET_SELECTION") => {
                    let ms = frame
                        .get("timeoutMs")
                        .and_then(Value::as_u64)
                        .unwrap_or(30_000);
                    let _ = job_tx.send(FakeJob {
                        id,
                        deadline: tokio::time::Instant::now() + Duration::from_millis(ms),
                        run: SELECTION_READ,
                        fields: json!({"selection": []}),
                        late: false,
                    });
                }
                _ => {}
            }
        }
    });
}

/// What one scenario measured.
#[derive(Default)]
struct Tally {
    ok: usize,
    busy: usize,
    not_started: usize,
    started_unknown: usize,
    other: Vec<Value>,
    wrong_token: usize,
    gave_up: usize,
    /// Wall time from a job's first send to its final reply, in ms.
    job_ms: Vec<u64>,
    /// Per client: (finished jobs, time the last job finished).
    per_client: HashMap<String, (usize, Duration)>,
    /// Per file: the client index of each finished job, in finish order.
    order: HashMap<String, Vec<usize>>,
}

/// A deterministic run time between 10 and 120 ms for job `n` of a client.
fn run_ms(file: usize, client: usize, n: usize) -> u64 {
    10 + ((file * 31 + client * 17 + n * 37) % 111) as u64
}

/// Runs `clients` agents with `jobs` jobs each against every file in `files`.
async fn drive(
    state: &Arc<turbofig::AppState>,
    files: &[String],
    clients: usize,
    jobs: usize,
) -> (Tally, Duration) {
    let tally = Arc::new(Mutex::new(Tally::default()));
    let start = Instant::now();
    let mut tasks = Vec::new();
    for (f, file) in files.iter().enumerate() {
        for c in 0..clients {
            let state = state.clone();
            let tally = tally.clone();
            let file = file.clone();
            tasks.push(tokio::spawn(async move {
                let client = format!("{file}-c{c}");
                for n in 0..jobs {
                    let token = format!("{file}:{c}:{n}");
                    let code = format!("//d={}\nreturn \"{token}\";", run_ms(f, c, n));
                    let first = Instant::now();
                    let ctx = turbofig::CallCtx {
                        client: Some(client.as_str()),
                        ..Default::default()
                    };
                    let mut attempts = 0;
                    loop {
                        attempts += 1;
                        if attempts > MAX_ATTEMPTS {
                            tally.lock().unwrap().gave_up += 1;
                            break;
                        }
                        let v = turbofig::run_execute(&state, &ctx, Some(&file), &code).await;
                        let code_of = v.get("code").and_then(Value::as_str).unwrap_or("");
                        if v["ok"] == json!(true) {
                            let mut t = tally.lock().unwrap();
                            t.ok += 1;
                            if v["result"] != json!(token) {
                                t.wrong_token += 1;
                            }
                            break;
                        }
                        match code_of {
                            "busy" => {
                                tally.lock().unwrap().busy += 1;
                                let wait = v["retryAfterMs"].as_u64().unwrap_or(50);
                                tokio::time::sleep(Duration::from_millis(wait)).await;
                            }
                            "not_started" => {
                                tally.lock().unwrap().not_started += 1;
                            }
                            "started_unknown" => {
                                tally.lock().unwrap().started_unknown += 1;
                                break;
                            }
                            _ => {
                                tally.lock().unwrap().other.push(v);
                                break;
                            }
                        }
                    }
                    let mut t = tally.lock().unwrap();
                    t.job_ms.push(first.elapsed().as_millis() as u64);
                    let e = t
                        .per_client
                        .entry(client.clone())
                        .or_insert((0, Duration::ZERO));
                    e.0 += 1;
                    e.1 = start.elapsed();
                    t.order.entry(file.clone()).or_default().push(c);
                }
            }));
        }
    }
    for t in tasks {
        t.await.expect("client task");
    }
    let wall = start.elapsed();
    let tally = Arc::try_unwrap(tally)
        .ok()
        .expect("all clients done")
        .into_inner()
        .unwrap();
    (tally, wall)
}

fn pct(v: &mut [u64], p: f64) -> u64 {
    if v.is_empty() {
        return 0;
    }
    v.sort_unstable();
    let i = ((v.len() as f64 - 1.0) * p).round() as usize;
    v[i]
}

/// Prints the `SCALE` line for a scenario. Queue and run times come from
/// the job log (one record per attempt that reached the lane).
fn report(
    name: &str,
    tally: &mut Tally,
    wall: Duration,
    log_rx: &mut mpsc::Receiver<turbofig::job_log::JobRecord>,
) {
    let mut queue = Vec::new();
    let mut run = Vec::new();
    while let Ok(rec) = log_rx.try_recv() {
        queue.push(rec.queue_ms);
        run.push(rec.run_ms);
    }
    let finish: Vec<u64> = {
        let mut v: Vec<u64> = tally
            .per_client
            .values()
            .map(|(_, at)| at.as_millis() as u64)
            .collect();
        v.sort_unstable();
        v
    };
    println!(
        "SCALE {name}: ok={} busy={} started_unknown={} not_started={} other={} wall_ms={} \
         job_ms p50={} p95={} max={} queue_ms p50={} max={} run_ms p50={} max={} \
         client_finish_ms first={} last={}",
        tally.ok,
        tally.busy,
        tally.started_unknown,
        tally.not_started,
        tally.other.len(),
        wall.as_millis(),
        pct(&mut tally.job_ms, 0.5),
        pct(&mut tally.job_ms, 0.95),
        pct(&mut tally.job_ms, 1.0),
        pct(&mut queue, 0.5),
        pct(&mut queue, 1.0),
        pct(&mut run, 0.5),
        pct(&mut run, 1.0),
        finish.first().copied().unwrap_or(0),
        finish.last().copied().unwrap_or(0),
    );
}

/// The largest gap between the finished-job counts of a file's clients,
/// measured after each finish while every client still has work.
fn worst_spread(order: &[usize], clients: usize, jobs: usize) -> usize {
    let mut done = vec![0usize; clients];
    let mut worst = 0;
    for &c in order {
        done[c] += 1;
        if done.iter().any(|&d| d >= jobs) {
            break;
        }
        let spread = done.iter().max().unwrap() - done.iter().min().unwrap();
        worst = worst.max(spread);
    }
    worst
}

/// The checks every scenario must pass.
fn assert_sound(
    state: &Arc<turbofig::AppState>,
    tally: &Tally,
    files: &[String],
    clients: usize,
    jobs: usize,
) {
    assert_eq!(
        (tally.busy, tally.not_started, tally.started_unknown),
        (0, 0, 0),
        "busy, not_started and started_unknown must all be 0"
    );
    assert_eq!(tally.ok, files.len() * clients * jobs);
    for f in files {
        let spread = worst_spread(&tally.order[f], clients, jobs);
        assert!(
            spread <= 2,
            "{f}: unfair turns, finished counts {spread} apart"
        );
    }
    assert!(
        tally.other.is_empty(),
        "unexpected replies: {:?}",
        tally.other
    );
    assert_eq!(
        tally.wrong_token, 0,
        "an ok reply carried another job's token"
    );
    assert_eq!(tally.gave_up, 0, "a job never got past busy or not_started");
    let finished: usize = tally.per_client.values().map(|(n, _)| n).sum();
    assert_eq!(
        finished,
        tally.per_client.len() * jobs,
        "every job must end"
    );
    assert_eq!(state.pending_len(), 0, "no pending request may leak");
    for f in files {
        assert!(
            state.list_connections().iter().any(|(_, fk, _)| fk == f),
            "{f} must stay connected"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_file_with_five_agents() {
    let (port, state, mut log_rx) = start_stack(4).await;
    let files = vec!["s1".to_owned()];
    connect_fake_plugin(port, &state, &files[0]).await;
    let (mut tally, wall) = drive(&state, &files, 5, 16).await;
    report("1x5", &mut tally, wall, &mut log_rx);
    assert_sound(&state, &tally, &files, 5, 16);
    // 80 jobs of 10 to 120 ms run one at a time in about 5 s; allow far more.
    assert!(wall < Duration::from_secs(60), "wall {wall:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn twenty_files_with_four_agents_each() {
    let (port, state, mut log_rx) = start_stack(4).await;
    let files: Vec<String> = (0..20).map(|i| format!("f{i:02}")).collect();
    for f in &files {
        connect_fake_plugin(port, &state, f).await;
    }
    let (mut tally, wall) = drive(&state, &files, 4, 12).await;
    report("20x4", &mut tally, wall, &mut log_rx);
    assert_sound(&state, &tally, &files, 4, 12);
    // Files run in parallel: about 3 s of work per file; allow far more.
    assert!(wall < Duration::from_secs(60), "wall {wall:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stalled_file_fails_its_queue_fast_and_never_delays_the_others() {
    let (port, state, mut log_rx) = start_stack(4).await;
    let healthy: Vec<String> = (0..4).map(|i| format!("h{i}")).collect();
    for f in &healthy {
        connect_fake_plugin(port, &state, f).await;
    }
    connect_fake_plugin_with(port, &state, "stuck", true).await;

    // Three agents on the stuck file, one job each, sent a moment apart so
    // the first one holds the slot.
    let start = Instant::now();
    let mut stuck = Vec::new();
    for c in 0..3 {
        let state = state.clone();
        stuck.push(tokio::spawn(async move {
            let client = format!("stuck-c{c}");
            let ctx = turbofig::CallCtx {
                client: Some(client.as_str()),
                ..Default::default()
            };
            let v = turbofig::run_execute(&state, &ctx, Some("stuck"), "return 1;").await;
            (v, start.elapsed())
        }));
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let (mut tally, wall) = drive(&state, &healthy, 3, 8).await;

    let mut codes = Vec::new();
    for t in stuck {
        let (v, at) = t.await.expect("stuck client");
        let code = v["code"].as_str().unwrap_or("").to_owned();
        let reason = v["reason"].as_str().unwrap_or("").to_owned();
        if code == "not_started" {
            assert_eq!(reason, "lane_stalled", "{v}");
            // Run budget 400 ms + probe 500 ms; allow far more on a slow runner.
            assert!(at < Duration::from_secs(10), "stall answer took {at:?}");
        }
        codes.push(code);
    }
    codes.sort();
    assert_eq!(
        codes,
        vec!["not_started", "not_started", "started_unknown"],
        "the running job ends started_unknown; the queue fails lane_stalled"
    );
    let connected = state
        .list_connections()
        .iter()
        .any(|(_, fk, _)| fk == "stuck");
    assert!(connected, "the stuck file stays connected");
    report("stall", &mut tally, wall, &mut log_rx);
    // The healthy files run as if the stuck one did not exist.
    assert_eq!(
        (tally.busy, tally.not_started, tally.started_unknown),
        (0, 0, 0)
    );
    assert_eq!(tally.ok, healthy.len() * 3 * 8);
    assert!(tally.other.is_empty(), "{:?}", tally.other);
}

/// What the readers of the mixed scenario measured.
#[derive(Default)]
struct ReadTally {
    ok: usize,
    busy: usize,
    not_started: usize,
    started_unknown: usize,
    other: Vec<Value>,
    gave_up: usize,
    job_ms: Vec<u64>,
}

/// Runs `shot_agents` screenshot agents (`shots` each; every `full_every`th is
/// full resolution) and `sel_agents` selection agents (`sels` each) on `file`.
/// A read is always safe to retry, so every non-ok reply is resent.
async fn drive_reads(
    state: &Arc<turbofig::AppState>,
    file: &str,
    shot_agents: usize,
    shots: usize,
    sel_agents: usize,
    sels: usize,
    full_every: usize,
) -> ReadTally {
    let tally = Arc::new(Mutex::new(ReadTally::default()));
    let mut tasks = Vec::new();
    for a in 0..(shot_agents + sel_agents) {
        let state = state.clone();
        let tally = tally.clone();
        let file = file.to_owned();
        let is_shot = a < shot_agents;
        let jobs = if is_shot { shots } else { sels };
        tasks.push(tokio::spawn(async move {
            let client = format!("{file}-{}{a}", if is_shot { "shot" } else { "sel" });
            let ctx = turbofig::CallCtx {
                client: Some(client.as_str()),
                ..Default::default()
            };
            for n in 0..jobs {
                let first = Instant::now();
                let mut attempts = 0;
                loop {
                    attempts += 1;
                    if attempts > MAX_ATTEMPTS {
                        tally.lock().unwrap().gave_up += 1;
                        break;
                    }
                    let v = if is_shot {
                        turbofig::run_screenshot(
                            &state,
                            &ctx,
                            Some(&file),
                            1.0,
                            None,
                            "inline",
                            None,
                            800,
                            n % full_every == full_every - 1,
                        )
                        .await
                    } else {
                        turbofig::run_get_selection(&state, &ctx, Some(&file), None, None).await
                    };
                    if v["ok"] == json!(true) {
                        tally.lock().unwrap().ok += 1;
                        break;
                    }
                    match v.get("code").and_then(Value::as_str).unwrap_or("") {
                        "busy" => {
                            tally.lock().unwrap().busy += 1;
                            let wait = v["retryAfterMs"].as_u64().unwrap_or(50);
                            tokio::time::sleep(Duration::from_millis(wait)).await;
                        }
                        "not_started" => tally.lock().unwrap().not_started += 1,
                        "started_unknown" => tally.lock().unwrap().started_unknown += 1,
                        _ => {
                            tally.lock().unwrap().other.push(v);
                            break;
                        }
                    }
                }
                tally
                    .lock()
                    .unwrap()
                    .job_ms
                    .push(first.elapsed().as_millis() as u64);
            }
        }));
    }
    for t in tasks {
        t.await.expect("reader task");
    }
    Arc::try_unwrap(tally)
        .ok()
        .expect("all readers done")
        .into_inner()
        .unwrap()
}

/// Screenshots and selection reads run beside writes on one file. The
/// plugin runs them all in one queue, so this checks that no write loses its
/// run budget behind reads (plan check, finding 1).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_file_with_writes_screenshots_and_selection_reads() {
    // 3 writers, 2 screenshot agents (every third shot full size), 2
    // selection agents.
    run_mixed("mixed", 3, 14, 2, 10, 3, 2, 25).await;
}

/// The same file under a heavy read load: 4 screenshot agents (every second
/// shot full size, about 7 s of a real 30 s budget) and 4 selection agents.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_file_with_writes_and_a_heavy_read_load() {
    run_mixed("mixed-heavy", 3, 14, 4, 10, 2, 4, 25).await;
}

#[allow(clippy::too_many_arguments)]
async fn run_mixed(
    name: &str,
    writers: usize,
    writes: usize,
    shot_agents: usize,
    shots: usize,
    full_every: usize,
    sel_agents: usize,
    sels: usize,
) {
    let (port, state, mut log_rx) = start_stack(4).await;
    let files = vec!["m1".to_owned()];
    connect_fake_plugin(port, &state, &files[0]).await;

    let reads = {
        let state = state.clone();
        let file = files[0].clone();
        tokio::spawn(async move {
            drive_reads(
                &state,
                &file,
                shot_agents,
                shots,
                sel_agents,
                sels,
                full_every,
            )
            .await
        })
    };
    let (mut tally, wall) = drive(&state, &files, writers, writes).await;
    let mut reads = reads.await.expect("readers");

    // Worst wait of a write: its longest queue time in the daemon and its
    // longest time from first send to final reply (resends included).
    let mut worst_write_queue = 0u64;
    let mut worst_read_queue = 0u64;
    let mut records = 0;
    while let Ok(rec) = log_rx.try_recv() {
        records += 1;
        if rec.op == "execute" {
            worst_write_queue = worst_write_queue.max(rec.queue_ms);
        } else {
            worst_read_queue = worst_read_queue.max(rec.queue_ms);
        }
    }
    println!(
        "SCALE {name} writes: ok={} busy={} started_unknown={} not_started={} worst_wait_ms={} \
         worst_queue_ms={} | reads: ok={} busy={} started_unknown={} not_started={} \
         worst_wait_ms={} worst_queue_ms={} | wall_ms={} log_records={records}",
        tally.ok,
        tally.busy,
        tally.started_unknown,
        tally.not_started,
        pct(&mut tally.job_ms, 1.0),
        worst_write_queue,
        reads.ok,
        reads.busy,
        reads.started_unknown,
        reads.not_started,
        pct(&mut reads.job_ms, 1.0),
        worst_read_queue,
        wall.as_millis(),
    );

    // Invariants that must hold however the jobs are routed.
    assert!(tally.other.is_empty(), "write replies: {:?}", tally.other);
    assert!(reads.other.is_empty(), "read replies: {:?}", reads.other);
    assert_eq!(tally.wrong_token, 0, "a write got another job's token");
    assert_eq!(tally.gave_up + reads.gave_up, 0, "a job never succeeded");
    // Every plugin job takes the file's one slot (DECISIONS #60), so the
    // plugin queue never holds two jobs and no job loses its budget behind
    // another: nothing is busy, expired or timed out, for writes and reads.
    assert_eq!(
        (tally.busy, tally.not_started, tally.started_unknown),
        (0, 0, 0),
        "a write was refused or timed out beside reads"
    );
    assert_eq!(tally.ok, writers * writes);
    assert_eq!(
        (reads.busy, reads.not_started, reads.started_unknown),
        (0, 0, 0),
        "a read was refused or timed out beside writes"
    );
    assert_eq!(
        reads.ok,
        shot_agents * shots + sel_agents * sels,
        "every read must end ok (a read is safe to retry)"
    );
    assert_eq!(state.pending_len(), 0, "no pending request may leak");
    assert!(
        state
            .list_connections()
            .iter()
            .any(|(_, fk, _)| fk == &files[0]),
        "the file must stay connected"
    );
}
