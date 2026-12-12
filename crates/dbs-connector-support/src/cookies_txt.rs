//! Netscape `cookies.txt` → `Cookie` request header.
//!
//! The `browser_cookies` login capture saves a session as a Netscape
//! `cookies.txt` (what yt-dlp reads). Connectors that call a site's own
//! HTTP API with a session cookie need the same file as a `Cookie` header;
//! this is that one conversion, free of I/O so it tests without a file.

use std::collections::HashMap;

/// Builds a `name=value; name=value` header from the rows of `text` whose
/// cookie domain covers `host` and that have not expired at `now_unix`
/// (session cookies, expiry 0, never expire). A name seen twice keeps its
/// last value at its first position. Malformed rows are skipped.
pub fn cookie_header(text: &str, host: &str, now_unix: i64) -> String {
    let mut order: Vec<&str> = Vec::new();
    let mut values: HashMap<&str, &str> = HashMap::new();
    for line in text.lines() {
        let line = line.strip_prefix("#HttpOnly_").unwrap_or(line);
        if line.starts_with('#') {
            continue;
        }
        let f: Vec<&str> = line.split('\t').collect();
        let [domain, _, _, _, expiry, name, value] = f[..] else {
            continue;
        };
        let live = expiry.parse::<i64>().is_ok_and(|e| e == 0 || e > now_unix);
        if !live || name.is_empty() || !domain_matches(domain, host) {
            continue;
        }
        if values.insert(name, value).is_none() {
            order.push(name);
        }
    }
    order
        .iter()
        .map(|n| format!("{n}={}", values[n]))
        .collect::<Vec<_>>()
        .join("; ")
}

/// A cookie scoped to `domain` (leading dot optional) is sent to `host`
/// when `host` is that domain or a subdomain of it.
fn domain_matches(domain: &str, host: &str) -> bool {
    let d = domain.trim_start_matches('.').to_ascii_lowercase();
    let h = host.to_ascii_lowercase();
    h == d || h.ends_with(&format!(".{d}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const JAR: &str = "# Netscape HTTP Cookie File\n\n\
        #HttpOnly_.example.com\tTRUE\t/\tTRUE\t0\tsid\tabc\n\
        www.example.com\tFALSE\t/\tFALSE\t4102444800\tpref\t1\n\
        .example.com\tTRUE\t/\tFALSE\t100\told\tx\n\
        .other.com\tTRUE\t/\tFALSE\t0\tnope\ty\n\
        .notexample.com\tTRUE\t/\tFALSE\t0\tsuffix\tz\n\
        garbage line\n";

    #[test]
    fn keeps_matching_live_cookies_only() {
        assert_eq!(
            cookie_header(JAR, "www.example.com", 1000),
            "sid=abc; pref=1"
        );
    }

    #[test]
    fn parent_domain_cookie_reaches_subdomain_but_not_reverse() {
        assert_eq!(cookie_header(JAR, "example.com", 1000), "sid=abc");
    }

    #[test]
    fn duplicate_name_keeps_last_value_first_position() {
        let jar = ".a.com\tTRUE\t/\tF\t0\tn\t1\n.a.com\tTRUE\t/\tF\t0\tm\t2\n.a.com\tTRUE\t/\tF\t0\tn\t3\n";
        assert_eq!(cookie_header(jar, "a.com", 0), "n=3; m=2");
    }

    #[test]
    fn empty_or_unmatched_yields_empty_header() {
        assert_eq!(cookie_header("", "a.com", 0), "");
        assert_eq!(cookie_header(JAR, "nowhere.org", 0), "");
    }
}
