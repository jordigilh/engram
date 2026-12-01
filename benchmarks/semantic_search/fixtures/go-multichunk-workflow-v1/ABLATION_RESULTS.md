# go-multichunk-workflow-v1 — chunk vs unit ablation

Date: 2026-12-01
Issue: #205
Status: **no discrimination observed**

## Setup

- Fixture snapshot: `a4b3aa67d2d248ad5a72f0a5e6a2d9f3018075c049f601ef8f294997943bdf6f`
- zvec-grep binary sha256: `d8baf84e3e12066234b164c66e55f28ed8347aad0eebe53fd989e6aa2fb0b35c`
- Embedding: `local/potion-code-16m-v2` (256 dimensions, CPU)
- Frozen index, `--limit 10`, `--hybrid`, two arms over the same raw results
- Source: 8 Go files, 8 indexed files, **70 entities**
- Chunk count > file count: yes (70 > 8)

The unit arm credits every manifest unit a returned span intersects (the
existing quality-lane normalization). The chunk arm credits only units fully
contained in the returned span (the fixture containment rule). Both arms use
the same binary, index, model, limit, and snapshot.

## Result

| Arm | nDCG@10 | recall@10 | MRR@10 |
|---|---:|---:|---:|
| unit (intersection) | 0.5695 | 0.7188 | 0.6354 |
| chunk (full containment) | 0.5695 | 0.7188 | 0.6354 |

Per-query:

| Query | unit nDCG | unit recall | unit MRR | chunk nDCG | chunk recall | chunk MRR |
|---|---:|---:|---:|---:|---:|---:|
| `decode-to-validated-workflow` | 0.6634 | 1.0000 | 0.5000 | 0.6634 | 1.0000 | 0.5000 |
| `signal-to-ranked-candidates` | 0.4853 | 0.7500 | 0.3333 | 0.4853 | 0.7500 | 0.3333 |
| `reject-undiscovered-guard` | 0.6279 | 0.5000 | 1.0000 | 0.6279 | 0.5000 | 1.0000 |
| `retry-preserves-partial-results` | 0.5508 | 0.7500 | 0.5000 | 0.5508 | 0.7500 | 0.5000 |
| `loader-defaults-precedence` | 0.7528 | 1.0000 | 1.0000 | 0.7528 | 1.0000 | 1.0000 |
| `audit-sequence-and-counters` | 0.7023 | 0.5000 | 1.0000 | 0.7023 | 0.5000 | 1.0000 |
| `shared-state-under-lock` | 0.3217 | 0.2500 | 0.5000 | 0.3217 | 0.2500 | 0.5000 |
| `normalize-identifier-vs-label-key` | 0.4521 | 1.0000 | 0.2500 | 0.4521 | 1.0000 | 0.2500 |

Token volume: 106,070 compact output characters
across 8 queries (~13,258 chars/query, about
~3,314 tokens/query at 4 chars/token; no
tokenizer claim). Output is identical for both arms because attribution runs
after retrieval.

## Interpretation

The two arms are identical. zvec-grep returns symbol-aligned entities, not
character windows: the fixture produced 70 entities for 71
manifest units, and every returned span maps to the same units under both
intersection and full containment. The fixture therefore **does not
discriminate** chunk-level from unit-level retrieval for zvec-grep.

This is a valid negative result, not a missing measurement: with the current
zvec-grep output shape there is no character-chunk arm to compare. A future
character-chunker comparison needs a tool that returns character windows
(for example the retired `claude-context` arm) or a zvec-grep mode that emits
sub-unit character chunks; neither is a dependency of this result.

## Reproduce

```sh
python3 scripts/run_go_multichunk_ablation.py \
  --work-root /tmp/go-multichunk-ablation-work \
  --output /tmp/go-multichunk-ablation.json
```

The script refuses to score unless `qrels.json` is `adjudicated` and the index
has more entities than files.
