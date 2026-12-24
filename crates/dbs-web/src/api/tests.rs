//! `/api` helper tests.

use super::*;
use dbs_core::{Capabilities, ConnectorRegistry, Handshake, RegisteredConnector};

fn fake_rc(type_: &str, pip: &[&str], playwright: bool) -> RegisteredConnector {
    RegisteredConnector {
        type_: type_.to_string(),
        plugin_id: format!("{type_}:{type_}"),
        dist_name: type_.to_string(),
        is_builtin: true,
        command: std::path::PathBuf::from("unused"),
        args: Vec::new(),
        handshake: Handshake {
            type_: type_.to_string(),
            core_api_version: 1,
            schema_version: 1,
            capabilities: Capabilities::default(),
            secret_keys: vec![],
            item_kinds: vec!["item".to_string()],
            display_name: None,
            description: None,
            export_profile: None,
            auth_capture: None,
            volatile_fields: Vec::new(),
            required_fields: Vec::new(),
            pip_requirements: pip.iter().map(|s| s.to_string()).collect(),
            needs_playwright_browser: playwright,
            config_schema: Value::Null,
        },
    }
}

#[test]
fn a_token_only_connector_needs_no_install() {
    let registry = ConnectorRegistry::from_resolved([fake_rc("pinboard", &[], false)]);
    let mut row = json!({"type": "pinboard"});
    annotate_install_requirements(&mut row, &registry);
    assert_eq!(row["needs_install"], false);
    assert_eq!(row["install_requirements"], json!([]));
}

#[test]
fn pip_packages_and_playwright_are_listed_in_install_order() {
    let registry =
        ConnectorRegistry::from_resolved([fake_rc("skool", &["playwright", "yt-dlp"], true)]);
    let mut row = json!({"type": "skool"});
    annotate_install_requirements(&mut row, &registry);
    assert_eq!(row["needs_install"], true);
    assert_eq!(
        row["install_requirements"],
        json!(["playwright", "yt-dlp", "chromium (Playwright)"])
    );
}

#[test]
fn a_row_for_an_unknown_type_is_marked_as_needing_nothing() {
    let registry = ConnectorRegistry::new();
    let mut row = json!({"type": "ghost"});
    annotate_install_requirements(&mut row, &registry);
    assert_eq!(row["needs_install"], false);
}

#[test]
fn a_malformed_row_is_left_untouched() {
    let registry = ConnectorRegistry::new();
    let mut row = json!(["not", "an", "object"]);
    annotate_install_requirements(&mut row, &registry);
    assert_eq!(row, json!(["not", "an", "object"]));
}

#[cfg(unix)]
#[test]
fn concurrent_installs_of_one_capture_never_interleave() {
    let dir = std::env::temp_dir().join(format!("dbs-install-race-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("cap");
    let handles: Vec<_> = (0..8)
        .map(|i| {
            let path = path.clone();
            std::thread::spawn(move || {
                let body =
                    format!("# Netscape HTTP Cookie File\n.a.com\tTRUE\t/\tFALSE\t0\tn\t{i}\n");
                install_bytes(
                    "browser_cookies",
                    body.as_bytes(),
                    &path,
                    &fs_rename,
                    || Ok(()),
                )
                .unwrap();
            })
        })
        .collect();
    handles.into_iter().for_each(|h| h.join().unwrap());
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.starts_with("# Netscape HTTP Cookie File\n.a.com"));
    assert_eq!(top_level(&dir), ["cap"], "no staged or backup leftovers");
}

#[cfg(unix)]
fn install_dir(label: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("dbs-install-{label}-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&dir));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[cfg(unix)]
const COOKIES: &[u8] = b"# Netscape HTTP Cookie File\n.a.com\tTRUE\t/\tFALSE\t0\tn\tv\n";

#[cfg(unix)]
#[test]
fn a_failed_restore_keeps_the_backup_and_reports_a_recovery_error() {
    let dir = install_dir("restore-fails");
    let path = dir.join("cap");
    std::fs::write(&path, b"previous-capture").unwrap();
    // Registration fails, then the rename back from `.old` fails too.
    let rename = |from: &FsPath, to: &FsPath| {
        if from.extension().is_some_and(|e| e == "old") {
            Err(std::io::Error::other("injected"))
        } else {
            std::fs::rename(from, to)
        }
    };
    let err = install_bytes("browser_cookies", COOKIES, &path, &rename, || {
        Err(ApiError(
            StatusCode::INTERNAL_SERVER_ERROR,
            "register failed".into(),
        ))
    })
    .unwrap_err();
    assert!(
        err.1.contains(&format!("{}.old", slot_key(&path))),
        "{}",
        err.1
    );
    assert!(err.1.contains("could not be restored"));
    assert!(
        !err.1.contains(dir.to_str().unwrap()),
        "no paths in the error"
    );
    assert_eq!(
        std::fs::read(slot(&path, "old")).unwrap(),
        b"previous-capture"
    );
    assert!(!slot(&path, "new").exists());
}

#[cfg(unix)]
#[test]
fn an_unresolved_backup_blocks_the_next_import_and_is_never_overwritten() {
    let dir = install_dir("blocked");
    let path = dir.join("cap");
    std::fs::create_dir_all(slot(&path, "old").parent().unwrap()).unwrap();
    std::fs::write(slot(&path, "old"), b"only-copy").unwrap();
    let err = install_bytes("browser_cookies", COOKIES, &path, &fs_rename, || Ok(())).unwrap_err();
    assert_eq!(err.0, StatusCode::CONFLICT);
    assert!(err.1.contains(".old"));
    assert_eq!(std::fs::read(slot(&path, "old")).unwrap(), b"only-copy");
    assert!(
        !path.exists() && !slot(&path, "new").exists(),
        "nothing was staged"
    );
}

#[cfg(unix)]
#[test]
fn a_backup_left_beside_the_target_by_an_older_version_also_blocks() {
    let dir = install_dir("legacy");
    let path = dir.join("cap");
    std::fs::write(dir.join("cap.old"), b"only-copy").unwrap();
    let err = install_bytes("browser_cookies", COOKIES, &path, &fs_rename, || Ok(())).unwrap_err();
    assert_eq!(err.0, StatusCode::CONFLICT);
    assert_eq!(std::fs::read(dir.join("cap.old")).unwrap(), b"only-copy");
}

#[cfg(unix)]
#[test]
fn staging_and_recovery_never_touch_other_targets_or_their_lookalike_names() {
    let dir = install_dir("isolated");
    let path = dir.join("cap");
    // Another configured target that looks like this one's old staging names.
    let other = dir.join("cap.new/p-cookies.txt");
    std::fs::create_dir_all(other.parent().unwrap()).unwrap();
    std::fs::write(&other, b"other-credentials").unwrap();
    std::fs::write(dir.join("cap.new/p-cookies.txt.old"), b"other-backup").unwrap();
    install_bytes("browser_cookies", COOKIES, &path, &fs_rename, || Ok(())).unwrap();
    install_bytes("browser_cookies", b"junk", &path, &fs_rename, || Ok(())).unwrap_err();
    assert_eq!(std::fs::read(&other).unwrap(), b"other-credentials");
    assert_eq!(
        std::fs::read(dir.join("cap.new/p-cookies.txt.old")).unwrap(),
        b"other-backup"
    );
}

#[cfg(unix)]
#[test]
fn targets_that_are_not_plain_children_of_captures_are_refused() {
    let dir = install_dir("in-staging");
    let stage = dir.join(".staging");
    let up = dir.join("up");
    std::fs::write(&up, COOKIES).unwrap();
    let path = stage.join("cap");
    let err =
        install_capture("browser_cookies", &up, &path, &stage, &fs_rename, || Ok(())).unwrap_err();
    assert_eq!(err.0, StatusCode::BAD_REQUEST);
    // Aliases and look-alikes of a destination fail closed instead of
    // getting a recovery slot of their own.
    for alias in ["sub/../cap", "sub/cap", ".staging/../.staging/x", ".hidden"] {
        let alias = dir.join(alias);
        let err = install_capture(
            "browser_cookies",
            &up,
            &alias,
            &stage,
            &fs_rename,
            || Ok(()),
        )
        .unwrap_err();
        assert_eq!(err.0, StatusCode::BAD_REQUEST, "{alias:?}");
    }
}

#[cfg(unix)]
#[test]
fn a_failed_swap_restores_the_previous_capture() {
    let dir = install_dir("swap-fails");
    let path = dir.join("cap");
    std::fs::write(&path, b"previous-capture").unwrap();
    let rename = |from: &FsPath, to: &FsPath| {
        if from.extension().is_some_and(|e| e == "new") {
            Err(std::io::Error::other("injected"))
        } else {
            std::fs::rename(from, to)
        }
    };
    install_bytes("browser_cookies", COOKIES, &path, &rename, || Ok(())).unwrap_err();
    assert_eq!(std::fs::read(&path).unwrap(), b"previous-capture");
    assert_eq!(top_level(&dir), ["cap"]);
}

/// Test shim: stages `data` as an upload file, then installs it.
fn install_bytes(
    kind: &str,
    data: &[u8],
    path: &FsPath,
    rename: Rename,
    register: impl FnOnce() -> Result<(), ApiError>,
) -> Result<(), ApiError> {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let up = std::env::temp_dir().join(format!("dbs-upload-{}-{n}", std::process::id()));
    std::fs::write(&up, data).unwrap();
    let stage = path.parent().unwrap().join(".staging");
    let result = install_capture(kind, &up, path, &stage, rename, register);
    std::fs::remove_file(&up).ok();
    result
}

#[test]
fn a_failed_zip_import_leaves_the_existing_profile_unchanged() {
    use std::io::Write;
    let dir = std::env::temp_dir().join(format!("dbs-zip-stage-{}", std::process::id()));
    std::fs::remove_dir_all(&dir).ok();
    std::fs::create_dir_all(dir.join("profile/Default")).unwrap();
    let path = dir.join("profile");
    std::fs::write(path.join("Default/Cookies"), b"old").unwrap();
    let mut buf = std::io::Cursor::new(Vec::new());
    {
        let mut zip = zip::ZipWriter::new(&mut buf);
        let o: zip::write::FileOptions<()> = zip::write::FileOptions::default();
        zip.start_file("w/Default/Cookies", o).unwrap();
        zip.write_all(b"new").unwrap();
        zip.start_file("w/../../evil", o).unwrap();
        zip.write_all(b"x").unwrap();
        zip.finish().unwrap();
    }
    let err = install_bytes("browser_session", buf.get_ref(), &path, &fs_rename, || {
        Ok(())
    })
    .unwrap_err();
    assert_eq!(err.0, StatusCode::BAD_REQUEST);
    assert_eq!(std::fs::read(path.join("Default/Cookies")).unwrap(), b"old");
    assert_eq!(top_level(&dir), ["profile"], "staging/backup left behind");
    std::fs::remove_dir_all(&dir).ok();
}

/// Sorted entries of `dir` other than the managed staging directory, which
/// must itself be empty (no slot files left behind).
fn top_level(dir: &FsPath) -> Vec<String> {
    let staging = dir.join(".staging");
    assert_eq!(std::fs::read_dir(&staging).map_or(0, Iterator::count), 0);
    let mut names: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n != ".staging")
        .collect();
    names.sort();
    names
}

/// A target's staging slot file (`new` or `old`) in its sibling `.staging`.
fn slot(path: &FsPath, ext: &str) -> std::path::PathBuf {
    path.parent()
        .unwrap()
        .join(".staging")
        .join(format!("{}.{ext}", slot_key(path)))
}

#[test]
fn a_verbatim_prefixed_captures_dir_matches_its_prefix_free_children() {
    let captures = FsPath::new(r"\\?\C:\data/captures");
    assert!(is_plain_child(
        captures,
        FsPath::new(r"C:\data/captures/cap")
    ));
    assert!(!is_plain_child(
        captures,
        FsPath::new(r"C:\data/captures/.staging")
    ));
    assert!(!is_plain_child(captures, FsPath::new(r"C:\data/other/cap")));
}
