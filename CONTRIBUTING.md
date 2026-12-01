# Contributing

Thanks for looking. Issues and pull requests are welcome; the notes
below are what a change needs to get in.

## Building and testing

The toolchain `rust-toolchain.toml` names, and a C and C++ compiler for
the SQLite and DuckDB the CLI bundles.

```sh
cargo build --release -p zsql-cli                         # target/release/zsql
cargo test --workspace
cargo xtask golden --strict    # the 385 golden cases
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all --check
```

CI runs all of that, plus `cargo deny` over the dependency tree and a
macOS compile of the CLI, on every pull request.

## The goldens are the specification

`fixtures/golden` holds 385 cases captured from the planner this one
was written against: a spec, a security context, a universe, and the
SQL or the refusal expected. They are never edited to make a change
pass. A change that alters planned SQL is a change to the contract, and
the pull request should say why the new statement is right and the old
one was not; adding a case is the way to pin new behavior.

Where the captured SQL was itself wrong, the case goes on
`KNOWN_DIFFERENCES` in `crates/golden/src/lib.rs`, with text our SQL
must hold and the reason. The golden file stays as captured. Such a
case passes only while it differs in that way, so any other change to
it still fails, and it fails if it ever matches the golden again.

## What a pull request looks like

- One concern per pull request, with a message that says what changed
  and why, written for someone reading `git log` next year.
- Tests for behavior, next to the code that has it. The server's
  isolation tests drive the real router; a change to who may reach what
  belongs there.
- Formatted with `rustfmt` (the width is in `rustfmt.toml`), clean under
  clippy with warnings denied.
- No new dependency without a sentence on why an existing one would not
  do; the CLI is a single binary and every crate ships in it.
- Docs in `docs/` are design notes: update the one that describes what
  you changed. User-facing documentation lives at
  [0sql.io/docs](https://0sql.io/docs/) and is maintained separately.

## Reporting a bug

A spec, the model it was planned against (or a reduced one), the SQL or
refusal you got, and what you expected. `zsql explain --expr ...` and
`zsql --version` in the report save a round trip.

## Security

See [SECURITY.md](SECURITY.md). Please do not file security problems as
issues.

## Before a push: `bin/ci`

Every check CI runs, run here, in the same order: format, clippy, the
tests, the goldens strict, the CLI without its default features, the docs
with warnings denied, `cargo deny`, and the transports against the five
warehouses in `harness/sources/compose.yml`. When all of it passes,
`gh signoff` posts a green status to the commit, which is what branch
protection reads; `bin/ci --no-signoff` runs the same and only reports.

The sources step needs the docker socket. There is no flag to skip it: a
sign-off is a claim that everything passed. The macOS compile is the one
step a Linux machine cannot run, and CI's `macos` job keeps it.

`gh extension install basecamp/gh-signoff` once, and `gh signoff install`
once per repository to make the sign-off required.
