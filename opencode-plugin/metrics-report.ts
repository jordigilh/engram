// Reads the steering-metric jsonl log and prints nudge→MCP conversion.
// Usage: bun opencode-plugin/metrics-report.ts [--path ~/.engram/logs/opencode-nudges.jsonl]
import { readFileSync, existsSync, readdirSync, statSync } from "node:fs"
import { homedir } from "node:os"
import { dirname, basename, join } from "node:path"
import { summarizeConversion, type MetricEvent } from "./metrics"

const argIdx = process.argv.indexOf("--path")
const rawPath = argIdx >= 0 ? process.argv[argIdx + 1] : undefined
const path =
  process.env["ENGRAM_METRICS_PATH"] ||
  rawPath ||
  `${homedir()}/.engram/logs/opencode-nudges.jsonl`

const archive = /\.\d{8}T\d{6}Z(?:-\d+)?$/
const sources = (existsSync(dirname(path)) ? readdirSync(dirname(path)) : [])
  .filter((name) => name.startsWith(`${basename(path)}.`) && archive.test(name))
  .sort()
  .map((name) => join(dirname(path), name))
  .filter((candidate) => {
    try {
      return statSync(candidate).isFile()
    } catch {
      return false
    }
  })
if (existsSync(path)) sources.push(path)
if (sources.length === 0) {
  console.log(`No metrics yet at ${path} (0 nudges logged).`)
  process.exit(0)
}

const events: MetricEvent[] = []
for (const source of sources) {
  for (const line of readFileSync(source, "utf-8").split("\n")) {
    const t = line.trim()
    if (!t) continue
    try {
      const e = JSON.parse(t)
      if (e && (e.kind === "nudge" || e.kind === "engram_tool_use")) events.push(e)
    } catch {
      continue
    }
  }
}

const s = summarizeConversion(events)
console.log(`Metrics: ${path}`)
console.log(`Nudges: ${s.nudges} across ${s.totalSessionsWithNudges} session(s)`)
console.log(
  `Converted: ${s.convertedSessions} session(s) used Engram MCP after a nudge ` +
    `(${(s.conversionRate * 100).toFixed(1)}%)`,
)
