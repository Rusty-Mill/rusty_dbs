//! `dbs check-links`: the link-rot sentinel (see `dbs_core::linkcheck`).

use dbs_core::linkcheck::{check_links, Checked, HealthStore, HttpProbe, Options};

use super::*;

const WAYBACK_BASE: &str = "https://archive.org/";

/// Flags of `dbs check-links`, bundled to keep the handler's signature short.
pub(super) struct CheckLinksArgs {
    pub limit: u32,
    pub recheck_after: String,
    pub delay_secs: u64,
    pub skip_hosts: Vec<String>,
    pub snapshot_dir: Option<PathBuf>,
    pub wayback: bool,
    pub json_out: bool,
}

/// Checks the next batch of due links; with `--snapshot-dir`, clips each
/// newly rotted page. Exit 0 normally, 1 when the run stopped because the
/// network looks down, 4 on a config/argument problem.
/// `inline(never)`: see `cmd_check_freshness` (Windows main-stack limit).
#[inline(never)]
pub(super) fn cmd_check_links(config_path: &Path, args: CheckLinksArgs) -> i32 {
    let Some(recheck_after) = dbs_core::timeutil::parse_age(&args.recheck_after) else {
        eprintln!(
            "invalid --recheck-after {:?} (use e.g. 12h, 7d)",
            args.recheck_after
        );
        return CONFIG_ERROR_EXIT_CODE;
    };
    if args.wayback && args.snapshot_dir.is_none() {
        eprintln!("--wayback needs --snapshot-dir");
        return CONFIG_ERROR_EXIT_CODE;
    }
    let cfg = match load_config(config_path) {
        Ok(cfg) => cfg,
        Err(e) => return report_config_error(&e),
    };
    let mut storage = match SqliteStorage::open(&cfg.database_location()) {
        Ok(s) => s,
        Err(e) => return report_config_error(&e),
    };
    if let Err(e) = storage.migrate() {
        return report_config_error(&e);
    }
    let timeout = std::time::Duration::from_secs(20);
    let mut probe = match HttpProbe::new(timeout, args.skip_hosts.clone()) {
        Ok(p) => p,
        Err(e) => return report_config_error(&e),
    };
    let opts = Options {
        limit: args.limit,
        recheck_after,
        host_gap: std::time::Duration::from_secs(args.delay_secs),
        skip_hosts: args.skip_hosts.clone(),
    };
    let mut report = match check_links(
        &mut storage,
        &mut probe,
        &opts,
        jiff::Timestamp::now(),
        &mut std::thread::sleep,
    ) {
        Ok(r) => r,
        Err(e) => return report_config_error(&e),
    };
    if let Some(dir) = &args.snapshot_dir {
        for c in report.checked.iter_mut().filter(|c| c.needs_snapshot) {
            snapshot(&mut storage, &probe, c, dir, args.wayback);
        }
    }
    print_report(&report, args.json_out);
    i32::from(report.aborted_offline)
}

/// Clips the page to `<dir>/<item id>.md`: the live page first, then (only
/// with `--wayback`) the newest Wayback capture. Failure is a warning; the
/// snapshot is retried the next time the link is checked.
fn snapshot(
    storage: &mut SqliteStorage,
    probe: &HttpProbe,
    c: &mut Checked,
    dir: &Path,
    wayback: bool,
) {
    let fetched = match probe.fetch_html(&c.url) {
        Ok(html) => Ok((html, dbs_clip::FetchPath::Live)),
        Err(live) if wayback => wayback_html(probe, &c.url).ok_or(live),
        Err(live) => Err(live),
    };
    let result = fetched.and_then(|(html, path)| clip_to(dir, c, &html, path));
    match result {
        Ok(file) => match storage.record_snapshot(c.item_id, &file) {
            Ok(()) => c.needs_snapshot = false,
            Err(e) => eprintln!("warning: item {}: snapshot not recorded: {e}", c.item_id),
        },
        Err(e) => eprintln!("warning: item {}: no snapshot: {e}", c.item_id),
    }
}

fn wayback_html(probe: &HttpProbe, url: &str) -> Option<(String, dbs_clip::FetchPath)> {
    let base = dbs_clip::Url::parse(WAYBACK_BASE).ok()?;
    let capture = probe.wayback_closest(&base, url)?;
    let html = probe.fetch_html(&capture).ok()?;
    Some((html, dbs_clip::FetchPath::Wayback))
}

fn clip_to(
    dir: &Path,
    c: &Checked,
    html: &str,
    fetch_path: dbs_clip::FetchPath,
) -> Result<String, String> {
    let meta = dbs_clip::SourceMeta {
        source: dbs_clip::Url::parse(&c.url).map_err(|e| e.to_string())?,
        clipped: jiff::Timestamp::now()
            .to_zoned_datetime(jiff::tz::TimeZone::UTC)
            .date(),
        fetch_path,
        key: None,
        saved: None,
        title: None,
        tags: Vec::new(),
        highlights: Vec::new(),
    };
    let clipped = dbs_clip::clip(html, &meta).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let file = dir.join(format!("{}.md", c.item_id));
    std::fs::write(&file, clipped.markdown()).map_err(|e| format!("{}: {e}", file.display()))?;
    Ok(file.display().to_string())
}

fn print_report(report: &dbs_core::linkcheck::Report, json_out: bool) {
    if json_out {
        match serde_json::to_string_pretty(report) {
            Ok(s) => println!("{s}"),
            Err(e) => eprintln!("failed to encode report as JSON: {e}"),
        }
        return;
    }
    for c in report
        .checked
        .iter()
        .filter(|c| c.rotted() || c.fail_count > 0)
    {
        let tag = if c.rotted() { "ROTTED" } else { "strike 1" };
        let err = c.probe.error.as_deref().unwrap_or("");
        println!("  [{tag}] item {} {} ({err})", c.item_id, c.url);
    }
    let rotted = report.checked.iter().filter(|c| c.rotted()).count();
    println!("checked {} link(s), {rotted} rotted", report.checked.len());
    if report.aborted_offline {
        eprintln!("stopped: several hosts were unreachable in a row; looks like the network is down (nothing recorded for them)");
    }
}
