//! Shared daemon state: the connection registry, session pairing, and the
//! per-file lanes (`lane.rs`) whose pending-request maps tie a tool call to
//! the plugin reply that resolves it.

use crate::config::{bridge_dir_from_env, max_inflight_from_env, request_timeout_from_env};
use crate::lane::{LaneCell, PendingEntry};
use crate::token::random_token_hex;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{
    atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    Arc, Mutex, RwLock,
};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot};

/// Longest a plugin-supplied display name may be after sanitizing.
/// A long or control-character-laden name must never reach status JSON
/// unbounded: the plugin side is untrusted input.
const MAX_NAME_LEN: usize = 200;

/// Returns the reopen-the-plugin warning text when `plugin_version` is
/// non-empty and differs from the daemon's own `CARGO_PKG_VERSION`. An empty
/// `plugin_version` (not yet announced, or an older plugin build that never
/// sent `pluginVersion`) never warns: there is nothing to compare against.
/// Shared by `turbofig_status` (via `named_connections_json`) and `/health`,
/// so the two surfaces never drift on wording.
pub(crate) fn version_mismatch_warning(plugin_version: &str) -> Option<String> {
    if plugin_version.is_empty() || plugin_version == env!("CARGO_PKG_VERSION") {
        return None;
    }
    Some("reopen the turbofig plugin in Figma".to_owned())
}

/// True for the Unicode format characters (category Cf) that can hide or
/// reorder text: soft hyphen, Arabic letter mark, Mongolian vowel separator,
/// zero-width and bidi controls, word joiners, and the byte order mark.
pub(crate) fn is_format_char(c: char) -> bool {
    matches!(
        c,
        '\u{00AD}'
            | '\u{061C}'
            | '\u{180E}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{206F}'
            | '\u{FEFF}'
    )
}

/// Strip control and format characters and cap length on a plugin-supplied name.
fn sanitize_name(raw: &str) -> String {
    raw.chars()
        .filter(|c| !c.is_control() && !is_format_char(*c))
        .take(MAX_NAME_LEN)
        .collect()
}

/// How long a session-to-file pairing may live before it is pruned.
pub(crate) const SESSION_TTL: Duration = Duration::from_secs(24 * 60 * 60);
/// Maximum number of session pairings kept at once. Past this, the oldest
/// pairings are evicted on the next insert. Unbounded growth here would be a
/// slow memory leak across a long-running daemon with many MCP sessions.
const SESSION_CAP: usize = 1000;

/// Pick a request-id counter start in `[1, 2^40)`.
///
/// A fixed start of 1 on every daemon restart lets a late RESULT frame from a
/// previous run (or a leftover bridge outbox file) collide with a freshly
/// issued id. A random start makes that collision astronomically unlikely.
/// `2^40` keeps every id a JS-safe integer even after billions of requests.
/// `RandomState`'s SipHash keys are seeded from the OS CSPRNG at process
/// start, so hashing a fixed, empty input still yields an unpredictable
/// `u64` without adding a `rand` dependency.
fn random_counter_start() -> u64 {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    let r = RandomState::new().build_hasher().finish();
    1 + (r % ((1u64 << 40) - 1))
}

/// Longest `retryAfterMs` hint a `busy` rejection ever gives.
pub(crate) const MAX_RETRY_AFTER_MS: u64 = 4_000;

/// How long a file's queued write jobs wait for a window to reconnect after
/// its last connection closed. The plugin UI reconnects within 2 s.
pub(crate) const RECONNECT_GRACE: Duration = Duration::from_secs(3);

/// Per-file queue-health snapshot, the shape `named_connections_json`
/// (and so `turbofig_status`, the bridge status op, and `/health`) reports
/// for one connected file. See the field docs on `lane::Lane` for what each
/// number measures.
pub(crate) struct QueueStats {
    /// Requests of any kind (STATUS, EXECUTE, GET_SELECTION, SCREENSHOT)
    /// currently sent to the plugin and awaiting its RESULT.
    pub pending_jobs: usize,
    /// 1 while a job holds the file's plugin slot (a write, a screenshot or a
    /// selection read), else 0.
    pub in_flight: usize,
    /// Jobs waiting in the daemon for the file's plugin slot.
    pub queued: usize,
    /// Age, in milliseconds, of the oldest currently-pending request on this
    /// file. `None` when nothing is pending.
    pub oldest_pending_age_ms: Option<u64>,
    /// Milliseconds since an admitted job on this file last completed.
    /// `None` when none ever has.
    pub last_job_completed_ago_ms: Option<u64>,
    /// True when the file's queue holds `TURBOFIG_MAX_INFLIGHT` jobs or more
    /// (a new job waits long), or is full (a new job gets `busy`).
    pub saturated: bool,
    /// True while the file's plugin is stalled (`lane::Lane::stalled`).
    pub stalled: bool,
}

/// Removes `cell` from `lanes` when it is still the entry for its key.
fn remove_lane_entry(lanes: &RwLock<HashMap<String, Arc<LaneCell>>>, cell: &Arc<LaneCell>) {
    if cell.key.is_empty() {
        return;
    }
    let mut lanes = lanes.write().unwrap_or_else(|e| e.into_inner());
    if lanes.get(&cell.key).is_some_and(|c| Arc::ptr_eq(c, cell)) {
        lanes.remove(&cell.key);
    }
}

/// An active plugin connection.
/// Holds the file key, the document name, and a sender for outbound JSON messages.
pub struct PluginConn {
    pub file_key: String,
    pub name: String,
    pub tx: mpsc::UnboundedSender<String>,
    /// The plugin's own reported version (from FILE_INFO's `pluginVersion`).
    /// Empty when not yet announced, or when an older plugin build never
    /// sent it. Used only to flag a version mismatch in status output; see
    /// `version_mismatch_warning`.
    pub plugin_version: String,
    /// The lane this connection's requests live in: its file's shared lane
    /// once FILE_INFO named the file, else a private lane of its own.
    pub(crate) lane: Arc<LaneCell>,
}

/// Shared daemon state passed to the MCP HTTP server, the WS server, and the bridge.
pub struct AppState {
    /// Permits for WebSocket connections that have upgraded but not yet
    /// passed AUTH. Bounds how many unauthenticated sockets can exist.
    pub(crate) pending_handshakes: Arc<tokio::sync::Semaphore>,
    /// Serializes Connection changes: save, read and broadcast happen under
    /// this one lock.
    connection_mode_lock: std::sync::Mutex<()>,
    /// Registry of all active WebSocket connections.
    /// One entry per connected plugin. The file_key is empty until FILE_INFO
    /// arrives. Two live connections may hold the same non-empty file_key at
    /// once (a reconnect, or a second window on the same file): neither is
    /// evicted, so neither one's in-flight jobs are ever cancelled by the
    /// other connecting. `connections_named` is the routing-facing view that
    /// dedupes a shared file_key down to the newest (highest conn_id) entry.
    connections: Mutex<HashMap<u64, PluginConn>>,
    /// Allocates stable connection IDs.
    conn_counter: AtomicU64,
    /// MCP session -> (file_key, last-touched) pairing recorded by resolve_route.
    /// Pruned by age (SESSION_TTL) and by count (SESSION_CAP) on insert.
    sessions: Mutex<HashMap<String, (String, Instant)>>,
    /// Monotonically increasing request-ID counter, started at a random value.
    counter: AtomicU64,
    /// How long to wait for a plugin reply before returning a timeout response.
    pub request_timeout: Duration,
    /// Directory where screenshot PNGs are written in file mode, if configured.
    screenshot_dir: Option<std::path::PathBuf>,
    /// The WebSocket pairing token. The WS upgrade in `ws.rs` requires a
    /// matching `token` query parameter: see `token.rs` for why. `new`/
    /// `with_timeout` generate this in memory via `random_token_hex`, so
    /// building an `AppState` in a test never touches `~/.turbofig/token`.
    /// Only `main.rs` loads the real, persisted token (via `token::ensure_token`)
    /// and passes it to `new_with_token`.
    token: String,
    /// When this `AppState` was constructed, i.e. daemon startup. Used only
    /// by `/health` and `turbofig_status`'s uptime figure.
    started_at: Instant,
    /// Milliseconds since startup of the first FILE_INFO, plus one. Zero
    /// means no file has announced itself yet. Ends the "no plugin" cold-start
    /// grace (`in_cold_start_grace`) and starts the settle period.
    first_named_ms: std::sync::atomic::AtomicU64,
    /// Set by `skip_cold_start_grace`: every cold-start wait is off.
    grace_skipped: std::sync::atomic::AtomicBool,
    /// Set by the upgrade watcher (`upgrade.rs`, every daemon mode)
    /// once it detects a Homebrew upgrade. While true, `resolve_route`
    /// refuses every new job with `RouteError::Draining`, so the old process
    /// accepts no more work while it waits for in-flight jobs to finish
    /// before exiting for launchd to start the new binary.
    draining: std::sync::atomic::AtomicBool,
    /// Set once a `stop` has been requested, by `/control`'s `stop` action
    /// (`control.rs`). A `stop` always overrides a restart already in
    /// progress: both the `/control` background exit task and the
    /// upgrade watcher (`upgrade.rs`) read this right before they call
    /// `std::process::exit`, and exit 0 whenever it is set, even if a
    /// restart (not a stop) is the one that is actually draining. Without
    /// this, a `stop` that lands while a restart's drain is already under
    /// way would still exit with the restart's non-zero code, so launchd
    /// would restart the daemon straight back up even though `turbofig
    /// stop` reported success.
    stop_requested: std::sync::atomic::AtomicBool,
    /// Count of whole tool calls (MCP and bridge) currently in progress, from
    /// entry to the final response (MCP) or result write (bridge). See
    /// `begin_job`/`JobGuard`. This is intentionally not the `pending` map's
    /// length: `pending` only covers the span waiting for a plugin reply, so
    /// it misses work after the reply arrives (a screenshot resize, a file
    /// write, building the HTTP response) and any job between `resolve_route`
    /// and the `pending` insert.
    job_counter: Arc<AtomicUsize>,
    /// Path to the `plugin-seen` marker file (see `plugin_files::mark_plugin_seen`),
    /// set only by `new_with_token`, the constructor the real daemon binary
    /// uses. `None` for every other constructor (`new`, `with_timeout`), so
    /// an in-process test building an `AppState` directly never writes to a
    /// real `~/.turbofig` on a successful plugin WS authentication.
    plugin_seen_path: Option<std::path::PathBuf>,
    /// The turbofig home that holds the `mcp-mode` marker. Set only by
    /// `new_with_token`. `None` means MCP mode (an in-process test state has
    /// no home to persist a mode in, and `/mcp` stays open for it).
    home: Option<std::path::PathBuf>,
    /// Late results of jobs that ended `started_unknown` (`late.rs`).
    pub(crate) late: crate::late::LateResults,
    /// Sender of the per-job log (`job_log.rs`). `None` when the log is off
    /// (`TURBOFIG_JOB_LOG=0`) and for every in-process test state.
    job_log: Option<crate::job_log::JobLogTx>,
    /// The last token-restore failure text that was logged. Repeats of the
    /// same failure stay silent (`restore_token_if_missing`).
    token_restore_last_error: Mutex<Option<String>>,
    /// Set once the home folder is gone: the token restore stops for good.
    token_restore_gave_up: std::sync::atomic::AtomicBool,
    /// The per-file lanes, keyed by `fileKey` (`lane.rs`). Each lane holds
    /// the pending requests of its file (a request waiting for a RESULT
    /// frame, tagged with the connection it was sent on) and its admission
    /// counters. Read-locked for one hash lookup per job; write-locked only
    /// when a file's first connection names it or its last one closes.
    lanes: Arc<RwLock<HashMap<String, Arc<LaneCell>>>>,
    /// Queue depth per file that `status` reports as `saturated`, read once
    /// at construction from `TURBOFIG_MAX_INFLIGHT` (see
    /// `config::max_inflight_from_env`).
    max_inflight: usize,
    /// When any plugin connection last closed, regardless of which file. Used
    /// only to report `lastDisconnectAgoMs` in `turbofig_status`'s "no plugin
    /// connected" reply, so a caller can tell "never connected" from
    /// "disconnected a moment ago" after a Figma restart.
    last_disconnect: Mutex<Option<Instant>>,
}

/// RAII guard returned by `AppState::begin_job`. Increments the shared job
/// counter on creation, decrements it on drop (including an early return or
/// a panic unwind), so a whole tool call is counted for its entire lifetime
/// without any call site having to remember to decrement by hand.
pub struct JobGuard {
    counter: Arc<AtomicUsize>,
}

impl Drop for JobGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::SeqCst);
    }
}

impl AppState {
    /// Private constructor. All public constructors delegate here.
    fn build(
        timeout: Duration,
        screenshot_dir: Option<std::path::PathBuf>,
        token: String,
        plugin_seen_path: Option<std::path::PathBuf>,
        max_inflight: usize,
    ) -> Self {
        Self {
            connection_mode_lock: std::sync::Mutex::new(()),
            pending_handshakes: Arc::new(tokio::sync::Semaphore::new(
                crate::ws::MAX_PENDING_HANDSHAKES,
            )),
            connections: Mutex::new(HashMap::new()),
            conn_counter: AtomicU64::new(1),
            sessions: Mutex::new(HashMap::new()),
            counter: AtomicU64::new(random_counter_start()),
            request_timeout: timeout,
            screenshot_dir,
            token,
            started_at: Instant::now(),
            first_named_ms: std::sync::atomic::AtomicU64::new(0),
            grace_skipped: std::sync::atomic::AtomicBool::new(false),
            draining: std::sync::atomic::AtomicBool::new(false),
            stop_requested: std::sync::atomic::AtomicBool::new(false),
            job_counter: Arc::new(AtomicUsize::new(0)),
            plugin_seen_path,
            home: None,
            late: crate::late::LateResults::default(),
            job_log: None,
            token_restore_last_error: Mutex::new(None),
            token_restore_gave_up: std::sync::atomic::AtomicBool::new(false),
            lanes: Arc::new(RwLock::new(HashMap::new())),
            max_inflight,
            last_disconnect: Mutex::new(None),
        }
    }

    /// Create a new AppState. Reads the timeout from TURBOFIG_REQUEST_TIMEOUT_MS.
    /// Sets screenshot_dir to `~/.turbofig/outbox`.
    /// Generates a random in-memory pairing token: never touches disk. The
    /// daemon binary uses `new_with_token` instead, with the real persisted
    /// token, so the production WS upgrade check matches the one file-bridge
    /// clients and the plugin UI read from `~/.turbofig/token`.
    pub fn new() -> Self {
        Self::build(
            request_timeout_from_env(),
            Some(bridge_dir_from_env().join("outbox")),
            random_token_hex(),
            None,
            max_inflight_from_env(),
        )
    }

    /// Create a new AppState with an explicit request timeout.
    /// Use this in tests to set a short timeout without touching global env.
    /// Sets screenshot_dir to None. Generates a random in-memory pairing token.
    /// Reads the admission-control cap from `TURBOFIG_MAX_INFLIGHT` like
    /// `new()`; use `with_timeout_and_max_inflight` for a test that needs a
    /// deterministic cap without touching global env.
    pub fn with_timeout(d: Duration) -> Self {
        Self::build(d, None, random_token_hex(), None, max_inflight_from_env())
    }

    /// Create a new AppState exactly like `with_timeout`, but with an
    /// explicit `saturated` queue depth instead of reading
    /// `TURBOFIG_MAX_INFLIGHT`. Lets a test exercise `saturated`
    /// deterministically, regardless of the process environment.
    pub fn with_timeout_and_max_inflight(d: Duration, max_inflight: usize) -> Self {
        Self::build(d, None, random_token_hex(), None, max_inflight)
    }

    /// Create a new AppState exactly like `new()`, but with an explicit
    /// pairing token rather than a freshly generated one, and `home`, the
    /// real bridge directory. The daemon binary uses this with the token
    /// `token::ensure_token` persisted to `~/.turbofig/token`, so the WS
    /// upgrade check matches what a client reads from that file, and so the
    /// first successful plugin authentication writes `<home>/plugin-seen`
    /// (see `plugin_seen_path` and `ws.rs`). No other constructor sets
    /// `plugin_seen_path`, so a test building an `AppState` directly never
    /// writes that marker to a real home directory.
    pub fn new_with_token(token: String, home: &std::path::Path) -> Self {
        let mut state = Self::build(
            request_timeout_from_env(),
            Some(bridge_dir_from_env().join("outbox")),
            token,
            Some(home.join("plugin-seen")),
            max_inflight_from_env(),
        );
        state.home = Some(home.to_path_buf());
        // A leftover `mcp-http-off` meant "off", which is the new default.
        crate::plugin_files::remove_legacy_mcp_http_off(home);
        state
    }

    /// Attach the per-job log sender. Call before the state is shared.
    pub fn set_job_log(&mut self, tx: crate::job_log::JobLogTx) {
        self.job_log = Some(tx);
    }

    /// Builder form of `set_job_log`, for tests.
    pub fn with_job_log(mut self, tx: crate::job_log::JobLogTx) -> Self {
        self.job_log = Some(tx);
        self
    }

    /// The per-job log sender, when the log is on.
    pub(crate) fn job_log(&self) -> Option<&crate::job_log::JobLogTx> {
        self.job_log.as_ref()
    }

    /// The Connection setting. Reads the `mcp-mode` marker in the home on
    /// every call. A state with no home (every constructor but
    /// `new_with_token`) is in MCP mode, so `/mcp` stays open for in-process
    /// tests.
    pub(crate) fn connection_mode(&self) -> crate::plugin_files::ConnectionMode {
        match self.home.as_deref() {
            Some(home) => crate::plugin_files::connection_mode(home),
            None => crate::plugin_files::ConnectionMode::Mcp,
        }
    }

    /// True when `/mcp` may serve: MCP mode only.
    pub(crate) fn mcp_http_enabled(&self) -> bool {
        self.connection_mode() == crate::plugin_files::ConnectionMode::Mcp
    }

    /// Persists `mode` (the daemon is the single writer of the marker), then
    /// sends `CONNECTION_MODE` to every registered plugin connection. Every
    /// registered connection finished the AUTH handshake, so all are
    /// verified. Broadcasts the mode now in effect, even when the write
    /// failed or the state has no home, so a plugin never shows a value the
    /// daemon does not apply. Returns the write error, if any.
    pub(crate) fn set_connection_mode(
        &self,
        mode: crate::plugin_files::ConnectionMode,
    ) -> std::io::Result<()> {
        // One lock spans save, read and send, so two concurrent changes
        // cannot broadcast each other's final mode out of order.
        let _guard = self
            .connection_mode_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let result = match self.home.as_deref() {
            Some(home) => crate::plugin_files::set_connection_mode(home, mode),
            None => Err(std::io::Error::other("this state has no home")),
        };
        self.send_connection_mode_to_all();
        result
    }

    /// Sends `CONNECTION_MODE` with the mode now in effect to every plugin.
    fn send_connection_mode_to_all(&self) {
        let msg = crate::ws::connection_mode_message(self.connection_mode());
        let guard = self.connections.lock().unwrap_or_else(|e| e.into_inner());
        for conn in guard.values() {
            let _ = conn.tx.send(msg.clone());
        }
    }

    /// Return a clone of the screenshot output directory, if configured.
    pub fn screenshot_dir(&self) -> Option<std::path::PathBuf> {
        self.screenshot_dir.clone()
    }

    /// Returns the WebSocket pairing token. Never logged, never exposed in
    /// status output: only compared, in constant time, against a connecting
    /// client's `token` query parameter (`ws.rs`).
    pub fn token(&self) -> &str {
        &self.token
    }

    /// Seconds since this `AppState` was constructed, i.e. daemon uptime.
    pub fn uptime_seconds(&self) -> u64 {
        self.started_at.elapsed().as_secs()
    }

    /// Writes the `plugin-seen` marker on the first successful plugin WS
    /// authentication, if this `AppState` was built with a real home
    /// directory (`new_with_token`). A no-op for every other constructor, so
    /// an in-process test never touches a real `~/.turbofig`. Logs a warning
    /// to stderr on a write failure rather than failing the connection: a
    /// plugin must still be able to connect even if the marker cannot be
    /// written.
    pub(crate) fn mark_plugin_seen(&self) {
        let Some(path) = self.plugin_seen_path.as_deref() else {
            return;
        };
        let home = match path.parent() {
            Some(home) => home,
            None => return,
        };
        if let Err(e) = crate::plugin_files::mark_plugin_seen(home) {
            eprintln!("turbofig daemon: failed to write the plugin-seen marker: {e}");
        }
    }

    /// Marks the daemon as draining (true) or accepting work again (false).
    /// See the `draining` field doc for who sets this and why.
    /// Starting a drain answers every queued write job `not_started`
    /// (reason `draining`): those jobs were never sent, and the drain must
    /// not wait for them.
    pub fn set_draining(&self, value: bool) {
        self.draining.store(value, Ordering::SeqCst);
        if value {
            self.fail_all_waiters(crate::lane::Refusal::Draining);
        }
    }

    /// True once `set_draining(true)` has been called. `resolve_route`
    /// checks this before resolving any new job.
    pub fn is_draining(&self) -> bool {
        self.draining.load(Ordering::SeqCst)
    }

    /// Atomically transitions draining from false to true. Returns true only
    /// for the caller that actually made the transition; a caller that finds
    /// draining already true gets false back and must not start a second
    /// drain-then-exit sequence of its own.
    ///
    /// `/control` (`control.rs`) uses this so two concurrent restart/stop
    /// requests (e.g. two proxies racing a version-handoff restart) never
    /// both run `wait_for_drain` and schedule their own exit: exactly one
    /// request does the real work, and the other's response just reports
    /// that a restart was already in progress.
    pub(crate) fn try_begin_draining(&self) -> bool {
        let began = self
            .draining
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok();
        if began {
            self.fail_all_waiters(crate::lane::Refusal::Draining);
        }
        began
    }

    /// Records that a `stop` has been requested. Idempotent and independent
    /// of `try_begin_draining`: a `stop` that arrives while a restart is
    /// already draining still calls this, so the pending exit (whoever
    /// scheduled it) picks up the override. See the `stop_requested` field
    /// doc for why this must win over a restart's exit code.
    pub fn request_stop(&self) {
        self.stop_requested.store(true, Ordering::SeqCst);
    }

    /// True once `request_stop` has been called. Checked right before every
    /// exit point that would otherwise use a restart's exit code
    /// (`/control`'s background task and the upgrade watcher).
    pub fn stop_requested(&self) -> bool {
        self.stop_requested.load(Ordering::SeqCst)
    }

    /// Number of whole tool calls (MCP and bridge) currently in progress.
    /// Used by the upgrade watcher to know when it is safe to restart.
    pub fn jobs_in_flight(&self) -> usize {
        self.job_counter.load(Ordering::SeqCst)
    }

    /// Marks the start of one whole tool call (an MCP tool invocation or a
    /// bridge job). Call this at the top of the call, before routing; hold
    /// the returned guard until the final response or result write is done,
    /// then let it drop. See `job_counter`'s field doc for why this counts
    /// more than `pending`.
    pub fn begin_job(&self) -> JobGuard {
        self.job_counter.fetch_add(1, Ordering::SeqCst);
        JobGuard {
            counter: self.job_counter.clone(),
        }
    }

    /// Returns true when `conn_id` is still a live, registered connection.
    /// Call this before acting on any inbound frame tagged with a conn_id:
    /// a message that arrives after its connection has already closed must
    /// be ignored, not applied to a stale or reused id.
    pub(crate) fn connection_exists(&self, conn_id: u64) -> bool {
        self.connections
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&conn_id)
    }

    /// Register a new WebSocket connection. Returns a stable connection ID.
    /// The file_key and name start empty and are set when FILE_INFO arrives.
    pub(crate) fn add_connection(&self, tx: mpsc::UnboundedSender<String>) -> u64 {
        let conn_id = self.conn_counter.fetch_add(1, Ordering::Relaxed);
        // Recover the guard when a previous holder panicked. The map is still
        // usable. A poisoned mutex must not cascade into routing failures for
        // all connected files.
        let lane = LaneCell::new(String::new());
        lane.lock().add_conn(conn_id, tx.clone());
        let mut guard = self.connections.lock().unwrap_or_else(|e| e.into_inner());
        guard.insert(
            conn_id,
            PluginConn {
                file_key: String::new(),
                name: String::new(),
                tx,
                plugin_version: String::new(),
                lane,
            },
        );
        conn_id
    }

    /// The lane of `conn_id`, or `None` when the connection is gone.
    pub(crate) fn lane_of(&self, conn_id: u64) -> Option<Arc<LaneCell>> {
        self.connections
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&conn_id)
            .map(|c| c.lane.clone())
    }

    /// The shared lane of `file_key`, creating it when the file has none
    /// (or only a closed one). Takes the `lanes` write lock: call it only
    /// when a connection names its file.
    fn lane_for_key(&self, file_key: &str) -> Arc<LaneCell> {
        let mut lanes = self.lanes.write().unwrap_or_else(|e| e.into_inner());
        if let Some(cell) = lanes.get(file_key) {
            if !cell.lock().closed {
                return cell.clone();
            }
        }
        let cell = LaneCell::new(file_key.to_owned());
        lanes.insert(file_key.to_owned(), cell.clone());
        cell
    }

    /// Takes `conn_id` out of `cell`. A named lane left with no connection
    /// is closed and removed from `lanes`, unless write jobs wait in it:
    /// then it stays open for `RECONNECT_GRACE`, so a UI reconnect (a new
    /// connection with the same `fileKey`) takes the waiters over. Returns
    /// the pending entries `conn_id` owned when `keep_pending` is set; drops
    /// them otherwise.
    fn detach_from_lane(
        &self,
        cell: &Arc<LaneCell>,
        conn_id: u64,
        keep_pending: bool,
    ) -> Vec<(u64, PendingEntry)> {
        let mut lane = cell.lock();
        let moved = if keep_pending {
            lane.take_pending_of(conn_id)
        } else {
            // A write job that had started and loses its connection may
            // still run in the plugin (the plugin's main thread outlives a
            // UI reconnect): hold the write slot and expect its late result,
            // as for a timeout. A sent write counts as started (`mark_sent`,
            // DECISIONS #61), so its caller sees `started_unknown`. An entry
            // not marked yet was never sent: it holds nothing.
            let lost: Vec<(u64, Duration)> = lane
                .pending
                .iter()
                .filter(|(_, e)| e.conn_id == conn_id)
                .filter(|(_, e)| e.started.load(Ordering::SeqCst))
                .filter_map(|(id, e)| e.hold_max.map(|max| (*id, max)))
                .collect();
            for (id, max) in lost {
                self.note_unknown(cell, &mut lane, id, max);
            }
            Vec::new()
        };
        lane.remove_conn(conn_id);
        if !lane.conns.is_empty() {
            return moved;
        }
        let runtime = tokio::runtime::Handle::try_current().ok();
        // A held lane stays open for the grace too: the reconnected window
        // finds the hold, and the next write cannot overlap the old job.
        if cell.key.is_empty()
            || (lane.queue.is_empty() && lane.hold.is_none())
            || runtime.is_none()
        {
            lane.close();
            drop(lane);
            remove_lane_entry(&self.lanes, cell);
            return moved;
        }
        lane.orphan_epoch += 1;
        let epoch = lane.orphan_epoch;
        drop(lane);
        let lanes = self.lanes.clone();
        let cell = cell.clone();
        if let Some(rt) = runtime {
            rt.spawn(async move {
                tokio::time::sleep(RECONNECT_GRACE).await;
                let mut lane = cell.lock();
                if lane.conns.is_empty() && lane.orphan_epoch == epoch && !lane.closed {
                    lane.close();
                    drop(lane);
                    remove_lane_entry(&lanes, &cell);
                }
            });
        }
        moved
    }

    /// Answers every write job waiting on any file with `reason`. The jobs
    /// were never sent.
    fn fail_all_waiters(&self, reason: crate::lane::Refusal) {
        let cells: Vec<Arc<LaneCell>> = self
            .lanes
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect();
        for cell in cells {
            cell.lock().fail_waiters(reason);
        }
    }

    /// Update the file_key and name for an existing connection.
    /// Call this when FILE_INFO arrives.
    ///
    /// Sanitizes the plugin-supplied name (strips control characters, caps
    /// length) before it is ever stored or returned in status output: the
    /// plugin side is untrusted input.
    ///
    /// Two live connections may hold the same non-empty file_key at once (a
    /// reconnect, or a second window on the same file re-announcing after a
    /// rename): neither evicts the other. `connections_named` resolves which
    /// one routing prefers. A conn_id no longer in the registry (the socket
    /// already closed) is a silent no-op: a message from a dead connection
    /// must never resurrect an entry.
    #[cfg(test)]
    pub(crate) fn set_connection_info(&self, conn_id: u64, file_key: String, name: String) {
        self.set_connection_info_with_version(conn_id, file_key, name, String::new());
    }

    /// Same as `set_connection_info`, plus the plugin's self-reported
    /// version from FILE_INFO's `pluginVersion` field. The real WS dispatch
    /// path (`ws.rs`) calls this one; `set_connection_info` stays as a
    /// plain two-field convenience for the many existing tests that do not
    /// care about plugin version.
    pub(crate) fn set_connection_info_with_version(
        &self,
        conn_id: u64,
        file_key: String,
        name: String,
        plugin_version: String,
    ) {
        let name = sanitize_name(&name);
        let mut guard = self.connections.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(conn) = guard.get_mut(&conn_id) {
            if !file_key.is_empty() {
                let ms = self.started_at.elapsed().as_millis() as u64 + 1;
                let _ = self.first_named_ms.compare_exchange(
                    0,
                    ms,
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                );
            }
            if conn.file_key != file_key {
                // The connection joins its file's lane (a private one while
                // the key is empty). Its pending requests move with it.
                let new_lane = if file_key.is_empty() {
                    LaneCell::new(String::new())
                } else {
                    self.lane_for_key(&file_key)
                };
                let old_lane = std::mem::replace(&mut conn.lane, new_lane.clone());
                let moved = self.detach_from_lane(&old_lane, conn_id, true);
                let mut lane = new_lane.lock();
                lane.add_conn(conn_id, conn.tx.clone());
                lane.pending.extend(moved);
                // A new window ends a stall, and a reconnect takes over
                // write jobs that waited in the gap.
                lane.stalled = false;
                crate::lane::pump(&new_lane, &mut lane);
            }
            conn.file_key = file_key;
            conn.name = name;
            conn.plugin_version = plugin_version;
        }
    }

    /// Writes the in-memory pairing token back to `<home>/token` when the
    /// file was deleted while the daemon runs. No-op without a home.
    pub(crate) fn restore_token_if_missing(&self) {
        let Some(home) = self.home.as_deref() else {
            return;
        };
        if self.token_restore_gave_up.load(Ordering::Relaxed) {
            return;
        }
        // The home folder is gone (purged): no write can work. Say so once, stop.
        if !home.is_dir() {
            self.token_restore_gave_up.store(true, Ordering::Relaxed);
            eprintln!(
                "turbofig: the home folder {} is gone; no longer restoring the pairing token file",
                home.display()
            );
            return;
        }
        let outcome =
            crate::token::restore_token_file(home, &self.token).map_err(|e| e.to_string());
        if let Some(line) = self.token_restore_log_line(outcome) {
            eprintln!("{line}");
        }
    }

    /// Maps one restore outcome to the line to log, or `None` when the line
    /// would only repeat the last failure. A success or a present file
    /// resets the failure memory, so a later failure logs again.
    fn token_restore_log_line(&self, outcome: Result<bool, String>) -> Option<String> {
        let mut last = self
            .token_restore_last_error
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match outcome {
            Ok(restored) => {
                *last = None;
                restored
                    .then(|| "turbofig: the pairing token file was missing; restored it".to_owned())
            }
            Err(msg) => {
                if last.as_deref() == Some(msg.as_str()) {
                    None
                } else {
                    let line = format!("turbofig: could not restore the pairing token file: {msg}");
                    *last = Some(msg);
                    Some(line)
                }
            }
        }
    }

    /// Ends the cold-start routing grace at once. For tests that expect an
    /// immediate `plugin_disconnected` from a fresh state.
    #[doc(hidden)]
    pub fn skip_cold_start_grace(&self) {
        self.grace_skipped.store(true, Ordering::Relaxed);
    }

    /// True while the daemon is younger than the cold-start window.
    /// A plugin that was open before a daemon (re)start needs up to ~2 s to
    /// reconnect, and several files reconnect one after another.
    pub(crate) fn daemon_is_young(&self) -> bool {
        !self.grace_skipped.load(Ordering::Relaxed)
            && self.started_at.elapsed() < crate::routing::COLD_START_WINDOW
    }

    /// True while the daemon is young and no plugin has ever announced a file.
    /// Routing waits for the first plugin (`routing::resolve_route_graced`)
    /// instead of failing at once. False for good after the first plugin.
    pub(crate) fn in_cold_start_grace(&self) -> bool {
        self.daemon_is_young() && self.first_named_ms.load(Ordering::Relaxed) == 0
    }

    /// True while the daemon is young and the first file announced itself
    /// less than `COLD_START_SETTLE` ago. A job with no target does not
    /// auto-pick a single file yet: other open files may still reconnect.
    pub(crate) fn in_cold_start_settle(&self) -> bool {
        let first = self.first_named_ms.load(Ordering::Relaxed);
        if first == 0 || !self.daemon_is_young() {
            return false;
        }
        let now = self.started_at.elapsed().as_millis() as u64 + 1;
        now.saturating_sub(first) < crate::routing::COLD_START_SETTLE.as_millis() as u64
    }

    /// Remove a connection from the registry. Call this when the socket closes.
    /// Also drops the connection's pending requests (their callers see a
    /// disconnect) and takes it out of its file's lane; a lane left with no
    /// connection is closed and removed. Records `last_disconnect` for
    /// `turbofig_status`'s "no plugin connected" reason text.
    pub(crate) fn remove_connection(&self, conn_id: u64) {
        let mut guard = self.connections.lock().unwrap_or_else(|e| e.into_inner());
        // The registry lock is held while the lane is updated, so a racing
        // `register_pending_if_connected` either sees the connection gone or
        // has already registered an entry that this removal then drops.
        if let Some(conn) = guard.remove(&conn_id) {
            self.detach_from_lane(&conn.lane, conn_id, false);
        }
        drop(guard);
        *self
            .last_disconnect
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
    }

    /// Milliseconds since any plugin connection last closed, or `None` if
    /// none ever has in this `AppState`'s lifetime. See `last_disconnect`.
    pub(crate) fn last_disconnect_ago_ms(&self) -> Option<u64> {
        self.last_disconnect
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .map(|at| at.elapsed().as_millis() as u64)
    }

    /// Return all connections as (conn_id, file_key, name) tuples.
    pub fn list_connections(&self) -> Vec<(u64, String, String)> {
        let guard = self.connections.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .iter()
            .map(|(id, c)| (*id, c.file_key.clone(), c.name.clone()))
            .collect()
    }

    /// Return the sole connection's (file_key, name) when exactly one exists.
    /// Returns None when there are zero or more than one connections.
    /// Kept for existing single-plugin WebSocket tests.
    pub fn plugin_snapshot(&self) -> Option<(String, String)> {
        let guard = self.connections.lock().unwrap_or_else(|e| e.into_inner());
        if guard.len() == 1 {
            guard
                .values()
                .next()
                .map(|c| (c.file_key.clone(), c.name.clone()))
        } else {
            None
        }
    }

    /// Return named connections (non-empty file_key only), deduped by
    /// file_key: when two live connections share a key (a reconnect, or a
    /// second window on the same file), only the newest (highest conn_id)
    /// survives into this list, so routing and the Ambiguous/status lists
    /// never show the same file twice. Sorted by (file_key, conn_id) for
    /// deterministic output.
    pub(crate) fn connections_named(
        &self,
    ) -> Vec<(u64, mpsc::UnboundedSender<String>, String, String, String)> {
        let connections = self.connections.lock().unwrap_or_else(|e| e.into_inner());
        let mut newest: HashMap<String, (u64, mpsc::UnboundedSender<String>, String, String)> =
            HashMap::new();
        for (id, c) in connections.iter() {
            if c.file_key.is_empty() {
                continue;
            }
            let keep = match newest.get(&c.file_key) {
                Some((existing_id, _, _, _)) => *id > *existing_id,
                None => true,
            };
            if keep {
                newest.insert(
                    c.file_key.clone(),
                    (*id, c.tx.clone(), c.name.clone(), c.plugin_version.clone()),
                );
            }
        }
        let mut v: Vec<_> = newest
            .into_iter()
            .map(|(fk, (id, tx, name, plugin_version))| (id, tx, fk, name, plugin_version))
            .collect();
        v.sort_by(|a, b| a.2.cmp(&b.2).then(a.0.cmp(&b.0)));
        v
    }

    /// Return all named connections as JSON objects for status and error
    /// responses. Dedupes a shared file_key the same way `connections_named`
    /// does, so status output never lists the same file twice. Each entry
    /// carries `pluginVersion` (empty string when not yet announced) and, if
    /// it differs from the daemon's own `CARGO_PKG_VERSION`, a `warning`
    /// telling the caller to reopen the plugin. Never includes the pairing
    /// token: nothing here reads `AppState::token()`.
    pub(crate) fn named_connections_json(&self) -> Vec<Value> {
        self.connections_named()
            .into_iter()
            .map(|(id, _, fk, name, plugin_version)| {
                let mut obj = serde_json::json!({
                    "fileKey": fk,
                    "name": name,
                });
                let map = obj.as_object_mut().expect("json!({}) is always an object");
                // The daemon version is the expected value: say nothing then.
                if plugin_version != env!("CARGO_PKG_VERSION") {
                    map.insert(
                        "pluginVersion".to_owned(),
                        Value::from(plugin_version.clone()),
                    );
                }
                if let Some(warning) = version_mismatch_warning(&plugin_version) {
                    map.insert("warning".to_owned(), Value::String(warning));
                }
                // Omit fields that only say "nothing is happening": 0, null, false.
                let stats = self.queue_stats(id);
                if stats.pending_jobs > 0 {
                    map.insert("pendingJobs".to_owned(), Value::from(stats.pending_jobs));
                }
                if stats.in_flight > 0 {
                    map.insert("inFlight".to_owned(), Value::from(stats.in_flight));
                }
                if stats.queued > 0 {
                    map.insert("queued".to_owned(), Value::from(stats.queued));
                }
                if let Some(age) = stats.oldest_pending_age_ms {
                    map.insert("oldestPendingAgeMs".to_owned(), Value::from(age));
                }
                if let Some(ago) = stats.last_job_completed_ago_ms {
                    map.insert("lastJobCompletedAgoMs".to_owned(), Value::from(ago));
                }
                if stats.saturated {
                    map.insert("saturated".to_owned(), Value::from(true));
                }
                if stats.stalled {
                    map.insert("stalled".to_owned(), Value::from(true));
                }
                obj
            })
            .collect()
    }

    /// Build the queue-health snapshot for `conn_id`'s file. See `QueueStats`.
    pub(crate) fn queue_stats(&self, conn_id: u64) -> QueueStats {
        let now = Instant::now();
        let Some(cell) = self.lane_of(conn_id) else {
            return QueueStats {
                pending_jobs: 0,
                in_flight: 0,
                queued: 0,
                oldest_pending_age_ms: None,
                last_job_completed_ago_ms: None,
                saturated: false,
                stalled: false,
            };
        };
        let lane = cell.lock();
        let pending_jobs = lane.pending.len();
        let oldest = lane.pending.values().map(|e| e.registered_at).min();
        let in_flight = usize::from(lane.write_busy);
        let queued = lane.queue.len();
        let stalled = lane.stalled;
        let last_completed = lane.last_completed;
        drop(lane);

        QueueStats {
            pending_jobs,
            in_flight,
            queued,
            oldest_pending_age_ms: oldest.map(|i| now.duration_since(i).as_millis() as u64),
            last_job_completed_ago_ms: last_completed
                .map(|i| now.duration_since(i).as_millis() as u64),
            saturated: queued >= self.max_inflight || queued >= crate::lane::MAX_QUEUED_PER_FILE,
            stalled,
        }
    }

    /// True when any connected file's admission lane is currently saturated.
    /// `turbofig_status`, the bridge status op, and `/health` all surface
    /// this as a single top-level `"saturated"` boolean, so a caller does not
    /// have to scan every entry in `plugins`/`connectedFiles` itself to learn
    /// whether the daemon is under load right now.
    pub fn any_saturated(&self) -> bool {
        self.connections_named()
            .into_iter()
            .any(|(id, ..)| self.queue_stats(id).saturated)
    }

    /// Look up the file key paired to an MCP session, if any and not expired.
    /// An expired pairing is pruned on read. Public so an integration test can
    /// poll for "the pairing landed" instead of a fixed sleep.
    pub fn session_lookup(&self, sid: &str) -> Option<String> {
        let mut guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        match guard.get(sid) {
            Some((fk, at)) if at.elapsed() < SESSION_TTL => Some(fk.clone()),
            Some(_) => {
                guard.remove(sid);
                None
            }
            None => None,
        }
    }

    /// Record (or refresh) a session-to-file pairing.
    /// Prunes expired pairings, then evicts the oldest over SESSION_CAP.
    pub(crate) fn session_insert(&self, sid: &str, file_key: &str) {
        let mut guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        guard.retain(|_, (_, at)| now.duration_since(*at) < SESSION_TTL);
        if guard.len() >= SESSION_CAP && !guard.contains_key(sid) {
            if let Some(oldest_key) = guard
                .iter()
                .min_by_key(|(_, (_, at))| *at)
                .map(|(k, _)| k.clone())
            {
                guard.remove(&oldest_key);
            }
        }
        guard.insert(sid.to_owned(), (file_key.to_owned(), now));
    }

    /// Remove a session pairing, e.g. when its target file key no longer resolves.
    pub(crate) fn session_remove(&self, sid: &str) {
        let mut guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        guard.remove(sid);
    }

    /// Register a pending request tagged with the owning connection, but only
    /// if `conn_id` is still present in the registry.
    ///
    /// Holds the connections lock for the whole check-then-register sequence,
    /// so a socket close racing this call cannot land between "the connection
    /// looked live" and "the pending entry was registered": `remove_connection`
    /// takes the same lock, so it either removed the connection before we
    /// checked (we return None) or must wait for us to finish (and then
    /// `cancel_pending_for_conn` correctly cancels the entry we just made).
    ///
    /// Returns the allocated request id, a receiver that resolves when the
    /// plugin replies, and the shared `started` flag `mark_started` sets once
    /// a STARTED frame for this id arrives (read by `plugin_call::call_plugin`
    /// after a timeout or disconnect to build a `not_started`/`started_unknown`
    /// response). Returns `None` if the connection is already gone.
    #[cfg(test)]
    pub(crate) fn register_pending_if_connected(
        &self,
        conn_id: u64,
    ) -> Option<(u64, oneshot::Receiver<Value>, Arc<AtomicBool>)> {
        self.register_pending_kind(conn_id, None)
    }

    /// `register_pending_if_connected` for a request of a known kind.
    /// `hold_max` is `Some` for a write job (`EXECUTE`): when it ends
    /// `started_unknown`, the file's write slot is held for at most that long
    /// (see `lane::Hold`).
    pub(crate) fn register_pending_kind(
        &self,
        conn_id: u64,
        hold_max: Option<Duration>,
    ) -> Option<(u64, oneshot::Receiver<Value>, Arc<AtomicBool>)> {
        let connections = self.connections.lock().unwrap_or_else(|e| e.into_inner());
        let conn = connections.get(&conn_id)?;
        let mut lane = conn.lane.lock();
        // A lane being removed takes no new request (checked under its own
        // mutex), so a caller racing the close never strands an entry.
        if lane.closed {
            return None;
        }
        let id = self.counter.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        let started = Arc::new(AtomicBool::new(false));
        lane.pending.insert(
            id,
            PendingEntry {
                conn_id,
                registered_at: Instant::now(),
                started: started.clone(),
                hold_max,
                tx,
            },
        );
        Some((id, rx, started))
    }

    /// Marks the pending write `id` on `conn_id` as sent, under the lane
    /// lock. True when the entry is still there. False when it is gone, for
    /// one of 2 reasons. The plugin replied first and `resolve` took the
    /// entry: the caller returns that reply. Or the connection closed between
    /// the send and this call: the removal dropped the entry without a hold,
    /// and the caller reports `Disconnected(true)` (`started_unknown`) and
    /// calls `hold_sent_after_close`. The registry lock stays held, as in
    /// `cancel_pending`, so the entry cannot move lanes in between.
    pub(crate) fn mark_sent(&self, id: u64, conn_id: u64) -> bool {
        let connections = self.connections.lock().unwrap_or_else(|e| e.into_inner());
        let Some(conn) = connections.get(&conn_id) else {
            return false;
        };
        let lane = conn.lane.lock();
        match lane.pending.get(&id) {
            Some(entry) if entry.conn_id == conn_id => {
                entry.started.store(true, Ordering::SeqCst);
                true
            }
            _ => false,
        }
    }

    /// A write `id` was sent, and its connection closed before `mark_sent`
    /// ran, so the removal set no hold. The plugin may have the job. While
    /// the file's lane is still open (the reconnect grace keeps it), expect
    /// the late result and hold the write slot, as for a UI reconnect. A
    /// closed lane needs no hold: no plugin can take a next write on it.
    pub(crate) fn hold_sent_after_close(&self, cell: &Arc<LaneCell>, id: u64, max: Duration) {
        let mut lane = cell.lock();
        if !lane.closed {
            self.note_unknown(cell, &mut lane, id, max);
        }
    }

    /// Record that the plugin has dequeued and begun running the job tagged
    /// `id`, i.e. a STARTED frame arrived on `conn_id`. Only sets the flag
    /// when `conn_id` matches the connection the request was registered
    /// against, for the same forgery reason `resolve` checks it: a STARTED
    /// claiming an id owned by a different connection is ignored. A no-op
    /// for an unknown or already-resolved id. Only the frame's own lane is
    /// searched.
    pub(crate) fn mark_started(&self, id: u64, conn_id: u64) {
        let Some(cell) = self.lane_of(conn_id) else {
            return;
        };
        let mut lane = cell.lock();
        // Any frame from the plugin proves its main thread runs again.
        lane.stalled = false;
        if let Some(entry) = lane.pending.get(&id) {
            if entry.conn_id == conn_id {
                entry.started.store(true, Ordering::SeqCst);
            }
        }
    }

    /// Resolve a pending request with the plugin's response value.
    ///
    /// Only resolves when `conn_id` matches the connection the request was
    /// registered against. A RESULT frame claiming an id owned by a different
    /// connection is dropped silently: without this check, any connection
    /// (including a null-origin WebSocket from an untrusted web page) could
    /// guess or brute-force a live request id and forge its result.
    /// Silently ignores unknown request IDs. Only the frame's own lane is
    /// searched, so a frame never touches another file's requests.
    pub(crate) fn resolve(&self, id: u64, conn_id: u64, value: Value) {
        let Some(cell) = self.lane_of(conn_id) else {
            return;
        };
        let mut lane = cell.lock();
        // Any frame from the plugin, a late reply too, proves its main
        // thread runs again: the stall ends.
        lane.stalled = false;
        match lane.pending.get(&id).map(|e| e.conn_id) {
            Some(owner) if owner == conn_id => {
                if let Some(entry) = lane.pending.remove(&id) {
                    // A write job that the plugin itself reports as
                    // `started_unknown` may still run: hold the file's write
                    // slot and expect its late result. This runs here, on the
                    // frame's own task, so a `LATE_RESULT` right behind this
                    // reply always finds its entry.
                    if let Some(max) = entry.hold_max {
                        if is_started_unknown(&value) {
                            self.note_unknown(&cell, &mut lane, id, max);
                        }
                    }
                    let _ = entry.tx.send(value);
                }
            }
            // Owned by a different connection: leave it in place for its
            // rightful owner, and drop this forged reply.
            Some(_) => {}
            // No caller waits: a reply after the caller's deadline. When it
            // is the real outcome of a job we expect, it ends the hold. The
            // plugin's own `started_unknown` reply does not: the job may
            // still run.
            None => {
                if !is_started_unknown(&value) {
                    self.finish_late(&cell, &mut lane, id, &value);
                }
            }
        }
    }

    /// A job `id` on this lane ended `started_unknown` and may still run:
    /// expect its late result and hold the write slot for at most `max`.
    /// Call with the lane locked.
    pub(crate) fn note_unknown(
        &self,
        cell: &Arc<LaneCell>,
        lane: &mut crate::lane::Lane,
        id: u64,
        max: Duration,
    ) {
        self.late.expect(id, &cell.key);
        crate::lane::start_hold(cell, lane, id, hold_for(max));
    }

    /// Stores the real outcome of job `id` when the job is one we expect,
    /// then ends its hold. Call with the lane locked.
    fn finish_late(
        &self,
        cell: &Arc<LaneCell>,
        lane: &mut crate::lane::Lane,
        id: u64,
        value: &Value,
    ) {
        if !matches!(self.late.lookup(id), crate::late::Lookup::Running) {
            return;
        }
        let (reply, _) = crate::ops::execute_reply(value);
        if self.late.complete(id, &cell.key, reply) {
            crate::lane::end_hold(cell, lane, id);
        }
    }

    /// A `LATE_RESULT` frame: the real outcome of a job that ended after its
    /// deadline. It counts only from a connection on the job's own file, and
    /// only for a job the daemon expects (`started_unknown` was answered).
    pub(crate) fn late_result(&self, id: u64, conn_id: u64, value: &Value) {
        let Some(cell) = self.lane_of(conn_id) else {
            return;
        };
        let mut lane = cell.lock();
        lane.stalled = false;
        self.finish_late(&cell, &mut lane, id, value);
    }

    /// Remove and drop the oneshot sender for `id`, registered on `conn_id`.
    /// Call this when a request times out to prevent a pending-map leak.
    /// Silently ignores unknown IDs and a connection that is already gone
    /// (its entries went with it).
    pub(crate) fn cancel_pending(&self, conn_id: u64, id: u64) {
        // The registry lock stays held so the entry cannot move lanes (a
        // FILE_INFO that renames the file) between the lookup and the removal.
        let connections = self.connections.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(conn) = connections.get(&conn_id) {
            let mut lane = conn.lane.lock();
            if let Some(entry) = lane.pending.remove(&id) {
                // A write job that had started and now loses its caller (a
                // timeout, or a dropped call) may still run in the plugin.
                if let Some(max) = entry.hold_max {
                    if entry.started.load(Ordering::SeqCst) {
                        self.note_unknown(&conn.lane, &mut lane, id, max);
                    }
                }
            }
        }
    }

    /// Drop every pending sender whose conn_id matches.
    /// Call this when a socket closes so only that file's in-flight requests fail.
    /// Other files' pending requests are not affected. `remove_connection`
    /// already does this for a closed connection.
    pub(crate) fn cancel_pending_for_conn(&self, conn_id: u64) {
        if let Some(cell) = self.lane_of(conn_id) {
            cell.lock()
                .pending
                .retain(|_, entry| entry.conn_id != conn_id);
        }
    }

    /// Number of currently pending requests. Lets a test observe that a
    /// cancelled or dropped call actually cleared its pending entry, or that
    /// an in-flight request has been registered, without the pending map
    /// itself being part of the day-to-day public API. Public (not
    /// `cfg(test)`-gated) so an integration test in `daemon/tests/` can poll
    /// it too, not only a unit test compiled inside this crate.
    pub fn pending_len(&self) -> usize {
        let lanes: Vec<Arc<LaneCell>> = {
            let connections = self.connections.lock().unwrap_or_else(|e| e.into_inner());
            let mut v: Vec<Arc<LaneCell>> = Vec::new();
            for conn in connections.values() {
                if !v.iter().any(|l| Arc::ptr_eq(l, &conn.lane)) {
                    v.push(conn.lane.clone());
                }
            }
            v
        };
        lanes.iter().map(|l| l.lock().pending.len()).sum()
    }
}

/// True for a plugin reply that says the job started and its outcome is not
/// known (`started_unknown`).
fn is_started_unknown(v: &Value) -> bool {
    v.get("ok").and_then(Value::as_bool) == Some(false)
        && v.get("code").and_then(Value::as_str) == Some("started_unknown")
}

/// Shortest write hold: a very small run budget must not leave a job that
/// runs on with no hold at all.
const HOLD_MIN: Duration = Duration::from_secs(5);

/// How long to hold the write slot after a job with run budget `budget` ended
/// `started_unknown`: the budget, between `HOLD_MIN` and `lane::HOLD_CAP`.
pub(crate) fn hold_for(budget: Duration) -> Duration {
    budget.clamp(HOLD_MIN, crate::lane::HOLD_CAP)
}

impl Default for AppState {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Arc;

    #[test]
    fn connections_lock_recovers_from_poison() {
        let state = Arc::new(AppState::with_timeout(Duration::from_millis(100)));
        let state_for_thread = state.clone();

        let handle = std::thread::spawn(move || {
            let _guard = state_for_thread
                .connections
                .lock()
                .expect("initial lock in poison thread");
            panic!("intentional poison for test");
        });
        let _ = handle.join();

        let (tx, _rx) = mpsc::unbounded_channel::<String>();
        let conn_id = state.add_connection(tx);
        assert!(conn_id > 0, "add_connection must succeed after poison");

        let conns = state.list_connections();
        assert_eq!(
            conns.len(),
            1,
            "list_connections must see the added connection"
        );
    }

    #[tokio::test]
    async fn cancel_pending_for_conn_drops_only_that_conns_entries() {
        let state = Arc::new(AppState::with_timeout(Duration::from_millis(100)));
        let (tx1, _rx1) = mpsc::unbounded_channel::<String>();
        let (tx2, _rx2) = mpsc::unbounded_channel::<String>();
        let conn1 = state.add_connection(tx1);
        let conn2 = state.add_connection(tx2);
        state.set_connection_info(conn1, "fk1".to_owned(), "File 1".to_owned());
        state.set_connection_info(conn2, "fk2".to_owned(), "File 2".to_owned());

        let (id1, rx1, _started1) = state
            .register_pending_if_connected(conn1)
            .expect("conn1 live");
        let (id2, rx2, _started2) = state
            .register_pending_if_connected(conn2)
            .expect("conn2 live");

        state.cancel_pending_for_conn(conn1);

        assert!(rx1.await.is_err(), "rx1 must be cancelled");

        state.resolve(id2, conn2, json!({"ok": true}));
        let val = rx2.await.expect("rx2 must still resolve");
        assert_eq!(val["ok"], json!(true));
        let _ = id1;
    }

    #[test]
    fn two_connections_coexist_in_registry() {
        let state = AppState::with_timeout(Duration::from_millis(100));
        let (tx1, _rx1) = mpsc::unbounded_channel::<String>();
        let (tx2, _rx2) = mpsc::unbounded_channel::<String>();
        let conn1 = state.add_connection(tx1);
        let conn2 = state.add_connection(tx2);
        state.set_connection_info(conn1, "fk1".to_owned(), "File 1".to_owned());
        state.set_connection_info(conn2, "fk2".to_owned(), "File 2".to_owned());

        let connections = state.list_connections();
        assert_eq!(connections.len(), 2, "both connections must be listed");
        let fks: Vec<&str> = connections.iter().map(|(_, fk, _)| fk.as_str()).collect();
        assert!(fks.contains(&"fk1") && fks.contains(&"fk2"));
    }

    #[tokio::test]
    async fn two_connections_on_the_same_file_key_both_stay_registered() {
        // Two windows on the same file, or a reconnect before the old socket
        // dies: neither connection evicts the other, so a later FILE_INFO
        // from either one (e.g. after both re-announce on a file rename)
        // never knocks the other out of the registry.
        let state = AppState::with_timeout(Duration::from_millis(100));
        let (tx1, _rx1) = mpsc::unbounded_channel::<String>();
        let (tx2, _rx2) = mpsc::unbounded_channel::<String>();
        let conn1 = state.add_connection(tx1);
        state.set_connection_info(conn1, "dup".to_owned(), "First".to_owned());

        let (_id, mut pending_rx, _started) = state
            .register_pending_if_connected(conn1)
            .expect("conn1 live");

        let conn2 = state.add_connection(tx2);
        state.set_connection_info(conn2, "dup".to_owned(), "Second".to_owned());

        let connections = state.list_connections();
        assert_eq!(
            connections.len(),
            2,
            "both connections must stay registered"
        );

        assert!(
            pending_rx.try_recv().is_err(),
            "conn1's in-flight request must not be resolved or cancelled yet"
        );
    }

    #[tokio::test]
    async fn connecting_a_second_window_on_the_same_file_key_does_not_cancel_the_olders_in_flight_jobs(
    ) {
        let state = AppState::with_timeout(Duration::from_millis(200));
        let (tx1, _rx1) = mpsc::unbounded_channel::<String>();
        let (tx2, _rx2) = mpsc::unbounded_channel::<String>();
        let conn1 = state.add_connection(tx1);
        state.set_connection_info(conn1, "dup".to_owned(), "First".to_owned());
        let (id, rx, _started) = state
            .register_pending_if_connected(conn1)
            .expect("conn1 live");

        let conn2 = state.add_connection(tx2);
        state.set_connection_info(conn2, "dup".to_owned(), "Second".to_owned());

        // The older connection's in-flight job must still be answerable: no
        // eviction ever cancelled it.
        state.resolve(id, conn1, json!({"ok": true}));
        let val = rx
            .await
            .expect("conn1's in-flight job must not be cancelled");
        assert_eq!(val["ok"], json!(true));
    }

    #[test]
    fn connections_named_dedupes_by_file_key_keeping_the_newest_conn_id() {
        let state = AppState::with_timeout(Duration::from_millis(100));
        let (tx1, _rx1) = mpsc::unbounded_channel::<String>();
        let (tx2, _rx2) = mpsc::unbounded_channel::<String>();
        let conn1 = state.add_connection(tx1);
        let conn2 = state.add_connection(tx2);
        // The older connection (lower conn_id) re-announces after the newer
        // one: call order must not matter, only conn_id.
        state.set_connection_info(conn2, "dup".to_owned(), "Second".to_owned());
        state.set_connection_info(conn1, "dup".to_owned(), "First".to_owned());

        let named = state.connections_named();
        assert_eq!(named.len(), 1, "a shared file_key must dedupe to one entry");
        assert_eq!(
            named[0].0, conn2,
            "the highest conn_id must win regardless of announce order"
        );
        assert_eq!(
            state.list_connections().len(),
            2,
            "both connections still coexist"
        );
    }

    #[test]
    fn connections_named_falls_back_to_the_older_connection_when_the_newest_closes() {
        let state = AppState::with_timeout(Duration::from_millis(100));
        let (tx1, _rx1) = mpsc::unbounded_channel::<String>();
        let (tx2, _rx2) = mpsc::unbounded_channel::<String>();
        let conn1 = state.add_connection(tx1);
        let conn2 = state.add_connection(tx2);
        state.set_connection_info(conn1, "dup".to_owned(), "First".to_owned());
        state.set_connection_info(conn2, "dup".to_owned(), "Second".to_owned());

        state.remove_connection(conn2);

        let named = state.connections_named();
        assert_eq!(named.len(), 1);
        assert_eq!(
            named[0].0, conn1,
            "routing must fall back to the older, still-open window"
        );
    }

    #[test]
    fn named_connections_json_dedupes_by_file_key() {
        let state = AppState::with_timeout(Duration::from_millis(100));
        let (tx1, _rx1) = mpsc::unbounded_channel::<String>();
        let (tx2, _rx2) = mpsc::unbounded_channel::<String>();
        let conn1 = state.add_connection(tx1);
        let conn2 = state.add_connection(tx2);
        state.set_connection_info(conn1, "dup".to_owned(), "First".to_owned());
        state.set_connection_info(conn2, "dup".to_owned(), "Second".to_owned());

        let json = state.named_connections_json();
        assert_eq!(
            json.len(),
            1,
            "status output must not list the same file key twice"
        );
    }

    #[test]
    fn version_mismatch_warning_is_none_for_empty_or_matching_version() {
        assert_eq!(version_mismatch_warning(""), None);
        assert_eq!(version_mismatch_warning(env!("CARGO_PKG_VERSION")), None);
    }

    #[test]
    fn version_mismatch_warning_fires_for_a_different_version() {
        let warning = version_mismatch_warning("0.0.1-not-the-daemon-version");
        assert_eq!(
            warning,
            Some("reopen the turbofig plugin in Figma".to_owned())
        );
    }

    #[test]
    fn named_connections_json_carries_plugin_version_and_no_warning_when_matching() {
        let state = AppState::with_timeout(Duration::from_millis(100));
        let (tx, _rx) = mpsc::unbounded_channel::<String>();
        let conn = state.add_connection(tx);
        state.set_connection_info_with_version(
            conn,
            "fk1".to_owned(),
            "File 1".to_owned(),
            env!("CARGO_PKG_VERSION").to_owned(),
        );

        let json = state.named_connections_json();
        assert_eq!(json.len(), 1);
        assert!(
            json[0].get("pluginVersion").is_none(),
            "a matching plugin version must be omitted"
        );
        assert!(json[0].get("warning").is_none());
    }

    #[test]
    fn named_connections_json_warns_on_a_mismatched_plugin_version() {
        let state = AppState::with_timeout(Duration::from_millis(100));
        let (tx, _rx) = mpsc::unbounded_channel::<String>();
        let conn = state.add_connection(tx);
        state.set_connection_info_with_version(
            conn,
            "fk1".to_owned(),
            "File 1".to_owned(),
            "0.0.1-old".to_owned(),
        );

        let json = state.named_connections_json();
        assert_eq!(json[0]["warning"], "reopen the turbofig plugin in Figma");
    }

    #[test]
    fn named_connections_json_never_includes_the_token() {
        let state = AppState::with_timeout(Duration::from_millis(100));
        let (tx, _rx) = mpsc::unbounded_channel::<String>();
        let conn = state.add_connection(tx);
        state.set_connection_info_with_version(
            conn,
            "fk1".to_owned(),
            "File 1".to_owned(),
            "x".to_owned(),
        );
        let json = state.named_connections_json();
        let serialized = serde_json::to_string(&json).expect("serialize");
        assert!(!serialized.contains(state.token()));
    }

    #[test]
    fn token_restore_logs_a_repeated_failure_once_and_again_after_a_success() {
        let state = AppState::with_timeout(Duration::from_millis(100));
        let fail = || Err::<bool, String>("denied".to_owned());
        assert!(state.token_restore_log_line(fail()).is_some());
        assert!(state.token_restore_log_line(fail()).is_none());
        assert!(state
            .token_restore_log_line(Err("other".to_owned()))
            .is_some());
        assert!(state.token_restore_log_line(Ok(true)).is_some());
        assert!(state.token_restore_log_line(fail()).is_some());
    }

    #[test]
    fn token_restore_gives_up_when_the_home_folder_is_gone() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path().join("home");
        std::fs::create_dir(&home).expect("mkdir");
        let state = AppState::new_with_token("t".repeat(64), &home);
        std::fs::remove_dir_all(&home).expect("rm");
        state.restore_token_if_missing();
        assert!(state.token_restore_gave_up.load(Ordering::Relaxed));
        // A recreated home is not touched: the restore stopped for good.
        std::fs::create_dir(&home).expect("mkdir");
        state.restore_token_if_missing();
        assert!(!home.join("token").exists());
    }

    #[test]
    fn mark_plugin_seen_is_a_no_op_without_a_real_home() {
        // with_timeout never sets plugin_seen_path; calling mark_plugin_seen
        // must never touch any real directory.
        let state = AppState::with_timeout(Duration::from_millis(100));
        state.mark_plugin_seen();
    }

    #[test]
    fn mark_plugin_seen_writes_the_marker_under_a_new_with_token_home() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let state = AppState::new_with_token("tok".to_owned(), tmp.path());
        state.mark_plugin_seen();
        assert!(tmp.path().join("plugin-seen").exists());
    }

    #[test]
    fn uptime_seconds_starts_at_zero_and_is_never_negative() {
        let state = AppState::with_timeout(Duration::from_millis(100));
        // Can only assert it is a small, sane value right after construction;
        // elapsed() can never be negative by construction (Instant-based).
        assert!(state.uptime_seconds() < 5);
    }

    #[test]
    fn jobs_in_flight_is_zero_with_no_guards_held() {
        let state = AppState::with_timeout(Duration::from_millis(100));
        assert_eq!(state.jobs_in_flight(), 0);
    }

    #[test]
    fn try_begin_draining_only_lets_the_first_caller_through() {
        let state = AppState::with_timeout(Duration::from_millis(100));
        assert!(!state.is_draining());
        assert!(
            state.try_begin_draining(),
            "the first caller must make the transition"
        );
        assert!(state.is_draining());
        assert!(
            !state.try_begin_draining(),
            "a second caller must see draining already true and get false back"
        );
        assert!(
            !state.try_begin_draining(),
            "repeated calls after the first must keep returning false"
        );
    }

    #[test]
    fn stop_requested_is_set_independently_of_try_begin_draining() {
        let state = AppState::with_timeout(Duration::from_millis(100));
        assert!(!state.stop_requested());
        // A restart already began draining; a later stop must still record
        // itself even though it loses the try_begin_draining race.
        assert!(state.try_begin_draining());
        assert!(!state.try_begin_draining());
        state.request_stop();
        assert!(state.stop_requested());
    }

    #[test]
    fn begin_job_counts_a_job_until_its_guard_drops() {
        let state = AppState::with_timeout(Duration::from_millis(100));
        let guard = state.begin_job();
        assert_eq!(state.jobs_in_flight(), 1);
        drop(guard);
        assert_eq!(state.jobs_in_flight(), 0);
    }

    #[test]
    fn begin_job_counts_each_concurrent_job_independently() {
        let state = AppState::with_timeout(Duration::from_millis(100));
        let first = state.begin_job();
        let second = state.begin_job();
        assert_eq!(state.jobs_in_flight(), 2);
        drop(first);
        assert_eq!(state.jobs_in_flight(), 1);
        drop(second);
        assert_eq!(state.jobs_in_flight(), 0);
    }

    #[test]
    fn set_connection_info_on_an_unregistered_conn_id_is_a_no_op() {
        let state = AppState::with_timeout(Duration::from_millis(100));
        // No add_connection call: 42 is never registered.
        state.set_connection_info(42, "fk1".to_owned(), "Ghost".to_owned());
        assert!(
            state.list_connections().is_empty(),
            "a message from an unregistered conn_id must not create an entry"
        );
    }

    #[test]
    fn resolve_ignores_a_result_from_a_connection_that_does_not_own_it() {
        // A RESULT frame claiming an id that belongs to a different
        // connection must be dropped, not resolved: otherwise a second
        // connection (e.g. a forged null-origin WebSocket) could answer on
        // another file's behalf.
        let state = AppState::with_timeout(Duration::from_millis(200));
        let (tx, _rx) = mpsc::unbounded_channel::<String>();
        let conn_id = state.add_connection(tx);
        let (id, mut rx, _started) = state
            .register_pending_if_connected(conn_id)
            .expect("conn live");

        // Attacker claims a different conn_id (e.g. its own connection's id).
        state.resolve(id, conn_id + 999, json!({"ok": true, "forged": true}));
        assert!(
            rx.try_recv().is_err(),
            "a forged RESULT from another connection must not resolve the request"
        );

        // The rightful connection can still resolve it afterwards.
        state.resolve(id, conn_id, json!({"ok": true, "forged": false}));
        let val = rx.try_recv().expect("the rightful RESULT must resolve");
        assert_eq!(val["forged"], json!(false));
    }

    #[test]
    fn register_pending_if_connected_returns_none_for_a_closed_connection() {
        let state = AppState::with_timeout(Duration::from_millis(100));
        assert!(
            state.register_pending_if_connected(999).is_none(),
            "an unknown conn_id must not register a pending entry"
        );
    }

    #[test]
    fn sanitize_name_strips_control_characters_and_caps_length() {
        let raw = format!("a\u{0007}b\nc{}", "x".repeat(300));
        let cleaned = sanitize_name(&raw);
        assert!(!cleaned.contains('\u{0007}'));
        assert!(!cleaned.contains('\n'));
        assert!(cleaned.len() <= MAX_NAME_LEN);
    }

    #[test]
    fn set_connection_info_sanitizes_the_stored_name() {
        let state = AppState::with_timeout(Duration::from_millis(100));
        let (tx, _rx) = mpsc::unbounded_channel::<String>();
        let conn_id = state.add_connection(tx);
        state.set_connection_info(conn_id, "fk".to_owned(), "bad\u{0007}name".to_owned());
        let (_, _, name) = state
            .list_connections()
            .into_iter()
            .find(|(id, _, _)| *id == conn_id)
            .expect("connection present");
        assert_eq!(name, "badname");
    }

    #[test]
    fn session_pairing_round_trips() {
        let state = AppState::with_timeout(Duration::from_millis(100));
        assert_eq!(state.session_lookup("s1"), None);
        state.session_insert("s1", "fk1");
        assert_eq!(state.session_lookup("s1"), Some("fk1".to_owned()));
        state.session_remove("s1");
        assert_eq!(state.session_lookup("s1"), None);
    }

    #[test]
    fn session_insert_evicts_oldest_past_cap() {
        let state = AppState::with_timeout(Duration::from_millis(100));
        for i in 0..SESSION_CAP {
            state.session_insert(&format!("s{i}"), "fk");
        }
        // One more insert must evict the oldest (s0) rather than grow unbounded.
        state.session_insert("s-new", "fk");
        assert_eq!(
            state.session_lookup("s0"),
            None,
            "oldest session must be evicted"
        );
        assert_eq!(state.session_lookup("s-new"), Some("fk".to_owned()));
    }

    /// A state with `max_inflight` and one named connection per key.
    fn admission_state(max_inflight: usize, keys: &[&str]) -> (Arc<AppState>, Vec<u64>) {
        let state = Arc::new(AppState::with_timeout_and_max_inflight(
            Duration::from_millis(100),
            max_inflight,
        ));
        let ids = keys
            .iter()
            .map(|k| {
                let (tx, _rx) = mpsc::unbounded_channel::<String>();
                let id = state.add_connection(tx);
                state.set_connection_info(id, (*k).to_owned(), (*k).to_owned());
                id
            })
            .collect();
        (state, ids)
    }

    #[test]
    fn two_windows_on_one_file_share_one_plugin_slot() {
        let (state, ids) = admission_state(1, &["dup", "dup"]);
        let c0 = state.lane_of(ids[0]).unwrap();
        let c1 = state.lane_of(ids[1]).unwrap();
        assert!(Arc::ptr_eq(&c0, &c1));
        let held = match crate::lane::enter_write(&c0, "") {
            crate::lane::Enter::Ready(a) => a,
            _ => panic!("a free slot is granted at once"),
        };
        assert!(
            matches!(
                crate::lane::enter_write(&c1, ""),
                crate::lane::Enter::Wait(_)
            ),
            "the second window's job waits for the same file's slot"
        );
        drop(held);
    }

    #[test]
    fn a_slot_ticket_drop_frees_the_slot_and_records_last_completed() {
        let (state, ids) = admission_state(1, &["fk1"]);
        let cell = state.lane_of(ids[0]).unwrap();
        let stats_before = state.queue_stats(ids[0]);
        assert_eq!(stats_before.in_flight, 0);
        assert!(stats_before.last_job_completed_ago_ms.is_none());

        let admitted = match crate::lane::enter_write(&cell, "") {
            crate::lane::Enter::Ready(a) => a,
            _ => panic!("a free slot is granted at once"),
        };
        assert_eq!(state.queue_stats(ids[0]).in_flight, 1);
        drop(admitted);

        let stats_after = state.queue_stats(ids[0]);
        assert_eq!(stats_after.in_flight, 0);
        assert!(stats_after.last_job_completed_ago_ms.is_some());
    }

    #[test]
    fn queue_stats_saturated_when_the_queue_reaches_max_inflight() {
        let (state, ids) = admission_state(2, &["fk1"]);
        let cell = state.lane_of(ids[0]).unwrap();
        assert!(!state.queue_stats(ids[0]).saturated);
        let held = crate::lane::enter_write(&cell, "");
        let w1 = crate::lane::enter_write(&cell, "a");
        assert!(!state.queue_stats(ids[0]).saturated, "1 waiter of 2");
        let w2 = crate::lane::enter_write(&cell, "b");
        let stats = state.queue_stats(ids[0]);
        assert_eq!((stats.in_flight, stats.queued), (1, 2));
        assert!(stats.saturated, "2 waiters reach the limit");
        drop((held, w1, w2));
    }

    #[tokio::test]
    async fn resolve_and_mark_started_only_touch_the_frame_owners_lane() {
        // Two files, one request each. A frame from file 2's connection
        // that names file 1's request id is ignored: it searches only its
        // own lane.
        let (state, ids) = admission_state(4, &["fk1", "fk2"]);
        let (id1, mut rx1, started1) = state.register_pending_if_connected(ids[0]).unwrap();
        state.mark_started(id1, ids[1]);
        state.resolve(id1, ids[1], json!({"forged": true}));
        assert!(!started1.load(Ordering::SeqCst));
        assert!(rx1.try_recv().is_err());
        state.resolve(id1, ids[0], json!({"ok": true}));
        assert_eq!(rx1.try_recv().unwrap()["ok"], json!(true));
    }

    #[tokio::test]
    async fn a_pending_request_moves_with_its_connection_when_file_info_names_the_file() {
        let state = AppState::with_timeout(Duration::from_millis(100));
        let (tx, _rx) = mpsc::unbounded_channel::<String>();
        let conn = state.add_connection(tx);
        let (id, mut rx, _) = state.register_pending_if_connected(conn).unwrap();
        state.set_connection_info(conn, "fk1".to_owned(), "F".to_owned());
        assert_eq!(state.pending_len(), 1);
        state.resolve(id, conn, json!({"ok": true}));
        assert_eq!(rx.try_recv().unwrap()["ok"], json!(true));
        assert_eq!(state.pending_len(), 0);
    }

    #[tokio::test]
    async fn closing_the_last_connection_closes_the_lane_and_drops_its_requests() {
        let (state, ids) = admission_state(4, &["fk1"]);
        let lane = state.lane_of(ids[0]).unwrap();
        let (_id, rx, _) = state.register_pending_if_connected(ids[0]).unwrap();
        state.remove_connection(ids[0]);
        assert!(rx.await.is_err(), "the caller sees a disconnect");
        assert!(lane.lock().closed);
        assert!(state.lanes.read().unwrap().get("fk1").is_none());
        // A new window on the same file gets a fresh, open lane.
        let (tx, _rx) = mpsc::unbounded_channel::<String>();
        let conn = state.add_connection(tx);
        state.set_connection_info(conn, "fk1".to_owned(), "F".to_owned());
        assert!(!state.lane_of(conn).unwrap().lock().closed);
        assert!(state.register_pending_if_connected(conn).is_some());
    }

    #[tokio::test]
    async fn closing_one_of_two_windows_keeps_the_shared_lane_open() {
        let (state, ids) = admission_state(4, &["dup", "dup"]);
        let (id, mut rx, _) = state.register_pending_if_connected(ids[1]).unwrap();
        state.remove_connection(ids[0]);
        state.resolve(id, ids[1], json!({"ok": true}));
        assert_eq!(rx.try_recv().unwrap()["ok"], json!(true));
        assert!(!state.lane_of(ids[1]).unwrap().lock().closed);
    }

    #[test]
    fn a_closed_lane_takes_no_new_request() {
        let (state, ids) = admission_state(4, &["fk1"]);
        state.lane_of(ids[0]).unwrap().lock().closed = true;
        assert!(state.register_pending_if_connected(ids[0]).is_none());
    }

    #[tokio::test]
    async fn mark_started_sets_the_flag_only_for_the_owning_connection() {
        let state = AppState::with_timeout(Duration::from_millis(200));
        let (tx, _rx) = mpsc::unbounded_channel::<String>();
        let conn_id = state.add_connection(tx);
        let (id, _rx2, started) = state
            .register_pending_if_connected(conn_id)
            .expect("conn live");

        state.mark_started(id, conn_id + 999);
        assert!(
            !started.load(Ordering::SeqCst),
            "a STARTED from a different connection must not set the flag"
        );

        state.mark_started(id, conn_id);
        assert!(
            started.load(Ordering::SeqCst),
            "a STARTED from the owning connection must set the flag"
        );
    }

    #[test]
    fn named_connections_json_carries_queue_stats() {
        let state = AppState::with_timeout(Duration::from_millis(100));
        let (tx, _rx) = mpsc::unbounded_channel::<String>();
        let conn = state.add_connection(tx);
        state.set_connection_info(conn, "fk1".to_owned(), "File 1".to_owned());

        let json = state.named_connections_json();
        // An idle file carries only its identity: no zero, null or false fields.
        let keys: Vec<&String> = json[0].as_object().unwrap().keys().collect();
        assert!(
            !keys.iter().any(|k| matches!(
                k.as_str(),
                "pendingJobs"
                    | "inFlight"
                    | "saturated"
                    | "oldestPendingAgeMs"
                    | "lastJobCompletedAgoMs"
            )),
            "idle queue stats must be omitted, got {keys:?}"
        );
    }

    #[test]
    fn last_disconnect_ago_ms_is_none_before_any_disconnect_and_some_after() {
        let state = AppState::with_timeout(Duration::from_millis(100));
        let (tx, _rx) = mpsc::unbounded_channel::<String>();
        assert!(state.last_disconnect_ago_ms().is_none());
        let conn_id = state.add_connection(tx);
        state.remove_connection(conn_id);
        assert!(state.last_disconnect_ago_ms().is_some());
    }

    #[test]
    fn sanitize_name_strips_format_characters() {
        let raw = "a\u{202E}b\u{200B}c\u{2066}d\u{2069}e\u{FEFF}f\u{200F}g";
        assert_eq!(sanitize_name(raw), "abcdefg");
    }

    #[test]
    fn concurrent_connection_changes_broadcast_a_final_mode_that_matches_the_marker() {
        use crate::plugin_files::ConnectionMode;
        for _ in 0..20 {
            let home = tempfile::tempdir().expect("tempdir");
            let state = Arc::new(AppState::new_with_token("t".repeat(64), home.path()));
            let (tx, mut rx) = mpsc::unbounded_channel::<String>();
            state.add_connection(tx);
            let threads: Vec<_> = [ConnectionMode::Mcp, ConnectionMode::File]
                .into_iter()
                .map(|mode| {
                    let state = state.clone();
                    std::thread::spawn(move || {
                        for _ in 0..10 {
                            state.set_connection_mode(mode).expect("set");
                        }
                    })
                })
                .collect();
            for t in threads {
                t.join().expect("join");
            }
            let mut last = String::new();
            while let Ok(m) = rx.try_recv() {
                last = m;
            }
            let want = crate::ws::connection_mode_message(state.connection_mode());
            assert_eq!(last, want, "the last broadcast must match the marker");
        }
    }

    /// A state with one keyed connection. Returns it with its conn id and
    /// the lane.
    fn keyed(
        fk: &str,
    ) -> (
        Arc<AppState>,
        u64,
        Arc<LaneCell>,
        mpsc::UnboundedReceiver<String>,
    ) {
        let state = Arc::new(AppState::with_timeout(Duration::from_secs(5)));
        let (tx, rx) = mpsc::unbounded_channel::<String>();
        let conn = state.add_connection(tx);
        state.set_connection_info(conn, fk.to_owned(), "File".to_owned());
        let cell = state.lane_of(conn).expect("lane");
        (state, conn, cell, rx)
    }

    fn started_unknown_reply() -> Value {
        json!({"ok": false, "code": "started_unknown", "error": "late"})
    }

    #[tokio::test]
    async fn a_plugin_started_unknown_reply_holds_the_lane_and_expects_a_late_result() {
        // The reply path (audit must-change 5): the usual way a job ends
        // `started_unknown` is the plugin's own RESULT, not a daemon timeout.
        let (state, conn, cell, _rx) = keyed("fk");
        let (id, _wait, _started) = state
            .register_pending_kind(conn, Some(Duration::from_secs(30)))
            .expect("live");
        state.resolve(id, conn, started_unknown_reply());
        assert_eq!(cell.lock().hold, Some(crate::lane::Hold { id }));
        assert_eq!(state.late.lookup(id), crate::late::Lookup::Running);
    }

    #[tokio::test]
    async fn a_read_that_ends_started_unknown_sets_no_hold() {
        let (state, conn, cell, _rx) = keyed("fk");
        let (id, _wait, _started) = state.register_pending_kind(conn, None).expect("live");
        state.resolve(id, conn, started_unknown_reply());
        assert_eq!(cell.lock().hold, None);
        assert_eq!(state.late.lookup(id), crate::late::Lookup::Unknown);
    }

    #[tokio::test]
    async fn a_cancelled_started_write_holds_the_lane_but_a_not_started_one_does_not() {
        let (state, conn, cell, _rx) = keyed("fk");
        let (a, _wa, started_a) = state
            .register_pending_kind(conn, Some(Duration::from_secs(30)))
            .expect("live");
        started_a.store(true, Ordering::SeqCst);
        state.cancel_pending(conn, a);
        assert_eq!(cell.lock().hold, Some(crate::lane::Hold { id: a }));
        assert_eq!(state.late.lookup(a), crate::late::Lookup::Running);

        let (state, conn, cell, _rx) = keyed("fk");
        let (b, _wb, _started_b) = state
            .register_pending_kind(conn, Some(Duration::from_secs(30)))
            .expect("live");
        state.cancel_pending(conn, b);
        assert_eq!(cell.lock().hold, None, "never started: a retry is safe");
        assert_eq!(state.late.lookup(b), crate::late::Lookup::Unknown);
    }

    #[tokio::test]
    async fn a_reconnect_while_a_write_runs_holds_the_lane_for_the_new_connection() {
        // Plan-check finding 3: `Disconnected(started)` must hold too.
        let (state, conn, cell, _rx) = keyed("fk");
        let (id, wait, started) = state
            .register_pending_kind(conn, Some(Duration::from_secs(30)))
            .expect("live");
        started.store(true, Ordering::SeqCst);
        state.remove_connection(conn);
        assert!(wait.await.is_err(), "the caller sees a disconnect");
        assert_eq!(cell.lock().hold, Some(crate::lane::Hold { id }));
        assert!(!cell.lock().closed, "the held lane waits for a reconnect");

        // The same file reconnects: it shares the lane and its hold.
        let (tx2, _rx2) = mpsc::unbounded_channel::<String>();
        let conn2 = state.add_connection(tx2);
        state.set_connection_info(conn2, "fk".to_owned(), "File".to_owned());
        let cell2 = state.lane_of(conn2).expect("lane");
        assert!(Arc::ptr_eq(&cell, &cell2));
        assert!(cell2.lock().hold.is_some());

        // The late result arrives on the new connection and ends the hold.
        state.late_result(id, conn2, &json!({"ok": true, "result": 5}));
        assert_eq!(cell2.lock().hold, None);
        assert_eq!(
            state.late.lookup(id),
            crate::late::Lookup::Done(json!({"ok": true, "result": 5}))
        );
    }

    #[tokio::test]
    async fn a_reconnect_with_a_sent_write_and_a_kept_lane_is_started_unknown() {
        // A queued waiter keeps the lane open for the reconnect grace. The
        // sent write has no STARTED yet, but the plugin may hold it.
        let (state, conn, cell, _rx) = keyed("fk");
        let (id, wait, started) = state
            .register_pending_kind(conn, Some(Duration::from_secs(30)))
            .expect("live");
        assert!(state.mark_sent(id, conn), "the write was sent");
        let _waiter = {
            let mut lane = cell.lock();
            lane.write_busy = true;
            drop(lane);
            crate::lane::enter_write(&cell, "other")
        };
        assert!(
            !cell.lock().queue.is_empty(),
            "a job waits behind the write"
        );
        state.remove_connection(conn);
        assert!(wait.await.is_err(), "the caller sees a disconnect");
        assert!(
            started.load(Ordering::SeqCst),
            "the caller must not read it as not_started"
        );
        assert_eq!(cell.lock().hold, Some(crate::lane::Hold { id }));
        assert_eq!(state.late.lookup(id), crate::late::Lookup::Running);
    }

    #[tokio::test]
    async fn mark_sent_marks_a_live_entry_and_refuses_a_gone_one() {
        let (state, conn, _cell, _rx) = keyed("fk");
        let (id, _wait, started) = state
            .register_pending_kind(conn, Some(Duration::from_secs(30)))
            .expect("live");
        assert!(!started.load(Ordering::SeqCst));
        assert!(state.mark_sent(id, conn));
        assert!(started.load(Ordering::SeqCst));
        // The connection closes in the gap between the send and `mark_sent`:
        // the removal ran first, so the entry is gone and no hold is set.
        let (state, conn, cell2, _rx2) = keyed("fk");
        let (id2, wait2, started2) = state
            .register_pending_kind(conn, Some(Duration::from_secs(30)))
            .expect("live");
        state.remove_connection(conn);
        assert!(!state.mark_sent(id2, conn));
        assert!(!started2.load(Ordering::SeqCst));
        assert!(wait2.await.is_err());
        assert_eq!(cell2.lock().hold, None);
        assert_eq!(state.late.lookup(id2), crate::late::Lookup::Unknown);
    }

    #[tokio::test]
    async fn a_write_not_yet_sent_sets_no_hold_when_its_lane_stays_open() {
        // A second connection keeps the lane open. The entry is registered
        // but not sent (`mark_sent` has not run), so the plugin never got it.
        let (state, conn, cell, _rx) = keyed("fk");
        let (tx2, _rx2) = mpsc::unbounded_channel::<String>();
        let second = state.add_connection(tx2);
        state.set_connection_info(second, "fk".to_owned(), "File".to_owned());
        let (id, wait, _started) = state
            .register_pending_kind(conn, Some(Duration::from_secs(30)))
            .expect("live");
        state.remove_connection(conn);
        assert!(wait.await.is_err());
        assert_eq!(cell.lock().hold, None);
        assert_eq!(state.late.lookup(id), crate::late::Lookup::Unknown);
    }

    #[tokio::test]
    async fn a_reconnect_with_a_job_that_never_started_leaves_no_hold() {
        let (state, conn, cell, _rx) = keyed("fk");
        let (_id, wait, _started) = state
            .register_pending_kind(conn, Some(Duration::from_secs(30)))
            .expect("live");
        state.remove_connection(conn);
        assert!(wait.await.is_err());
        assert_eq!(cell.lock().hold, None);
        assert!(cell.lock().closed);
    }

    #[tokio::test]
    async fn a_late_result_ends_the_hold_and_a_responsive_plugin_does_not() {
        // Audit must-change 4: any other frame proves nothing about the job.
        let (state, conn, cell, _rx) = keyed("fk");
        let (id, _w, _s) = state
            .register_pending_kind(conn, Some(Duration::from_secs(30)))
            .expect("live");
        state.resolve(id, conn, started_unknown_reply());
        // A STATUS answer, a STARTED frame and a repeat started_unknown.
        let (other, _w2, _s2) = state.register_pending_kind(conn, None).expect("live");
        state.resolve(other, conn, json!({"ok": true}));
        state.mark_started(id, conn);
        state.resolve(id, conn, started_unknown_reply());
        assert_eq!(cell.lock().hold, Some(crate::lane::Hold { id }));
        // A LATE_RESULT from another file is dropped.
        let (tx2, _rx2) = mpsc::unbounded_channel::<String>();
        let foreign = state.add_connection(tx2);
        state.set_connection_info(foreign, "other".to_owned(), "Other".to_owned());
        state.late_result(id, foreign, &json!({"ok": true}));
        assert!(cell.lock().hold.is_some());
        // The real one ends it.
        state.late_result(id, conn, &json!({"ok": true, "result": 1}));
        assert_eq!(cell.lock().hold, None);
    }

    #[tokio::test]
    async fn an_old_plugin_late_plain_result_ends_the_hold() {
        let (state, conn, cell, _rx) = keyed("fk");
        let (id, wait, started) = state
            .register_pending_kind(conn, Some(Duration::from_secs(30)))
            .expect("live");
        started.store(true, Ordering::SeqCst);
        drop(wait);
        state.cancel_pending(conn, id);
        assert!(cell.lock().hold.is_some());
        state.resolve(id, conn, json!({"ok": true, "result": "late"}));
        assert_eq!(cell.lock().hold, None);
        assert_eq!(
            state.late.lookup(id),
            crate::late::Lookup::Done(json!({"ok": true, "result": "late"}))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_hold_ends_after_its_time_limit_without_a_late_result() {
        // An old plugin never sends LATE_RESULT: HOLD_MAX is the only exit.
        let (state, conn, cell, _rx) = keyed("fk");
        let (id, _w, started) = state
            .register_pending_kind(conn, Some(Duration::from_secs(20)))
            .expect("live");
        started.store(true, Ordering::SeqCst);
        state.cancel_pending(conn, id);
        assert!(cell.lock().hold.is_some());
        tokio::time::sleep(Duration::from_secs(19)).await;
        assert!(cell.lock().hold.is_some(), "still held before the limit");
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(cell.lock().hold, None);
    }

    #[test]
    fn hold_for_stays_between_the_floor_and_the_cap() {
        assert_eq!(hold_for(Duration::from_secs(1)), HOLD_MIN);
        assert_eq!(hold_for(Duration::from_secs(20)), Duration::from_secs(20));
        assert_eq!(hold_for(Duration::from_secs(600)), crate::lane::HOLD_CAP);
    }
}
