# Release checklist

1. Review [Unreleased](../../CHANGELOG.md#unreleased), migration notes and [workspace checks](../../CONTRIBUTING.md#local-checks). Confirm the intended version and commit with the maintainer.
2. A pushed `v*` tag triggers the release workflow. Use `vX.Y.Z` for a stable version. Tags containing a hyphen produce prereleases.
3. Verify the [build matrix](../reference/compatibility.md) and inspect each archive for dbs, the three default connector executables, README and linked documentation. Verify SHA256SUMS against the archives and install.sh.
4. In an isolated directory, check `dbs --help`, `dbs connectors list -v` with the extracted folder on PATH, and `dbs init`. Check the Linux installer against the tagged release. Confirm generated GitHub notes match the changelog and link to recovery guidance when needed.
