# Architecture

## Transport chain

```
Claude / AI client
    |
    |  one of four inbound transports to the daemon:
    |   1. HTTP POST /mcp   (port 18846, MCP streamable-http, SSE response)
    |   2. stdio MCP        (`turbofig mcp`, a proxy forwarding onto POST /job)
    |   3. file bridge      (~/.turbofig/inbox -> outbox; write and read files)
    |   4. curl on 18846    (the same HTTP endpoint, as a fallback)
    |
Rust daemon  (daemon/)
    |
    | WebSocket  (port 18847)
    |
Figma plugin UI thread  (plugin/src/ui.html)   holds the socket
    |
    | postMessage / onmessage
    |
Figma plugin main thread  (plugin/src/code.ts)   runs the Figma API
    |
    | Figma Plugin API
    v
Figma document
```

All four inbound transports converge on one shared `AppState`, so a call from
any of them routes to the plugin the same way. The file bridge exists for
locked-down clients that cannot use curl or a native MCP server. The stdio
proxy (`turbofig mcp`) exists for a native MCP client (such as Claude Code's
`claude mcp add`) that speaks stdio, not HTTP: it forwards every tool call
onto the daemon's `POST /job`, starting the daemon first if it is not already
reachable (see "Daemon lifecycle" below). See `DECISIONS.md` item 15 and
`skills/file-bridge.md`.

`turbofig js` is the shell client for the file bridge. It reads JS (sent as an `execute` job) or a full job JSON from stdin, writes the inbox file, waits for the outbox result and prints it. It starts the daemon if needed. The connect prompt names it by the daemon's stable binary path (`agent_prompt::turbofig_bin_path`, sent to the plugin as `binPath` in WELCOME): the Homebrew `<prefix>/bin/turbofig` link from a Cellar, and also from inside `turbofig.app` when `/opt/homebrew/bin/turbofig` or `/usr/local/bin/turbofig` exists and is an executable, so the prompt does not change between app and shell launches. A custom bridge folder is sent as `bridgeDirCustom` (empty for the default `$HOME/.turbofig`) and adds ` --dir <folder>` to the shell line, because the agent's shell does not share the daemon's environment. Both paths must be absolute and free of control and bidi characters, else the prompt falls back to plain `turbofig` and no flag. The menu bar app resolves both once at start, not on each health tick. Agents with only file tools still use the inbox directly.

## Daemon

The daemon is a single Rust process. It runs three servers as three `tokio::spawn` tasks that share one `Arc<AppState>`:

- **MCP HTTP server** (port 18846): speaks the MCP streamable-http protocol via `rmcp`. Uses `legacy_session_mode` so that clients on the 2025-03-26 spec can supply an `mcp-session-id` header. Each MCP session is stateful. Each tool reads the `mcp-session-id` from the HTTP request parts and maps the session to a plugin connection by `fileKey`. `allowed_hosts` is pinned explicitly to `localhost`, `127.0.0.1`, `::1` rather than left to `rmcp`'s default, so a future crate upgrade cannot silently widen the daemon's DNS-rebinding guard.
- **WebSocket server** (port 18847): authenticates the plugin with a challenge handshake, checked after the Origin and Host checks. The plugin connects with `?nonce=<hex>`, so the pairing token never goes on the wire. The daemon sends `CHALLENGE` (its own nonce plus an HMAC proof over the plugin's nonce and the daemon's bound port). The plugin verifies the proof, then answers `AUTH` with its own proof. A pending handshake has 2 s to finish. At most 8 handshakes may be pending: a ninth closes the oldest pending one. A `?token=` upgrade with a wrong token gets 401. A valid `?token=` (a 0.1.0 plugin left open across an upgrade) is accepted only to send it one `WELCOME` frame (`type` and `version`, so it shows its version-mismatch banner): `handle_compat_socket` keeps that socket idle, registers nothing, routes no job and answers no frame (at most 16 such sockets; see `DECISIONS.md` #48 and #53). A missing or invalid nonce also gets 401. This closes a gap Origin checking alone leaves: a sandboxed `<iframe>` on a malicious web page reports Origin `null`, the same value the real Figma plugin UI reports. See `DECISIONS.md` #39 and `SECURITY.md`. Holds the persistent connection from the Figma plugin. The plugin sends `FILE_INFO` (`fileKey` + name) on connect, and again whenever it re-announces (e.g. a detected file rename). The daemon routes a tool call to the plugin by sending a request over this socket and awaiting a `RESULT`. A per-request timeout (`TURBOFIG_REQUEST_TIMEOUT_MS`, default 30000, clamped to 600000) stops a silent plugin from hanging a call; `EXECUTE`, `GET_SELECTION`, and `SCREENSHOT` all carry that timeout to the plugin as `timeoutMs`, and the daemon itself waits `timeoutMs + 1000ms` for `EXECUTE`, so the plugin's own "I gave up" reply usually beats the daemon's bare timeout (see `DECISIONS.md`). The daemon holds one connection per open file in a `conn_id`-keyed registry. Two live connections may hold the same `fileKey` at once (a reconnect, or a second window on the same file): neither evicts the other, so neither one's in-flight jobs are ever cancelled by the other connecting, and a later FILE_INFO from either connection can never knock the other out of the registry. Routing (`connections_named`/`resolve_route`) dedupes a shared `fileKey` down to the newest (highest conn_id) live connection, so a caller never sees Ambiguous for a single logical file; if that newest connection closes, routing falls back to an older one still open. A frame from a conn_id no longer in the registry is ignored outright. A `RESULT` only resolves the pending request if it arrives on the same connection the request was sent to, so one connection can never forge another's reply. Message and frame size are capped at 32 MiB; a connection with no upgrade in 10 s is closed by the listener (see "Daemon authentication and connection limits"); a keepalive ping goes out every 15s and a connection with no pong in 45s is dropped. On socket close the daemon drops only that connection and fails only that connection's in-flight requests at once, so other files keep working.
- **File bridge** (default `~/.turbofig`): watches `inbox/` and writes `outbox/`. A client writes a job file and reads the result file, so no curl and no MCP connection are needed. This is the primary transport for locked-down Claude Enterprise accounts. It parses each job into the same typed parameter structs the MCP tools use (one `#[serde(tag = "op")]` enum, so a bad field fails to parse the same way for both transports): a file that reads and parses as JSON but fails the Job schema (a bad field, an unknown op) is rejected at once with a clear error, never held for the parse-grace window that exists only for a half-written file. A valid job is claimed (removes the inbox file), gets any stale same-id outbox result deleted, and runs in its own task so one slow job never blocks the loop. Job ids are a documented client contract: unique per job, never reused while the first job with that id may still be in flight (`skills/file-bridge.md`, `helpers/tf-api.md`, the plugin's connect prompt). A duplicate id that arrives while its twin is still running is left untouched in the inbox (not claimed, not answered) until the first finishes, so neither job's `.tmp` file or result is ever touched by the other. The ops are `status`, `execute`, `get_selection`, and `screenshot`. Screenshot file-mode writes the PNG into `outbox/<requestId>-<base36 millis>.png` (`AppState.screenshot_dir`) and returns its path; a subagent reads it. The outbox is a drop box, not storage: a backstop sweep deletes results and PNGs older than 24h. An inbox entry that never reads or parses (a bad write, an unreadable file, a non-UTF-8 name) gets one error result after a short grace window and is then left alone, instead of being retried and re-logged forever. Job reads open the file with `O_NOFOLLOW|O_NONBLOCK`, and the daemon rejects a FIFO or a symlink in `inbox/` with `invalid_job`. A job over 30 MiB or an id over 200 bytes is rejected too. A duplicate id is held before the daemon parses the file. The daemon writes results and PNGs with mode 0600, and creates each `.tmp` file with `O_EXCL`, so it never writes through a symlink. The 24 h prune touches only daemon-named regular files. A read or write failure returns `io_error`. On start the daemon writes `tf-api.md` and `guide.md` to the bridge folder (same atomic 0600 write). A fifth op, `files`, lists the connected files from the registry with no plugin round trip; `turbofig js --guide` uses it so the guide never waits on a plugin.

Each capability has one shared `run_*` routine, all funnelled through one send/await/timeout/cancel helper (`plugin_call::call_plugin`). Both the MCP tool and the file bridge op call the same routine: `run_status`, `run_execute`, `run_get_selection`, and `run_screenshot`.

The daemon is always-on. A launchd service starts it at login and `KeepAlive` restarts it on crash. It is decoupled from any client session, so a client disconnect or session end never stops it.

### Module layout (`daemon/src/`)

| Module | Holds |
|---|---|
| `lib.rs` | Crate docs, `mod` declarations, re-exports only |
| `main.rs` | The `turbofig` binary: dispatches `Cli::command` to `cmd_run` (bare), `run_daemon` (`serve`), `cmd_start`, `cmd_stop`, `cmd_status`, `cmd_autostart`, `cmd_uninstall`, `cmd_mcp`; starts the upgrade watcher |
| `config.rs` | Env-driven settings: ports, request timeout, bridge dir |
| `state.rs` | `AppState`, the connection registry, session pairing, the reconnect grace and the drain hook for the write queue, `begin_job`/`JobGuard` (whole-call job counting), `mark_plugin_seen` |
| `lane.rs` | The per-file lane, keyed by `fileKey` (two windows or a UI reconnect share one): its live connections, its own pending-request map, its fair write queue (`FairQueue`, `enter_write`, `WaitHandle`, the RAII `WriteTicket`), its `stalled` flag and its screenshot counter behind its own mutex. A connection has a private lane until `FILE_INFO` names its file. A lane is closed (a `closed` flag checked under its mutex) when its last connection goes |
| `late.rs` | `LateResults`: one mutex over a small bounded map (64 entries, 32 MiB, 10 min; a `Running` job is kept past 64, up to a hard cap of 256, because it may hold a lane) of write jobs that ended `started_unknown`: `Running`, then `Done` with the real reply. Read by `status` with a `requestId` |
| `job_log.rs` | The per-job log `<home>/jobs.log`: `JobRecord`, the bounded `JobLogTx` (`try_send`, never blocks), the writer task, one-generation rotation at 10 MiB. `ops/span.rs` (`JobSpan`) times each plugin job and emits its record |
| `routing.rs` | `RouteError`, `resolve_route` |
| `plugin_call.rs` | The one register/send/await/timeout/cancel path all four ops share, plus the pending-cleanup drop guard |
| `ops/` | `status.rs`, `execute.rs`, `selection.rs`, `screenshot.rs` (the four `run_*` routines), `budget.rs` (context-firewall size warnings) |
| `image.rs` | A cheap PNG header probe (`probe_dims`) kept separate from the expensive decode/resize/encode path (`resize_png`), so a screenshot that needs no resize never pays for either |
| `mcp.rs` | MCP tool parameter structs, `TurbofigHandler`, `HELP_TEXT`, `build_router`, the Origin-rejection middleware |
| `ws.rs` | `handle_socket`, the WS Origin and Host checks, the `CHALLENGE`/`AUTH` handshake (`challenge_handshake`, `MAX_PENDING_HANDSHAKES`), keepalive ping/pong, `serve_ws`; calls `AppState::mark_plugin_seen` on a successful auth |
| `daemon_auth.rs` | HMAC-SHA256 proof of the pairing token for a nonce, with one label per step (`turbofig-http-daemon:`, `turbofig-ws-daemon:`, `turbofig-ws-plugin:`), nonce checks, `verify` |
| `daemon_client.rs` | The shared client side: sends a nonce to `GET /health`, verifies the `X-Turbofig-Proof` before it sends the bearer token, capped body reads, the same-user older-daemon check (`lsof` uid, 2 s timeout, `127.0.0.1` only). Used by the CLI, the stdio proxy and the menu bar |
| `listener.rs` | The accept loops for both ports: connection caps (HTTP 256, so about 100 calls can wait in the write queues at once; WS 32) and the idle timers (HTTP 30 s, WS 10 s before the upgrade) |
| `secure_fs.rs` | Startup path checks (symlink, owner, token mode), `prepare_bridge_dirs`, `read_token_nofollow`, the launchd exit-code rule |
| `bridge/mod.rs`, `bridge/job.rs` | The inbox scan loop; `job.rs`'s typed `Job` enum reuses the MCP param structs |
| `embedded.rs` | `embedded_plugin()`, wrapping the `build.rs`-generated `include_str!`s |
| `plugin_files.rs` | `write_plugin_files`, `plugin_files_outdated`, `mark_plugin_seen` (the `<home>/plugin-seen` marker) |
| `token.rs` | `ensure_token`, `random_token_hex`, `constant_time_eq` |
| `spawn.rs` | `spawn_detached_daemon` (setsid, own session, log redirected to `<home>/daemon.log`), `fetch_health`/`wait_for_health`/`wait_for_unreachable`: shared by `turbofig` (bare), `turbofig start`, and `turbofig mcp` |
| `proxy.rs` | `turbofig mcp`: a stdio MCP server forwarding every tool call onto `POST /job`. It answers `initialize` and `tools/list` at once; the health check, the detached daemon start and the version-handoff restart (compares its own build version to the daemon's `/health` version) run in a background task that only tool calls wait on. Each proxy sends its own `X-Turbofig-Session` id, so `fileKey` pairing works as on an HTTP MCP session |
| `control.rs` | The authenticated local `POST /control` path (`stop`/`restart`) used to drain and restart the daemon; backs `turbofig stop` and the version handoff |
| `first_run.rs` | `first_run_text`, `status_text` (the two texts `turbofig`, the bare command, prints), the `Clipboard`/`AppOpener` seams (`RealClipboard`/`FakeClipboard`, `RealAppOpener`/`FakeOpener`) |
| `cli.rs` | The `clap` `Cli`/`Command` types, `run_autostart_on`/`run_autostart_off`, `run_uninstall`, `format_health`, and the other pure/testable halves of the CLI (`main.rs` wires these to the real filesystem, `launchctl`, and HTTP client) |
| `launchd.rs` | `stable_binary_path`, `plist_contents`, the `Launchctl` trait and its real/fake implementations |
| `supervisor.rs` | `is_supervised`, the restart exit code, `should_log_binary_gone`, `wait_for_drain`: the shared restart pieces |
| `upgrade.rs` | Upgrade convergence: build ids, the watcher that runs in every daemon mode (`run_upgrade_watcher`), the in-place `exec` restart, and the pure decisions the app, the bare command and `js` use. See "Upgrade restart" below |
| `app_bundle.rs` | macOS-only: assembles and tracks `turbofig.app`. See "`app_bundle.rs` in detail" below |
| `agent_prompt.rs` | Not macOS-only: the agent-connect prompt's fill logic (`fill_agent_prompt`), shared byte-for-byte with the plugin's own copy via `prompts/agent-prompt.txt` (`include_str!` here, inlined by `plugin/build-ui.ts` there). A golden test on each side checks the same inputs give identical text. It also renders `turbofig js --guide` (`render_guide`, from `prompts/agent-guide.txt` + `agent-guide-rules.txt`) and `<bridge>/guide.md` (`render_guide_md`, from `agent-guide-files.txt`) |
| `menu_bar/` | macOS-only: the menu-bar app, its tray icon, the About and Settings windows, and single-instance/self-update logic. See "Menu-bar app" below |

### `app_bundle.rs` in detail

macOS-only (`cfg(target_os = "macos")`).

- `install_app_bundle` assembles `turbofig.app`: `Info.plist`, a byte copy
  of the running binary, and the embedded icon. It is ad-hoc signed
  best-effort, then registered with Launch Services best-effort
  (`LaunchServicesRegistrar` seam, `RealLaunchServicesRegistrar`/
  `NoopLaunchServicesRegistrar`, so Spotlight/Launchpad find it).
- `app_bundle_outdated` detects a stale bundle, by version or by a
  same-version rebuild (`TurbofigBuildId`, an FNV-1a fingerprint of the
  binary, `build_id_for_bytes`).
- `running_inside_app_bundle` and `remove_turbofig_app_bundle` cover
  detection and removal. The `CodeSigner` seam
  (`RealCodeSigner`/`NoopCodeSigner`) covers signing.
- `applications_dir_from_env` is the one shared resolver for where the
  bundle lives: `/Applications` (Finder's sidebar) when writable, else
  `~/Applications` (a non-admin managed Mac), always preferring whichever
  already holds our own bundle (`has_our_bundle`) so there is never 2
  copies. Every consumer (the outdated check, autostart, uninstall, the
  app LaunchAgent's `ProgramArguments`) goes through it.
- The bundle is assembled on the user's own Mac, so it carries no
  Gatekeeper quarantine flag.

## Plugin

The plugin has two threads, as required by the Figma plugin model:

- **Main thread** (`plugin/src/code.ts`): runs in the Figma sandbox. Has access to the Figma Plugin API. Receives messages from the UI thread and executes Figma API calls.
- **UI thread** (`plugin/src/ui/` → built to `dist/ui.html`): runs in a sandboxed iframe. Holds the WebSocket connection to the daemon. Relays messages between the daemon and the main thread via `parent.postMessage` / `figma.ui.onmessage`. The panel has three screens toggled by `.screen`/`.active` class swap, each with its own `figma.ui.resize` call via a `RESIZE` message: **main** (300×150, default, wordmark + status + file row + footer nav), **advanced** (300×240, activity log + port field), **about** (300×375, large wordmark + tagline + description + repo/author links). The header wordmark uses a pure-CSS motion ghost effect (`text-shadow` with `color-mix(in srgb, var(--text) N%, transparent)`) so it is theme-aware without JS: light and dark mode both work via the injected `--figma-color-*` tokens.

The plugin dispatches on a `{type}` field in each message:

| Type | Direction | Description |
|---|---|---|
| `READY` | UI to main thread | Sent once, on load; the main thread replies with `FILE_INFO` and `PORT` |
| `FILE_INFO` | plugin to daemon | Sent on connect, and again on a detected file rename: fileKey and root name |
| `STATUS` | daemon to plugin | Liveness ping carrying a `requestId`; bypasses the job queue |
| `RESULT` | plugin to daemon | Reply carrying the matching `requestId` |
| `LATE_RESULT` | plugin to daemon | The real outcome of an `EXECUTE` job that ended after its deadline (same fields as `RESULT`). The daemon stores it by `requestId` and ends the file's write hold (`DECISIONS.md` #58). An older daemon ignores it |
| `STARTED` | plugin to daemon | Sent the moment a queued job is dequeued and begins running (not when the frame arrives); lets a later timeout or disconnect be reported as "not_started" (safe to retry) or "started_unknown" (may have run) instead of always warning of a possible duplicate mutation |
| `EXECUTE` | daemon to plugin | Run arbitrary Figma Plugin API JS; queued. Carries `timeoutMs`: the plugin must stop waiting and reply `ok:false` at that point; the daemon itself waits `timeoutMs + 1000ms`. The caller may set a per-call `timeoutMs` (daemon-side param of `execute` and `screenshot`, clamped 1000 to 600000); it replaces `TURBOFIG_REQUEST_TIMEOUT_MS` for that one job |
| `GET_SELECTION` | daemon to plugin | Return compact selection info; queued. Carries `timeoutMs`, raced the same way as `EXECUTE` |
| `CHALLENGE` | daemon to plugin | Sent right after a `?nonce=` upgrade: the daemon's nonce and its HMAC proof for the plugin's nonce. The plugin closes the socket if the proof is wrong |
| `AUTH` | plugin to daemon | The plugin's answer: its HMAC proof for the daemon's nonce. The daemon closes the socket on a wrong proof, a different first frame, or 2 s of silence |
| `SCREENSHOT` | daemon to plugin | Export PNG; queued. Carries `timeoutMs`, raced the same way as `EXECUTE` (the per-call `timeoutMs` applies here too, with no extra grace). An optional `maxDim` (px, longest edge) makes the plugin cap its export scale, so the daemon rarely decodes or resizes |

This dispatch table is hybrid-ready. A community-safe command vocabulary is additive: add new types without reworking the existing structure.

`EXECUTE`, `GET_SELECTION` and `SCREENSHOT` run one at a time, FIFO, through a single queue in the main thread (`createDispatcher` in `code.ts`), so two overlapping jobs can never interleave and create duplicate nodes. `STATUS`, `SET_PORT`, `RESIZE` and `READY` bypass the queue and run immediately. Every queued reply is capped at 16 MiB (`capResultMessage`); an oversized reply becomes an `ok:false` error naming the size instead of reaching the WebSocket.

Each queued job carries a deadline stamped when the daemon's message is received (enqueue time), not when the job reaches the front of the queue: `timeoutMs` (defaulting to 30000 when absent) is added to the receive time once, up front. If that deadline has already passed by the time a job is dequeued, it never runs at all; the plugin replies `ok:false` with "expired in the queue; the job did not run", making a retry obviously safe. Otherwise the job races against whatever time remains until the deadline, for all three types, not only `EXECUTE`: a hung `exportAsync` or `getNodeByIdAsync` can no longer block the queue forever just because `GET_SELECTION`/`SCREENSHOT` previously had no timeout race. A timeout that fires while the job is actually running states that it may still be running and a retry is not idempotent; a synchronous infinite loop in the user's code still cannot be interrupted this way, since JavaScript is single-threaded. `timeoutMs` is clamped to `2^31 - 1` ms both in the daemon's own config and again in the plugin, since a larger value overflows a JS `setTimeout` and fires almost immediately instead of waiting.

The queue itself is one chained promise (`queueTail`); each enqueue appends a `.then(run).then(post).catch(swallow)` link, so a `job()` or `post()` throw in one link can never leave `queueTail` permanently rejected and silently drop every job queued after it. A job that is about to run (not one that already expired in the queue above) posts `STARTED` first; a failing post there is swallowed so it can never stop the job itself from running.

**Daemon-side write queue.** The plugin stamps each job's deadline when the job arrives (`DECISIONS.md` #36), so a job sent behind other jobs starts with only part of its budget. The daemon therefore sends one `EXECUTE` at a time per file (`DECISIONS.md` #56). Each file has one lane (`lane.rs`), keyed by `fileKey`: on a free lane `lane::enter_write` hands out the write slot at once (one lock, no await, no channel). Else the caller waits in the daemon in a fair queue: FIFO per client, one job per client in turn. The client is the job's `client` field (`turbofig js --client <role>` or `TURBOFIG_CLIENT`), `mcp:<session>` for HTTP MCP, `job:<session>` for `POST /job`; unnamed callers share one bucket. The slot is a `WriteTicket` (RAII): its drop frees the slot and grants it to the next waiter, and a grant carries the ticket, so a waiter that is gone before it reads the grant never leaks the slot. The run budget starts when the job is sent. A waiter waits at most `maxWaitMs` (default 95 s minus the run budget, at least 5 s: `ops::default_max_wait`, `DECISIONS.md` #59; clamped 1 s to 600 s), then gets `{"ok":false,"code":"not_started","reason":"max_wait"}`; a waiter that leaves takes itself out of the queue at once. When the last connection of a file closes, its never-sent waiters stay queued for 3 s and go to the newest connection with the same key (a UI reconnect); with no reconnect they get `plugin_disconnected`. An upgrade drain answers every never-sent waiter `not_started` with reason `draining`. Liveness (`DECISIONS.md` #57): when a running write job passes its run budget, `ops::execute` sends one `STATUS` probe (the plugin answers `STATUS` outside its queue); no answer within 500 ms marks the lane stalled, which answers every waiter `not_started` with reason `lane_stalled` and refuses new write jobs the same way at once. The running job is never failed by a stall. Write hold (`DECISIONS.md` #58): when a write job ends `started_unknown` (the plugin's own `RESULT`, a daemon timeout of a job that was sent, or a UI reconnect while it ran; a sent write counts as started even with no `STARTED` frame, since a blocked main thread cannot post one: `DECISIONS.md` #61), the lane sets `hold` and the job's `requestId` goes into `late.rs`. No write job is granted until `LATE_RESULT`, a late plain `RESULT` for that job, or `HOLD_MAX` (run budget, 5 s to 60 s); a plugin that answers again does not end it. Any frame from the plugin or a new connection on the file ends it. More than 256 waiters on one file (a memory bound) get `busy`. `SCREENSHOT` and `GET_SELECTION` take the same slot (`ops::take_slot`, `DECISIONS.md` #60): the plugin runs every job in one queue and stamps each deadline on arrival, so a read sent beside a write would eat the write's run budget. A read waits in the same fair queue, runs with its whole budget, and answers `not_started` with a `reason` past its wait. Only `STATUS` bypasses the slot. A full queue answers `{"ok":false,"code":"busy","queueDepth":N,"retryAfterMs":N}`. `turbofig_status`, the bridge `status` op, and `/health` all report per-file queue health (`pendingJobs`, `inFlight`, `queued`, `stalled`, `oldestPendingAgeMs`, `lastJobCompletedAgoMs`, `saturated`) plus a top-level `saturated` boolean (zero counters, null ages and false flags are omitted to save tokens; `connected` stays), via the shared `AppState::named_connections_json`/`any_saturated`. When no plugin is connected at all, `turbofig_status` names why (Figma cannot be told to launch the plugin itself) and reports `lastDisconnectAgoMs` if one was ever seen.

**Idempotency on timeout or disconnect.** Every `ok:false` result carries a machine-readable `code` (`busy`, `not_started` (a queue refusal adds `reason`: `max_wait`, `lane_stalled` or `draining`), `started_unknown`, `timeout`, `plugin_disconnected`, `file_not_connected`, `script_error`, `result_too_large`). A timeout or a mid-call disconnect checks whether a `STARTED` frame for that request ever arrived (`state::AppState::mark_started`, read via `plugin_call::call_plugin`'s `CallOutcome::TimedOut(bool)`/`Disconnected(bool)`): `not_started` means it never ran and a retry is always safe; `started_unknown` means it began running and may have mutated the file, so a caller should check before retrying. A write job's `started_unknown` reply carries `requestId`; `status` with that id returns the job's late result (`late.rs`). A read's `started_unknown` has no `requestId`. See `skills/file-bridge.md` and `docs/agents.md` for the full retry table.

`EXECUTE` runs the JS as an async function built with the Function constructor (validated in Figma's sandbox, see `DECISIONS.md` #17). Two things are injected into the eval scope before user code runs: the sync-to-async deprecation preamble (runs first), and the `tf` craft namespace (`createTf(figma)`, passed as a second parameter beside `figma`). So generated code calls `figma.*` and `tf.*` directly. Eval errors return a clean message (with a line/column relative to the user's own code, adjusted for the preamble) and never crash the plugin.

## Routing registry

The daemon keeps a connection registry keyed by two dimensions:

- `mcp-session-id`: assigned at the MCP `initialize` call; identifies a Claude session.
- `fileKey`: sent by the plugin on connect; identifies an open Figma file.

Each MCP session is paired to a `fileKey` by an explicit pick or the sole connected plugin. `resolve_route` picks the target connection by explicit `fileKey`, then the session pairing, then the sole named connection. It returns a clear error for no plugin, ambiguous target, or a not-connected file. A session pairing is pruned after 24h of inactivity and capped at 1000 entries, so a long-running daemon's session map cannot grow forever. A socket close cancels only that connection's in-flight requests. The registry handles N sessions and N files concurrently, fully isolated.

Two live connections may hold the same `fileKey` at once: `set_connection_info` no longer evicts the older one when a new connection claims an already-registered `fileKey`. Eviction closed neither socket (`ws.rs` kept its `tx`), so a later FILE_INFO from the evicted connection could remove the live one and lose the route, and eviction cancelled in-flight jobs that were still running in Figma. Instead, every live connection stays registered, even sharing a `fileKey`; `connections_named` (the routing-facing view) dedupes a shared key down to the newest (highest conn_id) entry, so a caller still never sees Ambiguous for one logical file, and the same dedupe applies to the status/Ambiguous file lists. If the newest connection closes, routing naturally falls back to an older one still open, since it is still in the raw registry `remove_connection` never touched. A frame tagged with a conn_id no longer in the registry is ignored outright (see `DECISIONS.md` #35).

## Helper layer

The `tf` namespace is a compact JS craft library injected into every eval. Source lives in `plugin/src/helpers.ts` (pure logic unit-tested; figma glue smoke-tested), exposed via `createTf(figma)` and passed into the eval as `tf`. The compact API reference is `helpers/tf-api.md` (this is what the model reads to learn the helpers cheaply). Categories and members:

- Layout primitives: `frame` (per-axis sizing, transparent by default), `rect`, `append`, `clear`, `findOrCreate` (idempotent-by-name).
- Text and fonts: `text` (font-load, optional `width` for wrapping), `loadFonts`, `color`, `solid`.
- Decks and slides: `deck`, `slide`, `slidePosition`, `chunk`.
- Component instances: `instance`, `instanceByKey`.
- Variables: `getVariable`, `setVariableValue`, `readVariableValue`.
- Export: `export`.
- Utilities: `skipInvisible`, `findAll`, `commit`.

All functions use the async Figma API surface required by `documentAccess: dynamic-page`.

Idempotency pattern for re-runnable sections: `findOrCreate(parent, name, factory)` then `clear(node)` then rebuild. `findOrCreate` protects only the named node, so `clear` before rebuilding prevents duplicated children on a resume.

## Skill layer

`skills/` holds the client recipes for the file bridge transport. See `skills/file-bridge.md`.

## Ports

Both ports are product contracts, not dev-server conventions. See `DECISIONS.md` item 3.

| Port | Protocol | Purpose |
|---|---|---|
| 18846 | HTTP (SSE) | MCP endpoint for Claude / AI clients |
| 18847 | WebSocket | Daemon-to-plugin persistent connection |

Both are overridable via `TURBOFIG_MCP_PORT` and `TURBOFIG_WS_PORT` environment variables.

## Embedded plugin and the pairing token

The daemon binary embeds the built Figma plugin (`plugin/manifest.json`,
`plugin/dist/code.js`, `plugin/dist/ui.html`) at compile time via
`daemon/build.rs` and `daemon/src/embedded.rs`'s `embedded_plugin()`, so a
Homebrew-installed daemon (no repo checkout) can still write the plugin out
to disk. `daemon/src/plugin_files.rs`'s `write_plugin_files(home, token)`
writes `manifest.json` to `<home>/figma-plugin/`, and `code.js`/`ui.html`
to `<home>/figma-plugin/dist/`, matching the `dist/code.js`/`dist/ui.html`
paths the manifest itself names: Figma's "Import plugin from manifest"
resolves `main`/`ui` relative to the manifest's own directory, so writing
those two files at the root (an earlier layout) made every import fail.
`write_plugin_files` replaces the `__TURBOFIG_PAIRING_TOKEN__` placeholder
in `ui.html` with the real pairing token, plus a version+token-hash marker
(`plugin_files_outdated` reads it to detect a stale copy), and removes any
stale root-level `code.js`/`ui.html` left by an older daemon version on
refresh. `plugin/dist` is a Bun build, not a Cargo artifact, so
`build.rs` degrades to a stub (`embedded_plugin()` returns `None`) when it is
missing, keeping a Rust-only `cargo build` and the CI Rust job working. The
daemon's own startup (`run_daemon` in `main.rs`), not a separate install
command, calls `write_plugin_files`: see "Daemon lifecycle" below; see also
`DECISIONS.md` #38 and the "Install model" entry that supersedes it.

`daemon/src/token.rs` owns the pairing token itself: see "WebSocket server"
above and `DECISIONS.md` #39 for the full design.

## Daemon lifecycle

`turbofig` never needs a separate install step: the daemon starts on demand
and writes its own files on every start.

- **On-demand detached start.** `spawn::spawn_detached_daemon` runs
  `<turbofig binary> serve` in its own session (`setsid`), with `<home>` as its
  working directory, stdin from `/dev/null`, and stdout/stderr appended to
  `<home>/daemon.log`. A background thread reaps the child, so a stopped
  daemon never stays a zombie. `daemon.log` over 5 MiB is rotated to
  `daemon.log.1` (one rotated file is kept) by whichever process starts the
  next daemon: `spawn_detached_daemon`'s caller for an ad-hoc start, or
  `run_daemon` itself (`spawn::rotate_daemon_log_and_reopen_std_streams`) for
  a launchd-managed one, since nothing else ever respawns that long-running
  process to trigger the first path. The launchd case also reopens stdout
  and stderr (`dup2`) onto the fresh file: the plist's `StandardOutPath`
  keeps them pointed at the pre-rotation inode otherwise. Both `turbofig`
  (bare, no subcommand) and `turbofig mcp` call this the same way: check
  `/health` first, start detached only if nothing answers, then poll
  `/health` until it does (`spawn::wait_for_health`) or give up with a clear
  error naming the log path. `turbofig start` is the same flow exposed as an
  explicit, idempotent subcommand.
- **Token and plugin files on every start.** `run_daemon` always calls
  `ensure_token` (never overwrites an existing token), then always checks
  `plugin_files_outdated` and calls `write_plugin_files` when it reports
  true: on a fresh install (no `<home>/figma-plugin/` yet) this creates it;
  on a later start with a newer embedded plugin or a rotated token, it
  refreshes it. Either case logs exactly one line ("wrote" or "refreshed").
  There is no "only if the directory already exists" gate: a user who has
  never opened Figma still gets a ready-to-import `manifest.json` the first
  time the daemon starts.
- **The `plugin-seen` marker.** The daemon writes `<home>/plugin-seen` (mode
  0600, holding a timestamp) the first time a plugin WebSocket connection
  proves the pairing token (`AppState::mark_plugin_seen`, called from
  `ws_handler` in `ws.rs`, after a valid token or a completed handshake); a no-op on every later valid connection. This is
  how the bare `turbofig` command tells a genuine first run (no plugin has
  ever connected) from a later one (see "CLI" below).
- **Version handoff.** Once per proxy start, in the background task,
  `turbofig mcp` compares its own build version to the running daemon's
  `/health` version. An older daemon is told to drain and restart via the
  authenticated `POST /control` path (`control.rs`), so a `brew upgrade`
  reaches a long-running daemon without the user restarting it by hand. An
  older proxy never restarts a newer daemon, so sessions started before the
  upgrade cannot downgrade it. See `DECISIONS.md` and the
  "Upgrade restart" section below for the daemon side of the same idea.
- **Launchd autostart is optional.** `turbofig autostart on`/`off` write or
  remove the `eu.lukehawkins.turbofig.plist`, so the daemon also starts at
  login and survives a crash via `KeepAlive`. Nothing above depends on
  autostart being on: the on-demand detached start is what makes the daemon
  always reachable even when it is off.

## CLI (`daemon/src/cli.rs`, `daemon/src/first_run.rs`, `daemon/src/main.rs`)

The `turbofig` binary is a `clap` (derive) CLI. `--version` and `--help`
come from `clap`.

| Command | Does |
|---|---|
| *(none)* | `cmd_run`: starts the daemon detached if not already running. On macOS, then installs/refreshes `turbofig.app`, opens it, and prints a 2-line pointer at the tray icon (`try_app_first_run`); on any other OS, or if either step fails, prints the first-run walkthrough or a short status instead; see below |
| `serve` | Runs the daemon in the foreground (`run_daemon`): binds both ports, ensures the token, writes/refreshes the plugin files, serves until a subsystem dies. Checks `/health` before binding, and again if either bind fails with `AddrInUse`: losing a tight startup race against another `serve` that is already healthy exits quietly (one log line, exit 0/already-running code), rather than logging a raw "failed to bind" as an error |
| `start` | Starts the daemon detached if not already running, waits for `/health`, prints the version and both ports. Idempotent |
| `stop` | Stops the running daemon via authenticated `POST /control`, waits for it to go away. A no-op (not an error) if nothing was running. If `/health` answers but the token file is missing or no longer matches, `/control` cannot authenticate, so `stop` exits 1 and tells the user how to end the process by hand |
| `status` | A thin client for `GET /health`, printed as a short report |
| `autostart on [--headless]` / `autostart off` | `on` (default) installs the app LaunchAgent (`eu.lukehawkins.turbofig.app`, `cli::run_autostart_on_app`): the bundle's own executable, `RunAtLoad` true, `KeepAlive` false. `--headless` installs the daemon-only LaunchAgent instead (`eu.lukehawkins.turbofig`, unchanged from before). Either `on` bootouts and removes the other plist first: the 2 are never active together. `off` bootouts and removes whichever is present (in principle both) |
| `uninstall [--purge]` | Quits a running menu-bar app first (`menu_bar::signal_quit_running_app`, over `<home>/app.sock`), then stops autostart (both plists) and removes the app bundle; `--purge` also deletes the known home-directory entries |
| `mcp` | Runs the stdio MCP proxy (`proxy.rs`), starting the daemon via `spawn` if unreachable |
| `app install` | macOS-only, hidden. Assembles (or refreshes) `turbofig.app` and prints its path (`app_bundle.rs`) |
| `app run` | macOS-only, hidden, dev-only. Starts the menu-bar app (`menu_bar::run_menu_bar_app`) with no bundle in place; a debug build refuses unless `TURBOFIG_DEV_REAL_DESKTOP=1`, since it shows real UI |

- **The bare command's macOS app-first-run path** (`try_app_first_run`,
  `first_run::app_first_run_outcome`): installs/refreshes `turbofig.app`
  (`app_bundle::install_app_bundle`, same debug guard as `app install`),
  opens it (`AppOpener::open_url` on the bundle path), and on success prints
  exactly:
  ```
  turbofig is now in your menu bar (look for the tf icon).
  Click it and choose About turbofig… to get started. No icon? Run: turbofig status
  ```
  A failure at either step prints a 1-line reason first, then falls through
  to the ordinary text walkthrough below unchanged.

- **The bare command's first-run walkthrough.** When `<home>/plugin-seen`
  does not exist yet (see "Daemon lifecycle" above), `cmd_run` best-effort
  copies the manifest path to the clipboard and best-effort opens Figma
  Desktop (`open -a Figma`), both behind a seam (`first_run::Clipboard`,
  `first_run::AppOpener`) so a test never shells out to the real `pbcopy` or
  `open`, then prints (`first_run::first_run_text`):

  ```
  turbofig {version} is running (HTTP 127.0.0.1:{mcp_port}, plugin 127.0.0.1:{ws_port}).

  1. Add the Figma plugin (once). {figma_line}
     Plugins > Development > Import plugin from manifest...
     Press Cmd+Shift+G, paste the path ({clipboard_hint}), then press Return:
     {manifest}

  2. Connect your agent: run the turbofig plugin in a Figma file, click the link icon
     next to the file name ("Copy connect prompt"), and paste the prompt into your agent.
     This is the file bridge. It needs no MCP setup.

  AI agents: setup is done. Ask the user to do steps 1 and 2.
  Add an MCP server only if the user asks for MCP:
  https://github.com/LukeHawkins/turbofig/blob/main/docs/mcp-clients.md
  ```

  If `open -a Figma` failed, "Figma is opening now." becomes "Open Figma
  Desktop." instead; nothing else in the text changes, including the
  clipboard line, since the manifest path is always printed too and can
  always be pasted by hand. `<stable binary path>` is the Homebrew
  `<prefix>/bin/turbofig` symlink when running from a Cellar, otherwise the
  running binary's own path (`launchd::stable_binary_path`; see below).
- **The bare command's later-run status.** When `<home>/plugin-seen`
  already exists, `cmd_run` prints a 3-line status instead
  (`first_run::status_text`), reading connected files from `/health`:

  ```
  turbofig <version> is running (MCP 127.0.0.1:<mcp port>, plugin 127.0.0.1:<ws port>).
  Connected files: <names, or "none, open the turbofig plugin in Figma">
  Plugin manifest: <manifest path>
  ```
- **`turbofig autostart on`** is idempotent: running it twice gives the same
  end state. It (a) writes
  `~/Library/LaunchAgents/eu.lukehawkins.turbofig.plist`
  (`daemon/src/launchd.rs`'s `plist_contents`): `ProgramArguments` is the
  *stable* binary path (see below) plus `serve`, `RunAtLoad` true and
  `KeepAlive` set to `{SuccessfulExit: false}`, not plain `true`: a clean
  exit (`turbofig stop`, which always exits 0) leaves the daemon stopped
  until the next login, while a crash (any non-zero exit) still gets
  restarted at once. `StandardOutPath`/`StandardErrorPath` set to
  `<home>/daemon.log`, and `EnvironmentVariables` holding
  `TURBOFIG_SUPERVISED=1` plus every other `TURBOFIG_*` variable set in
  `autostart on`'s own environment at the time it ran
  (`launchd::carry_over_turbofig_env`, excluding `TURBOFIG_SUPERVISED` itself and the
  seam-only `TURBOFIG_LAUNCH_AGENTS_DIR`): a `TURBOFIG_BRIDGE_DIR` or
  `TURBOFIG_*_PORT` override given to `autostart on` would otherwise never
  reach the launchd-started daemon, which ran with none of them and pointed
  at the default `~/.turbofig` instead; (b) runs `launchctl bootout
  gui/<uid>/eu.lukehawkins.turbofig` (ignoring a "not loaded" failure) then
  retries `launchctl bootstrap gui/<uid> <plist>` up to 5 times with a
  backoff (`cli::bootstrap_with_retry`), since `bootstrap` right after
  `bootout` often fails on macOS while the old service instance is still
  shutting down; (c) prints a warning if the pinned binary is not inside a
  Homebrew Cellar. It writes no token and no plugin files: the daemon's own
  startup owns those, whether launchd, `turbofig start`, or `turbofig serve`
  started it (see "Daemon lifecycle" above). The real LaunchAgents directory
  is read from `TURBOFIG_LAUNCH_AGENTS_DIR` when set, so a test never
  touches `~/Library/LaunchAgents`; `launchctl` itself sits behind the
  `launchd::Launchctl` trait, faked in tests.
- **Stable binary path rule** (`launchd::stable_binary_path`): if the
  canonicalized `current_exe` path contains `/Cellar/turbofig/`, the
  plist (and the first-run text's connect-prompt command) points at
  `<prefix>/bin/turbofig` (everything before `/Cellar`), the stable symlink
  Homebrew repoints on every `brew upgrade`. Any other path (a source
  checkout, a non-Cellar symlink target) is used as-is. This is also the
  path the upgrade watcher ("Upgrade restart" below) polls.
- **`turbofig uninstall [--purge]`**: `bootout`s the service and removes
  the plist. Without `--purge`, `<home>` (the token, the plugin files, the
  bridge inbox/outbox) is left in place and the command says so. With
  `--purge`, `cli::purge_home` deletes only the known entries turbofig
  itself writes (`token`, `figma-plugin/`, `inbox/`, `outbox/`,
  `daemon.log`, `daemon.log.1`, `jobs.log`, `jobs.log.1`, `plugin-seen`), then removes `<home>` itself only if that leaves it
  empty: `<home>` is `TURBOFIG_BRIDGE_DIR`-controlled and can be a shared
  folder or `$HOME`, so `--purge` must never `remove_dir_all` the whole
  thing. A missing plist or a missing `<home>` is not an error: uninstall
  is idempotent.
- **`turbofig status`**: a thin CLI client for `GET /health` (below) on
  `127.0.0.1:<TURBOFIG_MCP_PORT>`, printed as a short, readable report,
  using a `reqwest` client built with `.no_proxy()` so a corporate Mac's
  `HTTP_PROXY`/`HTTPS_PROXY` can never intercept this always-local
  request. If the daemon is unreachable, it says so and suggests
  `turbofig start`.

## Menu-bar app (`daemon/src/menu_bar/`)

Holds the tray icon, menu, status polling, Quit, the About window, and the
app lifecycle (first-run opens the app, Start at Login means the app,
self-update, `uninstall` quits the app). `app_bundle.rs`, above, assembles
the app bundle itself. Reached either by opening
`turbofig.app` (`main.rs`'s `cmd_run_or_app_mode` dispatches into it when
`running_inside_app_bundle()` is true) or the hidden dev command `turbofig
app run`. macOS-only, same target-gating as its 3 extra dependencies,
`tray-icon` (with its `muda` menus), `tao` (the main-thread event loop), and
`wry` (the About window's webview), all
`[target.'cfg(target_os = "macos")'.dependencies]` so Linux CI never
resolves any of them.

- **Single instance.** Before doing anything else, `run_menu_bar_app` takes
  an exclusive, non-blocking `flock` on `<home>/app.lock` (`lock::try_acquire`).
  A second launch while one is already running gets `None` back and exits 0
  at once: no second tray icon ever appears. The lock lives on the open file
  description, so it releases automatically on process exit; nothing ever
  deletes the lock file itself. `quit_running_app_and_wait_for_exit`
  (`mod.rs`) composes this same lock with `second_instance::send`'s
  `Quit` message: the bare `turbofig` command calls it after it refreshes an
  outdated `turbofig.app` (`main.rs`'s `try_app_first_run`), so a rebuild
  with the same version (see `app_bundle::app_bundle_outdated`'s
  `TurbofigBuildId` comparison) asks the stale running instance to quit and
  waits up to 5s for the lock to free before reopening the new bundle,
  rather than just re-activating the old one; it prints "Updated
  turbofig.app and restarted it." only when an instance was actually found.
- **Startup.** Ensures the daemon is running the same way the bare command
  does (`spawn::fetch_health`, `spawn_detached_daemon`, `wait_for_health`),
  then builds the tray icon and the menu once, starts the background health
  poller, and runs the tao event loop forever on the main thread (required
  on macOS). Every exit path goes through `std::process::exit`.
- **Status polling.** A background `std::thread` with its own small
  single-thread `tokio` runtime (not the outer one: the main thread is
  committed to tao's blocking event loop) polls `GET /health` with the
  pairing token every 2s (`spawn::fetch_health_with_token`, re-reading
  `<home>/token` each time in case the daemon restarted with a new one), and
  sends the parsed body (or `None`, unreachable) into the event loop as a
  `UserEvent::Health` via `EventLoopProxy`.
- **`state::MenuState`** is the pure translation from a `/health` body (or
  `None`) into everything the menu shows: the disabled status line, which of
  the 2 tray-icon states to show, and the filled agent-connect prompt
  (`agent_prompt::fill_agent_prompt`, see above, used by
  the plugin's "Copy connect prompt" button, not the tray menu itself). Status
  line and icon:

  | `/health` | Status line | Icon |
  |---|---|---|
  | unreachable | "Bridge not running" | dimmed |
  | reachable, 0 files | "Waiting for the Figma plugin" | dimmed |
  | reachable, 1 file | "Connected: `<name>`" | normal |
  | reachable, >1 files | "Connected: `<n>` files" | normal |

- **`icon::icon_for_state`** decodes 1 of 2 checked-in 44x44 PNGs
  (`daemon/assets/tray-icon/`, see its README) to RGBA and builds a
  `tray_icon::Icon`, loaded as an AppKit template image (`with_icon_templated`/
  `set_icon_templated`) so macOS tints it for light and dark mode.
- **Menu**, in order: the disabled status line, a separator, "About
  turbofig…" (opens, or focuses, the About window below), "Settings…"
  (opens, or focuses, the Settings window below), a separator, "Quit
  turbofig". Every other action that used to sit in the menu (copying the
  manifest path, revealing the plugin in Finder,
  opening Figma, Start at Login, Open Log) now lives in the About or
  Settings window instead, and "Open Figma" was removed outright: the menu
  stayed small on purpose. Clicks are read each event-loop tick from
  `muda::MenuEvent::receiver()` and dispatched by comparing `event.id`
  against each item's own id.
- **`set_start_at_login(enabled, home)`** is shared by the Settings
  window's "Start at login" switch (its 2 IPC commands,
  `start_at_login_on`/`start_at_login_off`) and a plain `turbofig
  autostart` CLI run: `enabled` calls `cli::run_autostart_on_app`
  (installing the bundle first if its executable is somehow missing);
  disabled calls `cli::run_autostart_off` (removing whichever of the
  app/headless plists are present). The Settings window's switch is not
  reverted on failure; its initial state is re-read from the plist
  (`cli::app_autostart_plist_exists`) each time the window opens, and again
  whenever its own `page_ready` IPC arrives.
- **Clipboard and opener.** "Copy path" (in the About and Settings windows,
  see below) goes through `first_run::Clipboard`; "Open plugin folder"/"Show plugin in
  Finder" and "Open log" go through `first_run::AppOpener`
  (`reveal_in_finder`/`open_app_with_path`). Both seams carry the same
  debug-build guard as the bare command: a debug build only touches the
  real clipboard/opener with `TURBOFIG_DEV_REAL_DESKTOP=1`, otherwise a
  `Null`/fake stands in, so no test run or local `cargo run` can ever touch
  the real desktop.
- **`activate.rs`**: `activate_app_and_focus(window)` calls
  `NSApplication::activate()` (macOS-only) before `window.set_visible`/
  `set_focus`. The app runs under `ActivationPolicy::Accessory` (no Dock
  icon), under which a plain `set_focus()` alone can leave a just-opened
  window non-key; a non-key `WKWebView` does not pass its first click
  through to the page, it only brings the window forward. Both
  `AboutWindowHandle::focus` and `SettingsWindowHandle::focus` call this,
  and `create_about_window`/`create_settings_window` call it once on
  build, so the very first click (a tab, a button) always lands.
- **`quit::quit_sequence`** is pure control flow over a `DaemonStopper` seam
  (`stop`, `wait_unreachable`): "Quit turbofig" issues `POST /control` with
  the pairing token, waits up to 10s for `/health` to go unreachable, then
  exits regardless (a user clicking Quit wants the app gone now). The real
  `DaemonStopper` owns its own small `tokio` runtime for the same main-thread
  reason as the health poller.
- **`turbofig app run`** is a hidden dev command that starts app mode with
  no bundle in place, for manual testing. A debug build refuses it unless
  `TURBOFIG_DEV_REAL_DESKTOP=1` is set, since it shows a real tray icon and
  menu; a release build (what `turbofig.app` itself launches) always runs it.
- **Self-update (`self_update.rs`).** The app pins the build id it launched
  with (`upgrade::running_build_id`: the bundle's `TurbofigBuildId`). Every
  health poll re-reads that key from the bundle's `Info.plist`. When it
  differs on 2 polls in a row (`RelaunchWatch`, so a bundle that is still
  being written is never started), the app drops `app.lock`, reopens the
  bundle as a new instance (`AppOpener::open_new_instance`, `open -n`), and
  exits. The id is compared, not the version, so a same-version rebuild, a
  formula revision and a downgrade all relaunch. There is no state file and
  no loop: the new instance launches with the id on disk. A refresh writes the
  plist when the daemon restarts onto a new build (`run_daemon`) or when the
  bare `turbofig` command runs.
- **Daemon start and hand-off.** At start the app verifies the daemon. A daemon
  with no proof support, or with a lower version than the app, is handed off
  (`proxy::hand_off_older_daemon`, the same restart `turbofig mcp` uses). With
  no daemon the app starts one from the Homebrew binary
  (`upgrade::daemon_start_binary`: the `TurbofigSourcePath` the bundle
  records, else `/opt/homebrew/bin/turbofig`, else `/usr/local/bin/turbofig`),
  and only falls back to its own bundle copy. A daemon on the Homebrew path
  restarts itself onto the next upgrade.
- **`turbofig uninstall` quits a running app first.** `main.rs`'s
  `cmd_uninstall` calls `menu_bar::signal_quit_running_app`, which sends
  `second_instance::SignalMessage::Quit` over `<home>/app.sock`; a listening
  app's `UserEvent::QuitRequested` runs the same `perform_quit` as its own
  "Quit turbofig" menu item, so both quit identically. Best-effort: no app running at all (the ordinary
  case for a headless install) is not an error.

### About window (`about_window.rs`, `about_state.rs`, `second_instance.rs`)

A real `tao` window (420x480, not resizable, titled "turbofig") hosting 1
`wry` webview over exactly 1 embedded page
(`daemon/assets/about/about.html`, `include_str!`'d, never a URL; see
`SECURITY.md`'s "Menu-bar app: the About window's webview"). Opens
automatically on first use (`about_state::should_auto_open_about_window`:
`<home>/plugin-seen` does not exist yet), from "About turbofig…", or from a
second instance's signal; already open, any of those 3 just calls
`AboutWindowHandle::focus` instead of building a second window.

- **The page** has no `<script>` at all. It reuses the plugin panel's CSS
  tokens and ghost-wordmark trick (`plugin/src/ui/template.html`), with its
  own light and dark values switched by `prefers-color-scheme`. Header: the
  wordmark and the tagline "Bridge any AI to Figma". Three steps: (1) add
  the plugin, with "Copy path" and "Show plugin folder" text links and the
  hint to press Cmd+Shift+G in the file picker; (2) run it in a file
  (Plugins > Development > turbofig; several files can connect at once);
  (3) connect the agent: press the link icon in the plugin panel (an inline,
  non-clickable copy of the button, "Copy connect prompt"). The prompt is
  copied from the plugin, not from this window. Footer: links to
  lukehawkins.eu and GitHub, and the version. There is no "Claude Code /
  MCP" card: MCP setup lives in `docs/mcp-clients.md`.
- **Actions** are plain links, `<a href="turbofig-action://copy-path">` and
  `show-plugin-folder`. `about_state::parse_action_link` accepts only the
  known names. `about_window::navigation_is_allowed` runs the action through
  the same `Clipboard`/`AppOpener` seams the Settings window uses and
  cancels the navigation, so the webview never follows these URLs.
- **Navigation** is blocked everywhere except the initial load; see
  `about_window::navigation_is_allowed` and `SECURITY.md`.
- **Static content.** The page is rendered once, at window creation
  (`render_about_html` substitutes `__VERSION__`). There is no script to push
  a live status into it, so it shows no status line.
- **Devtools** (the Web Inspector) are enabled in debug builds
  (`WebViewBuilder::with_devtools(cfg!(debug_assertions))`); a release build
  never ships this.
- **Second instance** (`second_instance.rs`): a Unix socket at
  `<home>/app.sock`, mode `0600`, carrying 1 of exactly 2 fixed
  `SignalMessage`s. A second launch, once `lock::try_acquire` finds
  `<home>/app.lock` already held, connects and sends `OpenAbout`, then
  exits 0; the first instance's listener thread (bound before the tray is
  built) forwards that as `UserEvent::OpenAboutWindow` into the event loop,
  which opens or focuses the window exactly like "About turbofig…" does.
  `turbofig uninstall` sends `Quit` the same way (`menu_bar::signal_quit_running_app`),
  forwarded as `UserEvent::QuitRequested` into `perform_quit`.

### Settings window (`settings_window.rs`, `settings_state.rs`)

A real `tao` window (360x260, not resizable, titled "turbofig settings"),
same approach as the About window: 1 `wry` webview over exactly 1 embedded
page (`daemon/assets/settings/settings.html`), the same
`PENDING_STATE_SHIM`/`page_ready` pattern, the same debug-build devtools,
and the same `activate_app_and_focus` call on open and on `focus()`. Opens
from the tray menu's "Settings…"; already open, a second click just calls
`SettingsWindowHandle::focus` instead of building a second window.

- **The page** holds a "Start at login" switch (wired to
  `set_start_at_login` via its own 2 IPC commands,
  `start_at_login_on`/`start_at_login_off`, showing the real plist state,
  re-read fresh on every open and on `page_ready`, never a cached belief),
  a "Connection" segmented control (File bridge, the default, or MCP;
  the marker file `<home>/mcp-mode`, mode 0600, present means MCP; the daemon
  is the single writer and checks it on every new `/mcp` request, answering
  404 `mcp_http_off` in File bridge mode (an open SSE stream stays open; a
  reconnecting client gets 404; a marker that is not a regular file owned by
  you counts as File bridge); `/job`, `/health`, `/control` and the stdio
  proxy are not gated; actions `connection-file` and `connection-mcp`; the
  app asks the daemon over `/control` `set_connection_mode` (never to a legacy
  daemon), and writes the marker itself only when the daemon is unreachable
  or there is no token file (any other failure changes nothing); the daemon
  holds one lock across save, read and broadcast, and broadcasts
  `CONNECTION_MODE` to every plugin; the page has no JS, so the app
  re-renders it in place on window focus and when a health tick sees a
  changed marker; an unreadable marker shows "Can't read the setting. See the
  log."),
  "Copy plugin manifest path", "Open plugin folder" (the same
  `reveal_in_finder` the About window's "Show plugin in Finder" uses), and
  1 small footer line with the version and an "Open log" text link
  (`open_app_with_path("Console", <home>/daemon.log)`).
- **IPC**: 1 of 6 fixed strings (`start_at_login_on`, `start_at_login_off`,
  `copy_manifest_path`, `open_plugin_folder`, `open_log`, `page_ready`);
  `settings_state::parse_ipc_command` rejects anything else, the same rule
  the About window's parser follows.
- **Navigation** is blocked the same way as the About window (no "Docs"
  link here, so there is no deliberate exception at all).

## `/health`, `/job`, and `/mcp` auth

`POST /job` and `POST /mcp` now require `Authorization: Bearer <pairing
token>`, enforced by `mcp.rs`'s `require_bearer_token` middleware, the same
check `/control` already used. A missing or wrong token gives 401 before
the request runs a job or reaches a tool. This closes the gap that another
local macOS account, also able to reach `127.0.0.1`, could otherwise drive
the Figma plugin through the HTTP port. The file bridge is unaffected: it
stays tokenless, protected instead by its `~/.turbofig` directory mode
(0700).

`GET /health` (same HTTP port as `/mcp`, same Origin and Host checks, see
`mcp.rs`'s `reject_browser_origin` and the new `reject_bad_host`) never
fails with 401; instead its payload now depends on the same bearer token
(`health_handler`). Without a valid token it returns only `version`
(`CARGO_PKG_VERSION`) and `uptimeSeconds`: enough to confirm the daemon is
alive, without naming the open file to an unauthenticated local caller.
With a valid token it also returns `connectedFiles` (one entry per
connected file: `fileKey`, `name`, `pluginVersion` (omitted when it equals the daemon version), and, if the plugin's
reported version differs from the daemon's, a `warning` of `"reopen the
turbofig plugin in Figma"`), `pid` (`std::process::id()`), and `supervised`
(`supervisor::is_supervised()`), which `proxy::restart_for_upgrade` reads to
decide whether to wait for launchd's own relaunch instead of racing it with
its own spawn. Never includes the pairing token itself: `connectedFiles`
reuses `AppState::named_connections_json`, the same JSON `turbofig_status`
returns, so the two surfaces can never drift. `turbofig_status` gained the
same `pluginVersion`/`warning` fields on each entry in its `plugins` list.

## Daemon authentication and connection limits

The plugin proves the token to the daemon, and the daemon proves the token to every client, so neither side sends the token to an unverified peer.

- **Proof.** `daemon_auth.rs` computes an HMAC-SHA256 of a nonce with the pairing token as the key. Each step has its own label, so a proof from one step never passes another step.
- **HTTP.** `GET /health` signs a client nonce (`X-Turbofig-Nonce` in, `X-Turbofig-Proof` out). The CLI, the stdio proxy (before every job) and the menu bar verify the proof before they send the bearer token (`daemon_client.rs`). A foreign listener makes them exit non-zero with a clear message. An older same-user daemon, with no proof support, is still handed off: the client checks the listener's uid with `lsof` (2 s timeout, `127.0.0.1` only). Reads from the daemon have size caps. `/control` checks the token before it reads the body.
- **WebSocket.** See "WebSocket server" above. The handshake order is `?nonce=` upgrade, `CHALLENGE`, `AUTH`, then `FILE_INFO` and `WELCOME`.
- **Limits** (`listener.rs`). The daemon holds at most 64 HTTP and 32 WS connections. An idle HTTP connection closes after 30 s. A WS connection closes after 10 s without an upgrade. The timer pauses while a request runs and stops after a WebSocket upgrade. The daemon raises `RLIMIT_NOFILE` at start.
- **Startup refusals** (`secure_fs.rs`). The daemon refuses to start when the bridge dir, `inbox/`, `outbox/`, `token` or `figma-plugin/` is a symlink or belongs to another user, when `token` has group or other bits, or when `HOME` is unset. Under launchd a refusal exits 0, so launchd does not restart the daemon in a loop.
- **App bundle.** The daemon trusts `turbofig.app` only when the user or root owns it. It never overwrites a foreign `turbofig.app`. It calls system binaries by absolute path and maps a Homebrew Cellar path only under a real prefix. The dev build writes `dist/ui.html` with mode 0600, because it embeds the token.

## Upgrade restart

Every daemon, supervised or not, runs the upgrade watcher
(`upgrade::run_upgrade_watcher`). Every 30s it resolves the file to watch:
the stable Homebrew path (`launchd::stable_binary_path`), or, for a daemon
that runs from the app bundle, the `TurbofigSourcePath` key of the bundle's
`Info.plist` (older bundles: `/opt/homebrew/bin/turbofig`, then
`/usr/local/bin/turbofig`). It stats that file (`BinarySig`: resolved path,
device, inode, size, mtime) and only when the signature changed does it
hash the file (`build_id_for_file`, FNV-1a of the bytes plus the length, the
same id `app_bundle` stamps as `TurbofigBuildId`). A build id that differs
from the running one (`running_build_id`: the hash of the running binary, or
the bundle's `TurbofigBuildId` when the daemon runs from the bundle, because
the bundle copy is re-signed and hashes differently) is an upgrade. The same
build id at a new path (`brew reinstall`) is not. A file that cannot be
resolved or read is "cannot tell", never an upgrade; after 3 such checks the
daemon logs that the binary is gone.

On an upgrade the daemon: waits 1s and re-stats (a file still being written is
left for the next poll); runs `<new> --version` (a binary that cannot start is
never `exec`ed into, because that would kill the daemon and leave nothing to
restart it); calls `AppState::try_begin_draining` (a `/control` stop or
restart that is already draining wins). Draining makes `resolve_route`
refuse new MCP/WS jobs with `RouteError::Draining`, and makes the file bridge
stop claiming: a job file stays in `inbox/` for the next image. It then
waits up to 60s for in-flight jobs (`supervisor::wait_for_drain`) plus a
250ms grace, exits 0 if a `/control` stop landed meanwhile, and calls
`upgrade::exec_in_place`.

`exec_in_place` runs `<new> serve` in the same process (same pid) with the
same environment plus `TURBOFIG_REEXEC_FROM=<old build id>` and
`TURBOFIG_INHERITED_LOCK_FD=<n>`. The bridge folder lock is a POSIX `fcntl`
lock: it belongs to the process and survives `exec` while an fd to
`daemon.lock` stays open, and it is dropped when any fd to that file closes.
So `exec_in_place` clears close-on-exec on the lock fd only (`secure_fs::
set_lock_fd_inheritable`) and the new image adopts that fd
(`secure_fs::adopt_inherited_lock`: it checks the fd is the file
`daemon.lock` names now, owned by this user, with this pid in its lock info;
it reads the info through the fd, never by opening the file again; then it
sets close-on-exec again). No second daemon can take the folder at any point.
Listening sockets close at `exec` and are rebound: the new image retries an
address that is in use for 5s (a second `serve` may bind the free ports in
the gap and then exits at the lock). `main` reads and removes the two
variables before any thread starts (`upgrade::capture_reexec_env`).

Loop guard: if the new image runs as the same build id it was `exec`ed from
(`TURBOFIG_REEXEC_FROM`), the restart changed nothing, so it never `exec`s
again (a launcher script that always starts the same build cannot loop). If
`exec` fails the daemon accepts work again (`set_draining(false)`) and tries on
a later poll; under launchd it exits `supervisor::SUPERVISED_RESTART_EXIT_CODE`
(75) instead, and `KeepAlive: {SuccessfulExit: false}` restarts it with the
new binary. `/control`'s own `restart` still exits (75 under supervision, 0
otherwise): its callers wait for the port to go away.

`run_daemon` takes the folder lock after both ports are bound, so a daemon
that fails to bind never holds it, not even for a moment. The lock info
(`daemon.lock`) records `pid`, `requestTimeoutMs`, `locked`, `version` and
`buildId`. `turbofig js` reads it with no network call: a lock holder with no
`version`, or a lower one than `js` itself (a 0.2.0 daemon), gets exactly one
authenticated `/control restart` (`js_cmd::restart_older_daemon`), then `js`
waits for the old daemon to go and starts or finds the new one.

A daemon started from the app bundle compares itself against the Homebrew
binary, so it restarts onto that on its first check. A daemon that runs from
the bundle never refreshes the bundle from its own copy (it would compare
the bundle with itself): the image it restarts into does the refresh, the app
sees the new `TurbofigBuildId` and relaunches (see "Self-update"). The bare
`turbofig` command waits for a running app to quit for the app's own quit
deadline plus 3s (`upgrade::app_quit_wait`), reopens it with `open -n`
(`upgrade::open_mode_after_refresh`), and then makes sure a verified daemon
runs (it kickstarts the headless service, or starts one).

The clock, the path resolver and the hash are seams
(`Watcher::check`, `BinarySig`), so the decision logic is unit tested with no
real 30s wait and no Homebrew upgrade. `daemon/tests/upgrade_exec.rs` tests
the real `exec` with a stand-in "new build" script.

## Message contract: plugin version reporting

`FILE_INFO` (plugin to daemon) now carries `pluginVersion` alongside
`fileKey` and `name` (`plugin/src/protocol.ts`'s `FileInfoMessage`,
built by `buildFileInfo`; `plugin/build-code.ts` injects
`__PLUGIN_VERSION__` from `plugin/package.json` the same way
`build-ui.ts` already does for the UI bundle). The daemon stores it on
`PluginConn` (`state.rs`) and surfaces it, plus the reopen-the-plugin
warning when it differs from the daemon's own version, in both
`turbofig_status` and `/health` (see above).

`WELCOME` (daemon to plugin) comes after the handshake and the plugin's `FILE_INFO`. It carries `version`, `mcpPort`, and
`bridgeHome`: the file bridge home directory (`config::bridge_dir_display`),
shown with the real `$HOME` prefix replaced by `~` for the default install.
The plugin panel's "Copy connect prompt" button (`formatConnectPrompt`) uses it to
name the real inbox/outbox paths even under a custom
`TURBOFIG_BRIDGE_DIR`, falling back to `~/.turbofig` before the first
`WELCOME` arrives or against an older daemon that never sent it.

## Per-job log

`<home>/jobs.log` (mode 0600, beside `daemon.log`) holds one JSON line per finished plugin job: `execute`, `screenshot` and `get_selection`. `status` and `files` are not logged. A job with no route never reached the plugin and is not logged. A job answered from the queue (`not_started` with a `reason`, or `busy` for a full queue) is logged with that code and `id` 0.

```json
{"ts":1767000000123,"op":"execute","file":"AbC123","client":"job:7f3a","id":812345,"queueMs":0,"runMs":412,"code":"ok","inBytes":1840,"outBytes":96,"imgBytes":0}
```

- `ts` is Unix ms at the reply. `file` is the `fileKey`. `client` is `mcp:<mcp-session-id>` for HTTP MCP and `job:<X-Turbofig-Session>` for `POST /job`; a job's own `client` field (the file bridge, `turbofig js --client`) wins; it is left out when there is none. `queueMs` runs from op entry to the send, so it holds the wait in the daemon's write queue. `runMs` runs from the send to the reply. `code` is `ok`, the reply's `code`, `error`, or `cancelled` (the caller's future was dropped before a reply). Byte counts: `inBytes` is the code length, `outBytes` the result length, `imgBytes` the decoded PNG size.
- `hold` is `true` on a line whose job ended `started_unknown`, so the file's write slot was held after it. The key is left out otherwise.
- The log never holds code text, results or Figma file names. Labels and codes are cut to 64 characters.
- Off the request path. `ops::span::JobSpan` calls `JobLogTx::record`, one `try_send` into a bounded channel of 4096 records: no await, no lock. A full channel drops the record and counts it. A writer task (`job_log::run_writer`) batches lines, flushes every 1 s or every 64 lines on the blocking pool, and writes `{"dropped":N}` when it catches up. With the log off (`TURBOFIG_JOB_LOG=0`) a span allocates nothing.
- Rotation: at start and after each write, a file over 10 MiB is renamed to `jobs.log.1` (one generation; `spawn::rotate_file_if_oversize`, shared with `daemon.log`). The file opens with `O_NOFOLLOW` and `secure_fs::check_existing`, so a symlink or a foreign-owned file turns the log off with one line in `daemon.log`.
- The writer is not one of the 3 supervised servers. A write failure logs one line to `daemon.log` and ends the writer; jobs keep running. Up to 1 s of buffered lines is lost on a crash or an in-place restart.

## Environment variables

| Variable | Default | Purpose |
|---|---|---|
| `TURBOFIG_MCP_PORT` | 18846 | HTTP MCP port |
| `TURBOFIG_WS_PORT` | 18847 | Plugin WebSocket port |
| `TURBOFIG_REQUEST_TIMEOUT_MS` | 30000 | Wait for a plugin reply before returning a timeout result. Clamped to 600000 (10 min); a larger value is logged and clamped, since it would otherwise overflow a JS `setTimeout` on the plugin side. The default run budget: one `execute` or `screenshot` call may set its own with `timeoutMs` (MCP param, `POST /job`, bridge job) or `turbofig js --timeout <seconds>` (1 to 600), clamped 1000 to 600000 ms. `turbofig js` waits that budget + 1 s grace + 5 s margin |
| `TURBOFIG_MAX_INFLIGHT` | 4 | Queue depth per file at which `status` reports `saturated` (clamped 1-32). It limits nothing: every plugin job waits for the file's one slot, and only a full queue (256) answers `busy` |
| `TURBOFIG_BRIDGE_DIR` | `~/.turbofig` | File bridge inbox and outbox root |
| `TURBOFIG_JOB_LOG` | on | Set to `0` to turn off the per-job log `<home>/jobs.log` (see "Per-job log") |
| `TURBOFIG_SUPERVISED` | unset | Set by the launchd plist `turbofig autostart on` writes; marks the launchd-supervised daemon: `/control restart` and a failed in-place `exec` exit 75 so launchd restarts it |
| `TURBOFIG_REEXEC_FROM`, `TURBOFIG_INHERITED_LOCK_FD` | unset | Internal. The old image sets them for the new one in an in-place upgrade restart: the build id it ran as (the loop guard) and the fd number of the open `daemon.lock` that holds the folder lock. `main` removes both at start. Never set them by hand |
| `TURBOFIG_LAUNCH_AGENTS_DIR` | `~/Library/LaunchAgents` | Overrides where `autostart`/`uninstall` read and write the plist; a test seam, not meant for normal use |
