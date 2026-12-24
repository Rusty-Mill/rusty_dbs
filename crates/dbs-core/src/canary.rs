//! Schema-drift canary: counts items missing a connector's declared
//! required fields, so a run that silently came back shapeless (an
//! upstream markup/API change) is flagged suspect instead of looking
//! like a success.

use crate::models::BackupItem;
use serde_json::Value;

/// When a run is suspect: more than `threshold` of at least `min_items`
/// checked items miss a required field.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Canary {
    /// Missing-item fraction (0.0-1.0) above which the run is suspect.
    pub threshold: f64,
    /// Fewest items worth judging: a tiny run is noise, not drift
    /// (keeps alert fatigue down).
    pub min_items: u64,
}

impl Default for Canary {
    fn default() -> Self {
        Self {
            threshold: 0.2,
            min_items: 20,
        }
    }
}

/// Running per-run tally against one connector's required fields.
#[derive(Debug, Default)]
pub struct CanaryTally {
    checked: u64,
    missing: u64,
}

impl CanaryTally {
    /// Counts `item` (once, however many fields it misses).
    pub fn observe(&mut self, item: &BackupItem, required: &[String]) {
        if item.deleted {
            return; // tombstones legitimately carry no payload
        }
        self.checked += 1;
        if required.iter().any(|f| is_missing(item, f)) {
            self.missing += 1;
        }
    }

    /// `Some(reason)` when the tally trips `canary`.
    pub fn verdict(&self, canary: &Canary) -> Option<String> {
        if self.checked < canary.min_items.max(1) {
            return None;
        }
        let fraction = self.missing as f64 / self.checked as f64;
        (fraction > canary.threshold).then(|| {
            format!(
                "suspect run: {}/{} items ({:.0}%) miss a required field (limit {:.0}%); \
                 the upstream shape may have changed — cursor held, so the next run refetches",
                self.missing,
                self.checked,
                fraction * 100.0,
                canary.threshold * 100.0
            )
        })
    }
}

/// `title`/`url`/`body` read the item's own fields; any other name is a
/// dotted path into `raw` (`owner.login`). Null, absent and `""` count as
/// missing.
fn is_missing(item: &BackupItem, field: &str) -> bool {
    let own = match field {
        "title" => Some(&item.title),
        "url" => Some(&item.url),
        "body" => Some(&item.body),
        _ => None,
    };
    if let Some(value) = own {
        return value.as_deref().is_none_or(str::is_empty);
    }
    let found = field
        .split('.')
        .try_fold(&item.raw, |v: &Value, key| v.get(key));
    match found {
        None | Some(Value::Null) => true,
        Some(Value::String(s)) => s.is_empty(),
        Some(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn item(raw: Value, title: Option<&str>) -> BackupItem {
        let mut i = BackupItem::new("1", "k", raw).unwrap();
        i.title = title.map(str::to_string);
        i
    }

    fn tally(good: u64, bad: u64) -> CanaryTally {
        let req = ["title".to_string(), "meta.id".to_string()];
        let mut t = CanaryTally::default();
        for _ in 0..good {
            t.observe(&item(json!({"meta": {"id": 1}}), Some("t")), &req);
        }
        for _ in 0..bad {
            t.observe(&item(json!({"meta": {}}), Some("t")), &req);
        }
        t
    }

    const C: Canary = Canary {
        threshold: 0.2,
        min_items: 10,
    };

    #[test]
    fn at_the_threshold_is_fine_one_over_is_suspect() {
        assert!(tally(8, 2).verdict(&C).is_none()); // exactly 20%
        assert!(tally(7, 3).verdict(&C).is_some()); // 30%
    }

    #[test]
    fn too_few_items_are_never_judged() {
        assert!(tally(0, 9).verdict(&C).is_none());
        assert!(tally(0, 10).verdict(&C).is_some());
    }

    #[test]
    fn missing_means_absent_null_or_empty() {
        let req = ["title".to_string()];
        let mut t = CanaryTally::default();
        t.observe(&item(json!({}), None), &req);
        t.observe(&item(json!({}), Some("")), &req);
        let raw = ["a".to_string()];
        t.observe(&item(json!({"a": null}), None), &raw);
        t.observe(&item(json!({"a": ""}), None), &raw);
        t.observe(&item(json!({"a": 0}), None), &raw);
        assert_eq!((t.checked, t.missing), (5, 4));
    }

    #[test]
    fn deleted_items_are_not_counted() {
        let mut gone = item(json!({}), None);
        gone.deleted = true;
        let mut t = CanaryTally::default();
        t.observe(&gone, &["title".to_string()]);
        assert_eq!(t.checked, 0);
    }
}
