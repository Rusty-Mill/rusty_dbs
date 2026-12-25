//! Named export targets (`[exports.NAME]` in the config), run after a
//! successful `backup --all` or on demand with `dbs export-targets`.
//!
//! A target is a saved `dbs export` / `export-notes` / `export-wiki` call:
//! a format, an output path and filters. Targets run unattended, so they
//! never replace or delete a file: each run publishes new output under a
//! timestamped name (`stem-STAMP.ext`, or a subdirectory `out/STAMP` for
//! `notes`/`wiki-dir`). A file appears complete or not at all. A directory's
//! name is claimed empty before its contents are renamed over it, so readers
//! must skip a stamped directory that lacks [`COMPLETE_MARKER`]. Targets are
//! Unix only: progress is kept only once the output is durable, which needs a
//! directory sync.
//! Incremental targets keep a cursor in `export-cursors.json`, and one target
//! failing never stops the others. There is no scheduler: the OS timer that
//! runs `backup --all` runs these too.
//!
//! ```toml
//! [exports.vault]
//! format = "notes"            # dir: one Markdown note per changed item
//! out = "~/vault/dbs"
//! sources = ["raindrop"]
//!
//! [exports.bookmarks]
//! format = "bookmarks"        # any `dbs export` format, or notes / wiki-dir
//! out = "exports/bookmarks.html"
//! ```

use std::path::{Path, PathBuf};

use jiff::Timestamp;
use sha2::{Digest, Sha256};
use toml::Value;

use crate::config::Config;
use crate::errors::DbsError;
use crate::export::{get_exporter, is_snapshot_format, ExportResult};
use crate::export_cursor::{load_checked, save_cursor, CURSOR_FILENAME, CURSOR_OVERLAP_SECS};
use crate::service::BackupService;
use crate::storage::ExportQuery;
use crate::tmp_file::{sync_dir, sync_parent, TmpDir, TmpFile};

/// Directory formats handled outside the `Exporter` trait.
const DIR_FORMATS: &[&str] = &["notes", "wiki-dir"];
/// Empty file in every published `notes`/`wiki-dir` directory. It arrives in
/// the same rename as the contents, so its presence means they are all there.
const COMPLETE_MARKER: &str = ".dbs-complete";
const KEYS: &[&str] = &[
    "format",
    "out",
    "sources",
    "types",
    "include_deleted",
    "incremental",
    "no_raw",
    "wiki_grouping",
    "passphrase_env",
];

/// One `[exports.NAME]` block, validated at load time.
#[derive(Debug, Clone, PartialEq)]
pub struct ExportTarget {
    pub name: String,
    /// An export format, `notes` or `wiki-dir`.
    pub format: String,
    /// File (or directory for `notes`/`wiki-dir`) the stamped output names
    /// derive from; relative to the config.
    pub out: String,
    pub sources: Vec<String>,
    pub types: Vec<String>,
    pub include_deleted: bool,
    /// File formats only: write just rows changed since this target's last
    /// run (`notes` always does).
    pub incremental: bool,
    pub no_raw: bool,
    pub wiki_grouping: String,
    /// Env var holding the passphrase; present means encrypt.
    pub passphrase_env: Option<String>,
}

impl ExportTarget {
    fn is_dir(&self) -> bool {
        DIR_FORMATS.contains(&self.format.as_str())
    }
}

/// Result of one target; a failure carries its error, not an early return.
#[derive(Debug)]
pub struct TargetOutcome {
    pub name: String,
    pub result: Result<ExportResult, DbsError>,
}

fn bad(name: &str, msg: &str) -> DbsError {
    DbsError::Config(format!("[exports.{name}]: {msg}"))
}

fn strings(name: &str, body: &toml::Table, key: &str) -> Result<Vec<String>, DbsError> {
    let Some(v) = body.get(key) else {
        return Ok(Vec::new());
    };
    v.as_array()
        .and_then(|a| a.iter().map(|x| x.as_str().map(String::from)).collect())
        .ok_or_else(|| bad(name, &format!("{key} must be an array of strings")))
}

fn flag(name: &str, body: &toml::Table, key: &str) -> Result<bool, DbsError> {
    match body.get(key) {
        None => Ok(false),
        Some(v) => v
            .as_bool()
            .ok_or_else(|| bad(name, &format!("{key} must be true or false"))),
    }
}

fn text(name: &str, body: &toml::Table, key: &str) -> Result<Option<String>, DbsError> {
    match body.get(key) {
        None => Ok(None),
        Some(v) => v
            .as_str()
            .filter(|s| !s.is_empty())
            .map(|s| Some(s.to_string()))
            .ok_or_else(|| bad(name, &format!("{key} must be a non-empty string"))),
    }
}

fn parse_target(name: &str, body: &Value) -> Result<ExportTarget, DbsError> {
    let ok_name = !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if !ok_name {
        return Err(bad(name, "name may use only letters, digits, '_' and '-'"));
    }
    let Value::Table(body) = body else {
        return Err(bad(name, "must be a table"));
    };
    if let Some(k) = body.keys().find(|k| !KEYS.contains(&k.as_str())) {
        return Err(bad(name, &format!("unknown key {k:?}")));
    }
    let format = text(name, body, "format")?.ok_or_else(|| bad(name, "format is required"))?;
    let out = text(name, body, "out")?.ok_or_else(|| bad(name, "out is required"))?;
    let t = ExportTarget {
        name: name.to_string(),
        sources: strings(name, body, "sources")?,
        types: strings(name, body, "types")?,
        include_deleted: flag(name, body, "include_deleted")?,
        incremental: flag(name, body, "incremental")?,
        no_raw: flag(name, body, "no_raw")?,
        wiki_grouping: text(name, body, "wiki_grouping")?.unwrap_or_else(|| "topic".into()),
        passphrase_env: text(name, body, "passphrase_env")?,
        format,
        out,
    };
    if !t.is_dir() {
        get_exporter(&t.format).map_err(|e| bad(name, &e.to_string()))?;
    }
    if t.incremental && (t.is_dir() || is_snapshot_format(&t.format)) {
        return Err(bad(
            name,
            "incremental applies to file formats only (not notes, wiki-dir, html, bookmarks, opml)",
        ));
    }
    if t.passphrase_env.is_some() && t.is_dir() {
        return Err(bad(name, "passphrase_env applies to file formats only"));
    }
    // The directory exporters would silently ignore these.
    let unused: &[&str] = match t.format.as_str() {
        "notes" => &["include_deleted", "no_raw", "wiki_grouping"],
        "wiki-dir" => &["include_deleted", "no_raw"],
        _ => &[],
    };
    if let Some(k) = unused.iter().find(|k| body.contains_key(**k)) {
        return Err(bad(name, &format!("{k} does not apply to {}", t.format)));
    }
    Ok(t)
}

/// Parses the top-level `[exports]` table, sorted by name.
pub(crate) fn parse_targets(raw: &Value) -> Result<Vec<ExportTarget>, DbsError> {
    let Some(exports) = raw.as_table().and_then(|t| t.get("exports")) else {
        return Ok(Vec::new());
    };
    let Value::Table(table) = exports else {
        return Err(DbsError::Config(
            "exports must be a table of [exports.NAME] blocks".into(),
        ));
    };
    let mut out: Vec<ExportTarget> = table
        .iter()
        .map(|(name, body)| parse_target(name, body))
        .collect::<Result<_, _>>()?;
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

/// UTC to the millisecond, `-n` added for `n > 0`.
fn stamp(now: Timestamp, n: u32) -> String {
    let ms = now.subsec_nanosecond() / 1_000_000;
    let stamp = format!("{}{ms:03}Z", now.strftime("%Y%m%dT%H%M%S"));
    if n > 0 {
        format!("{stamp}-{n}")
    } else {
        stamp
    }
}

/// `inc.ndjson` -> `inc-20261225T080000123Z.ndjson`.
fn stamped(out: &Path, now: Timestamp, n: u32) -> PathBuf {
    let stem = out.file_stem().unwrap_or_default().to_string_lossy();
    let name = match out.extension() {
        Some(ext) => format!("{stem}-{}.{}", stamp(now, n), ext.to_string_lossy()),
        None => format!("{stem}-{}", stamp(now, n)),
    };
    out.with_file_name(name)
}

fn publish_failed(path: &Path, e: std::io::Error) -> DbsError {
    DbsError::Storage(format!("failed to publish {}: {e}", path.display()))
}

/// Runs `claim` on the paths `name(0)`, `name(1)`, ... until one is unused.
fn claim_new(
    name: impl Fn(u32) -> PathBuf,
    claim: impl Fn(&Path) -> std::io::Result<()>,
) -> Result<PathBuf, DbsError> {
    let mut n = 0;
    loop {
        let path = name(n);
        match claim(&path) {
            Ok(()) => return Ok(path),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && n < 1000 => n += 1,
            Err(e) => return Err(publish_failed(&path, e)),
        }
    }
}

/// Publishes a complete file at an unused stamped name, never replacing one,
/// and makes the name durable.
fn publish_file(tmp: &TmpFile, out: &Path, now: Timestamp) -> Result<PathBuf, DbsError> {
    let path = claim_new(|n| stamped(out, now, n), |p| tmp.persist_new(p))?;
    sync_parent(&path).map_err(|e| publish_failed(&path, e))?;
    Ok(path)
}

#[cfg(all(test, unix))]
thread_local! {
    /// Runs once between claiming a directory name and filling it.
    static AFTER_CLAIM: std::cell::Cell<Option<fn(&Path)>> = const { std::cell::Cell::new(None) };
}

/// Publishes a complete staging directory as a new `out/STAMP`: the name is
/// claimed with `mkdir` (which never replaces), then the staging directory,
/// marked with [`COMPLETE_MARKER`], is renamed over that empty claim, which
/// fails if anything was put in it. An interruption in between leaves the
/// claim empty, hence unmarked.
fn publish_dir(staging: TmpDir, out: &Path, now: Timestamp) -> Result<PathBuf, DbsError> {
    std::fs::File::create(staging.path().join(COMPLETE_MARKER))
        .and_then(|marker| marker.sync_all())
        .and_then(|()| sync_dir(staging.path()))
        .map_err(|e| publish_failed(out, e))?;
    let path = claim_new(|n| out.join(stamp(now, n)), |p| std::fs::create_dir(p))?;
    #[cfg(all(test, unix))]
    if let Some(hook) = AFTER_CLAIM.take() {
        hook(&path);
    }
    if let Err(e) = staging.persist(&path) {
        let _ = std::fs::remove_dir(&path); // only if still empty
        return Err(publish_failed(&path, e));
    }
    sync_parent(&path).map_err(|e| publish_failed(&path, e))?;
    Ok(path)
}

/// Cursor key: the target's name and a hash of the config, database and
/// everything that selects or shapes its output, so changing any of them
/// starts over instead of skipping rows.
fn cursor_key(cfg: &Config, t: &ExportTarget) -> String {
    let real = |p: PathBuf| {
        let p = p
            .canonicalize()
            .or_else(|_| std::path::absolute(&p))
            .unwrap_or(p);
        p.to_string_lossy().into_owned()
    };
    let set = |v: &[String]| {
        let mut v = v.to_vec();
        v.sort();
        v.dedup();
        v
    };
    let identity = serde_json::json!([
        cfg.source_path.clone().map(real),
        if cfg.database == ":memory:" {
            cfg.database.clone()
        } else {
            real(cfg.database_path())
        },
        t.format,
        t.out,
        set(&t.sources),
        set(&t.types),
        t.include_deleted,
        t.no_raw,
        t.wiki_grouping,
    ]);
    let hash = Sha256::digest(identity.to_string().as_bytes());
    let hex: String = hash.iter().take(8).map(|b| format!("{b:02x}")).collect();
    format!("target:{}:{hex}", t.name)
}

fn opt(v: &[String]) -> Option<Vec<String>> {
    (!v.is_empty()).then(|| v.to_vec())
}

fn run_one(
    service: &BackupService,
    cfg: &Config,
    t: &ExportTarget,
) -> Result<ExportResult, DbsError> {
    let out = cfg.resolve_path(&t.out);
    // Where new names appear: `out` itself for directory formats.
    let dir = match out.parent() {
        Some(parent) if !t.is_dir() => parent,
        _ => &out,
    };
    std::fs::create_dir_all(dir)
        .and_then(|()| sync_parent(dir))
        .map_err(|e| DbsError::Storage(format!("failed to create export directory: {e}")))?;

    let cursor_path = cfg.base_dir.join(CURSOR_FILENAME);
    let key = cursor_key(cfg, t);
    // `notes` is always a delta; `wiki-dir` never is (pages aggregate).
    let delta = t.incremental || t.format == "notes";
    let now = Timestamp::now();
    let (changed_since, warning) = if delta {
        load_checked(&cursor_path, &key, now)?
    } else {
        (None, None)
    };
    // The cursor trails run start: a concurrent backup stamps rows before it commits.
    let run_start = crate::minus_secs(now, CURSOR_OVERLAP_SECS);

    let mut result = if t.is_dir() {
        let staging = TmpDir::create_in(&out)
            .map_err(|e| DbsError::Storage(format!("failed to create staging directory: {e}")))?;
        let (sources, types) = (opt(&t.sources), opt(&t.types));
        let mut result = if t.format == "notes" {
            let result = crate::notes_export::export_notes_changed(
                service,
                staging.path(),
                sources.as_deref(),
                types.as_deref(),
                changed_since,
            )?;
            // Progress lives in the cursor; our own state file is noise here.
            std::fs::remove_file(staging.path().join(crate::notes_export::STATE_FILENAME))
                .map_err(|e| DbsError::Storage(format!("failed to stage notes: {e}")))?;
            result
        } else {
            crate::notes_export::export_wiki_dir(
                service,
                staging.path(),
                sources.as_deref(),
                types.as_deref(),
                None,
                &t.wiki_grouping,
            )?
        };
        result.path = if delta && result.item_count == 0 {
            None
        } else {
            Some(publish_dir(staging, &out, now)?.display().to_string())
        };
        result
    } else {
        let query = ExportQuery {
            changed_since,
            sources: opt(&t.sources),
            item_types: opt(&t.types),
            include_deleted: t.include_deleted,
            include_raw: !t.no_raw,
            wiki_grouping: t.wiki_grouping.clone(),
            ..ExportQuery::default()
        };
        let passphrase = match &t.passphrase_env {
            Some(env) => {
                let store = crate::config::parse_env_file(&cfg.env_file_path());
                Some(crate::crypto::resolve_passphrase(Some(&store), env)?)
            }
            None => None,
        };
        let (mut result, tmp) =
            service.export_to_temp(&query, &t.format, &out, passphrase.as_deref())?;
        result.path = if delta && result.item_count == 0 {
            None
        } else {
            Some(publish_file(&tmp, &out, now)?.display().to_string())
        };
        result
    };
    // Any failure above returns before the cursor moves.
    if delta {
        save_cursor(&cursor_path, &key, run_start)?;
    }
    if let Some(w) = warning {
        result.extra.insert("warning".into(), w.into());
    }
    Ok(result)
}

/// Runs the named targets (all when `only` is empty), in name order. A
/// failing target is reported in its outcome and the rest still run. An
/// unknown name is a config error and runs nothing, as is running on a
/// platform other than Unix.
pub fn run_targets(
    service: &BackupService,
    cfg: &Config,
    only: &[String],
) -> Result<Vec<TargetOutcome>, DbsError> {
    if let Some(missing) = only
        .iter()
        .find(|n| !cfg.exports.iter().any(|t| &t.name == *n))
    {
        return Err(DbsError::Config(format!(
            "no export target named {missing:?}"
        )));
    }
    if !cfg!(unix) && !cfg.exports.is_empty() {
        return Err(DbsError::Config(
            "export targets are supported on Unix only; use `dbs export` here".into(),
        ));
    }
    Ok(cfg
        .exports
        .iter()
        .filter(|t| only.is_empty() || only.contains(&t.name))
        .map(|t| TargetOutcome {
            name: t.name.clone(),
            result: run_one(service, cfg, t),
        })
        .collect())
}

#[cfg(test)]
#[cfg(unix)]
mod tests;
