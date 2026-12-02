import { afterEach, describe, expect, test } from "bun:test"
import { mkdtemp, readdir, readFile, rm, stat, utimes, writeFile } from "node:fs/promises"
import { join } from "node:path"
import { tmpdir } from "node:os"
import { appendRotatedJsonl } from "./log-rotation"

const directories: string[] = []

async function tempDir(): Promise<string> {
  const directory = await mkdtemp(join(tmpdir(), "engram-log-rotation-"))
  directories.push(directory)
  return directory
}

afterEach(async () => {
  await Promise.all(directories.splice(0).map((directory) => rm(directory, { recursive: true, force: true })))
})

async function records(path: string): Promise<unknown[]> {
  const directory = join(path, "..")
  const base = path.split("/").pop() as string
  const names = await readdir(directory)
  const family = names
    .filter((name) => name === base || name.startsWith(`${base}.`))
    .sort((left, right) => (left === base ? 1 : right === base ? -1 : left.localeCompare(right)))
  const output: unknown[] = []
  for (const name of family) {
    const text = await readFile(join(directory, name), "utf-8")
    for (const line of text.split("\n")) {
      if (line) output.push(JSON.parse(line))
    }
  }
  return output
}

describe("bounded JSONL rotation", () => {
  test("creates a private file and directory with one complete record", async () => {
    const directory = await tempDir()
    const path = join(directory, "logs", "opencode-nudges.jsonl")

    await appendRotatedJsonl(path, JSON.stringify({ n: 1 }))

    expect((await stat(path)).mode & 0o777).toBe(0o600)
    expect((await stat(join(directory, "logs"))).mode & 0o777).toBe(0o700)
    expect(await records(path)).toEqual([{ n: 1 }])
  })

  test("a lock left by a dead process is recovered", async () => {
    const directory = await tempDir()
    const path = join(directory, "calls.jsonl")
    await writeFile(`${path}.lock`, "99999999")

    await appendRotatedJsonl(path, '{"n":1}', { now: new Date("2026-01-01T00:00:00Z") })

    expect(await records(path)).toEqual([{ n: 1 }])
  })

  test("two processes serialize rotation without losing or corrupting lines", async () => {
    const directory = await tempDir()
    const path = join(directory, "nudges.jsonl")
    const modulePath = join(import.meta.dir, "log-rotation.ts")
    const script = (worker: number): string => `
      import { appendRotatedJsonl } from ${JSON.stringify(modulePath)}
      for (let index = 0; index < 150; index++) {
        await appendRotatedJsonl(${JSON.stringify(path)}, JSON.stringify({ worker: ${worker}, index, pad: "x".repeat(20) }), { maxFamilyBytes: 5000, retentionDays: 30 })
      }
    `
    const children = [0, 1].map((worker) =>
      Bun.spawn([process.execPath, "-e", script(worker)], { stdout: "ignore", stderr: "inherit" }),
    )
    const exits = await Promise.all(children.map((child) => child.exited))
    expect(exits).toEqual([0, 0])

    const retained = (await records(path)) as Array<{ worker: number; index: number }>
    expect(retained.length).toBeGreaterThan(0)
    expect(new Set(retained.map((entry) => `${entry.worker}:${entry.index}`)).size).toBe(retained.length)
  }, 20_000)

  test("a symlinked log path is refused", async () => {
    const directory = await tempDir()
    const target = join(directory, "target.jsonl")
    const link = join(directory, "calls.jsonl")
    await writeFile(target, "")
    const { symlink } = await import("node:fs/promises")
    await symlink(target, link)

    await expect(appendRotatedJsonl(link, "{}")).rejects.toThrow("symlinked log family")
    expect(await readFile(target, "utf-8")).toBe("")
  })

  test("a torn final line is repaired before the next append", async () => {
    const directory = await tempDir()
    const path = join(directory, "calls.jsonl")
    await writeFile(path, '{"n":1}\n{"n":2,"partial":"half')

    await appendRotatedJsonl(path, '{"n":3}', { now: new Date("2026-01-01T00:00:00Z") })

    expect(await records(path)).toEqual([{ n: 1 }, { n: 3 }])
  })

  test("rotation preserves whole JSONL records within the size cap", async () => {
    const directory = await tempDir()
    const path = join(directory, "calls.jsonl")
    const expected: unknown[] = []
    const start = new Date("2026-01-01T00:00:00Z")

    for (let index = 0; index < 300; index++) {
      const entry = { n: index, pad: "x".repeat(20) }
      expected.push(entry)
      await appendRotatedJsonl(path, JSON.stringify(entry), {
        maxFamilyBytes: 600,
        retentionDays: 30,
        now: new Date(start.getTime() + index * 60_000),
      })
    }

    const names = await readdir(directory)
    expect(names.length).toBeGreaterThan(1)
    let total = 0
    for (const name of names) total += (await stat(join(directory, name))).size
    expect(total).toBeLessThanOrEqual(600)
    const retained = (await records(path)) as Array<{ n: number }>
    expect(retained.length).toBeGreaterThan(0)
    expect(retained).toEqual(expected.slice(expected.length - retained.length) as never)
  })

  test("archives older than retention are removed", async () => {
    const directory = await tempDir()
    const path = join(directory, "calls.jsonl")
    await writeFile(`${path}.20250101T000000Z`, '{"old":true}\n')
    await writeFile(`${path}.20260101T000000Z`, '{"fresh":true}\n')

    await appendRotatedJsonl(path, '{"n":1}', {
      retentionDays: 30,
      now: new Date("2026-01-15T00:00:00Z"),
    })

    const names = await readdir(directory)
    expect(names).not.toContain("calls.jsonl.20250101T000000Z")
    expect(names).toContain("calls.jsonl.20260101T000000Z")
  })

  test("an idle active file is dropped once it is older than retention", async () => {
    const directory = await tempDir()
    const path = join(directory, "calls.jsonl")
    await writeFile(path, '{"old":true}\n')
    const now = new Date("2026-02-01T00:00:00Z")
    const stale = new Date(now.getTime() - 31 * 24 * 60 * 60 * 1000)
    await utimes(path, stale, stale)

    await appendRotatedJsonl(path, '{"n":1}', { retentionDays: 30, now })

    expect(await records(path)).toEqual([{ n: 1 }])
  })

  test("a sparse active file drops records past the age bound by record time", async () => {
    const directory = await tempDir()
    const path = join(directory, "calls.jsonl")
    const now = new Date("2026-03-01T00:00:00Z")
    const old = new Date(now.getTime() - 45 * 24 * 60 * 60 * 1000).toISOString()
    const recent = new Date(now.getTime() - 2 * 24 * 60 * 60 * 1000).toISOString()
    await writeFile(path, `${JSON.stringify({ ts: old, n: 0 })}\n${JSON.stringify({ ts: recent, n: 1 })}\n`)

    await appendRotatedJsonl(path, JSON.stringify({ ts: now.toISOString(), n: 2 }), {
      retentionDays: 30,
      now,
    })

    expect(await records(path)).toEqual([
      { ts: recent, n: 1 },
      { ts: now.toISOString(), n: 2 },
    ])
  })

  test("an active file whose records all expired is replaced by the new record", async () => {
    const directory = await tempDir()
    const path = join(directory, "calls.jsonl")
    const now = new Date("2026-03-01T00:00:00Z")
    const old = new Date(now.getTime() - 45 * 24 * 60 * 60 * 1000).toISOString()
    await writeFile(path, `${JSON.stringify({ ts: old, n: 0 })}\n`)

    await appendRotatedJsonl(path, JSON.stringify({ ts: now.toISOString(), n: 1 }), {
      retentionDays: 30,
      now,
    })

    expect(await records(path)).toEqual([{ ts: now.toISOString(), n: 1 }])
  })

  test("same-second rotations get a disambiguating suffix", async () => {
    const directory = await tempDir()
    const path = join(directory, "calls.jsonl")
    const now = new Date("2026-01-01T00:00:00Z")

    for (let index = 0; index < 600; index++) {
      await appendRotatedJsonl(path, JSON.stringify({ n: index, pad: "xxxxx" }), {
        maxFamilyBytes: 10_000,
        retentionDays: 3650,
        now,
      })
    }

    const names = await readdir(directory)
    expect(names.some((name) => name.startsWith("calls.jsonl.20260101T000000Z-"))).toBe(true)
    const retained = (await records(path)) as Array<{ n: number }>
    expect(retained.at(-1)?.n).toBe(599)
    expect(retained.every((entry, index) => index === 0 || entry.n === retained[index - 1].n + 1)).toBe(true)
  })

  test("a single oversized record is written whole and may prune on the next append", async () => {
    const directory = await tempDir()
    const path = join(directory, "calls.jsonl")
    const entry = { payload: "x".repeat(200) }
    const now = new Date("2026-01-01T00:00:00Z")

    await appendRotatedJsonl(path, JSON.stringify(entry), { maxFamilyBytes: 20, now })

    expect(await records(path)).toEqual([entry])
    expect((await stat(path)).size).toBeGreaterThan(20)

    await appendRotatedJsonl(path, JSON.stringify({ n: 2 }), { maxFamilyBytes: 20, now })
    expect(await records(path)).toEqual([{ n: 2 }])
  })

  test("concurrent appends are serialized without losing lines", async () => {
    const directory = await tempDir()
    const path = join(directory, "calls.jsonl")

    await Promise.all(
      Array.from({ length: 50 }, (_, index) =>
        appendRotatedJsonl(path, JSON.stringify({ index }), { maxFamilyBytes: 10_000 }),
      ),
    )

    const retained = (await records(path)) as Array<{ index: number }>
    expect(retained.length).toBe(50)
    expect(new Set(retained.map((entry) => entry.index)).size).toBe(50)
  })

  test("invalid policy bounds are rejected", async () => {
    const directory = await tempDir()
    const path = join(directory, "calls.jsonl")
    await expect(appendRotatedJsonl(path, "{}", { maxFamilyBytes: 0 })).rejects.toThrow(
      "maxFamilyBytes must be positive",
    )
    await expect(appendRotatedJsonl(path, "{}", { retentionDays: 0 })).rejects.toThrow(
      "retentionDays must be positive",
    )
  })
})
