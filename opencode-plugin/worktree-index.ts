import { execFile } from "node:child_process"
import { access, lstat, mkdir, readFile, realpath, rename, stat, unlink, writeFile } from "node:fs/promises"
import * as path from "node:path"
import {
  ZvecMcpClient,
  resolveZvecMcpUrl,
  runZvecMcpIndex,
  type FetchLike,
} from "./zvec-mcp"

export const DEFAULT_ZVEC_EMBEDDING = "local/potion-code-16m-v2"
const ZVEC_PROVENANCE_FILE = "engram-git-provenance.json"
const ZVEC_PROVENANCE_VERSION = 2
const MAX_READINESS_ATTEMPTS = 3
const GIT_REPOSITORY_ENVIRONMENT = [
  "GIT_DIR",
  "GIT_WORK_TREE",
  "GIT_INDEX_FILE",
  "GIT_COMMON_DIR",
  "GIT_OBJECT_DIRECTORY",
  "GIT_ALTERNATE_OBJECT_DIRECTORIES",
] as const

interface WorktreeEntry {
  directory: string
}

interface WorktreeUpdatedEvent {
  type?: unknown
  data?: { projectID?: unknown }
}

export interface ZvecGitRevision {
  branch: string | null
  commit: string
  /**
   * `HEAD^{tree}`: the committed content identity. It survives a rebase or an
   * amended message, so a clean checkout is compared by it. Optional because a
   * sidecar written before it existed has no tree, and Git can fail to report
   * one; either case falls back to the branch and commit comparison.
   */
  tree?: string
  /** Whether tracked or untracked checkout content differed at inspection time. */
  dirty: boolean
}

export interface ZvecIndexProvenance extends ZvecGitRevision {
  version: typeof ZVEC_PROVENANCE_VERSION
  root: string
  /**
   * Durable "unverified" marker. Written when the checkout moved while its index
   * was being built: the published index and this record no longer describe the
   * same content, so the next pass must rebuild rather than trust the tree.
   */
  pending?: boolean
}

export interface WorktreeIndexerOptions {
  projectID: string
  canonicalDirectory: string
  /** Current session checkout, refreshed before each authorization check. */
  getActiveDirectory?: (sessionID?: string) => string | undefined | Promise<string | undefined>
  /** Verify that the active checkout belongs to the canonical project. */
  isProjectWorktree?: (directory: string) => Promise<boolean>
  listWorktrees: () => Promise<readonly WorktreeEntry[]>
  mcpUrl?: string
  mcpFetch?: FetchLike
  embedding?: string
  /** Additional exact roots authorized for zvec indexing (for example aggregates). */
  allowedRoots?: readonly string[]
  /** Authorized roots whose freshness is managed by an external aggregate index. */
  aggregateRoots?: readonly string[]
  runIndex?: (directory: string, rebuild: boolean) => Promise<void>
  hasManifest?: (directory: string) => Promise<boolean>
  getRevision?: (directory: string) => Promise<ZvecGitRevision | undefined>
  isGitWorktree?: (directory: string) => Promise<boolean>
  isBareRepository?: (directory: string) => Promise<boolean>
  readProvenance?: (directory: string) => Promise<ZvecIndexProvenance | undefined>
  writeProvenance?: (directory: string, revision: ZvecGitRevision, pending?: boolean) => Promise<void>
  log?: (message: string) => void
}

export type ZvecReadinessCode =
  | "ZVEC_ROOT_NOT_AUTHORIZED"
  | "ZVEC_INDEX_FAILED"
  | "ZVEC_FRESHNESS_UNPROVEN"
  | "ZVEC_FRESHNESS_UNSTABLE"
  | "ZVEC_READINESS_FAILED"

export class ZvecReadinessError extends Error {
  readonly code: ZvecReadinessCode

  constructor(code: ZvecReadinessCode, message: string, options?: ErrorOptions) {
    super(message, options)
    this.name = "ZvecReadinessError"
    this.code = code
  }
}

export interface WorktreeIndexPolicy {
  enabled?: boolean
  projects?: string[]
  /** Containerized zvec-grep MCP endpoint used for index lifecycle operations. */
  mcpUrl?: string
  embedding?: string
  /** Absolute roots permitted in zvec workspace-read tool arguments. Linked
   * Git worktrees registered by one of these roots are accepted too.
   *
   * This is deployment-wide rather than current-project-only: a family route
   * can use Engram's shared code index to compare a sibling repository. The
   * current checkout is always authorized separately; sibling roots must be
   * listed here (or in aggregateRoots for a managed non-Git aggregate).
   */
  allowedRoots?: string[]
  /** Exact roots inherited by every route with the named repository family. */
  familyRoots?: Record<string, string[]>
  /** Explicit non-Git roots with an aggregate zvec manifest. */
  aggregateRoots?: string[]
  /** Block the first prompt in a session until Engram and zvec-grep are ready. */
  gateSessions?: boolean
}

export function shouldAutoIndexWorktrees(project: string, policy: WorktreeIndexPolicy = {}): boolean {
  if (policy.enabled === false) return false
  if (policy.enabled === true) return true
  return policy.projects?.includes(project) === true
}

/**
 * Combine deployment-wide and family-scoped zvec authorization without
 * weakening the exact-root check performed by createWorktreeIndexer().
 * Family roots are inherited by every route in that family, so onboarding a
 * sibling repository does not require repeating the same list per project
 * route.
 */
export function allowedRootsForFamily(
  policy: WorktreeIndexPolicy = {},
  family?: string,
): string[] {
  const familyRoots = family && policy.familyRoots && Object.prototype.hasOwnProperty.call(policy.familyRoots, family)
    ? policy.familyRoots[family]
    : []
  const roots = [
    ...(policy.allowedRoots || []),
    ...(familyRoots || []),
  ]
  return [...new Set(roots)]
}

/** Session gating is opt-in because MCP and indexing are optional enhancements. */
export function shouldGateSessions(project: string, policy: WorktreeIndexPolicy = {}): boolean {
  if (policy.enabled === false || policy.gateSessions === false) return false
  return policy.gateSessions === true
}

const ZVEC_WORKSPACE_READ_TOOLS = [
  "zvec_grep_search",
  "zvec_grep_rg",
  "search_for_pattern",
  "zvec_grep_callgraph_blast_radius",
  "zvec_grep_callgraph_shortest_path",
  "zvec_grep_callgraph_cluster",
  "zvec_grep_callgraph_communities",
  "zvec_grep_codegraph_affected",
  "zvec_grep_codegraph_node",
  "zvec_grep_codegraph_neighbors",
  "zvec_grep_codegraph_relation_path",
  "zvec_grep_codegraph_explain",
  "zvec_grep_codegraph_capabilities",
  "zvec_search_code",
] as const

/** Match native MCP names as well as OpenCode's server-qualified names. */
export function isZvecWorkspaceReadTool(tool: string): boolean {
  const normalized = tool.trim().toLowerCase()
  return ZVEC_WORKSPACE_READ_TOOLS.some((name) =>
    normalized === name || normalized.endsWith(`_${name}`) || normalized.endsWith(`:${name}`),
  )
}

export function hasZvecManifest(directory: string): Promise<boolean> {
  return access(path.join(directory, ".zvec-grep", "manifest.json"))
    .then(() => true)
    .catch((error: NodeJS.ErrnoException) => {
      if (error.code === "ENOENT") return false
      throw error
    })
}

function safeGitEnvironment(): NodeJS.ProcessEnv {
  const override = GIT_REPOSITORY_ENVIRONMENT.find((key) => process.env[key] !== undefined)
  if (override) {
    throw new ZvecReadinessError(
      "ZVEC_ROOT_NOT_AUTHORIZED",
      `Git environment override ${override} is set; refusing to inspect zvec workspace state`,
    )
  }
  return { ...process.env }
}

/** Run Git without allowing inherited repository-selection state to influence authorization. */
function readGitOutput(directory: string, args: string[]): Promise<string | undefined> {
  return new Promise((resolve, reject) => {
    let env: NodeJS.ProcessEnv
    try {
      env = safeGitEnvironment()
    } catch (error) {
      reject(error)
      return
    }
    execFile(
      "git",
      args,
      { cwd: directory, timeout: 5000, encoding: "utf8", env },
      (error, stdout) => {
        if (error) {
          resolve(undefined)
          return
        }
        resolve(String(stdout || ""))
      },
    )
  })
}

/** Read one trimmed Git value after enforcing the repository environment boundary. */
async function readGitValue(directory: string, args: string[]): Promise<string | undefined> {
  const output = await readGitOutput(directory, args)
  const value = String(output || "").trim()
  return value || undefined
}

/** Read the Git identity that was visible when a worktree was indexed. */
export async function getZvecGitRevision(directory: string): Promise<ZvecGitRevision | undefined> {
  // Resolve the commit first and derive the tree from it, so the pair always
  // describes one commit even if HEAD moves between the calls.
  const commit = await readGitValue(directory, ["rev-parse", "HEAD"])
  if (!commit) return undefined
  const [branch, tree, dirty] = await Promise.all([
    readGitValue(directory, ["rev-parse", "--abbrev-ref", "HEAD"]),
    readGitValue(directory, ["rev-parse", `${commit}^{tree}`]),
    readGitDirty(directory),
  ])
  if (dirty === undefined) return undefined
  return {
    branch: branch && branch !== "HEAD" ? branch : null,
    commit,
    ...(tree ? { tree } : {}),
    dirty,
  }
}

/** Read Git dirty state after enforcing the repository environment boundary. */
async function readGitDirty(directory: string): Promise<boolean | undefined> {
  const output = await readGitOutput(directory, ["status", "--porcelain=v1", "--untracked-files=all"])
  if (output === undefined) return undefined
  const dirtyPaths = output
    .split(/\r?\n/)
    .map((line) => line.slice(3).trim().split(" -> ").pop() || "")
    .filter((value) => value && value !== ".zvec-grep" && !value.startsWith(".zvec-grep/"))
  return dirtyPaths.length > 0
}

function provenancePath(directory: string): string {
  return path.join(directory, ".zvec-grep", ZVEC_PROVENANCE_FILE)
}

/** Whether a sidecar exists at all, distinguishing "absent" from "unreadable". */
async function provenanceFilePresent(directory: string): Promise<boolean> {
  const sidecar = provenancePath(directory)
  try {
    // lstat inspects the directory entry rather than following it, so a
    // self-referencing symlink counts as present (it then fails to parse and
    // takes the rebuild path).
    await lstat(sidecar)
    return true
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code !== "ENOENT") return true
  }
  // A missing sidecar is only "absent" when its parent directory resolves. If
  // `.zvec-grep` itself is a dangling link or is missing while the manifest was
  // readable, the sidecar path cannot be resolved and the pair is unverified.
  try {
    await stat(path.dirname(sidecar))
    return false
  } catch {
    return true
  }
}

/** Read Engram-owned Git provenance without treating a missing sidecar as an error. */
export async function readZvecProvenance(directory: string): Promise<ZvecIndexProvenance | undefined> {
  let raw: string
  try {
    raw = await readFile(provenancePath(directory), "utf8")
  } catch (error) {
    const code = (error as NodeJS.ErrnoException).code
    if (code === "ENOENT") return undefined
    throw error
  }

  try {
    const value = JSON.parse(raw) as Partial<ZvecIndexProvenance>
    if (
      value.version !== ZVEC_PROVENANCE_VERSION ||
      value.root !== path.resolve(directory) ||
      typeof value.commit !== "string" ||
      (value.branch !== null && typeof value.branch !== "string") ||
      (value.tree !== undefined && typeof value.tree !== "string") ||
      (value.pending !== undefined && typeof value.pending !== "boolean") ||
      typeof value.dirty !== "boolean"
    ) {
      return undefined
    }
    return value as ZvecIndexProvenance
  } catch {
    // A truncated, symlinked or hand-edited sidecar must never be trusted as
    // freshness evidence. Returning undefined makes the caller inspect the
    // directory entry: a missing entry is a delta pass, while a present but
    // unparseable one rebuilds.
    return undefined
  }
}

/** Persist provenance atomically after a successful index operation. */
export async function writeZvecProvenance(
  directory: string,
  revision: ZvecGitRevision,
  pending = false,
): Promise<void> {
  const target = provenancePath(directory)
  const temporary = `${target}.${process.pid}.${Date.now()}.tmp`
  const value: ZvecIndexProvenance = {
    version: ZVEC_PROVENANCE_VERSION,
    root: path.resolve(directory),
    branch: revision.branch,
    commit: revision.commit,
    ...(revision.tree ? { tree: revision.tree } : {}),
    ...(pending ? { pending: true } : {}),
    dirty: revision.dirty,
  }
  try {
    await mkdir(path.dirname(target), { recursive: true })
    await writeFile(temporary, `${JSON.stringify(value)}\n`, { encoding: "utf8", mode: 0o600 })
    await rename(temporary, target)
  } catch (error) {
    await unlink(temporary).catch(() => {})
    throw error
  }
}

/**
 * Whether the indexed revision still describes the checkout.
 *
 * Clean checkouts compare `HEAD^{tree}`, the content identity: a rebase or an
 * amended message that leaves the tree untouched is a match even though the
 * commit id changed. A dirty checkout does not get that shortcut, because the
 * working tree can change without moving `HEAD`; it compares branch and commit,
 * as does any pair where a tree id is missing (a sidecar written before tree
 * ids were recorded).
 */
function revisionsMatch(left: ZvecGitRevision, right: ZvecIndexProvenance): boolean {
  if (left.dirty !== right.dirty) return false
  if (!left.dirty && left.tree && right.tree) return left.tree === right.tree
  return left.branch === right.branch && left.commit === right.commit
}

/** Preserve explicit readiness failures instead of downgrading them to a rebuild attempt. */
function rethrowReadinessError(error: unknown): void {
  if (error instanceof ZvecReadinessError) throw error
}

async function realpathOrResolved(directory: string): Promise<string> {
  try {
    return await realpath(directory)
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === "ENOENT") return path.resolve(directory)
    throw error
  }
}

/** Resolve a path reported by Git relative to the inspected checkout. */
async function gitPath(directory: string, args: string[]): Promise<string | undefined> {
  const value = await readGitValue(directory, args)
  if (!value) return undefined
  return realpathOrResolved(path.isAbsolute(value) ? value : path.resolve(directory, value))
}

/** Parse NUL-delimited porcelain worktree records without losing newline characters in paths. */
async function registeredWorktreePaths(directory: string): Promise<string[]> {
  const output = await readGitOutput(directory, ["worktree", "list", "--porcelain", "-z"])
  if (!output) return []
  return output.split("\0").flatMap((record) => {
    if (!record.startsWith("worktree ")) return []
    return [record.slice("worktree ".length)]
  })
}

/** Verify an exact top-level checkout is a registered linked worktree of a root. */
async function isRegisteredGitWorktreeOf(directory: string, allowedDirectory: string): Promise<boolean> {
  const requested = await realpathOrResolved(directory)
  const allowed = await realpathOrResolved(allowedDirectory)
  if (requested === allowed) return true

  const [requestedTop, allowedTop, requestedCommon, allowedCommon] = await Promise.all([
    gitPath(directory, ["rev-parse", "--show-toplevel"]),
    gitPath(allowedDirectory, ["rev-parse", "--show-toplevel"]),
    gitPath(directory, ["rev-parse", "--git-common-dir"]),
    gitPath(allowedDirectory, ["rev-parse", "--git-common-dir"]),
  ])
  if (
    requestedTop !== requested ||
    allowedTop !== allowed ||
    requestedCommon === undefined ||
    requestedCommon !== allowedCommon
  ) return false

  const worktrees = await registeredWorktreePaths(allowedDirectory)
  for (const registered of worktrees) {
    if (registered && await realpathOrResolved(registered) === requested) return true
  }
  return false
}

/** Verify an exact top-level checkout belongs to the canonical Git project. */
async function isProjectWorktree(directory: string, canonicalDirectory: string): Promise<boolean> {
  return isRegisteredGitWorktreeOf(directory, canonicalDirectory)
}

/**
 * Watches OpenCode's worktree inventory and serially maintains each configured
 * sibling worktree's local zvec index. The canonical checkout is deliberately
 * excluded. Engram stores the Git branch, commit, `HEAD^{tree}` and dirty state
 * beside the ZG manifest because ZG's workspace manifest has no Git provenance.
 * Content a checkout has already indexed is not indexed again: a changed tree,
 * a dirty-state change, or a missing sidecar takes a delta pass. A checkout
 * whose tree or commit moves during a pass takes a follow-up rebuild; the
 * explicit rebuild inside the decision is reserved for a checkout whose Git
 * revision cannot be read at all.
 */
export function createWorktreeIndexer(options: WorktreeIndexerOptions) {
  const canonicalDirectory = path.resolve(options.canonicalDirectory)
  const configuredRoots = new Set<string>()
  const aggregateRoots = new Set<string>()
  const rememberConfiguredRoot = (directory: string, aggregate = false): void => {
    if (!path.isAbsolute(directory)) return
    const normalized = path.resolve(directory)
    configuredRoots.add(normalized)
    if (aggregate) aggregateRoots.add(normalized)
  }
  rememberConfiguredRoot(canonicalDirectory)
  for (const directory of options.allowedRoots || []) rememberConfiguredRoot(directory)
  for (const directory of options.aggregateRoots || []) rememberConfiguredRoot(directory, true)
  const isProjectWorktreeForActiveDirectory = options.isProjectWorktree
    || ((directory: string) => isProjectWorktree(directory, canonicalDirectory))
  const rememberRoot = (directory: string, roots: Set<string>): void => {
    if (!path.isAbsolute(directory)) return
    roots.add(path.resolve(directory))
  }

  /** Replace dynamic authorization with the current active and listed roots. */
  const setAuthorizedRoots = async (dynamicRoots: Set<string>): Promise<Map<string, string>> => {
    const authorizedRoots = new Map<string, string>()
    for (const normalized of configuredRoots) {
      authorizedRoots.set(normalized, await realpathOrResolved(normalized))
    }
    for (const normalized of dynamicRoots) {
      if (!configuredRoots.has(normalized)) {
        authorizedRoots.set(normalized, await realpathOrResolved(normalized))
      }
    }
    return authorizedRoots
  }

  const log = options.log || ((message: string) => console.error(`[engram-plugin] ${message}`))
  const hasManifest = options.hasManifest || hasZvecManifest
  const getRevision = options.getRevision || getZvecGitRevision
  const isGitWorktree = options.isGitWorktree || (async (directory: string) =>
    (await readGitValue(directory, ["rev-parse", "--is-inside-work-tree"])) === "true")
  const isBareRepository = options.isBareRepository || (async (directory: string) =>
    (await readGitValue(directory, ["rev-parse", "--is-bare-repository"])) === "true")
  const readProvenance = options.readProvenance || readZvecProvenance
  const writeProvenance = options.writeProvenance || writeZvecProvenance
  const mcpClient = options.runIndex
    ? undefined
    : new ZvecMcpClient({
        url: resolveZvecMcpUrl(options.mcpUrl),
        fetch: options.mcpFetch,
      })
  const runIndex = options.runIndex
    || ((directory: string, rebuild: boolean) => runZvecMcpIndex(
      mcpClient!,
      directory,
      options.embedding || DEFAULT_ZVEC_EMBEDDING,
      rebuild,
    ))

  let disposed = false
  let refreshQueue: Promise<void> = Promise.resolve()
  let indexQueue: Promise<void> = Promise.resolve()
  const pendingPromises = new Map<string, Promise<void>>()
  const rebuildAfterRun = new Set<string>()
  const forcedRebuild = new Set<string>()

  /** Rebuild exact authorization from stable configuration and current context. */
  async function refreshAuthorizedRoots(sessionID?: string): Promise<Map<string, string>> {
    const dynamicRoots = new Set<string>()
    const activeDirectory = await options.getActiveDirectory?.(sessionID)
    if (activeDirectory && path.isAbsolute(activeDirectory)) {
      let belongsToProject = false
      try {
        belongsToProject = await isProjectWorktreeForActiveDirectory(activeDirectory)
      } catch (error) {
        const message = error instanceof Error ? error.message : String(error)
        log(`could not validate active worktree ${activeDirectory}: ${message}`)
      }
      if (belongsToProject) {
        rememberRoot(activeDirectory, dynamicRoots)
      } else {
        log(`active worktree ${activeDirectory} is not a checkout of ${canonicalDirectory}`)
      }
    }

    let entries: readonly WorktreeEntry[] = []
    try {
      entries = await options.listWorktrees()
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error)
      log(`could not refresh authorized worktree roots: ${message}`)
    }
    for (const entry of entries) {
      if (entry && typeof entry.directory === "string" && path.isAbsolute(entry.directory)) {
        rememberRoot(entry.directory, dynamicRoots)
      }
    }
    return setAuthorizedRoots(dynamicRoots)
  }

  /** Authorize one exact, inventoried, configured, or registered linked root. */
  async function authorizeRoot(directory: string, sessionID?: string): Promise<{ normalized: string; aggregate: boolean }> {
    const authorizedRoots = await refreshAuthorizedRoots(sessionID)
    const requested = path.resolve(directory)
    const requestedReal = await realpathOrResolved(requested)
    for (const [configured, real] of authorizedRoots) {
      if (configured !== requested && real !== requested && real !== requestedReal) continue
      return {
        normalized: requestedReal,
        aggregate: aggregateRoots.has(configured),
      }
    }

    const worktreeRoots = [...configuredRoots].filter((configured) => !aggregateRoots.has(configured))
    const linkedMatches = await Promise.all(
      worktreeRoots.map((configured) => isRegisteredGitWorktreeOf(requestedReal, configured).catch(() => false)),
    )
    if (linkedMatches.some(Boolean)) {
      return { normalized: requestedReal, aggregate: false }
    }

    throw new ZvecReadinessError(
      "ZVEC_ROOT_NOT_AUTHORIZED",
      `zvec root is not authorized: ${requested}; configure worktreeIndex.allowedRoots, familyRoots, or aggregateRoots, or use a registered linked Git worktree`,
    )
  }

  type IndexDecision = {
    shouldIndex: boolean
    rebuild: boolean
    revision?: ZvecGitRevision
    reason:
      | "missing"
      | "missing-provenance"
      | "invalid-provenance"
      | "git-revision-changed"
      | "git-revision-unavailable"
      | "non-git-manifest"
  }

  async function decideIndex(directory: string, aggregate = false): Promise<IndexDecision> {
    let bareRepository = false
    try {
      bareRepository = await isBareRepository(directory)
    } catch (error) {
      rethrowReadinessError(error)
      const message = error instanceof Error ? error.message : String(error)
      log(`could not determine whether ${directory} is a bare Git repository: ${message}`)
    }
    if (bareRepository) {
      throw new ZvecReadinessError(
        "ZVEC_ROOT_NOT_AUTHORIZED",
        `bare Git repository ${directory} is not an authorized zvec workspace; use a non-bare checkout`,
      )
    }

    if (!(await hasManifest(directory))) {
      return { shouldIndex: true, rebuild: false, reason: "missing" }
    }

    let revision: ZvecGitRevision | undefined
    try {
      revision = await getRevision(directory)
    } catch (error) {
      rethrowReadinessError(error)
      const message = error instanceof Error ? error.message : String(error)
      log(`could not inspect Git revision for ${directory}: ${message}`)
    }
    if (!revision) {
      let gitWorktree = true
      try {
        gitWorktree = await isGitWorktree(directory)
      } catch (error) {
        rethrowReadinessError(error)
        const message = error instanceof Error ? error.message : String(error)
        log(`could not determine whether ${directory} is a Git worktree: ${message}`)
      }
      if (!gitWorktree) {
        if (!aggregate) {
          throw new ZvecReadinessError(
            "ZVEC_ROOT_NOT_AUTHORIZED",
            `non-Git zvec root ${directory} is not authorized; declare it in worktreeIndex.aggregateRoots`,
          )
        }
        // Explicit aggregate roots can legitimately have no Git provenance.
        // Their own zvec manifest is the readiness/freshness contract.
        return { shouldIndex: false, rebuild: false, reason: "non-git-manifest" }
      }
      log(`could not determine Git revision for ${directory}; rebuilding from the current worktree`)
      return { shouldIndex: true, rebuild: true, reason: "git-revision-unavailable" }
    }

    let provenance: ZvecIndexProvenance | undefined
    try {
      provenance = await readProvenance(directory)
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error)
      log(`could not inspect Engram ZG provenance for ${directory}: ${message}`)
    }
    if (!provenance) {
      if (await provenanceFilePresent(directory)) {
        // Present but unreadable: a truncated record, another root's sidecar
        // copied in with the index, or a version this build does not know. The
        // storage may not describe this checkout, so it is not a delta.
        log(`Engram ZG provenance for ${directory} is unreadable; rebuilding`)
        return { shouldIndex: true, rebuild: true, revision, reason: "invalid-provenance" }
      }
      // A manifest without a sidecar is a workspace that some other caller
      // indexed (MCP, or an implicit first-search build). The storage is not
      // suspect, so index the delta and record provenance afterwards instead of
      // throwing the index away.
      log(`no Engram ZG provenance for ${directory}; indexing the delta and recording it`)
      return { shouldIndex: true, rebuild: false, revision, reason: "missing-provenance" }
    }
    if (provenance.pending) {
      // A previous pass moved mid-build and could not finish the recovery, so the
      // published index and this record do not describe the same content.
      log(`Engram ZG provenance for ${directory} is marked unverified; rebuilding`)
      return { shouldIndex: true, rebuild: true, revision, reason: "invalid-provenance" }
    }
    if (!revisionsMatch(revision, provenance)) {
      // Content moved: index the delta. `--rebuild` is reserved for storage
      // that cannot be trusted (revision unavailable, recovery), because a
      // rebuild discards the previous generations and the seed adoption that
      // would have made this pass cheap.
      return { shouldIndex: true, rebuild: false, revision, reason: "git-revision-changed" }
    }
    return { shouldIndex: false, rebuild: false, revision, reason: "missing" }
  }

  function enqueueIndex(directory: string, rebuild = false, aggregate = false): Promise<void> {
    const normalized = path.resolve(directory)
    if (disposed) return Promise.resolve()
    const existing = pendingPromises.get(normalized)
    if (existing) {
      if (rebuild) rebuildAfterRun.add(normalized)
      return existing
    }
    // An explicit rebuild request is honoured even when the provenance check
    // would accept the index: the caller knows the publication is uncertain
    // (a checkout that moved mid-build), and a stale generation must not be
    // kept.
    if (rebuild) forcedRebuild.add(normalized)

    const task = indexQueue.then(async () => {
      if (disposed) return
      const forced = forcedRebuild.has(normalized)
      const decision = await decideIndex(normalized, aggregate)
      if (!decision.shouldIndex && !forced) return
      const rebuildMode = decision.rebuild || forced
      // The first index of a workspace has no recorded revision, so the
      // post-build comparison below would have nothing to compare against.
      // Read it before the build instead, so a checkout that moves while the
      // first index runs is still detected afterwards.
      const revisionBefore = decision.revision ?? (await getRevision(normalized).catch(() => undefined))
      const operation = rebuildMode ? "rebuild" : "index"
      log(`starting zg ${operation} for worktree ${normalized} (${decision.reason})`)
      try {
        await runIndex(normalized, rebuildMode)
      } catch (error) {
        if (error && typeof error === "object" && "code" in error) throw error
        const message = error instanceof Error ? error.message : String(error)
        throw new ZvecReadinessError(
          "ZVEC_INDEX_FAILED",
          `zvec index failed for ${normalized}: ${message}`,
          { cause: error },
        )
      }
      if (!(await hasManifest(normalized))) {
        throw new ZvecReadinessError(
          "ZVEC_INDEX_FAILED",
          "zg --index completed without creating .zvec-grep/manifest.json",
        )
      }

      // A checkout can change while a long local embedding run is in
      // progress. Never record the old revision as fresh in that case; schedule
      // a second explicit rebuild after this serialized operation. The check has
      // the same blind spot as the decision above: a dirty checkout is compared
      // by branch and commit, so unstaged edits that land during the pass are
      // not detected. A revision that cannot be read on either side is terminal
      // instead: re-enqueueing would loop forever for a checkout that never
      // gains one (an empty Git checkout), and a Git root listed in
      // `aggregateRoots` is the one exception, because its own manifest is its
      // readiness contract.
      const revisionAfter = await getRevision(normalized).catch(() => undefined)
      if (!revisionBefore || !revisionAfter) {
        if (aggregate) return
        throw new ZvecReadinessError(
          "ZVEC_FRESHNESS_UNPROVEN",
          `could not prove Git freshness for ${normalized}; refusing to mark zvec ready`,
        )
      }
      if (!revisionsMatch(revisionBefore, {
        version: ZVEC_PROVENANCE_VERSION,
        root: normalized,
        ...revisionAfter,
      })) {
        // Durable marker first: if this process exits before the follow-up
        // rebuild finishes, the next pass must not trust the tree comparison
        // against an index built from different content.
        try {
          await writeProvenance(normalized, revisionBefore, true)
        } catch (error) {
          const message = error instanceof Error ? error.message : String(error)
          log(`could not mark Engram ZG provenance unverified for ${normalized}: ${message}`)
        }
        rebuildAfterRun.add(normalized)
        log(`Git revision changed during zg ${operation} for ${normalized}; scheduling a fresh rebuild`)
      } else {
        try {
          await writeProvenance(normalized, revisionAfter)
        } catch (error) {
          const message = error instanceof Error ? error.message : String(error)
          log(`could not persist Engram ZG provenance for ${normalized}: ${message}`)
          throw new ZvecReadinessError(
            "ZVEC_FRESHNESS_UNPROVEN",
            `could not persist Engram ZG provenance for ${normalized}: ${message}`,
            { cause: error },
          )
        }
      }
      // The recovery obligation is only discharged once the pass finished and
      // its freshness checks succeeded; a failure above leaves the flag set so
      // the next attempt still rebuilds.
      forcedRebuild.delete(normalized)
      log(`finished zg index for worktree ${normalized}`)
    })

    // Keep the serialized queue usable after a failed background operation,
    // while exposing the original rejection to a session readiness gate.
    indexQueue = task.catch((error: unknown) => {
      const message = error instanceof Error ? error.message : String(error)
      log(`zg index failed for worktree ${normalized}: ${message}`)
    }).then(() => undefined)

    const result = task.finally(() => {
      pendingPromises.delete(normalized)
      if (!disposed && rebuildAfterRun.delete(normalized)) void enqueueIndex(normalized, true, aggregate)
    })
    pendingPromises.set(normalized, result)
    // Background refreshes intentionally do not surface failures to the
    // event stream. The prompt gate awaits this same promise and does see the
    // rejection.
    void result.catch(() => {})
    return result
  }

  /** Ensure one checkout has a complete index before prompt admission. */
  async function ensureIndexed(directory: string, sessionID?: string): Promise<void> {
    const authorization = await authorizeRoot(directory, sessionID)
    const normalized = authorization.normalized
    if (disposed) throw new ZvecReadinessError("ZVEC_READINESS_FAILED", "worktree indexer is disposed")

    for (let attempt = 1; attempt <= MAX_READINESS_ATTEMPTS; attempt += 1) {
      const pendingIndex = pendingPromises.get(normalized)
      if (pendingIndex) await pendingIndex

      const decision = await decideIndex(normalized, authorization.aggregate)
      if (!decision.shouldIndex) {
        // An event can enqueue a rebuild between decideIndex and this return.
        // Observe it before declaring the session ready.
        const concurrent = pendingPromises.get(normalized)
        if (concurrent) {
          await concurrent
          continue
        }
        return
      }

      await enqueueIndex(normalized, decision.rebuild, authorization.aggregate)

      // A non-Git checkout cannot carry Engram provenance. The manifest is
      // still a valid readiness signal, but do not loop forever trying to
      // rebuild an index whose revision can never be recorded.
      const revision = await getRevision(normalized).catch(() => undefined)
      if (!revision) {
        if (authorization.aggregate && (await hasManifest(normalized))) return
        throw new ZvecReadinessError(
          "ZVEC_FRESHNESS_UNPROVEN",
          `could not prove Git freshness for ${normalized}; refusing to mark zvec ready`,
        )
      }
    }
    throw new ZvecReadinessError(
      "ZVEC_FRESHNESS_UNSTABLE",
      `worktree ${normalized} changed during ${MAX_READINESS_ATTEMPTS} zvec index attempts; retry after the checkout settles`,
    )
  }

  async function scan(): Promise<void> {
    if (disposed) return
    let entries: readonly WorktreeEntry[]
    try {
      entries = await options.listWorktrees()
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error)
      log(`could not list worktrees for zvec indexing: ${message}`)
      return
    }

    for (const entry of entries) {
      if (!entry || typeof entry.directory !== "string" || !path.isAbsolute(entry.directory)) continue
      const directory = path.resolve(entry.directory)
      if (directory === canonicalDirectory) continue
      let decision: IndexDecision
      try {
        const authorization = await authorizeRoot(directory)
        decision = await decideIndex(authorization.normalized, authorization.aggregate)
        if (!decision.shouldIndex) continue
        enqueueIndex(authorization.normalized, decision.rebuild, authorization.aggregate)
      } catch (error) {
        const message = error instanceof Error ? error.message : String(error)
        log(`could not inspect ZG setup for ${directory}: ${message}`)
        continue
      }
    }
  }

  function refresh(): Promise<void> {
    if (disposed) return Promise.resolve()
    refreshQueue = refreshQueue.then(scan, scan)
    return refreshQueue
  }

  function handleEvent(event: unknown): Promise<void> {
    const update = event as WorktreeUpdatedEvent | null
    if (update?.type !== "worktree.updated" || update.data?.projectID !== options.projectID) {
      return Promise.resolve()
    }
    return refresh()
  }

  return {
    refresh,
    handleEvent,
    ensureIndexed,
    waitForIdle: async () => {
      while (true) {
        const currentRefresh = refreshQueue
        const currentIndex = indexQueue
        await currentRefresh
        await currentIndex
        if (currentRefresh === refreshQueue && currentIndex === indexQueue) return
      }
    },
    dispose: () => {
      disposed = true
      void mcpClient?.close()
    },
  }
}
