# Schedule and monitor backups

Run commands from the directory containing `dbs.toml`. Verify a [manual backup](../../README.md#first-backup-with-raindrop) first.

- `dbs backup --all` runs all enabled sources. Add `--only-due` to respect each source's configured cadence.
- `dbs schedule --status` checks the installed timer. On supported systems, `dbs schedule --install --interval daily --time 03:00` installs a user timer. Backends include systemd, cron and launchd. Use `dbs schedule --uninstall` to remove it.
- Alternatively run `dbs serve --schedule` for scheduling while the UI process is running. Choose one scheduler to avoid duplicate runs.

Ensure the scheduled process can locate the same connectors and data directory as your interactive shell. Check `dbs doctor`, `dbs status` and `dbs history` if a run is missing or fails.

For automatic post-backup work, use the CLI's `backup --all` path. After a fully successful backup, configured [export targets](exports.md) run before the [snapshot](recovery.md). A failed target can cause exit 1 even if the snapshot succeeds. A snapshot failure can return 4 after the backup succeeded. Review the reported step before retrying. A run with nothing due skips the snapshot.
