# Disaster recovery

Before migrating an existing, nonempty database, dbs writes a copy beside it with a name like `dbs.sqlite3.pre-migrate-v1-1700000000000.bak`. Treat it as private database content. Git ignore rules do not protect files already tracked. Keep the data directory outside the checkout and configure regular snapshots separately.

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

Snapshots restore items, revisions and backup cursors as of their timestamp. Keep `dbs.toml`, `export-cursors.json` and `.env`
(passphrase, API keys) separately. The snapshot does not include those files.
