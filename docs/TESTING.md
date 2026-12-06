# Testing contract

Engram uses a practical test-pyramid invariant for business-logic changes:

1. **Unit tier:** deterministic policy and routing logic is tested without
   network, Postgres, containers, or real MCP daemons. The business-logic
   coverage gate is **at least 90% per module** for the Rust crates, checked by
   `rust/scripts/check_module_coverage.py` against `cargo llvm-cov`; exceptions
   must be listed with a reason in `rust/coverage-exceptions.toml`.
2. **Integration tier:** gateway/backend, Postgres ledger, and issue-provider
   wiring is tested in the dedicated integration jobs. Unit tests must not be
   replaced by integration tests merely to raise coverage.
3. **Deployment-smoke tier:** release binaries, MCP initialization, route order
   (`7999 -> 8898`), service health, and restart behavior are verified during
   deployment/release validation rather than mocked into unit tests. For the
   native zvec-grep LaunchAgent the smoke is
   `engram-zvec-grep-native install --restart` followed by
   `engram-zvec-grep-native verify`, plus a clean-environment
   `zg --server status --check-ready` before and after cutover.

Run the local gates from the repository root:

```bash
cargo fmt --manifest-path rust/Cargo.toml --all --check
cargo clippy --manifest-path rust/Cargo.toml --all-targets --locked -- -D warnings
cargo test --manifest-path rust/Cargo.toml --all --locked
```

The Postgres-backed `engram-ingest` harnesses need a disposable database whose
name contains `test`; see
[`rust/crates/engram-ingest/README.md`](../rust/crates/engram-ingest/README.md).
The invariant is a minimum distribution rule, not a claim that every line of
legacy transport, platform bootstrap, or third-party adapter code has 100%
coverage. New deterministic business logic must remain in the unit tier and
must not lower its 90% gate.
