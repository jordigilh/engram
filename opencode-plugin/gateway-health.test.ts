import { describe, expect, test } from "bun:test"
import { GatewayHealthCache, probeGatewayHealth } from "./gateway-health"

const sse = (obj: unknown) => `event: message\ndata: ${JSON.stringify(obj)}\n\n`
const mockRes = (obj: unknown, ok = true) => ({
  ok,
  json: async () => obj,
  text: async () => sse(obj),
})

describe("probeGatewayHealth", () => {
  test("sends an initialize POST with JSON-RPC body and dual accept header", async () => {
    let captured: Record<string, unknown> | undefined
    const fetchFn = async (_url: string, init: Record<string, unknown>) => {
      captured = { url: _url, ...init }
      return mockRes({ jsonrpc: "2.0", id: 1, result: { protocolVersion: "2024-11-05" } })
    }
    expect(await probeGatewayHealth("http://127.0.0.1:8898/mcp/engram", fetchFn as never, 1000)).toBe(true)
    const body = JSON.parse(String(captured!.body))
    expect(captured!.method).toBe("POST")
    expect(captured!.headers).toMatchObject({
      "content-type": "application/json",
      accept: "application/json, text/event-stream",
    })
    expect(body.method).toBe("initialize")
    expect(body.jsonrpc).toBe("2.0")
    expect(body.params?.protocolVersion).toBe("2024-11-05")
    expect(captured!.signal).toBeInstanceOf(AbortSignal)
  })

  test("healthy on plain-JSON 200 result", async () => {
    const fetchFn = async () => ({
      ok: true,
      json: async () => ({ jsonrpc: "2.0", id: 1, result: {} }),
      text: async () => JSON.stringify({ jsonrpc: "2.0", id: 1, result: {} }),
    })
    expect(await probeGatewayHealth("http://x/mcp/p", fetchFn as never, 500)).toBe(true)
  })

  test("unhealthy on non-200", async () => {
    const fetchFn = async () => mockRes({}, false)
    expect(await probeGatewayHealth("http://x", fetchFn as never, 500)).toBe(false)
  })

  test("unhealthy on connection refused (fetch throws)", async () => {
    const fetchFn = async () => {
      throw new Error("ECONNREFUSED")
    }
    expect(await probeGatewayHealth("http://x", fetchFn as never, 500)).toBe(false)
  })

  test("unhealthy on malformed body", async () => {
    const fetchFn = async () => ({ ok: true, json: async () => ({}), text: async () => "not json" })
    expect(await probeGatewayHealth("http://x", fetchFn as never, 500)).toBe(false)
  })

  test("unhealthy on 200 + JSON-RPC error body (saturated engine answering errors)", async () => {
    const fetchFn = async () => mockRes({ jsonrpc: "2.0", id: 1, error: { code: -32000, message: "busy" } })
    expect(await probeGatewayHealth("http://x", fetchFn as never, 500)).toBe(false)
  })

  test("unhealthy when the probe never resolves within the timeout, which aborts the in-flight fetch, with no unhandled rejection from the late resolution", async () => {
    const unhandled: unknown[] = []
    const onUnhandled = (reason: unknown) => unhandled.push(reason)
    process.once("unhandledRejection", onUnhandled)
    let lateResolve: ((v: unknown) => void) | undefined
    let aborted = false
    const fetchFn = (_url: string, init: { signal: AbortSignal }) =>
      new Promise((resolve) => {
        init.signal.addEventListener("abort", () => {
          aborted = true
        })
        lateResolve = resolve
      }) as Promise<unknown>
    expect(await probeGatewayHealth("http://x", fetchFn as never, 20)).toBe(false)
    expect(aborted).toBe(true)
    // The losing fetch resolves afterwards; it must neither throw nor flip anything.
    lateResolve?.(mockRes({ result: {} }))
    await new Promise((r) => setTimeout(r, 10))
    process.removeListener("unhandledRejection", onUnhandled)
    expect(unhandled).toEqual([])
  })
})

describe("GatewayHealthCache", () => {
  const healthy = async () => mockRes({ jsonrpc: "2.0", id: 1, result: {} })
  const down = async () => ({ ok: false, json: async () => ({}), text: async () => "" })

  test("warm cache answers without a second fetch (healthy and unhealthy verdicts)", async () => {
    let healthyCalls = 0
    const healthy = async () => {
      healthyCalls++
      return mockRes({ jsonrpc: "2.0", id: 1, result: {} })
    }
    let downCalls = 0
    const down = async () => {
      downCalls++
      return { ok: false, json: async () => ({}), text: async () => "" }
    }
    let now = 1_000
    const cache = new GatewayHealthCache(60_000, () => now)
    expect(await cache.isReachable("http://x", healthy as never, 100)).toBe(true)
    now += 30_000
    expect(await cache.isReachable("http://x", healthy as never, 100)).toBe(true)
    expect(healthyCalls).toBe(1)

    const downCache = new GatewayHealthCache(60_000, () => now)
    expect(await downCache.isReachable("http://y", down as never, 100)).toBe(false)
    expect(await downCache.isReachable("http://y", down as never, 100)).toBe(false)
    expect(downCalls).toBe(1) // negative verdicts are cached too
  })

  test("TTL expiry re-probes: recovery re-enforces within 60s", async () => {
    let healthyNow = false
    const fetchFn = async () =>
      healthyNow ? mockRes({ jsonrpc: "2.0", id: 1, result: {} }) : { ok: false, json: async () => ({}), text: async () => "" }
    let now = 1_000
    const cache = new GatewayHealthCache(60_000, () => now)
    expect(await cache.isReachable("http://x", fetchFn as never, 100)).toBe(false)
    now += 61_000
    healthyNow = true
    expect(await cache.isReachable("http://x", fetchFn as never, 100)).toBe(true)
  })

  test("concurrent cold-cache calls share one probe", async () => {
    let calls = 0
    const gate = new Promise<void>((resolve) => setTimeout(resolve, 10))
    const fetchFn = async () => {
      calls++
      await gate
      return mockRes({ jsonrpc: "2.0", id: 1, result: {} })
    }
    const cache = new GatewayHealthCache(60_000, () => 1_000)
    const [a, b] = await Promise.all([
      cache.isReachable("http://x", fetchFn as never, 500),
      cache.isReachable("http://x", fetchFn as never, 500),
    ])
    expect(a).toBe(true)
    expect(b).toBe(true)
    expect(calls).toBe(1)
  })
})
