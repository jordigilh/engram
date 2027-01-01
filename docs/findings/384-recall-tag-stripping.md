# #384: recall forwards caller scoping on unscoped hindsight routes

## Requirements

1. On a `hindsight` backend configured `allow_unscoped = true` with no
   `scope_tags`, a `recall` call's arguments reach the upstream verbatim —
   including caller-supplied `tags`, `tags_match`, and `tag_groups`.
2. On the same route, a `recall` call that supplies no scoping arguments
   injects none; explicit `null`/empty values the caller did supply are
   forwarded verbatim, not dropped.
3. On a scoped route (`scope_tags` non-empty, regardless of
   `allow_unscoped`), behavior is unchanged: `tags`/`tags_match` are
   force-replaced with the route scope and `tag_groups` is stripped (route
   policy wins; forwarding `tag_groups` would offer a second scoping
   mechanism that bypasses the forced scope).
4. The no-scope-no-allow branch keeps its error; `get_mental_model`
   authorization and `list_tools` filtering are untouched.

## Design

Single amendment in `ScopedHindsightAdapter::call_tool`
(`rust/crates/engram-mcp/src/backend.rs:776-793`): in the `allow_unscoped`
case, stop removing `tags`/`tags_match`, and move the `tag_groups` removal
into the scoped branch only. No other statement changes. Caller scoping is a
narrowing of an already-unscoped route relative to the pre-fix baseline, and
the upstream bank is fixed by the backend URL, so forwarded scoping cannot
cross a bank boundary; the scoped branch (the enforcement boundary) is
untouched, preserving enforcement parity.

Declined (per option selection): gateway-side validation of `tags_match`
values. The upstream silently falls back to `"any"` semantics for
unrecognized `tags_match` strings (docs/findings/2026-08.md), but the
`docs`/`issues` banks already forward arguments verbatim with no gateway
validation — adding it only on the `hindsight` route would break bank
parity, and the silent fallback is an upstream (hindsight) defect, not a
gateway one. Receipted as a residual.

Hazard re-enumeration for the recall argument surface: the adapter touches
only `tags`, `tags_match`, `tag_groups`; every other recall field
(`query`, `max_tokens`, `budget`, ...) was and remains forwarded untouched —
pinned by whole-object equality in the RED cell. Sibling mechanisms swept:
`server.rs:2007` normalizes recall *responses* only; `catalog.rs` filters
tool visibility, not arguments; `ManualMentalModelAdapter` builds retain
payloads, not recall; `prepare_arguments`/`managed_zvec_arguments` are gated
on zvec freshness tools; `docs`/`issues` backends are plain
`HttpRelayAdapter`s (backend.rs:1137 wraps only the `hindsight` key), which
is why `docs_recall` already honored tags.

## Acceptance cells

| Cell | Tier | Verdict target |
|---|---|---|
| `recall_forwards_all_arguments_verbatim_on_unscoped_routes` | unit, RED first | whole-object equality: upstream arguments == caller arguments. The RED fixture's caller arguments must include `tags`, `tags_match`, `tag_groups`, and at least one non-scoping key (`query`, `max_tokens`) — with all three scoping keys absent the cell is vacuously green pre-fix. |
| `recall_unscoped_route_injects_no_scoping` | unit | no scoping keys present when caller supplied none; explicit `tags: null` and empty `tags: []`/`tag_groups: []` forwarded verbatim (null is a preserved map entry, distinct from absence) |
| `recall_scope_tags_win_over_allow_unscoped` | unit | with `scope_tags` AND `allow_unscoped=true`: tags force-replaced, `tags_match` = `any_strict`, `tag_groups` stripped; fixture includes a non-scoping key (`max_tokens`) asserted to survive, pinning the scoped branch's clone-and-mutate shape against rebuild-from-scratch mistakes |
| `recall_without_scope_or_unscoped_errors` | unit | `vec![], false` adapter returns the "requires a configured route scope" tool error with `isError: true`; upstream recorded ZERO calls (guards against error-after-forward restructurings) |
| existing `scoped_hindsight_overrides_recall_and_authorizes_models` pin (backend.rs:1231-1266) | unit, unchanged | scoped + `allow_unscoped=false` branch still force-replaces |

## Probes

- Live reproduction receipts (2027-01-01, in the issue): tagged `recall`
  returned zero tag matches; `docs_recall` with the same tags returned the
  stored memory at rank 1; gateway-calls log shows every `recall` hitting the
  `hindsight` backend.

## Gates

`cargo fmt --manifest-path rust/Cargo.toml --all --check`;
`cargo clippy --manifest-path rust/Cargo.toml --all-targets --locked -- -D warnings`;
`cargo test --manifest-path rust/Cargo.toml --all --locked`;
engram-mcp coverage gates per `rust/scripts/check_engram_mcp_coverage.py`.
Baseline on clean tree at 37bc048: EXIT=0, 39 suites, 0 failures.

## Residuals

- Upstream `tags_match` silent fallback: an unrecognized `tags_match` value
  yields `"any"` semantics (includes untagged memories) at hindsight, so a
  caller passing an invalid value still sees effectively unscoped results
  (docs/findings/2026-08.md). The scenario is reachable, not hypothetical —
  2026-08.md documents 26 deployed rule files that were sending the invalid
  `"strict"` (remediated same-day in that pass, local-only edits); this fix
  now forwards such values on unscoped routes. Gateway
  forwards verbatim for bank parity; fix belongs upstream. (Malformed
  `tags` shapes — wrong JSON type — hit a different upstream path,
  likely loud schema validation; no receipt claimed for that.)
- Stdio/supervisor backends named `hindsight` bypass the
  `ScopedHindsightAdapter` wrap (registry hardcodes empty scope flags for
  stdio; backend.rs:1033-1120 short-circuits before the wrap at 1135).
  Pre-existing, untouched by this fix.
- The fan-out gap (plain `recall` never queries project docs/issues banks;
  `recall_banks` in `~/.engram/projects.toml` is not honored by this
  gateway) is out of scope here; it stays a separate concern on the issue.
