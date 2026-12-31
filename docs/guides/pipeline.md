# Knowledge pipeline

`dbs-pipeline` writes Markdown notes separately from the SQLite backup. Build it from the checkout with `cargo build --locked -p dbs-pipeline`. Use the [debug PATH setup](../../README.md#install-the-dbs-cli) and choose a private output directory outside the checkout.

For Raindrop, supply RAINDROP_TOKEN in the process environment. Preview a small batch first.

```sh
dbs-pipeline --source raindrop --newest 5 --out raw --dry-run
```

A dry run can contact the source. Remove `--dry-run` to write notes under `raw/raindrop/`. Point `--out` at the parent directory for all sources. The shared ledger defaults to `raw/raindrop/ledger.jsonl` and tracks duplicates across sources.

Reddit uses REDDIT_SESSION_DIR and supports `--export DIR` for an unzipped data export. YouTube requires account cookies and yt-dlp. See [browser setup](first-backup.md) and `dbs-pipeline --help` for source options. The separate `dbs research` command requires the [research feature](../reference/compatibility.md). NotebookLM synthesis is unavailable because the CLI and web API still use a placeholder client.
