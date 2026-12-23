// Pure helper for the Engram compaction hook. Kept dependency-free (no
// OpenCode/Bun APIs) so it's directly unit-testable; index.ts wires it to
// the `experimental.session.compacting` hook.
//
// The string returned here is pushed into `output.context`, so it survives
// `/compact` and auto-overflow summarization.

export interface CompactionIdentity {
  project: string
  family: string
  branchSuffix: string
}

// Purpose-based code-tool guidance shared by the compaction context and
// the every-prompt system recall (issue #359). Introspection over a
// hardcoded tool table: structural codegraph/callgraph tools first for
// impact work, with a coverage check and an explicit fallback, plus the
// retry-same-tool discipline for `retryable: true` errors.
export const TOOL_GUIDANCE_LINES: readonly string[] = [
  "For code navigation and impact analysis, introspect the code-search/graph tools on your tool list and prefer structural tools for relationship questions: the codegraph/callgraph tools (e.g. zvec_grep_codegraph_affected, zvec_grep_callgraph_blast_radius) for blast radius and dependency impact, checking their descriptions and zvec_grep_codegraph_capabilities for current per-language coverage; find_symbol/find_referencing_symbols for exact definitions and references when a Serena backend is present. Use search_for_pattern only for raw text/regex searches; keep regexes narrow and context limits small.",
  "When a tool error carries retryable: true (e.g. error[ENGRAM.MANAGED_FRESHNESS.TIMEOUT], ZG.ENGINE.RESOURCE_BUSY), back off briefly and retry the SAME tool before switching tools — switching to grep under saturation trades a bounded wait for an unbounded one.",
  "On shared multi-session hosts, bound build/test parallelism instead of accepting the default core count: `go build -p 4`, `go test -p 4 -parallel 4` (GOFLAGS='-p=4' covers -p; -parallel is separate), `cargo build --jobs 4`, `cargo test --jobs 4 -- --test-threads=4`, `mvn -T 4`, `make -j 4`; cap linters and per-fork test JVMs too (`golangci-lint run --concurrency 4`, surefire `argLine -Xmx2g`). Package and per-test limits combine; they are not a host total. Before a heavy build, check `uptime`; if load exceeds ~2x cores, defer, `nice` it, or lower parallelism further. Unbounded parallelism starves shared services (the zvec daemon, Serena JVMs) and OS memory pressure SIGKILLs them.",
]

export function buildCompactionContext(identity: CompactionIdentity): string {
  return [
    "## Engram Methodology Recall",
    "",
    `Project: ${identity.project} (family: ${identity.family}, line: ${identity.branchSuffix}).`,
    "Recall project methodology from Engram before continuing.",
    "Use Engram MCP (engram gateway) over CLI whenever possible for recall/retain/code-search.",
    ...TOOL_GUIDANCE_LINES,
    "Preserve across compaction: active task + status, key decisions,",
    "files being modified, and next steps.",
  ].join("\n")
}
