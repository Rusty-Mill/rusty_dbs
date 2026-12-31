# dbs documentation

## Run a backup

1. [Install dbs and verify a Raindrop backup](../README.md#install-the-dbs-cli).
2. [Choose connectors](reference/connectors.md) and [set up browser login](guides/first-backup.md).
3. [Schedule and monitor backups](guides/operations.md), [publish exports](guides/exports.md) and [test recovery](guides/recovery.md).

For specialized workflows, see [ebook libraries](guides/books.md) and the [knowledge pipeline](guides/pipeline.md).

## Look up a contract

- [Build options and platforms](reference/compatibility.md)
- [Export schema and tombstones](export-schema.md)
- [Connector protocol and versioning](protocol.md)

## Develop and release

Start with [architecture](../ARCHITECTURE.md) and [contributing](../CONTRIBUTING.md). See [adding a connector](development/adding-a-connector.md), [releasing](development/releasing.md), [changelog](../CHANGELOG.md) and [security reporting](../SECURITY.md).

## Decisions and history

- Accepted decisions cover [subprocess discovery](adr/0001-dynamic-plugin-registry.md) and [per-source configuration](adr/0002-per-source-connector-config.md).
- Design notes cover the [pipeline proposal](design/knowledge-pipeline-reddit-youtube.md) and [Reddit OAuth evaluation](design/reddit-oauth-evaluation.md).
- Archived records include the [Python port assessment](history/python-port.md) and [earlier release notes](history/release-notes.md).
