// Stale-worktree cleanup lifecycle for issue #356.
//
// Sessions whose issue is CLOSED and whose PR is MERGED/CLOSED leave their
// worktrees in the OpenCode pool, where Serena keeps serving idle instances
// that compete with live sessions for the process budget. This module
// evaluates candidate worktrees and removes the provably-dead ones.
//
// Safety contract (docs/plans/356-worktree-cleanup.md is the plan of record):
// - Dry-run by default: `apply` must be true in the deployment policy for
//   any destructive action; otherwise the evaluation only logs.
// - Fail closed: canonical checkouts, bare repositories, dirty worktrees,
//   locked worktrees, live sessions, open issues/PRs, unknown GitHub state,
//   and unlanded commits all keep the candidate.
// - Removal is raw `git worktree remove` (never `--force`); OpenCode's
//   `ctx.worktree.remove` is rejected because it delegates to a registered
//   strategy whose side effects are uninspectable. Non-git pool orphans are
//   moved to trash, never deleted in place.
// - Local branches are always preserved.
// - `session.idle` / `worktree.updated` events and a periodic reconcile all
//   trigger evaluation; event routing across sibling directories is not
//   documented by OpenCode, so correctness never depends on it.
import { execFile } from "node:child_process"
import { createHash, randomBytes } from "node:crypto"
import { link, lstat, mkdir, readFile, readdir, rename, rm, stat, utimes, writeFile } from "node:fs/promises"
import { AsyncLocalStorage } from "node:async_hooks"
import { homedir } from "node:os"
import * as path from "node:path"
import type { CleanupMetricEvent } from "./metrics"

export interface WorktreeCleanupPolicy {
  enabled?: boolean
  projects?: string[]
  /** Dry-run default: only with true does the evaluator act. */
  apply?: boolean
  /** Absolute directories scanned for orphan non-git shells and foreign clones. */
  poolDirectories?: string[]
  /** Foreign-repository clones inside a pool are report-only unless true. */
  removeForeignRepositories?: boolean
  /** A session blocks removal while running or active within this window. */
  recentSessionWindowHours?: number
  /** Periodic evaluation floor; also purges expired trash. */
  reconcileIntervalMinutes?: number
  /** Trash entries older than this are purged (age read from the name). */
  trashRetentionDays?: number
}

export const DEFAULT_RECENT_SESSION_WINDOW_HOURS = 48
export const DEFAULT_RECONCILE_INTERVAL_MINUTES = 60
export const DEFAULT_TRASH_RETENTION_DAYS = 14
export const TRASH_DIRECTORY_NAME = ".engram-trash"
const GH_FACTS_TTL_MS = 10 * 60 * 1000
/** Consecutive gh failures before the evaluator backs off gh calls. */
const GH_FAILURE_BACKOFF_THRESHOLD = 3
/** Backoff duration after repeated gh failures; candidates fail closed. */
const GH_BACKOFF_MS = 5 * 60 * 1000
/** Minimum spacing between full evaluations; the policy floor. */
export const MIN_EVALUATION_INTERVAL_MINUTES = 10
const MIN_EVALUATION_INTERVAL_MS = MIN_EVALUATION_INTERVAL_MINUTES * 60_000
const DEBOUNCE_MS = 30_000
const DEFAULT_LOCK_STALE_MS = 2 * 60 * 1000

/** Opt-in per project route, matching the worktreeIndex precedent. */
export function shouldCleanupWorktrees(project: string, policy: WorktreeCleanupPolicy = {}): boolean {
  if (policy.enabled === false) return false
  if (policy.enabled === true) return true
  return policy.projects?.includes(project) === true
}

// ---------------------------------------------------------------------------
// Branch parsing
// ---------------------------------------------------------------------------

export type ParsedReference =
  | { kind: "issue"; number: number }
  | { kind: "pr"; number: number }

/**
 * Validate a parsed number against date-shape guards: 8-digit compact dates
 * and `-MM-DD`/`_MM_DD` remainders are not references; large GitHub numbers
 * parse normally. Applies to every parse form (pr-, prefixed, leading).
 */
function parseReferenceNumber(kind: "issue" | "pr", number: string, remainder: string): ParsedReference | undefined {
  if (/^(19|20)\d{6}$/.test(number)) return undefined
  if (/^[-_]\d{1,2}[-_]\d{1,2}($|[-_])/.test(remainder)) return undefined
  return { kind, number: Number(number) }
}

/**
 * Extract the referenced issue or PR from a branch name. A `pr-`/`pr/`
 * prefix marks a PR number; fix/feat/… prefixes and a leading number mark an
 * issue. Date-shaped numbers are deliberately rejected in every form
 * (`2026-12-22-release`, `2026_12_22_release`, `20260122-hotfix`,
 * `pr-2026-12-22-release`, `fix-2026_12_22_release`): `-MM-DD` remainders
 * and 8-digit compact dates are not references. Large GitHub numbers
 * (`fix-123456`) parse normally. Other ambiguous names return undefined and
 * the candidate is kept — unparseable stale worktrees are a documented
 * residual. The parsed number must still resolve to a real issue via gh
 * before any removal (fail closed on coincidental numbers).
 */
export function parseIssueOrPrNumber(branch: string): ParsedReference | undefined {
  const pr = /^pr[-/](\d+)(?=$|[-_/])/i.exec(branch)
  if (pr) return parseReferenceNumber("pr", pr[1], branch.slice(pr[1].length + 3))
  const prefixed =
    /(?:^|\/)(?:fix|feat|chore|refactor|bugfix|issue|close|patch)[-/](\d+)(?=$|[-_/.])/i.exec(branch)
  if (prefixed) return parseReferenceNumber("issue", prefixed[1], branch.slice(prefixed.index! + prefixed[0].length))
  const leading = /^(\d+)(?=$|[-_])/i.exec(branch)
  if (leading) return parseReferenceNumber("issue", leading[1], branch.slice(leading[1].length))
  return undefined
}

// ---------------------------------------------------------------------------
// Decision function (pure; the whole gate matrix is unit-tested)
// ---------------------------------------------------------------------------

export type WorktreeKind = "git" | "nongit" | "foreign"

export interface GithubFacts {
  issue?: { number: number; state: "open" | "closed" }
  referencedPr?: { number: number; state: "open" | "closed" | "merged" }
  prsByHead: ReadonlyArray<{ state: "open" | "closed" | "merged"; headRefOid: string }>
  openPrsReferencingIssue: number
  error?: string
  /**
   * The error is a data-volume truncation (a full gh result page), not an
   * endpoint failure: it must not advance the gh-failure backoff counter.
   */
  truncated?: boolean
  /**
   * Object-view calls that returned a not-found/empty result. GitHub
   * answers 404 for both non-existent objects and access-denied ones (an
   * unauthenticated evaluator on a private repository), so a steady stream
   * of empties is reported as a metric: the common misconfiguration stays
   * observable instead of silently disabling cleanup.
   */
  emptyResults?: number
}

export interface WorktreeCandidate {
  directory: string
  kind: WorktreeKind
  isCanonical: boolean
  isBare: boolean
  isLocked: boolean
  /** The lock state could not be probed: fail closed (keep). */
  lockUnknown?: boolean
  /**
   * The candidate's branch maps to a gateway route whose deployment policy
   * did not opt into cleanup: cross-route protection (docs/OPENCODE.md).
   */
  routeEnabled?: boolean
  branch?: string
  headSha?: string
  /** undefined when Git enumeration failed (fail closed). */
  dirty?: boolean
  /** undefined when Git enumeration failed (fail closed). */
  commitsRemoteReachable?: boolean
  github?: GithubFacts | "unknown"
  parsed?: ParsedReference
  liveSession: boolean
  insideConfiguredPool: boolean
  removeForeignRepositories: boolean
}

export type CleanupAction = "remove" | "remove-directory" | "keep"

export interface CleanupDecision {
  action: CleanupAction
  reason: string
}

function keep(reason: string): CleanupDecision {
  return { action: "keep", reason }
}

/** Ordered gate matrix from the plan of record; first match wins. */
export function decideWorktreeRemoval(candidate: WorktreeCandidate): CleanupDecision {
  if (candidate.isCanonical) return keep("canonical checkout")
  if (candidate.isBare) return keep("bare repository")
  if (candidate.liveSession) return keep("a live session references the directory")
  if (candidate.kind === "nongit") {
    if (!candidate.insideConfiguredPool) return keep("non-git directory outside a configured pool")
    return { action: "remove-directory", reason: "orphan non-git directory in a configured pool" }
  }
  // git / foreign candidates share the local cleanliness gates.
  if (candidate.dirty === undefined) return keep("Git status unavailable")
  if (candidate.dirty) return keep("dirty worktree")
  if (candidate.lockUnknown) return keep("lock state unavailable")
  if (candidate.isLocked) return keep("locked worktree")
  if (candidate.routeEnabled === false) {
    return keep("branch route did not opt into worktreeCleanup")
  }
  if (candidate.kind === "foreign") {
    if (!candidate.insideConfiguredPool) return keep("foreign repository outside a configured pool")
    if (!candidate.removeForeignRepositories) {
      return keep("foreign repository clone; removeForeignRepositories disabled")
    }
    return { action: "remove-directory", reason: "foreign repository clone in a configured pool" }
  }
  // kind === "git"
  if (candidate.branch === undefined) return keep("detached HEAD or unresolvable branch")
  if (candidate.headSha === undefined) return keep("HEAD unavailable")
  if (candidate.github === undefined || candidate.github === "unknown") {
    return keep("GitHub state unavailable")
  }
  const gh = candidate.github
  if (gh.error) return keep(`GitHub query failed: ${gh.error}`)
  if (gh.prsByHead.some((pr) => pr.state === "open")) return keep("open PR for the head branch")
  if (candidate.parsed === undefined) return keep("branch does not reference an issue or PR")
  if (candidate.parsed.kind === "issue") {
    if (!gh.issue || gh.issue.number !== candidate.parsed.number) {
      return keep("referenced issue unresolvable")
    }
    if (gh.issue.state === "open") return keep("issue open")
    if (gh.openPrsReferencingIssue > 0) return keep("an open PR references the issue")
  } else {
    if (!gh.referencedPr || gh.referencedPr.number !== candidate.parsed.number) {
      return keep("referenced PR unresolvable")
    }
    if (gh.referencedPr.state === "open") return keep("referenced PR open")
  }
  // Landing semantics: squash-merge breaks commit-ancestry counts, so a
  // merged PR with a matching headRefOid counts as landed; otherwise every
  // local commit must be reachable from a remote ref.
  const mergedWithHead = gh.prsByHead.find(
    (pr) => pr.state === "merged" && pr.headRefOid === candidate.headSha,
  )
  if (!mergedWithHead) {
    const hasMergedPr = gh.prsByHead.some((pr) => pr.state === "merged")
    if (hasMergedPr) return keep("commits after the merged PR (local head differs from PR head)")
    if (candidate.commitsRemoteReachable === undefined) return keep("commit reachability unavailable")
    if (!candidate.commitsRemoteReachable) return keep("commits not reachable from remote refs")
  }
  return {
    action: "remove",
    reason:
      candidate.parsed.kind === "issue"
        ? `issue #${candidate.parsed.number} closed and work landed`
        : `PR #${candidate.parsed.number} ${gh.referencedPr?.state} and work landed`,
  }
}

// ---------------------------------------------------------------------------
// Fetchers (typed ok/empty/error; error fails closed and reports health)
// ---------------------------------------------------------------------------

export interface ProcessResult {
  ok: boolean
  stdout: string
  stderr: string
}

export type GhResult<T> =
  | { status: "ok"; data: T }
  | { status: "empty" }
  | { status: "error"; message: string }

// gh's own not-found diagnostics for object-view calls (issue view / pr
// view): "Could not resolve to an Issue" means the object does not exist,
// which is a legitimate empty result. List/search calls never legitimately
// return these diagnostics with a non-zero exit (an empty list is a normal
// `[]` with exit 0), so for them any non-zero exit — including a
// not-found-looking message — fails closed as an error. "Could not resolve
// host" (a network failure) must NOT match for either call shape.
const NOT_FOUND_PATTERN = /not found|no pull requests|could not resolve to (?:an? |a )?(?:issue|pullrequest|pull request|user|repository)/i

export function classifyGhResult<T>(
  result: ProcessResult,
  parse: (raw: string) => T | undefined,
  options: { notFoundIsEmpty?: boolean } = {},
): GhResult<T> {
  if (!result.ok) {
    // Only stderr carries gh's own diagnostics; stdout text is untrusted (a
    // proxy error page containing "not found" must be an error).
    if (options.notFoundIsEmpty && NOT_FOUND_PATTERN.test(result.stderr)) {
      return { status: "empty" }
    }
    return { status: "error", message: result.stderr.trim() || result.stdout.trim() || "gh failed" }
  }
  let parsed: unknown
  try {
    parsed = JSON.parse(result.stdout)
  } catch {
    return { status: "error", message: "malformed gh JSON" }
  }
  const data = parse(parsed as T)
  if (data === undefined) return { status: "error", message: "unexpected gh JSON shape" }
  return { status: "ok", data }
}

function parseStateField(value: unknown): "open" | "closed" | "merged" | undefined {
  const state = (value as { state?: unknown })?.state
  if (state === "OPEN" || state === "open") return "open"
  if (state === "CLOSED" || state === "closed") return "closed"
  if (state === "MERGED" || state === "merged") return "merged"
  return undefined
}

function asNumber(value: unknown): number | undefined {
  return typeof value === "number" ? value : undefined
}

/** Collect the GitHub facts the decision matrix needs for one candidate. */
export async function fetchGithubFacts(options: {
  runGh: (args: string[]) => Promise<ProcessResult>
  repo: string
  branch: string
  parsed: ParsedReference | undefined
}): Promise<GithubFacts | "unknown"> {
  const { runGh, repo, branch, parsed } = options
  const base = ["--repo", repo]
  const facts: GithubFacts = { prsByHead: [], openPrsReferencingIssue: 0 }
  // A full page means the list may be truncated; truncated data must fail
  // closed (error -> keep) instead of silently missing a blocking PR.
  const GH_LIST_LIMIT = 100
  const prs = classifyGhResult(
    await runGh([
      "pr",
      "list",
      ...base,
      "--head",
      branch,
      "--state",
      "all",
      "--json",
      "state,headRefName,headRefOid",
      "--limit",
      String(GH_LIST_LIMIT),
    ]),
    (raw) => {
      const list = raw as Array<{ state?: unknown; headRefOid?: unknown }>
      if (!Array.isArray(list)) return undefined
      const mapped = list.map((item) => ({
        state: parseStateField(item),
        headRefOid: typeof item.headRefOid === "string" ? item.headRefOid : "",
      }))
      return mapped.some((item) => item.state === undefined) ? undefined : mapped
    },
  )
  // A full page means the list may be truncated: report a clear truncation
  // error instead of the generic shape error, so the health metric says
  // what actually happened. Truncated data fails closed (keep) but is NOT
  // an endpoint failure — it must not arm the gh backoff.
  if (prs.status === "ok" && prs.data.length >= GH_LIST_LIMIT) {
    return { ...facts, error: `pr list for head ${branch} truncated at ${GH_LIST_LIMIT} results`, truncated: true }
  }
  if (prs.status === "error") return { ...facts, error: prs.message }
  if (prs.status === "ok") facts.prsByHead = prs.data

  if (parsed?.kind === "issue") {
    const issue = classifyGhResult(
      await runGh(["issue", "view", String(parsed.number), ...base, "--json", "state,number"]),
      (raw) => {
        const state = parseStateField(raw)
        const number = asNumber((raw as { number?: unknown })?.number)
        if (state !== "open" && state !== "closed") return undefined
        if (number === undefined) return undefined
        return { number, state }
      },
      { notFoundIsEmpty: true },
    )
    if (issue.status === "error") return { ...facts, error: issue.message }
    if (issue.status === "empty") return { ...facts, emptyResults: (facts.emptyResults ?? 0) + 1 }
    if (issue.status === "ok") facts.issue = issue.data
    const referencing = classifyGhResult(
      await runGh([
        "pr",
        "list",
        ...base,
        "--state",
        "open",
        "--search",
        `${parsed.number} in:title,body`,
        "--json",
        "number,title,body",
        "--limit",
        String(GH_LIST_LIMIT),
      ]),
      (raw) => {
        // Return the RAW list: truncation must be detected before the
        // word-boundary filter drops entries.
        const list = raw as Array<{ number?: unknown; title?: unknown; body?: unknown }>
        if (!Array.isArray(list)) return undefined
        return list
      },
    )
    // Truncation on the raw page: a full page may hide a blocking PR beyond
    // the first page, filtered or not.
    if (referencing.status === "ok" && referencing.data.length >= GH_LIST_LIMIT) {
      return { ...facts, error: `open-pr search for issue ${parsed.number} truncated at ${GH_LIST_LIMIT} results`, truncated: true }
    }
    if (referencing.status === "error") return { ...facts, error: referencing.message }
    if (referencing.status === "ok") {
      // Word-boundary match: issue 302 must not be satisfied by "1302"
      // or "3020" inside titles or bodies.
      const token = new RegExp(`\\b${parsed.number}\\b`)
      facts.openPrsReferencingIssue = referencing.data.filter(
        (item) => token.test(String(item.title || "")) || token.test(String(item.body || "")),
      ).length
    }
  } else if (parsed?.kind === "pr") {
    const pr = classifyGhResult(
      await runGh(["pr", "view", String(parsed.number), ...base, "--json", "state,number"]),
      (raw) => {
        const state = parseStateField(raw)
        const number = asNumber((raw as { number?: unknown })?.number)
        if (state === undefined || number === undefined) return undefined
        return { number, state }
      },
      { notFoundIsEmpty: true },
    )
    if (pr.status === "error") return { ...facts, error: pr.message }
    if (pr.status === "empty") return { ...facts, emptyResults: (facts.emptyResults ?? 0) + 1 }
    if (pr.status === "ok") facts.referencedPr = pr.data
  }
  return facts
}

// ---------------------------------------------------------------------------
// Path and trash helpers (pure)
// ---------------------------------------------------------------------------

/** True when `child` equals `parent` or lives underneath it. A child whose
 * name merely starts with ".." (legal filename, e.g. `..foo`) is NOT a
 * parent escape: only a real `..` segment or an absolute rel path is. */
export function isPathInside(parent: string, child: string): boolean {
  const rel = path.relative(parent, child)
  if (rel === "") return true
  if (rel === ".." || rel.startsWith(`..${path.sep}`)) return false
  return !path.isAbsolute(rel)
}

/** Trash entry age in ms from the leading epoch-ms name segment, or undefined. */
export function parseTrashEntryAgeMs(name: string): number | undefined {
  const match = /^(\d{10,13})-/.exec(name)
  if (!match) return undefined
  const raw = Number(match[1])
  if (!Number.isFinite(raw)) return undefined
  // Normalize second-precision timestamps to milliseconds.
  return raw < 1e12 ? raw * 1000 : raw
}

// ---------------------------------------------------------------------------
// Lock
// ---------------------------------------------------------------------------

export interface LockRecord {
  pid: number
  /** `ps -o lstart=` output for the holder; mismatch means PID reuse. */
  startedAt: string
  /** Instance-unique nonce: two cleaner instances in ONE process share pid
   * and start time, so the entry name and the record need a component that
   * differs per createWorktreeCleaner() call. */
  nonce?: string
}

export interface LockStealInputs {
  mtimeAgeMs: number
  pidDead: boolean
  startMismatch: boolean | undefined
}

export const LOCK_STEAL_STALE_MS = DEFAULT_LOCK_STALE_MS

/** Steal exactly when `mtimeStale AND (pidDead OR startMismatch)`. */
export function shouldStealLock(inputs: LockStealInputs, staleMs: number = LOCK_STEAL_STALE_MS): boolean {
  if (inputs.mtimeAgeMs < staleMs) return false
  if (inputs.pidDead) return true
  return inputs.startMismatch === true
}

function readProcessStart(pid: number, runPs: (args: string[]) => Promise<ProcessResult>): Promise<string | undefined> {
  return runPs(["-o", "lstart=", "-p", String(pid)]).then((result) =>
    result.ok ? result.stdout.trim() || undefined : undefined,
  )
}

/** Probe a lock-holder pid: "dead" (ESRCH proves it) | "live" (kill
 * succeeded, or EPERM — the process exists but is not ours) | "unknown"
 * (fail closed). Shared by the generations core's sweeps and the
 * lock-directory sidecar sweep so the probe contract lives in one place. */
export function probeLockHolder(
  kill: (pid: number, signal: 0) => void,
  pid: number,
): "dead" | "live" | "unknown" {
  try {
    kill(pid, 0)
  } catch (error) {
    // EPERM means the process exists but is not ours: alive. Only ESRCH
    // proves the holder dead; anything else is unknown-and-kept.
    const code = (error as NodeJS.ErrnoException).code
    if (code === "ESRCH") return "dead"
    if (code === "EPERM") return "live"
    return "unknown"
  }
  return "live"
}

/** Parse a lock record from raw bytes; undefined when absent or garbage.
 * Single source of truth for the ownership-check contract (read → parse →
 * compare) used by acquisition, release, and the heartbeat. */
export function parseLockRecord(raw: string | undefined): Partial<LockRecord> | undefined {
  if (raw === undefined) return undefined
  try {
    const parsed: unknown = JSON.parse(raw)
    // `null` parses successfully but is not a record; so do primitives
    // ("5", "\"x\""). Returning undefined keeps every caller's fail-closed
    // guard working instead of throwing on a null deref.
    if (parsed === null || typeof parsed !== "object") return undefined
    return parsed as Partial<LockRecord>
  } catch {
    return undefined
  }
}

/**
 * Strip userinfo credentials from a remote URL at parse time
 * (`https://user:token@github.com/o/r` → `https://github.com/o/r`), so no
 * downstream consumer (repo anchors, hashes, log lines, metrics) ever sees
 * credential text. scp-style `user@host:` carries no password and is left
 * intact.
 */
export function stripRemoteCredentials(url: string): string {
  // `[^/]*@` backtracks to the LAST `@` before the first `/`, so a password
  // containing `@` is stripped whole (`user:p@ss@host` → `host`).
  return url.replace(/^(https?|ssh|git|file):\/\/[^/]*@/i, "$1://")
}

/**
 * Parse a GitHub `owner/repo` slug from a git remote URL. Host-anchored:
 * `https://github.com/o/r`, scp-style `git@github.com:o/r`, or
 * `ssh://git@github.com/o/r`. Dots are legal in repository names
 * (`my.repo`); only a trailing `.git` is stripped. Any other host
 * (gitlab, internal mirrors) or an unparseable URL yields undefined, so
 * candidates fail closed (kept).
 */
export function parseGitHubSlug(url: string): string | undefined {
  // Host-anchored: github.com must be the AUTHORITY (host) of the URL, not a
  // path segment on another host (`gitlab.internal/github.com/o/r` and
  // `ssh://git@mirror.example.com/github.com/o/r` yield undefined). Matching
  // the authority requires github.com to follow the scheme separator (//)
  // plus optional userinfo, or an scp-style `user@github.com:` prefix.
  const match =
    /^(?:[a-z]+:\/\/(?:[^/@\s]+@)?)github\.com[/:]([^/\s]+)\/([^\s/]+?)(?:\.git)?$/i.exec(url) ||
    /^(?:[^@\s]+@)github\.com:([^/\s]+)\/([^\s/]+?)(?:\.git)?$/i.exec(url)
  return match ? `${match[1]}/${match[2]}` : undefined
}

/** Injected filesystem surface for takeOverStaleLock so tests can control
 * the contender schedule (interleavings) deterministically. */
export interface LockTakeoverOps {
  rename: (from: string, to: string) => Promise<void>
  /** Atomic non-overwriting restore: fails when `to` already exists. */
  link: (from: string, to: string) => Promise<void>
  readFile: (path: string) => Promise<string>
  stat: (path: string) => Promise<{ mtimeMs: number }>
  rm: (path: string) => Promise<void>
  writeExclusive: (path: string, content: string) => Promise<void>
  now: () => number
}

export interface LockTakeoverInput {
  lockPath: string
  /** The exact raw record content judged stale (structured path); undefined
   * for a malformed record (staleness of the renamed file decides). */
  expectedRaw: string | undefined
  /** Staleness threshold: a renamed lock whose mtime is fresher than this
   * window was replaced by a contender and must be restored. */
  staleMs: number
  /** The new lock content this holder writes on success. */
  newRecord: string
  ops: LockTakeoverOps
  /** Observable cleanup: leftover sidecar debris must not fail silently. */
  log?: (message: string) => void
}

/**
 * Rename-based stale-lock takeover: atomic for the unlink window. The
 * rename itself is the winner election — if a contender replaced the lock
 * after our staleness judgment, the renamed content (fresh mtime, or a
 * record differing from the one judged stale) is restored and the takeover
 * fails. The lock file is never unlinked without the atomic rename step.
 */
export async function takeOverStaleLock(input: LockTakeoverInput): Promise<boolean> {
  const { lockPath, expectedRaw, staleMs, newRecord, ops } = input
  const stalePath = `${lockPath}.stale-${process.pid}`
  try {
    await ops.rename(lockPath, stalePath)
  } catch {
    return false // A contender already removed or replaced it.
  }
  let restore = false
  try {
    const stats = await ops.stat(stalePath)
    if (ops.now() - stats.mtimeMs < staleMs) {
      // The renamed lock is FRESHER than the staleness window: it is a
      // contender's replacement, not the record we judged stale.
      restore = true
    } else if (expectedRaw !== undefined) {
      const raw = await ops.readFile(stalePath)
      if (raw !== expectedRaw) {
        // Structured path: the complete record must match the one judged
        // stale; anything else is a replacement holder's lock.
        restore = true
      }
    }
  } catch (error) {
    // Validation of the captured copy FAILED (EIO/EMFILE...): the copy may
    // be a contender's LIVE replacement that landed between the staleness
    // verdict and the rename. The pre-rename verdict cannot be trusted for
    // a record we could not re-verify — destroying it would delete a live
    // holder's lock and let two evaluators proceed. Treat it as a
    // replacement: restore below and report failed recovery.
    restore = true
    const message = error instanceof Error ? error.message : String(error)
    ;(input.log || (() => {}))(
      `[engram-plugin] worktree-cleanup could not validate captured lock ${stalePath}: ${message}`,
    )
  }
  if (restore) {
    try {
      await ops.link(stalePath, lockPath)
    } catch (error) {
      if ((error as NodeJS.ErrnoException).code !== "EEXIST") {
        // Unexpected failure (hardlink-incapable filesystem, vanished copy):
        // retain the captured file — the displaced holder's record must not
        // be destroyed while lockPath is empty — and report failed recovery.
        const message = error instanceof Error ? error.message : String(error)
        ;(input.log || (() => {}))(
          `[engram-plugin] worktree-cleanup could not restore captured lock ${stalePath}: ${message}`,
        )
        return false
      }
      /* lockPath occupied by a successor: the successor's lock stands */
    }
    // Best effort, but observable: leftover sidecar debris is swept by the
    // next acquireLock; a silent failure here must not hide EPERM/EACCES.
    await ops.rm(stalePath).catch((error: unknown) => {
      const message = error instanceof Error ? error.message : String(error)
      ;(input.log || (() => {}))(
        `[engram-plugin] worktree-cleanup could not remove captured lock copy ${stalePath}: ${message}`,
      )
    })
    return false
  }
  let written = false
  try {
    await ops.writeExclusive(lockPath, newRecord)
    written = true
    await ops.rm(stalePath)
    return true
  } catch {
    // If our record landed, the takeover SUCCEEDED even when the stale-copy
    // cleanup failed: reporting failure would leak a lock nobody releases.
    if (written) return true
    // Another contender wrote first: leave their lock in place.
    try {
      await ops.rm(stalePath)
    } catch {
      /* best effort */
    }
    return false
  }
}

// ---------------------------------------------------------------------------
// Generations lock (per-holder entries; #362 stale-lock atomicity)
// ---------------------------------------------------------------------------

/** Injected filesystem/process surface so tests can script interleavings. */
export interface GenerationsLockOps {
  readdir(dir: string): Promise<string[]>
  readFile(path: string): Promise<string>
  stat(path: string): Promise<{ mtimeMs: number }>
  rm(path: string): Promise<void>
  rename(from: string, to: string): Promise<void>
  /** Atomic non-overwriting restore (fails EEXIST when `to` exists). */
  link(from: string, to: string): Promise<void>
  writeFileExclusive(path: string, content: string): Promise<void>
  /** Atomic creation: write `temp` fully, then rename onto `final`. The
   * final name is never visible mid-write, so a concurrent sweeper can
   * never observe an empty entry. */
  writeTempRename(temp: string, final: string, content: string): Promise<void>
  /** Refresh a path's timestamps (adoption of a stale leftover tombstone
   * must not leave a stale mtime for a pre-generations build to steal). */
  utimes(path: string, atime: Date, mtime: Date): Promise<void>
  kill(pid: number, signal: 0): void
  ps(pid: number): Promise<string | undefined>
  now(): number
  log?: (message: string) => void
  logMetric?: (event: unknown) => void
}

export interface GenerationsLockInput {
  entriesDir: string
  /** Legacy single-file lock path. Maintained as a tombstone while this
   * instance holds, so pre-generations builds sharing the lock directory
   * keep backing off from it during mixed-version rolling upgrades. */
  legacyPath: string
  record: LockRecord
  staleMs: number
  ops: GenerationsLockOps
  /** May this acquire remove THIS record's own leftover entry/temp as
   * debris? The caller must pass false while an evaluation in the same
   * process may still be holding the lock (the entry name embeds the
   * holder's pid+start+nonce, so a concurrent same-instance acquire cannot
   * otherwise distinguish its sibling's live entry from debris). */
  sweepOwnDebris?: boolean
}

export interface GenerationsLockHandle {
  held: true
  entryPath: string
  tempPath: string
  /** The NORMALIZED record actually serialized into the entry and the
   * tombstone (a nonce is generated when the input record omitted one) —
   * the heartbeat's ownership comparison must use this, not the input. */
  record: LockRecord
}

/**
 * Capture-sweep one stale path atomically: rename it out (the rename is the
 * winner election), re-verify staleness on the captured copy (mtime survives
 * rename), then either discard it (stale) or restore it via link() — which
 * refuses to clobber a successor — and back off (fresh). Used by the
 * malformed-ENTRY sweep in acquireGenerationsLock AND by the pre-generations
 * old-form single-file sweep (legacyLockFilename path); the NEW-form legacy
 * tombstone at `lockPath` uses takeOverStaleLock instead. A live or fresh
 * path is never destroyed.
 *
 * Returns "swept" (stale confirmed, copy discarded), "contender" (the copy
 * was fresh or replaced mid-window, a successor occupies the target, or the
 * restore failed with the copy retained — in every case the caller must
 * treat the path as a live contender and back off), or "vanished" (the
 * rename failed: nothing was captured, nothing stands).
 */
export async function captureSweepStale(input: {
  target: string
  claimPath: string
  /** The exact raw bytes read before the capture; a mismatch on the
   * captured copy means the file was replaced between read and rename. */
  expectedRaw: string | undefined
  staleMs: number
  ops: Pick<GenerationsLockOps, "rename" | "readFile" | "stat" | "rm" | "link" | "now">
  log?: (message: string) => void
}): Promise<"swept" | "contender" | "vanished"> {
  const { target, claimPath, expectedRaw, staleMs, ops } = input
  const log = input.log || (() => {})
  try {
    await ops.rename(target, claimPath)
  } catch (error) {
    // ENOENT: nothing stands at the target — safe to proceed. Any other
    // failure (EPERM/EACCES/EXDEV...) means the target STILL STANDS but
    // could not be captured: fail closed so the caller backs off instead
    // of treating an unsweepable live path as gone.
    if ((error as NodeJS.ErrnoException).code === "ENOENT") return "vanished"
    const message = error instanceof Error ? error.message : String(error)
    log(`[engram-plugin] worktree-cleanup could not capture lock ${target}: ${message}`)
    return "contender"
  }
  let stale = true
  try {
    const stats = await ops.stat(claimPath)
    if (ops.now() - stats.mtimeMs < staleMs) {
      stale = false // fresh: a live writer may own it
    } else if (expectedRaw !== undefined) {
      const raw = await ops.readFile(claimPath)
      if (raw !== expectedRaw) stale = false // replaced between read and rename
    }
  } catch (error) {
    // Validation of the captured copy FAILED (EIO/EMFILE...): the copy may
    // be a contender's LIVE record that replaced the target between the
    // pre-capture read and the rename. The pre-capture staleness verdict
    // cannot be trusted for a record we could not re-verify — deleting the
    // copy would destroy a live holder's lock (its next ownership check
    // aborts the evaluation, but the lock is already gone). Treat the copy
    // as NOT stale so it is restored/retained below and report contender.
    stale = false
    const message = error instanceof Error ? error.message : String(error)
    log(`[engram-plugin] worktree-cleanup could not validate captured lock ${claimPath}: ${message}`)
  }
  if (!stale) {
    // Restore without clobbering: link() fails EEXIST when a successor
    // already occupies the target, so its lock always stands.
    let restored = false
    try {
      await ops.link(claimPath, target)
      restored = true
    } catch (error) {
      if ((error as NodeJS.ErrnoException).code === "EEXIST") {
        restored = true // target occupied by a successor: its lock stands
      } else {
        // EXDEV/EPERM/EACCES...: the restore did NOT happen. RETAIN the
        // captured copy — destroying it would leave a live holder with no
        // lock and no successor either — and make the failure observable.
        const message = error instanceof Error ? error.message : String(error)
        log(`[engram-plugin] worktree-cleanup could not restore captured lock ${claimPath}: ${message}`)
      }
    }
    if (restored) {
      await ops.rm(claimPath).catch(() => {})
    }
    return "contender"
  }
  await ops.rm(claimPath).catch((error: unknown) => {
    const message = error instanceof Error ? error.message : String(error)
    log(`[engram-plugin] worktree-cleanup could not remove captured lock copy ${claimPath}: ${message}`)
  })
  return "swept"
}

/**
 * Filename of the pre-generations single-file lock: revision 49df4b9's
 * construction, byte-identical BY CONTRACT (a drift would make this build
 * silently stop finding a live old-form holder's lock, failing coordination
 * open in the dangerous direction). Exported so the tests pin it against a
 * literal expected filename instead of duplicating the formula.
 */
export function legacyLockFilename(anchor: string): string {
  return `${anchor.replace(/[^a-z0-9-]/gi, "-").slice(0, 48)}-${createHash("sha256")
    .update(anchor)
    .digest("hex")
    .slice(0, 16)}.lock`
}

/**
 * Sweep one capture-claim sidecar (`.stale-<pid>` / `.release-<pid>`). The
 * suffix embeds the CAPTURER's pid, not the record owner's, so an own-pid
 * claim is not necessarily own-record debris: captureSweepStale and
 * removeOwnRecordAt RETAIN a captured FOREIGN record when its restoration
 * fails, and deleting that as debris would destroy a live contender's lock.
 * Removable: a claim whose content is provably the owner's own record, a
 * malformed one (that is what the capture protocol was sweeping), or a
 * foreign one successfully recovered to its base path (restored, or a
 * successor already occupies the base). Retained: a foreign record whose
 * recovery failed, and any unreadable claim (fail closed).
 */
export async function sweepCaptureClaim(input: {
  claimPath: string
  ownerPid: number
  ops: Pick<GenerationsLockOps, "readFile" | "rm" | "link">
  log?: (message: string) => void
}): Promise<void> {
  const { claimPath, ownerPid, ops } = input
  const log = input.log || (() => {})
  let raw: string | undefined
  try {
    raw = await ops.readFile(claimPath)
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === "ENOENT") return // vanished: nothing to sweep
    // Unreadable claim may be a retained foreign record: fail closed.
    const message = error instanceof Error ? error.message : String(error)
    log(`[engram-plugin] worktree-cleanup retained unreadable lock claim ${claimPath}: ${message}`)
    return
  }
  const parsed = parseLockRecord(raw)
  if (parsed === undefined || parsed.pid === ownerPid) {
    // Malformed capture debris, or provably our own record: removable.
    await ops.rm(claimPath).catch(() => {})
    return
  }
  // Retained FOREIGN record: recover it to the base path without
  // clobbering; a successor at the base means the claim is spent.
  const base = claimPath.replace(/\.(?:stale|release)-\d+$/, "")
  try {
    await ops.link(claimPath, base)
    await ops.rm(claimPath).catch(() => {})
  } catch (error) {
    const code = (error as NodeJS.ErrnoException).code
    if (code === "ENOENT") {
      // The claim vanished between the read and the link (a concurrent
      // sweeper took it): nothing is retained and the base was never
      // probed — returning silently avoids a misleading "retained" log.
      return
    }
    if (code === "EEXIST") {
      // A successor already holds the base: the record is not lost.
      await ops.rm(claimPath).catch(() => {})
    } else {
      const message = error instanceof Error ? error.message : String(error)
      log(`[engram-plugin] worktree-cleanup retained foreign lock claim ${claimPath}: ${message}`)
    }
  }
}

/**
 * Rename-based removal of our own record at a shared lock path: read-verify
 * first (skip entirely when the path already belongs to someone else), then
 * rename (the winner election), re-verify the sidecar content, and delete
 * only when it is still ours — a foreign replacement mid-window is
 * restored via link(), which refuses to clobber a successor. Shared by the
 * generations core's tombstone release (injected ops) and the wiring's
 * release (real fs), so both stay in lockstep on the contract.
 */
export async function removeOwnRecordAt(input: {
  target: string
  claimPath: string
  pid: number
  startedAt: string
  nonce?: string
  ops: {
    rename: (from: string, to: string) => Promise<void>
    readFile: (path: string) => Promise<string>
    rm: (path: string) => Promise<void>
    link: (from: string, to: string) => Promise<void>
  }
  log?: (message: string) => void
}): Promise<void> {
  const { target, claimPath, ops } = input
  const own = (parsed: Partial<LockRecord> | undefined): boolean =>
    Boolean(
      parsed &&
        parsed.pid === input.pid &&
        parsed.startedAt === input.startedAt &&
        (parsed.nonce ?? "") === (input.nonce ?? ""),
    )
  // Pre-read: never rename a path that is already foreign (the rename
  // window would briefly vacate the path for a pre-generations acquire).
  if (!own(parseLockRecord(await ops.readFile(target).catch(() => undefined)))) return
  try {
    await ops.rename(target, claimPath)
  } catch {
    return // vanished or unrenamable: nothing to release
  }
  const sidecar = parseLockRecord(await ops.readFile(claimPath).catch(() => undefined))
  if (own(sidecar)) {
    await ops.rm(claimPath).catch((error: unknown) => {
      const message = error instanceof Error ? error.message : String(error)
      input.log?.(`[engram-plugin] worktree-cleanup could not remove own lock copy ${claimPath}: ${message}`)
    })
    return
  }
  // Foreign replacement mid-window: restore without clobbering.
  let restored = false
  try {
    await ops.link(claimPath, target)
    restored = true
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === "EEXIST") {
      restored = true // target occupied by a successor: its lock stands
    } else {
      // EXDEV/EPERM/EACCES...: the restore did NOT happen. RETAIN the
      // captured copy — destroying it would leave a live foreign holder
      // with no lock and no successor either — and make it observable.
      const message = error instanceof Error ? error.message : String(error)
      input.log?.(`[engram-plugin] worktree-cleanup could not restore captured lock ${claimPath}: ${message}`)
    }
  }
  if (restored) {
    await ops.rm(claimPath).catch(() => {})
  }
}

/**
 * Per-holder generations acquisition. Contenders NEVER capture, rename, or
 * unlink another live holder's entry: the sweep removes an entry only when
 * its holder is provably dead (ESRCH) or PID-reused (ps start mismatch),
 * and entry names embed pid+start+nonce, so a reused PID writes a different
 * name and can never collide with a live process's entry. Malformed entries
 * are swept only through the atomic capture protocol and only when stale.
 *
 * Mutual exclusion comes from write-then-rescan: for two contenders to both
 * hold, neither's post-write rescan may see the other — but the second
 * writer's rescan follows its own write, which follows the first writer's
 * write, hence sees the first entry and backs off. A paused evaluator is
 * safe by construction: its entry persists and its pid stays alive, so
 * every contender backs off until the holder dies.
 *
 * The legacy single-file path is kept as a TOMBSTONE: while this instance
 * holds, the legacy file carries our record (the heartbeat keeps it
 * fresh), so a pre-generations build sharing the lock directory backs off
 * exactly as it did before. Dead/stale legacy holders are swept through
 * the same capture protocol — never a bare unlink — so a paused-but-live
 * legacy holder is never displaced either.
 */
export async function acquireGenerationsLock(input: GenerationsLockInput): Promise<GenerationsLockHandle | { held: false }> {
  const { entriesDir, legacyPath, record, staleMs, ops } = input
  const sweepOwnDebris = input.sweepOwnDebris !== false
  const log = ops.log || (() => {})
  const logMetric = ops.logMetric || (() => {})
  // Normalize the nonce ONCE, GENERATING one when the record omits it: a
  // nonce-less record would make ownMatch compare (parsed.nonce ?? "") ===
  // "" — matching a pre-generations build's nonce-less legacy tombstone
  // whenever pid+start coincide. A generated nonce makes every record
  // instance-unique and the serialized form always round-trips.
  const nonce = record.nonce ?? randomBytes(4).toString("hex")
  const normalizedRecord: LockRecord = { pid: record.pid, startedAt: record.startedAt, nonce }
  const starthash = record.startedAt
    ? createHash("sha256").update(record.startedAt).digest("hex").slice(0, 8)
    : "0"
  const entryName = `${record.pid}-${starthash}-${nonce}.lock`
  const entryPath = path.join(entriesDir, entryName)
  const tempPath = `${entryPath}.tmp-${record.pid}-${nonce}`
  const recordJSON = `${JSON.stringify(normalizedRecord)}\n`
  const ownMatch = (parsed: Partial<LockRecord> | undefined): boolean =>
    Boolean(
      parsed &&
        parsed.pid === normalizedRecord.pid &&
        parsed.startedAt === normalizedRecord.startedAt &&
        (parsed.nonce ?? "") === nonce,
    )

  /** Read and parse the record at `target`; undefined when absent/garbage. */
  const readRecordAt = async (target: string): Promise<Partial<LockRecord> | undefined> =>
    parseLockRecord(await ops.readFile(target).catch(() => undefined))

  // True once a won legacy takeover (or our own leftover) has written OUR
  // record to legacyPath. Every back-off after that point must remove the
  // tombstone — otherwise our live pid blocks every contender while we hold
  // nothing, leaking the lock until this process exits.
  let tombstoneOurs = false
  const releaseTombstone = async (): Promise<void> => {
    if (!tombstoneOurs) return
    await removeOwnRecordAt({
      target: legacyPath,
      claimPath: `${legacyPath}.release-${record.pid}`,
      pid: normalizedRecord.pid,
      startedAt: normalizedRecord.startedAt,
      nonce,
      ops,
      log,
    })
  }
  const backoff = async (): Promise<{ held: false }> => {
    await releaseTombstone()
    return { held: false }
  }

  /** Probe a foreign pid via the shared contract. */
  const probeHolder = (pid: number): "dead" | "live" | "unknown" => probeLockHolder(ops.kill, pid)

  /** Classify one snapshot of a foreign entry. Returns the kind plus the
   * raw bytes read (the caller reuses them as the capture identity check,
   * avoiding a second read that could race a concurrent replacement). */
  const classifyForeign = async (
    target: string,
  ): Promise<{
    kind: "sweep" | "sweep-malformed" | "contender" | "skip"
    raw: string | undefined
    pid?: number
    mtimeAgeMs?: number
  }> => {
    let mtimeMs: number
    try {
      mtimeMs = (await ops.stat(target)).mtimeMs
    } catch (error) {
      // Only confirmed absence (ENOENT — vanished between readdir and
      // stat) is conclusive: skip. Transient errors (EIO, EMFILE...) could
      // hide a live holder: fail closed as a contender — observably, since
      // a persistent error would otherwise block acquisition silently.
      if ((error as NodeJS.ErrnoException).code === "ENOENT") {
        return { kind: "skip", raw: undefined }
      }
      const message = error instanceof Error ? error.message : String(error)
      log(`[engram-plugin] worktree-cleanup skipped evaluation: lock entry unstatable (${target}: ${message})`)
      return { kind: "contender", raw: undefined }
    }
    let raw: string | undefined
    let readFailed = false
    try {
      raw = await ops.readFile(target)
    } catch (error) {
      // Only a confirmed read failure on a PRESENT file makes the record
      // unreadable (the malformed path, below). ENOENT means it vanished:
      // skip. Any other error (EIO, EMFILE...) could hide a live holder's
      // record: fail closed as a contender — observably.
      if ((error as NodeJS.ErrnoException).code === "ENOENT") {
        return { kind: "skip", raw: undefined }
      }
      readFailed = true
      const message = error instanceof Error ? error.message : String(error)
      log(`[engram-plugin] worktree-cleanup skipped evaluation: lock entry unreadable (${target}: ${message})`)
    }
    if (readFailed) return { kind: "contender", raw: undefined }
    const parsed = parseLockRecord(raw)
    // Malformed is decided by CONTENT alone: unparseable JSON, or a record
    // without a usable pid, always routes to the stale-gated atomic capture
    // path. (The entry NAME also embeds a pid, but trusting it here would
    // let a stale garbage-content entry be plain-rm'ed without the capture
    // protocol's identity check.)
    const contentPid = typeof parsed?.pid === "number" ? parsed.pid : NaN
    if (!(Number.isInteger(contentPid) && contentPid > 0)) {
      // Malformed: only a STALE one is sweepable, and only through the
      // atomic capture protocol — a fresh-mtime malformed entry may be
      // mid-write or momentarily unreadable, so it counts as a contender
      // and we back off.
      if (ops.now() - mtimeMs < staleMs) {
        return { kind: "contender", raw, mtimeAgeMs: ops.now() - mtimeMs }
      }
      return { kind: "sweep-malformed", raw }
    }
    const pid = contentPid
    const holderState = probeHolder(pid)
    if (holderState === "dead") return { kind: "sweep", raw }
    if (holderState === "unknown") return { kind: "contender", raw, pid, mtimeAgeMs: ops.now() - mtimeMs }
    // Live pid: PID reuse (recorded start differs from the live process's
    // start) proves the recorded holder is gone. Entry names embed the
    // start hash, so the reused process's own entry has a different name —
    // removing this one can never touch it. A ps-probe failure is unknown,
    // never a mismatch: kept.
    const recordedStart = typeof parsed.startedAt === "string" ? parsed.startedAt : ""
    const currentStart = await ops.ps(pid).catch(() => undefined)
    if (recordedStart && currentStart !== undefined && currentStart !== recordedStart) {
      return { kind: "sweep", raw }
    }
    return { kind: "contender", raw, pid, mtimeAgeMs: ops.now() - mtimeMs }
  }

  const sweepDir = async (dir: string, filter: (name: string) => boolean): Promise<boolean> => {
    let names: string[]
    try {
      names = await ops.readdir(dir)
    } catch {
      // Unreadable directory: a live contender may be invisible inside it,
      // so fail CLOSED (report a contender and back off).
      return true
    }
    let contender = false
    for (const name of names) {
      if (!filter(name)) continue
      const target = path.join(dir, name)
      // Our OWN debris from a failed release or a crashed acquire: the
      // entry/temp name embeds this instance's pid+start+nonce. Safe to
      // remove ONLY when no evaluation in this instance can still be
      // holding (the caller gates this via sweepOwnDebris); a sibling
      // evaluation's live entry must be classified as a contender instead,
      // or two concurrent same-instance acquires could both proceed.
      if (sweepOwnDebris && (name === entryName || name === path.basename(tempPath))) {
        await ops.rm(target).catch(() => {})
        continue
      }
      if (name === entryName || name === path.basename(tempPath)) {
        // Own-named but not sweepable: a sibling evaluation in this very
        // instance holds it. Fail closed — and observably.
        contender = true
        log(`[engram-plugin] worktree-cleanup skipped evaluation: lock held by a concurrent evaluation in this process`)
        continue
      }
      // Crash-orphaned temp files: sweep only when the embedded pid is
      // provably dead; a live pid may still be mid-write — except our OWN
      // pid: acquires are serialized by the caller's mutex, so an
      // own-named temp can only be debris from a previous failed run.
      const tempMatch = /\.tmp-(\d+)(?:-|$)/.exec(name)
      if (tempMatch) {
        const pid = Number(tempMatch[1])
        if (Number.isInteger(pid) && pid > 0 && (pid === record.pid || probeHolder(pid) === "dead")) {
          await ops.rm(target).catch(() => {})
        }
        continue
      }
      // Crash-orphaned capture claims (`.stale-<pid>`): dead pids are swept,
      // and our OWN claims go through sweepCaptureClaim — an own-named
      // claim can hold a retained FOREIGN record (a failed restore), which
      // must be recovered, not deleted as debris.
      const claimMatch = /\.stale-(\d+)$/.exec(name)
      if (claimMatch) {
        const pid = Number(claimMatch[1])
        if (Number.isInteger(pid) && pid > 0 && (pid === record.pid || probeHolder(pid) === "dead")) {
          await sweepCaptureClaim({ claimPath: target, ownerPid: record.pid, ops, log }).catch(() => {})
        }
        continue
      }
      if (!/\.lock$/.test(name)) continue
      const { kind, raw, pid, mtimeAgeMs } = await classifyForeign(target)
      if (kind === "skip") continue
      if (kind === "contender") {
        contender = true
        // Observable, matching the legacy-tombstone branch: a live sibling
        // evaluator must never make cleanup look silently dead.
        if (pid !== undefined) {
          if (mtimeAgeMs !== undefined && mtimeAgeMs >= staleMs) {
            logMetric({ kind: "worktree_cleanup_lock_held", ts: new Date(ops.now()).toISOString(), lockPath: target, holderPid: pid, mtimeAgeMs })
          }
          log(`[engram-plugin] worktree-cleanup skipped evaluation: lock held by live pid ${pid}`)
        } else {
          log(`[engram-plugin] worktree-cleanup skipped evaluation: lock entry not sweepable (${target})`)
        }
        continue
      }
      if (kind === "sweep") {
        // Well-formed sweepable entry: the name embeds pid+start, so a
        // reused pid's own entry can never be this path — plain rm is safe.
        await ops.rm(target).catch(() => {})
      } else {
        // Stale malformed entry: atomic capture protocol (the rename is the
        // winner election; a fresh replacement is restored via link).
        const outcome = await captureSweepStale({
          target,
          claimPath: `${target}.stale-${record.pid}`,
          expectedRaw: raw,
          staleMs,
          ops,
          log,
        })
        // "contender": the captured copy was fresh or replaced mid-window
        // (or a successor occupies the target) — exactly the fail-closed
        // verdict classifyForeign gives fresh malformed entries, so the
        // sweep must report it rather than swallow it.
        if (outcome === "contender") {
          contender = true
          log(`[engram-plugin] worktree-cleanup skipped evaluation: lock entry not sweepable (${target})`)
        }
      }
    }
    return contender
  }

  // -- sweep phase ---------------------------------------------------------
  // Legacy single-file lock (pre-generations builds + our own tombstone).
  const takeoverOps = {
    rename: ops.rename,
    link: ops.link,
    readFile: ops.readFile,
    stat: ops.stat,
    rm: ops.rm,
    writeExclusive: ops.writeFileExclusive,
    now: ops.now,
  }
  /** Capture-sweep the stale legacy holder and write our tombstone in one
   * atomic step. Returns false when a live holder stands at legacyPath
   * (fresh/replaced captured copy) — the caller must back off. */
  const takeOverLegacy = async (raw: string | undefined, stealLog: string): Promise<boolean> => {
    const won = await takeOverStaleLock({
      lockPath: legacyPath,
      expectedRaw: raw,
      staleMs,
      newRecord: recordJSON,
      ops: takeoverOps,
      log,
    })
    if (won) {
      tombstoneOurs = true
      log(stealLog)
    } else {
      log(`[engram-plugin] worktree-cleanup skipped evaluation: legacy lock held by a live holder`)
    }
    return won
  }
  // Only the READ/STAT is guarded: the decision logic below must not have
  // its back-off returns swallowed as "no legacy lock" by a throwing
  // injected log/logMetric callback.
  let raw: string | undefined
  let legacyStats: { mtimeMs: number } | undefined
  try {
    try {
      raw = await ops.readFile(legacyPath)
    } catch {
      raw = undefined // absent, unreadable, or a directory (EISDIR)
    }
    legacyStats = await ops.stat(legacyPath)
  } catch {
    legacyStats = undefined // no legacy lock: proceed
  }
  if (legacyStats) {
    const stats = legacyStats
    const parsed = parseLockRecord(raw)
    if (ownMatch(parsed) && sweepOwnDebris) {
      // Our own leftover tombstone from a previous acquire (no evaluation
      // in this instance is holding): adopted, and its mtime refreshed —
      // a stale mtime would let a pre-generations build's steal check pass
      // before our first heartbeat. When a sibling evaluation IS holding
      // (sweepOwnDebris false), the tombstone belongs to it — fall through
      // to the well-formed branch, which sees our own live pid and backs
      // off WITHOUT touching the tombstone.
      tombstoneOurs = true
      const stamp = new Date(ops.now())
      await ops.utimes(legacyPath, stamp, stamp).catch(() => {})
    } else {
      const pid = typeof parsed?.pid === "number" ? parsed.pid : NaN
      const pidOk = Number.isInteger(pid) && pid > 0
      const wellFormed = parsed !== undefined && pidOk
      if (!wellFormed) {
        // Malformed legacy (unparseable content, a directory at the path,
        // or a record with no usable pid — `{pid:null}` must not block
        // acquisition forever): only a STALE one is sweepable through the
        // capture protocol; a fresh one may be a live pre-generations
        // holder, so it counts as a contender.
        const mtimeAgeMs = ops.now() - stats.mtimeMs
        if (mtimeAgeMs >= staleMs) {
          if (
            !(await takeOverLegacy(
              raw,
              `[engram-plugin] worktree-cleanup stole stale lock ${legacyPath} (malformed or unusable pid)`,
            ))
          ) {
            return { held: false }
          }
        } else {
          // Fresh but unparseable/unusable: may be a live pre-generations
          // holder — observable, like the well-formed live-pid branch.
          // (No held metric: the holder pid is unknown and the age is by
          // definition below staleMs here.)
          log(`[engram-plugin] worktree-cleanup skipped evaluation: legacy lock fresh but unusable`)
          return { held: false }
        }
      } else {
        const pidDead = probeHolder(pid) === "dead"
        const recordedStart = typeof parsed.startedAt === "string" ? parsed.startedAt : ""
        const currentStart = await ops.ps(pid).catch(() => undefined)
        const startMismatch =
          recordedStart && currentStart !== undefined ? currentStart !== recordedStart : undefined
        const mtimeAgeMs = ops.now() - stats.mtimeMs
        if (shouldStealLock({ mtimeAgeMs, pidDead, startMismatch }, staleMs)) {
          if (
            !(await takeOverLegacy(
              raw,
              `[engram-plugin] worktree-cleanup stole stale lock ${legacyPath} ` +
                `(pid ${pid} dead=${pidDead} reused=${startMismatch === true})`,
            ))
          ) {
            return { held: false }
          }
        } else {
          if (mtimeAgeMs >= staleMs) {
            logMetric({ kind: "worktree_cleanup_lock_held", ts: new Date(ops.now()).toISOString(), lockPath: legacyPath, holderPid: pid, mtimeAgeMs })
          }
          log(`[engram-plugin] worktree-cleanup skipped evaluation: lock held by live pid ${pid}`)
          return { held: false }
        }
      }
    }
  }

  // Entries directory sweep.
  if (await sweepDir(entriesDir, () => true)) return backoff()

  // -- write phase ---------------------------------------------------------
  // The sweep above already handled this instance's own leftovers (removed
  // when sweepOwnDebris, or reported as a sibling's live entry), so a write
  // failure here means debris, a nonce collision, or a filesystem error:
  // never hold, never leak the tombstone, never crash the evaluation loop.
  try {
    await ops.writeTempRename(tempPath, entryPath, recordJSON)
  } catch (error) {
    const message = error instanceof Error ? error.message : String(error)
    log(`[engram-plugin] worktree-cleanup could not write lock entry ${entryPath}: ${message}`)
    return backoff()
  }

  // -- rescan phase --------------------------------------------------------
  if (await sweepDir(entriesDir, (name) => name !== entryName)) {
    await ops.rm(entryPath).catch(() => {})
    return backoff()
  }

  // -- legacy tombstone ----------------------------------------------------
  try {
    await ops.writeFileExclusive(legacyPath, recordJSON)
    tombstoneOurs = true
  } catch {
    // EEXIST: a foreign legacy holder appeared after the sweep (an old
    // build acquired concurrently). Back off; our entry goes with us.
    if (!ownMatch(await readRecordAt(legacyPath))) {
      await ops.rm(entryPath).catch(() => {})
      return backoff()
    }
    // Our own leftover: adopt and refresh the stale mtime (a pre-generations
    // build's steal check must not pass before our first heartbeat).
    tombstoneOurs = true
    const stamp = new Date(ops.now())
    await ops.utimes(legacyPath, stamp, stamp).catch(() => {})
  }

  return { held: true, entryPath, tempPath, record: normalizedRecord }
}

// ---------------------------------------------------------------------------
// Session-store scan (wiring helper; testable with an injected storage)
// ---------------------------------------------------------------------------

/** Minimal storage surface the session-store scan needs. */
export interface SessionStoreScanApi {
  scan: (options: { prefix: string; after?: string; limit: number }) => Promise<{
    entries: ReadonlyArray<{ key: string; value: unknown }>
    next?: string
  }>
  remove: (key: string) => Promise<void>
  /** Re-read a single key: used to re-verify staleness immediately before a
   * deferred deletion, closing the scan-to-removal race. Required — omitting
   * it would silently disable coordinated deletion. */
  get: (key: string) => Promise<unknown>
}

export interface SessionStoreScanInput {
  prefix: string
  ownPid: number
  /** This instance's generation token: same-PID keys from PREVIOUS
   * incarnations (different generation) are prunable ONLY when
   * isGenerationLive proves the generation is not live; without the
   * callback the branch fails closed (never dead). */
  ownGeneration?: string
  now: () => number
  recencyWindowMs: number
  /** Retained for input compatibility; dead-PID pruning uses the plain
   * recency horizon (a stricter grace cutoff is implied by it). */
  graceMultiplier?: number
  storage: SessionStoreScanApi
  log?: (message: string) => void
  /** Whether a same-PID store key with this generation is owned by a LIVE
   * setup in this process. Sibling setups share the pid and the prefix but
   * not the generation, so a different generation is only provably dead
   * when no live setup owns it; without the callback the branch fails
   * closed (never dead). */
  isGenerationLive?: (generation: string | undefined) => boolean
}

/** Freshest recency evidence of a stored session entry. */
function entryRecencyMs(session: StoredSession | undefined): number {
  return Math.max(session?.updatedAtMs ?? 0, session?.observedAtMs ?? 0)
}

/**
 * Scan every per-instance session store under the prefix and decide which
 * dead-instance keys to prune. Mutation-free read path: dead keys are
 * collected during the scan and removed only after the pagination loop.
 * A key is pruned ONLY when its owning PID is provably dead (ESRCH) — or,
 * for a same-PID different-generation key, ONLY when isGenerationLive
 * proves no live setup owns that generation (no callback: never dead) —
 * and its entries have crossed the plain recency horizon — live-owner
 * keys are never pruned (the owner prunes its own store when it writes;
 * foreign-UID or zombie PIDs count as live, so their keys
 * linger at scan cost only). Dead keys have no writers (a PID-reusing
 * successor writes a new generation key), so the get→remove window carries
 * no destructive risk; the coordinated-deletion re-read remains as
 * belt-and-suspenders and fails closed on a read error. A dead key's
 * entries are still returned so a recently-dead instance's sessions keep
 * blocking removal.
 */
export async function scanSessionStores(input: SessionStoreScanInput): Promise<Record<string, StoredSession>[]> {
  const { prefix, ownPid, now, recencyWindowMs, storage } = input
  const stores: Array<Record<string, StoredSession>> = []
  const deadKeys: string[] = []
  let after: string | undefined = undefined
  let capped = false
  for (let page = 0; page < 100; page += 1) {
    const scanned = await storage.scan({
      prefix,
      ...(after ? { after } : {}),
      limit: 100,
    })
    for (const entry of scanned.entries) {
      // Key format: <prefix><pid>.<gen>.<hash>; parse defensively.
      const segments = entry.key.slice(prefix.length).split(".")
      const pid = Number(segments[0])
      let dead = false
      // Dead by ESRCH only for FOREIGN pids; the same-PID branch (below)
      // requires positive proof the generation is not live — a sibling
      // setup's fresh writes can land between the scan snapshot and the
      // deferred remove, so a mismatched generation alone proves nothing.
      if (Number.isInteger(pid) && pid > 0 && pid !== ownPid) {
        try {
          process.kill(pid, 0)
        } catch (error) {
          if ((error as NodeJS.ErrnoException).code === "ESRCH") {
            dead = true
          }
        }
      } else if (
        Number.isInteger(pid) &&
        pid === ownPid &&
        input.ownGeneration !== undefined &&
        // Only a WELL-FORMED generation token (non-empty segment of a
        // <pid>.<gen>.<hash> key) can prove a previous incarnation: a
        // truncated or corrupted key has no generation evidence, and
        // treating absence as "different generation" would prune a key
        // whose writer may still be live.
        segments.length >= 3 &&
        segments[1] !== "" &&
        segments[1] !== input.ownGeneration
      ) {
        // Same PID, different generation: a PREVIOUS incarnation (its writer
        // no longer exists) — unless a live SIBLING setup in this process
        // owns that generation (sibling setups share the pid and the prefix
        // but not the generation). Without a liveness callback the branch
        // fails closed: never prune what may be a live sibling's key.
        dead = input.isGenerationLive ? !input.isGenerationLive(segments[1]) : false
      }
      if (entry.value && typeof entry.value === "object") {
        stores.push(entry.value as Record<string, StoredSession>)
      }
      if (!dead) continue
      const entries = entry.value && typeof entry.value === "object"
        ? Object.values(entry.value as Record<string, StoredSession>)
        : []
      // Dead-PID keys are pruned when every entry has crossed the plain
      // recency horizon. Only a PROVABLY DEAD owner's fully-aged key is
      // removable: a live owner's key is never queued (between the scan's
      // read and the deferred remove, the owner can persist fresh session
      // activity, and the removal would delete that fresh liveness
      // evidence). Live owners prune their own store when they write, and
      // keys with unparseable PIDs or foreign-UID zombies are treated as
      // live — a lingering key costs scan work only, never correctness.
      // There is no separate grace rule: a stricter cutoff is implied by
      // the plain horizon, so a multiplier would be dead logic. The
      // graceMultiplier option is retained for input compatibility and
      // ignored.
      const agedOut = entries.every(
        (session) => entryRecencyMs(session) < now() - recencyWindowMs,
      )
      if (agedOut) deadKeys.push(entry.key)
    }
    after = scanned.next
    if (!after) break
    if (page === 99) capped = true
  }
  for (const key of deadKeys) {
    // Coordinated deletion: the scan snapshot can be stale. Re-read the key
    // and skip deletion when any entry is no longer expired; a FAILED
    // re-read also skips (fail closed) — deleting liveness evidence whose
    // staleness could not be re-verified is the dangerous direction, and
    // the key ages into a later prune anyway.
    try {
      const current = await storage.get(key)
      if (current && typeof current === "object") {
        const stillExpired = Object.values(current as Record<string, StoredSession>).every(
          (session) => entryRecencyMs(session) < now() - recencyWindowMs,
        )
        if (!stillExpired) continue
      }
    } catch {
      continue // unreadable: skip the deletion (fail closed)
    }
    await storage.remove(key).catch(() => {})
  }
  if (capped) {
    // The 100-page cap is an unlikely-but-possible truncation: a live
    // sibling session beyond the cursor would be invisible to the liveness
    // check, so the refresh FAILS (the caller keeps candidates and the
    // periodic reconcile retries) instead of returning partial stores as
    // a successful read.
    ;(input.log || (() => {}))(
      "[engram-plugin] worktree-cleanup session-store scan hit the 100-page cap; " +
        "treating the refresh as failed so removal fails closed this pass",
    )
    throw new Error("session-store scan hit the 100-page cap; stores beyond the cursor were not loaded")
  }
  return stores
}

// ---------------------------------------------------------------------------
// Orchestrator
// ---------------------------------------------------------------------------

export interface StoredSession {
  directory: string
  updatedAtMs: number | undefined
  /** When the index entry was last observed; recency proxy when the session
   * reports no parsable update time, so unknown-recency entries cannot block
   * forever. */
  observedAtMs: number | undefined
}

/** The greater of two optional timestamps; undefined only when both are. */
export function maxTimestamp(a: number | undefined, b: number | undefined): number | undefined {
  if (a === undefined) return b
  if (b === undefined) return a
  return Math.max(a, b)
}

export interface WorktreeCleanerOptions {
  project: string
  canonicalDirectory: string
  policy: WorktreeCleanupPolicy
  /**
   * Repository identity anchoring the evaluation lock (sorted origin
   * remotes). Defaults to `project`: sibling worktree instances of one
   * repository can resolve to different branch-routed projects, and two
   * locks keyed by route would let two evaluators run against one repo.
   */
  lockAnchor?: string
  now?: () => number
  log?: (message: string) => void
  logMetric?: (event: CleanupMetricEvent) => void
  runGit?: (args: string[], cwd: string) => Promise<ProcessResult>
  runGh?: (args: string[]) => Promise<ProcessResult>
  runPs?: (args: string[]) => Promise<ProcessResult>
  /** Destructive removal runner; default allows 10 minutes for large trees. */
  runRemovalGit?: (args: string[], cwd: string) => Promise<ProcessResult>
  /**
   * Resolve one session's directory and last-update time. OpenCode's plugin
   * session domain has no list/active API, so liveness is event-driven:
   * session events call observeSession, which resolves the session through
   * this port and records it in a persisted index.
   */
  getSession?: (sessionID: string) => Promise<{ directory: string; updatedAtMs: number | undefined } | undefined>
  /**
   * Load every persisted per-instance session store (plugin storage). Each
   * plugin instance writes only its own storage key, so cross-instance
   * observation merges without a lost-update race; the evaluator reads all
   * instances' stores through this port.
   */
  loadSessionStores?: () => Promise<Array<Record<string, StoredSession>>>
  /** Persist this instance's session map to its own storage key (best effort). */
  saveSessions?: (state: Record<string, StoredSession>) => Promise<void>
  /**
   * Whether a candidate branch's gateway route opted into cleanup. Branches
   * that resolve to a route without `worktreeCleanup` enabled are kept
   * (cross-route protection, docs/OPENCODE.md).
   */
  isBranchRouteEnabled?: (branch: string) => boolean
  refreshWorktrees?: () => Promise<void>
  realpath?: (target: string) => Promise<string>
  lockDirectory?: string
  lockStaleMs?: number
  /** Minimum spacing between full evaluations (tests shrink this). */
  minEvaluationIntervalMs?: number
  /**
   * Observe session events and persist the liveness index, but never
   * evaluate or remove. Non-canonical plugin instances run observeOnly so
   * their own sessions are tracked even if session-event routing across
   * sibling directories does not reach the canonical instance.
   */
  observeOnly?: boolean
}

function defaultRun(binary: string, args: string[], cwd: string | undefined, timeoutMs: number): Promise<ProcessResult> {
  return new Promise((resolve) => {
    // 16 MiB: gh JSON payloads embed full PR bodies (--json number,title,body
    // --limit 100) that can exceed Node's 1 MiB default; an
    // ERR_CHILD_PROCESS_STDIO_MAXBUFFER overflow would fail closed AND arm
    // the gh backoff for healthy candidates with verbose descriptions.
    execFile(binary, args, { cwd, timeout: timeoutMs, maxBuffer: 16 * 1024 * 1024 }, (error, stdout, stderr) => {
      resolve({ ok: !error, stdout: String(stdout || ""), stderr: String(stderr || "") })
    })
  })
}

function defaultRunGit(args: string[], cwd: string): Promise<ProcessResult> {
  return defaultRun("git", args, cwd, 20_000)
}

function defaultRunGh(args: string[]): Promise<ProcessResult> {
  return defaultRun("gh", args, undefined, 30_000)
}

/**
 * Dedicated runner for the destructive `git worktree remove`: large trees
 * (node_modules, build artifacts) can take far longer than the 20s query
 * timeout, and a mid-removal SIGTERM would leave a half-removed worktree.
 */
function defaultRunRemovalGit(args: string[], cwd: string): Promise<ProcessResult> {
  return defaultRun("git", args, cwd, 600_000)
}

function defaultRunPs(args: string[]): Promise<ProcessResult> {
  return defaultRun("ps", args, undefined, 5_000)
}

interface GitWorktreeEntry {
  directory: string
  branch?: string
  head?: string
  bare?: boolean
  locked?: boolean
}

/** Parse `git worktree list --porcelain` output. */
export function parseWorktreeList(output: string): GitWorktreeEntry[] {
  const entries: GitWorktreeEntry[] = []
  let current: GitWorktreeEntry | undefined
  for (const line of output.split("\n")) {
    if (line.startsWith("worktree ")) {
      if (current) entries.push(current)
      current = { directory: line.slice("worktree ".length).trim() }
    } else if (!current) {
      continue
    } else if (line.startsWith("branch ")) {
      current.branch = line.slice("branch refs/heads/".length).trim()
    } else if (line.startsWith("HEAD ")) {
      current.head = line.slice("HEAD ".length).trim()
    } else if (line === "bare") {
      current.bare = true
    } else if (line.startsWith("locked")) {
      // Real git emits `locked` or `locked <reason>`.
      current.locked = true
    }
  }
  if (current) entries.push(current)
  return entries
}

/**
 * Parse `git status --porcelain -z` output into path/status entries. Status
 * letters may be lowercase too (submodule states: `m` modified content, `t`
 * untracked content); both -z record shapes are accepted (see
 * parsePorcelainZ). Rename/copy continuations are paired so renames count
 * as tracked dirt on the new path.
 */
export function parsePorcelainZEntries(
  output: string,
): Array<{ path: string; untracked: boolean }> {
  const tokens = output.split("\0").filter(Boolean)
  const entries: Array<{ path: string; untracked: boolean }> = []
  const statusPrefix = /^[A-Za-z? ][A-Za-z? ] ./
  const statusOnly = /^[A-Za-z? ][A-Za-z? ]$/
  for (let index = 0; index < tokens.length; index += 1) {
    const token = tokens[index]!
    if (statusPrefix.test(token)) {
      entries.push({ path: token.slice(3), untracked: token.startsWith("??") })
      if (/[RCrc]/.test(token.slice(0, 2))) index += 1
    } else if (statusOnly.test(token)) {
      const status = token
      const next = tokens[index + 1]
      if (next === undefined) break
      entries.push({ path: next, untracked: status.startsWith("??") })
      index += 1
      if (/[RCrc]/.test(status)) index += 1
    } else if (entries.length > 0) {
      // Unpaired continuation of a previous record: not a path of its own.
      continue
    } else {
      entries.push({ path: token, untracked: false })
    }
  }
  return entries
}

/**
 * Parse `git status --porcelain -z` output into file paths. Two record
 * shapes exist across git versions: `XY <path>` in one NUL-terminated
 * record, or `XY\0<path>\0` where the space becomes a NUL. Status letters
 * may be lowercase too (submodule states: `m` modified content, `t`
 * untracked content), so both cases are accepted. Rename/copy records carry
 * the original path as one extra token after the new path, so renames count
 * as tracked dirt on the new path and every continuation is paired.
 */
export function parsePorcelainZ(output: string): string[] {
  return parsePorcelainZEntries(output).map((entry) => entry.path)
}

/** Convert Session time fields (epoch, ISO, or Date-like) to epoch ms. */
export function toEpochMs(value: unknown): number | undefined {
  const normalize = (ms: number) => (ms < 1e12 ? ms * 1000 : ms)
  if (typeof value === "number" && Number.isFinite(value)) {
    // Second-precision timestamps normalize to milliseconds, matching
    // parseTrashEntryAgeMs; anything above 1e12 is already milliseconds.
    return normalize(value)
  }
  if (typeof value === "string") {
    const asNumber = Number(value)
    if (Number.isFinite(asNumber) && value.trim() !== "") return normalize(asNumber)
    const parsed = Date.parse(value)
    if (!Number.isNaN(parsed)) return parsed
    return undefined
  }
  if (
    value &&
    typeof value === "object" &&
    "getTime" in value &&
    typeof (value as { getTime?: unknown }).getTime === "function"
  ) {
    const ms = (value as { getTime: () => unknown }).getTime()
    if (typeof ms === "number" && Number.isFinite(ms)) return ms
  }
  return undefined
}

interface CachedGhFacts {
  github: GithubFacts | "unknown"
  fetchedAt: number
}

/** Plugin-owned cache directories: the only content the remover may delete. */
export const PLUGIN_OWNED_CACHE_PATHS = [".zvec-grep", ".serena"] as const

function isOwnedCachePath(filePath: string): boolean {
  return PLUGIN_OWNED_CACHE_PATHS.some(
    (name) => filePath === name || filePath.startsWith(`${name}/`),
  )
}

const GIT_ENVIRONMENT_EXCLUSIONS = PLUGIN_OWNED_CACHE_PATHS.map((name) => `:(exclude)${name}`)

export function createWorktreeCleaner(options: WorktreeCleanerOptions) {
  const {
    project,
    canonicalDirectory,
    policy,
    log = (message: string) => console.error(message),
    logMetric = () => {},
  } = options
  const runGit = options.runGit || defaultRunGit
  const runGh = options.runGh || defaultRunGh
  const runPs = options.runPs || defaultRunPs
  const runRemovalGit = options.runRemovalGit || defaultRunRemovalGit
  const getSession = options.getSession
  const loadSessionStores = options.loadSessionStores
  const saveSessions = options.saveSessions
  const isBranchRouteEnabled = options.isBranchRouteEnabled
  const refreshWorktrees = options.refreshWorktrees || (async () => {})
  const realpath = options.realpath || ((target: string) => import("node:fs/promises").then((fs) => fs.realpath(target)))
  const now = options.now || (() => Date.now())
  const lockStaleMs = options.lockStaleMs ?? DEFAULT_LOCK_STALE_MS
  const minEvaluationIntervalMs = options.minEvaluationIntervalMs ?? MIN_EVALUATION_INTERVAL_MS
  const apply = policy.apply === true
  const windowMs = (policy.recentSessionWindowHours ?? DEFAULT_RECENT_SESSION_WINDOW_HOURS) * 3600_000
  const trashRetentionMs = (policy.trashRetentionDays ?? DEFAULT_TRASH_RETENTION_DAYS) * 86_400_000
  const reconcileIntervalMs =
    (policy.reconcileIntervalMinutes ?? DEFAULT_RECONCILE_INTERVAL_MINUTES) * 60_000
  const lockDirectory =
    options.lockDirectory ||
    path.join(process.env["HOME"] || homedir(), ".engram", "locks")
  const lockPath = path.join(
    lockDirectory,
    // Fixed prefix + hash of the anchor ONLY — bounded (the filename length
    // is constant, so a JSON-array anchor of many remotes can never hit
    // ENAMETOOLONG) and credential-safe: the anchor (repository remotes)
    // can contain credential text, so no sanitized-but-readable portion may
    // appear in the filename — it is rendered in log lines and metrics too.
    // The hash is stable across restarts (same anchor → same file), so lock
    // takeover still works. lockPath is the LEGACY single-file path: the
    // generations lock lives in `<base>.d/<pid>-<starthash>-<nonce>.lock`
    // entries, and this path carries the tombstone that keeps
    // pre-generations builds backing off during mixed-version rolling
    // upgrades.
    `worktree-cleanup-${createHash("sha256")
      .update(options.lockAnchor ?? project)
      .digest("hex")
      .slice(0, 16)}.lock`,
  )

  const cache = new Map<string, CachedGhFacts>()
  let lastEvaluationAtMs = 0
  let consecutiveGhFailures = 0
  /** After repeated gh failures, skip gh calls until this timestamp. */
  let ghBackoffUntil = 0
  let scheduledTimer: ReturnType<typeof setTimeout> | undefined
  let reconcileTimer: ReturnType<typeof setInterval> | undefined
  let pending = false
  let disposed = false

  // -- lock --------------------------------------------------------------
  // Generations lock (#362 atomicity): per-holder entries under a lock
  // directory beside the legacy path, with the legacy single file kept as a
  // tombstone while held so pre-generations builds keep backing off. Entry
  // names embed pid+start hash+instance nonce, so a reused PID writes a
  // different name and contenders never touch a live holder's entry.
  const lockEntriesDir = lockPath.replace(/\.lock$/, ".d")
  const lockNonce = randomBytes(4).toString("hex")
  let ownRecord: LockRecord | undefined
  let ownEntryPath: string | undefined
  /** An evaluation in THIS instance currently holds the lock. While true,
   * a new acquire must NOT sweep its own-named entry/temp as debris — the
   * entry may be the live sibling evaluation's, and removing it would let
   * two evaluations in one instance proceed concurrently. */
  let activeHold = false
  /** Serializes acquireLock within this instance: evaluate() is fired
   * forget-and-forget and its interval marker is only updated after the
   * acquire, so two rapid triggers can race here. Without the mutex both
   * would share one entry name (same nonce) and the write-then-rescan
   * proof collapses. */
  let acquireMutex: Promise<unknown> = Promise.resolve()
  async function acquireLock(): Promise<{ held: boolean; release: () => Promise<void> }> {
    const run = async (): Promise<{ held: boolean; release: () => Promise<void> }> => {
      const noLock = { held: false, release: async () => {} }
      await mkdir(lockEntriesDir, { recursive: true })
      // Sweep crash-orphaned sidecar debris at the lock-directory level
      // (claims left by pre-generations builds and by this build's legacy
      // capture): a holder that died between the rename and the cleanup
      // leaves `<lock>.stale-<pid>` files forever. Claims whose embedded PID
      // is provably dead are removed; live PIDs keep theirs (their owner may
      // still be mid-capture).
      try {
        for (const name of await readdir(lockDirectory)) {
          const match = /^(?:.*\.lock)\.(?:stale|release)-(\d+)$/.exec(name)
          if (!match) continue
          const pid = Number(match[1])
          if (!Number.isInteger(pid) || pid <= 0) continue
          // Own-pid sidecars and dead capturers' sidecars go through
          // sweepCaptureClaim: the suffix embeds the CAPTURER's pid, so an
          // own-named claim can hold a retained FOREIGN record (a failed
          // restore in captureSweepStale/removeOwnRecordAt) that must be
          // recovered to its base path, not deleted as debris.
          if (pid === process.pid || probeLockHolder((target, signal) => process.kill(target, signal), pid) === "dead") {
            await sweepCaptureClaim({
              claimPath: path.join(lockDirectory, name),
              ownerPid: process.pid,
              ops: {
                readFile: (target) => readFile(target, "utf8"),
                rm: (target) => rm(target, { force: true }),
                link: (from, to) => link(from, to),
              },
              log,
            }).catch(() => {})
          }
        }
      } catch {
        /* best-effort sweep: never blocks lock acquisition */
      }
      const record: LockRecord = {
        pid: process.pid,
        startedAt: await readProcessStart(process.pid, runPs).catch(() => undefined) || "",
        nonce: lockNonce,
      }
      const ops: GenerationsLockOps = {
        readdir: (dir) => readdir(dir),
        readFile: (target) => readFile(target, "utf8"),
        stat: (target) => stat(target),
        rm: (target) => rm(target, { force: true }),
        rename: (from, to) => rename(from, to),
        link: (from, to) => link(from, to),
        writeFileExclusive: (target, content) => writeFile(target, content, { flag: "wx" }),
        writeTempRename: async (temp, final, content) => {
          // Atomic creation: the final name never appears mid-write, so a
          // concurrent sweeper can never observe an empty entry.
          await writeFile(temp, content, { flag: "wx" })
          await rename(temp, final)
        },
        utimes: (target, atime, mtime) => utimes(target, atime, mtime),
        kill: (pid, signal) => process.kill(pid, signal),
        ps: (pid) => runPs(["-o", "lstart=", "-p", String(pid)]).then((result) =>
          result.ok ? result.stdout.trim() || undefined : undefined),
        now,
        log,
        logMetric,
      }
      // Mixed-version coordination with the pre-generations single-file form
      // (`<sanitized-anchor>-<hash>.lock`, revision 49df4b9): the new
      // tombstone at `worktree-cleanup-<hash>.lock` cannot block that older
      // build, so this build DEFERS to a live old-form holder itself. The
      // old-form path is constructed in memory only (never logged; the
      // anchor is credential-free because detectRemotes strips userinfo at
      // parse time, and when remotes DID carry credentials the old build
      // hashed a different anchor anyway — coordination was impossible
      // there regardless). A stale old-form holder is capture-swept through
      // the same atomic protocol; we never WRITE the old form (that would
      // re-render anchor text into the filesystem). The reverse direction —
      // an old build seeing THIS build's tombstone — is unfixable from
      // here; the module has never shipped on main, so the old form exists
      // only in hand-built deployments of this PR's intermediate revisions
      // (documented in OPENCODE.md, flagged for the owner).
      const oldFormPath = path.join(lockDirectory, legacyLockFilename(options.lockAnchor ?? project))
      // The anchor's sanitized form can BE "worktree-cleanup" (the basename
      // fallback in index.ts), making the old-form filename COLLIDE with
      // the new tombstone path. The generations core already owns that
      // path — it adopts this instance's own released tombstone and
      // rejects foreign holders — so the old-form probe must not touch it:
      // treating our own leftover tombstone as a live old-form holder
      // would block every evaluation forever.
      if (oldFormPath !== lockPath) {
        let oldStats: Awaited<ReturnType<typeof stat>> | undefined
        try {
          oldStats = await stat(oldFormPath)
        } catch (error) {
          // Only ENOENT means no old-form lock stands; a transient EIO/EMFILE
          // leaves an old-form holder's state UNKNOWN, and this build never
          // writes that path, so there is no exclusive-write safety net after
          // the probe — fail closed (finding-2's bug class).
          if ((error as NodeJS.ErrnoException).code !== "ENOENT") {
            const message = error instanceof Error ? error.message : String(error)
            log(`[engram-plugin] worktree-cleanup skipped evaluation: legacy-form lock stat unavailable: ${message}`)
            return noLock
          }
        }
        if (oldStats) {
          let oldRaw: string | undefined
          try {
            oldRaw = await readFile(oldFormPath, "utf8")
          } catch (error) {
            // Same triage as classifyForeign: only ENOENT is absence; a
            // transient read failure could be a live holder's record we
            // could not read — misrouting it to the malformed sweep path
            // could destroy it, so fail closed.
            if ((error as NodeJS.ErrnoException).code !== "ENOENT") {
              const message = error instanceof Error ? error.message : String(error)
              log(`[engram-plugin] worktree-cleanup skipped evaluation: legacy-form lock read unavailable: ${message}`)
              return noLock
            }
            // ENOENT after a successful stat: the old-form holder released
            // between the stat and the read. Absence of the old-form lock
            // is the SAFE state — proceed (a fresh lock appearing later is
            // a race the probe can never rule out, exactly like absence at
            // the stat itself) instead of logging a misleading "fresh but
            // unparseable" back-off.
            oldStats = undefined
          }
          const oldParsed = parseLockRecord(oldRaw)
          const oldPid = typeof oldParsed?.pid === "number" ? oldParsed.pid : NaN
          const oldWellFormed = oldParsed !== undefined && Number.isInteger(oldPid) && oldPid > 0
          const oldStale = now() - oldStats.mtimeMs >= lockStaleMs
          let oldSweepable = false
          if (oldWellFormed) {
            const holderState = probeLockHolder(ops.kill, oldPid)
            if (holderState === "dead") {
              oldSweepable = true
            } else if (holderState === "live") {
              // PID reuse is the only proof the recorded holder is gone; a
              // paused-but-live old holder (or an unprobable one) always
              // backs us off, matching the generations-entry semantics.
              const recordedStart = typeof oldParsed!.startedAt === "string" ? oldParsed!.startedAt : ""
              const currentStart = await ops.ps(oldPid).catch(() => undefined)
              const reused = recordedStart !== "" && currentStart !== undefined && currentStart !== recordedStart
              if (reused) {
                oldSweepable = true
              } else {
                log(
                  `[engram-plugin] worktree-cleanup skipped evaluation: legacy-form lock held by live pid ${oldPid}`,
                )
                return noLock
              }
            } else {
              // Unprovable holder state: fail closed.
              log(`[engram-plugin] worktree-cleanup skipped evaluation: legacy-form lock holder state unknown`)
              return noLock
            }
          } else {
            // Malformed: only a STALE one is sweepable; a fresh one may be a
            // live pre-generations holder mid-write.
            if (oldStale) {
              oldSweepable = true
            } else {
              log(`[engram-plugin] worktree-cleanup skipped evaluation: legacy-form lock fresh but unparseable`)
              return noLock
            }
          }
          if (oldSweepable) {
            const outcome = await captureSweepStale({
              target: oldFormPath,
              claimPath: `${oldFormPath}.stale-${record.pid}`,
              expectedRaw: oldRaw,
              staleMs: lockStaleMs,
              ops,
              log,
            })
            if (outcome === "contender") {
              log(`[engram-plugin] worktree-cleanup skipped evaluation: legacy-form lock not sweepable`)
              return noLock
            }
          }
        }
      }
      const handle = await acquireGenerationsLock({
        entriesDir: lockEntriesDir,
        legacyPath: lockPath,
        record,
        staleMs: lockStaleMs,
        ops,
        // Never sweep our own entry/temp as debris while a sibling evaluation
        // in this instance may still be holding it.
        sweepOwnDebris: !activeHold,
      })
      if (!handle.held) return noLock
      // Capture the handle's paths in the closure: the module-level variables
      // are reassigned by every acquire, and a late release from a previous
      // evaluation must never delete the current holder's entry.
      const entryPath = handle.entryPath
      const tempPath = handle.tempPath
      // The NORMALIZED record (with the lockNonce the wiring always sets,
      // but the release and heartbeat must compare exactly what was
      // serialized).
      const heldRecord = handle.record
      ownRecord = heldRecord
      ownEntryPath = entryPath
      activeHold = true
      // Release: our entry name embeds pid+start+nonce — no other live
      // process can hold it — so removal is unconditional. The legacy
      // tombstone is removed only when its content is still ours. The whole
      // release runs under the SAME mutex as acquire: once the entry is
      // unlinked, a sibling evaluation can immediately reacquire and write
      // an identical tombstone (same pid+start+nonce), and an unsynchronized
      // tombstone cleanup from THIS release would delete the new holder's
      // tombstone out from under it.
      const releaseOnce = async (): Promise<void> => {
        try {
          await rm(entryPath, { force: true }).catch((error: unknown) => {
            const message = error instanceof Error ? error.message : String(error)
            log(`[engram-plugin] worktree-cleanup could not remove own lock entry ${entryPath}: ${message}`)
          })
          await rm(tempPath, { force: true }).catch((error: unknown) => {
            const message = error instanceof Error ? error.message : String(error)
            log(`[engram-plugin] worktree-cleanup could not remove own lock temp ${tempPath}: ${message}`)
          })
          // Shared rename-based removal (winner election + content
          // re-verification + link-restore), identical to the core's
          // releaseTombstone.
          await removeOwnRecordAt({
            target: lockPath,
            claimPath: `${lockPath}.release-${heldRecord.pid}`,
            pid: heldRecord.pid,
            startedAt: heldRecord.startedAt,
            nonce: heldRecord.nonce,
            ops: {
              rename: (from, to) => rename(from, to),
              readFile: (target) => readFile(target, "utf8"),
              rm: (target) => rm(target, { force: true }),
              link: (from, to) => link(from, to),
            },
            log,
          })
        } finally {
          // Clear the hold ONLY after the entry unlink completed: a new
          // acquire that starts while the unlink is still in flight would
          // otherwise sweep the old entry as debris and recreate a file at
          // the identical path — which the pending unlink would then
          // delete out from under the new holder.
          activeHold = false
        }
      }
      return {
        held: true,
        release: () => {
          const next = acquireMutex.then(releaseOnce, releaseOnce)
          acquireMutex = next.catch(() => {})
          return next
        },
      }
    }

    // Serialize acquires within this instance (see acquireMutex above).
    const next = acquireMutex.then(run, run)
    acquireMutex = next.catch(() => {})
    return next
  }


  // -- helpers -----------------------------------------------------------
  const sessionIndex = new Map<string, StoredSession>()
  let sessionIndexLoaded = false

  async function ensureSessionIndex(): Promise<boolean> {
    if (sessionIndexLoaded || !loadSessionStores) return true
    if (await mergeStoredSessions()) {
      sessionIndexLoaded = true
      return true
    }
    // A failed initial load leaves the index unmarked so the next
    // evaluation retries it; an empty index must never masquerade as
    // "no live sessions".
    return false
  }

  /**
   * Merge entries persisted by every plugin instance into the in-memory
   * index. Each instance writes only its own storage key (single-writer per
   * key), so cross-instance observation merges without a lost-update race.
   * Per session ID, the FRESHEST evidence wins: a sibling's newer
   * observation replaces an older local entry, so a session a sibling saw
   * seconds ago is not shadowed by this instance's stale view. Returns
   * false when the storage refresh failed so callers can fail closed.
   */
  async function mergeStoredSessions(): Promise<boolean> {
    if (!loadSessionStores) return true
    try {
      const stores = await loadSessionStores()
      // A malformed envelope is a FAILED refresh, not an empty one: the one
      // place a liveness gate must never fail open.
      if (!Array.isArray(stores)) return false
      let adopted = false
      for (const stored of stores) {
        if (!stored || typeof stored !== "object") continue
        for (const [id, entry] of Object.entries(stored)) {
          if (
            !entry ||
            typeof entry !== "object" ||
            typeof entry.directory !== "string" ||
            (typeof entry.updatedAtMs !== "number" && typeof entry.observedAtMs !== "number")
          ) {
            continue
          }
          const candidate = {
            directory: entry.directory,
            updatedAtMs: typeof entry.updatedAtMs === "number" ? entry.updatedAtMs : undefined,
            observedAtMs: typeof entry.observedAtMs === "number" ? entry.observedAtMs : undefined,
          }
          // Expired stored entries are never adopted: pruning must stick
          // across the merge, or the index would grow without bound.
          if (isExpiredEntry(candidate)) continue
          const existing = sessionIndex.get(id)
          if (!existing) {
            sessionIndex.set(id, candidate)
            adopted = true
            continue
          }
          // Freshest evidence wins — with a directory-conflict tiebreak: a
          // `session.get` response can race a session move, resolving with
          // the OLD directory but a FRESH handler stamp (observedAtMs).
          // The server-side `updatedAtMs` tracks the session's real state,
          // so when the directories differ the entry whose updatedAtMs is
          // newer is authoritative; observedAtMs (handler time) only
          // decides when the server timestamps are absent or equal, and a
          // total tie keeps the local view (fail-closed toward whichever
          // the evaluator already holds; trash recovery bounds the error).
          if (existing.directory === candidate.directory) {
            // Same directory: merge the timestamps per field (max of each),
            // unconditionally — timestamps only ever grow, so the max is
            // monotonic and cannot regress liveness, while a wholesale
            // replacement could LOWER updatedAtMs (a stale getSession
            // result stamped late) — the field a later directory-conflict
            // resolution treats as authoritative.
            const merged: StoredSession = {
              directory: candidate.directory,
              updatedAtMs: maxTimestamp(existing.updatedAtMs, candidate.updatedAtMs),
              observedAtMs: maxTimestamp(existing.observedAtMs, candidate.observedAtMs),
            }
            if (
              merged.updatedAtMs !== existing.updatedAtMs ||
              merged.observedAtMs !== existing.observedAtMs
            ) {
              sessionIndex.set(id, merged)
              adopted = true
            }
          } else {
            const existingServer = existing.updatedAtMs ?? 0
            const candidateServer = candidate.updatedAtMs ?? 0
            if (candidateServer > existingServer) {
              sessionIndex.set(id, candidate)
              adopted = true
            } else if (candidateServer === existingServer && sessionRecencyMs(candidate)! > sessionRecencyMs(existing)!) {
              sessionIndex.set(id, candidate)
              adopted = true
            }
          }
        }
      }
      if (adopted) persistSessionIndex()
      return true
    } catch {
      /* unreadable storage: keep the in-memory view, fail closed */
      return false
    }
  }

  /** Minimum spacing between session-index writes (storage churn bound). */
  const PERSIST_DEBOUNCE_MS = 1000
  let lastPersistAt = 0
  let persistTimer: ReturnType<typeof setTimeout> | undefined

  function persistSessionIndex(options?: { immediate?: boolean }): void {
    if (!saveSessions) return
    if (options?.immediate) {
      // Terminal/idle-state events persist synchronously (debounce
      // cancelled): a crash drops at most the single in-flight observation,
      // never a whole window of them. Churn cost is one storage write per
      // session turn completion — measured in the immediate-persistence
      // cell — while created/moved (high-frequency) events keep the
      // one-write-per-second debounce.
      lastPersistAt = now()
      if (persistTimer) {
        clearTimeout(persistTimer)
        persistTimer = undefined
      }
      trackWrite(writeSessionIndex())
      return
    }
    const since = now() - lastPersistAt
    if (since >= PERSIST_DEBOUNCE_MS) {
      lastPersistAt = now()
      trackWrite(writeSessionIndex())
      return
    }
    // Trailing write: at most one write per debounce window even under
    // per-message session events, and the last event always lands.
    if (persistTimer === undefined) {
      persistTimer = setTimeout(() => {
        persistTimer = undefined
        lastPersistAt = now()
        trackWrite(writeSessionIndex())
      }, PERSIST_DEBOUNCE_MS - since)
      persistTimer.unref?.()
    }
  }

  /** In-flight persistence writes: dispose() awaits them so the final
   * terminal observation is never silently dropped mid-teardown. */
  const pendingWrites = new Set<Promise<void>>()
  function trackWrite(write: Promise<void>): void {
    pendingWrites.add(write)
    void write.finally(() => pendingWrites.delete(write))
  }

  function writeSessionIndex(): Promise<void> {
    // Single-writer semantics: this instance's storage key receives exactly
    // its in-memory map (pruned), so no cross-instance merge is needed on
    // write; the evaluator's read path merges all instances' keys.
    const state: Record<string, StoredSession> = {}
    for (const [id, entry] of sessionIndex) state[id] = entry
    return (async () => {
      try {
        await saveSessions(state)
      } catch {
        /* persistence is best effort */
      }
    })()
  }

  /** Whether a stored entry is outside the recency window (or has no evidence). */
  function isExpiredEntry(entry: { updatedAtMs?: number; observedAtMs?: number }): boolean {
    const reference = sessionRecencyMs(entry as StoredSession)
    return reference === undefined || now() - reference >= windowMs
  }

  function pruneSessionIndex(): void {
    for (const [id, entry] of sessionIndex) {
      // Recency-bound every entry: isLiveSession already discounts stale
      // busy markers, so the index must not keep them (or recency-less
      // legacy entries) forever.
      if (isExpiredEntry(entry)) {
        sessionIndex.delete(id)
      }
    }
  }

  /**
   * Record a session from a session event. Liveness is event-driven because
   * OpenCode's plugin session domain exposes no enumeration API: sessions
   * that never emit an event after cleanup is enabled are untracked and do
   * not block removal (documented residual; the dirty/landing gates and
   * trash recovery carry the safety margin). `immediate` (terminal
   * idle/status events) persists synchronously; high-frequency events keep
   * the debounced trailing write.
   */
  async function observeSession(
    sessionID: string,
    options?: { immediate?: boolean },
  ): Promise<void> {
    if (disposed || !sessionID || !getSession) return
    // High-frequency events are throttled PER SESSION BEFORE the storage
    // round-trip: when the freshest evidence is inside the debounce window,
    // neither the session.get call nor the O(n) prune runs — streaming
    // bursts cost one refresh per session per second instead of one per
    // chunk. Terminal events and session.moved bypass this via `immediate`
    // (the wiring sets it for them): immediate persistence is the terminal
    // events' whole point, and a swallowed session.moved would leave the
    // index at the OLD directory so the destination worktree loses
    // liveness protection when no later event fires.
    if (!options?.immediate) {
      const existingEarly = sessionIndex.get(sessionID)
      if (
        existingEarly &&
        existingEarly.observedAtMs !== undefined &&
        now() - existingEarly.observedAtMs < PERSIST_DEBOUNCE_MS
      ) {
        return
      }
    }
    await ensureSessionIndex()
    let info: { directory: string; updatedAtMs: number | undefined } | undefined
    try {
      info = await getSession(sessionID)
    } catch {
      info = undefined
    }
    // Teardown can race the getSession await: a post-dispose completion
    // must not persist into a torn-down storage port.
    if (disposed) return
    const existing = sessionIndex.get(sessionID)
    // An unresolvable session (terminal event for an already-deleted
    // session) must not manufacture fresh liveness evidence: the existing
    // entry is preserved unchanged, and a never-seen session is not created.
    if (!info) return
    const directory = info.directory || existing?.directory
    if (!directory) return
    // The busy/idle distinction is deliberately not persisted: liveness is
    // governed by recency alone (a running session refreshes its update
    // time with message activity, so status is redundant with recency and
    // a stale busy marker must not block forever).
    sessionIndex.set(sessionID, {
      directory,
      updatedAtMs: info?.updatedAtMs ?? existing?.updatedAtMs,
      observedAtMs: now(),
    })
    pruneSessionIndex()
    // `immediate` (terminal events and session.moved) persists
    // synchronously: the destination directory is liveness evidence for a
    // worktree that may never emit another event — a debounced trailing
    // write would leave the destination unprotected for the debounce
    // window.
    persistSessionIndex({ immediate: options?.immediate })
  }

  /**
   * The freshest liveness evidence wins: a session that just emitted an
   * event (observedAtMs) is live even when its `time.updated` clock has
   * aged past the window (a long-lived session between messages).
   */
  function sessionRecencyMs(session: StoredSession): number | undefined {
    const candidates = [session.updatedAtMs, session.observedAtMs].filter(
      (value): value is number => typeof value === "number" && Number.isFinite(value),
    )
    return candidates.length > 0 ? Math.max(...candidates) : undefined
  }

  function isLiveSession(session: StoredSession, candidateReal: string, sessionReal: string): boolean {
    // Liveness: active within the recency window. The freshest evidence
    // (last event observation or last reported update time) governs, so a
    // stale busy marker from a missed terminal event cannot block forever
    // and a demonstrably-active session with a stalled update clock still
    // blocks. Entries without any recency evidence (legacy persisted state)
    // are untracked and cannot block forever either.
    const recency = sessionRecencyMs(session)
    if (recency === undefined) return false
    if (now() - recency >= windowMs) return false
    // A live session blocks when it is in (or contains) the candidate.
    return isPathInside(candidateReal, sessionReal) || isPathInside(sessionReal, candidateReal)
  }

  /** Dirty semantics: true when tracked content differs; undefined on failure. */
  async function gitIsDirty(directory: string): Promise<boolean | undefined> {
    const result = await runGit(
      // ":/" scopes the check to the top of the working tree; the classic
      // form is portable across git versions where ":(top)" is not.
      ["status", "--porcelain", "-z", "--untracked-files=normal", "--", ":/", ...GIT_ENVIRONMENT_EXCLUSIONS],
      directory,
    )
    if (!result.ok) return undefined
    return result.stdout.replace(/\0/g, "").trim() !== ""
  }

  /**
   * Tri-state `.git` entry probe. lstat (not stat): a DANGLING symlink still
   * proves an entry exists — classifying it as absent would trash a
   * repository whose `.git` link is temporarily broken. Only a confirmed
   * ENOENT is "absent"; any other error is "unknown" and fails closed.
   */
  async function probeGitEntry(directory: string): Promise<"present" | "absent" | "unknown"> {
    try {
      await lstat(path.join(directory, ".git"))
      return "present"
    } catch (error) {
      const code = (error as NodeJS.ErrnoException).code
      if (code === "ENOENT") return "absent"
      return "unknown"
    }
  }

  /**
   * Landed = commits reachable from refs on the repository's OWN origin
   * remote (the same remote the slug resolution reads). The 2026-12-22
   * audit's 13 stale removals all had branches on their own repos' origins,
   * so they still land; a branch merely pushed to an unrelated fork/remote
   * no longer authorizes removal. When the origin cannot be resolved to a
   * GitHub slug the caller fails closed (github "unknown" → keep). The
   * already-resolved repo slug is threaded in — evaluate resolved it once,
   * so this probe costs no per-candidate `git remote get-url` subprocess.
   */
  async function commitsRemoteReachable(
    branch: string,
    directory: string,
    repo: string | undefined,
  ): Promise<boolean | undefined> {
    if (!repo) return undefined
    const result = await runGit(
      ["rev-list", "--count", `${branch}`, "--not", "--remotes=origin", "--"],
      directory,
    )
    if (!result.ok) return undefined
    const count = Number(result.stdout.trim())
    return Number.isFinite(count) ? count === 0 : undefined
  }

  async function resolveRepoSlug(): Promise<string | undefined> {
    const result = await runGit(["remote", "get-url", "origin"], canonicalDirectory)
    if (!result.ok) return undefined
    // Credentials stripped before parsing so no derived text (slug, gh
    // --repo args, error text rendered into metrics) carries them.
    return parseGitHubSlug(stripRemoteCredentials(result.stdout.trim()))
  }

  // Session realpaths are resolved once per evaluation (the session set is
  // fixed within one pass) instead of once per session x candidate pair.
  const sessionRealCache = new Map<string, string>()
  async function liveSessionFor(candidateReal: string): Promise<boolean> {
    for (const session of sessionIndex.values()) {
      if (!session.directory || !session.directory.trim()) continue
      let sessionReal = sessionRealCache.get(session.directory)
      if (sessionReal === undefined) {
        sessionReal = path.resolve(session.directory)
        try {
          sessionReal = await realpath(sessionReal)
        } catch {
          /* unresolvable session directory: fall back to the resolved path */
        }
        sessionRealCache.set(session.directory, sessionReal)
      }
      if (isLiveSession(session, candidateReal, sessionReal)) return true
    }
    return false
  }

  /** Health bookkeeping for one gh result; shared by both evaluation phases. */
  function recordGhResult(github: GithubFacts | "unknown", directory: string): void {
    if (github === "unknown") return
    if (github.emptyResults !== undefined && github.emptyResults > 0) {
      // Steady empties can mean a broken token on a private repository
      // (GitHub answers 404 for access-denied): keep them observable.
      logMetric({
        kind: "worktree_cleanup_gh_empty",
        ts: new Date(now()).toISOString(),
        directory,
        emptyResults: github.emptyResults,
      })
    }
    if (github.error !== undefined) {
      if (github.truncated) {
        // Data-volume truncation is a healthy endpoint reporting too much
        // data: log it, but never advance the failure/backoff counter.
        logMetric({
          kind: "worktree_cleanup_gh_truncated",
          ts: new Date(now()).toISOString(),
          directory,
          message: github.error,
        })
        return
      }
      consecutiveGhFailures += 1
      if (consecutiveGhFailures >= GH_FAILURE_BACKOFF_THRESHOLD) {
        ghBackoffUntil = now() + GH_BACKOFF_MS
      }
      logMetric({
        kind: "worktree_cleanup_gh_error",
        ts: new Date(now()).toISOString(),
        directory,
        message: github.error,
        consecutiveFailures: consecutiveGhFailures,
      })
    } else {
      consecutiveGhFailures = 0
      ghBackoffUntil = 0
    }
  }

  async function buildGitCandidate(
    entry: GitWorktreeEntry,
    canonicalReal: string,
    repo: string | undefined,
  ): Promise<{ candidate: WorktreeCandidate; decision?: CleanupDecision } | undefined> {
    let candidateReal = entry.directory
    try {
      candidateReal = await realpath(entry.directory)
    } catch {
      log(`[engram-plugin] worktree-cleanup skipped ${entry.directory}: path unresolvable`)
      return undefined
    }
    const branch = entry.branch
    const headSha = entry.head
    const parsed = branch ? parseIssueOrPrNumber(branch) : undefined
    // Cross-route protection: a branch mapping to a gateway route whose
    // deployment policy did not opt into cleanup is kept. Computed before
    // the early-return block so a non-opted route spends no gh subprocess.
    const routeEnabled = isBranchRouteEnabled && branch ? isBranchRouteEnabled(branch) : true
    // Cheapest gates first: the canonical checkout, detached HEADs,
    // unparseable branches, and non-opted routes are kept regardless of
    // GitHub state, so no dirty/reachability/gh subprocess is spent on them.
    // The keep reason states the actual cause instead of routing through the
    // generic "GitHub state unavailable" gate.
    if (candidateReal === canonicalReal || !branch || !parsed || routeEnabled === false) {
      let reason: string
      if (candidateReal === canonicalReal) {
        reason = "canonical checkout"
      } else if (!branch) {
        reason = "detached HEAD or unresolvable branch"
      } else if (routeEnabled === false) {
        reason = "branch route did not opt into worktreeCleanup"
      } else {
        reason = "branch does not reference an issue or PR"
      }
      return {
        candidate: {
          directory: entry.directory,
          kind: "git",
          isCanonical: candidateReal === canonicalReal,
          isBare: false,
          isLocked: entry.locked === true,
          branch,
          headSha,
          // The keep decision is made without consulting live sessions, so
          // no session scan is spent on early-path candidates.
          liveSession: false,
          insideConfiguredPool: false,
          removeForeignRepositories: false,
          github: "unknown",
        },
        decision: keep(reason),
      }
    }
    const dirty = await gitIsDirty(entry.directory)
    // Dirty/unavailable candidates are kept by the gate matrix before any
    // GitHub consultation: skip the reachability probe and gh subprocesses.
    if (dirty !== false) {
      return {
        candidate: {
          directory: entry.directory,
          kind: "git",
          isCanonical: candidateReal === canonicalReal,
          isBare: false,
          isLocked: entry.locked === true,
          routeEnabled,
          branch,
          headSha,
          dirty,
          // The keep decision is fixed here; no session scan is spent on
          // dirty/unavailable candidates (the common state for in-flight
          // worktrees), matching the early-path branch above.
          liveSession: false,
          insideConfiguredPool: false,
          removeForeignRepositories: false,
          github: "unknown",
        },
        decision: keep(dirty ? "dirty worktree" : "Git status unavailable"),
      }
    }
    const reachable = await commitsRemoteReachable(branch, entry.directory, repo)
    // Anti-storm cache: gh facts keyed by local facts, reused inside their
    // own TTL so unchanged candidates cost no gh subprocess.
    const localKey = `${branch}|${headSha}|${dirty}`
    const cached = cache.get(localKey)
    let github: GithubFacts | "unknown"
    if (cached && now() - cached.fetchedAt < GH_FACTS_TTL_MS) {
      github = cached.github
      // Health bookkeeping only runs for live gh results: a cached success
      // must not reset the failure counter while the endpoint is broken.
    } else if (repo && branch && now() >= ghBackoffUntil) {
      github = await fetchGithubFacts({ runGh, repo, branch, parsed })
      // Errors are not cached: a transient gh failure must be retried on the
      // next evaluation, not fail closed for a full TTL.
      if (github === "unknown" || github.error === undefined) {
        cache.set(localKey, { github, fetchedAt: now() })
      }
      recordGhResult(github, entry.directory)
    } else {
      // Repeated gh failures back off: candidates fail closed (kept) until
      // the cooldown expires instead of hammering a broken endpoint.
      github = "unknown"
    }
    return {
      candidate: {
        directory: entry.directory,
        kind: "git",
        isCanonical: candidateReal === canonicalReal,
        isBare: false,
        isLocked: entry.locked === true,
        routeEnabled,
        branch,
        headSha,
        dirty,
        commitsRemoteReachable: reachable,
        github,
        parsed,
        liveSession: await liveSessionFor(candidateReal),
        insideConfiguredPool: false,
        removeForeignRepositories: false,
      },
    }
  }

  // -- pool scan ---------------------------------------------------------
  const poolReals: string[] = []
  async function scanPools(
    knownGitPaths: Set<string>,
    canonicalReal: string,
  ): Promise<Array<{ candidate: WorktreeCandidate; decision?: CleanupDecision }>> {
    const candidates: Array<{ candidate: WorktreeCandidate; decision?: CleanupDecision }> = []
    for (const pool of policy.poolDirectories || []) {
      let poolReal: string
      try {
        poolReal = await realpath(pool)
      } catch {
        continue
      }
      // poolReals is filled by evaluate() before the scan; do not duplicate.
      const trashReal = path.join(poolReal, TRASH_DIRECTORY_NAME)
      // The resolved trash root must sit strictly inside the resolved pool:
      // a symlinked `.engram-trash` that escapes the pool must never be
      // scanned from or written to.
      let trashResolvedInside = false
      try {
        const resolvedTrash = await realpath(trashReal)
        trashResolvedInside = isPathInside(poolReal, resolvedTrash) && resolvedTrash !== poolReal
      } catch {
        // No trash directory yet: the join-path containment holds.
        trashResolvedInside = isPathInside(poolReal, trashReal) && trashReal !== poolReal
      }
      if (!trashResolvedInside) {
        log(`[engram-plugin] worktree-cleanup skips pool ${poolReal}: trash root escapes the pool`)
        continue
      }
      let entries: string[]
      try {
        entries = await readdir(poolReal)
      } catch {
        continue
      }
      for (const name of entries) {
        if (name === TRASH_DIRECTORY_NAME) continue
        // The candidate directory is the pool-visible path (entryPath); the
        // realpath (entryReal) is used only for containment and
        // classification, so the trash move always operates on what the
        // operator sees in the pool.
        const entryPath = path.join(poolReal, name)
        let entryReal: string
        try {
          entryReal = await realpath(entryPath)
        } catch {
          continue
        }
        if (isPathInside(trashReal, entryReal)) continue
        if (!isPathInside(poolReal, entryReal) || entryReal === poolReal) continue
        // A symlinked entry (or any alias whose realpath differs from the
        // pool-visible path) is kept: trashing the link would leave the
        // classified target in place and desync the purge bookkeeping.
        if (entryReal !== entryPath) {
          log(`[engram-plugin] worktree-cleanup keep ${entryPath}: pool entry is a link or alias`)
          continue
        }
        if (knownGitPaths.has(entryReal) || entryReal === canonicalReal) continue
        // Both containment directions are guarded: an entry that CONTAINS
        // the canonical checkout or a registered worktree would destroy
        // everything beneath it when trashed, and an entry strictly INSIDE
        // one of them is live working-tree content misconfigured into the
        // pool — never an orphan. Direct orphan siblings stay eligible.
        if (isPathInside(entryReal, canonicalReal) && entryReal !== canonicalReal) {
          log(`[engram-plugin] worktree-cleanup keep ${entryPath}: contains the canonical checkout`)
          continue
        }
        if (isPathInside(canonicalReal, entryReal)) {
          log(`[engram-plugin] worktree-cleanup keep ${entryPath}: lives inside the canonical checkout`)
          continue
        }
        let containsRegistered = false
        let insideRegistered = false
        for (const known of knownGitPaths) {
          if (isPathInside(entryReal, known) && entryReal !== known) {
            containsRegistered = true
            break
          }
          if (isPathInside(known, entryReal)) {
            insideRegistered = true
            break
          }
        }
        if (containsRegistered) {
          log(`[engram-plugin] worktree-cleanup keep ${entryPath}: contains a registered worktree`)
          continue
        }
        if (insideRegistered) {
          log(`[engram-plugin] worktree-cleanup keep ${entryPath}: lives inside a registered worktree`)
          continue
        }
        // Only directories are removal candidates: a stray file in the pool
        // (lock file, note, .DS_Store) is user data and must never be
        // classified as an orphan shell and trashed.
        let isDirectory = false
        try {
          isDirectory = (await stat(entryReal)).isDirectory()
        } catch {
          continue
        }
        if (!isDirectory) continue
        const gitEntry = await probeGitEntry(entryReal)
        if (gitEntry === "unknown") {
          log(`[engram-plugin] worktree-cleanup keep ${entryPath}: .git probe inconclusive`)
          continue
        }
        if (gitEntry === "absent") {
          // A bare repository has no `.git` entry but is data, not an
          // orphan shell: detect it and fail closed to keep.
          const bareProbe = await runGit(["rev-parse", "--is-bare-repository"], entryReal)
          if (bareProbe.ok && bareProbe.stdout.trim() === "true") {
            candidates.push({
              candidate: {
                directory: entryPath,
                kind: "git",
                isCanonical: false,
                isBare: true,
                isLocked: false,
                liveSession: false,
                insideConfiguredPool: true,
                removeForeignRepositories: false,
              },
              decision: keep("bare repository"),
            })
            continue
          }
          candidates.push({
            candidate: {
              directory: entryPath,
              kind: "nongit",
              isCanonical: false,
              isBare: false,
              isLocked: false,
              liveSession: await liveSessionFor(entryReal),
              insideConfiguredPool: true,
              removeForeignRepositories: false,
            },
          })
          continue
        }
        // A .git entry that is not a registered worktree of this repository.
        // Fail closed: same-repo orphans and unresolvable repositories stay
        // (plan row 13); only a provably different common dir is a foreign
        // clone (row 12). The keep decision states the actual cause instead
        // of routing through the generic GitHub-unavailable gate.
        const commonDirResult = await runGit(["rev-parse", "--git-common-dir"], entryReal)
        let foreign = false
        if (commonDirResult.ok) {
          const commonDir = commonDirResult.stdout.trim()
          const absolute = path.isAbsolute(commonDir) ? commonDir : path.resolve(entryReal, commonDir)
          let commonReal: string
          try {
            commonReal = await realpath(absolute)
          } catch {
            commonReal = absolute
          }
          if (commonDir !== "") {
            const comparison = await sameCommonDir(commonReal)
            foreign = comparison === "different"
          }
        }
        if (!foreign) {
          candidates.push({
            candidate: {
              directory: entryPath,
              kind: "git",
              isCanonical: false,
              isBare: false,
              isLocked: false,
              liveSession: false,
              insideConfiguredPool: true,
              removeForeignRepositories: false,
              github: "unknown",
            },
            decision: keep("same-repo or unresolvable pool entry"),
          })
          continue
        }
        const dirty = await gitIsDirty(entryReal)
        const locked = await isWorktreeLocked(entryReal)
        candidates.push({
          candidate: {
            directory: entryPath,
            kind: "foreign",
            isCanonical: false,
            isBare: false,
            isLocked: locked === true,
            lockUnknown: locked === undefined,
            dirty,
            liveSession: await liveSessionFor(entryReal),
            insideConfiguredPool: true,
            removeForeignRepositories: policy.removeForeignRepositories === true,
          },
        })
      }
    }
    return candidates
  }

  let canonicalCommonDir: string | undefined
  let canonicalCommonDirKnown = false
  /**
   * Tri-state same-repo comparison for pool entries: "same", "different", or
   * "unknown" when either side cannot be resolved. Unknown fails closed —
   * the caller keeps the entry — because misclassifying a same-repo orphan
   * as a foreign clone would route it into the destructive trash path.
   */
  async function sameCommonDir(commonReal: string): Promise<"same" | "different" | "unknown"> {
    if (!canonicalCommonDirKnown) {
      const result = await runGit(["rev-parse", "--git-common-dir"], canonicalDirectory)
      if (!result.ok) return "unknown"
      const raw = result.stdout.trim()
      if (!raw) return "unknown"
      const absolute = path.isAbsolute(raw) ? raw : path.resolve(canonicalDirectory, raw)
      try {
        canonicalCommonDir = await realpath(absolute)
      } catch {
        canonicalCommonDir = absolute
      }
      canonicalCommonDirKnown = true
    }
    return commonReal === canonicalCommonDir ? "same" : "different"
  }

  // -- trash -------------------------------------------------------------
  async function trashEntry(candidate: WorktreeCandidate): Promise<boolean> {
    if (disposed) return false
    const pool = poolReals.find((p) => isPathInside(p, candidate.directory))
    if (!pool) return false
    const trashDir = path.join(pool, TRASH_DIRECTORY_NAME)
    await mkdir(trashDir, { recursive: true })
    // The created destination must be strictly inside the resolved pool: a
    // symlinked `.engram-trash` that escapes the pool must never receive
    // trashed entries.
    let trashResolved: string
    try {
      trashResolved = await realpath(trashDir)
    } catch {
      return false
    }
    if (!isPathInside(pool, trashResolved) || trashResolved === pool) {
      log(`[engram-plugin] worktree-cleanup refused to trash into ${trashDir}: escapes the pool`)
      return false
    }
    // Trashed names must be unique: two same-basename candidates trashed in
    // the same millisecond would otherwise collide. Only a confirmed ENOENT
    // proves a name is free; any other stat error aborts the trash move
    // (observable, fail-closed) instead of attempting an unverified rename.
    let name = `${now()}-${path.basename(candidate.directory)}`
    let target = path.join(trashDir, name)
    for (let attempt = 1; ; attempt += 1) {
      try {
        await stat(target)
        name = `${now()}-${attempt}-${path.basename(candidate.directory)}`
        target = path.join(trashDir, name)
      } catch (error) {
        if ((error as NodeJS.ErrnoException).code !== "ENOENT") {
          log(`[engram-plugin] worktree-cleanup refused to trash into ${trashDir}: name probe failed (${(error as NodeJS.ErrnoException).code})`)
          return false
        }
        break
      }
    }
    if (disposed) return false
    await rename(candidate.directory, target)
    log(`[engram-plugin] worktree-cleanup trashed ${candidate.directory} -> ${target}`)
    return true
  }

  /**
   * Trash entries eligible for purge: past retention by name age AND
   * realpath-contained in the trash directory (a symlink that resolves
   * outside is never purgeable). Shared by the purge and the dry-run count
   * so the report never promises destruction apply would not perform.
   */
  async function listPurgeableTrash(): Promise<Array<{ targetReal: string; trashDir: string }>> {
    const purgeable: Array<{ targetReal: string; trashDir: string }> = []
    for (const pool of policy.poolDirectories || []) {
      let poolReal: string
      let trashDir: string
      try {
        poolReal = await realpath(pool)
        trashDir = await realpath(path.join(poolReal, TRASH_DIRECTORY_NAME))
      } catch {
        continue
      }
      // The resolved trash root must sit strictly inside the resolved pool
      // BEFORE any entry is read: a symlinked `.engram-trash` escaping the
      // pool must never be purged from.
      if (!isPathInside(poolReal, trashDir) || trashDir === poolReal) continue
      let entries: string[]
      try {
        entries = await readdir(trashDir)
      } catch {
        continue
      }
      for (const name of entries) {
        const ageMs = parseTrashEntryAgeMs(name)
        if (ageMs === undefined) continue // unparseable: keep (fail closed)
        if (now() - ageMs < trashRetentionMs) continue
        const target = path.join(trashDir, name)
        let targetReal: string
        try {
          targetReal = await realpath(target)
        } catch {
          continue
        }
        // Re-checked at the deletion boundary: an entry that resolves
        // outside the trash root (symlink escape) is never purgeable.
        if (!isPathInside(trashDir, targetReal) || targetReal === trashDir) continue
        purgeable.push({ targetReal, trashDir })
      }
    }
    return purgeable
  }

  async function purgeTrash(): Promise<void> {
    for (const { targetReal, trashDir } of await listPurgeableTrash()) {
      if (disposed) return
      // Re-verify at the deletion boundary: the listing happened earlier in
      // this pass, and the path may have been replaced by a restore script
      // or a fresh trash entry in the interim. Age, realpath, and
      // containment must all still hold; any mismatch skips the entry.
      const ageMs = parseTrashEntryAgeMs(path.basename(targetReal))
      if (ageMs === undefined || now() - ageMs < trashRetentionMs) continue
      let currentReal: string
      try {
        currentReal = await realpath(targetReal)
      } catch {
        continue
      }
      if (currentReal !== targetReal) continue
      if (!isPathInside(trashDir, currentReal) || currentReal === trashDir) continue
      // Disposal can land during the realpath await above: no destructive
      // purge outlives the teardown, so the boundary stays tight at the rm.
      if (disposed) return
      try {
        await rm(targetReal, { recursive: true, force: true })
        log(`[engram-plugin] worktree-cleanup purged trash entry ${targetReal}`)
      } catch (error) {
        // A busy/protected entry must not abort the remaining purges; the
        // periodic reconcile retries it on the next pass.
        const message = error instanceof Error ? error.message : String(error)
        log(`[engram-plugin] worktree-cleanup failed to purge ${targetReal}: ${message}`)
      }
    }
  }

  /** Count trash entries past retention without deleting them (dry-run). */
  async function countExpiredTrash(): Promise<number> {
    return (await listPurgeableTrash()).length
  }

  /**
   * Authoritative pre-removal cleanliness check for `git worktree remove`:
   * untracked non-ignored files make git refuse. Policy (deliberate, probe-
   * verified on git 2.x): `--force` is NEVER used; ignored files (e.g.
   * `node_modules/`, build outputs) empirically do NOT block `git worktree
   * remove`, so they are not dirt here; a git version that refuses anyway
   * produces a logged failed removal and the worktree is kept (fail-safe,
   * recoverable). The decision pass's exclusion-based dirty flag is not
   * enough because it also excludes plugin-owned caches, which ARE deleted
   * here (tool-owned, never user work) when they are the only dirt. The
   * deletion is conditional on the confirmed removal: only the apply branch
   * passes cleanCaches=true, immediately before `git worktree remove` in
   * the same loop iteration, and paths are child-scoped to this worktree.
   * If the removal then fails, the worktree is kept and the caches rebuild
   * on the next index pass.
   */
  async function isRemovalClean(directory: string, cleanCaches: boolean): Promise<boolean | undefined> {
    const statusArgs = ["status", "--porcelain", "-z", "--untracked-files=normal", "--", ":/"]
    const result = await runGit(statusArgs, directory)
    if (!result.ok) return undefined
    const entries = parsePorcelainZEntries(result.stdout)
    if (entries.length === 0) return true
    // Only UNTRACKED cache content is tool-owned: a MODIFIED TRACKED file
    // inside .zvec-grep/.serena (e.g. committed Serena memories) is user
    // work, and deleting it would destroy uncommitted modifications.
    const owned = entries.every((entry) => entry.untracked && isOwnedCachePath(entry.path))
    if (!owned) return false
    if (!cleanCaches) return true // dry-run: report the removal apply would perform
    // Disposal is re-checked INSIDE the deletion loop: each cache directory
    // is a separate destructive mutation, and dispose can fire between them.
    // A locked/busy cache file (running indexer) fails the cleanliness check
    // closed instead of aborting the whole removal pass with a half-deleted
    // tree.
    try {
      for (const name of PLUGIN_OWNED_CACHE_PATHS) {
        if (disposed) return undefined
        await rm(path.join(directory, name), { recursive: true, force: true })
      }
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error)
      log(`[engram-plugin] worktree-cleanup could not clear plugin-owned caches in ${directory}: ${message}`)
      return undefined
    }
    const after = await runGit(statusArgs, directory)
    if (!after.ok) return undefined
    return parsePorcelainZEntries(after.stdout).length === 0
  }


  /** Heartbeat: a live holder refreshes its lock entry's mtime after each
   * candidate and re-verifies ownership (pid+start+nonce must all match —
   * entry names are per-instance, so a foreign entry can never masquerade
   * as ours). The legacy tombstone is refreshed alongside so pre-generations
   * builds keep seeing a live holder; a vanished tombstone is rewritten
   * (best effort) rather than treated as ownership loss — the entry is the
   * authority. Returns false when ownership is unprovable, so the caller
   * aborts before any further mutation — two evaluators must never act
   * concurrently. */
  async function refreshLockMtime(): Promise<boolean> {
    if (!ownRecord || !ownEntryPath) {
      // Unset state means the heartbeat fired outside a held evaluation
      // (an ordering regression): ownership is unprovable, and the abort
      // must be as observable as every other ownership-loss path.
      log("[engram-plugin] worktree-cleanup aborted evaluation: lock state missing at heartbeat")
      return false
    }
    const currentRecord = parseLockRecord(await readFile(ownEntryPath, "utf8").catch(() => undefined))
    if (currentRecord === undefined) {
      // Missing or unparseable entry: ownership is unprovable. Fail closed.
      log("[engram-plugin] worktree-cleanup aborted evaluation: lock entry missing or unreadable")
      return false
    }
    if (
      currentRecord.pid !== ownRecord.pid ||
      currentRecord.startedAt !== ownRecord.startedAt ||
      currentRecord.nonce !== ownRecord.nonce
    ) {
      log("[engram-plugin] worktree-cleanup aborted evaluation: lock entry no longer belongs to this holder")
      return false
    }
    const stamp = new Date(now())
    try {
      await utimes(ownEntryPath, stamp, stamp)
    } catch {
      /* best effort: ownership was just proven by reading the record */
    }
    // Legacy tombstone: refresh when it is still ours; rewrite when it
    // vanished (a pre-generations sweeper may have consumed it). A FOREIGN
    // record means another evaluator believes it holds the lock (e.g. a
    // pre-generations build whose steal check passed after our best-effort
    // utimes failed) — two evaluators must never act concurrently, so
    // ownership of the pair is unprovable and we fail closed.
    const tombstone = parseLockRecord(await readFile(lockPath, "utf8").catch(() => undefined))
    if (
      tombstone &&
      tombstone.pid === ownRecord.pid &&
      tombstone.startedAt === ownRecord.startedAt &&
      tombstone.nonce === ownRecord.nonce
    ) {
      // Refresh the tombstone's mtime. A persistent failure (EACCES, or the
      // file renamed away by a concurrent pre-generations sweeper between
      // the read and the utimes) would let the tombstone go stale and a
      // pre-generations build steal it mid-evaluation — fail closed.
      try {
        await utimes(lockPath, stamp, stamp)
      } catch {
        log("[engram-plugin] worktree-cleanup aborted evaluation: could not refresh legacy lock tombstone")
        return false
      }
    } else if (tombstone === undefined) {
      // Rewrite the vanished tombstone. A failure (EEXIST means a foreign
      // holder appeared between the read and this write; anything else
      // means we cannot keep the tombstone fresh) makes co-existence with
      // a pre-generations holder possible — fail closed and abort.
      try {
        await writeFile(lockPath, `${JSON.stringify(ownRecord)}\n`, { flag: "wx" })
      } catch {
        log("[engram-plugin] worktree-cleanup aborted evaluation: could not rewrite legacy lock tombstone")
        return false
      }
    } else {
      log("[engram-plugin] worktree-cleanup aborted evaluation: legacy lock tombstone belongs to another holder")
      return false
    }
    return true
  }

  /**
   * Shared consume-time confirmation for the dry-run and apply branches:
   * re-run the full decision gate with fresh fetchers, then the
   * authoritative removal-cleanliness check (dry-run reports, apply clears
   * plugin-owned caches). `proceed` false means the candidate is kept, with
   * a human-readable reason.
   */
  async function confirmRemoval(
    candidate: WorktreeCandidate,
    decision: CleanupDecision,
    repo: string | undefined,
  ): Promise<{ proceed: boolean; reason: string; decision?: CleanupDecision }> {
    const reverified = await reverify(candidate, repo)
    if (!reverified) {
      return { proceed: false, reason: "re-verification failed" }
    }
    if (reverified.action !== decision.action) {
      return { proceed: false, reason: `state changed during evaluation (${reverified.reason})` }
    }
    if (decision.action === "remove") {
      // Report-only cleanliness: the actual cache deletion is deferred until
      // every keep-capable gate has passed, so a late liveness/lock keep
      // never leaves a half-cleaned tree behind.
      const removalClean = await isRemovalClean(candidate.directory, false)
      if (removalClean === false) {
        return { proceed: false, reason: "non-tool dirt present" }
      }
      if (removalClean === undefined) {
        return { proceed: false, reason: "removal cleanliness unavailable" }
      }
    }
    return { proceed: true, reason: reverified.reason, decision: reverified }
  }

  /**
   * Heartbeat wrapper for evaluate: on ownership loss the evaluation aborts
   * AND releases the minimum-interval stamp, so an aborted pass does not
   * silently suppress the next trigger.
   */
  async function keepLockOrAbort(): Promise<boolean> {
    if (await refreshLockMtime()) return true
    lastEvaluationAtMs = 0
    return false
  }

  // -- evaluation ---------------------------------------------------------
  /** Registry-refresh retry state: a failed refresh must be retried on
   * later evaluations even with no new removals, so OpenCode's inventory
   * cannot drift stale. */
  let refreshPending = false
  async function refreshRegistry(): Promise<void> {
    try {
      await refreshWorktrees()
      refreshPending = false
    } catch (error) {
      refreshPending = true
      const message = error instanceof Error ? error.message : String(error)
      log(`[engram-plugin] worktree-cleanup worktree refresh failed (will retry): ${message}`)
    }
  }

  /**
   * In-flight evaluation tracking: dispose() awaits the running evaluation so
   * no evaluation outlives the teardown that owns it. The AsyncLocalStorage
   * context lets dispose detect the self-dispose case (a gate or injected
   * hook calling dispose FROM INSIDE the evaluation must not deadlock on
   * awaiting its own completion — the in-evaluation disposed checks abort
   * it instead).
   */
  const evaluationContext = new AsyncLocalStorage<true>()
  /** ALL in-flight evaluations: dispose() awaits every one, not just the
   * latest (two can coexist — run1 holding the lock, run2 queued behind
   * the instance mutex — and either may be mid-removal at teardown). */
  const runningEvaluations = new Set<Promise<void>>()

  /** Post-heartbeat liveness boundary shared by the remove and trash
   * branches: the heartbeat's refreshLockMtime awaits are the last window
   * before each destructive action, and a session persisted during them
   * (or a failing store refresh) is invisible to every earlier gate.
   * Returns true when the candidate must be KEPT. */
  async function heartbeatBoundaryKeeps(candidateDir: string, finalReal: string): Promise<boolean> {
    if (!(await mergeStoredSessions())) {
      log(`[engram-plugin] worktree-cleanup kept ${candidateDir}: session-store refresh failed after the lock heartbeat`)
      return true
    }
    pruneSessionIndex()
    if (await liveSessionFor(finalReal)) {
      log(`[engram-plugin] worktree-cleanup kept ${candidateDir}: a live session appeared during the lock heartbeat`)
      return true
    }
    return false
  }

  async function runEvaluation(reason: string): Promise<void> {
    if (disposed || options.observeOnly) return
    const current = now()
    if (current - lastEvaluationAtMs < minEvaluationIntervalMs) return
    const acquired = await acquireLock()
    if (!acquired.held) return
    // Re-check disposal and the interval AFTER the lock: a trigger whose
    // pre-checks ran while a sibling evaluation still held this instance's
    // mutex queued behind it against STALE state; without these re-checks
    // it would run a full second evaluation back-to-back (defeating the
    // minimum interval) — or proceed after its owner tore down.
    if (disposed || now() - lastEvaluationAtMs < minEvaluationIntervalMs) {
      await acquired.release()
      return
    }
    // The interval is recorded after the viability check below, so neither
    // a lock-contended cycle nor a transient git failure consumes it.
    const release = acquired.release
    try {
      // Evict expired gh-facts cache entries so the map cannot grow without
      // bound across evaluations (the TTL only governs reuse, not eviction).
      for (const [key, entry] of cache) {
        if (now() - entry.fetchedAt >= GH_FACTS_TTL_MS) cache.delete(key)
      }
      // Retry a previously failed registry refresh even when this pass makes
      // no removals, so OpenCode's inventory cannot drift stale.
      if (refreshPending) await refreshRegistry()
      // First load and sibling merge share one storage read: the merge is
      // only needed to adopt entries observed since this instance loaded.
      // A failed refresh fails the whole evaluation closed: sibling
      // liveness evidence must be current before any destructive decision.
      const wasLoaded = sessionIndexLoaded
      const indexReady =
        (await ensureSessionIndex()) && (!wasLoaded || (await mergeStoredSessions()))
      if (!indexReady) {
        log(
          "[engram-plugin] worktree-cleanup skipped evaluation: session-store refresh failed; " +
            "sibling liveness cannot be verified",
        )
        return
      }
      pruneSessionIndex()
      sessionRealCache.clear()
      const [worktreeList, repo] = await Promise.all([
        runGit(["worktree", "list", "--porcelain"], canonicalDirectory),
        resolveRepoSlug(),
      ])
      if (repo === undefined) {
        log(
          "[engram-plugin] worktree-cleanup cannot resolve a GitHub repository slug; " +
            "candidates fail closed (kept) until the origin remote is parsable",
        )
      }
      if (!worktreeList.ok) {
        log(
          `[engram-plugin] worktree-cleanup skipped evaluation: git worktree list failed ` +
            `(${worktreeList.stderr.trim() || "no output"})`,
        )
        return
      }
      // Record the evaluation start only after the viability check so a
      // transient git failure does not consume the minimum interval.
      // Re-read the clock: lock acquisition may have taken time.
      lastEvaluationAtMs = now()
      const entries = parseWorktreeList(worktreeList.stdout)
      const canonicalReal = await realpath(canonicalDirectory).catch(() => path.resolve(canonicalDirectory))
      poolReals.length = 0
      for (const pool of policy.poolDirectories || []) {
        try {
          poolReals.push(await realpath(pool))
        } catch {
          /* missing pool directory: nothing to scan */
        }
      }
      const knownGitPaths = new Set<string>()
      for (const entry of entries) {
        try {
          knownGitPaths.add(await realpath(entry.directory))
        } catch {
          knownGitPaths.add(path.resolve(entry.directory))
        }
      }
      const decisions: Array<{ candidate: WorktreeCandidate; decision: CleanupDecision }> = []
      for (const entry of entries) {
        if (disposed) return
        if (entry.bare) {
          decisions.push({
            candidate: {
              directory: entry.directory,
              kind: "git",
              isCanonical: false,
              isBare: true,
              isLocked: false,
              liveSession: false,
              insideConfiguredPool: false,
              removeForeignRepositories: false,
            },
            decision: keep("bare repository"),
          })
          continue
        }
        const built = await buildGitCandidate(entry, canonicalReal, repo)
        if (!(await keepLockOrAbort())) return
        if (!built) continue
        decisions.push({ candidate: built.candidate, decision: built.decision ?? decideWorktreeRemoval(built.candidate) })
      }
      for (const { candidate, decision } of await scanPools(knownGitPaths, canonicalReal)) {
        if (!(await keepLockOrAbort())) return
        decisions.push({ candidate, decision: decision ?? decideWorktreeRemoval(candidate) })
      }

      let removals = 0
      for (const { candidate, decision } of decisions) {
        if (disposed) return
        if (!(await keepLockOrAbort())) return
        if (decision.action === "keep") {
          log(`[engram-plugin] worktree-cleanup keep ${candidate.directory} (${decision.reason})`)
          continue
        }
        // Shared consume-time confirmation so the dry-run report always
        // equals what apply would do: the full gate re-runs with fresh
        // fetchers, then the authoritative cleanliness check runs with the
        // branch's cache-clearing mode.
        const confirmed = await confirmRemoval(candidate, decision, repo)
        if (disposed) return
        if (!confirmed.proceed) {
          log(
            `[engram-plugin] worktree-cleanup ${apply ? "kept" : "would keep"} ${candidate.directory}: ${confirmed.reason}`,
          )
          continue
        }
        if (!apply) {
          log(
            `[engram-plugin] worktree-cleanup would ${confirmed.decision?.action ?? decision.action} ` +
              `${candidate.directory} (${confirmed.decision?.reason ?? decision.reason}); ` +
              `enable worktreeCleanup.apply to act`,
          )
          continue
        }
        // Final liveness boundary: the confirmation queries above can take
        // minutes (gh subprocess waits), so session liveness is re-read
        // immediately before the destructive action — including entries
        // sibling instances observed and persisted during the confirmation.
        // A failed store refresh keeps the candidate: sibling liveness
        // cannot be verified, so nothing is destroyed on stale evidence.
        let finalReal: string
        try {
          finalReal = await realpath(candidate.directory)
        } catch {
          continue
        }
        if (!(await mergeStoredSessions())) {
          log(`[engram-plugin] worktree-cleanup kept ${candidate.directory}: session-store refresh failed at the removal boundary`)
          continue
        }
        pruneSessionIndex()
        if (await liveSessionFor(finalReal)) {
          log(`[engram-plugin] worktree-cleanup kept ${candidate.directory}: a live session appeared during confirmation`)
          continue
        }
        // Heartbeat immediately before the destructive action: the
        // confirmation above can take minutes of gh/git waits, long past
        // the lock's staleness threshold.
        if (!(await keepLockOrAbort())) return
        // Tail-window tightening: a session event can resolve during the
        // heartbeat's awaits; the map is re-read once more (the realpath
        // cache makes the second pass ~free).
        if (await liveSessionFor(finalReal)) {
          log(`[engram-plugin] worktree-cleanup kept ${candidate.directory}: a live session appeared during confirmation`)
          continue
        }
        if (decision.action === "remove") {
          // Disposal must abort even an already-confirmed removal: no
          // destructive action outlives its owner.
          if (disposed) return
          // NOW the cache deletion happens: every keep-capable gate above
          // has passed, so the only paths past this point are removal or a
          // git-level refusal (caches rebuild on the next index pass).
          const removalClean = await isRemovalClean(candidate.directory, true)
          if (removalClean !== true) {
            log(
              `[engram-plugin] worktree-cleanup kept ${candidate.directory}: ` +
                `${removalClean === false ? "non-tool dirt appeared" : "removal cleanliness unavailable"}`,
            )
            continue
          }
          // Liveness recheck AFTER the cleanliness operation: its git-status
          // and cache-deletion awaits are another window in which a session
          // (or a sibling's observation of one) can land on this worktree.
          // A FAILED merge keeps the candidate too — sibling liveness cannot
          // be verified, so nothing is destroyed on stale evidence, exactly
          // like the removal-boundary merge above.
          if (!(await mergeStoredSessions())) {
            log(`[engram-plugin] worktree-cleanup kept ${candidate.directory}: session-store refresh failed after the removal-cleanliness check`)
            continue
          }
          pruneSessionIndex()
          if (await liveSessionFor(finalReal)) {
            log(`[engram-plugin] worktree-cleanup kept ${candidate.directory}: a live session appeared during the removal-cleanliness check`)
            continue
          }
          // The heartbeat runs here (the final lock-ownership gate), and
          // its refreshLockMtime awaits are covered by the post-heartbeat
          // boundary below: no destructive action outlives its owner.
          if (disposed) return
          if (!(await keepLockOrAbort())) return
          // The heartbeat's refreshLockMtime awaits are the LAST window
          // before the destructive action: a session observation (or a
          // sibling's persisted one, or disposal) landing during them is
          // invisible to every check above — the mutex covers only lock
          // acquisition, and observeSession takes no lock.
          if (await heartbeatBoundaryKeeps(candidate.directory, finalReal)) continue
          if (disposed) return
          const removed = await runRemovalGit(["worktree", "remove", candidate.directory], canonicalDirectory)
          if (removed.ok) {
            removals += 1
            // A refresh hiccup must not abort the remaining confirmed
            // removals of this pass; the pending flag retries it later.
            await refreshRegistry()
            log(`[engram-plugin] worktree-cleanup removed worktree ${candidate.directory} (${decision.reason})`)
          } else {
            log(
              `[engram-plugin] worktree-cleanup failed to remove ${candidate.directory}: ` +
                `${removed.stderr.trim() || "git worktree remove failed"}`,
            )
          }
        } else {
          // The shared heartbeat's refreshLockMtime awaits are a window
          // here too (same class as the remove branch's post-heartbeat
          // boundary): a session persisted during them must be merged and
          // re-read before the destructive trash move.
          if (await heartbeatBoundaryKeeps(candidate.directory, finalReal)) continue
          if (disposed) return
          const trashed = await trashEntry(candidate).catch((error: unknown) => {
            const message = error instanceof Error ? error.message : String(error)
            log(`[engram-plugin] worktree-cleanup failed to trash ${candidate.directory}: ${message}`)
            return false
          })
          if (!trashed) {
            log(`[engram-plugin] worktree-cleanup kept ${candidate.directory}: trash move did not complete`)
          }
        }
      }
      if (removals > 0) {
        log(`[engram-plugin] worktree-cleanup removed ${removals} worktree(s) in ${reason} pass`)
      }
      // Purging trash is destructive too: report-only unless apply is set.
      if (apply) {
        await purgeTrash()
      } else {
        const expired = await countExpiredTrash()
        if (expired > 0) {
          log(
            `[engram-plugin] worktree-cleanup would purge ${expired} expired trash entr` +
              `${expired === 1 ? "y" : "ies"}; enable worktreeCleanup.apply to act`,
          )
        }
      }
    } finally {
      await release()
    }
    log(`[engram-plugin] worktree-cleanup evaluation finished (${reason})`)
  }

  async function reverify(
    candidate: WorktreeCandidate,
    repo: string | undefined,
  ): Promise<CleanupDecision | undefined> {
    let candidateReal: string
    try {
      candidateReal = await realpath(candidate.directory)
    } catch {
      return undefined
    }
    const liveSession = await liveSessionFor(candidateReal)
    if (candidate.kind === "nongit" || candidate.kind === "foreign") {
      if (candidate.kind === "nongit") {
        // Re-probe the classification instead of trusting the decision pass:
        // a directory that gained a `.git` entry or became a bare repository
        // between the pool scan and the trash move must not be trashed as an
        // orphan shell. lstat semantics: a dangling `.git` symlink still
        // proves an entry; only confirmed absence continues.
        const gitEntry = await probeGitEntry(candidateReal)
        if (gitEntry !== "absent") return undefined
        const bareProbe = await runGit(["rev-parse", "--is-bare-repository"], candidateReal)
        if (bareProbe.ok && bareProbe.stdout.trim() === "true") return undefined
      }
      // Ancestor re-check against a FRESH worktree listing for BOTH
      // trash-bound kinds: a worktree registered beneath this directory
      // since the scan must keep it, and a failed listing fails closed.
      const listing = await runGit(["worktree", "list", "--porcelain"], canonicalDirectory)
      if (!listing.ok) return undefined
      for (const registered of parseWorktreeList(listing.stdout)) {
        let registeredReal: string
        try {
          registeredReal = await realpath(registered.directory)
        } catch {
          registeredReal = path.resolve(registered.directory)
        }
        if (isPathInside(candidateReal, registeredReal) && candidateReal !== registeredReal) {
          return undefined
        }
      }
      if (candidate.kind === "nongit") {
        const fresh: WorktreeCandidate = { ...candidate, liveSession }
        return decideWorktreeRemoval(fresh)
      }
    }
    const dirty = await gitIsDirty(candidate.directory)
    if (candidate.kind === "foreign") {
      // Re-probe the foreign classification at consume time: a directory
      // re-initialized as a same-repo worktree between the scan and the
      // trash move must not be trashed on the minutes-stale scan verdict.
      const commonDirResult = await runGit(["rev-parse", "--git-common-dir"], candidateReal)
      if (!commonDirResult.ok) return undefined
      const commonDir = commonDirResult.stdout.trim()
      if (!commonDir) return undefined
      const absolute = path.isAbsolute(commonDir) ? commonDir : path.resolve(candidateReal, commonDir)
      let commonReal: string
      try {
        commonReal = await realpath(absolute)
      } catch {
        commonReal = absolute
      }
      if ((await sameCommonDir(commonReal)) !== "different") return undefined
      // Mirror the git branch's symmetric lock re-check: foreign removal is
      // a raw rename-to-trash, so git's own lock refusal is no backstop.
      const locked = await isWorktreeLocked(candidate.directory)
      return decideWorktreeRemoval({
        ...candidate,
        dirty,
        liveSession,
        isLocked: locked === true,
        // An unavailable probe stays unknown and keeps the candidate;
        // never reuse the decision-pass value.
        lockUnknown: locked === undefined,
      })
    }
    // Re-read HEAD and branch from the worktree itself: the decision-pass
    // values can be minutes stale after gh subprocess waits, and a stale
    // headSha could match a merged PR's headRefOid even though a newer
    // commit never landed.
    const headSha = (await runGit(["rev-parse", "HEAD"], candidate.directory)).stdout.trim() || undefined
    const branchInfo = await runGit(["rev-parse", "--abbrev-ref", "HEAD"], candidate.directory)
    const branch = branchInfo.stdout.trim() === "HEAD" ? undefined : branchInfo.stdout.trim() || undefined
    const parsed = branch ? parseIssueOrPrNumber(branch) : undefined
    // Consume time honors the gh backoff like the decision pass does.
    const github =
      repo && branch && now() >= ghBackoffUntil
        ? await fetchGithubFacts({ runGh, repo, branch, parsed })
        : "unknown"
    if (github !== "unknown") recordGhResult(github, candidate.directory)
    const reachable = branch ? await commitsRemoteReachable(branch, candidate.directory, repo) : undefined
    const locked = await isWorktreeLocked(candidate.directory)
    return decideWorktreeRemoval({
      ...candidate,
      dirty,
      liveSession,
      isLocked: locked === true,
      // An unavailable probe stays unknown and keeps the candidate; never
      // reuse the decision-pass value.
      lockUnknown: locked === undefined,
      // The branch may have changed since the decision pass: re-resolve the
      // route opt-in from the re-read branch, not the stale value.
      routeEnabled: isBranchRouteEnabled && branch ? isBranchRouteEnabled(branch) : candidate.routeEnabled,
      branch,
      headSha,
      github,
      commitsRemoteReachable: reachable,
      parsed,
    })
  }

  /**
   * Whether the worktree is locked, via the admin `locked` file. Reading the
   * marker directly keeps the check cheap for consume-time re-verification;
   * undefined when it cannot be determined (fail closed by the caller).
   */
  async function isWorktreeLocked(directory: string): Promise<boolean | undefined> {
    const gitdirResult = await runGit(["rev-parse", "--git-dir"], directory)
    if (!gitdirResult.ok) return undefined
    const gitdir = gitdirResult.stdout.trim()
    if (!gitdir) return undefined
    const admin = path.isAbsolute(gitdir) ? gitdir : path.resolve(directory, gitdir)
    try {
      await stat(path.join(admin, "locked"))
      return true
    } catch (error) {
      const code = (error as NodeJS.ErrnoException).code
      if (code === "ENOENT") return false
      return undefined
    }
  }

  // -- triggers -----------------------------------------------------------
  /**
   * Public evaluation entry: tracks the in-flight run so dispose() can await
   * it. Runs inside the AsyncLocalStorage context so a dispose() invoked from
   * within the evaluation (gate or injected hook) recognizes itself and skips
   * the await instead of deadlocking.
   */
  function evaluate(reason: string): Promise<void> {
    if (disposed || options.observeOnly) return Promise.resolve()
    const run = evaluationContext.run(true, () => runEvaluation(reason))
    runningEvaluations.add(run)
    // Both handlers, so this derived promise never rejects (the caller
    // observes runEvaluation failures through `run` itself; a bare
    // .finally() would surface the same rejection a second time as an
    // unhandled rejection on the voided chain).
    run.then(
      () => runningEvaluations.delete(run),
      () => runningEvaluations.delete(run),
    )
    return run
  }

  function schedule(reason: string): void {
    if (disposed || pending || options.observeOnly) return
    pending = true
    scheduledTimer = setTimeout(() => {
      pending = false
      scheduledTimer = undefined
      void evaluate(reason).catch((error: unknown) => {
        const message = error instanceof Error ? error.message : String(error)
        log(`[engram-plugin] worktree-cleanup evaluation failed: ${message}`)
      })
    }, DEBOUNCE_MS)
    scheduledTimer.unref?.()
  }

  let started = false
  function start(): void {
    if (started) return
    started = true
    if (!options.observeOnly) {
      reconcileTimer = setInterval(() => schedule("periodic-reconcile"), reconcileIntervalMs)
      reconcileTimer.unref?.()
      schedule("startup")
    }
  }

  async function dispose(): Promise<void> {
    const selfDispose = evaluationContext.getStore() === true
    disposed = true
    if (scheduledTimer) clearTimeout(scheduledTimer)
    if (reconcileTimer) clearInterval(reconcileTimer)
    if (persistTimer) {
      // Flush the pending trailing write: dispose is terminal for this
      // instance, so the most recent observations must not be dropped.
      clearTimeout(persistTimer)
      persistTimer = undefined
      trackWrite(writeSessionIndex())
    }
    cache.clear()
    // Await ALL in-flight evaluations so no evaluation — including a
    // mid-`git worktree remove` (600s subprocess timeout) or mid-merge —
    // outlives its owner's teardown. Skipped when dispose was called FROM
    // INSIDE an evaluation: the in-evaluation disposed checks abort it,
    // and awaiting its own completion would deadlock.
    if (runningEvaluations.size > 0 && !selfDispose) {
      await Promise.allSettled([...runningEvaluations])
    }
    // Await in-flight persistence (including the flush above and any
    // observeSession that raced teardown) so the final terminal observation
    // lands before the storage port is torn down. Returns a promise; the
    // plugin's teardown may await it, and fire-and-forget callers are safe.
    await Promise.allSettled([...pendingWrites])
  }

  return {
    evaluate,
    schedule,
    start,
    dispose,
    observeSession,
    lockPath,
    lockEntriesDir,
  }
}
