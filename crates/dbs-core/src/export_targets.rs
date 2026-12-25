//! Named export targets (`[exports.NAME]` in the config), run after a
//! successful `backup --all` or on demand with `dbs export-targets`.
//!
//! A target is a saved `dbs export` / `export-notes` / `export-wiki` call:
//! a format, an output path and filters. Targets run unattended, so they only
//! replace files they wrote themselves (see `publish`), and they are Unix
//! only: progress is kept only once the output is durable, which needs a
//! directory sync. Each file-format target keeps its
//! own cursor (`target:NAME` in `export-cursors.json`), and one target
//! failing never stops the others. There is no scheduler: the OS timer that
//! runs `backup --all` runs these too.
//!
//! ```toml
//! [exports.vault]
//! format = "notes"            # dir: one Markdown note per item (incremental)
//! out = "~/vault/dbs"
//! sources = ["raindrop"]
//!
//! [exports.bookmarks]
//! format = "bookmarks"        # any `dbs export` format, or notes / wiki-dir
//! out = "exports/bookmarks.html"
//! ```

mod publish;

use std::path::{Component, Path, PathBuf};

use toml::Value;

use crate::config::Config;
use crate::errors::DbsError;
use crate::export::{get_exporter, is_snapshot_format, ExportResult};
use crate::export_cursor::{lock, lock_path};
use crate::service::BackupService;
use crate::storage::ExportQuery;
use crate::tmp_file::{sync_parent, TmpFile};

/// Directory formats handled outside the `Exporter` trait.
const DIR_FORMATS: &[&str] = &["notes", "wiki-dir"];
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
    /// File (or directory for `notes`/`wiki-dir`); relative to the config.
    pub out: String,
    pub sources: Vec<String>,
    pub types: Vec<String>,
    pub include_deleted: bool,
    /// File formats only: write just rows changed since this target's last
    /// run, to a new timestamped file each time.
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

/// `inc.ndjson` -> `inc-20261225T080000123Z.ndjson` (UTC to the millisecond),
/// then `...123Z-1.ndjson` and so on for `n > 0`.
fn stamped(out: &Path, now: jiff::Timestamp, n: u32) -> PathBuf {
    let stem = out.file_stem().unwrap_or_default().to_string_lossy();
    let ms = now.subsec_nanosecond() / 1_000_000;
    let mut stamp = format!("{}{ms:03}Z", now.strftime("%Y%m%dT%H%M%S"));
    if n > 0 {
        stamp.push_str(&format!("-{n}"));
    }
    let name = match out.extension() {
        Some(ext) => format!("{stem}-{stamp}.{}", ext.to_string_lossy()),
        None => format!("{stem}-{stamp}"),
    };
    out.with_file_name(name)
}

/// Publishes a complete delta at an unused stamped name, never replacing a
/// file, and makes the name durable.
fn publish_delta(tmp: &TmpFile, out: &Path, now: jiff::Timestamp) -> Result<PathBuf, DbsError> {
    let failed = |path: &Path, e: std::io::Error| {
        DbsError::Storage(format!("failed to publish {}: {e}", path.display()))
    };
    let mut n = 0;
    loop {
        let path = stamped(out, now, n);
        match tmp.persist_new(&path) {
            Ok(()) => {
                sync_parent(&path).map_err(|e| failed(&path, e))?;
                return Ok(path);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && n < 1000 => n += 1,
            Err(e) => return Err(failed(&path, e)),
        }
    }
}

/// `path` with symlinks and `..` resolved; a missing file resolves its parent.
fn real(path: &Path) -> std::io::Result<PathBuf> {
    if let Ok(p) = path.canonicalize() {
        return Ok(p);
    }
    let abs = std::path::absolute(path)?;
    match (abs.parent(), abs.file_name()) {
        (Some(dir), Some(name)) => Ok(dir.canonicalize()?.join(name)),
        _ => Ok(abs),
    }
}

/// Same file by resolved path (name compared ignoring ASCII case, to be safe
/// on case-insensitive filesystems) or, on Unix, by hard link.
fn same_file(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(x), Ok(y)) = (std::fs::metadata(a), std::fs::metadata(b)) {
            if x.dev() == y.dev() && x.ino() == y.ino() {
                return true;
            }
        }
    }
    let (Ok(a), Ok(b)) = (real(a), real(b)) else {
        return false;
    };
    a.parent() == b.parent()
        && a.file_name()
            .unwrap_or_default()
            .eq_ignore_ascii_case(b.file_name().unwrap_or_default())
}

/// Files dbs depends on, which no target may write.
fn protected_files(cfg: &Config, cursor_path: &Path) -> Vec<PathBuf> {
    let lock = lock_path(cursor_path);
    let mut journal = lock.clone().into_os_string();
    journal.push("-journal");
    let mut protected = vec![
        cfg.env_file_path(),
        cursor_path.to_path_buf(),
        lock,
        journal.into(),
        publish::record_path(cursor_path),
    ];
    protected.extend(cfg.source_path.clone());
    if cfg.database != ":memory:" {
        let db = cfg.database_path();
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let mut p = db.clone().into_os_string();
            p.push(suffix);
            protected.push(p.into());
        }
    }
    protected
}

fn check_protected(protected: &[PathBuf], name: &str, out: &Path) -> Result<(), DbsError> {
    match protected.iter().find(|p| same_file(out, p)) {
        Some(p) => Err(bad(
            name,
            &format!("out must not be {}, which dbs uses", p.display()),
        )),
        None => Ok(()),
    }
}

/// Where a write to `path` would land, resolving symlinks and `..` without
/// needing (or creating) the missing directories.
fn destination(path: &Path) -> PathBuf {
    let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut out = PathBuf::new();
    for part in abs.components() {
        match part {
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(name) => {
                out.push(name);
                if let Ok(resolved) = out.canonicalize() {
                    out = resolved;
                }
            }
            other => out.push(other),
        }
    }
    out
}

/// Two targets with one `out` would overwrite each other. Case is ignored,
/// to be safe on case-insensitive filesystems.
fn check_distinct_outs(cfg: &Config) -> Result<(), DbsError> {
    let mut seen: Vec<(&str, PathBuf)> = Vec::new();
    for t in &cfg.exports {
        let out = destination(&cfg.resolve_path(&t.out));
        if let Some((other, _)) = seen.iter().find(|(_, p)| {
            p.as_os_str().eq_ignore_ascii_case(out.as_os_str()) || same_file(p, &out)
        }) {
            return Err(DbsError::Config(format!(
                "[exports.{other}] and [exports.{}] have the same out: {}",
                t.name,
                out.display()
            )));
        }
        seen.push((&t.name, out));
    }
    Ok(())
}

fn opt(v: &[String]) -> Option<Vec<String>> {
    (!v.is_empty()).then(|| v.to_vec())
}

fn run_one(
    service: &BackupService,
    cfg: &Config,
    cursor_path: &Path,
    t: &ExportTarget,
) -> Result<ExportResult, DbsError> {
    let out = cfg.resolve_path(&t.out);
    // Created first so `missing/../dbs.toml` resolves like the write would.
    if let Some(dir) = out.parent() {
        std::fs::create_dir_all(dir)
            .map_err(|e| DbsError::Storage(format!("failed to create export directory: {e}")))?;
    }
    let protected = protected_files(cfg, cursor_path);
    check_protected(&protected, &t.name, &out)?;
    let publisher = publish::Publisher {
        target: &t.name,
        cursor_path,
        protected: &protected,
    };
    if t.is_dir() {
        // Held from the state read to the last write.
        let _lock = lock(cursor_path)?;
        let (sources, types) = (opt(&t.sources), opt(&t.types));
        let export = if t.format == "notes" {
            crate::notes_export::render_notes(
                service,
                &out,
                sources.as_deref(),
                types.as_deref(),
                None,
                true,
            )?
        } else {
            crate::notes_export::render_wiki_dir(
                service,
                &out,
                sources.as_deref(),
                types.as_deref(),
                None,
                &t.wiki_grouping,
            )?
        };
        let staged = export
            .files
            .iter()
            .map(|(name, bytes)| publisher.stage(&out, name, bytes))
            .collect::<Result<_, _>>()?;
        publisher.publish(staged)?;
        return Ok(export.result);
    }
    let now = jiff::Timestamp::now();
    let cursor_key = format!("target:{}", t.name);
    let changed_since = if t.incremental {
        crate::export_cursor::load_cursor(cursor_path, &cursor_key)?
    } else {
        None
    };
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
    // A replacing export holds the lock from its read, so an older one cannot
    // finish last. Deltas never replace; only their cursor save locks.
    let held = if t.incremental {
        None
    } else {
        Some(lock(cursor_path)?)
    };
    // The cursor trails run start: a concurrent backup stamps rows before it commits.
    let run_start = crate::minus_secs(now, crate::export_cursor::CURSOR_OVERLAP_SECS);
    let (mut result, tmp) =
        service.export_to_temp(&query, &t.format, &out, passphrase.as_deref())?;
    if held.is_some() {
        publisher.publish(vec![(out.clone(), tmp)])?;
        result.path = Some(out.display().to_string());
        return Ok(result);
    }
    // Nothing changed: no file. Any failure returns before the cursor moves.
    if result.item_count > 0 {
        let path = publish_delta(&tmp, &out, now)?;
        result.path = Some(path.display().to_string());
    }
    crate::export_cursor::save_cursor(cursor_path, &cursor_key, run_start)?;
    Ok(result)
}

/// Runs the named targets (all when `only` is empty), in name order. A
/// failing target is reported in its outcome and the rest still run. An
/// unknown name, or two configured targets with the same `out`, is a config
/// error and runs nothing, as is running on a platform other than Unix.
pub fn run_targets(
    service: &BackupService,
    cfg: &Config,
    cursor_path: &Path,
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
    check_distinct_outs(cfg)?;
    Ok(cfg
        .exports
        .iter()
        .filter(|t| only.is_empty() || only.contains(&t.name))
        .map(|t| TargetOutcome {
            name: t.name.clone(),
            result: run_one(service, cfg, cursor_path, t),
        })
        .collect())
}

#[cfg(test)]
#[cfg(unix)]
mod tests;
