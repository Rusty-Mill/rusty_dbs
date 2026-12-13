//! The `dbs-connector-humble` subprocess binary (ADR-0001). Nothing
//! humble-specific here beyond constructing the connector.
//!
//! `DBS_HUMBLE_TEST_BASE_URL`, if set, overrides the API base URL — test-only,
//! so integration tests can point a real spawned binary at a mock server.

use dbs_connector_humble::HumbleConnector;

fn main() {
    let mut connector = HumbleConnector::new();
    if let Ok(base_url) = std::env::var("DBS_HUMBLE_TEST_BASE_URL") {
        connector = connector.with_base_url(base_url);
    }
    dbs_connector_support::run_connector_main(&mut connector);
}
