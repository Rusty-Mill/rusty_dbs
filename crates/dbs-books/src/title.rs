//! Title normalisation: lowercase, drop a trailing publisher suffix, a
//! parenthetical year, edition markers and a leading article, then reduce to
//! single-spaced alphanumeric words. Pragmatic string passes, not NLP: good
//! enough to match "The Rust Programming Language, 2nd Edition (2023)" with
//! "Rust Programming Language".
//!
//! `+` and `#` are spelled out (`c++` -> `cplusplus`, `c#` -> `csharp`) so
//! "Programming C", "Programming C++" and "Programming C#" stay distinct.

const PUBLISHERS: [&str; 5] = ["o'reilly", "packt", "manning", "apress", "no starch press"];

/// See the module docs.
pub fn normalize_title(title: &str) -> String {
    let lower = strip_publisher_suffix(&title.to_lowercase())
        .replace('+', "plus")
        .replace('#', "sharp");
    let words: Vec<String> = strip_parenthetical_years(&lower)
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|w| !w.is_empty())
        .map(str::to_string)
        .collect();
    let words = strip_editions(&words);
    let skip = usize::from(matches!(
        words.first().map(String::as_str),
        Some("the" | "a" | "an")
    ));
    words[skip..].join(" ")
}

/// `"title - packt"` / `"title: manning"` -> `"title"`.
fn strip_publisher_suffix(s: &str) -> &str {
    let Some(cut) = s.rfind(['-', ':']) else {
        return s;
    };
    let tail = s[cut + 1..].trim();
    if PUBLISHERS.contains(&tail) {
        s[..cut].trim_end()
    } else {
        s
    }
}

/// Removes `(1999)`-style groups (a year from 1900 to 2099, spaces allowed inside).
fn strip_parenthetical_years(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(open) = rest.find('(') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        match after.find(')') {
            Some(close) if is_year(after[..close].trim()) => rest = &after[close + 1..],
            _ => {
                out.push('(');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

fn is_year(s: &str) -> bool {
    s.len() == 4
        && (s.starts_with("19") || s.starts_with("20"))
        && s.bytes().all(|b| b.is_ascii_digit())
}

/// Drops `2nd edition`, `3rd ed`, `revised|updated|new edition`.
fn strip_editions(words: &[String]) -> Vec<String> {
    let ordinal = |w: &str| {
        let digits = w.trim_end_matches(|c: char| c.is_ascii_alphabetic());
        let suffix = &w[digits.len()..];
        !digits.is_empty()
            && digits.bytes().all(|b| b.is_ascii_digit())
            && matches!(suffix, "st" | "nd" | "rd" | "th")
    };
    let mut out = Vec::with_capacity(words.len());
    let mut i = 0;
    while i < words.len() {
        let w = words[i].as_str();
        let next = words.get(i + 1).map(String::as_str);
        let marker = (ordinal(w) && matches!(next, Some("edition" | "ed")))
            || (matches!(w, "revised" | "updated" | "new") && next == Some("edition"));
        if marker {
            i += 2;
        } else {
            out.push(words[i].clone());
            i += 1;
        }
    }
    out
}

/// Words that say which book a title is (a language such as `cplusplus`, or
/// a number such as `4` in "Bootstrap 4"). Titles that differ in these are
/// different books however alike the rest reads, so the fuzzy tier requires
/// them to be equal.
pub(crate) fn distinguishing_words(normalized: &str) -> Vec<&str> {
    let mut v: Vec<&str> = normalized
        .split(' ')
        .filter(|w| {
            w.bytes().any(|b| b.is_ascii_digit()) || w.ends_with("plus") || w.ends_with("sharp")
        })
        .collect();
    v.sort_unstable();
    v
}
