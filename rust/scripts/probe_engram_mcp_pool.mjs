#!/usr/bin/env bun
// Reproduces the OpenChamber/OpenCode pool-qualification probe against a
// running engram-mcp gateway. Not part of CI: it imports the installed
// OpenChamber SDK bundle because that is the client whose pool logs the
// "server speaks an older protocol" warning.
//
// Usage:
//   OPENCHAMBER_MCP_SDK=/path/to/serve-3417maxe.mjs \
//   ENGRAM_MCP_URL=http://127.0.0.1:8898/mcp/<project> \
//   bun run rust/scripts/probe_engram_mcp_pool.mjs

const chunk =
  process.env.OPENCHAMBER_MCP_SDK ??
  "/Applications/OpenChamber.app/Contents/Resources/opencode-server/chunks/serve-3417maxe.mjs"
const url = process.env.ENGRAM_MCP_URL ?? "http://127.0.0.1:8898/mcp/engram"

const { r7: Client, Wee: Transport } = await import(chunk)
const client = new Client(
  { name: "engram-pool-probe", version: "1.0.0" },
  {
    capabilities: {},
    versionNegotiation: { mode: "auto", probe: { timeoutMs: 5000 } },
  },
)
await client.connect(new Transport(new URL(url)))
const era = client.getProtocolEra()
const version = client.getNegotiatedProtocolVersion()
const tools = await client.listTools()
console.log(
  JSON.stringify(
    { era, version, toolCount: tools.tools.length },
    null,
    2,
  ),
)
await client.close()
if (era !== "modern" || version !== "2026-07-28") {
  throw new Error(`pool probe failed: era=${era} version=${version}`)
}
console.log("pool probe OK: client negotiates 2026-07-28 and lists tools")
