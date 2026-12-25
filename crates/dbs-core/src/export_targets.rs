//! Named export targets (`[exports.NAME]` in the config), run after a
//! successful `backup --all` or on demand with `dbs export-targets`.
//!
//! A target is a saved `dbs export` / `export-notes` / `export-wiki` call:
//! a format, an output path and filters. Each file-format target keeps its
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

use std::path::{Path, PathBuf};

use toml::Value;

use crate::config::Config;
use crate::errors::DbsError;
use crate::export::{get_exporter, is_snapshot_format, ExportResult};
use crate::service::BackupService;
use crate::storage::ExportQuery;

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
    Ok(t)
}

/// Parses the top-level `[exports]` table, sorted by name.
pub(crate) fn parse_targets(raw: &Value) -> Result<Vec<ExportTarget>, DbsError> {
    let Some(Value::Table(table)) = raw.as_table().and_then(|t| t.get("exports")) else {
        return Ok(Vec::new());
    };
    let mut out: Vec<ExportTarget> = table
        .iter()
        .map(|(name, body)| parse_target(name, body))
        .collect::<Result<_, _>>()?;
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

/// `inc.ndjson` -> `inc-20261225T080000123Z.ndjson` (UTC to the millisecond).
fn stamped(out: &Path, now: jiff::Timestamp) -> PathBuf {
    let stem = out.file_stem().unwrap_or_default().to_string_lossy();
    let ms = now.subsec_nanosecond() / 1_000_000;
    let stamp = format!("{}{ms:03}Z", now.strftime("%Y%m%dT%H%M%S"));
    let name = match out.extension() {
        Some(ext) => format!("{stem}-{stamp}.{}", ext.to_string_lossy()),
        None => format!("{stem}-{stamp}"),
    };
    out.with_file_name(name)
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
    match t.format.as_str() {
        "notes" => {
            return crate::export_notes(
                service,
                &out,
                opt(&t.sources).as_deref(),
                opt(&t.types).as_deref(),
                None,
                true,
            )
        }
        "wiki-dir" => {
            return crate::notes_export::export_wiki_dir(
                service,
                &out,
                opt(&t.sources).as_deref(),
                opt(&t.types).as_deref(),
                None,
                &t.wiki_grouping,
            )
        }
        _ => {}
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
    let path = if t.incremental {
        stamped(&out, now)
    } else {
        out
    };
    // The cursor trails run start: a concurrent backup stamps rows before it commits.
    let run_start = crate::minus_secs(now, crate::export_cursor::CURSOR_OVERLAP_SECS);
    let result = service.export(&query, &t.format, &path, passphrase.as_deref())?;
    if t.incremental {
        crate::export_cursor::save_cursor(cursor_path, &cursor_key, run_start)?;
    }
    Ok(result)
}

/// Runs the named targets (all when `only` is empty), in name order. A
/// failing target is reported in its outcome and the rest still run. An
/// unknown name is a config error and runs nothing.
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
mod tests;
