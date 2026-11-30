//! The menu-bar app: tray icon, menu, status polling, the Quit sequence,
//! and the About window. Steps 2 and 3 of the macOS app bundle (step 1:
//! `app_bundle.rs`; step 4: first-run, login item, docs).
//!
//! Every piece of actual logic lives in a sibling module with no
//! `tray-icon`/`tao`/`wry` dependency at all (`state`: the health-to-
//! `MenuState` translation; `icon`: PNG decoding; `lock`: the single-instance
//! guard; `quit`: the stop-then-confirm sequence; `about_state`: the About
//! window's IPC parsing, chip mapping, and first-use rule; `second_instance`:
//! the cross-process open-about signal), so it is unit-tested with no
//! window, no tray icon, no webview, and no event loop ever created. This
//! file and `about_window.rs` are the only places that build a real tray
//! icon, window, webview, or event loop; nothing in the crate's test suite
//! calls `run_menu_bar_app` or `create_about_window`. This file's own
//! `#[cfg(test)]` block only ever exercises `quit_running_app_and_wait_for_exit`,
//! which composes `lock`/`second_instance` with no tray/window/webview
//! involved either; `about_window.rs` still carries none of its own.

mod about_state;
mod about_window;
mod activate;
mod icon;
mod link_policy;
mod lock;
mod quit;
mod second_instance;
mod self_update;
mod settings_state;
mod settings_window;
mod state;
mod supervise;

pub use lock::{try_acquire, AppLock};
pub use quit::{quit_sequence, DaemonStopper};
pub use state::{build_menu_state, ConnectedFileInfo, IconState, MenuState};

/// Signals a running app instance (if any) to quit, over `<home>/app.sock`,
/// the same socket a second launch uses to ask for the About window.
/// `turbofig uninstall` calls this before its own steps, so the app is
/// never left running (and holding the daemon up) under a home directory
/// `uninstall` is about to tear down. `Ok(true)`: an app was listening and
/// was told to quit. `Ok(false)`: no app was running (the ordinary case
/// when the user never installed, or already quit, the menu-bar app).
pub fn signal_quit_running_app(home: &Path) -> std::io::Result<bool> {
    second_instance::send(&home.join("app.sock"), second_instance::SignalMessage::Quit)
}

/// Asks a running app instance (if any) to open its About window, over
/// `<home>/app.sock`. `Ok(true)`: an app accepted the signal. `Ok(false)`:
/// no app was listening. Used by the bare `turbofig` command.
pub fn signal_open_about_running_app(home: &Path) -> std::io::Result<bool> {
    second_instance::send(
        &home.join("app.sock"),
        second_instance::SignalMessage::OpenAbout,
    )
}

/// True when a running app listens on `<home>/app.sock`. The probe connects,
/// sends nothing and closes, so it never takes `<home>/app.lock` (a flock
/// probe could make an app that is starting see the lock taken and exit).
pub fn app_is_running(home: &Path) -> bool {
    second_instance::is_listening(&home.join("app.sock"))
}

/// Asks a running app instance (if any) to quit, then waits until
/// `<home>/app.lock` is free or `deadline` elapses. Used by the bare
/// `turbofig` command after it refreshes an outdated `turbofig.app`
/// (`main.rs`'s `try_app_first_run`): the old instance is still running the
/// stale binary, so it must exit before the freshly installed bundle is
/// reopened, rather than the open just re-activating the stale one.
///
/// Returns `false` at once, with no signal sent, when no instance is
/// running (`<home>/app.lock` was free): nothing to restart. Returns `true`
/// once an instance is found and asked to quit, whether or not it actually
/// released the lock before `deadline`: the caller proceeds to reopen the
/// bundle either way, and `true` is what tells it to print its own
/// "restarted" line.
///
/// `sleep` is an explicit seam (the same pattern `cli.rs`'s
/// `bootstrap_with_retry` uses), so a test can exercise the poll loop with
/// no real wait.
pub fn quit_running_app_and_wait_for_exit(
    home: &Path,
    deadline: Duration,
    poll_interval: Duration,
    sleep: &dyn Fn(Duration),
) -> bool {
    let lock_path = home.join("app.lock");
    match lock::try_acquire(&lock_path) {
        Ok(Some(_lock)) => return false, // nothing was running; lock released on drop
        Ok(None) => {}                   // an instance holds the lock; ask it to quit below
        Err(_) => return false,          // can't tell; don't block the refresh on this
    }

    let _ = signal_quit_running_app(home);

    let start = std::time::Instant::now();
    loop {
        if let Ok(Some(_lock)) = lock::try_acquire(&lock_path) {
            return true;
        }
        if start.elapsed() >= deadline {
            return true; // gave it our best shot; the caller reopens anyway
        }
        sleep(poll_interval);
    }
}

use crate::first_run::{AppOpener, Clipboard};
#[cfg(debug_assertions)]
use crate::first_run::{FakeClipboard, FakeOpener, NullClipboard};
use about_window::{create_about_window, AboutWindowContext, AboutWindowHandle};
use settings_window::{create_settings_window, SettingsWindowContext, SettingsWindowHandle};
use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tao::event::{ElementState, Event, KeyEvent, StartCause, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopWindowTarget};
use tao::keyboard::{KeyCode, ModifiersState};
use tao::platform::macos::{ActivationPolicy, EventLoopExtMacOS};
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::TrayIconBuilder;

/// How often the background poller refetches `/health`.
const HEALTH_POLL_INTERVAL: Duration = Duration::from_secs(2);
/// How long "Quit turbofig" waits for `/health` to go unreachable before
/// exiting anyway. Shorter than `STOP_UNREACHABLE_DEADLINE` in `main.rs`
/// (65s): a stuck quit must never leave the user staring at a tray icon
/// that refuses to go away.
pub const QUIT_WAIT_DEADLINE: Duration = Duration::from_secs(10);

/// True when a debug build may touch the real desktop (clipboard, Figma,
/// Console). Mirrors `main.rs`'s own guard of the same name.
#[cfg(debug_assertions)]
fn debug_real_desktop_allowed() -> bool {
    std::env::var("TURBOFIG_DEV_REAL_DESKTOP").as_deref() == Ok("1")
}

fn clipboard_for_app() -> Box<dyn Clipboard> {
    #[cfg(debug_assertions)]
    {
        if let Ok(path) = std::env::var("TURBOFIG_TEST_FAKE_CLIPBOARD") {
            return Box::new(FakeClipboard::new(PathBuf::from(path)));
        }
        if !debug_real_desktop_allowed() {
            return Box::new(NullClipboard);
        }
    }
    Box::new(crate::first_run::RealClipboard)
}

fn opener_for_app() -> Box<dyn AppOpener> {
    #[cfg(debug_assertions)]
    {
        if let Ok(v) = std::env::var("TURBOFIG_TEST_FAKE_OPENER") {
            return Box::new(FakeOpener::new(v == "success"));
        }
        if !debug_real_desktop_allowed() {
            return Box::new(FakeOpener::new(false));
        }
    }
    Box::new(crate::first_run::RealAppOpener)
}

/// The real `DaemonStopper`: `POST /control` with the pairing token, then
/// polls `/health` until it stops answering or `QUIT_WAIT_DEADLINE` elapses.
/// Owns a small single-thread `tokio` runtime so `quit_sequence`'s sync
/// trait methods can drive the existing async `spawn`/`reqwest` helpers
/// without the caller (the tao event loop, itself not async) needing one.
struct RealDaemonStopper {
    rt: tokio::runtime::Runtime,
    client: reqwest::Client,
    mcp_port: u16,
    home: PathBuf,
}

impl RealDaemonStopper {
    /// Builds a `RealDaemonStopper` for `home`/`mcp_port`: its own small
    /// single-thread `tokio` runtime and HTTP client, ready for `stop`/
    /// `wait_unreachable`. Shared by the tray menu's "Quit turbofig" and the
    /// About window's `quit` IPC command, so both go through one
    /// construction path.
    fn new(home: PathBuf, mcp_port: u16) -> Self {
        Self {
            rt: tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build a tokio runtime for the quit sequence"),
            client: crate::spawn::build_admin_client().unwrap_or_else(|_| reqwest::Client::new()),
            mcp_port,
            home,
        }
    }
}

impl DaemonStopper for RealDaemonStopper {
    fn stop(&self) -> bool {
        self.rt.block_on(async {
            let Some(token) = crate::read_token_file(&self.home).await else {
                return false;
            };
            // `send_control` verifies the daemon before it sends the token.
            crate::daemon_client::send_control(self.mcp_port, &token, "stop")
                .await
                .map(|status| status.is_success())
                .unwrap_or(false)
        })
    }

    fn wait_unreachable(&self) -> bool {
        self.rt.block_on(crate::spawn::wait_for_unreachable(
            &self.client,
            self.mcp_port,
            QUIT_WAIT_DEADLINE,
        ))
    }
}

/// `UserEvent`: the only thing crossing from a background thread (the
/// health poller, or the second-instance signal listener) into the tao
/// event loop's handler.
enum UserEvent {
    Health(Option<serde_json::Value>),
    /// A second instance signalled this one over `<home>/app.sock`
    /// (`second_instance`): open the About window, or focus it if it is
    /// already open.
    OpenAboutWindow,
    /// `turbofig uninstall` signalled this one over `<home>/app.sock` to
    /// quit, the same as its own "Quit turbofig" menu item.
    QuitRequested,
    /// "Start at login" changed in the Settings window: re-render it so its
    /// text shows the new state (the page has no JavaScript).
    ReloadSettings,
}

/// Builds the static part of the menu (every item, in the exact documented
/// order) and returns handles to the ones that change or that `mod.rs`
/// dispatches clicks against: the status line, the tray icon's menu itself
/// (so `mod.rs` can hand it to the tray builder), and the item ids.
///
/// The menu is exactly: the disabled status line, a separator, "About
/// turbofig…", "Settings…", "Start turbofig" (enabled only while the
/// daemon is down), a separator, "Quit turbofig". Every other
/// action (copying the agent prompt or the manifest path, revealing the
/// plugin in Finder, opening Figma, Start at Login, Open Log) moved into
/// the About or Settings window; "Open Figma" was removed entirely. See
/// `ARCHITECTURE.md`'s "Menu-bar app" section.
struct MenuHandles {
    menu: Menu,
    status_item: MenuItem,
    about_item: MenuItem,
    settings_item: MenuItem,
    start_item: MenuItem,
    quit_item: MenuItem,
}

fn build_menu(status_text: &str) -> MenuHandles {
    let menu = Menu::new();
    let status_item = MenuItem::new(status_text, false, None);
    let about_item = MenuItem::new("About turbofig\u{2026}", true, None);
    let settings_item = MenuItem::new("Settings\u{2026}", true, None);
    // Enabled only while the daemon is down (see `UserEvent::Health`).
    let start_item = MenuItem::new("Start turbofig", false, None);
    let quit_item = MenuItem::new("Quit turbofig", true, None);

    let _ = menu.append_items(&[
        &status_item,
        &PredefinedMenuItem::separator(),
        &about_item,
        &settings_item,
        &start_item,
        &PredefinedMenuItem::separator(),
        &quit_item,
    ]);

    MenuHandles {
        menu,
        status_item,
        about_item,
        settings_item,
        start_item,
        quit_item,
    }
}

/// Opens the About window, or brings it to the front if it is already open.
/// Shared by "About turbofig…", the first-use auto-open, and a second
/// instance's signal, so all 3 paths behave identically.
fn open_or_focus_about_window(
    target: &EventLoopWindowTarget<UserEvent>,
    handle_cell: &Rc<RefCell<Option<AboutWindowHandle>>>,
    ctx: &AboutWindowContext,
) {
    let mut guard = handle_cell.borrow_mut();
    if let Some(handle) = guard.as_ref() {
        handle.focus();
        return;
    }
    match create_about_window(target, ctx.clone()) {
        Ok(handle) => {
            *guard = Some(handle);
        }
        Err(e) => {
            eprintln!("turbofig: could not open the About window: {e}");
        }
    }
}

/// Opens the Settings window, or brings it to the front if it is already
/// open. A second "Settings…" click just focuses the existing window, the
/// same rule `open_or_focus_about_window` follows for About.
fn open_or_focus_settings_window(
    target: &EventLoopWindowTarget<UserEvent>,
    handle_cell: &Rc<RefCell<Option<SettingsWindowHandle>>>,
    ctx: &SettingsWindowContext,
) {
    let mut guard = handle_cell.borrow_mut();
    if let Some(handle) = guard.as_ref() {
        handle.focus();
        return;
    }
    match create_settings_window(target, ctx.clone()) {
        Ok(handle) => *guard = Some(handle),
        Err(e) => {
            eprintln!("turbofig: could not open the Settings window: {e}");
        }
    }
}

/// Turns the app autostart LaunchAgent on or off (`cli::run_autostart_on_app`/
/// `run_autostart_off`), shared by the tray menu's "Start at Login" checkbox
/// and the About window's footer checkbox. Both read their initial/current
/// checked state from `cli::app_autostart_plist_exists`, never their own
/// cached belief, so the 2 checkboxes (and a plain `turbofig autostart`
/// CLI run) can never silently disagree with the real plist on disk.
fn set_start_at_login(enabled: bool, home: &Path) -> Result<(), String> {
    // Never `launchctl`: this runs inside the app, which may itself be the
    // app LaunchAgent, and next to a daemon that may be the headless one.
    // See `supervise::enable_login_item`/`disable_login_item`.
    let agents_dir = crate::launchd::launch_agents_dir_from_env();
    if enabled {
        let applications_dir = crate::app_bundle::applications_dir_from_env();
        let bundle_exe = crate::app_bundle::app_bundle_executable_path(&applications_dir);
        supervise::enable_login_item(
            &agents_dir,
            &bundle_exe,
            home,
            &crate::launchd::carry_over_turbofig_env(),
        )
        .map(|_| ())
        .map_err(|e| e.to_string())
    } else {
        supervise::disable_login_item(&agents_dir).map_err(|e| e.to_string())
    }
}

/// Set once Quit begins, so the health poller never restarts the daemon
/// Quit is stopping.
static QUITTING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Starts the daemon through the same spawn helper the startup path uses,
/// from the same binary: the Homebrew one (bundle copy only as fallback), so
/// a daemon started here also restarts itself onto the next upgrade.
fn start_daemon_now(home: &Path) -> Result<(), String> {
    let bin = crate::upgrade::daemon_start_binary().map_err(|e| e.to_string())?;
    crate::spawn::spawn_detached_daemon(&bin, home).map_err(|e| e.to_string())
}

/// Starts the daemon because the user asked for it (the menu's "Start
/// turbofig" item, or the app's own launch): clears the `stopped-by-user`
/// marker first, so the health poller treats the daemon as wanted again. The
/// daemon deletes the marker itself when it starts, but a start that fails
/// must not leave the poller held back.
fn start_daemon_on_request(home: &Path) -> Result<(), String> {
    crate::secure_fs::clear_stop_marker(home);
    start_daemon_now(home)
}

/// Clears the `stopped-by-user` marker right after the app takes `app.lock`.
/// An app launch is always a user decision: a marker from an earlier
/// `turbofig stop` (or one that outlived a drain) no longer holds the daemon
/// down, whichever launch branch runs next.
fn clear_marker_at_app_launch(home: &Path) {
    crate::secure_fs::clear_stop_marker(home);
}

/// Runs the menu-bar app: acquires the single-instance lock, ensures the
/// daemon is running, builds the tray icon and menu, starts the background
/// health poller, then runs the main-thread event loop forever. Never
/// returns; every exit path goes through `std::process::exit`.
///
/// Only ever reached from `running_inside_app_bundle` (a real `turbofig.app`
/// launch) or the hidden `turbofig app run` dev command, both already
/// gated; this function itself does not re-check either.
pub async fn run_menu_bar_app() {
    // Pin the build id this app launched with before anything else: a refresh
    // that lands while the app starts must not change what "launched with" means.
    let _ = crate::upgrade::running_build_id();
    let home = crate::bridge_dir_from_env();
    let mcp_port = crate::port_from_env();

    let lock_path = home.join("app.lock");
    let app_lock: Rc<RefCell<Option<AppLock>>> = Rc::new(RefCell::new(None));
    match try_acquire(&lock_path) {
        Ok(Some(lock)) => {
            // Held for the rest of the process's life, unless
            // `relaunch_for_upgrade` explicitly drops it first (see
            // `self_update`): dropping it releases the flock.
            *app_lock.borrow_mut() = Some(lock);
            clear_marker_at_app_launch(&home);
        }
        Ok(None) => {
            let socket_path = home.join("app.sock");
            match second_instance::send(&socket_path, second_instance::SignalMessage::OpenAbout) {
                Ok(true) => eprintln!("turbofig: another instance is already running; told it to open the About window"),
                Ok(false) => eprintln!("turbofig: another instance is already running (no listener found); exiting"),
                Err(e) => eprintln!("turbofig: another instance is already running; could not signal it: {e}"),
            }
            std::process::exit(0);
        }
        Err(e) => {
            supervise::show_failure_alert(
                &format!("could not acquire the single-instance lock: {e}"),
                &home,
            );
            std::process::exit(1);
        }
    }

    // Bind the second-instance socket now, right after the lock: the daemon
    // check below can take seconds, and a probe of `app.sock` must read this
    // app as running meanwhile. Connections queue until the accept loop starts.
    let early_socket = second_instance::bind(&home.join("app.sock"));

    // The daemon is trusted only after it proves it holds the pairing token.
    match crate::daemon_client::verify_allowing_legacy_in_home(mcp_port, &home).await {
        Ok((health, listener)) => {
            // Any older daemon is restarted onto the build this app belongs
            // to: one with no proof support (legacy) or a lower version.
            let older = listener == crate::daemon_client::Listener::LegacySameUser
                || version_to_accept(Some(&health))
                    .is_some_and(|v| crate::proxy::daemon_version_is_older(&v));
            if older {
                if let Err(e) = crate::proxy::hand_off_older_daemon(mcp_port, &home).await {
                    supervise::show_failure_alert(&e.to_string(), &home);
                    std::process::exit(1);
                }
            }
        }
        Err(crate::daemon_client::VerifyError::Unreachable) => {
            // Start the daemon from the Homebrew binary, not this bundle's
            // copy: a daemon on the Homebrew path restarts itself onto the
            // next upgrade. The bundle copy is only the fallback.
            let turbofig_binary = match crate::upgrade::daemon_start_binary() {
                Ok(p) => p,
                Err(e) => {
                    supervise::show_failure_alert(
                        &format!("failed to determine the running binary's path: {e}"),
                        &home,
                    );
                    std::process::exit(1);
                }
            };
            // The app was opened on purpose: a marker from an earlier stop
            // no longer holds the daemon down.
            crate::secure_fs::clear_stop_marker(&home);
            if let Err(e) = crate::spawn::spawn_detached_daemon(&turbofig_binary, &home) {
                supervise::show_failure_alert(&format!("could not start the daemon: {e}"), &home);
                std::process::exit(1);
            }
            if let Err(e) = crate::daemon_client::wait_for_verified_daemon(
                mcp_port,
                &home,
                crate::spawn::HEALTH_DEADLINE,
            )
            .await
            {
                supervise::show_failure_alert(&e.to_string(), &home);
                std::process::exit(1);
            }
        }
        Err(e) => {
            supervise::show_failure_alert(&e.to_string(), &home);
            std::process::exit(1);
        }
    }

    // The build this app launched with, pinned now (before any refresh can
    // rewrite the bundle), and the bundle executable whose plist is watched.
    let mut relaunch_watch =
        self_update::RelaunchWatch::new(crate::upgrade::running_build_id().map(str::to_owned));
    let app_exe = std::env::current_exe()
        .ok()
        .map(|p| p.canonicalize().unwrap_or(p));

    let initial_health = verified_health(mcp_port, &home).await;
    // Resolved once: both read the file system and the environment, which
    // `build_menu_state` must not do on every health tick.
    let turbofig_bin = crate::agent_prompt::turbofig_bin_path();
    let custom_bridge_dir = crate::config::bridge_dir_custom();
    let initial_state = build_menu_state(
        initial_health.as_ref(),
        &home.display().to_string(),
        mcp_port,
        &turbofig_bin,
        &custom_bridge_dir,
    );

    let MenuHandles {
        menu,
        status_item,
        about_item,
        settings_item,
        start_item,
        quit_item,
    } = build_menu(&initial_state.status_text);

    let current_state = Arc::new(Mutex::new(initial_state.clone()));
    let about_window_handle: Rc<RefCell<Option<AboutWindowHandle>>> = Rc::new(RefCell::new(None));
    let settings_window_handle: Rc<RefCell<Option<SettingsWindowHandle>>> =
        Rc::new(RefCell::new(None));
    let should_auto_open_about = about_state::should_auto_open_about_window(&home);
    let about_ctx = AboutWindowContext {
        home: home.clone(),
        current_state: current_state.clone(),
    };
    // Tracks the last-seen keyboard modifiers, so the Cmd+W handler below
    // can tell a plain "w" from Cmd+W without its own event-loop state.
    let current_modifiers: Rc<Cell<ModifiersState>> = Rc::new(Cell::new(ModifiersState::empty()));

    let mut event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    event_loop.set_activation_policy(ActivationPolicy::Accessory);
    let proxy = event_loop.create_proxy();
    let reload_proxy = std::sync::Mutex::new(proxy.clone());
    let settings_ctx = SettingsWindowContext {
        home: home.clone(),
        mcp_port,
        reload: std::sync::Arc::new(move || {
            if let Ok(p) = reload_proxy.lock() {
                let _ = p.send_event(UserEvent::ReloadSettings);
            }
        }),
    };

    // The background health poller: its own small tokio runtime on its own
    // thread, so the main thread stays free for the tao event loop (macOS
    // requires the event loop to run on the main thread).
    let poll_home = home.clone();
    let poll_proxy = proxy.clone();
    std::thread::spawn(move || {
        let rt = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(rt) => rt,
            Err(e) => {
                eprintln!("turbofig: menu bar: could not start the health poller: {e}");
                return;
            }
        };
        let mut tracker = supervise::RespawnTracker::default();
        loop {
            let health = rt.block_on(verified_health(mcp_port, &poll_home));
            if health.is_none() {
                // Only "nothing listens" counts as a dead daemon: a foreign
                // or unverified listener must not trigger a spawn.
                let unreachable = matches!(
                    rt.block_on(crate::daemon_client::verify_allowing_legacy_in_home(
                        mcp_port, &poll_home
                    )),
                    Err(crate::daemon_client::VerifyError::Unreachable)
                );
                // Not while Quit stops the daemon, and not while the user's
                // own `turbofig stop` holds it down (`stopped-by-user`).
                let held = supervise::respawn_held(
                    &poll_home,
                    QUITTING.load(std::sync::atomic::Ordering::SeqCst),
                );
                if tracker.observe(unreachable, held) {
                    if let Err(e) = start_daemon_now(&poll_home) {
                        eprintln!("turbofig: could not restart the daemon: {e}");
                    }
                }
            } else {
                tracker.observe(false, false);
            }
            if poll_proxy.send_event(UserEvent::Health(health)).is_err() {
                return; // the event loop is gone; stop polling.
            }
            std::thread::sleep(HEALTH_POLL_INTERVAL);
        }
    });

    // The second-instance signal listener: serves the <home>/app.sock bound
    // early (right after the lock) and, for every connection, forwards its message (open-about or quit) into the
    // event loop. A bind failure here is a warning, not fatal: the app
    // still works, a second launch (or `turbofig uninstall`) just will not
    // be able to signal this one (it logs its own warning and exits).
    match early_socket {
        Ok(listener) => {
            let about_proxy = proxy.clone();
            std::thread::spawn(move || {
                for stream in listener.incoming().flatten() {
                    let event = match second_instance::read(stream) {
                        Some(second_instance::SignalMessage::OpenAbout) => {
                            Some(UserEvent::OpenAboutWindow)
                        }
                        Some(second_instance::SignalMessage::Quit) => {
                            Some(UserEvent::QuitRequested)
                        }
                        None => None,
                    };
                    if let Some(event) = event {
                        if about_proxy.send_event(event).is_err() {
                            return; // the event loop is gone; stop listening.
                        }
                    }
                }
            });
        }
        Err(e) => {
            eprintln!("turbofig: could not bind the second-instance socket: {e}");
        }
    }

    let bridge_dir_display = home.display().to_string();
    let tray_icon = icon::icon_for_state(initial_state.icon_state);
    let mut tray_builder = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_tooltip("turbofig");
    if let Some(icon) = tray_icon {
        tray_builder = tray_builder.with_icon_templated(icon);
    }
    let tray = match tray_builder.build() {
        Ok(t) => t,
        Err(e) => {
            supervise::show_failure_alert(&format!("could not create the tray icon: {e}"), &home);
            std::process::exit(1);
        }
    };

    let about_id = about_item.id().clone();
    let settings_id = settings_item.id().clone();
    let start_id = start_item.id().clone();
    let quit_id = quit_item.id().clone();

    event_loop.run(move |event, target, control_flow| {
        *control_flow = ControlFlow::Wait;

        match event {
            Event::UserEvent(UserEvent::Health(health)) => {
                let new_state = build_menu_state(
                    health.as_ref(),
                    &bridge_dir_display,
                    mcp_port,
                    &turbofig_bin,
                    &custom_bridge_dir,
                );
                status_item.set_text(&new_state.status_text);
                start_item.set_enabled(health.is_none());
                if let Some(icon) = icon::icon_for_state(new_state.icon_state) {
                    let _ = tray.set_icon_templated(Some(icon));
                }
                if let Ok(mut guard) = current_state.lock() {
                    *guard = new_state;
                }
                // A plugin may have changed Connection: show it.
                if let Some(handle) = settings_window_handle.borrow().as_ref() {
                    handle.refresh_if_mode_changed();
                }
                // A refresh (`brew upgrade`, then a new daemon image or the
                // bare `turbofig` command) changed the build id in the
                // bundle: relaunch onto it.
                let on_disk = app_exe.as_deref().and_then(|exe| {
                    crate::upgrade::bundle_plist_string_of_exe(exe, "TurbofigBuildId")
                });
                // Only while the refresh has finished: the plist is written
                // first, then the binary, then the signature.
                let settled = app_exe.as_deref().is_some_and(|exe| {
                    self_update::refresh_settled(
                        &self_update::bundle_stamps(exe),
                        std::time::SystemTime::now(),
                    )
                });
                if relaunch_watch.observe_settled(on_disk.as_deref(), settled) {
                    relaunch_for_upgrade(&app_lock);
                }
            }
            Event::UserEvent(UserEvent::OpenAboutWindow) => {
                open_or_focus_about_window(target, &about_window_handle, &about_ctx);
            }
            Event::UserEvent(UserEvent::QuitRequested) => {
                perform_quit(&home, mcp_port);
            }
            Event::UserEvent(UserEvent::ReloadSettings) => {
                // Only when the window still exists: a window the user
                // closed during the daemon call stays closed.
                if let Some(handle) = settings_window_handle.borrow().as_ref() {
                    handle.refresh();
                }
            }
            Event::NewEvents(StartCause::Init) => {
                if should_auto_open_about {
                    open_or_focus_about_window(target, &about_window_handle, &about_ctx);
                }
            }
            Event::WindowEvent {
                window_id, event, ..
            } => {
                handle_window_event(
                    window_id,
                    &event,
                    &about_window_handle,
                    &settings_window_handle,
                    &current_modifiers,
                );
            }
            _ => {}
        }

        if let Ok(event) = MenuEvent::receiver().try_recv() {
            if event.id == about_id {
                open_or_focus_about_window(target, &about_window_handle, &about_ctx);
            } else if event.id == settings_id {
                open_or_focus_settings_window(target, &settings_window_handle, &settings_ctx);
            } else if event.id == start_id {
                if let Err(e) = start_daemon_on_request(&home) {
                    eprintln!("turbofig: could not start the daemon: {e}");
                }
            } else if event.id == quit_id {
                perform_quit(&home, mcp_port);
            }
        }
    });
}

/// Handles one `WindowEvent` against either the About or the Settings
/// window: `CloseRequested` drops the window and webview and clears the
/// handle, so the next menu click opens a fresh one (fixes the Settings
/// window not being closable); a Cmd+W keypress while a window is focused
/// does the same, since neither window installs a native menu bar with a
/// "Close Window" key equivalent (`ActivationPolicy::Accessory` apps have
/// none by default).
fn handle_window_event(
    window_id: tao::window::WindowId,
    event: &WindowEvent,
    about_window_handle: &Rc<RefCell<Option<AboutWindowHandle>>>,
    settings_window_handle: &Rc<RefCell<Option<SettingsWindowHandle>>>,
    current_modifiers: &Rc<Cell<ModifiersState>>,
) {
    match event {
        WindowEvent::ModifiersChanged(modifiers) => {
            current_modifiers.set(*modifiers);
        }
        WindowEvent::KeyboardInput {
            event:
                KeyEvent {
                    physical_key: KeyCode::KeyW,
                    state: ElementState::Pressed,
                    ..
                },
            ..
        } if current_modifiers.get().contains(ModifiersState::SUPER) => {
            close_window_if_match(window_id, about_window_handle, settings_window_handle);
        }
        WindowEvent::CloseRequested => {
            close_window_if_match(window_id, about_window_handle, settings_window_handle);
        }
        WindowEvent::Focused(true) => {
            // Re-render on focus, so a change made elsewhere (a plugin)
            // shows when the user comes back to the window.
            if let Some(handle) = settings_window_handle.borrow().as_ref() {
                if handle.id() == window_id {
                    handle.refresh();
                }
            }
        }
        _ => {}
    }
}

/// Drops whichever of the About/Settings window handles matches
/// `window_id`, closing that window and its webview.
fn close_window_if_match(
    window_id: tao::window::WindowId,
    about_window_handle: &Rc<RefCell<Option<AboutWindowHandle>>>,
    settings_window_handle: &Rc<RefCell<Option<SettingsWindowHandle>>>,
) {
    let mut about = about_window_handle.borrow_mut();
    if about.as_ref().is_some_and(|h| h.id() == window_id) {
        *about = None;
        return;
    }
    drop(about);
    let mut settings = settings_window_handle.borrow_mut();
    if settings.as_ref().is_some_and(|h| h.id() == window_id) {
        *settings = None;
    }
}

/// Reads the pairing token from `<home>/token`, if present. A thin wrapper
/// so both the startup health check and the background poller read it the
/// same way.
async fn read_token(home: &Path) -> Option<String> {
    crate::read_token_file(home).await
}

/// The full `/health` payload, or `None` when the daemon is not reachable or
/// not verified. The token goes only to a verified daemon, so a foreign
/// listener on the port gets nothing and its version is never accepted.
async fn verified_health(mcp_port: u16, home: &Path) -> Option<serde_json::Value> {
    let token = read_token(home).await?;
    crate::daemon_client::verified_full_health(mcp_port, &token)
        .await
        .ok()
}

/// The daemon version the app may act on (the self-update relaunch). Only a
/// payload from a verified daemon reaches this: `verified_health` returns
/// `None` for anything else, and `None` yields no version.
fn version_to_accept(health: Option<&serde_json::Value>) -> Option<String> {
    health
        .and_then(|h| h.get("version"))
        .and_then(|v| v.as_str())
        .map(str::to_owned)
}

/// Stops the daemon and confirms it is gone, then exits. Shared by "Quit
/// turbofig" (the tray menu, and the About window's `quit` IPC command via
/// `handle_ipc_message`) and `UserEvent::QuitRequested` (a
/// `turbofig uninstall` signal over `<home>/app.sock`), so all 3 paths quit
/// identically. Never returns.
fn perform_quit(home: &Path, mcp_port: u16) -> ! {
    QUITTING.store(true, std::sync::atomic::Ordering::SeqCst);
    if !stop_daemon_off_runtime(home.to_path_buf(), mcp_port) {
        eprintln!("turbofig: the daemon was still answering after Quit's stop request");
    }
    std::process::exit(0);
}

/// Runs `quit_sequence` with the real stopper on a plain thread and waits for
/// it. The event loop callback runs inside the app's tokio runtime (the tray
/// loop is driven from `async_main`), where the stopper's own `block_on`
/// would panic ("Cannot start a runtime from within a runtime") and the
/// daemon would never get the stop. A plain thread has no runtime context.
fn stop_daemon_off_runtime(home: PathBuf, mcp_port: u16) -> bool {
    std::thread::spawn(move || {
        let stopper = RealDaemonStopper::new(home, mcp_port);
        quit_sequence(&stopper)
    })
    .join()
    .unwrap_or(false)
}

/// Relaunches the app after the bundle on disk got another build id
/// (`self_update::RelaunchWatch`). Releases `app_lock` first (so the new
/// instance's own `lock::try_acquire` can succeed), reopens the bundle as a
/// new instance (`open -n`, through the `AppOpener` seam), then exits. A
/// failed reopen is logged; the lock is already released, so the process
/// exits anyway and the user is not left with a locked-out tray icon.
fn relaunch_for_upgrade(app_lock: &Rc<RefCell<Option<AppLock>>>) {
    app_lock.borrow_mut().take();

    let applications_dir = crate::app_bundle::applications_dir_from_env();
    let bundle_path = crate::app_bundle::app_bundle_path(&applications_dir);
    if !opener_for_app().open_new_instance(&bundle_path) {
        eprintln!(
            "turbofig: could not reopen {} after an upgrade",
            bundle_path.display()
        );
    }
    std::process::exit(0);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_app_launch_clears_a_stop_marker_that_outlived_its_stop() {
        let home = tempfile::tempdir().unwrap();
        crate::secure_fs::write_stop_marker(home.path()).unwrap();
        assert!(crate::secure_fs::stop_marker_present(home.path()));
        clear_marker_at_app_launch(home.path());
        assert!(!crate::secure_fs::stop_marker_present(home.path()));
        clear_marker_at_app_launch(home.path()); // no marker: fine
    }

    #[test]
    fn returns_false_at_once_when_no_instance_is_running() {
        let dir = tempfile::tempdir().expect("tempdir");
        let restarted = quit_running_app_and_wait_for_exit(
            dir.path(),
            Duration::from_millis(50),
            Duration::from_millis(5),
            &|_| panic!("must not sleep when nothing is running"),
        );
        assert!(!restarted);
    }

    #[test]
    fn returns_true_and_stops_waiting_as_soon_as_the_other_instance_releases_the_lock() {
        let dir = tempfile::tempdir().expect("tempdir");
        let home = dir.path().to_path_buf();
        let lock_path = home.join("app.lock");

        // Simulate a running instance: hold the lock, listen for the quit
        // signal, and release the lock once it arrives.
        let socket_path = home.join("app.sock");
        let listener = second_instance::bind(&socket_path).expect("bind app.sock");
        let held_lock = lock::try_acquire(&lock_path)
            .expect("acquire")
            .expect("lock must be free at the start of the test");
        let other_instance = std::thread::spawn(move || {
            let (stream, _addr) = listener.accept().expect("accept");
            let message = second_instance::read(stream);
            assert_eq!(message, Some(second_instance::SignalMessage::Quit));
            drop(held_lock); // release the lock, as the real app would on quit
        });

        let restarted = quit_running_app_and_wait_for_exit(
            &home,
            Duration::from_secs(5),
            Duration::from_millis(5),
            &|d| std::thread::sleep(d),
        );

        other_instance
            .join()
            .expect("join the fake instance thread");
        assert!(restarted);
        // The lock must actually be free now, not just reported so.
        assert!(lock::try_acquire(&lock_path).expect("acquire").is_some());
    }

    #[test]
    fn returns_true_after_the_deadline_when_the_lock_is_never_released() {
        let dir = tempfile::tempdir().expect("tempdir");
        let home = dir.path().to_path_buf();
        let lock_path = home.join("app.lock");

        // Nothing is listening on app.sock, and the lock is held forever:
        // the function must still give up at the deadline and report true
        // (an instance was found), rather than hang or report false.
        let held_lock = lock::try_acquire(&lock_path)
            .expect("acquire")
            .expect("lock must be free at the start of the test");

        let slept = std::cell::Cell::new(Duration::ZERO);
        let started = std::time::Instant::now();
        let restarted = quit_running_app_and_wait_for_exit(
            &home,
            Duration::from_millis(30),
            Duration::from_millis(10),
            &|d| slept.set(slept.get() + d),
        );

        assert!(restarted);
        // The deadline is on the real clock, so check real time: it gave up
        // at the deadline, not before. The fake sleeper's sum depends on how
        // many rounds fit in 30 ms, which is fewer on a loaded machine.
        assert!(started.elapsed() >= Duration::from_millis(30));
        assert!(slept.get() > Duration::ZERO, "it polled with the sleeper");
        drop(held_lock);
    }

    #[test]
    fn version_to_accept_reads_the_version_of_a_verified_payload() {
        let health = serde_json::json!({"version": "9.9.9"});
        assert_eq!(version_to_accept(Some(&health)), Some("9.9.9".to_owned()));
    }

    #[test]
    fn version_to_accept_is_none_without_a_verified_payload() {
        assert_eq!(version_to_accept(None), None);
        assert_eq!(version_to_accept(Some(&serde_json::json!({}))), None);
    }

    /// A foreign listener that reports a newer version must yield no health,
    /// so no relaunch, and it must never see the token.
    #[tokio::test]
    async fn an_unverified_listener_yields_no_health_and_no_version() {
        use crate::daemon_client::test_mock::{mock, Mode};
        let (port, seen) = mock(Mode::NoProof).await;
        let home = tempfile::tempdir().expect("tempdir");
        crate::daemon_client::test_mock::write_token(home.path());
        let health = verified_health(port, home.path()).await;
        assert!(health.is_none());
        assert_eq!(version_to_accept(health.as_ref()), None);
        assert!(seen.lock().unwrap().auth.is_empty());
    }

    #[tokio::test]
    async fn a_verified_daemon_yields_its_version() {
        use crate::daemon_client::test_mock::{mock, Mode};
        let (port, _seen) = mock(Mode::Sign).await;
        let home = tempfile::tempdir().expect("tempdir");
        crate::daemon_client::test_mock::write_token(home.path());
        let health = verified_health(port, home.path()).await;
        assert_eq!(version_to_accept(health.as_ref()), Some("9.9.9".to_owned()));
    }

    /// Quit runs from the tray event loop, which sits inside the app's tokio
    /// runtime. The real stopper calls `block_on`, which panics there unless
    /// it runs on its own thread. No daemon listens here: the stop finds no
    /// token and `/health` is unreachable at once, so this returns quickly.
    #[tokio::test]
    async fn quit_stops_the_daemon_without_panicking_inside_the_app_runtime() {
        let home = tempfile::tempdir().unwrap();
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        assert!(stop_daemon_off_runtime(home.path().to_path_buf(), port));
    }
}
