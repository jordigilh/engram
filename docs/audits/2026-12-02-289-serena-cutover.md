# #289 Serena multiplex cutover — production-readiness evidence

Branch: `feat/289-serena-cutover`, stacked on `feat/288-serena-liveness`
(head before this slice: `c775e9f`).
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
  host: the Python multiplex and Rust gateway each own the same deterministic
  fixture Serena upstream through their workspace supervisors, and the Rust
  gateway accepts a dynamic `--port`.
- The Python multiplex source and console script remain in the tree for the
  soak window. #232, not #289, deletes them.

## Plan

1. Ship a parity harness with a frozen call fixture, explained-diff allowlist,
   dynamic Rust port, and a hard 95% read-tool gate.
2. Ship a rollback-artifact helper (create/verify/restore/rehearse) with a
   SHA-256 manifest and path-traversal protection.
3. Migrate the native config template to the supervisor form; add a
   rollback-only URL relay template; point runtime examples at the Rust gateway.
4. Remove multiplex/liveness job templates from fresh-install topology and
   update install/setup/open-code/hook/rule docs.
5. Write the cutover/rollback runbook with exact commands, gates, soak metrics,
   and evidence list.
6. Add tests for parity allowlisting, artifact safety, and topology guards;
   keep coverage >= 90% for the new deploy modules.
7. Run adversarial review loops, then open the stacked PR and monitor CI.

Confidence after preflight: **0.86**. The mechanism is proven by the #286–#288
suites and a live harness run; residual risk is deployment-specific plist/path
drift and real-Serena cold-start latency, both owned by the post-merge soak.

## Parity evidence

Command:

```bash
cargo build --manifest-path rust/Cargo.toml -p engram-mcp --locked
PYTHONPATH=src python -m engram.deploy.serena_parity \
  --rust-binary rust/target/debug/engram-mcp
```

Result on 2026-12-02:

- Fixture calls: 18 tool calls covering all 17 Serena tools plus one
  `search_for_pattern` overflow case, and one `tools/list` catalog comparison.
- Read-tool normalized identity: **10/10 (100%)** after removing only the
  session header and the freshness envelope from the comparison.
- Unexplained differences: **0**.
- Raw wire-identical calls: 0/19. The harness reports raw identity separately:
  Python returns a downstream `Mcp-Session-Id`, Rust attaches
  `_meta.engram_freshness`, and `activate_project` interception text names the
  project in Python and the workspace in Rust. The freshness envelope is not
  blanket-allowlisted: `workspace` must equal the requested workspace and
  `backend_errors` must be empty, or the diff is unexplained.
- The allowlist contains only the two `activate_project` interception text
  paths; every entry requires a human-readable reason. Unit tests prove an
  unlisted Serena payload difference stays unexplained and fails the report.
- The mock echoes the received tool arguments, so request-translation drift is
  visible, and `tools/list` is compared as a first-class result.
- The harness exits non-zero on any unexplained diff or a read identity below
  95%. It runs in the `serena-parity` CI job.

## Test and coverage evidence

Python (new/changed suites):

```bash
PYTHONPATH=src python -m pytest \
  tests/test_serena_parity_harness.py \
  tests/test_serena_cutover_artifact.py \
  tests/test_serena_deployment.py \
  tests/test_serena_latency_probe.py -q
```

Result: 57 passed, 1 skipped (the live harness test runs only when
`ENGRAM_MCP_BIN` is set; it passed separately with the built binary).
`tests/test_engram_gateway.py`: 132 passed, including the canonical supervisor
example and the rollback loader.

Coverage (branch, targeted modules):

| Module | Coverage |
| --- | --- |
| `src/engram/deploy/serena_parity.py` | 91% |
| `src/engram/deploy/serena_cutover_artifact.py` | 92% |

CI enforces both at `--fail-under=90`. The live subprocess orchestration is
excluded with a pragma; the pure comparison/allowlist/artifact paths are
covered, and the live path is exercised by the harness invocation above.

Rust:

```bash
cargo fmt --manifest-path rust/Cargo.toml --all --check
cargo test --manifest-path rust/Cargo.toml -p engram-mcp registry::tests --locked
```

Result: 11 registry tests passed, including the canonical supervisor template
and the rollback URL relay. The full Rust suite is part of CI.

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
