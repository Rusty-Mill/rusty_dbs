//! Book matching, ported from baileyrd/Library's `dedup`: decide whether two
//! book records are the same book, so you can see a title you own in two
//! stores or check a book before buying it again.
//!
//! Pure domain logic: no I/O, no storage types. Adapters (the `dbs books`
//! command) turn stored items into [`Book`]s.
//!
//! Tiers, strongest first: equal ISBN (1.0), equal normalised title (0.95),
//! then Jaro-Winkler similarity of normalised titles at or above
//! [`FUZZY_THRESHOLD`]. Title-only matches (not ISBN) are dropped when both
//! books list authors and share none. A confirmed *different* ISBN on both sides vetoes
//! the fuzzy tier only (not the exact-title tier, since editions of one
//! title share a normalised form by design): that stops "Mastering Palo Alto
//! Networks" matching "Mastering Bootstrap 4" on their shared prefix. The
//! fuzzy tier also requires equal language/number words (`c++`, `4`), so
//! "Programming C" never fuzzy-matches "Programming C++".

mod title;
use title::distinguishing_words;

pub use title::normalize_title;

/// Fuzzy title similarity needed for a match.
pub const FUZZY_THRESHOLD: f64 = 0.90;

/// One book as a store reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Book {
    /// The dbs source that holds it (`humble`, `kindle`, ...).
    pub source: String,
    /// Its id within that source.
    pub id: String,
    pub title: String,
    pub isbn: Option<String>,
    /// Author names, when the source reports them (may be empty).
    pub authors: Vec<String>,
}

/// Why two books were matched.
#[derive(Debug, Clone, PartialEq)]
pub enum Reason {
    Isbn,
    ExactTitle,
    SimilarTitle(f64),
}

impl Reason {
    pub fn confidence(&self) -> f64 {
        match self {
            Reason::Isbn => 1.0,
            Reason::ExactTitle => 0.95,
            Reason::SimilarTitle(s) => *s,
        }
    }
}

impl std::fmt::Display for Reason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Reason::Isbn => f.write_str("same ISBN"),
            Reason::ExactTitle => f.write_str("same title"),
            Reason::SimilarTitle(s) => write!(f, "similar title ({s:.2})"),
        }
    }
}

/// A book with its match keys computed once (normalising is the hot path of
/// an all-pairs scan).
struct Keyed<'a> {
    book: &'a Book,
    title: String,
    isbn: Option<String>,
    authors: Vec<String>,
}

impl<'a> Keyed<'a> {
    fn new(book: &'a Book) -> Self {
        let isbn = book
            .isbn
            .as_deref()
            .map(|i| i.chars().filter(char::is_ascii_digit).collect::<String>())
            .filter(|i| !i.is_empty());
        Self {
            book,
            title: normalize_title(&book.title),
            isbn,
            authors: book
                .authors
                .iter()
                .map(|a| normalize_title(a))
                .filter(|a| !a.is_empty())
                .collect(),
        }
    }
}

fn compare(a: &Keyed, b: &Keyed) -> Option<Reason> {
    if a.isbn.is_some() && a.isbn == b.isbn {
        return Some(Reason::Isbn);
    }
    // An untitled book has nothing to match on (and empty strings score 1.0).
    if a.title.is_empty() || b.title.is_empty() {
        return None;
    }
    // Title-only evidence is void when both sides name authors and share none.
    let authors_conflict = !a.authors.is_empty()
        && !b.authors.is_empty()
        && !a.authors.iter().any(|x| b.authors.contains(x));
    if authors_conflict {
        return None;
    }
    if a.title == b.title {
        return Some(Reason::ExactTitle);
    }
    let isbns_differ = matches!((&a.isbn, &b.isbn), (Some(x), Some(y)) if x != y);
    if isbns_differ || distinguishing_words(&a.title) != distinguishing_words(&b.title) {
        return None;
    }
    let score = strsim::jaro_winkler(&a.title, &b.title);
    (score >= FUZZY_THRESHOLD).then_some(Reason::SimilarTitle(score))
}

/// A pair of books from different sources that look like the same book.
#[derive(Debug, Clone, PartialEq)]
pub struct Pair<'a> {
    pub a: &'a Book,
    pub b: &'a Book,
    pub reason: Reason,
}

/// Every cross-source pair among `books` that matches, strongest first
/// (ties by title). Two copies within one source are not reported: a store
/// listing a book twice is that store's business, owning it in two stores
/// is the signal.
pub fn cross_source_duplicates(books: &[Book]) -> Vec<Pair<'_>> {
    let keyed: Vec<Keyed> = books.iter().map(Keyed::new).collect();
    let mut pairs = Vec::new();
    for (i, a) in keyed.iter().enumerate() {
        for b in &keyed[i + 1..] {
            if a.book.source == b.book.source {
                continue;
            }
            if let Some(reason) = compare(a, b) {
                pairs.push(Pair {
                    a: a.book,
                    b: b.book,
                    reason,
                });
            }
        }
    }
    pairs.sort_by(|x, y| {
        y.reason
            .confidence()
            .total_cmp(&x.reason.confidence())
            .then_with(|| x.a.title.cmp(&y.a.title))
    });
    pairs
}

/// Books in `owned` that match `candidate`, strongest first: the "do I
/// already have this?" check.
pub fn find_owned<'a>(owned: &'a [Book], candidate: &Book) -> Vec<(&'a Book, Reason)> {
    let cand = Keyed::new(candidate);
    let mut hits: Vec<(&Book, Reason)> = owned
        .iter()
        .filter_map(|b| compare(&cand, &Keyed::new(b)).map(|r| (b, r)))
        .collect();
    hits.sort_by(|x, y| y.1.confidence().total_cmp(&x.1.confidence()));
    hits
}

#[cfg(test)]
mod tests;
