# Export schema contract

**Schema version: 1**

The shape of exported item rows (`ndjson`, `json`; `csv` is a lossy subset)
is a versioned contract. It is `EXPORT_SCHEMA_VERSION` in
`crates/dbs-core/src/export/mod.rs`, written to the `manifest` as
`export_schema_version`. A unit test fails if this page and the code drift.

Policy: adding an optional field is a minor change (version unchanged,
consumers must ignore unknown keys); removing, renaming or changing the meaning
of a field bumps the version and is noted in the changelog.

## Item row

| Field | Type | Meaning |
|---|---|---|
| `source` | string | Configured source name. |
| `type` | string | Connector type of the source. |
| `external_id` | string | Id within the source; `(source, external_id)` is the key. |
| `item_kind` | string | Connector-defined kind (post, video, bookmark...). |
| `title`, `url`, `body` | string or null | Core content. |
| `tags` | string[] | Tags (playlist, subreddit, collection...). |
| `created_at`, `updated_at` | ISO-8601 or null | Upstream timestamps. |
| `content_hash` | string | Hash of the normalized content. |
| `revision` | integer | Increments on each change or deletion. |
| `first_seen_at`, `last_seen_at` | ISO-8601 | Backup bookkeeping. |
| `last_changed_at` | ISO-8601 | When dbs last saw a change (edit or deletion). |
| `deleted` | bool | True once the item vanished upstream (soft delete). |
| `deleted_at` | ISO-8601 or null | When the deletion was observed. |
| `raw` | object | Verbatim connector payload; absent with `--no-raw`. |

## Incremental export and tombstones

`dbs export --changed-since-last` keeps a cursor per output path in
`export-cursors.json` beside the config. Each run emits rows with
`last_changed_at >= cursor`. A **tombstone** is simply such a row with
`deleted: true` and `deleted_at` set: consumers apply the earlier rows,
then delete every `(source, external_id)` that arrives as a tombstone. The first
run (no cursor) is a full export, without tombstones. The cursor is keyed by the
resolved absolute output path, advances only after a durable (fsynced) write,
and trails run start by 5 minutes so changes stamped by a concurrent backup
batch are re-sent rather than missed (rows are idempotent). Run one incremental
export at a time per config. Link-list formats
(`html`, `bookmarks`, `opml`) are whole-library snapshots and reject the flag.

## Other formats

- `html`: static page, sections per source; only http(s) URLs become links.
- `bookmarks`: Netscape `bookmarks.html` (folder per source, `TAGS`, `ADD_DATE`).
- `opml`: OPML 2.0, `outline type="link"` per item, `category` = tags.

Link-list formats omit deleted items and items without a URL.

## SQLite

The database's own version is `PRAGMA user_version` /
`storage::migrations::SCHEMA_VERSION` and is also in the manifest as
`db_schema_version`. Read-only consumers should check it before querying.
