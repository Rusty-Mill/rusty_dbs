# Connector inventory

The default build, Docker image and release workflow include the first three binaries. Only Raindrop starts enabled. `dbs init` also supplies commented examples for Reddit, YouTube and Skool. Skool needs an extra binary.

| Config type | Package and binary | Build | Source or input |
| --- | --- | --- | --- |
| `raindrop` | `dbs-connector-raindrop` | Default | Bookmarks · RAINDROP_TOKEN |
| `reddit` | `dbs-connector-reddit` | Default | Saved items · Playwright browser profile |
| `youtube` | `dbs-connector-youtube` | Default | Video lists · yt-dlp and account cookies |
| `github` | `dbs-connector-github` | Extra | Stars and gists |
| `pinboard` | `dbs-connector-pinboard` | Extra | Bookmarks |
| `readwise` | `dbs-connector-readwise` | Extra | Highlights |
| `mastodon` | `dbs-connector-mastodon` | Extra | Mastodon account |
| `bluesky` | `dbs-connector-bluesky` | Extra | Bluesky account |
| `spotify` | `dbs-connector-spotify` | Extra | Spotify library |
| `pocketcasts` | `dbs-connector-pocketcasts` | Extra | Pocket Casts account |
| `podcast` | `dbs-connector-podcast` | Extra | RSS, Atom, JSON Feed or OPML |
| `vimeo` | `dbs-connector-vimeo` | Extra | Vimeo account |
| `udemy` | `dbs-connector-udemy` | Extra | Udemy courses |
| `skool` | `dbs-connector-skool` | Extra | Skool account |
| `humble` | `dbs-connector-humble` | Extra | Humble ebooks · cookies |
| `packt` | `dbs-connector-packt` | Extra | Packt ebooks · cookies |
| `manning` | `dbs-connector-manning` | Extra | Manning books and MEAPs · cookies |
| `ebook_csv` | `dbs-connector-ebook-csv` | Extra | Kindle or manual inventory · CSV path and store |

From the checkout, run `cargo build --locked -p dbs-connector-ebook-csv`, for example. Use the [same PATH setup](../../README.md#install-the-dbs-cli) as for the CLI. From the data directory, run `dbs connectors list -v` and `dbs connectors describe ebook_csv` to inspect the installed schema and required secrets. The binary suffix can differ from the handshake type.

Use `[sources.NAME]` for each configured instance. Set `type` to the first column and keep secret values in `.env`. See [browser login](../guides/first-backup.md) and [ebook libraries](../guides/books.md).
