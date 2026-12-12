//! The `dbs-connector-library` subprocess binary (ADR-0001). Nothing
//! library-specific here beyond constructing the connector.

use dbs_connector_library::{LibraryConfig, LibraryConnector};

fn main() {
    let mut connector = LibraryConnector::new(LibraryConfig::default());
    dbs_connector_support::run_connector_main(&mut connector);
}
