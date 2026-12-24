//! Integration tests for `dbs check-freshness`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // test code

use std::io::Write;
use std::path::PathBuf;
use std::process::Command;

fn dbs_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_dbs"))
}

fn temp_dir(label: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("dbs-cli-fresh-test-{label}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_config(dir: &std::path::Path, sources_block: &str) -> PathBuf {
    let config_path = dir.join("dbs.toml");
    let mut file = std::fs::File::create(&config_path).unwrap();
    writeln!(file, "[dbs]").unwrap();
    writeln!(file, "database = \"dbs.sqlite3\"").unwrap();
    writeln!(file, "export_dir = \"exports\"").unwrap();
    writeln!(file, "download_root = \"downloads\"").unwrap();
    writeln!(file, "{sources_block}").unwrap();
    config_path
}

/// On Windows, `cargo test` prepends this test binary's own
/// build-output directory (`target/debug` — exactly `dbs_bin()`'s
/// parent, since `CARGO_BIN_EXE_dbs` points straight at it) to *this
/// test process's* `PATH`, for DLL resolution. After `cargo build
/// --workspace`, that same directory holds every real
/// `dbs-connector-*` binary this repo ships, so the spawned `dbs`
/// child below would inherit and genuinely discover them via
/// `PATH`-based connector search unless this strips that one entry —
/// this file's whole premise is that an enabled source always
/// surfaces "connector unavailable" (no discovery configured).
fn sanitized_path() -> std::ffi::OsString {
    let own_dir = dbs_bin().parent().map(std::path::Path::to_path_buf);
    let path_var = std::env::var_os("PATH").unwrap_or_default();
    std::env::join_paths(
        std::env::split_paths(&path_var).filter(|p| Some(p.as_path()) != own_dir.as_deref()),
    )
    .unwrap_or(path_var)
}

fn run(
    dir: &std::path::Path,
    config_path: &std::path::Path,
    args: &[&str],
) -> std::process::Output {
    Command::new(dbs_bin())
        .current_dir(dir)
        .env("PATH", sanitized_path())
        .arg("--config")
        .arg(config_path)
        .args(args)
        .output()
        .unwrap()
}

/// `check-freshness` is read-only and never creates the database, so make one.
fn init_db(dir: &std::path::Path, config_path: &std::path::Path) {
    let out = run(dir, config_path, &["doctor"]);
    assert!(dir.join("dbs.sqlite3").exists(), "{out:?}");
}

#[test]
fn missing_database_is_a_config_error_and_is_not_created() {
    let dir = temp_dir("nodb");
    let config_path = write_config(&dir, "");
    let out = run(&dir, &config_path, &["check-freshness"]);
    assert_eq!(out.status.code(), Some(4), "{out:?}");
    assert!(!dir.join("dbs.sqlite3").exists());
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn check_never_modifies_the_main_database_file() {
    let dir = temp_dir("bytes");
    let config_path = write_config(&dir, "");
    init_db(&dir, &config_path);
    let db = dir.join("dbs.sqlite3");
    let before = std::fs::read(&db).unwrap();
    let out = run(&dir, &config_path, &["check-freshness"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(std::fs::read(&db).unwrap(), before);
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn no_enabled_sources_is_fresh_and_pings() {
    let dir = temp_dir("none");
    let config_path = write_config(&dir, "");
    init_db(&dir, &config_path);
    let (url, hits) = serve_once();
    let out = run(&dir, &config_path, &["check-freshness", "--ping-url", &url]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert!(hits
        .recv_timeout(std::time::Duration::from_secs(5))
        .unwrap()
        .starts_with("GET "));
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn never_run_source_exits_one_and_posts_webhook() {
    let dir = temp_dir("never");
    let config_path = write_config(&dir, "[sources.a]\ntype = \"raindrop\"\nenabled = true\n");
    init_db(&dir, &config_path);
    let (url, hits) = serve_once();
    let out = run(
        &dir,
        &config_path,
        &["check-freshness", "--webhook-url", &url],
    );
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stdout).contains("NEVER RUN"));
    let req = hits
        .recv_timeout(std::time::Duration::from_secs(5))
        .unwrap();
    assert!(
        req.starts_with("POST ") && req.contains("NEVER RUN"),
        "{req}"
    );
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn invalid_max_age_is_a_config_error() {
    let dir = temp_dir("badage");
    let config_path = write_config(&dir, "");
    let out = run(
        &dir,
        &config_path,
        &["check-freshness", "--max-age", "soon"],
    );
    assert_eq!(out.status.code(), Some(4), "{out:?}");
    std::fs::remove_dir_all(&dir).ok();
}

/// One-shot HTTP server: replies 200 and sends the raw request out on the channel.
fn serve_once() -> (String, std::sync::mpsc::Receiver<String>) {
    use std::io::Read;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/hook", listener.local_addr().unwrap());
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let Ok((mut s, _)) = listener.accept() else {
            return;
        };
        let mut buf = vec![0u8; 8192];
        let mut got = String::new();
        // Read until headers + the declared body have arrived (or the peer pauses).
        s.set_read_timeout(Some(std::time::Duration::from_millis(500)))
            .ok();
        while let Ok(n) = s.read(&mut buf) {
            if n == 0 {
                break;
            }
            got.push_str(&String::from_utf8_lossy(&buf[..n]));
            if got.starts_with("GET ") && got.contains("\r\n\r\n") {
                break;
            }
        }
        s.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
            .ok();
        tx.send(got).ok();
    });
    (url, rx)
}
