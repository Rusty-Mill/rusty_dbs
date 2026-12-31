# Contributing

## Before you start
- Match surrounding conventions when editing existing code.
- Keep diffs focused — one logical change per PR.
- For large or hard-to-reverse changes (schema/data migrations, public API changes,
  deletions, dependency/toolchain bumps), open an issue or draft PR to discuss first.

## Workflow
1. Branch off the default branch.
2. Make your change. State the *why* in commit messages or PR description for any
   non-obvious decision.
3. Add tests for non-trivial logic — happy path and at least one failure/boundary case.
   Spikes/prototypes are exempt but should say so in the PR.
4. Add or update Rust documentation comments on any public surface you touched.
5. Open a PR — pick the template that matches (feature / bug fix / docs / chore).

## Local checks

Use current stable Rust with Clippy and rustfmt. The workspace declares Rust 1.88 as its minimum. For a focused check run `cargo test -p dbs-core --lib templates`. Linux CI runs cargo-deny and these checks from the root. Build the binaries before discovery tests.

The documentation checks use Node.js 22 or newer with no npm install. Stage new files before checking links so Git lists them. The inventory check compares the README count and connector table with Cargo's default members and the handshakes from freshly built debug binaries. It sends no fetch requests.

```bash
node --test scripts/check-docs.test.mjs
node scripts/check-docs.mjs links
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo build --workspace --all-features
node scripts/check-docs.mjs inventory
for b in target/debug/dbs-connector-*; do
  case "$b" in *.d) continue;; esac
  ./target/debug/dbs connectors check "$b" || exit 1
done
cargo test
cargo test --workspace --all-features
```

Windows CI runs the full core library suite and the CLI tests that verify import-db refuses to write. See [adding a connector](docs/development/adding-a-connector.md) and [release checks](docs/development/releasing.md).

## Code style
- Explicit over implicit; use clear types at public boundaries.
- Flat control flow — guard clauses, early returns, avoid >3 levels of nesting.
- Short, single-purpose functions.
- Minimal dependencies — justify any new third-party one in the PR description.
- Never commit or log secrets/credentials. Validate external input at the boundary.
- Propagate Result errors with context. Follow workspace Clippy rules for unwrap, expect and panic.

## Review & merge
- Every change lands through a PR — no direct pushes to the default branch.
- CI must be green before merge.
- At least one approval required (see CODEOWNERS if present).
- Reviewers: check for scope creep, missing tests, and unexplained non-obvious decisions.
- Merge with a **merge commit** ("Create a merge commit" — merge and sync). Do **not**
  squash-merge or rebase-merge: full commit history is preserved deliberately.
