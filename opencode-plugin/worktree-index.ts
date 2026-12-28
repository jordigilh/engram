import { execFile } from "node:child_process"
import { createHash } from "node:crypto"
import { constants as fsConstants } from "node:fs"
import { lstat, mkdir, open, readFile, readlink, realpath, rename, stat, unlink, writeFile } from "node:fs/promises"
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
/** Bound on mid-build follow-up rebuilds before a root is latched as unsettled. */
const MAX_FOLLOW_UP_REBUILDS = 3
/** Untracked files above this size are fingerprinted by metadata, not content. */
const MAX_DIGEST_FILE_BYTES = 1024 * 1024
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
  /**
   * Content digest of a dirty checkout: `HEAD`-relative tracked changes plus the
   * names and contents of non-ignored untracked files. A clean checkout uses the
   * tree id instead, so this is absent unless the checkout is dirty. It is also
   * absent when a dirty checkout's Git enumeration fails; a dirty pair with a
   * digest on only one side never matches. A sidecar written before digests
   * existed has none and is upgraded by one delta pass.
   */
  digest?: string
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
  "search_code",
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
  "callgraph_blast_radius",
  "callgraph_shortest_path",
  "callgraph_cluster",
  "callgraph_communities",
  "codegraph_affected",
  "codegraph_node",
  "codegraph_neighbors",
  "codegraph_relation_path",
  "codegraph_explain",
  "codegraph_capabilities",
  "search_index",
  "search_index_drop",
  "search_index_status",
  "search_server_status",
  "zvec_grep_index",
  "zvec_grep_index_drop",
  "zvec_grep_index_status",
  "zvec_grep_server_status",
] as const

/** Match native MCP names as well as OpenCode's server-qualified names. */
export function isZvecWorkspaceReadTool(tool: string): boolean {
  return matchesZvecName(tool, ZVEC_WORKSPACE_READ_TOOLS)
}

/**
 * Extract the tool segment of an OpenCode tool name when it is served by
 * the engram MCP server, else "". OpenCode qualifies MCP tools as
 * `mcp:<server>:<tool>`, `<transport>:<server>:<tool>`, `mcp_<server>_<tool>`,
 * or `<server>_<tool>`; only the engram server exposes zvec-backed tools,
 * so a same-named tool from any other server must not be gated. The server
 * segment is the one before the last colon, hardcoded `engram`.
 */
function engramToolSegment(tool: string): string {
  const normalized = tool.trim().toLowerCase()
  const colon = normalized.lastIndexOf(":")
  if (colon !== -1) {
    const server = normalized.slice(0, colon).split(":").pop() ?? ""
    return server === "engram" ? normalized.slice(colon + 1) : ""
  }
  for (const prefix of ["mcp_engram_", "engram_"]) {
    if (normalized.startsWith(prefix)) return normalized.slice(prefix.length)
  }
  // A foreign server's `mcp_<server>_<tool>` form must not fall through to
  // bare-name matching.
  if (normalized.startsWith("mcp_")) return ""
  return normalized
}

/**
 * Match a tool against a zvec name list. The tool segment may carry a
 * runtime-minted numeric duplicate suffix (`search_code_1`, minted when
 * two backends expose the same mapped raw); one suffix group is stripped
 * (`_1_2` is never minted).
 */
function matchesZvecName(tool: string, names: readonly string[]): boolean {
  const bare = engramToolSegment(tool)
  if (!bare) return false
  const unsuffixed = bare.replace(/_[0-9]+$/, "")
  return names.some((name) => bare === name || unsuffixed === name)
}

/**
 * The workspace-read tools that CONSUME the zvec index and therefore owe the
 * full `ensureIndexed` freshness gate. Literal/regex search
 * (`zvec_grep_rg` / `search_for_pattern`) is excluded: it scans the raw
 * workspace and never reads the index, so gating it on index freshness blocks
 * the one fallback that must stay available while the index queue is
 * saturated. It keeps the authorization gate via `ensureAuthorized`.
 *
 * Both the pre-rename raw names and the agentic public names
 * (`search_code`, `callgraph_*`, `codegraph_*`) are listed: the gateway
 * advertises only the public names, and only the raw `zvec_grep_rg` route
 * stays routable. The raw entries exist for gateway-rollback skew — the
 * plugin and the gateway release separately, and a rolled-back gateway
 * routes bare raw names while this plugin still gates them
 * (backend-qualified spellings a rolled-back dual-backend gateway would
 * mint are out of scope; see the F2 disposition in the gate record).
 * Lifecycle tools
 * (`zvec_grep_index*`/`search_index*`, `zvec_grep_server_status`/
 * `search_server_status`) are workspace-read but deliberately NOT
 * index-read: they manage the index itself, and the plugin's own indexer
 * bypasses the hook via its own client, so the authorization gate cannot
 * deadlock the index build.
 */
export const ZVEC_INDEX_READ_TOOLS = [
  "zvec_grep_search",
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
  "search_code",
  "callgraph_blast_radius",
  "callgraph_shortest_path",
  "callgraph_cluster",
  "callgraph_communities",
  "codegraph_affected",
  "codegraph_node",
  "codegraph_neighbors",
  "codegraph_relation_path",
  "codegraph_explain",
  "codegraph_capabilities",
] as const

/** Whether a workspace-read tool owes the blocking index-freshness gate. */
export function isZvecIndexReadTool(tool: string): boolean {
  return matchesZvecName(tool, ZVEC_INDEX_READ_TOOLS)
}

/**
 * Whether a usable ZG manifest exists.
 *
 * `lstat` inspects the directory entry itself, matching the sidecar check. A
 * symlink (including a self-referencing or dangling one) is not accepted as a
 * manifest even when it resolves to a file, a non-file entry is not accepted,
 * and a missing parent is just absent. Permission failures fail closed rather
 * than pretending the workspace is ready.
 */
export async function hasZvecManifest(directory: string): Promise<boolean> {
  const manifest = path.join(directory, ".zvec-grep", "manifest.json")
  try {
    return (await lstat(manifest)).isFile()
  } catch (error) {
    const code = (error as NodeJS.ErrnoException).code
    if (code === "ENOENT" || code === "ENOTDIR" || code === "ELOOP") return false
    throw error
  }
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
function readGitOutput(directory: string, args: string[], timeout = 5000): Promise<string | undefined> {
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
      { cwd: directory, timeout, encoding: "utf8", env },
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
  const digest = dirty ? await readGitDirtyDigest(directory) : undefined
  return {
    branch: branch && branch !== "HEAD" ? branch : null,
    commit,
    ...(tree ? { tree } : {}),
    dirty,
    ...(digest ? { digest } : {}),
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

function digestEntry(directory: string, entry: string): Promise<string> {
  const root = path.resolve(directory)
  const target = path.resolve(directory, entry)
  // Git names are relative, but never let a crafted name escape the root.
  if (target !== root && !target.startsWith(`${root}${path.sep}`)) return Promise.resolve(`outside:${entry}`)

  return lstat(target).then(async (info) => {
    // A lexical prefix check is not enough: an ancestor directory can be a
    // symlink to an external tree. Resolve the root and the entry's parent
    // before hashing anything, including a leaf symlink's target string.
    let realRoot: string
    let realParent: string
    try {
      [realRoot, realParent] = await Promise.all([realpath(root), realpath(path.dirname(target))])
    } catch (error) {
      const code = (error as NodeJS.ErrnoException).code
      if (code === "ENOENT") return "missing"
      // Containment is unknown, so emit no size/mtime from the entry.
      return `unreadable-entry:${code ?? "error"}`
    }
    if (realParent !== realRoot && !realParent.startsWith(`${realRoot}${path.sep}`)) {
      return `outside-link:${entry}`
    }

    if (info.isSymbolicLink()) {
      // Hash the link target, never follow it: a link can point outside the
      // workspace or at a blocking device.
      try {
        return `link:${await readlink(target)}`
      } catch (error) {
        return `unreadable-link:${(error as NodeJS.ErrnoException).code ?? "error"}`
      }
    }

    let realTarget: string
    try {
      realTarget = await realpath(target)
    } catch (error) {
      const code = (error as NodeJS.ErrnoException).code
      if (code === "ENOENT") return "missing"
      return `unreadable:${info.size}:${info.mtimeMs}:${code ?? "error"}`
    }
    if (realTarget !== realRoot && !realTarget.startsWith(`${realRoot}${path.sep}`)) {
      return `outside-link:${entry}`
    }

    if (!info.isFile()) return `special:${info.mode}`
    if (info.size > MAX_DIGEST_FILE_BYTES) return `large:${info.size}:${info.mtimeMs}`

    // Re-check the object actually opened: a writer can swap an ancestor or the
    // final entry between the pre-check and open. O_NOFOLLOW refuses a
    // final-component symlink, O_NONBLOCK prevents a FIFO with no writer from
    // blocking before fstat runs, and the post-open realpath + inode comparison
    // rejects an entry that resolved through a changed ancestor.
    try {
      const handle = await open(target, fsConstants.O_RDONLY | fsConstants.O_NOFOLLOW | fsConstants.O_NONBLOCK)
      try {
        const opened = await handle.stat()
        let openedReal: string
        try {
          openedReal = await realpath(target)
        } catch (error) {
          const code = (error as NodeJS.ErrnoException).code
          if (code === "ENOENT") return "missing"
          return `unreadable:${opened.size}:${opened.mtimeMs}:${code ?? "error"}`
        }
        if (openedReal !== realRoot && !openedReal.startsWith(`${realRoot}${path.sep}`)) {
          return `outside-link:${entry}`
        }
        const settled = await lstat(openedReal)
        if (settled.dev !== opened.dev || settled.ino !== opened.ino) return `outside-link:${entry}`
        if (!opened.isFile()) return `special:${opened.mode}`
        if (opened.size > MAX_DIGEST_FILE_BYTES) return `large:${opened.size}:${opened.mtimeMs}`
        const buffer = Buffer.alloc(opened.size)
        const { bytesRead } = await handle.read(buffer, 0, opened.size, 0)
        return `file:${opened.mode}:${buffer.subarray(0, bytesRead).toString("base64")}`
      } finally {
        await handle.close().catch(() => {})
      }
    } catch (error) {
      const code = (error as NodeJS.ErrnoException).code
      if (code === "ENOENT") return "missing"
      // Keep the lstat metadata in the fallback so a size or mtime change to an
      // unreadable entry still moves the digest.
      return `unreadable:${info.size}:${info.mtimeMs}:${code ?? "error"}`
    }
  }).catch((error: NodeJS.ErrnoException) => {
    if (error.code === "ENOENT") return "missing"
    // lstat itself failed: no metadata is available, but the digest must stay
    // deterministic instead of becoming an unreadable Git revision.
    return `unreadable-entry:${error.code ?? "error"}`
  })
}

async function updateDigestEntry(hash: ReturnType<typeof createHash>, directory: string, entry: string): Promise<void> {
  try {
    hash.update(`${entry}\0${await digestEntry(directory, entry)}\0`)
  } catch (error) {
    // Raced deletion is not a reason to lose the whole digest.
    if ((error as NodeJS.ErrnoException).code !== "ENOENT") throw error
    hash.update(`${entry}\0missing\0`)
  }
}

/**
 * Digest a dirty checkout's content.
 *
 * `git diff HEAD --raw` cannot be used: Git reports `0000000` for the "new"
 * blob of an unstaged working-tree change, so different edits hash identically.
 * Instead, enumerate the changed paths with NUL-safe names and hash the
 * working-tree entry itself. Tracked changes (staged and unstaged) come from
 * `git diff HEAD --name-only --no-renames`, which keeps both the source and the
 * destination of a rename so restoring a moved-away file changes the digest;
 * non-ignored untracked entries come from `ls-files`.
 * Symlinks are hashed by target and non-regular files by type, so a FIFO or a
 * link outside the workspace can never block or exhaust the index queue.
 * `.zvec-grep` is excluded so writing the index cannot invalidate its own
 * provenance and trigger a rebuild loop.
 *
 * The result is undefined when Git cannot enumerate the checkout: an
 * unprovable digest must never establish freshness, even if it forces a delta
 * pass until the repository is readable again.
 */
async function readGitDirtyDigest(directory: string): Promise<string | undefined> {
  const hash = createHash("sha256")
  // The trailing `--` disambiguates the revision from a tracked file named
  // `HEAD`; `--relative` keeps paths relative to an authorized workspace root
  // below the Git top level. Without it, `sub/a.txt` would be looked up as
  // `sub/sub/a.txt` and different edits could hash identically. The exclude
  // pathspec keeps `.zvec-grep` out even when it was force-added.
  const changed = await readGitOutput(directory, ["diff", "HEAD", "--name-only", "-z", "--no-renames", "--relative", "--no-color", "--no-ext-diff", "--", ":(exclude).zvec-grep"], 15_000)
  if (changed === undefined) return undefined
  const tracked = changed
    .split("\0")
    .filter((entry) => entry && entry !== ".zvec-grep" && !entry.startsWith(".zvec-grep/"))

  // Raw metadata carries mode changes and gitlink ids that file content alone
  // does not: an unstaged submodule advance or `chmod +x` moves this component.
  // `--no-abbrev` keeps object ids stable across repository config.
  const metadata = await readGitOutput(directory, ["diff", "HEAD", "--raw", "-z", "--no-renames", "--relative", "--no-abbrev", "--submodule=log", "--no-color", "--no-ext-diff", "--", ":(exclude).zvec-grep"], 15_000)
  if (metadata === undefined) return undefined
  hash.update(`metadata:${metadata}\0`)

  // `--raw` reports `0000000` for an unstaged gitlink, so read the submodule's
  // own HEAD for the entries whose post-image mode is 160000.
  const metadataTokens = metadata.split("\0")
  for (let index = 0; index + 1 < metadataTokens.length; index += 2) {
    const record = metadataTokens[index]
    const entry = metadataTokens[index + 1]
    if (!record?.startsWith(":") || !entry) continue
    if (entry === ".zvec-grep" || entry.startsWith(".zvec-grep/")) continue
    if (record.slice(1).split(" ")[1] !== "160000") continue
    const head = await readGitValue(path.join(directory, entry), ["rev-parse", "HEAD"])
    hash.update(`gitlink:${entry}:${head ?? "unavailable"}\0`)
  }

  const untracked = await readGitOutput(directory, ["ls-files", "--others", "--exclude-standard", "-z", "--", ":(exclude).zvec-grep"], 15_000)
  if (untracked === undefined) return undefined
  const untrackedEntries = untracked
    .split("\0")
    .filter((entry) => entry && entry !== ".zvec-grep" && !entry.startsWith(".zvec-grep/"))

  const entries = [...new Set([...tracked, ...untrackedEntries])].sort()
  for (const entry of entries) await updateDigestEntry(hash, directory, entry)
  return hash.digest("hex")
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
      (value.digest !== undefined && typeof value.digest !== "string") ||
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
    ...(revision.digest ? { digest: revision.digest } : {}),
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
 * commit id changed. A dirty checkout compares its content digest, but the
 * digest only covers the working-tree overlay over `HEAD`; the committed tree
 * must match too, or a branch switch that leaves the same untracked note would
 * look fresh even though committed files changed. A sidecar written before
 * digests existed has none: a dirty pair with a digest on only one side is a
 * mismatch, so the upgrade costs one delta pass and then compares digests. When
 * neither side has a digest (Git could not enumerate), the committed identity is
 * the fallback so the background does not rebuild forever; gated readiness
 * still rejects a dirty revision whose digest is unproven. The branch/commit
 * fallback is retained only when a tree id is unavailable.
 */
function revisionsMatch(left: ZvecGitRevision, right: ZvecIndexProvenance): boolean {
  if (left.dirty !== right.dirty) return false
  if (left.dirty) {
    if (left.digest && right.digest) {
      if (left.digest !== right.digest) return false
      // The digest is only the HEAD-relative overlay. Bind it to the committed
      // content too: by tree id when both records have one, otherwise by commit
      // identity, so a commit change cannot hide behind an unchanged overlay.
      if (left.tree && right.tree) return left.tree === right.tree
      return left.branch === right.branch && left.commit === right.commit
    }
    // A digest on only one side is a legacy sidecar: mismatch so one delta pass
    // records the digest. When neither side has one (for example Git could not
    // enumerate the checkout), fall back to the committed identity instead of
    // rebuilding forever; gated readiness still fails closed for a dirty
    // revision with no digest.
    if (!left.digest && !right.digest) {
      if (left.tree && right.tree) return left.tree === right.tree
      return left.branch === right.branch && left.commit === right.commit
    }
    return false
  }
  if (left.tree && right.tree) return left.tree === right.tree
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
  const runningIndexes = new Set<string>()
  /** Roots whose revision stayed unreadable across a completed pass. */
  const revisionUnavailable = new Set<string>()
  /** Consecutive mid-build moves in the current reconciliation chain. */
  const followUpRebuilds = new Map<string, number>()
  /**
   * Roots latched after the follow-up bound. The value is the last revision
   * observed after a build. Background scans only release the latch once two
   * consecutive observations agree, so a checkout that keeps moving is not
   * re-indexed on every event, while a settled one gets exactly one rebuild.
   */
  const unsettledRoots = new Map<string, string>()

  function revisionFingerprint(revision: ZvecGitRevision): string {
    return [
      revision.branch ?? "",
      revision.commit,
      revision.tree ?? "",
      revision.digest ?? "",
      revision.dirty ? "dirty" : "clean",
    ].join("\0")
  }

  /** True when a background scan must skip this root instead of re-indexing it. */
  function suppressUnsettled(normalized: string, revision: ZvecGitRevision | undefined): boolean {
    const latch = unsettledRoots.get(normalized)
    if (latch === undefined) return false
    if (!revision) return true
    const fingerprint = revisionFingerprint(revision)
    if (fingerprint !== latch) {
      // Still moving: remember the new position and wait for it to settle.
      unsettledRoots.set(normalized, fingerprint)
      return true
    }
    // Two observations agree: the checkout settled. Grant a fresh budget.
    unsettledRoots.delete(normalized)
    followUpRebuilds.delete(normalized)
    return false
  }

  function clearSettled(normalized: string): void {
    unsettledRoots.delete(normalized)
    followUpRebuilds.delete(normalized)
  }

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
      | "missing-manifest"
      | "missing-provenance"
      | "invalid-provenance"
      | "git-revision-changed"
      | "git-revision-unavailable"
      | "non-git-manifest"
      | "fresh"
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
      return { shouldIndex: true, rebuild: false, reason: "missing-manifest" }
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
      // NOTE: the bare/revision/worktree probe blocks above and in
      // ensureAuthorized are intentionally parallel — keep them in sync;
      // the parity cells in worktree-index.test.ts pin the rejection
      // outcomes of both paths to identical code and message.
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
    return { shouldIndex: false, rebuild: false, revision, reason: "fresh" }
  }

  function enqueueIndex(directory: string, rebuild = false, aggregate = false): Promise<void> {
    const normalized = path.resolve(directory)
    if (disposed) return Promise.resolve()
    const existing = pendingPromises.get(normalized)
    if (rebuild) {
      // A queued-but-not-started task can still be upgraded to a rebuild, so it
      // does not run a delta immediately followed by a rebuild (double work). A
      // task already running cannot change mode, so it needs a follow-up.
      if (existing && runningIndexes.has(normalized)) rebuildAfterRun.add(normalized)
      else forcedRebuild.add(normalized)
    }
    if (existing) return existing

    const task = indexQueue.then(async () => {
      if (disposed) return
      // Record that this root is running before any await, so a concurrent
      // rebuild request is classified as a follow-up rather than a queued-task
      // upgrade that this task would never observe.
      runningIndexes.add(normalized)
      const decision = await decideIndex(normalized, aggregate)
      // Re-read after the await: a concurrent enqueue may have upgraded this
      // queued task to a forced rebuild while decideIndex was in flight.
      const forced = forcedRebuild.has(normalized)
      if (decision.revision) revisionUnavailable.delete(normalized)
      if (!decision.shouldIndex && !forced) {
        clearSettled(normalized)
        return
      }
      const rebuildMode = decision.rebuild || forced
      // The first index of a workspace has no recorded revision, so the
      // post-build comparison below would have nothing to compare against.
      // Read it before the build instead, so a checkout that moves while the
      // first index runs is still detected afterwards.
      const revisionBefore = decision.revision ?? (await getRevision(normalized).catch(() => undefined))
      const operation = rebuildMode ? "rebuild" : "index"
      const reason = forced && !decision.shouldIndex ? "forced-recovery" : decision.reason
      log(`starting zg ${operation} for worktree ${normalized} (${reason})`)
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

      // A checkout can change while a long local embedding run is in
      // progress. Never record the old revision as fresh in that case; schedule
      // a second explicit rebuild after this serialized operation. The dirty
      // digest closes the previous blind spot, where unstaged edits that landed
      // during the pass were not detected. A revision that cannot be read on
      // either side is terminal instead: re-enqueueing would loop forever for a
      // checkout that never gains one (an empty Git checkout), and a Git root
      // listed in `aggregateRoots` is the one exception, because its own
      // manifest is its readiness contract.
      const revisionAfter = await getRevision(normalized).catch(() => undefined)
      if (!revisionBefore || !revisionAfter) {
        // Latch before any throw: this is a checkout whose revision genuinely
        // cannot be read, so the next event must not force another full rebuild.
        revisionUnavailable.add(normalized)
        // Drop a duplicate follow-up queued by a concurrent scan: the latch is
        // the recovery path now, so the finalizer must not run a second build.
        rebuildAfterRun.delete(normalized)
        clearSettled(normalized)
        log(`no readable Git revision for ${normalized}; pausing background reindex until one appears`)
        if (aggregate) {
          if (!(await hasManifest(normalized))) {
            throw new ZvecReadinessError(
              "ZVEC_INDEX_FAILED",
              "zg --index completed without creating .zvec-grep/manifest.json",
            )
          }
          // The manifest pass discharged any forced recovery for this
          // manifest-authorized root; keep the revision latch for background
          // suppression.
          forcedRebuild.delete(normalized)
          clearSettled(normalized)
          return
        }
        throw new ZvecReadinessError(
          "ZVEC_FRESHNESS_UNPROVEN",
          `could not prove Git freshness for ${normalized}; refusing to mark zvec ready`,
        )
      }
      revisionUnavailable.delete(normalized)
      if (!(await hasManifest(normalized))) {
        throw new ZvecReadinessError(
          "ZVEC_INDEX_FAILED",
          "zg --index completed without creating .zvec-grep/manifest.json",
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
          // Keep the obligation in memory as well: the durable marker is the
          // recovery contract, and if it cannot be written, the next pass must
          // still rebuild even when the sidecar appears to match.
          forcedRebuild.add(normalized)
          // Do not let a duplicate request from this failed pass start another
          // build at settlement; the next external scan or gate owns recovery.
          rebuildAfterRun.delete(normalized)
          // Fail closed rather than schedule a rebuild the next process may
          // never perform.
          throw new ZvecReadinessError(
            "ZVEC_FRESHNESS_UNPROVEN",
            `could not mark Engram ZG provenance unverified for ${normalized}: ${message}`,
            { cause: error },
          )
        }
        const attempts = (followUpRebuilds.get(normalized) ?? 0) + 1
        if (attempts > MAX_FOLLOW_UP_REBUILDS) {
          // Stop the background chain. The durable `pending` marker still makes
          // the next external pass reconcile, and the latch keeps a checkout
          // that moves on every event from doing so at event cadence. Drop a
          // duplicate follow-up requested by a concurrent scan so the cap is
          // not bypassed by the finalizer.
          rebuildAfterRun.delete(normalized)
          unsettledRoots.set(normalized, revisionFingerprint(revisionAfter))
          log(
            `Git revision changed during zg ${operation} for ${normalized} more than ${MAX_FOLLOW_UP_REBUILDS} times; leaving provenance unverified until the checkout settles`,
          )
        } else {
          followUpRebuilds.set(normalized, attempts)
          rebuildAfterRun.add(normalized)
          log(`Git revision changed during zg ${operation} for ${normalized}; scheduling a fresh rebuild`)
        }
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
        clearSettled(normalized)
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
      runningIndexes.delete(normalized)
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

  /**
   * Authorize one checkout for a workspace-read tool that does NOT consume
   * the index (#358: managed ripgrep scans the raw workspace). Authorization
   * semantics are identical to `ensureIndexed`'s front half — fail closed on
   * unauthorized roots — plus the same root-eligibility checks `decideIndex`
   * enforces for index-gated tools: bare repositories and non-Git roots not
   * declared in aggregateRoots are refused with ZVEC_ROOT_NOT_AUTHORIZED
   * (#360 review). The probe blocks are parallel to `decideIndex`'s — keep
   * them in sync (see the NOTE there). The freshness wait — manifest,
   * provenance, and the index queue — stays excluded so ripgrep remains
   * available during index saturation.
   */
  async function ensureAuthorized(directory: string, sessionID?: string): Promise<void> {
    const authorization = await authorizeRoot(directory, sessionID)
    if (disposed) {
      throw new ZvecReadinessError("ZVEC_READINESS_FAILED", "worktree indexer is disposed")
    }
    const normalized = authorization.normalized
    let bareRepository = false
    try {
      bareRepository = await isBareRepository(normalized)
    } catch (error) {
      rethrowReadinessError(error)
      const message = error instanceof Error ? error.message : String(error)
      log(`could not determine whether ${normalized} is a bare Git repository: ${message}`)
    }
    if (bareRepository) {
      throw new ZvecReadinessError(
        "ZVEC_ROOT_NOT_AUTHORIZED",
        `bare Git repository ${normalized} is not an authorized zvec workspace; use a non-bare checkout`,
      )
    }
    let revision: ZvecGitRevision | undefined
    try {
      revision = await getRevision(normalized)
    } catch (error) {
      rethrowReadinessError(error)
      const message = error instanceof Error ? error.message : String(error)
      log(`could not inspect Git revision for ${normalized}: ${message}`)
    }
    if (!revision && !authorization.aggregate) {
      let gitWorktree = true
      try {
        gitWorktree = await isGitWorktree(normalized)
      } catch (error) {
        rethrowReadinessError(error)
        const message = error instanceof Error ? error.message : String(error)
        log(`could not determine whether ${normalized} is a Git worktree: ${message}`)
      }
      if (!gitWorktree) {
        // Deliberate, receipted divergence from decideIndex (#360 review):
        // the index path only reaches the non-Git rejection after a manifest
        // exists (missing-manifest short-circuits into a doomed build first,
        // then ZVEC_FRESHNESS_UNPROVEN); this path rejects immediately.
        // Fail-closed, same steady state — a root that would never serve
        // ripgrep is refused one round earlier.
        throw new ZvecReadinessError(
          "ZVEC_ROOT_NOT_AUTHORIZED",
          `non-Git zvec root ${normalized} is not authorized; declare it in worktreeIndex.aggregateRoots`,
        )
      }
    }
  }

  /** Ensure one checkout has a complete index before prompt admission. */
  async function ensureIndexed(directory: string, sessionID?: string): Promise<void> {
    const authorization = await authorizeRoot(directory, sessionID)
    const normalized = authorization.normalized
    if (disposed) throw new ZvecReadinessError("ZVEC_READINESS_FAILED", "worktree indexer is disposed")

    for (let attempt = 1; attempt <= MAX_READINESS_ATTEMPTS; attempt += 1) {
      const pendingIndex = pendingPromises.get(normalized)
      if (pendingIndex) await pendingIndex

      // A latched checkout pays no repeated full index on every gated prompt.
      // Fail closed until a readable revision appears; a fresh read also clears
      // the latch so a checkout that gained its first commit recovers.
      if (revisionUnavailable.has(normalized)) {
        const current = await getRevision(normalized).catch(() => undefined)
        if (!current) {
          // An aggregate root's readiness contract is its regular manifest, not
          // a Git revision. Keep the latch for background suppression, but do
          // not turn it into a readiness failure while that manifest is valid
          // and no recovery is still owed. A missing manifest falls through to
          // the index decision so the background path can recreate it.
          if (authorization.aggregate && !forcedRebuild.has(normalized)) {
            // Eligibility still applies: a path that became a bare repository
            // cannot supply the worktree state freshness requires, even when an
            // old manifest and latch are present.
            let bare = false
            try {
              bare = await isBareRepository(normalized)
            } catch (error) {
              rethrowReadinessError(error)
              const message = error instanceof Error ? error.message : String(error)
              log(`could not determine whether ${normalized} is a bare Git repository: ${message}`)
            }
            // Recheck after the probe: the manifest can disappear while the
            // bare test is pending, and a task can start in the same window.
            if (!bare) {
              const manifestStillPresent = await hasManifest(normalized)
              if (
                manifestStillPresent
                && !forcedRebuild.has(normalized)
                && !pendingPromises.has(normalized)
              ) return
            }
          }
          if (!authorization.aggregate) {
            throw new ZvecReadinessError(
              "ZVEC_FRESHNESS_UNPROVEN",
              `could not prove Git freshness for ${normalized}; refusing to mark zvec ready`,
            )
          }
        } else {
          revisionUnavailable.delete(normalized)
        }
      }

      const decision = await decideIndex(normalized, authorization.aggregate)
      if (!decision.shouldIndex && !forcedRebuild.has(normalized)) {
        // A dirty checkout whose Git enumeration failed has no content digest.
        // Do not admit a gated request on the committed identity alone; a
        // non-Git aggregate has no revision here and is unaffected.
        if (decision.revision?.dirty && !decision.revision.digest) {
          throw new ZvecReadinessError(
            "ZVEC_FRESHNESS_UNPROVEN",
            `could not prove dirty content freshness for ${normalized}; refusing to mark zvec ready`,
          )
        }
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
        const normalized = authorization.normalized
        decision = await decideIndex(normalized, authorization.aggregate)
        // Always decide first, so a root latched with no readable revision is
        // probed again and recovers as soon as Git reports one. Only enqueueing
        // is suppressed.
        if (revisionUnavailable.has(normalized)) {
          const current = decision.revision ?? (await getRevision(normalized).catch(() => undefined))
          if (!current) {
            // An authorized aggregate with a missing manifest can still repair
            // itself in the background; keep the revision latch for suppression
            // once the manifest is valid again.
            if (!(authorization.aggregate && decision.reason === "missing-manifest")) continue
          } else {
            revisionUnavailable.delete(normalized)
          }
        }
        if (!decision.shouldIndex && !forcedRebuild.has(normalized)) continue
        // An unsettled root whose manifest disappeared has no decision revision.
        // Read Git anyway, so two agreeing observations can release the latch
        // and the missing-manifest decision can recreate the index.
        const observedRevision = decision.revision
          ?? (unsettledRoots.has(normalized)
            ? await getRevision(normalized).catch(() => undefined)
            : undefined)
        if (!forcedRebuild.has(normalized) && suppressUnsettled(normalized, observedRevision)) {
          log(`worktree ${normalized} is still moving; waiting for it to settle before the next background index`)
          continue
        }
        enqueueIndex(normalized, decision.rebuild, authorization.aggregate)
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
    ensureAuthorized,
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
