# Export targets

Unix only. See the [export schema](../export-schema.md) for row fields and manual incremental exports.

Save the exports you run by hand as named targets; `dbs backup --all` runs them after a fully
successful backup (before the snapshot), and `dbs export-targets [NAME...]` runs them on demand.
An OS timer that runs the backup also runs these targets.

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
