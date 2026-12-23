import { describe, expect, test } from "bun:test"
import { mkdtemp, rm, writeFile } from "node:fs/promises"
import { execFileSync } from "node:child_process"
import { tmpdir } from "node:os"
import * as path from "node:path"
import plugin, { detectRemotes, repositoryDirectoryBasename } from "./index"
import { EngramConfigValidationError, mergeEngramOptions } from "./user-config"
import "./test-config"

function fakeContext() {
  const toolHooks: Record<string, Array<(event: any) => void | Promise<void>>> = {}
  const context: any = {
    location: { directory: "/workspace/engram" },
    options: {},
    mcp: {
      transform: async (callback: (editor: any) => void) =>
        callback({ get: () => undefined, set: () => {} }),
    },
    session: { hook: async () => ({ dispose: async () => {} }) },
    tool: {
      hook: async (name: string, callback: (event: any) => void | Promise<void>) => {
        ;(toolHooks[name] ??= []).push(callback)
        return { dispose: async () => {} }
      },
    },
    event: { subscribe: async function* () {} },
  }
  return { context, toolHooks }
}

describe("V2 plugin entrypoint", () => {
  test("exports the V2 setup API without the V1 server entrypoint", () => {
    expect(typeof plugin.setup).toBe("function")
    expect("server" in plugin).toBe(false)
  })

  test("derives a repository basename without assuming POSIX separators", () => {
    expect(repositoryDirectoryBasename("C:\\worktrees\\service-api")).toBe("service-api")
    expect(repositoryDirectoryBasename("/worktrees/service-api")).toBe("service-api")
  })

  test("keeps hooks non-blocking for unrelated and failed tool calls", async () => {
    const { context, toolHooks } = fakeContext()
    await plugin.setup(context)

    expect(
      toolHooks["execute.before"][0]({ tool: "read", sessionID: "session-1", input: {} }),
    ).toBeUndefined()
    await expect(
      toolHooks["execute.after"][0]({
        tool: "grep",
        sessionID: "session-1",
        input: { pattern: "needle" },
        status: "error",
        error: { message: "tool failed" },
      }),
    ).resolves.toBeUndefined()
  })
})

// ---------------------------------------------------------------------------
// Cleanup wiring cells against a storage-backed context.
// ---------------------------------------------------------------------------

function storageContext(directory: string, options: Record<string, unknown> = {}) {
  const storageMap = new Map<string, unknown>()
  const removedKeys: string[] = []
  const sessions = new Map<string, unknown>()
  const eventQueue: unknown[] = []
  const context: any = {
    location: { directory, project: { id: "proj-1", canonical: directory } },
    options: { worktreeCleanup: { enabled: true }, ...options },
    mcp: {
      transform: async (callback: (editor: any) => void) =>
        callback({ get: () => undefined, set: () => {} }),
      list: async () => [],
    },
    session: {
      hook: async () => ({ dispose: async () => {} }),
      get: async ({ sessionID }: { sessionID: string }) => sessions.get(sessionID),
    },
    tool: { hook: async () => ({ dispose: async () => {} }) },
    worktree: { list: async () => [], refresh: async () => {} },
    storage: {
      get: async (key: string) => storageMap.get(key),
      set: async (key: string, value: unknown) => {
        storageMap.set(key, value)
      },
      remove: async (key: string) => {
        removedKeys.push(key)
        storageMap.delete(key)
      },
      scan: async (input: { prefix: string; after?: string; limit?: number }) => {
        const limit = input.limit ?? 100
        const keys = [...storageMap.keys()]
          .filter((key) => key.startsWith(input.prefix))
          .sort()
          .filter((key) => !input.after || key > (input.after as string))
          .slice(0, limit + 1)
        const page = keys.slice(0, limit)
        return {
          entries: page.map((key) => ({ key, value: storageMap.get(key) })),
          next: keys.length > limit ? page[page.length - 1] : undefined,
        }
      },
    },
    event: {
      subscribe: async function* (opts: { signal?: AbortSignal } = {}) {
        while (true) {
          if (opts.signal?.aborted) throw new Error("subscription aborted")
          if (eventQueue.length === 0) {
            await new Promise((resolve) => setTimeout(resolve, 5))
            continue
          }
          yield eventQueue.shift()
        }
      },
    },
  }
  return { context, storageMap, removedKeys, sessions, eventQueue }
}

async function withCleanupRoot(fn: (root: string) => Promise<void>): Promise<void> {
  const root = await mkdtemp(path.join(tmpdir(), "engram-plugin-wiring-"))
  try {
    execFileSync("git", ["init", "-q", "-b", "main", root], {})
    // CI runners have no global git identity; a commit without one fails.
    execFileSync("git", ["config", "user.email", "test@example.com"], { cwd: root })
    execFileSync("git", ["config", "user.name", "Plugin Test"], { cwd: root })
    await writeFile(path.join(root, "README.md"), "# test\n")
    execFileSync("git", ["add", "."], { cwd: root })
    execFileSync("git", ["commit", "-qm", "init"], { cwd: root })
    await fn(root)
  } finally {
    await rm(root, { recursive: true, force: true })
  }
}

async function waitForStorageWrite(storageMap: Map<string, unknown>): Promise<void> {
  for (let attempt = 0; attempt < 50; attempt += 1) {
    await new Promise((resolve) => setTimeout(resolve, 10))
    if (storageMap.size > 0) return
  }
}

describe("worktree cleanup wiring", () => {
  test("a failed remotes lookup is not cached as an empty success", async () => {
    const bare = await mkdtemp(path.join(tmpdir(), "engram-not-a-repo-"))
    try {
      // First: git fails (the directory is not a repository) and the
      // failure is evicted from the memo.
      expect(await detectRemotes(bare)).toEqual([])
      // After the directory becomes a repository with a remote, the next
      // call retries and sees it — a cached empty success would not.
      execFileSync("git", ["init", "-q", "-b", "main", bare], {})
      execFileSync("git", ["remote", "add", "origin", "https://github.com/example/repo.git"], { cwd: bare })
      expect(await detectRemotes(bare)).toEqual(["https://github.com/example/repo.git"])
    } finally {
      await rm(bare, { recursive: true, force: true })
    }
  })

  test("an explicit project restricts enablement to that project only", async () => {
    await withCleanupRoot(async (root) => {
      const { context, storageMap, sessions, eventQueue } = storageContext(root, {
        project: "explicit-route",
        branchRoutes: { "release/v1.5": "other-route" },
        worktreeCleanup: { projects: ["other-route"], enabled: undefined },
      })
      sessions.set("session-x", {
        location: { directory: root },
        time: { updated: Date.now() },
      })
      const dispose = await plugin.setup(context)
      try {
        eventQueue.push({ type: "session.created", properties: { sessionID: "session-x" } })
        await new Promise((resolve) => setTimeout(resolve, 150))
        // The explicit project is not in the enabled list and no branch can
        // resolve to "other-route" under an explicit project: no cleaner,
        // no session store ever written.
        expect(storageMap.size).toBe(0)
      } finally {
        ;(dispose as () => void)()
        await new Promise((resolve) => setTimeout(resolve, 30))
      }
    })
  })

  test("the session observation persists into this instance's storage key", async () => {
    await withCleanupRoot(async (root) => {
      const { context, storageMap, sessions, eventQueue } = storageContext(root)
      sessions.set("session-live", {
        location: { directory: root },
        time: { updated: Date.now() },
      })
      const dispose = await plugin.setup(context)
      try {
        eventQueue.push({ type: "session.created", properties: { sessionID: "session-live" } })
        await waitForStorageWrite(storageMap)
        const entries = [...storageMap.values()] as Array<Record<string, unknown>>
        expect(entries.some((value) => "session-live" in value)).toBe(true)
      } finally {
        ;(dispose as () => void)()
        await new Promise((resolve) => setTimeout(resolve, 30))
      }
    })
  })
})

describe("worktreeCleanup policy validation", () => {
  test("an inert merged policy is rejected at load time", () => {
    // poolDirectories + apply with neither enabled nor projects would never
    // enable the evaluator — the misconfiguration is surfaced on the MERGED
    // policy instead of silently doing nothing.
    expect(() =>
      mergeEngramOptions({ worktreeCleanup: { poolDirectories: ["/pool"], apply: true, trashRetentionDays: 7 } }, {}),
    ).toThrow(EngramConfigValidationError)
  })

  test("explicit opt-out stays silent", () => {
    // enabled: false is a deliberate disable, not an ambiguous inert config.
    expect(
      mergeEngramOptions(
        { worktreeCleanup: { poolDirectories: ["/pool"], apply: true, enabled: false } },
        {},
      ).worktreeCleanup?.enabled,
    ).toBe(false)
  })

  test("an opted-in pool policy validates normally", () => {
    const { worktreeCleanup } = mergeEngramOptions(
      { worktreeCleanup: { enabled: true, poolDirectories: ["/pool"], apply: true } },
      {},
    )
    expect(worktreeCleanup?.enabled).toBe(true)
    expect(worktreeCleanup?.poolDirectories).toEqual(["/pool"])
  })

  test("an operative-key fragment merges with an explicit opt-in from another source", () => {
    // Split-source configuration: the file fragment carries the operative
    // keys, the explicit plugin options carry the opt-in surface. The
    // per-source validator stays silent; the MERGED policy is functional,
    // so load must not abort.
    const { worktreeCleanup } = mergeEngramOptions(
      { worktreeCleanup: { poolDirectories: ["/pool"], apply: true } },
      { worktreeCleanup: { enabled: true } },
    )
    expect(worktreeCleanup?.enabled).toBe(true)
    expect(worktreeCleanup?.poolDirectories).toEqual(["/pool"])
  })
})
