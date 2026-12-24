//! "What's new and what vanished": a per-run change digest built from the
//! stored revisions and soft-deletes (card #1973).
//!
//! Pure logic only — [`crate::storage::SqliteStorage::latest_run_changes`]
//! supplies the raw rows, [`build_digest`] classifies them and
//! [`render_markdown`] formats them. Counter-only upstream churn never
//! reaches here: volatile fields are stripped before hashing, so such an
//! edit writes no revision (and a revision whose rendered text is
//! identical to its predecessor is dropped again here as a second guard).

use serde::Serialize;
use serde_json::Value;

/// One stored revision written by the run, plus its predecessor's text.
#[derive(Debug, Clone, PartialEq)]
pub struct RawChange {
    pub external_id: String,
    pub url: Option<String>,
    pub revision: i64,
    /// `created`, `updated`, `deleted` or `undeleted`.
    pub kind: String,
    pub title: Option<String>,
    pub raw_json: String,
    /// Previous revision's title/payload; `None` when pruned or first.
    pub prev_title: Option<String>,
    pub prev_raw_json: Option<String>,
}

/// A finished run and the revisions it wrote.
#[derive(Debug, Clone, PartialEq)]
pub struct RunChanges {
    pub source: String,
    pub run_id: i64,
    pub finished_at: Option<String>,
    /// Live items the source held just before this run (approximate if a
    /// newer run is in flight).
    pub known_before: u64,
    pub changes: Vec<RawChange>,
}

/// An edited item with a bounded line diff (`-old` / `+new`).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Edit {
    pub item: String,
    pub diff: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct SourceDigest {
    pub source: String,
    pub run_id: i64,
    pub finished_at: Option<String>,
    pub added: Vec<String>,
    pub edited: Vec<Edit>,
    pub deleted_upstream: Vec<String>,
    pub restored: Vec<String>,
    /// Deletions were withheld: the run deleted more than the safety
    /// fraction of what the source held (a truncated listing, not news).
    pub deletes_suppressed: Option<u64>,
}

impl SourceDigest {
    pub fn is_empty(&self) -> bool {
        self.added.is_empty()
            && self.edited.is_empty()
            && self.deleted_upstream.is_empty()
            && self.restored.is_empty()
            && self.deletes_suppressed.is_none()
    }
}

fn label(c: &RawChange) -> String {
    let name = c.title.as_deref().filter(|t| !t.is_empty());
    let name = name.unwrap_or(&c.external_id);
    match &c.url {
        Some(u) if !u.is_empty() => format!("[{name}]({u})"),
        _ => name.to_string(),
    }
}

/// Pretty-printed payload lines, preceded by the title when present.
fn text_lines(title: Option<&str>, raw: &str) -> Vec<String> {
    let mut out: Vec<String> = title.map(|t| format!("title: {t}")).into_iter().collect();
    match serde_json::from_str::<Value>(raw).and_then(|v| serde_json::to_string_pretty(&v)) {
        Ok(s) => out.extend(s.lines().map(str::to_string)),
        Err(_) => out.extend(raw.lines().map(str::to_string)),
    }
    out
}

/// Largest `n * m` LCS table [`line_diff`] will build (4 MiB of `u32`s);
/// beyond it the diff degrades to a one-line size summary.
const MAX_LCS_CELLS: usize = 1 << 20;

/// Changed lines between `old` and `new` via a longest-common-subsequence
/// walk, as `-`/`+` lines, truncated to `max` with a trailing marker.
/// Common head and tail lines are trimmed first; memory is bounded by
/// [`MAX_LCS_CELLS`].
pub fn line_diff(old: &[String], new: &[String], max: usize) -> Vec<String> {
    let head = old.iter().zip(new).take_while(|(a, b)| a == b).count();
    let (old, new) = (&old[head..], &new[head..]);
    let tail = old
        .iter()
        .rev()
        .zip(new.iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let (old, new) = (&old[..old.len() - tail], &new[..new.len() - tail]);
    let (n, m) = (old.len(), new.len());
    if n.saturating_mul(m) > MAX_LCS_CELLS {
        return vec![format!("... too large to diff: -{n} +{m} lines")];
    }
    let mut lcs = vec![vec![0u32; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            lcs[i][j] = if old[i] == new[j] {
                lcs[i + 1][j + 1] + 1
            } else {
                lcs[i + 1][j].max(lcs[i][j + 1])
            };
        }
    }
    let (mut i, mut j) = (0, 0);
    let mut out = Vec::new();
    while i < n || j < m {
        if i < n && j < m && old[i] == new[j] {
            i += 1;
            j += 1;
        } else if j < m && (i == n || lcs[i][j + 1] >= lcs[i + 1][j]) {
            out.push(format!("+{}", new[j]));
            j += 1;
        } else {
            out.push(format!("-{}", old[i]));
            i += 1;
        }
    }
    if out.len() > max {
        let more = out.len() - max;
        out.truncate(max);
        out.push(format!("... {more} more changed lines"));
    }
    out
}

/// Classifies one run's revisions. `safety_fraction` is the engine's
/// `sweep_safety_fraction`; `max_diff_lines` bounds each edit's diff.
pub fn build_digest(run: &RunChanges, safety_fraction: f64, max_diff_lines: usize) -> SourceDigest {
    let mut d = SourceDigest {
        source: run.source.clone(),
        run_id: run.run_id,
        finished_at: run.finished_at.clone(),
        ..Default::default()
    };
    let mut deleted = Vec::new();
    for c in &run.changes {
        match c.kind.as_str() {
            "created" => d.added.push(label(c)),
            // Revision 1 as `deleted` is an item first seen already
            // deleted upstream: a tombstone, not something that vanished.
            "deleted" if c.revision > 1 => deleted.push(label(c)),
            "undeleted" => d.restored.push(label(c)),
            "updated" => {
                let new = text_lines(c.title.as_deref(), &c.raw_json);
                let old = c
                    .prev_raw_json
                    .as_deref()
                    .map(|r| text_lines(c.prev_title.as_deref(), r));
                let diff = old
                    .map(|o| line_diff(&o, &new, max_diff_lines))
                    .unwrap_or_default();
                if c.prev_raw_json.is_some() && diff.is_empty() {
                    continue; // identical text: churn, not an edit
                }
                d.edited.push(Edit {
                    item: label(c),
                    diff,
                });
            }
            _ => {}
        }
    }
    let n = deleted.len() as u64;
    if n > 0 && n as f64 > run.known_before as f64 * safety_fraction {
        d.deletes_suppressed = Some(n);
    } else {
        d.deleted_upstream = deleted;
    }
    d
}

/// Markdown digest; sources with no news are omitted.
pub fn render_markdown(digests: &[SourceDigest]) -> String {
    let mut out = String::from("# What's new\n");
    let mut any = false;
    for d in digests.iter().filter(|d| !d.is_empty()) {
        any = true;
        out.push_str(&format!("\n## {} (run {})\n", d.source, d.run_id));
        section(&mut out, "Added", &d.added);
        if !d.edited.is_empty() {
            out.push_str(&format!("\n### Edited ({})\n", d.edited.len()));
            for e in &d.edited {
                out.push_str(&format!("- {}\n", e.item));
                if !e.diff.is_empty() {
                    out.push_str("  ```diff\n");
                    for l in &e.diff {
                        out.push_str(&format!("  {l}\n"));
                    }
                    out.push_str("  ```\n");
                }
            }
        }
        section(&mut out, "Deleted upstream", &d.deleted_upstream);
        section(&mut out, "Restored", &d.restored);
        if let Some(n) = d.deletes_suppressed {
            out.push_str(&format!(
                "\n> {n} deletions withheld: that is more than the safety fraction of \
                 the source, so the upstream listing is probably incomplete.\n"
            ));
        }
    }
    if !any {
        out.push_str("\nNo changes.\n");
    }
    out
}

fn section(out: &mut String, title: &str, items: &[String]) {
    if items.is_empty() {
        return;
    }
    out.push_str(&format!("\n### {title} ({})\n", items.len()));
    for i in items {
        out.push_str(&format!("- {i}\n"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ch(id: &str, kind: &str, raw: &str, prev: Option<&str>) -> RawChange {
        RawChange {
            external_id: id.into(),
            revision: 2,
            url: None,
            kind: kind.into(),
            title: Some(format!("T{id}")),
            raw_json: raw.into(),
            prev_title: Some(format!("T{id}")),
            prev_raw_json: prev.map(str::to_string),
        }
    }

    fn run(known: u64, changes: Vec<RawChange>) -> RunChanges {
        RunChanges {
            source: "s".into(),
            run_id: 7,
            finished_at: None,
            known_before: known,
            changes,
        }
    }

    #[test]
    fn classifies_added_edited_deleted_restored() {
        let r = run(
            100,
            vec![
                ch("1", "created", "{}", None),
                ch(
                    "2",
                    "updated",
                    r#"{"body":"new"}"#,
                    Some(r#"{"body":"old"}"#),
                ),
                ch("3", "deleted", "{}", Some("{}")),
                ch("4", "undeleted", "{}", Some("{}")),
            ],
        );
        let d = build_digest(&r, 0.5, 20);
        assert_eq!(d.added, ["T1"]);
        assert_eq!(d.deleted_upstream, ["T3"]);
        assert_eq!(d.restored, ["T4"]);
        assert_eq!(d.edited.len(), 1);
        assert!(d.edited[0]
            .diff
            .contains(&"-  \"body\": \"old\"".to_string()));
        assert!(d.edited[0]
            .diff
            .contains(&"+  \"body\": \"new\"".to_string()));
    }

    #[test]
    fn identical_text_update_is_not_an_edit() {
        let r = run(
            10,
            vec![ch("1", "updated", r#"{"a":1}"#, Some(r#"{"a":1}"#))],
        );
        assert!(build_digest(&r, 0.5, 20).is_empty());
    }

    #[test]
    fn mass_delete_is_suppressed_not_listed() {
        let changes = (0..6)
            .map(|i| ch(&i.to_string(), "deleted", "{}", None))
            .collect();
        let d = build_digest(&run(10, changes), 0.5, 20);
        assert!(d.deleted_upstream.is_empty());
        assert_eq!(d.deletes_suppressed, Some(6));
        assert!(render_markdown(&[d]).contains("6 deletions withheld"));
    }

    #[test]
    fn deletes_at_the_threshold_are_listed() {
        let changes = (0..5)
            .map(|i| ch(&i.to_string(), "deleted", "{}", None))
            .collect();
        let d = build_digest(&run(10, changes), 0.5, 20);
        assert_eq!(d.deleted_upstream.len(), 5);
        assert_eq!(d.deletes_suppressed, None);
    }

    #[test]
    fn first_seen_tombstone_is_not_deletion_news() {
        let mut t = ch("1", "deleted", "{}", None);
        t.revision = 1;
        let d = build_digest(
            &run(10, vec![t, ch("2", "deleted", "{}", Some("{}"))]),
            0.5,
            20,
        );
        assert_eq!(d.deleted_upstream, ["T2"]);
    }

    #[test]
    fn huge_diff_is_bounded_not_allocated() {
        let old: Vec<String> = (0..5000).map(|i| format!("a{i}")).collect();
        let new: Vec<String> = (0..5000).map(|i| format!("b{i}")).collect();
        assert_eq!(
            line_diff(&old, &new, 0),
            ["... too large to diff: -5000 +5000 lines"]
        );
    }

    #[test]
    fn diff_is_truncated() {
        let old: Vec<String> = (0..10).map(|i| format!("a{i}")).collect();
        let new: Vec<String> = (0..10).map(|i| format!("b{i}")).collect();
        let d = line_diff(&old, &new, 4);
        assert_eq!(d.len(), 5);
        assert_eq!(d[4], "... 16 more changed lines");
    }

    #[test]
    fn empty_digest_says_no_changes() {
        assert!(render_markdown(&[]).contains("No changes."));
    }

    #[test]
    fn renders_links_and_sections() {
        let mut c = ch("1", "created", "{}", None);
        c.url = Some("https://x/1".into());
        let md = render_markdown(&[build_digest(&run(5, vec![c]), 0.5, 20)]);
        assert!(md.contains("### Added (1)\n- [T1](https://x/1)"));
    }
}
