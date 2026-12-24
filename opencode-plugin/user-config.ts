import { readFile } from "node:fs/promises"
import { homedir } from "node:os"
import * as path from "node:path"
import type { EngramPluginOptions, EngramRepositoryMappings, RepositoryIdentityOptions } from "./identity"
import type { WorktreeIndexPolicy } from "./worktree-index"
import type { WorktreeCleanupPolicy } from "./worktree-cleanup"
import { MIN_EVALUATION_INTERVAL_MINUTES } from "./worktree-cleanup"
import type { PluginArtifactExpectation, PluginArtifactSource } from "./build-info"

export const DEFAULT_ENGRAM_PLUGIN_CONFIG = ".engram/opencode.json"

export class EngramConfigValidationError extends Error {
  constructor(message: string) {
    super(message)
    this.name = "EngramConfigValidationError"
  }
}

type JsonObject = Record<string, unknown>

function isObject(value: unknown): value is JsonObject {
  return Boolean(value) && typeof value === "object" && !Array.isArray(value)
}

function validateStringArray(value: unknown, label: string): string[] {
  if (!Array.isArray(value) || !value.every((item) => typeof item === "string" && item.trim())) {
    throw new EngramConfigValidationError(`${label} must be an array of non-empty strings`)
  }
  return value.map((item) => item.trim())
}

function validateAbsoluteRoots(value: unknown, label: string): string[] {
  const roots = validateStringArray(value, label)
  if (!roots.every((root) => path.isAbsolute(root))) {
    throw new EngramConfigValidationError(`${label} must contain only absolute paths`)
  }
  return roots
}

function validateStringRecord(value: unknown, label: string): Record<string, string> {
  if (!isObject(value)) throw new EngramConfigValidationError(`${label} must be an object`)
  const result = Object.create(null) as Record<string, string>
  for (const [key, item] of Object.entries(value)) {
    if (!key.trim() || typeof item !== "string" || !item.trim()) {
      throw new EngramConfigValidationError(`${label} must map non-empty names to non-empty strings`)
    }
    result[key.trim()] = item.trim()
  }
  return result
}

function validateRepositoryIdentity(value: unknown, label: string): RepositoryIdentityOptions {
  if (!isObject(value)) throw new EngramConfigValidationError(`${label} must be an object`)
  const validated = { ...value } as RepositoryIdentityOptions
  for (const key of ["project", "family"] as const) {
    if (value[key] !== undefined && (typeof value[key] !== "string" || !value[key].trim())) {
      throw new EngramConfigValidationError(`${label}.${key} must be a non-empty string`)
    }
    if (typeof value[key] === "string") validated[key] = value[key].trim()
  }
  if (value.branchRoutes !== undefined) {
    validated.branchRoutes = validateStringRecord(value.branchRoutes, `${label}.branchRoutes`)
  }
  return validated
}

function validateRepositoryMappings(value: unknown, label: string): EngramRepositoryMappings {
  if (!isObject(value)) throw new EngramConfigValidationError(`${label} must be an object`)
  const validated = { ...value } as EngramRepositoryMappings
  for (const key of ["directories", "remotes"] as const) {
    if (value[key] === undefined) continue
    if (!isObject(value[key])) throw new EngramConfigValidationError(`${label}.${key} must be an object`)
    const mappings = Object.create(null) as Record<string, RepositoryIdentityOptions>
    for (const [name, options] of Object.entries(value[key])) {
      if (!name.trim()) throw new EngramConfigValidationError(`${label}.${key} contains an empty repository name`)
      mappings[name.trim()] = validateRepositoryIdentity(options, `${label}.${key}.${name}`)
    }
    validated[key] = mappings
  }
  return validated
}

function validatePluginArtifact(value: unknown, label: string): PluginArtifactExpectation {
  if (!isObject(value)) throw new EngramConfigValidationError(`${label} must be an object`)
  const validated = { ...value } as PluginArtifactExpectation
  for (const key of ["package", "version", "revision"] as const) {
    if (value[key] !== undefined && (typeof value[key] !== "string" || !value[key].trim())) {
      throw new EngramConfigValidationError(`${label}.${key} must be a non-empty string`)
    }
    if (typeof value[key] === "string") validated[key] = value[key].trim()
  }
  if (value.source !== undefined && value.source !== "github-release" && value.source !== "local-checkout") {
    throw new EngramConfigValidationError(`${label}.source must be github-release or local-checkout`)
  }
  if (typeof value.source === "string") validated.source = value.source as PluginArtifactSource
  if (!validated.package && !validated.version) {
    throw new EngramConfigValidationError(`${label} must specify package or version`)
  }
  return validated
}

/** Validate the untyped JSON policy before it reaches path/indexer code. */
export function validateWorktreeIndexPolicy(
  value: unknown,
  label = "worktreeIndex",
): WorktreeIndexPolicy | undefined {
  if (value === undefined) return undefined
  if (!isObject(value)) throw new EngramConfigValidationError(`${label} must be an object`)

  const validated = { ...value } as WorktreeIndexPolicy

  if (value.enabled !== undefined && typeof value.enabled !== "boolean") {
    throw new EngramConfigValidationError(`${label}.enabled must be a boolean`)
  }
  if (value.gateSessions !== undefined && typeof value.gateSessions !== "boolean") {
    throw new EngramConfigValidationError(`${label}.gateSessions must be a boolean`)
  }
  if (value.projects !== undefined) {
    validated.projects = validateStringArray(value.projects, `${label}.projects`)
  }
  for (const key of ["mcpUrl", "embedding"] as const) {
    if (value[key] !== undefined && (typeof value[key] !== "string" || !value[key].trim())) {
      throw new EngramConfigValidationError(`${label}.${key} must be a non-empty string`)
    }
    if (typeof value[key] === "string") validated[key] = value[key].trim()
  }
  for (const key of ["allowedRoots", "aggregateRoots"] as const) {
    if (value[key] !== undefined) validated[key] = validateAbsoluteRoots(value[key], `${label}.${key}`)
  }

  if (value.familyRoots !== undefined) {
    if (!isObject(value.familyRoots)) throw new EngramConfigValidationError(`${label}.familyRoots must be an object`)
    const familyRoots = Object.create(null) as Record<string, string[]>
    for (const [family, roots] of Object.entries(value.familyRoots)) {
      if (!family.trim()) throw new EngramConfigValidationError(`${label}.familyRoots contains an empty family name`)
      const normalizedFamily = family.trim()
      if (Object.prototype.hasOwnProperty.call(familyRoots, normalizedFamily)) {
        throw new EngramConfigValidationError(`${label}.familyRoots contains duplicate family name ${normalizedFamily}`)
      }
      familyRoots[normalizedFamily] = validateAbsoluteRoots(
        roots,
        `${label}.familyRoots.${family}`,
      )
    }
    validated.familyRoots = familyRoots
  }

  return validated
}

// Every policy key this validator admits; the known-key loop and the
// operative-key guard below both derive from it so the lists can never
// drift apart.
const WORKTREE_CLEANUP_POLICY_KEYS = [
  "enabled",
  "apply",
  "removeForeignRepositories",
  "projects",
  "poolDirectories",
  "recentSessionWindowHours",
  "reconcileIntervalMinutes",
  "trashRetentionDays",
] as const satisfies { [K in keyof WorktreeCleanupPolicy]: K }[keyof WorktreeCleanupPolicy][]

// Operative policy keys that only take effect behind an opt-in surface
// (`enabled: true` or a non-empty `projects` list — shouldCleanupWorktrees
// mirrors this): every admitted key except the opt-in surfaces themselves.
// Single source for both the inert-config guard's condition and its error
// message so the two can never drift apart either.
const WORKTREE_CLEANUP_OPERATIVE_KEYS = WORKTREE_CLEANUP_POLICY_KEYS.filter(
  (key) => key !== "enabled" && key !== "projects",
)

/**
 * Validate the cleanup policy before it reaches the evaluator (#356).
 * The inert-config guard lives in the MERGED policy (mergeEngramOptions),
 * not here: an operative key and its opt-in surface may live in different
 * config sources (file fragment + explicit plugin options), so rejecting
 * a fragment in isolation would abort load for a functional split-source
 * configuration.
 */
export function validateWorktreeCleanupPolicy(
  value: unknown,
  label = "worktreeCleanup",
): WorktreeCleanupPolicy | undefined {
  if (value === undefined) return undefined
  if (!isObject(value)) throw new EngramConfigValidationError(`${label} must be an object`)

  const validated = { ...value } as WorktreeCleanupPolicy

  for (const key of ["enabled", "apply", "removeForeignRepositories"] as const) {
    if (value[key] !== undefined && typeof value[key] !== "boolean") {
      throw new EngramConfigValidationError(`${label}.${key} must be a boolean`)
    }
  }
  if (value.projects !== undefined) {
    validated.projects = validateStringArray(value.projects, `${label}.projects`)
  }
  if (value.poolDirectories !== undefined) {
    validated.poolDirectories = validateAbsoluteRoots(value.poolDirectories, `${label}.poolDirectories`)
  }
  for (const key of [
    "recentSessionWindowHours",
    "reconcileIntervalMinutes",
    "trashRetentionDays",
  ] as const) {
    if (value[key] === undefined) continue
    const duration = value[key]
    if (typeof duration !== "number" || !Number.isFinite(duration) || duration <= 0) {
      throw new EngramConfigValidationError(`${label}.${key} must be a positive number`)
    }
    if (key === "reconcileIntervalMinutes" && duration < MIN_EVALUATION_INTERVAL_MINUTES) {
      throw new EngramConfigValidationError(
        `${label}.reconcileIntervalMinutes must be at least ${MIN_EVALUATION_INTERVAL_MINUTES} ` +
          `(the evaluation floor)`,
      )
    }
  }
  // Build the validated object explicitly so unknown keys never leak into
  // the policy.
  const known: WorktreeCleanupPolicy = {}
  for (const key of WORKTREE_CLEANUP_POLICY_KEYS) {
    if (validated[key] !== undefined) known[key] = validated[key]
  }
  return known
}

/**
 * Surface the silently-inert merged cleanup policy at load time: the
 * evaluator requires an opt-in surface (`enabled: true` or a non-empty
 * `projects` list — shouldCleanupWorktrees mirrors this), so a MERGED
 * policy that carries operative keys without one would never run.
 * `enabled: false` is an EXPLICIT opt-out and stays silent; only the
 * ambiguous absent-enabled case is rejected. Runs on the merged policy
 * (mergeEngramOptions) so split-source configurations that combine an
 * operative-key fragment with an explicit opt-in merge cleanly.
 */
export function assertWorktreeCleanupOptIn(
  policy: WorktreeCleanupPolicy | undefined,
  label = "worktreeCleanup",
): void {
  if (!policy) return
  const optedIn = policy.enabled === true || (policy.projects?.length ?? 0) > 0
  const carriesOperativeKeys = WORKTREE_CLEANUP_OPERATIVE_KEYS.some(
    (key) => policy[key] !== undefined,
  )
  if (carriesOperativeKeys && !optedIn && policy.enabled === undefined) {
    const present = WORKTREE_CLEANUP_OPERATIVE_KEYS.filter((key) => policy[key] !== undefined)
    throw new EngramConfigValidationError(
      `${label} sets an operative key (${present.join("/")}) ` +
        `but no opt-in surface: set ${label}.enabled to true, or list at least one ` +
        `project in ${label}.projects, or set ${label}.enabled to false to explicitly ` +
        `disable (evaluated on the deployment config combined with plugin options)`,
    )
  }
}

export function validateEngramOptions(value: unknown, label: string): Partial<EngramPluginOptions> {
  if (!isObject(value)) throw new EngramConfigValidationError(`${label} must be an object`)
  const validated = { ...value } as Partial<EngramPluginOptions>
  for (const key of ["project", "family", "gatewayUrl"] as const) {
    if (value[key] !== undefined && (typeof value[key] !== "string" || !value[key].trim())) {
      throw new EngramConfigValidationError(`${label}.${key} must be a non-empty string`)
    }
    if (typeof value[key] === "string") validated[key] = value[key].trim()
  }
  if (value.workspaceRouting !== undefined && typeof value.workspaceRouting !== "boolean") {
    throw new EngramConfigValidationError(`${label}.workspaceRouting must be a boolean`)
  }
  if (typeof value.workspaceRouting === "boolean") validated.workspaceRouting = value.workspaceRouting
  if (value.branchRoutes !== undefined) {
    validated.branchRoutes = validateStringRecord(value.branchRoutes, `${label}.branchRoutes`)
  }
  if (value.repositories !== undefined) {
    validated.repositories = validateRepositoryMappings(value.repositories, `${label}.repositories`)
  }
  if (value.pluginArtifact !== undefined) {
    validated.pluginArtifact = validatePluginArtifact(value.pluginArtifact, `${label}.pluginArtifact`)
  }
  const worktreeIndex = validateWorktreeIndexPolicy(value.worktreeIndex, `${label}.worktreeIndex`)
  if (worktreeIndex !== undefined) validated.worktreeIndex = worktreeIndex
  const worktreeCleanup = validateWorktreeCleanupPolicy(value.worktreeCleanup, `${label}.worktreeCleanup`)
  if (worktreeCleanup !== undefined) validated.worktreeCleanup = worktreeCleanup
  return validated
}

/** Resolve the deployment-local plugin configuration path. */
export function resolveEngramConfigPath(): string {
  const configured = process.env["ENGRAM_OPENCODE_CONFIG"]?.trim()
  if (configured) return path.resolve(configured.replace(/^~(?=\/|$)/, homedir()))
  return path.join(process.env["HOME"] || homedir(), DEFAULT_ENGRAM_PLUGIN_CONFIG)
}

/** Read the optional deployment-local plugin configuration. */
export async function readEngramConfig(configPath = resolveEngramConfigPath()): Promise<Partial<EngramPluginOptions>> {
  let raw: string
  try {
    raw = await readFile(configPath, "utf8")
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === "ENOENT") return {}
    throw error
  }

  let parsed: unknown
  try {
    parsed = JSON.parse(raw)
  } catch (error) {
    const message = error instanceof Error ? error.message : String(error)
    throw new Error(`invalid Engram plugin config ${configPath}: ${message}`)
  }
  if (!isObject(parsed)) throw new Error(`Engram plugin config ${configPath} must contain a JSON object`)
  return validateEngramOptions(parsed, `Engram plugin config ${configPath}`)
}

function mergeRecord<T extends JsonObject>(base: T | undefined, override: T | undefined): T | undefined {
  if (!base && !override) return undefined
  const merged = Object.create(null) as T
  Object.assign(merged, base || {}, override || {})
  return merged
}

/** Shallow per-key merge shared by every nested policy block. `T extends
 * object` (not `Record<string, unknown>`): interfaces lack implicit index
 * signatures, so they are not assignable to Record types. */
function mergeShallow<T extends object>(configured: T | undefined, explicit: T | undefined): T | undefined {
  if (!configured && !explicit) return undefined
  return { ...(configured || {}), ...(explicit || {}) } as T
}

function mergeWorktreeIndex(
  configured: WorktreeIndexPolicy | undefined,
  explicit: WorktreeIndexPolicy | undefined,
): WorktreeIndexPolicy | undefined {
  const merged = mergeShallow(configured, explicit)
  if (!merged) return undefined
  if (configured?.familyRoots || explicit?.familyRoots) {
    const familyRoots = Object.create(null) as Record<string, string[]>
    Object.assign(familyRoots, configured?.familyRoots || {}, explicit?.familyRoots || {})
    merged.familyRoots = familyRoots
  }
  return merged
}

function mergeWorktreeCleanup(
  configured: WorktreeCleanupPolicy | undefined,
  explicit: WorktreeCleanupPolicy | undefined,
): WorktreeCleanupPolicy | undefined {
  return mergeShallow(configured, explicit)
}

function mergePluginArtifact(
  configured: PluginArtifactExpectation | undefined,
  explicit: PluginArtifactExpectation | undefined,
): PluginArtifactExpectation | undefined {
  return mergeShallow(configured, explicit)
}

/** Merge deployment config first, with explicit OpenCode options as an override. */
export function mergeEngramOptions(
  configured: Partial<EngramPluginOptions>,
  explicit: Partial<EngramPluginOptions>,
): EngramPluginOptions {
  const merged: EngramPluginOptions = { ...configured, ...explicit }
  merged.branchRoutes = mergeRecord(configured.branchRoutes, explicit.branchRoutes)
  merged.repositories = mergeRecord(configured.repositories, explicit.repositories)
  if (configured.repositories || explicit.repositories) {
    merged.repositories = {
      ...merged.repositories,
      directories: mergeRecord(configured.repositories?.directories, explicit.repositories?.directories),
      remotes: mergeRecord(configured.repositories?.remotes, explicit.repositories?.remotes),
    }
  }
  merged.pluginArtifact = mergePluginArtifact(configured.pluginArtifact, explicit.pluginArtifact)
  merged.worktreeIndex = mergeWorktreeIndex(configured.worktreeIndex, explicit.worktreeIndex)
  merged.worktreeCleanup = mergeWorktreeCleanup(configured.worktreeCleanup, explicit.worktreeCleanup)
  // The inert-policy guard runs on the MERGED policy: an operative key and
  // its opt-in surface may arrive from different sources, so rejecting a
  // fragment in isolation would abort load for a functional split-source
  // configuration.
  // The guard's label stays the plain config key: the message interpolates
  // ${label}.enabled/.projects, so a parenthetical label would mangle the
  // advice text; the combined-config context is stated in prose instead.
  assertWorktreeCleanupOptIn(merged.worktreeCleanup)
  return merged
}

/** Load deployment config; a missing file is optional, but invalid policy is fatal. */
export async function resolveEngramOptions(rawOptions: unknown): Promise<EngramPluginOptions> {
  const explicit = rawOptions === undefined
    ? {}
    : validateEngramOptions(rawOptions, "explicit plugin options")
  const configured = await readEngramConfig()
  return mergeEngramOptions(configured, explicit)
}
