//! The `dbs-connector-manning` subprocess binary (ADR-0001) opts into
//! single-hop GETs for same-origin session renewal.
//!
//! `DBS_MANNING_TEST_BASE_URL`, if set, overrides the API base URL — test-only,
//! so integration tests can point a real spawned binary at a mock server.

use dbs_connector_manning::ManningConnector;

fn main() {
    let mut connector = ManningConnector::new();
    if let Ok(base_url) = std::env::var("DBS_MANNING_TEST_BASE_URL") {
        connector = connector.with_base_url(base_url);
    }
    dbs_connector_support::run_connector_main_with_single_hop_gets(&mut connector);
}
