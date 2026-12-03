# #289 Serena multiplex cutover — production-readiness evidence

Branch: `feat/289-serena-cutover`, stacked on `feat/288-serena-liveness`
(rebased onto `bdae11d`).
Umbrella: #285. Slices: #286 (PR #291), #287 (PR #292), #288 (PR #293).
This slice prepares the cutover; it does not touch the live host.

## Preflight findings

- The repository already contained launchd/systemd templates for
  `io.vectorize.serena-multiplex.*` and `engram-serena-multiplex-*.service`.
  It contained **no** `io.vectorize.serena-liveness.*` template; the only
  liveness artifact was the Python module `serena_liveness.py` and its test.
  The fresh-install cleanup therefore removes the multiplex jobs and adds a
  guard that prevents any liveness job template from being introduced.
- `docs/native-instances.toml.example` was the compatibility stdio form used by
  the Python gateway test. The Rust registry already supported the supervisor
  form (`command`, `args`, `allowed_roots`, `port_base`, `idle_ttl_s`,
  `max_processes`, liveness/readiness timings). #289 turns the supervisor form
  into the canonical native template and moves the legacy form to a dedicated
  rollback example.
- Container runtime examples pointed Serena at the Python multiplex (:8893).
  They now relay to the host Rust gateway (:8898), which owns the supervisor;
  otherwise a fresh container topology would still require the removed hop.
- A parity harness can run both real implementations without touching the live
  host: the Python multiplex and Rust gateway are started on free test ports
  and both forward to the same deterministic fixture Serena upstream.
- The Python multiplex source and console script remain in the tree for the
  soak window. #232, not #289, deletes them.

## Plan

1. Ship a parity harness with a frozen call fixture, explained-diff allowlist,
   dynamic Rust port, and a read-tool gate that fails below 95% (current fixture: 10/10).
2. Ship a rollback-artifact helper (create/verify/restore/rehearse) with a
   SHA-256 manifest and path-traversal protection.
3. Migrate the native config template to the supervisor form; add a
   rollback-only URL relay template; point runtime examples at the Rust gateway.
4. Remove multiplex/liveness job templates from fresh-install topology and
   update install/setup/open-code/hook/rule docs.
5. Write the cutover/rollback runbook with exact commands, gates, soak metrics,
   and evidence list.
6. Add Rust parity coverage, a shell artifact selftest, and topology guards;
   avoid Python cutover tooling that #232 would have to delete.
7. Run adversarial review loops, then open the stacked PR and monitor CI.

Confidence after preflight: **0.86**. The mechanism is proven by the #286–#288
suites and a live harness run; residual risk is deployment-specific plist/path
drift and real-Serena cold-start latency, both owned by the post-merge soak.

## Parity evidence

Command (Rust integration test):

```bash
SERENA_PARITY_REPORT=artifacts/serena-parity.md \
  cargo test --manifest-path rust/Cargo.toml -p engram-mcp \
    --test serena_parity --locked -- --ignored --nocapture
```

Result on 2026-12-02:

- Fixture calls: 18 tool calls covering all 17 Serena tools plus one
  `search_for_pattern` overflow case, and one `tools/list` catalog comparison.
- Read-tool normalized identity: **10/10 (100%)** after removing only the
  session header and the freshness envelope from the comparison.
- Unexplained differences: **0**.
- Raw wire-identical calls: 0/19. The test reports raw identity separately:
  Python returns a downstream `Mcp-Session-Id`, Rust attaches
  `_meta.engram_freshness`, and `activate_project` interception text names the
  project in Python and the workspace in Rust. The freshness envelope is not
  blanket-allowlisted: `workspace` must equal the requested workspace and
  `backend_errors` must be empty, or the diff is unexplained.
- The allowlist contains only the two `activate_project` interception text
  paths; read-tool differences can never be allowlisted.
- The mock echoes the received tool arguments, so request-translation drift is
  visible, and `tools/list` is compared as a first-class result.
- The test exits non-zero on any unexplained diff or a read identity below
  95% (current fixture: 10/10, 100%). It runs in the `serena-parity` CI job.
- **Scope:** parity covers the URL-relay path. Supervisor spawn/eviction and
  liveness are covered by `serena_workspace_routing`, not this fixture.

## Test and evidence

Rust parity and shell rollback tooling:

```bash
cargo test --manifest-path rust/Cargo.toml -p engram-mcp --test serena_parity -- --ignored
sh scripts/serena-cutover-artifact.sh selftest
cargo test --manifest-path rust/Cargo.toml -p engram-mcp --test serena_workspace_routing
cargo test --manifest-path rust/Cargo.toml -p engram-mcp registry::tests
```

Result: parity integration test passed; rollback artifact selftest passed;
27 workspace-routing tests and 11 registry tests passed. The Python Serena
suite (including the pinned-endpoint regression and late-bind routing) is 109 passed.

There are no Python cutover-tooling modules or coverage gates to maintain after
the direction change; the harness and artifact checks are Rust/shell artifacts
inside the migration target.

## Control-objective mapping

Only controls with a concrete artifact in this slice are claimed.

| Objective | Control | Concrete evidence |
| --- | --- | --- |
| Change management | CM-3, CM-5 | stacked PR, cutover runbook with gates, explicit PR boundary, rollback procedure |
| Configuration management | CM-2, CM-6 | canonical/rollback registry templates, `tests/test_serena_deployment.py`, Rust registry rejection matrix |
| Developer security testing | SA-11 | parity harness in CI, 30+ focused tests, Rust `cargo test -p engram-mcp`, clippy/fmt |
| Audit and accountability | AU-2, AU-3 | `/admin/*` structured audit rows from #288, parity report, rollback SHA-256 manifest (archive anchored by `--sha256`) |
| Input validation / integrity | SI-10 | parity fixture allowlist, fail-closed unexplained diffs, artifact path-traversal/membership/digest tests |
| Least privilege / boundary | AC-6, SC-7 | Rust gateway stays loopback-only, `allowed_roots` authorization tests, no Python hop in final topology |
| Incident response | IR-4, IR-6 | documented rollback from a verified artifact, rehearsal gate, soak abort criteria |

OWASP ASVS 5.0 categories represented by tests: V1 Encoding and Sanitization
(artifact path handling and JSON parsing), V2 Validation and Business Logic
(parity gate and explain-only allowlist), V5 File Handling (safe archive
extraction), V13 Configuration (fresh-install topology and template guards),
and V15 Secure Coding and Architecture (fail-closed deployment gates). The
slice does not claim ASVS clauses beyond those concrete checks.

## Review loop outcomes

- Review pass 1 (adversarial, Engram-grounded): 22 findings across rollback
  restorability, parity semantics, harness isolation, live plists, docs, and
  evidence. All code/document findings were addressed: editable-install module
  resolution and isolated rehearsal; normalized-identity parity with explicit
  freshness assertions; argument echo and `tools/list` comparison; CI parity
  job and process-group cleanup; live plist/launcher archival and anchored
  SHA-256 verification; config allowed-root carry-over; container networking,
  rollback command, ASVS/control wording, and session-contract clarifications.
  Issue #232 was updated with the dependency-chain text.
- Review pass 2 (post-implementation): 20 findings, all addressed. P1 fixes
  covered cargo `--manifest-path`, artifact creation from the cutover commit,
  restoring all five modules including `zvec_policy.py`, `PYTHONPATH=src` for
  every documented module command, and site-packages-first module resolution.
  P2 fixes covered liveness/gateway rollback restore, container bridge
  topology, Linux verification, all-family stop loops, Linux allowed-root
  extraction, and systemd/liveness topology guards. P3 fixes covered the
  nearest-rank p95, portable process checks, artifact `--user-home` and
  rehearsal path output, staging fallback, DEVNULL server pipes, refusing
  allowlisted read diffs, catalog-drift/read-allowlist tests, and the hook
  documentation anchor.
- Review pass 3 (direction change): replaced the Python cutover tooling with
  `rust/crates/engram-mcp/tests/serena_parity.rs` and POSIX shell artifact/
  latency scripts. Findings were addressed: parity now fails on non-200 or
  missing-result calls and requires the freshness envelope; pinned activation
  is chosen per workspace and supervisor commands must pass
  `--project {workspace}`; the artifact requires live or fallback service
  definitions, archives `engram/__init__.py` and only the five Serena modules,
  rejects unsafe names/member types and manifest mismatches, and selftests the
  real modules; Rust child guards clean up on panic and readiness is checked at
  the MCP layer; latency uses the session header, fails on non-2xx/no-result,
  and checks initialize; docs use `python3`, separate systemd globs, and
  `curl -fsS` readiness. A follow-up verification pass found and fixed the
  late-bound workspace rebind (an unbound session that later binds a mapped
  workspace now moves to that endpoint before forwarding), corrected the
  rollback readiness probe, added negative artifact/parity tests, and aligned
  the Python supervisor `--project {workspace}` requirement in the docs.
- Review pass 4 (CodeRabbit, 15 threads): addressed all 15. Docs now require
  disjoint supervisor port ranges, document bridge vs host-network URLs and a
  host-only bridge bind, bound the soak window explicitly, use POST readiness
  after rollback, and list rollback-specific checks. The artifact checks
  multiplex coverage independently from liveness, the latency probe rejects
  `isError`/missing results, and the Rust parity client has finite timeouts.
  The Python rollback path keeps shared activation for unbound sessions,
  reconciles each bound session before forwarding, serializes per-session
  migration, and re-resolves supervisor endpoints on every forward.
- Review pass 5 (PR #303 CodeRabbit, 11 threads): corrected project-server
  filenames, Cargo manifest path, Python-compatible registry rollback,
  cutover-commit module archive (`--code-ref`), isolated validation spool,
  same-upstream latency measurement, parity relay-scope statement, and curl
  transfer bounds. Python now rejects shared-fallback mappings, activates
  explicit mapped endpoints, reports failed session replacement, and closes a
  replacement session when its downstream session disappears.
- Review pass 6 (PR #303 follow-up): validation temp config now lives in a
  `mktemp -d` directory ending in XXXXXX, and `refresh_session` shares the
  per-session migration lock with workspace rebinds. A regression test forces
  session-loss refresh during a mapped-workspace request and asserts the lock
  is re-entered without interleaving.

## Residual risks

- The live host plists/paths are deployment-local and outside this repository;
  the runbook requires `plutil -lint` and an explicit config validation start
  before the Python jobs are stopped.
- The 7-day soak and two-worktree live verification are post-merge, by design.
- Real Serena cold-start latency remains the known interaction risk from the
  #287 canary; the runbook treats the warm p95 and success-rate gates as
  blocking.
- Python multiprocessing/liveness code remains until #232; #289 explicitly
  keeps it as rollback-only.
