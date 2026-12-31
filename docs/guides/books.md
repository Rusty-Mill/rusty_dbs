# Ebook libraries

Install the [connectors](../reference/connectors.md) for your stores first.

The ebook inventory that [baileyrd/Library](https://github.com/baileyrd/Library) kept
is now native to dbs. Each store is its own connector, and each one signs in with the
same "Sign in here" button on the API keys page (the session is saved as a
`*_COOKIES_FILE`):

| Connector type | Source | Secret |
| --- | --- | --- |
| `humble` | Humble Bundle ebooks (library pages) | `HUMBLE_COOKIES_FILE` |
| `packt` | Packt ebooks (entitlements API) | `PACKT_COOKIES_FILE` |
| `manning` | Manning books and MEAPs (dashboard) | `MANNING_COOKIES_FILE` |
| `ebook_csv` | A Kindle export, or hand-kept entries: `path`, `store` | none |

All four take `enrich = true` to fill missing authors, ISBN and cover from Open Library
(off by default; it sends titles to openlibrary.org; `enrich_limit` caps lookups per run).
Then `dbs books duplicates` lists books you hold in more than one source, and
`dbs books check-bundle <url>` (or `--active`) checks a Humble bundle against your imported inventory (title matches are leads, not purchase evidence).
