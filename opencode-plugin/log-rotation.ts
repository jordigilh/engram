// Bounded, whole-line JSONL rotation for the plugin's steering-metric log.
// Mirrors src/engram/pipeline/log_rotation.py so every gateway-owned JSONL
// family shares the same 300 MiB / 30 day policy and archive naming.
import {
  appendFile,
  chmod,
  lstat,
  mkdir,
  open,
  readFile,
  readdir,
  rename,
  stat,
  unlink,
  writeFile,
} from "node:fs/promises"
import type { FileHandle } from "node:fs/promises"
import { basename, dirname, join } from "node:path"

export const DEFAULT_LOG_MAX_FAMILY_BYTES = 300 * 1024 * 1024
export const DEFAULT_LOG_RETENTION_DAYS = 30

export interface LogRotationPolicy {
  maxFamilyBytes?: number
  retentionDays?: number
  /** Injected clock for deterministic retention tests. */
  now?: Date
}

interface FamilyFile {
  path: string
  size: number
  timestamp: number
  generation: number
}

const ARCHIVE_SUFFIX = /^(\d{8}T\d{6}Z)(?:-(\d+))?$/
const queues = new Map<string, Promise<void>>()

function utcParts(now: Date): string {
  const pad = (value: number): string => String(value).padStart(2, "0")
  return (
    `${now.getUTCFullYear()}${pad(now.getUTCMonth() + 1)}${pad(now.getUTCDate())}` +
    `T${pad(now.getUTCHours())}${pad(now.getUTCMinutes())}${pad(now.getUTCSeconds())}Z`
  )
}

function parseStamp(stamp: string): number | null {
  const match = /^(\d{4})(\d{2})(\d{2})T(\d{2})(\d{2})(\d{2})Z$/.exec(stamp)
  if (!match) return null
  return Date.UTC(
    Number(match[1]),
    Number(match[2]) - 1,
    Number(match[3]),
    Number(match[4]),
    Number(match[5]),
    Number(match[6]),
  )
}

async function exists(path: string): Promise<boolean> {
  try {
    await stat(path)
    return true
  } catch {
    return false
  }
}

async function familyFiles(file: string): Promise<FamilyFile[]> {
  const dir = dirname(file)
  const base = basename(file)
  let names: string[]
  try {
    names = await readdir(dir)
  } catch {
    return []
  }
  const files: FamilyFile[] = []
  for (const name of names) {
    if (!name.startsWith(`${base}.`)) continue
    const path = join(dir, name)
    try {
      const info = await stat(path)
      if (!info.isFile()) continue
      const suffix = name.slice(base.length + 1)
      const match = ARCHIVE_SUFFIX.exec(suffix)
      if (!match) continue
      files.push({
        path,
        size: info.size,
        timestamp: parseStamp(match[1]) ?? info.mtimeMs,
        generation: Number(match[2] ?? 0),
      })
    } catch {
      continue
    }
  }
  return files
}

async function nextArchivePath(file: string, now: Date): Promise<string> {
  const stamp = utcParts(now)
  const generations = (await familyFiles(file))
    .filter((archive) => utcParts(new Date(archive.timestamp)) === stamp)
    .map((archive) => archive.generation)
  const generation = Math.max(-1, ...generations) + 1
  return generation === 0 ? `${file}.${stamp}` : `${file}.${stamp}-${generation}`
}

async function secureFile(path: string): Promise<void> {
  try {
    await chmod(path, 0o600)
  } catch {
    /* best effort, matching the Python writer */
  }
}

async function familySize(file: string, archives: FamilyFile[]): Promise<number> {
  let total = archives.reduce((sum, item) => sum + item.size, 0)
  try {
    total += (await stat(file)).size
  } catch {
    /* active file does not exist yet */
  }
  return total
}

async function rotate(file: string, now: Date): Promise<boolean> {
  try {
    const info = await stat(file)
    if (info.size === 0) return false
  } catch {
    return false
  }
  const archive = await nextArchivePath(file, now)
  try {
    await rename(file, archive)
  } catch (error) {
    // Another process may have rotated or removed it after our stat.
    if ((error as NodeJS.ErrnoException).code === "ENOENT") return false
    throw error
  }
  await secureFile(archive)
  return true
}

function sleep(milliseconds: number): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, milliseconds))
}

function processIsAlive(pid: number): boolean {
  if (!Number.isInteger(pid) || pid < 1) return false
  try {
    process.kill(pid, 0)
    return true
  } catch (error) {
    return (error as NodeJS.ErrnoException).code === "EPERM"
  }
}

async function acquireFileLock(file: string): Promise<() => Promise<void>> {
  const lockPath = `${file}.lock`
  for (let attempt = 0; attempt < 500; attempt++) {
    try {
      const handle = await open(lockPath, "wx", 0o600)
      let owned: { ino: number; dev: number }
      try {
        await handle.writeFile(String(process.pid), "utf-8")
        owned = await handle.stat()
      } catch (error) {
        await handle.close().catch(() => {})
        await unlink(lockPath).catch(() => {})
        throw error
      }
      return async () => {
        await handle.close().catch(() => {})
        try {
          const current = await lstat(lockPath)
          // Only remove the exact lock inode we created; never delete a
          // successor's lock after a stale-lock recovery race.
          if (current.ino === owned.ino && current.dev === owned.dev) await unlink(lockPath)
        } catch {
          /* already released */
        }
      }
    } catch (error) {
      if ((error as NodeJS.ErrnoException).code !== "EEXIST") throw error
      try {
        const raw = (await readFile(lockPath, "utf-8")).trim()
        if (raw) {
          if (!processIsAlive(Number(raw))) await unlink(lockPath).catch(() => {})
        } else {
          // A crash between exclusive create and pid write: only recover
          // after the stale window, never during the tiny write window.
          const info = await stat(lockPath)
          if (Date.now() - info.mtimeMs > 120_000) await unlink(lockPath).catch(() => {})
        }
      } catch {
        /* the holder released it between open and read */
      }
      await sleep(10)
    }
  }
  throw new Error(`timed out acquiring log lock for ${file}`)
}

function parseRecordTime(value: unknown): number | null {
  if (typeof value !== "string" || !value.trim()) return null
  const text = value.trim().endsWith("Z") ? `${value.trim().slice(0, -1)}+00:00` : value.trim()
  const parsed = Date.parse(text)
  return Number.isNaN(parsed) ? null : parsed
}

function recordTime(value: unknown): number | null {
  if (!value || typeof value !== "object") return null
  const entry = value as Record<string, unknown>
  for (const key of ["ts", "timestamp", "date"]) {
    const parsed = parseRecordTime(entry[key])
    if (parsed !== null) return parsed
  }
  return null
}

async function dropExpiredRecords(file: string, cutoff: number): Promise<void> {
  let text: string
  try {
    text = await readFile(file, "utf-8")
  } catch {
    return
  }
  const kept: string[] = []
  for (const line of text.split("\n")) {
    if (!line) continue
    let parsed: unknown = null
    try {
      parsed = JSON.parse(line)
    } catch {
      /* keep unparseable lines rather than lose evidence */
    }
    const timestamp = recordTime(parsed)
    if (timestamp !== null && timestamp < cutoff) continue
    kept.push(line)
  }
  const temporary = `${file}.compact-tmp`
  if (kept.length === 0) {
    try {
      await unlink(file)
    } catch {
      /* already gone */
    }
    return
  }
  try {
    // A crashed compaction may have left a stale temp file behind.
    await unlink(temporary).catch(() => {})
    await writeFile(temporary, `${kept.join("\n")}\n`, { encoding: "utf-8", mode: 0o600 })
    await rename(temporary, file)
  } catch (error) {
    await unlink(temporary).catch(() => {})
    throw error
  }
  await secureFile(file)
}

async function firstRecordTime(file: string): Promise<number | null> {
  let handle: FileHandle | undefined
  try {
    handle = await open(file, "r")
    const buffer = Buffer.alloc(8192)
    const { bytesRead } = await handle.read(buffer, 0, buffer.length, 0)
    const first = buffer.subarray(0, bytesRead).toString("utf-8").split("\n").find((line) => line.length > 0)
    if (!first) return null
    return recordTime(JSON.parse(first))
  } catch {
    return null
  } finally {
    await handle?.close().catch(() => {})
  }
}

async function repairTornTail(file: string): Promise<void> {
  let size = 0
  try {
    size = (await stat(file)).size
  } catch {
    return
  }
  if (size === 0) return
  const handle = await open(file, "r+")
  try {
    const last = Buffer.alloc(1)
    await handle.read(last, 0, 1, size - 1)
    if (last[0] === 0x0a) return
    const window = Buffer.alloc(8192)
    let position = size
    let keep = 0
    while (position > 0) {
      const start = Math.max(0, position - window.length)
      const length = position - start
      const { bytesRead } = await handle.read(window, 0, length, start)
      const index = window.subarray(0, bytesRead).lastIndexOf(0x0a)
      if (index >= 0) {
        keep = start + index + 1
        break
      }
      position = start
    }
    await handle.truncate(keep)
  } finally {
    await handle.close().catch(() => {})
  }
}

async function pruneExpired(file: string, retentionDays: number, now: Date): Promise<void> {
  const cutoff = now.getTime() - retentionDays * 24 * 60 * 60 * 1000
  try {
    const info = await stat(file)
    // An idle active file not written for the whole window holds only
    // records older than the window (the same rule as the Python writer).
    if (info.mtimeMs < cutoff) {
      await unlink(file)
    } else {
      const oldest = await firstRecordTime(file)
      if (oldest !== null && oldest < cutoff) await dropExpiredRecords(file, cutoff)
    }
  } catch {
    /* no active file */
  }
  for (const archive of await familyFiles(file)) {
    const oldest = await firstRecordTime(archive.path)
    if (oldest !== null) {
      if (oldest < cutoff) await dropExpiredRecords(archive.path, cutoff)
    } else if (archive.timestamp < cutoff) {
      try {
        await unlink(archive.path)
      } catch {
        /* a concurrent cleanup already removed it */
      }
    }
  }
}

async function makeRoom(file: string, maxBytes: number, now: Date, incoming: number): Promise<void> {
  const activeCeiling = Math.max(1, Math.floor(maxBytes / 2))
  for (;;) {
    const archives = await familyFiles(file)
    let activeSize = 0
    try {
      activeSize = (await stat(file)).size
    } catch {
      /* active file does not exist yet */
    }
    // Rotate before the active file consumes the whole budget, so archives
    // can coexist instead of one full active flushing history every time.
    if (activeSize > 0 && activeSize + incoming > activeCeiling) {
      if (!(await rotate(file, now))) return
      continue
    }
    if ((await familySize(file, archives)) + incoming <= maxBytes) return
    if (archives.length === 0) return
    archives.sort(
      (left, right) =>
        left.timestamp - right.timestamp ||
        left.generation - right.generation ||
        left.path.localeCompare(right.path),
    )
    let removed = false
    for (const archive of archives) {
      try {
        await unlink(archive.path)
        removed = true
        break
      } catch {
        // Try the next-oldest archive; one undeletable file must not disable
        // pruning for the whole family.
        continue
      }
    }
    if (!removed) {
      // Persistent failures cannot be fixed by retrying; stop instead of
      // spinning while holding the lock. The cap may be briefly exceeded.
      return
    }
  }
}

async function assertNotSymlink(file: string): Promise<void> {
  try {
    if ((await lstat(file)).isSymbolicLink()) {
      throw new Error("refusing to write a symlinked log family")
    }
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === "ENOENT") return
    throw error
  }
}

async function appendUnderPolicy(file: string, line: string, policy: LogRotationPolicy): Promise<void> {
  await assertNotSymlink(file)
  const now = policy.now ?? new Date()
  const maxBytes = policy.maxFamilyBytes ?? DEFAULT_LOG_MAX_FAMILY_BYTES
  const retentionDays = policy.retentionDays ?? DEFAULT_LOG_RETENTION_DAYS
  if (maxBytes < 1) throw new Error("maxFamilyBytes must be positive")
  if (retentionDays < 1) throw new Error("retentionDays must be positive")
  const directory = dirname(file)
  const directoryExisted = await exists(directory)
  await mkdir(directory, { recursive: true, mode: 0o700 })
  if (!directoryExisted) {
    try {
      await chmod(directory, 0o700)
    } catch {
      /* best effort, matching the Python writer */
    }
  }
  const payload = line.endsWith("\n") ? line : `${line}\n`
  const incoming = Buffer.byteLength(payload, "utf-8")
  const release = await acquireFileLock(file)
  try {
    await assertNotSymlink(file)
    await repairTornTail(file)
    await pruneExpired(file, retentionDays, now)
    await makeRoom(file, maxBytes, now, incoming)
    await appendFile(file, payload, { encoding: "utf-8", mode: 0o600 })
    await secureFile(file)
  } finally {
    await release()
  }
}

/** Serialize writers per file inside this process and append one full line. */
export function appendRotatedJsonl(file: string, line: string, policy: LogRotationPolicy = {}): Promise<void> {
  const previous = queues.get(file) ?? Promise.resolve()
  const next = previous
    .catch(() => {})
    .then(() => appendUnderPolicy(file, line, policy))
  queues.set(file, next)
  return next.finally(() => {
    if (queues.get(file) === next) queues.delete(file)
  })
}
