# Connector wire protocol

The contract between `dbs` and a `dbs-connector-<type>` executable, as decided
in [ADR-0001](adr/0001-dynamic-plugin-registry.md). Everything is one JSON
object per line.

1. **Handshake** — on start the connector writes one line: `type`,
   `core_api_version`, `schema_version`, `capabilities`, `item_kinds`,
   `secret_keys`, optional `display_name`, `description`, `config_schema`,
   `required_fields`, … (`dbs_core::Handshake`).
2. **Context** — the host writes one `WireRunContext` line to stdin.
3. **Stream** — the connector writes `{"line":"event",...}` lines (`Item`,
   `Checkpoint`, `ReconcileMarker`) and then exactly one terminal
   `{"line":"done","status":"ok"}` or `{"status":"error","kind":...,"message":...}`.

## Checking a connector

```
dbs connectors check ./dbs-connector-foo          # handshake only
dbs connectors check ./dbs-connector-foo --run    # + a small run, empty secrets
```

Exit 0 when every check passes, 1 otherwise. `--run` sends `limit: 5` and no
credentials; ending in a `done` error (e.g. `auth`) is conformant, a missing
or duplicated `done`, non-JSON lines, undeclared `item_kind`s and empty
`external_id`s are not. `--run` may hit the network, so it is opt-in.

Golden transcripts (both accepted and deliberately broken) live in
`crates/dbs-core/tests/golden/` and are replayed by
`crates/dbs-core/tests/conformance_integration.rs`; the check logic is
`crates/dbs-core/src/conformance.rs`.

## Versioning policy

`core_api_version` is the protocol major version, one integer. The host loads a
connector only when it equals `CURRENT_API_VERSION`.

- **Compatible (no bump):** adding an optional handshake field, an optional
  `WireRunContext` field (`#[serde(default)]` on the receiving side), or a new
  `WireErrorKind` the host maps to an existing error class.
- **Breaking (bump `CORE_API_VERSION`):** removing or renaming a field, changing a
  field's type or meaning, adding a required field, adding a stream line kind
  hosts must understand, or changing the terminal-line rule.
- Every breaking change updates the golden transcripts in the same PR, and the
  CHANGELOG names the new version.
- `schema_version` is the connector's own item/cursor schema version, not the
  protocol's.

## Safety of the check

The binary runs with a scrubbed environment (only `PATH`, `SystemRoot`,
`TMPDIR`, `TEMP`), one process for handshake and run, and its output is capped
(1 MiB per line, 10,000 lines, 16 MiB) with a hard `--timeout`; exceeding any
of them fails the `spawn` check and kills the child. It is not a sandbox: only
check binaries you trust to execute.
