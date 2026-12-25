# rusty_dbs

A Rust reimplementation of
[baileyrd/Daily-Backup-System](https://github.com/baileyrd/Daily-Backup-System)
(pinned `@6cc6491`): incremental, multi-source backups into a local SQLite
database, with a CLI, an optional local web UI, and 15 connectors.

## Capabilities

- `incremental-backup`: Incremental multi-source backups into a local SQLite database
- `source-connectors`: 15 source connectors, including Reddit, YouTube and Raindrop
- `backup-cli`: Command-line interface for backup, status and item inspection
- `backup-web-ui`: Optional local web UI with source login and export

## Status

Feature parity with the pinned reference — every module in
[`gap-analysis.md`](./gap-analysis.md) is marked Done (14 connectors, CLI,
web UI, exports, plugin/config machinery from [`docs/adr/`](./docs/adr/)).
Recent changes: [`RELEASE_NOTES.md`](./RELEASE_NOTES.md); older history is in
`git log`.

## Install the `dbs` CLI

Tagged releases publish archives for Linux (x86_64, arm64) and
Windows (x86_64), each holding `dbs` and the raindrop, reddit and youtube connectors
side by side, plus `SHA256SUMS`. There is no macOS build yet; use `cargo install`. On Linux:

```bash
curl -fsSL https://github.com/baileyrd/rusty_dbs/releases/latest/download/install.sh | sh
dbs init                    # writes dbs.toml with the sources enabled
dbs capture <source-name>   # log in on your own computer, then Import the file in the web UI
```

On Windows, unzip the release archive and put the folder on `PATH`. Docker
(bundles Python, Playwright/Chromium and yt-dlp):

```bash
docker build -t dbs .
docker run --rm -v dbs-data:/data -e RAINDROP_TOKEN=... dbs        # runs `dbs doctor`
# Reddit/YouTube login needs a browser: run `dbs capture` on a desktop, then Import the file in the web UI.
```

Or build from source (needs a Rust toolchain):

```bash
cargo install --git https://github.com/baileyrd/rusty_dbs dbs-cli \
  dbs-connector-raindrop dbs-connector-reddit dbs-connector-youtube
```

`cargo install` installs only the crates you name, each into `~/.cargo/bin`
(`%USERPROFILE%\.cargo\bin` on Windows). Add any other connector you need as
`dbs-connector-<type>` (e.g. `dbs-connector-github`) and enable that source in
`dbs.toml` before capturing. `dbs connectors list -v` shows which connector
binaries were found and where; a connector that is not listed is not installed
or not on `PATH`.

## Quickstart: Raindrop, Reddit, YouTube

```bash
cargo build --workspace            # dbs + the connector binaries
export PATH="$PWD/target/debug:$PATH"   # connectors are found on PATH (or set connectors_dir in dbs.toml)
cargo run -p dbs-cli -- init       # writes dbs.toml, .env.example, the DB
cp .env.example .env
```

`dbs.toml` already has an active `[sources.raindrop]` block (set
`RAINDROP_TOKEN` in `.env`; the token is under raindrop.io > Settings >
Integrations). Uncomment the `[sources.reddit]` and `[sources.youtube]` blocks
that `init` wrote next to it. Reddit needs Python 3 + Playwright for its browser
login; YouTube needs yt-dlp. Secrets never go in `dbs.toml`.

Then sign in and run:

```bash
# Reddit and YouTube need a logged-in browser session. Easiest: start the web
# UI and use Sources > <source> > Log in; the session path is written to .env.
cargo run -p dbs-cli -- serve --allow-setup
# (headless host: `dbs capture <source>` on a desktop makes a file to Import)

cargo run -p dbs-cli -- backup --all     # first run is full, later runs incremental
cargo run -p dbs-cli -- status
```

Captured sessions are credentials for your accounts: keep them out of version
control and restrict access to the directory yourself. Run
`dbs connectors describe <type>` for each source's options. Reddit's saved
listing stops at about 1,000 items.

## Getting started

```bash
# Build the backup path (core, CLI, web UI, Reddit/YouTube/Raindrop connectors)
cargo build
# ...or everything, extras included
# cargo build --workspace --all-features

# Scaffold a config + .env.example, and initialize the database
cargo run -p dbs-cli -- init

# Edit dbs.toml to enable/configure sources, put secrets in .env
# (see `dbs sources add`, or hand-edit dbs.toml — a fully commented example
# with every connector type ships from `dbs init`)

# Run a backup
cargo run -p dbs-cli -- backup --all

# Inspect what's there
cargo run -p dbs-cli -- status
cargo run -p dbs-cli -- items --limit 20

# Optional local web UI (dashboard, setup wizard, browser-login capture)
cargo run -p dbs-cli -- serve --allow-setup
```

The `dbs` binary (`crates/dbs-cli`) is a thin renderer over `dbs-core`;
every subcommand — `init`, `backup`, `status`, `history`, `items`, `stats`,
`export`/`export-notes`/`export-profiles`/`export-wiki`, `verify`,
`restore`, `decrypt`, `doctor`, `check-freshness`, `digest`, `update-ytdlp`, `maintain`, `restore-drill`, `schedule`,
`serve`, `capture`, `sources`, `connectors`, `research`, `version` — is
fully wired to real behavior. Run `dbs --help` or `dbs <subcommand>
--help` for the full flag reference.

Each `dbs-connector-<type>` crate builds its own standalone executable,
discovered at runtime (not compiled into `dbs` itself — see
[ADR-0001](./docs/adr/0001-dynamic-plugin-registry.md)). `cargo build
--workspace` builds all of them alongside `dbs`; `dbs connectors list`
shows what's discoverable on `PATH`/the configured connectors directory.

## Export targets

Save the exports you run by hand as named targets; `dbs backup --all` runs them after a fully
successful backup (before the snapshot), and `dbs export-targets [NAME...]` runs them on demand.
No scheduler: the OS timer that runs the backup runs these too.

```toml
[exports.vault]
format = "notes"              # Markdown notes for what changed, in a new ~/vault/dbs/<stamp>/
out = "~/vault/dbs"           # relative paths resolve against the config's directory
sources = ["raindrop"]        # optional filters: sources, types

[exports.changes]
format = "ndjson"             # any `dbs export` format, or `notes` / `wiki-dir`
out = "exports/changes.ndjson"  # writes exports/changes-<stamp>.ndjson
incremental = true            # only rows changed since this target's last run
```

Also: `include_deleted`, `no_raw`, `wiki_grouping`, `passphrase_env` (encrypt; file formats).

**A target never replaces or deletes a file.** Every run publishes new output under a UTC
timestamp: `out`'s name with the stamp added for file formats, a new subdirectory of `out` for
`notes` and `wiki-dir`. Files already there (yours, or from earlier runs) are not touched, so you
can edit them freely, and you prune old output yourself.

A file appears under its final name only once complete. A directory does not: its stamped name is
created empty first, then the contents are moved onto it in one rename, together with an empty
`.dbs-complete` file. **Anything reading `notes`/`wiki-dir` output must skip stamped directories
that lack `.dbs-complete`** (and hidden `.partial-*` ones). Do not treat a directory's appearance
as completion. A crash can leave a `.partial-*` directory, a `*.tmp` file or an empty stamped
directory behind; the cursor has not moved then, so the next run exports those changes again.

`notes` and `incremental = true` targets write only what changed since their last run (the first
run: everything), and nothing when nothing changed; deleted items are included, flagged. The
cursor is kept in `export-cursors.json` per config, database, target name and definition (format,
`out`, filters and other output options), so changing any of them, such as adding a source,
starts over with a full export. A cursor dated in the future (the clock moved back) is ignored
with a warning and replaced. Changes are found by when the database recorded them, so an old item
that a backup saves late is still included. Not covered, because it would need a schema change:
rows added by `dbs import-db` keep their original change times, and rows written while the clock
was set back can be older than the cursor. To force a full re-export, delete the target's
`target:NAME:...` entry from `export-cursors.json`.

A failing target is reported and skipped without stopping the others or the snapshot, and the
command exits 1. Unknown keys, formats and names are config errors, as are options a directory
format does not use (`include_deleted`, `no_raw`, and for `notes` also `wiki_grouping`). Export
targets are Unix only (progress is recorded only after a directory sync); on Windows they fail
with an error. File formats need a filesystem with hard links, else the target fails.

## Disaster recovery

```toml
[dbs]
snapshot_dir = "snapshots"                          # off unless set
snapshot_keep = 7                                   # newest N kept
snapshot_passphrase_env = "DBS_SNAPSHOT_PASSPHRASE" # optional: encrypt (.db.enc)
```

After every fully successful `dbs backup --all`, dbs prunes revisions and writes
`snapshots/dbs-<UTC stamp>.db[.enc]`, then deletes all but the newest `snapshot_keep`.
A run stopped with Ctrl+C, or an `--only-due` run with nothing due, takes no snapshot.
If the snapshot step fails, the command exits 4 although the backup itself succeeded.

**Rehearse it** (cron it weekly): `dbs restore-drill` checks the newest snapshot: encrypted
ones are decrypted into a private temp dir, plain ones are opened read-only in place. It runs
`PRAGMA integrity_check` and counts sources/items/revisions. Exit 0 = the snapshot is
sound; exit 3 = corrupt, truncated, or wrong passphrase. The comparison with the live
database only adds warnings (live DB unreadable, or it has fewer sources/items than the
snapshot), so a damaged live DB never blocks recovery. Revision counts are not compared
because pruning shrinks them.

**Recover:**

1. Stop `dbs serve` and any cron backup.
2. Pick a snapshot: `dbs restore-drill snapshots/dbs-<stamp>.db.enc` must pass first.
3. Move the old database aside, together with its `<database>-wal` / `-shm` files if present
   (`dbs decrypt` refuses to overwrite, and stale WAL files must not be applied to the restored copy).
   Then, for a plain `.db`, copy it to the `database` path. For an encrypted `.db.enc`:
   `dbs decrypt snapshots/dbs-<stamp>.db.enc --out <database> --passphrase-env DBS_SNAPSHOT_PASSPHRASE`.
4. `dbs verify`, then `dbs backup --all` — cursors in the snapshot make it incremental.

Snapshots restore items, revisions and cursors as of their timestamp; keep `.env`
(passphrase, API keys) separately, since it is never inside a snapshot.

## Connectors

**Default build:** Raindrop, Reddit, YouTube.

**Extras** (built with `--workspace`, or one at a time with
`cargo build -p dbs-connector-<name>`): GitHub (stars/gists), Pinboard, Readwise, Mastodon, Bluesky, Library (ebook inventory),
Spotify, Pocket Casts, generic feed/Podcast (RSS/Atom/JSON Feed + OPML), Vimeo, Udemy,
and Skool, plus the non-backup tools `dbs-pipeline` and `dbs-clip`. Each connector's config schema and
capabilities are inspectable via `dbs connectors describe <type>`; see
`dbs.toml`'s comments (written by `dbs init`) for a working example of
each.

### Reddit login and captchas

"Sign in here" runs a headless browser on the server, and some sites may challenge
that with a captcha. If that happens for Reddit, run `dbs capture reddit` on a
computer with a screen, then Import the `.zip` it writes on the API keys page
(`REDDIT_SESSION_DIR`). Don't zip an everyday browser profile: it can hold
sessions for unrelated sites.

### Ebook libraries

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

### Cargo features

Plain `cargo build/test/clippy` covers only the workspace's
`default-members` (the backup path). Everything else is opt-in, nothing is removed:

| What | How to build |
|------|--------------|
| Extra connectors, `dbs-pipeline`, `dbs-clip` | `--workspace` or `-p <crate>` (separate binaries, so they are workspace members rather than features) |
| `dbs research` + web `/api/research` | feature `research` on `dbs-cli`/`dbs-web` (e.g. `cargo build -p dbs-cli --features research`) |
| Everything | `--workspace --all-features` (feature `extras` = all code-level extras) |

## Architecture

See [ARCHITECTURE.md](./ARCHITECTURE.md) for boundaries, key decisions, and
data flow.

![System architecture: dbs-cli and dbs-web both drive dbs-core's BackupService, which spawns each dbs-connector-<type> as its own subprocess across a stdin/stdout JSON-line boundary, classifies and upserts results into SqliteStorage, and fans out to exporters, the CLI/API, and an optional webhook.](./docs/diagrams/architecture.svg)

![Use cases: an Operator configures sources, runs and schedules backups, browses, exports, verifies/restores, and researches a topic; a Scheduler can trigger a backup on its own; only "Pull via connector" and "Research a topic" reach outside the system, to a source's API and to NotebookLM respectively.](./docs/diagrams/use-cases.svg)

## Development

```bash
cargo build --workspace --all-targets --all-features
cargo test && cargo test --workspace --all-features   # default, then everything
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo fmt --all
```

CI (`.github/workflows/ci-rust.yml`) runs the same four checks on every PR.

## Contributing

See [CONTRIBUTING.md](./CONTRIBUTING.md).

## Security

See [SECURITY.md](./SECURITY.md) to report a vulnerability.

## License

Internal — not for external distribution
