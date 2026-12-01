# Multi-Chunk Go Workflow Fixture (v1)

Controlled, source-authored retrieval fixture for a synthetic workflow
catalog/selection/audit service. It exists to exercise **chunk-level** retrieval:
every earlier Go fixture file fits in a single 2.5 kB chunk, so chunking,
span-to-unit attribution, and chunk-level recall were never actually measured.

- 8 production `.go` files, 82,451 bytes total (8.0-13.7 kB each)
- 69 manifest units (22 types, 21 functions, 23 methods, 3 values)
- 8 queries, 3-4 graded answer units each, plus co-located near-miss decoys
- 8 queries × 69 units of judgments in `qrels.json` (draft)

Files are deliberately 3-6 chunks long at the claude-context splitter's
2,500-character budget, so a retriever that returns "the right file" still has
to return the chunk that contains the symbol.

## Layout

| Path | Units | Role |
| --- | --- | --- |
| `internal/catalog/catalog.go` | 12 | Workflow/action model, index, identifier normalization, validation |
| `internal/catalog/loader.go` | 9 | JSON decoding, loader defaults, per-entry precedence, label merge |
| `internal/discovery/state.go` | 10 | Attempt ledger, discovered-ID set, locking |
| `internal/discovery/filters.go` | 8 | Signal → filters, label-key normalization, candidate filtering |
| `internal/discovery/client.go` | 8 | Retrying upstream client, partial-result recording |
| `internal/selection/validator.go` | 8 | Catalog + discovery membership guard, rejection reasons |
| `internal/selection/rank.go` | 5 | Deterministic scoring and ordering |
| `internal/audit/recorder.go` | 9 | Sequenced audit records, decision/reason/latency counters |

Only Go standard library is used. There are no test files in the module.

## Near-miss decoys

Two same-name pairs exist on purpose, so a query must be answered by the right
package:

- `catalog.Normalize` (identifier rule: folds dots, slashes, underscores into
  dashes) vs `discovery/filters.Normalize` (label-key rule: strips
  `labels.`/`label.`/`metadata.` prefixes, preserves dots and slashes).
- `selection.Validator.Validate` (workflow membership guard) vs
  `audit.Recorder.Validate` (recorder configuration check).

`truth.json` query `normalize-identifier-vs-label-key` is the ambiguity probe:
`catalog.Normalize` is the answer and `discovery/filters.Normalize` is graded 0.

## Manifest

`manifest.json` is generated, never hand-written:

```sh
cd benchmarks/semantic_search/fixtures/go-multichunk-workflow-v1
go run ../_tools/go-multichunk/gen_manifest.go
```

The generator is `benchmarks/semantic_search/fixtures/_tools/go-multichunk/gen_manifest.go`
(`//go:build ignore`, stdlib only). It parses each file with `go/parser`, emits
one unit per top-level declaration and per method, and refuses to write the
manifest if any unit span does not begin with its `declaration_anchor`.

Unit IDs are `<relative path>::<Symbol>`, with methods written as
`Type.Method` — for example:

```
internal/discovery/state.go::State.RecordReturned
internal/selection/validator.go::Validator.Validate
internal/audit/recorder.go::Recorder.Validate
```

Unit fields: `unit_id`, `path`, `symbol`, `kind` (`type|function|method|value`),
`start_line`, `end_line`, `declaration_anchor` (the exact first line of the
declaration, trimmed). Spans are 1-based and inclusive.

Exclusions: `**/*_test.go` and `_tools/**`. The generator's glob matcher
implements the fixture convention (`**` and `*` cross separators, trailing
`/**` matches descendants), matching `scripts/build_synthetic_qrels.py`.

## Snapshot recipe (`source.snapshot_sha256`)

Identical to the existing fixture convention in
`scripts/build_synthetic_qrels.py`:

1. Select files by `source.include` minus `source.exclude`, then sort paths
   ascending.
2. `sha256` over, for each file in that order: the POSIX relative path bytes,
   one `0x00` byte, the file content bytes, one `0x00` byte.
3. `source.files` is the file count and `source.bytes` the summed byte size.

The same recipe is implemented twice, independently: in the Go generator and in
the Python verifier, which recomputes and compares the digest.

## Chunk → unit attribution rule

The fixture targets claude-context-style chunking at ~2,500 characters. When a
retriever returns a chunk with a source span `[startLine, endLine]`:

> **A chunk credits a unit only if the chunk fully contains the unit span**
> (`chunk.startLine <= unit.start_line` and `unit.end_line <= chunk.endLine`).

Partial overlap credits nothing. A file-level hit with no span credits nothing.
This rule is the reason units are symbol-sized and why `declaration_anchor` is
recorded: a chunk boundary that bisects a function must not be counted as having
retrieved it, and the anchor makes the containment auditable from the manifest
alone.

## Truth and qrels

`truth.json` holds the source-authored judgments: only the units that matter for
a query, each with a grade (0-3) and a rationale grounded in this source. Grades
are about **answer sites**, not about file relevance:

- 3 — the unit that implements or decides the asked-about behavior
- 2 — a unit required by that behavior (predicate, error type, shared state)
- 1 — plausible by name or location, but not an answer site
- 0 — unrelated

`qrels.json` expands truth to the complete unit universe (every unit gets a
judgment for every query, grade 0 by default) so scoring is unambiguous.

**These qrels are DRAFT.** `judgment_status` is `"draft"` and must be
adjudicated by a human before use. The Engram scorer refuses draft qrels; do not
report metrics from them. `candidate_pool_complete` and `source_truth` are true
because the unit pool and the citations are complete, not because the grades are
final.

Distribution per query: 3-4 units at grade >= 2, and at least 2 units at grade
0/1 in the same file(s) as those answers, so a retriever cannot win by ranking
whole files.

## Verify

```sh
python3 scripts/verify_go_multichunk_fixture.py
```

Checks and prints PASS/FAIL per line: file presence and size (8-20 kB each),
8 files and >= 80 kB total, recomputed snapshot digest, unit-span/anchor
resolution, unique unit IDs, truth and qrels ID integrity, complete per-query
coverage, per-query answer/decoy shape, draft status, `go build ./...`, and a
`git status --porcelain` review that confirms only the new paths belong to this
work (pre-existing dirty entries are listed but not attributed). Exits non-zero
on any failure.
