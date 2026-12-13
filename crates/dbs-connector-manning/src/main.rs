//! The `dbs-connector-manning` subprocess binary (ADR-0001). Nothing
//! manning-specific here beyond constructing the connector.
//!
//! `DBS_MANNING_TEST_BASE_URL`, if set, overrides the API base URL — test-only,
//! so integration tests can point a real spawned binary at a mock server.

use dbs_connector_manning::ManningConnector;

fn main() {
    let mut connector = ManningConnector::new();
    if let Ok(base_url) = std::env::var("DBS_MANNING_TEST_BASE_URL") {
        connector = connector.with_base_url(base_url);
    }
    dbs_connector_support::run_connector_main(&mut connector);
}
