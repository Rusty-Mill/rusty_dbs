# Add a backup connector

1. Follow the Raindrop package layout under `crates/`. Register the package in workspace members. Keep extras out of default-members unless intentionally changing the shipped set.
2. Implement the Connector trait in the library. Use dbs-connector-support for the binary entry point. Reserve stdout for the [wire protocol](../protocol.md). Declare secret keys, configuration schema, capabilities and item kinds in the handshake.
3. Validate per-source options and test mapping, pagination, checkpoints and failure handling with local fixtures. See [configuration decisions](../adr/0002-per-source-connector-config.md).
4. Build the CLI and connector before checking discovery. For example, from the repository root on Linux run `cargo build --locked` then `target/debug/dbs connectors check target/debug/dbs-connector-raindrop`. Substitute the new binary after building its package.
5. Update the [inventory](../reference/connectors.md) with the exact handshake type and binary name. Check whether configuration examples, Docker or release packaging need changes. Run [workspace checks](../../CONTRIBUTING.md#local-checks).
