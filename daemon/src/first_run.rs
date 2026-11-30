//! Text and seams for the bare `turbofig` command (no subcommand): the
//! first-run walkthrough (add the plugin, connect an agent) and the short
//! status a later run prints once `<home>/plugin-seen` already exists.
//!
//! The clipboard copy and the Figma launch are both best-effort side
//! effects with no bearing on exit status, so both are behind a seam
//! (`Clipboard`, `AppOpener`): a test fakes them instead of shelling out to
//! the real `pbcopy` or `open -a Figma`.

use std::path::Path;

/// Copies text to the system clipboard. `RealClipboard` shells out to
/// `pbcopy`; a test uses `FakeClipboard` instead.
pub trait Clipboard {
    /// Attempts the copy. Returns whether it succeeded; a caller never fails
    /// outright on a clipboard miss, since the manifest path is also printed.
    fn copy(&self, text: &str) -> bool;
}

/// The real clipboard: pipes `text` into `pbcopy`.
pub struct RealClipboard;

impl Clipboard for RealClipboard {
    fn copy(&self, text: &str) -> bool {
        use std::io::Write;
        let mut child = match std::process::Command::new("/usr/bin/pbcopy")
            .stdin(std::process::Stdio::piped())
            .spawn()
        {
            Ok(c) => c,
            Err(_) => return false,
        };
        let Some(stdin) = child.stdin.as_mut() else {
            return false;
        };
        if stdin.write_all(text.as_bytes()).is_err() {
            return false;
        }
        child.wait().map(|status| status.success()).unwrap_or(false)
    }
}

/// A fake clipboard for tests: records the copied text to a file instead of
/// touching the real clipboard. Always reports success.
pub struct FakeClipboard {
    record_path: std::path::PathBuf,
}

impl FakeClipboard {
    pub fn new(record_path: std::path::PathBuf) -> Self {
        Self { record_path }
    }
}

impl Clipboard for FakeClipboard {
    fn copy(&self, text: &str) -> bool {
        std::fs::write(&self.record_path, text).is_ok()
    }
}

/// A clipboard that touches nothing and always reports failure. Used in a
/// debug build when `TURBOFIG_DEV_REAL_DESKTOP` is not set and no
/// `TURBOFIG_TEST_FAKE_CLIPBOARD` fake is requested: the copy must go
/// nowhere, so the caller must also be told it did not happen, and print the
/// manifest path to copy by hand instead of claiming "it is on your
/// clipboard".
pub struct NullClipboard;

impl Clipboard for NullClipboard {
    fn copy(&self, _text: &str) -> bool {
        false
    }
}

/// Opens Figma Desktop, any other macOS app by name, or a URL in the
/// default browser. `RealAppOpener` shells out to `open`; a test uses
/// `FakeOpener` instead. Shared by the bare `turbofig` command
/// (`open_figma`), the menu bar's "Open Log" item (`open_app_with_path`,
/// e.g. `open -a Console <path>`), and the About window's "Docs" link
/// (`open_url`), so all 3 go through the same seam and the same debug-build
/// guard.
pub trait AppOpener {
    /// Attempts to open Figma Desktop. Returns whether it succeeded.
    fn open_figma(&self) -> bool;
    /// Opens `path` with the named macOS app (`open -a <app> <path>`).
    /// Returns whether it succeeded.
    fn open_app_with_path(&self, app: &str, path: &Path) -> bool;
    /// Opens `url` in the default browser (`open <url>`). Returns whether
    /// it succeeded.
    fn open_url(&self, url: &str) -> bool;
    /// Opens `path` (a `.app` bundle) as a new instance (`open -n <path>`),
    /// even if one is already running. Used only by the app's own
    /// self-relaunch (`self_update`): the running instance is already
    /// mid-exit by the time this runs, so `-n` guarantees a fresh launch
    /// rather than macOS just activating the (about to disappear) old one.
    fn open_new_instance(&self, path: &Path) -> bool;
    /// Opens `path` in the background (`open -g [-n] <path>`): the app starts
    /// without taking focus. `new_instance` adds `-n`.
    fn open_background(&self, path: &Path, new_instance: bool) -> bool;
    /// Reveals `path` in a new Finder window, selected (`open -R <path>`).
    /// Used by the About window's "Show in Finder" button, so a user who
    /// cannot find the hidden `~/.turbofig/figma-plugin/` folder in Figma's
    /// own file picker can drag `manifest.json` in from Finder instead.
    fn reveal_in_finder(&self, path: &Path) -> bool;
}

/// The real opener: `open -a Figma`, macOS-only (the whole daemon is).
pub struct RealAppOpener;

impl AppOpener for RealAppOpener {
    fn open_figma(&self) -> bool {
        std::process::Command::new("/usr/bin/open")
            .args(["-a", "Figma"])
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    }

    fn open_app_with_path(&self, app: &str, path: &Path) -> bool {
        std::process::Command::new("/usr/bin/open")
            .args(["-a", app])
            .arg(path)
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    }

    fn open_url(&self, url: &str) -> bool {
        std::process::Command::new("/usr/bin/open")
            .arg(url)
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    }

    fn open_background(&self, path: &Path, new_instance: bool) -> bool {
        let mut cmd = std::process::Command::new("/usr/bin/open");
        cmd.arg("-g");
        if new_instance {
            cmd.arg("-n");
        }
        cmd.arg(path)
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    }

    fn open_new_instance(&self, path: &Path) -> bool {
        std::process::Command::new("/usr/bin/open")
            .arg("-n")
            .arg(path)
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    }

    fn reveal_in_finder(&self, path: &Path) -> bool {
        std::process::Command::new("/usr/bin/open")
            .arg("-R")
            .arg(path)
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    }
}

/// A fake opener for tests: reports a fixed result, never spawns a process.
pub struct FakeOpener {
    succeeds: bool,
}

impl FakeOpener {
    pub fn new(succeeds: bool) -> Self {
        Self { succeeds }
    }
}

impl AppOpener for FakeOpener {
    fn open_figma(&self) -> bool {
        self.succeeds
    }

    fn open_app_with_path(&self, _app: &str, _path: &Path) -> bool {
        self.succeeds
    }

    fn open_url(&self, _url: &str) -> bool {
        self.succeeds
    }

    fn open_new_instance(&self, _path: &Path) -> bool {
        self.succeeds
    }

    fn open_background(&self, _path: &Path, _new_instance: bool) -> bool {
        self.succeeds
    }

    fn reveal_in_finder(&self, _path: &Path) -> bool {
        self.succeeds
    }
}

/// The first-run walkthrough `turbofig` prints once it has confirmed the
/// daemon is healthy and `<home>/plugin-seen` does not exist yet.
///
/// `figma_opened` is whether `AppOpener::open_figma` already succeeded: when
/// true, the first line of step 1 reads "Figma is opening now."; when false
/// (no Figma Desktop installed, or `open` failed for any other reason), it
/// reads "Open Figma Desktop." instead.
///
/// `clipboard_copied` is whether `Clipboard::copy` already succeeded: when
/// true, step 1's paste line reads "it is on your clipboard"; when false (no
/// `pbcopy`, or it failed for any other reason), it reads "copy this path"
/// instead. The manifest path is printed either way, so pasting it by hand
/// always works even when the clipboard copy failed.
///
/// Every indented line below uses an explicit `\n   ` inside the string
/// literal, not a `\`-continued source line followed by indentation on the
/// next line: a `\` line continuation consumes the newline *and* all leading
/// whitespace on the following source line, so writing the 3-space indent on
/// its own line there silently strips it from the output.
pub fn first_run_text(
    version: &str,
    mcp_port: u16,
    ws_port: u16,
    manifest_path: &Path,
    figma_opened: bool,
    clipboard_copied: bool,
) -> String {
    format!(
        "turbofig {version} is running (HTTP 127.0.0.1:{mcp_port}, plugin 127.0.0.1:{ws_port}).\n\n{steps}",
        steps = setup_steps_text(manifest_path, figma_opened, clipboard_copied),
    )
}

/// Where to get Figma Desktop. Printed when the Figma launch failed.
const FIGMA_INSTALL_LINE: &str = "   Install Figma Desktop: https://www.figma.com/downloads/ (the web app has no Import plugin menu).";

/// The 2 Figma steps and the agent lines, shared by the app path and the
/// text fallback (one source of truth for the step wording). Starts with
/// "1. " and ends with a newline. See `first_run_text` for the meaning of
/// `figma_opened` and `clipboard_copied`. When `figma_opened` is false, a
/// line after the manifest path says where to install Figma Desktop.
pub fn setup_steps_text(
    manifest_path: &Path,
    figma_opened: bool,
    clipboard_copied: bool,
) -> String {
    let figma_line = if figma_opened {
        "Figma is opening now."
    } else {
        "Open Figma Desktop."
    };
    let clipboard_hint = if clipboard_copied {
        "it is on your clipboard"
    } else {
        "copy this path"
    };
    let install_line = if figma_opened {
        String::new()
    } else {
        format!("{FIGMA_INSTALL_LINE}\n")
    };
    format!(
        "1. Add the Figma plugin (once). {figma_line}\n   Plugins > Development > Import plugin from manifest...\n   Press Cmd+Shift+G, paste the path ({clipboard_hint}), then press Return:\n   {manifest}\n{install_line}\n2. Connect your agent: run the turbofig plugin in a Figma file, click the link icon\n   next to the file name (\"Copy connect prompt\"), and paste the prompt into your agent.\n   This is the file bridge. It needs no MCP setup.\n\nAI agents: setup is done. Ask the user to do steps 1 and 2.\nAdd an MCP server only if the user asks for MCP:\nhttps://github.com/LukeHawkins/turbofig/blob/main/docs/mcp-clients.md\n",
        manifest = manifest_path.display(),
    )
}

/// The short 3-line status `turbofig` prints when `<home>/plugin-seen`
/// already exists: a later run, not a first one.
///
/// `connected_file_names` is empty when no plugin is currently connected; the
/// line then names the action that would fix that, rather than printing an
/// empty list.
pub fn status_text(
    version: &str,
    mcp_port: u16,
    ws_port: u16,
    connected_file_names: &[String],
    manifest_path: &Path,
) -> String {
    let connected_files = if connected_file_names.is_empty() {
        "none, open the turbofig plugin in Figma".to_owned()
    } else {
        connected_file_names.join(", ")
    };
    format!(
        "turbofig {version} is running (MCP 127.0.0.1:{mcp_port}, plugin 127.0.0.1:{ws_port}).\n\
Connected files: {connected_files}\n\
Plugin manifest: {manifest}\n",
        manifest = manifest_path.display(),
    )
}

/// What the bare `turbofig` command does with an installed app.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AboutAction {
    /// A running app took the OpenAbout signal: it re-opened About.
    ReopenAbout,
    /// No app was listening: launch the bundle.
    LaunchApp,
}

/// Pure decision: `signal_delivered` is whether a running app accepted the
/// OpenAbout signal on `<home>/app.sock`.
pub fn about_action(signal_delivered: bool) -> AboutAction {
    if signal_delivered {
        AboutAction::ReopenAbout
    } else {
        AboutAction::LaunchApp
    }
}

/// What the bare `turbofig` command does, from its stdin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BareStdinAction {
    /// Stdin is a terminal: a human. Run as usual, About reopens.
    Run,
    /// Data arrived on stdin: an agent meant `turbofig js`. Do nothing, hint, exit nonzero.
    RejectStdinData,
    /// Stdin is not a terminal and empty: run, but never signal About.
    RunWithoutAboutSignal,
}

/// Pure decision: `stdin_is_terminal` and `data_arrived` (only meaningful
/// when stdin is not a terminal).
pub fn bare_stdin_action(stdin_is_terminal: bool, data_arrived: bool) -> BareStdinAction {
    if stdin_is_terminal {
        BareStdinAction::Run
    } else if data_arrived {
        BareStdinAction::RejectStdinData
    } else {
        BareStdinAction::RunWithoutAboutSignal
    }
}

/// What a scripted bare call (empty stdin) does about the app.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuietLaunch {
    /// The app holds its lock: run no `open`, send no signal.
    AlreadyRunning,
    /// First run: launch as usual. The About auto-open and the Figma steps
    /// are onboarding an agent relays.
    LaunchForeground,
    /// Not a first run: launch without taking focus.
    LaunchBackground,
}

/// Pure decision for a scripted bare call. `refresh_quit_app`: this run just
/// asked an outdated app to quit; its lock may still be held, so a probe
/// cannot be trusted and the app counts as not running. `app_listening`: the
/// probe of `<home>/app.sock`. `first_run`: `<home>/plugin-seen` is missing.
pub fn quiet_launch(refresh_quit_app: bool, app_listening: bool, first_run: bool) -> QuietLaunch {
    if !refresh_quit_app && app_listening {
        QuietLaunch::AlreadyRunning
    } else if first_run {
        QuietLaunch::LaunchForeground
    } else {
        QuietLaunch::LaunchBackground
    }
}

/// Whether the first-run clipboard copy and Figma open may happen. A scripted
/// call with the app already running skips both; the steps still print.
pub fn onboarding_side_effects_allowed(quiet: Option<QuietLaunch>) -> bool {
    quiet != Some(QuietLaunch::AlreadyRunning)
}

/// The `prepared` result the text fallback reuses when a scripted call finds the
/// app running: `Some((false, false))` (no copy, no Figma open), whether or not
/// the bundle install worked. `None` for every other case.
pub fn skipped_prepare(quiet: Option<QuietLaunch>) -> Option<(bool, bool)> {
    (!onboarding_side_effects_allowed(quiet)).then_some((false, false))
}

/// The one open step the bare command takes after install.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchStep {
    /// No `open`, no signal.
    NoOpen,
    /// A running app took the OpenAbout signal.
    ReopenAbout,
    /// `open -g [-n]`: start without taking focus.
    OpenBackground { new_instance: bool },
    /// `open -n`.
    OpenNewInstance,
    /// Plain `open`.
    OpenPlain,
}

/// Pure routing of the open step. `quiet` is `Some` for a scripted call.
pub fn launch_step(
    quiet: Option<QuietLaunch>,
    about_delivered: bool,
    new_instance: bool,
) -> LaunchStep {
    match (quiet, about_action(about_delivered)) {
        (Some(QuietLaunch::AlreadyRunning), _) => LaunchStep::NoOpen,
        (Some(QuietLaunch::LaunchBackground), _) => LaunchStep::OpenBackground { new_instance },
        (_, AboutAction::ReopenAbout) => LaunchStep::ReopenAbout,
        (_, AboutAction::LaunchApp) if new_instance => LaunchStep::OpenNewInstance,
        (_, AboutAction::LaunchApp) => LaunchStep::OpenPlain,
    }
}

/// The stderr hint for `BareStdinAction::RejectStdinData`.
pub const BARE_STDIN_HINT: &str =
    "turbofig: bare `turbofig` does not read stdin. Did you mean `turbofig js`?";

/// Replaces the "run turbofig again" hint when About was not signalled.
pub const ABOUT_HINT_QUIET: &str =
    "About opens from the menu bar icon or by running `turbofig` in Terminal.";

/// The text the bare `turbofig` command prints on macOS once
/// `turbofig.app` is installed/refreshed and running: 2 lines that point at
/// the menu bar icon, then (`steps` is `Some`) a blank line and the shared
/// Figma steps from `setup_steps_text`, so an agent has the steps to relay.
///
/// `used_home_fallback` names the real install location: `false` names the
/// Applications folder; `true` (a non-admin account, see
/// `app_bundle::applications_dir_from_env`) names the per-user fallback.
/// `about_reopened` adds a line saying a running app was told to re-open
/// its About window. `about_signal_skipped` (a bare call from a script or an
/// agent) swaps the "run turbofig again" hint for one that makes no claim of
/// re-opening About.
pub fn app_first_run_text(
    used_home_fallback: bool,
    about_reopened: bool,
    about_signal_skipped: bool,
    steps: Option<&str>,
) -> String {
    let location = if used_home_fallback {
        "in Applications in your home folder"
    } else {
        "in your Applications folder"
    };
    let about_hint = if about_signal_skipped {
        ABOUT_HINT_QUIET
    } else {
        "No icon? Run turbofig again to reopen About."
    };
    let mut text = format!(
        "turbofig is {location} and your menu bar (look for the tf icon).\n\
         Click it and choose About turbofig… to get started. {about_hint}\n"
    );
    if about_reopened {
        text.push_str("turbofig was already running: I re-opened the About window.\n");
    }
    if let Some(steps) = steps {
        text.push('\n');
        text.push_str(steps);
    }
    text
}

/// Combines the macOS app-bundle path's 2 fallible steps (installing the
/// bundle, then opening it) into either the app text (`Ok`) or a 1-line
/// failure reason (`Err`) for the caller to print before falling back to
/// the text walkthrough. `opened` is only checked when the install
/// succeeded; the other arguments pass straight to `app_first_run_text`.
pub fn app_first_run_outcome(
    bundle_install_err: Option<String>,
    opened: bool,
    used_home_fallback: bool,
    about_reopened: bool,
    about_signal_skipped: bool,
    steps: Option<&str>,
) -> Result<String, String> {
    if let Some(reason) = bundle_install_err {
        return Err(format!("could not install turbofig.app: {reason}"));
    }
    if !opened {
        return Err("could not open turbofig.app".to_owned());
    }
    Ok(app_first_run_text(
        used_home_fallback,
        about_reopened,
        about_signal_skipped,
        steps,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_run_text_names_the_figma_opening_line_when_the_opener_succeeded() {
        let text = first_run_text(
            "1.2.3",
            18846,
            18847,
            Path::new("/Users/dev/.turbofig/figma-plugin/manifest.json"),
            true,
            true,
        );
        assert!(text.contains("Figma is opening now."));
        assert!(!text.contains("Open Figma Desktop."));
    }

    #[test]
    fn first_run_text_falls_back_to_open_figma_desktop_when_the_opener_failed() {
        let text = first_run_text(
            "1.2.3",
            18846,
            18847,
            Path::new("/Users/dev/.turbofig/figma-plugin/manifest.json"),
            false,
            true,
        );
        assert!(text.contains("Open Figma Desktop."));
        assert!(!text.contains("Figma is opening now."));
    }

    #[test]
    fn first_run_text_carries_the_version_and_both_ports() {
        let text = first_run_text(
            "1.2.3",
            19999,
            19998,
            Path::new("/tmp/manifest.json"),
            true,
            true,
        );
        assert!(text.contains("turbofig 1.2.3 is running"));
        assert!(text.contains("HTTP 127.0.0.1:19999"));
        assert!(text.contains("plugin 127.0.0.1:19998"));
    }

    #[test]
    fn first_run_text_has_exactly_the_2_numbered_steps() {
        let text = first_run_text(
            "1.2.3",
            18846,
            18847,
            Path::new("/tmp/manifest.json"),
            true,
            true,
        );
        assert!(text.contains("1. Add the Figma plugin"));
        assert!(text.contains("2. Connect your agent"));
        assert!(!text.contains("3. "));
        assert!(text.contains("click the link icon"));
        assert!(text.contains("(\"Copy connect prompt\")"));
        assert!(text.contains("This is the file bridge. It needs no MCP setup."));
    }

    #[test]
    fn first_run_text_carries_the_manifest_path() {
        let text = first_run_text(
            "1.2.3",
            18846,
            18847,
            Path::new("/Users/dev/.turbofig/figma-plugin/manifest.json"),
            true,
            true,
        );
        assert!(text.contains("/Users/dev/.turbofig/figma-plugin/manifest.json"));
    }

    #[test]
    fn first_run_text_leaves_mcp_to_an_explicit_user_request() {
        let text = first_run_text(
            "1.2.3",
            18846,
            18847,
            Path::new("/tmp/manifest.json"),
            true,
            true,
        );
        assert!(!text.contains("claude mcp add"));
        assert!(!text.contains("\"args\""));
        assert!(text.contains("Add an MCP server only if the user asks for MCP:"));
        assert!(text.contains("docs/mcp-clients.md"));
    }

    #[test]
    fn first_run_text_says_it_is_on_your_clipboard_when_the_copy_succeeded() {
        let text = first_run_text(
            "1.2.3",
            18846,
            18847,
            Path::new("/tmp/manifest.json"),
            true,
            true,
        );
        assert!(text.contains("it is on your clipboard"));
        assert!(!text.contains("copy this path"));
    }

    #[test]
    fn first_run_text_says_copy_this_path_when_the_copy_failed() {
        let text = first_run_text(
            "1.2.3",
            18846,
            18847,
            Path::new("/tmp/manifest.json"),
            true,
            false,
        );
        assert!(text.contains("copy this path"));
        assert!(!text.contains("it is on your clipboard"));
    }

    /// A `\`-continued source line that is followed by indentation on the
    /// next line silently strips that indentation from the output (the
    /// continuation eats the newline *and* every leading whitespace
    /// character). This asserts the exact indentation of every step line, so
    /// a future edit that reintroduces that pattern fails loudly instead of
    /// shipping flush-left text under a numbered step.
    #[test]
    fn first_run_text_keeps_the_3_space_indent_on_every_step_line() {
        let text = first_run_text(
            "1.2.3",
            18846,
            18847,
            Path::new("/Users/dev/.turbofig/figma-plugin/manifest.json"),
            true,
            true,
        );
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines[3],
            "   Plugins > Development > Import plugin from manifest..."
        );
        assert_eq!(
            lines[4],
            "   Press Cmd+Shift+G, paste the path (it is on your clipboard), then press Return:"
        );
        assert_eq!(
            lines[5],
            "   /Users/dev/.turbofig/figma-plugin/manifest.json"
        );
        assert_eq!(
            lines[7],
            "2. Connect your agent: run the turbofig plugin in a Figma file, click the link icon"
        );
        assert_eq!(
            lines[8],
            "   next to the file name (\"Copy connect prompt\"), and paste the prompt into your agent."
        );
        assert_eq!(
            lines[9],
            "   This is the file bridge. It needs no MCP setup."
        );
    }

    #[test]
    fn status_text_lists_none_when_no_file_is_connected() {
        let text = status_text("1.2.3", 18846, 18847, &[], Path::new("/tmp/manifest.json"));
        assert!(text.contains("Connected files: none, open the turbofig plugin in Figma"));
    }

    #[test]
    fn status_text_lists_connected_file_names() {
        let text = status_text(
            "1.2.3",
            18846,
            18847,
            &["Design A".to_owned(), "Design B".to_owned()],
            Path::new("/tmp/manifest.json"),
        );
        assert!(text.contains("Connected files: Design A, Design B"));
    }

    #[test]
    fn status_text_is_exactly_3_lines_and_names_the_manifest() {
        let text = status_text(
            "1.2.3",
            18846,
            18847,
            &[],
            Path::new("/Users/dev/.turbofig/figma-plugin/manifest.json"),
        );
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines.len(),
            3,
            "status text must be exactly 3 lines: {text:?}"
        );
        assert!(lines[0].starts_with("turbofig 1.2.3 is running"));
        assert!(lines[1].starts_with("Connected files:"));
        assert_eq!(
            lines[2],
            "Plugin manifest: /Users/dev/.turbofig/figma-plugin/manifest.json"
        );
    }

    #[test]
    fn fake_clipboard_records_the_copied_text_and_reports_success() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let record_path = tmp.path().join("clipboard.txt");
        let clipboard = FakeClipboard::new(record_path.clone());
        assert!(clipboard.copy("/tmp/manifest.json"));
        assert_eq!(
            std::fs::read_to_string(&record_path).expect("read record"),
            "/tmp/manifest.json"
        );
    }

    #[test]
    fn null_clipboard_always_reports_failure() {
        assert!(!NullClipboard.copy("/tmp/manifest.json"));
    }

    #[test]
    fn fake_opener_reports_the_fixed_result() {
        assert!(FakeOpener::new(true).open_figma());
        assert!(!FakeOpener::new(false).open_figma());
    }

    #[test]
    fn fake_opener_reports_the_fixed_result_for_open_app_with_path() {
        assert!(FakeOpener::new(true).open_app_with_path("Console", Path::new("/tmp/daemon.log")));
        assert!(!FakeOpener::new(false).open_app_with_path("Console", Path::new("/tmp/daemon.log")));
    }

    #[test]
    fn fake_opener_reports_the_fixed_result_for_open_url() {
        assert!(FakeOpener::new(true).open_url("https://github.com/LukeHawkins/turbofig"));
        assert!(!FakeOpener::new(false).open_url("https://github.com/LukeHawkins/turbofig"));
    }

    #[test]
    fn fake_opener_reports_the_fixed_result_for_open_new_instance() {
        assert!(FakeOpener::new(true).open_new_instance(Path::new("/Applications/turbofig.app")));
        assert!(!FakeOpener::new(false).open_new_instance(Path::new("/Applications/turbofig.app")));
    }

    #[test]
    fn fake_opener_reports_the_fixed_result_for_reveal_in_finder() {
        let manifest = Path::new("/Users/dev/.turbofig/figma-plugin/manifest.json");
        assert!(FakeOpener::new(true).reveal_in_finder(manifest));
        assert!(!FakeOpener::new(false).reveal_in_finder(manifest));
    }

    #[test]
    fn app_first_run_text_without_steps_is_2_lines_naming_the_tray_icon_and_rerun() {
        let text = app_first_run_text(false, false, false, None);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2, "must be exactly 2 lines: {text:?}");
        assert!(lines[0].contains("tf icon"));
        assert!(lines[1].contains("About turbofig"));
        assert!(lines[1].contains("Run turbofig again"));
        assert!(!text.contains("turbofig status"));
    }

    #[test]
    fn app_first_run_text_with_steps_carries_the_shared_steps_and_agent_lines() {
        let manifest = Path::new("/Users/dev/.turbofig/figma-plugin/manifest.json");
        let steps = setup_steps_text(manifest, true, true);
        let text = app_first_run_text(false, false, false, Some(&steps));
        assert!(text.ends_with(&steps));
        assert!(text.contains("1. Add the Figma plugin"));
        assert!(text.contains("2. Connect your agent"));
        assert!(text.contains(&manifest.display().to_string()));
        assert!(text.contains("AI agents: setup is done. Ask the user to do steps 1 and 2."));
        assert!(text.contains("Add an MCP server only if the user asks for MCP:"));
        assert!(!text.contains("claude mcp add"));
    }

    #[test]
    fn app_first_run_text_says_when_about_was_reopened() {
        assert!(app_first_run_text(false, true, false, None).contains("re-opened the About window"));
        assert!(!app_first_run_text(false, false, false, None).contains("re-opened"));
    }

    #[test]
    fn setup_steps_text_prints_the_install_line_only_when_figma_did_not_open() {
        let manifest = Path::new("/tmp/manifest.json");
        let missing = setup_steps_text(manifest, false, true);
        assert!(missing.contains("Open Figma Desktop."));
        assert!(missing.contains(
            "Install Figma Desktop: https://www.figma.com/downloads/ (the web app has no Import plugin menu)."
        ));
        let opened = setup_steps_text(manifest, true, true);
        assert!(!opened.contains("Install Figma Desktop"));
    }

    #[test]
    fn app_text_and_fallback_text_share_the_same_steps() {
        let manifest = Path::new("/tmp/manifest.json");
        let steps = setup_steps_text(manifest, false, false);
        assert!(first_run_text("1.2.3", 1, 2, manifest, false, false).ends_with(&steps));
        assert!(app_first_run_text(false, false, false, Some(&steps)).ends_with(&steps));
    }

    #[test]
    fn about_action_reopens_when_the_signal_was_delivered_and_launches_otherwise() {
        assert_eq!(about_action(true), AboutAction::ReopenAbout);
        assert_eq!(about_action(false), AboutAction::LaunchApp);
    }

    #[test]
    fn app_first_run_text_names_the_global_applications_folder_by_default() {
        let text = app_first_run_text(false, false, false, None);
        assert!(text.contains("in your Applications folder"));
        assert!(!text.contains("home folder"));
    }

    #[test]
    fn app_first_run_text_names_the_home_fallback_when_asked() {
        let text = app_first_run_text(true, false, false, None);
        assert!(text.contains("in Applications in your home folder"));
    }

    #[test]
    fn app_first_run_outcome_succeeds_when_installed_and_opened() {
        let result = app_first_run_outcome(None, true, false, false, false, Some("S\n"));
        assert_eq!(
            result,
            Ok(app_first_run_text(false, false, false, Some("S\n")))
        );
    }

    #[test]
    fn app_first_run_outcome_carries_the_home_fallback_into_the_text() {
        let result = app_first_run_outcome(None, true, true, false, false, None);
        assert_eq!(result, Ok(app_first_run_text(true, false, false, None)));
    }

    #[test]
    fn app_first_run_outcome_fails_with_the_install_reason_when_install_fails() {
        let result = app_first_run_outcome(
            Some("disk full".to_owned()),
            true,
            false,
            false,
            false,
            None,
        );
        assert_eq!(
            result,
            Err("could not install turbofig.app: disk full".to_owned())
        );
    }

    #[test]
    fn app_first_run_outcome_fails_when_open_fails_even_though_install_succeeded() {
        let result = app_first_run_outcome(None, false, false, false, false, None);
        assert_eq!(result, Err("could not open turbofig.app".to_owned()));
    }

    #[test]
    fn app_first_run_outcome_never_checks_open_when_install_already_failed() {
        let result = app_first_run_outcome(
            Some("no space left".to_owned()),
            true,
            false,
            false,
            false,
            None,
        );
        assert_eq!(
            result,
            Err("could not install turbofig.app: no space left".to_owned())
        );
    }

    #[test]
    fn bare_stdin_action_covers_every_input_pair() {
        assert_eq!(bare_stdin_action(true, false), BareStdinAction::Run);
        assert_eq!(bare_stdin_action(true, true), BareStdinAction::Run);
        assert_eq!(
            bare_stdin_action(false, true),
            BareStdinAction::RejectStdinData
        );
        assert_eq!(
            bare_stdin_action(false, false),
            BareStdinAction::RunWithoutAboutSignal
        );
    }

    #[test]
    fn bare_stdin_hint_points_at_js_and_the_quiet_text_claims_no_reopen() {
        assert!(BARE_STDIN_HINT.contains("turbofig js"));
        let text = app_first_run_text(false, false, true, None);
        assert!(text.contains(ABOUT_HINT_QUIET));
        assert!(!text.contains("Run turbofig again"));
        assert!(!text.contains("reopen About"));
    }

    #[test]
    fn quiet_launch_never_opens_a_running_app_and_backgrounds_a_later_launch() {
        assert_eq!(
            quiet_launch(false, true, false),
            QuietLaunch::AlreadyRunning
        );
        assert_eq!(quiet_launch(false, true, true), QuietLaunch::AlreadyRunning);
        assert_eq!(
            quiet_launch(false, false, true),
            QuietLaunch::LaunchForeground
        );
        assert_eq!(
            quiet_launch(false, false, false),
            QuietLaunch::LaunchBackground
        );
    }

    #[test]
    fn quiet_launch_after_a_timed_out_refresh_quit_still_launches() {
        // The old app still listens, but it was asked to quit: launch the new one.
        assert_eq!(
            quiet_launch(true, true, false),
            QuietLaunch::LaunchBackground
        );
        assert_eq!(
            quiet_launch(true, true, true),
            QuietLaunch::LaunchForeground
        );
    }

    #[test]
    fn onboarding_side_effects_are_skipped_only_for_a_scripted_call_on_a_running_app() {
        assert!(!onboarding_side_effects_allowed(Some(
            QuietLaunch::AlreadyRunning
        )));
        assert!(onboarding_side_effects_allowed(Some(
            QuietLaunch::LaunchForeground
        )));
        assert!(onboarding_side_effects_allowed(Some(
            QuietLaunch::LaunchBackground
        )));
        assert!(onboarding_side_effects_allowed(None));
    }

    #[test]
    fn skipped_prepare_blocks_the_text_fallback_only_for_a_running_app() {
        // The result does not depend on whether the install worked.
        assert_eq!(
            skipped_prepare(Some(QuietLaunch::AlreadyRunning)),
            Some((false, false))
        );
        assert_eq!(skipped_prepare(Some(QuietLaunch::LaunchForeground)), None);
        assert_eq!(skipped_prepare(Some(QuietLaunch::LaunchBackground)), None);
        assert_eq!(skipped_prepare(None), None);
    }

    #[test]
    fn launch_step_routes_every_combination() {
        use QuietLaunch::*;
        for delivered in [false, true] {
            for ni in [false, true] {
                assert_eq!(
                    launch_step(Some(AlreadyRunning), delivered, ni),
                    LaunchStep::NoOpen
                );
                assert_eq!(
                    launch_step(Some(LaunchBackground), delivered, ni),
                    LaunchStep::OpenBackground { new_instance: ni }
                );
            }
        }
        // Foreground (first run) and the human path follow the About signal.
        for quiet in [Some(LaunchForeground), None] {
            assert_eq!(launch_step(quiet, true, false), LaunchStep::ReopenAbout);
            assert_eq!(launch_step(quiet, true, true), LaunchStep::ReopenAbout);
            assert_eq!(launch_step(quiet, false, true), LaunchStep::OpenNewInstance);
            assert_eq!(launch_step(quiet, false, false), LaunchStep::OpenPlain);
        }
    }

    #[test]
    fn fake_opener_reports_the_fixed_result_for_open_background() {
        let app = Path::new("/Applications/turbofig.app");
        assert!(FakeOpener::new(true).open_background(app, true));
        assert!(!FakeOpener::new(false).open_background(app, false));
    }
}
