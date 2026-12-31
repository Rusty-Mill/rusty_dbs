# rusty_dbs

Back up multiple accounts to a local SQLite database, inspect changes in the `dbs` CLI or local web UI, and export your data. Backups are incremental after the first run. The workspace includes [18 source connectors](docs/reference/connectors.md).

## Install the dbs CLI

Already downloaded a release? Follow the [prebuilt archive instructions](docs/reference/compatibility.md#prebuilt-archives) and skip the source build below.

Use a current stable Rust toolchain (workspace minimum 1.88). From the repository root, build the CLI and the Raindrop, Reddit and YouTube binaries. The commands below assume a fresh data directory outside the checkout and Cargo's default target directory. Keep this shell open so the binaries stay on PATH.

**Bash**

```bash
cargo build --locked
export PATH="$PWD/target/debug:$PATH"
mkdir "$HOME/dbs-data" && cd "$HOME/dbs-data" && dbs init && cp -n .env.example .env
```

**PowerShell**

```powershell
cargo build --locked
$env:Path = "$(Join-Path $PWD 'target/debug');$env:Path"
New-Item -ItemType Directory -Path "$HOME/dbs-data" -ErrorAction Stop
Set-Location "$HOME/dbs-data"
dbs init
if (!(Test-Path .env)) { Copy-Item .env.example .env }
```

If the directory already exists, use a new path or open the existing directory and skip initialization and copying. Never overwrite a populated `.env`. For a persistent installation, add the binary directory to your shell profile or use the [installation alternatives](docs/reference/compatibility.md).

## First backup with Raindrop

`dbs init` creates `dbs.toml`, `.env.example` and the SQLite database. Only Raindrop is enabled. Set `RAINDROP_TOKEN` in `.env` using a test token from [Raindrop integrations](https://app.raindrop.io/settings/integrations). Keep secrets and captured sessions out of version control.

```sh
dbs connectors list -v
dbs backup --all
dbs status
dbs items --limit 20
```

Check that discovery lists Raindrop, the backup succeeds and status shows the run. An empty collection may return no items. If discovery fails, check PATH or set `connectors_dir` in `dbs.toml`. Run `dbs doctor` for diagnostics.

## Next steps

- [Add Reddit or YouTube](docs/guides/first-backup.md) or [import ebook libraries](docs/guides/books.md).
- [Schedule backups](docs/guides/operations.md), [configure export targets](docs/guides/exports.md) and [rehearse recovery](docs/guides/recovery.md).
- Browse [all documentation](docs/README.md), [architecture](ARCHITECTURE.md) and [recent changes](CHANGELOG.md).
- See [contributing](CONTRIBUTING.md) and [private security reporting](SECURITY.md).

## License

Internal — not for external distribution.
