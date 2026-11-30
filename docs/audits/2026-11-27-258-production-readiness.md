# #258 PDF ingestion — production-readiness audit (FedRAMP / OWASP ASVS)

Date: 2026-11-27
Scope: PR #260 / issue #258, Rust `engram-ingest` PDF path, fixtures, CI, dependencies, docs.
Audit basis: independent read-only review at commit `43111ab`, with the remediation commits applied afterwards in this branch.

## Control basis and authoritative references

Authoritative control excerpts were retrieved from the NIST SP 800-53 Rev.5
OSCAL catalog (`usnistgov/oscal-content`, `NIST_SP-800-53_rev5_catalog.json`)
and the OWASP ASVS 5.0.0 English chapters on 2026-11-27, retained in Engram
(tags `project:engram`, `audit`, `fedramp`, `nist-800-53-rev5`, `asvs-5.0`,
`authoritative-reference`; memory `83e34534-8dfa-4165-8ab0-1c150f8fd8db`,
recall document `dacb3560-d5b6-40e9-9d9a-09c73f68edf4`) and recalled for this
audit. FedRAMP Rev.5 baselines adopt the NIST controls cited below. No control
ID is cited here without its text having been recalled from that record.

## Verdict

**Conditional, evidence complete for the native PDF slice.** The three blockers
found at `43111ab` (unbounded Form XObject recursion, no input/page
amplification caps, and empty-password PDF rejection) are fixed and
regression-tested. The open evidence items from §4/§5 (audit-event persistence,
SBOM/audit CI, DB format constraint, include-pattern guard, deployment smoke,
per-module coverage) were closed by issue #263; §7 records the evidence.
Layout parity beyond the committed corpus remains a documented limitation.

## 1. Control matrix

| Area | NIST SP 800-53 Rev.5 | OWASP ASVS 5.0 | Evidence | Status |
|---|---|---|---|---|
| File type / size / unpacked-size limits | SI-10, SC-5 | 5.1.1, 5.2.1, 5.2.2, 5.2.3, 15.2.2 | Format comes from trusted config, not content (`config.rs`, `scan.rs`); 256 MiB input cap before read; 64 MiB/stream, 256 MiB/document, page/form caps (`pdf.rs`); `oversized_pdf_is_rejected_before_reading`, `decompression_bomb_is_rejected_before_extraction`, `stream_and_document_expansion_caps_are_enforced`, `page_content_budget_is_enforced` | Satisfied |
| Parser consistency / memory safety | SI-10, SI-7 | 1.4.1, 1.4.2, 1.4.3, 1.5.3 | Strict lopdf decode for page/Form content; xref object and `/Length` checks; panic boundary; `corrupt_page_content…`, `form_xobject_content_is_strictly_validated`, `object_table_rejects_unloaded_xref_entries` | Satisfied |
| Recursion / page / form exhaustion | SC-5, SI-10 | 15.2.2 | Depth 64, 10k forms, 10k pages, 1,024 streams/page; `deeply_nested_form_xobjects_are_rejected_without_stack_overflow` | Satisfied |
| Path traversal / symlink handling | SI-10 | 5.3.1, 5.3.2 | `openat` + `O_NOFOLLOW`, fd-relative walk; `skips_symlinked_files_and_directories`, `configured_root_symlink_is_opened_by_its_canonical_target` | Satisfied |
| Error handling / fail-secure | SI-11 | 16.5.1, 16.5.3 | Rejected PDF skips snapshot without partial apply; `corrupt_pdf_skips_the_source_and_leaves_the_manifest_untouched` | Partially satisfied (see C4/C6) |
| Audit record content / retention / integrity | AU-2, AU-3, AU-9, AU-11, AU-12 | 16.1.1, 16.2.1, 16.2.2, 16.4.2, 14.1.2, 14.2.7 | Ledger records source/tag/root/format/hash/size/state/timestamps; `document_format='pdf'` and delete flow tested; append-only rejection events with retention and metrics (#263, §7; single-role or split-role `prune-audit` retention) | Satisfied |
| Integrity: hashes, stable IDs, replay | SI-7 | 11.4.1, 11.4.3, 2.3.3 | SHA-256 over rendered text; stable IDs; replay/delete test; transactional revision/fingerprint | Satisfied |
| Configuration baseline / change control / least functionality | CM-2, CM-3, CM-5, CM-6, CM-7 | 2.3.2, 15.2.3 | Lockfile + PR review; format validated, persisted, and DB-constrained; PDF include patterns restricted; no subprocess/service/OCR (#263, §7) | Satisfied |
| Supply chain / provenance / SBOM / remediation | SR-3, SR-4, SR-11, RA-5, SI-2 | 15.1.1, 15.1.2, 15.2.1, 15.2.4 | Locked checksums, fixture/source hashes; `cargo audit` 0 vulnerabilities; `cargo deny` policy, CycloneDX SBOM artifact, cargo Dependabot (#263, §7) | Satisfied |
| Cryptographic protection / hash choice | SC-13 | 11.2.1, 11.4.1, 11.4.3 | SHA-256 integrity; PDF decryption delegated to lopdf/RustCrypto (empty user password only) | Partially satisfied (not FIPS-validated; spec-bound) |
| Concurrency / atomicity | SI-7 | 2.3.3, 15.4.1, 15.4.2 | Single transaction, `FOR UPDATE`, revision + fingerprint replay; `ledger_postgres` stale-plan tests | Satisfied |
| Test pyramid / developer testing | SA-11 | — | 256 unit, 11 PDF parity, 3 corpus, 21 Postgres (2 PDF), workspace suites; aggregate coverage >93%; per-module gate with reviewed adapter exceptions (#263, §7) | Satisfied |
| Malicious-code scanning of untrusted files | SI-3 | 5.4.3 | No AV scan; local operator-owned docs roots; parser hardening is the compensating control | Not applicable |
| Authentication / session / network boundary | AC/IA families; ASVS V6/V7 | — | Local process, no ingest endpoint or sessions | Not applicable |

## 2. Pyramid invariant and coverage

Invariant applied (from `docs/TESTING.md`): deterministic business logic is
unit-tested without network/Postgres; database and HTTP wiring is integration
tested; deployment smoke is separate and must not be faked by mocks. For #258,
the owning modules are unit-tested and the full ingest path is integration
tested against real Postgres and a mock Hindsight sink.

| Tier | Count | Notes |
|---|---:|---|
| Unit (lib) | 270 | Includes 24+ PDF-path unit tests |
| Integration | 93+ | PDF parity 11, corpus 3 (9 cases), Postgres 21 (2 PDF), other crate suites |
| Deployment smoke | 1 | Packaged-binary PDF smoke (`packaged_binary_smoke`, release profile, real Postgres, mock Hindsight); closed E5 in #263 |

Coverage (real Postgres DSN, 2026-11-27):

| Gate | Result |
|---|---|
| Unit business gate (`--lib`, CI exclusion regex) | **93.10% lines** |
| All-targets gate | **93.03% lines** |
| `pdf.rs` | **90.49%** |
| `document.rs` | **95.38%** |
| `config.rs` | **95.90%** |
| `scan.rs` | **90.96%** |

Every module owning #258 business logic is above 90% lines. Shared business
support was raised in this branch: `ledger.rs` 100%, `synthesis.rs` 95.25%,
`hashing.rs` 95.65%, `jobs.rs` 93.30% (all-targets). Remaining all-targets
modules below 90% are adapters or developer tooling; the reviewed list lives in
`rust/coverage-exceptions.toml` (currently `http`, `main`, `runtime`, `shadow`,
`sink`). Their behavior is covered by the HTTP/Postgres/runtime integration
tiers, not claimed as unit coverage. The per-module CI gate enforces 90% for
every business module and uses this adapter list as reviewed exceptions (E2,
closed by #263).

## 3. Differential evidence

- Primary fixture: rendered content and planner calls byte-for-byte against the
  pdfplumber/`_retain_document` oracle.
- Corpus: 8 differential cases (two-column, table, two fonts, long page,
  paragraph gaps, WinAnsi unicode, delimiters, multi-page with blank middle) all
  match pdfplumber byte-for-byte.
- Encrypted: empty user password matches pdfplumber; non-empty password is
  rejected.
- Mtime: four fixed nanosecond mtimes match Python `datetime.fromtimestamp` in
  UTC.
- Oracle pins: pdfplumber `0.11.10`, fixture SHA-256, Python source SHA-256
  (`configured.py`, `chunking.py`, `synthesis.py`).

## 4. Findings and disposition

| ID | Severity | Finding | Disposition |
|---|---|---|---|
| C1 | High | Unbounded Form XObject recursion overflowed the stack (SIGABRT) | **Fixed**: depth 64 + 10k form cap; regression test |
| C2 | High | No input size cap; page-content/filename amplification; clone before limit | **Fixed**: 256 MiB input cap, page/stream/form caps, limit check before clone; tests |
| C3 | Medium-High | Empty-password encrypted PDFs rejected (xref check after decrypt) | **Fixed**: xref check before decrypt, stream checks after; encrypted fixtures/tests |
| C4 | Medium | One bad PDF skips the whole source; only stderr, no metric | **Accepted policy** (matches unreadable-file fail-closed behavior); the operator metric/audit event is delivered by C5 (#263) |
| C5 | Medium | Parse rejections are not persisted audit events | **Closed by #263**: append-only `ingest_events`, JSON log, metric, retention (see §7) |
| C6 | Low-Medium | Log injection via raw path/Debug PDF object text | **Open accepted**: local-only error channel; encode/truncate in a follow-up |
| C7 | Low | O(n²) xref validation | **Fixed**: loaded-object HashSet |
| C8 | Low | PDF sources may include non-PDF globs and amplify C4 | **Closed by #263**: config rejects mixed include patterns (see §7) |
| C9 | Low | `sources.document_format` has no DB CHECK | **Closed by #263**: migration 0008 CHECK (see §7) |
| E1 | High evidence | No cargo audit/deny/SBOM gate or cargo Dependabot | **Closed by #263**: deny.toml, CI supply-chain job, SBOM artifact, cargo ecosystem (see §7) |
| E2 | Medium evidence | CI gates are aggregate-only; legacy modules below 90% | **Closed by #263**: per-module gate + reviewed adapter exceptions (see §7) |
| E3 | Medium evidence | Oracle provenance not regenerated in CI; pdfplumber pin asserted only in Rust | **Partially fixed**: goldens regenerated at branch HEAD and pin asserted; CI freshness job deferred |
| E4 | Medium evidence | Encryption path untested and doc claim false | **Fixed**: fixtures + positive/negative tests; audit corrected |
| E5 | Low evidence | No deployment smoke for packaged binary | **Closed by #263**: release-profile packaged PDF smoke (see §7) |
| E6 | Low evidence | Control-basis statement stale | **Fixed**: authoritative references retained in Engram and cited |

## 5. Open items required before production authorization

All items below were closed by issue #263; see §7 for evidence.

1. C5: persist parse-rejection events (AU-2/AU-3/AU-12, ASVS 16.3.3/16.3.4).
2. E1: RustSec audit + SBOM + cargo Dependabot (RA-5, SR-3/SR-4, ASVS 15.1–15.2).
3. C9: DB CHECK for `document_format` (CM-6, SI-7).
4. C8: guard PDF include patterns (SI-10, ASVS 2.1.1).
5. E5: one packaged-binary PDF smoke (SA-11).
6. E2: add per-module coverage enforcement or document an approved exception list.

## 6. Verification commands

```bash
cd rust
cargo fmt --all --check
cargo clippy --all-targets --locked -- -D warnings
rustup run 1.88.0 cargo check --all-targets --locked
ENGRAM_INGEST_TEST_DATABASE_URL=... cargo test --all --locked
cargo llvm-cov -p engram-ingest --lib --ignore-filename-regex ... --fail-under-lines 90
cargo llvm-cov -p engram-ingest --all-targets --fail-under-lines 90
```

Results: all pass; 93.03% all-targets, 93.10% unit business gate; `cargo audit`
0 vulnerabilities, 2 unmaintained warnings (E1).

## 7. Remediation evidence (issue #263, 2026-11-28)

All six open items are closed on `feat/263-pdf-operations`. The control
statements above were recalled from the retained Engram record
`dacb3560-d5b6-40e9-9d9a-09c73f68edf4` and were not restated from memory.

| Item | Evidence | Controls |
|---|---|---|
| C5 | Migration `0009` adds `engram_ingest.ingest_events` with source id, event type, relative path, SHA-256, size, error class, bounded detail, UTC timestamp; triggers refuse updates, ordinary deletes, and truncation; `prune_ingest_events` is the supported retention path (default 90 days, startup and best-effort per scan, bounded batches with per-batch statement timeouts, one batch per runtime pass). Rejections also emit one JSON log line and `engram_ingest_audit_events_total`. Tests: `scan` unit tests (hash/class/path), `ledger_postgres::document_format_check_and_append_only_audit_events` (update/delete/TRUNCATE refusal, retention), `runtime_postgres::corrupt_pdf_skips_the_source_and_leaves_the_manifest_untouched`, `runtime_postgres::periodic_scan_prunes_expired_audit_events_and_still_scans`. The retention GUC is a cooperative guard. A shared ledger uses one retention window for every runtime; split-role tamper resistance denies the runtime role UPDATE/DELETE/TRUNCATE and runs `engram-ingest prune-audit` under a separate retention role. | AU-2, AU-3, AU-9, AU-11, AU-12; ASVS 16.2.1, 16.3.3, 16.3.4, 16.4.1, 16.4.2, 14.2.7 |
| C9 | Migration `0008` constrains `sources.document_format` to the four values written by `SourceRecord` (`markdown`, `pdf`, `issue`, `transcript`); reruns drop/re-add so simulated version guards stay idempotent. The real-Postgres test proves an invalid value is rejected by the named constraint and `pdf` is accepted. | CM-6, SI-7 |
| C8 | Config rejects a `document_format = "pdf"` source unless every include pattern's dot-segment is PDF-only (`*.pdf`, `*.{pdf,PDF}`); the error names the pattern and the accepted shapes. Unit test covers broad patterns, case variants, braces, and the Markdown control. | SI-10; ASVS 2.1.1, 2.2.1 |
| E1 | `rust/deny.toml` (advisories, licenses, bans, sources) with written exceptions for the two unmaintained advisories; CI `rust-supply-chain` runs `cargo audit`, `cargo deny check`, generates CycloneDX SBOMs and uploads them; Dependabot gained the `cargo` ecosystem for `/rust`. Local evidence: 0 vulnerabilities; `cargo deny check` all ok. | RA-5, SR-3, SR-4; ASVS 15.1.1, 15.1.2, 15.2.1, 15.2.4 |
| E5 | `tests/packaged_binary_smoke.rs` runs the compiled binary (`CARGO_BIN_EXE_engram-ingest`) in release in CI with a temp config, the committed PDF fixture, real Postgres, and the mock Hindsight boundary; it asserts source format, active document hash, active chunks, and a retain POST. Locally invoked with `--ignored`; it is the separate deployment-smoke tier, not a unit test. | SA-11 |
| E2 | `rust/scripts/check_module_coverage.py` reads `cargo llvm-cov --json` and fails any `engram-ingest/src/*.rs` module below 90% unless listed with a reason in `rust/coverage-exceptions.toml`; stale exceptions also fail. Current run: all-targets 93.21%, business gate 94.54%, `audit` 100%, `pdf` 91.62%, `scan` 91.35%, `config` 96.24%; only adapter modules use exceptions. | SA-11 |

Residual, explicitly accepted: `chrono` and `ttf-parser` are unmaintained with
no safe in-tree upgrade, recorded in `deny.toml` and re-checked on every
Dependabot update; layout parity beyond the committed corpus remains a
documented limitation from #258.
