//! The `dbs-connector-packt` subprocess binary (ADR-0001). Nothing
//! packt-specific here beyond constructing the connector.
//!
//! `DBS_PACKT_TEST_BASE_URL`, if set, overrides the API base URL — test-only,
//! so integration tests can point a real spawned binary at a mock server.

use dbs_connector_packt::PacktConnector;

fn main() {
    let mut connector = PacktConnector::new();
    if let Ok(base_url) = std::env::var("DBS_PACKT_TEST_BASE_URL") {
        connector = connector.with_base_url(base_url);
    }
    dbs_connector_support::run_connector_main(&mut connector);
}
