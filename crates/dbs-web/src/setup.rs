//! In-UI setup actions: dependency installation and browser-auth
//! capture, run as background jobs (issue #83) — mirrors the
//! reference's `dbs.web.setup`.
//!
//! **Reuses [`crate::jobs::JobManager`] rather than porting a second
//! job manager.** The reference's `setup.py` defines its own
//! `SetupManager`/`SetupJob` — structurally identical to
//! `dbs.web.jobs.JobManager`/`BackupJob` (same lock/queue/SSE-stream
//! shape, just log lines instead of typed progress events) because
//! Python couldn't easily share one manager across two different
//! per-job payload shapes without more machinery than duplicating it.
//! `JobManager` here already carries an untyped `serde_json::Value` per
//! event, so a setup job's log line is just `json!({"line": line})` —
//! no second manager needed.
//!
//! **Two job kinds:**
//!
//! - [`run_install_job`] is fully real: it derives `pip
//!   install`/`playwright install chromium` steps from a connector's
//!   declared [`dbs_core::Handshake::pip_requirements`]/
//!   [`dbs_core::Handshake::needs_playwright_browser`] (or the fixed
//!   [`playwright_install_commands`] steps directly) and runs them for
//!   real via [`run_commands`], streaming each line to the job.
//! - [`run_capture_job`] is real too: it runs `scripts/capture_login.py`,
//!   which opens a visible browser on the server host at the
//!   connector's login page and saves the session when the person
//!   closes the window (a profile directory for Reddit/Skool, a
//!   `cookies.txt` for YouTube). NotebookLM's login
//!   ([`run_notebooklm_login_job`]) is still a stub.
//!
//! The pure validation/formatting helpers below
//! ([`validate_netscape_cookies`], [`validate_storage_state`],
//! [`to_netscape_cookies`], [`extract_session_zip`]) have no such
//! gap — they're plain data transforms the reference itself calls out
//! as "pure — unit-tested," ported directly.
//!
//! Every function in this module is wired into a real `/api` route
//! (`dbs-web::api`, #175/#177): `install_commands`/`run_install_job`
//! back `/api/connectors/:type/install`, `run_capture_job` backs
//! `/api/connectors/:type/capture` and `/api/sources/:name/capture`,
//! `extract_session_zip`/`validate_netscape_cookies`/
//! `validate_storage_state` back the `/api/*/import` routes, and
//! `research_install_commands`/`run_notebooklm_login_job` back
//! `/api/research/install`/`/api/research/login`.

use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use dbs_core::browser_profile::{self, LoginCookie};
use dbs_core::process::no_console_window;
use dbs_core::RegisteredConnector;
use serde_json::json;

use crate::jobs::Job;
use crate::remote_view::{RemoteView, FRAME_PREFIX};

/// Finds a Python interpreter on `PATH` — this binary has no
/// `sys.executable` of its own. Mirrors `dbs-cli`'s identical helper
/// for `dbs update-ytdlp` (issue #73); duplicated rather than shared
/// since the two crates don't otherwise depend on each other in that
/// direction and it's a few lines.
fn find_python() -> Option<&'static str> {
    ["python3", "python"].into_iter().find(|candidate| {
        no_console_window(&mut Command::new(candidate))
            .arg("--version")
            .output()
            // Not just launchable: the Windows Store `python3` stub starts
            // but exits non-zero.
            .is_ok_and(|o| o.status.success())
    })
}

/// Whether the Playwright Python package is importable (capture needs
/// it). `false` if no Python interpreter is found at all.
pub fn playwright_present() -> bool {
    find_python().is_some_and(playwright_importable)
}

/// The label of the step that installs Playwright's Chromium.
const CHROMIUM_STEP_LABEL: &str = "playwright install chromium";

/// How long the Chromium probe may run, in seconds.
const PROBE_TIMEOUT_SECS: u64 = 20;

#[cfg(unix)]
/// How long the Chromium probe may run before it is killed (a stalled
/// Python must not hold the shared job slot).
const PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(PROBE_TIMEOUT_SECS);

/// What [`probe_chromium`] found.
#[cfg_attr(not(unix), allow(dead_code))] // only the Unix probe reports all three
#[derive(Debug, PartialEq, Eq)]
enum Probe {
    /// Playwright's Chromium is a regular, runnable file.
    Present,
    /// It is not (or Playwright could not say).
    Absent,
    /// The probe did not answer in time and was killed.
    TimedOut,
}

// The probe is Unix-only: its process-group cleanup is verified there (tests
// below) and the hosted image is Linux. Elsewhere Install behaves as before.
/// How long the process-tree cleanup helper may run.
#[cfg(unix)]
const CLEANUP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

#[cfg(unix)]
/// Runs `helper` to completion for at most `limit`, killing it past that.
fn run_bounded(helper: &mut Command, limit: std::time::Duration) {
    let Ok(mut child) = helper
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    else {
        return;
    };
    let deadline = std::time::Instant::now() + limit;
    while matches!(child.try_wait(), Ok(None)) {
        if std::time::Instant::now() >= deadline {
            child.kill().ok();
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    child.wait().ok();
}

#[cfg(unix)]
/// Kills `child` and everything it started (its process group), then reaps it. The child itself is killed first
/// and the helper that reaches its descendants is time-limited, so a stalled
/// helper can never keep the caller from returning.
fn kill_tree(child: &mut std::process::Child, cleanup_limit: std::time::Duration) {
    child.kill().ok();
    run_bounded(
        Command::new("kill").args(["-KILL", "--", &format!("-{}", child.id())]),
        cleanup_limit,
    );
    child.wait().ok();
}

#[cfg(unix)]
/// Whether Playwright's Chromium is already installed for `python`: its
/// executable is a regular, runnable file. A read-only image that ships it
/// has nothing to install, and `playwright install` would only fail
/// creating its lock directory. Bounded by `limit`; on timeout the probe and
/// its descendants are killed.
fn probe_chromium(python: &str, limit: std::time::Duration) -> Probe {
    const PROBE: &str = "import os, sys\nfrom playwright.sync_api import sync_playwright\n\
        with sync_playwright() as p:\n e = p.chromium.executable_path\n \
        sys.exit(0 if os.path.isfile(e) and os.access(e, os.X_OK) else 1)";
    let mut command = Command::new(python);
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    let Ok(mut child) = no_console_window(&mut command)
        .args(["-c", PROBE])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    else {
        return Probe::Absent;
    };
    let deadline = std::time::Instant::now() + limit;
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Probe::Present,
            Ok(Some(_)) => return Probe::Absent,
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            _ => {
                kill_tree(&mut child, CLEANUP_TIMEOUT);
                return Probe::TimedOut;
            }
        }
    }
}

/// Whether `python` can import the Playwright package.
fn playwright_importable(python: &str) -> bool {
    no_console_window(&mut Command::new(python))
        .args(["-c", "import playwright"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Names the Python that runs login capture, for example a virtualenv
/// that already has Playwright. Unset: the first `python3`/`python` on
/// `PATH`.
pub const CAPTURE_PYTHON_ENV: &str = "DBS_CAPTURE_PYTHON";

/// Test-only stand-in for [`CAPTURE_PYTHON_ENV`], so tests never mutate
/// the process environment (`set_var` is unsound under threads).
#[cfg(test)]
pub(crate) static TEST_PYTHON: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// The Python to run login capture with: [`CAPTURE_PYTHON_ENV`] if set,
/// else the one on `PATH`.
fn capture_python() -> Option<String> {
    #[cfg(test)]
    if let Some(p) = TEST_PYTHON.get() {
        return Some(p.clone());
    }
    std::env::var(CAPTURE_PYTHON_ENV)
        .ok()
        .filter(|p| !p.trim().is_empty())
        .or_else(|| find_python().map(str::to_string))
}

/// Fixed steps to make browser capture possible, as `(label, argv)`
/// pairs ready for [`run_commands`]. `None` if no Python interpreter
/// is on `PATH` at all — there's nothing to run `pip`/`playwright`
/// through.
pub fn playwright_install_commands() -> Option<Vec<(String, Vec<String>)>> {
    let python = find_python()?;
    Some(vec![
        (
            "pip install playwright".to_string(),
            vec![
                python.to_string(),
                "-m".to_string(),
                "pip".to_string(),
                "install".to_string(),
                "playwright".to_string(),
            ],
        ),
        (
            "playwright install chromium".to_string(),
            vec![
                python.to_string(),
                "-m".to_string(),
                "playwright".to_string(),
                "install".to_string(),
                "chromium".to_string(),
            ],
        ),
    ])
}

/// `pip install yt-dlp` — the one real, already-installable dependency
/// the research pipeline has (`dbs_research::youtube_search`'s
/// yt-dlp-subprocess search). `None` if no Python interpreter is on
/// `PATH` to run `pip` through.
pub fn research_install_commands() -> Option<Vec<(String, Vec<String>)>> {
    let python = find_python()?;
    Some(vec![(
        "pip install yt-dlp".to_string(),
        vec![
            python.to_string(),
            "-m".to_string(),
            "pip".to_string(),
            "install".to_string(),
            "yt-dlp".to_string(),
        ],
    )])
}

/// A [`crate::jobs::JobManager::start`]-compatible NotebookLM login
/// capture job body. Always fails cleanly — same reason and shape as
/// [`run_capture_job`]: a real browser *login* session needs a
/// dedicated capture script this port hasn't written yet (the generic
/// Playwright-subprocess launcher itself, #99, is done).
pub fn run_notebooklm_login_job(job: &Arc<Job>) -> Result<(), String> {
    job.emit(json!({
        "line": "Opening a browser window on the server host for NotebookLM login."
    }));
    Err(
        "browser login capture needs a dedicated Playwright script this port hasn't written \
         yet — run `notebooklm login` on a desktop build of the reference instead, then copy \
         its storage_state.json into <config dir>/.notebooklm/storage_state.json."
            .to_string(),
    )
}

/// The `(label, argv)` steps to make `rc` runnable, derived entirely
/// from its declared handshake metadata. Empty when it declares
/// nothing to install. `Err` if no Python interpreter is on `PATH` but
/// `rc` declares something that would need one.
pub fn install_commands(rc: &RegisteredConnector) -> Result<Vec<(String, Vec<String>)>, String> {
    let reqs = &rc.handshake.pip_requirements;
    let needs_playwright = rc.handshake.needs_playwright_browser;
    if reqs.is_empty() && !needs_playwright {
        return Ok(Vec::new());
    }
    let python = find_python()
        .ok_or_else(|| "no Python interpreter found on PATH to install with".to_string())?;
    Ok(install_steps(python, reqs, needs_playwright))
}

/// The install steps for `reqs` and an optional Playwright browser. Whether
/// the browser is really missing is decided when the job reaches its step
/// ([`run_install_steps`]), after pip has run.
fn install_steps(
    python: &str,
    reqs: &[String],
    needs_playwright: bool,
) -> Vec<(String, Vec<String>)> {
    let mut steps = Vec::new();
    if !reqs.is_empty() {
        let mut argv = vec![
            python.to_string(),
            "-m".to_string(),
            "pip".to_string(),
            "install".to_string(),
        ];
        argv.extend(reqs.iter().cloned());
        steps.push((format!("pip install {}", reqs.join(" ")), argv));
    }
    // After any pip step: it may be what provides Playwright.
    if needs_playwright {
        steps.push(playwright_install_chromium(python));
    }
    steps
}

/// Runs each `(label, argv)` step in turn, streaming its merged
/// stdout/stderr to `emit` line by line — mirrors the reference's
/// `run_commands`. Stops and returns `Err` on the first non-zero exit
/// (or a command that fails to launch at all); every step before that
/// has already run for real.
pub fn run_commands(
    commands: &[(String, Vec<String>)],
    mut emit: impl FnMut(String),
) -> Result<(), String> {
    run_steps(commands, &mut emit)?;
    emit("Done.".to_string());
    Ok(())
}

/// [`run_commands`] without the closing "Done." line.
fn run_steps(
    commands: &[(String, Vec<String>)],
    emit: &mut impl FnMut(String),
) -> Result<(), String> {
    for (label, argv) in commands {
        emit(format!("$ {label}"));
        let [program, args @ ..] = argv.as_slice() else {
            return Err(format!("`{label}` has an empty argv"));
        };
        let output = no_console_window(&mut Command::new(program))
            .args(args)
            .output()
            .map_err(|e| format!("`{label}` failed to launch: {e}"))?;
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            emit(line.to_string());
        }
        for line in String::from_utf8_lossy(&output.stderr).lines() {
            emit(line.to_string());
        }
        if !output.status.success() {
            let code = output
                .status
                .code()
                .map(|c| c.to_string())
                .unwrap_or_else(|| "signal".to_string());
            // Never put tool output in the error: only detect a missing pip and
            // add the fixed diagnostic. The job log still streams the lines.
            let stderr = String::from_utf8_lossy(&output.stderr);
            let hint = if stderr.contains("No module named pip") {
                MISSING_PIP_HINT
            } else if stderr.contains("Read-only file system") {
                READ_ONLY_ENV_HINT
            } else {
                ""
            };
            return Err(format!("`{label}` failed (exit {code}){hint}"));
        }
        emit(format!("[ok] {label}"));
    }
    Ok(())
}

/// A [`crate::jobs::JobManager::start`]-compatible dependency-install
/// job body: runs `commands` via [`run_install_steps`], emitting each line
/// as `{"line": ...}` on `job`.
pub fn run_install_job(job: &Arc<Job>, commands: &[(String, Vec<String>)]) -> Result<(), String> {
    run_install_steps(
        commands,
        &mut |line| job.emit(json!({ "line": line })),
        &chromium_state,
    )
}

/// Whether Playwright's Chromium is already installed for `python`. Unix
/// only (see [`probe_chromium`]); elsewhere it is reported absent, so
/// Install behaves as it always did.
fn chromium_state(python: &str) -> Probe {
    #[cfg(unix)]
    return probe_chromium(python, PROBE_TIMEOUT);
    #[cfg(not(unix))]
    {
        let _ = python;
        Probe::Absent
    }
}

/// Runs the install `commands` in order. The `playwright install chromium`
/// step is skipped when `state` (asked only once pip has run, so it sees
/// what pip installed) says Chromium is already there: a read-only image
/// that ships it would otherwise fail creating Playwright's lock directory.
/// A probe that hangs ends the job without starting anything else.
fn run_install_steps(
    commands: &[(String, Vec<String>)],
    emit: &mut impl FnMut(String),
    state: &dyn Fn(&str) -> Probe,
) -> Result<(), String> {
    if commands.is_empty() {
        emit("Already installed; nothing to do.".to_string());
    }
    for step in commands {
        let (label, argv) = step;
        if label == CHROMIUM_STEP_LABEL {
            match argv.first().map(|python| state(python)) {
                Some(Probe::Present) => {
                    emit("Chromium is already installed; skipping.".to_string());
                    continue;
                }
                Some(Probe::TimedOut) => {
                    return Err(format!(
                        "Python did not answer within {} s while checking for Chromium; \
                         it looks stuck, so nothing more was installed",
                        PROBE_TIMEOUT_SECS
                    ));
                }
                _ => {}
            }
        }
        run_steps(std::slice::from_ref(step), emit)?;
    }
    emit("Done.".to_string());
    Ok(())
}

/// Appended to a failed install's error when the Python has no `pip`
/// (common on Debian and Ubuntu hosts).
const MISSING_PIP_HINT: &str = concat!(
    "\n\nThis server's Python has no pip. Make a Python that has Playwright and put it first ",
    "on the PATH that dbs runs with (connector backups use `python3` from PATH too): ",
    "python3 -m venv /opt/dbs-venv && /opt/dbs-venv/bin/pip install playwright && ",
    "/opt/dbs-venv/bin/playwright install --with-deps chromium, then start dbs with ",
    "PATH=/opt/dbs-venv/bin:$PATH (or set DBS_CAPTURE_PYTHON for sign-in alone). If venv is ",
    "missing too, install python3-venv first."
);

/// Appended to a failed install's error when pip could not write into the
/// Python's site-packages (e.g. a venv baked into a read-only image).
const READ_ONLY_ENV_HINT: &str = concat!(
    "\n\nThis server's Python environment is read-only, so nothing can be installed into it. ",
    "Make a writable one and put it first on the PATH that dbs runs with: ",
    "python3 -m venv ~/dbs-venv && ~/dbs-venv/bin/pip install \"yt-dlp[default]\" nodejs-wheel ",
    "playwright, then start dbs with PATH=$HOME/dbs-venv/bin:$PATH. Or bake those packages ",
    "into the read-only image."
);

/// The login-capture script: opens a visible browser at the login page
/// and saves the session when the person closes the window. See its
/// docstring for the arguments and exit codes.
const CAPTURE_SCRIPT: &str = include_str!("../scripts/capture_login.py");

/// The capture script's exit code for "no browser could be started".
const NO_BROWSER_EXIT: i32 = 3;

/// How long a capture waits for the person to sign in and close the
/// window before it saves the session as it is.
const CAPTURE_TIMEOUT_SECS: u32 = 15 * 60;

/// A [`crate::jobs::JobManager::start`]-compatible browser-auth
/// capture job body: [`capture_login`], with each line emitted as
/// `{"line": ...}` on `job`. With `view`, the browser runs headless and
/// the person drives it through that [`RemoteView`] from the web UI.
pub(crate) fn run_capture_job(
    job: &Arc<Job>,
    spec: &dbs_core::AuthCapture,
    target_path: &Path,
    view: Option<&RemoteView>,
) -> Result<(), String> {
    capture_login_with(
        spec,
        target_path,
        &|line| job.emit(json!({ "line": line })),
        view,
    )
}

/// Opens a visible browser on this machine at `spec.login_url`; when
/// the person closes it, writes what the connector reads to
/// `target_path`:
///
/// - `browser_session`: the browser profile directory itself.
/// - `browser_cookies`: a Netscape `cookies.txt` (what yt-dlp reads).
/// - `browser_storage_state`: a Playwright `storageState` JSON.
///
/// Installs the Playwright package first if it is missing, and
/// Playwright's Chromium if no browser can be started. Progress goes to
/// `emit`. The caller registers `target_path` under `spec.secret_key`
/// (the server) or tells the person to import it (`dbs capture`).
pub fn capture_login(
    spec: &dbs_core::AuthCapture,
    target_path: &Path,
    emit: &impl Fn(String),
) -> Result<(), String> {
    capture_login_with(spec, target_path, emit, None)
}

/// [`capture_login`], optionally headless and driven through `view`.
pub(crate) fn capture_login_with(
    spec: &dbs_core::AuthCapture,
    target_path: &Path,
    emit: &impl Fn(String),
    view: Option<&RemoteView>,
) -> Result<(), String> {
    let python = capture_python().ok_or(
        "browser login needs Python 3 on the server's PATH (to run Playwright); install it \
         or import a session file instead",
    )?;
    let python = python.as_str();
    if !playwright_importable(python) {
        emit("Playwright isn't installed; installing it first.".to_string());
        run_commands(&[pip_install_playwright(python)], emit)?;
    }

    // A browser profile is written in a staged sibling and swapped in only
    // once the person saved, so cancelling or failing never alters (or
    // half-writes) the capture that backups already use.
    let staged = sibling_path(target_path, ".capturing");
    let script_out = match spec.kind.as_str() {
        "browser_session" => staged.clone(),
        "browser_cookies" | "browser_storage_state" => {
            let dir = std::env::temp_dir().join(format!(
                "dbs-capture-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0)
            ));
            create_private_dir(&dir)
                .map_err(|e| format!("could not create {}: {e}", dir.display()))?;
            dir.join("state.json")
        }
        other => return Err(format!("unsupported capture kind: {other:?}")),
    };
    if spec.kind == "browser_session" {
        // Private before the browser writes cookies into it, and on failure too.
        std::fs::remove_dir_all(&staged).ok();
        create_private_dir(&staged)
            .map_err(|e| format!("could not create {}: {e}", staged.display()))?;
        restrict_strict(&staged, 0o700)?;
    }
    let argv = capture_argv(python, spec, &script_out, view.is_some());

    emit(format!("Opening {} on the server host.", spec.login_url));
    let ran = match run_streaming_view(&argv, emit, view) {
        Err(StepFailure::Exit(Some(NO_BROWSER_EXIT), _)) => {
            emit("No browser could be started; installing Playwright's Chromium.".to_string());
            run_commands(&[playwright_install_chromium(python)], emit)
                .and_then(|()| run_streaming_view(&argv, emit, view).map_err(StepFailure::describe))
        }
        other => other.map_err(StepFailure::describe),
    };

    if spec.kind == "browser_session" {
        let result = ran.and_then(|()| swap_in_profile(&staged, target_path));
        std::fs::remove_dir_all(&staged).ok();
        return result;
    }
    ran?;
    let result = save_captured_state(&spec.kind, &script_out, target_path);
    if let Some(dir) = script_out.parent() {
        std::fs::remove_dir_all(dir).ok();
    }
    result?;
    emit(format!("Saved to {}.", target_path.display()));
    Ok(())
}

/// `path` with `suffix` appended to its final component.
fn sibling_path(path: &Path, suffix: &str) -> std::path::PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

/// Replaces the profile at `target` with the staged one. The previous
/// profile is kept until the swap succeeds and put back if it fails.
fn swap_in_profile(staged: &Path, target: &Path) -> Result<(), String> {
    let previous = sibling_path(target, ".capture-old");
    std::fs::remove_dir_all(&previous).ok();
    let had_previous = std::fs::symlink_metadata(target).is_ok();
    if had_previous {
        std::fs::rename(target, &previous)
            .map_err(|e| format!("could not set aside the previous capture: {e}"))?;
    }
    if let Err(e) = std::fs::rename(staged, target) {
        if had_previous {
            std::fs::rename(&previous, target).ok();
        }
        return Err(format!("could not install the new capture: {e}"));
    }
    std::fs::remove_dir_all(&previous).ok();
    Ok(())
}

/// The argv that runs [`CAPTURE_SCRIPT`] for `spec`, writing to `out`.
fn capture_argv(
    python: &str,
    spec: &dbs_core::AuthCapture,
    out: &Path,
    remote: bool,
) -> Vec<String> {
    let mut argv = vec![
        python.to_string(),
        "-u".to_string(),
        "-c".to_string(),
        CAPTURE_SCRIPT.to_string(),
        spec.kind.clone(),
        spec.login_url.clone(),
        out.to_string_lossy().into_owned(),
        CAPTURE_TIMEOUT_SECS.to_string(),
    ];
    if remote {
        argv.push("remote".to_string());
    }
    if !spec.login_cookie.is_empty() {
        argv.push(format!("login_cookie={}", spec.login_cookie));
    }
    argv
}

/// Turns the script's storage-state JSON at `script_out` into the file
/// a `kind` capture's connector reads, written to `target_path`.
fn save_captured_state(kind: &str, script_out: &Path, target_path: &Path) -> Result<(), String> {
    let text = std::fs::read_to_string(script_out)
        .map_err(|e| format!("the capture wrote no session ({e})"))?;
    let state = validate_storage_state(&text)?;
    let cookies = state
        .get("cookies")
        .and_then(|c| c.as_array())
        .cloned()
        .unwrap_or_default();
    if cookies.is_empty() {
        return Err("the browser closed without any cookies; sign in, then close it".to_string());
    }
    let contents = match kind {
        "browser_cookies" => to_netscape_cookies(&cookies),
        _ => text,
    };
    if let Some(parent) = target_path.parent() {
        ensure_private_dir(parent)?;
    }
    write_private(target_path, contents.as_bytes())
        .map_err(|e| format!("could not write {}: {e}", target_path.display()))
}

/// Validates `dir` as a safe place for captured credentials, or creates it
/// private (0700 on unix) if it does not exist yet. Fails closed, changing
/// nothing, if it is a symlink, not a directory, or (unix) writable by group
/// or others, since someone else could then swap its entries. An existing
/// directory's permissions and contents are left as they are.
///
/// The mode check is Unix-only; on other platforms only the symlink and
/// is-a-directory checks apply and no permission guarantee is made.
pub(crate) fn ensure_private_dir(dir: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(format!(
                    "{} is a symlink; refusing to use it",
                    dir.display()
                ));
            }
            if !meta.is_dir() {
                return Err(format!("{} is not a directory", dir.display()));
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if meta.permissions().mode() & 0o022 != 0 {
                    return Err(format!(
                        "{} is writable by other users; refusing to store credentials there",
                        dir.display()
                    ));
                }
            }
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            create_private_dir(dir).map_err(|e| format!("could not create {}: {e}", dir.display()))
        }
        Err(e) => Err(format!("could not inspect {}: {e}", dir.display())),
    }
}

/// `chmod mode` on unix, failing if it cannot be set (a no-op elsewhere).
pub(crate) fn restrict_strict(path: &Path, mode: u32) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
            .map_err(|e| format!("could not secure {}: {e}", path.display()))
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
        Ok(())
    }
}

/// Creates `dir` (and parents) with mode 0700 on unix, so captured
/// credentials are not listable by other local users.
pub(crate) fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
    }
    #[cfg(not(unix))]
    std::fs::create_dir_all(dir)
}

/// Writes `contents` to `path` as mode 0600 on unix: into a fresh
/// owner-only sibling file that is then renamed over `path`, so an
/// existing, more permissive file is replaced rather than rewritten
/// in place. Errors propagate; nothing is left behind on failure.
pub(crate) fn write_private(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let (tmp, mut file) = loop {
        let tmp = path.with_extension(format!(
            "tmp-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(&tmp) {
            Ok(file) => break (tmp, file),
            // Someone else's file: leave it alone and pick another name.
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    };
    // Only this call's own file is cleaned up, and only once it exists.
    let result = file
        .write_all(contents)
        .and_then(|()| file.sync_all())
        .and_then(|()| std::fs::rename(&tmp, path));
    if result.is_err() {
        std::fs::remove_file(&tmp).ok();
    }
    result
}

/// `pip install playwright` through `python`.
fn pip_install_playwright(python: &str) -> (String, Vec<String>) {
    (
        "pip install playwright".to_string(),
        [python, "-m", "pip", "install", "playwright"]
            .map(str::to_string)
            .to_vec(),
    )
}

/// `playwright install chromium` through `python`.
fn playwright_install_chromium(python: &str) -> (String, Vec<String>) {
    (
        CHROMIUM_STEP_LABEL.to_string(),
        [python, "-m", "playwright", "install", "chromium"]
            .map(str::to_string)
            .to_vec(),
    )
}

/// Why a [`run_streaming`] step failed.
#[derive(Debug)]
enum StepFailure {
    /// It could not be started.
    Launch(String),
    /// It exited unsuccessfully: the code (`None` if killed by a signal)
    /// and the last non-blank line of its stderr.
    Exit(Option<i32>, String),
}

impl StepFailure {
    fn describe(self) -> String {
        match self {
            Self::Launch(e) => format!("could not start Python: {e}"),
            Self::Exit(_, reason) if !reason.is_empty() => {
                format!("login capture failed: {reason}")
            }
            Self::Exit(code, _) => format!(
                "login capture failed (exit {})",
                code.map_or("signal".to_string(), |c| c.to_string())
            ),
        }
    }
}

/// Runs `argv`, passing each stdout line to `emit` as it is printed
/// (a login can take minutes, so the job shows progress live). Stderr
/// is collected for the failure reason.
/// Runs `argv`, streaming its stdout lines to `emit`. With a [`RemoteView`], the child's stdin becomes the
/// view's input channel and its frame lines go to the view instead of
/// `emit`. The view is detached when the child exits.
fn run_streaming_view(
    argv: &[String],
    emit: &impl Fn(String),
    view: Option<&RemoteView>,
) -> Result<(), StepFailure> {
    use std::io::{BufRead, Read};
    use std::process::Stdio;

    let [program, args @ ..] = argv else {
        return Err(StepFailure::Launch("empty argv".to_string()));
    };
    let mut child = no_console_window(&mut Command::new(program))
        .args(args)
        .stdin(if view.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| StepFailure::Launch(e.to_string()))?;
    if let (Some(view), Some(stdin)) = (view, child.stdin.take()) {
        view.attach(stdin);
    }
    let mut stderr = child.stderr.take();
    let stderr_reader = std::thread::spawn(move || {
        let mut text = String::new();
        if let Some(stderr) = stderr.as_mut() {
            stderr.read_to_string(&mut text).ok();
        }
        text
    });
    if let Some(stdout) = child.stdout.take() {
        let mut redactor = dbs_core::redact::StreamRedactor::default();
        for line in std::io::BufReader::new(stdout)
            .lines()
            .map_while(Result::ok)
        {
            if let (Some(view), Some(frame)) = (view, line.strip_prefix(FRAME_PREFIX)) {
                view.set_frame(frame);
                continue;
            }
            if let Some(text) = redactor.push(&format!("{line}\n")) {
                emit(text.trim_end_matches('\n').to_string());
            }
        }
        if let Some(text) = redactor.finish() {
            emit(text.trim_end_matches('\n').to_string());
        }
    }
    if let Some(view) = view {
        view.detach();
    }
    let status = child
        .wait()
        .map_err(|e| StepFailure::Launch(e.to_string()))?;
    let stderr_text = stderr_reader.join().unwrap_or_default();
    if status.success() {
        return Ok(());
    }
    let stderr_text = dbs_core::redact::redact(&stderr_text);
    Err(StepFailure::Exit(
        status.code(),
        failure_reason(&stderr_text),
    ))
}

/// The last stderr line that is not browser log noise (Chromium lines such
/// as `[pid=1][err] ... USB: ...` or `:ERROR:` carry no cause), with a fix
/// hint when the cause is a known one. Empty if nothing useful remains.
fn failure_reason(stderr: &str) -> String {
    let reason = stderr
        .lines()
        .rev()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with("[pid=") && !l.contains(":ERROR:"))
        .unwrap_or("");
    let hint = if reason.contains("Executable doesn't exist")
        || reason.contains("playwright install")
    {
        Some("run: python -m playwright install chromium")
    } else if reason.contains("No module named") {
        Some("run: python -m pip install playwright")
    } else if reason.contains("has been closed") {
        Some("the browser closed or crashed; run it again and keep the window open until signed in")
    } else {
        None
    };
    match (reason.is_empty(), hint) {
        (true, _) => String::new(),
        (false, Some(h)) => format!("{reason} ({h})"),
        (false, None) => reason.to_string(),
    }
}

/// What a session-style secret key points at, by naming convention:
/// `*_SESSION_DIR` is a Playwright profile directory (a zip upload),
/// `*_COOKIES_FILE` a Netscape `cookies.txt`. Anything else is a plain
/// token and `None`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionKind {
    Dir,
    Cookies,
}

impl SessionKind {
    pub fn of_key(key: &str) -> Option<Self> {
        if key.ends_with("_SESSION_DIR") {
            Some(Self::Dir)
        } else if key.ends_with("_COOKIES_FILE") {
            Some(Self::Cookies)
        } else {
            None
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Dir => "session",
            Self::Cookies => "cookies",
        }
    }
}

/// Health of a stored session, derived without exposing its contents.
#[derive(Debug, PartialEq, Eq)]
pub struct SessionStatus {
    /// `ok`, `unset`, `missing` (set but nothing at the path), `invalid`
    /// or `expired`.
    pub state: &'static str,
    pub detail: String,
}

impl SessionStatus {
    fn new(state: &'static str, detail: impl Into<String>) -> Self {
        Self {
            state,
            detail: detail.into(),
        }
    }
}

const MAX_STATUS_COOKIES_BYTES: u64 = 8 * 1024 * 1024;

/// Inspects the session at `value` (the secret's value, a path) for `kind`.
/// Never follows a symlink and never returns cookie content.
///
/// `login_cookie` names the cookie that proves a profile is signed in
/// (empty = unchecked); a profile without a live copy is not `ok`.
pub fn session_status(
    kind: SessionKind,
    value: Option<&str>,
    login_cookie: &str,
    now: u64,
) -> SessionStatus {
    let Some(value) = value else {
        return SessionStatus::new("unset", "nothing captured yet");
    };
    let path = Path::new(value);
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return SessionStatus::new("missing", "the saved path no longer exists");
    };
    match kind {
        SessionKind::Dir if meta.is_dir() => dir_status(path, login_cookie, now),
        SessionKind::Cookies if meta.is_file() => {
            cookies_status(path, meta.len(), login_cookie, now)
        }
        _ => SessionStatus::new("invalid", "the saved path is not the expected kind"),
    }
}

fn dir_status(dir: &Path, login_cookie: &str, now: u64) -> SessionStatus {
    match std::fs::read_dir(dir).map(|mut d| d.next().is_some()) {
        Ok(true) => {}
        Ok(false) => return SessionStatus::new("invalid", "session directory is empty"),
        Err(_) => return SessionStatus::new("invalid", "session directory is unreadable"),
    }
    if login_cookie.is_empty() {
        return SessionStatus::new("ok", "session profile present");
    }
    match browser_profile::login_cookie(dir, login_cookie, now) {
        LoginCookie::Live => SessionStatus::new("ok", "signed in: login cookie present"),
        LoginCookie::Expired => SessionStatus::new("expired", "the login cookie has expired"),
        LoginCookie::Missing => SessionStatus::new(
            "invalid",
            "not signed in: the profile has no login cookie; sign in again",
        ),
        LoginCookie::Unreadable => {
            SessionStatus::new("invalid", "the profile's cookies are unreadable")
        }
    }
}

fn cookies_status(path: &Path, len: u64, login_cookie: &str, now: u64) -> SessionStatus {
    if len > MAX_STATUS_COOKIES_BYTES {
        return SessionStatus::new("invalid", "cookies file is unreasonably large");
    }
    let Ok(text) = std::fs::read_to_string(path) else {
        return SessionStatus::new("invalid", "cookies file is unreadable");
    };
    if validate_netscape_cookies(&text).is_err() {
        return SessionStatus::new("invalid", "not a Netscape cookies.txt");
    }
    // Field 5 is the expiry (0 = session cookie, which never ages out here).
    let rows: Vec<Vec<&str>> = text
        .lines()
        .map(|l| l.strip_prefix("#HttpOnly_").unwrap_or(l))
        .filter(|l| !l.starts_with('#'))
        .map(|l| l.split('\t').collect())
        .collect();
    let expiry = |r: &Vec<&str>| r.get(4)?.parse::<u64>().ok();
    let expiries: Vec<u64> = rows.iter().filter_map(expiry).collect();
    let live = expiries.iter().filter(|&&e| e == 0 || e > now).count();
    if !login_cookie.is_empty()
        && !rows.iter().any(|r| {
            r.get(5) == Some(&login_cookie) && expiry(r).is_some_and(|e| e == 0 || e > now)
        })
    {
        return SessionStatus::new(
            "invalid",
            "not signed in: the file has no live login cookie; sign in again",
        );
    }
    match (expiries.len(), live) {
        (0, _) => SessionStatus::new("invalid", "no cookies found"),
        (n, 0) => SessionStatus::new("expired", format!("all {n} cookies have expired")),
        (n, l) => SessionStatus::new("ok", format!("{l} of {n} cookies still valid")),
    }
}

/// Raises unless `text` looks like a Netscape `cookies.txt`: the
/// conventional `# Netscape HTTP Cookie File` header, or at least one
/// well-formed tab-delimited 7-field cookie row (blank/`#` lines
/// skipped). Rejects an obviously-wrong upload before it's written
/// into place.
pub fn validate_netscape_cookies(text: &str) -> Result<(), String> {
    let has_valid_row = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .any(|l| l.split('\t').count() == 7);
    if has_valid_row || text.contains("Netscape HTTP Cookie File") {
        return Ok(());
    }
    Err("doesn't look like a Netscape cookies.txt (expected tab-delimited rows)".to_string())
}

/// Parses `text` as a Playwright `storageState` JSON (an object with
/// `cookies` and `origins` keys), or an error describing why not.
pub fn validate_storage_state(text: &str) -> Result<serde_json::Value, String> {
    let value: serde_json::Value =
        serde_json::from_str(text).map_err(|e| format!("not valid JSON: {e}"))?;
    let obj = value.as_object();
    let looks_right = obj.is_some_and(|o| o.contains_key("cookies") && o.contains_key("origins"));
    if !looks_right {
        return Err(
            "doesn't look like a Playwright storageState (expected 'cookies' and 'origins' \
             keys)"
                .to_string(),
        );
    }
    Ok(value)
}

/// Formats Playwright cookies (as `serde_json::Value` objects, the
/// shape a `storageState`'s `cookies` array holds) as a Netscape
/// `cookies.txt` — the format yt-dlp reads.
pub fn to_netscape_cookies(cookies: &[serde_json::Value]) -> String {
    let mut out = String::from("# Netscape HTTP Cookie File\n# Generated by rusty_dbs\n\n");
    for c in cookies {
        let domain = c.get("domain").and_then(|v| v.as_str()).unwrap_or("");
        let name = c.get("name").and_then(|v| v.as_str()).unwrap_or("");
        if domain.is_empty() || name.is_empty() {
            continue;
        }
        let include_sub = if domain.starts_with('.') {
            "TRUE"
        } else {
            "FALSE"
        };
        let path = c.get("path").and_then(|v| v.as_str()).unwrap_or("/");
        let secure = if c.get("secure").and_then(|v| v.as_bool()).unwrap_or(false) {
            "TRUE"
        } else {
            "FALSE"
        };
        let expires = c.get("expires").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let expiry = if expires > 0.0 {
            (expires as i64).to_string()
        } else {
            "0".to_string()
        };
        let value = c.get("value").and_then(|v| v.as_str()).unwrap_or("");
        let http_only = c.get("httpOnly").and_then(|v| v.as_bool()).unwrap_or(false);
        let domain_field = if http_only {
            format!("#HttpOnly_{domain}")
        } else {
            domain.to_string()
        };
        out.push_str(
            &[
                domain_field.as_str(),
                include_sub,
                path,
                secure,
                &expiry,
                name,
                value,
            ]
            .join("\t"),
        );
        out.push('\n');
    }
    out
}

/// Zips the directory `dir` (a captured browser profile) into `out`, the
/// format [`extract_session_zip`] and the server's Import take. Entry
/// names are relative to `dir`, with `/` separators.
pub fn zip_dir(dir: &Path, out: &Path) -> Result<(), String> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600); // the zip holds a logged-in browser profile
    }
    let file = opts
        .open(out)
        .map_err(|e| format!("could not create {}: {e}", out.display()))?;
    restrict_strict(out, 0o600)?; // before any profile data is written
    let mut zip = zip::ZipWriter::new(file);
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    let mut pending = vec![dir.to_path_buf()];
    while let Some(current) = pending.pop() {
        let entries = std::fs::read_dir(&current)
            .map_err(|e| format!("could not read {}: {e}", current.display()))?;
        for entry in entries {
            let path = entry
                .map_err(|e| format!("could not read {}: {e}", current.display()))?
                .path();
            let name = path
                .strip_prefix(dir)
                .map_err(|e| e.to_string())?
                .components()
                .map(|c| c.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/");
            if path.is_dir() {
                zip.add_directory(name, options)
                    .map_err(|e| format!("could not add {}: {e}", path.display()))?;
                pending.push(path);
                continue;
            }
            let data = std::fs::read(&path)
                .map_err(|e| format!("could not read {}: {e}", path.display()))?;
            zip.start_file(name, options)
                .map_err(|e| format!("could not add {}: {e}", path.display()))?;
            std::io::Write::write_all(&mut zip, &data)
                .map_err(|e| format!("could not write {}: {e}", out.display()))?;
        }
    }
    zip.finish()
        .map_err(|e| format!("could not finish {}: {e}", out.display()))?;
    Ok(())
}

/// Total bytes an imported zip may expand to (guards against zip bombs).
const MAX_UNPACKED_BYTES: u64 = 1024 * 1024 * 1024;

/// Most entries (files and directories) an imported zip may hold.
const MAX_ENTRIES: usize = 50_000;

/// Extracts a zipped Playwright profile held in memory; see
/// [`extract_session_zip_from`].
pub fn extract_session_zip(data: &[u8], target_dir: &Path) -> Result<(), String> {
    extract_session_zip_from(std::io::Cursor::new(data), target_dir)
}

/// Extracts a zipped Playwright profile directory into `target_dir`.
///
/// One canonical plan ([`plan_import`]) drives both validation and
/// extraction: every entry becomes a normalized relative path (wrapper
/// folder stripped, `\` read as `/`), anything that could leave the
/// destination is rejected, and the destination is checked against exactly
/// the paths that will be written before the first write. Callers that must
/// not disturb an existing profile extract into a fresh staging directory
/// (see `install_capture`).
pub fn extract_session_zip_from<R: std::io::Read + std::io::Seek>(
    reader: R,
    target_dir: &Path,
) -> Result<(), String> {
    let mut archive =
        zip::ZipArchive::new(reader).map_err(|e| format!("not a valid zip file: {e}"))?;
    let plan = plan_import(&mut archive)?;

    // Validate everything before the first mutation. The only side effect
    // allowed here is creating a missing destination, which is removed again
    // (it is still empty) if validation fails.
    let created = std::fs::symlink_metadata(target_dir).is_err();
    let validated = validate_destination(&plan, target_dir);
    if validated.is_err() && created {
        std::fs::remove_dir(target_dir).ok();
    }
    validated?;

    restrict_strict(target_dir, 0o700)?;
    let io = |e: std::io::Error| format!("failed to extract zip: {e}");
    let mut budget = MAX_UNPACKED_BYTES;
    for item in &plan {
        let dest = target_dir.join(&item.rel);
        if item.dir {
            std::fs::create_dir_all(&dest).map_err(io)?;
            continue;
        }
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).map_err(io)?;
        }
        let mut entry = archive
            .by_index(item.index)
            .map_err(|e| format!("could not read zip entry {}: {e}", item.index))?;
        let mut out = std::fs::File::create(&dest).map_err(io)?;
        let copied = std::io::copy(&mut std::io::Read::take(&mut entry, budget + 1), &mut out)
            .map_err(io)?;
        budget = budget
            .checked_sub(copied)
            .ok_or("zip expands beyond the allowed size")?;
    }
    // Whatever modes the archive carried, the profile is owner-only.
    tighten_tree(target_dir)
}

/// One archive entry to write: its index, normalized path (relative, only
/// plain components) and whether it is a directory.
struct Planned {
    index: usize,
    rel: std::path::PathBuf,
    dir: bool,
}

/// Normalized components of an entry name (`\` read as `/`), rejecting
/// absolute paths, drive prefixes and `..`.
fn name_components(name: &str) -> Result<Vec<String>, String> {
    let normalized = name.replace('\\', "/");
    let bad = || format!("zip entry escapes target directory: {name:?}");
    if normalized.starts_with('/') {
        return Err(bad());
    }
    let mut parts = Vec::new();
    for part in normalized.split('/') {
        match part {
            "" | "." => {}
            ".." => return Err(bad()),
            p if p.contains(':') || p.contains('\0') => return Err(bad()),
            p => parts.push(p.to_string()),
        }
    }
    Ok(parts)
}

/// Builds the single list of paths an import will write. A zip made by
/// compressing the profile *folder* rather than its contents has every entry
/// under one top-level folder (other than a profile's own `Default`); that
/// folder is stripped. Symlink entries are dropped, and the declared
/// uncompressed sizes are bounded.
fn plan_import<R: std::io::Read + std::io::Seek>(
    archive: &mut zip::ZipArchive<R>,
) -> Result<Vec<Planned>, String> {
    if archive.len() > MAX_ENTRIES {
        return Err(format!("zip holds more than {MAX_ENTRIES} entries"));
    }
    let mut entries = Vec::new();
    let mut total: u64 = 0;
    for index in 0..archive.len() {
        let entry = archive
            .by_index(index)
            .map_err(|e| format!("could not read zip entry {index}: {e}"))?;
        let name = entry
            .name()
            .map_err(|e| format!("invalid zip entry name at {index}: {e}"))?
            .into_owned();
        if entry.unix_mode().is_some_and(|m| m & 0o170000 == 0o120000) {
            continue;
        }
        total = total.saturating_add(entry.size());
        if total > MAX_UNPACKED_BYTES {
            return Err("zip expands beyond the allowed size".to_string());
        }
        entries.push((index, name_components(&name)?, entry.is_dir()));
    }
    let wrapper = entries
        .iter()
        .map(|(_, c, dir)| match c.as_slice() {
            [] => None,
            [only] if *dir => Some(only.as_str()),
            [first, _, ..] => Some(first.as_str()),
            _ => Some(""),
        })
        .try_fold(None, |acc: Option<&str>, f| match (acc, f?) {
            (_, "") => None,
            (None, f) => Some(Some(f)),
            (Some(a), f) if a == f => Some(Some(a)),
            _ => None,
        })
        .flatten()
        .filter(|w| *w != "Default")
        .map(str::to_string);
    let skip = usize::from(wrapper.is_some());
    Ok(entries
        .into_iter()
        .filter(|(_, c, _)| c.len() > skip)
        .map(|(index, c, dir)| Planned {
            index,
            rel: c[skip..].iter().collect(),
            dir,
        })
        .collect())
}

/// Read-only checks run before an import touches anything: the destination
/// is a private-safe directory, holds no multiply linked files, and none of
/// the planned destination paths passes through a symlink, a file used as a
/// directory, or a directory used as a file.
fn validate_destination(plan: &[Planned], target_dir: &Path) -> Result<(), String> {
    ensure_private_dir(target_dir)?;
    reject_shared_files(target_dir)?;
    for item in plan {
        let mut at = target_dir.to_path_buf();
        let last = item.rel.components().count().saturating_sub(1);
        for (i, part) in item.rel.components().enumerate() {
            at.push(part);
            let Ok(meta) = std::fs::symlink_metadata(&at) else {
                break; // nothing on disk below here
            };
            let name = item.rel.display();
            if meta.file_type().is_symlink() {
                return Err(format!("zip entry passes through a symlink: {name}"));
            }
            let must_be_dir = i < last || item.dir;
            if must_be_dir != meta.is_dir() {
                return Err(format!("zip entry conflicts with an existing file: {name}"));
            }
        }
    }
    Ok(())
}

/// Sets every directory under `dir` to 0700 and every file to 0600 (unix).
/// Symlinks already on disk are neither followed nor changed, so the walk
/// can never touch anything outside `dir`. Files with several hard links are
/// refused up front (before any change): chmod would alter the shared inode,
/// which may also be reachable from outside `dir`.
fn tighten_tree(dir: &Path) -> Result<(), String> {
    reject_shared_files(dir)?;
    apply_tighten(dir)
}

#[cfg(unix)]
fn reject_shared_files(dir: &Path) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;
    let read_err = |e: std::io::Error| format!("could not read {}: {e}", dir.display());
    for entry in std::fs::read_dir(dir).map_err(read_err)? {
        let entry = entry.map_err(read_err)?;
        let path = entry.path();
        let meta = std::fs::symlink_metadata(&path).map_err(read_err)?;
        if meta.is_dir() {
            reject_shared_files(&path)?;
        } else if meta.is_file() && meta.nlink() > 1 {
            return Err(format!(
                "{} has multiple hard links; refusing to change its permissions",
                path.display()
            ));
        }
    }
    Ok(())
}

#[cfg(not(unix))]
fn reject_shared_files(_dir: &Path) -> Result<(), String> {
    Ok(())
}

fn apply_tighten(dir: &Path) -> Result<(), String> {
    let read_err = |e: std::io::Error| format!("could not read {}: {e}", dir.display());
    for entry in std::fs::read_dir(dir).map_err(read_err)? {
        let entry = entry.map_err(read_err)?;
        let kind = entry.file_type().map_err(read_err)?;
        let path = entry.path();
        if kind.is_symlink() {
            continue;
        }
        if kind.is_dir() {
            restrict_strict(&path, 0o700)?;
            apply_tighten(&path)?;
        } else {
            restrict_strict(&path, 0o600)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Write;

    fn temp_dir(label: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "dbs-web-setup-test-{label}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[cfg(unix)]
    fn write_script(dir: &Path, name: &str, body: &str) -> std::path::PathBuf {
        let path = dir.join(name);
        let mut f = std::fs::File::create(&path).unwrap();
        writeln!(f, "#!/bin/sh").unwrap();
        writeln!(f, "{body}").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        path
    }

    // `write_script` writes a `#!/bin/sh` script and relies on the OS
    // (not `run_commands`) to honor the shebang and the executable bit
    // set below — a kernel `exec()` feature Windows doesn't have (a
    // `.sh` file there just fails to launch: "%1 is not a valid Win32
    // application"). `run_commands` itself is fully cross-platform (it
    // always execs the given argv directly, e.g. real `python`/`pip` in
    // production); only this test's own script-writing fixture is
    // Unix-only, matching the same constraint on the connector-fixture
    // tests in `lib.rs`.
    #[cfg(unix)]
    #[test]
    fn run_commands_streams_output_and_reports_ok_on_success() {
        let dir = temp_dir("run-ok");
        let script = write_script(&dir, "ok.sh", "echo hello\necho world");
        let mut lines = Vec::new();
        let result = run_commands(
            &[(
                "say hi".to_string(),
                vec![script.to_string_lossy().to_string()],
            )],
            |line| lines.push(line),
        );
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(
            lines,
            vec!["$ say hi", "hello", "world", "[ok] say hi", "Done."]
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn run_commands_stops_at_the_first_failing_step_with_a_clear_error() {
        let dir = temp_dir("run-fail");
        let bad = write_script(&dir, "bad.sh", "echo trying\nexit 7");
        let never = write_script(&dir, "never.sh", "echo should-not-run");
        let mut lines = Vec::new();
        let result = run_commands(
            &[
                (
                    "bad step".to_string(),
                    vec![bad.to_string_lossy().to_string()],
                ),
                (
                    "never step".to_string(),
                    vec![never.to_string_lossy().to_string()],
                ),
            ],
            |line| lines.push(line),
        );
        let err = result.unwrap_err();
        assert!(err.contains("bad step") && err.contains("exit 7"), "{err}");
        assert!(lines.contains(&"trying".to_string()));
        assert!(!lines.iter().any(|l| l.contains("should-not-run")));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn run_commands_reports_a_command_that_fails_to_launch() {
        let result = run_commands(
            &[(
                "nonexistent".to_string(),
                vec!["/no/such/binary-xyz".to_string()],
            )],
            |_| {},
        );
        let err = result.unwrap_err();
        assert!(
            err.contains("nonexistent") && err.contains("failed to launch"),
            "{err}"
        );
    }

    #[test]
    fn install_commands_is_empty_when_the_connector_declares_nothing() {
        let rc = fake_rc(&[], false);
        assert_eq!(install_commands(&rc), Ok(Vec::new()));
    }

    #[cfg(unix)]
    #[test]
    fn chromium_probe_follows_exit_status_and_is_bounded() {
        let dir = temp_dir("chromium-probe");
        let yes = write_script(&dir, "yes.sh", "exit 0");
        let no = write_script(&dir, "no.sh", "exit 1");
        let short = std::time::Duration::from_millis(300);
        assert_eq!(
            probe_chromium(&yes.to_string_lossy(), short),
            Probe::Present
        );
        assert_eq!(probe_chromium(&no.to_string_lossy(), short), Probe::Absent);
        // The hanging script starts a grandchild that writes a marker if it
        // survives; the whole process group must be gone after the timeout.
        let marker = dir.join("survived");
        let hang = write_script(
            &dir,
            "hang.sh",
            &format!("(sleep 1; echo x > '{}') &\nsleep 30", marker.display()),
        );
        let started = std::time::Instant::now();
        assert_eq!(
            probe_chromium(&hang.to_string_lossy(), short),
            Probe::TimedOut
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "killed on timeout"
        );
        std::thread::sleep(std::time::Duration::from_millis(1500));
        assert!(!marker.exists(), "the probe's descendants were killed too");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn a_stalled_cleanup_helper_cannot_block_the_caller() {
        let started = std::time::Instant::now();
        run_bounded(
            Command::new("sleep").arg("30"),
            std::time::Duration::from_millis(200),
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
    }

    #[cfg(unix)]
    #[test]
    fn chromium_probe_rejects_a_directory_and_a_non_executable_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("chromium-fake-pw");
        let pkg = dir.join("playwright");
        std::fs::create_dir_all(&pkg).unwrap();
        std::fs::write(pkg.join("__init__.py"), "").unwrap();
        std::fs::write(
            pkg.join("sync_api.py"),
            "import contextlib, os\n\
             class _C:\n executable_path = os.environ['FAKE_CHROMIUM']\n\
             class _P: chromium = _C()\n\
             @contextlib.contextmanager\n\
             def sync_playwright():\n yield _P()\n",
        )
        .unwrap();
        let exe = dir.join("chrome");
        std::fs::write(&exe, "").unwrap();
        let probe = |target: &std::path::Path| {
            let py = write_script(
                &dir,
                "py.sh",
                &format!(
                    "PYTHONPATH='{}' FAKE_CHROMIUM='{}' exec python3 \"$@\"",
                    dir.display(),
                    target.display()
                ),
            );
            probe_chromium(&py.to_string_lossy(), std::time::Duration::from_secs(10))
                == Probe::Present
        };
        if Command::new("python3").arg("--version").output().is_err() {
            return; // no Python here
        }
        assert!(!probe(&dir), "a directory");
        assert!(!probe(&exe), "a file without the execute bit");
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(probe(&exe), "a runnable file");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn install_steps_put_pip_first_and_chromium_after() {
        let reqs = ["foo".to_string()];
        let labels =
            |s: Vec<(String, Vec<String>)>| s.into_iter().map(|(l, _)| l).collect::<Vec<_>>();
        assert_eq!(
            labels(install_steps("py", &[], true)),
            ["playwright install chromium"]
        );
        assert_eq!(
            labels(install_steps("py", &reqs, true)),
            ["pip install foo", "playwright install chromium"]
        );
        assert_eq!(
            labels(install_steps("py", &reqs, false)),
            ["pip install foo"]
        );
    }

    /// Steps that record their name when run, with `chromium` standing in for
    /// the Chromium step; `state` is the fake probe.
    #[cfg(unix)]
    fn run_fake_install(
        with_pip: bool,
        state: Probe,
    ) -> (Result<(), String>, Vec<String>, Vec<String>) {
        let dir = temp_dir(&format!("install-steps-{state:?}-{with_pip}"));
        let log = dir.join("ran");
        let step = |label: &str| {
            let script = write_script(
                &dir,
                &format!("{}.sh", label.replace(' ', "_")),
                &format!("echo '{label}' >> '{}'", log.display()),
            );
            (
                label.to_string(),
                vec![script.to_string_lossy().to_string()],
            )
        };
        let mut commands = Vec::new();
        if with_pip {
            commands.push(step("pip install foo"));
        }
        commands.push(step(CHROMIUM_STEP_LABEL));
        let mut lines = Vec::new();
        let result = run_install_steps(&commands, &mut |l| lines.push(l), &|_| match state {
            Probe::Present => Probe::Present,
            Probe::Absent => Probe::Absent,
            Probe::TimedOut => Probe::TimedOut,
        });
        let ran = std::fs::read_to_string(&log)
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect();
        std::fs::remove_dir_all(&dir).ok();
        (result, ran, lines)
    }

    #[cfg(unix)]
    #[test]
    fn install_skips_a_present_chromium_even_after_a_pip_step() {
        // The Skool case: pip requirements satisfied, Chromium baked into a read-only image.
        let (result, ran, lines) = run_fake_install(true, Probe::Present);
        assert!(result.is_ok());
        assert_eq!(ran, ["pip install foo"], "pip ran, Chromium step skipped");
        assert!(lines.iter().any(|l| l.contains("already installed")));
        let (result, ran, _) = run_fake_install(false, Probe::Present);
        assert!(result.is_ok() && ran.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn install_runs_a_missing_chromium_and_stops_on_a_stuck_probe() {
        let (result, ran, _) = run_fake_install(true, Probe::Absent);
        assert!(result.is_ok());
        assert_eq!(ran, ["pip install foo", CHROMIUM_STEP_LABEL]);
        let (result, ran, _) = run_fake_install(true, Probe::TimedOut);
        assert!(result.unwrap_err().contains("did not answer"));
        assert_eq!(ran, ["pip install foo"], "no installer after a stuck probe");
    }

    #[test]
    fn install_commands_derives_pip_and_playwright_steps() {
        let rc = fake_rc(&["foo".to_string(), "bar".to_string()], true);
        let steps = install_commands(&rc).unwrap();
        assert_eq!(steps.len(), 2);
        assert!(steps[0].0.contains("pip install foo bar"));
        assert!(steps[1].0.contains("playwright install chromium"));
    }

    fn fake_rc(pip_requirements: &[String], needs_playwright_browser: bool) -> RegisteredConnector {
        use dbs_core::{Capabilities, Handshake};
        RegisteredConnector {
            type_: "fake".to_string(),
            plugin_id: "fake:fake".to_string(),
            dist_name: "fake".to_string(),
            is_builtin: true,
            command: std::path::PathBuf::from("/bin/true"),
            args: Vec::new(),
            handshake: Handshake {
                type_: "fake".to_string(),
                core_api_version: 1,
                schema_version: 1,
                capabilities: Capabilities::default(),
                secret_keys: vec![],
                item_kinds: vec!["note".to_string()],
                display_name: None,
                description: None,
                export_profile: None,
                auth_capture: None,
                volatile_fields: Vec::new(),
                required_fields: Vec::new(),
                pip_requirements: pip_requirements.to_vec(),
                needs_playwright_browser,
                config_schema: serde_json::Value::Null,
            },
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_install_job_emits_lines_and_succeeds_through_a_real_job() {
        let dir = temp_dir("install-job");
        let script = write_script(&dir, "ok.sh", "echo installed");
        let manager = crate::jobs::JobManager::new();
        let commands = vec![(
            "install".to_string(),
            vec![script.to_string_lossy().to_string()],
        )];
        let job = manager
            .start(json!({"kind": "install"}), move |job| {
                run_install_job(&job, &commands)
            })
            .ok()
            .unwrap();
        for _ in 0..200 {
            if job.status() != crate::jobs::JobStatus::Running {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(job.status(), crate::jobs::JobStatus::Done);
        let snap = job.snapshot();
        assert!(
            snap.events.contains(&json!({"line": "installed"})),
            "{:?}",
            snap.events
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    fn write_state(dir: &Path, state: &serde_json::Value) -> std::path::PathBuf {
        let path = dir.join("state.json");
        std::fs::write(&path, state.to_string()).unwrap();
        path
    }

    #[test]
    fn a_failed_private_write_leaves_other_files_and_its_own_temp_behind_no_trace() {
        let dir = std::env::temp_dir().join(format!("dbs-wp-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let bystander = dir.join(format!("c.tmp-{}-0", std::process::id()));
        std::fs::write(&bystander, "keep me").unwrap();
        let target = dir.join("c");
        std::fs::create_dir(&target).unwrap(); // rename onto a directory fails
        assert!(write_private(&target, b"secret").is_err());
        assert_eq!(std::fs::read_to_string(&bystander).unwrap(), "keep me");
        let names: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names.len(), 2, "{names:?}"); // bystander + target dir only
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn a_saved_capture_is_private_to_the_owner() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("dbs-perm-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let script_out = dir.join("out.json");
        std::fs::write(
            &script_out,
            r#"{"cookies":[{"name":"s","value":"v","domain":".x.com","path":"/","expires":-1,"secure":true}],"origins":[]}"#,
        )
        .unwrap();
        let target = dir.join("captures").join("c.json");
        save_captured_state("browser_storage_state", &script_out, &target).unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&target), 0o600);
        assert_eq!(mode(target.parent().unwrap()), 0o700);
        // replacing a world-readable file yields an owner-only one
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).unwrap();
        save_captured_state("browser_storage_state", &script_out, &target).unwrap();
        assert_eq!(mode(&target), 0o600);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_cookies_capture_is_saved_as_netscape_cookies() {
        let dir = temp_dir("save-cookies");
        let state = json!({"cookies": [{"domain": ".youtube.com", "name": "SID",
            "value": "v", "path": "/", "secure": true, "expires": 2000000000.0}],
            "origins": []});
        let script_out = write_state(&dir, &state);
        let target = dir.join("captures").join("yt-cookies.txt");
        save_captured_state("browser_cookies", &script_out, &target).unwrap();
        let text = std::fs::read_to_string(&target).unwrap();
        assert!(text.starts_with("# Netscape HTTP Cookie File"), "{text}");
        assert!(text.contains(".youtube.com\tTRUE\t/\tTRUE\t2000000000\tSID\tv"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_storage_state_capture_is_saved_as_is() {
        let dir = temp_dir("save-state");
        let state = json!({"cookies": [{"domain": "a.com", "name": "n", "value": "v"}],
            "origins": []});
        let script_out = write_state(&dir, &state);
        let target = dir.join("out.json");
        save_captured_state("browser_storage_state", &script_out, &target).unwrap();
        let saved: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&target).unwrap()).unwrap();
        assert_eq!(saved, state);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_capture_without_cookies_is_an_error_and_writes_nothing() {
        let dir = temp_dir("save-empty");
        let script_out = write_state(&dir, &json!({"cookies": [], "origins": []}));
        let target = dir.join("cookies.txt");
        let err = save_captured_state("browser_cookies", &script_out, &target).unwrap_err();
        assert!(err.contains("without any cookies"), "{err}");
        assert!(!target.exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_capture_that_wrote_nothing_is_an_error() {
        let dir = temp_dir("save-missing");
        let err = save_captured_state(
            "browser_cookies",
            &dir.join("nope.json"),
            &dir.join("c.txt"),
        )
        .unwrap_err();
        assert!(err.contains("wrote no session"), "{err}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_zipped_profile_extracts_back_to_the_same_files() {
        let dir = temp_dir("zip-roundtrip");
        let profile = dir.join("profile");
        std::fs::create_dir_all(profile.join("Default").join("Network")).unwrap();
        std::fs::write(profile.join("Local State"), "{}").unwrap();
        std::fs::write(profile.join("Default").join("Network").join("Cookies"), "c").unwrap();
        let zip_path = dir.join("session.zip");
        zip_dir(&profile, &zip_path).unwrap();

        let out = dir.join("extracted");
        extract_session_zip(&std::fs::read(&zip_path).unwrap(), &out).unwrap();
        assert_eq!(
            std::fs::read_to_string(out.join("Local State")).unwrap(),
            "{}"
        );
        assert_eq!(
            std::fs::read_to_string(out.join("Default").join("Network").join("Cookies")).unwrap(),
            "c"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn failure_reason_skips_chromium_noise_and_hints() {
        let noisy = "TargetClosedError: Target page, context or browser has been closed\n\
                     [pid=9][err] [9:9:1214/1:ERROR:device_event_log_impl.cc:257] USB: x\n";
        let r = failure_reason(noisy);
        assert!(
            r.starts_with("TargetClosedError:") && r.contains("browser closed"),
            "{r}"
        );
        assert!(!r.contains("USB"));
        assert_eq!(failure_reason("[pid=1][err] only noise\n"), "");
        assert!(
            failure_reason("ModuleNotFoundError: No module named 'playwright'")
                .contains("pip install playwright")
        );
        assert!(failure_reason("Executable doesn't exist at C:\\x")
            .contains("playwright install chromium"));
    }

    #[test]
    fn a_failed_capture_reports_the_scripts_last_stderr_line() {
        let failure = StepFailure::Exit(Some(1), "the browser closed".to_string());
        assert_eq!(
            failure.describe(),
            "login capture failed: the browser closed"
        );
        assert_eq!(
            StepFailure::Exit(Some(2), String::new()).describe(),
            "login capture failed (exit 2)"
        );
    }

    #[test]
    fn the_capture_script_is_passed_the_spec_and_output_path() {
        let spec = dbs_core::AuthCapture {
            kind: "browser_cookies".to_string(),
            secret_key: "K".to_string(),
            login_url: "https://example.com/login".to_string(),
            label: String::new(),
            target_dir_option: String::new(),
            target_path: String::new(),
            per_source: true,
            login_cookie: String::new(),
        };
        let argv = capture_argv("py", &spec, Path::new("out.json"), false);
        assert_eq!(argv[..3], ["py", "-u", "-c"]);
        assert!(argv[3].contains("launch_persistent_context"));
        assert_eq!(
            argv[4..],
            [
                "browser_cookies",
                "https://example.com/login",
                "out.json",
                &CAPTURE_TIMEOUT_SECS.to_string()
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn run_streaming_passes_stdout_lines_and_reports_the_exit() {
        let dir = temp_dir("streaming");
        let ok = write_script(&dir, "ok.sh", "echo one\necho two");
        let lines = std::sync::Mutex::new(Vec::new());
        run_streaming_view(
            &[ok.to_string_lossy().into_owned()],
            &|l| lines.lock().unwrap().push(l),
            None,
        )
        .unwrap();
        assert_eq!(*lines.lock().unwrap(), ["one", "two"]);

        let bad = write_script(&dir, "bad.sh", "echo why >&2\nexit 3");
        let err =
            run_streaming_view(&[bad.to_string_lossy().into_owned()], &|_| {}, None).unwrap_err();
        assert!(
            matches!(&err, StepFailure::Exit(Some(3), r) if r == "why"),
            "{err:?}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn run_streaming_view_routes_frames_to_the_view_and_input_to_stdin() {
        use crate::remote_view::Input;
        let dir = temp_dir("view");
        // Prints a frame, echoes the first stdin line, then exits.
        let script = write_script(
            &dir,
            "view.sh",
            "printf '\\001F QUJD\\n'\nread line\necho \"got $line\"",
        );
        let view = std::sync::Arc::new(RemoteView::default());
        let lines = std::sync::Mutex::new(Vec::new());
        let sender = {
            let view = view.clone();
            std::thread::spawn(move || {
                while view.send_all(&[Input::Done]).is_err() {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
            })
        };
        run_streaming_view(
            &[script.to_string_lossy().into_owned()],
            &|l| lines.lock().unwrap().push(l),
            Some(&view),
        )
        .unwrap();
        sender.join().unwrap();
        assert_eq!(*lines.lock().unwrap(), [r#"got {"t":"done"}"#]);
        assert!(!view.is_active(), "detached on exit");
        assert_eq!(view.frame_after(0), None, "frame dropped on exit");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_step_never_echoes_its_stderr_into_the_error() {
        let dir = temp_dir("run-stderr");
        let noisy = write_script(
            &dir,
            "noisy.sh",
            "echo 'token=hunter2-not-a-known-format' >&2\nexit 2",
        );
        let err = run_commands(
            &[("noisy".into(), vec![noisy.to_string_lossy().into_owned()])],
            |_| {},
        )
        .unwrap_err();
        assert!(err.contains("exit 2") && !err.contains("hunter2"), "{err}");
        assert!(!err.contains("no pip"), "{err}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn a_missing_pip_adds_only_the_fixed_how_to_fix_it_hint() {
        let dir = temp_dir("run-nopip");
        let nopip = write_script(
            &dir,
            "nopip.sh",
            "echo '/usr/bin/python3: No module named pip' >&2\nexit 1",
        );
        let err = run_commands(
            &[("pip".into(), vec![nopip.to_string_lossy().into_owned()])],
            |_| {},
        )
        .unwrap_err();
        assert!(
            err.contains("python3 -m venv") && err.contains(CAPTURE_PYTHON_ENV),
            "{err}"
        );
        assert!(
            !err.contains("/usr/bin/python3"),
            "stderr text is not echoed: {err}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn a_read_only_env_adds_only_the_fixed_hint() {
        let dir = temp_dir("run-ro");
        let ro = write_script(
            &dir,
            "ro.sh",
            "echo \"OSError: [Errno 30] Read-only file system: '/opt/venv/x.so'\" >&2\nexit 1",
        );
        let err = run_commands(
            &[("pip".into(), vec![ro.to_string_lossy().into_owned()])],
            |_| {},
        )
        .unwrap_err();
        assert!(err.contains("exit 1") && err.contains("dbs-venv"), "{err}");
        assert!(
            !err.contains("/opt/venv"),
            "stderr text is not echoed: {err}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn swap_in_profile_replaces_the_previous_capture() {
        let dir = temp_dir("swap");
        let (target, staged) = (dir.join("p"), dir.join("p.capturing"));
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("old"), "1").unwrap();
        std::fs::create_dir_all(&staged).unwrap();
        std::fs::write(staged.join("new"), "2").unwrap();
        swap_in_profile(&staged, &target).unwrap();
        assert!(target.join("new").exists() && !target.join("old").exists());
        assert!(!staged.exists() && !dir.join("p.capture-old").exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn swap_in_profile_restores_the_previous_capture_when_the_swap_fails() {
        let dir = temp_dir("swap-fail");
        let target = dir.join("p");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("old"), "1").unwrap();
        // The staged profile is missing, so the second rename fails.
        assert!(swap_in_profile(&dir.join("missing"), &target).is_err());
        assert!(target.join("old").exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn validate_netscape_cookies_accepts_the_conventional_header() {
        assert!(validate_netscape_cookies("# Netscape HTTP Cookie File\n").is_ok());
    }

    #[test]
    fn validate_netscape_cookies_accepts_a_seven_field_row() {
        let row = ".example.com\tTRUE\t/\tFALSE\t0\tname\tvalue";
        assert!(validate_netscape_cookies(row).is_ok());
    }

    #[test]
    fn validate_netscape_cookies_rejects_garbage() {
        assert!(validate_netscape_cookies("not cookies at all").is_err());
    }

    #[test]
    fn validate_storage_state_accepts_cookies_and_origins() {
        let text = r#"{"cookies": [], "origins": []}"#;
        assert!(validate_storage_state(text).is_ok());
    }

    #[test]
    fn validate_storage_state_rejects_invalid_json() {
        let err = validate_storage_state("not json").unwrap_err();
        assert!(err.contains("not valid JSON"), "{err}");
    }

    #[test]
    fn validate_storage_state_rejects_json_missing_the_expected_keys() {
        let err = validate_storage_state("{}").unwrap_err();
        assert!(err.contains("storageState"), "{err}");
    }

    #[test]
    fn to_netscape_cookies_formats_a_cookie_as_a_tab_delimited_row() {
        let cookies = vec![json!({
            "domain": ".example.com",
            "name": "sid",
            "value": "abc123",
            "path": "/",
            "secure": true,
            "httpOnly": true,
            "expires": 1700000000,
        })];
        let text = to_netscape_cookies(&cookies);
        assert!(
            text.contains("#HttpOnly_.example.com\tTRUE\t/\tTRUE\t1700000000\tsid\tabc123"),
            "{text}"
        );
    }

    #[test]
    fn to_netscape_cookies_skips_a_cookie_with_no_domain_or_name() {
        let cookies = vec![json!({"name": "sid", "value": "x"})];
        let text = to_netscape_cookies(&cookies);
        assert_eq!(
            text,
            "# Netscape HTTP Cookie File\n# Generated by rusty_dbs\n\n"
        );
    }

    fn write_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut buf = std::io::Cursor::new(Vec::new());
        {
            let mut writer = zip::ZipWriter::new(&mut buf);
            let options: zip::write::FileOptions<()> = zip::write::FileOptions::default();
            for (name, content) in entries {
                writer.start_file(*name, options).unwrap();
                writer.write_all(content).unwrap();
            }
            writer.finish().unwrap();
        }
        buf.into_inner()
    }

    #[cfg(unix)]
    #[test]
    fn import_fails_closed_on_an_unsafe_destination_and_changes_nothing() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let dir = std::env::temp_dir().join(format!("dbs-dest-test-{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let mut buf = std::io::Cursor::new(Vec::new());
        {
            let mut zip = zip::ZipWriter::new(&mut buf);
            let opts = zip::write::SimpleFileOptions::default();
            zip.add_directory("Default", opts).unwrap();
            zip.start_file("Default/Cookies", opts).unwrap();
            zip.write_all(b"dummy").unwrap();
            zip.finish().unwrap();
        }
        let data = buf.into_inner();

        // 1. destination is a symlink to an unrelated directory
        let outside = dir.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o755)).unwrap();
        let link = dir.join("link");
        symlink(&outside, &link).unwrap();
        assert!(extract_session_zip(&data, &link).is_err());
        assert_eq!(mode(&outside), 0o755);
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);

        // 2. destination is writable by others: refused, mode untouched
        let open = dir.join("open");
        std::fs::create_dir_all(&open).unwrap();
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(extract_session_zip(&data, &open).is_err());
        assert_eq!(mode(&open), 0o777);

        // 3. destination holds a link that would redirect an entry
        let session = dir.join("session");
        std::fs::create_dir_all(&session).unwrap();
        symlink(&outside, session.join("Default")).unwrap();
        assert!(extract_session_zip(&data, &session).is_err());
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);

        // 4. a capture file's parent that is a symlink or world-writable
        let target = link.join("c.json");
        assert!(ensure_private_dir(target.parent().unwrap()).is_err());
        assert!(ensure_private_dir(&open).is_err());
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);

        // normal import into a fresh and into an existing 0755 destination
        let fresh = dir.join("fresh");
        extract_session_zip(&data, &fresh).unwrap();
        assert_eq!(mode(&fresh), 0o700);
        let existing = dir.join("existing");
        std::fs::create_dir_all(&existing).unwrap();
        extract_session_zip(&data, &existing).unwrap();
        assert_eq!(mode(&existing.join("Default").join("Cookies")), 0o600);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn tightening_never_follows_symlinks_out_of_the_session_dir() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let dir = std::env::temp_dir().join(format!("dbs-symlink-perm-{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        let outside = dir.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let outside_file = outside.join("keep.txt");
        std::fs::write(&outside_file, "x").unwrap();
        std::fs::set_permissions(&outside_file, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o755)).unwrap();
        let session = dir.join("session");
        std::fs::create_dir_all(&session).unwrap();
        symlink(&outside_file, session.join("file-link")).unwrap();
        symlink(&outside, session.join("dir-link")).unwrap();
        tighten_tree(&session).unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&outside_file), 0o644);
        assert_eq!(mode(&outside), 0o755);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn hard_linked_files_are_refused_before_any_permission_change() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("hardlink");
        let outside = dir.join("outside.txt");
        std::fs::write(&outside, "x").unwrap();
        std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o644)).unwrap();
        let session = dir.join("session");
        std::fs::create_dir_all(&session).unwrap();
        let other = session.join("other.txt");
        std::fs::write(&other, "y").unwrap();
        std::fs::set_permissions(&other, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::hard_link(&outside, session.join("linked")).unwrap();
        let err = tighten_tree(&session).unwrap_err();
        assert!(err.contains("hard links"), "{err}");
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&outside), 0o644);
        assert_eq!(mode(&other), 0o644);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn import_rejects_a_hard_linked_destination_before_extracting_anything() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let dir = temp_dir("import-hardlink");
        let outside = dir.join("outside.txt");
        std::fs::write(&outside, "keep").unwrap();
        std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o644)).unwrap();
        let target = dir.join("profile");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o750)).unwrap();
        std::fs::hard_link(&outside, target.join("Cookies")).unwrap();
        let data = write_zip(&[("Cookies", b"replaced"), ("new.txt", b"n")]);
        let before = std::fs::metadata(&outside).unwrap();
        let err = extract_session_zip(&data, &target).unwrap_err();
        assert!(err.contains("hard links"), "{err}");
        let after = std::fs::metadata(&outside).unwrap();
        assert_eq!(std::fs::read(&outside).unwrap(), b"keep");
        assert_eq!(std::fs::read(target.join("Cookies")).unwrap(), b"keep");
        assert_eq!(after.permissions().mode(), before.permissions().mode());
        assert_eq!(after.mtime(), before.mtime());
        assert!(!target.join("new.txt").exists());
        let root = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(root, 0o750, "destination root must be untouched");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn a_rejected_import_leaves_no_new_destination_behind() {
        let dir = temp_dir("import-reject-fresh");
        let target = dir.join("profile");
        let data = write_zip(&[("../escape", b"x")]);
        assert!(extract_session_zip(&data, &target).is_err());
        assert!(!target.exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn an_extracted_session_is_owner_only_whatever_the_archive_says() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("dbs-zip-perm-{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        let target = dir.join("profile");
        let mut buf = std::io::Cursor::new(Vec::new());
        {
            let mut zip = zip::ZipWriter::new(&mut buf);
            let loose = zip::write::SimpleFileOptions::default().unix_permissions(0o777);
            zip.add_directory("Default", loose).unwrap();
            zip.start_file("Default/Cookies", loose).unwrap();
            zip.write_all(b"dummy").unwrap();
            zip.finish().unwrap();
        }
        extract_session_zip(&buf.into_inner(), &target).unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&target), 0o700);
        assert_eq!(mode(&target.join("Default")), 0o700);
        assert_eq!(mode(&target.join("Default").join("Cookies")), 0o600);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn extract_session_zip_writes_every_entry_under_the_target_dir() {
        let dir = temp_dir("extract-ok");
        let target = dir.join("profile");
        let data = write_zip(&[("Cookies", b"data"), ("sub/dir/file.txt", b"nested")]);
        extract_session_zip(&data, &target).unwrap();
        assert_eq!(std::fs::read(target.join("Cookies")).unwrap(), b"data");
        assert_eq!(
            std::fs::read(target.join("sub/dir/file.txt")).unwrap(),
            b"nested"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn extract_session_zip_hoists_a_single_wrapping_folder() {
        let dir = temp_dir("extract-wrapped");
        let target = dir.join("profile");
        let data = write_zip(&[("reddit-session/Default/Network/Cookies", b"c")]);
        extract_session_zip(&data, &target).unwrap();
        assert_eq!(
            std::fs::read(target.join("Default/Network/Cookies")).unwrap(),
            b"c"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_wrapped_zip_hoists_even_over_an_existing_default() {
        let dir = temp_dir("extract-wrapped-existing");
        let target = dir.join("profile");
        std::fs::create_dir_all(target.join("Default")).unwrap();
        std::fs::write(target.join("Default/old"), b"old").unwrap();
        let data = write_zip(&[("p/Default/new", b"new")]);
        extract_session_zip(&data, &target).unwrap();
        assert_eq!(std::fs::read(target.join("Default/new")).unwrap(), b"new");
        assert!(!target.join("p").exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn backslash_entries_and_two_top_folders_are_planned_canonically() {
        let dir = temp_dir("extract-canon");
        let wrapped = dir.join("a");
        extract_session_zip(&write_zip(&[("p\\Default\\c", b"1")]), &wrapped).unwrap();
        assert_eq!(std::fs::read(wrapped.join("Default/c")).unwrap(), b"1");
        let two = dir.join("b");
        extract_session_zip(&write_zip(&[("x/a", b"1"), ("y/b", b"2")]), &two).unwrap();
        assert!(two.join("x/a").is_file() && two.join("y/b").is_file());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn entries_escaping_after_the_wrapper_is_stripped_are_rejected_untouched() {
        let dir = temp_dir("extract-escape");
        for bad in [
            "w/../../x",
            "w/a/../../../x",
            "/abs/x",
            "w\\..\\..\\x",
            "C:/x",
        ] {
            let target = dir.join("profile");
            let err = extract_session_zip(&write_zip(&[("w/ok", b"1"), (bad, b"2")]), &target)
                .unwrap_err();
            assert!(err.contains("escapes"), "{bad}: {err}");
            assert!(!target.exists(), "{bad} left a destination behind");
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_planned_path_conflicting_with_the_destination_writes_nothing() {
        let dir = temp_dir("extract-conflict");
        let target = dir.join("profile");
        std::fs::create_dir_all(target.join("Default/sub")).unwrap();
        std::fs::write(target.join("Default/keep"), b"keep").unwrap();
        // After stripping `w/`, `Default/sub` (a directory) would become a file.
        let data = write_zip(&[("w/Default/new", b"n"), ("w/Default/sub", b"f")]);
        assert!(extract_session_zip(&data, &target).is_err());
        assert!(!target.join("Default/new").exists());
        assert_eq!(std::fs::read(target.join("Default/keep")).unwrap(), b"keep");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_at_the_stripped_destination_is_rejected_before_any_write() {
        let dir = temp_dir("extract-link");
        let (target, outside) = (dir.join("profile"), dir.join("outside"));
        std::fs::create_dir_all(&target).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, target.join("Default")).unwrap();
        let data = write_zip(&[("w/Default/Cookies", b"c"), ("w/other", b"o")]);
        let err = extract_session_zip(&data, &target).unwrap_err();
        assert!(err.contains("symlink"), "{err}");
        assert!(!outside.join("Cookies").exists());
        assert!(!target.join("other").exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_zip_with_too_many_entries_is_rejected_before_anything_is_written() {
        let dir = temp_dir("extract-many");
        let target = dir.join("profile");
        let names: Vec<String> = (0..=MAX_ENTRIES).map(|i| format!("f{i}")).collect();
        let entries: Vec<(&str, &[u8])> = names.iter().map(|n| (n.as_str(), &b""[..])).collect();
        let err = extract_session_zip(&write_zip(&entries), &target).unwrap_err();
        assert!(err.contains("entries"), "{err}");
        assert!(!target.exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn extract_session_zip_rejects_a_zip_slip_entry() {
        let dir = temp_dir("extract-slip");
        let target = dir.join("profile");
        let data = write_zip(&[("../../etc/passwd", b"pwned")]);
        let err = extract_session_zip(&data, &target).unwrap_err();
        assert!(err.contains("escapes target directory"), "{err}");
        assert!(!dir.join("../etc/passwd").exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn extract_session_zip_never_creates_symlinks_or_setuid_files() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("extract-malicious");
        let target = dir.join("profile");
        let outside = dir.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let mut buf = std::io::Cursor::new(Vec::new());
        {
            let mut w = zip::ZipWriter::new(&mut buf);
            let o: zip::write::FileOptions<()> = zip::write::FileOptions::default();
            // Symlink escaping the target, then a file written "through" it.
            w.add_symlink("link", outside.to_str().unwrap(), o).unwrap();
            w.start_file("link/pwned", o).unwrap();
            w.write_all(b"x").unwrap();
            // SUID + executable file.
            w.start_file("suid", o.unix_permissions(0o4755)).unwrap();
            w.write_all(b"x").unwrap();
            w.finish().unwrap();
        }
        // Either outcome is safe; what matters is nothing escapes.
        let _ = extract_session_zip(&buf.into_inner(), &target);
        assert!(!outside.join("pwned").exists(), "wrote through symlink");
        let link = target.join("link");
        let is_link = std::fs::symlink_metadata(&link)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false);
        assert!(!is_link, "symlink was created");
        if let Ok(m) = std::fs::metadata(target.join("suid")) {
            assert_eq!(m.permissions().mode() & 0o7000, 0, "special bits kept");
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn extract_session_zip_rejects_a_non_zip_payload() {
        let dir = temp_dir("extract-bad");
        let target = dir.join("profile");
        let err = extract_session_zip(b"not a zip", &target).unwrap_err();
        assert!(err.contains("not a valid zip file"), "{err}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn session_kind_follows_the_key_naming_convention() {
        assert_eq!(
            SessionKind::of_key("REDDIT_SESSION_DIR"),
            Some(SessionKind::Dir)
        );
        assert_eq!(
            SessionKind::of_key("UDEMY_COOKIES_FILE"),
            Some(SessionKind::Cookies)
        );
        assert_eq!(SessionKind::of_key("RAINDROP_TOKEN"), None);
    }

    #[test]
    fn session_status_classifies_cookie_files_without_reading_them_out() {
        let dir = temp_dir("session-status");
        let write = |name: &str, body: &str| {
            let p = dir.join(name);
            std::fs::write(&p, body).unwrap();
            p.to_string_lossy().into_owned()
        };
        let st = |v: Option<&str>| session_status(SessionKind::Cookies, v, "", 1_000);
        assert_eq!(st(None).state, "unset");
        assert_eq!(st(Some("/definitely/not/here")).state, "missing");
        assert_eq!(st(Some(&write("junk", "hello"))).state, "invalid");
        let live = write(
            "live",
            "# Netscape HTTP Cookie File\n.a.com\tTRUE\t/\tFALSE\t0\tn\tv\n",
        );
        assert_eq!(st(Some(&live)).state, "ok");
        let old = write(
            "old",
            "# Netscape HTTP Cookie File\n.a.com\tTRUE\t/\tFALSE\t500\tn\tv\n",
        );
        assert_eq!(st(Some(&old)).state, "expired");
        let mixed = write("mixed", "# Netscape HTTP Cookie File\n.a.com\tTRUE\t/\tFALSE\t500\tn\tv\n.a.com\tTRUE\t/\tFALSE\t9999\tm\tv\n");
        assert_eq!(st(Some(&mixed)).detail, "1 of 2 cookies still valid");
    }

    #[test]
    fn a_cookies_file_without_its_login_cookie_is_never_ok() {
        let dir = temp_dir("session-status-cookies-login");
        let p = dir.join("jar");
        let body = "# Netscape HTTP Cookie File\n.a.com\tTRUE\t/\tFALSE\t0\tother\tv\n\
                    .a.com\tTRUE\t/\tFALSE\t500\tsess\tv\n";
        std::fs::write(&p, body).unwrap();
        let v = p.to_string_lossy().into_owned();
        let st = |login: &str| session_status(SessionKind::Cookies, Some(&v), login, 1_000);
        assert_eq!(st("").state, "ok");
        assert_eq!(st("other").state, "ok");
        assert_eq!(st("sess").state, "invalid"); // present but expired
        assert_eq!(st("absent").state, "invalid");
    }

    #[test]
    fn a_profile_without_its_login_cookie_is_never_ok() {
        let dir = temp_dir("session-status-login");
        std::fs::write(dir.join("Local State"), "{}").unwrap();
        let d = dir.to_string_lossy().into_owned();
        let st = |cookie: &str| session_status(SessionKind::Dir, Some(&d), cookie, 0);
        // No cookie store at all: a blocked sign-in leaves exactly this.
        let logged_out = st("reddit_session");
        assert_eq!(logged_out.state, "invalid");
        assert!(logged_out.detail.contains("not signed in"));
        // A corrupt store is reported, not trusted.
        let net = dir.join("Default/Network");
        std::fs::create_dir_all(&net).unwrap();
        std::fs::write(net.join("Cookies"), "garbage, not sqlite").unwrap();
        assert_eq!(st("reddit_session").state, "invalid");
        // A source that names no login cookie keeps the presence check.
        assert_eq!(st("").state, "ok");
    }

    #[test]
    fn the_capture_argv_names_the_login_cookie_only_when_set() {
        let mut spec = dbs_core::AuthCapture {
            kind: "browser_session".to_string(),
            ..Default::default()
        };
        let argv = |spec: &dbs_core::AuthCapture| capture_argv("py", spec, Path::new("o"), true);
        assert_eq!(argv(&spec).last().map(String::as_str), Some("remote"));
        spec.login_cookie = "reddit_session".to_string();
        assert_eq!(argv(&spec)[8..], ["remote", "login_cookie=reddit_session"]);
    }

    #[test]
    fn the_capture_script_refuses_a_session_without_a_live_login_cookie() {
        let probe = "import runpy,sys,time; f=runpy.run_path(sys.argv[1])['signed_in']; \
                     n=time.time(); \
                     print(f([{'name':'loid','expires':n+99}],'rs'), \
                           f([{'name':'rs','expires':n-5}],'rs'), \
                           f([{'name':'rs','expires':n+99}],'rs'), \
                           f([{'name':'rs','expires':-1}],'rs'), \
                           f([],''))";
        let script = concat!(env!("CARGO_MANIFEST_DIR"), "/scripts/capture_login.py");
        let Ok(out) = Command::new("python3")
            .args(["-I", "-c", probe, script])
            .output()
        else {
            return; // no Python here; the CI image has it
        };
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            "False False True True True"
        );
    }

    /// Runs `probe` with the capture script's path and `arg`; `None` if this
    /// machine has no Python.
    fn run_probe(probe: &str, arg: &Path) -> Option<std::process::Output> {
        let script = concat!(env!("CARGO_MANIFEST_DIR"), "/scripts/capture_login.py");
        Command::new("python3")
            .args(["-I", "-c", probe, script])
            .arg(arg)
            .output()
            .ok()
    }

    #[test]
    fn a_hung_close_still_saves_the_last_snapshot() {
        // A fake Playwright whose window closes and whose close() never returns.
        let probe = r#"
import runpy, sys, threading, types
ns = runpy.run_path(sys.argv[1])
g = ns['main'].__globals__
g['CLOSE_TIMEOUT'] = 0.2
g['devtools_blocked'] = lambda channel: False
class Page:
    url = 'about:blank'
    def goto(s, url, **k): pass
    def evaluate(s, js): return None
class Context:
    def __init__(s): s.pages = [Page()]
    def cookies(s):
        s.pages = []
        return [{'name': 'kept', 'value': 'v', 'expires': -1}]
    def close(s): threading.Event().wait()
class Chromium:
    def launch_persistent_context(s, **k): return Context()
class Playwright:
    chromium = Chromium()
    def start(s): return s
    def stop(s): pass
api = types.ModuleType('playwright.sync_api')
api.sync_playwright = Playwright
sys.modules['playwright'] = types.ModuleType('playwright')
sys.modules['playwright.sync_api'] = api
sys.argv = ['x', 'browser_cookies', 'https://e.test/', sys.argv[2], '30']
ns['main']()
"#;
        let dir = temp_dir("hung-close");
        let saved = dir.join("state.json");
        let Some(out) = run_probe(probe, &saved) else {
            return;
        };
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let text = std::fs::read_to_string(&saved).unwrap();
        assert!(text.contains("\"kept\""), "{text}");
    }

    #[test]
    fn a_blocked_or_dead_browser_falls_through_without_closing_it() {
        let probe = r#"
import runpy, sys, threading
ns = runpy.run_path(sys.argv[1])
g = ns['launch'].__globals__
g['devtools_blocked'] = lambda channel: channel == 'chrome'
class TargetClosedError(Exception): pass
class Dead:
    pages = []
    def new_page(s): raise TargetClosedError('gone')
    def close(s): threading.Event().wait()
class Live:
    pages = [1]
tried = []
class Chromium:
    def launch_persistent_context(s, **k):
        tried.append((k.get('channel'), k.get('timeout')))
        return Dead() if k.get('channel') == 'msedge' else Live()
class P: chromium = Chromium()
g['ensure_page'].__defaults__ = (0,)
ns['launch'](P(), ns['Path'](sys.argv[2]), ['chrome', 'msedge', None])
print(tried)
"#;
        let Some(out) = run_probe(probe, &temp_dir("dead-browser")) else {
            return;
        };
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.contains("Not using chrome"), "{text}");
        assert!(text.contains("[('msedge', 30000), (None, None)]"), "{text}");
    }

    #[test]
    fn persisting_returns_what_the_reopened_profile_kept() {
        // A fake Playwright whose reopened profile keeps only a non-login cookie.
        let probe = r#"
import runpy, sys
ns = runpy.run_path(sys.argv[1])
class C:
    pages = [1]
    def clear_cookies(s): pass
    def add_cookies(s, c): pass
    def close(s): pass
    def cookies(s): return [{'name': 'loid', 'expires': 9e12}]
class Browser:
    version = '1.0.0.0'
    def close(s): pass
class B:
    def launch(s, **k): return Browser()
    def launch_persistent_context(s, **k): return C()
class P: chromium = B()
kept = ns['persist_cookies'](P(), ns['Path']('/x'), [{'name': 'rs', 'expires': 1}])
print(ns['signed_in'](kept, 'rs'), ns['signed_in'](kept, ''), len(kept))
"#;
        let script = concat!(env!("CARGO_MANIFEST_DIR"), "/scripts/capture_login.py");
        let Ok(out) = Command::new("python3")
            .args(["-I", "-c", probe, script])
            .output()
        else {
            return; // no Python here
        };
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "False True 1");
    }

    #[test]
    fn a_failed_navigation_keeps_the_window_and_the_sandbox_bar_is_desktop_only() {
        let probe = r#"
import runpy, sys
ns = runpy.run_path(sys.argv[1])
class Page:
    def goto(s, url, **k): raise RuntimeError("net::ERR_X\nBrowser logs:\n[pid=1][err] noise")
ns['open_login_page'](Page(), 'https://e.test/')
try:
    ns['open_login_page'](Page(), 'https://e.test/', True)
except RuntimeError:
    print('raised')
f = ns['sandbox_off_args']
print(f(True, 'win32'), f(False, 'win32'), f(False, 'darwin'), f(False, 'linux'), f(True, 'darwin'))
"#;
        let script = concat!(env!("CARGO_MANIFEST_DIR"), "/scripts/capture_login.py");
        let Ok(out) = Command::new("python3")
            .args(["-I", "-c", probe, script])
            .output()
        else {
            return; // no Python here
        };
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(
            text.contains("Could not open https://e.test/ (RuntimeError: net::ERR_X)"),
            "{text}"
        );
        assert!(
            !text.contains("noise")
                && text.contains("raised")
                && text
                    .trim_end()
                    .ends_with("[] ['--no-sandbox'] ['--no-sandbox'] [] []"),
            "{text}"
        );
    }

    #[test]
    fn launch_falls_through_to_the_next_browser_when_one_dies_before_its_first_page() {
        let probe = r#"
import runpy, sys
ns = runpy.run_path(sys.argv[1])
class Dead:
    pages = []
    def new_page(s): raise RuntimeError("Target page, context or browser has been closed\n[pid=1][err] noise")
    def close(s): pass
class Ok:
    pages = []
    def new_page(s): s.pages.append(1)
class B:
    def launch_persistent_context(s, **k): return Dead() if k.get("channel") == "chrome" else Ok()
class P: chromium = B()
ns['time'].sleep = lambda _: None
c = ns['launch'](P(), ns['Path']('/x'), ['chrome', None])
print(type(c).__name__, len(c.pages))
"#;
        let script = concat!(env!("CARGO_MANIFEST_DIR"), "/scripts/capture_login.py");
        let Ok(out) = Command::new("python3")
            .args(["-I", "-c", probe, script])
            .output()
        else {
            return; // no Python here
        };
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "Ok 1");
    }

    #[test]
    fn a_headless_launch_presents_a_normal_user_agent() {
        // The fake mirrors Playwright's real API: only a launched Browser has
        // `version`; BrowserType (what `pw.chromium` is) does not.
        let probe = r#"
import runpy, sys
ns = runpy.run_path(sys.argv[1])
seen = {}
class Browser:
    version = "141.0.7390.37"
    def close(s): pass
class C:
    pages = [1]
class BrowserType:
    def launch(s, **k): return Browser()
    def launch_persistent_context(s, **k): seen.update(k); return C()
class P: chromium = BrowserType()
assert not hasattr(P.chromium, 'version')
ns['launch'](P(), ns['Path']('/x'), ['chromium'], headless=True)
ua = seen['user_agent']
print('Headless' not in ua, ua.startswith('Mozilla/5.0 (') and 'Chrome/141.0.7390.37 Safari' in ua, seen['locale'])
seen.clear()
ns['launch'](P(), ns['Path']('/x'), [None], headless=False)
print('user_agent' in seen)
"#;
        let script = concat!(env!("CARGO_MANIFEST_DIR"), "/scripts/capture_login.py");
        let Ok(out) = Command::new("python3")
            .args(["-I", "-c", probe, script])
            .output()
        else {
            return; // no Python here
        };
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            "True True en-US\nFalse"
        );
    }

    #[test]
    fn session_status_rejects_the_wrong_kind_of_path_and_empty_profiles() {
        let dir = temp_dir("session-status-dir");
        let d = dir.to_string_lossy().into_owned();
        assert_eq!(
            session_status(SessionKind::Dir, Some(&d), "", 0).state,
            "invalid"
        );
        std::fs::write(dir.join("f"), "x").unwrap();
        assert_eq!(
            session_status(SessionKind::Dir, Some(&d), "", 0).state,
            "ok"
        );
        assert_eq!(
            session_status(SessionKind::Cookies, Some(&d), "", 0).state,
            "invalid"
        );
    }
}
