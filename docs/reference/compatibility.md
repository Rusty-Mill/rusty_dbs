# Build and platform support

| Task | Command or constraint |
| --- | --- |
| Default host and three connectors | `cargo build --locked` |
| All connector binaries and dbs-pipeline | `cargo build --locked --workspace` |
| Research commands and API (NotebookLM synthesis unavailable) | `cargo build --locked -p dbs-cli --features research` |
| Full workspace with research | `cargo build --locked --workspace --all-features` |
| Named export targets and import-db | Unix only. Windows CI runs the full core library suite and the CLI import refusal tests. |

Default members select build targets. The CLI also links dbs-books, dbs-clip and Humble bundle helpers. These dependencies do not install extra backup executables. See [connector inventory](connectors.md).

## Installation alternatives

Install directly into Cargo's bin directory from the checkout. Repeat the second command with each required package from the inventory.

```sh
cargo install --locked --path crates/dbs-cli
cargo install --locked --path crates/dbs-connector-raindrop
```

Keep Cargo's bin directory on PATH, then initialize a separate data directory as in the [quickstart](../../README.md#install-the-dbs-cli).

## Prebuilt archives

Check [published releases](https://github.com/Rusty-Mill/rusty_dbs/releases) for your platform. If no matching release exists, use the [source build](../../README.md#install-the-dbs-cli). The [release workflow](https://github.com/Rusty-Mill/rusty_dbs/blob/main/.github/workflows/release.yml) targets Linux x86_64, Linux arm64 and Windows x86_64.

Compare the download's SHA-256 hash with its entry in the same release's `SHA256SUMS`. Use `sha256sum` on Linux or `Get-FileHash` in PowerShell.

- **Windows** — Extract the ZIP and add the folder containing `dbs.exe` and all three connector executables to your user PATH. Open a fresh terminal.
- **Linux** — Extract the tarball and add the directory containing `dbs` and its three connectors to PATH. Alternatively, download and verify the release's `install.sh`. Run `sh install.sh` for the latest stable release or `sh install.sh <tag>` with the exact tag including its leading `v`. The installer needs curl and anonymous access to the release assets. It checks the archive and installs to `~/.local/bin` by default. Set `DBS_BIN_DIR` to change the destination and add that directory to PATH.

In a new, empty data directory outside the extracted archive, run `dbs init`. Copy `.env.example` to `.env`, then continue with the [first backup](../../README.md#first-backup-with-raindrop).

## Docker

The image includes Python, Playwright, Chromium and yt-dlp. Its default command initializes a missing config and runs `dbs doctor`. Export RAINDROP_TOKEN in your shell first.

```sh
docker build -t dbs .
docker run --rm -v dbs-data:/data -e RAINDROP_TOKEN dbs
docker run --rm -v dbs-data:/data -e RAINDROP_TOKEN dbs dbs backup --all
```

Keep the same volume for subsequent runs. For browser login see [capture and import](../guides/first-backup.md).
