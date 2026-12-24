// Decision-matrix and lifecycle tests for the stale-worktree cleanup (#356).
// The pure gate matrix runs on fixtures; the orchestrator runs end-to-end
// against real temporary Git repositories with a fake gh, so removal,
// refresh, trash, purge, and lock behavior are discriminated for real.
import { afterAll, beforeAll, beforeEach, describe, expect, test } from "bun:test"
import { execFileSync } from "node:child_process"
import { createHash } from "node:crypto"
import { mkdir, mkdtemp, readFile, readdir, rm, stat, utimes, writeFile } from "node:fs/promises"
import { tmpdir } from "node:os"
import * as path from "node:path"
import {
  acquireGenerationsLock,
  captureSweepStale,
  classifyGhResult,
  createWorktreeCleaner,
  decideWorktreeRemoval,
  isPathInside,
  legacyLockFilename,
  parseGitHubSlug,
  parseIssueOrPrNumber,
  parseLockRecord,
  parsePorcelainZ,
  parseTrashEntryAgeMs,
  parseWorktreeList,
  removeOwnRecordAt,
  scanSessionStores,
  shouldCleanupWorktrees,
  shouldStealLock,
  stripRemoteCredentials,
  sweepCaptureClaim,
  takeOverStaleLock,
  toEpochMs,
  type GithubFacts,
  type LockRecord,
  type WorktreeCandidate,
  type WorktreeCleanupPolicy,
} from "./worktree-cleanup"

// ---------------------------------------------------------------------------
// Pure decision matrix
// ---------------------------------------------------------------------------

function gitCandidate(overrides: Partial<WorktreeCandidate> = {}): WorktreeCandidate {
  return {
    directory: "/pool/363-pr3-lexical-residuals",
    kind: "git",
    isCanonical: false,
    isBare: false,
    isLocked: false,
    branch: "363-pr3-lexical-residuals",
    headSha: "abc123",
    dirty: false,
    commitsRemoteReachable: false,
    github: {
      prsByHead: [{ state: "merged", headRefOid: "abc123" }],
      openPrsReferencingIssue: 0,
      issue: { number: 363, state: "closed" },
    } satisfies GithubFacts,
    parsed: { kind: "issue", number: 363 },
    liveSession: false,
    insideConfiguredPool: false,
    removeForeignRepositories: false,
    ...overrides,
  }
}

describe("decideWorktreeRemoval gate matrix", () => {
  test("removes a closed issue with a merged PR and matching head", () => {
    const decision = decideWorktreeRemoval(gitCandidate())
    expect(decision.action).toBe("remove")
    expect(decision.reason).toContain("363")
  })

  test("removes after a squash merge even though ancestry says unpushed", () => {
    // commitsRemoteReachable is false (squash-merge breaks ancestry) but the
    // PR headRefOid matches the local head: the patch landed.
    const decision = decideWorktreeRemoval(
      gitCandidate({ commitsRemoteReachable: false, github: { prsByHead: [{ state: "merged", headRefOid: "abc123" }], openPrsReferencingIssue: 0, issue: { number: 363, state: "closed" } } }),
    )
    expect(decision.action).toBe("remove")
  })

  test("removes a closed issue with a closed unmerged PR whose commits are pushed", () => {
    const decision = decideWorktreeRemoval(
      gitCandidate({
        github: { prsByHead: [{ state: "closed", headRefOid: "abc123" }], openPrsReferencingIssue: 0, issue: { number: 363, state: "closed" } },
        commitsRemoteReachable: true,
      }),
    )
    expect(decision.action).toBe("remove")
  })

  test("removes a superseded attempt whose branch is fully pushed", () => {
    const decision = decideWorktreeRemoval(
      gitCandidate({
        github: { prsByHead: [], openPrsReferencingIssue: 0, issue: { number: 363, state: "closed" } },
        commitsRemoteReachable: true,
      }),
    )
    expect(decision.action).toBe("remove")
  })

  test("removes a merged PR with a deleted remote head branch (queried across all states)", () => {
    // prsByHead comes from --state all, so a deleted remote branch still
    // reports the merged PR with its headRefOid.
    const decision = decideWorktreeRemoval(
      gitCandidate({ parsed: { kind: "pr", number: 369 }, github: { prsByHead: [{ state: "merged", headRefOid: "abc123" }], openPrsReferencingIssue: 0, referencedPr: { number: 369, state: "merged" } } }),
    )
    expect(decision.action).toBe("remove")
  })

  test("keeps the canonical checkout", () => {
    expect(decideWorktreeRemoval(gitCandidate({ isCanonical: true })).action).toBe("keep")
  })

  test("keeps a bare repository", () => {
    expect(decideWorktreeRemoval(gitCandidate({ isBare: true })).action).toBe("keep")
  })

  test("keeps when a live session references the directory", () => {
    expect(decideWorktreeRemoval(gitCandidate({ liveSession: true })).action).toBe("keep")
  })

  test("keeps a dirty worktree", () => {
    expect(decideWorktreeRemoval(gitCandidate({ dirty: true })).action).toBe("keep")
  })

  test("keeps when git status is unavailable", () => {
    expect(decideWorktreeRemoval(gitCandidate({ dirty: undefined })).action).toBe("keep")
  })

  test("keeps a locked worktree", () => {
    expect(decideWorktreeRemoval(gitCandidate({ isLocked: true })).action).toBe("keep")
  })

  test("keeps a detached HEAD", () => {
    expect(decideWorktreeRemoval(gitCandidate({ branch: undefined, headSha: undefined, github: undefined, parsed: undefined })).action).toBe("keep")
  })

  test("keeps when GitHub state is unknown or errors", () => {
    expect(decideWorktreeRemoval(gitCandidate({ github: "unknown" })).action).toBe("keep")
    expect(
      decideWorktreeRemoval(gitCandidate({ github: { prsByHead: [], openPrsReferencingIssue: 0, error: "gh auth failed" } })).action,
    ).toBe("keep")
  })

  test("keeps an open PR for the head branch", () => {
    expect(
      decideWorktreeRemoval(gitCandidate({ github: { prsByHead: [{ state: "open", headRefOid: "abc123" }], openPrsReferencingIssue: 0, issue: { number: 363, state: "closed" } } })).action,
    ).toBe("keep")
  })

  test("keeps an open PR under a different head that references the issue", () => {
    expect(
      decideWorktreeRemoval(
        gitCandidate({ github: { prsByHead: [], openPrsReferencingIssue: 1, issue: { number: 363, state: "closed" } } }),
      ).action,
    ).toBe("keep")
  })

  test("keeps an open issue", () => {
    expect(
      decideWorktreeRemoval(
        gitCandidate({ github: { prsByHead: [{ state: "merged", headRefOid: "abc123" }], openPrsReferencingIssue: 0, issue: { number: 363, state: "open" } } }),
      ).action,
    ).toBe("keep")
  })

  test("keeps extra commits made after the merged PR", () => {
    expect(
      decideWorktreeRemoval(
        gitCandidate({ headSha: "def456", github: { prsByHead: [{ state: "merged", headRefOid: "abc123" }], openPrsReferencingIssue: 0, issue: { number: 363, state: "closed" } } }),
      ).action,
    ).toBe("keep")
  })

  test("keeps unlanded commits with no merged PR", () => {
    expect(
      decideWorktreeRemoval(
        gitCandidate({
          github: { prsByHead: [], openPrsReferencingIssue: 0, issue: { number: 363, state: "closed" } },
          commitsRemoteReachable: false,
        }),
      ).action,
    ).toBe("keep")
  })

  test("keeps when commit reachability is unavailable", () => {
    expect(
      decideWorktreeRemoval(
        gitCandidate({
          github: { prsByHead: [], openPrsReferencingIssue: 0, issue: { number: 363, state: "closed" } },
          commitsRemoteReachable: undefined,
        }),
      ).action,
    ).toBe("keep")
  })

  test("keeps an unparseable branch", () => {
    expect(
      decideWorktreeRemoval(
        gitCandidate({ branch: "t6-qualified-name-resolution", parsed: undefined, github: { prsByHead: [], openPrsReferencingIssue: 0 } }),
      ).action,
    ).toBe("keep")
  })

  test("keeps a PR-kind branch whose referenced PR is open", () => {
    expect(
      decideWorktreeRemoval(
        gitCandidate({
          parsed: { kind: "pr", number: 2506 },
          github: { prsByHead: [], openPrsReferencingIssue: 0, referencedPr: { number: 2506, state: "open" } },
        }),
      ).action,
    ).toBe("keep")
  })

  test("keeps an issue number that does not resolve", () => {
    expect(
      decideWorktreeRemoval(
        gitCandidate({ github: { prsByHead: [{ state: "merged", headRefOid: "abc123" }], openPrsReferencingIssue: 0 } }),
      ).action,
    ).toBe("keep")
  })

  test("removes an orphan non-git directory inside a configured pool", () => {
    const decision = decideWorktreeRemoval({
      directory: "/pool/orphan-shell",
      kind: "nongit",
      isCanonical: false,
      isBare: false,
      isLocked: false,
      liveSession: false,
      insideConfiguredPool: true,
      removeForeignRepositories: false,
    })
    expect(decision.action).toBe("remove-directory")
  })

  test("keeps a non-git directory outside a configured pool", () => {
    const decision = decideWorktreeRemoval({
      directory: "/elsewhere/orphan-shell",
      kind: "nongit",
      isCanonical: false,
      isBare: false,
      isLocked: false,
      liveSession: false,
      insideConfiguredPool: false,
      removeForeignRepositories: false,
    })
    expect(decision.action).toBe("keep")
  })

  test("keeps a foreign clone unless removeForeignRepositories is enabled", () => {
    const base = {
      directory: "/pool/demo-app",
      kind: "foreign" as const,
      isCanonical: false,
      isBare: false,
      isLocked: false,
      dirty: false,
      liveSession: false,
      insideConfiguredPool: true,
    }
    expect(decideWorktreeRemoval({ ...base, removeForeignRepositories: false }).action).toBe("keep")
    expect(decideWorktreeRemoval({ ...base, removeForeignRepositories: true }).action).toBe("remove-directory")
    expect(decideWorktreeRemoval({ ...base, removeForeignRepositories: true, dirty: true }).action).toBe("keep")
  })

  test("keeps a dirty foreign clone even when enabled", () => {
    expect(
      decideWorktreeRemoval({
        directory: "/pool/demo-app",
        kind: "foreign",
        isCanonical: false,
        isBare: false,
        isLocked: false,
        dirty: true,
        liveSession: false,
        insideConfiguredPool: true,
        removeForeignRepositories: true,
      }).action,
    ).toBe("keep")
  })

  test("keeps a locked foreign clone even when enabled", () => {
    expect(
      decideWorktreeRemoval({
        directory: "/pool/demo-app",
        kind: "foreign",
        isCanonical: false,
        isBare: false,
        isLocked: true,
        dirty: false,
        liveSession: false,
        insideConfiguredPool: true,
        removeForeignRepositories: true,
      }).action,
    ).toBe("keep")
  })

  test("keeps when the lock state is unknown", () => {
    const base = {
      directory: "/pool/363",
      kind: "git" as const,
      isCanonical: false,
      isBare: false,
      isLocked: false,
      lockUnknown: true,
      branch: "363-pr3",
      headSha: "abc",
      dirty: false,
      commitsRemoteReachable: true,
      github: {
        prsByHead: [{ state: "merged" as const, headRefOid: "abc" }],
        openPrsReferencingIssue: 0,
        issue: { number: 363, state: "closed" as const },
      },
      parsed: { kind: "issue" as const, number: 363 },
      liveSession: false,
      insideConfiguredPool: false,
      removeForeignRepositories: false,
    }
    expect(decideWorktreeRemoval(base).action).toBe("keep")
    expect(decideWorktreeRemoval({ ...base, lockUnknown: false }).action).toBe("remove")
  })

  test("keeps when the candidate's route did not opt into cleanup", () => {
    const base = {
      directory: "/pool/release",
      kind: "git" as const,
      isCanonical: false,
      isBare: false,
      isLocked: false,
      branch: "gateway-parseback-350",
      headSha: "abc",
      dirty: false,
      commitsRemoteReachable: true,
      github: {
        prsByHead: [{ state: "merged" as const, headRefOid: "abc" }],
        openPrsReferencingIssue: 0,
        issue: { number: 350, state: "closed" as const },
      },
      parsed: { kind: "issue" as const, number: 350 },
      liveSession: false,
      insideConfiguredPool: false,
      removeForeignRepositories: false,
    }
    expect(decideWorktreeRemoval({ ...base, routeEnabled: false }).action).toBe("keep")
    expect(decideWorktreeRemoval({ ...base, routeEnabled: true }).action).toBe("remove")
  })
})

// ---------------------------------------------------------------------------
// Parsers and helpers
// ---------------------------------------------------------------------------

describe("parseIssueOrPrNumber", () => {
  test.each([
    ["fix/356-worktree-cleanup", { kind: "issue", number: 356 }],
    ["363-pr3-lexical-residuals", { kind: "issue", number: 363 }],
    ["368-javac-parse-migration", { kind: "issue", number: 368 }],
    ["pr-2506-full-dependency-fix", { kind: "pr", number: 2506 }],
    ["pr/2506", { kind: "pr", number: 2506 }],
    ["feat/205-chunk-level-ablation", { kind: "issue", number: 205 }],
    ["fix/353-serena-call-wait-bound", { kind: "issue", number: 353 }],
  ] as const)("%s -> %j", (branch, expected) => {
    expect(parseIssueOrPrNumber(branch)).toEqual(expected)
  })

  test.each(["t6-qualified-name-resolution", "split-s2a", "gateway-parseback-350", "main"])(
    "%s is unparseable (documented residual)",
    (branch) => {
      expect(parseIssueOrPrNumber(branch)).toBeUndefined()
    },
  )

  test.each(["2026-12-22-release", "20260122-hotfix", "2026-12-22"])(
    "%s is a date/version shape, not an issue reference",
    (branch) => {
      expect(parseIssueOrPrNumber(branch)).toBeUndefined()
    },
  )

  test.each(["pr-20260122-hotfix", "pr-2026-12-22-release", "fix-2026-12-22-release", "feat-20260122-hotfix"])(
    "%s is a date/version shape in every prefix form",
    (branch) => {
      expect(parseIssueOrPrNumber(branch)).toBeUndefined()
    },
  )

  test.each(["2026_12_22-release", "fix-2026_12_22_release", "pr-2026_12_22"])(
    "%s is a date shape with underscore separators",
    (branch) => {
      expect(parseIssueOrPrNumber(branch)).toBeUndefined()
    },
  )

  test("large GitHub numbers parse; compact 8-digit dates do not", () => {
    expect(parseIssueOrPrNumber("fix-123456")).toEqual({ kind: "issue", number: 123456 })
    expect(parseIssueOrPrNumber("pr-123456")).toEqual({ kind: "pr", number: 123456 })
    expect(parseIssueOrPrNumber("123456-hotfix")).toEqual({ kind: "issue", number: 123456 })
    expect(parseIssueOrPrNumber("20260122-hotfix")).toBeUndefined()
    expect(parseIssueOrPrNumber("fix-20260122")).toBeUndefined()
  })

  test("parseGitHubSlug anchors the host and allows dotted repo names", () => {
    expect(parseGitHubSlug("https://github.com/jordigilh/engram.git")).toBe("jordigilh/engram")
    expect(parseGitHubSlug("git@github.com:jordigilh/engram.git")).toBe("jordigilh/engram")
    expect(parseGitHubSlug("ssh://git@github.com/jordigilh/engram")).toBe("jordigilh/engram")
    expect(parseGitHubSlug("https://github.com/jordigilh/my.repo.git")).toBe("jordigilh/my.repo")
    expect(parseGitHubSlug("https://gitlab.com/jordigilh/engram.git")).toBeUndefined()
    expect(parseGitHubSlug("https://evilgithub.com/o/r")).toBeUndefined()
    expect(parseGitHubSlug("https://github.com/single")).toBeUndefined()
    expect(parseGitHubSlug("")).toBeUndefined()
    // github.com as a PATH SEGMENT on another host is not GitHub.
    expect(parseGitHubSlug("https://gitlab.internal/github.com/o/r")).toBeUndefined()
    expect(parseGitHubSlug("ssh://git@mirror.example.com/github.com/o/r")).toBeUndefined()
  })
})

describe("classifyGhResult", () => {
  test("ok data", () => {
    expect(classifyGhResult({ ok: true, stdout: '[{"number":1}]', stderr: "" }, (raw) => (raw as unknown[]).length)).toEqual({
      status: "ok",
      data: 1,
    })
  })
  test("empty result is not an error", () => {
    expect(classifyGhResult({ ok: true, stdout: "[]", stderr: "" }, (raw) => (raw as unknown[]).length)).toEqual({
      status: "ok",
      data: 0,
    })
  })
  test("not-found stderr is empty, not error", () => {
    expect(
      classifyGhResult({ ok: false, stdout: "", stderr: "gh: Could not resolve to an issue: 9999" }, () => undefined, { notFoundIsEmpty: true }),
    ).toEqual({ status: "empty" })
  })
  test("auth failure is an error", () => {
    expect(classifyGhResult({ ok: false, stdout: "", stderr: "gh: auth token expired" }, () => undefined)).toEqual({
      status: "error",
      message: "gh: auth token expired",
    })
  })
  test("network failure is an error, not not-found", () => {
    expect(
      classifyGhResult({ ok: false, stdout: "", stderr: "fatal: could not resolve host: api.github.com" }, () => undefined),
    ).toEqual({ status: "error", message: "fatal: could not resolve host: api.github.com" })
  })
  test("not-found on a view call is empty; on a list call it is an error", () => {
    const parse = () => 0
    expect(
      classifyGhResult({ ok: false, stdout: "", stderr: "gh: Could not resolve to an Issue: 9999" }, parse, { notFoundIsEmpty: true }),
    ).toEqual({ status: "empty" })
    expect(
      classifyGhResult({ ok: false, stdout: "", stderr: "gh: Could not resolve to a Repository" }, parse),
    ).toEqual({ status: "error", message: "gh: Could not resolve to a Repository" })
  })
  test("malformed JSON fails closed", () => {
    expect(classifyGhResult({ ok: true, stdout: "<html>not json", stderr: "" }, () => undefined)).toEqual({
      status: "error",
      message: "malformed gh JSON",
    })
  })
})

describe("helpers", () => {
  test("isPathInside", () => {
    expect(isPathInside("/a/b", "/a/b")).toBe(true)
    expect(isPathInside("/a/b", "/a/b/c")).toBe(true)
    expect(isPathInside("/a/b", "/a/bc")).toBe(false)
    expect(isPathInside("/a/b", "/a/other")).toBe(false)
    // A child whose name merely starts with ".." is not a parent escape.
    expect(isPathInside("/a/b", "/a/b/..foo")).toBe(true)
    expect(isPathInside("/a/b", "/a/b/..foo/bar")).toBe(true)
    expect(isPathInside("/a/b", "/a")).toBe(false)
    expect(isPathInside("/a/b", "/a/..")).toBe(false)
  })

  // -------------------------------------------------------------------------
  // Lock takeover schedules (scripted contender interleavings)
  // -------------------------------------------------------------------------

  interface ScriptedFile {
    content?: string
    mtimeMs: number
  }

  function scriptedOps(initial: Map<string, ScriptedFile>, clock: { now: number }) {
    const files = new Map(initial)
    const events: string[] = []
    const ops = {
      rename: async (from: string, to: string) => {
        const file = files.get(from)
        if (!file) throw new Error(`ENOENT ${from}`)
        files.delete(from)
        files.set(to, file)
        events.push(`rename ${from} -> ${to}`)
      },
      link: async (from: string, to: string) => {
        const file = files.get(from)
        if (!file) {
          const missing = new Error(`ENOENT ${from}`)
          ;(missing as NodeJS.ErrnoException).code = "ENOENT"
          throw missing
        }
        if (files.has(to)) {
          const exists = new Error(`EEXIST ${to}`)
          ;(exists as NodeJS.ErrnoException).code = "EEXIST"
          throw exists
        }
        files.set(to, file)
        events.push(`link ${from} -> ${to}`)
      },
      readFile: async (target: string) => {
        const file = files.get(target)
        if (!file) throw new Error(`ENOENT ${target}`)
        return file.content ?? ""
      },
      stat: async (target: string) => {
        const file = files.get(target)
        if (!file) throw new Error(`ENOENT ${target}`)
        return { mtimeMs: file.mtimeMs }
      },
      rm: async (target: string) => {
        files.delete(target)
        events.push(`rm ${target}`)
      },
      writeExclusive: async (target: string, content: string) => {
        if (files.has(target)) throw new Error("EEXIST")
        files.set(target, { content, mtimeMs: clock.now })
        events.push(`write ${target}`)
      },
      now: () => clock.now,
      files,
      events,
    }
    return ops
  }

  describe("takeOverStaleLock schedules", () => {
    const lockPath = "/locks/project.lock"
    const staleRecord = `${JSON.stringify({ pid: 111, startedAt: "old start" })}\n`
    const newRecord = `${JSON.stringify({ pid: process.pid, startedAt: "my start" })}\n`
    const replacementRecord = () => `${JSON.stringify({ pid: 222, startedAt: "contender" })}\n`

    test("structured steal wins when the stale record is intact", async () => {
      const clock = { now: 10_000 }
      const ops = scriptedOps(new Map([[lockPath, { content: staleRecord, mtimeMs: 0 }]]), clock)
      const won = await takeOverStaleLock({
        lockPath,
        expectedRaw: staleRecord,
        staleMs: 1_000,
        newRecord,
        ops,
      })
      expect(won).toBe(true)
      expect(ops.files.get(lockPath)?.content).toBe(newRecord)
      expect(ops.files.has(`${lockPath}.stale-${process.pid}`)).toBe(false)
    })

    test("structured steal restores a contender's replacement (content differs)", async () => {
      const clock = { now: 10_000 }
      const replacement = replacementRecord()
      // The renamed file holds the contender's record with a stale-looking
      // mtime: only the complete-record comparison catches the replacement.
      const ops = scriptedOps(new Map([[lockPath, { content: replacement, mtimeMs: 0 }]]), clock)
      const won = await takeOverStaleLock({
        lockPath,
        expectedRaw: staleRecord,
        staleMs: 1_000,
        newRecord,
        ops,
      })
      expect(won).toBe(false)
      // The contender's lock is restored intact.
      expect(ops.files.get(lockPath)?.content).toBe(replacement)
      expect(ops.files.has(`${lockPath}.stale-${process.pid}`)).toBe(false)
    })

    test("structured steal restores a contender's replacement when validation fails", async () => {
      // The renamed copy holds the contender's LIVE replacement, but its
      // stat throws EIO so the content cannot be re-verified. The
      // pre-rename staleness verdict must not authorize destroying it:
      // restore (non-clobbering) and report failed recovery — never write
      // our record over an unverified live holder's lock.
      const clock = { now: 10_000 }
      const replacement = replacementRecord()
      const logs: string[] = []
      const ops = scriptedOps(new Map([[lockPath, { content: replacement, mtimeMs: 0 }]]), clock)
      const realStat = ops.stat
      ops.stat = async (target: string) => {
        if (target === `${lockPath}.stale-${process.pid}`) {
          const io = new Error("EIO stat")
          ;(io as NodeJS.ErrnoException).code = "EIO"
          throw io
        }
        return realStat(target)
      }
      const won = await takeOverStaleLock({
        lockPath,
        expectedRaw: staleRecord,
        staleMs: 1_000,
        newRecord,
        ops,
        log: (message: string) => logs.push(message),
      })
      expect(won).toBe(false)
      expect(ops.files.get(lockPath)?.content).toBe(replacement)
      expect(ops.files.has(`${lockPath}.stale-${process.pid}`)).toBe(false)
      expect(logs.some((line) => line.includes("could not validate captured lock"))).toBe(true)
    })

    test("structured steal restores when the renamed mtime is fresh", async () => {
      const clock = { now: 10_000 }
      const ops = scriptedOps(new Map([[lockPath, { content: staleRecord, mtimeMs: 9_500 }]]), clock)
      const won = await takeOverStaleLock({
        lockPath,
        expectedRaw: staleRecord,
        staleMs: 1_000,
        newRecord,
        ops,
      })
      expect(won).toBe(false)
      expect(ops.files.get(lockPath)?.content).toBe(staleRecord)
    })

    test("malformed-record takeover wins when stale, restores when fresh", async () => {
      const clock = { now: 10_000 }
      const staleOps = scriptedOps(new Map([[lockPath, { content: "not json", mtimeMs: 0 }]]), clock)
      expect(
        await takeOverStaleLock({ lockPath, expectedRaw: undefined, staleMs: 1_000, newRecord, ops: staleOps }),
      ).toBe(true)
      expect(staleOps.files.get(lockPath)?.content).toBe(newRecord)

      const freshOps = scriptedOps(new Map([[lockPath, { content: "not json", mtimeMs: 9_999 }]]), clock)
      expect(
        await takeOverStaleLock({ lockPath, expectedRaw: undefined, staleMs: 1_000, newRecord, ops: freshOps }),
      ).toBe(false)
      expect(freshOps.files.get(lockPath)?.content).toBe("not json")
    })

    test("a contender that wins the fresh write keeps its lock", async () => {
      const clock = { now: 10_000 }
      const ops = scriptedOps(new Map([[lockPath, { content: staleRecord, mtimeMs: 0 }]]), clock)
      // The contender writes a new lock at lockPath the moment our renamed
      // copy is verified: the wx write fails and the contender's lock stays.
      const originalWrite = ops.writeExclusive
      ops.writeExclusive = async (target: string, content: string) => {
        if (target === lockPath && !ops.files.has(lockPath)) {
          ops.files.set(lockPath, { content: replacementRecord(), mtimeMs: clock.now })
        }
        return originalWrite(target, content)
      }
      const won = await takeOverStaleLock({
        lockPath,
        expectedRaw: staleRecord,
        staleMs: 1_000,
        newRecord,
        ops,
      })
      expect(won).toBe(false)
      expect(ops.files.get(lockPath)?.content).toBe(replacementRecord())
      expect(ops.files.has(`${lockPath}.stale-${process.pid}`)).toBe(false)
    })

    test("a successor appearing during the restore window is never clobbered (structured path)", async () => {
      const clock = { now: 10_000 }
      const ops = scriptedOps(new Map([[lockPath, { content: staleRecord, mtimeMs: 9_999 }]]), clock)
      // The EXACT interleaving the takeover must survive: the capture wins,
      // the renamed copy is judged fresh (a contender's replacement), and a
      // THIRD successor writes its exclusive lock at lockPath in the window
      // between the staleness judgment and the restore. link() must refuse
      // to overwrite it — the old stat-then-rename restore clobbered here.
      const originalLink = ops.link
      ops.link = async (from: string, to: string) => {
        if (to === lockPath && !ops.files.has(lockPath)) {
          ops.files.set(lockPath, { content: replacementRecord(), mtimeMs: clock.now })
        }
        return originalLink(from, to)
      }
      const won = await takeOverStaleLock({
        lockPath,
        expectedRaw: staleRecord,
        staleMs: 1_000,
        newRecord,
        ops,
      })
      expect(won).toBe(false)
      // The successor's lock stands untouched; the captured copy is dropped.
      expect(ops.files.get(lockPath)?.content).toBe(replacementRecord())
      expect(ops.files.has(`${lockPath}.stale-${process.pid}`)).toBe(false)
    })

    test("a successor appearing during the restore window is never clobbered (malformed path)", async () => {
      const clock = { now: 10_000 }
      const ops = scriptedOps(new Map([[lockPath, { content: "not json", mtimeMs: 9_999 }]]), clock)
      const originalLink = ops.link
      ops.link = async (from: string, to: string) => {
        if (to === lockPath && !ops.files.has(lockPath)) {
          ops.files.set(lockPath, { content: replacementRecord(), mtimeMs: clock.now })
        }
        return originalLink(from, to)
      }
      const won = await takeOverStaleLock({
        lockPath,
        expectedRaw: undefined,
        staleMs: 1_000,
        newRecord,
        ops,
      })
      expect(won).toBe(false)
      expect(ops.files.get(lockPath)?.content).toBe(replacementRecord())
      expect(ops.files.has(`${lockPath}.stale-${process.pid}`)).toBe(false)
    })

    test("a restore into a free path lands the captured copy back atomically", async () => {
      const clock = { now: 10_000 }
      const replacement = replacementRecord()
      // Content-differs replacement with a stale-looking mtime: the restore
      // runs with NO successor — the contender's lock must land back at
      // lockPath intact via the link (no clobber, no loss).
      const ops = scriptedOps(new Map([[lockPath, { content: replacement, mtimeMs: 0 }]]), clock)
      const won = await takeOverStaleLock({
        lockPath,
        expectedRaw: staleRecord,
        staleMs: 1_000,
        newRecord,
        ops,
      })
      expect(won).toBe(false)
      expect(ops.files.get(lockPath)?.content).toBe(replacement)
      expect(ops.files.has(`${lockPath}.stale-${process.pid}`)).toBe(false)
    })

    test("an unexpected link failure retains the captured lock and fails the recovery", async () => {
      const clock = { now: 10_000 }
      const ops = scriptedOps(new Map([[lockPath, { content: staleRecord, mtimeMs: 9_999 }]]), clock)
      // link() fails with a NON-EEXIST error (hardlink-incapable
      // filesystem) while lockPath is empty: the captured holder's record
      // must be RETAINED — destroying it would leave the holder with no
      // lock and no successor either — and the takeover must fail.
      const logs: string[] = []
      ops.link = async () => {
        const eperm = new Error("EPERM link")
        ;(eperm as NodeJS.ErrnoException).code = "EPERM"
        throw eperm
      }
      const won = await takeOverStaleLock({
        lockPath,
        expectedRaw: staleRecord,
        staleMs: 1_000,
        newRecord,
        ops,
        log: (message) => logs.push(message),
      })
      expect(won).toBe(false)
      expect(ops.files.has(`${lockPath}.stale-${process.pid}`)).toBe(true)
      expect(logs.some((line) => line.includes("could not restore captured lock"))).toBe(true)
    })
  })

  // -------------------------------------------------------------------------
  // Generations lock (acquireGenerationsLock) schedules
  // -------------------------------------------------------------------------

  describe("acquireGenerationsLock schedules", () => {
    const entriesDir = "/locks/project.d"
    const legacyPath = "/locks/project.lock"
    const recordA = { pid: 111, startedAt: "start-a", nonce: "aaaa" }
    const recordB = { pid: 222, startedAt: "start-b", nonce: "bbbb" }
    const recordC = { pid: process.pid, startedAt: "start-c", nonce: "cccc" }

    function genOps(
      initial: Map<string, { content?: string; mtimeMs: number }>,
      options: {
        alive?: (pid: number) => "dead" | "live" | "unknown"
        starts?: Record<number, string>
        afterWrite?: (name: string) => Promise<void>
      } = {},
    ) {
      const files = new Map(initial)
      const events: string[] = []
      const ops = {
        readdir: async () =>
          [...files.keys()]
            .filter((key) => key.startsWith(`${entriesDir}/`))
            .map((key) => key.slice(entriesDir.length + 1)),
        readFile: async (target: string) => {
          const file = files.get(target)
          if (!file) {
            const missing = new Error(`ENOENT ${target}`)
            ;(missing as NodeJS.ErrnoException).code = "ENOENT"
            throw missing
          }
          return file.content ?? ""
        },
        stat: async (target: string) => {
          const file = files.get(target)
          if (!file) {
            const missing = new Error(`ENOENT ${target}`)
            ;(missing as NodeJS.ErrnoException).code = "ENOENT"
            throw missing
          }
          return { mtimeMs: file.mtimeMs }
        },
        rm: async (target: string) => {
          files.delete(target)
          events.push(`rm ${target}`)
        },
        rename: async (from: string, to: string) => {
          const file = files.get(from)
          if (!file) {
            const missing = new Error(`ENOENT ${from}`)
            ;(missing as NodeJS.ErrnoException).code = "ENOENT"
            throw missing
          }
          files.delete(from)
          files.set(to, file)
          events.push(`rename ${from} -> ${to}`)
        },
        link: async (from: string, to: string) => {
          const file = files.get(from)
          if (!file) {
            const missing = new Error(`ENOENT ${from}`)
            ;(missing as NodeJS.ErrnoException).code = "ENOENT"
            throw missing
          }
          if (files.has(to)) {
            const exists = new Error(`EEXIST ${to}`)
            ;(exists as NodeJS.ErrnoException).code = "EEXIST"
            throw exists
          }
          files.set(to, file)
          events.push(`link ${from} -> ${to}`)
        },
        writeFileExclusive: async (target: string, content: string) => {
          if (files.has(target)) {
            const exists = new Error(`EEXIST ${target}`)
            ;(exists as NodeJS.ErrnoException).code = "EEXIST"
            throw exists
          }
          files.set(target, { content, mtimeMs: 10_000 })
          events.push(`write ${target}`)
          if (options.afterWrite) await options.afterWrite(target)
        },
        writeTempRename: async (temp: string, final: string, content: string) => {
          if (files.has(final)) {
            const exists = new Error(`EEXIST ${final}`)
            ;(exists as NodeJS.ErrnoException).code = "EEXIST"
            throw exists
          }
          files.set(final, { content, mtimeMs: 10_000 })
          events.push(`write ${final}`)
          if (options.afterWrite) await options.afterWrite(final)
        },
        utimes: async () => {},
        kill: (pid: number) => {
          const state = options.alive?.(pid) ?? "live"
          if (state === "dead") {
            const dead = new Error("ESRCH")
            ;(dead as NodeJS.ErrnoException).code = "ESRCH"
            throw dead
          }
          if (state === "unknown") {
            const perm = new Error("EPERM")
            ;(perm as NodeJS.ErrnoException).code = "EPERM"
            throw perm
          }
        },
        ps: async (pid: number) => options.starts?.[pid],
        now: () => 10_000,
        files,
        events,
      }
      return ops
    }

    test("P1a: a second writer that sees the first entry backs off — exactly one holder", async () => {
      // A holds; B's write-then-rescan sees A's live entry → B backs off.
      const entryA = `${entriesDir}/111-<hash>-aaaa.lock`.replace("<hash>", "x")
      const ops = genOps(new Map([[entryA, { content: `${JSON.stringify(recordA)}\n`, mtimeMs: 9_999 }]]))
      const handle = await acquireGenerationsLock({
        entriesDir,
        legacyPath,
        record: recordB,
        staleMs: 1_000,
        ops,
      })
      expect(handle.held).toBe(false)
      // A's entry untouched.
      expect(ops.files.get(entryA)?.content).toBe(`${JSON.stringify(recordA)}\n`)
    })

    test("P1b: both write-then-both-rescan never yields two holders (zero or one)", async () => {
      // B writes first, then A writes (A's rescan sees B); A backs off, B
      // proceeds. Scripted by pre-seeding B's entry and asserting A backs
      // off while B's rescan (run separately) also saw A removed.
      const entryB = `${entriesDir}/222-<hash>-bbbb.lock`.replace("<hash>", "x")
      const opsA = genOps(new Map([[entryB, { content: `${JSON.stringify(recordB)}\n`, mtimeMs: 9_999 }]]))
      const a = await acquireGenerationsLock({ entriesDir, legacyPath, record: recordA, staleMs: 1_000, ops: opsA })
      expect(a.held).toBe(false)
      expect(opsA.files.has(entryB)).toBe(true)
    })

    test("P2: a live entry is never captured or removed, regardless of mtime age", async () => {
      const entry = `${entriesDir}/111-<hash>-aaaa.lock`.replace("<hash>", "x")
      const ops = genOps(
        new Map([[entry, { content: `${JSON.stringify(recordA)}\n`, mtimeMs: 0 }]]),
        { alive: () => "live", starts: { 111: "start-a" } },
      )
      const handle = await acquireGenerationsLock({ entriesDir, legacyPath, record: recordB, staleMs: 1_000, ops })
      expect(handle.held).toBe(false)
      expect(ops.files.get(entry)?.content).toBe(`${JSON.stringify(recordA)}\n`)
      expect(ops.events.some((line) => line.startsWith("rm") && line.includes(entry))).toBe(false)
    })

    test("P3: dead and PID-reused entries are swept; ps-unknown entries keep", async () => {
      const deadEntry = `${entriesDir}/111-<hash>-aaaa.lock`.replace("<hash>", "x")
      const reusedEntry = `${entriesDir}/222-<hash>-bbbb.lock`.replace("<hash>", "x")
      const unknownEntry = `${entriesDir}/333-<hash>-cccc.lock`.replace("<hash>", "x")
      const ops = genOps(
        new Map([
          [deadEntry, { content: `${JSON.stringify(recordA)}\n`, mtimeMs: 0 }],
          [reusedEntry, { content: `${JSON.stringify(recordB)}\n`, mtimeMs: 0 }],
          [unknownEntry, { content: `${JSON.stringify(recordC)}\n`, mtimeMs: 0 }],
        ]),
        { alive: (pid) => (pid === 111 ? "dead" : "live"), starts: { 222: "a-different-live-start" } },
      )
      const handle = await acquireGenerationsLock({ entriesDir, legacyPath, record: { ...recordB, pid: 999, nonce: "dddd" }, staleMs: 1_000, ops })
      expect(handle.held).toBe(false) // unknown entry is a contender
      expect(ops.files.has(deadEntry)).toBe(false)
      expect(ops.files.has(reusedEntry)).toBe(false)
      expect(ops.files.has(unknownEntry)).toBe(true)
    })

    test("P4: a fresh malformed entry is a contender; a stale one is capture-swept", async () => {
      const fresh = `${entriesDir}/mal-fresh.lock`
      const stale = `${entriesDir}/mal-stale.lock`
      const ops = genOps(
        new Map([
          [fresh, { content: "not json", mtimeMs: 9_999 }],
        ]),
      )
      const handle = await acquireGenerationsLock({ entriesDir, legacyPath, record: recordB, staleMs: 1_000, ops })
      expect(handle.held).toBe(false)
      expect(ops.files.get(fresh)?.content).toBe("not json")

      const ops2 = genOps(new Map([[stale, { content: "not json", mtimeMs: 0 }]]))
      const handle2 = await acquireGenerationsLock({ entriesDir, legacyPath, record: recordB, staleMs: 1_000, ops: ops2 })
      expect(handle2.held).toBe(true)
      expect(ops2.files.has(stale)).toBe(false)
    })

    test("P5: a live legacy holder blocks acquisition; a dead stale one is swept with the tombstone written", async () => {
      const ops = genOps(
        new Map([[legacyPath, { content: `${JSON.stringify(recordA)}\n`, mtimeMs: 9_999 }]]),
        { alive: () => "live", starts: { 111: "start-a" } },
      )
      const blocked = await acquireGenerationsLock({ entriesDir, legacyPath, record: recordB, staleMs: 1_000, ops })
      expect(blocked.held).toBe(false)
      expect(ops.files.get(legacyPath)?.content).toBe(`${JSON.stringify(recordA)}\n`)

      const ops2 = genOps(
        new Map([[legacyPath, { content: `${JSON.stringify(recordA)}\n`, mtimeMs: 0 }]]),
        { alive: () => "dead" },
      )
      const won = await acquireGenerationsLock({ entriesDir, legacyPath, record: recordB, staleMs: 1_000, ops: ops2 })
      expect(won.held).toBe(true)
      // The tombstone carries OUR record at the legacy path.
      expect(ops2.files.get(legacyPath)?.content).toBe(`${JSON.stringify(recordB)}\n`)
    })

    test("P5b: a fresh malformed legacy path (or a directory) is a contender, never swept", async () => {
      const ops = genOps(new Map([[legacyPath, { content: "not json", mtimeMs: 9_999 }]]))
      const handle = await acquireGenerationsLock({ entriesDir, legacyPath, record: recordB, staleMs: 1_000, ops })
      expect(handle.held).toBe(false)
      expect(ops.files.get(legacyPath)?.content).toBe("not json")
    })

    test("acquire holds and writes entry plus tombstone when everything is free", async () => {
      const ops = genOps(new Map())
      const handle = await acquireGenerationsLock({ entriesDir, legacyPath, record: recordB, staleMs: 1_000, ops })
      expect(handle.held).toBe(true)
      const entries = [...ops.files.keys()].filter((key) => key.startsWith(entriesDir))
      expect(entries).toHaveLength(1)
      expect(entries[0]?.endsWith(".lock")).toBe(true)
      expect(ops.files.get(legacyPath)?.content).toBe(`${JSON.stringify(recordB)}\n`)
      void recordC
    })

    test("a back-off after a won legacy takeover releases OUR tombstone (no lock leak)", async () => {
      // Stale dead legacy lock + a live contender entry in the dir: the
      // takeover wins (our record lands at legacyPath), but the entries
      // sweep then backs off — the tombstone must be removed, or our live
      // pid would block every contender while we hold nothing.
      const contenderEntry = `${entriesDir}/111-<hash>-aaaa.lock`.replace("<hash>", "x")
      const ops = genOps(
        new Map([
          [legacyPath, { content: `${JSON.stringify({ pid: 555, startedAt: "start-old" })}\n`, mtimeMs: 0 }],
          [contenderEntry, { content: `${JSON.stringify(recordA)}\n`, mtimeMs: 9_999 }],
        ]),
        { alive: (pid) => (pid === 555 ? "dead" : "live"), starts: { 111: "start-a" } },
      )
      const handle = await acquireGenerationsLock({ entriesDir, legacyPath, record: recordB, staleMs: 1_000, ops })
      expect(handle.held).toBe(false)
      expect(ops.files.has(legacyPath)).toBe(false)
      expect(ops.files.get(contenderEntry)?.content).toBe(`${JSON.stringify(recordA)}\n`)
    })

    test("a rescan-phase back-off removes our entry and releases the tombstone", async () => {
      // A contender entry appears between the sweep and the rescan (scripted
      // via afterWrite): we must drop our entry AND the tombstone we wrote
      // by winning the legacy takeover.
      const contenderEntry = `${entriesDir}/111-<hash>-aaaa.lock`.replace("<hash>", "x")
      const ops = genOps(
        new Map([[legacyPath, { content: `${JSON.stringify({ pid: 555, startedAt: "start-old" })}\n`, mtimeMs: 0 }]]),
        {
          alive: (pid) => (pid === 555 ? "dead" : "live"),
          starts: { 111: "start-a" },
          afterWrite: async (name) => {
            if (name.endsWith(".lock") && !ops.files.has(contenderEntry)) {
              ops.files.set(contenderEntry, { content: `${JSON.stringify(recordA)}\n`, mtimeMs: 9_999 })
            }
          },
        },
      )
      const handle = await acquireGenerationsLock({ entriesDir, legacyPath, record: recordB, staleMs: 1_000, ops })
      expect(handle.held).toBe(false)
      expect(ops.files.has(legacyPath)).toBe(false)
      const ownEntry = [...ops.files.keys()].find((key) => key.includes("-bbbb.lock"))
      expect(ownEntry).toBeUndefined()
      expect(ops.files.has(contenderEntry)).toBe(true)
    })

    test("an unreadable entries directory fails closed (no acquisition)", async () => {
      const ops = genOps(new Map())
      ops.readdir = async () => {
        const eio = new Error("EIO")
        ;(eio as NodeJS.ErrnoException).code = "EIO"
        throw eio
      }
      const handle = await acquireGenerationsLock({ entriesDir, legacyPath, record: recordB, staleMs: 1_000, ops })
      expect(handle.held).toBe(false)
    })

    test("this instance's own leftover entry and temp are swept, allowing reacquisition", async () => {
      // A failed release left OUR entry and temp behind. Their names embed
      // this instance's pid+start+nonce and we cannot be holding while
      // acquiring, so the sweep removes them instead of classifying our own
      // live pid as a contender (which would block reacquisition forever).
      const realhash = createHash("sha256").update(recordB.startedAt).digest("hex").slice(0, 8)
      const ownEntry = `${entriesDir}/222-${realhash}-bbbb.lock`
      const ownTemp = `${ownEntry}.tmp-222-bbbb`
      const ops = genOps(
        new Map([
          [ownEntry, { content: `${JSON.stringify(recordB)}\n`, mtimeMs: 9_999 }],
          [ownTemp, { content: `${JSON.stringify(recordB)}\n`, mtimeMs: 9_999 }],
        ]),
        { alive: () => "live", starts: { 222: "start-b" } },
      )
      const handle = await acquireGenerationsLock({ entriesDir, legacyPath, record: recordB, staleMs: 1_000, ops })
      expect(handle.held).toBe(true)
      expect(ops.files.has(ownTemp)).toBe(false)
      // The leftover entry was removed and the fresh one written.
      const entries = [...ops.files.keys()].filter((key) => key.endsWith(".lock") && key.startsWith(entriesDir))
      expect(entries).toHaveLength(1)
    })

    test("captureSweepStale retains the captured copy on a non-EEXIST link failure", async () => {
      const files = new Map([
        ["/locks/mal.lock", { content: "not json", mtimeMs: 9_999 }],
      ])
      const claim = "/locks/mal.lock.stale-222"
      const logs: string[] = []
      const ops = {
        rename: async (from: string, to: string) => {
          const file = files.get(from)
          files.delete(from)
          files.set(to, file!)
        },
        readFile: async (target: string) => (files.get(target)?.content ?? ""),
        stat: async (target: string) => ({ mtimeMs: files.get(target)?.mtimeMs ?? 0 }),
        rm: async (target: string) => {
          files.delete(target)
        },
        link: async () => {
          const exdev = new Error("EXDEV link")
          ;(exdev as NodeJS.ErrnoException).code = "EXDEV"
          throw exdev
        },
        now: () => 10_000,
      }
      const swept = await captureSweepStale({
        target: "/locks/mal.lock",
        claimPath: claim,
        expectedRaw: "not json",
        staleMs: 1_000,
        ops,
        log: (message: string) => logs.push(message),
      })
      expect(swept).toBe("contender")
      // The captured fresh copy is RETAINED (not destroyed) and the failure
      // is observable.
      expect(files.has(claim)).toBe(true)
      expect(logs.some((line) => line.includes("could not restore captured lock"))).toBe(true)
    })

    test("captureSweepStale treats a captured-copy validation failure as a contender", async () => {
      // A contender replaced the target between the pre-capture read and
      // the rename; stat(claimPath) then throws EIO so the replacement
      // cannot be re-verified. The captured LIVE record must be RESTORED,
      // not deleted as "swept" on the strength of the pre-capture stat.
      const files = new Map([
        ["/locks/x.lock", { content: "replaced-live-record", mtimeMs: 0 }],
      ])
      const claim = "/locks/x.lock.stale-222"
      const logs: string[] = []
      const ops = {
        rename: async (from: string, to: string) => {
          const file = files.get(from)
          files.delete(from)
          files.set(to, file!)
        },
        readFile: async (target: string) => (files.get(target)?.content ?? ""),
        stat: async (target: string) => {
          if (target === claim) {
            const io = new Error("EIO stat")
            ;(io as NodeJS.ErrnoException).code = "EIO"
            throw io
          }
          return { mtimeMs: files.get(target)?.mtimeMs ?? 0 }
        },
        rm: async (target: string) => {
          files.delete(target)
        },
        link: async (from: string, to: string) => {
          const file = files.get(from)
          files.delete(from)
          files.set(to, file!)
        },
        now: () => 10_000,
      }
      const outcome = await captureSweepStale({
        target: "/locks/x.lock",
        claimPath: claim,
        expectedRaw: "original-stale-record",
        staleMs: 1_000,
        ops,
        log: (message: string) => logs.push(message),
      })
      expect(outcome).toBe("contender")
      // The captured record was RESTORED at the target, not deleted.
      expect(files.get("/locks/x.lock")?.content).toBe("replaced-live-record")
      expect(files.has(claim)).toBe(false)
      expect(logs.some((line) => line.includes("could not validate captured lock"))).toBe(true)
    })

    test("sweepCaptureClaim recovers retained foreign records and keeps unreadable ones", async () => {
      // The claim suffix embeds the CAPTURER's pid, so an own-pid claim can
      // hold a retained FOREIGN record. Own-record and malformed claims are
      // debris; foreign ones are recovered to the base path (or kept when
      // recovery fails); unreadable ones fail closed.
      const mk = (files: Map<string, { content?: string; mtimeMs: number }>) => ({
        readFile: async (target: string) => {
          const file = files.get(target)
          if (!file) {
            const missing = new Error("ENOENT")
            ;(missing as NodeJS.ErrnoException).code = "ENOENT"
            throw missing
          }
          return file.content ?? ""
        },
        rm: async (target: string) => {
          files.delete(target)
        },
        link: async (from: string, to: string) => {
          const file = files.get(from)
          files.delete(from)
          files.set(to, file!)
        },
      })
      const ownRecord = `${JSON.stringify({ pid: 222, startedAt: "start-b", nonce: "bbbb" })}\n`
      const foreignRecord = `${JSON.stringify({ pid: 999, startedAt: "foreign" })}\n`

      // Own record: removable debris.
      const own = new Map([["/locks/c1.lock.stale-222", { content: ownRecord, mtimeMs: 0 }]])
      await sweepCaptureClaim({ claimPath: "/locks/c1.lock.stale-222", ownerPid: 222, ops: mk(own) })
      expect(own.has("/locks/c1.lock.stale-222")).toBe(false)

      // Malformed: removable debris.
      const malformed = new Map([["/locks/c2.lock.stale-222", { content: "not json", mtimeMs: 0 }]])
      await sweepCaptureClaim({ claimPath: "/locks/c2.lock.stale-222", ownerPid: 222, ops: mk(malformed) })
      expect(malformed.has("/locks/c2.lock.stale-222")).toBe(false)

      // Foreign record, base vacant: RECOVERED to the base path.
      const recover = new Map([["/locks/c3.lock.stale-222", { content: foreignRecord, mtimeMs: 0 }]])
      await sweepCaptureClaim({ claimPath: "/locks/c3.lock.stale-222", ownerPid: 222, ops: mk(recover) })
      expect(recover.get("/locks/c3.lock")?.content).toBe(foreignRecord)
      expect(recover.has("/locks/c3.lock.stale-222")).toBe(false)

      // Foreign record, link fails non-EEXIST: RETAINED (observable).
      const retained = new Map([["/locks/c4.lock.stale-222", { content: foreignRecord, mtimeMs: 0 }]])
      const logs: string[] = []
      await sweepCaptureClaim({
        claimPath: "/locks/c4.lock.stale-222",
        ownerPid: 222,
        ops: {
          ...mk(retained),
          link: async () => {
            const perm = new Error("EPERM link")
            ;(perm as NodeJS.ErrnoException).code = "EPERM"
            throw perm
          },
        },
        log: (message: string) => logs.push(message),
      })
      expect(retained.get("/locks/c4.lock.stale-222")?.content).toBe(foreignRecord)
      expect(logs.some((line) => line.includes("retained foreign lock claim"))).toBe(true)

      // Unreadable claim: RETAINED (fail closed).
      const unreadable = new Map([["/locks/c5.lock.stale-222", { content: foreignRecord, mtimeMs: 0 }]])
      const unreadableLogs: string[] = []
      await sweepCaptureClaim({
        claimPath: "/locks/c5.lock.stale-222",
        ownerPid: 222,
        ops: {
          ...mk(unreadable),
          readFile: async () => {
            const io = new Error("EIO read")
            ;(io as NodeJS.ErrnoException).code = "EIO"
            throw io
          },
        },
        log: (message: string) => unreadableLogs.push(message),
      })
      expect(unreadable.has("/locks/c5.lock.stale-222")).toBe(true)
      expect(unreadableLogs.some((line) => line.includes("retained unreadable lock claim"))).toBe(true)
    })

    test("a nonce-less record is assigned a generated nonce and never matches foreign nonce-less tombstones", async () => {
      // record.nonce undefined: a nonce is GENERATED (never ""), so the
      // serialized record always round-trips AND can never match a
      // pre-generations build's nonce-less legacy tombstone even when
      // pid+start coincide.
      const nonceless = { pid: 222, startedAt: "start-b" } as LockRecord
      const realhash = createHash("sha256").update("start-b").digest("hex").slice(0, 8)
      // A pre-generations-style tombstone (no nonce) with OUR pid+start.
      const ops = genOps(
        new Map([[legacyPath, { content: `${JSON.stringify(nonceless)}\n`, mtimeMs: 9_999 }]]),
        { alive: () => "live", starts: { 222: "start-b" } },
      )
      const handle = await acquireGenerationsLock({ entriesDir, legacyPath, record: nonceless, staleMs: 1_000, ops })
      // The nonce-less tombstone does NOT match us (generated nonce): the
      // well-formed branch sees our own live pid and backs off.
      expect(handle.held).toBe(false)
      expect(ops.files.get(legacyPath)?.content).toBe(`${JSON.stringify(nonceless)}\n`)

      // With no tombstone at all, the acquire holds and both the entry and
      // the tombstone carry the GENERATED nonce.
      const ops2 = genOps(new Map(), { alive: () => "live", starts: { 222: "start-b" } })
      const handle2 = await acquireGenerationsLock({ entriesDir, legacyPath, record: nonceless, staleMs: 1_000, ops: ops2 })
      expect(handle2.held).toBe(true)
      const entries = [...ops2.files.keys()].filter((key) => key.startsWith(entriesDir) && key.endsWith(".lock"))
      expect(entries).toHaveLength(1)
      const entryRecord = parseLockRecord(ops2.files.get(entries[0] ?? "")?.content)
      expect(typeof entryRecord?.nonce).toBe("string")
      expect((entryRecord?.nonce ?? "").length).toBeGreaterThan(0)
      expect(entries[0]).toContain(`222-${realhash}-`)
      const tombstoneRecord = parseLockRecord(ops2.files.get(legacyPath)?.content)
      expect(tombstoneRecord?.nonce).toBe(entryRecord?.nonce)
      void realhash
    })

    test("sweepOwnDebris: false reports our own entry as a contender instead of removing it", async () => {
      // A sibling evaluation in this instance holds the entry; a new
      // acquire must NOT remove it, and must back off.
      const realhash = createHash("sha256").update(recordB.startedAt).digest("hex").slice(0, 8)
      const ownEntry = `${entriesDir}/222-${realhash}-bbbb.lock`
      const ops = genOps(
        new Map([[ownEntry, { content: `${JSON.stringify(recordB)}\n`, mtimeMs: 9_999 }]]),
        { alive: () => "live", starts: { 222: "start-b" } },
      )
      const handle = await acquireGenerationsLock({
        entriesDir, legacyPath, record: recordB, staleMs: 1_000, ops, sweepOwnDebris: false,
      })
      expect(handle.held).toBe(false)
      expect(ops.files.get(ownEntry)?.content).toBe(`${JSON.stringify(recordB)}\n`)
    })

    test("sweepOwnDebris: false leaves the active holder's identical tombstone in place", async () => {
      // Sibling evaluation A holds (entry + tombstone, all records
      // identical because same pid+start+nonce). B's back-off must NOT
      // release A's tombstone: without the gate, B's legacy sweep would
      // adopt it (ownMatch) and backoff() would delete it, leaving A
      // tombstone-less mid-evaluation.
      const realhash = createHash("sha256").update(recordB.startedAt).digest("hex").slice(0, 8)
      const ownEntry = `${entriesDir}/222-${realhash}-bbbb.lock`
      const ops = genOps(
        new Map([
          [ownEntry, { content: `${JSON.stringify(recordB)}\n`, mtimeMs: 9_999 }],
          [legacyPath, { content: `${JSON.stringify(recordB)}\n`, mtimeMs: 9_999 }],
        ]),
        { alive: () => "live", starts: { 222: "start-b" } },
      )
      const handle = await acquireGenerationsLock({
        entriesDir, legacyPath, record: recordB, staleMs: 1_000, ops, sweepOwnDebris: false,
      })
      expect(handle.held).toBe(false)
      expect(ops.files.get(legacyPath)?.content).toBe(`${JSON.stringify(recordB)}\n`)
    })

    test("a stale capture that turns out fresh is reported as a contender by the sweep", async () => {
      // Stale-looking malformed entry whose captured copy re-checks fresh
      // (mtime 9_999 at capture time): restored, and the sweep must report
      // a contender instead of swallowing the verdict.
      const fresh = `${entriesDir}/mal-fresh.lock`
      const ops = genOps(new Map([[fresh, { content: "not json", mtimeMs: 9_999 }]]))
      const handle = await acquireGenerationsLock({ entriesDir, legacyPath, record: recordB, staleMs: 1_000, ops })
      expect(handle.held).toBe(false)
      expect(ops.files.get(fresh)?.content).toBe("not json")
    })

    test("a stale entry with JSON-but-unusable pid is capture-swept, never plain-rm'ed", async () => {
      // Content parses but the pid is null: the entry NAME also embeds a
      // pid, but content decides — the stale entry must go through the
      // atomic capture protocol (observable as a rename to a claim), not a
      // bare rm that could race a replacement.
      const bad = `${entriesDir}/111-x-aaaa.lock`
      const ops = genOps(new Map([[bad, { content: `${JSON.stringify({ pid: null })}\n`, mtimeMs: 0 }]]))
      const handle = await acquireGenerationsLock({ entriesDir, legacyPath, record: recordB, staleMs: 1_000, ops })
      expect(handle.held).toBe(true)
      expect(ops.files.has(bad)).toBe(false)
      expect(ops.events.some((line) => line.startsWith("rename") && line.includes(bad))).toBe(true)
    })

    test("a LOST legacy takeover backs off instead of proceeding", async () => {
      // The captured legacy copy is replaced mid-window (content differs
      // from expectedRaw on the sidecar): takeOverStaleLock loses, a live
      // holder stands at legacyPath, and the acquire must back off — never
      // write its entry and hold alongside the legacy holder.
      const ops = genOps(
        new Map([[legacyPath, { content: `${JSON.stringify({ pid: 555, startedAt: "start-old" })}\n`, mtimeMs: 0 }]]),
        { alive: () => "dead" },
      )
      // The rename swaps content, simulating a replacement between the
      // sweep's read and the capture's rename.
      const realRename = ops.rename
      ops.rename = async (from: string, to: string) => {
        await realRename(from, to)
        const file = ops.files.get(to)
        if (file) ops.files.set(to, { ...file, content: `${JSON.stringify({ pid: 777, startedAt: "replacement" })}\n` })
      }
      const handle = await acquireGenerationsLock({ entriesDir, legacyPath, record: recordB, staleMs: 1_000, ops })
      expect(handle.held).toBe(false)
      // No entry was written.
      expect([...ops.files.keys()].filter((key) => key.startsWith(entriesDir))).toEqual([])
    })

    test("releaseTombstone never destroys a foreign replacement", async () => {
      // Won takeover + entries contender → backoff releases OUR tombstone;
      // a foreign record replaces it mid-release (rename swaps content):
      // the foreign record must be restored at legacyPath, not deleted.
      const contenderEntry = `${entriesDir}/111-<hash>-aaaa.lock`.replace("<hash>", "x")
      const ops = genOps(
        new Map([
          [legacyPath, { content: `${JSON.stringify({ pid: 555, startedAt: "start-old" })}\n`, mtimeMs: 0 }],
          [contenderEntry, { content: `${JSON.stringify(recordA)}\n`, mtimeMs: 9_999 }],
        ]),
        { alive: (pid) => (pid === 555 ? "dead" : "live"), starts: { 111: "start-a" } },
      )
      const realRename = ops.rename
      let swapped = false
      ops.rename = async (from: string, to: string) => {
        await realRename(from, to)
        if (!swapped && from === legacyPath) {
          swapped = true
          const file = ops.files.get(to)
          if (file) ops.files.set(to, { ...file, content: `${JSON.stringify({ pid: 777, startedAt: "replacement" })}\n` })
        }
      }
      const handle = await acquireGenerationsLock({ entriesDir, legacyPath, record: recordB, staleMs: 1_000, ops })
      expect(handle.held).toBe(false)
      // The foreign replacement was restored at the legacy path.
      expect(ops.files.get(legacyPath)?.content).toBe(`${JSON.stringify({ pid: 777, startedAt: "replacement" })}\n`)
    })

    test("a non-EEXIST restore failure RETAINS the captured copy", async () => {
      // removeOwnRecordAt: our record at the target is captured by the
      // rename, a successor's record replaces the claim content mid-window,
      // and link() fails EPERM (e.g. a no-hardlink filesystem). Only EEXIST
      // may discard the claim; any other failure retains the captured copy
      // so the record is never destroyed without a successor either.
      const ownRecord = `${JSON.stringify({ pid: 111, startedAt: "start-a", nonce: "aaaa" })}\n`
      const foreignRecord = `${JSON.stringify({ pid: 999, startedAt: "foreign" })}\n`
      const files = new Map<string, { content?: string; mtimeMs: number }>([
        ["/locks/target.lock", { content: ownRecord, mtimeMs: 9_999 }],
      ])
      const events: string[] = []
      await removeOwnRecordAt({
        target: "/locks/target.lock",
        claimPath: "/locks/claim.lock",
        pid: 111,
        startedAt: "start-a",
        nonce: "aaaa",
        ops: {
          // The rename captures our record; a successor's fresh record
          // replaces the claim content before the sidecar re-read.
          rename: async (from: string, to: string) => {
            files.delete(from)
            files.set(to, { content: foreignRecord, mtimeMs: 9_999 })
          },
          readFile: async (target: string) => {
            const file = files.get(target)
            if (!file) {
              const missing = new Error("ENOENT")
              ;(missing as NodeJS.ErrnoException).code = "ENOENT"
              throw missing
            }
            return file.content ?? ""
          },
          rm: async (target: string) => {
            files.delete(target)
            events.push(`rm ${target}`)
          },
          link: async () => {
            const perm = new Error("EPERM")
            ;(perm as NodeJS.ErrnoException).code = "EPERM"
            throw perm
          },
        },
      })
      // The captured foreign copy is RETAINED (not deleted), and the
      // failure is observable.
      expect(files.has("/locks/claim.lock")).toBe(true)
      expect(events).toEqual([])
    })

    test("an EEXIST restore discards the claim (a successor's lock stands)", async () => {
      const ownRecord = `${JSON.stringify({ pid: 111, startedAt: "start-a", nonce: "aaaa" })}\n`
      const foreignRecord = `${JSON.stringify({ pid: 999, startedAt: "foreign" })}\n`
      const files = new Map<string, { content?: string; mtimeMs: number }>([
        ["/locks/target.lock", { content: ownRecord, mtimeMs: 9_999 }],
      ])
      const events: string[] = []
      await removeOwnRecordAt({
        target: "/locks/target.lock",
        claimPath: "/locks/claim.lock",
        pid: 111,
        startedAt: "start-a",
        nonce: "aaaa",
        ops: {
          rename: async (from: string, to: string) => {
            files.delete(from)
            files.set(to, { content: foreignRecord, mtimeMs: 9_999 })
          },
          readFile: async (target: string) => {
            const file = files.get(target)
            if (!file) {
              const missing = new Error("ENOENT")
              ;(missing as NodeJS.ErrnoException).code = "ENOENT"
              throw missing
            }
            return file.content ?? ""
          },
          rm: async (target: string) => {
            files.delete(target)
            events.push(`rm ${target}`)
          },
          link: async () => {
            const exists = new Error("EEXIST")
            ;(exists as NodeJS.ErrnoException).code = "EEXIST"
            throw exists
          },
        },
      })
      // EEXIST: the successor at the target stands; the claim is dropped.
      expect(files.has("/locks/claim.lock")).toBe(false)
      expect(events).toEqual(["rm /locks/claim.lock"])
    })

    test("a transient stat failure classifies a lock entry as a contender (backs off)", async () => {
      // EIO on stat must NOT be treated as a vanished entry: the acquire
      // backs off instead of touching what may be a live holder.
      const foreignEntry = `${entriesDir}/333-y-eeee.lock`
      const ops = genOps(new Map([[foreignEntry, { content: `${JSON.stringify({ pid: 333, startedAt: "start-d" })}\n`, mtimeMs: 9_999 }]]))
      const realStat = ops.stat
      ops.stat = async (target: string) => {
        if (target === foreignEntry) {
          const io = new Error("EIO")
          ;(io as NodeJS.ErrnoException).code = "EIO"
          throw io
        }
        return realStat(target)
      }
      const handle = await acquireGenerationsLock({ entriesDir, legacyPath, record: recordB, staleMs: 1_000, ops })
      expect(handle.held).toBe(false)
      // The entry was never touched.
      expect(ops.files.has(foreignEntry)).toBe(true)
    })

    test("a transient readFile failure classifies a lock entry as a contender (backs off)", async () => {
      // EIO on readFile must NOT route to the malformed capture path: the
      // entry is STALE (pre-fix would sweep-malformed it and DESTROY it);
      // post-fix it stays a contender and the acquire backs off instead of
      // touching a record we simply could not read.
      const foreignEntry = `${entriesDir}/333-y-eeee.lock`
      const ops = genOps(
        new Map([[foreignEntry, { content: `${JSON.stringify({ pid: 333, startedAt: "start-d" })}\n`, mtimeMs: 0 }]]),
        { alive: (pid) => (pid === 333 ? "live" : "dead"), starts: { 333: "start-d" } },
      )
      const realRead = ops.readFile
      ops.readFile = async (target: string) => {
        if (target === foreignEntry) {
          const io = new Error("EIO")
          ;(io as NodeJS.ErrnoException).code = "EIO"
          throw io
        }
        return realRead(target)
      }
      const handle = await acquireGenerationsLock({ entriesDir, legacyPath, record: recordB, staleMs: 1_000, ops })
      expect(handle.held).toBe(false)
      expect(ops.files.has(foreignEntry)).toBe(true)
    })

    test("a stale legacy record with an unusable pid is swept, not held forever", async () => {
      const ops = genOps(
        new Map([[legacyPath, { content: `${JSON.stringify({ pid: null })}\n`, mtimeMs: 0 }]]),
      )
      const handle = await acquireGenerationsLock({ entriesDir, legacyPath, record: recordB, staleMs: 1_000, ops })
      expect(handle.held).toBe(true)
      expect(ops.files.get(legacyPath)?.content).toBe(`${JSON.stringify(recordB)}\n`)
    })
  })
  test("parseTrashEntryAgeMs", () => {
    expect(parseTrashEntryAgeMs("1700000000000-name")).toBe(1700000000000)
    expect(parseTrashEntryAgeMs("1700000000-name")).toBe(1700000000000)
    expect(parseTrashEntryAgeMs("name")).toBeUndefined()
    expect(parseTrashEntryAgeMs("12-name")).toBeUndefined()
  })
  test("shouldStealLock: steal exactly when stale AND (dead OR mismatch)", () => {
    expect(shouldStealLock({ mtimeAgeMs: 1, pidDead: true, startMismatch: true })).toBe(false)
    expect(shouldStealLock({ mtimeAgeMs: 1e9, pidDead: false, startMismatch: false })).toBe(false)
    expect(shouldStealLock({ mtimeAgeMs: 1e9, pidDead: true, startMismatch: false })).toBe(true)
    expect(shouldStealLock({ mtimeAgeMs: 1e9, pidDead: false, startMismatch: true })).toBe(true)
    expect(shouldStealLock({ mtimeAgeMs: 1e9, pidDead: false, startMismatch: undefined })).toBe(false)
  })
  test("parseWorktreeList", () => {
    const entries = parseWorktreeList(
      [
        "worktree /repo",
        "HEAD abc",
        "branch refs/heads/main",
        "",
        "worktree /pool/368",
        "HEAD def",
        "branch refs/heads/368-javac",
        "locked",
        "",
        "worktree /repo/bare",
        "bare",
        "",
      ].join("\n"),
    )
    expect(entries).toHaveLength(3)
    expect(entries[0]).toMatchObject({ directory: "/repo", branch: "main", head: "abc" })
    expect(entries[1]).toMatchObject({ directory: "/pool/368", branch: "368-javac", locked: true })
    expect(entries[2]).toMatchObject({ directory: "/repo/bare", bare: true })
  })

  test("parseWorktreeList accepts locked-with-reason lines", () => {
    const entries = parseWorktreeList("worktree /pool/x\nHEAD abc\nbranch refs/heads/x\nlocked some user reason\n")
    expect(entries[0]?.locked).toBe(true)
  })

  test("parsePorcelainZ pairs rename continuations and keeps renames as dirt", () => {
    const output = ["R  new-name.txt", "old-name.txt", "M  src/a.ts", "?? untracked.txt", ""].join("\0")
    expect(parsePorcelainZ(output)).toEqual(["new-name.txt", "src/a.ts", "untracked.txt"])
    expect(parsePorcelainZ("")).toEqual([])
    // A rename whose target is plugin-owned still counts as dirt on the
    // new path (the original path continuation is not misread).
    expect(parsePorcelainZ(["R  .zvec-grep/idx", "src/idx", ""].join("\0"))).toEqual([".zvec-grep/idx"])
    // Unstaged modifications carry a leading space in the status column.
    expect(parsePorcelainZ([" M modified.txt", ""].join("\0"))).toEqual(["modified.txt"])
    expect(parsePorcelainZ(["MM both.txt", ""].join("\0"))).toEqual(["both.txt"])
    // git variants that NUL-separate status and path.
    expect(parsePorcelainZ(["RM", "g", "f", "??", "untracked.txt", ""].join("\0"))).toEqual([
      "g",
      "untracked.txt",
    ])
    expect(parsePorcelainZ([" M", "unstaged.txt", ""].join("\0"))).toEqual(["unstaged.txt"])
  })
  test("toEpochMs", () => {
    expect(toEpochMs(1700000000000)).toBe(1700000000000)
    expect(toEpochMs("2026-12-22T00:00:00Z")).toBe(Date.parse("2026-12-22T00:00:00Z"))
    expect(toEpochMs("garbage")).toBeUndefined()
    expect(toEpochMs(undefined)).toBeUndefined()
  })
  test("shouldCleanupWorktrees opt-in", () => {
    expect(shouldCleanupWorktrees("engram", { projects: ["engram"] })).toBe(true)
    expect(shouldCleanupWorktrees("engram", { projects: ["other"] })).toBe(false)
    expect(shouldCleanupWorktrees("engram", { enabled: true })).toBe(true)
    expect(shouldCleanupWorktrees("engram", { enabled: false, projects: ["engram"] })).toBe(false)
    expect(shouldCleanupWorktrees("engram", {})).toBe(false)
  })
})

// ---------------------------------------------------------------------------
// Orchestrator end-to-end (real temp git repos, fake gh)
// ---------------------------------------------------------------------------

function run(cmd: string, args: string[], cwd: string): string {
  return execFileSync(cmd, args, { cwd, encoding: "utf8" })
}

/** Real-git runGit used by tests that override only specific calls. */
function execGit(args: string[], cwd: string): { ok: boolean; stdout: string; stderr: string } {
  try {
    return { ok: true, stdout: execFileSync("git", args, { cwd, encoding: "utf8" }), stderr: "" }
  } catch (error) {
    const failure = error as { stdout?: string; stderr?: string }
    return { ok: false, stdout: String(failure.stdout ?? ""), stderr: String(failure.stderr ?? "") }
  }
}

interface Harness {
  root: string
  canonical: string
  pool: string
  lockDir: string
  logs: string[]
  metrics: Array<Record<string, unknown>>
  refreshes: number
  makeWorktree: (name: string, branch: string) => Promise<string>
  runGh: (args: string[]) => Promise<{ ok: boolean; stdout: string; stderr: string }>
  ghState: Map<string, string>
  sessionInfos: Map<string, { directory: string; updatedAtMs: number | undefined }>
  storedSessions: Record<string, unknown> | undefined
  cleaner: (policy: Partial<WorktreeCleanupPolicy>, overrides?: Partial<Parameters<typeof createWorktreeCleaner>[0]>) => ReturnType<typeof createWorktreeCleaner>
}

let harness: Harness

beforeAll(async () => {
  const root = await (await import("node:fs/promises")).realpath(
    await mkdtemp(path.join(tmpdir(), "engram-cleanup-")),
  )
  const canonical = path.join(root, "engram")
  const pool = path.join(root, "pool")
  const lockDir = path.join(root, "locks")
  await mkdir(pool, { recursive: true })
  await mkdir(lockDir, { recursive: true })
  run("git", ["init", "-q", "-b", "main", canonical], root)
  run("git", ["config", "user.email", "test@example.com"], canonical)
  run("git", ["config", "user.name", "Test"], canonical)
  run("git", ["remote", "add", "origin", "https://github.com/jordigilh/engram.git"], canonical)
  await writeFile(path.join(canonical, "README.md"), "# test\n")
  run("git", ["add", "."], canonical)
  run("git", ["commit", "-qm", "init"], canonical)

  const logs: string[] = []
  const metrics: Array<Record<string, unknown>> = []
  const ghState = new Map<string, string>()
  const sessionInfos = new Map<string, { directory: string; updatedAtMs: number | undefined }>()
  const harness_: Harness = {
    root,
    canonical,
    pool,
    lockDir,
    logs,
    metrics,
    refreshes: 0,
    ghState,
    sessionInfos,
    storedSessions: undefined,
    makeWorktree: async (name, branch) => {
      const dir = path.join(pool, name)
      run("git", ["worktree", "add", "-q", "-b", branch, dir], canonical)
      await writeFile(path.join(dir, "work.txt"), `${name}\n`)
      run("git", ["add", "."], dir)
      run("git", ["commit", "-qm", `work ${name}`], dir)
      return dir
    },
    runGh: async (args) => {
      const key = args.join(" ")
      const stdout = ghState.get(key)
      if (stdout !== undefined) return { ok: true, stdout, stderr: "" }
      const headIndex = args.indexOf("--head")
      const searchIndex = args.indexOf("--search")
      if (headIndex >= 0 && args.includes("--json")) {
        return { ok: true, stdout: "[]", stderr: "" }
      }
      if (searchIndex >= 0) return { ok: true, stdout: "[]", stderr: "" }
      const viewIndex = args.indexOf("view")
      if (viewIndex >= 0 && args[0] === "issue") {
        return { ok: false, stdout: "", stderr: `gh: Could not resolve to an Issue: ${args[viewIndex + 1]}` }
      }
      return { ok: false, stdout: "", stderr: "gh: unexpected invocation" }
    },
    cleaner: (policy, overrides) =>
      createWorktreeCleaner({
        project: "engram",
        canonicalDirectory: canonical,
        policy: { poolDirectories: [pool], ...policy },
        log: (message) => logs.push(message),
        logMetric: (event) => metrics.push(event),
        lockDirectory: lockDir,
        minEvaluationIntervalMs: 0,
        lockStaleMs: 1,
        runGh: harness_.runGh,
        getSession: async (sessionID) => harness_.sessionInfos.get(sessionID),
        loadSessionStores: async () =>
          harness_.storedSessions ? [harness_.storedSessions as Record<string, never>] : [],
        saveSessions: async (state) => {
          harness_.storedSessions = state as Record<string, unknown>
        },
        refreshWorktrees: async () => {
          harness_.refreshes += 1
        },
        ...overrides,
      }),
  }
  harness = harness_
})

afterAll(async () => {
  // Best-effort cleanup; the OS temp directory reclaims the rest.
  run("git", ["worktree", "prune"], harness.canonical)
  await rm(harness.root, { recursive: true, force: true }).catch(() => {})
})

function setGhState(args: string[], stdout: string) {
  harness.ghState.set(args.join(" "), stdout)
}

/** Isolate lifecycle tests: gh facts and leftover logs never leak forward. */
function resetLifecycleState() {
  harness.ghState.clear()
  harness.logs.length = 0
  harness.sessionInfos.clear()
  harness.storedSessions = undefined
  harness.metrics.length = 0
}

/** Isolate the generations lock between tests: a leaked live entry or
 * tombstone from a failed test would make every later cleaner back off
 * ("lock held by live pid") since all tests share one lock directory,
 * anchor, pid, and start time. */
async function resetLockDir() {
  await rm(harness.lockDir, { recursive: true, force: true }).catch(() => {})
  await mkdir(harness.lockDir, { recursive: true }).catch(() => {})
}

async function pathExists(target: string): Promise<boolean> {
  try {
    await stat(target)
    return true
  } catch {
    return false
  }
}

describe("worktree cleaner lifecycle", () => {
  beforeEach(async () => {
    resetLifecycleState()
    await resetLockDir()
  })

  test("dry-run default: reports what it would remove and does not act", async () => {
    const dir = await harness.makeWorktree("363-pr3", "363-pr3-lexical-residuals")
    const sha = run("git", ["rev-parse", "HEAD"], dir).trim()
    setGhState(["pr", "list", "--repo", "jordigilh/engram", "--head", "363-pr3-lexical-residuals", "--state", "all", "--json", "state,headRefName,headRefOid", "--limit", "100"], JSON.stringify([{ state: "MERGED", headRefOid: sha }]))
    setGhState(["issue", "view", "363", "--repo", "jordigilh/engram", "--json", "state,number"], JSON.stringify({ state: "CLOSED", number: 363 }))
    const cleaner = harness.cleaner({ projects: ["engram"], apply: false })
    await cleaner.evaluate("test-dry-run")
    cleaner.dispose()
    expect(harness.logs.some((line) => line.includes(`would remove ${dir}`))).toBe(true)
    expect(await pathExists(dir)).toBe(true)
    expect(harness.refreshes).toBe(0)
  })

  test("apply: removes a merged-and-closed worktree, preserves the branch, refreshes once", async () => {
    const dir = await harness.makeWorktree("351-sealed", "351-sealed-hierarchy")
    const sha = run("git", ["rev-parse", "HEAD"], dir).trim()
    setGhState(["pr", "list", "--repo", "jordigilh/engram", "--head", "351-sealed-hierarchy", "--state", "all", "--json", "state,headRefName,headRefOid", "--limit", "100"], JSON.stringify([{ state: "MERGED", headRefOid: sha }]))
    setGhState(["issue", "view", "351", "--repo", "jordigilh/engram", "--json", "state,number"], JSON.stringify({ state: "CLOSED", number: 351 }))
    const before = harness.refreshes
    const cleaner = harness.cleaner({ projects: ["engram"], apply: true })
    await cleaner.evaluate("test-apply")
    cleaner.dispose()
    expect(await pathExists(dir)).toBe(false)
    // Local branch preserved.
    const branches = run("git", ["branch", "--list", "351-sealed-hierarchy"], harness.canonical)
    expect(branches.trim()).toBe("351-sealed-hierarchy")
    expect(harness.refreshes).toBe(before + 1)
  })

  test("apply: squash-merge ancestry (no remotes) still removes via headRefOid match", async () => {
    const dir = await harness.makeWorktree("365-superseded", "feat/365-superseded-attempt")
    const sha = run("git", ["rev-parse", "HEAD"], dir).trim()
    setGhState(["pr", "list", "--repo", "jordigilh/engram", "--head", "feat/365-superseded-attempt", "--state", "all", "--json", "state,headRefName,headRefOid", "--limit", "100"], JSON.stringify([{ state: "MERGED", headRefOid: sha }]))
    setGhState(["issue", "view", "365", "--repo", "jordigilh/engram", "--json", "state,number"], JSON.stringify({ state: "CLOSED", number: 365 }))
    const cleaner = harness.cleaner({ projects: ["engram"], apply: true })
    await cleaner.evaluate("test-squash")
    cleaner.dispose()
    expect(await pathExists(dir)).toBe(false)
  })

  test("apply: keeps a dirty worktree", async () => {
    const dir = await harness.makeWorktree("368-javac", "368-javac-parse-migration")
    const sha = run("git", ["rev-parse", "HEAD"], dir).trim()
    setGhState(["pr", "list", "--repo", "jordigilh/engram", "--head", "368-javac-parse-migration", "--state", "all", "--json", "state,headRefName,headRefOid", "--limit", "100"], JSON.stringify([{ state: "MERGED", headRefOid: sha }]))
    setGhState(["issue", "view", "368", "--repo", "jordigilh/engram", "--json", "state,number"], JSON.stringify({ state: "CLOSED", number: 368 }))
    await writeFile(path.join(dir, "uncommitted.txt"), "dirty\n")
    const cleaner = harness.cleaner({ projects: ["engram"], apply: true })
    await cleaner.evaluate("test-dirty")
    cleaner.dispose()
    expect(await pathExists(dir)).toBe(true)
  })

  test("apply: keeps an open issue even with a merged PR", async () => {
    const dir = await harness.makeWorktree("367-t6", "367-qualified-names")
    const sha = run("git", ["rev-parse", "HEAD"], dir).trim()
    setGhState(["pr", "list", "--repo", "jordigilh/engram", "--head", "367-qualified-names", "--state", "all", "--json", "state,headRefName,headRefOid", "--limit", "100"], JSON.stringify([{ state: "MERGED", headRefOid: sha }]))
    setGhState(["issue", "view", "367", "--repo", "jordigilh/engram", "--json", "state,number"], JSON.stringify({ state: "OPEN", number: 367 }))
    const cleaner = harness.cleaner({ projects: ["engram"], apply: true })
    await cleaner.evaluate("test-open-issue")
    cleaner.dispose()
    expect(await pathExists(dir)).toBe(true)
  })

  test("apply: a live tracked session blocks removal; an old one does not", async () => {
    const dir = await harness.makeWorktree("370-s2a", "370-s2a-session")
    const sha = run("git", ["rev-parse", "HEAD"], dir).trim()
    setGhState(["pr", "list", "--repo", "jordigilh/engram", "--head", "370-s2a-session", "--state", "all", "--json", "state,headRefName,headRefOid", "--limit", "100"], JSON.stringify([{ state: "MERGED", headRefOid: sha }]))
    setGhState(["issue", "view", "370", "--repo", "jordigilh/engram", "--json", "state,number"], JSON.stringify({ state: "CLOSED", number: 370 }))

    harness.sessionInfos.set("ses_live", { directory: dir, updatedAtMs: Date.now() })
    const cleaner = harness.cleaner({ projects: ["engram"], apply: true })
    await cleaner.observeSession("ses_live")
    // Persistence is throttled to one write per second (events never block):
    // let the trailing write land before loading it from a fresh instance.
    await new Promise((resolve) => setTimeout(resolve, 1200))
    // A fresh instance loads the persisted index, like a plugin restart.
    const restarted = harness.cleaner({ projects: ["engram"], apply: true })
    await restarted.evaluate("test-live-session")
    restarted.dispose()
    cleaner.dispose()
    expect(await pathExists(dir)).toBe(true)

    // An old inactive session no longer blocks (pinned residual behavior).
    // With freshest-evidence recency, the observation itself is live
    // evidence: observe at an old clock time, then advance past the window.
    harness.sessionInfos.set("ses_live", { directory: dir, updatedAtMs: Date.now() - 90 * 24 * 3600 * 1000 })
    harness.storedSessions = undefined
    let agedClock = Date.now() - 90 * 24 * 3600 * 1000
    const aged = harness.cleaner(
      { projects: ["engram"], apply: true },
      { now: () => agedClock },
    )
    await aged.observeSession("ses_live")
    agedClock = Date.now()
    await aged.evaluate("test-old-session")
    aged.dispose()
    expect(await pathExists(dir)).toBe(false)
  }, 30_000)

  test("apply: a tracked session in a subdirectory of a pool entry blocks trash", async () => {
    const orphan = path.join(harness.pool, "orphan-with-subdir")
    const nested = path.join(orphan, "nested")
    await mkdir(nested, { recursive: true })
    harness.sessionInfos.set("ses_nested", { directory: nested, updatedAtMs: Date.now() })
    const cleaner = harness.cleaner({ projects: ["engram"], apply: true })
    await cleaner.observeSession("ses_nested")
    await cleaner.evaluate("test-subdir-session")
    cleaner.dispose()
    expect(await pathExists(orphan)).toBe(true)
  })

  test("apply: an untracked session does not block (documented residual)", async () => {
    const orphan = path.join(harness.pool, "orphan-untracked")
    await mkdir(orphan, { recursive: true })
    const cleaner = harness.cleaner({ projects: ["engram"], apply: true })
    await cleaner.evaluate("test-untracked-session")
    cleaner.dispose()
    expect(await pathExists(orphan)).toBe(false)
  })

  test("apply: consume-time gh change aborts the removal", async () => {
    const dir = await harness.makeWorktree("371-race", "371-consume-time-race")
    const sha = run("git", ["rev-parse", "HEAD"], dir).trim()
    // Decision pass reports the PR merged; the consume-time re-verification
    // hits a rate limit and fails closed.
    let headCalls = 0
    const cleaner = harness.cleaner(
      { projects: ["engram"], apply: true },
      {
        runGh: async (args) => {
          if (args.includes("--head") && args.includes("371-consume-time-race")) {
            headCalls += 1
            if (headCalls <= 1) return { ok: true, stdout: JSON.stringify([{ state: "MERGED", headRefOid: sha }]), stderr: "" }
            return { ok: false, stdout: "", stderr: "gh: rate limit exceeded" }
          }
          if (args.includes("--head")) return { ok: true, stdout: "[]", stderr: "" }
          if (args[0] === "issue") return { ok: true, stdout: JSON.stringify({ state: "CLOSED", number: 371 }), stderr: "" }
          return { ok: true, stdout: "[]", stderr: "" }
        },
      },
    )
    await cleaner.evaluate("test-consume-time")
    cleaner.dispose()
    expect(await pathExists(dir)).toBe(true)
    expect(harness.logs.some((line) => line.includes("state changed during evaluation"))).toBe(true)
  })

  test("apply: trashes orphan non-git pool entries, never re-trashes, purges by name age", async () => {
    const orphan = path.join(harness.pool, "orphan-shell")
    await mkdir(orphan, { recursive: true })
    await writeFile(path.join(orphan, "leftover.txt"), "shell\n")
    let clock = Date.now()
    const cleaner = harness.cleaner(
      { projects: ["engram"], apply: true },
      { now: () => clock },
    )
    await cleaner.evaluate("test-trash")
    expect(await pathExists(orphan)).toBe(false)
    const trashDir = path.join(harness.pool, ".engram-trash")
    const trashedName = `${clock}-orphan-shell`
    expect((await readdir(trashDir)).includes(trashedName)).toBe(true)
    // A second evaluation must not re-trash the trash.
    await cleaner.evaluate("test-trash-again")
    expect((await readdir(trashDir)).includes(trashedName)).toBe(true)
    // Advance past retention: the entry is purged, unparseable names stay.
    clock += 20 * 24 * 3600 * 1000
    await writeFile(path.join(trashDir, "unparseable-name"), "x\n")
    await cleaner.evaluate("test-purge")
    const after = await readdir(trashDir)
    expect(after.includes(trashedName)).toBe(false)
    expect(after.includes("unparseable-name")).toBe(true)
    cleaner.dispose()
  })

  test("apply: mtime/name disagreement purges by the name timestamp", async () => {
    const trashDir = path.join(harness.pool, ".engram-trash")
    const entry = path.join(trashDir, "1700000000000-stale-clone")
    await mkdir(entry, { recursive: true })
    // Fresh mtime, old name: the name wins.
    await utimes(entry, new Date(), new Date())
    const cleaner = harness.cleaner({ projects: ["engram"], apply: true })
    await cleaner.evaluate("test-purge-by-name")
    cleaner.dispose()
    expect(await pathExists(entry)).toBe(false)
  })

  test("a session persisted during the lock heartbeat blocks the trash move", async () => {
    // The trash branch's post-heartbeat boundary (merge #3 on the trash
    // path; pre-fix there is no #3, so a sibling's persist during the
    // heartbeat's file-I/O awaits is invisible and the trash proceeds).
    const orphan = path.join(harness.pool, "orphan-hb")
    await mkdir(orphan, { recursive: true })
    let mergeCalls = 0
    let injectedAtHeartbeatBoundary = false
    const cleaner = harness.cleaner(
      { projects: ["engram"], apply: true },
      {
        loadSessionStores: async () => {
          mergeCalls += 1
          if (mergeCalls === 3) {
            // The sibling's persist, materialized at the first read after
            // the shared heartbeat: fresh liveness evidence for the orphan.
            injectedAtHeartbeatBoundary = true
            return [{ ses_hb: { directory: orphan, updatedAtMs: Date.now(), observedAtMs: Date.now() } }]
          }
          return harness.storedSessions ? [harness.storedSessions as Record<string, never>] : []
        },
      },
    )
    await cleaner.evaluate("test-trash-hb")
    cleaner.dispose()
    expect(injectedAtHeartbeatBoundary).toBe(true)
    expect(mergeCalls).toBe(3)
    expect(await pathExists(orphan)).toBe(true)
    expect(
      harness.logs.some((line) => line.includes("a live session appeared during the lock heartbeat")),
    ).toBe(true)
  }, 30_000)

  test("apply: a symlinked trash entry cannot escape the pool", async () => {
    const outside = path.join(harness.root, "outside-secret")
    await mkdir(outside, { recursive: true })
    await writeFile(path.join(outside, "keep-me.txt"), "secret\n")
    const trashDir = path.join(harness.pool, ".engram-trash")
    await mkdir(trashDir, { recursive: true })
    await writeFile(path.join(trashDir, "1700000000000-symlink"), "", { flag: "a" }).catch(() => {})
    // Replace with a symlink whose realpath resolves outside the trash dir.
    await rm(path.join(trashDir, "1700000000000-symlink"), { force: true })
    const { symlink } = await import("node:fs/promises")
    await symlink(outside, path.join(trashDir, "1700000000000-symlink"))
    const cleaner = harness.cleaner({ projects: ["engram"], apply: true })
    await cleaner.evaluate("test-symlink-escape")
    cleaner.dispose()
    expect(await pathExists(path.join(outside, "keep-me.txt"))).toBe(true)
  })

  test("apply: foreign clones are report-only unless removeForeignRepositories", async () => {
    const foreign = path.join(harness.pool, "demo-app")
    run("git", ["init", "-q", foreign], harness.root)
    run("git", ["config", "user.email", "t@t"], foreign)
    run("git", ["config", "user.name", "t"], foreign)
    await writeFile(path.join(foreign, "app.txt"), "app\n")
    run("git", ["add", "."], foreign)
    run("git", ["commit", "-qm", "app"], foreign)

    let cleaner = harness.cleaner({ projects: ["engram"], apply: true })
    await cleaner.evaluate("test-foreign-off")
    cleaner.dispose()
    expect(await pathExists(foreign)).toBe(true)

    cleaner = harness.cleaner({ projects: ["engram"], apply: true, removeForeignRepositories: true })
    await cleaner.evaluate("test-foreign-on")
    cleaner.dispose()
    expect(await pathExists(foreign)).toBe(false)
  })

  test("apply: a deregistered same-repo directory is kept", async () => {
    const dir = await harness.makeWorktree("363-orphan", "363-orphan-branch")
    // Remove the registration without deleting the directory: the .git file
    // keeps pointing at the now-missing admin directory.
    const admin = path.join(harness.canonical, ".git", "worktrees", "363-orphan")
    await rm(admin, { recursive: true, force: true })
    const cleaner = harness.cleaner({ projects: ["engram"], apply: true, removeForeignRepositories: true })
    await cleaner.evaluate("test-same-repo-orphan")
    cleaner.dispose()
    expect(await pathExists(dir)).toBe(true)
    // Restore registration bookkeeping for afterAll cleanup.
    run("git", ["worktree", "prune"], harness.canonical)
  })

  test("gh failures report health metrics and fail closed", async () => {
    const dir = await harness.makeWorktree("363-ghfail", "363-gh-failure")
    const metricsBefore = harness.metrics.length
    const cleaner = harness.cleaner(
      { projects: ["engram"], apply: true },
      {
        runGh: async (args) => {
          const key = args.join(" ")
          if (key.includes("--head")) {
            return { ok: false, stdout: "", stderr: "gh: rate limit exceeded" }
          }
          if (args[0] === "issue") {
            return { ok: true, stdout: JSON.stringify({ state: "CLOSED", number: 363 }), stderr: "" }
          }
          return { ok: true, stdout: "[]", stderr: "" }
        },
      },
    )
    await cleaner.evaluate("test-gh-failure")
    cleaner.dispose()
    expect(await pathExists(dir)).toBe(true)
    const newMetrics = harness.metrics.slice(metricsBefore)
    expect(newMetrics.some((event) => event["kind"] === "worktree_cleanup_gh_error" && event["consecutiveFailures"] === 1)).toBe(true)
  })

  test("apply: removes a superseded attempt whose commits are remote-reachable", async () => {
    const dir = await harness.makeWorktree("374-pushed", "374-pushed-attempt")
    const sha = run("git", ["rev-parse", "HEAD"], dir).trim()
    // Audit-shaped case: no PR for this head; the branch lives on the
    // repository's OWN origin remote-tracking ref — exactly how the
    // 2026-12-22 audit's superseded attempts were landed.
    run("git", ["update-ref", `refs/remotes/origin/374-pushed-attempt`, sha], harness.canonical)
    setGhState(["issue", "view", "374", "--repo", "jordigilh/engram", "--json", "state,number"], JSON.stringify({ state: "CLOSED", number: 374 }))
    const cleaner = harness.cleaner({ projects: ["engram"], apply: true })
    await cleaner.evaluate("test-pushed")
    cleaner.dispose()
    expect(await pathExists(dir)).toBe(false)
  })

  test("apply: keeps a branch pushed only to an unrelated fork remote", async () => {
    const dir = await harness.makeWorktree("395-fork", "395-fork-only-branch")
    const sha = run("git", ["rev-parse", "HEAD"], dir).trim()
    // The commits live ONLY on an unrelated fork remote's tracking ref: the
    // rejected-PR edge — a branch merely pushed to a different remote no
    // longer authorizes removal.
    run("git", ["remote", "add", "fork", "https://github.com/someone/engram.git"], harness.canonical)
    run("git", ["update-ref", `refs/remotes/fork/395-fork-only-branch`, sha], harness.canonical)
    setGhState(["issue", "view", "395", "--repo", "jordigilh/engram", "--json", "state,number"], JSON.stringify({ state: "CLOSED", number: 395 }))
    const cleaner = harness.cleaner({ projects: ["engram"], apply: true })
    await cleaner.evaluate("test-fork-only")
    cleaner.dispose()
    expect(await pathExists(dir)).toBe(true)
    run("git", ["remote", "remove", "fork"], harness.canonical)
  }, 30_000)

  test("a directory-conflicting merge resolves by the server-side timestamp", async () => {
    const dir = await harness.makeWorktree("396-move", "396-session-move-race")
    const sha = run("git", ["rev-parse", "HEAD"], dir).trim()
    setGhState(["pr", "list", "--repo", "jordigilh/engram", "--head", "396-session-move-race", "--state", "all", "--json", "state,headRefName,headRefOid", "--limit", "100"], JSON.stringify([{ state: "MERGED", headRefOid: sha }]))
    setGhState(["issue", "view", "396", "--repo", "jordigilh/engram", "--json", "state,number"], JSON.stringify({ state: "CLOSED", number: 396 }))
    // The session MOVED into this worktree: the local entry holds the new
    // directory with a fresh server-side updatedAtMs, while a racing
    // sibling's stale pre-move response carries the OLD directory with an
    // even fresher handler stamp. The server-side timestamp must win, or
    // the moved-into worktree loses its live-session block.
    harness.sessionInfos.set("ses_move", { directory: dir, updatedAtMs: Date.now() })
    let clock = Date.now()
    const cleaner = harness.cleaner(
      { projects: ["engram"], apply: true },
      { now: () => clock },
    )
    await cleaner.observeSession("ses_move", { immediate: true })
    harness.storedSessions = {
      ses_move: {
        directory: "/tmp/old-location",
        updatedAtMs: Date.now() - 5_000,
        observedAtMs: Date.now() + 5_000, // fresher HANDLER stamp, stale server data
      },
    }
    await cleaner.evaluate("test-move-race")
    cleaner.dispose()
    expect(await pathExists(dir)).toBe(true)
    expect(harness.logs.some((line) => line.includes("a live session references the directory"))).toBe(true)
  }, 30_000)

  test("immediate persistence: terminal events write without the debounce; churn measured", async () => {
    const writes: number[] = []
    let clock = Date.now()
    const cleaner = harness.cleaner(
      { projects: ["engram"], apply: true },
      {
        now: () => clock,
        saveSessions: async (state) => {
          writes.push(Object.keys(state).length)
        },
      },
    )
    harness.sessionInfos.set("ses_imm", { directory: "/tmp/wt-imm", updatedAtMs: Date.now() })
    // Ten immediate (terminal) observations: ten synchronous writes — the
    // churn cost of crash-safe persistence, one write per turn completion.
    for (let round = 0; round < 10; round += 1) {
      await cleaner.observeSession("ses_imm", { immediate: true })
    }
    expect(writes.length).toBeGreaterThanOrEqual(10)
    // Ten debounced (high-frequency) observations inside one window: at
    // most one trailing write after the window, bounding created/moved
    // churn to one write per second.
    const before = writes.length
    for (let round = 0; round < 10; round += 1) {
      await cleaner.observeSession("ses_imm")
    }
    await new Promise((resolve) => setTimeout(resolve, 1100))
    const debouncedWrites = writes.length - before
    expect(debouncedWrites).toBeLessThanOrEqual(2)
    cleaner.dispose()
  }, 30_000)

  test("apply: keeps a worktree locked with a reason", async () => {
    const dir = await harness.makeWorktree("375-locked", "375-locked-tree")
    const sha = run("git", ["rev-parse", "HEAD"], dir).trim()
    setGhState(["pr", "list", "--repo", "jordigilh/engram", "--head", "375-locked-tree", "--state", "all", "--json", "state,headRefName,headRefOid", "--limit", "100"], JSON.stringify([{ state: "MERGED", headRefOid: sha }]))
    setGhState(["issue", "view", "375", "--repo", "jordigilh/engram", "--json", "state,number"], JSON.stringify({ state: "CLOSED", number: 375 }))
    run("git", ["worktree", "lock", "--reason", "user pinned", dir], harness.canonical)
    const cleaner = harness.cleaner({ projects: ["engram"], apply: true })
    await cleaner.evaluate("test-locked")
    cleaner.dispose()
    expect(await pathExists(dir)).toBe(true)
    run("git", ["worktree", "unlock", dir], harness.canonical)
  })

  test("dry-run does not purge expired trash", async () => {
    const trashDir = path.join(harness.pool, ".engram-trash")
    await mkdir(trashDir, { recursive: true })
    const entry = path.join(trashDir, "1700000000000-dry-run-entry")
    await mkdir(entry, { recursive: true })
    const cleaner = harness.cleaner({ projects: ["engram"], apply: false })
    await cleaner.evaluate("test-dry-run-purge")
    cleaner.dispose()
    expect(await pathExists(entry)).toBe(true)
    expect(harness.logs.some((line) => line.includes("would purge"))).toBe(true)
  })

  test("apply: removes a worktree whose only extra content is ignored files", async () => {
    const dir = await harness.makeWorktree("376-ignored", "376-ignored-dirt")
    // Commit a gitignore so node_modules content is ignored, not untracked.
    await writeFile(path.join(dir, ".gitignore"), "node_modules/\n")
    run("git", ["add", "."], dir)
    run("git", ["commit", "-qm", "ignore node_modules"], dir)
    await mkdir(path.join(dir, "node_modules", "pkg"), { recursive: true })
    await writeFile(path.join(dir, "node_modules", "pkg", "m.js"), "x\n")
    const sha = run("git", ["rev-parse", "HEAD"], dir).trim()
    setGhState(["pr", "list", "--repo", "jordigilh/engram", "--head", "376-ignored-dirt", "--state", "all", "--json", "state,headRefName,headRefOid", "--limit", "100"], JSON.stringify([{ state: "MERGED", headRefOid: sha }]))
    setGhState(["issue", "view", "376", "--repo", "jordigilh/engram", "--json", "state,number"], JSON.stringify({ state: "CLOSED", number: 376 }))
    const cleaner = harness.cleaner({ projects: ["engram"], apply: true })
    await cleaner.evaluate("test-ignored-dirt")
    cleaner.dispose()
    // Policy: ignored files do not block removal; --force is never used.
    expect(await pathExists(dir)).toBe(false)
  })

  test("apply: keeps a bare repository inside a configured pool", async () => {
    const bare = path.join(harness.pool, "bare-data.git")
    run("git", ["init", "-q", "--bare", bare], harness.root)
    const cleaner = harness.cleaner({ projects: ["engram"], apply: true })
    await cleaner.evaluate("test-bare-pool")
    cleaner.dispose()
    expect(await pathExists(bare)).toBe(true)
  })

  test("apply: keeps pool entries when the canonical common dir cannot be resolved", async () => {
    const foreign = path.join(harness.pool, "unresolvable-classification")
    run("git", ["init", "-q", foreign], harness.root)
    run("git", ["config", "user.email", "t@t"], foreign)
    run("git", ["config", "user.name", "t"], foreign)
    await writeFile(path.join(foreign, "app.txt"), "app\n")
    run("git", ["add", "."], foreign)
    run("git", ["commit", "-qm", "app"], foreign)
    const cleaner = harness.cleaner(
      { projects: ["engram"], apply: true, removeForeignRepositories: true },
      {
        runGit: async (args, cwd) => {
          // Fail only the canonical common-dir resolution; everything else
          // delegates to the real git so classification proceeds.
          if (args[0] === "rev-parse" && args[1] === "--git-common-dir" && cwd === harness.canonical) {
            return { ok: false, stdout: "", stderr: "simulated failure" }
          }
          return execGit(args, cwd ?? harness.canonical)
        },
      },
    )
    await cleaner.evaluate("test-unresolvable-common-dir")
    cleaner.dispose()
    // Unknown classification fails closed: the entry is kept, not trashed.
    expect(await pathExists(foreign)).toBe(true)
  })

  test("truncated gh list results fail closed", async () => {
    const dir = await harness.makeWorktree("379-truncated", "379-truncated-list")
    const sha = run("git", ["rev-parse", "HEAD"], dir).trim()
    const full = Array.from({ length: 100 }, (_, i) => ({ state: "MERGED", headRefOid: sha, n: i }))
    setGhState(["pr", "list", "--repo", "jordigilh/engram", "--head", "379-truncated-list", "--state", "all", "--json", "state,headRefName,headRefOid", "--limit", "100"], JSON.stringify(full))
    setGhState(["issue", "view", "379", "--repo", "jordigilh/engram", "--json", "state,number"], JSON.stringify({ state: "CLOSED", number: 379 }))
    const cleaner = harness.cleaner({ projects: ["engram"], apply: true })
    await cleaner.evaluate("test-truncated")
    cleaner.dispose()
    expect(await pathExists(dir)).toBe(true)
    expect(harness.metrics.some((event) => event["kind"] === "worktree_cleanup_gh_truncated")).toBe(true)
    // Truncation is not an endpoint failure: it must not emit gh_error or
    // advance the backoff that would silence later gh calls.
    expect(harness.metrics.some((event) => event["kind"] === "worktree_cleanup_gh_error")).toBe(false)
  })

  test("truncation never arms the gh backoff", async () => {
    const dir = await harness.makeWorktree("383-truncbackoff", "383-truncation-backoff")
    const sha = run("git", ["rev-parse", "HEAD"], dir).trim()
    const full = Array.from({ length: 100 }, (_, i) => ({ state: "MERGED", headRefOid: sha, n: i }))
    let headCalls = 0
    const cleaner = harness.cleaner(
      { projects: ["engram"], apply: true },
      {
        runGh: async (args) => {
          if (args.includes("--head") && args.includes("383-truncation-backoff")) {
            headCalls += 1
            return { ok: true, stdout: JSON.stringify(full), stderr: "" }
          }
          if (args.includes("--head")) return { ok: true, stdout: "[]", stderr: "" }
          if (args[0] === "issue") return { ok: true, stdout: JSON.stringify({ state: "CLOSED", number: 383 }), stderr: "" }
          return { ok: true, stdout: "[]", stderr: "" }
        },
      },
    )
    for (let round = 0; round < 4; round += 1) {
      await cleaner.evaluate(`test-trunc-backoff-${round}`)
    }
    cleaner.dispose()
    // Four evaluations, four live gh calls: truncation never armed backoff.
    expect(headCalls).toBe(4)
    expect(await pathExists(dir)).toBe(true)
  }, 30_000)

  test("referencing search counts only word-boundary matches", async () => {
    const dir = await harness.makeWorktree("380-decoy", "380-decoy-number")
    const sha = run("git", ["rev-parse", "HEAD"], dir).trim()
    setGhState(["pr", "list", "--repo", "jordigilh/engram", "--head", "380-decoy-number", "--state", "all", "--json", "state,headRefName,headRefOid", "--limit", "100"], JSON.stringify([{ state: "MERGED", headRefOid: sha }]))
    setGhState(["issue", "view", "380", "--repo", "jordigilh/engram", "--json", "state,number"], JSON.stringify({ state: "CLOSED", number: 380 }))
    // A decoy: an open PR mentioning 1380, not 380.
    setGhState(["pr", "list", "--repo", "jordigilh/engram", "--state", "open", "--search", "380 in:title,body", "--json", "number,title,body", "--limit", "100"], JSON.stringify([{ number: 1, title: "fix 1380 regression", body: "" }]))
    const cleaner = harness.cleaner({ projects: ["engram"], apply: true })
    await cleaner.evaluate("test-decoy")
    cleaner.dispose()
    expect(await pathExists(dir)).toBe(false)

    // A genuine open-PR reference blocks removal.
    const dir2 = await harness.makeWorktree("381-blocked", "381-referenced-by-open-pr")
    const sha2 = run("git", ["rev-parse", "HEAD"], dir2).trim()
    setGhState(["pr", "list", "--repo", "jordigilh/engram", "--head", "381-referenced-by-open-pr", "--state", "all", "--json", "state,headRefName,headRefOid", "--limit", "100"], JSON.stringify([{ state: "MERGED", headRefOid: sha2 }]))
    setGhState(["issue", "view", "381", "--repo", "jordigilh/engram", "--json", "state,number"], JSON.stringify({ state: "CLOSED", number: 381 }))
    setGhState(["pr", "list", "--repo", "jordigilh/engram", "--state", "open", "--search", "381 in:title,body", "--json", "number,title,body", "--limit", "100"], JSON.stringify([{ number: 2, title: "follow-up for #381", body: "see 381" }]))
    const blocker = harness.cleaner({ projects: ["engram"], apply: true })
    await blocker.evaluate("test-genuine-reference")
    blocker.dispose()
    expect(await pathExists(dir2)).toBe(true)
  }, 30_000)

  test("apply: a failed removal after cache clearing keeps the worktree tree", async () => {
    const dir = await harness.makeWorktree("382-failclean", "382-failed-removal")
    const sha = run("git", ["rev-parse", "HEAD"], dir).trim()
    await mkdir(path.join(dir, ".zvec-grep"), { recursive: true })
    await writeFile(path.join(dir, ".zvec-grep", "manifest.json"), "{}\n")
    setGhState(["pr", "list", "--repo", "jordigilh/engram", "--head", "382-failed-removal", "--state", "all", "--json", "state,headRefName,headRefOid", "--limit", "100"], JSON.stringify([{ state: "MERGED", headRefOid: sha }]))
    setGhState(["issue", "view", "382", "--repo", "jordigilh/engram", "--json", "state,number"], JSON.stringify({ state: "CLOSED", number: 382 }))
    const cleaner = harness.cleaner(
      { projects: ["engram"], apply: true },
      {
        runRemovalGit: async () => ({ ok: false, stdout: "", stderr: "simulated removal failure" }),
      },
    )
    await cleaner.evaluate("test-failed-removal")
    cleaner.dispose()
    // The tree survives (caches are tool-owned and rebuildable).
    expect(await pathExists(path.join(dir, "README.md"))).toBe(true)
    expect(harness.logs.some((line) => line.includes("failed to remove"))).toBe(true)
  })

  test("apply: never trashes plain files inside a configured pool", async () => {
    const strayFile = path.join(harness.pool, "notes.txt")
    await writeFile(strayFile, "operator note\n")
    const cleaner = harness.cleaner({ projects: ["engram"], apply: true })
    await cleaner.evaluate("test-pool-file")
    cleaner.dispose()
    expect(await pathExists(strayFile)).toBe(true)
  })

  test("apply: keeps a symlinked pool entry; classifies the target on its own", async () => {
    const target = path.join(harness.pool, "real-target-dir")
    await mkdir(target, { recursive: true })
    await writeFile(path.join(target, "keep.txt"), "data\n")
    const link = path.join(harness.pool, "alias-link")
    await (await import("node:fs/promises")).symlink(target, link)
    const cleaner = harness.cleaner({ projects: ["engram"], apply: true })
    await cleaner.evaluate("test-symlink-entry")
    cleaner.dispose()
    // The alias is kept: trashing the link would leave the classified
    // target in place and desync the purge bookkeeping. The target itself
    // is classified independently (here: an orphan shell, trashed). The
    // alias now dangles, so existence is checked with lstat.
    const { lstat } = await import("node:fs/promises")
    expect(await lstat(link).then(() => true, () => false)).toBe(true)
    expect(harness.logs.some((line) => line.includes("link or alias"))).toBe(true)
    expect(await pathExists(target)).toBe(false)
  })

  test("gh failures back off after repeated consecutive errors", async () => {
    const dir = await harness.makeWorktree("377-backoff", "377-gh-backoff")
    setGhState(["issue", "view", "377", "--repo", "jordigilh/engram", "--json", "state,number"], JSON.stringify({ state: "CLOSED", number: 377 }))
    let ghCalls = 0
    const cleaner = harness.cleaner(
      { projects: ["engram"], apply: true },
      {
        runGh: async (args) => {
          if (args.includes("--head")) {
            ghCalls += 1
            return { ok: false, stdout: "", stderr: "gh: rate limit exceeded" }
          }
          if (args[0] === "issue") return { ok: true, stdout: JSON.stringify({ state: "CLOSED", number: 377 }), stderr: "" }
          return { ok: true, stdout: "[]", stderr: "" }
        },
      },
    )
    for (let round = 0; round < 4; round += 1) {
      await cleaner.evaluate(`test-backoff-${round}`)
    }
    cleaner.dispose()
    // Three consecutive failures arm the backoff; the fourth evaluation
    // spends no gh call and the candidate fails closed (kept).
    expect(ghCalls).toBe(3)
    expect(await pathExists(dir)).toBe(true)
  }, 30_000)

  test("apply: clears plugin-owned caches and removes when they are the only dirt", async () => {
    const dir = await harness.makeWorktree("378-caches", "378-owned-caches")
    const sha = run("git", ["rev-parse", "HEAD"], dir).trim()
    // No gitignore: .zvec-grep content is untracked non-ignored, so the
    // decision pass excludes it (not dirty) and the authoritative
    // removal-cleanliness check deletes it before git worktree remove.
    await mkdir(path.join(dir, ".zvec-grep"), { recursive: true })
    await writeFile(path.join(dir, ".zvec-grep", "manifest.json"), "{}\n")
    await mkdir(path.join(dir, ".serena"), { recursive: true })
    await writeFile(path.join(dir, ".serena", "cache.bin"), "x\n")
    setGhState(["pr", "list", "--repo", "jordigilh/engram", "--head", "378-owned-caches", "--state", "all", "--json", "state,headRefName,headRefOid", "--limit", "100"], JSON.stringify([{ state: "MERGED", headRefOid: sha }]))
    setGhState(["issue", "view", "378", "--repo", "jordigilh/engram", "--json", "state,number"], JSON.stringify({ state: "CLOSED", number: 378 }))
    const cleaner = harness.cleaner({ projects: ["engram"], apply: true })
    await cleaner.evaluate("test-owned-caches")
    cleaner.dispose()
    expect(await pathExists(dir)).toBe(false)
  })

  test("apply: keeps a pool entry with a dangling .git symlink", async () => {
    const orphan = path.join(harness.pool, "dangling-git")
    await mkdir(orphan, { recursive: true })
    await writeFile(path.join(orphan, "data.txt"), "x\n")
    // A dangling .git link still proves an entry exists (lstat, not stat):
    // classifying it as absent would trash a repository with a temporarily
    // broken .git link.
    await (await import("node:fs/promises")).symlink("../nowhere/.git", path.join(orphan, ".git"))
    const cleaner = harness.cleaner({ projects: ["engram"], apply: true })
    await cleaner.evaluate("test-dangling-git")
    cleaner.dispose()
    expect(await pathExists(path.join(orphan, "data.txt"))).toBe(true)
  })

  test("apply: keeps a pool entry that contains a registered worktree", async () => {
    // A nested group whose entry directory contains a registered worktree:
    // trashing the group would destroy everything beneath it. Direct
    // orphan siblings of the worktree stay eligible (covered by the other
    // pool cells).
    const pool2 = path.join(harness.root, "ancestor-pool")
    const group = path.join(pool2, "group")
    await mkdir(group, { recursive: true })
    run("git", ["worktree", "add", "-q", "-b", "384-inside-group", path.join(group, "wt")], harness.canonical)
    const cleaner = createWorktreeCleaner({
      project: "engram",
      canonicalDirectory: harness.canonical,
      policy: { poolDirectories: [pool2], apply: true, projects: ["engram"] },
      log: (message) => harness.logs.push(message),
      lockDirectory: harness.lockDir,
      minEvaluationIntervalMs: 0,
      lockStaleMs: 1,
      loadSessionStores: async () => [],
      runGh: async () => ({ ok: true, stdout: "[]", stderr: "" }),
    })
    await cleaner.evaluate("test-ancestor-pool-entry")
    cleaner.dispose()
    expect(await pathExists(group)).toBe(true)
    expect(harness.logs.some((line) => line.includes("contains a registered worktree"))).toBe(true)
    // The worktree itself is a registered worktree, untouched by the scan.
    expect(await pathExists(path.join(group, "wt"))).toBe(true)
    run("git", ["worktree", "remove", "--force", path.join(group, "wt")], harness.canonical)
  }, 30_000)

  test("apply: keeps a pool entry that lives inside the canonical checkout", async () => {
    // A misconfigured pool directory beneath the live working tree: its
    // subdirectories are ordinary repo content, never orphan shells.
    const innerPool = path.join(harness.canonical, "nested-pool")
    await mkdir(innerPool, { recursive: true })
    const orphan = path.join(innerPool, "looks-like-orphan")
    await mkdir(orphan, { recursive: true })
    const cleaner = createWorktreeCleaner({
      project: "engram",
      canonicalDirectory: harness.canonical,
      policy: { poolDirectories: [innerPool], apply: true, projects: ["engram"] },
      log: (message) => harness.logs.push(message),
      lockDirectory: harness.lockDir,
      minEvaluationIntervalMs: 0,
      lockStaleMs: 1,
      loadSessionStores: async () => [],
      runGh: async () => ({ ok: true, stdout: "[]", stderr: "" }),
    })
    await cleaner.evaluate("test-descendant-pool-entry")
    cleaner.dispose()
    expect(await pathExists(orphan)).toBe(true)
    expect(harness.logs.some((line) => line.includes("lives inside the canonical checkout"))).toBe(true)
  }, 30_000)

  test("apply: skips a pool whose trash root escapes the pool", async () => {
    const outside = path.join(harness.root, "escaped-trash")
    await mkdir(outside, { recursive: true })
    const pool2 = path.join(harness.root, "pool2")
    await mkdir(pool2, { recursive: true })
    const orphan = path.join(pool2, "orphan-shell")
    await mkdir(orphan, { recursive: true })
    await (await import("node:fs/promises")).symlink(outside, path.join(pool2, ".engram-trash"))
    const cleaner2 = createWorktreeCleaner({
      project: "engram",
      canonicalDirectory: harness.canonical,
      policy: { poolDirectories: [pool2], apply: true, projects: ["engram"] },
      log: (message) => harness.logs.push(message),
      lockDirectory: harness.lockDir,
      minEvaluationIntervalMs: 0,
      lockStaleMs: 1,
      loadSessionStores: async () => [],
      runGh: async () => ({ ok: true, stdout: "[]", stderr: "" }),
    })
    await cleaner2.evaluate("test-escaping-trash-root")
    cleaner2.dispose()
    expect(await pathExists(orphan)).toBe(true)
    expect(harness.logs.some((line) => line.includes("trash root escapes the pool"))).toBe(true)
  })

  test("evaluation aborts when the lock entry is replaced mid-flight", async () => {
    const dir = await harness.makeWorktree("385-lostlock", "385-lost-lock")
    const sha = run("git", ["rev-parse", "HEAD"], dir).trim()
    setGhState(["pr", "list", "--repo", "jordigilh/engram", "--head", "385-lost-lock", "--state", "all", "--json", "state,headRefName,headRefOid", "--limit", "100"], JSON.stringify([{ state: "MERGED", headRefOid: sha }]))
    setGhState(["issue", "view", "385", "--repo", "jordigilh/engram", "--json", "state,number"], JSON.stringify({ state: "CLOSED", number: 385 }))
    let replaced = false
    const cleaner = harness.cleaner(
      { projects: ["engram"], apply: true },
      {
        runGh: async (args) => {
          // Simulate a contender destroying our lock ENTRY during the gh
          // wait: the heartbeat must detect ownership loss and abort before
          // the destructive action.
          if (!replaced && args.includes("--head")) {
            replaced = true
            const entries = await readdir(cleaner.lockEntriesDir)
            for (const name of entries) {
              if (name.endsWith(".lock")) {
                await writeFile(path.join(cleaner.lockEntriesDir, name), "garbage")
              }
            }
          }
          return harness.runGh(args)
        },
      },
    )
    await cleaner.evaluate("test-lost-lock")
    cleaner.dispose()
    expect(await pathExists(dir)).toBe(true)
    expect(harness.logs.some((line) => line.includes("lock entry no longer belongs to this holder") || line.includes("lock entry missing or unreadable"))).toBe(true)
    // The aborted evaluation's release removes only ITS OWN entry: the
    // garbage left there is swept by the next beforeEach resetLockDir.
  }, 30_000)

  test("evaluation aborts when a foreign holder takes the legacy tombstone mid-flight", async () => {
    const dir = await harness.makeWorktree("385-foreigntomb", "385-foreign-tombstone")
    const sha = run("git", ["rev-parse", "HEAD"], dir).trim()
    setGhState(["pr", "list", "--repo", "jordigilh/engram", "--head", "385-foreign-tombstone", "--state", "all", "--json", "state,headRefName,headRefOid", "--limit", "100"], JSON.stringify([{ state: "MERGED", headRefOid: sha }]))
    setGhState(["issue", "view", "385", "--repo", "jordigilh/engram", "--json", "state,number"], JSON.stringify({ state: "CLOSED", number: 385 }))
    let replaced = false
    const cleaner = harness.cleaner(
      { projects: ["engram"], apply: true },
      {
        runGh: async (args) => {
          // A pre-generations build acquires the legacy path while we hold
          // our entry: the heartbeat must fail closed instead of letting
          // two evaluators act concurrently.
          if (!replaced && args.includes("--head")) {
            replaced = true
            await writeFile(cleaner.lockPath, `${JSON.stringify({ pid: 424242, startedAt: "old-build" })}\n`)
          }
          return harness.runGh(args)
        },
      },
    )
    await cleaner.evaluate("test-foreign-tombstone")
    cleaner.dispose()
    expect(await pathExists(dir)).toBe(true)
    expect(harness.logs.some((line) => line.includes("legacy lock tombstone belongs to another holder"))).toBe(true)
  }, 30_000)

  test("disposal during the cache-deletion loop aborts the deletion", async () => {
    const dir = await harness.makeWorktree("390-dispose", "390-dispose-mid-cache")
    const sha = run("git", ["rev-parse", "HEAD"], dir).trim()
    await mkdir(path.join(dir, ".zvec-grep"), { recursive: true })
    await writeFile(path.join(dir, ".zvec-grep", "manifest.json"), "{}\n")
    await mkdir(path.join(dir, ".serena"), { recursive: true })
    await writeFile(path.join(dir, ".serena", "cache.bin"), "x\n")
    setGhState(["pr", "list", "--repo", "jordigilh/engram", "--head", "390-dispose-mid-cache", "--state", "all", "--json", "state,headRefName,headRefOid", "--limit", "100"], JSON.stringify([{ state: "MERGED", headRefOid: sha }]))
    setGhState(["issue", "view", "390", "--repo", "jordigilh/engram", "--json", "state,number"], JSON.stringify({ state: "CLOSED", number: 390 }))
    const { mock } = await import("bun:test")
    const actual = await import("node:fs/promises")
    // Capture the REAL rm before the mock exists: after mock.module, the
    // namespace's live binding points at the mock, so calling
    // actual.rm(...) from inside the wrapper would recurse into itself.
    const realRm = actual.rm
    let releaseFirst = () => {}
    const gate = new Promise<void>((resolve) => {
      releaseFirst = resolve
    })
    let firstDeletionStarted = false
    mock.module("node:fs/promises", () => {
      const proxied: Record<string, unknown> = {}
      for (const key of Object.getOwnPropertyNames(actual)) {
        proxied[key] = (actual as unknown as Record<string, unknown>)[key]
      }
      proxied["rm"] = async (target: string, options: unknown) => {
        if (typeof target === "string" && target.endsWith(".zvec-grep")) {
          // Pause the FIRST cache deletion while it is in flight; dispose
          // lands between the two deletion iterations, so the in-loop
          // guard — not an early return — must abort the second deletion.
          firstDeletionStarted = true
          await gate
        }
        return realRm(target, options)
      }
      return proxied
    })
    const cleaner = harness.cleaner({ projects: ["engram"], apply: true })
    let evaluation: Promise<void> | undefined
    try {
      evaluation = cleaner.evaluate("test-dispose-mid-cache")
      for (let attempt = 0; attempt < 200 && !firstDeletionStarted; attempt += 1) {
        await new Promise((resolve) => setTimeout(resolve, 10))
      }
      expect(firstDeletionStarted).toBe(true)
      cleaner.dispose()
      releaseFirst()
      await evaluation
      // The first cache deletion completed after release; the in-loop
      // disposal guard aborted before the second, and the half-deleted
      // cleanliness abort keeps the worktree.
      expect(await pathExists(path.join(dir, ".zvec-grep"))).toBe(false)
      expect(await pathExists(path.join(dir, ".serena"))).toBe(true)
      expect(await pathExists(dir)).toBe(true)
    } finally {
      // Always release the gate: an assertion failure must not leave the
      // floating evaluation promise pending at process exit.
      releaseFirst()
      if (evaluation) await evaluation.catch(() => {})
      mock.restore()
      run("git", ["worktree", "remove", "--force", dir], harness.canonical)
      run("git", ["worktree", "prune"], harness.canonical)
    }
  }, 30_000)

  test("an expired entry under an escaping trash root is never purged", async () => {
    const outside = path.join(harness.root, "escape-target")
    await mkdir(outside, { recursive: true })
    // Timestamp-prefixed and past trashRetentionDays: this entry would be
    // purge-eligible if the escaping root were trusted, so the containment
    // guard — not the name parser — is what must save it.
    const expiredName = `${Date.now() - 20 * 86_400_000}-precious`
    await mkdir(path.join(outside, expiredName), { recursive: true })
    await writeFile(path.join(outside, expiredName, "data.txt"), "precious\n")
    const pool2 = path.join(harness.root, "pool3")
    await mkdir(pool2, { recursive: true })
    await (await import("node:fs/promises")).symlink(outside, path.join(pool2, ".engram-trash"))
    const cleaner = createWorktreeCleaner({
      project: "engram",
      canonicalDirectory: harness.canonical,
      policy: { poolDirectories: [pool2], apply: true, projects: ["engram"] },
      log: (message) => harness.logs.push(message),
      lockDirectory: harness.lockDir,
      minEvaluationIntervalMs: 0,
      lockStaleMs: 1,
      loadSessionStores: async () => [],
      runGh: async () => ({ ok: true, stdout: "[]", stderr: "" }),
    })
    await cleaner.evaluate("test-escaping-trash-purge")
    cleaner.dispose()
    expect(await pathExists(path.join(outside, expiredName))).toBe(true)
    expect(harness.logs.some((line) => line.includes("trash root escapes the pool"))).toBe(true)
  })

  test("the lock filename stays bounded for very long anchors", () => {
    const longRemotes = JSON.stringify(
      Array.from({ length: 3 }, (_, index) =>
        `https://github.com/team-${index}-with-a-long-name/repository-with-a-long-name-that-is-still-valid.git`),
    ).repeat(4)
    const cleaner = createWorktreeCleaner({
      project: "engram",
      canonicalDirectory: "/repo",
      policy: {},
      lockAnchor: longRemotes,
      lockDirectory: "/tmp",
    })
    const basename = path.basename(cleaner.lockPath)
    // 48-byte readable prefix + 16-byte hash + suffix: well inside the
    // 255-byte filesystem limit, with room for .stale-/.release- sidecars.
    expect(basename.length).toBeLessThan(120)
    expect(basename.length).toBeGreaterThan(0)
    const other = createWorktreeCleaner({
      project: "engram",
      canonicalDirectory: "/repo",
      policy: {},
      lockAnchor: "different-anchor",
      lockDirectory: "/tmp",
    })
    expect(path.basename(other.lockPath)).not.toBe(basename)
  })

  test("a newer sibling observation replaces the older local entry", async () => {
    const dir = await harness.makeWorktree("391-merge", "391-newer-sibling")
    const sha = run("git", ["rev-parse", "HEAD"], dir).trim()
    setGhState(["pr", "list", "--repo", "jordigilh/engram", "--head", "391-newer-sibling", "--state", "all", "--json", "state,headRefName,headRefOid", "--limit", "100"], JSON.stringify([{ state: "MERGED", headRefOid: sha }]))
    setGhState(["issue", "view", "391", "--repo", "jordigilh/engram", "--json", "state,number"], JSON.stringify({ state: "CLOSED", number: 391 }))
    // Local view: the session was last seen long ago (would NOT block).
    let clock = Date.now() - 90 * 24 * 3600 * 1000
    const cleaner = harness.cleaner(
      { projects: ["engram"], apply: true },
      { now: () => clock },
    )
    harness.sessionInfos.set("ses_merge", { directory: dir, updatedAtMs: Date.now() - 90 * 24 * 3600 * 1000 })
    await cleaner.observeSession("ses_merge")
    // Sibling observed the same session seconds ago: the fresher evidence
    // must win over the stale local entry.
    harness.storedSessions = {
      ses_merge: { directory: dir, updatedAtMs: Date.now() - 1000, observedAtMs: Date.now() - 1000 },
    }
    clock = Date.now()
    await cleaner.evaluate("test-newer-sibling")
    cleaner.dispose()
    expect(await pathExists(dir)).toBe(true)
    expect(harness.logs.some((line) => line.includes("a live session references the directory"))).toBe(true)
  }, 30_000)

  test("a sibling stamp without a session clock does not flip the tracked directory", async () => {
    const dir = await harness.makeWorktree("394-guard", "394-directory-guard")
    const sha = run("git", ["rev-parse", "HEAD"], dir).trim()
    setGhState(["pr", "list", "--repo", "jordigilh/engram", "--head", "394-directory-guard", "--state", "all", "--json", "state,headRefName,headRefOid", "--limit", "100"], JSON.stringify([{ state: "MERGED", headRefOid: sha }]))
    setGhState(["issue", "view", "394", "--repo", "jordigilh/engram", "--json", "state,number"], JSON.stringify({ state: "CLOSED", number: 394 }))
    // Local: the session lives in the candidate directory with the
    // session's own (post-move) update clock. Sibling: a fresher handler
    // stamp on a PRE-move directory with no updatedAtMs. The move
    // authority (updatedAtMs) must keep the tracked directory here.
    let clock = Date.now() - 3600_000
    const cleaner = harness.cleaner(
      { projects: ["engram"], apply: true },
      { now: () => clock },
    )
    harness.sessionInfos.set("ses_guard", { directory: dir, updatedAtMs: Date.now() - 2000 })
    await cleaner.observeSession("ses_guard")
    harness.storedSessions = {
      ses_guard: { directory: "/elsewhere/pre-move", observedAtMs: Date.now() + 5000 },
    }
    clock = Date.now()
    await cleaner.evaluate("test-directory-guard")
    cleaner.dispose()
    expect(await pathExists(dir)).toBe(true)
    expect(harness.logs.some((line) => line.includes("a live session references the directory"))).toBe(true)
  }, 30_000)

  test("a sibling session clock moves the tracked directory", async () => {
    const dir = await harness.makeWorktree("395-authority", "395-move-authority")
    const sha = run("git", ["rev-parse", "HEAD"], dir).trim()
    setGhState(["pr", "list", "--repo", "jordigilh/engram", "--head", "395-move-authority", "--state", "all", "--json", "state,headRefName,headRefOid", "--limit", "100"], JSON.stringify([{ state: "MERGED", headRefOid: sha }]))
    setGhState(["issue", "view", "395", "--repo", "jordigilh/engram", "--json", "state,number"], JSON.stringify({ state: "CLOSED", number: 395 }))
    // Local: stale view of the session at an old directory (its update
    // clock is pre-move). Sibling: a post-move observation of the SAME
    // session at the candidate directory with a fresher session clock —
    // the move authority must adopt the sibling's directory.
    let clock = Date.now() - 90 * 24 * 3600 * 1000
    const cleaner = harness.cleaner(
      { projects: ["engram"], apply: true },
      { now: () => clock },
    )
    harness.sessionInfos.set("ses_move", { directory: "/elsewhere/old", updatedAtMs: Date.now() - 90 * 24 * 3600 * 1000 })
    await cleaner.observeSession("ses_move")
    harness.storedSessions = {
      ses_move: { directory: dir, updatedAtMs: Date.now() - 1000, observedAtMs: Date.now() - 1000 },
    }
    clock = Date.now()
    await cleaner.evaluate("test-move-authority")
    cleaner.dispose()
    expect(await pathExists(dir)).toBe(true)
    expect(harness.logs.some((line) => line.includes("a live session references the directory"))).toBe(true)
  }, 30_000)

  test("a same-directory merge never lowers the authoritative server stamp", async () => {
    const dir = await harness.makeWorktree("396-stamp", "396-server-stamp")
    const base = Date.now()
    let clock = base - 90 * 24 * 3600 * 1000
    const cleaner = harness.cleaner(
      { projects: ["engram"], apply: true },
      { now: () => clock },
    )
    harness.sessionInfos.set("ses_stamp", { directory: dir, updatedAtMs: base - 1000 })
    await cleaner.observeSession("ses_stamp")
    // A sibling's stale getSession result stamped late: fresher combined
    // recency, but an OLDER server timestamp. The per-field merge must keep
    // the local entry's newer updatedAtMs while adopting the fresher
    // observation stamp.
    harness.storedSessions = {
      ses_stamp: { directory: dir, updatedAtMs: base - 5000, observedAtMs: base + 1000 },
    }
    clock = base + 2000
    await cleaner.evaluate("test-server-stamp")
    cleaner.dispose()
    const stored = harness.storedSessions as Record<string, { updatedAtMs?: number; observedAtMs?: number }> | undefined
    expect(stored?.["ses_stamp"]?.updatedAtMs).toBe(base - 1000)
    expect(stored?.["ses_stamp"]?.observedAtMs).toBe(base + 1000)
    run("git", ["worktree", "remove", "--force", dir], harness.canonical)
    run("git", ["worktree", "prune"], harness.canonical)
  }, 30_000)

  test("a failed session-store refresh fails the evaluation closed", async () => {
    const dir = await harness.makeWorktree("392-storefail", "392-store-refresh-failure")
    const sha = run("git", ["rev-parse", "HEAD"], dir).trim()
    setGhState(["pr", "list", "--repo", "jordigilh/engram", "--head", "392-store-refresh-failure", "--state", "all", "--json", "state,headRefName,headRefOid", "--limit", "100"], JSON.stringify([{ state: "MERGED", headRefOid: sha }]))
    setGhState(["issue", "view", "392", "--repo", "jordigilh/engram", "--json", "state,number"], JSON.stringify({ state: "CLOSED", number: 392 }))
    let refreshCalls = 0
    const cleaner = harness.cleaner(
      { projects: ["engram"], apply: true },
      {
        loadSessionStores: async () => {
          refreshCalls += 1
          throw new Error("storage unavailable")
        },
      },
    )
    await cleaner.evaluate("test-store-failure")
    cleaner.dispose()
    // The evaluation aborted before any destructive decision.
    expect(await pathExists(dir)).toBe(true)
    expect(
      harness.logs.some((line) => line.includes("session-store refresh failed")),
    ).toBe(true)
    expect(refreshCalls).toBeGreaterThanOrEqual(1)
  })

  test("a store refresh failing only at the removal boundary keeps the candidate", async () => {
    const dir = await harness.makeWorktree("393-boundaryfail", "393-boundary-refresh-failure")
    const sha = run("git", ["rev-parse", "HEAD"], dir).trim()
    setGhState(["pr", "list", "--repo", "jordigilh/engram", "--head", "393-boundary-refresh-failure", "--state", "all", "--json", "state,headRefName,headRefOid", "--limit", "100"], JSON.stringify([{ state: "MERGED", headRefOid: sha }]))
    setGhState(["issue", "view", "393", "--repo", "jordigilh/engram", "--json", "state,number"], JSON.stringify({ state: "CLOSED", number: 393 }))
    let merges = 0
    let reverified = false
    const cleaner = harness.cleaner(
      { projects: ["engram"], apply: true },
      {
        loadSessionStores: async () => {
          merges += 1
          // First merge (evaluation start) succeeds; the removal-boundary
          // merge fails once the candidate has passed re-verification.
          if (reverified && merges > 1) throw new Error("storage hiccup at the boundary")
          return []
        },
        runGh: async (args) => {
          if (args.includes("--head") && args.includes("393-boundary-refresh-failure")) {
            // The re-verification's gh call: the NEXT merge is the boundary.
            reverified = true
          }
          return harness.runGh(args)
        },
      },
    )
    await cleaner.evaluate("test-boundary-failure")
    cleaner.dispose()
    expect(await pathExists(dir)).toBe(true)
    expect(
      harness.logs.some((line) =>
        line.includes("session-store refresh failed at the removal boundary"),
      ),
    ).toBe(true)
  }, 30_000)

  test("stripRemoteCredentials removes userinfo from scheme URLs", () => {
    expect(stripRemoteCredentials("https://user:secret-token@github.com/o/r.git")).toBe("https://github.com/o/r.git")
    expect(stripRemoteCredentials("ssh://git:pw@github.com/o/r")).toBe("ssh://github.com/o/r")
    expect(stripRemoteCredentials("https://github.com/o/r.git")).toBe("https://github.com/o/r.git")
    // scp-style carries no password: unchanged.
    expect(stripRemoteCredentials("git@github.com:o/r.git")).toBe("git@github.com:o/r.git")
  })

  test("lock paths never render credential text and are stable across restarts", async () => {
    const credentialAnchor = JSON.stringify(["https://user:secret-token@github.com/o/r.git"])
    const a = createWorktreeCleaner({
      project: "engram",
      lockAnchor: credentialAnchor,
      canonicalDirectory: "/tmp/engram",
      policy: {},
      lockDirectory: harness.lockDir,
    })
    const b = createWorktreeCleaner({
      project: "engram",
      lockAnchor: credentialAnchor,
      canonicalDirectory: "/tmp/engram",
      policy: {},
      lockDirectory: harness.lockDir,
    })
    // Fixed prefix + hash only: no readable anchor (or credential) text.
    const basename = path.basename(a.lockPath)
    expect(basename).toMatch(/^worktree-cleanup-[0-9a-f]{16}\.lock$/)
    expect(basename).not.toContain("secret")
    expect(basename).not.toContain("user")
    // Same anchor -> same hash -> same lock file, so takeover still works.
    expect(a.lockPath).toBe(b.lockPath)
    a.dispose()
    b.dispose()
  })

  describe("scanSessionStores coordinated deletion", () => {
    const prefix = "store."
    const windowMs = 1000

    function fakeStorage(files: Map<string, unknown>, opts?: { getOverride?: (key: string) => Promise<unknown> }) {
      const removed: string[] = []
      return {
        removed,
        api: {
          scan: async (options: { prefix: string; after?: string; limit: number }) => ({
            entries: [...files.entries()]
              .filter(([key]) => key.startsWith(options.prefix))
              .map(([key, value]) => ({ key, value })),
          }),
          remove: async (key: string) => {
            removed.push(key)
            files.delete(key)
          },
          get: opts?.getOverride ?? (async (key: string) => files.get(key)),
        },
      }
    }

    test("a reused PID's current-generation key is not pruned; the dead generation's is", async () => {
      const now = Date.now()
      // PID 424242 was held by a dead instance (old generation, aged
      // entries) and is now reused by a live owner (new generation, fresh
      // entries). The old-generation key ages out and is pruned; the live
      // owner's key is retained.
      const deadGen = { ses_old: { directory: "/wt-old", updatedAtMs: now - 3 * windowMs, observedAtMs: now - 3 * windowMs } }
      const liveGen = { ses_new: { directory: "/wt-new", updatedAtMs: now - 10, observedAtMs: now - 10 } }
      const files = new Map<string, unknown>([
        [`${prefix}424242.gen-old.aaaa`, deadGen],
        [`${prefix}424242.gen-new.bbbb`, liveGen],
      ])
      const { removed, api } = fakeStorage(files)
      const stores = await scanSessionStores({
        prefix,
        ownPid: process.pid,
        now: () => now,
        recencyWindowMs: windowMs,
        graceMultiplier: 2,
        storage: api,
      })
      expect(stores).toHaveLength(2)
      expect(removed).toEqual([`${prefix}424242.gen-old.aaaa`])
      expect(files.has(`${prefix}424242.gen-new.bbbb`)).toBe(true)
    })

    test("a key whose fresh evidence landed after the scan snapshot is not deleted", async () => {
      const now = Date.now()
      const aged = { ses: { directory: "/wt", updatedAtMs: now - 3 * windowMs, observedAtMs: now - 3 * windowMs } }
      const fresh = { ses: { directory: "/wt", updatedAtMs: now - 5, observedAtMs: now - 5 } }
      const files = new Map<string, unknown>([[`${prefix}999005.gen.hash`, aged]])
      // The scan sees the AGED snapshot; between scan and deferred removal
      // the live owner persisted FRESH evidence — the re-read must skip the
      // deletion.
      const { removed, api } = fakeStorage(files, {
        getOverride: async () => fresh,
      })
      await scanSessionStores({
        prefix,
        ownPid: process.pid,
        now: () => now,
        recencyWindowMs: windowMs,
        graceMultiplier: 2,
        storage: api,
      })
      expect(removed).toEqual([])
    })

    test("a genuinely dead instance's key IS pruned after its entries age out", async () => {
      const now = Date.now()
      const aged = { ses: { directory: "/wt", updatedAtMs: now - 3 * windowMs, observedAtMs: now - 3 * windowMs } }
      const files = new Map<string, unknown>([[`${prefix}999006.gen.hash`, aged]])
      const { removed, api } = fakeStorage(files)
      await scanSessionStores({
        prefix,
        ownPid: process.pid,
        now: () => now,
        recencyWindowMs: windowMs,
        graceMultiplier: 2,
        storage: api,
      })
      expect(removed).toEqual([`${prefix}999006.gen.hash`])
    })
  })

  test("scanSessionStores retains fresh keys and prunes only provably-dead aged keys", async () => {
    const prefix = "store."
    const now = Date.now()
    const windowMs = 48 * 3600_000
    const fresh = { ses_a: { directory: "/wta", updatedAtMs: now - 1000, observedAtMs: now - 1000 } }
    const agedOut = { ses_b: { directory: "/wtb", updatedAtMs: now - windowMs - 1000, observedAtMs: now - windowMs - 1000 } }
    const deeplyAged = { ses_c: { directory: "/wtc", updatedAtMs: now - 3 * windowMs, observedAtMs: now - 3 * windowMs } }
    const files = new Map<string, unknown>([
      [`${prefix}999001.aaaa`, fresh],
      [`${prefix}999002.bbbb`, agedOut],
      [`${prefix}999003.cccc`, deeplyAged],
      // An ALIVE foreign PID (the test runner's parent): its keys are NEVER
      // pruned by the scan — a live owner's key can receive fresh writes
      // between the scan's read and the deferred remove, and deleting it
      // would destroy that fresh liveness evidence. Fully-aged live keys
      // linger at scan cost only; the owner removes its own store when its
      // pruned map becomes empty.
      [`${prefix}${process.ppid}.dddd`, fresh],
      [`${prefix}${process.ppid}.eeee`, deeplyAged],
      [`${prefix}${process.pid}.ffff`, fresh],
    ])
    const removed: string[] = []
    const storage = {
      scan: async (options: { prefix: string; after?: string; limit: number }) => ({
        entries: [...files.entries()]
          .filter(([key]) => key.startsWith(options.prefix))
          .map(([key, value]) => ({ key, value })),
      }),
      remove: async (key: string) => {
        removed.push(key)
      },
      get: async (key: string) => files.get(key),
    }
    const stores = await scanSessionStores({
      prefix,
      ownPid: process.pid,
      now: () => now,
      recencyWindowMs: windowMs,
      storage,
    })
    // All stores returned, including the dead-but-fresh instance's.
    expect(stores).toHaveLength(6)
    // Dead PID with fresh entries → retained (liveness evidence survives).
    // Dead PID with aged-out entries → pruned (unadoptable by merge).
    // Dead PID deeply aged → pruned. Alive foreign PID → never pruned by
    // the scan, regardless of entry age.
    expect(removed).toEqual([
      `${prefix}999002.bbbb`,
      `${prefix}999003.cccc`,
    ])
    expect(files.has(`${prefix}${process.ppid}.eeee`)).toBe(true)
  })

  test("a sibling generation's fresh write survives the scan (same-PID keys never pruned)", async () => {
    const prefix = "store."
    const now = Date.now()
    const windowMs = 1000
    // Our PID, a PREVIOUS generation with an aged SCAN SNAPSHOT. The
    // same-PID prune branch fails CLOSED without an isGenerationLive
    // callback: the key is never queued no matter how aged the re-read
    // looks; a sibling setup's fresh write landing after the re-read
    // therefore survives (pre-fix code queued and removed exactly this
    // key on the generation mismatch alone).
    const agedOldGen = { ses: { directory: "/wt", updatedAtMs: now - 3 * windowMs, observedAtMs: now - 3 * windowMs } }
    const freshOwnGen = { ses: { directory: "/wt2", updatedAtMs: now - 10, observedAtMs: now - 10 } }
    const files = new Map<string, unknown>([
      [`${prefix}${process.pid}.gen-old.hash1`, agedOldGen],
      [`${prefix}${process.pid}.gen-now.hash2`, freshOwnGen],
    ])
    const removed: string[] = []
    const storage = {
      scan: async (options: { prefix: string; after?: string; limit: number }) => ({
        entries: [...files.entries()]
          .filter(([key]) => key.startsWith(options.prefix))
          .map(([key, value]) => ({ key, value })),
      }),
      remove: async (key: string) => {
        removed.push(key)
        files.delete(key)
      },
      // The re-read sees the same AGED snapshot the scan did (the
      // coordinated-deletion re-read cannot distinguish this from a key
      // whose writer vanished microseconds ago).
      get: async (key: string) => files.get(key),
    }
    const stores = await scanSessionStores({
      prefix,
      ownPid: process.pid,
      ownGeneration: "gen-now",
      now: () => now,
      recencyWindowMs: windowMs,
      graceMultiplier: 2,
      storage,
      // NO isGenerationLive callback: without positive proof the generation
      // is dead, the branch fails closed — a mismatched generation alone
      // must never prune (the sibling's fresh write can race the remove).
    })
    expect(stores).toHaveLength(2)
    expect(removed).toEqual([])
    expect(files.has(`${prefix}${process.pid}.gen-old.hash1`)).toBe(true)
    expect(files.has(`${prefix}${process.pid}.gen-now.hash2`)).toBe(true)
  })

  test("a same-PID sibling setup's key is never pruned, even fully aged", async () => {    // Sibling setups in ONE process share the pid and the prefix but not
    // the generation: a different generation is NOT enough to prove death.
    const prefix = "store."
    const now = Date.now()
    const windowMs = 1000
    const agedSibling = { ses: { directory: "/wt", updatedAtMs: now - 3 * windowMs, observedAtMs: now - 3 * windowMs } }
    const files = new Map<string, unknown>([[`${prefix}${process.pid}.gen-sib.hash1`, agedSibling]])
    const removed: string[] = []
    const storage = {
      scan: async (options: { prefix: string; after?: string; limit: number }) => ({
        entries: [...files.entries()]
          .filter(([key]) => key.startsWith(options.prefix))
          .map(([key, value]) => ({ key, value })),
      }),
      remove: async (key: string) => {
        removed.push(key)
        files.delete(key)
      },
      get: async (key: string) => files.get(key),
    }
    const stores = await scanSessionStores({
      prefix,
      ownPid: process.pid,
      ownGeneration: "gen-now",
      now: () => now,
      recencyWindowMs: windowMs,
      storage,
      isGenerationLive: (generation) => generation === "gen-now" || generation === "gen-sib",
    })
    expect(stores).toHaveLength(1)
    expect(removed).toEqual([])
    // And without the callback the branch fails closed entirely.
    const stores2 = await scanSessionStores({
      prefix,
      ownPid: process.pid,
      ownGeneration: "gen-now",
      now: () => now,
      recencyWindowMs: windowMs,
      storage,
    })
    expect(stores2).toHaveLength(1)
    expect(removed).toEqual([])
  })

  test("a truncated same-PID key without a generation segment is never pruned", async () => {
    // Corrupted/truncated keys under the prefix (no <gen>.<hash> tail, or
    // an empty generation segment) carry no generation evidence: treating
    // absence as "different generation" would prune a key whose writer may
    // still be live — the well-formedness guard keeps them.
    const prefix = "store."
    const now = Date.now()
    const windowMs = 1000
    const aged = { ses: { directory: "/wt", updatedAtMs: now - 3 * windowMs, observedAtMs: now - 3 * windowMs } }
    const files = new Map<string, unknown>([
      [`${prefix}${process.pid}`, { ...aged }],
      [`${prefix}${process.pid}.`, { ...aged }],
    ])
    const removed: string[] = []
    const storage = {
      scan: async (options: { prefix: string; after?: string; limit: number }) => ({
        entries: [...files.entries()]
          .filter(([key]) => key.startsWith(options.prefix))
          .map(([key, value]) => ({ key, value })),
      }),
      remove: async (key: string) => {
        removed.push(key)
        files.delete(key)
      },
      get: async (key: string) => files.get(key),
    }
    await scanSessionStores({
      prefix,
      ownPid: process.pid,
      ownGeneration: "gen-now",
      now: () => now,
      recencyWindowMs: windowMs,
      storage,
      // Even WITH a callback reporting no live generation, a malformed key
      // has no generation to probe: it is retained.
      isGenerationLive: () => false,
    })
    expect(removed).toEqual([])
    expect(files.size).toBe(2)
  })

  test("scanSessionStores fails the refresh when the page cap truncates the scan", async () => {
    const prefix = "store."
    const logs: string[] = []
    let call = 0
    const storage = {
      scan: async (options: { prefix: string; after?: string; limit: number }) => {
        call += 1
        if (call <= 100) {
          return {
            entries: [{
              key: `${prefix}9999${call}.hash`,
              value: { ses: { directory: `/wt${call}`, updatedAtMs: Date.now(), observedAtMs: Date.now() } },
            }],
            next: `cursor-${call}`,
          }
        }
        return { entries: [] }
      },
      remove: async () => {},
      get: async () => undefined,
    }
    // A truncated scan is a FAILED refresh, not a partial success: a live
    // sibling session beyond the cursor would be invisible to the
    // liveness check, so removal must fail closed this pass.
    await expect(scanSessionStores({
      prefix,
      ownPid: process.pid,
      now: () => Date.now(),
      recencyWindowMs: 48 * 3600_000,
      storage,
      log: (message) => logs.push(message),
    })).rejects.toThrow("100-page cap")
    expect(logs.some((line) => line.includes("100-page cap"))).toBe(true)
  })

  test("a failed registry refresh is retried on the next evaluation", async () => {
    const dir = await harness.makeWorktree("386-refresh", "386-refresh-retry")
    const sha = run("git", ["rev-parse", "HEAD"], dir).trim()
    setGhState(["pr", "list", "--repo", "jordigilh/engram", "--head", "386-refresh-retry", "--state", "all", "--json", "state,headRefName,headRefOid", "--limit", "100"], JSON.stringify([{ state: "MERGED", headRefOid: sha }]))
    setGhState(["issue", "view", "386", "--repo", "jordigilh/engram", "--json", "state,number"], JSON.stringify({ state: "CLOSED", number: 386 }))
    let refreshCalls = 0
    let failNext = true
    const cleaner = harness.cleaner(
      { projects: ["engram"], apply: true },
      {
        refreshWorktrees: async () => {
          refreshCalls += 1
          if (failNext) {
            failNext = false
            throw new Error("refresh hiccup")
          }
        },
      },
    )
    await cleaner.evaluate("test-refresh-fail")
    // First evaluation: refresh failed after the removal; pending retry set.
    expect(refreshCalls).toBe(1)
    expect(harness.logs.some((line) => line.includes("refresh failed (will retry)"))).toBe(true)
    // Second evaluation makes no removals but must retry the refresh.
    await cleaner.evaluate("test-refresh-retry")
    cleaner.dispose()
    expect(refreshCalls).toBe(2)
  }, 30_000)

  test("a foreign entry re-initialized as same-repo mid-flight is kept at consume time", async () => {
    const foreign = path.join(harness.pool, "reinitialized")
    run("git", ["init", "-q", foreign], harness.root)
    run("git", ["config", "user.email", "t@t"], foreign)
    run("git", ["config", "user.name", "t"], foreign)
    await writeFile(path.join(foreign, "app.txt"), "app\n")
    run("git", ["add", "."], foreign)
    run("git", ["commit", "-qm", "app"], foreign)
    let consumeProbes = 0
    // A same-repo worktree reports the CANONICAL common dir (absolute) for
    // `git rev-parse --git-common-dir`; simulate that at consume time.
    const canonicalCommon = path.resolve(
      harness.canonical,
      run("git", ["rev-parse", "--git-common-dir"], harness.canonical).trim(),
    )
    const cleaner = harness.cleaner(
      { projects: ["engram"], apply: true, removeForeignRepositories: true },
      {
        runGit: async (args, cwd) => {
          if (args[0] === "rev-parse" && args[1] === "--git-common-dir" && cwd === foreign) {
            consumeProbes += 1
            if (consumeProbes > 1) {
              return { ok: true, stdout: canonicalCommon, stderr: "" }
            }
          }
          return execGit(args, cwd ?? harness.canonical)
        },
      },
    )
    await cleaner.evaluate("test-foreign-reinit")
    cleaner.dispose()
    expect(await pathExists(foreign)).toBe(true)
  })

  test("a live session appearing during confirmation keeps the worktree", async () => {
    const dir = await harness.makeWorktree("387-late-session", "387-late-session")
    const sha = run("git", ["rev-parse", "HEAD"], dir).trim()
    setGhState(["pr", "list", "--repo", "jordigilh/engram", "--head", "387-late-session", "--state", "all", "--json", "state,headRefName,headRefOid", "--limit", "100"], JSON.stringify([{ state: "MERGED", headRefOid: sha }]))
    setGhState(["issue", "view", "387", "--repo", "jordigilh/engram", "--json", "state,number"], JSON.stringify({ state: "CLOSED", number: 387 }))
    let cleanerRef: ReturnType<typeof createWorktreeCleaner> | undefined
    let headCalls = 0
    harness.sessionInfos.set("ses_late", { directory: dir, updatedAtMs: Date.now() })
    const cleaner = harness.cleaner(
      { projects: ["engram"], apply: true },
      {
        runGh: async (args) => {
          // The decision pass and the consume-time re-verification each
          // read liveness BEFORE their gh calls; the live session is
          // observed during the SECOND (re-verify) gh call, so only the
          // final removal boundary can catch it.
          if (args.includes("--head") && args.includes("387-late-session")) {
            headCalls += 1
            if (headCalls === 2) {
              await cleanerRef?.observeSession("ses_late")
            }
          }
          return harness.runGh(args)
        },
      },
    )
    cleanerRef = cleaner
    await cleaner.evaluate("test-late-session")
    cleaner.dispose()
    expect(await pathExists(dir)).toBe(true)
    expect(harness.logs.some((line) => line.includes("live session appeared during confirmation"))).toBe(true)
  })

  test("a session observed during the removal-cleanliness check blocks the removal", async () => {
    // The cleanliness operation (git status + cache deletion) is another
    // await window AFTER the final liveness boundary; a session landing
    // there must block the removal (the post-cleanliness recheck).
    const dir = await harness.makeWorktree("399-midclean", "399-mid-cleanliness-session")
    const sha = run("git", ["rev-parse", "HEAD"], dir).trim()
    // Non-ignored plugin-owned cache dirt forces the cleanliness operation
    // to run its cache-deletion path (the longest await window).
    await mkdir(path.join(dir, ".zvec-grep"), { recursive: true })
    await writeFile(path.join(dir, ".zvec-grep", "manifest.json"), "{}\n")
    setGhState(["pr", "list", "--repo", "jordigilh/engram", "--head", "399-mid-cleanliness-session", "--state", "all", "--json", "state,headRefName,headRefOid", "--limit", "100"], JSON.stringify([{ state: "MERGED", headRefOid: sha }]))
    setGhState(["issue", "view", "399", "--repo", "jordigilh/engram", "--json", "state,number"], JSON.stringify({ state: "CLOSED", number: 399 }))
    let cleanerRef: ReturnType<typeof createWorktreeCleaner> | undefined
    let cleanStatusCalls = 0
    harness.sessionInfos.set("ses_midclean", { directory: dir, updatedAtMs: Date.now() })
    const cleaner = harness.cleaner(
      { projects: ["engram"], apply: true },
      {
        runGit: async (args, cwd) => {
          // The 6-arg status form is isRemovalClean's; gitIsDirty's carries
          // environment exclusions. Call #1 is the report-only
          // (cleanCaches=false) check inside confirmation; #2/#3 are the
          // final (cleanCaches=true) operation — observe the live session
          // there, AFTER the final liveness boundary.
          if (args[0] === "status" && args.length === 6 && cwd === dir) {
            cleanStatusCalls += 1
            if (cleanStatusCalls >= 2) {
              await cleanerRef?.observeSession("ses_midclean", { immediate: true })
            }
          }
          return execGit(args, cwd ?? harness.canonical)
        },
      },
    )
    cleanerRef = cleaner
    await cleaner.evaluate("test-mid-cleanliness")
    cleaner.dispose()
    expect(await pathExists(dir)).toBe(true)
    expect(
      harness.logs.some((line) =>
        line.includes("a live session appeared during the removal-cleanliness check"),
      ),
    ).toBe(true)
  }, 30_000)

  test("a session-store refresh failure after the cleanliness check keeps the worktree", async () => {
    // The post-cleanliness recheck must fail CLOSED: a sibling's persisted
    // observation landing during the cleanliness window is invisible when
    // the recheck merge fails, so nothing is destroyed on stale evidence —
    // exactly like the removal-boundary merge.
    const dir = await harness.makeWorktree("400-mergefail", "400-recheck-merge-failure")
    const sha = run("git", ["rev-parse", "HEAD"], dir).trim()
    setGhState(["pr", "list", "--repo", "jordigilh/engram", "--head", "400-recheck-merge-failure", "--state", "all", "--json", "state,headRefName,headRefOid", "--limit", "100"], JSON.stringify([{ state: "MERGED", headRefOid: sha }]))
    setGhState(["issue", "view", "400", "--repo", "jordigilh/engram", "--json", "state,number"], JSON.stringify({ state: "CLOSED", number: 400 }))
    let inFinalCleanliness = false
    let cleanStatusCalls = 0
    const cleaner = harness.cleaner(
      { projects: ["engram"], apply: true },
      {
        // The recheck merge (inside the final cleanliness operation, the
        // second 6-arg status call) throws; every earlier merge succeeds.
        loadSessionStores: async () => {
          if (inFinalCleanliness) throw new Error("storage unavailable")
          return []
        },
        runGit: async (args, cwd) => {
          if (args[0] === "status" && args.length === 6 && cwd === dir) {
            cleanStatusCalls += 1
            if (cleanStatusCalls >= 2) inFinalCleanliness = true
          }
          return execGit(args, cwd ?? harness.canonical)
        },
      },
    )
    await cleaner.evaluate("test-recheck-merge-failure")
    cleaner.dispose()
    expect(await pathExists(dir)).toBe(true)
    expect(
      harness.logs.some((line) =>
        line.includes("session-store refresh failed after the removal-cleanliness check"),
      ),
    ).toBe(true)
  }, 30_000)

  test("disposal during the removal-cleanliness window aborts the removal", async () => {
    const dir = await harness.makeWorktree("401-dispose-tail", "401-dispose-tail-window")
    const sha = run("git", ["rev-parse", "HEAD"], dir).trim()
    setGhState(["pr", "list", "--repo", "jordigilh/engram", "--head", "401-dispose-tail-window", "--state", "all", "--json", "state,headRefName,headRefOid", "--limit", "100"], JSON.stringify([{ state: "MERGED", headRefOid: sha }]))
    setGhState(["issue", "view", "401", "--repo", "jordigilh/engram", "--json", "state,number"], JSON.stringify({ state: "CLOSED", number: 401 }))
    let cleanerRef: ReturnType<typeof createWorktreeCleaner> | undefined
    let cleanStatusCalls = 0
    let injectedAtFinalCleanliness = false
    const cleaner = harness.cleaner(
      { projects: ["engram"], apply: true },
      {
        runGit: async (args, cwd) => {
          // The 6-arg status form is isRemovalClean's; gitIsDirty's carries
          // environment exclusions. Call #1 is the report-only
          // (cleanCaches=false) check inside confirmation; #2/#3 are the
          // FINAL (cleanCaches=true) cleanliness operation. Dispose only
          // at #2 so the abort can only come from a guard INSIDE or AFTER
          // the final cleanliness operation (disposing at #1 would pass
          // even with the post-cleanliness guard absent).
          if (args[0] === "status" && args.length === 6 && cwd === dir) {
            cleanStatusCalls += 1
            if (cleanStatusCalls === 2) {
              injectedAtFinalCleanliness = true
              cleanerRef?.dispose()
            }
          }
          return execGit(args, cwd ?? harness.canonical)
        },
      },
    )
    cleanerRef = cleaner
    await cleaner.evaluate("test-dispose-tail")
    // The intended injection point was reached (guards the hook against
    // silently never firing).
    expect(injectedAtFinalCleanliness).toBe(true)
    expect(await pathExists(dir)).toBe(true)
    expect(harness.logs.some((line) => line.includes(`removed worktree ${dir}`))).toBe(false)
  }, 30_000)

  test("dispose awaits an in-flight evaluation before resolving", async () => {
    const dir = await harness.makeWorktree("402-dispose-wait", "402-dispose-waits-for-evaluate")
    const sha = run("git", ["rev-parse", "HEAD"], dir).trim()
    setGhState(["pr", "list", "--repo", "jordigilh/engram", "--head", "402-dispose-waits-for-evaluate", "--state", "all", "--json", "state,headRefName,headRefOid", "--limit", "100"], JSON.stringify([{ state: "MERGED", headRefOid: sha }]))
    setGhState(["issue", "view", "402", "--repo", "jordigilh/engram", "--json", "state,number"], JSON.stringify({ state: "CLOSED", number: 402 }))
    let hooked = false
    let releaseEvaluation: () => void = () => {}
    const gate = new Promise<void>((resolve) => {
      releaseEvaluation = resolve
    })
    let signalEntered: () => void = () => {}
    const entered = new Promise<void>((resolve) => {
      signalEntered = resolve
    })
    const cleaner = harness.cleaner(
      { projects: ["engram"], apply: false },
      {
        runGh: async (args) => {
          if (!hooked && args.includes("402-dispose-waits-for-evaluate")) {
            hooked = true
            signalEntered()
            // Hold the evaluation mid-decision while dispose is called from
            // OUTSIDE (teardown semantics, not the self-dispose path).
            await gate
          }
          return harness.runGh(args)
        },
      },
    )
    const order: string[] = []
    const evaluation = cleaner.evaluate("test-dispose-wait")
    void evaluation.then(() => order.push("evaluation-done"))
    await entered
    const disposePromise = cleaner.dispose()
    void disposePromise.then(() => order.push("dispose-done"))
    releaseEvaluation()
    await Promise.all([evaluation, disposePromise])
    // dispose resolves only after the evaluation it owns has unwound; the
    // pre-fix dispose resolved immediately while the evaluation was still
    // mid-flight.
    expect(order.indexOf("evaluation-done")).toBeLessThan(order.indexOf("dispose-done"))
    expect(await pathExists(dir)).toBe(true)
  }, 30_000)

  test("a session persisted during the lock heartbeat blocks the removal", async () => {
    // The heartbeat's refreshLockMtime awaits are the LAST window before
    // the destructive action; a sibling's persist landing there is
    // invisible to every earlier gate. The post-heartbeat boundary re-merges
    // and re-reads liveness (merge #4; pre-fix there is no #4, the persist
    // is invisible, and the removal proceeds).
    const dir = await harness.makeWorktree("406-heartbeat", "406-heartbeat-session")
    const sha = run("git", ["rev-parse", "HEAD"], dir).trim()
    setGhState(["pr", "list", "--repo", "jordigilh/engram", "--head", "406-heartbeat-session", "--state", "all", "--json", "state,headRefName,headRefOid", "--limit", "100"], JSON.stringify([{ state: "MERGED", headRefOid: sha }]))
    setGhState(["issue", "view", "406", "--repo", "jordigilh/engram", "--json", "state,number"], JSON.stringify({ state: "CLOSED", number: 406 }))
    let mergeCalls = 0
    let injectedAtHeartbeatBoundary = false
    const cleaner = harness.cleaner(
      { projects: ["engram"], apply: true },
      {
        loadSessionStores: async () => {
          mergeCalls += 1
          if (mergeCalls === 4) {
            // The sibling's persist, materialized at the first read after
            // the heartbeat: fresh liveness evidence for THIS candidate.
            injectedAtHeartbeatBoundary = true
            return [{ ses_hb: { directory: dir, updatedAtMs: Date.now(), observedAtMs: Date.now() } }]
          }
          return harness.storedSessions ? [harness.storedSessions as Record<string, never>] : []
        },
      },
    )
    await cleaner.evaluate("test-heartbeat-session")
    cleaner.dispose()
    expect(injectedAtHeartbeatBoundary).toBe(true)
    expect(mergeCalls).toBe(4)
    expect(await pathExists(dir)).toBe(true)
    expect(
      harness.logs.some((line) => line.includes("a live session appeared during the lock heartbeat")),
    ).toBe(true)
  }, 30_000)

  test("disposal during the lock heartbeat aborts the removal", async () => {
    const dir = await harness.makeWorktree("407-hb-dispose", "407-heartbeat-dispose")
    const sha = run("git", ["rev-parse", "HEAD"], dir).trim()
    setGhState(["pr", "list", "--repo", "jordigilh/engram", "--head", "407-heartbeat-dispose", "--state", "all", "--json", "state,headRefName,headRefOid", "--limit", "100"], JSON.stringify([{ state: "MERGED", headRefOid: sha }]))
    setGhState(["issue", "view", "407", "--repo", "jordigilh/engram", "--json", "state,number"], JSON.stringify({ state: "CLOSED", number: 407 }))
    let cleanerRef: ReturnType<typeof createWorktreeCleaner> | undefined
    let mergeCalls = 0
    let injectedAtHeartbeatBoundary = false
    const cleaner = harness.cleaner(
      { projects: ["engram"], apply: true },
      {
        loadSessionStores: async () => {
          mergeCalls += 1
          if (mergeCalls === 4) {
            // Disposal lands after the heartbeat's file I/O awaits, past
            // every pre-existing disposed check; only the post-heartbeat
            // re-check can abort the removal.
            injectedAtHeartbeatBoundary = true
            cleanerRef?.dispose()
          }
          return harness.storedSessions ? [harness.storedSessions as Record<string, never>] : []
        },
      },
    )
    cleanerRef = cleaner
    await cleaner.evaluate("test-heartbeat-dispose")
    expect(injectedAtHeartbeatBoundary).toBe(true)
    expect(await pathExists(dir)).toBe(true)
    expect(harness.logs.some((line) => line.includes(`removed worktree ${dir}`))).toBe(false)
  }, 30_000)

  test("a colliding anchor basename does not strand the tombstone as a fake old-form holder", async () => {
    // Anchor "worktree-cleanup" (the basename fallback): the old-form
    // filename EQUALS the new tombstone path. A release that left OUR OWN
    // tombstone behind must be adopted by the generations core, not probed
    // as a live old-form holder (pre-fix: every subsequent evaluation
    // backs off forever with "legacy-form lock held by live pid").
    const dir = await harness.makeWorktree("405-collide", "405-anchor-collision")
    const sha = run("git", ["rev-parse", "HEAD"], dir).trim()
    const prArgs = ["pr", "list", "--repo", "jordigilh/engram", "--head", "405-anchor-collision", "--state", "all", "--json", "state,headRefName,headRefOid", "--limit", "100"]
    const issueArgs = ["issue", "view", "405", "--repo", "jordigilh/engram", "--json", "state,number"]
    // Both evaluations see MERGED/CLOSED; evaluation 1 is kept by planted
    // NON-TOOL dirt (the gh facts cache would otherwise serve evaluation
    // 1's verdict to evaluation 2).
    setGhState(prArgs, JSON.stringify([{ state: "MERGED", headRefOid: sha }]))
    setGhState(issueArgs, JSON.stringify({ state: "CLOSED", number: 405 }))
    await writeFile(path.join(dir, "user-work.txt"), "uncommitted user work\n")
    let stashedTombstone: string | undefined
    const cleaner = harness.cleaner(
      { projects: ["engram"], apply: true },
      {
        lockAnchor: "worktree-cleanup",
        runGit: async (args, cwd) => {
          // The worktree enumeration runs while the lock is HELD: capture
          // the live tombstone content (our full record incl. the secret
          // nonce) at the colliding path.
          if (stashedTombstone === undefined && args[0] === "worktree" && args[1] === "list") {
            stashedTombstone = await readFile(cleaner.lockPath, "utf8").catch(() => undefined)
          }
          return execGit(args, cwd ?? harness.canonical)
        },
      },
    )
    await cleaner.evaluate("test-collide-1")
    expect(stashedTombstone).toBeDefined()
    // The user's dirt is resolved; a release whose tombstone removal failed
    // leaves OUR OWN record (pid+start+nonce) standing at the colliding
    // path.
    await rm(path.join(dir, "user-work.txt"), { force: true })
    await writeFile(cleaner.lockPath, stashedTombstone!)
    // Evaluation 2: the leftover tombstone must be adopted, not probed as a
    // live old-form holder.
    await cleaner.evaluate("test-collide-2")
    cleaner.dispose()
    expect(harness.logs.some((line) => line.includes("legacy-form lock held by live pid"))).toBe(false)
    // The generations core adopted our own tombstone and the removal
    // proceeded (pre-fix: the probe backs off forever, dir kept).
    expect(await pathExists(dir)).toBe(false)
  }, 30_000)

  test("a retained foreign claim is recovered, not deleted as debris", async () => {
    // captureSweepStale retains a FOREIGN record under an own-pid claim
    // when its restoration fails. The next acquisition's debris sweep must
    // recover it to the base path (the generations core then defers to the
    // foreign tombstone holder) instead of deleting a live contender's
    // record.
    const dir = await harness.makeWorktree("408-claim", "408-retained-claim")
    const sha = run("git", ["rev-parse", "HEAD"], dir).trim()
    setGhState(["pr", "list", "--repo", "jordigilh/engram", "--head", "408-retained-claim", "--state", "all", "--json", "state,headRefName,headRefOid", "--limit", "100"], JSON.stringify([{ state: "MERGED", headRefOid: sha }]))
    setGhState(["issue", "view", "408", "--repo", "jordigilh/engram", "--json", "state,number"], JSON.stringify({ state: "CLOSED", number: 408 }))
    // A LIVE foreign pid with a MATCHING start time: the recovered
    // tombstone must make the acquire back off (a dead pid or a start
    // mismatch would be legitimately stealable).
    const { spawn, execFileSync: ps } = await import("node:child_process")
    const foreignPid = spawn("sleep", ["60"], { stdio: "ignore" }).pid
    const foreignStart = ps("ps", ["-o", "lstart=", "-p", String(foreignPid)], { encoding: "utf8" }).trim()
    const foreignRecord = `${JSON.stringify({ pid: foreignPid, startedAt: foreignStart })}\n`
    try {
      const cleaner = harness.cleaner({ projects: ["engram"], apply: true })
      const claimPath = `${cleaner.lockPath}.stale-${process.pid}`
      await writeFile(claimPath, foreignRecord)
      await cleaner.evaluate("test-retained-claim")
      cleaner.dispose()
      // The foreign record was RECOVERED to the tombstone path (the
      // evaluation deferred to it — the worktree is kept) — not destroyed.
      expect(await pathExists(claimPath)).toBe(false)
      const recovered = await readFile(cleaner.lockPath, "utf8").catch(() => undefined)
      expect(recovered).toBe(foreignRecord)
      expect(await pathExists(dir)).toBe(true)
      await rm(cleaner.lockPath, { force: true })
    } finally {
      try {
        process.kill(foreignPid, "SIGKILL")
      } catch {
        /* already gone */
      }
    }
  }, 30_000)

  test("a queued trigger does not run a second evaluation inside the minimum interval", async () => {
    const dir = await harness.makeWorktree("403-interval", "403-interval-recheck")
    const sha = run("git", ["rev-parse", "HEAD"], dir).trim()
    setGhState(["pr", "list", "--repo", "jordigilh/engram", "--head", "403-interval-recheck", "--state", "all", "--json", "state,headRefName,headRefOid", "--limit", "100"], JSON.stringify([{ state: "MERGED", headRefOid: sha }]))
    setGhState(["issue", "view", "403", "--repo", "jordigilh/engram", "--json", "state,number"], JSON.stringify({ state: "CLOSED", number: 403 }))
    let cleanerRef: ReturnType<typeof createWorktreeCleaner> | undefined
    let listCalls = 0
    let second: Promise<void> | undefined
    const cleaner = harness.cleaner(
      { projects: ["engram"], apply: false },
      {
        minEvaluationIntervalMs: 10_000,
        runGit: async (args, cwd) => {
          if (args[0] === "worktree" && args[1] === "list" && cwd === harness.canonical) {
            listCalls += 1
            if (listCalls === 1) {
              // Fire the second trigger mid-viability, BEFORE the first
              // evaluation stamps the interval marker: its pre-check passes
              // against the stale marker and it queues on the instance
              // mutex. The post-lock interval re-check must skip it
              // instead of running a full duplicate evaluation
              // (observable as a second worktree-list enumeration).
              second = cleanerRef?.evaluate("second-trigger")
            }
          }
          return execGit(args, cwd ?? harness.canonical)
        },
      },
    )
    cleanerRef = cleaner
    await cleaner.evaluate("first-trigger")
    await second
    cleaner.dispose()
    expect(listCalls).toBe(1)
  }, 30_000)

  test("session.moved bypasses the per-session throttle and updates the directory", async () => {
    const clock = Date.now()
    const cleaner = harness.cleaner(
      { projects: ["engram"], apply: true },
      { now: () => clock },
    )
    const stored = () => harness.storedSessions as Record<string, { directory: string }>
    // First observation at the OLD directory (persisted immediately: the
    // debounce window is empty on a fresh cleaner).
    harness.sessionInfos.set("ses_move", { directory: "/wt/old-location", updatedAtMs: clock })
    await cleaner.observeSession("ses_move")
    expect(stored()["ses_move"]?.directory).toBe("/wt/old-location")
    // Control: a plain high-frequency event INSIDE the throttle window is
    // swallowed — the index keeps the old directory.
    harness.sessionInfos.set("ses_move", { directory: "/wt/other", updatedAtMs: clock })
    await cleaner.observeSession("ses_move")
    expect(stored()["ses_move"]?.directory).toBe("/wt/old-location")
    // The session moves: the wiring passes immediate for session.moved, so
    // a swallowed event can never leave the index at the OLD directory and
    // strip the destination's liveness protection.
    harness.sessionInfos.set("ses_move", { directory: "/wt/new-location", updatedAtMs: clock })
    await cleaner.observeSession("ses_move", { immediate: true })
    cleaner.dispose()
    // The stored map (what the evaluator would merge) shows the DESTINATION.
    expect(stored()["ses_move"]?.directory).toBe("/wt/new-location")
  }, 30_000)

  test("a sibling instance's mid-confirmation observation keeps the worktree", async () => {
    const dir = await harness.makeWorktree("389-sibling", "389-sibling-observation")
    const sha = run("git", ["rev-parse", "HEAD"], dir).trim()
    setGhState(["pr", "list", "--repo", "jordigilh/engram", "--head", "389-sibling-observation", "--state", "all", "--json", "state,headRefName,headRefOid", "--limit", "100"], JSON.stringify([{ state: "MERGED", headRefOid: sha }]))
    setGhState(["issue", "view", "389", "--repo", "jordigilh/engram", "--json", "state,number"], JSON.stringify({ state: "CLOSED", number: 389 }))
    // The sibling instance's store gains a live session during the
    // confirmation phase; the evaluator must adopt it at the final boundary.
    let headCalls = 0
    const cleaner = harness.cleaner(
      { projects: ["engram"], apply: true },
      {
        runGh: async (args) => {
          if (args.includes("--head") && args.includes("389-sibling-observation")) {
            headCalls += 1
            if (headCalls === 2) {
              harness.storedSessions = {
                ses_sibling: {
                  directory: dir,
                  updatedAtMs: Date.now(),
                  observedAtMs: Date.now(),
                },
              }
            }
          }
          return harness.runGh(args)
        },
      },
    )
    await cleaner.evaluate("test-sibling-observation")
    cleaner.dispose()
    expect(await pathExists(dir)).toBe(true)
    expect(harness.logs.some((line) => line.includes("live session appeared during confirmation"))).toBe(true)
  })

  test("a non-GitHub origin keeps every candidate and logs the slug failure", async () => {
    run("git", ["remote", "set-url", "origin", "https://gitlab.com/jordigilh/engram.git"], harness.canonical)
    const dir = await harness.makeWorktree("388-gitlab", "388-non-github-origin")
    const cleaner = harness.cleaner({ projects: ["engram"], apply: true })
    await cleaner.evaluate("test-non-github-origin")
    cleaner.dispose()
    expect(await pathExists(dir)).toBe(true)
    expect(harness.logs.some((line) => line.includes("cannot resolve a GitHub repository slug"))).toBe(true)
    run("git", ["remote", "set-url", "origin", "https://github.com/jordigilh/engram.git"], harness.canonical)
  })

  test("apply: a modified TRACKED file under a cache path is user data and keeps the worktree", async () => {
    const dir = await harness.makeWorktree("394-tracked", "394-tracked-cache-file")
    const sha = run("git", ["rev-parse", "HEAD"], dir).trim()
    // A tracked file under .serena (committed memories) with uncommitted
    // modifications: the cache deletion must not destroy user work.
    await mkdir(path.join(dir, ".serena"), { recursive: true })
    await writeFile(path.join(dir, ".serena", "memories.md"), "committed\n")
    run("git", ["add", ".serena"], dir)
    run("git", ["commit", "-qm", "track serena memories"], dir)
    await writeFile(path.join(dir, ".serena", "memories.md"), "UNCOMMITTED USER WORK\n")
    const sha2 = run("git", ["rev-parse", "HEAD"], dir).trim()
    setGhState(["pr", "list", "--repo", "jordigilh/engram", "--head", "394-tracked-cache-file", "--state", "all", "--json", "state,headRefName,headRefOid", "--limit", "100"], JSON.stringify([{ state: "MERGED", headRefOid: sha2 }]))
    setGhState(["issue", "view", "394", "--repo", "jordigilh/engram", "--json", "state,number"], JSON.stringify({ state: "CLOSED", number: 394 }))
    void sha
    const cleaner = harness.cleaner({ projects: ["engram"], apply: true })
    await cleaner.evaluate("test-tracked-cache-file")
    cleaner.dispose()
    // The uncommitted modification survives.
    expect(await pathExists(path.join(dir, ".serena", "memories.md"))).toBe(true)
    const content = await (await import("node:fs/promises")).readFile(path.join(dir, ".serena", "memories.md"), "utf8")
    expect(content).toContain("UNCOMMITTED USER WORK")
  })

  test("lock: refuses to steal from a live PID with matching start time", async () => {
    const dir = await harness.makeWorktree("372-lock", "372-lock-live")
    const sha = run("git", ["rev-parse", "HEAD"], dir).trim()
    setGhState(["pr", "list", "--repo", "jordigilh/engram", "--head", "372-lock-live", "--state", "all", "--json", "state,headRefName,headRefOid", "--limit", "100"], JSON.stringify([{ state: "MERGED", headRefOid: sha }]))
    setGhState(["issue", "view", "372", "--repo", "jordigilh/engram", "--json", "state,number"], JSON.stringify({ state: "CLOSED", number: 372 }))
    const cleaner = harness.cleaner({ projects: ["engram"], apply: true })
    const lockPath = cleaner.lockPath
    const { execFileSync: ps } = await import("node:child_process")
    const startedAt = ps("ps", ["-o", "lstart=", "-p", String(process.pid)], { encoding: "utf8" }).trim()
    await writeFile(lockPath, `${JSON.stringify({ pid: process.pid, startedAt })}\n`)
    const old = new Date(Date.now() - 3600_000)
    await utimes(lockPath, old, old)
    await cleaner.evaluate("test-lock-live")
    cleaner.dispose()
    expect(await pathExists(dir)).toBe(true)
    expect(harness.logs.some((line) => line.includes("would") === false && line.includes("removed worktree"))).toBe(false)
    // Lock remains for the still-live holder.
    expect(await pathExists(lockPath)).toBe(true)
    await rm(lockPath, { force: true })
  })

  test("lock: a failed ps probe never steals from a live PID", async () => {
    const cleaner = harness.cleaner(
      { projects: ["engram"], apply: false },
      {
        runPs: async () => ({ ok: false, stdout: "", stderr: "ps unavailable" }),
      },
    )
    const lockPath = cleaner.lockPath
    await writeFile(lockPath, `${JSON.stringify({ pid: process.pid, startedAt: "whatever" })}\n`)
    const old = new Date(Date.now() - 3600_000)
    await utimes(lockPath, old, old)
    await cleaner.evaluate("test-ps-failure")
    cleaner.dispose()
    // Unknown start time means no positive evidence of PID reuse: the lock
    // is kept and nothing is stolen.
    expect(await pathExists(lockPath)).toBe(true)
    expect(harness.logs.some((line) => line.includes("stole stale lock"))).toBe(false)
    expect(harness.logs.some((line) => line.includes("lock held by live pid"))).toBe(true)
  })

  test("legacy-form lock: the reconstructed filename is pinned to revision 49df4b9's construction", async () => {
    // A literal expected filename: if the helper's sanitize regex, anchor
    // cap, or hash cap ever drifts, this build silently stops finding a
    // live old-form holder's lock — coordination fails OPEN in the
    // dangerous direction, so the contract is pinned byte-for-byte.
    expect(legacyLockFilename("engram")).toBe("engram-450dcf23e621ff10.lock")
    // Long/odd anchors sanitize to the bounded prefix with the same hash:
    expect(legacyLockFilename("https://github.com/jordigilh/engram.git")).toBe(
      "https---github-com-jordigilh-engram-git-dc38b4060447ff58.lock",
    )
  })

  test("legacy-form lock: a live old-form holder blocks the evaluation", async () => {
    // The pre-generations filename form (<sanitized-anchor>-<hash>.lock)
    // cannot see the new tombstone; the NEW build defers to its holder.
    const dir = await harness.makeWorktree("397-oldform", "397-old-form-holder")
    const sha = run("git", ["rev-parse", "HEAD"], dir).trim()
    setGhState(["pr", "list", "--repo", "jordigilh/engram", "--head", "397-old-form-holder", "--state", "all", "--json", "state,headRefName,headRefOid", "--limit", "100"], JSON.stringify([{ state: "MERGED", headRefOid: sha }]))
    setGhState(["issue", "view", "397", "--repo", "jordigilh/engram", "--json", "state,number"], JSON.stringify({ state: "CLOSED", number: 397 }))
    const cleaner = harness.cleaner({ projects: ["engram"], apply: true })
    const oldFormPath = path.join(
      harness.lockDir,
      legacyLockFilename("engram"),
    )
    const { execFileSync: ps } = await import("node:child_process")
    const startedAt = ps("ps", ["-o", "lstart=", "-p", String(process.pid)], { encoding: "utf8" }).trim()
    await writeFile(oldFormPath, `${JSON.stringify({ pid: process.pid, startedAt })}\n`)
    await cleaner.evaluate("test-old-form-live")
    cleaner.dispose()
    expect(await pathExists(dir)).toBe(true)
    expect(
      harness.logs.some((line) => line.includes("legacy-form lock held by live pid")),
    ).toBe(true)
    // The old-form holder's lock was never touched.
    expect(await pathExists(oldFormPath)).toBe(true)
    await rm(oldFormPath, { force: true })
  }, 30_000)

  test("legacy-form lock: a stale dead holder is capture-swept and the evaluation proceeds", async () => {
    const dir = await harness.makeWorktree("398-oldform", "398-old-form-stale")
    const sha = run("git", ["rev-parse", "HEAD"], dir).trim()
    setGhState(["pr", "list", "--repo", "jordigilh/engram", "--head", "398-old-form-stale", "--state", "all", "--json", "state,headRefName,headRefOid", "--limit", "100"], JSON.stringify([{ state: "MERGED", headRefOid: sha }]))
    setGhState(["issue", "view", "398", "--repo", "jordigilh/engram", "--json", "state,number"], JSON.stringify({ state: "CLOSED", number: 398 }))
    const cleaner = harness.cleaner({ projects: ["engram"], apply: true })
    const oldFormPath = path.join(
      harness.lockDir,
      legacyLockFilename("engram"),
    )
    await writeFile(oldFormPath, `${JSON.stringify({ pid: 999999, startedAt: "dead holder" })}\n`)
    const old = new Date(Date.now() - 3600_000)
    await utimes(oldFormPath, old, old)
    await cleaner.evaluate("test-old-form-stale")
    cleaner.dispose()
    // The stale old-form lock was swept and the removal proceeded.
    expect(await pathExists(oldFormPath)).toBe(false)
    expect(await pathExists(dir)).toBe(false)
  }, 30_000)

  test("lock: steals from a dead PID and proceeds", async () => {
    const dir = await harness.makeWorktree("373-lock", "373-lock-dead")
    const sha = run("git", ["rev-parse", "HEAD"], dir).trim()
    setGhState(["pr", "list", "--repo", "jordigilh/engram", "--head", "373-lock-dead", "--state", "all", "--json", "state,headRefName,headRefOid", "--limit", "100"], JSON.stringify([{ state: "MERGED", headRefOid: sha }]))
    setGhState(["issue", "view", "373", "--repo", "jordigilh/engram", "--json", "state,number"], JSON.stringify({ state: "CLOSED", number: 373 }))
    const cleaner = harness.cleaner({ projects: ["engram"], apply: true })
    const lockPath = cleaner.lockPath
    await writeFile(lockPath, `${JSON.stringify({ pid: 999999, startedAt: "whenever" })}\n`)
    const old = new Date(Date.now() - 3600_000)
    await utimes(lockPath, old, old)
    await cleaner.evaluate("test-lock-dead")
    cleaner.dispose()
    expect(await pathExists(dir)).toBe(false)
  })

  test("lock: steals on start-time mismatch (PID reuse)", async () => {
    const cleaner = harness.cleaner({ projects: ["engram"], apply: false })
    const lockPath = cleaner.lockPath
    await writeFile(lockPath, `${JSON.stringify({ pid: process.pid, startedAt: "bogus old start" })}\n`)
    const old = new Date(Date.now() - 3600_000)
    await utimes(lockPath, old, old)
    await cleaner.evaluate("test-lock-reuse")
    cleaner.dispose()
    expect(harness.logs.some((line) => line.includes("stole stale lock"))).toBe(true)
  })
})
