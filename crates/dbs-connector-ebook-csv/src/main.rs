//! The `dbs-connector-ebook-csv` subprocess binary (ADR-0001). Nothing
//! CSV-specific here beyond constructing the connector.

use dbs_connector_ebook_csv::EbookCsvConnector;

fn main() {
    let mut connector = EbookCsvConnector::default();
    dbs_connector_support::run_connector_main(&mut connector);
}
