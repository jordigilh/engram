import { describe, expect, test } from "bun:test"
import { buildSystemRecall } from "./system-recall"
import { deriveIdentity } from "./identity"

describe("buildSystemRecall", () => {
  test("recalls methodology and prefers MCP over CLI on every prompt", () => {
    const id = deriveIdentity({ directoryBasename: "engram", branch: "main", options: {} })
    const text = buildSystemRecall(id)
    expect(text).toMatch(/recall.*methodology/i)
    expect(text).toMatch(/MCP.*over CLI|over CLI.*MCP/i)
    // Introspection-first routing for impact work (issue #359): structural
    // tools named with a coverage check, not a hardcoded tool table.
    expect(text).toMatch(/introspect.*tool list/i)
    expect(text).toMatch(/zvec_grep_codegraph_affected.*zvec_grep_callgraph_blast_radius|zvec_grep_callgraph_blast_radius.*zvec_grep_codegraph_affected/is)
    expect(text).toMatch(/zvec_grep_codegraph_capabilities/)
    expect(text).toMatch(/find_symbol\/find_referencing_symbols .*Serena backend is present/is)
    // Retry discipline: retry the same tool before switching on retryable.
    expect(text).toMatch(/retryable: true.*retry the SAME tool before switching/is)
    // Build-parallelism bound for shared hosts (issue #365).
    expect(text).toMatch(/go build -p 4.*go test -p 4 -parallel 4/is)
    expect(text).toMatch(/cargo build --jobs 4.*cargo test --jobs 4 -- --test-threads=4/is)
    expect(text).toMatch(/mvn -T 4.*make -j 4/is)
    expect(text).toMatch(/golangci-lint run --concurrency 4/is)
    expect(text).toMatch(/combine.*not a host total/is)
    expect(text).toMatch(/check .?uptime.*load exceeds ~2x cores/is)
    expect(text).toMatch(/starves shared services.*SIGKILL/is)
    expect(text).toMatch(/search_for_pattern only for raw text\/regex/i)
    expect(text).toContain("engram")
  })

  test("carries project identity", () => {
    const text = buildSystemRecall({ project: "service-api-v1.5", family: "platform", branchSuffix: "v1.5" })
    expect(text).toContain("service-api-v1.5")
  })
})
