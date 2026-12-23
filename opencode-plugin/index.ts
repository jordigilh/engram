// Engram plugin for OpenCode 2 (https://opencode.ai).
//
// Gives OpenCode/OpenChamber recall/retain/code-search capabilities through
// one Engram gateway MCP entry, so users never register backend servers
// individually. See
// https://github.com/jordigilh/engram/issues/22 for the design writeup and
// docs/findings/2026-08.md (2026-08-13, 13th-16th follow-ups) for the spikes
// this implements.
//
// OpenCode V2 registers MCP configuration and behavior through Plugin.define
// and its MCP, session, tool, and event APIs. Configure the plugin under
// `plugins`; V1 plugin implementations are not loaded by OpenCode V2.
//
// `project` defaults to the directory name. Set it explicitly for a registered
// gateway alias such as a release-line route whose name differs from the
// checkout directory.
import { Plugin } from "@opencode/plugin"
import { execFile } from "node:child_process"
import { createHash } from "node:crypto"
import { realpath } from "node:fs/promises"
import * as path from "node:path"
import {
  buildMcpServerConfigV2,
  deriveIdentity,
  mergeMcpEditor,
  resolveBranchRouteProject,
  resolveRepositoryOptions,
  withWorkspaceContext,
  type EngramPluginOptions,
  type McpServerEntryV2,
  type ResolvedIdentity,
} from "./identity"
import { buildCompactionContext } from "./compaction"
import { buildSystemRecall } from "./system-recall"
import { buildCompactedLog } from "./compacted-observer"
import { shouldNudgeMcp, buildMcpNudgeMessage } from "./mcp-nudge"
import { detectCodeSearch } from "./code-search"
import {
  normalizeSearchKey,
  NudgeDedupe,
  ProbeCache,
  probeGateway,
  buildProbedNudge,
} from "./probe"
import {
  createWorktreeCleaner,
  DEFAULT_RECENT_SESSION_WINDOW_HOURS,
  shouldCleanupWorktrees,
  toEpochMs,
  type StoredSession,
} from "./worktree-cleanup"
import {
  buildNudgeEvent,
  buildEngramToolUseEvent,
  isEngramTool,
  type MetricEvent,
} from "./metrics"
import {
  createWorktreeIndexer,
  DEFAULT_ZVEC_EMBEDDING,
  isZvecWorkspaceReadTool,
  allowedRootsForFamily,
  shouldGateSessions,
  shouldAutoIndexWorktrees,
} from "./worktree-index"
import { ensureEngramSessionReady } from "./session-readiness"
import { resolveEngramOptions } from "./user-config"
import { zvecMcpErrorCode } from "./zvec-mcp"
import {
  PLUGIN_BUILD_INFO,
  validatePluginArtifactManifest,
} from "./build-info"

export { PLUGIN_BUILD_INFO } from "./build-info"

export class EngramZvecReadinessError extends Error {
  readonly code: string

  constructor(code: string, message: string, cause: unknown) {
    super(message, { cause })
    this.name = "EngramZvecReadinessError"
    this.code = code
  }
}

function runGit(args: string[], directory: string, timeoutMs = 5000): Promise<string> {
  return new Promise((resolve) => {
    execFile("git", args, { cwd: directory, timeout: timeoutMs }, (error, stdout) => {
      if (error) resolve("")
      else resolve(String(stdout || ""))
    })
  })
}

async function detectBranch(directory: string): Promise<string | undefined> {
  try {
    const out = await runGit(["rev-parse", "--abbrev-ref", "HEAD"], directory)
    const branch = out.trim()
    if (!branch) return undefined
    return branch === "HEAD" ? undefined : branch // detached HEAD: treat as unknown, not a branch name
  } catch {
    return undefined
  }
}

async function detectRemotes(directory: string): Promise<string[]> {
  try {
    const out = await runGit(["remote", "-v"], directory)
    return out
      .split(/\r?\n/)
      .filter((line: string) => /\(fetch\)$/.test(line.trim()))
      .map((line: string) => line.trim().split(/\s+/)[1])
      .filter(Boolean)
  } catch {
    return []
  }
}

async function isGitWorktree(directory: string): Promise<boolean> {
  const out = await runGit(["rev-parse", "--is-inside-work-tree"], directory)
  return out.trim() === "true"
}

function hasConfiguredIdentity(directoryBasename: string, options: EngramPluginOptions): boolean {
  return Boolean(
    options.project ||
      options.family ||
      options.branchRoutes ||
      options.repositories?.directories?.[directoryBasename],
  )
}

/** Derive a repository name using the host platform's path separator. */
export function repositoryDirectoryBasename(directory: string): string {
  const normalized = (directory || ".").replaceAll("\\", "/")
  return path.basename(path.resolve(normalized)) || "unknown-project"
}

interface EngramState {
  identity: ResolvedIdentity
  canonicalIdentity: ResolvedIdentity
  gatewayUrl?: string
  mcpV2?: McpServerEntryV2
}

async function resolveEngramState(
  directory: string,
  options: EngramPluginOptions,
  canonicalDirectory = directory,
): Promise<EngramState> {
  const routeDirectory = path.resolve(canonicalDirectory || directory)
  const directoryBasename = repositoryDirectoryBasename(routeDirectory)
  const gitWorktree = await isGitWorktree(directory)
  const branch = await detectBranch(directory)
  // A linked worktree's basename is an OpenCode task label, not the
  // repository identity. Resolve mappings from the canonical checkout while
  // retaining the active worktree's branch for release-route selection.
  const remotes = await detectRemotes(routeDirectory)
  const identityOptions = resolveRepositoryOptions(directoryBasename, remotes, options)

  const identity = deriveIdentity({
    directoryBasename,
    branch,
    options: identityOptions,
    projectFromRepositoryMapping: !options.project && Boolean(identityOptions.project),
  })
  const activeDirectory = path.resolve(directory || ".")
  const canonicalIdentity = deriveIdentity({
    directoryBasename,
    branch: activeDirectory === routeDirectory ? branch : await detectBranch(routeDirectory),
    options: identityOptions,
    projectFromRepositoryMapping: !options.project && Boolean(identityOptions.project),
  })
  const workspace = options.workspaceRouting === false ? undefined : path.resolve(directory)
  // A global plugin is also initialized for OpenChamber's home/chat roots.
  // Those locations are not Engram projects, so deriving a route from an
  // arbitrary directory name would create a guaranteed gateway 404. A plain
  // Git checkout keeps the zero-mapping convention; non-Git roots need an
  // explicit directory/project mapping or an explicit plugin identity.
  const mcpV2 = gitWorktree || hasConfiguredIdentity(directoryBasename, options)
    ? buildMcpServerConfigV2(identity, { ...options, workspace })
    : undefined
  return {
    identity,
    canonicalIdentity,
    gatewayUrl: mcpV2?.url,
    mcpV2,
  }
}

function metricsPath(): string {
  return (
    process.env["ENGRAM_METRICS_PATH"] ||
    `${process.env["HOME"] || "~"}/.engram/logs/opencode-nudges.jsonl`
  )
}

function makeLogMetric(): (event: MetricEvent) => void {
  const metricFile = metricsPath()
  return (event: MetricEvent): void => {
    import("node:fs/promises")
      .then(async (fs) => {
        const line = `${JSON.stringify(event)}\n`
        try {
          await fs.appendFile(metricFile, line, "utf-8")
        } catch {
          const dir = path.dirname(metricFile)
          try {
            await fs.mkdir(dir, { recursive: true })
            await fs.appendFile(metricFile, line, "utf-8")
          } catch {
            /* metrics must never break the session */
          }
        }
      })
      .catch(() => {})
  }
}

function logProjectLine(identity: ResolvedIdentity, directory: string): void {
  console.error(
    `[engram-plugin] project=${identity.project} family=${identity.family} branch=${identity.branchSuffix} directory=${directory}`,
  )
}

/** realpath with a resolve fallback: matches the cleanup module's comparisons. */
async function realpathish(target: string | undefined): Promise<string | undefined> {
  if (!target) return undefined
  try {
    return await realpath(target)
  } catch {
    return path.resolve(target)
  }
}

function logBuildLine(): void {
  console.error(
    `[engram-plugin] package=${PLUGIN_BUILD_INFO.packageName} ` +
    `version=${PLUGIN_BUILD_INFO.version} revision=${PLUGIN_BUILD_INFO.revision} ` +
    `source=${PLUGIN_BUILD_INFO.source}`,
  )
}

// Append a probe nudge to a V2 Tool.Result without changing its shape:
// string content stays a string, array content gains a text part, and
// missing content becomes the nudge text. Never duplicates.
export function appendV2Nudge<T extends { content?: unknown }>(result: T, text: string): T
export function appendV2Nudge(result: undefined, text: string): undefined
export function appendV2Nudge<T extends { content?: unknown }>(result: T | undefined, text: string): T | undefined {
  if (!result) return result
  const content = result.content
  if (typeof content === "string") {
    if (content.includes("[engram-plugin]")) return result
    return { ...result, content: `${content}\n\n${text}` } as T
  }
  if (Array.isArray(content)) {
    if (
      content.some(
        (part) =>
          part &&
          typeof part === "object" &&
          "text" in part &&
          typeof part.text === "string" &&
          part.text.includes("[engram-plugin]"),
      )
    ) {
      return result
    }
    return { ...result, content: [...content, { type: "text", text }] } as T
  }
  if (content == null) {
    return { ...result, content: text } as T
  }
  return result
}

function readV2SessionID(event: unknown): string {
  const e = event as {
    sessionID?: unknown
    properties?: Record<string, unknown>
    data?: Record<string, unknown>
  }
  const direct = typeof e.sessionID === "string" ? e.sessionID : ""
  if (direct) return direct
  for (const bag of [e.properties, e.data]) {
    const v = bag?.["sessionID"]
    if (typeof v === "string" && v) return v
  }
  return ""
}

// ---------------------------------------------------------------------------
// Register behavior through the V2 domain APIs.
// ---------------------------------------------------------------------------
type PluginContext = Parameters<Parameters<typeof Plugin.define>[0]["setup"]>[0]

// Session events that feed the cleanup observer (schema-verified names:
// @opencode/schema session-event.js and session-status-event.js).
const CLEANUP_SESSION_EVENTS = new Set([
  "session.idle",
  "session.status",
  "session.created",
  "session.moved",
])

/** Initialize Engram hooks and workspace-aware zvec readiness for this checkout. */
async function setupEngramPlugin(ctx: PluginContext): Promise<(() => void) | void> {
  const directory = ctx.location.directory || ""
  logBuildLine()
  const options = await resolveEngramOptions(ctx.options)
  await validatePluginArtifactManifest(options.pluginArtifact)
  const canonicalDirectory = path.resolve(ctx.location.project?.canonical || directory || ".")
  const { identity, canonicalIdentity, mcpV2, gatewayUrl: configuredGatewayUrl } = await resolveEngramState(
    directory,
    options,
    canonicalDirectory,
  )
  let gatewayUrl = configuredGatewayUrl
  const dedupe = new NudgeDedupe()
  const probeCache = new ProbeCache()
  const pendingProbe = new Set<string>()
  const logMetric = makeLogMetric()
  type WorktreeIndexer = ReturnType<typeof createWorktreeIndexer>
  let worktreeIndexer: WorktreeIndexer | undefined
  type WorktreeCleaner = ReturnType<typeof createWorktreeCleaner>
  let worktreeCleaner: WorktreeCleaner | undefined

  logProjectLine(identity, directory)

  // Plugin setup has one process-level location, but OpenCode sessions can be
  // moved or created in different worktrees. Resolve the caller's location at
  // authorization time instead of treating ctx.location.directory as global.
  /** Resolve a session's absolute checkout or fail closed when it is unavailable. */
  const getSessionDirectory = async (sessionID?: string): Promise<string | undefined> => {
    if (!sessionID) return directory || undefined
    try {
      const session = await ctx.session.get({ sessionID })
      const sessionDirectory = session.location?.directory
      if (typeof sessionDirectory === "string" && sessionDirectory.trim()) return sessionDirectory
      throw new Error("session has no usable directory")
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error)
      throw new Error(`[engram-plugin] could not resolve session ${sessionID} directory: ${message}`, { cause: error })
    }
  }

  // The direct config entry (mcp.servers.engram) is the route authority; the
  // generated entry is only a fallback and never overwrites an explicit one.
  await ctx.mcp.transform((editor) => {
    const workspace = options.workspaceRouting === false ? undefined : directory
    const explicit = editor.get("engram") as { url?: unknown } | undefined
    if (!gatewayUrl && typeof explicit?.url === "string" && explicit.url.trim()) {
      gatewayUrl = withWorkspaceContext(explicit.url, workspace)
      if (gatewayUrl !== explicit.url) {
        editor.set("engram", { ...explicit, url: gatewayUrl })
      }
    } else if (typeof explicit?.url === "string" && explicit.url.trim()) {
      const contextualUrl = withWorkspaceContext(explicit.url, workspace)
      if (contextualUrl !== explicit.url) {
        editor.set("engram", { ...explicit, url: contextualUrl })
      }
    }
    if (mcpV2) mergeMcpEditor(editor, mcpV2)
  })

  // Every agent-loop model request: re-apply methodology recall even if a
  // compaction summary dropped it.
  await ctx.session.hook("context", (event) => {
    event.system.push({ type: "text", text: buildSystemRecall(identity) })
  })

  // Compaction summaries: steer the summarizer so the methodology recall
  // survives `/compact` and auto-overflow.
  await ctx.session.hook("compaction", (event) => {
    event.system.push({ type: "text", text: buildCompactionContext(identity) })
  })

  // MCP-over-CLI nudge: warn-only, never blocks. Allowlist-based.
  await ctx.tool.hook("execute.before", (event) => {
    const input = event.input as { command?: unknown } | undefined
    const hit = shouldNudgeMcp(event.tool, input?.command)
    if (hit) console.error(`[engram-plugin] ${buildMcpNudgeMessage(hit)}`)
    if (worktreeIndexer && isZvecWorkspaceReadTool(event.tool)) {
      const toolInput = event.input as { root?: unknown } | undefined
      const requestedRoot = typeof toolInput?.root === "string" && toolInput.root.trim()
        ? toolInput.root
        : directory
      // The MCP tool's root is authoritative. This also covers OpenChamber
      // aggregate worktree directories that are not returned by the
      // project-level worktree inventory. Keep unrelated hooks synchronous;
      // OpenCode treats an async return as a blocking hook.
      return worktreeIndexer.ensureIndexed(requestedRoot, event.sessionID)
        .catch((error: unknown) => {
          const message = error instanceof Error ? error.message : String(error)
          throw new EngramZvecReadinessError(
            zvecMcpErrorCode(error),
            `[engram-plugin] zvec-grep readiness failed for ${requestedRoot} ` +
              `(${zvecMcpErrorCode(error)}): ${message}`,
            error,
          )
        })
        .then(() => {
          if (isEngramTool(event.tool)) {
            logMetric(buildEngramToolUseEvent(event.sessionID, event.tool))
          }
        })
    }
    if (isEngramTool(event.tool)) {
      logMetric(buildEngramToolUseEvent(event.sessionID, event.tool))
    }
  })

  // Probe-once code-search hint for the LLM: append-only on success.
  // Flow: detect → dedupe claim → cached probe or live probe (2.5s) →
  // append only when Engram actually has hits.
  await ctx.tool.hook("execute.after", async (event) => {
    if (event.status !== "completed") return
    const search = detectCodeSearch(event.tool, event.input)
    if (!search) return
    if (!gatewayUrl) return
    const key = normalizeSearchKey(search.cli, search.query || search.cli)
    const sessionID = event.sessionID
    const cached = probeCache.get(key)
    if (cached) {
      if (!cached.ok) return
      if (!dedupe.claim(sessionID, key)) return
      event.result = appendV2Nudge(event.result, buildProbedNudge(search.cli, search.query, cached.hits))
      logMetric(buildNudgeEvent(sessionID, search.cli, search.query, cached.hits))
      return
    }
    if (pendingProbe.has(key)) return
    pendingProbe.add(key)
    try {
      const query = search.query || search.cli
      const result = await probeGateway(gatewayUrl, query, fetch as never, 2500)
      probeCache.set(key, result)
      if (!result.ok) return
      if (!dedupe.claim(sessionID, key)) return
      event.result = appendV2Nudge(event.result, buildProbedNudge(search.cli, search.query, result.hits))
      logMetric(buildNudgeEvent(sessionID, search.cli, search.query, result.hits))
    } catch {
      return
    } finally {
      pendingProbe.delete(key)
    }
  })

  // OpenCode/OpenChamber worktree operations publish worktree.updated on the
  // canonical project. Indexing is opt-in per deployment-configured route;
  // every sibling worktree receives an independent local zvec index. A gated
  // route also blocks prompt admission until the current checkout is ready.
  const worktreePolicy = options.worktreeIndex || {}
  // The MCP route identity comes from the canonical checkout plus the active
  // branch, while zvec policy remains compatible with deployments that list
  // either the active release route or the canonical route.
  const autoIndex = shouldAutoIndexWorktrees(identity.project, worktreePolicy)
    || shouldAutoIndexWorktrees(canonicalIdentity.project, worktreePolicy)
  const gateSessions = shouldGateSessions(identity.project, worktreePolicy)
    || shouldGateSessions(canonicalIdentity.project, worktreePolicy)
  worktreeIndexer = (autoIndex || gateSessions)
    ? createWorktreeIndexer({
        projectID: ctx.location.project.id,
        canonicalDirectory,
        getActiveDirectory: (sessionID) => getSessionDirectory(sessionID),
        listWorktrees: () => ctx.worktree.list({ projectID: ctx.location.project.id }),
        mcpUrl: worktreePolicy.mcpUrl,
        embedding: worktreePolicy.embedding || DEFAULT_ZVEC_EMBEDDING,
        allowedRoots: allowedRootsForFamily(worktreePolicy, canonicalIdentity.family),
        aggregateRoots: worktreePolicy.aggregateRoots,
      })
    : undefined

  const pendingSessionReadiness = new Map<string, Promise<void>>()
  const readySessions = new Set<string>()
  const sessionIndexer = worktreeIndexer
  if (sessionIndexer && gateSessions && gatewayUrl) {
    await ctx.session.hook("prompt", (event) => {
      if (readySessions.has(event.sessionID)) return Promise.resolve()
      const existing = pendingSessionReadiness.get(event.sessionID)
      if (existing) return existing

      const readiness = ensureEngramSessionReady({
        listMcp: () => ctx.mcp.list(),
        ensureIndex: async () => {
          const sessionDirectory = await getSessionDirectory(event.sessionID)
          if (!sessionDirectory) throw new Error(`[engram-plugin] session ${event.sessionID} has no directory`)
          return sessionIndexer.ensureIndexed(sessionDirectory, event.sessionID)
        },
      }).finally(() => {
        pendingSessionReadiness.delete(event.sessionID)
      })
      void readiness.then(
        () => readySessions.add(event.sessionID),
        () => {},
      )
      pendingSessionReadiness.set(event.sessionID, readiness)
      return readiness
    })
  }

  // Also reconcile roots that were created just before the plugin started or
  // while OpenCode was reconnecting its event stream. This starts in the
  // background; prompt admission waits for the current root when gated.
  if (worktreeIndexer) void worktreeIndexer.refresh()

  // Stale-worktree cleanup (#356): only the canonical checkout's plugin
  // instance evaluates, so sibling sessions never race a second evaluator.
  // Report-only unless the deployment policy sets apply: true.
  const cleanupPolicy = options.worktreeCleanup || {}
  // The evaluator is created when ANY route this repository's branches can
  // resolve to opted in — not just this project's own route. Without this,
  // an opted-in branch-route target (a release route) could have no
  // evaluator at all when this project's own route did not opt in; the
  // per-candidate route gate keeps every non-opted branch's worktrees.
  const cleanupRouteTargets = new Set<string>([identity.project, canonicalIdentity.project])
  for (const route of Object.values(options.branchRoutes || {})) {
    if (route) cleanupRouteTargets.add(route)
  }
  const cleanupEnabled = [...cleanupRouteTargets].some((route) =>
    shouldCleanupWorktrees(route, cleanupPolicy),
  )
  if (cleanupEnabled && directory.trim()) {
    // Every instance observes session events into the persisted liveness
    // index (session-event routing across sibling directories is not
    // documented by OpenCode); only the provably-canonical instance
    // evaluates — project.canonical must exist and resolve to this
    // directory, so a non-canonical session can never become the evaluator.
    // realpath (not path.resolve) matches the cleanup module's canonical
    // comparisons, so a symlinked path component cannot leave every
    // instance observing and none evaluating. With no reported
    // project.canonical (a degenerate location), the canonicalDirectory
    // fallback equals this directory and the lockfile serializes any
    // residual multi-instance evaluation.
    const projectCanonical = ctx.location.project?.canonical
    const realProjectCanonical = await realpathish(projectCanonical)
    const realDirectory = await realpathish(directory)
    let isCanonicalInstance: boolean
    if (projectCanonical) {
      isCanonicalInstance = realProjectCanonical === realDirectory
    } else {
      // Degenerate location (no project.canonical): canonicalDirectory fell
      // back to this directory, so this instance evaluates and the lockfile
      // serializes any residual multi-instance evaluation.
      isCanonicalInstance = true
    }
    // Per-instance storage keys: each plugin instance writes only its own
    // key, so cross-instance observation merges without a lost-update race;
    // the evaluator reads every instance's key through the prefix scan. The
    // prefix is scoped to this project's route so instances never adopt (or
    // churn) foreign projects' observations, and the key hashes this SETUP's
    // location directory (not the shared project canonical), so sibling
    // worktree setups of one project loaded in one process never collide.
    const sessionStorePrefix =
      `engram.worktreeCleanup.sessions.${identity.project.replace(/[^a-z0-9-]/gi, "-")}` +
      `-${createHash("sha256").update(identity.project).digest("hex").slice(0, 8)}.`
    const sessionStoreKey =
      `${sessionStorePrefix}${process.pid}.` +
      `${createHash("sha256").update(directory).digest("hex").slice(0, 8)}`
    const recencyWindowMs =
      (cleanupPolicy.recentSessionWindowHours ?? DEFAULT_RECENT_SESSION_WINDOW_HOURS) * 3600_000
    // Cross-route protection: a candidate branch may map to a different
    // gateway route than this project (release routes, sibling mappings);
    // such a worktree is only cleaned when THAT route opted in. Resolution
    // mirrors the plugin's real routing (resolveEngramState) exactly,
    // including the projectFromRepositoryMapping precedence.
    const routeBasename = repositoryDirectoryBasename(canonicalDirectory)
    const routeRemotes = await detectRemotes(canonicalDirectory)
    const resolveRouteForBranch = (branch: string): string =>
      resolveBranchRouteProject({
        directoryBasename: routeBasename,
        branch,
        remotes: routeRemotes,
        options,
      })
    worktreeCleaner = createWorktreeCleaner({
      project: identity.project,
      canonicalDirectory,
      policy: cleanupPolicy,
      observeOnly: !isCanonicalInstance,
      log: (message) => console.error(message),
      logMetric: (event) => logMetric(event),
      // OpenCode's plugin session domain has no enumeration API, so session
      // liveness is event-driven: every session event resolves the session
      // through get() and is recorded in a persisted index (plugin storage).
      getSession: async (sessionID) => {
        const session = await ctx.session.get({ sessionID })
        // A late event for a deleted session resolves nothing: the port
        // contract is { directory, updatedAtMs } | undefined.
        if (!session) return undefined
        const updated = (session as unknown as { time?: { updated?: unknown } }).time?.updated
        return {
          directory: session.location?.directory ?? "",
          updatedAtMs: toEpochMs(updated),
        }
      },
      loadSessionStores: async () => {
        // Mutation-free read path: dead-PID keys are collected during the
        // scan and removed only after the pagination loop completes, so a
        // removal can never shift the cursor past a sibling's key. Follow
        // the scan cursor so no instance's store is missed.
        const stores: Array<Record<string, StoredSession>> = []
        const deadKeys: string[] = []
        let after: string | undefined = undefined
        let capped = false
        for (let page = 0; page < 100; page += 1) {
          const scanned = await ctx.storage.scan({
            prefix: sessionStorePrefix,
            ...(after ? { after } : {}),
            limit: 100,
          })
          for (const entry of scanned.entries) {
            // Key format: <prefix><pid>.<hash>; parse the PID defensively.
            const pid = Number(entry.key.slice(sessionStorePrefix.length).split(".")[0])
            let dead = false
            if (Number.isInteger(pid) && pid > 0 && pid !== process.pid) {
              try {
                process.kill(pid, 0)
              } catch (error) {
                if ((error as NodeJS.ErrnoException).code === "ESRCH") {
                  dead = true
                }
              }
            }
            if (entry.value && typeof entry.value === "object") {
              stores.push(entry.value as Record<string, StoredSession>)
            }
            // A dead instance's key is retained until every entry ages out
            // of the recency window: its liveness evidence must survive the
            // instance, and the evaluator persists adopted entries into its
            // own key, so removing an expired key loses nothing. PID reuse
            // cannot resurrect a retained key's removal decision because a
            // recycled PID's key parses as alive (kill succeeds) and is kept.
            if (dead && entry.value && typeof entry.value === "object") {
              const recencyCutoff = Date.now() - recencyWindowMs
              const agedOut = Object.values(entry.value as Record<string, StoredSession>).every(
                (session) => {
                  const recency = Math.max(
                    session?.updatedAtMs ?? 0,
                    session?.observedAtMs ?? 0,
                  )
                  return recency < recencyCutoff
                },
              )
              if (agedOut) deadKeys.push(entry.key)
            }
          }
          after = scanned.next
          if (!after) break
          if (page === 99) capped = true
        }
        for (const key of deadKeys) {
          await ctx.storage.remove(key)
        }
        if (capped) {
          // The 100-page cap is an unlikely-but-possible truncation: keep it
          // observable instead of silently dropping sibling stores.
          console.error(
            "[engram-plugin] worktree-cleanup session-store scan hit the 100-page cap; " +
              "stores beyond the cap were not loaded this pass",
          )
        }
        return stores
      },
      saveSessions: async (state) => {
        // JSON round-trip: StoredSession's optional fields become plain JSON,
        // matching the plugin-storage Schema.Json contract. Single-writer
        // semantics: the key receives exactly this instance's current
        // (pruned) map — merging with the previous content would resurrect
        // entries pruned from memory. A same-PID restart drops the dead
        // instance's recent observations; entries are recency-bounded and
        // re-observed on the next session event.
        await ctx.storage.set(sessionStoreKey, JSON.parse(JSON.stringify(state)))
      },
      isBranchRouteEnabled: (branch: string) => {
        const route = resolveRouteForBranch(branch)
        return shouldCleanupWorktrees(route, cleanupPolicy)
      },
      refreshWorktrees: async () => {
        const projectID = ctx.location.project?.id
        if (!projectID) {
          // Degenerate location (no project id): tolerating it as an
          // evaluator means the registry refresh cannot run — throw so
          // refreshRegistry arms the pending-retry flag instead of silently
          // resolving the skip and letting OpenCode's inventory drift.
          throw new Error("no project id in location")
        }
        await ctx.worktree.refresh({ projectID })
      },
    })
    worktreeCleaner.start()
  }

  // Post-compaction observer: low-risk, never blocks.
  const controller = new AbortController()
  void (async () => {
    try {
      for await (const event of ctx.event.subscribe({ signal: controller.signal })) {
        const type = (event as { type?: unknown }).type
        if (typeof type !== "string") continue
        if (type === "worktree.updated" && worktreeIndexer) {
          void worktreeIndexer.handleEvent(event).catch((error: unknown) => {
            const message = error instanceof Error ? error.message : String(error)
            console.error(`[engram-plugin] worktree indexer event failed: ${message}`)
          })
        }
        // Session/worktree event names verified against the installed
        // @opencode/schema definitions: session.created (session-event.js),
        // session.moved (session-event.js), session.status and session.idle
        // (session-status-event.js; session.idle is marked deprecated there
        // but still defined and emitted), and worktree.updated (worktree.js).
        if (worktreeCleaner && (type === "session.idle" || type === "worktree.updated")) {
          worktreeCleaner.schedule(type)
        }
        const sessionID = readV2SessionID(event)
        if (worktreeCleaner && CLEANUP_SESSION_EVENTS.has(type)) {
          if (sessionID) {
            // The busy/idle distinction is not needed: liveness is governed
            // by recency alone (see worktree-cleanup.ts observeSession).
            void worktreeCleaner.observeSession(sessionID).catch((error: unknown) => {
              const message = error instanceof Error ? error.message : String(error)
              console.error(`[engram-plugin] worktree-cleanup session observation failed: ${message}`)
            })
          }
        }
        const line = buildCompactedLog(type, sessionID)
        if (line) console.error(line)
      }
    } catch {
      /* subscription aborted on unload */
    }
  })()

  return () => {
    controller.abort()
    worktreeIndexer?.dispose()
    worktreeCleaner?.dispose()
    readySessions.clear()
    pendingSessionReadiness.clear()
  }
}

export default Plugin.define({
  id: "engram",
  setup: setupEngramPlugin,
})
