use super::*;

fn book(source: &str, id: &str, title: &str, isbn: Option<&str>) -> Book {
    Book {
        source: source.into(),
        id: id.into(),
        title: title.into(),
        isbn: isbn.map(str::to_string),
        authors: Vec::new(),
    }
}

#[test]
fn normalize_strips_article_edition_year_and_publisher() {
    let n = normalize_title;
    assert_eq!(
        n("The Rust Programming Language, 2nd Edition (2023)"),
        "rust programming language"
    );
    assert_eq!(n("Learning Go - Packt"), "learning go");
    assert_eq!(n("Dune: Manning"), "dune");
    assert_eq!(n("Algorithms 3rd ed. Revised Edition"), "algorithms");
    assert_eq!(n("  A   Tale (of) Two—Cities! "), "tale of two cities");
    assert_eq!(n("Anything (Volume 2)"), "anything volume 2");
    assert_eq!(n("Rust 2021 (2021)"), "rust 2021");
}

#[test]
fn isbn_beats_everything_and_ignores_formatting() {
    let owned = vec![book(
        "humble",
        "1",
        "Totally Different",
        Some("978-1-4920-5259-3"),
    )];
    let hits = find_owned(
        &owned,
        &book("packt", "2", "Whatever", Some("9781492052593")),
    );
    assert_eq!(hits[0].1, Reason::Isbn);
}

#[test]
fn exact_title_matches_across_editions_despite_different_isbns() {
    let a = book(
        "packt",
        "1",
        "Programming Rust, 2nd Edition",
        Some("9781492052593"),
    );
    let b = book("kindle", "2", "Programming Rust", Some("9781491927281"));
    assert_eq!(
        cross_source_duplicates(&[a, b])[0].reason,
        Reason::ExactTitle
    );
}

#[test]
fn similar_titles_match_but_a_confirmed_different_isbn_vetoes_the_fuzzy_tier() {
    let a = book("a", "1", "Mastering Palo Alto Networks", None);
    let b = book("b", "2", "Mastering Palo Alto Network", None);
    assert!(matches!(
        cross_source_duplicates(&[a.clone(), b])[0].reason,
        Reason::SimilarTitle(_)
    ));

    let c = book(
        "c",
        "3",
        "Mastering Palo Alto Network",
        Some("9781111111111"),
    );
    let d = book(
        "a",
        "4",
        "Mastering Palo Alto Networks",
        Some("9782222222222"),
    );
    assert!(cross_source_duplicates(&[c, d]).is_empty());
}

#[test]
fn unrelated_titles_do_not_match() {
    let owned = vec![book("a", "1", "Rust in Action", None)];
    assert!(find_owned(&owned, &book("b", "2", "Cooking for Engineers", None)).is_empty());
}

#[test]
fn same_source_pairs_are_ignored_and_results_are_strongest_first() {
    let books = vec![
        book("humble", "1", "Same Title", None),
        book("humble", "2", "Same Title", None),
        book("packt", "3", "Isbn Book", Some("9780000000001")),
        book("kindle", "4", "Other", Some("9780000000001")),
        book("kindle", "5", "Same Title", None),
    ];
    let pairs = cross_source_duplicates(&books);
    assert_eq!(pairs.len(), 3); // humble1~kindle5, humble2~kindle5, packt3~kindle4
    assert_eq!(pairs[0].reason, Reason::Isbn);
    assert!(pairs.iter().all(|p| p.a.source != p.b.source));
}

#[test]
fn empty_titles_never_match_each_other() {
    let books = vec![book("a", "1", "", None), book("b", "2", "", None)];
    assert!(cross_source_duplicates(&books).is_empty());
}

#[test]
fn languages_and_numbers_keep_titles_distinct() {
    let t = |title: &str| book(title, "1", title, None);
    for (a, b) in [
        ("Programming C", "Programming C++"),
        ("Programming C#", "Programming C++"),
        ("Programming C", "Programming C#"),
        ("Mastering Bootstrap 4", "Mastering Bootstrap 5"),
    ] {
        assert_ne!(normalize_title(a), normalize_title(b), "{a} vs {b}");
        assert!(
            cross_source_duplicates(&[t(a), t(b)]).is_empty(),
            "{a} vs {b}"
        );
    }
    assert_eq!(normalize_title("Programming C++"), "programming cplusplus");
    assert_eq!(normalize_title("Programming C#"), "programming csharp");
}

#[test]
fn same_title_with_disjoint_authors_is_not_a_match() {
    let mut a = book("humble", "1", "Clean Code", None);
    let mut b = book("packt", "2", "Clean Code", None);
    a.authors = vec!["Robert C. Martin".into()];
    b.authors = vec!["Someone Else".into()];
    assert!(cross_source_duplicates(&[a.clone(), b.clone()]).is_empty());
    assert!(find_owned(&[a.clone()], &b).is_empty());
    b.authors = vec!["robert c. martin".into()];
    assert_eq!(cross_source_duplicates(&[a, b]).len(), 1);
}

#[test]
fn an_empty_inventory_owns_nothing() {
    assert!(find_owned(&[], &book("bundle", "x", "Anything", None)).is_empty());
}
