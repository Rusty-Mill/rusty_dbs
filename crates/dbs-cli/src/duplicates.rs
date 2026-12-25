//! `dbs duplicates` and `dbs canonicalize`: cross-source link duplicates
//! (see `dbs_core::canonical_url`).

use super::*;

/// Opens and migrates the configured database.
fn open_storage(config_path: &Path) -> Result<SqliteStorage, i32> {
    let cfg = load_config(config_path).map_err(|e| report_config_error(&e))?;
    let mut storage =
        SqliteStorage::open(&cfg.database_location()).map_err(|e| report_config_error(&e))?;
    storage.migrate().map_err(|e| report_config_error(&e))?;
    Ok(storage)
}

/// `dbs canonicalize`: recompute every item's canonical URL.
pub(super) fn cmd_canonicalize(config_path: &Path, json_out: bool) -> i32 {
    let mut storage = match open_storage(config_path) {
        Ok(s) => s,
        Err(code) => return code,
    };
    let report = match storage.backfill_canonical_urls() {
        Ok(r) => r,
        Err(e) => return report_config_error(&e),
    };
    if json_out {
        println!(
            "{}",
            serde_json::to_string_pretty(&report).unwrap_or_default()
        );
    } else {
        println!(
            "Scanned {} items, updated {} canonical URLs.",
            report.scanned, report.updated
        );
    }
    0
}

/// `dbs duplicates`: links saved in more than one source.
pub(super) fn cmd_duplicates(config_path: &Path, limit: u32, json_out: bool) -> i32 {
    let storage = match open_storage(config_path) {
        Ok(s) => s,
        Err(code) => return code,
    };
    let groups = match storage.cross_source_duplicates(limit) {
        Ok(g) => g,
        Err(e) => return report_config_error(&e),
    };
    if json_out {
        println!(
            "{}",
            serde_json::to_string_pretty(&groups).unwrap_or_default()
        );
        return 0;
    }
    if groups.is_empty() {
        println!(
            "No links are saved in more than one source (run `dbs canonicalize` after upgrading)."
        );
        return 0;
    }
    for g in &groups {
        println!("{}", g.canonical_url);
        for i in &g.items {
            println!(
                "  #{:<6} [{}] {}",
                i.id,
                i.source,
                i.title.as_deref().unwrap_or(&i.url)
            );
        }
    }
    0
}
