// Lightweight gateway health probe for the engram-first guard (#376).
//
// The guard lives outside this repo (deployment-local); this module is the
// tested reference pattern its health check reproduces verbatim —
// gateway-health.test.ts is the contract. Kept dependency-free except for an
// injectable fetch, mirroring probe.ts.
//
// Scope: a bare `initialize` POST detects gateway-process-down, NOT engine
// saturation (the gateway answers initialize while zvec admission is wedged).
// The guard's full degradation story — a recent failed zvec call as bypass
// evidence — lives in docs/OPENCODE.md's guard section.

import { readMcpJson } from "./probe"

export type HealthFetchFn = (
  url: string,
  init: Record<string, unknown>,
) => Promise<{ ok: boolean; json(): Promise<unknown>; text(): Promise<string> }>

export const HEALTH_TIMEOUT_MS = 2000
export const HEALTH_TTL_MS = 60_000

/** Healthy iff HTTP ok AND the JSON-RPC body carries a result, not an error. */
export async function probeGatewayHealth(
  gatewayUrl: string,
  fetchFn: HealthFetchFn,
  timeoutMs = HEALTH_TIMEOUT_MS,
): Promise<boolean> {
  const controller = new AbortController()
  let timer: ReturnType<typeof setTimeout> | undefined
  const timeout = new Promise<boolean>((resolve) => {
    timer = setTimeout(() => {
      controller.abort()
      resolve(false)
    }, timeoutMs)
  })

  const attempt = (async (): Promise<boolean> => {
    try {
      const res = await fetchFn(gatewayUrl, {
        method: "POST",
        headers: { "content-type": "application/json", accept: "application/json, text/event-stream" },
        body: JSON.stringify({
          jsonrpc: "2.0",
          id: 1,
          method: "initialize",
          params: {
            protocolVersion: "2024-11-05",
            capabilities: {},
            clientInfo: { name: "engram-first-guard-health", version: "0.0.0" },
          },
        }),
        signal: controller.signal,
      })
      if (!res.ok) return false
      const parsed = (await readMcpJson(res)) as { result?: unknown; error?: unknown } | null
      if (!parsed || typeof parsed !== "object") return false
      return parsed.error === undefined && parsed.result !== undefined
    } catch {
      return false
    }
  })()

  const outcome = await Promise.race([attempt, timeout])
  clearTimeout(timer)
  return outcome
}

/**
 * Caches BOTH verdicts for the TTL (60s, per issue #376) so a wedged gateway
 * is not re-probed on every tool call, and a recovered gateway re-enforces
 * the guard within one TTL. In-flight probes are shared per URL.
 */
export class GatewayHealthCache {
  private cache = new Map<string, { at: number; healthy: boolean }>()
  private inflight = new Map<string, Promise<boolean>>()

  constructor(
    private ttlMs = HEALTH_TTL_MS,
    private now: () => number = () => Date.now(),
  ) {}

  async isReachable(url: string, fetchFn: HealthFetchFn, timeoutMs = HEALTH_TIMEOUT_MS): Promise<boolean> {
    const entry = this.cache.get(url)
    if (entry && this.now() - entry.at <= this.ttlMs) return entry.healthy

    const pending = this.inflight.get(url)
    if (pending) return pending

    const probe = probeGatewayHealth(url, fetchFn, timeoutMs)
      .catch(() => false)
      .then((healthy) => {
        this.cache.set(url, { at: this.now(), healthy })
        this.inflight.delete(url)
        return healthy
      })
    this.inflight.set(url, probe)
    return probe
  }
}
