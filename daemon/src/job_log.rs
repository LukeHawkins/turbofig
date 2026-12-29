//! The per-job log: `<home>/jobs.log`, one JSON line per finished plugin job.
//!
//! A job never waits for this log. The job calls `JobLogTx::record`, which is
//! one `try_send` into a bounded channel (no await, no lock). A separate
//! writer task batches the lines and writes them on the blocking pool. A full
//! channel drops the record and counts it; the writer then adds one
//! `{"dropped":N}` line when it catches up.
//!
//! The log holds no code text, no results and no file names. It holds the
//! operation, the `fileKey`, the client label, the request id, timings, a
//! result code and byte counts. The file is mode 0600 and is never opened
//! through a symlink.

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

/// Records the channel holds before a record is dropped (about 1 MiB).
pub const CHANNEL_CAPACITY: usize = 4096;

/// The file is rotated to `jobs.log.1` once it grows past this size.
pub const ROTATE_THRESHOLD_BYTES: u64 = 10 * 1024 * 1024;

/// The writer flushes at least this often.
const FLUSH_EVERY: Duration = Duration::from_secs(1);

/// The writer flushes when this many lines are waiting.
const FLUSH_LINES: usize = 64;

/// The longest client label and result code kept in a record.
const MAX_LABEL_CHARS: usize = 64;

/// One finished plugin job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobRecord {
    /// Unix time in ms when the job finished.
    pub ts: u64,
    /// `execute`, `screenshot` or `get_selection`.
    pub op: &'static str,
    /// The `fileKey` the job ran against.
    pub file: String,
    /// Who made the call (`mcp:<id>`, `job:<id>` or a job's `client` role).
    /// `None` is omitted.
    pub client: Option<String>,
    /// The plugin request id. 0 when the call ended before a request was sent.
    pub id: u64,
    /// Time from entry to the send, in ms.
    pub queue_ms: u64,
    /// Time from the send to the reply, in ms.
    pub run_ms: u64,
    /// `ok`, the reply's `code`, `error` or `cancelled`.
    pub code: String,
    pub in_bytes: u64,
    pub out_bytes: u64,
    pub img_bytes: u64,
    /// The job ended `started_unknown`, so the file's write slot was held
    /// after it. Written only when true.
    pub hold: bool,
}

/// `s` as a JSON string, cut to `MAX_LABEL_CHARS` characters.
fn json_label(s: &str) -> String {
    let cut: String = s.chars().take(MAX_LABEL_CHARS).collect();
    serde_json::to_string(&cut).unwrap_or_else(|_| "\"\"".to_owned())
}

impl JobRecord {
    /// The record as one JSON object with no trailing newline. The `client`
    /// key is left out when it is `None`.
    pub fn to_line(&self) -> String {
        let client = self
            .client
            .as_deref()
            .map(|c| format!(",\"client\":{}", json_label(c)))
            .unwrap_or_default();
        let hold = if self.hold { ",\"hold\":true" } else { "" };
        format!(
            "{{\"ts\":{},\"op\":\"{}\",\"file\":{}{client},\"id\":{},\"queueMs\":{},\"runMs\":{},\"code\":{},\"inBytes\":{},\"outBytes\":{},\"imgBytes\":{}{hold}}}",
            self.ts,
            self.op,
            json_label(&self.file),
            self.id,
            self.queue_ms,
            self.run_ms,
            json_label(&self.code),
            self.in_bytes,
            self.out_bytes,
            self.img_bytes,
        )
    }
}

/// The sending half. Cheap to clone; `AppState` holds one.
#[derive(Debug, Clone)]
pub struct JobLogTx {
    tx: mpsc::Sender<JobRecord>,
    dropped: Arc<AtomicU64>,
}

impl JobLogTx {
    /// Queues `rec` without waiting. A full or closed channel drops it and
    /// counts it.
    pub fn record(&self, rec: JobRecord) {
        if self.tx.try_send(rec).is_err() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Records dropped and not yet reported by the writer.
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }
}

/// A channel of `capacity` records and its counter of dropped records.
pub fn channel(capacity: usize) -> (JobLogTx, mpsc::Receiver<JobRecord>) {
    let (tx, rx) = mpsc::channel(capacity);
    (
        JobLogTx {
            tx,
            dropped: Arc::new(AtomicU64::new(0)),
        },
        rx,
    )
}

/// The open log file and its rotation state.
struct LogFile {
    path: PathBuf,
    rotated: PathBuf,
    file: std::fs::File,
    size: u64,
    threshold: u64,
}

impl LogFile {
    /// Opens `path` (append, mode 0600, no symlink, owned by this user),
    /// rotating it first when it is already over `threshold`.
    fn open(path: &Path, threshold: u64) -> io::Result<Self> {
        let rotated = rotated_path(path);
        crate::secure_fs::check_existing(path)?;
        crate::spawn::rotate_file_if_oversize(path, &rotated, threshold)?;
        let file = crate::spawn::open_log_nofollow(path)?;
        let size = file.metadata()?.len();
        Ok(Self {
            path: path.to_path_buf(),
            rotated,
            file,
            size,
            threshold,
        })
    }

    /// Appends `bytes`, then rotates when the file passed the threshold.
    fn write_batch(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.file.write_all(bytes)?;
        self.size += bytes.len() as u64;
        if self.size > self.threshold {
            crate::spawn::rotate_file_if_oversize(&self.path, &self.rotated, self.threshold)?;
            crate::secure_fs::check_existing(&self.path)?;
            self.file = crate::spawn::open_log_nofollow(&self.path)?;
            self.size = self.file.metadata()?.len();
        }
        Ok(())
    }
}

/// `jobs.log` -> `jobs.log.1`.
fn rotated_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".1");
    PathBuf::from(name)
}

/// Writes `buf` (and a `{"dropped":N}` line first when records were dropped)
/// on the blocking pool. Returns the file back with the outcome, or `None`
/// when the blocking task panicked.
async fn flush(
    mut log: LogFile,
    buf: &mut String,
    dropped: &AtomicU64,
) -> (Option<LogFile>, io::Result<()>) {
    let lost = dropped.swap(0, Ordering::Relaxed);
    if lost > 0 {
        buf.push_str(&format!("{{\"dropped\":{lost}}}\n"));
    }
    if buf.is_empty() {
        return (Some(log), Ok(()));
    }
    let bytes = std::mem::take(buf).into_bytes();
    match tokio::task::spawn_blocking(move || {
        let r = log.write_batch(&bytes);
        (log, r)
    })
    .await
    {
        Ok((log, r)) => (Some(log), r),
        Err(e) => (
            None,
            Err(io::Error::other(format!("writer task failed: {e}"))),
        ),
    }
}

/// The writer loop. Ends when every sender is gone or a write fails.
async fn run_writer(
    mut rx: mpsc::Receiver<JobRecord>,
    dropped: Arc<AtomicU64>,
    mut log: LogFile,
    flush_every: Duration,
) {
    let mut buf = String::new();
    let mut lines = 0usize;
    let mut tick = tokio::time::interval(flush_every);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        let mut closed = false;
        let mut due = false;
        tokio::select! {
            rec = rx.recv() => match rec {
                Some(r) => {
                    buf.push_str(&r.to_line());
                    buf.push('\n');
                    lines += 1;
                    due = lines >= FLUSH_LINES;
                }
                None => closed = true,
            },
            _ = tick.tick() => due = true,
        }
        if due || closed {
            let (back, result) = flush(log, &mut buf, &dropped).await;
            lines = 0;
            match (back, result) {
                (Some(l), Ok(())) => log = l,
                (_, Err(e)) => {
                    eprintln!(
                        "turbofig daemon: jobs.log write failed: {e}; the job log has stopped"
                    );
                    return;
                }
                (None, Ok(())) => return,
            }
        }
        if closed {
            return;
        }
    }
}

/// Starts the job log for `home` unless `TURBOFIG_JOB_LOG=0`. Must run inside
/// the tokio runtime. A file that cannot be opened (a symlink, another
/// owner) prints one line to `daemon.log` and returns `None`: jobs run
/// without a log.
pub fn start(home: &Path) -> Option<JobLogTx> {
    if !crate::config::job_log_enabled_from_env() {
        return None;
    }
    let log = match LogFile::open(&home.join("jobs.log"), ROTATE_THRESHOLD_BYTES) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("turbofig daemon: job log is off: {e}");
            return None;
        }
    };
    let (tx, rx) = channel(CHANNEL_CAPACITY);
    tokio::spawn(run_writer(rx, tx.dropped.clone(), log, FLUSH_EVERY));
    Some(tx)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(code: &str) -> JobRecord {
        JobRecord {
            ts: 1_767_000_000_123,
            op: "execute",
            file: "AbC123".to_owned(),
            client: None,
            id: 812_345,
            queue_ms: 0,
            run_ms: 412,
            code: code.to_owned(),
            in_bytes: 1840,
            out_bytes: 96,
            img_bytes: 0,
            hold: false,
        }
    }

    #[test]
    fn the_hold_key_appears_only_when_a_hold_started() {
        let plain = rec("started_unknown").to_line();
        assert!(!plain.contains("hold"), "{plain}");
        let mut held = rec("started_unknown");
        held.hold = true;
        let line = held.to_line();
        assert!(line.ends_with(",\"imgBytes\":0,\"hold\":true}"), "{line}");
        let v: serde_json::Value = serde_json::from_str(&line).expect("valid json");
        assert_eq!(v["hold"], true);
    }

    #[test]
    fn writes_one_json_line_per_record_with_defaults_omitted() {
        let line = rec("ok").to_line();
        assert_eq!(
            line,
            "{\"ts\":1767000000123,\"op\":\"execute\",\"file\":\"AbC123\",\"id\":812345,\"queueMs\":0,\"runMs\":412,\"code\":\"ok\",\"inBytes\":1840,\"outBytes\":96,\"imgBytes\":0}"
        );
        assert!(!line.contains('\n'));
        let v: serde_json::Value = serde_json::from_str(&line).expect("valid json");
        assert!(v.get("client").is_none());
        let mut with_client = rec("ok");
        with_client.client = Some("job:7f3a".to_owned());
        let v: serde_json::Value = serde_json::from_str(&with_client.to_line()).unwrap();
        assert_eq!(v["client"], "job:7f3a");
    }

    #[test]
    fn a_hostile_label_stays_one_valid_json_line_and_is_cut() {
        let mut r = rec("ok");
        r.client = Some(format!("a\"b\n{}", "x".repeat(500)));
        let line = r.to_line();
        assert!(!line.contains('\n'));
        let v: serde_json::Value = serde_json::from_str(&line).expect("valid json");
        assert_eq!(v["client"].as_str().unwrap().chars().count(), 64);
    }

    #[test]
    fn a_full_channel_drops_and_reports_the_count() {
        let (tx, mut rx) = channel(2);
        for _ in 0..5 {
            tx.record(rec("ok"));
        }
        assert_eq!(tx.dropped(), 3);
        assert!(rx.try_recv().is_ok());
        assert!(rx.try_recv().is_ok());
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn the_writer_writes_lines_and_then_the_dropped_count() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("jobs.log");
        let log = LogFile::open(&path, ROTATE_THRESHOLD_BYTES).unwrap();
        let (tx, rx) = channel(2);
        for _ in 0..4 {
            tx.record(rec("ok"));
        }
        let dropped = tx.dropped.clone();
        let writer = tokio::spawn(run_writer(rx, dropped, log, Duration::from_millis(20)));
        drop(tx);
        writer.await.unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 3, "{text}");
        assert_eq!(lines[2], "{\"dropped\":2}");
    }

    #[test]
    fn rotates_past_the_threshold_keeping_one_generation() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("jobs.log");
        let mut log = LogFile::open(&path, 100).unwrap();
        log.write_batch(&[b'a'; 60]).unwrap();
        assert!(!tmp.path().join("jobs.log.1").exists());
        log.write_batch(&[b'b'; 60]).unwrap();
        let rotated = std::fs::read(tmp.path().join("jobs.log.1")).unwrap();
        assert_eq!(rotated.len(), 120);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 0);
        // A second rotation replaces the one generation.
        log.write_batch(&[b'c'; 101]).unwrap();
        let rotated = std::fs::read(tmp.path().join("jobs.log.1")).unwrap();
        assert_eq!(rotated, vec![b'c'; 101]);
        assert!(!tmp.path().join("jobs.log.2").exists());
    }

    #[test]
    fn an_oversize_file_is_rotated_when_it_is_opened() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("jobs.log");
        std::fs::write(&path, [b'x'; 150]).unwrap();
        let log = LogFile::open(&path, 100).unwrap();
        assert_eq!(log.size, 0);
        assert_eq!(
            std::fs::metadata(tmp.path().join("jobs.log.1"))
                .unwrap()
                .len(),
            150
        );
    }

    #[cfg(unix)]
    #[test]
    fn creates_the_log_with_mode_0600() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("jobs.log");
        LogFile::open(&path, ROTATE_THRESHOLD_BYTES).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[cfg(unix)]
    #[test]
    fn refuses_a_symlinked_log_path() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("elsewhere");
        std::fs::write(&target, "keep").unwrap();
        let path = tmp.path().join("jobs.log");
        std::os::unix::fs::symlink(&target, &path).unwrap();
        assert!(LogFile::open(&path, ROTATE_THRESHOLD_BYTES).is_err());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep");
    }
}
