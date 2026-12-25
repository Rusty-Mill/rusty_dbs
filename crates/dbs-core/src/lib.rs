//! Core data model and plugin contract for `rusty_dbs`.
//!
//! Mirrors `dbs.core` in baileyrd/Daily-Backup-System (pinned `@6cc6491`) —
//! see that repo's `docs/architecture.md` for the system this crate is
//! working toward parity with, and this repo's `gap-analysis.md` for the
//! full capability inventory and round-1 scope decisions.

pub mod browser_profile;
pub mod canary;
pub mod cancel;
pub mod canonical_url;
pub mod capabilities;
pub mod changefeed;
pub mod config;
pub mod conformance;
pub mod connector;
pub mod crypto;
pub mod engine;
pub mod errors;
pub mod export;
pub mod export_cursor;
pub mod export_profile;
pub mod export_targets;
pub mod hashing;
pub mod http;
pub mod import_db;
pub mod linkcheck;
pub mod models;
pub mod netns;
pub mod notes_export;
pub mod process;
pub mod redact;
pub mod registry;
pub mod restore;
pub mod run_stream;
pub mod secrets;
pub mod service;
pub mod snapshot;
pub mod storage;
pub mod sync;
pub mod templates;
pub mod timeutil;
mod tmp_file;
pub mod versioning;

pub use cancel::CancelToken;
pub use capabilities::{AuthCapture, Capabilities, ItemKind};
pub use config::{
    display_path, load_config, parse_env_file, Config, ConnectorOverride, NotifyOn, NotifyTuning,
    SourceConfig, VpnGuard,
};
pub use connector::{Connector, RunContext, CORE_API_VERSION};
pub use crypto::{
    decrypt_file, decrypt_stream, is_encrypted, resolve_passphrase, EncryptingWriter,
    DEFAULT_PASSPHRASE_ENV, MAGIC as CRYPTO_MAGIC,
};
pub use engine::commit_checkpoint;
pub use errors::{BackupRunError, ConnectorError, ConnectorLoadError, DbsError};
pub use export::{
    available_formats, get_exporter, is_snapshot_format, ArchiveExporter, BookmarksExporter,
    CsvExporter, ExportResult, ExportSource, Exporter, HtmlExporter, JsonExporter,
    MarkdownExporter, NdjsonExporter, ObsidianExporter, OpmlExporter, WikiExporter,
};
pub use export_profile::{
    axis_label, group_values, raw_value, resolve_export_profile, ExportProfile,
    ExportProfileOverride, PAGE_PER,
};
pub use hashing::{canonical_json, content_hash};
pub use http::{HttpError, ManagedHttpClient};
pub use import_db::{check_source as check_import_source, preview as preview_import, ImportReport};
pub use models::{
    BackupItem, Checkpoint, ConnectorInfo, Cursor, DoctorCheck, FetchEvent, MaintenanceReport,
    MediaRef, ProgressEvent, ProgressPhase, ReconcileMarker, RestoreReport, RunResult, RunStatus,
    SourceStatus, VerifyIssue, VerifyReport,
};
pub use netns::{in_named_netns, named_netns_exists};
pub use notes_export::{export_notes, export_wiki_dir, STATE_FILENAME};
pub use registry::{
    build_registry, connector_search_dirs, override_map_from_config, scan_connector_candidates,
    ConnectorCandidate, ConnectorRegistry, Handshake, LoadFailure, LoadReport, RegisteredConnector,
    CONNECTOR_BINARY_PREFIX, DEFAULT_HANDSHAKE_TIMEOUT,
};
pub use restore::{
    iter_export_rows, prepared_item_from_row, read_manifest, skipped_extras, verify_archive,
    ArchiveIntegrity,
};
pub use run_stream::{
    run_connector_subprocess, run_connector_subprocess_canary,
    run_connector_subprocess_with_progress, SubprocessRunner, WireErrorKind, WireLine, WireOutcome,
    WireRunContext,
};
pub use secrets::Secrets;
pub use service::{ConnectorRunOutcome, ConnectorRunner, UnimplementedRunner};
pub use snapshot::{restore_drill, DrillReport, SnapshotConfig, SnapshotOutcome};
pub use storage::sqlite::open_connection;
pub use storage::sqlite_storage::SqliteStorage;
pub use storage::{BatchResult, ExportQuery, ItemRow, PreparedItem, SourceRecord, Storage};
pub use templates::{write_scaffolding, ScaffoldResult, CONFIG_TEMPLATE, ENV_TEMPLATE};
pub use timeutil::{elapsed_ms, iso_z, minus_secs, parse_iso, parse_ymd};
pub use versioning::{is_api_compatible, CURRENT_API_VERSION};
