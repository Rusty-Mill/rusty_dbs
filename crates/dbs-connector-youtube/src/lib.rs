//! YouTube connector: backs up your account's lists (Watch Later,
//! Liked, ...) (issue #98). Mirrors `dbs.connectors.youtube` in
//! baileyrd/Daily-Backup-System.
//!
//! YouTube exposes your private lists (watch history, the `WL` Watch
//! Later playlist, the `LL` Liked playlist, and every playlist you
//! own) only to your logged-in session. This connector shells out to
//! the `yt-dlp` binary with your cookies to do a *flat* extraction of
//! each list — fast metadata only, no media download. Only the
//! catalog (id, title, url, channel, duration) is stored, with the
//! video URL kept as a `MediaRef`.
//!
//! **Opt-in media**: only when the source's `store_media` is on (and the
//! engine supplies a `download_dir`) is each *new* video also pulled
//! with `yt-dlp` into `<download_dir>/<video_id>.<ext>`, capped at the
//! source's `max_media_mb` (`--max-filesize`, re-checked on disk). A
//! downloaded file replaces the watch-URL `MediaRef` with its local
//! path; a failed or over-cap download is logged and keeps the URL. The
//! default (`store_media = false`) never spawns a download.
//!
//! **Subprocess, not a library call**, same pattern as `vimeo` (#94)
//! and `udemy` (#95): `yt-dlp --dump-single-json --flat-playlist`
//! mirrors the reference's `yt_dlp.YoutubeDL(...).extract_info(url,
//! download=False)` call exactly — one JSON object with a top-level
//! `title` and an `entries` array. There's no per-item progress to
//! stream during a flat extraction (unlike a real video download), so
//! [`dbs_connector_support::run_with_watchdog`] here is a plain
//! wall-clock deadline on the whole extraction (`heartbeat: None`),
//! matching the reference's own `run_with_watchdog(..., timeout=...)`
//! call, which likewise passes no heartbeat.
//!
//! Like `reddit`/`skool` this is a **full-enumeration** source: no
//! server-side `since` filter, so every run is full and a single
//! [`ReconcileMarker`][dbs_core::ReconcileMarker] lets the engine
//! soft-delete anything removed from a list — unless a list failed to
//! load, in which case the whole run's marker is withheld (the same
//! "one bad group taints the sweep" shape as `skool`'s per-community
//! partial enumeration). A video can live in several lists at once,
//! so `external_id` is namespaced by list (`"<list>:<video_id>"`) —
//! the same video in Watch Later and Liked stays two distinct,
//! independently-tracked items; the *same* video listed twice
//! *within* one list keeps only its first occurrence.
//!
//! Auth is a **path-valued secret**, `YOUTUBE_COOKIES_FILE` (a
//! Netscape cookies.txt), or `cookies_from_browser` in config to read
//! cookies straight from a local browser profile instead (no secret
//! needed).
//!
//! Unlike `reddit`/`skool`/`vimeo`/`udemy`, **acquisition here is not
//! blocked** — no Playwright browser is needed at all
//! (`wants_managed_http = false`, matching the reference), so this
//! connector's `fetch()` is fully implemented and exercised end to
//! end against a fake `yt-dlp` script on disk, the same pattern
//! `dbs-connector-vimeo`/`dbs-connector-udemy` already use.

use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use dbs_connector_support::{run_with_watchdog, step_fetch, EventQueue, Step, WatchdogError};
use dbs_core::export_profile::ExportProfile;
use dbs_core::{
    AuthCapture, BackupItem, Capabilities, Checkpoint, Connector, ConnectorError, Cursor,
    FetchEvent, ItemKind, MediaRef, ReconcileMarker, RunContext,
};
use serde_json::Value;

/// The Watch Later list's `(label, url)`.
pub const WATCH_LATER: (&str, &str) = ("watch-later", "https://www.youtube.com/playlist?list=WL");
/// The Liked list's `(label, url)`.
pub const LIKED: (&str, &str) = ("liked", "https://www.youtube.com/playlist?list=LL");
const HISTORY: (&str, &str) = ("watch-history", ":ythistory");

const ENTRY_FIELDS: &[&str] = &[
    "id",
    "title",
    "url",
    "duration",
    "channel",
    "channel_id",
    "uploader",
    "view_count",
    "live_status",
];

#[derive(Debug, Clone)]
pub struct YouTubeConfig {
    pub watch_later: bool,
    pub liked: bool,
    /// Huge and timestamp-less via this route; opt-in.
    pub history: bool,
    pub playlists: bool,
    pub max_history: u32,
    /// Abandon a list extraction after this many seconds; the run
    /// continues with the list marked failed. 0 = no cap.
    pub extract_timeout: u64,
    /// Abandon one video download after this many seconds (retried next
    /// run). Only used when `store_media` is on. 0 = no cap.
    pub download_timeout: u64,
    pub cookies_file_env: String,
    pub cookies_from_browser: Option<String>,
}

impl Default for YouTubeConfig {
    fn default() -> Self {
        Self {
            watch_later: true,
            liked: true,
            history: false,
            playlists: true,
            max_history: 5000,
            extract_timeout: 600,
            download_timeout: 3600,
            cookies_file_env: "YOUTUBE_COOKIES_FILE".to_string(),
            cookies_from_browser: None,
        }
    }
}

pub struct YouTubeConnector {
    config: YouTubeConfig,
    yt_dlp_bin: String,
    secret_keys: Vec<String>,
    item_kinds: Vec<ItemKind>,
    volatile_fields: Vec<String>,
    pip_requirements: Vec<String>,
    runtime_imports: Vec<String>,
    auth_capture: AuthCapture,
}

impl YouTubeConnector {
    pub fn new(config: YouTubeConfig) -> Self {
        Self {
            config,
            yt_dlp_bin: "yt-dlp".to_string(),
            secret_keys: vec!["YOUTUBE_COOKIES_FILE".to_string()],
            item_kinds: vec![ItemKind {
                name: "video".to_string(),
                display_name: "Video".to_string(),
                description: String::new(),
            }],
            // The capture timestamp churns every run, and view_count
            // drifts constantly; strip both before hashing so a video
            // never spawns revisions for them alone.
            volatile_fields: vec!["captured_at".to_string(), "view_count".to_string()],
            pip_requirements: vec![
                "yt-dlp[default]>=2026.1.29".to_string(),
                "nodejs-wheel>=22".to_string(),
            ],
            runtime_imports: vec!["yt_dlp".to_string()],
            auth_capture: AuthCapture {
                kind: "browser_cookies".to_string(),
                secret_key: "YOUTUBE_COOKIES_FILE".to_string(),
                login_url: "https://www.youtube.com/".to_string(),
                label: "YouTube login".to_string(),
                target_dir_option: String::new(),
                target_path: String::new(),
                per_source: true,
                // Set only when signed in, so a refused or abandoned sign-in
                // cannot replace a working cookie file.
                login_cookie: "SAPISID".to_string(),
            },
        }
    }

    /// Overrides the `yt-dlp` binary name/path (default `"yt-dlp"`)
    /// — for tests to point at a fake script on disk.
    pub fn with_yt_dlp_bin(mut self, bin: impl Into<String>) -> Self {
        self.yt_dlp_bin = bin.into();
        self
    }

    /// Runs `yt-dlp --dump-single-json` against `source_url` and
    /// parses the resulting single JSON object. A wall-clock deadline
    /// (no heartbeat — there's no per-item progress to stream during
    /// a flat extraction) via `run_with_watchdog`, matching the
    /// reference's own timeout-only `run_with_watchdog` call.
    fn run_ytdlp_json(
        &self,
        description: &str,
        source_url: &str,
        playlist_end: Option<u32>,
        cookiefile: Option<&str>,
    ) -> Result<Value, String> {
        let mut cmd = Command::new(&self.yt_dlp_bin);
        cmd.arg("--quiet")
            .arg("--no-warnings")
            .arg("--skip-download")
            .arg("--flat-playlist")
            .arg("--ignore-errors") // deleted/private videos inside lists
            .arg("--socket-timeout")
            .arg("30")
            .arg("--dump-single-json");
        if let Some(end) = playlist_end {
            cmd.arg("--playlist-end").arg(end.to_string());
        }
        if let Some(cf) = cookiefile {
            cmd.arg("--cookies").arg(cf);
        }
        if let Some(cb) = &self.config.cookies_from_browser {
            cmd.arg("--cookies-from-browser").arg(cb);
        }
        cmd.arg(source_url);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let child = dbs_connector_support::spawn_retrying_busy(&mut cmd)
            .map_err(|e| format!("failed to launch yt-dlp: {e}"))?;
        let timeout = Duration::from_secs(self.config.extract_timeout);
        let result =
            run_with_watchdog(move || child.wait_with_output(), timeout, description, None);
        let output = match result {
            Ok(o) => o,
            Err(WatchdogError::Timeout(t)) => return Err(t.to_string()),
            Err(WatchdogError::Inner(e)) => return Err(e.to_string()),
            Err(WatchdogError::WorkerPanicked) => return Err("worker thread panicked".to_string()),
        };
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(format!(
                "yt-dlp exited with {}: {}",
                output.status,
                stderr.trim()
            ));
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        serde_json::from_str(stdout.trim()).map_err(|e| format!("invalid JSON output: {e}"))
    }

    /// One list's (title, non-null entries), from a flat extraction:
    /// metadata only (`id`, `title`, `channel`, ...), no media. Also used
    /// by the knowledge pipeline's YouTube source (`dbs-pipeline`, #1667).
    ///
    /// # Errors
    /// yt-dlp could not run, failed, timed out, or printed bad JSON.
    pub fn dump_list(
        &self,
        label: &str,
        source_url: &str,
        playlist_end: Option<u32>,
        cookiefile: Option<&str>,
    ) -> Result<(Option<String>, Vec<Value>), String> {
        let info = self.run_ytdlp_json(
            &format!("youtube list {label}"),
            source_url,
            playlist_end,
            cookiefile,
        )?;
        let entries = info
            .get("entries")
            .and_then(|v| v.as_array())
            .map(|a| a.iter().filter(|e| !e.is_null()).cloned().collect())
            .unwrap_or_default();
        let title = info
            .get("title")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        Ok((title, entries))
    }

    /// `(label, url)` for each playlist the account owns. `None`
    /// means discovery itself *failed* (as opposed to "the account
    /// has no playlists") — the caller must treat the run as a
    /// partial enumeration.
    fn discover_playlists(&self, cookiefile: Option<&str>) -> Option<Vec<(String, String)>> {
        let info = match self.run_ytdlp_json(
            "youtube playlist discovery",
            "https://www.youtube.com/feed/playlists",
            None,
            cookiefile,
        ) {
            Ok(i) => i,
            Err(msg) => {
                eprintln!("youtube: could not list playlists: {msg}");
                return None;
            }
        };
        let entries = info
            .get("entries")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let mut out = Vec::new();
        for e in &entries {
            if e.is_null() {
                continue;
            }
            let pid = e.get("id").and_then(|v| v.as_str());
            let url = e
                .get("url")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| pid.map(|p| format!("https://www.youtube.com/playlist?list={p}")));
            if let Some(u) = url {
                let title = e
                    .get("title")
                    .and_then(|v| v.as_str())
                    .or(pid)
                    .unwrap_or("");
                out.push((format!("playlist:{title}"), u));
            }
        }
        Some(out)
    }

    /// Downloads the item's video and, on success, points its media at
    /// the local file. Best-effort: failure keeps the watch-URL media.
    fn attach_download(&self, dl: &MediaDownload, item: &mut BackupItem, cookiefile: Option<&str>) {
        let (Some(url), Some(vid)) = (item.url.clone(), video_id_of(item)) else {
            return;
        };
        let Some(path) = self.download_video(dl, &vid, &url, cookiefile) else {
            return;
        };
        item.media = vec![MediaRef {
            url: path.to_string_lossy().into_owned(),
            kind: "video".to_string(),
            filename: path.file_name().map(|n| n.to_string_lossy().into_owned()),
            mime: None,
            data: None,
        }];
    }

    /// Downloads `url` to `<dl.dir>/<vid>.<ext>` within `dl.max_bytes`,
    /// reusing a complete earlier download. `None` on any failure.
    ///
    /// yt-dlp works in a private scratch folder (so partial and
    /// per-format files can never be mistaken for, or outlive, a
    /// finished download); only the final file is moved into place.
    fn download_video(
        &self,
        dl: &MediaDownload,
        vid: &str,
        url: &str,
        cookiefile: Option<&str>,
    ) -> Option<PathBuf> {
        if let Some(existing) = dl.existing(vid) {
            return Some(existing);
        }
        let scratch = dl.dir.join(format!(".part-{vid}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&scratch);
        if let Err(e) = std::fs::create_dir_all(&scratch) {
            eprintln!("youtube: download of {vid} failed: {e}");
            return None;
        }
        let result = self.download_into(dl, vid, url, cookiefile, &scratch);
        let _ = std::fs::remove_dir_all(&scratch);
        result
    }

    fn download_into(
        &self,
        dl: &MediaDownload,
        vid: &str,
        url: &str,
        cookiefile: Option<&str>,
        scratch: &Path,
    ) -> Option<PathBuf> {
        let mut cmd = Command::new(&self.yt_dlp_bin);
        cmd.arg("--quiet")
            .arg("--no-warnings")
            .arg("--no-playlist")
            .arg("--no-simulate")
            .arg("--print")
            .arg("after_move:filepath")
            .arg("--socket-timeout")
            .arg("30")
            .arg("--retries")
            .arg("10")
            .arg("--merge-output-format")
            .arg("mp4")
            .arg("-o")
            .arg(scratch.join(format!("{vid}.%(ext)s")));
        if dl.max_bytes > 0 {
            cmd.arg("--max-filesize").arg(dl.max_bytes.to_string());
        }
        if let Some(cf) = cookiefile {
            cmd.arg("--cookies").arg(cf);
        }
        if let Some(cb) = &self.config.cookies_from_browser {
            cmd.arg("--cookies-from-browser").arg(cb);
        }
        cmd.arg(url);
        // stdout goes to a file, not a pipe: a lingering descendant
        // holding a pipe open could otherwise block reading it forever.
        let stdout_path = scratch.join("stdout.txt");
        let stdout_file = std::fs::File::create(&stdout_path)
            .map_err(|e| eprintln!("youtube: download of {vid} failed: {e}"))
            .ok()?;
        cmd.stdin(Stdio::null())
            .stdout(stdout_file)
            .stderr(Stdio::null());
        // Own process group, so a timeout (or exit) can take down every
        // descendant (ffmpeg, ...), not just yt-dlp.
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
        let mut child = match dbs_connector_support::spawn_retrying_busy(&mut cmd) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("youtube: download of {vid} failed to launch: {e}");
                return None;
            }
        };
        let stdout = match wait_or_kill(&mut child, self.config.download_timeout, &stdout_path)
            .and_then(|()| read_capped(&stdout_path))
        {
            Ok(s) => s,
            Err(why) => {
                eprintln!("youtube: download of {vid} failed: {why}");
                return None;
            }
        };
        // The reported path must be a plain file inside our scratch dir
        // and within the cap (`--max-filesize` only bites when the size
        // is known up front).
        let printed = PathBuf::from(stdout.lines().last()?.trim());
        let src = printed.canonicalize().ok()?;
        let plain_in_scratch = src.starts_with(scratch.canonicalize().ok()?)
            && dbs_connector_support::plain_file_len(&src).is_some();
        if !plain_in_scratch || !dl.within_cap(&src) {
            eprintln!("youtube: {vid} download missing or over max_media_mb; discarded");
            return None;
        }
        let ext = src.extension()?.to_string_lossy().into_owned();
        if !is_safe_ext(&ext) {
            return None;
        }
        let dest = dl.dir.join(format!("{vid}.{ext}"));
        // `rename` replaces a symlink at `dest` rather than following it.
        std::fs::rename(&src, &dest).ok()?;
        Some(dest)
    }

    /// Dumps one list and queues its items (deduplicated against every
    /// list seen so far) and, if it had any entries, its checkpoint. A
    /// list that fails to load is recorded in `progress.failed_lists`
    /// and skipped, so the run continues with the next list.
    fn process_list(
        &self,
        label: String,
        source_url: &str,
        playlist_end: Option<u32>,
        run: &RunOpts<'_>,
        out: &mut EventQueue,
        progress: &mut ListProgress,
    ) {
        match self.dump_list(&label, source_url, playlist_end, run.cookiefile) {
            Ok((title, entries)) => {
                let captured_at = dbs_core::iso_z(jiff::Timestamp::now());
                let last = entries.len().saturating_sub(1);
                for (i, e) in entries.iter().enumerate() {
                    let rec =
                        entry_record((i + 1) as u32, e, &label, title.as_deref(), &captured_at);
                    if let Some(mut item) = to_item(&label, &rec) {
                        if progress.live_ids.contains(item.external_id()) {
                            eprintln!("youtube: skipping duplicate entry {}", item.external_id());
                        } else {
                            if let Some(dl) = run.download {
                                self.attach_download(dl, &mut item, run.cookiefile);
                            }
                            progress.live_ids.insert(item.external_id().to_string());
                            out.push_back(Ok(FetchEvent::Item(item)));
                        }
                    }
                    if i == last && !entries.is_empty() {
                        progress.seen_lists += 1;
                        out.push_back(Ok(FetchEvent::Checkpoint(Checkpoint {
                            cursor: Cursor {
                                value: serde_json::json!({"lists_done": progress.seen_lists}),
                            },
                            note: format!("after list {label}"),
                        })));
                    }
                }
            }
            Err(msg) => {
                eprintln!("youtube: {label} not accessible: {msg}");
                progress.failed_lists.push(label);
            }
        }
    }
}

/// Per-run inputs shared by every list: auth and the opt-in download.
struct RunOpts<'a> {
    cookiefile: Option<&'a str>,
    download: Option<&'a MediaDownload>,
}

/// Where and how large a video download may be; present only when the
/// source opted in with `store_media`.
struct MediaDownload {
    dir: PathBuf,
    /// Per-file cap in bytes; 0 = no cap.
    max_bytes: u64,
}

impl MediaDownload {
    /// A non-empty regular file (never a symlink) within the cap.
    fn within_cap(&self, path: &Path) -> bool {
        dbs_connector_support::plain_file_len(path)
            .is_some_and(|n| self.max_bytes == 0 || n <= self.max_bytes)
    }

    /// A finished earlier download of `vid`: exactly `<vid>.<ext>`, so
    /// never a `<vid>.f137.mp4` component, `.part` or sidecar file.
    fn existing(&self, vid: &str) -> Option<PathBuf> {
        std::fs::read_dir(&self.dir)
            .ok()?
            .filter_map(Result::ok)
            .map(|e| e.path())
            .find(|p| {
                let name = p
                    .file_name()
                    .map(|n| n.to_string_lossy())
                    .unwrap_or_default();
                name.strip_prefix(&format!("{vid}."))
                    .is_some_and(|ext| is_safe_ext(ext) && !["part", "ytdl", "temp"].contains(&ext))
                    && self.within_cap(p)
            })
    }
}

fn is_safe_ext(ext: &str) -> bool {
    !ext.is_empty() && ext.len() <= 8 && ext.chars().all(|c| c.is_ascii_alphanumeric())
}

/// Most stdout a download may print (it only prints one path).
const STDOUT_CAP: u64 = 64 * 1024;

/// Waits for `child` up to `timeout_secs` (0 = forever); on expiry kills
/// and reaps it. `Ok` only on a successful exit.
fn wait_or_kill(
    child: &mut std::process::Child,
    timeout_secs: u64,
    stdout_path: &Path,
) -> Result<(), String> {
    let deadline =
        (timeout_secs > 0).then(|| std::time::Instant::now() + Duration::from_secs(timeout_secs));
    let pgid = child.id();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if deadline.is_some_and(|d| std::time::Instant::now() >= d) => {
                let _ = kill_group(pgid);
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("timed out after {timeout_secs}s"));
            }
            Ok(None) if std::fs::metadata(stdout_path).is_ok_and(|m| m.len() > STDOUT_CAP) => {
                let _ = kill_group(pgid);
                let _ = child.kill();
                let _ = child.wait();
                return Err("runaway stdout".to_string());
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => return Err(e.to_string()),
        }
    };
    // Whatever the outcome, no descendant may keep writing afterwards;
    // if we can't guarantee that, the download is not published.
    kill_group(pgid)?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("yt-dlp exited with {status}"))
    }
}

/// SIGKILLs the process group led by `pgid` (set up by `process_group(0)`).
/// A non-zero `kill` exit just means the group is already empty; only a
/// failure to run `kill` at all is an error (containment unproven).
///
/// Residual: the leader is reaped (`try_wait`) before this runs, so with
/// no surviving descendants the id could in theory be reused first. That
/// needs a full PID wrap within milliseconds; avoiding it would need
/// `waitid(WNOWAIT)`, i.e. `unsafe` and a `libc` dependency.
#[cfg(unix)]
fn kill_group(pgid: u32) -> Result<(), String> {
    Command::new("kill")
        .arg("-KILL")
        .arg("--")
        .arg(format!("-{pgid}"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|_| ())
        .map_err(|e| format!("cannot terminate download process group: {e}"))
}

#[cfg(not(unix))]
fn kill_group(_pgid: u32) -> Result<(), String> {
    Ok(())
}

/// The printed-path file, read at most `STDOUT_CAP` bytes.
fn read_capped(path: &Path) -> Result<String, String> {
    use std::io::Read;
    let mut buf = Vec::new();
    std::fs::File::open(path)
        .and_then(|f| f.take(STDOUT_CAP).read_to_end(&mut buf))
        .map_err(|e| e.to_string())?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// The bare video id of a `<list>:<id>` item, if it is safe as a file
/// name (yt-dlp ids are `[A-Za-z0-9_-]`).
fn video_id_of(item: &BackupItem) -> Option<String> {
    let id = item.external_id().split_once(':')?.1;
    (!id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'))
    .then(|| id.to_string())
}

/// Run-wide state carried across lists by [`YouTubeConnector::process_list`].
#[derive(Debug, Default)]
struct ListProgress {
    /// Every item id yielded so far, for dedup and the reconcile marker.
    live_ids: HashSet<String>,
    /// Labels of lists that failed to load (partial enumeration).
    failed_lists: Vec<String>,
    /// Lists that yielded at least one entry, for the checkpoint cursor.
    seen_lists: u32,
}

fn entry_record(
    position: u32,
    e: &Value,
    list_label: &str,
    list_title: Option<&str>,
    captured_at: &str,
) -> Value {
    let mut rec = serde_json::Map::new();
    rec.insert("position".to_string(), Value::Number(position.into()));
    for f in ENTRY_FIELDS {
        let v = e.get(*f).cloned().unwrap_or(Value::Null);
        let key = if *f == "duration" {
            "duration_seconds"
        } else {
            f
        };
        rec.insert(key.to_string(), v);
    }
    let has_url = rec
        .get("url")
        .and_then(|v| v.as_str())
        .is_some_and(|s| !s.is_empty());
    if !has_url {
        if let Some(id) = rec
            .get("id")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
        {
            rec.insert(
                "url".to_string(),
                Value::String(format!("https://www.youtube.com/watch?v={id}")),
            );
        }
    }
    rec.insert(
        "list_label".to_string(),
        Value::String(list_label.to_string()),
    );
    rec.insert(
        "list_title".to_string(),
        list_title.map(Value::from).unwrap_or(Value::Null),
    );
    rec.insert(
        "captured_at".to_string(),
        Value::String(captured_at.to_string()),
    );
    Value::Object(rec)
}

fn to_item(list_label: &str, raw: &Value) -> Option<BackupItem> {
    let vid = raw
        .get("id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let url = raw
        .get("url")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("https://www.youtube.com/watch?v={vid}"));
    let tags: Vec<String> = [
        Some(list_label),
        raw.get("channel").and_then(|v| v.as_str()),
    ]
    .into_iter()
    .flatten()
    .filter(|s| !s.is_empty())
    .map(str::to_string)
    .collect();
    let mut item = BackupItem::new(format!("{list_label}:{vid}"), "video", raw.clone()).ok()?;
    item.title = raw
        .get("title")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    item.url = Some(url.clone());
    item.tags = tags;
    item.media = vec![MediaRef {
        url,
        kind: "video".to_string(),
        filename: None,
        mime: None,
        data: None,
    }];
    Some(item)
}

fn bool_option(
    options: &std::collections::HashMap<String, Value>,
    key: &str,
) -> Result<Option<bool>, ConnectorError> {
    let Some(v) = options.get(key) else {
        return Ok(None);
    };
    v.as_bool().map(Some).ok_or_else(|| {
        ConnectorError::Config(format!("sources.<name>.{key} must be a bool, got {v}"))
    })
}

fn string_option(
    options: &std::collections::HashMap<String, Value>,
    key: &str,
) -> Result<Option<String>, ConnectorError> {
    let Some(v) = options.get(key) else {
        return Ok(None);
    };
    v.as_str().map(str::to_string).map(Some).ok_or_else(|| {
        ConnectorError::Config(format!("sources.<name>.{key} must be a string, got {v}"))
    })
}

fn u64_option(
    options: &std::collections::HashMap<String, Value>,
    key: &str,
) -> Result<Option<u64>, ConnectorError> {
    let Some(v) = options.get(key) else {
        return Ok(None);
    };
    v.as_u64().map(Some).ok_or_else(|| {
        ConnectorError::Config(format!(
            "sources.<name>.{key} must be a non-negative integer, got {v}"
        ))
    })
}

fn min_u32_option(
    options: &std::collections::HashMap<String, Value>,
    key: &str,
    min: u32,
) -> Result<Option<u32>, ConnectorError> {
    let Some(v) = options.get(key) else {
        return Ok(None);
    };
    let n = v.as_u64().ok_or_else(|| {
        ConnectorError::Config(format!(
            "sources.<name>.{key} must be a positive integer, got {v}"
        ))
    })?;
    if n < min as u64 {
        return Err(ConnectorError::Config(format!(
            "sources.<name>.{key} must be >= {min}, got {n}"
        )));
    }
    u32::try_from(n)
        .map(Some)
        .map_err(|_| ConnectorError::Config(format!("sources.<name>.{key} is too large, got {n}")))
}

impl Connector for YouTubeConnector {
    fn type_name(&self) -> &str {
        "youtube"
    }

    fn display_name(&self) -> &str {
        "YouTube (lists)"
    }

    fn description(&self) -> &str {
        "Your YouTube lists (Watch Later, Liked, history, playlists) via yt-dlp."
    }

    fn docs_url(&self) -> &str {
        "https://github.com/baileyrd/tubeyou"
    }

    fn setup_hint(&self) -> &str {
        "Google usually blocks sign-in in the capture browser. Easiest: set \
         cookies_from_browser (e.g. vivaldi, chrome, firefox, edge) to use your logged-in \
         browser's cookies — no login capture needed."
    }

    fn secret_keys(&self) -> &[String] {
        &self.secret_keys
    }

    fn wants_managed_http(&self) -> bool {
        false
    }

    fn volatile_fields(&self) -> &[String] {
        &self.volatile_fields
    }

    fn item_kinds(&self) -> &[ItemKind] {
        &self.item_kinds
    }

    fn pip_requirements(&self) -> &[String] {
        &self.pip_requirements
    }

    fn runtime_imports(&self) -> &[String] {
        &self.runtime_imports
    }

    fn auth_capture(&self) -> Option<&AuthCapture> {
        Some(&self.auth_capture)
    }

    fn export_profile(&self) -> Option<ExportProfile> {
        // tags holds [list_label, channel]; naming the channel
        // explicitly stops a channel page from merging with a
        // same-named playlist page.
        Some(ExportProfile {
            group_by: vec!["channel".to_string()],
            ..Default::default()
        })
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            supports_incremental: false, // no server-side delta -> every run is full
            supports_full_enumeration: true, // enables the soft-delete reconcile sweep
            supports_native_deletes: false, // removals from a list detected via reconcile
            produces_media: true,
            media_inline: false,
            items_mutable: true,
            requires_auth: true,
            supports_rate_limit_backoff: false,
            paginated: true,
            concurrency: "serial".to_string(), // yt-dlp extraction is resource-heavy
            ..Capabilities::default()
        }
    }

    fn config_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "watch_later": {
                    "type": "boolean",
                    "default": true,
                    "description": "Back up the Watch Later (WL) playlist."
                },
                "liked": {
                    "type": "boolean",
                    "default": true,
                    "description": "Back up the Liked (LL) playlist."
                },
                "history": {
                    "type": "boolean",
                    "default": false,
                    "description": "Back up watch history. Huge and has no timestamps via this route, so it's opt-in."
                },
                "playlists": {
                    "type": "boolean",
                    "default": true,
                    "description": "Discover and back up every playlist you own."
                },
                "max_history": {
                    "type": "integer",
                    "minimum": 1,
                    "default": 5000,
                    "description": "Cap on how many watch history entries to fetch, most recent first."
                },
                "extract_timeout": {
                    "type": "integer",
                    "minimum": 0,
                    "default": 600,
                    "description": "Abandon a list extraction after this many seconds; the run continues with the list marked failed. 0 = no cap."
                },
                "download_timeout": {
                    "type": "integer",
                    "minimum": 0,
                    "default": 3600,
                    "description": "With store_media on, abandon one video download after this many seconds (retried next run). 0 = no cap."
                },
                "cookies_from_browser": {
                    "type": "string",
                    "default": null,
                    "description": "Read cookies directly from a local browser profile (e.g. \"chrome\", \"firefox\", \"vivaldi\", \"edge\") instead of a cookies file."
                }
            }
        })
    }

    fn configure(
        &mut self,
        options: &std::collections::HashMap<String, Value>,
    ) -> Result<(), ConnectorError> {
        if let Some(v) = bool_option(options, "watch_later")? {
            self.config.watch_later = v;
        }
        if let Some(v) = bool_option(options, "liked")? {
            self.config.liked = v;
        }
        if let Some(v) = bool_option(options, "history")? {
            self.config.history = v;
        }
        if let Some(v) = bool_option(options, "playlists")? {
            self.config.playlists = v;
        }
        if let Some(v) = min_u32_option(options, "max_history", 1)? {
            self.config.max_history = v;
        }
        if let Some(v) = u64_option(options, "extract_timeout")? {
            self.config.extract_timeout = v;
        }
        if let Some(v) = u64_option(options, "download_timeout")? {
            self.config.download_timeout = v;
        }
        if let Some(v) = string_option(options, "cookies_from_browser")? {
            self.config.cookies_from_browser = Some(v);
        }
        Ok(())
    }

    fn fetch<'a>(
        &'a mut self,
        ctx: &'a RunContext,
    ) -> Box<dyn Iterator<Item = Result<FetchEvent, ConnectorError>> + 'a> {
        let mut out = Vec::new();

        if self.config.cookies_from_browser.is_none()
            && !self.secret_keys.contains(&self.config.cookies_file_env)
        {
            out.push(Err(ConnectorError::Config(format!(
                "cookies_file_env={:?} must be one of the declared secret_keys {:?}; set \
                 YOUTUBE_COOKIES_FILE in your .env, or set cookies_from_browser in the source \
                 config.",
                self.config.cookies_file_env, self.secret_keys
            ))));
            return Box::new(out.into_iter());
        }

        let cookiefile = if self.config.cookies_from_browser.is_none() {
            let path = match ctx.secrets.get(&self.config.cookies_file_env) {
                Ok(p) => p.to_string(),
                Err(e) => {
                    out.push(Err(e));
                    return Box::new(out.into_iter());
                }
            };
            if !std::path::Path::new(&path).exists() {
                out.push(Err(ConnectorError::Config(format!(
                    "YouTube cookies file {path} does not exist; export a Netscape \
                     cookies.txt from a logged-in browser, or set cookies_from_browser."
                ))));
                return Box::new(out.into_iter());
            }
            Some(path)
        } else {
            None
        };

        // Opt-in: downloads happen only with `store_media` and a folder.
        let download = match (ctx.store_media, ctx.download_dir.clone()) {
            (true, Some(dir)) => Some(MediaDownload {
                dir,
                max_bytes: ctx.max_media_bytes,
            }),
            (true, None) => {
                eprintln!("youtube: store_media is on but there is no download_dir; metadata only");
                None
            }
            (false, _) => None,
        };

        let mut targets: Vec<(String, String, Option<u32>)> = Vec::new();
        if self.config.history {
            targets.push((
                HISTORY.0.to_string(),
                HISTORY.1.to_string(),
                Some(self.config.max_history),
            ));
        }
        if self.config.watch_later {
            targets.push((WATCH_LATER.0.to_string(), WATCH_LATER.1.to_string(), None));
        }
        if self.config.liked {
            targets.push((LIKED.0.to_string(), LIKED.1.to_string(), None));
        }

        let mut pending: VecDeque<(String, String, Option<u32>)> = targets.into();
        let mut discover = self.config.playlists;
        let mut progress = ListProgress::default();
        let this = &*self;

        // One step = one list's yt-dlp dump (or the playlist discovery
        // call), so each list's items and checkpoint reach the host
        // before the next list is requested. Discovered playlists are
        // queued behind the fixed targets, preserving the original order.
        step_fetch(move |out| {
            if let Some((label, source_url, playlist_end)) = pending.pop_front() {
                this.process_list(
                    label,
                    &source_url,
                    playlist_end,
                    &RunOpts {
                        cookiefile: cookiefile.as_deref(),
                        download: download.as_ref(),
                    },
                    out,
                    &mut progress,
                );
                return Step::More;
            }
            if discover {
                discover = false;
                match this.discover_playlists(cookiefile.as_deref()) {
                    Some(discovered) => pending.extend(
                        discovered
                            .into_iter()
                            .map(|(label, url)| (label, url, None)),
                    ),
                    None => progress.failed_lists.push("playlists".to_string()),
                }
                return Step::More;
            }

            out.push_back(Ok(FetchEvent::Checkpoint(Checkpoint {
                cursor: Cursor {
                    value: serde_json::json!({"lists_done": progress.seen_lists}),
                },
                note: "final".to_string(),
            })));

            if !progress.failed_lists.is_empty() {
                // Partial enumeration: reconciling against incomplete data
                // would sweep everything the failed list(s) contain.
                eprintln!(
                    "youtube: {} list(s) failed to load ({}) — partial enumeration, deletion \
                     detection skipped this run",
                    progress.failed_lists.len(),
                    progress.failed_lists.join(", ")
                );
            } else {
                out.push_back(Ok(FetchEvent::ReconcileMarker(ReconcileMarker::new(
                    std::mem::take(&mut progress.live_ids),
                ))));
            }
            Step::Done
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dbs_core::Secrets;
    use std::collections::HashMap;
    use std::path::Path;

    fn ctx_with(cookies_secret: Option<&str>) -> RunContext {
        let mut store = HashMap::new();
        if let Some(c) = cookies_secret {
            store.insert("YOUTUBE_COOKIES_FILE".to_string(), c.to_string());
        }
        RunContext {
            source_id: 1,
            source_name: "youtube".to_string(),
            cursor: None,
            since: None,
            secrets: Secrets::new(store, vec!["YOUTUBE_COOKIES_FILE".to_string()]),
            run_id: 1,
            mode: "incremental".to_string(),
            full_refresh: false,
            limit: None,
            store_media: false,
            max_media_bytes: 0,
            download_dir: None,
            items_failed: 0,
            cancel: None,
            http: None,
        }
    }

    fn temp_dir(label: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "dbs-connector-youtube-test-{label}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    // `#!/bin/sh` only: every Windows test uses a `.cmd` fake instead.
    #[cfg(not(windows))]
    fn write_fake_yt_dlp(dir: &Path, name: &str, body: &str) -> std::path::PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        path
    }

    // Unix-only: the fake yt-dlp scripts below rely on `#!/bin/sh` shebang
    // execution, a Unix kernel `exec()` feature Windows lacks. The
    // production subprocess-launching code this exercises is fully
    // cross-platform.
    #[cfg(unix)]
    /// A fake `yt-dlp` that branches on a URL substring in its own
    /// arguments (mirroring the fake-executable-on-disk pattern
    /// `dbs-research`'s YouTube search and `dbs-connector-vimeo`
    /// already use) so one script can stand in for every list this
    /// connector fetches.
    fn branching_fake_yt_dlp(dir: &Path) -> std::path::PathBuf {
        write_fake_yt_dlp(
            dir,
            "fake-yt-dlp.sh",
            r#"args="$*"
case "$args" in
  *"list=WL"*)
    echo '{"title":"Watch Later","entries":[{"id":"v1","title":"Video One","channel":"Chan"}]}'
    ;;
  *"list=LL"*)
    echo '{"title":"Liked","entries":[{"id":"v2","title":"Video Two","channel":"Chan"}]}'
    ;;
  *"ythistory"*)
    echo '{"title":"History","entries":[{"id":"v3","title":"Video Three","channel":"Chan"}]}'
    ;;
  *"feed/playlists"*)
    echo '{"entries":[{"id":"PLxyz","title":"My Playlist"}]}'
    ;;
  *"list=PLxyz"*)
    echo '{"title":"My Playlist","entries":[{"id":"v4","title":"Video Four","channel":"Chan"}]}'
    ;;
  *)
    echo '{"entries":[]}'
    ;;
esac
exit 0"#,
        )
    }

    fn config_with_browser_cookies() -> YouTubeConfig {
        YouTubeConfig {
            cookies_from_browser: Some("chrome".to_string()),
            playlists: false,
            ..Default::default()
        }
    }

    fn events(
        iter: Box<dyn Iterator<Item = Result<FetchEvent, ConnectorError>> + '_>,
    ) -> Vec<Result<FetchEvent, ConnectorError>> {
        iter.collect()
    }

    #[test]
    fn fetch_without_cookies_declared_or_from_browser_is_a_config_error() {
        let mut connector = YouTubeConnector::new(YouTubeConfig {
            cookies_file_env: "SOME_OTHER_VAR".to_string(),
            ..Default::default()
        });
        let ctx = ctx_with(None);
        let result = events(connector.fetch(&ctx));
        assert_eq!(result.len(), 1);
        assert!(matches!(result[0], Err(ConnectorError::Config(_))));
    }

    #[test]
    fn fetch_with_cookies_file_env_but_missing_secret_is_an_auth_error() {
        let mut connector = YouTubeConnector::new(YouTubeConfig::default());
        let ctx = ctx_with(None);
        let result = events(connector.fetch(&ctx));
        assert_eq!(result.len(), 1);
        assert!(matches!(result[0], Err(ConnectorError::Auth(_))));
    }

    #[test]
    fn fetch_with_a_nonexistent_cookies_file_is_a_config_error() {
        let mut connector = YouTubeConnector::new(YouTubeConfig::default());
        let ctx = ctx_with(Some("/nonexistent/cookies.txt"));
        let result = events(connector.fetch(&ctx));
        assert_eq!(result.len(), 1);
        assert!(matches!(result[0], Err(ConnectorError::Config(_))));
    }

    // Unix-only: relies on the `#!/bin/sh` fake yt-dlp script above.
    #[cfg(unix)]
    #[test]
    fn full_fetch_yields_videos_from_watch_later_and_liked_and_a_reconcile_marker() {
        let dir = temp_dir("full-fetch");
        let fake = branching_fake_yt_dlp(&dir);
        let mut connector = YouTubeConnector::new(config_with_browser_cookies())
            .with_yt_dlp_bin(fake.to_string_lossy());
        let ctx = ctx_with(None);
        let evs: Vec<_> = events(connector.fetch(&ctx))
            .into_iter()
            .map(|r| r.unwrap())
            .collect();
        let items: Vec<_> = evs
            .iter()
            .filter_map(|e| match e {
                FetchEvent::Item(i) => Some(i),
                _ => None,
            })
            .collect();
        assert_eq!(items.len(), 2, "{evs:?}");
        assert!(items.iter().any(|i| i.external_id() == "watch-later:v1"));
        assert!(items.iter().any(|i| i.external_id() == "liked:v2"));

        let marker = evs.iter().find_map(|e| match e {
            FetchEvent::ReconcileMarker(m) => Some(m),
            _ => None,
        });
        assert!(marker.is_some(), "{evs:?}");
        let marker = marker.unwrap();
        assert!(marker.live_ids.contains("watch-later:v1") && marker.live_ids.contains("liked:v2"));
    }

    // Unix-only: relies on the `#!/bin/sh` fake yt-dlp script above.
    #[cfg(unix)]
    #[test]
    fn history_is_off_by_default_and_included_when_enabled() {
        let dir = temp_dir("history-off");
        let fake = branching_fake_yt_dlp(&dir);
        let mut connector = YouTubeConnector::new(config_with_browser_cookies())
            .with_yt_dlp_bin(fake.to_string_lossy());
        let ctx = ctx_with(None);
        let evs: Vec<_> = events(connector.fetch(&ctx))
            .into_iter()
            .map(|r| r.unwrap())
            .collect();
        assert!(!evs.iter().any(
            |e| matches!(e, FetchEvent::Item(i) if i.external_id().starts_with("watch-history:"))
        ));

        let config = YouTubeConfig {
            history: true,
            watch_later: false,
            liked: false,
            ..config_with_browser_cookies()
        };
        let mut connector2 = YouTubeConnector::new(config).with_yt_dlp_bin(fake.to_string_lossy());
        let evs2: Vec<_> = events(connector2.fetch(&ctx))
            .into_iter()
            .map(|r| r.unwrap())
            .collect();
        assert!(evs2
            .iter()
            .any(|e| matches!(e, FetchEvent::Item(i) if i.external_id() == "watch-history:v3")));
    }

    // Unix-only: relies on `#!/bin/sh` shebang execution of a fake yt-dlp script.
    #[cfg(unix)]
    #[test]
    fn a_failed_list_withholds_the_reconcile_marker_but_keeps_the_other_list() {
        let dir = temp_dir("failed-list");
        let fake = write_fake_yt_dlp(
            &dir,
            "fake-yt-dlp.sh",
            r#"case "$*" in
  *"list=WL"*) echo '{"title":"Watch Later","entries":[{"id":"v1","title":"Video One"}]}' ;;
  *"list=LL"*) echo "boom" >&2; exit 1 ;;
  *) echo '{"entries":[]}' ;;
esac
exit 0"#,
        );
        let mut connector = YouTubeConnector::new(config_with_browser_cookies())
            .with_yt_dlp_bin(fake.to_string_lossy());
        let ctx = ctx_with(None);
        let result = events(connector.fetch(&ctx));
        assert!(!result.iter().any(|r| r.is_err()), "{result:?}");
        let evs: Vec<_> = result.into_iter().map(|r| r.unwrap()).collect();
        assert!(
            !evs.iter()
                .any(|e| matches!(e, FetchEvent::ReconcileMarker(_))),
            "{evs:?}"
        );
        let items: Vec<_> = evs
            .iter()
            .filter(|e| matches!(e, FetchEvent::Item(_)))
            .collect();
        assert_eq!(items.len(), 1, "{evs:?}");
    }

    /// A fake `yt-dlp` whose playlist-discovery call fails (touching
    /// `marker` first, so a test can prove the fake really ran) and whose
    /// other calls return an empty list. A `.cmd` on Windows and a
    /// `#!/bin/sh` script elsewhere.
    fn failing_discovery_fake_yt_dlp(dir: &Path, marker: &Path) -> std::path::PathBuf {
        let marker = marker.display();
        #[cfg(windows)]
        {
            let path = dir.join("fake-yt-dlp.cmd");
            let body = format!(
                "@echo off
                 echo %* | findstr /C:\"feed/playlists\" >nul
                 if not errorlevel 1 (
                 echo called> \"{marker}\"
                 echo boom 1>&2
                 exit /b 1
                 )
                 echo {{\"entries\":[]}}
"
            );
            std::fs::write(&path, body).unwrap();
            path
        }
        #[cfg(not(windows))]
        {
            write_fake_yt_dlp(
                dir,
                "fake-yt-dlp.sh",
                &format!(
                    r#"case "$*" in
  *"feed/playlists"*) touch "{marker}"; echo "boom" >&2; exit 1 ;;
  *) echo '{{"entries":[]}}' ;;
esac
exit 0"#
                ),
            )
        }
    }

    #[test]
    fn playlist_discovery_failure_marks_playlists_as_failed_without_aborting() {
        let dir = temp_dir("discovery-failed");
        let marker = dir.join("discovery-called");
        let _ = std::fs::remove_file(&marker);
        let fake = failing_discovery_fake_yt_dlp(&dir, &marker);
        let config = YouTubeConfig {
            watch_later: false,
            liked: false,
            playlists: true,
            ..config_with_browser_cookies()
        };
        let mut connector = YouTubeConnector::new(config).with_yt_dlp_bin(fake.to_string_lossy());
        let ctx = ctx_with(None);
        let result = events(connector.fetch(&ctx));
        assert!(!result.iter().any(|r| r.is_err()), "{result:?}");
        let evs: Vec<_> = result.into_iter().map(|r| r.unwrap()).collect();
        assert!(!evs
            .iter()
            .any(|e| matches!(e, FetchEvent::ReconcileMarker(_))));
        // The fake really ran and failed discovery. Before, on Windows the
        // `#!/bin/sh` fake couldn't launch at all, which also looks like a
        // discovery failure, so the test passed without testing anything.
        assert!(
            marker.exists(),
            "the fake yt-dlp's discovery call never ran"
        );
    }

    // Unix-only: relies on the `#!/bin/sh` fake yt-dlp script above.
    #[cfg(unix)]
    #[test]
    fn playlist_discovery_finds_and_dumps_each_playlist() {
        let dir = temp_dir("discovery-ok");
        let fake = branching_fake_yt_dlp(&dir);
        let config = YouTubeConfig {
            watch_later: false,
            liked: false,
            playlists: true,
            ..config_with_browser_cookies()
        };
        let mut connector = YouTubeConnector::new(config).with_yt_dlp_bin(fake.to_string_lossy());
        let ctx = ctx_with(None);
        let evs: Vec<_> = events(connector.fetch(&ctx))
            .into_iter()
            .map(|r| r.unwrap())
            .collect();
        let items: Vec<_> = evs
            .iter()
            .filter_map(|e| match e {
                FetchEvent::Item(i) => Some(i),
                _ => None,
            })
            .collect();
        assert_eq!(items.len(), 1, "{evs:?}");
        assert_eq!(items[0].external_id(), "playlist:My Playlist:v4");
        assert!(evs
            .iter()
            .any(|e| matches!(e, FetchEvent::ReconcileMarker(_))));
    }

    // Unix-only: relies on `#!/bin/sh` shebang execution of a fake yt-dlp script.
    #[cfg(unix)]
    #[test]
    fn a_duplicate_video_within_one_list_keeps_only_the_first_occurrence() {
        let dir = temp_dir("dedup");
        let fake = write_fake_yt_dlp(
            &dir,
            "fake-yt-dlp.sh",
            r#"case "$*" in
  *"list=WL"*) echo '{"title":"Watch Later","entries":[{"id":"v1","title":"First"},{"id":"v1","title":"Second"}]}' ;;
  *) echo '{"entries":[]}' ;;
esac
exit 0"#,
        );
        let config = YouTubeConfig {
            liked: false,
            ..config_with_browser_cookies()
        };
        let mut connector = YouTubeConnector::new(config).with_yt_dlp_bin(fake.to_string_lossy());
        let ctx = ctx_with(None);
        let evs: Vec<_> = events(connector.fetch(&ctx))
            .into_iter()
            .map(|r| r.unwrap())
            .collect();
        let items: Vec<_> = evs
            .iter()
            .filter_map(|e| match e {
                FetchEvent::Item(i) => Some(i),
                _ => None,
            })
            .collect();
        assert_eq!(items.len(), 1, "{evs:?}");
        assert_eq!(items[0].title.as_deref(), Some("First"));
    }

    /// A fake `yt-dlp` that serves Watch Later and Liked, and touches
    /// `marker` when asked for Liked. A `.cmd` on Windows and a `#!/bin/sh`
    /// script elsewhere, so the laziness test below runs on both.
    fn marker_fake_yt_dlp(dir: &Path, marker: &Path) -> std::path::PathBuf {
        let marker = marker.display();
        #[cfg(windows)]
        {
            let path = dir.join("fake-yt-dlp.cmd");
            let body = format!(
                "@echo off\r\n\
                 echo %* | findstr /C:\"list=LL\" >nul\r\n\
                 if not errorlevel 1 (\r\n\
                 echo called> \"{marker}\"\r\n\
                 echo {{\"title\":\"Liked\",\"entries\":[{{\"id\":\"v2\",\"title\":\"Two\"}}]}}\r\n\
                 exit /b 0\r\n\
                 )\r\n\
                 echo %* | findstr /C:\"list=WL\" >nul\r\n\
                 if not errorlevel 1 (\r\n\
                 echo {{\"title\":\"Watch Later\",\"entries\":[{{\"id\":\"v1\",\"title\":\"One\"}}]}}\r\n\
                 exit /b 0\r\n\
                 )\r\n\
                 echo {{\"entries\":[]}}\r\n"
            );
            std::fs::write(&path, body).unwrap();
            path
        }
        #[cfg(not(windows))]
        {
            write_fake_yt_dlp(
                dir,
                "fake-yt-dlp.sh",
                &format!(
                    r#"case "$*" in
  *"list=LL"*) touch "{marker}"; echo '{{"title":"Liked","entries":[{{"id":"v2","title":"Two"}}]}}' ;;
  *"list=WL"*) echo '{{"title":"Watch Later","entries":[{{"id":"v1","title":"One"}}]}}' ;;
  *) echo '{{"entries":[]}}' ;;
esac
exit 0"#
                ),
            )
        }
    }

    #[test]
    fn fetch_dumps_the_next_list_only_after_the_previous_lists_events_are_consumed() {
        let dir = temp_dir("lazy");
        let marker = dir.join("liked-dumped");
        let _ = std::fs::remove_file(&marker);
        let fake = marker_fake_yt_dlp(&dir, &marker);
        let mut connector = YouTubeConnector::new(config_with_browser_cookies())
            .with_yt_dlp_bin(fake.to_string_lossy());
        let ctx = ctx_with(None);
        let mut iter = connector.fetch(&ctx);

        match iter.next() {
            Some(Ok(FetchEvent::Item(i))) => assert_eq!(i.external_id(), "watch-later:v1"),
            other => panic!("expected Watch Later's item first, got {other:?}"),
        }
        assert!(
            !marker.exists(),
            "Liked was dumped before Watch Later's events were consumed"
        );

        let rest: Vec<FetchEvent> = iter.map(|r| r.unwrap()).collect();
        assert!(marker.exists(), "draining the iterator dumps Liked");
        assert!(rest
            .iter()
            .any(|e| matches!(e, FetchEvent::Item(i) if i.external_id() == "liked:v2")));
        assert!(rest
            .iter()
            .any(|e| matches!(e, FetchEvent::ReconcileMarker(_))));
    }

    #[test]
    fn entry_record_falls_back_to_a_generated_watch_url_when_missing() {
        let e = serde_json::json!({"id": "abc123", "title": "T"});
        let rec = entry_record(1, &e, "watch-later", None, "2024-06-01T00:00:00Z");
        assert_eq!(rec["url"], "https://www.youtube.com/watch?v=abc123");
    }

    #[test]
    fn entry_record_maps_duration_to_duration_seconds() {
        let e = serde_json::json!({"id": "abc", "duration": 125});
        let rec = entry_record(1, &e, "liked", None, "2024-06-01T00:00:00Z");
        assert_eq!(rec["duration_seconds"], 125);
        assert!(rec.get("duration").is_none());
    }

    #[test]
    fn to_item_namespaces_the_external_id_by_list() {
        let raw = serde_json::json!({"id": "vid1", "title": "A Video", "channel": "Chan"});
        let item = to_item("liked", &raw).unwrap();
        assert_eq!(item.external_id(), "liked:vid1");
        assert_eq!(item.tags, vec!["liked".to_string(), "Chan".to_string()]);
        assert_eq!(item.media[0].kind, "video");
    }

    #[test]
    fn to_item_rejects_a_record_with_no_id() {
        let raw = serde_json::json!({"title": "orphan"});
        assert!(to_item("liked", &raw).is_none());
    }

    #[test]
    fn connector_metadata_matches_the_reference() {
        let connector = YouTubeConnector::new(YouTubeConfig::default());
        assert_eq!(connector.type_name(), "youtube");
        assert_eq!(
            connector.secret_keys(),
            &["YOUTUBE_COOKIES_FILE".to_string()]
        );
        assert!(!connector.wants_managed_http());
        assert_eq!(connector.item_kinds().len(), 1);
        assert!(connector.capabilities().requires_auth);
        assert!(!connector.capabilities().supports_incremental);
        assert!(connector.capabilities().supports_full_enumeration);
        assert_eq!(connector.capabilities().concurrency, "serial");
        assert_eq!(
            connector.volatile_fields(),
            &["captured_at".to_string(), "view_count".to_string()]
        );
        let capture = connector.auth_capture().unwrap();
        assert_eq!(capture.kind, "browser_cookies");
        assert!(connector.export_profile().is_some());
    }

    #[test]
    fn config_schema_describes_every_key_configure_reads() {
        let connector = YouTubeConnector::new(YouTubeConfig::default());
        let schema = connector.config_schema();
        let props = schema["properties"].as_object().unwrap();
        for key in [
            "watch_later",
            "liked",
            "history",
            "playlists",
            "max_history",
            "extract_timeout",
            "download_timeout",
            "cookies_from_browser",
        ] {
            assert!(props.contains_key(key), "missing schema key: {key}");
        }
        assert_eq!(schema["properties"]["max_history"]["minimum"], 1);
    }

    #[test]
    fn configure_applies_every_field_from_options() {
        let mut connector = YouTubeConnector::new(YouTubeConfig::default());
        let options = HashMap::from([
            ("watch_later".to_string(), serde_json::json!(false)),
            ("liked".to_string(), serde_json::json!(false)),
            ("history".to_string(), serde_json::json!(true)),
            ("playlists".to_string(), serde_json::json!(false)),
            ("max_history".to_string(), serde_json::json!(100)),
            ("extract_timeout".to_string(), serde_json::json!(30)),
            ("download_timeout".to_string(), serde_json::json!(60)),
            (
                "cookies_from_browser".to_string(),
                serde_json::json!("firefox"),
            ),
        ]);
        connector.configure(&options).unwrap();
        assert!(!connector.config.watch_later);
        assert!(!connector.config.liked);
        assert!(connector.config.history);
        assert!(!connector.config.playlists);
        assert_eq!(connector.config.max_history, 100);
        assert_eq!(connector.config.extract_timeout, 30);
        assert_eq!(connector.config.download_timeout, 60);
        assert_eq!(
            connector.config.cookies_from_browser,
            Some("firefox".to_string())
        );
    }

    #[test]
    fn configure_with_no_matching_keys_leaves_defaults_untouched() {
        let mut connector = YouTubeConnector::new(YouTubeConfig::default());
        let defaults = YouTubeConfig::default();
        connector.configure(&HashMap::new()).unwrap();
        assert_eq!(connector.config.watch_later, defaults.watch_later);
        assert_eq!(connector.config.liked, defaults.liked);
        assert_eq!(connector.config.history, defaults.history);
        assert_eq!(connector.config.playlists, defaults.playlists);
        assert_eq!(connector.config.max_history, defaults.max_history);
        assert_eq!(connector.config.extract_timeout, defaults.extract_timeout);
        assert_eq!(
            connector.config.cookies_from_browser,
            defaults.cookies_from_browser
        );
    }

    #[test]
    fn configure_rejects_a_non_bool_watch_later() {
        let mut connector = YouTubeConnector::new(YouTubeConfig::default());
        let options = HashMap::from([("watch_later".to_string(), serde_json::json!("yes"))]);
        let err = connector.configure(&options).unwrap_err();
        assert!(matches!(err, ConnectorError::Config(_)));
    }

    #[test]
    fn configure_rejects_a_max_history_below_1() {
        let mut connector = YouTubeConnector::new(YouTubeConfig::default());
        let options = HashMap::from([("max_history".to_string(), serde_json::json!(0))]);
        let err = connector.configure(&options).unwrap_err();
        assert!(matches!(err, ConnectorError::Config(_)));
    }

    #[test]
    fn configure_rejects_a_negative_extract_timeout() {
        let mut connector = YouTubeConnector::new(YouTubeConfig::default());
        let options = HashMap::from([("extract_timeout".to_string(), serde_json::json!(-1))]);
        let err = connector.configure(&options).unwrap_err();
        assert!(matches!(err, ConnectorError::Config(_)));
    }

    /// A fake `yt-dlp` that serves the list dumps and, for a download
    /// (`--no-simulate`), writes `bytes` bytes to the `-o` template and
    /// prints the path, logging each download call to `marker`.
    #[cfg(unix)]
    fn downloading_fake_yt_dlp(dir: &Path, marker: &Path, bytes: usize) -> std::path::PathBuf {
        write_fake_yt_dlp(
            dir,
            "fake-yt-dlp.sh",
            &format!(
                r#"case "$*" in
  *--no-simulate*)
    echo "$*" >> "{marker}"
    for a in "$@"; do [ "$p" = -o ] && out="$a"; p="$a"; done
    f=$(echo "$out" | sed 's/%(ext)s/mp4/')
    head -c {bytes} /dev/zero > "$f"
    echo "$f"
    ;;
  *list=WL*) echo '{{"title":"Watch Later","entries":[{{"id":"v1","title":"One"}}]}}' ;;
  *list=LL*) echo '{{"title":"Liked","entries":[{{"id":"v1","title":"One"}}]}}' ;;
  *) echo '{{"entries":[]}}' ;;
esac"#,
                marker = marker.display(),
            ),
        )
    }

    #[cfg(unix)]
    fn video_media(ev: &Result<FetchEvent, ConnectorError>) -> Option<Vec<MediaRef>> {
        match ev {
            Ok(FetchEvent::Item(i)) => Some(i.media.clone()),
            _ => None,
        }
    }

    #[cfg(unix)]
    #[test]
    fn default_run_downloads_nothing_even_with_a_download_dir() {
        let dir = temp_dir("dl-off");
        let marker = dir.join("calls");
        let bin = downloading_fake_yt_dlp(&dir, &marker, 10);
        let mut ctx = ctx_with(None);
        ctx.download_dir = Some(dir.join("dl"));
        let mut c = YouTubeConnector::new(config_with_browser_cookies())
            .with_yt_dlp_bin(bin.to_string_lossy());
        let evs = events(c.fetch(&ctx));
        assert!(evs.iter().filter_map(video_media).count() >= 1);
        assert!(
            !marker.exists(),
            "yt-dlp was asked to download without store_media"
        );
        assert!(!dir.join("dl").exists());
    }

    #[cfg(unix)]
    #[test]
    fn store_media_downloads_once_per_video_and_swaps_in_the_local_path() {
        let dir = temp_dir("dl-on");
        let marker = dir.join("calls");
        let bin = downloading_fake_yt_dlp(&dir, &marker, 10);
        let mut ctx = ctx_with(None);
        ctx.store_media = true;
        ctx.max_media_bytes = 1024;
        ctx.download_dir = Some(dir.join("dl"));
        let mut c = YouTubeConnector::new(config_with_browser_cookies())
            .with_yt_dlp_bin(bin.to_string_lossy());
        let medias: Vec<_> = events(c.fetch(&ctx))
            .iter()
            .filter_map(video_media)
            .collect();
        // v1 is in both Watch Later and Liked: two items, one download.
        assert_eq!(medias.len(), 2);
        let local = dir.join("dl").join("v1.mp4");
        for m in &medias {
            assert_eq!(m[0].url, local.to_string_lossy());
            assert_eq!(m[0].filename.as_deref(), Some("v1.mp4"));
        }
        let calls = std::fs::read_to_string(&marker).unwrap();
        assert_eq!(calls.lines().count(), 1);
        assert!(calls.contains("--max-filesize 1024"));
    }

    #[cfg(unix)]
    #[test]
    fn an_over_cap_download_is_discarded_and_keeps_the_watch_url() {
        let dir = temp_dir("dl-cap");
        let marker = dir.join("calls");
        let bin = downloading_fake_yt_dlp(&dir, &marker, 4096);
        let mut ctx = ctx_with(None);
        ctx.store_media = true;
        ctx.max_media_bytes = 1024;
        ctx.download_dir = Some(dir.join("dl"));
        let mut c = YouTubeConnector::new(config_with_browser_cookies())
            .with_yt_dlp_bin(bin.to_string_lossy());
        let medias: Vec<_> = events(c.fetch(&ctx))
            .iter()
            .filter_map(video_media)
            .collect();
        assert!(!medias.is_empty());
        assert!(medias[0][0]
            .url
            .starts_with("https://www.youtube.com/watch"));
        assert!(!dir.join("dl").join("v1.mp4").exists());
    }

    #[cfg(unix)]
    #[test]
    fn store_media_without_a_download_dir_stays_metadata_only() {
        let dir = temp_dir("dl-nodir");
        let marker = dir.join("calls");
        let bin = downloading_fake_yt_dlp(&dir, &marker, 10);
        let mut ctx = ctx_with(None);
        ctx.store_media = true;
        let mut c = YouTubeConnector::new(config_with_browser_cookies())
            .with_yt_dlp_bin(bin.to_string_lossy());
        let _ = events(c.fetch(&ctx));
        assert!(!marker.exists());
    }

    #[test]
    fn video_id_of_rejects_path_unsafe_ids() {
        let ok =
            BackupItem::new("liked:abc_-1".to_string(), "video", serde_json::json!({})).unwrap();
        assert_eq!(video_id_of(&ok).as_deref(), Some("abc_-1"));
        let bad =
            BackupItem::new("liked:../x".to_string(), "video", serde_json::json!({})).unwrap();
        assert_eq!(video_id_of(&bad), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_hung_download_is_killed_at_the_timeout() {
        let dir = temp_dir("dl-hang");
        let survived = dir.join("survived");
        let bin = write_fake_yt_dlp(
            &dir,
            "fake-yt-dlp.sh",
            &format!(
                r#"case "$*" in
  *--no-simulate*) sleep 3; touch "{}" ;;
  *list=WL*) echo '{{"title":"WL","entries":[{{"id":"v1","title":"One"}}]}}' ;;
  *) echo '{{"entries":[]}}' ;;
esac"#,
                survived.display()
            ),
        );
        let mut ctx = ctx_with(None);
        ctx.store_media = true;
        ctx.download_dir = Some(dir.join("dl"));
        let cfg = YouTubeConfig {
            download_timeout: 1,
            ..config_with_browser_cookies()
        };
        let mut c = YouTubeConnector::new(cfg).with_yt_dlp_bin(bin.to_string_lossy());
        let medias: Vec<_> = events(c.fetch(&ctx))
            .iter()
            .filter_map(video_media)
            .collect();
        assert!(medias[0][0]
            .url
            .starts_with("https://www.youtube.com/watch"));
        std::thread::sleep(Duration::from_secs(3));
        assert!(!survived.exists(), "child outlived the timeout");
    }

    #[cfg(unix)]
    #[test]
    fn failed_downloads_leave_no_partial_files() {
        let dir = temp_dir("dl-fail");
        let bin = write_fake_yt_dlp(
            &dir,
            "fake-yt-dlp.sh",
            r#"case "$*" in
  *--no-simulate*)
    for a in "$@"; do [ "$p" = -o ] && out="$a"; p="$a"; done
    head -c 9999 /dev/zero > "$(echo "$out" | sed 's/%(ext)s/f137.mp4/')"
    exit 1 ;;
  *list=WL*) echo '{"title":"WL","entries":[{"id":"v1","title":"One"}]}' ;;
  *) echo '{"entries":[]}' ;;
esac"#,
        );
        let mut ctx = ctx_with(None);
        ctx.store_media = true;
        ctx.max_media_bytes = 1024;
        ctx.download_dir = Some(dir.join("dl"));
        let mut c = YouTubeConnector::new(config_with_browser_cookies())
            .with_yt_dlp_bin(bin.to_string_lossy());
        let _ = events(c.fetch(&ctx));
        let left: Vec<_> = std::fs::read_dir(dir.join("dl")).unwrap().collect();
        assert!(left.is_empty(), "leftovers: {left:?}");
    }

    #[cfg(unix)]
    #[test]
    fn existing_ignores_components_symlinks_and_partials() {
        let dir = temp_dir("existing");
        let dl = MediaDownload {
            dir: dir.clone(),
            max_bytes: 100,
        };
        std::fs::write(dir.join("v1.f137.mp4"), b"video-only").unwrap();
        std::fs::write(dir.join("v1.mp4.part"), b"half").unwrap();
        std::fs::write(dir.join("v1.part"), b"half").unwrap();
        let outside = dir.join("outside");
        std::fs::write(&outside, b"secret").unwrap();
        std::os::unix::fs::symlink(&outside, dir.join("v1.mp4")).unwrap();
        assert_eq!(dl.existing("v1"), None);
        std::fs::remove_file(dir.join("v1.mp4")).unwrap();
        std::fs::write(dir.join("v1.mp4"), vec![0u8; 500]).unwrap();
        assert_eq!(dl.existing("v1"), None, "over the cap");
        std::fs::write(dir.join("v1.mp4"), b"ok").unwrap();
        assert_eq!(dl.existing("v1"), Some(dir.join("v1.mp4")));
    }

    #[cfg(unix)]
    #[test]
    fn a_descendant_holding_stdout_cannot_stall_a_finished_download() {
        let dir = temp_dir("dl-orphan");
        let bin = write_fake_yt_dlp(
            &dir,
            "fake-yt-dlp.sh",
            r#"case "$*" in
  *--no-simulate*)
    for a in "$@"; do [ "$p" = -o ] && out="$a"; p="$a"; done
    f=$(echo "$out" | sed 's/%(ext)s/mp4/')
    echo hi > "$f"; echo "$f"
    sleep 5 &
    exit 0 ;;
  *list=WL*) echo '{"title":"WL","entries":[{"id":"v1","title":"One"}]}' ;;
  *) echo '{"entries":[]}' ;;
esac"#,
        );
        let mut ctx = ctx_with(None);
        ctx.store_media = true;
        ctx.download_dir = Some(dir.join("dl"));
        let mut c = YouTubeConnector::new(config_with_browser_cookies())
            .with_yt_dlp_bin(bin.to_string_lossy());
        let start = std::time::Instant::now();
        let medias: Vec<_> = events(c.fetch(&ctx))
            .iter()
            .filter_map(video_media)
            .collect();
        assert!(
            start.elapsed() < Duration::from_secs(4),
            "blocked on the orphan"
        );
        assert!(medias[0][0].url.ends_with("v1.mp4"));
    }

    #[cfg(unix)]
    #[test]
    fn a_timed_out_download_kills_its_descendants_too() {
        let dir = temp_dir("dl-group");
        let survived = dir.join("survived");
        let bin = write_fake_yt_dlp(
            &dir,
            "fake-yt-dlp.sh",
            &format!(
                r#"case "$*" in
  *--no-simulate*) (sleep 3; touch "{}") & wait ;;
  *list=WL*) echo '{{"title":"WL","entries":[{{"id":"v1","title":"One"}}]}}' ;;
  *) echo '{{"entries":[]}}' ;;
esac"#,
                survived.display()
            ),
        );
        let mut ctx = ctx_with(None);
        ctx.store_media = true;
        ctx.download_dir = Some(dir.join("dl"));
        let cfg = YouTubeConfig {
            download_timeout: 1,
            ..config_with_browser_cookies()
        };
        let mut c = YouTubeConnector::new(cfg).with_yt_dlp_bin(bin.to_string_lossy());
        let _ = events(c.fetch(&ctx));
        std::thread::sleep(Duration::from_secs(4));
        assert!(!survived.exists(), "a descendant outlived the timeout");
    }

    #[cfg(unix)]
    #[test]
    fn runaway_stdout_is_cut_off_and_the_download_discarded() {
        let dir = temp_dir("dl-flood");
        let bin = write_fake_yt_dlp(
            &dir,
            "fake-yt-dlp.sh",
            r#"case "$*" in
  *--no-simulate*) yes x | head -c 50000000; sleep 5 ;;
  *list=WL*) echo '{"title":"WL","entries":[{"id":"v1","title":"One"}]}' ;;
  *) echo '{"entries":[]}' ;;
esac"#,
        );
        let mut ctx = ctx_with(None);
        ctx.store_media = true;
        ctx.download_dir = Some(dir.join("dl"));
        let mut c = YouTubeConnector::new(config_with_browser_cookies())
            .with_yt_dlp_bin(bin.to_string_lossy());
        let start = std::time::Instant::now();
        let medias: Vec<_> = events(c.fetch(&ctx))
            .iter()
            .filter_map(video_media)
            .collect();
        assert!(start.elapsed() < Duration::from_secs(4));
        assert!(medias[0][0]
            .url
            .starts_with("https://www.youtube.com/watch"));
    }

    #[cfg(unix)]
    #[test]
    fn kill_group_on_an_empty_group_is_ok() {
        // An id with no such group: `kill` exits non-zero, which is fine.
        assert!(kill_group(4_000_000).is_ok());
    }
}
