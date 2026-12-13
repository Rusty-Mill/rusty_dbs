//! `/api` setup handlers.

use super::*;

/// `dbs serve --no-setup` disables every mutating setup/capture/import
/// route server-side, not just their buttons in the UI (`allow_setup`'s
/// own doc-comment in `lib.rs` names this issue as the one that wires
/// the gate up) — a `--no-setup` server refuses to run installers or
/// write capture files even if a client calls these routes directly.
pub(super) fn require_setup_enabled(state: &AppState) -> Result<(), ApiError> {
    if state.allow_setup {
        Ok(())
    } else {
        Err(ApiError(
            StatusCode::FORBIDDEN,
            "setup routes are disabled (dbs serve --no-setup)".to_string(),
        ))
    }
}

pub(super) fn job_already_running_error() -> ApiError {
    ApiError(StatusCode::CONFLICT, "a job is already running".to_string())
}

/// `POST /api/connectors/:type/install` — starts `dbs-web::setup`'s
/// dependency-install job (`installConnector`, `app.js`) as a background
/// [`crate::jobs::Job`]; progress streams over the shared
/// `GET /api/setup/:id/stream` mount (`crate::jobs::sse_router`, mounted
/// in `lib.rs` on the same [`crate::jobs::JobManager`] `/api/backup`
/// uses — one at-most-one-job-at-a-time primitive for the whole app,
/// same as the reference's single `SetupManager`).
pub(super) async fn install_connector(
    State(state): State<AppState>,
    Path(type_): Path<String>,
) -> Result<Json<JobSnapshot>, ApiError> {
    require_setup_enabled(&state)?;
    let config = state.config.current();
    let type_for_job = type_.clone();
    let result = state
        .job_manager
        .start(json!({"kind": "install", "type": type_}), move |job| {
            let (registry, _report) = build_registry(&config);
            let rc = registry
                .get(&type_for_job)
                .ok_or_else(|| format!("no such connector: {type_for_job:?}"))?;
            let commands = crate::setup::install_commands(rc)
                .ok_or_else(|| "no Python interpreter found on PATH to install with".to_string())?;
            crate::setup::run_install_job(&job, &commands)
        });
    match result {
        Ok(job) => Ok(Json(job.snapshot())),
        Err(JobAlreadyRunning) => Err(job_already_running_error()),
    }
}

/// Shared body for `POST /api/connectors/:type/capture` and
/// `POST /api/sources/:name/capture` — `target` is whichever URL
/// segment the caller sent; [`BackupService::resolve_capture_target`]
/// already accepts either a bare connector type or a configured source
/// name (same lookup `dbs capture` uses CLI-side), so both routes share
/// one implementation. Resolves `target` for real before starting the
/// job (mirrors `cmd_capture`'s own resolve-then-report order) so an
/// unknown connector/source gets a specific 400, not a job that starts
/// only to fail with the generic #99 message.
pub(super) async fn start_capture_job(
    state: &AppState,
    target: String,
    remote: bool,
) -> Result<Json<JobSnapshot>, ApiError> {
    require_setup_enabled(state)?;
    let config = state.config.current();
    let target_for_job = target.clone();
    let view = remote.then(|| state.remote_view.clone());
    let result =
        state
            .job_manager
            .start(json!({"kind": "capture", "target": target}), move |job| {
                let mut storage = open_storage(&config).map_err(|e| e.to_string())?;
                let (registry, _report) = build_registry(&config);
                let runner = SubprocessRunner::new(&config);
                let service = BackupService::new(&mut storage, &config, &registry, &runner);
                let (_rc, spec) = service
                    .resolve_capture_target(&target_for_job)
                    .map_err(|e| e.to_string())?;
                if spec.secret_key.is_empty() {
                    return Err(format!(
                        "{target_for_job:?}'s connector declares no secret_key for its capture"
                    ));
                }
                let path = capture_target_path(&config, &target_for_job, &spec).map_err(|e| e.1)?;
                crate::setup::run_capture_job(&job, &spec, &path, view.as_deref())?;
                register_capture(&config, &spec, &path).map_err(|e| e.1)?;
                job.emit(json!({
                    "line": format!("Signed in \u{2014} {} set.", spec.secret_key)
                }));
                Ok(())
            });
    match result {
        Ok(job) => Ok(Json(job.snapshot())),
        Err(JobAlreadyRunning) => Err(job_already_running_error()),
    }
}

/// `?remote=true` runs the capture browser headless and streams it to the UI
/// (`/api/capture/view`, `/api/capture/input`) instead of opening a window
/// on the server host.
#[derive(Deserialize, Default)]
pub(super) struct CaptureOpts {
    #[serde(default)]
    remote: bool,
}

pub(super) async fn capture_connector(
    State(state): State<AppState>,
    Path(type_): Path<String>,
    Query(opts): Query<CaptureOpts>,
) -> Result<Json<JobSnapshot>, ApiError> {
    start_capture_job(&state, type_, opts.remote).await
}

pub(super) async fn capture_source(
    State(state): State<AppState>,
    Path(name): Path<String>,
    Query(opts): Query<CaptureOpts>,
) -> Result<Json<JobSnapshot>, ApiError> {
    start_capture_job(&state, name, opts.remote).await
}

#[derive(Deserialize, Default)]
pub(super) struct ViewQuery {
    #[serde(default)]
    since: u64,
    /// Seconds to wait for a newer frame (long poll); 0 answers at once.
    #[serde(default)]
    wait: u64,
}

/// Longest a `wait` may hold a request open.
const MAX_VIEW_WAIT_SECS: u64 = 25;

/// `GET /api/capture/view?since=N&wait=S` — whether a remote capture
/// browser is running and, if its newest screencast frame is newer than
/// `since`, that frame as a base64 JPEG. With `wait`, a running browser
/// with nothing new holds the request until a frame arrives or `wait`
/// seconds pass, so the page shows frames as they come with no polling
/// delay.
pub(super) async fn capture_view(
    State(state): State<AppState>,
    Query(q): Query<ViewQuery>,
) -> Result<Json<Value>, ApiError> {
    require_setup_enabled(&state)?;
    let wait = Duration::from_secs(q.wait.min(MAX_VIEW_WAIT_SECS));
    let view = state.remote_view.wait_frame(q.since, wait).await;
    Ok(Json(json!({
        "active": view.active,
        "seq": view.frame.as_ref().map(|f| f.seq),
        "jpeg": view.frame.map(|f| f.jpeg_b64),
    })))
}

/// One command or a batch, in the order to replay them.
#[derive(Deserialize)]
#[serde(untagged)]
pub(super) enum InputBody {
    One(Input),
    Many(Vec<Input>),
}

/// `POST /api/capture/input` — forwards a click, key, scroll or
/// done/cancel (or an ordered array of them) to the remote capture
/// browser.
pub(super) async fn capture_input(
    State(state): State<AppState>,
    Json(body): Json<InputBody>,
) -> Result<StatusCode, ApiError> {
    require_setup_enabled(&state)?;
    let inputs = match body {
        InputBody::One(one) => vec![one],
        InputBody::Many(many) => many,
    };
    state.remote_view.send_all(&inputs).map_err(|e| match e {
        SendError::Inactive => {
            ApiError(StatusCode::CONFLICT, "no capture browser is running".into())
        }
        SendError::Invalid(why) => ApiError(StatusCode::BAD_REQUEST, why.into()),
        SendError::Busy => ApiError(
            StatusCode::TOO_MANY_REQUESTS,
            "the capture browser is still starting".into(),
        ),
        SendError::Gone => ApiError(StatusCode::GONE, "the capture browser has exited".into()),
    })?;
    Ok(StatusCode::NO_CONTENT)
}

/// Writes `data` to `path`, creating parent directories first — the
/// captures directory (`<base_dir>/captures/`) won't exist on a fresh
/// server until the first import.
pub(super) fn write_capture_file(path: &FsPath, data: &[u8]) -> Result<(), ApiError> {
    let fail = |what: &str, p: &FsPath, e: std::io::Error| {
        ApiError(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("could not {what} {}: {e}", p.display()),
        )
    };
    if let Some(parent) = path.parent() {
        crate::setup::ensure_private_dir(parent)
            .map_err(|e| ApiError(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    }
    crate::setup::write_private(path, data).map_err(|e| fail("write", path, e))
}

/// Where a capture or import for `target` is stored: the connector's
/// declared `AuthCapture::target_path`, or a default under
/// `<base_dir>/captures/` (every real connector today declares none).
///
/// Returned without Windows' `\\?\` verbatim prefix (which `base_dir`
/// carries once canonicalized): the path goes to Chromium and into
/// `.env` for Python, and Chromium given a `\\?\` profile directory
/// silently fails to save cookies, so a captured login was lost.
pub(crate) fn capture_target_path(
    config: &dbs_core::Config,
    target: &str,
    spec: &AuthCapture,
) -> Result<PathBuf, ApiError> {
    if !spec.target_path.is_empty() {
        // A declared destination must be one plain file name directly in
        // `captures/` (no `..` spellings, no staging directory, no aliases),
        // so every destination has exactly one identity.
        let path = PathBuf::from(&spec.target_path);
        let captures = PathBuf::from(dbs_core::display_path(&config.base_dir.join("captures")));
        return if is_plain_child(&captures, &path) {
            Ok(path)
        } else {
            Err(ApiError(
                StatusCode::BAD_REQUEST,
                format!(
                    "{target:?}'s declared capture path must be a plain file name in captures/"
                ),
            ))
        };
    }
    // The name becomes one file name in `captures/`; a separator or dot-name
    // would let a target (or its `.new`/`.old` staging siblings) land in or
    // clobber another source's files.
    if target.is_empty() || target.starts_with('.') || target.contains(['/', '\\', ':', '\0']) {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            format!("{target:?} cannot be used as a capture file name"),
        ));
    }
    let suffix = match spec.kind.as_str() {
        "browser_session" => "session",
        "browser_cookies" => "cookies.txt",
        "browser_storage_state" => "storage_state.json",
        other => {
            return Err(ApiError(
                StatusCode::BAD_REQUEST,
                format!("unsupported capture kind: {other:?}"),
            ))
        }
    };
    let path = config
        .base_dir
        .join("captures")
        .join(format!("{target}-{suffix}"));
    Ok(PathBuf::from(dbs_core::display_path(&path)))
}

/// Points the capture's secret (`spec.secret_key`) at `path` in the
/// env file, so the connector finds the session on its next run.
pub(super) fn register_capture(
    config: &dbs_core::Config,
    spec: &AuthCapture,
    path: &FsPath,
) -> Result<(), ApiError> {
    crate::envfile::set_var(
        &config.env_file_path(),
        &spec.secret_key,
        &path.to_string_lossy(),
    )
    .map_err(|e| ApiError(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
}

/// Largest cookies / storage-state upload (they are small text files).
const MAX_TEXT_UPLOAD: u64 = 8 * 1024 * 1024;

/// Validates the uploaded session artifact at `upload` for capture `kind` and
/// writes it to `target_path` (owner-only). A zip is read from disk, never
/// held whole in memory.
pub(super) fn store_capture(
    kind: &str,
    upload: &FsPath,
    target_path: &FsPath,
) -> Result<(), ApiError> {
    let bad = |e: String| ApiError(StatusCode::BAD_REQUEST, e);
    let io = |e: std::io::Error| ApiError(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    let file = std::fs::File::open(upload).map_err(io)?;
    if kind == "browser_session" {
        return crate::setup::extract_session_zip_from(file, target_path).map_err(bad);
    }
    let mut data = Vec::new();
    std::io::Read::read_to_end(
        &mut std::io::Read::take(file, MAX_TEXT_UPLOAD + 1),
        &mut data,
    )
    .map_err(io)?;
    if data.len() as u64 > MAX_TEXT_UPLOAD {
        return Err(bad(
            "the file is too large for this kind of capture".to_string()
        ));
    }
    let text = String::from_utf8_lossy(&data);
    if kind == "browser_cookies" {
        crate::setup::validate_netscape_cookies(&text).map_err(bad)?;
    } else {
        crate::setup::validate_storage_state(&text).map_err(bad)?;
    }
    write_capture_file(target_path, &data)
}

/// Removes a file or directory we own, never following a symlink.
pub(super) fn discard(path: &FsPath) {
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.is_dir() => drop(std::fs::remove_dir_all(path)),
        Ok(_) => drop(std::fs::remove_file(path)),
        Err(_) => {}
    }
}

pub(super) static IMPORT_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub(super) fn fs_rename(from: &FsPath, to: &FsPath) -> std::io::Result<()> {
    std::fs::rename(from, to)
}

pub(super) type Rename<'a> = &'a dyn Fn(&FsPath, &FsPath) -> std::io::Result<()>;

/// Whether `path` is `dir/<name>` exactly: its parent is `dir` component for
/// component (so any `..` spelling fails) and the name isn't dot-led (the
/// managed `.staging` / `.uploads` directories).
///
/// Both sides are compared prefix-free (`display_path`): the configured base
/// directory keeps Windows' `\\?\` prefix while destinations are stored without it.
pub(super) fn is_plain_child(dir: &FsPath, path: &FsPath) -> bool {
    let bare = |p: &FsPath| PathBuf::from(dbs_core::display_path(p));
    path.parent().map(bare) == Some(bare(dir))
        && path
            .file_name()
            .is_some_and(|n| !n.to_string_lossy().starts_with('.'))
}

/// Stable 64-bit FNV-1a, hex: names a target's staging slot across runs.
pub(super) fn slot_key(path: &FsPath) -> String {
    let hash = path
        .to_string_lossy()
        .bytes()
        .fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
            (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
        });
    format!("{hash:016x}")
}

/// Stores a capture at `path` and runs `register`, all or nothing: the upload
/// is staged in `stage_dir` (a directory this code owns exclusively, one slot
/// per target), swapped in with the previous capture kept aside there as
/// `<slot>.old`, and if `register` fails the previous capture is restored (or
/// the new one removed), so a failed save never leaves partial credential
/// state. A backup that cannot be restored is kept, never deleted, and blocks
/// later imports until someone resolves it. Only slot files in `stage_dir` are
/// ever created or deleted, never anything beside a configured target, and a
/// target that is not a plain child of the captures directory is refused. Errors name files only, never paths
/// or contents. `rename` is injectable so tests can fail it.
pub(super) fn install_capture(
    kind: &str,
    upload: &FsPath,
    path: &FsPath,
    stage_dir: &FsPath,
    rename: Rename,
    register: impl FnOnce() -> Result<(), ApiError>,
) -> Result<(), ApiError> {
    let io = |e: std::io::Error| ApiError(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    // Fail closed unless the destination has one unambiguous identity: a
    // plain child of the captures directory that holds the staging directory.
    if !stage_dir
        .parent()
        .is_some_and(|captures| is_plain_child(captures, path))
    {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "a capture target must be a plain file name directly in the captures directory"
                .to_string(),
        ));
    }
    crate::setup::ensure_private_dir(stage_dir)
        .map_err(|e| ApiError(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    let key = slot_key(path);
    let (staged, backup) = (
        stage_dir.join(format!("{key}.new")),
        stage_dir.join(format!("{key}.old")),
    );
    let backup_name = format!("{key}.old");
    // One import at a time: concurrent saves would share the staging slots.
    let _guard = IMPORT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    // A leftover from before staging moved here may be the only copy.
    let legacy = {
        let mut p = path.as_os_str().to_owned();
        p.push(".old");
        PathBuf::from(p)
    };
    if std::fs::symlink_metadata(&backup).is_ok() || std::fs::symlink_metadata(&legacy).is_ok() {
        return Err(ApiError(
            StatusCode::CONFLICT,
            format!(
                "an earlier import left an unresolved backup ({backup_name}) in the staging \
                 directory; it may be the only copy of the previous capture. Restore it \
                 (rename it over the capture) or remove it, then import again"
            ),
        ));
    }
    discard(&staged);
    if let Err(e) = store_capture(kind, upload, &staged) {
        discard(&staged);
        return Err(e);
    }
    let had_previous = std::fs::symlink_metadata(path).is_ok();
    if had_previous {
        rename(path, &backup).map_err(|e| {
            discard(&staged);
            io(e)
        })?;
    }
    // Undo the swap. When the previous capture cannot be put back, keep the
    // backup and say so instead of silently losing it.
    let restore = |cause: ApiError| {
        discard(path);
        if had_previous && rename(&backup, path).is_err() {
            return ApiError(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!(
                    "import failed ({}) and the previous capture could not be restored; \
                     it is preserved as {backup_name}. Rename it back over the capture \
                     before importing again",
                    cause.1
                ),
            );
        }
        cause
    };
    if let Err(e) = rename(&staged, path) {
        discard(&staged);
        return Err(restore(io(e)));
    }
    if let Err(e) = register() {
        return Err(restore(e));
    }
    discard(&backup);
    Ok(())
}

/// One import at a time holds the upload slot, so disk use stays bounded by
/// [`MAX_IMPORT_BYTES`] plus one extraction, however many requests arrive.
static UPLOAD_SLOT: std::sync::LazyLock<std::sync::Arc<tokio::sync::Semaphore>> =
    std::sync::LazyLock::new(|| std::sync::Arc::new(tokio::sync::Semaphore::new(1)));

/// The one filename uploads are streamed to.
const UPLOAD_FILE: &str = "upload";

/// An upload streamed to a private temp file. The slot and the file live as
/// long as this value, so moving it into the worker keeps both bounded for the
/// worker's whole lifetime, and dropping it (including when the request is
/// cancelled) deletes the file.
pub(super) struct Upload {
    pub(super) path: PathBuf,
    _slot: tokio::sync::OwnedSemaphorePermit,
}

impl Drop for Upload {
    fn drop(&mut self) {
        std::fs::remove_file(&self.path).ok();
    }
}

/// Streams the single `file` field of an upload into `dir/.uploads` (created private),
/// refusing more than [`MAX_IMPORT_BYTES`]. Waits for the slot before reading
/// any of the body.
pub(super) async fn read_upload(
    mut multipart: Multipart,
    dir: &FsPath,
) -> Result<Upload, ApiError> {
    use tokio::io::AsyncWriteExt;
    let bad = |e: String| ApiError(StatusCode::BAD_REQUEST, e);
    let io = |e: std::io::Error| ApiError(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    let slot = UPLOAD_SLOT
        .clone()
        .acquire_owned()
        .await
        .map_err(|e| ApiError(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    // A directory of its own: no capture target (`<name>-cookies.txt`, ...)
    // can share it, so clearing leftovers never touches credentials.
    let uploads = dir.join(".uploads");
    for d in [dir, uploads.as_path()] {
        crate::setup::ensure_private_dir(d)
            .map_err(|e| ApiError(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    }
    // Leftover of an interrupted upload: only our own fixed filename, never
    // anything else (a source name may route capture targets in here).
    // We hold the only slot.
    std::fs::remove_file(uploads.join(UPLOAD_FILE)).ok();
    while let Some(mut field) = multipart
        .next_field()
        .await
        .map_err(|e| bad(e.to_string()))?
    {
        if field.name() != Some("file") {
            continue;
        }
        let mut opts = tokio::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        opts.mode(0o600);
        let path = uploads.join(UPLOAD_FILE);
        let file = opts.open(&path).await.map_err(io)?;
        let upload = Upload { path, _slot: slot };
        let mut out = tokio::io::BufWriter::new(file);
        let mut total: usize = 0;
        while let Some(chunk) = field.chunk().await.map_err(|e| bad(e.to_string()))? {
            total += chunk.len();
            if total > super::MAX_IMPORT_BYTES {
                return Err(ApiError(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "the upload is larger than the import limit".to_string(),
                ));
            }
            out.write_all(&chunk).await.map_err(io)?;
        }
        out.flush().await.map_err(io)?;
        return Ok(upload);
    }
    Err(bad("no \"file\" field in the upload".to_string()))
}

/// Shared body for `POST /api/connectors/:type/import` and
/// `POST /api/sources/:name/import` — `apiUpload`'s (`app.js`)
/// counterpart to live capture for a headless server: `dbs capture` on
/// a machine with a display produces a session artifact, uploaded here
/// as a single `multipart/form-data` `file` field. Validated with the
/// same functions `dbs-web::setup` already built for this
/// (`validate_netscape_cookies`/`validate_storage_state`/
/// `extract_session_zip`), written to `AuthCapture::target_path` (or a
/// default under `<base_dir>/captures/` when the connector doesn't
/// declare one — every real connector today doesn't), and registered
/// as a secret via `dbs-web::envfile` keyed by `AuthCapture::secret_key`
/// — exactly what the issue body specifies.
pub(super) async fn import_capture(
    state: &AppState,
    target: String,
    multipart: Multipart,
) -> Result<Json<Value>, ApiError> {
    require_setup_enabled(state)?;
    let config = state.config.current();
    let upload = read_upload(multipart, &config.base_dir.join("captures")).await?;
    let result = tokio::task::spawn_blocking(move || -> Result<Value, ApiError> {
        let mut storage = open_storage(&config)?;
        let (registry, _report) = build_registry(&config);
        let runner = SubprocessRunner::new(&config);
        let service = BackupService::new(&mut storage, &config, &registry, &runner);
        let (_rc, spec) = service.resolve_capture_target(&target)?;

        if spec.secret_key.is_empty() {
            return Err(ApiError(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("{target:?}'s connector declares no secret_key for its capture"),
            ));
        }

        let target_path = capture_target_path(&config, &target, &spec)?;
        let stage = config.base_dir.join("captures").join(".staging");
        install_capture(
            &spec.kind,
            &upload.path,
            &target_path,
            &stage,
            &fs_rename,
            || register_capture(&config, &spec, &target_path),
        )?;

        Ok(json!({
            "note": format!("Imported \u{2014} {} set.", spec.secret_key),
        }))
    })
    .await
    .map_err(|e| ApiError(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))??;
    Ok(Json(result))
}

pub(super) async fn import_connector(
    State(state): State<AppState>,
    Path(type_): Path<String>,
    multipart: Multipart,
) -> Result<Json<Value>, ApiError> {
    import_capture(&state, type_, multipart).await
}

pub(super) async fn import_source(
    State(state): State<AppState>,
    Path(name): Path<String>,
    multipart: Multipart,
) -> Result<Json<Value>, ApiError> {
    import_capture(&state, name, multipart).await
}

// -- export (issue #176) --------------------------------------------------
