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
  projectFromRepositoryMappingFlag,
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
  scanSessionStores,
  shouldCleanupWorktrees,
  stripRemoteCredentials,
  toEpochMs,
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
  isZvecIndexReadTool,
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

/** One spawn implementation, two projections: runGit keeps the historical
 * always-resolves semantics ("" on failure, never rejects); runGitStatus
 * surfaces the exit status for callers that must distinguish a failed or
 * timed-out lookup from a successful empty result. */
function runGitStatus(args: string[], directory: string, timeoutMs = 5000): Promise<{ ok: boolean; stdout: string }> {
  return new Promise((resolve) => {
    execFile("git", args, { cwd: directory, timeout: timeoutMs }, (error, stdout) => {
      resolve({ ok: !error, stdout: String(stdout || "") })
    })
  })
}

async function runGit(args: string[], directory: string, timeoutMs = 5000): Promise<string> {
  const { ok, stdout } = await runGitStatus(args, directory, timeoutMs)
  return ok ? stdout : ""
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

// Remotes cannot change within one plugin process; memoized so the
// canonical remotes are detected once even though both the MCP identity
// resolution and the cleanup wiring need them. Only SUCCESSFUL detections
// are cached: the memo body checks the exit status itself and evicts the
// cache entry for a failed or timed-out lookup — the next caller retries.
// A successful repository with no remotes is a valid empty list and IS
// cached. Growth is bounded by the number of distinct checkout
// directories the process sets up in.
const remotesCache = new Map<string, Promise<{ ok: boolean; remotes: string[] }>>()
/** Live plugin-setup incarnations in THIS process, keyed by session-store
 * generation token: sibling setups in one process share the pid and the
 * store prefix but NOT the generation, so the scan's same-PID pruning
 * treats a different-generation key as dead only when no live setup owns
 * that generation. */
const liveSetupGenerations = new Set<string>()
/** Memoized origin-remotes detection with a success flag, for callers that
 * must fail closed on a transient failure (the cleanup anchor). */
function detectRemotesOutcome(directory: string): Promise<{ ok: boolean; remotes: string[] }> {
  let cached = remotesCache.get(directory)
  if (!cached) {
    cached = (async () => {
      const out = await runGitStatus(["remote", "-v"], directory)
      if (!out.ok) {
        // Transient failure: do not cache; the next caller retries.
        remotesCache.delete(directory)
        return { ok: false, remotes: [] }
      }
      const remotes = out.stdout
        .split(/\r?\n/)
        .filter((line: string) => /\(fetch\)$/.test(line.trim()))
        .map((line: string) => line.trim().split(/\s+/)[1])
        .filter(Boolean)
        // Strip userinfo credentials at parse time so no downstream
        // consumer (repo anchors, hashes, log lines, metrics) ever sees
        // credential text.
        .map((remote: string) => stripRemoteCredentials(remote))
      return { ok: true, remotes }
    })()
    remotesCache.set(directory, cached)
  }
  return cached
}

/** Memoized origin-remotes detection for one checkout directory. */
export function detectRemotes(directory: string): Promise<string[]> {
  return detectRemotesOutcome(directory).then((outcome) => outcome.remotes)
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

  const mappingFlag = projectFromRepositoryMappingFlag(options, identityOptions)
  const identity = deriveIdentity({
    directoryBasename,
    branch,
    options: identityOptions,
    projectFromRepositoryMapping: mappingFlag,
  })
  const activeDirectory = path.resolve(directory || ".")
  const canonicalIdentity = deriveIdentity({
    directoryBasename,
    branch: activeDirectory === routeDirectory ? branch : await detectBranch(routeDirectory),
    options: identityOptions,
    projectFromRepositoryMapping: mappingFlag,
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
// `session.message.content.updated` closes the continuously-busy gap: a
// session whose only in-window activity is message streaming would
// otherwise miss liveness refreshes between the busy/idle status events.
// It is high-frequency, so its persistence rides the debounced trailing
// write (one storage write per second at most).
const CLEANUP_SESSION_EVENTS = new Set([
  "session.idle",
  "session.status",
  "session.created",
  "session.moved",
  "session.message.content.updated",
])

// Events that schedule an evaluation. session.status is included alongside
// the deprecated session.idle so a future OpenCode that stops emitting the
// deprecated event degrades gracefully.
const SCHEDULE_CLEANUP_EVENTS = new Set([
  "session.idle",
  "session.status",
  "worktree.updated",
])

/** Initialize Engram hooks and workspace-aware zvec readiness for this checkout. */
async function setupEngramPlugin(ctx: PluginContext): Promise<(() => Promise<void> | void) | void> {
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
      //
      // #358: only the index-consuming tools owe the blocking index-freshness
      // wait. Managed ripgrep (`zvec_grep_rg` / `search_for_pattern`) scans
      // the raw workspace and never reads the index — it keeps the
      // authorization gate (fail closed on unauthorized roots) but skips the
      // freshness wait, so it stays available while the index queue is
      // saturated.
      const readinessGate = isZvecIndexReadTool(event.tool)
        ? worktreeIndexer.ensureIndexed(requestedRoot, event.sessionID)
        : worktreeIndexer.ensureAuthorized(requestedRoot, event.sessionID)
      return readinessGate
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
  // Cheap pre-check: without any opt-in surface the enablement computation
  // is provably false, so the remotes subprocess and the
  // resolveRepositoryOptions pass are skipped entirely for the (common)
  // unconfigured deployments.
  const cleanupConfigured = options.worktreeCleanup !== undefined
  /** This setup's session-store generation token, set inside the cleanup
   * wiring block; the teardown unregisters it from liveSetupGenerations. */
  let sessionGeneration: string | undefined
  const cleanupPossible =
    cleanupConfigured &&
    (cleanupPolicy.enabled === true || (cleanupPolicy.projects?.length ?? 0) > 0)
  // The evaluator is created when ANY route this repository's branches can
  // resolve to opted in — not just this project's own route. Without an
  // explicit options.project that includes branch routes defined at the
  // top level and the repository-mapped default project (top-level
  // branchRoutes SHADOW a repository mapping's own branchRoutes, so
  // collecting from both matches what resolveBranchRouteProject can
  // resolve); with an explicit options.project every branch resolves to
  // it, so it is the only enablement target.
  // detectRemotes is memoized per directory; resolveEngramState usually
  // primed the canonical directory's entry already, though a worktree
  // location's routeDirectory can differ from canonicalDirectory, in which
  // case this is one fresh subprocess per setup.
  const routeBasename = repositoryDirectoryBasename(canonicalDirectory)
  const remotesOutcome = cleanupPossible ? await detectRemotesOutcome(canonicalDirectory) : { ok: true, remotes: [] as string[] }
  if (!remotesOutcome.ok && cleanupConfigured) {
    // Anchor stability: a transient `git remote -v` failure must NOT
    // silently switch the repo anchor (remotes hash -> basename fallback),
    // which would split one repository across two lock files and two
    // session-store prefixes — the evaluator would then scan a prefix that
    // hides sibling live sessions. Fail closed: cleanup stays disabled this
    // incarnation and retries on the next plugin setup. Logged only when
    // cleanup is configured, so unconfigured deployments see no noise.
    console.error(
      "[engram-plugin] worktree-cleanup disabled this instance: origin remotes could not be detected; " +
        "the repository anchor must be stable before cleanup runs",
    )
  }
  const routeRemotes = remotesOutcome.remotes
  const routeResolvedOptions = resolveRepositoryOptions(routeBasename, routeRemotes, options)
  // With an explicit options.project, every candidate branch resolves to
  // that project (it overrides the repository mapping AND the branch
  // routes), so enablement must consider only it — collecting branch-route
  // targets here would arm non-Git pool trashing under a configuration
  // whose Git candidates can never resolve to those routes. Without an
  // explicit project, branch routes are reachable and are collected.
  const cleanupRouteTargets = new Set<string>(
    options.project
      ? [options.project]
      : [identity.project, canonicalIdentity.project],
  )
  if (!options.project) {
    // The repository-mapped default project: candidate branches without a
    // branch route resolve to it via resolveBranchRouteProject.
    if (routeResolvedOptions.project) cleanupRouteTargets.add(routeResolvedOptions.project)
    for (const route of Object.values(options.branchRoutes || {})) {
      if (route) cleanupRouteTargets.add(route)
    }
    for (const route of Object.values(routeResolvedOptions.branchRoutes || {})) {
      if (route) cleanupRouteTargets.add(route)
    }
  }
  const cleanupEnabled =
    remotesOutcome.ok &&
    [...cleanupRouteTargets].some((route) => shouldCleanupWorktrees(route, cleanupPolicy))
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
    // prefix is anchored to the REPOSITORY (sorted origin remotes; basename
    // only when there are none), NOT the route or the location: sibling
    // worktree setups of one repo — including degenerate locations without
    // project.canonical, where canonicalDirectory falls back to each
    // sibling's own directory — share the prefix, so a branch-routed release
    // sibling's live sessions stay visible to the canonical evaluator. The
    // key hashes this SETUP's location directory, so sibling setups loaded
    // in one process never collide on a key. The evaluation lock is anchored
    // to the same repo identity so branch-routed siblings never run two
    // evaluators against one repository.
    const repoAnchor =
      routeRemotes.length > 0 ? JSON.stringify([...routeRemotes].sort()) : routeBasename
    const sessionStorePrefix =
      `engram.worktreeCleanup.sessions.${createHash("sha256")
        .update(repoAnchor)
        .digest("hex")
        .slice(0, 12)}.`
    // Generation token: unique per plugin-setup incarnation. A restarting
    // (or PID-reusing) owner writes a NEW key, so its predecessor's key can
    // be pruned by age without ever touching a live owner's key — the
    // coordinated-deletion re-read in scanSessionStores closes the remaining
    // scan-to-removal window for the CURRENT generation's key.
    const generation = createHash("sha256")
      .update(`${process.pid}-${Date.now()}-${Math.random()}`)
      .digest("hex")
      .slice(0, 8)
    const sessionStoreKey =
      `${sessionStorePrefix}${process.pid}.` +
      `${generation}.` +
      `${createHash("sha256").update(directory).digest("hex").slice(0, 8)}`
    const recencyWindowMs =
      (cleanupPolicy.recentSessionWindowHours ?? DEFAULT_RECENT_SESSION_WINDOW_HOURS) * 3600_000
    // Cross-route protection: a candidate branch may map to a different
    // gateway route than this project (release routes, sibling mappings);
    // such a worktree is only cleaned when THAT route opted in. Resolution
    // mirrors the plugin's real routing (resolveEngramState) exactly,
    // including the projectFromRepositoryMapping precedence — repository
    // options are resolved from the CANONICAL checkout's basename, which is
    // what resolveEngramState uses for every worktree in the project.
    const resolveRouteForBranch = (branch: string): string =>
      resolveBranchRouteProject({
        directoryBasename: routeBasename,
        branch,
        remotes: routeRemotes,
        options,
      })
    worktreeCleaner = createWorktreeCleaner({
      project: identity.project,
      lockAnchor: repoAnchor,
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
        // The scan/prune schedule lives in the testable scanSessionStores
        // helper: mutation-free read, dead-key retention until entries age
        // out, live-owner keys never scan-pruned. A same-PID
        // different-generation key is pruned ONLY when the generation is
        // provably not live (isGenerationLive against this process's live
        // setup generations; no callback or a live sibling fails closed —
        // a sibling's fresh writes can race the deferred remove); owners
        // remove their own empty store on write; a truncated page cap
        // fails the refresh.
        return scanSessionStores({
          prefix: sessionStorePrefix,
          ownPid: process.pid,
          ownGeneration: generation,
          now: () => Date.now(),
          recencyWindowMs,
          isGenerationLive: (generation) => liveSetupGenerations.has(generation ?? ""),
          storage: {
            scan: (options) => ctx.storage.scan(options),
            remove: (key) => ctx.storage.remove(key),
            get: (key) => ctx.storage.get(key),
          },
          log: (message) => console.error(message),
        })
      },
      saveSessions: async (state) => {
        // JSON round-trip: StoredSession's optional fields become plain JSON,
        // matching the plugin-storage Schema.Json contract. Single-writer
        // semantics: the key receives exactly this instance's current
        // (pruned) map — merging with the previous content would resurrect
        // entries pruned from memory. An empty pruned map removes the key:
        // live owners prune their own expired store (the scan never removes
        // a live owner's key, so a fully-idle instance must not leave it
        // behind forever). A same-PID restart drops the dead instance's
        // recent observations; entries are recency-bounded and re-observed
        // on the next session event.
        if (Object.keys(state).length === 0) {
          await ctx.storage.remove(sessionStoreKey)
          return
        }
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
    // Registered only once this setup's cleaner is fully up: a throw
    // earlier in the setup never registers, so a failed setup cannot leak
    // a token. Sibling setups in ONE process share the pid and the store
    // prefix but not the generation, so the scan's same-PID pruning treats
    // a different-generation key as dead only when no live setup owns that
    // generation. The teardown unregisters it.
    sessionGeneration = generation
    liveSetupGenerations.add(generation)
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
        // Event names verified against the installed @opencode/schema
        // definitions (see the constants above).
        if (worktreeCleaner && SCHEDULE_CLEANUP_EVENTS.has(type)) {
          worktreeCleaner.schedule(type)
        }
        const sessionID = readV2SessionID(event)
        if (worktreeCleaner && CLEANUP_SESSION_EVENTS.has(type)) {
          if (sessionID) {
            // Terminal idle/status events persist their observation
            // immediately (a crash drops at most one in-flight record);
            // session.moved is ALSO immediate: the throttle would drop the
            // move inside its window and the index would keep the OLD
            // directory, so liveSessionFor would never protect the new
            // one; high-frequency created events keep the debounced
            // trailing write.
            const immediate =
              type === "session.idle" || type === "session.status" || type === "session.moved"
            void worktreeCleaner.observeSession(sessionID, { immediate }).catch((error: unknown) => {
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

  return async () => {
    controller.abort()
    worktreeIndexer?.dispose()
    // Await the cleaner's teardown FIRST: dispose awaits an in-flight
    // evaluation, and a sibling scanning while that evaluation finishes must
    // still see THIS generation as live (isGenerationLive) — unregistering
    // the token before dispose completes could let a sibling prune this
    // instance's session-store key mid-teardown. try/finally keeps the
    // unregister (and the readiness clears) running even when dispose
    // rejects — a leaked 'live' generation token would block sibling
    // scan-pruning of this instance's key for the process lifetime.
    try {
      await worktreeCleaner?.dispose()
    } catch (error) {
      // A dispose rejection must not vanish: log it (the module's log
      // convention) so the failure is observable even though the teardown
      // continues — the finally block must still run regardless.
      const message = error instanceof Error ? error.message : String(error)
      console.error(`[engram-plugin] worktree cleaner disposal failed: ${message}`)
    } finally {
      if (sessionGeneration) liveSetupGenerations.delete(sessionGeneration)
      readySessions.clear()
      pendingSessionReadiness.clear()
    }
  }
}

export default Plugin.define({
  id: "engram",
  setup: setupEngramPlugin,
})
