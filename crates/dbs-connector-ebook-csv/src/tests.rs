use super::*;
use dbs_core::Secrets;
use std::path::Path;

fn ctx() -> RunContext {
    RunContext {
        source_id: 1,
        source_name: "k".to_string(),
        cursor: None,
        since: None,
        secrets: Secrets::new(HashMap::new(), Vec::new()),
        run_id: 1,
        mode: "full".to_string(),
        full_refresh: true,
        limit: None,
        store_media: false,
        max_media_bytes: 0,
        download_dir: None,
        items_failed: 0,
        cancel: None,
        http: None,
    }
}

fn csv_file(tag: &str, contents: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!("dbs-ebook-csv-{}-{tag}.csv", std::process::id()));
    std::fs::write(&path, contents).unwrap();
    path
}

fn connector(path: &Path) -> EbookCsvConnector {
    let mut c = EbookCsvConnector::default();
    c.configure(&HashMap::from([(
        "path".to_string(),
        json!(path.to_str().unwrap()),
    )]))
    .unwrap();
    c
}

fn run(c: &mut EbookCsvConnector) -> Vec<Result<FetchEvent, ConnectorError>> {
    c.fetch(&ctx()).collect()
}

#[test]
fn parses_authors_formats_and_identity() {
    let p = csv_file(
        "ok",
        "title,authors,isbn,formats\n\
         Programming Rust,Jim Blandy;Jason Orendorff,9781492052548,EPUB;mobi\n\
         Rust  in Action,,,\n\
         Programming Rust,Dup,9781492052548,pdf\n\
         ,,,\n",
    );
    let ev = run(&mut connector(&p));
    let items: Vec<&BackupItem> = ev
        .iter()
        .filter_map(|e| match e {
            Ok(FetchEvent::Item(i)) => Some(i),
            _ => None,
        })
        .collect();
    assert_eq!(items.len(), 2);
    let pr = items
        .iter()
        .find(|i| i.external_id() == "9781492052548")
        .unwrap();
    assert_eq!(pr.raw["authors"], json!(["Jim Blandy", "Jason Orendorff"]));
    assert_eq!(pr.raw["formats"], json!(["epub", "mobi"]));
    assert_eq!(pr.body.as_deref(), Some("Jim Blandy, Jason Orendorff"));
    assert_eq!(pr.tags, ["kindle", "epub", "mobi"]);
    assert!(items
        .iter()
        .any(|i| i.external_id() == "title:rust in action"));
    assert!(matches!(
        ev.last(),
        Some(Ok(FetchEvent::ReconcileMarker(_)))
    ));
}

#[test]
fn title_only_csv_is_enough() {
    let p = csv_file("min", "title\nMinimal Book\n");
    let ev = run(&mut connector(&p));
    assert_eq!(ev.len(), 2);
}

#[test]
fn header_only_file_has_no_items_and_no_marker() {
    let p = csv_file("hdr", "title,authors,isbn,formats\n");
    assert!(run(&mut connector(&p)).is_empty());
}

#[test]
fn missing_path_missing_file_and_missing_title_column_are_config_errors() {
    assert!(matches!(
        run(&mut EbookCsvConnector::default()).as_slice(),
        [Err(ConnectorError::Config(_))]
    ));
    let gone = std::env::temp_dir().join("dbs-ebook-csv-nope.csv");
    assert!(matches!(
        run(&mut connector(&gone)).as_slice(),
        [Err(ConnectorError::Config(_))]
    ));
    let p = csv_file("notitle", "name\nX\n");
    assert!(matches!(
        run(&mut connector(&p)).as_slice(),
        [Err(ConnectorError::Config(_))]
    ));
}

#[test]
fn store_option_labels_items_and_bad_options_are_rejected() {
    let p = csv_file("store", "title\nA\n");
    let mut c = connector(&p);
    c.configure(&HashMap::from([("store".to_string(), json!("manual"))]))
        .unwrap();
    let ev = run(&mut c);
    let Ok(FetchEvent::Item(i)) = &ev[0] else {
        panic!("expected item")
    };
    assert_eq!(i.tags, ["manual"]);
    assert!(c
        .configure(&HashMap::from([("path".to_string(), json!(3))]))
        .is_err());
    assert!(c
        .configure(&HashMap::from([("store".to_string(), json!(" "))]))
        .is_err());
}

#[test]
fn enrich_option_is_read_and_validated() {
    let p = csv_file("enrich-opt", "title\nA\n");
    let mut c = connector(&p);
    c.configure(&HashMap::from([
        ("enrich".to_string(), json!(true)),
        ("enrich_limit".to_string(), json!(7)),
    ]))
    .unwrap();
    assert!(c.enrich.enabled && c.enrich.limit == 7);
    assert!(c
        .configure(&HashMap::from([("enrich".to_string(), json!("x"))]))
        .is_err());
    assert!(c.config_schema()["properties"]["enrich"].is_object());
}
