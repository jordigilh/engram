import { describe, expect, test } from "bun:test"
import { execFileSync } from "node:child_process"
import { chmod, mkdtemp, mkdir, readFile, realpath, rm, symlink, utimes, writeFile } from "node:fs/promises"
import { tmpdir } from "node:os"
import * as path from "node:path"
import {
  createWorktreeIndexer,
  allowedRootsForFamily,
  getZvecGitRevision,
  hasZvecManifest,
  isZvecIndexReadTool,
  isZvecWorkspaceReadTool,
  ZVEC_INDEX_READ_TOOLS,
  readZvecProvenance,
  shouldGateSessions,
  shouldAutoIndexWorktrees,
  type ZvecGitRevision,
  type ZvecIndexProvenance,
  writeZvecProvenance,
} from "./worktree-index"
import { runZvecMcpIndex } from "./zvec-mcp"

function runGit(directory: string, args: string[]): string {
  return execFileSync("git", args, {
    cwd: directory,
    encoding: "utf8",
    stdio: ["ignore", "pipe", "pipe"],
  })
}

async function initializeGitRepository(directory: string): Promise<void> {
  await mkdir(directory, { recursive: true })
  runGit(directory, ["init"])
  runGit(directory, ["config", "user.email", "engram-tests@example.com"])
  runGit(directory, ["config", "user.name", "Engram Tests"])
  await writeFile(path.join(directory, "README.md"), "fixture\n")
  runGit(directory, ["add", "README.md"])
  runGit(directory, ["commit", "-m", "fixture"])
}

describe("worktree indexing policy", () => {
  test("requires explicit project configuration and supports global opt-in", () => {
    expect(shouldAutoIndexWorktrees("service-api", { projects: ["service-api"] })).toBe(true)
    expect(shouldAutoIndexWorktrees("service-api", { projects: ["service-api"], enabled: false })).toBe(false)
    expect(shouldAutoIndexWorktrees("service-ui")).toBe(false)
    expect(shouldAutoIndexWorktrees("service-ui", { enabled: true })).toBe(true)
    expect(shouldAutoIndexWorktrees("service-api-v1.5", { projects: ["service-api"] })).toBe(false)
    expect(shouldAutoIndexWorktrees("engram")).toBe(false)
    expect(shouldAutoIndexWorktrees("engram", { enabled: true })).toBe(true)
    expect(shouldGateSessions("service-api", { projects: ["service-api"] })).toBe(false)
    expect(shouldGateSessions("service-ui")).toBe(false)
    expect(shouldGateSessions("service-ui", { gateSessions: true })).toBe(true)
    expect(shouldGateSessions("service-api", { projects: ["service-api"], gateSessions: false })).toBe(false)
  })

  test("recognizes zvec workspace reads including lifecycle tools", () => {
    expect(isZvecWorkspaceReadTool("engram_zvec_grep_search")).toBe(true)
    expect(isZvecWorkspaceReadTool("mcp:engram:zvec_grep_callgraph_cluster")).toBe(true)
    // Lifecycle tools are workspace-read under BOTH spellings: on unfiltered
    // backend routes the plugin gate is the only root authorization, and the
    // plugin's own indexer bypasses the hook via its own client.
    expect(isZvecWorkspaceReadTool("zvec_grep_index")).toBe(true)
    expect(isZvecWorkspaceReadTool("zvec_grep_index_drop")).toBe(true)
    expect(isZvecWorkspaceReadTool("engram_search_index_status")).toBe(true)
    expect(isZvecWorkspaceReadTool("grep")).toBe(false)
  })

  test("only the engram server's tools are gated", () => {
    // A same-named tool from any other server must never hit the zvec
    // gates, whatever its qualification form.
    expect(isZvecIndexReadTool("mcp:github:search_code")).toBe(false)
    expect(isZvecWorkspaceReadTool("mcp:github:search_code")).toBe(false)
    expect(isZvecWorkspaceReadTool("github_search_code")).toBe(false)
    expect(isZvecWorkspaceReadTool("mcp_github_search_code")).toBe(false)
    expect(isZvecWorkspaceReadTool("mcp:Engram:search_code")).toBe(true)
    expect(isZvecIndexReadTool("mcp_engram_zvec_grep_search")).toBe(true)
    expect(isZvecWorkspaceReadTool("engram_")).toBe(false)
  })

  test("runtime-minted duplicate suffixes stay gated", () => {
    expect(isZvecIndexReadTool("mcp:engram:search_code_1")).toBe(true)
    expect(isZvecWorkspaceReadTool("search_code_2")).toBe(true)
    expect(isZvecIndexReadTool("engram_search_code_1")).toBe(true)
    expect(isZvecIndexReadTool("search_code_1_2")).toBe(false)
  })

  test("index-read tools are a subset of workspace-read tools", () => {
    // The hook routes every workspace-read tool through ensureAuthorized and
    // only index-read tools through ensureIndexed; an index-read entry
    // missing from the workspace list would skip the authorization gate.
    for (const name of ZVEC_INDEX_READ_TOOLS) {
      expect(isZvecWorkspaceReadTool(name)).toBe(true)
    }
  })

  test("only index-consuming tools owe the freshness gate (#358)", () => {
    // Index consumers: the blocking ensureIndexed wait applies.
    expect(isZvecIndexReadTool("zvec_grep_search")).toBe(true)
    expect(isZvecIndexReadTool("engram_zvec_grep_codegraph_neighbors")).toBe(true)
    expect(isZvecIndexReadTool("mcp:engram:zvec_grep_callgraph_blast_radius")).toBe(true)
    expect(isZvecIndexReadTool("zvec_search_code")).toBe(true)
    // Managed ripgrep scans the raw workspace: authorization-only gate.
    expect(isZvecIndexReadTool("zvec_grep_rg")).toBe(false)
    expect(isZvecIndexReadTool("engram_search_for_pattern")).toBe(false)
    expect(isZvecIndexReadTool("mcp:engram:zvec_grep_rg")).toBe(false)
    // Lifecycle tools stay out of the INDEX-read list only (they manage the
    // index itself); they are workspace-read for the authorization gate.
    expect(isZvecIndexReadTool("zvec_grep_index")).toBe(false)
    expect(isZvecIndexReadTool("grep")).toBe(false)
    // Public names get the same classification as their raw counterparts.
    expect(isZvecIndexReadTool("search_code")).toBe(true)
    expect(isZvecIndexReadTool("engram_search_code")).toBe(true)
    expect(isZvecIndexReadTool("mcp:engram:callgraph_blast_radius")).toBe(true)
    expect(isZvecIndexReadTool("engram_codegraph_capabilities")).toBe(true)
    expect(isZvecIndexReadTool("search_index_status")).toBe(false)
    expect(isZvecWorkspaceReadTool("engram_search_index")).toBe(true)
    expect(isZvecWorkspaceReadTool("engram_search_server_status")).toBe(true)
    // The rg pair remains a workspace-read tool for the authorization gate.
    expect(isZvecWorkspaceReadTool("engram_zvec_grep_rg")).toBe(true)
    expect(isZvecWorkspaceReadTool("engram_search_for_pattern")).toBe(true)
  })

  test("inherits exact zvec roots from the resolved repository family", () => {
    expect(allowedRootsForFamily({
      allowedRoots: ["/global", "/shared"],
      familyRoots: { kubernaut: ["/shared", "/kubernaut"], praxis: ["/praxis"] },
    }, "kubernaut")).toEqual(["/global", "/shared", "/kubernaut"])
    expect(allowedRootsForFamily({ familyRoots: { kubernaut: ["/kubernaut"] } }, "dcm")).toEqual([])
    expect(allowedRootsForFamily({ familyRoots: { constructor: ["/constructor"] } }, "constructor"))
      .toEqual(["/constructor"])
  })

  test("reads and writes manifest and Git provenance safely", async () => {
    const fixture = await mkdtemp(path.join(tmpdir(), "engram-zvec-provenance-"))
    const revision: ZvecGitRevision = { branch: "main", commit: "abc", dirty: true }
    try {
      expect(await hasZvecManifest(fixture)).toBe(false)
      await mkdir(path.join(fixture, ".zvec-grep"))
      await writeFile(path.join(fixture, ".zvec-grep", "manifest.json"), "{}\n")
      expect(await hasZvecManifest(fixture)).toBe(true)
      expect(await readZvecProvenance(fixture)).toBeUndefined()

      await writeZvecProvenance(fixture, revision)
      expect(await readZvecProvenance(fixture)).toEqual({
        version: 2,
        root: path.resolve(fixture),
        ...revision,
      })

      await writeFile(path.join(fixture, ".zvec-grep", "engram-git-provenance.json"), "not-json")
      expect(await readZvecProvenance(fixture)).toBeUndefined()
      await writeFile(
        path.join(fixture, ".zvec-grep", "engram-git-provenance.json"),
        JSON.stringify({ version: 2, root: "/other", ...revision }),
      )
      expect(await readZvecProvenance(fixture)).toBeUndefined()
    } finally {
      await rm(fixture, { recursive: true, force: true })
    }
  })

  test("gets Git provenance including the tree id and dirty state", async () => {
    const fixture = await mkdtemp(path.join(tmpdir(), "engram-zvec-git-revision-"))
    try {
      const git = (args: string[]) =>
        execFileSync("git", args, { cwd: fixture, encoding: "utf8" }).trim()
      git(["init", "--quiet"])
      await writeFile(path.join(fixture, "README.md"), "fixture\n")
      git(["-c", "user.email=test@example.com", "-c", "user.name=Test", "add", "-A"])
      git(["-c", "user.email=test@example.com", "-c", "user.name=Test", "commit", "--quiet", "-m", "init"])

      const revision = await getZvecGitRevision(fixture)
      expect(revision?.commit).toBe(git(["rev-parse", "HEAD"]))
      expect(revision?.tree).toBe(git(["rev-parse", "HEAD^{tree}"]))
      expect(typeof revision?.dirty).toBe("boolean")

      // A message-only amend keeps the tree id: the case the freshness check relies on.
      git(["-c", "user.email=test@example.com", "-c", "user.name=Test", "commit", "--quiet", "--amend", "-m", "init amended"])
      const amended = await getZvecGitRevision(fixture)
      expect(amended?.commit).not.toBe(revision?.commit)
      expect(amended?.tree).toBe(revision?.tree)
    } finally {
      await rm(fixture, { recursive: true, force: true })
    }
  })

  test("rejects Git environment overrides before reading checkout state", async () => {
    const fixture = await mkdtemp(path.join(tmpdir(), "engram-zvec-git-environment-"))
    const checkout = path.join(fixture, "checkout")
    const keys = [
      "GIT_DIR",
      "GIT_WORK_TREE",
      "GIT_INDEX_FILE",
      "GIT_COMMON_DIR",
      "GIT_OBJECT_DIRECTORY",
      "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    ] as const
    const previous = new Map(keys.map((key) => [key, process.env[key]]))
    try {
      await initializeGitRepository(checkout)
      for (const key of keys) {
        process.env[key] = "/untrusted/git-override"
        await expect(getZvecGitRevision(checkout)).rejects.toMatchObject({
          code: "ZVEC_ROOT_NOT_AUTHORIZED",
        })
        delete process.env[key]
      }
    } finally {
      for (const key of keys) {
        const value = previous.get(key)
        if (value === undefined) delete process.env[key]
        else process.env[key] = value
      }
      await rm(fixture, { recursive: true, force: true })
    }
  })

  test("submits root-scoped indexing through the container MCP tool", async () => {
    const calls: Array<{ name: string; arguments: Record<string, unknown> }> = []
    await runZvecMcpIndex({
      callTool: async (name, arguments_) => {
        calls.push({ name, arguments: arguments_ })
        return { structuredContent: { state: "succeeded" } }
      },
    }, "/worktrees/fix-123", "local/test", true)
    expect(calls).toEqual([{
      name: "zvec_grep_index",
      arguments: {
        root: "/worktrees/fix-123",
        embedding: "local/test",
        rebuild: true,
        wait: true,
      },
    }])
  })
})

describe("createWorktreeIndexer", () => {
  test("indexes unindexed siblings after matching worktree updates, but not the canonical checkout", async () => {
    const indexed = new Set<string>(["/worktrees/already-indexed"])
    const calls: string[] = []
    const logs: string[] = []
    const revision: ZvecGitRevision = { branch: "main", commit: "same-commit", dirty: false }
    const indexer = createWorktreeIndexer({
      projectID: "project-service-api",
      canonicalDirectory: "/repos/service-api",
      listWorktrees: async () => [
        { directory: "/repos/service-api" },
        { directory: "/worktrees/fix-123" },
        { directory: "/worktrees/already-indexed" },
      ],
      hasManifest: async (directory) => indexed.has(directory),
      getRevision: async () => revision,
      readProvenance: async (directory) => directory === "/worktrees/already-indexed"
        ? { version: 2, root: directory, ...revision }
        : undefined,
      runIndex: async (directory) => {
        calls.push(directory)
        indexed.add(directory)
      },
      writeProvenance: async () => {},
      log: (message) => logs.push(message),
    })

    await indexer.handleEvent({ type: "worktree.updated", data: { projectID: "project-service-api" } })
    await indexer.waitForIdle()

    expect(calls).toEqual(["/worktrees/fix-123"])
    expect(logs).toContain("finished zg index for worktree /worktrees/fix-123")
    indexer.dispose()
  })

  test("ensureIndexed waits for and verifies the current checkout index", async () => {
    let indexed = false
    const indexer = createWorktreeIndexer({
      projectID: "project-service-api",
      canonicalDirectory: "/repos/service-api",
      allowedRoots: ["/worktrees/current"],
      listWorktrees: async () => [],
      hasManifest: async () => indexed,
      getRevision: async () => ({ branch: "main", commit: "current", dirty: false }),
      readProvenance: async () => ({
        version: 2,
        root: "/worktrees/current",
        branch: "main",
        commit: "current",
        dirty: false,
      }),
      writeProvenance: async () => {},
      runIndex: async () => {
        await new Promise<void>((resolve) => setTimeout(resolve, 5))
        indexed = true
      },
      log: () => {},
    })

    await indexer.ensureIndexed("/worktrees/current")
    expect(indexed).toBe(true)
    indexer.dispose()
  })

  test("authorizes the active checkout without a configured root", async () => {
    let indexed = false
    const indexer = createWorktreeIndexer({
      projectID: "project-service-api",
      canonicalDirectory: "/repos/service-api",
      getActiveDirectory: () => "/worktrees/current",
      isProjectWorktree: async () => true,
      listWorktrees: async () => [],
      hasManifest: async () => indexed,
      getRevision: async () => ({ branch: "main", commit: "current", dirty: true, digest: "D" }),
      readProvenance: async (directory) => indexed
        ? {
            version: 2,
            root: directory,
            branch: "main",
            commit: "current",
            dirty: true,
            digest: "D",
          }
        : undefined,
      writeProvenance: async () => {},
      runIndex: async () => {
        indexed = true
      },
      log: () => {},
    })

    await indexer.ensureIndexed("/worktrees/current")
    expect(indexed).toBe(true)
    indexer.dispose()
  })

  test("refreshes authorization when the active checkout changes", async () => {
    let activeDirectory = "/worktrees/first"
    let indexCalls = 0
    const sessionIDs: string[] = []
    const revision: ZvecGitRevision = { branch: "main", commit: "current", dirty: false }
    const indexer = createWorktreeIndexer({
      projectID: "project-service-api",
      canonicalDirectory: "/repos/service-api",
      getActiveDirectory: (sessionID) => {
        sessionIDs.push(sessionID || "missing-session")
        return activeDirectory
      },
      isProjectWorktree: async () => true,
      listWorktrees: async () => [],
      hasManifest: async () => true,
      getRevision: async () => revision,
      readProvenance: async (directory) => ({ version: 2, root: directory, ...revision }),
      runIndex: async () => {
        indexCalls += 1
      },
      log: () => {},
    })

    await indexer.ensureIndexed(activeDirectory, "session-first")
    activeDirectory = "/worktrees/second"
    await indexer.ensureIndexed(activeDirectory, "session-second")

    expect(indexCalls).toBe(0)
    expect(sessionIDs).toEqual(["session-first", "session-second"])
    await expect(indexer.ensureIndexed("/worktrees/first")).rejects.toThrow("not authorized")
    indexer.dispose()
  })

  test("does not authorize an unrelated active checkout", async () => {
    const indexer = createWorktreeIndexer({
      projectID: "project-service-api",
      canonicalDirectory: "/repos/service-api",
      getActiveDirectory: () => "/worktrees/unrelated",
      isProjectWorktree: async () => false,
      listWorktrees: async () => [],
      hasManifest: async () => true,
      log: () => {},
    })

    await expect(indexer.ensureIndexed("/worktrees/unrelated")).rejects.toThrow("not authorized")
    indexer.dispose()
  })

  test("validates active roots against the canonical Git project", async () => {
    const fixture = await mkdtemp(path.join(tmpdir(), "engram-zvec-project-membership-"))
    const canonical = path.join(fixture, "canonical")
    const linked = path.join(fixture, "linked")
    const unrelated = path.join(fixture, "unrelated")
    const subdirectory = path.join(linked, "src")
    try {
      await initializeGitRepository(canonical)
      runGit(canonical, ["worktree", "add", "-b", "linked", linked])
      await initializeGitRepository(unrelated)
      await mkdir(subdirectory)

      let activeDirectory = linked
      const revision: ZvecGitRevision = { branch: "linked", commit: "fixture", dirty: false }
      const indexer = createWorktreeIndexer({
        projectID: "project-service-api",
        canonicalDirectory: canonical,
        getActiveDirectory: () => activeDirectory,
        listWorktrees: async () => [],
        hasManifest: async () => true,
        getRevision: async () => revision,
        readProvenance: async (directory) => ({ version: 2, root: directory, ...revision }),
        log: () => {},
      })

      await indexer.ensureIndexed(linked)

      activeDirectory = subdirectory
      await expect(indexer.ensureIndexed(subdirectory)).rejects.toThrow("not authorized")

      activeDirectory = unrelated
      await expect(indexer.ensureIndexed(unrelated)).rejects.toThrow("not authorized")
      indexer.dispose()
    } finally {
      await rm(fixture, { recursive: true, force: true })
    }
  })

  test("ensureAuthorized rejects bare repositories with ensureIndexed parity (#360 review)", async () => {
    const indexer = createWorktreeIndexer({
      projectID: "project-service-api",
      canonicalDirectory: "/repos/service-api",
      // The bare root is BOTH an allowed root and an aggregate: decideIndex
      // rejects bare repositories before the aggregate logic, and the
      // ripgrep path must refuse the same root with the same code.
      allowedRoots: ["/repos/bare"],
      aggregateRoots: ["/repos/bare"],
      listWorktrees: async () => [],
      hasManifest: async () => true,
      getRevision: async () => undefined,
      isBareRepository: async () => true,
      isGitWorktree: async () => false,
      log: () => {},
    })
    const rejection = await indexer.ensureAuthorized("/repos/bare").then(
      () => {
        throw new Error("expected ensureAuthorized to reject a bare repository")
      },
      (error: unknown) => error,
    )
    expect(rejection).toMatchObject({
      code: "ZVEC_ROOT_NOT_AUTHORIZED",
    })
    expect((rejection as Error).message).toContain("bare Git repository")
    // Parity control: the index path refuses the same root with the same
    // code and message.
    const control = await indexer.ensureIndexed("/repos/bare").then(
      () => {
        throw new Error("expected ensureIndexed to reject a bare repository")
      },
      (error: unknown) => error,
    )
    expect(control).toMatchObject({ code: (rejection as { code: string }).code })
    expect((control as Error).message).toBe((rejection as Error).message)
    indexer.dispose()
  })

  test("ensureAuthorized rejects non-aggregate non-Git roots with ensureIndexed parity (#360 review)", async () => {
    let revisionProbes = 0
    let indexCalls = 0
    const indexer = createWorktreeIndexer({
      projectID: "project-service-api",
      canonicalDirectory: "/repos/service-api",
      allowedRoots: ["/repos/plain"],
      listWorktrees: async () => [],
      // The finding's exact scenario: an existing manifest on a non-Git root
      // that is NOT declared in aggregateRoots.
      hasManifest: async () => true,
      getRevision: async () => {
        revisionProbes += 1
        return undefined
      },
      isBareRepository: async () => false,
      isGitWorktree: async () => false,
      runIndex: async () => {
        indexCalls += 1
      },
      log: () => {},
    })
    const rejection = await indexer.ensureAuthorized("/repos/plain").then(
      () => {
        throw new Error("expected ensureAuthorized to reject a non-Git non-aggregate root")
      },
      (error: unknown) => error,
    )
    expect(rejection).toMatchObject({ code: "ZVEC_ROOT_NOT_AUTHORIZED" })
    expect((rejection as Error).message).toContain("non-Git zvec root")
    // The eligibility path consults the revision and never builds an index.
    expect(revisionProbes).toBeGreaterThan(0)
    expect(indexCalls).toBe(0)
    const control = await indexer.ensureIndexed("/repos/plain").then(
      () => {
        throw new Error("expected ensureIndexed to reject a non-Git non-aggregate root")
      },
      (error: unknown) => error,
    )
    expect(control).toMatchObject({ code: (rejection as { code: string }).code })
    expect((control as Error).message).toBe((rejection as Error).message)
    indexer.dispose()
  })

  test("ensureAuthorized still admits declared aggregate non-Git roots (#360 review)", async () => {
    let indexCalls = 0
    let bareProbes = 0
    const indexer = createWorktreeIndexer({
      projectID: "project-service-api",
      canonicalDirectory: "/repos/service-api",
      aggregateRoots: ["/repos/plain"],
      listWorktrees: async () => [],
      hasManifest: async () => true,
      getRevision: async () => undefined,
      isBareRepository: async () => {
        bareProbes += 1
        return false
      },
      isGitWorktree: async () => false,
      runIndex: async () => {
        indexCalls += 1
      },
      log: () => {},
    })
    await indexer.ensureAuthorized("/repos/plain")
    // The eligibility path ran (bare probe consulted) and built nothing.
    expect(bareProbes).toBeGreaterThan(0)
    expect(indexCalls).toBe(0)
    indexer.dispose()
  })

  test("ensureAuthorized gates authorization only, never the index build (#358)", async () => {
    const fixture = await mkdtemp(path.join(tmpdir(), "engram-zvec-rg-gate-"))
    const configuredRoot = path.join(fixture, "kubernaut-console")
    const revision: ZvecGitRevision = { branch: "feat/x", commit: "c1", dirty: true, digest: "D" }
    try {
      await initializeGitRepository(configuredRoot)
      // No manifest exists yet: ensureAuthorized returns without any index
      // build (indexCalls stays 0 below). The control call, ensureIndexed,
      // would need a full build — proving the wait is genuinely skipped.
      let indexCalls = 0
      let manifestPresent = false
      const indexer = createWorktreeIndexer({
        projectID: "project-kubernaut",
        canonicalDirectory: path.join(fixture, "kubernaut"),
        allowedRoots: [configuredRoot],
        listWorktrees: async () => [],
        hasManifest: async () => manifestPresent,
        getRevision: async () => revision,
        readProvenance: async (directory) => ({ version: 2, root: directory, ...revision }),
        runIndex: async () => {
          indexCalls += 1
          manifestPresent = true
        },
        log: () => {},
      })

      // Authorized root: returns promptly even though ensureIndexed on the
      // same root would need a full index build (no manifest yet).
      await indexer.ensureAuthorized(configuredRoot)
      expect(indexCalls).toBe(0)

      // The control: ensureIndexed on the same root DOES build the index.
      await indexer.ensureIndexed(configuredRoot)
      expect(indexCalls).toBe(1)

      // Unauthorized root: authorization still fails closed for rg.
      await expect(indexer.ensureAuthorized(path.join(fixture, "unrelated")))
        .rejects.toThrow("not authorized")

      // Disposed indexer: fail closed, same error class as ensureIndexed.
      indexer.dispose()
      await expect(indexer.ensureAuthorized(configuredRoot)).rejects.toThrow("disposed")
    } finally {
      await rm(fixture, { recursive: true, force: true })
    }
  })

  test("authorizes a registered linked worktree of a configured family root", async () => {
    const fixture = await mkdtemp(path.join(tmpdir(), "engram-zvec-configured-linked-worktree-"))
    const configuredRoot = path.join(fixture, "kubernaut-console")
    const linkedRoot = path.join(fixture, "opencode", "console-168-identity-session")
    const newlineRoot = path.join(fixture, "opencode", "console-168\nidentity-session")
    const forgedRoot = path.join(fixture, "opencode", "forged")
    const revision: ZvecGitRevision = { branch: "feat/console-168-session-boundary", commit: "console-168", dirty: true, digest: "D" }
    try {
      await initializeGitRepository(configuredRoot)
      await mkdir(path.dirname(linkedRoot), { recursive: true })
      runGit(configuredRoot, ["worktree", "add", "--detach", linkedRoot])
      runGit(configuredRoot, ["worktree", "add", "--detach", newlineRoot])
      await mkdir(forgedRoot, { recursive: true })
      await writeFile(path.join(forgedRoot, ".git"), `gitdir: ${path.join(configuredRoot, ".git")}\n`)

      let indexCalls = 0
      const indexer = createWorktreeIndexer({
        projectID: "project-kubernaut",
        canonicalDirectory: path.join(fixture, "kubernaut"),
        allowedRoots: [configuredRoot],
        listWorktrees: async () => [],
        hasManifest: async () => true,
        getRevision: async () => revision,
        readProvenance: async (directory) => ({ version: 2, root: directory, ...revision }),
        runIndex: async () => {
          indexCalls += 1
        },
        log: () => {},
      })

      await indexer.ensureIndexed(linkedRoot, "session-console")
      await indexer.ensureIndexed(newlineRoot, "session-console")
      await expect(indexer.ensureIndexed(forgedRoot, "session-console")).rejects.toThrow("not authorized")

      expect(indexCalls).toBe(0)
      indexer.dispose()
    } finally {
      await rm(fixture, { recursive: true, force: true })
    }
  })

  test("ensureIndexed propagates an indexing failure to the session gate", async () => {
    const indexer = createWorktreeIndexer({
      projectID: "project-service-api",
      canonicalDirectory: "/repos/service-api",
      allowedRoots: ["/worktrees/current"],
      listWorktrees: async () => [],
      hasManifest: async () => false,
      runIndex: async () => {
        throw new Error("Jieba dictionary unavailable")
      },
      log: () => {},
    })

    await expect(indexer.ensureIndexed("/worktrees/current")).rejects.toThrow("Jieba dictionary unavailable")
    indexer.dispose()
  })

  test("fails closed before indexing when Git environment state is overridden", async () => {
    let indexCalls = 0
    const previous = process.env.GIT_DIR
    const indexer = createWorktreeIndexer({
      projectID: "project-service-api",
      canonicalDirectory: "/repos/service-api",
      allowedRoots: ["/worktrees/current"],
      listWorktrees: async () => [],
      hasManifest: async () => false,
      runIndex: async () => {
        indexCalls += 1
      },
      log: () => {},
    })
    try {
      process.env.GIT_DIR = "/untrusted/git-override"
      await expect(indexer.ensureIndexed("/worktrees/current")).rejects.toMatchObject({
        code: "ZVEC_ROOT_NOT_AUTHORIZED",
      })
      expect(indexCalls).toBe(0)
    } finally {
      if (previous === undefined) delete process.env.GIT_DIR
      else process.env.GIT_DIR = previous
      indexer.dispose()
    }
  })

  test("does not rebuild a manifest for a non-Git aggregate root", async () => {
    let runCount = 0
    const indexer = createWorktreeIndexer({
      projectID: "project-service-api",
      canonicalDirectory: "/repos/service-api",
      aggregateRoots: ["/worktree-pool"],
      listWorktrees: async () => [],
      hasManifest: async () => true,
      getRevision: async () => undefined,
      isGitWorktree: async () => false,
      runIndex: async () => {
        runCount += 1
      },
      log: () => {},
    })

    await indexer.ensureIndexed("/worktree-pool")
    await indexer.ensureIndexed("/worktree-pool")

    expect(runCount).toBe(0)
    indexer.dispose()
  })

  test("rejects a bare Git repository even when listed as an aggregate root", async () => {
    const indexer = createWorktreeIndexer({
      projectID: "project-service-api",
      canonicalDirectory: "/repos/service-api",
      aggregateRoots: ["/bare-repository"],
      listWorktrees: async () => [],
      hasManifest: async () => false,
      getRevision: async () => undefined,
      isBareRepository: async () => true,
      isGitWorktree: async () => false,
      log: () => {},
    })

    await expect(indexer.ensureIndexed("/bare-repository")).rejects.toThrow("bare Git repository")
    indexer.dispose()
  })

  test("rejects a workspace-read root outside the explicit allowlist", async () => {
    let runCount = 0
    const indexer = createWorktreeIndexer({
      projectID: "project-service-api",
      canonicalDirectory: "/repos/service-api",
      allowedRoots: ["/worktrees/allowed"],
      listWorktrees: async () => [],
      hasManifest: async () => true,
      runIndex: async () => {
        runCount += 1
      },
      log: () => {},
    })

    await expect(indexer.ensureIndexed("/worktrees/not-allowed")).rejects.toThrow("not authorized")
    expect(runCount).toBe(0)
    indexer.dispose()
  })

  test("indexes the delta when dirty state changes even if branch and commit stay the same", async () => {
    const revision: ZvecGitRevision = { branch: "main", commit: "same-commit", dirty: true, digest: "D" }
    const previous: ZvecIndexProvenance = {
      version: 2,
      root: "/worktrees/dirty",
      branch: "main",
      commit: "same-commit",
      dirty: false,
    }
    const calls: Array<{ directory: string; rebuild: boolean }> = []
    const indexer = createWorktreeIndexer({
      projectID: "project-service-api",
      canonicalDirectory: "/repos/service-api",
      listWorktrees: async () => [{ directory: "/worktrees/dirty" }],
      hasManifest: async () => true,
      getRevision: async () => revision,
      readProvenance: async () => previous,
      writeProvenance: async () => {},
      runIndex: async (directory, rebuild) => calls.push({ directory, rebuild }),
      log: () => {},
    })

    await indexer.refresh()
    await indexer.waitForIdle()

    expect(calls).toEqual([{ directory: "/worktrees/dirty", rebuild: false }])
    indexer.dispose()
  })

  test("fails readiness when provenance cannot be persisted", async () => {
    let indexed = false
    const revision: ZvecGitRevision = { branch: "main", commit: "commit", dirty: false }
    const indexer = createWorktreeIndexer({
      projectID: "project-service-api",
      canonicalDirectory: "/repos/service-api",
      allowedRoots: ["/worktrees/provenance-failure"],
      listWorktrees: async () => [],
      hasManifest: async () => indexed,
      getRevision: async () => revision,
      runIndex: async () => {
        indexed = true
      },
      writeProvenance: async () => {
        throw new Error("sidecar is read-only")
      },
      log: () => {},
    })

    await expect(indexer.ensureIndexed("/worktrees/provenance-failure")).rejects.toThrow("read-only")
    indexer.dispose()
  })

  test("fails readiness when the unverified marker cannot be persisted and keeps the recovery obligation", async () => {
    const revision: ZvecGitRevision = { branch: "main", commit: "c1", tree: "T1", dirty: false }
    const moved: ZvecGitRevision = { branch: "main", commit: "c2", tree: "T2", dirty: false }
    let current = revision
    let movesOnBuild = true
    let provenance: ZvecIndexProvenance = {
      version: 2,
      root: "/worktrees/pending-failure",
      branch: "main",
      commit: "c0",
      tree: "T0",
      dirty: false,
    }
    let pendingWrite = true
    let releaseBuild: (() => void) | undefined
    let signalBuildStarted: (() => void) | undefined
    const buildStarted = new Promise<void>((resolve) => {
      signalBuildStarted = resolve
    })
    const calls: number[] = []
    const logs: string[] = []
    const indexer = createWorktreeIndexer({
      projectID: "project-service-api",
      canonicalDirectory: "/repos/service-api",
      allowedRoots: ["/worktrees/pending-failure"],
      listWorktrees: async () => [{ directory: "/worktrees/pending-failure" }],
      hasManifest: async () => true,
      getRevision: async () => current,
      readProvenance: async () => provenance,
      writeProvenance: async (directory, value, pending) => {
        if (pending && pendingWrite) throw new Error("sidecar is read-only")
        provenance = { version: 2, root: directory, ...value }
      },
      runIndex: async () => {
        calls.push(1)
        if (calls.length === 1) {
          signalBuildStarted?.()
          await new Promise<void>((resolve) => {
            releaseBuild = resolve
          })
          if (movesOnBuild) {
            movesOnBuild = false
            current = moved
          }
        }
      },
      log: (message) => logs.push(message),
    })

    // Let a concurrent refresh request a rebuild while the build is still
    // running, so the failed pass owns a real rebuildAfterRun entry.
    const readiness = indexer.ensureIndexed("/worktrees/pending-failure").then(
      () => undefined,
      (error: unknown) => error,
    )
    await buildStarted
    provenance = { ...provenance, pending: true }
    await indexer.refresh()
    releaseBuild?.()

    // The post-build revision moves, so the pending marker is required. The
    // write fails and readiness must fail closed.
    await expect(readiness).resolves.toMatchObject({ code: "ZVEC_FRESHNESS_UNPROVEN" })
    expect(calls).toHaveLength(1)
    // The failed pass must not queue the concurrent follow-up from its own
    // settlement.
    await indexer.waitForIdle()
    expect(calls).toHaveLength(1)

    // The checkout reverts, so the on-disk sidecar matches again and decideIndex
    // reports fresh. The retained obligation must still force one rebuild.
    pendingWrite = false
    current = revision
    provenance = { version: 2, root: "/worktrees/pending-failure", ...revision }
    await indexer.refresh()
    await indexer.waitForIdle()

    expect(calls).toHaveLength(2)
    expect(provenance).toMatchObject({ commit: "c1" })
    expect(logs.some((message) => message.includes("(forced-recovery)"))).toBe(true)
    indexer.dispose()
  })

  test("ignores updates from other projects", async () => {
    let listCalls = 0
    const indexer = createWorktreeIndexer({
      projectID: "project-service-api",
      canonicalDirectory: "/repos/service-api",
      listWorktrees: async () => {
        listCalls += 1
        return []
      },
      runIndex: async () => {},
    })

    await indexer.handleEvent({ type: "worktree.updated", data: { projectID: "project-other" } })

    expect(listCalls).toBe(0)
    indexer.dispose()
  })

  test("de-duplicates concurrent updates while one index build is running", async () => {
    const started: string[] = []
    let finishIndex: (() => void) | undefined
    const indexer = createWorktreeIndexer({
      projectID: "project-service-api",
      canonicalDirectory: "/repos/service-api",
      listWorktrees: async () => [{ directory: "/worktrees/fix-456" }],
      hasManifest: async () => false,
      runIndex: async (directory) => {
        started.push(directory)
        await new Promise<void>((resolve) => {
          finishIndex = resolve
        })
      },
      log: () => {},
    })

    await Promise.all([
      indexer.handleEvent({ type: "worktree.updated", data: { projectID: "project-service-api" } }),
      indexer.handleEvent({ type: "worktree.updated", data: { projectID: "project-service-api" } }),
    ])
    await Promise.resolve()
    expect(started).toEqual(["/worktrees/fix-456"])

    finishIndex?.()
    await indexer.waitForIdle()
    indexer.dispose()
  })

  test("a later worktree update retries an index that previously failed", async () => {
    const indexed = new Set<string>()
    const calls: string[] = []
    const indexer = createWorktreeIndexer({
      projectID: "project-service-api",
      canonicalDirectory: "/repos/service-api",
      listWorktrees: async () => [{ directory: "/worktrees/retry-me" }],
      hasManifest: async (directory) => indexed.has(directory),
      runIndex: async (directory) => {
        calls.push(directory)
        if (calls.length === 1) throw new Error("temporary zg failure")
        indexed.add(directory)
      },
      log: () => {},
    })

    const event = { type: "worktree.updated", data: { projectID: "project-service-api" } }
    await indexer.handleEvent(event)
    await indexer.waitForIdle()
    await indexer.handleEvent(event)
    await indexer.waitForIdle()

    expect(calls).toEqual(["/worktrees/retry-me", "/worktrees/retry-me"])
    indexer.dispose()
  })

  test("indexes the delta when its Engram Git provenance is stale", async () => {
    const revision: ZvecGitRevision = { branch: "fix/new-route", commit: "new-commit", dirty: false }
    const previous: ZvecIndexProvenance = {
      version: 2,
      root: "/worktrees/stale-branch",
      branch: "main",
      commit: "old-commit",
      dirty: false,
    }
    const calls: Array<{ directory: string; rebuild: boolean }> = []
    let saved: ZvecIndexProvenance | undefined
    const indexer = createWorktreeIndexer({
      projectID: "project-service-api",
      canonicalDirectory: "/repos/service-api",
      listWorktrees: async () => [{ directory: "/worktrees/stale-branch" }],
      hasManifest: async () => true,
      getRevision: async () => revision,
      readProvenance: async () => previous,
      writeProvenance: async (directory, value) => {
        saved = { version: 2, root: directory, ...value }
      },
      runIndex: async (directory, rebuild) => calls.push({ directory, rebuild }),
      log: () => {},
    })

    await indexer.refresh()
    await indexer.waitForIdle()

    expect(calls).toEqual([{ directory: "/worktrees/stale-branch", rebuild: false }])
    expect(saved).toEqual({ version: 2, root: "/worktrees/stale-branch", ...revision })
    indexer.dispose()
  })

  test("does not rebuild again when the recorded Git provenance matches", async () => {
    const revision: ZvecGitRevision = { branch: "main", commit: "same-commit", dirty: false }
    const provenance: ZvecIndexProvenance = {
      version: 2,
      root: "/worktrees/current",
      ...revision,
    }
    const calls: Array<{ directory: string; rebuild: boolean }> = []
    const indexer = createWorktreeIndexer({
      projectID: "project-service-api",
      canonicalDirectory: "/repos/service-api",
      listWorktrees: async () => [{ directory: "/worktrees/current" }],
      hasManifest: async () => true,
      getRevision: async () => revision,
      readProvenance: async () => provenance,
      runIndex: async (directory, rebuild) => calls.push({ directory, rebuild }),
      log: () => {},
    })

    await indexer.refresh()
    await indexer.handleEvent({ type: "worktree.updated", data: { projectID: "project-service-api" } })
    await indexer.waitForIdle()

    expect(calls).toEqual([])
    indexer.dispose()
  })

  test("serializes a refresh and preserves a follow-up when a dirty checkout's commit moves during a build", async () => {
    // Dirty throughout: the clean tree shortcut does not apply, so the tree id
    // is held constant and only the commit varies. Five reads are consumed in
    // order: the scan decision, the task decision, the post-build read, the
    // follow-up decision, and the follow-up post-build read.
    const revisions: ZvecGitRevision[] = [
      { branch: "fix/new-route", commit: "c1", tree: "T", dirty: true, digest: "D1" },
      { branch: "fix/new-route", commit: "c1", tree: "T", dirty: true, digest: "D1" },
      { branch: "fix/new-route", commit: "c2", tree: "T", dirty: true, digest: "D2" },
      { branch: "fix/new-route", commit: "c2", tree: "T", dirty: true, digest: "D2" },
      { branch: "fix/new-route", commit: "c2", tree: "T", dirty: true, digest: "D2" },
    ]
    const previous: ZvecIndexProvenance = {
      version: 2,
      root: "/worktrees/branch-race",
      branch: "fix/new-route",
      commit: "c0",
      tree: "T",
      dirty: true,
      digest: "D0",
    }
    const calls: Array<{ directory: string; rebuild: boolean }> = []
    const saved: ZvecIndexProvenance[] = []
    let getRevisionCall = 0
    let finishFirst: (() => void) | undefined
    const indexer = createWorktreeIndexer({
      projectID: "project-service-api",
      canonicalDirectory: "/repos/service-api",
      listWorktrees: async () => [{ directory: "/worktrees/branch-race" }],
      hasManifest: async () => true,
      getRevision: async () => revisions[Math.min(getRevisionCall++, revisions.length - 1)],
      readProvenance: async () => previous,
      writeProvenance: async (directory, revision, pending) =>
        saved.push({ version: 2, root: directory, ...revision, ...(pending ? { pending: true } : {}) }),
      runIndex: async (directory, rebuild) => {
        calls.push({ directory, rebuild })
        if (calls.length === 1) {
          await new Promise<void>((resolve) => {
            finishFirst = resolve
          })
        }
      },
      log: () => {},
    })

    const firstRefresh = indexer.refresh()
    while (calls.length === 0) await new Promise<void>((resolve) => setTimeout(resolve, 0))
    finishFirst?.()
    await firstRefresh
    await indexer.waitForIdle()

    expect(calls).toEqual([
      { directory: "/worktrees/branch-race", rebuild: false },
      // The dirty checkout's commit moved while the delta was building, so the
      // follow-up is an explicit rebuild of the now-uncertain publication.
      { directory: "/worktrees/branch-race", rebuild: true },
    ])
    expect(saved).toEqual([
      { version: 2, root: "/worktrees/branch-race", ...revisions[0], pending: true },
      { version: 2, root: "/worktrees/branch-race", ...revisions[2] },
    ])
    indexer.dispose()
  })

  test("does not index when only the commit id changed but the tree did not", async () => {
    const revision: ZvecGitRevision = {
      branch: "fix/rebase",
      commit: "rebased-commit",
      tree: "same-tree",
      dirty: false,
    }
    const previous: ZvecIndexProvenance = {
      version: 2,
      root: "/worktrees/rebase",
      branch: "fix/rebase",
      commit: "original-commit",
      tree: "same-tree",
      dirty: false,
    }
    const calls: Array<{ directory: string; rebuild: boolean }> = []
    const indexer = createWorktreeIndexer({
      projectID: "project-service-api",
      canonicalDirectory: "/repos/service-api",
      listWorktrees: async () => [{ directory: "/worktrees/rebase" }],
      hasManifest: async () => true,
      getRevision: async () => revision,
      readProvenance: async () => previous,
      writeProvenance: async () => {},
      runIndex: async (directory, rebuild) => calls.push({ directory, rebuild }),
      log: () => {},
    })

    await indexer.refresh()
    await indexer.waitForIdle()

    expect(calls).toEqual([])
    indexer.dispose()
  })

  test("indexes the delta when the tree changed", async () => {
    const revision: ZvecGitRevision = {
      branch: "main",
      commit: "next-commit",
      tree: "next-tree",
      dirty: false,
    }
    const previous: ZvecIndexProvenance = {
      version: 2,
      root: "/worktrees/tree-changed",
      branch: "main",
      commit: "previous-commit",
      tree: "previous-tree",
      dirty: false,
    }
    const calls: Array<{ directory: string; rebuild: boolean }> = []
    const indexer = createWorktreeIndexer({
      projectID: "project-service-api",
      canonicalDirectory: "/repos/service-api",
      listWorktrees: async () => [{ directory: "/worktrees/tree-changed" }],
      hasManifest: async () => true,
      getRevision: async () => revision,
      readProvenance: async () => previous,
      writeProvenance: async () => {},
      runIndex: async (directory, rebuild) => calls.push({ directory, rebuild }),
      log: () => {},
    })

    await indexer.refresh()
    await indexer.waitForIdle()

    expect(calls).toEqual([{ directory: "/worktrees/tree-changed", rebuild: false }])
    indexer.dispose()
  })

  test("compares commits for a sidecar written before tree ids existed", async () => {
    const revision: ZvecGitRevision = {
      branch: "main",
      commit: "next-commit",
      tree: "next-tree",
      dirty: false,
    }
    const previous: ZvecIndexProvenance = {
      version: 2,
      root: "/worktrees/legacy",
      branch: "main",
      commit: "previous-commit",
      dirty: false,
    }
    const calls: Array<{ directory: string; rebuild: boolean }> = []
    const indexer = createWorktreeIndexer({
      projectID: "project-service-api",
      canonicalDirectory: "/repos/service-api",
      listWorktrees: async () => [{ directory: "/worktrees/legacy" }],
      hasManifest: async () => true,
      getRevision: async () => revision,
      readProvenance: async () => previous,
      writeProvenance: async () => {},
      runIndex: async (directory, rebuild) => calls.push({ directory, rebuild }),
      log: () => {},
    })

    await indexer.refresh()
    await indexer.waitForIdle()

    expect(calls).toEqual([{ directory: "/worktrees/legacy", rebuild: false }])
    indexer.dispose()
  })

  test("does not index a dirty checkout whose tree and commit are unchanged", async () => {
    const revision: ZvecGitRevision = {
      branch: "main",
      commit: "same-commit",
      tree: "same-tree",
      dirty: true,
      digest: "D",
    }
    const previous: ZvecIndexProvenance = {
      version: 2,
      root: "/worktrees/dirty-stable",
      branch: "main",
      commit: "same-commit",
      tree: "same-tree",
      dirty: true,
      digest: "D",
    }
    const calls: Array<{ directory: string; rebuild: boolean }> = []
    const saved: ZvecIndexProvenance[] = []
    const indexer = createWorktreeIndexer({
      projectID: "project-service-api",
      canonicalDirectory: "/repos/service-api",
      listWorktrees: async () => [{ directory: "/worktrees/dirty-stable" }],
      hasManifest: async () => true,
      getRevision: async () => revision,
      readProvenance: async () => previous,
      writeProvenance: async (directory, value) => saved.push({ version: 2, root: directory, ...value }),
      runIndex: async (directory, rebuild) => calls.push({ directory, rebuild }),
      log: () => {},
    })

    await indexer.refresh()
    await indexer.waitForIdle()

    expect(calls).toEqual([])
    expect(saved).toEqual([])
    indexer.dispose()
  })

  test("indexes a dirty checkout whose commit moved even when its tree did not", async () => {
    const revision: ZvecGitRevision = {
      branch: "main",
      commit: "amended-commit",
      tree: "same-tree",
      dirty: true,
      digest: "D2",
    }
    const previous: ZvecIndexProvenance = {
      version: 2,
      root: "/worktrees/dirty-amend",
      branch: "main",
      commit: "original-commit",
      tree: "same-tree",
      dirty: true,
      digest: "D1",
    }
    const calls: Array<{ directory: string; rebuild: boolean }> = []
    const indexer = createWorktreeIndexer({
      projectID: "project-service-api",
      canonicalDirectory: "/repos/service-api",
      listWorktrees: async () => [{ directory: "/worktrees/dirty-amend" }],
      hasManifest: async () => true,
      getRevision: async () => revision,
      readProvenance: async () => previous,
      writeProvenance: async () => {},
      runIndex: async (directory, rebuild) => calls.push({ directory, rebuild }),
      log: () => {},
    })

    await indexer.refresh()
    await indexer.waitForIdle()

    expect(calls).toEqual([{ directory: "/worktrees/dirty-amend", rebuild: false }])
    indexer.dispose()
  })

  test("indexes when a dirty checkout becomes clean", async () => {
    const revision: ZvecGitRevision = { branch: "main", commit: "same-commit", tree: "same-tree", dirty: false }
    const previous: ZvecIndexProvenance = {
      version: 2,
      root: "/worktrees/was-dirty",
      branch: "main",
      commit: "same-commit",
      tree: "same-tree",
      dirty: true,
    }
    const calls: Array<{ directory: string; rebuild: boolean }> = []
    const indexer = createWorktreeIndexer({
      projectID: "project-service-api",
      canonicalDirectory: "/repos/service-api",
      listWorktrees: async () => [{ directory: "/worktrees/was-dirty" }],
      hasManifest: async () => true,
      getRevision: async () => revision,
      readProvenance: async () => previous,
      writeProvenance: async () => {},
      runIndex: async (directory, rebuild) => calls.push({ directory, rebuild }),
      log: () => {},
    })

    await indexer.refresh()
    await indexer.waitForIdle()

    expect(calls).toEqual([{ directory: "/worktrees/was-dirty", rebuild: false }])
    indexer.dispose()
  })

  test("detects a checkout that moves during its first index", async () => {
    const revisions: ZvecGitRevision[] = [
      { branch: "main", commit: "c1", tree: "T1", dirty: false },
      { branch: "main", commit: "c2", tree: "T2", dirty: false },
      { branch: "main", commit: "c2", tree: "T2", dirty: false },
      { branch: "main", commit: "c2", tree: "T2", dirty: false },
    ]
    const calls: Array<{ directory: string; rebuild: boolean }> = []
    const saved: ZvecIndexProvenance[] = []
    let getRevisionCall = 0
    let indexed = false
    const indexer = createWorktreeIndexer({
      projectID: "project-service-api",
      canonicalDirectory: "/repos/service-api",
      listWorktrees: async () => [{ directory: "/worktrees/first-index-race" }],
      hasManifest: async () => indexed,
      getRevision: async () => revisions[Math.min(getRevisionCall++, revisions.length - 1)],
      readProvenance: async () => undefined,
      writeProvenance: async (directory, revision, pending) =>
        saved.push({ version: 2, root: directory, ...revision, ...(pending ? { pending: true } : {}) }),
      runIndex: async (directory, rebuild) => {
        calls.push({ directory, rebuild })
        indexed = true
      },
      log: () => {},
    })

    await indexer.refresh()
    await indexer.waitForIdle()

    expect(calls).toEqual([
      { directory: "/worktrees/first-index-race", rebuild: false },
      { directory: "/worktrees/first-index-race", rebuild: true },
    ])
    expect(saved).toEqual([
      { version: 2, root: "/worktrees/first-index-race", ...revisions[0], pending: true },
      { version: 2, root: "/worktrees/first-index-race", ...revisions[1] },
    ])
    expect(getRevisionCall).toBe(4)
    indexer.dispose()
  })

  test("stops instead of looping when a first index has no readable revision", async () => {
    const calls: Array<{ directory: string; rebuild: boolean }> = []
    const saved: ZvecIndexProvenance[] = []
    let indexed = false
    const indexer = createWorktreeIndexer({
      projectID: "project-service-api",
      canonicalDirectory: "/repos/service-api",
      listWorktrees: async () => [{ directory: "/worktrees/no-revision" }],
      hasManifest: async () => indexed,
      getRevision: async () => undefined,
      isGitWorktree: async () => true,
      readProvenance: async () => undefined,
      writeProvenance: async (directory, revision, pending) =>
        saved.push({ version: 2, root: directory, ...revision, ...(pending ? { pending: true } : {}) }),
      runIndex: async (directory, rebuild) => {
        calls.push({ directory, rebuild })
        indexed = true
      },
      log: () => {},
    })

    await indexer.refresh()
    await indexer.waitForIdle()

    expect(calls).toHaveLength(1)
    expect(saved).toEqual([])
    await expect(indexer.ensureIndexed("/worktrees/no-revision")).rejects.toMatchObject({
      code: "ZVEC_FRESHNESS_UNPROVEN",
    })
    indexer.dispose()
  })

  test("re-indexes a dirty checkout whose committed tree changed but whose dirty digest did not", async () => {
    const revision: ZvecGitRevision = {
      branch: "feature/next",
      commit: "next-commit",
      tree: "next-tree",
      dirty: true,
      digest: "D",
    }
    const previous: ZvecIndexProvenance = {
      version: 2,
      root: "/worktrees/dirty-branch-switch",
      branch: "main",
      commit: "original-commit",
      tree: "original-tree",
      dirty: true,
      digest: "D",
    }
    const calls: Array<{ directory: string; rebuild: boolean }> = []
    const indexer = createWorktreeIndexer({
      projectID: "project-service-api",
      canonicalDirectory: "/repos/service-api",
      listWorktrees: async () => [{ directory: "/worktrees/dirty-branch-switch" }],
      hasManifest: async () => true,
      getRevision: async () => revision,
      readProvenance: async () => previous,
      writeProvenance: async () => {},
      runIndex: async (directory, rebuild) => calls.push({ directory, rebuild }),
      log: () => {},
    })

    await indexer.refresh()
    await indexer.waitForIdle()

    expect(calls).toEqual([{ directory: "/worktrees/dirty-branch-switch", rebuild: false }])
    indexer.dispose()
  })

  test("treats an unreadable-revision aggregate root's manifest as its readiness contract", async () => {
    const saved: ZvecIndexProvenance[] = []
    const calls: Array<{ directory: string; rebuild: boolean }> = []
    let manifestPresent = true
    let bareRepository = false
    let dropManifestDuringBareProbe = false
    let startDuringRecheck = false
    let blockNextBuild = false
    let signalInnerStarted: (() => void) | undefined
    let releaseInner: (() => void) | undefined
    const innerStarted = new Promise<void>((resolve) => {
      signalInnerStarted = resolve
    })
    const indexer = createWorktreeIndexer({
      projectID: "project-service-api",
      canonicalDirectory: "/repos/service-api",
      aggregateRoots: ["/worktrees/aggregate-no-revision"],
      listWorktrees: async () => [{ directory: "/worktrees/aggregate-no-revision" }],
      hasManifest: async () => {
        if (startDuringRecheck) {
          startDuringRecheck = false
          manifestPresent = false
          blockNextBuild = true
          void indexer.ensureIndexed("/worktrees/aggregate-no-revision").catch(() => {})
          await innerStarted
        }
        return manifestPresent
      },
      getRevision: async () => undefined,
      isGitWorktree: async () => true,
      isBareRepository: async () => {
        if (dropManifestDuringBareProbe) {
          dropManifestDuringBareProbe = false
          manifestPresent = false
        }
        return bareRepository
      },
      readProvenance: async () => undefined,
      writeProvenance: async (directory, revision, pending) =>
        saved.push({ version: 2, root: directory, ...revision, ...(pending ? { pending: true } : {}) }),
      runIndex: async (directory, rebuild) => {
        calls.push({ directory, rebuild })
        manifestPresent = true
        if (blockNextBuild) {
          blockNextBuild = false
          signalInnerStarted?.()
          await new Promise<void>((resolve) => {
            releaseInner = resolve
          })
        }
      },
      log: () => {},
    })

    await indexer.ensureIndexed("/worktrees/aggregate-no-revision")
    // The pass latches the unreadable revision for background suppression.
    await indexer.refresh()
    await indexer.waitForIdle()
    // A later gated request must still admit the root on its manifest.
    await indexer.ensureIndexed("/worktrees/aggregate-no-revision")
    expect(calls).toHaveLength(1)

    // If the manifest disappears, a gated request must recreate it instead of
    // throwing on the latch.
    manifestPresent = false
    await indexer.ensureIndexed("/worktrees/aggregate-no-revision")
    expect(calls).toHaveLength(2)
    expect(manifestPresent).toBe(true)

    // A manifest removed inside the bare-repository probe must not be accepted
    // by the earlier check; the gated path recreates it.
    dropManifestDuringBareProbe = true
    await indexer.ensureIndexed("/worktrees/aggregate-no-revision")
    expect(calls).toHaveLength(3)
    expect(manifestPresent).toBe(true)

    // The background scan can repair an authorized aggregate's missing manifest
    // even while the unreadable-revision latch is set.
    manifestPresent = false
    await indexer.refresh()
    await indexer.waitForIdle()
    expect(calls).toHaveLength(4)
    expect(manifestPresent).toBe(true)

    // An index task that starts while the post-probe manifest read is awaiting
    // must keep the shortcut from returning readiness early.
    startDuringRecheck = true
    const outer = indexer.ensureIndexed("/worktrees/aggregate-no-revision")
    await innerStarted
    let outerSettled = false
    void outer.then(() => { outerSettled = true }, () => { outerSettled = true })
    await Promise.resolve()
    expect(outerSettled).toBe(false)
    releaseInner?.()
    await outer
    expect(calls).toHaveLength(5)

    // A latched aggregate that becomes a bare repository must not pass the
    // manifest shortcut; eligibility is checked before readiness.
    bareRepository = true
    await expect(indexer.ensureIndexed("/worktrees/aggregate-no-revision")).rejects.toMatchObject({
      code: "ZVEC_ROOT_NOT_AUTHORIZED",
    })

    expect(saved).toEqual([])
    indexer.dispose()
  })

  test("rebuilds when the sidecar entry is a self-referencing symlink", async () => {
    const fixture = await mkdtemp(path.join(tmpdir(), "engram-zvec-loop-provenance-"))
    try {
      await mkdir(path.join(fixture, ".zvec-grep"), { recursive: true })
      const sidecar = path.join(fixture, ".zvec-grep", "engram-git-provenance.json")
      await symlink(sidecar, sidecar)
      const revision: ZvecGitRevision = { branch: "main", commit: "c1", tree: "T1", dirty: false }
      const calls: Array<{ directory: string; rebuild: boolean }> = []
      const indexer = createWorktreeIndexer({
        projectID: "project-service-api",
        canonicalDirectory: "/repos/service-api",
        listWorktrees: async () => [{ directory: fixture }],
        hasManifest: async () => true,
        getRevision: async () => revision,
        runIndex: async (directory, rebuild) => calls.push({ directory, rebuild }),
        log: () => {},
      })

      await indexer.ensureIndexed(fixture)

      expect(calls.map((call) => call.rebuild)).toEqual([true])
      indexer.dispose()
    } finally {
      await rm(fixture, { recursive: true, force: true })
    }
  })

  test("rebuilds when the sidecar entry is a dangling symlink", async () => {
    // A dangling link is a directory entry that exists but cannot be read.
    // Rebuilding is the safe direction: the index cannot be tied to a revision.
    const fixture = await mkdtemp(path.join(tmpdir(), "engram-zvec-dangling-provenance-"))
    try {
      await mkdir(path.join(fixture, ".zvec-grep"), { recursive: true })
      const sidecar = path.join(fixture, ".zvec-grep", "engram-git-provenance.json")
      await symlink(path.join(fixture, "missing-target"), sidecar)
      const revision: ZvecGitRevision = { branch: "main", commit: "c1", tree: "T1", dirty: false }
      const calls: Array<{ directory: string; rebuild: boolean }> = []
      const indexer = createWorktreeIndexer({
        projectID: "project-service-api",
        canonicalDirectory: "/repos/service-api",
        listWorktrees: async () => [{ directory: fixture }],
        hasManifest: async () => true,
        getRevision: async () => revision,
        runIndex: async (directory, rebuild) => calls.push({ directory, rebuild }),
        log: () => {},
      })

      await indexer.ensureIndexed(fixture)

      expect(calls.map((call) => call.rebuild)).toEqual([true])
      indexer.dispose()
    } finally {
      await rm(fixture, { recursive: true, force: true })
    }
  })

  test("rebuilds when the sidecar is marked unverified", async () => {
    const revision: ZvecGitRevision = { branch: "main", commit: "c1", tree: "T1", dirty: false }
    const calls: Array<{ directory: string; rebuild: boolean }> = []
    const indexer = createWorktreeIndexer({
      projectID: "project-service-api",
      canonicalDirectory: "/repos/service-api",
      listWorktrees: async () => [{ directory: "/worktrees/unverified" }],
      hasManifest: async () => true,
      getRevision: async () => revision,
      readProvenance: async () => ({
        version: 2,
        root: "/worktrees/unverified",
        branch: "main",
        commit: "c1",
        tree: "T1",
        dirty: false,
        pending: true,
      }),
      runIndex: async (directory, rebuild) => calls.push({ directory, rebuild }),
      writeProvenance: async () => {},
      log: () => {},
    })

    await indexer.refresh()
    await indexer.waitForIdle()

    expect(calls.map((call) => call.rebuild)).toEqual([true])
    indexer.dispose()
  })

  test("keeps the recovery obligation when the follow-up rebuild fails", async () => {
    const revisions: ZvecGitRevision[] = [
      { branch: "main", commit: "c1", tree: "T1", dirty: true, digest: "D1" },
      { branch: "main", commit: "c1", tree: "T1", dirty: true, digest: "D1" },
      { branch: "main", commit: "c2", tree: "T1", dirty: true, digest: "D2" },
      { branch: "main", commit: "c2", tree: "T1", dirty: true, digest: "D2" },
      { branch: "main", commit: "c2", tree: "T1", dirty: true, digest: "D2" },
    ]
    const calls: Array<{ directory: string; rebuild: boolean }> = []
    let getRevisionCall = 0
    const indexer = createWorktreeIndexer({
      projectID: "project-service-api",
      canonicalDirectory: "/repos/service-api",
      listWorktrees: async () => [{ directory: "/worktrees/recovery-retained" }],
      hasManifest: async () => true,
      getRevision: async () => revisions[Math.min(getRevisionCall++, revisions.length - 1)],
      readProvenance: async () => ({
        version: 2,
        root: "/worktrees/recovery-retained",
        branch: "main",
        commit: "c0",
        tree: "T1",
        dirty: true,
      }),
      runIndex: async (directory, rebuild) => {
        calls.push({ directory, rebuild })
        if (calls.length === 2) throw new Error("index failed")
      },
      writeProvenance: async () => {},
      log: () => {},
    })

    await indexer.refresh()
    await indexer.waitForIdle()
    await indexer.refresh()
    await indexer.waitForIdle()

    expect(calls.map((call) => call.rebuild)).toEqual([false, true, true])
    indexer.dispose()
  })

  test("rebuilds when the sidecar directory cannot be resolved", async () => {
    const fixture = await mkdtemp(path.join(tmpdir(), "engram-zvec-dangling-dir-"))
    try {
      // `.zvec-grep` is a dangling link: the sidecar path cannot resolve even
      // though the manifest was readable, so the pair is unverified.
      await symlink(path.join(fixture, "missing-zvec-dir"), path.join(fixture, ".zvec-grep"))
      const revision: ZvecGitRevision = { branch: "main", commit: "c1", tree: "T1", dirty: false }
      const calls: Array<{ directory: string; rebuild: boolean }> = []
      const indexer = createWorktreeIndexer({
        projectID: "project-service-api",
        canonicalDirectory: "/repos/service-api",
        listWorktrees: async () => [{ directory: fixture }],
        hasManifest: async () => true,
        getRevision: async () => revision,
        runIndex: async (directory, rebuild) => calls.push({ directory, rebuild }),
        log: () => {},
      })

      await expect(indexer.ensureIndexed(fixture)).rejects.toMatchObject({
        code: "ZVEC_FRESHNESS_UNPROVEN",
      })

      expect(calls.map((call) => call.rebuild)).toEqual([true])
      indexer.dispose()
    } finally {
      await rm(fixture, { recursive: true, force: true })
    }
  })

  test("keeps the commit comparison for a clean sidecar without a tree", async () => {
    const revision: ZvecGitRevision = {
      branch: "main",
      commit: "same-commit",
      tree: "same-tree",
      dirty: false,
    }
    const previous: ZvecIndexProvenance = {
      version: 2,
      root: "/worktrees/legacy-idle",
      branch: "main",
      commit: "same-commit",
      dirty: false,
    }
    const calls: Array<{ directory: string; rebuild: boolean }> = []
    const saved: ZvecIndexProvenance[] = []
    const indexer = createWorktreeIndexer({
      projectID: "project-service-api",
      canonicalDirectory: "/repos/service-api",
      listWorktrees: async () => [{ directory: "/worktrees/legacy-idle" }],
      hasManifest: async () => true,
      getRevision: async () => revision,
      readProvenance: async () => previous,
      writeProvenance: async (directory, value) => saved.push({ version: 2, root: directory, ...value }),
      runIndex: async (directory, rebuild) => calls.push({ directory, rebuild }),
      log: () => {},
    })

    await indexer.refresh()
    await indexer.waitForIdle()

    expect(calls).toEqual([])
    expect(saved).toEqual([])
    indexer.dispose()
  })

  test("does not index a clean branch switch that keeps the tree", async () => {
    const revision: ZvecGitRevision = {
      branch: "feature/next",
      commit: "rebased-commit",
      tree: "same-tree",
      dirty: false,
    }
    const previous: ZvecIndexProvenance = {
      version: 2,
      root: "/worktrees/branch-switch",
      branch: "main",
      commit: "original-commit",
      tree: "same-tree",
      dirty: false,
    }
    const calls: Array<{ directory: string; rebuild: boolean }> = []
    const indexer = createWorktreeIndexer({
      projectID: "project-service-api",
      canonicalDirectory: "/repos/service-api",
      listWorktrees: async () => [{ directory: "/worktrees/branch-switch" }],
      hasManifest: async () => true,
      getRevision: async () => revision,
      readProvenance: async () => previous,
      writeProvenance: async () => {},
      runIndex: async (directory, rebuild) => calls.push({ directory, rebuild }),
      log: () => {},
    })

    await indexer.refresh()
    await indexer.waitForIdle()

    expect(calls).toEqual([])
    indexer.dispose()
  })

  test("writes provenance without a tree when the post-build read has none", async () => {
    // A transient `HEAD^{tree}` failure with an unchanged commit: the sidecar is
    // saved as read rather than carrying the pre-build tree forward.
    const revisions: ZvecGitRevision[] = [
      { branch: "main", commit: "c1", tree: "T", dirty: false },
      { branch: "main", commit: "c1", tree: "T", dirty: false },
      { branch: "main", commit: "c1", dirty: false },
    ]
    const previous: ZvecIndexProvenance = {
      version: 2,
      root: "/worktrees/tree-loss",
      branch: "main",
      commit: "c0",
      tree: "T0",
      dirty: false,
    }
    const saved: ZvecIndexProvenance[] = []
    let getRevisionCall = 0
    const indexer = createWorktreeIndexer({
      projectID: "project-service-api",
      canonicalDirectory: "/repos/service-api",
      listWorktrees: async () => [{ directory: "/worktrees/tree-loss" }],
      hasManifest: async () => true,
      getRevision: async () => revisions[Math.min(getRevisionCall++, revisions.length - 1)],
      readProvenance: async () => previous,
      writeProvenance: async (directory, revision, pending) =>
        saved.push({ version: 2, root: directory, ...revision, ...(pending ? { pending: true } : {}) }),
      runIndex: async () => {},
      log: () => {},
    })

    await indexer.refresh()
    await indexer.waitForIdle()

    expect(saved).toEqual([
      { version: 2, root: "/worktrees/tree-loss", branch: "main", commit: "c1", dirty: false },
    ])
    expect(getRevisionCall).toBe(3)
    indexer.dispose()
  })

  test("indexes the delta and records provenance when a manifest has no sidecar", async () => {
    const fixture = await mkdtemp(path.join(tmpdir(), "engram-zvec-missing-provenance-"))
    try {
      await mkdir(path.join(fixture, ".zvec-grep"), { recursive: true })
      const revision: ZvecGitRevision = { branch: "main", commit: "c1", tree: "T1", dirty: false }
      const calls: Array<{ directory: string; rebuild: boolean }> = []
      const indexer = createWorktreeIndexer({
        projectID: "project-service-api",
        canonicalDirectory: "/repos/service-api",
        listWorktrees: async () => [{ directory: fixture }],
        hasManifest: async () => true,
        getRevision: async () => revision,
        runIndex: async (directory, rebuild) => calls.push({ directory, rebuild }),
        log: () => {},
      })

      await indexer.ensureIndexed(fixture)

      expect(calls.map((call) => call.rebuild)).toEqual([false])
      const written = JSON.parse(
        await readFile(path.join(fixture, ".zvec-grep", "engram-git-provenance.json"), "utf8"),
      )
      expect(written).toMatchObject({ version: 2, commit: "c1", tree: "T1" })
      indexer.dispose()
    } finally {
      await rm(fixture, { recursive: true, force: true })
    }
  })

  test("treats an unreadable manifest entry as absent instead of throwing", async () => {
    const fixture = await mkdtemp(path.join(tmpdir(), "engram-zvec-manifest-entry-"))
    const manifest = path.join(fixture, ".zvec-grep", "manifest.json")
    try {
      await mkdir(path.join(fixture, ".zvec-grep"), { recursive: true })
      expect(await hasZvecManifest(fixture)).toBe(false)
      await symlink(manifest, manifest)
      expect(await hasZvecManifest(fixture)).toBe(false)
      await rm(manifest, { force: true })
      await symlink(path.join(fixture, "missing"), manifest)
      expect(await hasZvecManifest(fixture)).toBe(false)
      await rm(manifest, { force: true })
      await mkdir(manifest)
      expect(await hasZvecManifest(fixture)).toBe(false)
      await rm(manifest, { recursive: true, force: true })
      await writeFile(path.join(fixture, "real-manifest.json"), "{}\n")
      await symlink(path.join(fixture, "real-manifest.json"), manifest)
      expect(await hasZvecManifest(fixture)).toBe(false)
      await rm(manifest, { force: true })
      await writeFile(manifest, "{}\n")
      expect(await hasZvecManifest(fixture)).toBe(true)

      // A self-referencing `.zvec-grep` parent must be classified as absent,
      // not thrown as ELOOP out of decideIndex.
      await rm(path.join(fixture, ".zvec-grep"), { recursive: true, force: true })
      await symlink(".zvec-grep", path.join(fixture, ".zvec-grep"))
      expect(await hasZvecManifest(fixture)).toBe(false)
    } finally {
      await rm(fixture, { recursive: true, force: true })
    }
  })

  test("indexes instead of failing readiness when the manifest entry is a self-referencing symlink", async () => {
    const fixture = await mkdtemp(path.join(tmpdir(), "engram-zvec-manifest-loop-"))
    const manifest = path.join(fixture, ".zvec-grep", "manifest.json")
    try {
      await mkdir(path.join(fixture, ".zvec-grep"), { recursive: true })
      await symlink(manifest, manifest)
      const revision: ZvecGitRevision = { branch: "main", commit: "c1", tree: "T1", dirty: false }
      const calls: Array<{ directory: string; rebuild: boolean }> = []
      const indexer = createWorktreeIndexer({
        projectID: "project-service-api",
        canonicalDirectory: "/repos/service-api",
        listWorktrees: async () => [{ directory: fixture }],
        getRevision: async () => revision,
        runIndex: async (directory, rebuild) => {
          calls.push({ directory, rebuild })
          await rm(manifest, { force: true })
          await writeFile(manifest, "{}\n")
        },
        log: () => {},
      })

      await indexer.ensureIndexed(fixture)

      expect(calls.map((call) => call.rebuild)).toEqual([false])
      indexer.dispose()
    } finally {
      await rm(fixture, { recursive: true, force: true })
    }
  })

  test("changes the dirty digest when a tracked file's unstaged content changes", async () => {
    const fixture = await mkdtemp(path.join(tmpdir(), "engram-zvec-dirty-digest-"))
    const checkout = path.join(fixture, "checkout")
    try {
      await initializeGitRepository(checkout)
      await writeFile(path.join(checkout, "README.md"), "first edit\n")
      const first = await getZvecGitRevision(checkout)
      await writeFile(path.join(checkout, "README.md"), "second edit\n")
      const second = await getZvecGitRevision(checkout)

      expect(first?.dirty).toBe(true)
      expect(first?.digest).toBeString()
      expect(second?.digest).toBeString()
      expect(second?.digest).not.toBe(first?.digest)
    } finally {
      await rm(fixture, { recursive: true, force: true })
    }
  })

  test("changes the dirty digest when an untracked file's content changes", async () => {
    const fixture = await mkdtemp(path.join(tmpdir(), "engram-zvec-untracked-digest-"))
    const checkout = path.join(fixture, "checkout")
    try {
      await initializeGitRepository(checkout)
      await writeFile(path.join(checkout, "notes.txt"), "alpha\n")
      const first = await getZvecGitRevision(checkout)
      await writeFile(path.join(checkout, "notes.txt"), "beta\n")
      const second = await getZvecGitRevision(checkout)

      expect(first?.dirty).toBe(true)
      expect(second?.digest).not.toBe(first?.digest)
    } finally {
      await rm(fixture, { recursive: true, force: true })
    }
  })

  test("keeps the dirty digest stable when only the index directory changes", async () => {
    const fixture = await mkdtemp(path.join(tmpdir(), "engram-zvec-index-digest-"))
    const checkout = path.join(fixture, "checkout")
    try {
      await initializeGitRepository(checkout)
      await writeFile(path.join(checkout, "notes.txt"), "alpha\n")
      const before = await getZvecGitRevision(checkout)
      await mkdir(path.join(checkout, ".zvec-grep"), { recursive: true })
      await writeFile(path.join(checkout, ".zvec-grep", "manifest.json"), "{}\n")
      await writeFile(path.join(checkout, ".zvec-grep", "engram-git-provenance.json"), "{}\n")
      const after = await getZvecGitRevision(checkout)

      expect(after?.digest).toBe(before?.digest)
    } finally {
      await rm(fixture, { recursive: true, force: true })
    }
  })

  test("digests symlinks by target and classifies a FIFO without blocking", async () => {
    const fixture = await mkdtemp(path.join(tmpdir(), "engram-zvec-entry-digest-"))
    const checkout = path.join(fixture, "checkout")
    try {
      await initializeGitRepository(checkout)
      const outside = path.join(fixture, "outside.txt")
      await writeFile(outside, "outside\n")
      await symlink(outside, path.join(checkout, "link.txt"))
      const linked = await getZvecGitRevision(checkout)
      expect(linked?.digest).toBeString()
      // Changing the link target's content must not change the digest: the
      // target is outside the workspace and is never followed.
      await writeFile(outside, "outside changed\n")
      const linkedAfter = await getZvecGitRevision(checkout)
      expect(linkedAfter?.digest).toBe(linked?.digest)
      // A tracked regular file replaced by a FIFO must be classified without
      // blocking on open and without reading bytes. Git omits an untracked FIFO,
      // so make it tracked first.
      await writeFile(path.join(checkout, "pipe"), "regular\n")
      runGit(checkout, ["add", "pipe"])
      runGit(checkout, ["commit", "-m", "track pipe"])
      await writeFile(path.join(checkout, "README.md"), "dirty\n")
      const regular = await getZvecGitRevision(checkout)
      await rm(path.join(checkout, "pipe"), { force: true })
      execFileSync("mkfifo", [path.join(checkout, "pipe")])
      const withFifo = await getZvecGitRevision(checkout)
      expect(withFifo?.digest).not.toBe(regular?.digest)
      const withFifoAgain = await getZvecGitRevision(checkout)
      expect(withFifoAgain?.digest).toBe(withFifo?.digest)
    } finally {
      await rm(fixture, { recursive: true, force: true })
    }
  })

  test.skipIf(process.getuid?.() === 0)("keeps metadata for an unreadable file when the environment enforces it", async () => {
    const fixture = await mkdtemp(path.join(tmpdir(), "engram-zvec-unreadable-digest-"))
    const checkout = path.join(fixture, "checkout")
    const unreadable = path.join(checkout, "restricted.txt")
    try {
      await initializeGitRepository(checkout)
      await writeFile(unreadable, "secret\n")
      await chmod(unreadable, 0o000)
      // Mode 000 is not a guarantee under CAP_DAC_OVERRIDE. Fail visibly rather
      // than passing without exercising the metadata fallback.
      let enforceable = false
      try {
        await readFile(unreadable)
      } catch {
        enforceable = true
      }
      if (!enforceable) {
        throw new Error("environment can read a mode-000 fixture; cannot assert the unreadable metadata fallback")
      }
      const restricted = await getZvecGitRevision(checkout)
      expect(restricted?.digest).toBeString()
      expect(restricted?.dirty).toBe(true)
      await utimes(unreadable, new Date(1_000), new Date(2_000))
      const retimed = await getZvecGitRevision(checkout)
      expect(retimed?.digest).not.toBe(restricted?.digest)
    } finally {
      await chmod(unreadable, 0o600).catch(() => {})
      await rm(fixture, { recursive: true, force: true })
    }
  })

  test("keeps both sides of a tracked rename in the dirty digest", async () => {
    const fixture = await mkdtemp(path.join(tmpdir(), "engram-zvec-rename-digest-"))
    const checkout = path.join(fixture, "checkout")
    try {
      await initializeGitRepository(checkout)
      await writeFile(path.join(checkout, "old.ts"), "same bytes\n")
      runGit(checkout, ["add", "old.ts"])
      runGit(checkout, ["commit", "-m", "add old"])
      runGit(checkout, ["mv", "old.ts", "new.ts"])
      const renamed = await getZvecGitRevision(checkout)

      // Restoring the source with its original bytes is invisible to a
      // rename-collapsed name list; it must still change the digest.
      await writeFile(path.join(checkout, "old.ts"), "same bytes\n")
      runGit(checkout, ["add", "old.ts"])
      const restored = await getZvecGitRevision(checkout)

      expect(renamed?.digest).toBeString()
      expect(restored?.digest).not.toBe(renamed?.digest)
    } finally {
      await rm(fixture, { recursive: true, force: true })
    }
  })

  test("re-indexes a dirty checkout whose commit changed when tree ids are unavailable", async () => {
    const revision: ZvecGitRevision = {
      branch: "main",
      commit: "next-commit",
      dirty: true,
      digest: "D",
    }
    const previous: ZvecIndexProvenance = {
      version: 2,
      root: "/worktrees/dirty-no-tree",
      branch: "main",
      commit: "previous-commit",
      dirty: true,
      digest: "D",
    }
    const calls: Array<{ directory: string; rebuild: boolean }> = []
    const indexer = createWorktreeIndexer({
      projectID: "project-service-api",
      canonicalDirectory: "/repos/service-api",
      listWorktrees: async () => [{ directory: "/worktrees/dirty-no-tree" }],
      hasManifest: async () => true,
      getRevision: async () => revision,
      readProvenance: async () => previous,
      writeProvenance: async () => {},
      runIndex: async (directory, rebuild) => calls.push({ directory, rebuild }),
      log: () => {},
    })

    await indexer.refresh()
    await indexer.waitForIdle()

    expect(calls).toEqual([{ directory: "/worktrees/dirty-no-tree", rebuild: false }])
    indexer.dispose()
  })

  test("does not follow an ancestor symlink out of the checkout when digesting", async () => {
    const fixture = await mkdtemp(path.join(tmpdir(), "engram-zvec-ancestor-link-"))
    const checkout = path.join(fixture, "checkout")
    const external = path.join(fixture, "external")
    try {
      await initializeGitRepository(checkout)
      await mkdir(path.join(checkout, "dir"))
      await writeFile(path.join(checkout, "dir", "a.txt"), "inside\n")
      runGit(checkout, ["add", "dir/a.txt"])
      runGit(checkout, ["commit", "-m", "add dir file"])
      await rm(path.join(checkout, "dir"), { recursive: true, force: true })
      await mkdir(external)
      const externalA = path.join(fixture, "external-a.txt")
      const externalB = path.join(fixture, "external-b.txt")
      await writeFile(externalA, "a".repeat(1_048_577))
      await writeFile(externalB, "b".repeat(1_048_577))
      // The leaf is itself a symlink under the external ancestor. Retargeting it
      // changes only the link string; the digest must not contain it.
      await symlink(externalA, path.join(external, "a.txt"))
      await symlink(external, path.join(checkout, "dir"))

      const before = await getZvecGitRevision(checkout)
      await rm(path.join(external, "a.txt"), { force: true })
      await symlink(externalB, path.join(external, "a.txt"))
      const after = await getZvecGitRevision(checkout)

      expect(before?.dirty).toBe(true)
      expect(after?.digest).toBe(before?.digest)
    } finally {
      await rm(fixture, { recursive: true, force: true })
    }
  })

  test("digests unstaged edits when a tracked file is named HEAD", async () => {
    const fixture = await mkdtemp(path.join(tmpdir(), "engram-zvec-head-file-"))
    const checkout = path.join(fixture, "checkout")
    try {
      await initializeGitRepository(checkout)
      await writeFile(path.join(checkout, "HEAD"), "revision\n")
      runGit(checkout, ["add", "HEAD"])
      runGit(checkout, ["commit", "-m", "add HEAD file"])
      await writeFile(path.join(checkout, "README.md"), "first edit\n")
      const first = await getZvecGitRevision(checkout)
      await writeFile(path.join(checkout, "README.md"), "second edit\n")
      const second = await getZvecGitRevision(checkout)

      expect(first?.digest).toBeString()
      expect(second?.digest).not.toBe(first?.digest)
    } finally {
      await rm(fixture, { recursive: true, force: true })
    }
  })

  test("settles the background but rejects gated readiness when a dirty digest is unproven", async () => {
    const revision: ZvecGitRevision = { branch: "main", commit: "c1", tree: "T1", dirty: true }
    const calls: Array<{ directory: string; rebuild: boolean }> = []
    const indexer = createWorktreeIndexer({
      projectID: "project-service-api",
      canonicalDirectory: "/repos/service-api",
      allowedRoots: ["/worktrees/no-digest"],
      listWorktrees: async () => [{ directory: "/worktrees/no-digest" }],
      hasManifest: async () => true,
      getRevision: async () => revision,
      readProvenance: async (directory) => ({ version: 2, root: directory, ...revision }),
      writeProvenance: async () => {},
      runIndex: async (directory, rebuild) => calls.push({ directory, rebuild }),
      log: () => {},
    })

    await indexer.refresh()
    await indexer.waitForIdle()
    expect(calls).toEqual([])
    await expect(indexer.ensureIndexed("/worktrees/no-digest")).rejects.toMatchObject({
      code: "ZVEC_FRESHNESS_UNPROVEN",
    })
    indexer.dispose()
  })

  test("digests edits from a workspace root below the Git top level", async () => {
    const fixture = await mkdtemp(path.join(tmpdir(), "engram-zvec-nested-root-"))
    const checkout = path.join(fixture, "checkout")
    const workspace = path.join(checkout, "sub")
    try {
      await initializeGitRepository(checkout)
      await mkdir(workspace)
      await writeFile(path.join(workspace, "a.txt"), "base\n")
      await writeFile(path.join(checkout, "top.txt"), "top\n")
      runGit(checkout, ["add", "sub/a.txt", "top.txt"])
      runGit(checkout, ["commit", "-m", "nested"])
      await writeFile(path.join(workspace, "a.txt"), "first edit\n")
      const first = await getZvecGitRevision(workspace)
      await writeFile(path.join(workspace, "a.txt"), "second edit\n")
      const second = await getZvecGitRevision(workspace)
      await writeFile(path.join(checkout, "top.txt"), "top changed\n")
      const outside = await getZvecGitRevision(workspace)

      expect(first?.dirty).toBe(true)
      expect(second?.digest).not.toBe(first?.digest)
      expect(outside?.digest).toBe(second?.digest)
    } finally {
      await rm(fixture, { recursive: true, force: true })
    }
  })

  test("changes the dirty digest for a mode-only tracked change", async () => {
    const fixture = await mkdtemp(path.join(tmpdir(), "engram-zvec-mode-digest-"))
    const checkout = path.join(fixture, "checkout")
    try {
      await initializeGitRepository(checkout)
      const before = await getZvecGitRevision(checkout)
      await chmod(path.join(checkout, "README.md"), 0o755)
      const after = await getZvecGitRevision(checkout)

      expect(after?.dirty).toBe(true)
      expect(after?.digest).not.toBe(before?.digest)
    } finally {
      await rm(fixture, { recursive: true, force: true })
    }
  })

  test("re-indexes when the dirty content digest changes and stays idle when it does not", async () => {
    const revision: ZvecGitRevision = {
      branch: "main",
      commit: "same-commit",
      tree: "same-tree",
      dirty: true,
      digest: "D2",
    }
    const previous: ZvecIndexProvenance = {
      version: 2,
      root: "/worktrees/digest-changed",
      branch: "main",
      commit: "same-commit",
      tree: "same-tree",
      dirty: true,
      digest: "D1",
    }
    const calls: Array<{ directory: string; rebuild: boolean }> = []
    const indexer = createWorktreeIndexer({
      projectID: "project-service-api",
      canonicalDirectory: "/repos/service-api",
      listWorktrees: async () => [{ directory: "/worktrees/digest-changed" }],
      hasManifest: async () => true,
      getRevision: async () => revision,
      readProvenance: async () => previous,
      writeProvenance: async () => {},
      runIndex: async (directory, rebuild) => calls.push({ directory, rebuild }),
      log: () => {},
    })

    await indexer.refresh()
    await indexer.waitForIdle()

    expect(calls).toEqual([{ directory: "/worktrees/digest-changed", rebuild: false }])
    indexer.dispose()
  })

  test("upgrades a legacy dirty sidecar with one delta pass and then compares digests", async () => {
    const revision: ZvecGitRevision = {
      branch: "main",
      commit: "same-commit",
      tree: "same-tree",
      dirty: true,
      digest: "D2",
    }
    let current: ZvecIndexProvenance | undefined = {
      version: 2,
      root: "/worktrees/legacy-dirty",
      branch: "main",
      commit: "same-commit",
      tree: "same-tree",
      dirty: true,
    }
    const calls: Array<{ directory: string; rebuild: boolean }> = []
    const indexer = createWorktreeIndexer({
      projectID: "project-service-api",
      canonicalDirectory: "/repos/service-api",
      listWorktrees: async () => [{ directory: "/worktrees/legacy-dirty" }],
      hasManifest: async () => true,
      getRevision: async () => revision,
      readProvenance: async () => current,
      writeProvenance: async (directory, value) => {
        current = { version: 2, root: directory, ...value }
      },
      runIndex: async (directory, rebuild) => calls.push({ directory, rebuild }),
      log: () => {},
    })

    await indexer.refresh()
    await indexer.waitForIdle()
    await indexer.refresh()
    await indexer.waitForIdle()

    expect(calls).toEqual([{ directory: "/worktrees/legacy-dirty", rebuild: false }])
    expect(current).toMatchObject({ digest: "D2" })
    indexer.dispose()
  })

  test("stops background re-indexing an empty checkout until a revision appears", async () => {
    const fixture = await mkdtemp(path.join(tmpdir(), "engram-zvec-empty-checkout-"))
    try {
      runGit(fixture, ["init"])
      const logs: string[] = []
      let calls = 0
      const indexer = createWorktreeIndexer({
        projectID: "project-service-api",
        canonicalDirectory: path.join(fixture, "canonical"),
        allowedRoots: [fixture],
        listWorktrees: async () => [{ directory: fixture }],
        runIndex: async () => {
          calls += 1
          await mkdir(path.join(fixture, ".zvec-grep"), { recursive: true })
          await writeFile(path.join(fixture, ".zvec-grep", "manifest.json"), "{}\n")
        },
        log: (message) => logs.push(message),
      })

      await indexer.refresh()
      await indexer.waitForIdle()
      expect(calls).toBe(1)
      expect(logs).toContain(`starting zg index for worktree ${await realpath(fixture)} (missing-manifest)`)
      expect(logs.some((message) => message.includes("pausing background reindex"))).toBe(true)

      await indexer.refresh()
      await indexer.waitForIdle()
      await indexer.handleEvent({ type: "worktree.updated", data: { projectID: "project-service-api" } })
      await indexer.waitForIdle()
      expect(calls).toBe(1)

      // A gated prompt still fails closed, but without paying another full index.
      await expect(indexer.ensureIndexed(fixture)).rejects.toMatchObject({
        code: "ZVEC_FRESHNESS_UNPROVEN",
      })
      expect(calls).toBe(1)

      await writeFile(path.join(fixture, "README.md"), "fixture\n")
      runGit(fixture, ["config", "user.email", "engram-tests@example.com"])
      runGit(fixture, ["config", "user.name", "Engram Tests"])
      runGit(fixture, ["add", "README.md"])
      runGit(fixture, ["commit", "-m", "fixture"])

      await indexer.refresh()
      await indexer.waitForIdle()
      expect(calls).toBe(2)
      indexer.dispose()
    } finally {
      await rm(fixture, { recursive: true, force: true })
    }
  })

  test("bounds background follow-ups and waits for a moving checkout to settle", async () => {
    let revisionCount = 0
    let settled: ZvecGitRevision | undefined
    const nextRevision = (): ZvecGitRevision => {
      revisionCount += 1
      return { branch: "main", commit: `c${revisionCount}`, tree: `T${revisionCount}`, dirty: false }
    }
    let current: ZvecIndexProvenance | undefined
    let manifestPresent = true
    const calls: Array<{ directory: string; rebuild: boolean }> = []
    const logs: string[] = []
    const indexer = createWorktreeIndexer({
      projectID: "project-service-api",
      canonicalDirectory: "/repos/service-api",
      listWorktrees: async () => [{ directory: "/worktrees/moving" }],
      hasManifest: async () => manifestPresent,
      getRevision: async () => settled ?? nextRevision(),
      readProvenance: async () => current,
      writeProvenance: async (directory, revision, pending) => {
        current = { version: 2, root: directory, ...revision, ...(pending ? { pending: true } : {}) }
      },
      runIndex: async (directory, rebuild) => calls.push({ directory, rebuild }),
      log: (message) => logs.push(message),
    })

    await indexer.refresh()
    await indexer.waitForIdle()
    // One initial pass plus MAX_FOLLOW_UP_REBUILDS follow-ups.
    expect(calls).toHaveLength(4)
    expect(logs.some((message) => message.includes("than 3 times"))).toBe(true)

    // A checkout still moving on every event is not re-indexed at event cadence.
    for (let event = 0; event < 4; event += 1) {
      await indexer.handleEvent({ type: "worktree.updated", data: { projectID: "project-service-api" } })
      await indexer.waitForIdle()
    }
    expect(calls).toHaveLength(4)

    // Two agreeing observations release the latch and grant one rebuild.
    settled = { branch: "main", commit: "settled", tree: "settled-tree", dirty: false }
    await indexer.refresh()
    await indexer.waitForIdle()
    expect(calls).toHaveLength(4)
    await indexer.refresh()
    await indexer.waitForIdle()
    expect(calls).toHaveLength(5)
    await indexer.refresh()
    await indexer.waitForIdle()
    expect(calls).toHaveLength(5)

    // Releasing the latch also resets the budget: a new mid-build move gets
    // MAX_FOLLOW_UP_REBUILDS again instead of inheriting the exhausted counter.
    settled = undefined
    await indexer.refresh()
    await indexer.waitForIdle()
    expect(calls).toHaveLength(9)

    // An unsettled root whose manifest disappeared still reads Git: two
    // agreeing observations release the latch so the missing manifest can be
    // recreated by the background path.
    manifestPresent = false
    settled = { branch: "main", commit: "settled-again", tree: "settled-tree-2", dirty: false }
    await indexer.refresh()
    await indexer.waitForIdle()
    expect(calls).toHaveLength(9)
    await indexer.refresh()
    await indexer.waitForIdle()
    expect(calls).toHaveLength(10)
    indexer.dispose()
  })

  test("upgrades a queued index to one rebuild instead of running a delta and a rebuild", async () => {
    let releaseHead: (() => void) | undefined
    let signalHeadStarted: (() => void) | undefined
    const headStarted = new Promise<void>((resolve) => {
      signalHeadStarted = resolve
    })
    let headBlocked = false
    let queuedManifest = true
    let queuedReads = 0
    const queuedCalls: Array<{ directory: string; rebuild: boolean }> = []
    const indexer = createWorktreeIndexer({
      projectID: "project-service-api",
      canonicalDirectory: "/repos/service-api",
      listWorktrees: async () => [
        { directory: "/worktrees/queue-head" },
        { directory: "/worktrees/queued-rebuild" },
      ],
      hasManifest: async (directory) => directory === "/worktrees/queue-head"
        ? false
        : directory === "/worktrees/queued-rebuild" ? queuedManifest : true,
      getRevision: async () => ({ branch: "main", commit: "same", tree: "T", dirty: false }),
      readProvenance: async (directory) => {
        if (directory !== "/worktrees/queued-rebuild") {
          return { version: 2, root: directory, branch: "main", commit: "same", tree: "T", dirty: false }
        }
        queuedReads += 1
        if (queuedReads === 1) return undefined
        if (queuedReads === 2) {
          return { version: 2, root: directory, branch: "main", commit: "same", tree: "T", dirty: false, pending: true }
        }
        // The queued task itself must see a delta decision; otherwise it would
        // rebuild even if the queued upgrade were dropped.
        return { version: 2, root: directory, branch: "main", commit: "stale", tree: "T", dirty: false }
      },
      writeProvenance: async () => {},
      runIndex: async (directory, rebuild) => {
        if (directory === "/worktrees/queue-head") {
          if (!headBlocked) {
            headBlocked = true
            await new Promise<void>((resolve) => {
              releaseHead = resolve
              signalHeadStarted?.()
            })
          }
          return
        }
        queuedCalls.push({ directory, rebuild })
      },
      log: () => {},
    })

    await indexer.refresh()
    await headStarted
    // The queued root now requests a rebuild while it is still behind the head.
    await indexer.refresh()
    releaseHead?.()
    await indexer.waitForIdle()

    expect(queuedCalls).toEqual([{ directory: "/worktrees/queued-rebuild", rebuild: true }])

    // A later delta must not inherit the earlier forced rebuild.
    queuedManifest = false
    await indexer.refresh()
    await indexer.waitForIdle()
    expect(queuedCalls).toEqual([
      { directory: "/worktrees/queued-rebuild", rebuild: true },
      { directory: "/worktrees/queued-rebuild", rebuild: false },
    ])
    indexer.dispose()
  })

  test("detects a mid-build dirty edit through the content digest", async () => {
    const revisions: ZvecGitRevision[] = [
      { branch: "main", commit: "c1", tree: "T", dirty: true, digest: "D1" },
      { branch: "main", commit: "c1", tree: "T", dirty: true, digest: "D1" },
      { branch: "main", commit: "c1", tree: "T", dirty: true, digest: "D2" },
      { branch: "main", commit: "c1", tree: "T", dirty: true, digest: "D2" },
      { branch: "main", commit: "c1", tree: "T", dirty: true, digest: "D2" },
    ]
    const previous: ZvecIndexProvenance = {
      version: 2,
      root: "/worktrees/mid-build-edit",
      branch: "main",
      commit: "c0",
      tree: "T",
      dirty: true,
      digest: "D0",
    }
    const calls: Array<{ directory: string; rebuild: boolean }> = []
    let read = 0
    const indexer = createWorktreeIndexer({
      projectID: "project-service-api",
      canonicalDirectory: "/repos/service-api",
      listWorktrees: async () => [{ directory: "/worktrees/mid-build-edit" }],
      hasManifest: async () => true,
      getRevision: async () => revisions[Math.min(read++, revisions.length - 1)],
      readProvenance: async () => previous,
      writeProvenance: async () => {},
      runIndex: async (directory, rebuild) => calls.push({ directory, rebuild }),
      log: () => {},
    })

    await indexer.refresh()
    await indexer.waitForIdle()

    expect(calls).toEqual([
      { directory: "/worktrees/mid-build-edit", rebuild: false },
      { directory: "/worktrees/mid-build-edit", rebuild: true },
    ])
    indexer.dispose()
  })

  test("rebuilds when the sidecar exists but belongs to another root", async () => {
    const fixture = await mkdtemp(path.join(tmpdir(), "engram-zvec-foreign-provenance-"))
    try {
      await mkdir(path.join(fixture, ".zvec-grep"), { recursive: true })
      await writeFile(
        path.join(fixture, ".zvec-grep", "engram-git-provenance.json"),
        JSON.stringify({
          version: 2,
          root: "/somewhere/else",
          branch: "main",
          commit: "c1",
          dirty: false,
        }),
      )
      const revision: ZvecGitRevision = { branch: "main", commit: "c1", tree: "T1", dirty: false }
      const calls: Array<{ directory: string; rebuild: boolean }> = []
      const indexer = createWorktreeIndexer({
        projectID: "project-service-api",
        canonicalDirectory: "/repos/service-api",
        listWorktrees: async () => [{ directory: fixture }],
        hasManifest: async () => true,
        getRevision: async () => revision,
        runIndex: async (directory, rebuild) => calls.push({ directory, rebuild }),
        log: () => {},
      })

      await indexer.ensureIndexed(fixture)

      expect(calls.map((call) => call.rebuild)).toEqual([true])
      indexer.dispose()
    } finally {
      await rm(fixture, { recursive: true, force: true })
    }
  })

})
