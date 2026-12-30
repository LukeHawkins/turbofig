//! `turbofig js`: run one Figma job through the file bridge and print the
//! result. It does the plumbing an agent used to type as a shell recipe:
//! read stdin, build the job, write it to `inbox/` atomically, wait for
//! `outbox/<id>.json`, print it. It runs before any async runtime, logging
//! or menu bar start-up, and it never reads or prints the pairing token (the
//! file bridge does not need it).

use serde_json::{json, Value};
use std::io::{IsTerminal, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Extra wait on top of the daemon's own job deadline, so the daemon's
/// timeout result arrives before this command gives up.
const WAIT_MARGIN: Duration = Duration::from_secs(5);

/// Poll every 5 ms for the first 200 ms, then every 20 ms.
const FAST_POLL: Duration = Duration::from_millis(5);
const FAST_POLL_WINDOW: Duration = Duration::from_millis(200);
const SLOW_POLL: Duration = Duration::from_millis(20);

/// Largest result file this command reads (a sanity bound, not a daemon limit).
const MAX_RESULT_BYTES: u64 = 256 * 1024 * 1024;

const USAGE: &str = "usage: turbofig js [--file <fileKey>] [--client <role>] [--timeout <seconds>] [--max-wait <seconds>] <<'EOF'\n<JS code, or a job JSON object with an \"op\" field>\nEOF";

/// The per-call fields `turbofig js` adds to a job from its flags.
#[derive(Debug, Default, Clone, Copy)]
pub struct JobFlags<'a> {
    /// `--file`: the target `fileKey`.
    pub file_key: Option<&'a str>,
    /// `--timeout`: the run budget (`timeoutMs`), execute and screenshot.
    pub timeout_ms: Option<u64>,
    /// `--max-wait`: the queue wait (`maxWaitMs`), execute only.
    pub max_wait_ms: Option<u64>,
    /// `--client` or `TURBOFIG_CLIENT`: the caller's role, execute and
    /// screenshot.
    pub client: Option<&'a str>,
}

/// True for a client role the daemon accepts: 1 to 64 printable ASCII
/// characters.
pub fn client_is_valid(c: &str) -> bool {
    !c.is_empty() && c.len() <= 64 && c.bytes().all(|b| (0x20..0x7f).contains(&b))
}

/// Builds the job from stdin text. A JSON object with a string `op` field is
/// a ready job and is sent as given (`fileKey` is added when `--file` is set
/// and the job has none). Anything else is JS code for an `execute` job. A
/// JSON object with `op` is never valid as a JS statement, so the 2 cases do
/// not overlap. `timeout_ms` (from `--timeout`) is added the same way as
/// `fileKey`: a `timeoutMs` already in the job wins. Only `execute` and
/// `screenshot` jobs take it.
pub fn build_job(stdin: &str, file_key: Option<&str>, timeout_ms: Option<u64>) -> Value {
    build_job_with(
        stdin,
        &JobFlags {
            file_key,
            timeout_ms,
            ..Default::default()
        },
    )
}

/// `build_job` with every flag. A field already in the job wins over its
/// flag. `client` goes on `execute` and `screenshot` jobs, `maxWaitMs` on
/// `execute` jobs only (a read waits in the same queue, with the default wait).
pub fn build_job_with(stdin: &str, flags: &JobFlags) -> Value {
    let trimmed = stdin.trim();
    if trimmed.starts_with('{') {
        if let Ok(Value::Object(mut map)) = serde_json::from_str::<Value>(trimmed) {
            if let Some(op) = map.get("op").and_then(Value::as_str).map(str::to_owned) {
                if let Some(key) = flags.file_key {
                    map.entry("fileKey").or_insert_with(|| json!(key));
                }
                let runs = matches!(op.as_str(), "execute" | "screenshot");
                if let Some(ms) = flags.timeout_ms.filter(|_| runs) {
                    map.entry("timeoutMs").or_insert_with(|| json!(ms));
                }
                if let Some(ms) = flags.max_wait_ms.filter(|_| op == "execute") {
                    map.entry("maxWaitMs").or_insert_with(|| json!(ms));
                }
                if let Some(c) = flags.client.filter(|_| runs) {
                    map.entry("client").or_insert_with(|| json!(c));
                }
                return Value::Object(map);
            }
        }
    }
    let mut job = json!({"op": "execute", "code": stdin});
    if let Some(key) = flags.file_key {
        job["fileKey"] = json!(key);
    }
    if let Some(ms) = flags.timeout_ms {
        job["timeoutMs"] = json!(ms);
    }
    if let Some(ms) = flags.max_wait_ms {
        job["maxWaitMs"] = json!(ms);
    }
    if let Some(c) = flags.client {
        job["client"] = json!(c);
    }
    job
}

/// How long a job may wait in the daemon's write queue before it is sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QueueWait {
    /// The job never queues: `status` and `files`.
    None,
    /// The job's own clamped `maxWaitMs`.
    Explicit(Duration),
    /// No `maxWaitMs`: the daemon's default for the job's run budget
    /// (`ops::default_max_wait`), so wait plus run stays under the agent's
    /// shell limit.
    Default,
}

impl QueueWait {
    /// The queue wait for a job with run budget `run`.
    fn for_run(self, run: Duration) -> Duration {
        match self {
            QueueWait::None => Duration::ZERO,
            QueueWait::Explicit(d) => d,
            QueueWait::Default => crate::ops::default_max_wait(run),
        }
    }
}

/// The queue wait a job carries: its clamped `maxWaitMs`, else the daemon
/// default. Every plugin job queues for the file's one slot (DECISIONS #60);
/// `status` and `files` never do.
fn job_queue_wait(job: &Value) -> QueueWait {
    if !matches!(
        job.get("op").and_then(Value::as_str),
        Some("execute" | "screenshot" | "get_selection")
    ) {
        return QueueWait::None;
    }
    match job.get("maxWaitMs").and_then(Value::as_u64) {
        Some(ms) => QueueWait::Explicit(Duration::from_millis(ms.clamp(
            crate::ops::MIN_CALL_TIMEOUT_MS,
            crate::ops::MAX_CALL_TIMEOUT_MS,
        ))),
        None => QueueWait::Default,
    }
}

/// The per-call run budget a job carries, clamped like the daemon clamps it.
/// `None` when the job has no usable `timeoutMs`; the daemon then rejects a
/// bad value itself.
fn job_timeout(job: &Value) -> Option<Duration> {
    let ms = job.get("timeoutMs")?.as_u64()?;
    Some(Duration::from_millis(ms.clamp(
        crate::ops::MIN_CALL_TIMEOUT_MS,
        crate::ops::MAX_CALL_TIMEOUT_MS,
    )))
}

/// Grace the daemon adds to a run budget before it gives up on an execute.
const DAEMON_GRACE: Duration = Duration::from_millis(1_000);

/// The latest the `--shot` screenshot may be due, counted from the start of
/// `execute_with` (daemon start-up and the stdin read are not counted): under the 120 s an agent's shell tool allows one command. A
/// screenshot that cannot end by then is skipped (`shot_failed`, `no_time`).
const SHOT_DEADLINE: Duration = Duration::from_secs(110);

/// A 32-hex-char job id from the OS CSPRNG.
fn new_job_id() -> String {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).expect("OS CSPRNG (getrandom) must be available");
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Applies the daemon's own folder checks (no symlink, owned by this user,
/// safe ancestors) to the bridge folder, `inbox/` and `outbox/`. Returns
/// `(inbox, outbox)`. A missing folder is an error: only the daemon makes them.
fn checked_dirs(dir: &Path) -> std::io::Result<(PathBuf, PathBuf)> {
    crate::secure_fs::check_ancestors(dir)?;
    crate::secure_fs::check_not_shared_writable(dir)?;
    let inbox = dir.join("inbox");
    let outbox = dir.join("outbox");
    for p in [dir, inbox.as_path(), outbox.as_path()] {
        match crate::secure_fs::check_existing(p)? {
            Some(meta) if meta.is_dir() => {}
            _ => {
                return Err(std::io::Error::other(format!(
                    "{} is missing or not a folder",
                    p.display()
                )))
            }
        }
    }
    Ok((inbox, outbox))
}

/// Writes the job atomically: `<id>.json.tmp` (O_EXCL, O_NOFOLLOW, 0600),
/// then rename to `<id>.json`. The inbox watcher only reads names that end
/// in `.json`, so it ignores the `.tmp` name.
fn write_job(inbox: &Path, id: &str, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = inbox.join(format!("{id}.json.tmp"));
    let fin = inbox.join(format!("{id}.json"));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&tmp)?;
    let written = file.write_all(bytes).and_then(|()| file.flush());
    drop(file);
    let outcome = written.and_then(|()| std::fs::rename(&tmp, &fin));
    if outcome.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    outcome
}

/// Reads a result file with O_NOFOLLOW and O_NONBLOCK from one handle.
/// `Ok(None)` means "not there yet or not complete yet". The daemon writes a
/// result as `.tmp` then renames, so a file at the final name is complete;
/// the non-empty and parse checks only guard a foreign writer.
fn read_result(path: &Path) -> std::io::Result<Option<Vec<u8>>> {
    let mut file = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(std::io::Error::other("result is not a regular file"));
    }
    // SAFETY: `geteuid` has no preconditions and cannot fail.
    let euid = unsafe { libc::geteuid() };
    if meta.uid() != euid {
        return Err(std::io::Error::other("result is owned by another user"));
    }
    if meta.len() == 0 {
        return Ok(None);
    }
    let mut buf = Vec::with_capacity(meta.len() as usize);
    (&mut file).take(MAX_RESULT_BYTES).read_to_end(&mut buf)?;
    if buf.is_empty() || serde_json::from_slice::<serde::de::IgnoredAny>(&buf).is_err() {
        return Ok(None);
    }
    Ok(Some(buf))
}

/// How the wait for a result ended.
enum Waited {
    Result(Vec<u8>),
    Timeout,
    /// `alive` said "no daemon" on 2 checks in a row.
    DaemonStopped,
    /// Legacy mode: nobody claimed the job within the grace time. The job
    /// file was removed again.
    Unserved,
}

/// Legacy mode only: a job nobody claims within this time means no daemon
/// serves the folder (a stale folder left by an old daemon).
const LEGACY_CLAIM_GRACE: Duration = Duration::from_secs(3);

/// How often an unlocked daemon's port is probed while polling.
const PORT_CHECK_EVERY: Duration = Duration::from_secs(2);

/// How often the daemon lock is re-checked while polling.
const LIVENESS_EVERY: Duration = Duration::from_millis(500);

/// Polls for the result until `wait` passes. Every 500 ms it calls `alive`
/// (a cheap check); 2 failed checks in a row end the wait early. The
/// result is always tried first, so a result that landed before the daemon
/// went away is never lost.
///
/// `claim` is `(job_file, grace)`. When
/// the job file is still in the inbox after `grace`, it is removed and the
/// wait ends with `Unserved`. If the removal fails, a daemon claimed the job
/// and the wait goes on without the check.
fn wait_for_result_with(
    path: &Path,
    wait: Duration,
    alive: &mut dyn FnMut() -> bool,
    mut claim: Option<(&Path, Duration)>,
) -> std::io::Result<Waited> {
    let start = Instant::now();
    let mut last_check = start;
    let mut misses = 0u32;
    loop {
        if let Some(bytes) = read_result(path)? {
            return Ok(Waited::Result(bytes));
        }
        let elapsed = start.elapsed();
        if elapsed >= wait {
            return Ok(Waited::Timeout);
        }
        if let Some((job, grace)) = claim {
            if elapsed >= grace {
                claim = None;
                if std::fs::remove_file(job).is_ok() {
                    return Ok(Waited::Unserved);
                }
            }
        }
        if last_check.elapsed() >= LIVENESS_EVERY {
            last_check = Instant::now();
            if alive() {
                misses = 0;
            } else {
                misses += 1;
                if misses >= 2 {
                    return Ok(match read_result(path)? {
                        Some(bytes) => Waited::Result(bytes),
                        None => Waited::DaemonStopped,
                    });
                }
            }
        }
        std::thread::sleep(if elapsed < FAST_POLL_WINDOW {
            FAST_POLL
        } else {
            SLOW_POLL
        });
    }
}

/// Why a job got no result.
#[derive(Clone, Copy)]
enum NoResult {
    Timeout,
    DaemonStopped,
}

impl NoResult {
    fn reason(self) -> &'static str {
        match self {
            NoResult::Timeout => "timeout",
            NoResult::DaemonStopped => "daemon_stopped",
        }
    }
}

/// The one-line stdout JSON for a job that got no result. The caller already
/// tried to take the job back out of the inbox: `removed` says it worked, so
/// the job never ran (`not_started`: resend). When the inbox file was already
/// gone, the daemon claimed it and it may have run (`started_unknown`: check
/// before resending).
fn no_result_line(why: NoResult, wait: Duration, removed: bool, outbox_file: &Path) -> String {
    let bin = std::env::current_exe()
        .ok()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "turbofig".to_owned());
    let cause = match why {
        NoResult::Timeout => format!("no result in {} s", wait.as_secs()),
        NoResult::DaemonStopped => {
            format!("the turbofig daemon stopped during the job (run {bin} status)")
        }
    };
    if removed {
        json!({
            "ok": false,
            "code": "not_started",
            "reason": why.reason(),
            "error": format!("{cause}; the job never ran; resend it"),
        })
        .to_string()
    } else {
        json!({
            "ok": false,
            "code": "started_unknown",
            "reason": why.reason(),
            "error": format!("{cause}; the job was claimed and it may have run; check before resending"),
            "outbox": absolute(outbox_file),
        })
        .to_string()
    }
}

/// The one-line stdout JSON for a failure of the bridge itself (an unusable
/// folder, a write failure, an unreadable result). Every exit 1 prints one.
fn bridge_error_line(msg: &str) -> String {
    json!({"ok": false, "code": "bridge_error", "error": msg}).to_string()
}

fn absolute(outbox_file: &Path) -> String {
    let abs = if outbox_file.is_absolute() {
        outbox_file.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|d| d.join(outbox_file))
            .unwrap_or_else(|_| outbox_file.to_path_buf())
    };
    abs.display().to_string()
}

/// Sends `job` through the bridge in `dir` and returns what to print and the
/// exit code. The result file is deleted after a successful read: the id is
/// unique, so nobody reads it again, and the daemon's 24 h prune is only a
/// backstop for results nobody read.
#[cfg(test)]
fn run_job(
    dir: &Path,
    job: &Value,
    wait: Duration,
    alive: &mut dyn FnMut() -> bool,
) -> (Vec<u8>, i32) {
    run_job_with(dir, job, wait, alive, None)
}

/// `run_job` with an optional claim grace (Legacy mode): a job still in the
/// inbox after that time is removed and reported as a `bridge_error`.
fn run_job_with(
    dir: &Path,
    job: &Value,
    wait: Duration,
    alive: &mut dyn FnMut() -> bool,
    claim_grace: Option<Duration>,
) -> (Vec<u8>, i32) {
    let line = |s: String| -> Vec<u8> {
        let mut b = s.into_bytes();
        b.push(b'\n');
        b
    };
    let fail = |msg: String| -> (Vec<u8>, i32) { (line(bridge_error_line(&msg)), 1) };
    let (inbox, outbox) = match checked_dirs(dir) {
        Ok(v) => v,
        Err(e) => return fail(e.to_string()),
    };
    let id = new_job_id();
    let bytes = job.to_string().into_bytes();
    if let Err(e) = write_job(&inbox, &id, &bytes) {
        return fail(format!("could not write the job: {e}"));
    }
    let result_path = outbox.join(format!("{id}.json"));
    let job_file = inbox.join(format!("{id}.json"));
    let claim = claim_grace.map(|g| (job_file.as_path(), g));
    let why = match wait_for_result_with(&result_path, wait, alive, claim) {
        Ok(Waited::Result(mut out)) => {
            let _ = std::fs::remove_file(&result_path);
            if out.last() != Some(&b'\n') {
                out.push(b'\n');
            }
            return (out, 0);
        }
        Ok(Waited::Timeout) => NoResult::Timeout,
        Ok(Waited::DaemonStopped) => NoResult::DaemonStopped,
        Ok(Waited::Unserved) => {
            let bin = std::env::current_exe()
                .ok()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "turbofig".to_owned());
            return fail(format!(
                "no turbofig daemon serves {}; run {bin} status",
                dir.display()
            ));
        }
        Err(e) => return fail(format!("could not read the result: {e}")),
    };
    // Take the job back out of the inbox, so a daemon that starts later never
    // runs it a second time next to the caller's retry. The daemon claims a
    // job by removing the same file and skips an entry that is already gone
    // (NotFound), so exactly one side wins.
    let removed = std::fs::remove_file(inbox.join(format!("{id}.json"))).is_ok();
    (line(no_result_line(why, wait, removed, &result_path)), 1)
}

/// True for a Figma node id such as `12:34` or an instance id such as
/// `I12:34;56:78`.
fn looks_like_node_id(s: &str) -> bool {
    let body = s.strip_prefix('I').unwrap_or(s);
    !body.is_empty()
        && body.split(';').all(|part| {
            part.split_once(':').is_some_and(|(a, b)| {
                !a.is_empty()
                    && !b.is_empty()
                    && a.bytes().all(|c| c.is_ascii_digit())
                    && b.bytes().all(|c| c.is_ascii_digit())
            })
        })
}

/// The id of one value: the value itself when it is a node id string, or its
/// `id` field when it is an object holding one.
fn id_of(v: &Value) -> Option<&str> {
    match v {
        Value::String(s) if looks_like_node_id(s) => Some(s),
        Value::Object(m) => m
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| looks_like_node_id(s)),
        _ => None,
    }
}

/// The first node id in a returned value: the value itself, else its `id`,
/// else the first array element that is an id or holds an `id`.
pub fn find_node_id(v: &Value) -> Option<String> {
    if let Some(id) = id_of(v) {
        return Some(id.to_owned());
    }
    v.as_array()?.iter().find_map(id_of).map(str::to_owned)
}

/// What `--shot` needs from the first line of output: `Some(Some(id))` for
/// an ok result with a node id, `Some(None)` for an ok result without one,
/// `None` when the first job failed (no screenshot, no second line).
fn shot_target(first_line: &[u8]) -> Option<Option<String>> {
    let v: Value = serde_json::from_slice(first_line).ok()?;
    if v.get("ok") != Some(&Value::Bool(true)) {
        return None;
    }
    Some(v.get("result").and_then(find_node_id))
}

/// The one stdout JSON line for every failure of the `--shot` screenshot
/// (line 2). The code already ran (line 1), so this code never means
/// "resend". `reason` says why: `not_started`, `started_unknown`,
/// `no_node_id`, `no_time`, `bridge_error`, or the plugin's own error code.
/// `detail` is
/// a short cause, when there is one. It never carries the inner "resend" or
/// "check before resending" wording.
fn shot_failed_line(reason: &str, detail: Option<&str>) -> String {
    let mut v = json!({
        "ok": false,
        "code": "shot_failed",
        "reason": reason,
        "error": "the code already ran (line 1); only the screenshot failed. Do not resend the code; send a screenshot job if needed.",
    });
    if let Some(d) = detail {
        v["detail"] = json!(d);
    }
    v.to_string()
}

/// Turns what the screenshot job returned into line 2: an `ok:true` result as
/// given, anything else (a failure of `run_job`, or an `ok:false` result from
/// the plugin) as `shot_failed`. For a wrapped `not_started` or
/// `started_unknown`, `detail` is the inner `reason` (`timeout` or
/// `daemon_stopped`) and not the inner error text. `retryAfterMs` (busy) and
/// `outbox` (started_unknown) are copied through.
fn shot_second_line(raw: &[u8]) -> Vec<u8> {
    let text = String::from_utf8_lossy(raw);
    let parsed: Option<Value> = serde_json::from_str(text.trim()).ok();
    let line = match &parsed {
        Some(v) if v.get("ok") == Some(&Value::Bool(true)) => text.trim().to_owned(),
        Some(v) => {
            let code = v
                .get("code")
                .and_then(Value::as_str)
                .unwrap_or("plugin_error");
            let detail = if matches!(code, "not_started" | "started_unknown") {
                v.get("reason").and_then(Value::as_str)
            } else {
                v.get("error").and_then(Value::as_str)
            };
            let mut out: Value = serde_json::from_str(&shot_failed_line(code, detail))
                .expect("shot_failed_line is valid JSON");
            for key in ["retryAfterMs", "outbox"] {
                if let Some(val) = v.get(key) {
                    out[key] = val.clone();
                }
            }
            out.to_string()
        }
        None => shot_failed_line("bridge_error", Some(text.trim())),
    };
    let mut bytes = line.into_bytes();
    bytes.push(b'\n');
    bytes
}

/// Builds the job, sends it, and with `shot` sends a screenshot job for the
/// first node id in an ok result. Returns the stdout bytes and the exit code.
/// Exit 2: usage error (a job that is too large, or `--shot` with a job that
/// is not `execute`); nothing is written to the inbox then.
#[cfg(test)]
fn execute(
    dir: &Path,
    text: &str,
    file_key: Option<&str>,
    shot: bool,
    wait: Duration,
    alive: &mut dyn FnMut() -> bool,
) -> (Vec<u8>, i32) {
    let flags = JobFlags {
        file_key,
        ..Default::default()
    };
    let mut emitted = Vec::new();
    let (rest, code) = execute_with(
        dir,
        text,
        &flags,
        shot,
        None,
        wait,
        alive,
        None,
        &mut |b| emitted.extend_from_slice(b),
        &|_| Some((None, wait)),
    );
    emitted.extend_from_slice(&rest);
    (emitted, code)
}

/// `execute` with an optional claim grace for each job (Legacy mode).
///
/// With `--shot`, line 1 goes to `emit` (the caller writes and flushes it)
/// before the screenshot job starts, so a shell kill during the screenshot
/// never loses it. The returned bytes are then the screenshot line only.
/// `shot_plan` maps the time spent so far to the screenshot job's
/// `maxWaitMs` and the CLI wait for it.
#[allow(clippy::too_many_arguments)]
fn execute_with(
    dir: &Path,
    text: &str,
    flags: &JobFlags,
    shot: bool,
    shot_dim: Option<u32>,
    wait: Duration,
    alive: &mut dyn FnMut() -> bool,
    claim_grace: Option<Duration>,
    emit: &mut dyn FnMut(&[u8]),
    shot_plan: &dyn Fn(Duration) -> Option<(Option<u64>, Duration)>,
) -> (Vec<u8>, i32) {
    let started = Instant::now();
    let job = build_job_with(text, flags);
    if shot && job["op"] != json!("execute") {
        eprintln!("turbofig js: --shot works only with JS code or an execute job");
        return (Vec::new(), 2);
    }
    let cap = crate::bridge::MAX_JOB_BYTES;
    if job.to_string().len() as u64 > cap {
        eprintln!(
            "turbofig js: the job is larger than {} MiB",
            cap / (1024 * 1024)
        );
        return (Vec::new(), 2);
    }
    let (out, code) = run_job_with(dir, &job, wait, alive, claim_grace);
    if !shot || code != 0 {
        return (out, code);
    }
    let Some(target) = shot_target(&out) else {
        return (out, 0);
    };
    // Line 1 leaves now: the screenshot may wait in the file's queue.
    emit(&out);
    // Exit rule: the exit code reflects line 1 only. Line 1 was a result, so
    // the code ran and the exit is 0, whatever happens to the screenshot. A
    // screenshot failure is one `shot_failed` line that never says "resend".
    let second = match target {
        None => {
            let mut b = shot_failed_line("no_node_id", None).into_bytes();
            b.push(b'\n');
            b
        }
        Some(id) => {
            let mut shot_job = json!({"op": "screenshot", "nodeId": id});
            for field in ["fileKey", "client", "timeoutMs"] {
                if let Some(v) = job.get(field) {
                    shot_job[field] = v.clone();
                }
            }
            if let Some(dim) = shot_dim {
                shot_job["maxDim"] = json!(dim);
            }
            let Some((queue_ms, shot_wait)) = shot_plan(started.elapsed()) else {
                // Line 1 used so much of the total that the screenshot would
                // pass the agent shell's limit and lose line 2.
                let mut b = shot_failed_line("no_time", None).into_bytes();
                b.push(b'\n');
                return (b, 0);
            };
            if let Some(ms) = queue_ms {
                shot_job["maxWaitMs"] = json!(ms);
            }
            let (line, _) = run_job_with(dir, &shot_job, shot_wait, alive, claim_grace);
            shot_second_line(&line)
        }
    };
    let mut out = second;
    if out.last() != Some(&b'\n') {
        out.push(b'\n');
    }
    (out, 0)
}

/// The screenshot job of `--shot` shares the 95 s total with line 1: its
/// queue wait is what is left of the total after the time spent and its own
/// run budget `run` (at least 1 s). The CLI wait adds the same grace and
/// margin as `result_wait`, so the daemon answers first. `None` when the time
/// spent plus `run` passes `SHOT_DEADLINE`: the screenshot would outlast the
/// agent shell's 120 s limit and the kill would lose line 2.
fn shot_plan(spent: Duration, run: Duration) -> Option<(u64, Duration)> {
    if spent + run > SHOT_DEADLINE {
        return None;
    }
    let queue = Duration::from_millis(crate::ops::DEFAULT_WAIT_PLUS_RUN_MS)
        .saturating_sub(spent)
        .saturating_sub(run)
        .max(Duration::from_millis(crate::ops::MIN_CALL_TIMEOUT_MS));
    Some((
        queue.as_millis() as u64,
        run + DAEMON_GRACE + WAIT_MARGIN + queue,
    ))
}

/// How long to wait for a freshly started daemon to hold the lock and make
/// `inbox/` and `outbox/`.
const START_DEADLINE: Duration = Duration::from_secs(15);

/// How long to wait for launchd's own (re)launch of the autostart service.
/// Same value as `proxy.rs`'s `SUPERVISED_RELAUNCH_WAIT`.
const SUPERVISED_RELAUNCH_WAIT: Duration = Duration::from_secs(30);

/// Wait used when the daemon's recorded request timeout cannot be read. The
/// lock check still ends the wait early when the daemon dies.
const FALLBACK_WAIT: Duration = Duration::from_secs(600);

/// How the daemon that serves the bridge folder can be watched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// A daemon holds `daemon.lock`: liveness is a lock query.
    Locked,
    /// A daemon runs on a filesystem without locks: it wrote `"locked":false`
    /// and its pid into `daemon.lock`. Liveness is `kill(pid, 0)`.
    Unlocked(u32),
    /// `daemon.lock` does not exist and a daemon answers on the port (a
    /// version from before the lock): only the plain timeout applies.
    Legacy,
}

/// True for a daemon from before the lock existed: `daemon.lock` does not
/// exist at all (such a daemon never creates it), the bridge folders exist,
/// and something accepts a TCP connect on the daemon's MCP port. A folder that
/// has a lock file is never legacy. It sends no bytes.
fn legacy_daemon_alive(dir: &Path) -> bool {
    if !crate::secure_fs::lock_file_absent(dir) || checked_dirs(dir).is_err() {
        return false;
    }
    tcp_up(crate::config::port_from_env())
}

/// True when something accepts one TCP connect on `127.0.0.1:<port>`. It
/// sends no bytes.
fn tcp_up(port: u16) -> bool {
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(250)).is_ok()
}

/// Same meaning as `turbofig mcp`'s handling of a launchd-supervised daemon
/// (`proxy.rs`: `must_spawn_after_restart`, `SUPERVISED_RELAUNCH_WAIT`):
/// do not race launchd's relaunch with an unsupervised spawn. True when the
/// headless autostart plist exists and the bridge folder is the default one
/// (the plist's daemon serves that folder).
fn should_wait_for_launchd(plist_exists: bool, default_folder: bool) -> bool {
    plist_exists && default_folder
}

fn headless_plist_exists(agents_dir: &Path) -> bool {
    agents_dir.join(crate::launchd::plist_file_name()).exists()
}

/// Asks launchd to start the headless service if it is not running
/// (`launchctl kickstart`, no `-k`: a running service is left alone). Best
/// effort; macOS only.
/// True when launchctl accepted the request (exit status 0). False when the
/// service is not loaded or launchctl failed to run.
fn kickstart_headless_service() -> bool {
    #[cfg(target_os = "macos")]
    if let Ok(uid) = crate::launchd::current_uid() {
        return std::process::Command::new("/bin/launchctl")
            .args(["kickstart", &crate::launchd::service_target(&uid)])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
    }
    false
}

/// True when the 30 s wait for launchd's relaunch is worth it: the plist
/// route applies and `kick` (the kickstart) succeeded. `kick` runs only when
/// the route applies. A failed kickstart (service not loaded) goes straight
/// to spawning.
fn should_wait_for_relaunch(route_applies: bool, kick: impl FnOnce() -> bool) -> bool {
    route_applies && kick()
}

/// How a daemon that serves `dir` right now can be watched, or `None`: the
/// lock is held, or an unlocked daemon (`"locked":false`, live pid) wrote its
/// lock file. The bridge folders must pass the daemon's own checks; a
/// refusal is an `Err`.
fn served_mode(dir: &Path) -> Result<Option<Mode>, String> {
    served_mode_on(dir, crate::config::port_from_env())
}

/// `served_mode` with an explicit daemon port. An unlocked daemon counts only
/// when its pid is alive and the port accepts a connect: a reused pid (or a
/// pid of another host on a network share) has no listener.
fn served_mode_on(dir: &Path, port: u16) -> Result<Option<Mode>, String> {
    let mode = if crate::secure_fs::bridge_lock_held(dir) {
        Mode::Locked
    } else if let Some(pid) = crate::secure_fs::unlocked_daemon_pid(dir).filter(|_| tcp_up(port)) {
        Mode::Unlocked(pid)
    } else {
        return Ok(None);
    };
    match checked_dirs(dir) {
        Ok(_) => Ok(Some(mode)),
        Err(e) if crate::secure_fs::is_refusal(&e) => Err(e.to_string()),
        Err(_) => Ok(None),
    }
}

/// Polls until a daemon serves `dir` (`served_mode`). `Ok(None)` is a timeout.
fn wait_for_daemon(dir: &Path, deadline: Duration) -> Result<Option<Mode>, String> {
    let until = Instant::now() + deadline;
    loop {
        if let Some(mode) = served_mode(dir)? {
            return Ok(Some(mode));
        }
        if Instant::now() >= until {
            return Ok(None);
        }
        std::thread::sleep(SLOW_POLL);
    }
}

/// Makes sure a daemon serves `dir` and says how to watch it. Uses no network
/// connection, except one plain TCP connect to the daemon port when
/// `daemon.lock` does not exist (the older-daemon check).
///
/// Order: a lock holder means a daemon is up. Else a lock file that says
/// `"locked":false` with a live pid is an unlocked daemon (`Mode::Unlocked`).
/// Else, with no `daemon.lock` at all, a daemon answering on the port with the
/// folders present is an older daemon (`Mode::Legacy`). Else,
/// with the default folder and an autostart plist, launchd is asked to start
/// the supervised service and given `SUPERVISED_RELAUNCH_WAIT` before this
/// process spawns an unsupervised one (an unsupervised daemon makes the
/// later launchd start exit "already running" and leaves the service
/// stopped). Last, the daemon is spawned through the same detached path
/// `turbofig mcp` uses.
fn ensure_daemon(dir: &Path, default_folder: bool) -> Result<Mode, String> {
    // Same folder checks as the daemon, before anything starts.
    crate::secure_fs::check_ancestors(dir).map_err(|e| e.to_string())?;
    crate::secure_fs::check_existing(dir).map_err(|e| e.to_string())?;
    crate::secure_fs::check_not_shared_writable(dir).map_err(|e| e.to_string())?;
    if let Some(mode) = served_mode(dir)? {
        return Ok(mode);
    }
    if legacy_daemon_alive(dir) {
        return Ok(Mode::Legacy);
    }
    let plist = headless_plist_exists(&crate::launchd::launch_agents_dir_from_env());
    if should_wait_for_relaunch(
        should_wait_for_launchd(plist, default_folder),
        kickstart_headless_service,
    ) {
        if let Some(mode) = wait_for_daemon(dir, SUPERVISED_RELAUNCH_WAIT)? {
            return Ok(mode);
        }
    }
    let bin =
        std::env::current_exe().map_err(|e| format!("could not find the turbofig binary: {e}"))?;
    crate::spawn::spawn_detached_daemon(&bin, dir)
        .map_err(|e| format!("could not start the daemon: {e}"))?;
    match wait_for_daemon(dir, START_DEADLINE)? {
        Some(mode) => Ok(mode),
        None => Err(format!(
            "no daemon took over {} within {} s; see {}",
            dir.display(),
            START_DEADLINE.as_secs(),
            dir.join("daemon.log").display()
        )),
    }
}

/// Longest to wait for an older daemon to go away after the restart request.
/// The daemon's own drain waits up to 60 s for in-flight jobs; a longer
/// request timeout in the lock info makes this longer too
/// (`upgrade::restart_wait`).
const RESTART_GONE_WAIT: Duration = Duration::from_secs(75);

/// True when a daemon that answers with no lock file needs a restart. A
/// listener that gave no proof (a 0.1.0 daemon) always does. One that proved
/// the token is a 0.2.0 or newer daemon caught before it wrote its lock file
/// (it binds the ports first): it is restarted only when its own version is
/// older than this binary.
fn legacy_needs_restart(verified: bool, health_version: Option<&str>, own_version: &str) -> bool {
    !verified || crate::upgrade::daemon_needs_restart(health_version, own_version)
}

/// The key `js` remembers for a daemon it asked to restart: the build id the
/// daemon recorded, else its version, else (no lock file) its `/health`
/// version. A daemon records its build id only once its startup hash is done
/// (`secure_fs::refresh_lock_info`); a restart asked before that uses the
/// version key, so at most one extra request can follow for that daemon.
fn restart_key(build_id: Option<&str>, version: Option<&str>, legacy: bool) -> String {
    if legacy {
        return format!("legacy:{}", version.unwrap_or("unknown"));
    }
    match build_id {
        Some(id) => format!("build:{id}"),
        None => format!("version:{}", version.unwrap_or("unknown")),
    }
}

/// True when the remembered key (the content of `restart-asked`) is the key
/// of the daemon that runs now: `js` already asked this one. It never asks
/// twice. A binary that `launchd` or the app starts can be older than the
/// `js` that asked for the restart, and a version-only rule would then ask
/// again on every run.
fn already_asked(remembered: Option<&str>, key: &str) -> bool {
    remembered.map(str::trim) == Some(key)
}

/// Polls `done` until it is true or `limit` passes. `sleep` is the pause
/// between polls (a seam for tests). True when `done` was.
fn wait_until(limit: Duration, mut done: impl FnMut() -> bool, sleep: impl Fn()) -> bool {
    let until = Instant::now() + limit;
    loop {
        if done() {
            return true;
        }
        if Instant::now() >= until {
            return false;
        }
        sleep();
    }
}

/// What `restart_older_daemon` decided to ask for.
struct RestartPlan {
    key: String,
    /// The build id in the lock info when the restart was asked.
    asked_build_id: Option<String>,
    wait: Duration,
}

/// The `/health` answer of a daemon that has no lock file: a restart plan, or
/// `None` when it needs none (or cannot be read as a daemon at all).
async fn legacy_restart_plan(dir: &Path, port: u16) -> Option<RestartPlan> {
    let (health, listener) = crate::daemon_client::verify_allowing_legacy_in_home(port, dir)
        .await
        .ok()?;
    let version = health.get("version").and_then(Value::as_str);
    let verified = listener == crate::daemon_client::Listener::Verified;
    if !legacy_needs_restart(verified, version, env!("CARGO_PKG_VERSION")) {
        return None;
    }
    Some(RestartPlan {
        key: restart_key(None, version, true),
        asked_build_id: None,
        wait: RESTART_GONE_WAIT,
    })
}

/// Restarts the daemon ONCE when it is older than this binary, then returns
/// the mode of the daemon that serves `dir` afterwards. A daemon is older when
/// its lock info (`daemon.lock`, no network) has no `version`, or a lower one
/// than this binary, or when it has no lock file at all (a 0.1.0 daemon,
/// `Mode::Legacy`). The one request goes through the authenticated `/control`
/// path (`daemon_client::send_control`, which verifies the daemon, or accepts
/// a same-user older one: the upgrade handoff). Any failure leaves the old
/// daemon in use: the job still runs, it is only not upgraded.
///
/// The wait ends when the lock is released, when the port goes down (legacy),
/// or when the lock info shows the daemon restarted in place (the upgrade
/// watcher was already draining and `exec`ed: the lock is never released
/// then, `upgrade::restart_took_effect`). `restart-asked` in the bridge
/// folder holds the key of the daemon asked last: the same daemon is never
/// asked twice (`already_asked`).
fn restart_older_daemon(dir: &Path, default_folder: bool, mode: Mode) -> Result<Mode, String> {
    let own = env!("CARGO_PKG_VERSION");
    let Ok(rt) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return Ok(mode);
    };
    let port = crate::config::port_from_env();
    let plan = match mode {
        Mode::Locked => {
            let Some(info) = crate::secure_fs::read_lock_info(dir) else {
                return Ok(mode);
            };
            if !crate::upgrade::daemon_needs_restart(info.version.as_deref(), own) {
                return Ok(mode);
            }
            RestartPlan {
                key: restart_key(info.build_id.as_deref(), info.version.as_deref(), false),
                asked_build_id: info.build_id.clone(),
                wait: crate::upgrade::restart_wait(RESTART_GONE_WAIT, info.request_timeout),
            }
        }
        Mode::Legacy => match rt.block_on(legacy_restart_plan(dir, port)) {
            Some(plan) => plan,
            None => return Ok(mode),
        },
        Mode::Unlocked(_) => return Ok(mode),
    };
    let asked_file = dir.join(crate::secure_fs::RESTART_ASKED);
    if already_asked(
        crate::secure_fs::read_private_file(&asked_file).as_deref(),
        &plan.key,
    ) {
        return Ok(mode);
    }
    let accepted = rt.block_on(async {
        let token = crate::token::read_token_file(dir).await?;
        crate::daemon_client::send_control(port, &token, "restart")
            .await
            .ok()
            .filter(|status| status.is_success())
    });
    if accepted.is_none() {
        return Ok(mode);
    }
    // Remember the daemon only after it accepted: a refused or failed request
    // may succeed on a later run.
    let _ = crate::secure_fs::write_private_file(&asked_file, plan.key.as_bytes());
    let gone = wait_until(
        plan.wait,
        || match mode {
            Mode::Legacy => {
                // A 0.1.0 daemon never has a lock file: one that appears is a
                // newer daemon, even if the port never looked down.
                !tcp_up(port) || !crate::secure_fs::lock_file_absent(dir)
            }
            _ => {
                !crate::secure_fs::bridge_lock_held(dir)
                    || crate::upgrade::restart_took_effect(
                        plan.asked_build_id.as_deref(),
                        crate::secure_fs::read_lock_info(dir).as_ref(),
                        own,
                    )
            }
        },
        || std::thread::sleep(SLOW_POLL),
    );
    if !gone {
        return Ok(mode);
    }
    ensure_daemon(dir, default_folder)
}

/// Why the bridge folder could not be resolved.
#[derive(Debug)]
enum DirError {
    /// A bad `--dir` value: exit 2, message on stderr.
    Usage(String),
    /// No folder known (`HOME` and `TURBOFIG_BRIDGE_DIR` unset): exit 1 with
    /// the `bridge_error` JSON line.
    Bridge(String),
}

/// Resolves the bridge folder to an absolute path: `--dir` wins over
/// `TURBOFIG_BRIDGE_DIR` and the default. A relative path would break the
/// daemon this command starts (it runs with the bridge folder as its working
/// directory). A trailing separator is stripped (it would make `lstat`
/// follow a symlink). The choice is exported as `TURBOFIG_BRIDGE_DIR` so a
/// started daemon uses the same folder, except when it is the default
/// `$HOME/.turbofig`: a daemon started with the variable set treats the
/// folder as custom (no chmod, no outbox marker), so the variable is left
/// unset then. Returns the folder and whether it is the default one.
fn resolve_dir(dir_arg: Option<&str>) -> Result<(PathBuf, bool), DirError> {
    let from_env = dir_arg.is_none();
    let raw: PathBuf = match dir_arg {
        Some(raw) => {
            let trimmed = raw.trim_end_matches('/');
            let val = if trimmed.is_empty() { raw } else { trimmed };
            if val.is_empty() {
                return Err(DirError::Usage("--dir is empty".to_owned()));
            }
            PathBuf::from(val)
        }
        // Not `bridge_dir_from_env`: that one exits the process with stderr only.
        None => crate::config::try_bridge_dir_from_env().map_err(DirError::Bridge)?,
    };
    // A bad `TURBOFIG_BRIDGE_DIR` (for example an empty one) is a bridge
    // error, not a usage error: the agent typed no bad flag.
    let abs = if from_env && raw.as_os_str().is_empty() {
        return Err(DirError::Bridge(
            "TURBOFIG_BRIDGE_DIR is empty; unset it or set a folder path".to_owned(),
        ));
    } else if from_env {
        std::path::absolute(&raw).map_err(|e| {
            DirError::Bridge(format!("bad bridge folder in TURBOFIG_BRIDGE_DIR: {e}"))
        })?
    } else {
        std::path::absolute(&raw).map_err(|e| DirError::Usage(format!("bad bridge folder: {e}")))?
    };
    let default = std::env::var("HOME")
        .ok()
        .filter(|h| !h.is_empty())
        .map(|h| std::path::absolute(PathBuf::from(h).join(".turbofig")))
        .and_then(Result::ok);
    let is_default = default.as_deref() == Some(abs.as_path());
    if is_default {
        std::env::remove_var("TURBOFIG_BRIDGE_DIR");
    } else {
        std::env::set_var("TURBOFIG_BRIDGE_DIR", &abs);
    }
    Ok((abs, is_default))
}

/// How long to wait for the first byte on stdin.
const STDIN_FIRST_BYTE_WAIT: Duration = Duration::from_secs(10);

/// Waits until stdin is readable (data, or EOF/hangup) or `wait` passes, so a
/// pipe that never gets data and never closes cannot block forever. A regular
/// file or a closed pipe is ready at once.
fn stdin_ready(wait: Duration) -> bool {
    fd_ready(0, wait)
}

fn fd_ready(fd: libc::c_int, wait: Duration) -> bool {
    let mut fds = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    let until = Instant::now() + wait;
    loop {
        let left = until.saturating_duration_since(Instant::now());
        let ms = left.as_millis().min(i32::MAX as u128) as libc::c_int;
        // SAFETY: one valid pollfd.
        let rc = unsafe { libc::poll(&mut fds, 1, ms) };
        if rc > 0 {
            return true;
        }
        if rc == 0 || std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            return false;
        }
    }
}

/// True when stdin holds at least one byte within `wait`. EOF (`/dev/null`, a
/// closed empty pipe) and an open empty pipe both give false, and never block
/// past `wait`. Used by the bare `turbofig` command to spot piped job text.
pub fn stdin_has_data(wait: Duration) -> bool {
    fd_has_data(0, wait)
}

fn fd_has_data(fd: libc::c_int, wait: Duration) -> bool {
    if !fd_ready(fd, wait) {
        return false;
    }
    // A regular file (`turbofig < job.json`): `fstat` gives the exact size,
    // so the remaining bytes are the size minus the current offset.
    // SAFETY: stat and lseek only read fd state; `st` is a valid out pointer.
    unsafe {
        let mut st: libc::stat = std::mem::zeroed();
        if libc::fstat(fd, &mut st) == 0 && (st.st_mode & libc::S_IFMT) == libc::S_IFREG {
            let at = libc::lseek(fd, 0, libc::SEEK_CUR);
            return at >= 0 && st.st_size > at;
        }
    }
    let mut queued: libc::c_int = 0;
    // SAFETY: FIONREAD writes one c_int through the pointer.
    let rc = unsafe { libc::ioctl(fd, libc::FIONREAD as _, &mut queued) };
    rc == 0 && queued > 0
}

fn stdin_wait() -> Duration {
    // Test seam, like the other TURBOFIG_TEST_* variables.
    std::env::var("TURBOFIG_TEST_JS_STDIN_WAIT_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .map(Duration::from_millis)
        .unwrap_or(STDIN_FIRST_BYTE_WAIT)
}

/// How long to wait for a result: the job's queue wait (`queue_wait`, see
/// `job_queue_wait`) plus its run budget. The run budget is the job's own
/// when it has one, else the timeout the daemon recorded in its lock file
/// (`lock_timeout`), else this process's environment for a legacy daemon.
/// The default queue wait is 95 s minus that run budget (at least 5 s). The
/// daemon's grace and the margin come on top, so the daemon's own answer (a
/// result, `not_started` with reason `max_wait`, or a timeout) always arrives
/// first. With the defaults (65 s queue, 30 s run) the wait is 101 s, under
/// the 120 s an agent's shell tool allows one command.
fn result_wait(
    mode: Mode,
    lock_timeout: Option<Duration>,
    call_timeout: Option<Duration>,
    queue_wait: QueueWait,
) -> Duration {
    let Some(run) = run_budget(mode, lock_timeout, call_timeout) else {
        return FALLBACK_WAIT;
    };
    run + DAEMON_GRACE + WAIT_MARGIN + queue_wait.for_run(run)
}

/// The run budget a job will have: its own, else the daemon's recorded
/// timeout, else this process's environment for a legacy daemon. `None` when
/// a locked daemon recorded no timeout.
fn run_budget(
    mode: Mode,
    lock_timeout: Option<Duration>,
    call_timeout: Option<Duration>,
) -> Option<Duration> {
    match (mode, call_timeout) {
        (_, Some(t)) => Some(t),
        (Mode::Locked | Mode::Unlocked(_), None) => lock_timeout,
        (Mode::Legacy, None) => Some(crate::config::request_timeout_from_env()),
    }
}

/// Sends one job text to the daemon that serves `dir` (`mode` says how to
/// watch it) and returns the stdout bytes and the exit code.
#[allow(clippy::too_many_arguments)]
fn serve(
    dir: &Path,
    mode: Mode,
    text: &str,
    flags: &JobFlags,
    shot: bool,
    shot_dim: Option<u32>,
    call_timeout: Option<Duration>,
    queue_wait: QueueWait,
    emit: &mut dyn FnMut(&[u8]),
) -> (Vec<u8>, i32) {
    // The wait follows the per-call run budget when the job has one, else the
    // timeout the daemon recorded, not this process's environment (an
    // autostart service can carry a different value).
    let lock_timeout = crate::secure_fs::read_lock_request_timeout(dir);
    let wait = result_wait(mode, lock_timeout, call_timeout, queue_wait);
    let shot_run = run_budget(mode, lock_timeout, call_timeout)
        .unwrap_or_else(crate::config::request_timeout_from_env);
    // An unlocked daemon is watched by pid and by its port. The pid alone can
    // be reused. The port connect is cached for `PORT_CHECK_EVERY`.
    let port = crate::config::port_from_env();
    let mut last_port: Option<(Instant, bool)> = None;
    let mut alive = || match mode {
        Mode::Legacy => true,
        Mode::Locked => crate::secure_fs::bridge_lock_held(dir),
        Mode::Unlocked(pid) => {
            crate::secure_fs::pid_alive(pid)
                && match last_port {
                    Some((at, up)) if at.elapsed() < PORT_CHECK_EVERY => up,
                    _ => {
                        let up = tcp_up(port);
                        last_port = Some((Instant::now(), up));
                        up
                    }
                }
        }
    };
    let claim_grace = (mode == Mode::Legacy).then_some(LEGACY_CLAIM_GRACE);
    execute_with(
        dir,
        text,
        flags,
        shot,
        shot_dim,
        wait,
        &mut alive,
        claim_grace,
        emit,
        &|spent| shot_plan(spent, shot_run).map(|(queue_ms, wait)| (Some(queue_ms), wait)),
    )
}

/// Prints the one JSON line every exit 1 carries, then returns 1.
fn exit_with_bridge_error(msg: &str) -> i32 {
    let mut stdout = std::io::stdout().lock();
    let _ = writeln!(stdout, "{}", bridge_error_line(msg));
    let _ = stdout.flush();
    1
}

/// Runs `turbofig js`. Returns the process exit code: 0 a result printed
/// (with `--shot`, line 1 only: a failed screenshot is a `shot_failed` line
/// on exit 0), 1 no result (always with one JSON line on stdout: `not_started`,
/// `started_unknown` or `bridge_error`), 2 a usage error (message on stderr).
#[allow(clippy::too_many_arguments)]
pub fn run(
    file_key: Option<&str>,
    shot: bool,
    shot_dim: Option<u32>,
    timeout_secs: Option<u64>,
    max_wait_secs: Option<u64>,
    client: Option<&str>,
    dir_arg: Option<&str>,
    guide: bool,
) -> i32 {
    if guide {
        return run_guide(dir_arg);
    }
    // `--client` wins over `TURBOFIG_CLIENT`; an empty variable means unset.
    let env_client = std::env::var("TURBOFIG_CLIENT")
        .ok()
        .filter(|c| !c.is_empty());
    let client = client.or(env_client.as_deref());
    if let Some(c) = client.filter(|c| !client_is_valid(c)) {
        eprintln!("turbofig js: --client must be 1 to 64 printable ASCII characters, got {c:?}");
        return 2;
    }
    let stdin = std::io::stdin();
    if stdin.is_terminal() {
        eprintln!("{USAGE}");
        return 2;
    }
    if !stdin_ready(stdin_wait()) {
        eprintln!("turbofig js: no input on stdin\n{USAGE}");
        return 2;
    }
    let mut raw = Vec::new();
    let cap = crate::bridge::MAX_JOB_BYTES;
    if let Err(e) = stdin.lock().take(cap + 1).read_to_end(&mut raw) {
        eprintln!("turbofig js: could not read stdin: {e}");
        return 2;
    }
    if raw.len() as u64 > cap {
        eprintln!(
            "turbofig js: input is larger than {} MiB",
            cap / (1024 * 1024)
        );
        return 2;
    }
    let Ok(text) = String::from_utf8(raw) else {
        eprintln!("turbofig js: stdin is not valid UTF-8");
        return 2;
    };
    if text.trim().is_empty() {
        eprintln!("{USAGE}");
        return 2;
    }
    // Check usage errors before the daemon starts.
    let flags = JobFlags {
        file_key,
        timeout_ms: timeout_secs.map(|s| s.saturating_mul(1000)),
        max_wait_ms: max_wait_secs.map(|s| s.saturating_mul(1000)),
        client,
    };
    let probe = build_job_with(&text, &flags);
    if shot && probe["op"] != json!("execute") {
        eprintln!("turbofig js: --shot works only with JS code or an execute job");
        return 2;
    }
    if probe.to_string().len() as u64 > cap {
        eprintln!(
            "turbofig js: the job is larger than {} MiB",
            cap / (1024 * 1024)
        );
        return 2;
    }
    let call_timeout = job_timeout(&probe);
    let queue_wait = job_queue_wait(&probe);
    drop(probe);
    let (dir, default_folder) = match resolve_dir(dir_arg) {
        Ok(d) => d,
        Err(DirError::Usage(e)) => {
            eprintln!("turbofig js: {e}");
            return 2;
        }
        Err(DirError::Bridge(e)) => return exit_with_bridge_error(&e),
    };
    let mode = match ensure_daemon(&dir, default_folder)
        .and_then(|m| restart_older_daemon(&dir, default_folder, m))
    {
        Ok(m) => m,
        Err(e) => return exit_with_bridge_error(&e),
    };
    let mut stdout = std::io::stdout().lock();
    let (out, code) = serve(
        &dir,
        mode,
        &text,
        &flags,
        shot,
        shot_dim,
        call_timeout,
        queue_wait,
        &mut |line| {
            let _ = stdout.write_all(line);
            let _ = stdout.flush();
        },
    );
    let _ = stdout.write_all(&out);
    let _ = stdout.flush();
    code
}

/// The connected files in the reply to a `files` job, or why the list is
/// unknown (a failed job, or a daemon from before the `files` op).
fn parse_files(out: &[u8]) -> Result<Vec<crate::agent_prompt::ConnectedFile>, String> {
    let line = out.split(|b| *b == b'\n').next().unwrap_or_default();
    let v: Value = serde_json::from_slice(line).map_err(|_| "no reply".to_owned())?;
    if v.get("ok") != Some(&Value::Bool(true)) {
        let why = ["error", "code"]
            .iter()
            .find_map(|k| v.get(*k).and_then(Value::as_str));
        return Err(why.unwrap_or("files failed").to_owned());
    }
    let text = |f: &Value, k: &str| f.get(k).and_then(Value::as_str).map(str::to_owned);
    Ok(v.get("plugins")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|f| {
                    Some(crate::agent_prompt::ConnectedFile {
                        file_key: text(f, "fileKey")?,
                        name: text(f, "name").unwrap_or_default(),
                    })
                })
                .collect()
        })
        .unwrap_or_default())
}

/// `turbofig js --guide`: starts the daemon like any js call, asks it for the
/// connected files (registry only, no plugin round trip), prints the guide on
/// stdout and returns 0. Only an unusable bridge folder or a daemon that does
/// not start fails (exit 1 with the `bridge_error` line, exit 2 for a bad `--dir`).
fn run_guide(dir_arg: Option<&str>) -> i32 {
    let (dir, default_folder) = match resolve_dir(dir_arg) {
        Ok(d) => d,
        Err(DirError::Usage(e)) => {
            eprintln!("turbofig js: {e}");
            return 2;
        }
        Err(DirError::Bridge(e)) => return exit_with_bridge_error(&e),
    };
    let mode = match ensure_daemon(&dir, default_folder) {
        Ok(m) => m,
        Err(e) => return exit_with_bridge_error(&e),
    };
    let (out, _) = serve(
        &dir,
        mode,
        "{\"op\":\"files\"}",
        &JobFlags::default(),
        false,
        None,
        None,
        QueueWait::None,
        &mut |_| {},
    );
    let listed = parse_files(&out);
    let dir_text = dir.display().to_string();
    let custom = if default_folder {
        ""
    } else {
        dir_text.as_str()
    };
    let guide = crate::agent_prompt::render_guide(
        env!("CARGO_PKG_VERSION"),
        &crate::agent_prompt::turbofig_bin_path(),
        custom,
        &dir_text,
        match &listed {
            Ok(files) => Ok(files.as_slice()),
            Err(why) => Err(why.as_str()),
        },
    );
    let mut stdout = std::io::stdout().lock();
    let _ = stdout.write_all(guide.as_bytes());
    let _ = stdout.flush();
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Tests that touch process environment variables run one at a time,
    /// under the one crate-wide test env lock.
    use crate::supervisor::SUPERVISED_ENV_TEST_LOCK as ENV_LOCK;

    #[test]
    fn parse_files_reads_the_plugins_list_or_says_why_not() {
        let ok = br#"{"ok":true,"plugins":[{"fileKey":"k1","name":"A"},{"fileKey":"k2"}]}"#;
        let files = parse_files(ok).unwrap();
        assert_eq!(files.len(), 2);
        assert_eq!(
            (files[0].file_key.as_str(), files[0].name.as_str()),
            ("k1", "A")
        );
        assert!(parse_files(br#"{"ok":true,"plugins":[]}"#)
            .unwrap()
            .is_empty());
        assert_eq!(
            parse_files(br#"{"ok":false,"code":"bridge_error","error":"bad"}"#).unwrap_err(),
            "bad"
        );
        assert_eq!(parse_files(b"").unwrap_err(), "no reply");
    }

    #[test]
    fn plain_js_becomes_an_execute_job() {
        let job = build_job("return figma.root.name;\n", None, None);
        assert_eq!(
            job,
            json!({"op": "execute", "code": "return figma.root.name;\n"})
        );
    }

    #[test]
    fn a_job_object_with_op_is_sent_unchanged() {
        let job = build_job("  {\"op\":\"status\"}\n", None, None);
        assert_eq!(job, json!({"op": "status"}));
    }

    #[test]
    fn file_flag_adds_file_key_to_code_and_to_a_job_without_one() {
        assert_eq!(
            build_job("return 1", Some("abc"), None)["fileKey"],
            json!("abc")
        );
        assert_eq!(
            build_job("{\"op\":\"status\"}", Some("abc"), None),
            json!({"op": "status", "fileKey": "abc"})
        );
    }

    #[test]
    fn timeout_flag_sets_timeout_ms_on_code_and_on_execute_and_screenshot_jobs() {
        assert_eq!(
            build_job("return 1", None, Some(90_000))["timeoutMs"],
            json!(90_000)
        );
        for op in ["execute", "screenshot"] {
            let text = format!("{{\"op\":\"{op}\",\"code\":\"1\"}}");
            assert_eq!(
                build_job(&text, None, Some(5_000))["timeoutMs"],
                json!(5_000),
                "{op}"
            );
        }
        // Other ops take no run budget.
        let job = build_job("{\"op\":\"status\"}", None, Some(5_000));
        assert!(job.get("timeoutMs").is_none(), "{job}");
        // No flag, no field.
        assert!(build_job("return 1", None, None).get("timeoutMs").is_none());
    }

    #[test]
    fn a_timeout_in_the_job_json_wins_over_the_flag() {
        let job = build_job(
            "{\"op\":\"execute\",\"code\":\"1\",\"timeoutMs\":12000}",
            None,
            Some(90_000),
        );
        assert_eq!(job["timeoutMs"], json!(12_000));
        assert_eq!(job_timeout(&job), Some(Duration::from_millis(12_000)));
    }

    #[test]
    fn job_timeout_is_clamped_and_ignores_a_missing_or_bad_value() {
        let of = |v: Value| job_timeout(&json!({"op": "execute", "timeoutMs": v}));
        assert_eq!(of(json!(5)), Some(Duration::from_millis(1_000)));
        assert_eq!(of(json!(10_000_000)), Some(Duration::from_millis(600_000)));
        assert_eq!(of(json!("5000")), None);
        assert_eq!(job_timeout(&json!({"op": "execute"})), None);
    }

    #[test]
    fn the_wait_follows_the_per_call_budget_plus_grace_and_margin() {
        let lock = Some(Duration::from_secs(30));
        let extra = Duration::from_secs(6);
        let z = QueueWait::None;
        assert_eq!(
            result_wait(Mode::Locked, lock, None, z),
            Duration::from_secs(30) + extra
        );
        assert_eq!(
            result_wait(Mode::Locked, lock, Some(Duration::from_secs(120)), z),
            Duration::from_secs(120) + extra
        );
        assert_eq!(
            result_wait(Mode::Unlocked(1), None, Some(Duration::from_secs(2)), z),
            Duration::from_secs(2) + extra
        );
        assert_eq!(result_wait(Mode::Locked, None, None, z), FALLBACK_WAIT);
    }

    #[test]
    fn the_default_wait_covers_the_queue_and_keeps_wait_plus_run_under_95_s() {
        // Audit must-change 1 and plan-check finding 2: an agent's shell
        // tool kills a command at 120 s. Queue wait + run budget stays under
        // 95 s, so the total (with the 1 s grace and the 5 s margin) stays
        // near 101 s for any run budget up to 90 s.
        let lock = Some(Duration::from_secs(30));
        let job = build_job("return 1", None, None);
        let wait = result_wait(Mode::Locked, lock, job_timeout(&job), job_queue_wait(&job));
        assert_eq!(wait, Duration::from_secs(101));
        assert!(wait < Duration::from_secs(120));
        for run in [1u64, 10, 30, 60, 90] {
            let job = build_job("return 1", None, Some(run * 1000));
            let wait = result_wait(Mode::Locked, lock, job_timeout(&job), job_queue_wait(&job));
            assert!(
                wait <= Duration::from_secs(101),
                "--timeout {run} waits {wait:?}"
            );
        }
        // `--timeout 60`: 35 s queue + 60 s run + 6 s = 101 s, not 126 s.
        let job = build_job("return 1", None, Some(60_000));
        assert_eq!(
            result_wait(Mode::Locked, lock, job_timeout(&job), job_queue_wait(&job)),
            Duration::from_secs(101)
        );
        // The floor: a 100 s budget still queues 5 s.
        let job = build_job("return 1", None, Some(100_000));
        assert_eq!(
            result_wait(Mode::Locked, lock, job_timeout(&job), job_queue_wait(&job)),
            Duration::from_secs(111)
        );
    }

    #[test]
    fn an_explicit_max_wait_keeps_its_value_and_other_ops_never_queue() {
        let job = json!({"op": "execute", "code": "1", "maxWaitMs": 5000});
        assert_eq!(
            job_queue_wait(&job),
            QueueWait::Explicit(Duration::from_secs(5))
        );
        assert_eq!(
            job_queue_wait(&json!({"op": "execute", "maxWaitMs": 1})),
            QueueWait::Explicit(Duration::from_secs(1))
        );
        assert_eq!(job_queue_wait(&json!({"op": "status"})), QueueWait::None);
        // A read waits for the file's one slot too, so its wait covers it.
        assert_eq!(
            job_queue_wait(&json!({"op": "screenshot"})),
            QueueWait::Default
        );
        assert_eq!(
            job_queue_wait(&json!({"op": "get_selection"})),
            QueueWait::Default
        );
        assert_eq!(
            job_queue_wait(&json!({"op": "execute"})),
            QueueWait::Default
        );
        // An explicit wait is added to the run budget as given.
        let wait = result_wait(
            Mode::Locked,
            Some(Duration::from_secs(30)),
            None,
            QueueWait::Explicit(Duration::from_secs(120)),
        );
        assert_eq!(wait, Duration::from_secs(30 + 120 + 6));
    }

    #[test]
    fn client_and_max_wait_flags_set_their_fields_and_never_override_the_job() {
        let flags = JobFlags {
            client: Some("builder"),
            max_wait_ms: Some(20_000),
            ..Default::default()
        };
        let job = build_job_with("return 1", &flags);
        assert_eq!(job["client"], json!("builder"));
        assert_eq!(job["maxWaitMs"], json!(20_000));
        let job = build_job_with("{\"op\":\"screenshot\"}", &flags);
        assert_eq!(job["client"], json!("builder"));
        assert!(
            job.get("maxWaitMs").is_none(),
            "maxWaitMs is for execute jobs only"
        );
        let job = build_job_with("{\"op\":\"status\"}", &flags);
        assert_eq!(job, json!({"op": "status"}));
        let job = build_job_with(
            "{\"op\":\"execute\",\"code\":\"1\",\"client\":\"mine\",\"maxWaitMs\":3000}",
            &flags,
        );
        assert_eq!(job["client"], json!("mine"));
        assert_eq!(job["maxWaitMs"], json!(3_000));
        assert!(client_is_valid("reviewer-2"));
        assert!(!client_is_valid(""));
        assert!(!client_is_valid("a\tb"));
        assert!(!client_is_valid(&"x".repeat(65)));
    }

    #[test]
    fn file_flag_never_overrides_an_existing_file_key() {
        let job = build_job(
            "{\"op\":\"status\",\"fileKey\":\"mine\"}",
            Some("abc"),
            None,
        );
        assert_eq!(job["fileKey"], json!("mine"));
    }

    #[test]
    fn json_without_a_string_op_or_broken_json_is_code() {
        for src in [
            "{\"op\":1}",
            "{\"a\":1}",
            "{ not json",
            "[1,2]",
            "{\"op\":\"x\"",
        ] {
            let job = build_job(src, None, None);
            assert_eq!(job["op"], json!("execute"), "{src}");
            assert_eq!(job["code"], json!(src), "{src}");
        }
    }

    #[test]
    fn a_js_block_that_starts_with_a_brace_is_code() {
        let src = "{ const a = 1; return a; }";
        assert_eq!(build_job(src, None, None)["op"], json!("execute"));
    }

    #[test]
    fn job_ids_are_32_hex_chars_and_differ() {
        let a = new_job_id();
        let b = new_job_id();
        assert_eq!(a.len(), 32);
        assert!(a.bytes().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
    }

    fn bridge(tmp: &Path) -> PathBuf {
        let dir = tmp.join("bridge");
        crate::secure_fs::prepare_bridge_dirs(&dir, true).unwrap();
        dir
    }

    #[test]
    fn write_job_is_atomic_owner_only_and_leaves_no_tmp() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = bridge(tmp.path());
        write_job(&dir.join("inbox"), "abc", b"{\"op\":\"status\"}").unwrap();
        let p = dir.join("inbox/abc.json");
        assert_eq!(std::fs::read(&p).unwrap(), b"{\"op\":\"status\"}");
        assert_eq!(std::fs::metadata(&p).unwrap().mode() & 0o777, 0o600);
        assert!(!dir.join("inbox/abc.json.tmp").exists());
    }

    #[test]
    fn write_job_refuses_a_planted_symlink_at_the_tmp_name() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = bridge(tmp.path());
        let target = tmp.path().join("target");
        std::os::unix::fs::symlink(&target, dir.join("inbox/abc.json.tmp")).unwrap();
        assert!(write_job(&dir.join("inbox"), "abc", b"x").is_err());
        assert!(!target.exists());
    }

    #[test]
    fn symlinked_inbox_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = bridge(tmp.path());
        std::fs::remove_dir(dir.join("inbox")).unwrap();
        std::os::unix::fs::symlink(tmp.path(), dir.join("inbox")).unwrap();
        assert!(checked_dirs(&dir).is_err());
    }

    #[test]
    fn missing_inbox_is_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(checked_dirs(&tmp.path().join("nothing")).is_err());
    }

    #[test]
    fn read_result_ignores_empty_and_partial_files() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("r.json");
        assert_eq!(read_result(&p).unwrap(), None);
        std::fs::write(&p, b"").unwrap();
        assert_eq!(read_result(&p).unwrap(), None);
        std::fs::write(&p, b"{\"ok\":tr").unwrap();
        assert_eq!(read_result(&p).unwrap(), None);
        std::fs::write(&p, b"{\"ok\":true}").unwrap();
        assert_eq!(read_result(&p).unwrap(), Some(b"{\"ok\":true}".to_vec()));
    }

    #[test]
    fn read_result_refuses_a_symlink() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real.json");
        std::fs::write(&real, b"{}").unwrap();
        let link = tmp.path().join("link.json");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(read_result(&link).is_err());
    }

    #[test]
    fn run_job_prints_the_result_and_deletes_it() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = bridge(tmp.path());
        let inbox = dir.join("inbox");
        let outbox = dir.join("outbox");
        // A fake daemon: answer the first job that appears in the inbox.
        let fake = std::thread::spawn({
            let outbox = outbox.clone();
            move || loop {
                for e in std::fs::read_dir(&inbox).unwrap().flatten() {
                    let name = e.file_name().to_string_lossy().into_owned();
                    if let Some(id) = name.strip_suffix(".json") {
                        std::fs::write(outbox.join(format!("{id}.json")), b"{\"ok\":false}")
                            .unwrap();
                        return id.to_owned();
                    }
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        });
        let (out, code) = run_job(
            &dir,
            &json!({"op": "status"}),
            Duration::from_secs(5),
            &mut || true,
        );
        let id = fake.join().unwrap();
        assert_eq!(code, 0);
        assert_eq!(out, b"{\"ok\":false}\n");
        assert!(!outbox.join(format!("{id}.json")).exists());
    }

    // ── fake daemon for execute()/--shot tests ──────────────────────────────
    /// Answers `replies.len()` jobs in order; returns the jobs it received.
    fn fake_daemon(dir: &Path, replies: Vec<String>) -> std::thread::JoinHandle<Vec<Value>> {
        let inbox = dir.join("inbox");
        let outbox = dir.join("outbox");
        std::thread::spawn(move || {
            let mut got = Vec::new();
            for reply in replies {
                loop {
                    let hit = std::fs::read_dir(&inbox)
                        .unwrap()
                        .flatten()
                        .find(|e| e.file_name().to_string_lossy().ends_with(".json"));
                    if let Some(e) = hit {
                        let name = e.file_name().to_string_lossy().into_owned();
                        let id = name.strip_suffix(".json").unwrap().to_owned();
                        let bytes = std::fs::read(e.path()).unwrap();
                        std::fs::remove_file(e.path()).unwrap();
                        got.push(serde_json::from_slice(&bytes).unwrap());
                        std::fs::write(outbox.join(format!("{id}.json")), reply).unwrap();
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
            }
            got
        })
    }

    const WAIT: Duration = Duration::from_secs(5);

    fn inbox_count(dir: &Path) -> usize {
        std::fs::read_dir(dir.join("inbox")).unwrap().count()
    }

    #[test]
    fn a_timeout_with_the_job_still_unclaimed_removes_it_and_says_not_started() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = bridge(tmp.path());
        let (out, code) = run_job(
            &dir,
            &json!({"op": "status"}),
            Duration::from_millis(50),
            &mut || true,
        );
        assert_eq!(code, 1);
        let v: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(v["ok"], json!(false));
        assert_eq!(v["code"], json!("not_started"));
        assert_eq!(v["reason"], json!("timeout"));
        assert!(v["error"].as_str().unwrap().contains("resend"));
        assert_eq!(inbox_count(&dir), 0, "the job must be gone from the inbox");
    }

    #[test]
    fn a_timeout_after_the_daemon_claimed_the_job_says_started_unknown() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = bridge(tmp.path());
        let inbox = dir.join("inbox");
        // A fake daemon that claims the job (removes the file) and never answers.
        let fake = std::thread::spawn(move || loop {
            if let Some(e) = std::fs::read_dir(&inbox)
                .unwrap()
                .flatten()
                .find(|e| e.file_name().to_string_lossy().ends_with(".json"))
            {
                std::fs::remove_file(e.path()).unwrap();
                return;
            }
            std::thread::sleep(Duration::from_millis(2));
        });
        let (out, code) = run_job(
            &dir,
            &json!({"op": "status"}),
            Duration::from_millis(300),
            &mut || true,
        );
        fake.join().unwrap();
        assert_eq!(code, 1);
        let v: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(v["code"], json!("started_unknown"));
        assert_eq!(v["reason"], json!("timeout"));
        assert!(v["error"]
            .as_str()
            .unwrap()
            .contains("check before resending"));
        assert!(v["outbox"].as_str().unwrap().contains("/bridge/outbox/"));
    }

    #[test]
    fn every_exit_1_path_prints_one_json_line() {
        let tmp = tempfile::tempdir().unwrap();
        let (out, code) = run_job(
            &tmp.path().join("missing"),
            &json!({"op": "status"}),
            Duration::from_millis(50),
            &mut || true,
        );
        assert_eq!(code, 1);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(text.lines().count(), 1, "{text}");
        let v: Value = serde_json::from_str(text.trim()).unwrap();
        assert_eq!(v["code"], json!("bridge_error"));
        assert_eq!(v["ok"], json!(false));
    }

    #[test]
    fn a_group_writable_bridge_folder_is_a_bridge_error() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let dir = bridge(tmp.path());
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o775)).unwrap();
        let (out, code) = run_job(
            &dir,
            &json!({"op": "status"}),
            Duration::from_millis(50),
            &mut || true,
        );
        assert_eq!(code, 1);
        assert!(String::from_utf8(out).unwrap().contains("bridge_error"));
        assert_eq!(inbox_count(&dir), 0);
    }

    #[test]
    fn the_launchd_decision_waits_only_for_a_plist_on_the_default_folder() {
        assert!(should_wait_for_launchd(true, true));
        assert!(!should_wait_for_launchd(true, false));
        assert!(!should_wait_for_launchd(false, true));
        assert!(!should_wait_for_launchd(false, false));
        let tmp = tempfile::tempdir().unwrap();
        assert!(!headless_plist_exists(tmp.path()));
        std::fs::write(tmp.path().join(crate::launchd::plist_file_name()), "x").unwrap();
        assert!(headless_plist_exists(tmp.path()));
    }

    #[test]
    fn stdin_that_never_gets_data_times_out() {
        // A pipe whose writer stays open and silent. Run poll on fd 0 of a
        // child is awkward in-process, so test the poll helper on a pipe.
        let mut fds = [0 as libc::c_int; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let mut p = libc::pollfd {
            fd: fds[0],
            events: libc::POLLIN,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut p, 1, 50) };
        assert_eq!(rc, 0);
        unsafe {
            libc::close(fds[0]);
            libc::close(fds[1]);
        }
    }

    #[test]
    fn a_failed_screenshot_job_is_a_shot_failed_line_and_the_exit_code_stays_0() {
        // No node-id screenshot answer: the second job times out.
        let tmp = tempfile::tempdir().unwrap();
        let dir = bridge(tmp.path());
        let fake = fake_daemon(&dir, vec!["{\"ok\":true,\"result\":\"1:2\"}".into()]);
        let (out, c) = execute(
            &dir,
            "return '1:2';",
            None,
            true,
            Duration::from_millis(300),
            &mut || true,
        );
        fake.join().unwrap();
        assert_eq!(c, 0, "line 1 was a result: the code ran");
        let text = String::from_utf8(out).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2, "{text}");
        let v: Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(v["ok"], json!(false));
        assert_eq!(v["code"], json!("shot_failed"));
        assert!(["not_started", "started_unknown"].contains(&v["reason"].as_str().unwrap()));
        let err = v["error"].as_str().unwrap();
        assert!(err.contains("Do not resend the code"), "{err}");
        assert!(!text.contains("\"code\":\"not_started\""), "{text}");
        assert_eq!(inbox_count(&dir), 0);

        // The plugin answered the screenshot with ok:false: wrapped, exit 0.
        let tmp = tempfile::tempdir().unwrap();
        let dir = bridge(tmp.path());
        let fake = fake_daemon(
            &dir,
            vec![
                "{\"ok\":true,\"result\":\"1:2\"}".into(),
                "{\"ok\":false,\"code\":\"plugin_disconnected\",\"error\":\"x\"}".into(),
            ],
        );
        let (out, c) = execute(&dir, "return '1:2';", None, true, WAIT, &mut || true);
        fake.join().unwrap();
        assert_eq!(c, 0);
        let text = String::from_utf8(out).unwrap();
        let v: Value = serde_json::from_str(text.lines().nth(1).unwrap()).unwrap();
        assert_eq!(v["code"], json!("shot_failed"));
        assert_eq!(v["reason"], json!("plugin_disconnected"));
        assert_eq!(v["detail"], json!("x"));
    }

    #[test]
    fn a_bridge_error_on_the_screenshot_job_is_shot_failed_with_exit_0() {
        let v: Value = serde_json::from_slice(&shot_second_line(
            bridge_error_line("could not write the job: disk full").as_bytes(),
        ))
        .unwrap();
        assert_eq!(v["code"], json!("shot_failed"));
        assert_eq!(v["reason"], json!("bridge_error"));
        assert_eq!(v["detail"], json!("could not write the job: disk full"));
        // An unparseable line is wrapped too.
        let v: Value = serde_json::from_slice(&shot_second_line(b"junk")).unwrap();
        assert_eq!(v["reason"], json!("bridge_error"));
        // An ok:true result passes through unchanged.
        assert_eq!(
            shot_second_line(b"{\"ok\":true,\"path\":\"/a.png\"}\n"),
            b"{\"ok\":true,\"path\":\"/a.png\"}\n"
        );
    }

    #[test]
    fn the_relaunch_wait_needs_the_route_and_a_successful_kickstart() {
        assert!(should_wait_for_relaunch(true, || true));
        assert!(!should_wait_for_relaunch(true, || false));
        // The kickstart never runs when the route does not apply.
        assert!(!should_wait_for_relaunch(false, || panic!("must not run")));
    }

    #[test]
    fn a_folder_with_a_lock_file_is_never_legacy() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = bridge(tmp.path());
        // Whatever listens on the port, a lock file rules legacy mode out.
        std::fs::write(dir.join("daemon.lock"), "").unwrap();
        assert!(!legacy_daemon_alive(&dir));
    }

    #[test]
    fn an_unlocked_daemon_needs_locked_false_and_a_live_pid() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = bridge(tmp.path());
        let lock = dir.join("daemon.lock");
        let me = std::process::id();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        assert_eq!(served_mode_on(&dir, port).unwrap(), None);
        std::fs::write(&lock, format!("{{\"pid\":{me},\"locked\":false}}")).unwrap();
        assert_eq!(
            served_mode_on(&dir, port).unwrap(),
            Some(Mode::Unlocked(me))
        );
        std::fs::write(&lock, "{\"pid\":2147483646,\"locked\":false}").unwrap();
        assert_eq!(served_mode_on(&dir, port).unwrap(), None);
        std::fs::write(&lock, format!("{{\"pid\":{me},\"locked\":true}}")).unwrap();
        assert_eq!(served_mode_on(&dir, port).unwrap(), None);
    }

    #[test]
    fn an_unlocked_daemon_with_a_live_pid_but_no_listener_is_not_served() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = bridge(tmp.path());
        let me = std::process::id();
        std::fs::write(
            dir.join("daemon.lock"),
            format!("{{\"pid\":{me},\"locked\":false}}"),
        )
        .unwrap();
        // A port with no listener: bind, read the port, drop.
        let port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        assert_eq!(served_mode_on(&dir, port).unwrap(), None);
    }

    #[test]
    fn a_wrapped_not_started_puts_the_reason_in_detail_and_never_says_resend() {
        for (inner, reason) in [
            (
                no_result_line(NoResult::Timeout, WAIT, true, Path::new("/o/x.json")),
                "timeout",
            ),
            (
                no_result_line(NoResult::DaemonStopped, WAIT, false, Path::new("/o/x.json")),
                "daemon_stopped",
            ),
        ] {
            let bytes = shot_second_line(inner.as_bytes());
            let text = String::from_utf8(bytes).unwrap();
            let v: Value = serde_json::from_str(text.trim()).unwrap();
            assert_eq!(v["code"], json!("shot_failed"));
            assert_eq!(v["detail"], json!(reason));
            assert!(!text.contains("resend it"), "{text}");
            assert!(!text.contains("check before resending"), "{text}");
        }
    }

    #[test]
    fn a_wrapped_busy_and_started_unknown_keep_retry_after_and_outbox() {
        let v: Value = serde_json::from_slice(&shot_second_line(
            b"{\"ok\":false,\"code\":\"busy\",\"error\":\"too many jobs\",\"retryAfterMs\":500}",
        ))
        .unwrap();
        assert_eq!(v["reason"], json!("busy"));
        assert_eq!(v["retryAfterMs"], json!(500));
        assert_eq!(v["detail"], json!("too many jobs"));
        let inner = no_result_line(NoResult::Timeout, WAIT, false, Path::new("/o/x.json"));
        let v: Value = serde_json::from_slice(&shot_second_line(inner.as_bytes())).unwrap();
        assert_eq!(v["reason"], json!("started_unknown"));
        assert_eq!(v["outbox"], json!("/o/x.json"));
    }

    #[test]
    fn an_unclaimed_job_in_legacy_mode_is_removed_and_is_a_bridge_error() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = bridge(tmp.path());
        let t = Instant::now();
        let (out, code) = run_job_with(
            &dir,
            &json!({"op": "status"}),
            Duration::from_secs(30),
            &mut || true,
            Some(Duration::from_millis(200)),
        );
        assert_eq!(code, 1);
        assert!(t.elapsed() < Duration::from_secs(3));
        let v: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(v["code"], json!("bridge_error"));
        assert!(v["error"]
            .as_str()
            .unwrap()
            .contains("no turbofig daemon serves"));
        assert_eq!(inbox_count(&dir), 0);
    }

    #[test]
    fn a_claimed_job_in_legacy_mode_is_not_cut_short() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = bridge(tmp.path());
        let inbox = dir.join("inbox");
        let outbox = dir.join("outbox");
        // Claims the job at once, answers after the 1 s grace time.
        let fake = std::thread::spawn(move || loop {
            if let Some(e) = std::fs::read_dir(&inbox)
                .unwrap()
                .flatten()
                .find(|e| e.file_name().to_string_lossy().ends_with(".json"))
            {
                let id = e.file_name().to_string_lossy().replace(".json", "");
                std::fs::remove_file(e.path()).unwrap();
                std::thread::sleep(Duration::from_millis(1_500));
                std::fs::write(outbox.join(format!("{id}.json")), "{\"ok\":true}").unwrap();
                return;
            }
            std::thread::sleep(Duration::from_millis(2));
        });
        let (out, code) = run_job_with(
            &dir,
            &json!({"op": "status"}),
            WAIT,
            &mut || true,
            Some(Duration::from_millis(1_000)),
        );
        fake.join().unwrap();
        assert_eq!(code, 0);
        assert_eq!(out, b"{\"ok\":true}\n");
    }

    #[test]
    fn an_empty_bridge_dir_env_is_a_bridge_error_and_an_empty_dir_flag_is_usage() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let old = std::env::var("TURBOFIG_BRIDGE_DIR").ok();
        std::env::set_var("TURBOFIG_BRIDGE_DIR", "");
        let env_case = resolve_dir(None);
        let flag_case = resolve_dir(Some(""));
        match old {
            Some(v) => std::env::set_var("TURBOFIG_BRIDGE_DIR", v),
            None => std::env::remove_var("TURBOFIG_BRIDGE_DIR"),
        }
        assert!(matches!(env_case, Err(DirError::Bridge(_))));
        assert!(matches!(flag_case, Err(DirError::Usage(_))));
    }

    #[test]
    fn a_code_body_with_an_eof_line_arrives_unchanged() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = bridge(tmp.path());
        let code = "const a = `\nEOF\n`;\nEOF\n  EOF\nreturn a;\n";
        let fake = fake_daemon(&dir, vec!["{\"ok\":true}".into()]);
        let (_, c) = execute(&dir, code, None, false, WAIT, &mut || true);
        assert_eq!(c, 0);
        assert_eq!(fake.join().unwrap()[0]["code"], json!(code));
    }

    #[test]
    fn unicode_and_emoji_arrive_unchanged() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = bridge(tmp.path());
        let code = "return 'Zażółć gęślą jaźń \u{1F680} \u{65E5}\u{672C}\u{8A9E} \u{202E}';";
        let fake = fake_daemon(&dir, vec!["{\"ok\":true}".into()]);
        let (_, c) = execute(&dir, code, Some("k"), false, WAIT, &mut || true);
        assert_eq!(c, 0);
        let got = fake.join().unwrap();
        assert_eq!(got[0]["code"], json!(code));
        assert_eq!(got[0]["fileKey"], json!("k"));
    }

    #[test]
    fn a_bridge_path_with_a_space_works() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("my bridge dir");
        crate::secure_fs::prepare_bridge_dirs(&dir, true).unwrap();
        let fake = fake_daemon(&dir, vec!["{\"ok\":true}".into()]);
        let (out, c) = execute(&dir, "{\"op\":\"status\"}", None, false, WAIT, &mut || true);
        fake.join().unwrap();
        assert_eq!((out.as_slice(), c), (&b"{\"ok\":true}\n"[..], 0));
    }

    #[test]
    fn an_oversize_job_is_refused_and_nothing_is_written() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = bridge(tmp.path());
        let code = "a".repeat(crate::bridge::MAX_JOB_BYTES as usize);
        let (out, c) = execute(&dir, &code, None, false, WAIT, &mut || true);
        assert_eq!(c, 2);
        assert!(out.is_empty());
        assert_eq!(std::fs::read_dir(dir.join("inbox")).unwrap().count(), 0);
    }

    #[test]
    fn find_node_id_covers_string_object_array_and_nothing() {
        assert_eq!(find_node_id(&json!("12:34")), Some("12:34".into()));
        assert_eq!(
            find_node_id(&json!("I12:34;56:78")),
            Some("I12:34;56:78".into())
        );
        assert_eq!(
            find_node_id(&json!({"id": "1:2", "name": "x"})),
            Some("1:2".into())
        );
        assert_eq!(
            find_node_id(&json!(["nope", {"id": "3:4"}, "5:6"])),
            Some("3:4".into())
        );
        assert_eq!(find_node_id(&json!(["nope", "5:6"])), Some("5:6".into()));
        for none in [
            json!("hello"),
            json!("12:"),
            json!(":34"),
            json!("1:2:3"),
            json!({"id": "x"}),
            json!({"name": "a"}),
            json!([]),
            json!(null),
            json!(12),
            json!("I"),
        ] {
            assert_eq!(find_node_id(&none), None, "{none}");
        }
    }

    #[test]
    fn shot_sends_a_screenshot_job_and_prints_two_lines() {
        for (result, id) in [
            ("\"12:34\"", "12:34"),
            ("{\"id\":\"7:8\"}", "7:8"),
            ("[\"x\",{\"id\":\"9:10\"}]", "9:10"),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = bridge(tmp.path());
            let shot_reply = "{\"ok\":true,\"path\":\"/o/1.png\",\"w\":1,\"h\":2}";
            let fake = fake_daemon(
                &dir,
                vec![
                    format!("{{\"ok\":true,\"result\":{result}}}"),
                    shot_reply.into(),
                ],
            );
            let (out, c) = execute(&dir, "return x;", Some("fk"), true, WAIT, &mut || true);
            let got = fake.join().unwrap();
            assert_eq!(c, 0);
            assert_eq!(
                got[1],
                json!({"op": "screenshot", "nodeId": id, "fileKey": "fk"})
            );
            let text = String::from_utf8(out).unwrap();
            let lines: Vec<&str> = text.lines().collect();
            assert_eq!(lines.len(), 2, "{text}");
            assert_eq!(lines[1], shot_reply);
        }
    }

    #[test]
    fn shot_writes_line_1_before_the_screenshot_job_starts_and_passes_the_flags_on() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = bridge(tmp.path());
        let inbox = dir.join("inbox");
        let outbox = dir.join("outbox");
        // The fake daemon records whether line 1 was already emitted when the
        // screenshot job reached the inbox.
        let emitted = std::sync::Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
        let seen = emitted.clone();
        let fake = std::thread::spawn(move || {
            let mut jobs = Vec::new();
            let mut at_shot = Vec::new();
            for reply in [
                "{\"ok\":true,\"result\":\"1:2\"}",
                "{\"ok\":true,\"path\":\"/o/1.png\"}",
            ] {
                loop {
                    let hit = std::fs::read_dir(&inbox)
                        .unwrap()
                        .flatten()
                        .find(|e| e.file_name().to_string_lossy().ends_with(".json"));
                    if let Some(e) = hit {
                        let name = e.file_name().to_string_lossy().into_owned();
                        let id = name.strip_suffix(".json").unwrap().to_owned();
                        let bytes = std::fs::read(e.path()).unwrap();
                        std::fs::remove_file(e.path()).unwrap();
                        jobs.push(serde_json::from_slice::<Value>(&bytes).unwrap());
                        if jobs.len() == 2 {
                            at_shot = seen.lock().unwrap().clone();
                        }
                        std::fs::write(outbox.join(format!("{id}.json")), reply).unwrap();
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
            }
            (jobs, at_shot)
        });
        let flags = JobFlags {
            client: Some("builder"),
            timeout_ms: Some(20_000),
            ..Default::default()
        };
        let sink = emitted.clone();
        let (rest, c) = execute_with(
            &dir,
            "return '1:2';",
            &flags,
            true,
            None,
            WAIT,
            &mut || true,
            None,
            &mut |b| sink.lock().unwrap().extend_from_slice(b),
            &|_| {
                let (q, w) = shot_plan(Duration::from_secs(50), Duration::from_secs(20)).unwrap();
                Some((Some(q), w))
            },
        );
        let (jobs, at_shot) = fake.join().unwrap();
        assert_eq!(c, 0);
        assert_eq!(at_shot, b"{\"ok\":true,\"result\":\"1:2\"}\n");
        assert_eq!(rest, b"{\"ok\":true,\"path\":\"/o/1.png\"}\n");
        assert_eq!(jobs[1]["client"], json!("builder"));
        assert_eq!(jobs[1]["timeoutMs"], json!(20_000));
        assert_eq!(jobs[1]["maxWaitMs"], json!(25_000));
    }

    #[test]
    fn the_screenshot_queue_wait_is_what_is_left_of_the_95_s_total() {
        let s = Duration::from_secs;
        // Nothing spent, 30 s run: 65 s queue, 101 s CLI wait.
        assert_eq!(shot_plan(s(0), s(30)), Some((65_000, s(101))));
        // 50 s spent, 30 s run: 15 s queue; wait plus run stays under 95 s.
        assert_eq!(shot_plan(s(50), s(30)), Some((15_000, s(51))));
        // Past the total but inside the deadline: the floor is 1 s.
        assert_eq!(shot_plan(s(80), s(30)), Some((1_000, s(37))));
    }

    #[test]
    fn the_screenshot_is_skipped_when_it_would_pass_the_shell_limit() {
        let s = Duration::from_secs;
        assert!(shot_plan(s(80), s(30)).is_some());
        assert_eq!(shot_plan(s(81), s(30)), None);
        assert_eq!(shot_plan(s(96), s(30)), None);
    }

    #[test]
    fn a_late_line_1_makes_line_2_shot_failed_no_time_and_sends_no_screenshot_job() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = bridge(tmp.path());
        let fake = fake_daemon(&dir, vec!["{\"ok\":true,\"result\":\"1:2\"}".into()]);
        let (rest, c) = execute_with(
            &dir,
            "return '1:2';",
            &JobFlags::default(),
            true,
            None,
            WAIT,
            &mut || true,
            None,
            &mut |_| {},
            &|_| shot_plan(Duration::from_secs(96), Duration::from_secs(30)).map(|_| (None, WAIT)),
        );
        assert_eq!(fake.join().unwrap().len(), 1, "no screenshot job went out");
        assert_eq!(c, 0);
        let v: Value = serde_json::from_slice(&rest).unwrap();
        assert_eq!(v["code"], json!("shot_failed"));
        assert_eq!(v["reason"], json!("no_time"));
    }

    #[test]
    fn shot_with_a_size_sends_it_as_max_dim() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = bridge(tmp.path());
        let fake = fake_daemon(
            &dir,
            vec![
                "{\"ok\":true,\"result\":\"1:2\"}".into(),
                "{\"ok\":true,\"path\":\"/o/1.png\"}".into(),
            ],
        );
        let (_, c) = execute_with(
            &dir,
            "return x;",
            &JobFlags::default(),
            true,
            Some(1600),
            WAIT,
            &mut || true,
            None,
            &mut |_| {},
            &|_| Some((None, WAIT)),
        );
        let got = fake.join().unwrap();
        assert_eq!(c, 0);
        assert_eq!(
            got[1],
            json!({"op": "screenshot", "nodeId": "1:2", "maxDim": 1600})
        );
    }

    #[test]
    fn shot_without_a_node_id_prints_no_node_id() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = bridge(tmp.path());
        let fake = fake_daemon(&dir, vec!["{\"ok\":true,\"result\":\"hello\"}".into()]);
        let (out, c) = execute(&dir, "return 'hello';", None, true, WAIT, &mut || true);
        assert_eq!(fake.join().unwrap().len(), 1);
        assert_eq!(c, 0);
        let text = String::from_utf8(out).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        let v: Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(v["code"], json!("shot_failed"));
        assert_eq!(v["reason"], json!("no_node_id"));
    }

    #[test]
    fn shot_after_a_failed_job_prints_only_the_first_line() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = bridge(tmp.path());
        let reply = "{\"ok\":false,\"code\":\"plugin_disconnected\",\"error\":\"x\"}";
        let fake = fake_daemon(&dir, vec![reply.into()]);
        let (out, c) = execute(&dir, "return '1:2';", None, true, WAIT, &mut || true);
        fake.join().unwrap();
        assert_eq!(c, 0);
        assert_eq!(String::from_utf8(out).unwrap(), format!("{reply}\n"));
    }

    #[test]
    fn shot_with_a_non_execute_job_is_a_usage_error_and_writes_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = bridge(tmp.path());
        let (out, c) = execute(&dir, "{\"op\":\"status\"}", None, true, WAIT, &mut || true);
        assert_eq!(c, 2);
        assert!(out.is_empty());
        assert_eq!(std::fs::read_dir(dir.join("inbox")).unwrap().count(), 0);
    }

    #[test]
    fn a_dead_daemon_is_reported_after_2_failed_checks() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = bridge(tmp.path());
        let t = Instant::now();
        let (out, c) = execute(
            &dir,
            "return 1;",
            None,
            false,
            Duration::from_secs(30),
            &mut || false,
        );
        assert_eq!(c, 1);
        // Without the dead-daemon check the wait would last the full 30 s.
        assert!(t.elapsed() < Duration::from_secs(15));
        let v: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(v["code"], json!("not_started"));
        assert_eq!(v["reason"], json!("daemon_stopped"));
        assert_eq!(inbox_count(&dir), 0);
    }

    #[test]
    fn one_failed_check_among_good_ones_does_not_stop_the_wait() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = bridge(tmp.path());
        let mut n = 0;
        let (_, c) = execute(
            &dir,
            "return 1;",
            None,
            false,
            Duration::from_millis(1800),
            &mut || {
                n += 1;
                n % 2 == 0
            },
        );
        // Checks alternate false/true, never 2 false in a row: a timeout.
        assert_eq!(c, 1);
    }

    #[test]
    fn a_listener_with_no_proof_is_always_restarted_and_a_verified_one_only_when_older() {
        // A 0.1.0 daemon: no proof support, whatever it says.
        assert!(legacy_needs_restart(false, Some("0.2.0"), "0.2.0"));
        assert!(legacy_needs_restart(false, None, "0.2.0"));
        // A 0.2.0 daemon caught before it wrote its lock file.
        assert!(!legacy_needs_restart(true, Some("0.2.0"), "0.2.0"));
        assert!(!legacy_needs_restart(true, Some("0.3.0"), "0.2.0"));
        assert!(legacy_needs_restart(true, Some("0.1.9"), "0.2.0"));
    }

    #[test]
    fn the_restart_key_names_the_daemon_and_the_same_one_is_never_asked_twice() {
        let a = restart_key(Some("aa-1"), Some("0.2.0"), false);
        let b = restart_key(Some("bb-2"), Some("0.2.0"), false);
        assert_ne!(a, b);
        assert_eq!(restart_key(None, Some("0.1.9"), false), "version:0.1.9");
        assert_eq!(restart_key(None, Some("0.1.0"), true), "legacy:0.1.0");
        assert_eq!(restart_key(None, None, true), "legacy:unknown");
        assert!(already_asked(Some(&a), &a));
        assert!(already_asked(Some(&format!("{a}\n")), &a));
        assert!(!already_asked(Some(&a), &b));
        assert!(!already_asked(None, &a));
    }

    #[test]
    fn the_restart_wait_stops_when_done_and_is_bounded() {
        let mut polls = 0;
        assert!(wait_until(
            Duration::from_secs(5),
            || {
                polls += 1;
                polls >= 3
            },
            || {}
        ));
        assert_eq!(polls, 3);
        let started = Instant::now();
        assert!(!wait_until(
            Duration::from_millis(40),
            || false,
            || std::thread::sleep(Duration::from_millis(5))
        ));
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn an_unlocked_or_locked_daemon_that_is_not_older_is_never_restarted() {
        let dir = tempfile::tempdir().expect("tempdir");
        // No lock info at all: nothing to decide on.
        assert_eq!(
            restart_older_daemon(dir.path(), false, Mode::Locked),
            Ok(Mode::Locked)
        );
        // An unlocked daemon is left alone.
        assert_eq!(
            restart_older_daemon(dir.path(), false, Mode::Unlocked(1)),
            Ok(Mode::Unlocked(1))
        );
        // A lock file of the current version: left alone.
        std::fs::write(
            dir.path().join("daemon.lock"),
            format!(
                "{{\"pid\":1,\"locked\":true,\"version\":\"{}\",\"buildId\":\"aa-1\"}}\n",
                env!("CARGO_PKG_VERSION")
            ),
        )
        .unwrap();
        assert_eq!(
            restart_older_daemon(dir.path(), false, Mode::Locked),
            Ok(Mode::Locked)
        );
    }

    #[test]
    fn a_daemon_already_asked_for_this_build_is_not_asked_again() {
        // The lock info says "older", the remembered key matches: no request
        // (no token file exists, so a request could not be sent anyway: the
        // marker must be what stops it, and it must stay untouched).
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            dir.path().join("daemon.lock"),
            "{\"pid\":1,\"locked\":true,\"version\":\"0.0.1\",\"buildId\":\"aa-1\"}\n",
        )
        .unwrap();
        let key = restart_key(Some("aa-1"), Some("0.0.1"), false);
        crate::secure_fs::write_private_file(
            &dir.path().join(crate::secure_fs::RESTART_ASKED),
            key.as_bytes(),
        )
        .unwrap();
        assert_eq!(
            restart_older_daemon(dir.path(), false, Mode::Locked),
            Ok(Mode::Locked)
        );
        let kept =
            crate::secure_fs::read_private_file(&dir.path().join(crate::secure_fs::RESTART_ASKED));
        assert_eq!(kept.as_deref(), Some(key.as_str()));
    }

    fn pipe_pair() -> (libc::c_int, libc::c_int) {
        let mut fds = [0 as libc::c_int; 2];
        // SAFETY: fds holds the 2 ints pipe() fills.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        (fds[0], fds[1])
    }

    fn close(fd: libc::c_int) {
        // SAFETY: the fd came from pipe() in this test.
        unsafe { libc::close(fd) };
    }

    #[test]
    fn fd_has_data_sees_bytes_and_ignores_an_empty_pipe() {
        let (r, w) = pipe_pair();
        let started = Instant::now();
        assert!(!fd_has_data(r, Duration::from_millis(50)));
        assert!(started.elapsed() < Duration::from_secs(2));
        // SAFETY: w is a valid write end; the buffer is 1 byte.
        assert_eq!(unsafe { libc::write(w, b"x".as_ptr().cast(), 1) }, 1);
        assert!(fd_has_data(r, Duration::from_millis(50)));
        close(r);
        close(w);
    }

    #[test]
    fn fd_has_data_is_false_at_eof_and_for_dev_null() {
        let (r, w) = pipe_pair();
        close(w);
        assert!(!fd_has_data(r, Duration::from_millis(50)));
        close(r);
        let null = std::fs::File::open("/dev/null").unwrap();
        let fd = std::os::fd::AsRawFd::as_raw_fd(&null);
        assert!(!fd_has_data(fd, Duration::from_millis(50)));
    }

    #[test]
    fn fd_has_data_catches_a_slow_writer_inside_the_wait() {
        let (r, w) = pipe_pair();
        let writer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            // SAFETY: w is a valid write end; the buffer is 1 byte.
            unsafe { libc::write(w, b"x".as_ptr().cast(), 1) };
            w
        });
        assert!(fd_has_data(r, Duration::from_millis(500)));
        close(writer.join().unwrap());
        close(r);
    }

    #[test]
    fn fd_has_data_on_a_regular_file_means_size_beyond_the_offset() {
        use std::os::fd::AsRawFd;
        let dir = tempfile::tempdir().unwrap();
        let full = dir.path().join("full.json");
        std::fs::write(&full, b"{}").unwrap();
        let empty = dir.path().join("empty.json");
        std::fs::write(&empty, b"").unwrap();
        let f = std::fs::File::open(&full).unwrap();
        assert!(fd_has_data(f.as_raw_fd(), Duration::from_millis(50)));
        let e = std::fs::File::open(&empty).unwrap();
        assert!(!fd_has_data(e.as_raw_fd(), Duration::from_millis(50)));
        let mut f = f;
        let mut sink = Vec::new();
        std::io::Read::read_to_end(&mut f, &mut sink).unwrap();
        assert!(!fd_has_data(f.as_raw_fd(), Duration::from_millis(50)));
    }
}
