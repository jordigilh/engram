# Python parity fixtures

The recall goldens were generated from the Python reference gateway
(`src/engram/pipeline/engram_gateway.py`) until the Python runtime was removed
in #232. Since issue #317 they are Rust-owned: expected recall behavior is
defined by `engram-mcp/src/shaping.rs` and its tests. `generate.py` is kept as
historical evidence and cannot be run from this repository because `src/` no
longer exists.

- `*_input.json` is the upstream MCP `tools/call` result.
- `*_expected.json` is the canonical shaped response.

The pattern-truncation goldens are unchanged and still match the recorded
Python output.

Coverage:

- recall: bounded 8-of-10, structuredContent-only, explicit nulls, source
  truncation (`true`/`1`), non-object record, falsy labels, blank/empty text,
  whitespace separators, string/empty-string tags, integer/float/bool scores,
  rounding ties, structured-vs-text precedence, isError passthrough, and chunk
  text over file-level `key_sentences`.
- pattern truncation: overlong, exact length, max+1, multiple/non-text items,
  multibyte text, non-list content, zero limit.

The Rust suites `tests/parity_shaping.rs` and `tests/gateway_routing.rs`
compare against these files. `tests/recall_chunk_body.rs` pins the #317
regression with its own synthetic fixture. The generator is not run in CI.
