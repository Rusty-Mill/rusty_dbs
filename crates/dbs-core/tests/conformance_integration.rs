#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // test code
//! Golden-transcript and real-subprocess tests for `dbs_core::conformance`.

use std::path::PathBuf;
use std::time::Duration;

use dbs_core::conformance::{check_binary, check_handshake, check_stream, Report};

fn golden(name: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden")
        .join(name);
    std::fs::read_to_string(path).unwrap()
}

fn lines(name: &str) -> Vec<String> {
    golden(name).lines().map(str::to_string).collect()
}

fn failed(report: &Report) -> Vec<&'static str> {
    report
        .checks
        .iter()
        .filter(|c| c.failure.is_some())
        .map(|c| c.name)
        .collect()
}

#[test]
fn golden_handshake_and_stream_conform() {
    let (report, h) = check_handshake(&golden("handshake-valid.json"));
    assert!(report.passed(), "{report:?}");
    let report = check_stream(&h.unwrap(), &lines("stream-ok.jsonl"));
    assert!(report.passed(), "{report:?}");
}

#[test]
fn golden_broken_transcripts_fail_the_named_check() {
    let (report, _) = check_handshake(&golden("handshake-bad-version.json"));
    assert_eq!(failed(&report), ["handshake.contract"]);
    let (_, h) = check_handshake(&golden("handshake-valid.json"));
    let h = h.unwrap();
    for (file, check) in [
        ("stream-no-terminal.jsonl", "stream.terminal"),
        ("stream-after-done.jsonl", "stream.terminal"),
        ("stream-bad-kind.jsonl", "stream.items"),
    ] {
        assert_eq!(failed(&check_stream(&h, &lines(file))), [check], "{file}");
    }
    assert_eq!(
        failed(&check_handshake("not json").0),
        ["handshake.json"],
        "malformed handshake"
    );
}

fn fixture(args: &[&str], run: bool) -> Report {
    let args: Vec<String> = args.iter().map(ToString::to_string).collect();
    check_binary(
        &PathBuf::from(env!("CARGO_BIN_EXE_test_connector_fixture")),
        &args,
        run,
        Duration::from_secs(5),
    )
}

#[test]
fn fixture_conforms_and_broken_fixtures_do_not() {
    assert!(fixture(&["valid"], false).passed());
    assert!(fixture(&["run", "ok", "3"], true).passed());
    assert!(fixture(&["run", "error", "auth", "no key"], true).passed());
    assert_eq!(
        failed(&fixture(&["bad-version"], false)),
        ["handshake.contract"]
    );
    assert_eq!(failed(&fixture(&["malformed"], false)), ["handshake.json"]);
    assert_eq!(
        failed(&fixture(&["run", "no-terminal"], true)),
        ["stream.terminal"]
    );
    assert_eq!(
        failed(&fixture(&["run", "malformed"], true)),
        ["stream.json"]
    );
}
