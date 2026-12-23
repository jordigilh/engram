import { describe, expect, test } from "bun:test"
import {
  deriveIdentity,
  buildMcpServerConfigV2,
  mergeMcpEditor,
  normalizeRepositoryRemote,
  resolveBranchRouteProject,
  resolveRepositoryOptions,
  withWorkspaceContext,
} from "./identity"

describe("deriveIdentity", () => {
  test("single repo, main branch, zero options: family and project both default to directory name, no branch suffix", () => {
    const id = deriveIdentity({ directoryBasename: "engram", branch: "main", options: {} })
    expect(id).toEqual({ project: "engram", family: "engram", branchSuffix: "main" })
  })

  test("family override lets N sibling repos share one bank while project stays per-repo", () => {
    const repoA = deriveIdentity({ directoryBasename: "service-api", branch: "main", options: { family: "platform" } })
    const repoB = deriveIdentity({ directoryBasename: "service-ui", branch: "main", options: { family: "platform" } })
    expect(repoA.family).toBe("platform")
    expect(repoB.family).toBe("platform")
    expect(repoA.project).not.toBe(repoB.project)
    expect(repoA.project).toBe("service-api")
    expect(repoB.project).toBe("service-ui")
  })

  test("release branch does not invent an unregistered gateway route", () => {
    const id = deriveIdentity({ directoryBasename: "service-api", branch: "release/v1.5", options: { family: "platform" } })
    expect(id.project).toBe("service-api")
    expect(id.family).toBe("platform")
    expect(id.branchSuffix).toBe("v1.5")
  })

  test("a feature/fix branch (not release/vX.Y) falls back to the main suffix", () => {
    const id = deriveIdentity({ directoryBasename: "service-api", branch: "feature/some-fix", options: {} })
    expect(id.branchSuffix).toBe("main")
    expect(id.project).toBe("service-api")
  })

  test("a dedicated per-release-line clone directory (name ends in -vX.Y) is detected without needing the branch at all", () => {
    const id = deriveIdentity({ directoryBasename: "service-api-v1.6", branch: "main", options: { family: "platform" } })
    expect(id.branchSuffix).toBe("v1.6")
    expect(id.project).toBe("service-api-v1.6")
    expect(id.family).toBe("platform")
  })

  test("explicit project selects an exact registered release route", () => {
    const id = deriveIdentity({ directoryBasename: "some-clone-dir", branch: "release/v1.5", options: { project: "service-api-v1.5", family: "platform" } })
    expect(id.project).toBe("service-api-v1.5")
    expect(id.family).toBe("platform")
  })

  test("configured branch route selects the release gateway mount", () => {
    const id = deriveIdentity({
      directoryBasename: "service-api",
      branch: "release/v1.5",
      options: {
        family: "platform",
        branchRoutes: { main: "service-api", "release/v1.5": "service-api-v1.5" },
      },
    })

    expect(id.project).toBe("service-api-v1.5")
    expect(id.family).toBe("platform")
  })

  test("configured branch route overrides a repository-mapped default project", () => {
    const id = deriveIdentity({
      directoryBasename: "service-api",
      branch: "release/v1.5",
      options: {
        project: "service-api",
        family: "platform",
        branchRoutes: { main: "service-api", "release/v1.5": "service-api-v1.5" },
      },
      projectFromRepositoryMapping: true,
    })

    expect(id.project).toBe("service-api-v1.5")
    expect(id.family).toBe("platform")
  })

  test("explicit project takes precedence over configured branch route", () => {
    const id = deriveIdentity({
      directoryBasename: "service-api",
      branch: "release/v1.5",
      options: {
        project: "custom-route",
        branchRoutes: { "release/v1.5": "service-api-v1.5" },
      },
    })

    expect(id.project).toBe("custom-route")
  })

  test("ignores inherited branch-route properties", () => {
    const branchRoutes = Object.create({ main: "inherited-route" }) as Record<string, string>
    const id = deriveIdentity({
      directoryBasename: "service-api",
      branch: "main",
      options: { branchRoutes },
    })

    expect(id.project).toBe("service-api")
  })

  test("git branch detection failing (e.g. not a git repo) falls back to main, not an error", () => {
    const id = deriveIdentity({ directoryBasename: "engram", branch: undefined, options: {} })
    expect(id.branchSuffix).toBe("main")
    expect(id.project).toBe("engram")
  })
})

describe("repository mappings", () => {
  test("normalizes SSH and .git remote forms", () => {
    expect(normalizeRepositoryRemote("git@github.com:dcm-project/dcm.git")).toBe("https://github.com/dcm-project/dcm")
    expect(normalizeRepositoryRemote("ssh://git@github.com/dcm-project/dcm.git")).toBe("https://github.com/dcm-project/dcm")
  })

  test("resolves an identity from a matching remote", () => {
    const options = resolveRepositoryOptions(
      "dcm",
      ["https://github.com/dcm-project/dcm.git"],
      { repositories: { remotes: { "https://github.com/dcm-project/dcm": { family: "dcm" } } } },
    )

    expect(options).toEqual({ family: "dcm" })
  })

  test("directory mappings take precedence for non-Git workspaces", () => {
    const options = resolveRepositoryOptions(
      "dcm-project",
      [],
      { repositories: { directories: { "dcm-project": { project: "dcm", family: "dcm" } } } },
    )

    expect(options).toEqual({ project: "dcm", family: "dcm" })
  })
})

describe("resolveBranchRouteProject (cross-route protection parity)", () => {
  const remotes = ["https://github.com/dcm-project/dcm.git"]

  test("a branch route overrides a repository-mapped default", () => {
    // The repository mapping sets project "dcm" (the mapped default); the
    // branch route for this branch maps to a release route: the branch
    // route wins, exactly like the plugin's own routing.
    const project = resolveBranchRouteProject({
      directoryBasename: "dcm",
      branch: "release/v1.5",
      remotes,
      options: {
        repositories: { remotes: { "https://github.com/dcm-project/dcm": { project: "dcm" } } },
        branchRoutes: { "release/v1.5": "dcm-release" },
      },
    })
    expect(project).toBe("dcm-release")
  })

  test("an explicit top-level project wins over both mapping and branch routes", () => {
    const project = resolveBranchRouteProject({
      directoryBasename: "dcm",
      branch: "release/v1.5",
      remotes,
      options: {
        project: "explicit-route",
        repositories: { remotes: { "https://github.com/dcm-project/dcm": { project: "dcm" } } },
        branchRoutes: { "release/v1.5": "dcm-release" },
      },
    })
    expect(project).toBe("explicit-route")
  })

  test("a repository-mapped default applies when no branch route matches", () => {
    const project = resolveBranchRouteProject({
      directoryBasename: "dcm",
      branch: "feature/no-route",
      remotes,
      options: {
        repositories: { remotes: { "https://github.com/dcm-project/dcm": { project: "dcm" } } },
        branchRoutes: { "release/v1.5": "dcm-release" },
      },
    })
    expect(project).toBe("dcm")
  })
})

describe("buildMcpServerConfigV2", () => {
  test("produces one gateway entry", () => {
    const cfg = buildMcpServerConfigV2(
      { project: "service-api-v1.5", family: "platform", branchSuffix: "v1.5" },
      { gatewayUrl: "http://127.0.0.1:8896" },
    )
    expect(cfg).toEqual({
      type: "remote",
      url: "http://127.0.0.1:8896/mcp/service-api-v1.5",
      oauth: false,
      disabled: false,
      codemode: false,
    })
  })

  test("builds an exact gateway route without using family to construct backend URLs", () => {
    const cfg = buildMcpServerConfigV2(
      { project: "service-api-v1.5", family: "platform", branchSuffix: "v1.5" },
      { gatewayUrl: "http://127.0.0.1:8896" },
    )
    expect(cfg.url).toBe("http://127.0.0.1:8896/mcp/service-api-v1.5")
  })

  test("allows overriding only the gateway URL", () => {
    const cfg = buildMcpServerConfigV2(
      { project: "myrepo", family: "myrepo", branchSuffix: "main" },
      { gatewayUrl: "http://localhost:9999/" },
    )
    expect(cfg.url).toBe("http://localhost:9999/mcp/myrepo")
  })

  test("carries the active workspace as an encoded query parameter", () => {
    const cfg = buildMcpServerConfigV2(
      { project: "myrepo" },
      { gatewayUrl: "http://127.0.0.1:8896", workspace: "/worktrees/fix-123" },
    )

    expect(cfg.url).toBe("http://127.0.0.1:8896/mcp/myrepo?workspace=%2Fworktrees%2Ffix-123")
  })

  test("replaces only a stale workspace query on an explicit URL", () => {
    expect(withWorkspaceContext(
      "http://127.0.0.1:8896/mcp/myrepo?token=local&workspace=%2Fold",
      "/worktrees/fix-123",
    )).toBe("http://127.0.0.1:8896/mcp/myrepo?token=local&workspace=%2Fworktrees%2Ffix-123")
  })

  test("preserves leading and trailing whitespace in a valid workspace path", () => {
    const workspace = " /worktrees/fix-123 "
    const result = withWorkspaceContext("http://127.0.0.1:8896/mcp/myrepo", workspace)

    expect(new URL(result).searchParams.get("workspace")).toBe(workspace)
  })
})

describe("mergeMcpEditor", () => {
  function editor(initial: Record<string, unknown> = {}) {
    const entries = new Map(Object.entries(initial))
    return {
      entries,
      get: (name: string) => entries.get(name),
      set: (name: string, config: unknown) => entries.set(name, config),
    }
  }

  test("preserves an explicit project-level Engram route", () => {
    const explicit = {
      type: "remote",
      url: "http://127.0.0.1:8896/mcp/dcm",
      oauth: false,
      disabled: false,
    }
    const config = editor({ engram: explicit })

    mergeMcpEditor(
      config as never,
      buildMcpServerConfigV2({ project: "dcm-project" }, { gatewayUrl: "http://127.0.0.1:8896" })!,
    )

    expect(config.entries.get("engram")).toEqual(explicit)
  })

  test("adds the generated route when no explicit route exists", () => {
    const config = editor()
    const generated = buildMcpServerConfigV2({ project: "engram" }, { gatewayUrl: "http://127.0.0.1:8896" })!

    mergeMcpEditor(config as never, generated)

    expect(config.entries.get("engram")).toEqual(generated)
  })
})
