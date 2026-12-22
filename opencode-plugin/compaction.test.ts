import { describe, expect, test } from "bun:test"
import { buildCompactionContext } from "./compaction"
import { deriveIdentity } from "./identity"

describe("buildCompactionContext", () => {
  test("recalls methodology and prefers MCP over CLI", () => {
    const id = deriveIdentity({ directoryBasename: "engram", branch: "main", options: {} })
    const ctx = buildCompactionContext(id)
    expect(ctx).toMatch(/recall project methodology/i)
    expect(ctx).toMatch(/MCP.*over CLI|over CLI.*MCP/i)
    // Introspection-first routing for impact work (issue #359).
    expect(ctx).toMatch(/introspect.*tool list/i)
    expect(ctx).toMatch(/zvec_grep_codegraph_affected.*zvec_grep_callgraph_blast_radius|zvec_grep_callgraph_blast_radius.*zvec_grep_codegraph_affected/is)
    expect(ctx).toMatch(/zvec_grep_codegraph_capabilities/)
    expect(ctx).toMatch(/find_symbol\/find_referencing_symbols .*Serena backend is present/is)
    expect(ctx).toMatch(/retryable: true.*retry the SAME tool before switching/is)
    expect(ctx).toMatch(/search_for_pattern only for raw text\/regex/i)
    expect(ctx).toContain("engram")
  })

  test("carries project identity so the summary stays routed", () => {
    const ctx = buildCompactionContext({ project: "service-api-v1.5", family: "platform", branchSuffix: "v1.5" })
    expect(ctx).toContain("service-api-v1.5")
    expect(ctx).toContain("platform")
    expect(ctx).toContain("v1.5")
  })
})
