//! Netscape `cookies.txt` → `Cookie` request header.
//!
//! The `browser_cookies` login capture saves a session as a Netscape
//! `cookies.txt` (what yt-dlp reads). Connectors that call a site's own
//! HTTP API with a session cookie need the same file as a `Cookie` header;
//! this is that one conversion, free of I/O so it tests without a file.
//!
//! Scope is honoured as a browser would for an HTTPS request: a row's
//! include-subdomains flag (host-only cookies match their exact host) and
//! path (a prefix of the request path) both have to fit.

use std::collections::HashMap;

/// Builds a `name=value; name=value` header from the rows of `text` that
/// apply to a request for `path` on `host` and have not expired at `now_unix`
/// (session cookies, expiry 0, never expire). A name seen twice keeps its
/// last value at its first position. Malformed rows are skipped.
pub fn cookie_header(text: &str, host: &str, path: &str, now_unix: i64) -> String {
    let mut order: Vec<&str> = Vec::new();
    let mut values: HashMap<&str, &str> = HashMap::new();
    for line in text.lines() {
        let line = line.strip_prefix("#HttpOnly_").unwrap_or(line);
        if line.starts_with('#') {
            continue;
        }
        let f: Vec<&str> = line.split('\t').collect();
        let [domain, subdomains, cookie_path, _, expiry, name, value] = f[..] else {
            continue;
        };
        let live = expiry.parse::<i64>().is_ok_and(|e| e == 0 || e > now_unix);
        let in_scope =
            domain_matches(domain, subdomains == "TRUE", host) && path_matches(cookie_path, path);
        if !live || name.is_empty() || !in_scope {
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

/// Why `name` is missing from a cookie header built from `text`, for an error
/// message: names counts and scope only, never a value.
pub fn cookie_diagnosis(text: &str, name: &str, now_unix: i64) -> String {
    let mut total = 0;
    let mut found = Vec::new();
    for line in text.lines() {
        let line = line.strip_prefix("#HttpOnly_").unwrap_or(line);
        if line.starts_with('#') {
            continue;
        }
        let f: Vec<&str> = line.split('\t').collect();
        let [domain, _, path, _, expiry, n, _] = f[..] else {
            continue;
        };
        total += 1;
        if n != name {
            continue;
        }
        let state = match expiry.parse::<i64>() {
            Ok(e) if e == 0 || e > now_unix => "live",
            Ok(_) => "expired",
            Err(_) => "bad expiry",
        };
        found.push(format!("{state} on {domain}{path}"));
    }
    match found.as_slice() {
        [] => format!("not among the file's {total} cookies — the sign-in was not completed"),
        _ => format!("only {} (not usable for this request)", found.join(", ")),
    }
}

/// A cookie for `domain` is sent to `host` when `host` is that domain or,
/// if the row allows subdomains, a subdomain of it.
fn domain_matches(domain: &str, subdomains: bool, host: &str) -> bool {
    let d = domain.trim_start_matches('.').to_ascii_lowercase();
    let h = host.to_ascii_lowercase();
    h == d || (subdomains && h.ends_with(&format!(".{d}")))
}

/// RFC 6265 path-match: the cookie path is the request path or a `/`-bounded prefix.
fn path_matches(cookie_path: &str, request_path: &str) -> bool {
    let c = if cookie_path.is_empty() {
        "/"
    } else {
        cookie_path
    };
    request_path == c
        || (request_path.starts_with(c)
            && (c.ends_with('/') || request_path[c.len()..].starts_with('/')))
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
            cookie_header(JAR, "www.example.com", "/", 1000),
            "sid=abc; pref=1"
        );
    }

    #[test]
    fn parent_domain_cookie_reaches_subdomain_but_host_only_does_not_reach_parent() {
        assert_eq!(cookie_header(JAR, "example.com", "/", 1000), "sid=abc");
    }

    #[test]
    fn host_only_cookie_is_not_sent_to_a_subdomain() {
        let jar = "packtpub.com\tFALSE\t/\tTRUE\t0\tsess\troot\n";
        assert_eq!(cookie_header(jar, "subscription.packtpub.com", "/", 0), "");
        assert_eq!(cookie_header(jar, "packtpub.com", "/", 0), "sess=root");
    }

    #[test]
    fn path_scope_is_a_slash_bounded_prefix() {
        let jar = ".a.com\tTRUE\t/login\tF\t0\tl\t1\n.a.com\tTRUE\t/api\tF\t0\ta\t2\n";
        assert_eq!(cookie_header(jar, "a.com", "/api/v1/x", 0), "a=2");
        assert_eq!(cookie_header(jar, "a.com", "/apix", 0), "");
        assert_eq!(cookie_header(jar, "a.com", "/login", 0), "l=1");
    }

    #[test]
    fn duplicate_name_keeps_last_value_first_position() {
        let jar = ".a.com\tTRUE\t/\tF\t0\tn\t1\n.a.com\tTRUE\t/\tF\t0\tm\t2\n.a.com\tTRUE\t/\tF\t0\tn\t3\n";
        assert_eq!(cookie_header(jar, "a.com", "/", 0), "n=3; m=2");
    }

    #[test]
    fn diagnosis_says_missing_expired_or_out_of_scope() {
        let jar = ".a.com\tTRUE\t/\tF\t0\tother\tv\n.b.com\tTRUE\t/x\tF\t5\ts\tv\n";
        assert_eq!(
            cookie_diagnosis(jar, "nope", 10),
            "not among the file's 2 cookies — the sign-in was not completed"
        );
        assert_eq!(
            cookie_diagnosis(jar, "s", 10),
            "only expired on .b.com/x (not usable for this request)"
        );
    }

    #[test]
    fn empty_or_unmatched_yields_empty_header() {
        assert_eq!(cookie_header("", "a.com", "/", 0), "");
        assert_eq!(cookie_header(JAR, "nowhere.org", "/", 0), "");
    }
}
