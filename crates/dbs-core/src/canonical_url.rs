//! Pure URL normalizer behind `items.canonical_url` and `dbs duplicates`.
//!
//! One link saved in Raindrop, Reddit and YouTube is three rows; this maps
//! the spellings of one page onto one string so they can be grouped. The
//! original `items.url` is never touched. Rules lean toward *not* merging:
//! a false split costs a missed duplicate, a false merge hides a real item.
//!
//! Generic rules (any host): http(s) only; scheme forced to https; host
//! lowercased with a leading `www.` dropped; fragment, default port, trailing
//! slash and click-tracking parameters (`utm_*`, `fbclid`, ...) dropped. All
//! other query parameters keep their order, repeats and values (re-encoded, so
//! `a=x%26b%3Dy` and `a=x&b=y` stay distinct). Host-specific rewrites (YouTube,
//! Reddit, including their `m.`/`old.` mirrors) live in [`HOST_RULES`]; nothing
//! is assumed about AMP or mobile variants of unknown hosts.

use reqwest::Url;

/// Query parameters that only track the click, never pick the page.
/// (`ref` is deliberately absent: some sites use it to select content.)
const TRACKING_PARAMS: &[&str] = &[
    "fbclid", "gclid", "dclid", "msclkid", "mc_cid", "mc_eid", "igshid", "yclid", "_ga",
];

/// Host-specific rewrites, tried in order on the www-stripped host.
type HostRule = fn(host: &str, url: &Url) -> Option<String>;
const HOST_RULES: &[HostRule] = &[youtube, reddit];

/// Canonical form of `raw`, or `None` for anything that is not an http(s) URL.
pub fn canonical_url(raw: &str) -> Option<String> {
    let url = Url::parse(raw.trim()).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let host = strip_host_prefix(url.host_str()?);
    // A non-default port is a different authority: host rules would drop it.
    if url.port().is_none() {
        if let Some(found) = HOST_RULES.iter().find_map(|rule| rule(&host, &url)) {
            return Some(found);
        }
    }
    Some(generic(&host, &url))
}

fn strip_host_prefix(host: &str) -> String {
    let host = host.to_ascii_lowercase();
    host.strip_prefix("www.")
        .map_or(host.clone(), str::to_string)
}

fn is_tracking(key: &str) -> bool {
    key.starts_with("utm_") || TRACKING_PARAMS.contains(&key)
}

/// Form-encodes `pairs` exactly as the URL standard does, via a copy of `base`.
fn encode_query(base: &Url, pairs: &[(String, String)]) -> String {
    let mut scratch = base.clone();
    scratch.set_query(None);
    scratch.query_pairs_mut().extend_pairs(pairs);
    scratch.query().unwrap_or_default().to_string()
}

fn generic(host: &str, url: &Url) -> String {
    let pairs: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(k, _)| !is_tracking(k))
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    // https unless the port is explicit: `http://h:443` and `https://h` are
    // different authorities, and keeping the scheme makes the output stable.
    let mut out = match url.port() {
        Some(port) => format!("{}://{host}:{port}", url.scheme()),
        None => format!("https://{host}"),
    };
    out.push_str(url.path().trim_end_matches('/'));
    if !pairs.is_empty() {
        out.push('?');
        out.push_str(&encode_query(url, &pairs));
    }
    out
}

fn segments(url: &Url) -> Vec<&str> {
    url.path_segments()
        .map(|s| s.filter(|p| !p.is_empty()).collect())
        .unwrap_or_default()
}

fn watch(id: &str) -> Option<String> {
    let ok = !id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    ok.then(|| format!("https://youtube.com/watch?v={id}"))
}

/// youtu.be/ID, /watch?v=ID, /shorts|embed|live|v/ID -> one watch URL. Other
/// YouTube pages (channels, playlists) fall through to the generic rules,
/// minus the `si` share token.
fn youtube(host: &str, url: &Url) -> Option<String> {
    let seg = segments(url);
    match host {
        "youtu.be" => watch(seg.first()?),
        "youtube.com" | "m.youtube.com" | "music.youtube.com" | "youtube-nocookie.com" => {
            match seg.as_slice() {
                ["watch"] => watch(&url.query_pairs().find(|(k, _)| k == "v")?.1),
                ["shorts" | "embed" | "live" | "v", id, ..] => watch(id),
                _ => None,
            }
        }
        _ => None,
    }
}

/// redd.it/ID and any reddit mirror (`old.`, `np.`, `new.`) -> the same
/// `reddit.com/comments/ID` (+ `/_/COMMENT` for a comment permalink).
fn reddit(host: &str, url: &Url) -> Option<String> {
    let seg = segments(url);
    let id_ok = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric());
    let post = match (host, seg.as_slice()) {
        ("redd.it", [id]) => (*id, None),
        (h, rest) if reddit_host(h) => match rest {
            ["r" | "user", _, "comments", id, _, comment, ..]
            | ["comments", id, _, comment, ..] => (*id, Some(*comment)),
            ["r" | "user", _, "comments", id, ..] | ["comments", id, ..] => (*id, None),
            _ => return None,
        },
        _ => return None,
    };
    if !id_ok(post.0) || !post.1.is_none_or(id_ok) {
        return None;
    }
    let id = post.0.to_ascii_lowercase();
    Some(match post.1 {
        Some(c) => format!(
            "https://reddit.com/comments/{id}/_/{}",
            c.to_ascii_lowercase()
        ),
        None => format!("https://reddit.com/comments/{id}"),
    })
}

fn reddit_host(host: &str) -> bool {
    host == "reddit.com" || host.ends_with(".reddit.com")
}

#[cfg(test)]
mod tests {
    use super::canonical_url as c;

    #[track_caller]
    fn same(a: &str, b: &str) {
        assert_eq!(c(a), c(b), "{a} should merge with {b}");
        assert!(c(a).is_some(), "{a} should normalize");
    }

    #[track_caller]
    fn differ(a: &str, b: &str) {
        assert_ne!(c(a), c(b), "{a} must NOT merge with {b}");
    }

    #[test]
    fn strips_tracking_fragment_slash_and_www() {
        assert_eq!(
            c("HTTP://www.Example.com/a/b/?utm_source=x&b=2&a=1&fbclid=z#frag").unwrap(),
            "https://example.com/a/b?b=2&a=1"
        );
        assert_eq!(c("https://example.com").unwrap(), "https://example.com");
        assert_eq!(
            c("https://example.com:8443/x/").unwrap(),
            "https://example.com:8443/x"
        );
        assert_eq!(
            c("https://example.com:443/x").unwrap(),
            "https://example.com/x"
        );
    }

    #[test]
    fn youtube_spellings_merge() {
        let id = "dQw4w9WgXcQ";
        let want = format!("https://youtube.com/watch?v={id}");
        for u in [
            format!("https://youtu.be/{id}?si=abc&t=30"),
            format!("https://www.youtube.com/watch?v={id}&list=PL1&feature=share"),
            format!("https://m.youtube.com/watch?v={id}#t=5"),
            format!("https://music.youtube.com/watch?v={id}"),
            format!("https://youtube.com/shorts/{id}"),
            format!("https://www.youtube.com/embed/{id}"),
            format!("https://www.youtube.com/live/{id}?feature=share"),
        ] {
            assert_eq!(c(&u).as_deref(), Some(want.as_str()), "{u}");
        }
    }

    #[test]
    fn reddit_spellings_merge() {
        let want = "https://reddit.com/comments/abc123";
        for u in [
            "https://redd.it/abc123",
            "https://old.reddit.com/r/rust/comments/abc123/some_title/",
            "https://www.reddit.com/r/rust/comments/ABC123/other_slug?utm_source=share",
            "https://np.reddit.com/comments/abc123",
            "https://new.reddit.com/user/bob/comments/abc123/t/",
        ] {
            assert_eq!(c(u).as_deref(), Some(want), "{u}");
        }
        assert_eq!(
            c("https://old.reddit.com/r/rust/comments/abc123/t/xyz789/?context=3").unwrap(),
            "https://reddit.com/comments/abc123/_/xyz789"
        );
    }

    #[test]
    fn unknown_host_variants_are_not_assumed_equal() {
        differ("https://amp.example.com/story", "https://example.com/story");
        differ("https://m.example.com/story", "https://example.com/story");
        differ("https://example.com/story/amp", "https://example.com/story");
        differ(
            "https://example.com/story?amp=1",
            "https://example.com/story",
        );
        differ(
            "https://example.com/p?a=1&b=2",
            "https://example.com/p?b=2&a=1",
        );
    }

    #[test]
    fn query_values_keep_their_structure() {
        differ(
            "https://example.com/p?a=x%26b%3Dy",
            "https://example.com/p?a=x&b=y",
        );
        differ(
            "https://example.com/p?a=1&a=2",
            "https://example.com/p?a=2&a=1",
        );
        differ("https://example.com/p?a=1&a=2", "https://example.com/p?a=1");
        assert_eq!(
            c("https://example.com/p?q=a%20b%2Bc&t=%3D&utm_medium=x").unwrap(),
            "https://example.com/p?q=a+b%2Bc&t=%3D"
        );
    }

    #[test]
    fn output_is_idempotent() {
        for u in [
            "https://www.Example.com/a/b/?utm_source=x&q=a%20b%26c&q=2#f",
            "http://example.com:8080/p/?a=x%26b%3Dy",
            "https://youtu.be/dQw4w9WgXcQ?si=1",
            "http://youtube.com:443/watch?v=abc",
            "https://youtube.com:8443/watch?v=abc",
            "https://old.reddit.com/r/rust/comments/abc123/t/xyz789/?context=3",
            "https://redd.it/abc123",
            "https://m.youtube.com/shorts/dQw4w9WgXcQ",
        ] {
            let once = c(u).unwrap();
            assert_eq!(c(&once).as_deref(), Some(once.as_str()), "{u} -> {once}");
        }
    }

    #[test]
    fn false_merge_guards() {
        differ(
            "https://youtu.be/aaaaaaaaaaa",
            "https://youtu.be/bbbbbbbbbbb",
        );
        differ(
            "https://youtube.com/watch?v=aaa",
            "https://youtube.com/watch?v=bbb",
        );
        differ(
            "https://reddit.com/comments/abc1",
            "https://reddit.com/comments/abc2",
        );
        differ(
            "https://reddit.com/r/a/comments/abc1/t/c1",
            "https://reddit.com/r/a/comments/abc1/t/c2",
        );
        // A comment permalink is not its post, in either spelling.
        differ(
            "https://reddit.com/r/a/comments/abc1/t/c1",
            "https://reddit.com/comments/abc1",
        );
        differ(
            "https://reddit.com/comments/abc1/_/c1",
            "https://reddit.com/comments/abc1",
        );
        differ(
            "https://reddit.com/comments/abc1/_/c1",
            "https://reddit.com/comments/abc1/_/c2",
        );
        same(
            "https://reddit.com/comments/abc1/_/c1",
            "https://old.reddit.com/r/a/comments/abc1/t/c1/",
        );
        differ("https://example.com/Foo", "https://example.com/foo");
        differ("https://example.com/p?id=1", "https://example.com/p?id=2");
        differ("https://example.com/p?ref=a", "https://example.com/p?ref=b");
        differ("https://example.com/a", "https://example.org/a");
        differ("https://example.com:8080/a", "https://example.com/a");
        differ(
            "https://youtube.com:8443/watch?v=abc",
            "https://youtube.com/watch?v=abc",
        );
        differ(
            "https://reddit.com:8443/comments/abc1",
            "https://reddit.com/comments/abc1",
        );
        // A channel page is not a video; it must keep its own identity.
        differ("https://youtube.com/@chan", "https://youtube.com/@other");
        differ("https://blog.example.com/a", "https://example.com/a");
        // A non-reddit host must not hit the reddit rule.
        differ(
            "https://notreddit.com/comments/abc1",
            "https://reddit.com/comments/abc1",
        );
    }

    #[test]
    fn non_web_input_has_no_canonical_form() {
        for u in [
            "",
            "not a url",
            "mailto:a@b.c",
            "ftp://example.com/x",
            "javascript:alert(1)",
        ] {
            assert_eq!(c(u), None, "{u:?}");
        }
    }
}
