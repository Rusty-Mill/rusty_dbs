# Build and platform support

| Task | Command or constraint |
| --- | --- |
| Default host and three connectors | `cargo build --locked` |
| All connector binaries and dbs-pipeline | `cargo build --locked --workspace` |
| Research commands and API (NotebookLM synthesis unavailable) | `cargo build --locked -p dbs-cli --features research` |
| Full workspace with research | `cargo build --locked --workspace --all-features` |
| Named export targets and import-db | Unix only. Windows CI checks import refusal. |

Default members select build targets. The CLI also links dbs-books, dbs-clip and Humble bundle helpers. These dependencies do not install extra backup executables. See [connector inventory](connectors.md).

## Installation alternatives

Install directly into Cargo's bin directory from the checkout. Repeat the second command with each required package from the inventory.

```sh
cargo install --locked --path crates/dbs-cli
cargo install --locked --path crates/dbs-connector-raindrop
```

Keep Cargo's bin directory on PATH, then initialize a separate data directory as in the [quickstart](../../README.md#install-the-dbs-cli).

The [release workflow](https://github.com/Rusty-Mill/rusty_dbs/blob/main/.github/workflows/release.yml) targets Linux x86_64, Linux arm64 and Windows x86_64. Check [published releases](https://github.com/Rusty-Mill/rusty_dbs/releases) for availability. Use source builds on macOS.

## Docker

The image includes Python, Playwright, Chromium and yt-dlp. Its default command initializes a missing config and runs `dbs doctor`. Export RAINDROP_TOKEN in your shell first.

```sh
docker build -t dbs .
docker run --rm -v dbs-data:/data -e RAINDROP_TOKEN dbs
docker run --rm -v dbs-data:/data -e RAINDROP_TOKEN dbs dbs backup --all
```

Keep the same volume for subsequent runs. For browser login see [capture and import](../guides/first-backup.md).
