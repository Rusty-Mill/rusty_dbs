use super::*;

const BUNDLE_PAGE: &str = r#"<html><body><script id="webpack-bundle-page-data" type="application/json">
{"bundleData": {"basic_data": {"human_name": "Humble Tech Book Bundle: Rust"},
 "tier_item_data": {
  "rust_in_action": {"human_name": "Rust in Action", "item_content_type": "ebook",
     "developers": [{"developer-name": "Tim McNamara"}]},
  "programming_rust": {"human_name": "Programming Rust", "item_content_type": "ebook",
     "developers": [{"developer-name": "Jim Blandy"}, {"developer-name": "Jason Orendorff"}]},
  "savethechildren": {"human_name": "Save the Children", "developers": []}}}}
</script></body></html>"#;

const LISTING: &str = r#"<html><body><script id="landingPage-json-data" type="application/json">
{"data": {"books": {"mosaic": [
 {"products": [
   {"category": "bundle", "product_url": "/books/tech-career-library"},
   {"category": "bundle", "product_url": "/books/software-architecture"},
   {"category": "storefront", "product_url": "/store/some-single-book"}]},
 {"products": [{"category": "bundle", "product_url": "/books/tech-career-library"}]}]}}}
</script></body></html>"#;

#[test]
fn a_bundle_page_lists_only_ebooks_sorted_with_authors() {
    let c = parse_bundle_page(BUNDLE_PAGE).unwrap();
    assert_eq!(c.bundle_name, "Humble Tech Book Bundle: Rust");
    assert_eq!(
        c.items,
        [
            BundleItem {
                title: "Programming Rust".into(),
                authors: vec!["Jim Blandy".into(), "Jason Orendorff".into()]
            },
            BundleItem {
                title: "Rust in Action".into(),
                authors: vec!["Tim McNamara".into()]
            },
        ]
    );
}

#[test]
fn the_listing_yields_deduped_sorted_bundle_urls_only() {
    assert_eq!(
        parse_active_bundle_urls(LISTING).unwrap(),
        [
            "https://www.humblebundle.com/books/software-architecture",
            "https://www.humblebundle.com/books/tech-career-library"
        ]
    );
}

#[test]
fn other_pages_are_errors_naming_the_missing_tag() {
    let e = parse_bundle_page("<html>nope</html>").unwrap_err();
    assert!(e.0.contains("webpack-bundle-page-data"), "{e}");
    assert!(parse_active_bundle_urls("<html>nope</html>")
        .unwrap_err()
        .0
        .contains("landingPage-json-data"));
    let broken = r#"<script id="webpack-bundle-page-data">{"bundleData": 3}</script>"#;
    assert!(parse_bundle_page(broken).is_err());
}

#[test]
fn only_https_humblebundle_hosts_are_accepted() {
    assert!(validate_bundle_url("https://www.humblebundle.com/books/x").is_ok());
    assert!(validate_bundle_url("https://humblebundle.com/books/x").is_ok());
    assert!(validate_bundle_url("http://www.humblebundle.com/books/x").is_err());
    assert!(validate_bundle_url("https://humblebundle.com.evil.example/books/x").is_err());
    assert!(validate_bundle_url("https://evil.example.com/books/x").is_err());
    assert!(validate_bundle_url("not a url").is_err());
}

#[test]
fn fiction_heuristic_matches_words_and_phrases() {
    for t in [
        "Batman: The Long Halloween (Comics)",
        "Saga, Vol. 1 (Graphic Novel)",
        "Neuromancer: A Novel",
        "The Fantasy & Science Fiction Megapack",
        "Attack on Titan Manga Collection",
        "Best Sci-Fi Short Story Collection",
    ] {
        assert!(is_fiction_or_comic(t), "{t}");
    }
    for t in [
        "Programming Rust",
        "Rust in Action",
        "Kubernetes Patterns",
        "Novelty Algorithms",
    ] {
        assert!(!is_fiction_or_comic(t), "{t}");
    }
}

#[test]
fn exclusion_terms_match_case_insensitively_and_ignore_blanks() {
    let terms = vec!["software".to_string(), "board game".to_string()];
    assert!(matches_excluded("Humble Software Bundle", &terms));
    assert!(matches_excluded(
        "The Humble Board Game Design Bundle",
        &terms
    ));
    assert!(!matches_excluded("Humble Tech Book Bundle: Rust", &terms));
    assert!(!matches_excluded("Any", &[]));
    assert!(!matches_excluded("Any", &["  ".to_string(), String::new()]));
}

#[test]
fn a_non_success_status_is_an_error_not_a_parse_attempt() {
    let mut server = mockito::Server::new();
    let _m = server.mock("GET", "/books/x").with_status(404).create();
    let e = fetch_page(&client().unwrap(), &format!("{}/books/x", server.url())).unwrap_err();
    assert!(e.0.contains("404"), "{e}");
    let _ok = server
        .mock("GET", "/books/y")
        .with_body(BUNDLE_PAGE)
        .create();
    let html = fetch_page(&client().unwrap(), &format!("{}/books/y", server.url())).unwrap();
    assert_eq!(parse_bundle_page(&html).unwrap().items.len(), 2);
}
