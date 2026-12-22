//! Deployment-local instance registry loading and validation.
//!
//! Mirrors `load_instance_registry`/`_parse_runtime_backend` from the Python
//! gateway. Table iteration order is preserved so collision qualification and
//! tool order match the registry.

use std::collections::BTreeMap;
use std::path::Path;

use toml::Value;
use url::Url;

pub const DEFAULT_FORWARD_TIMEOUT_S: f64 = 60.0;
pub const MAX_FORWARD_TIMEOUT_S: f64 = 600.0;
/// Readiness/liveness deadlines must fit comfortably in a monotonic clock.
pub const MAX_SUPERVISOR_TIMEOUT_S: f64 = 86_400.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendKind {
    Http,
    ShadowHttp,
    Stdio,
}

impl BackendKind {
    pub fn as_str(self) -> &'static str {
        match self {
            BackendKind::Http => "http",
            BackendKind::ShadowHttp => "shadow_http",
            BackendKind::Stdio => "stdio",
        }
    }
}

#[derive(Debug, Clone)]
pub struct BackendSpec {
    pub kind: BackendKind,
    pub url: Option<String>,
    pub headers: BTreeMap<String, String>,
    pub timeout_seconds: f64,
    pub workspace_routing: bool,
    pub allow_insecure_http: bool,
    pub scope_tags: Vec<String>,
    pub allow_unscoped: bool,
    pub mental_model_ids: Vec<String>,
    pub command: Option<String>,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub shared_key: Option<String>,
    /// Present when the Rust gateway owns the Serena process lifecycle for
    /// this backend (`[instances.*.backends.serena]` with `command`). The
    /// legacy HTTP relay path leaves this `None`.
    pub supervisor: Option<SerenaSupervisorSpec>,
}

/// Freshness/barrier settings for the per-workspace Serena supervisor (#287).
#[derive(Debug, Clone, PartialEq)]
pub struct SerenaFreshnessSpec {
    pub settle_s: f64,
    pub activation_deadline_s: f64,
    pub queue_timeout_s: f64,
    pub barrier_timeout_s: f64,
    pub readiness_timeout_s: f64,
    pub probe_timeout_s: f64,
    pub barrier_dir: Option<String>,
    pub spool_dir: Option<String>,
    pub readiness_symbol: Option<String>,
    pub readiness_file: Option<String>,
}

impl Default for SerenaFreshnessSpec {
    fn default() -> Self {
        Self {
            settle_s: 0.0,
            activation_deadline_s: 20.0,
            queue_timeout_s: 30.0,
            barrier_timeout_s: 5.0,
            readiness_timeout_s: 120.0,
            probe_timeout_s: 1.0,
            barrier_dir: None,
            spool_dir: None,
            readiness_symbol: None,
            readiness_file: None,
        }
    }
}

/// Per-workspace Serena supervisor settings. All values are optional in the
/// registry and default to the Python multiplex's deployed defaults.
#[derive(Debug, Clone, PartialEq)]
pub struct SerenaSupervisorSpec {
    /// Command template: the first element is the program, the rest are
    /// arguments. `{workspace}` and `{port}` are substituted per spawn.
    pub command: Vec<String>,
    /// Optional deployment recovery argv run when the bounded liveness probe
    /// fails. The failed child is retired first, then the command runs before
    /// a replacement can be used. `{workspace}`, `{port}`, and `{pid}` are
    /// substituted. The supervisor always starts the replacement itself, so a
    /// hook must kill/clean up the old generation, not launch a second daemon
    /// on the same port. Python's `--on-hang` equivalent without a shell, so
    /// config cannot inject by accident.
    pub recovery_command: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub allowed_roots: Vec<String>,
    pub port_base: u16,
    pub port_span: u16,
    /// Budget for the HTTP-boundary workspace authorization check. A loaded
    /// host can push `canonicalize` plus the per-root `git` probes past a
    /// tight budget, turning a valid workspace into a retryable 503.
    pub auth_timeout_s: f64,
    pub idle_ttl_s: f64,
    /// Minimum age (seconds) of the `last_used` stamp before a workspace may
    /// be evicted under process-cap pressure. An entry served more recently
    /// than this is protected: evicting it would force a full restart +
    /// language-server warmup on the session's next call (the issue-#344
    /// thrash cycle). When every idle entry is younger, eviction of a live
    /// entry is refused and the caller gets a typed busy error whose retry
    /// budget is the oldest idle incumbent's remaining time to this
    /// threshold (issue #345), not the activation deadline. Best-effort
    /// mitigation: a working set larger than `max_processes` whose members
    /// never age past this threshold will shed newcomers, not thrash
    /// incumbents.
    pub lru_min_age_s: f64,
    pub max_processes: Option<usize>,
    /// Startup-prewarm allowlist (issue #355). `None` keeps the default: every
    /// allowed root is prewarmed up to the process budget. `Some(entries)`
    /// prewarms only the listed roots; `Some(vec![])` prewarms nothing, for
    /// deployments that develop only on linked worktrees and keep canonical
    /// checkouts as authorization boundaries. Prewarm-only: `allowed_roots`
    /// still authorizes every `?workspace` request, and an excluded root is
    /// served on demand. Entries must match an `allowed_roots` entry after
    /// normalization; the adapter fails closed at construction otherwise.
    pub prewarm_roots: Option<Vec<String>>,
    pub ready_timeout_s: f64,
    pub liveness_timeout_s: f64,
    pub liveness_cache_s: f64,
    /// Optional explicit per-call bound on how long a Serena tool call may
    /// wait for workspace availability (issue #353). `None` selects the
    /// floor: `ready_timeout_s + TERMINATE_GRACE + settle_s + 5` — one full
    /// restart+warmup cycle. The adapter resolves `max(explicit, floor)`;
    /// a budget smaller than one spawn is unexpressible by design because
    /// it would refuse every cold spawn.
    pub call_wait_timeout_s: Option<f64>,
    /// Consecutive failed starts (launch error or not ready within
    /// `ready_timeout_s`) before a workspace enters restart-loop refusal
    /// (issue #353). The refusal is a cooldown, not a latch: after
    /// `ready_timeout_s + TERMINATE_GRACE + 5` elapses, one spawn attempt
    /// is permitted; success clears the counter.
    pub restart_loop_threshold: u32,
    pub freshness: SerenaFreshnessSpec,
}

impl SerenaSupervisorSpec {
    pub const DEFAULT_PORT_BASE: u16 = 19_000;
    pub const DEFAULT_PORT_SPAN: u16 = 200;
    pub const DEFAULT_AUTH_TIMEOUT_S: f64 = 5.0;
    pub const DEFAULT_IDLE_TTL_S: f64 = 1_800.0;
    pub const DEFAULT_LRU_MIN_AGE_S: f64 = 900.0;
    pub const DEFAULT_MAX_PROCESSES: usize = 3;
    pub const DEFAULT_READY_TIMEOUT_S: f64 = 30.0;
    pub const DEFAULT_LIVENESS_TIMEOUT_S: f64 = 15.0;
    pub const DEFAULT_LIVENESS_CACHE_S: f64 = 30.0;
    pub const DEFAULT_RESTART_LOOP_THRESHOLD: u32 = 3;

    /// Identity of the Serena deployment a project route describes. The
    /// process-wide supervisor, runtime maps, and freshness registries are
    /// shared by this key, so per-adapter policy that the supervisor never
    /// reads (`auth_timeout_s`, `call_wait_timeout_s`, `prewarm_roots`)
    /// must not split it. The normalization list is deliberately minimal:
    /// freshness tuning keys are also adapter-read but retained, so routes
    /// tuning them keep distinct shared state. Normalizing only those fields
    /// before formatting keeps every other field, including future ones, in
    /// the key without hand-maintaining a field list.
    ///
    /// Adding a field changes this Debug key for every deployment, including
    /// ones that never set it: a mid-flight config reload that re-parses the
    /// spec will derive a new key and stand up a second supervisor instead of
    /// reusing the shared one. One-time on upgrade; note in release docs.
    pub fn deployment_key(&self) -> String {
        let mut deployment = self.clone();
        deployment.auth_timeout_s = Self::DEFAULT_AUTH_TIMEOUT_S;
        deployment.call_wait_timeout_s = None;
        deployment.prewarm_roots = None;
        format!("{deployment:?}")
    }
}

#[derive(Debug, Clone, Default)]
pub struct ProjectSpec {
    pub backends: Vec<(String, BackendSpec)>,
}

impl ProjectSpec {
    pub fn backend(&self, key: &str) -> Option<&BackendSpec> {
        self.backends
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, spec)| spec)
    }
}

#[derive(Debug, Clone, Default)]
pub struct Registry {
    pub projects: Vec<(String, ProjectSpec)>,
}

impl Registry {
    pub fn load(path: &Path) -> Result<Self, String> {
        let contents = std::fs::read_to_string(path)
            .map_err(|error| format!("Cannot read instance config {}: {error}", path.display()))?;
        Self::parse_str(&contents)
    }

    pub fn parse_str(contents: &str) -> Result<Self, String> {
        let document: Value = toml::from_str(contents)
            .map_err(|error| format!("Invalid instance config: {error}"))?;
        let instances = document
            .get("instances")
            .and_then(Value::as_table)
            .ok_or_else(|| {
                "Instance config must contain a non-empty [instances] table".to_string()
            })?;
        if instances.is_empty() {
            return Err("Instance config must contain a non-empty [instances] table".into());
        }

        let mut projects = Vec::new();
        for (name, settings) in instances {
            validate_route_name(name)?;
            let settings = settings
                .as_table()
                .ok_or_else(|| format!("Instance {name:?} must be a TOML table"))?;
            let endpoint = settings.get("endpoint");
            let backends = settings.get("backends");
            if endpoint.is_some() && backends.is_some() {
                return Err(format!(
                    "Instance {name:?} cannot define both endpoint and backends"
                ));
            }
            if let Some(endpoint) = endpoint {
                let url = endpoint
                    .as_str()
                    .ok_or_else(|| format!("Instance {name:?} endpoint must be a string"))?;
                let timeout_seconds = parse_timeout(name, "host", settings.get("timeout_seconds"))?
                    .unwrap_or(DEFAULT_FORWARD_TIMEOUT_S);
                let spec = validate_http(name, "host", url, timeout_seconds, false)?;
                projects.push((
                    name.clone(),
                    ProjectSpec {
                        backends: vec![("host".into(), spec)],
                    },
                ));
                continue;
            }

            let backends = backends
                .and_then(Value::as_table)
                .ok_or_else(|| format!("Instance {name:?} requires a non-empty backends table"))?;
            if backends.is_empty() {
                return Err(format!(
                    "Instance {name:?} requires a non-empty backends table"
                ));
            }
            let mut parsed = Vec::new();
            for (backend, settings) in backends {
                if backend.is_empty() || backend.contains('/') {
                    return Err(format!(
                        "Invalid backend key for instance {name:?}: {backend:?}"
                    ));
                }
                parsed.push((backend.clone(), parse_backend(name, backend, settings)?));
            }
            projects.push((name.clone(), ProjectSpec { backends: parsed }));
        }
        Ok(Self { projects })
    }

    pub fn get(&self, name: &str) -> Option<&ProjectSpec> {
        self.projects
            .iter()
            .find(|(project, _)| project == name)
            .map(|(_, spec)| spec)
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.projects.iter().map(|(name, _)| name.as_str())
    }
}

fn validate_route_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name.contains('/') || matches!(name, "." | "..") {
        return Err(format!("Invalid instance route: {name:?}"));
    }
    Ok(())
}

fn parse_backend(project: &str, backend: &str, settings: &Value) -> Result<BackendSpec, String> {
    let settings = settings
        .as_table()
        .ok_or_else(|| format!("Backend {project:?}/{backend:?} must be a TOML table"))?;
    let kind = match settings.get("kind").and_then(Value::as_str) {
        Some("http") => BackendKind::Http,
        Some("shadow_http") => BackendKind::ShadowHttp,
        Some("stdio") => BackendKind::Stdio,
        _ => {
            return Err(format!(
                "Backend {project:?}/{backend:?} kind must be 'http', 'shadow_http', or 'stdio'"
            ))
        }
    };
    let shared_key = if matches!(kind, BackendKind::Stdio | BackendKind::ShadowHttp) {
        match settings.get("shared_key") {
            Some(value) => Some(
                value
                    .as_str()
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| {
                        format!(
                            "Backend {project:?}/{backend:?} shared_key must be a non-empty string"
                        )
                    })?
                    .to_string(),
            ),
            None => None,
        }
    } else {
        None
    };
    let workspace_routing = match settings.get("workspace_routing") {
        Some(value) => value.as_bool().ok_or_else(|| {
            format!("Backend {project:?}/{backend:?} workspace_routing must be a boolean")
        })?,
        None => backend == "serena",
    };
    if backend == "hindsight" && kind != BackendKind::Http {
        return Err("Backend 'hindsight' must use an HTTP Hindsight bank endpoint".into());
    }
    if backend == "serena" && workspace_routing && kind != BackendKind::Http {
        return Err(format!(
            "Backend {project:?}/{backend:?} workspace_routing=true requires an HTTP Serena multiplex endpoint"
        ));
    }
    let supervisor = if backend == "serena" && kind == BackendKind::Http {
        parse_supervisor(project, backend, settings)?
    } else {
        for key in [
            "invalidation_spool_dir",
            "barrier_dir",
            "readiness_symbol",
            "readiness_file",
            "settle_s",
            "activation_deadline_s",
            "queue_timeout_s",
            "barrier_timeout_s",
            "readiness_timeout_s",
            "recovery_command",
            "prewarm_roots",
        ] {
            if settings.contains_key(key) {
                return Err(format!(
                    "Backend {project:?}/{backend:?} {key} is only valid for a Serena supervisor workspace backend"
                ));
            }
        }
        if settings.contains_key("allowed_roots") {
            return Err(format!(
                "Backend {project:?}/{backend:?} allowed_roots is only valid for a Serena workspace backend"
            ));
        }
        None
    };

    let timeout_seconds = parse_timeout(project, backend, settings.get("timeout_seconds"))?
        .unwrap_or(DEFAULT_FORWARD_TIMEOUT_S);

    match kind {
        BackendKind::Http | BackendKind::ShadowHttp => {
            let url = match settings
                .get("url")
                .and_then(Value::as_str)
                .filter(|url| !url.is_empty())
            {
                Some(url) => Some(url),
                None if supervisor.is_some() && kind == BackendKind::Http => None,
                None => {
                    return Err(format!(
                        "Backend {project:?}/{backend:?} requires a non-empty url"
                    ))
                }
            };
            if supervisor.is_some() && settings.contains_key("url") {
                // Reject the key even when its value is empty or invalid: the
                // operator asked for two ownership modes.
                return Err(format!(
                    "Backend {project:?}/{backend:?} cannot define both url and a supervisor command"
                ));
            }
            if supervisor.is_some() && !workspace_routing {
                return Err(format!(
                    "Backend {project:?}/{backend:?} supervisor mode requires workspace_routing=true"
                ));
            }
            let allow_insecure_http =
                optional_bool(project, backend, settings, "allow_insecure_http")?.unwrap_or(false);
            let mut spec = match url {
                Some(url) => {
                    validate_http(project, backend, url, timeout_seconds, allow_insecure_http)?
                }
                None => BackendSpec {
                    kind,
                    url: None,
                    headers: BTreeMap::new(),
                    timeout_seconds,
                    workspace_routing,
                    allow_insecure_http,
                    scope_tags: Vec::new(),
                    allow_unscoped: false,
                    mental_model_ids: Vec::new(),
                    command: None,
                    args: Vec::new(),
                    env: BTreeMap::new(),
                    shared_key: None,
                    supervisor: None,
                },
            };
            spec.kind = kind;
            spec.workspace_routing = workspace_routing;
            spec.supervisor = supervisor.clone();
            if kind == BackendKind::ShadowHttp {
                let shadow = settings
                    .get("shadow_url")
                    .and_then(Value::as_str)
                    .filter(|url| !url.is_empty())
                    .ok_or_else(|| {
                        format!("Backend {project:?}/{backend:?} requires a non-empty shadow_url")
                    })?;
                validate_url(project, backend, shadow)?;
            }
            spec.headers = parse_headers(project, backend, settings.get("headers"))?;
            spec.shared_key = shared_key.clone();
            if backend == "hindsight" {
                spec.scope_tags = parse_scope_list(project, backend, settings.get("scope_tags"))?;
                spec.allow_unscoped =
                    optional_bool(project, backend, settings, "allow_unscoped")?.unwrap_or(false);
                spec.mental_model_ids =
                    parse_scope_list(project, backend, settings.get("mental_model_ids"))?;
                if spec.scope_tags.is_empty() && !spec.allow_unscoped {
                    return Err(format!(
                        "Backend {project:?}/{backend:?} requires scope_tags or explicit allow_unscoped=true"
                    ));
                }
            }
            Ok(spec)
        }
        BackendKind::Stdio => {
            let command = settings
                .get("command")
                .and_then(Value::as_str)
                .filter(|command| !command.is_empty())
                .ok_or_else(|| {
                    format!("Backend {project:?}/{backend:?} requires a non-empty command")
                })?;
            let args = parse_string_list(project, backend, settings.get("args"))?;
            let env = parse_headers(project, backend, settings.get("env"))?;
            Ok(BackendSpec {
                kind,
                url: None,
                headers: BTreeMap::new(),
                timeout_seconds,
                workspace_routing,
                allow_insecure_http: false,
                scope_tags: Vec::new(),
                allow_unscoped: false,
                mental_model_ids: Vec::new(),
                command: Some(command.to_string()),
                args,
                env,
                shared_key,
                supervisor: None,
            })
        }
    }
}

fn parse_supervisor(
    project: &str,
    backend: &str,
    settings: &toml::Table,
) -> Result<Option<SerenaSupervisorSpec>, String> {
    let Some(command_value) = settings.get("command") else {
        for key in [
            "invalidation_spool_dir",
            "barrier_dir",
            "readiness_symbol",
            "readiness_file",
            "settle_s",
            "activation_deadline_s",
            "queue_timeout_s",
            "barrier_timeout_s",
            "readiness_timeout_s",
            "recovery_command",
            "call_wait_timeout_s",
            "restart_loop_threshold",
            "prewarm_roots",
        ] {
            if settings.contains_key(key) {
                return Err(format!(
                    "Backend {project:?}/{backend:?} {key} requires a supervisor command"
                ));
            }
        }
        if settings.contains_key("allowed_roots") {
            return Err(format!(
                "Backend {project:?}/{backend:?} allowed_roots requires a supervisor command"
            ));
        }
        return Ok(None);
    };
    let command = command_value
        .as_str()
        .filter(|command| !command.is_empty())
        .ok_or_else(|| format!("Backend {project:?}/{backend:?} requires a non-empty command"))?
        .to_string();
    let mut template = vec![command];
    template.extend(parse_string_list(project, backend, settings.get("args"))?);
    if !template.iter().any(|argument| argument.contains("{port}")) {
        return Err(format!(
            "Backend {project:?}/{backend:?} supervisor command must contain {{port}}"
        ));
    }
    // A fixed `--project` would pin every workspace's process to one checkout
    // and silently serve cross-workspace results.
    for (index, argument) in template.iter().enumerate() {
        if argument == "--project" {
            if template.get(index + 1).map(String::as_str) != Some("{workspace}") {
                return Err(format!(
                    "Backend {project:?}/{backend:?} supervisor --project must be {{workspace}}"
                ));
            }
        } else if let Some(value) = argument.strip_prefix("--project=") {
            if value != "{workspace}" {
                return Err(format!(
                    "Backend {project:?}/{backend:?} supervisor --project must be {{workspace}}"
                ));
            }
        }
    }
    let recovery_command =
        parse_recovery_command(project, backend, settings.get("recovery_command"))?;
    if !recovery_command.is_empty() && recovery_command[0].trim().is_empty() {
        return Err(format!(
            "Backend {project:?}/{backend:?} recovery_command program must not be empty"
        ));
    }
    let allowed_roots = parse_string_list(project, backend, settings.get("allowed_roots"))?;
    if allowed_roots.is_empty() {
        return Err(format!(
            "Backend {project:?}/{backend:?} supervisor mode requires at least one allowed_roots entry"
        ));
    }
    let mut roots = Vec::new();
    for root in allowed_roots {
        let trimmed = root.trim();
        if trimmed.is_empty() {
            return Err(format!(
                "Backend {project:?}/{backend:?} allowed_roots entries must be non-empty"
            ));
        }
        roots.push(trimmed.to_string());
    }
    let port_base = optional_u16(
        project,
        backend,
        settings,
        "port_base",
        SerenaSupervisorSpec::DEFAULT_PORT_BASE,
    )?;
    let port_span = optional_u16(
        project,
        backend,
        settings,
        "port_span",
        SerenaSupervisorSpec::DEFAULT_PORT_SPAN,
    )?;
    if port_base == 0 || port_span == 0 || u32::from(port_base) + u32::from(port_span) > 65_536 {
        return Err(format!(
            "Backend {project:?}/{backend:?} port_base/port_span must describe a valid port range"
        ));
    }
    let idle_ttl_s = optional_positive_f64(
        project,
        backend,
        settings,
        "idle_ttl_s",
        SerenaSupervisorSpec::DEFAULT_IDLE_TTL_S,
    )?;
    let auth_timeout_s = optional_positive_f64(
        project,
        backend,
        settings,
        "auth_timeout_s",
        SerenaSupervisorSpec::DEFAULT_AUTH_TIMEOUT_S,
    )?;
    let lru_min_age_s = optional_positive_f64(
        project,
        backend,
        settings,
        "lru_min_age_s",
        SerenaSupervisorSpec::DEFAULT_LRU_MIN_AGE_S,
    )?;
    let ready_timeout_s = optional_positive_f64(
        project,
        backend,
        settings,
        "ready_timeout_s",
        SerenaSupervisorSpec::DEFAULT_READY_TIMEOUT_S,
    )?;
    let liveness_timeout_s = optional_positive_f64(
        project,
        backend,
        settings,
        "liveness_timeout_s",
        SerenaSupervisorSpec::DEFAULT_LIVENESS_TIMEOUT_S,
    )?;
    let liveness_cache_s = optional_positive_f64(
        project,
        backend,
        settings,
        "liveness_cache_s",
        SerenaSupervisorSpec::DEFAULT_LIVENESS_CACHE_S,
    )?;
    let max_processes = match settings.get("max_processes") {
        Some(value) => {
            let value = value
                .as_integer()
                .filter(|value| *value >= 1 && *value <= 1_024)
                .ok_or_else(|| {
                    format!(
                        "Backend {project:?}/{backend:?} max_processes must be an integer between 1 and 1024"
                    )
                })?;
            Some(value as usize)
        }
        None => Some(SerenaSupervisorSpec::DEFAULT_MAX_PROCESSES),
    };
    // Same usable-duration guards as ready_timeout_s, applied to the explicit
    // value BEFORE the adapter's max(explicit, floor) resolution so an
    // unusable duration never silently becomes the floor.
    let call_wait_timeout_s = match settings.get("call_wait_timeout_s") {
        Some(value) => {
            let value = value
                .as_float()
                .or_else(|| value.as_integer().map(|value| value as f64))
                .filter(|value| value.is_finite() && *value > 0.0)
                .ok_or_else(|| {
                    format!(
                        "Backend {project:?}/{backend:?} call_wait_timeout_s must be a positive number"
                    )
                })?;
            let duration = std::time::Duration::try_from_secs_f64(value).map_err(|_| {
                format!(
                    "Backend {project:?}/{backend:?} call_wait_timeout_s must be a usable duration"
                )
            })?;
            if duration.is_zero() {
                return Err(format!(
                    "Backend {project:?}/{backend:?} call_wait_timeout_s must be greater than zero"
                ));
            }
            if value > MAX_SUPERVISOR_TIMEOUT_S {
                return Err(format!(
                    "Backend {project:?}/{backend:?} call_wait_timeout_s must be at most {MAX_SUPERVISOR_TIMEOUT_S}s"
                ));
            }
            Some(value)
        }
        None => None,
    };
    let restart_loop_threshold = match settings.get("restart_loop_threshold") {
        Some(value) => value
            .as_integer()
            .filter(|value| *value >= 1 && *value <= 64)
            .ok_or_else(|| {
                format!(
                    "Backend {project:?}/{backend:?} restart_loop_threshold must be an integer between 1 and 64"
                )
            })? as u32,
        None => SerenaSupervisorSpec::DEFAULT_RESTART_LOOP_THRESHOLD,
    };
    let freshness = parse_freshness(project, backend, settings)?;
    let prewarm_roots = match settings.get("prewarm_roots") {
        Some(value) => {
            let entries = parse_string_list(project, backend, Some(value))?;
            let mut roots = Vec::new();
            for entry in entries {
                let trimmed = entry.trim();
                if trimmed.is_empty() {
                    return Err(format!(
                        "Backend {project:?}/{backend:?} prewarm_roots entries must be non-empty"
                    ));
                }
                roots.push(trimmed.to_string());
            }
            // An empty list is valid: it disables startup prewarm for
            // deployments that never develop on canonical checkouts.
            Some(roots)
        }
        None => None,
    };
    Ok(Some(SerenaSupervisorSpec {
        command: template,
        recovery_command,
        env: parse_headers(project, backend, settings.get("env"))?,
        allowed_roots: roots,
        port_base,
        port_span,
        auth_timeout_s,
        idle_ttl_s,
        lru_min_age_s,
        max_processes,
        prewarm_roots,
        ready_timeout_s,
        liveness_timeout_s,
        liveness_cache_s,
        call_wait_timeout_s,
        restart_loop_threshold,
        freshness,
    }))
}

fn parse_freshness(
    project: &str,
    backend: &str,
    settings: &toml::Table,
) -> Result<SerenaFreshnessSpec, String> {
    let settle_s = optional_non_negative_f64(
        project,
        backend,
        settings,
        "settle_s",
        SerenaFreshnessSpec::default().settle_s,
    )?;
    let activation_deadline_s = optional_positive_f64(
        project,
        backend,
        settings,
        "activation_deadline_s",
        SerenaFreshnessSpec::default().activation_deadline_s,
    )?;
    let queue_timeout_s = optional_positive_f64(
        project,
        backend,
        settings,
        "queue_timeout_s",
        SerenaFreshnessSpec::default().queue_timeout_s,
    )?;
    let barrier_timeout_s = optional_positive_f64(
        project,
        backend,
        settings,
        "barrier_timeout_s",
        SerenaFreshnessSpec::default().barrier_timeout_s,
    )?;
    let readiness_timeout_s = optional_positive_f64(
        project,
        backend,
        settings,
        "readiness_timeout_s",
        SerenaFreshnessSpec::default().readiness_timeout_s,
    )?;
    let probe_timeout_s = optional_positive_f64(
        project,
        backend,
        settings,
        "probe_timeout_s",
        SerenaFreshnessSpec::default().probe_timeout_s,
    )?;
    let spool_dir =
        optional_non_empty_string(project, backend, settings, "invalidation_spool_dir")?;
    let barrier_dir = optional_non_empty_string(project, backend, settings, "barrier_dir")?
        .or_else(|| {
            spool_dir.as_ref().map(|spool| {
                Path::new(spool)
                    .join(".barrier")
                    .to_string_lossy()
                    .into_owned()
            })
        });
    if barrier_dir.is_some() && spool_dir.is_none() {
        return Err(format!(
            "Backend {project:?}/{backend:?} barrier_dir requires invalidation_spool_dir"
        ));
    }
    let readiness_symbol =
        optional_non_empty_string(project, backend, settings, "readiness_symbol")?;
    let readiness_file = optional_non_empty_string(project, backend, settings, "readiness_file")?;
    if spool_dir.is_some() && readiness_symbol.is_none() && readiness_file.is_none() {
        return Err(format!(
            "Backend {project:?}/{backend:?} invalidation requires a revision-correlated readiness probe (readiness_symbol or readiness_file)"
        ));
    }
    if spool_dir.is_none() && (readiness_symbol.is_some() || readiness_file.is_some()) {
        return Err(format!(
            "Backend {project:?}/{backend:?} readiness_symbol/readiness_file require invalidation_spool_dir"
        ));
    }
    Ok(SerenaFreshnessSpec {
        settle_s,
        activation_deadline_s,
        queue_timeout_s,
        barrier_timeout_s,
        readiness_timeout_s,
        probe_timeout_s,
        barrier_dir,
        spool_dir,
        readiness_symbol,
        readiness_file,
    })
}

fn optional_non_empty_string(
    project: &str,
    backend: &str,
    settings: &toml::Table,
    key: &str,
) -> Result<Option<String>, String> {
    match settings.get(key) {
        Some(value) => value
            .as_str()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(|value| Some(value.to_string()))
            .ok_or_else(|| {
                format!("Backend {project:?}/{backend:?} {key} must be a non-empty string")
            }),
        None => Ok(None),
    }
}

fn optional_non_negative_f64(
    project: &str,
    backend: &str,
    settings: &toml::Table,
    key: &str,
    default: f64,
) -> Result<f64, String> {
    match settings.get(key) {
        Some(value) => {
            let value = value
                .as_float()
                .or_else(|| value.as_integer().map(|value| value as f64))
                .filter(|value| {
                    value.is_finite()
                        && *value >= 0.0
                        && std::time::Duration::try_from_secs_f64(*value).is_ok()
                })
                .ok_or_else(|| {
                    format!(
                        "Backend {project:?}/{backend:?} {key} must be a non-negative number representable as a duration"
                    )
                })?;
            // Capped like the positive-duration siblings: `Duration` accepts
            // values far beyond `Instant`'s range, and this field feeds the
            // spawn-cost/call-wait floors whose `Instant::now() + budget`
            // arithmetic would panic on every call (CodeRabbit, PR #354).
            // The cap bounds only the configured component; the adapter's
            // post-floor resolved values (ready + grace + settle + margin)
            // may legitimately exceed it.
            if value > MAX_SUPERVISOR_TIMEOUT_S {
                return Err(format!(
                    "Backend {project:?}/{backend:?} {key} must be at most {MAX_SUPERVISOR_TIMEOUT_S}s"
                ));
            }
            Ok(value)
        }
        None => Ok(default),
    }
}

fn optional_u16(
    project: &str,
    backend: &str,
    settings: &toml::Table,
    key: &str,
    default: u16,
) -> Result<u16, String> {
    match settings.get(key) {
        Some(value) => value
            .as_integer()
            .filter(|value| (1..=65_535).contains(value))
            .map(|value| value as u16)
            .ok_or_else(|| {
                format!("Backend {project:?}/{backend:?} {key} must be an integer port")
            }),
        None => Ok(default),
    }
}

fn optional_positive_f64(
    project: &str,
    backend: &str,
    settings: &toml::Table,
    key: &str,
    default: f64,
) -> Result<f64, String> {
    match settings.get(key) {
        Some(value) => {
            let value = value
                .as_float()
                .or_else(|| value.as_integer().map(|value| value as f64))
                .filter(|value| value.is_finite() && *value > 0.0)
                .ok_or_else(|| {
                    format!("Backend {project:?}/{backend:?} {key} must be a positive number")
                })?;
            let duration = std::time::Duration::try_from_secs_f64(value).map_err(|_| {
                format!("Backend {project:?}/{backend:?} {key} must be a usable duration")
            })?;
            // Duration-consuming supervisor/freshness timeouts share one cap:
            // `Duration` accepts values far beyond `Instant`'s range, and
            // every one of these feeds tokio timeout/deadline arithmetic
            // that would panic on overflow (CodeRabbit, PR #354). The cap
            // bounds only the configured component; floored sums (e.g. the
            // activation deadline's ready + grace + settle + margin) may
            // legitimately exceed it.
            if matches!(
                key,
                "ready_timeout_s"
                    | "liveness_timeout_s"
                    | "activation_deadline_s"
                    | "queue_timeout_s"
                    | "barrier_timeout_s"
                    | "readiness_timeout_s"
                    | "probe_timeout_s"
            ) {
                if duration.is_zero() {
                    return Err(format!(
                        "Backend {project:?}/{backend:?} {key} must be greater than zero"
                    ));
                }
                if value > MAX_SUPERVISOR_TIMEOUT_S {
                    return Err(format!(
                        "Backend {project:?}/{backend:?} {key} must be at most {MAX_SUPERVISOR_TIMEOUT_S}s"
                    ));
                }
            }
            Ok(value)
        }
        None => Ok(default),
    }
}

fn validate_http(
    project: &str,
    backend: &str,
    url: &str,
    timeout_seconds: f64,
    allow_insecure_http: bool,
) -> Result<BackendSpec, String> {
    let parsed = validate_url(project, backend, url)?;
    if backend == "hindsight" {
        let path = parsed.path().trim_end_matches('/');
        if path != "/mcp/shared-memory" && path != "/mcp/hindsight" {
            return Err(format!(
                "Backend {project:?}/{backend:?} must point to /mcp/shared-memory/ or /mcp/hindsight/"
            ));
        }
        let loopback = parsed
            .host_str()
            .map(|host| {
                matches!(
                    host.trim_matches(|character| character == '[' || character == ']'),
                    "localhost" | "127.0.0.1" | "::1"
                )
            })
            .unwrap_or(false);
        if parsed.scheme() == "http" && !loopback && !allow_insecure_http {
            return Err(format!(
                "Backend {project:?}/{backend:?} must use HTTPS for non-loopback Hindsight URLs or explicitly set allow_insecure_http=true"
            ));
        }
    }
    Ok(BackendSpec {
        kind: BackendKind::Http,
        url: Some(url.to_string()),
        headers: BTreeMap::new(),
        timeout_seconds,
        workspace_routing: false,
        allow_insecure_http,
        scope_tags: Vec::new(),
        allow_unscoped: false,
        mental_model_ids: Vec::new(),
        command: None,
        args: Vec::new(),
        env: BTreeMap::new(),
        shared_key: None,
        supervisor: None,
    })
}

fn validate_url(project: &str, backend: &str, value: &str) -> Result<Url, String> {
    let parsed = Url::parse(value)
        .map_err(|_| format!("Backend {project:?}/{backend:?} url must be an HTTP(S) URL"))?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err(format!(
            "Backend {project:?}/{backend:?} url must be an HTTP(S) URL"
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(format!(
            "Backend {project:?}/{backend:?} url must not contain credentials"
        ));
    }
    Ok(parsed)
}

fn parse_timeout(
    project: &str,
    backend: &str,
    value: Option<&Value>,
) -> Result<Option<f64>, String> {
    let Some(value) = value else {
        return Ok(None);
    };
    let Some(timeout) = value
        .as_float()
        .or_else(|| value.as_integer().map(|value| value as f64))
    else {
        return Err(format!(
            "Backend {project:?}/{backend:?} timeout_seconds must be a number"
        ));
    };
    if !timeout.is_finite() || !(1.0..=MAX_FORWARD_TIMEOUT_S).contains(&timeout) {
        return Err(format!(
            "Backend {project:?}/{backend:?} timeout_seconds must be between 1 and {MAX_FORWARD_TIMEOUT_S}"
        ));
    }
    Ok(Some(timeout))
}

fn parse_headers(
    project: &str,
    backend: &str,
    value: Option<&Value>,
) -> Result<BTreeMap<String, String>, String> {
    let Some(value) = value else {
        return Ok(BTreeMap::new());
    };
    let table = value.as_table().ok_or_else(|| {
        format!("Backend {project:?}/{backend:?} headers must be a string-to-string table")
    })?;
    let mut headers = BTreeMap::new();
    for (key, value) in table {
        let value = value.as_str().ok_or_else(|| {
            format!("Backend {project:?}/{backend:?} headers must be a string-to-string table")
        })?;
        headers.insert(key.clone(), value.to_string());
    }
    Ok(headers)
}

fn optional_bool(
    project: &str,
    backend: &str,
    settings: &toml::Table,
    key: &str,
) -> Result<Option<bool>, String> {
    match settings.get(key) {
        Some(value) => value
            .as_bool()
            .map(Some)
            .ok_or_else(|| format!("Backend {project:?}/{backend:?} {key} must be a boolean")),
        None => Ok(None),
    }
}

/// Recovery commands are argv arrays, never a shell string: a single string
/// such as `"pkill -9 -f {workspace}"` would be looked up as one program name
/// and fail only at hang time.
fn parse_recovery_command(
    project: &str,
    backend: &str,
    value: Option<&Value>,
) -> Result<Vec<String>, String> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    let array = value.as_array().ok_or_else(|| {
        format!(
            "Backend {project:?}/{backend:?} recovery_command must be a string array (argv), not a shell string"
        )
    })?;
    let mut values = Vec::new();
    for item in array {
        let item = item.as_str().ok_or_else(|| {
            format!(
                "Backend {project:?}/{backend:?} recovery_command must be a string array (argv)"
            )
        })?;
        values.push(item.to_string());
    }
    Ok(values)
}

fn parse_string_list(
    project: &str,
    backend: &str,
    value: Option<&Value>,
) -> Result<Vec<String>, String> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    if let Some(single) = value.as_str() {
        return Ok(vec![single.to_string()]);
    }
    let array = value.as_array().ok_or_else(|| {
        format!("Backend {project:?}/{backend:?} value must be a string or string array")
    })?;
    let mut values = Vec::new();
    for item in array {
        let item = item.as_str().ok_or_else(|| {
            format!("Backend {project:?}/{backend:?} value must be a string or string array")
        })?;
        values.push(item.to_string());
    }
    Ok(values)
}

/// Scope/model-id lists are trimmed and must not contain blanks. Arguments and
/// environment values keep their exact bytes.
fn parse_scope_list(
    project: &str,
    backend: &str,
    value: Option<&Value>,
) -> Result<Vec<String>, String> {
    let values = parse_string_list(project, backend, value)?;
    let mut scoped = Vec::new();
    for value in values {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            return Err(format!(
                "Backend {project:?}/{backend:?} scope values must be non-empty strings"
            ));
        }
        scoped.push(trimmed.to_string());
    }
    Ok(scoped)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn repo_root() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..")
    }

    fn parse(contents: &str) -> Result<Registry, String> {
        Registry::parse_str(contents)
    }

    #[test]
    fn runtime_example_parses_with_expected_backends() {
        let path = repo_root().join("docs/runtime-instances.toml.example");
        let registry = Registry::load(&path).expect("runtime example parses");
        let project = registry.get("my-project").expect("my-project");
        let keys: Vec<&str> = project
            .backends
            .iter()
            .map(|(key, _)| key.as_str())
            .collect();
        assert_eq!(keys, vec!["docs", "issues", "hindsight", "code", "serena"]);
        assert_eq!(project.backend("code").unwrap().timeout_seconds, 180.0);
        assert!(project.backend("serena").unwrap().workspace_routing);
        assert_eq!(
            project.backend("hindsight").unwrap().scope_tags,
            vec!["my-project"]
        );
    }

    #[test]
    fn native_example_parses_the_canonical_serena_supervisor() {
        let path = repo_root().join("docs/native-instances.toml.example");
        let registry = Registry::load(&path).expect("native example parses");
        let serena = registry
            .get("my-project")
            .and_then(|project| project.backend("serena"))
            .expect("serena");
        assert_eq!(serena.kind, BackendKind::Http);
        let supervisor = serena.supervisor.as_ref().expect("supervisor");
        assert!(serena.workspace_routing);
        assert!(serena.url.is_none());
        assert!(supervisor.command.contains(&"{port}".to_string()));
        assert!(supervisor.command.contains(&"{workspace}".to_string()));
        assert_eq!(supervisor.allowed_roots.len(), 2);
        assert_eq!(supervisor.port_base, 19_000);
        assert_eq!(supervisor.idle_ttl_s, 1_800.0);
        assert_eq!(supervisor.max_processes, Some(3));
    }

    #[test]
    fn python_rollback_example_keeps_the_legacy_url_relay() {
        let path = repo_root().join("docs/native-instances.python-rollback.toml.example");
        let registry = Registry::load(&path).expect("rollback example parses");
        let serena = registry
            .get("my-project")
            .and_then(|project| project.backend("serena"))
            .expect("serena");
        assert_eq!(serena.kind, BackendKind::Http);
        assert!(serena.supervisor.is_none());
        assert!(serena.workspace_routing);
        assert_eq!(
            serena.url.as_deref(),
            Some("http://127.0.0.1:8893/mcp/my-project")
        );
    }

    #[test]
    fn stdio_shared_key_round_trips_and_rejects_empty_values() {
        let registry = parse(
            r#"
[instances.demo.backends.serena]
kind = "stdio"
workspace_routing = false
command = "/opt/serena"
shared_key = "family"
"#,
        )
        .unwrap();
        assert_eq!(
            registry
                .get("demo")
                .unwrap()
                .backend("serena")
                .unwrap()
                .shared_key,
            Some("family".to_string())
        );

        let error = parse(
            r#"
[instances.demo.backends.serena]
kind = "stdio"
workspace_routing = false
command = "/opt/serena"
shared_key = ""
"#,
        )
        .unwrap_err();
        assert!(error.contains("shared_key must be a non-empty string"));
    }

    #[test]
    fn preserves_backend_order() {
        let registry = parse(
            r#"
[instances.demo.backends.zeta]
kind = "http"
url = "http://127.0.0.1:1/mcp"
[instances.demo.backends.alpha]
kind = "http"
url = "http://127.0.0.1:2/mcp"
"#,
        )
        .unwrap();
        let keys: Vec<&str> = registry.projects[0]
            .1
            .backends
            .iter()
            .map(|(key, _)| key.as_str())
            .collect();
        assert_eq!(keys, vec!["zeta", "alpha"]);
    }

    #[test]
    fn legacy_endpoint_uses_host_and_default_timeout() {
        let registry = parse(
            r#"
[instances.kubernaut]
endpoint = "http://127.0.0.1:9001/mcp/kubernaut"
"#,
        )
        .unwrap();
        let project = registry.get("kubernaut").unwrap();
        assert_eq!(project.backends.len(), 1);
        let (key, spec) = &project.backends[0];
        assert_eq!(key, "host");
        assert_eq!(spec.timeout_seconds, 60.0);
    }

    #[test]
    fn serena_supervisor_config_reuses_the_existing_backend_table() {
        let registry = parse(
            r#"
[instances.demo.backends.serena]
kind = "http"
workspace_routing = true
command = "/opt/serena"
args = ["start-mcp-server", "--transport", "streamable-http", "--port", "{port}", "--project", "{workspace}"]
allowed_roots = ["/checkout/one", "/checkout/two"]
port_base = 20000
port_span = 40
idle_ttl_s = 90
max_processes = 2
ready_timeout_s = 12
liveness_timeout_s = 3
liveness_cache_s = 7
recovery_command = ["/usr/bin/pkill", "-9", "-f", "{workspace}"]
env = { SERENA_HOME = "/tmp/serena" }
"#,
        )
        .unwrap();
        let spec = registry.get("demo").unwrap().backend("serena").unwrap();
        assert!(spec.workspace_routing);
        assert!(spec.url.is_none());
        let supervisor = spec.supervisor.as_ref().expect("supervisor");
        assert_eq!(supervisor.command[0], "/opt/serena");
        assert!(supervisor.command.contains(&"{port}".to_string()));
        assert_eq!(
            supervisor.allowed_roots,
            vec!["/checkout/one", "/checkout/two"]
        );
        assert_eq!(supervisor.port_base, 20_000);
        assert_eq!(supervisor.port_span, 40);
        assert_eq!(supervisor.idle_ttl_s, 90.0);
        assert_eq!(supervisor.max_processes, Some(2));
        assert_eq!(supervisor.ready_timeout_s, 12.0);
        assert_eq!(supervisor.liveness_timeout_s, 3.0);
        assert_eq!(supervisor.liveness_cache_s, 7.0);
        assert_eq!(
            supervisor.recovery_command,
            vec!["/usr/bin/pkill", "-9", "-f", "{workspace}"]
        );
        let error = parse(
            "[instances.demo.backends.serena]\nkind=\"http\"\ncommand=\"/opt/serena\"\nargs=[\"--port\",\"{port}\"]\nallowed_roots=[\"/checkout\"]\nrecovery_command=\"pkill -9 -f {workspace}\"\n",
        )
        .unwrap_err();
        assert!(
            error.contains("recovery_command must be a string array"),
            "{error}"
        );
        assert_eq!(supervisor.env["SERENA_HOME"], "/tmp/serena");
        assert_eq!(supervisor.call_wait_timeout_s, None);
        assert_eq!(
            supervisor.restart_loop_threshold,
            SerenaSupervisorSpec::DEFAULT_RESTART_LOOP_THRESHOLD
        );
    }

    #[test]
    fn call_wait_and_restart_loop_keys_parse_with_guards() {
        let registry = parse(
            r#"
[instances.demo.backends.serena]
kind = "http"
workspace_routing = true
command = "/opt/serena"
args = ["--port", "{port}", "--project", "{workspace}"]
allowed_roots = ["/checkout"]
call_wait_timeout_s = 90
restart_loop_threshold = 5
"#,
        )
        .unwrap();
        let supervisor = registry
            .get("demo")
            .unwrap()
            .backend("serena")
            .unwrap()
            .supervisor
            .as_ref()
            .expect("supervisor");
        assert_eq!(supervisor.call_wait_timeout_s, Some(90.0));
        assert_eq!(supervisor.restart_loop_threshold, 5);

        for (config, marker) in [
            (
                "[instances.demo.backends.serena]\nkind=\"http\"\ncommand=\"/opt/serena\"\nargs=[\"--port\",\"{port}\"]\nallowed_roots=[\"/c\"]\ncall_wait_timeout_s=0\n",
                "call_wait_timeout_s must be a positive number",
            ),
            (
                "[instances.demo.backends.serena]\nkind=\"http\"\ncommand=\"/opt/serena\"\nargs=[\"--port\",\"{port}\"]\nallowed_roots=[\"/c\"]\ncall_wait_timeout_s=1e30\n",
                "call_wait_timeout_s must be a usable duration",
            ),
            (
                "[instances.demo.backends.serena]\nkind=\"http\"\ncommand=\"/opt/serena\"\nargs=[\"--port\",\"{port}\"]\nallowed_roots=[\"/c\"]\ncall_wait_timeout_s=1e19\n",
                "call_wait_timeout_s must be at most",
            ),
            (
                "[instances.demo.backends.serena]\nkind=\"http\"\ncommand=\"/opt/serena\"\nargs=[\"--port\",\"{port}\"]\nallowed_roots=[\"/c\"]\nrestart_loop_threshold=0\n",
                "restart_loop_threshold must be an integer between 1 and 64",
            ),
            (
                "[instances.demo.backends.serena]\nkind=\"http\"\ncommand=\"/opt/serena\"\nargs=[\"--port\",\"{port}\"]\nallowed_roots=[\"/c\"]\nrestart_loop_threshold=65\n",
                "restart_loop_threshold must be an integer between 1 and 64",
            ),
            (
                "[instances.demo.backends.serena]\nkind=\"http\"\nurl=\"http://127.0.0.1:8912/mcp\"\ncall_wait_timeout_s=60\n",
                "call_wait_timeout_s requires a supervisor command",
            ),
            (
                "[instances.demo.backends.serena]\nkind=\"http\"\nurl=\"http://127.0.0.1:8912/mcp\"\nrestart_loop_threshold=3\n",
                "restart_loop_threshold requires a supervisor command",
            ),
        ] {
            let error = parse(config).unwrap_err();
            assert!(error.contains(marker), "expected {marker:?} in {error:?}");
        }
    }

    // CodeRabbit, PR #354: the adapter-resolved call-wait budget must not
    // split the shared supervisor identity; the supervisor-consumed
    // restart-loop threshold must.
    #[test]
    fn deployment_key_ignores_call_wait_but_keeps_restart_loop_threshold() {
        let base = r#"
[instances.demo.backends.serena]
kind = "http"
workspace_routing = true
command = "/opt/serena"
args = ["--port", "{port}", "--project", "{workspace}"]
allowed_roots = ["/checkout"]
"#;
        let with_wait = format!("{base}call_wait_timeout_s = 60\n");
        let with_other_wait = format!("{base}call_wait_timeout_s = 90\n");
        let with_threshold = format!("{base}restart_loop_threshold = 5\n");

        let key = |config: &str| {
            let registry = parse(config).unwrap();
            registry
                .get("demo")
                .unwrap()
                .backend("serena")
                .unwrap()
                .supervisor
                .as_ref()
                .expect("supervisor")
                .deployment_key()
        };
        assert_eq!(
            key(base),
            key(&with_wait),
            "routes differing only in call_wait_timeout_s must share a supervisor"
        );
        assert_eq!(
            key(&with_wait),
            key(&with_other_wait),
            "any two explicit call-wait values must share a supervisor"
        );
        assert_ne!(
            key(base),
            key(&with_threshold),
            "restart_loop_threshold is supervisor-consumed and must stay in the key"
        );
    }

    // CodeRabbit, PR #354: settle_s feeds the spawn-cost/call-wait floors
    // whose Instant arithmetic overflows long before Duration does; cap it
    // like its positive-duration siblings.
    #[test]
    fn settle_s_is_capped_at_the_supervisor_timeout_bound() {
        let base = r#"
[instances.demo.backends.serena]
kind = "http"
workspace_routing = true
command = "/opt/serena"
args = ["--port", "{port}", "--project", "{workspace}"]
allowed_roots = ["/checkout"]
"#;
        let registry = parse(&format!("{base}settle_s = 86400\n")).unwrap();
        let supervisor = registry
            .get("demo")
            .unwrap()
            .backend("serena")
            .unwrap()
            .supervisor
            .as_ref()
            .expect("supervisor");
        assert_eq!(supervisor.freshness.settle_s, 86_400.0);

        let error = parse(&format!("{base}settle_s = 1e19\n")).unwrap_err();
        assert!(
            error.contains("settle_s must be at most"),
            "expected the settle_s cap in {error:?}"
        );

        // The five Duration-consuming freshness timeouts share the same
        // Instant-overflow class and the same cap (fresh-eyes round): one
        // representative rejection plus the shared-code receipt above.
        for key in [
            "activation_deadline_s",
            "queue_timeout_s",
            "barrier_timeout_s",
            "readiness_timeout_s",
            "probe_timeout_s",
        ] {
            let error = parse(&format!("{base}{key} = 1e19\n")).unwrap_err();
            assert!(
                error.contains(&format!("{key} must be at most")),
                "expected the {key} cap in {error:?}"
            );
        }
    }

    #[test]
    fn prewarm_roots_allowlist_parses_and_defaults_to_all_roots() {
        let registry = parse(
            r#"
[instances.demo.backends.serena]
kind = "http"
workspace_routing = true
command = "/opt/serena"
args = ["start-mcp-server", "--transport", "streamable-http", "--port", "{port}", "--project", "{workspace}"]
allowed_roots = ["/checkout/one", "/checkout/two"]
prewarm_roots = ["/checkout/two", "/checkout/one", "/checkout/two"]
"#,
        )
        .unwrap();
        let supervisor = registry
            .get("demo")
            .unwrap()
            .backend("serena")
            .unwrap()
            .supervisor
            .as_ref()
            .expect("supervisor");
        assert_eq!(
            supervisor.prewarm_roots,
            Some(vec![
                "/checkout/two".to_string(),
                "/checkout/one".to_string(),
                "/checkout/two".to_string(),
            ])
        );
        // Absent key keeps the unchanged default: prewarm every allowed root.
        let registry = parse(
            r#"
[instances.demo.backends.serena]
kind = "http"
command = "/opt/serena"
args = ["--port", "{port}"]
allowed_roots = ["/checkout"]
"#,
        )
        .unwrap();
        let supervisor = registry
            .get("demo")
            .unwrap()
            .backend("serena")
            .unwrap()
            .supervisor
            .as_ref()
            .expect("supervisor");
        assert_eq!(supervisor.prewarm_roots, None);

        // An empty allowlist is valid and means "prewarm nothing".
        let registry = parse(
            "[instances.demo.backends.serena]\nkind=\"http\"\ncommand=\"/opt/serena\"\nargs=[\"--port\",\"{port}\"]\nallowed_roots=[\"/checkout\"]\nprewarm_roots=[]\n",
        )
        .unwrap();
        let supervisor = registry
            .get("demo")
            .unwrap()
            .backend("serena")
            .unwrap()
            .supervisor
            .as_ref()
            .expect("supervisor");
        assert_eq!(supervisor.prewarm_roots, Some(Vec::new()));

        let error = parse(
            "[instances.demo.backends.serena]\nkind=\"http\"\ncommand=\"/opt/serena\"\nargs=[\"--port\",\"{port}\"]\nallowed_roots=[\"/checkout\"]\nprewarm_roots=[\" \"]\n",
        )
        .unwrap_err();
        assert!(
            error.contains("prewarm_roots entries must be non-empty"),
            "{error}"
        );

        // The key requires a supervisor command, like every other
        // supervisor-mode setting.
        let error = parse(
            "[instances.demo.backends.serena]\nkind=\"http\"\nurl=\"http://127.0.0.1:8893/mcp\"\nprewarm_roots=[\"/checkout\"]\n",
        )
        .unwrap_err();
        assert!(
            error.contains("prewarm_roots requires a supervisor command"),
            "{error}"
        );

        // Non-Serena backends reject the key.
        let error = parse(
            "[instances.demo.backends.docs]\nkind=\"http\"\nurl=\"http://127.0.0.1/mcp\"\nprewarm_roots=[\"/checkout\"]\n",
        )
        .unwrap_err();
        assert!(
            error.contains("prewarm_roots is only valid for a Serena supervisor workspace backend"),
            "{error}"
        );
    }

    #[test]
    fn deployment_key_ignores_prewarm_roots() {
        let base = SerenaSupervisorSpec {
            command: vec!["serena".into(), "--port".into(), "{port}".into()],
            recovery_command: Vec::new(),
            env: Default::default(),
            allowed_roots: vec!["/checkout".into()],
            port_base: 19_000,
            port_span: 200,
            auth_timeout_s: 5.0,
            idle_ttl_s: 1_800.0,
            lru_min_age_s: 900.0,
            max_processes: Some(3),
            prewarm_roots: None,
            call_wait_timeout_s: None,
            restart_loop_threshold: SerenaSupervisorSpec::DEFAULT_RESTART_LOOP_THRESHOLD,
            ready_timeout_s: 30.0,
            liveness_timeout_s: 15.0,
            liveness_cache_s: 30.0,
            freshness: Default::default(),
        };
        let drifted = SerenaSupervisorSpec {
            prewarm_roots: Some(vec!["/checkout".into()]),
            ..base.clone()
        };
        assert_eq!(base.deployment_key(), drifted.deployment_key());
    }

    #[test]
    fn serena_supervisor_defaults_match_the_python_multiplex() {
        let registry = parse(
            r#"
[instances.demo.backends.serena]
kind = "http"
command = "/opt/serena"
args = ["--port", "{port}"]
allowed_roots = ["/checkout"]
"#,
        )
        .unwrap();
        let supervisor = registry
            .get("demo")
            .unwrap()
            .backend("serena")
            .unwrap()
            .supervisor
            .as_ref()
            .unwrap();
        assert_eq!(supervisor.port_base, 19_000);
        assert_eq!(supervisor.port_span, 200);
        assert_eq!(supervisor.idle_ttl_s, 1_800.0);
        assert_eq!(supervisor.max_processes, Some(3));
        assert_eq!(supervisor.ready_timeout_s, 30.0);
        assert_eq!(supervisor.liveness_timeout_s, 15.0);
        assert_eq!(supervisor.liveness_cache_s, 30.0);
        assert!(supervisor.recovery_command.is_empty());
    }

    #[test]
    fn serena_freshness_config_round_trips_and_validates() {
        let registry = parse(
            r#"
[instances.demo.backends.serena]
kind = "http"
workspace_routing = true
command = "/opt/serena"
args = ["--port", "{port}", "--project", "{workspace}"]
allowed_roots = ["/checkout"]
invalidation_spool_dir = "/var/lib/engram/spool"
settle_s = 0
activation_deadline_s = 18
queue_timeout_s = 25
barrier_timeout_s = 4
readiness_symbol = "StableSymbol"
"#,
        )
        .unwrap();
        let freshness = &registry
            .get("demo")
            .unwrap()
            .backend("serena")
            .unwrap()
            .supervisor
            .as_ref()
            .unwrap()
            .freshness;
        assert_eq!(
            freshness.spool_dir.as_deref(),
            Some("/var/lib/engram/spool")
        );
        assert_eq!(
            freshness.barrier_dir.as_deref(),
            Some("/var/lib/engram/spool/.barrier"),
            "barrier_dir defaults under the spool like the Python multiplex"
        );
        assert_eq!(freshness.settle_s, 0.0);
        assert_eq!(freshness.activation_deadline_s, 18.0);
        assert_eq!(freshness.queue_timeout_s, 25.0);
        assert_eq!(freshness.barrier_timeout_s, 4.0);
        assert_eq!(freshness.readiness_symbol.as_deref(), Some("StableSymbol"));

        let error = parse(
            "[instances.demo.backends.serena]\nkind=\"http\"\ncommand=\"/opt/serena\"\nargs=[\"--port\",\"{port}\"]\nallowed_roots=[\"/checkout\"]\ninvalidation_spool_dir=\"/spool\"\n",
        )
        .unwrap_err();
        assert!(
            error.contains("requires a revision-correlated readiness probe"),
            "{error}"
        );
        let error = parse(
            "[instances.demo.backends.serena]\nkind=\"http\"\ncommand=\"/opt/serena\"\nargs=[\"--port\",\"{port}\"]\nallowed_roots=[\"/checkout\"]\nbarrier_dir=\"/spool/.barrier\"\n",
        )
        .unwrap_err();
        assert!(
            error.contains("barrier_dir requires invalidation_spool_dir"),
            "{error}"
        );

        let error = parse(
            "[instances.demo.backends.serena]\nkind=\"http\"\ncommand=\"/opt/serena\"\nargs=[\"--port\",\"{port}\"]\nallowed_roots=[\"/checkout\"]\nreadiness_symbol=\"Ready\"\n",
        )
        .unwrap_err();
        assert!(error.contains("require invalidation_spool_dir"), "{error}");
        let error = parse(
            "[instances.demo.backends.serena]\nkind=\"http\"\nurl=\"http://127.0.0.1:9/mcp\"\ninvalidation_spool_dir=\"/spool\"\n",
        )
        .unwrap_err();
        assert!(error.contains("requires a supervisor command"), "{error}");
        for (setting, expected) in [
            ("settle_s = -1", "settle_s must be a non-negative number"),
            (
                "settle_s = 1e30",
                "settle_s must be a non-negative number representable as a duration",
            ),
            (
                "activation_deadline_s = 0",
                "activation_deadline_s must be a positive number",
            ),
            (
                "invalidation_spool_dir = \" \"",
                "invalidation_spool_dir must be a non-empty string",
            ),
            (
                "readiness_file = \"\"",
                "readiness_file must be a non-empty string",
            ),
        ] {
            let error = parse(&format!(
                "[instances.demo.backends.serena]\nkind=\"http\"\ncommand=\"/opt/serena\"\nargs=[\"--port\",\"{{port}}\"]\nallowed_roots=[\"/checkout\"]\n{setting}\n"
            ))
            .unwrap_err();
            assert!(error.contains(expected), "{setting}: {error}");
        }
    }

    #[test]
    fn serena_supervisor_rejection_matrix() {
        let cases = [
            (
                "[instances.demo.backends.serena]\nkind=\"http\"\ncommand=\"/opt/serena\"\nargs=[\"--port\",\"{port}\"]\n",
                "requires at least one allowed_roots",
            ),
            (
                "[instances.demo.backends.serena]\nkind=\"http\"\ncommand=\"/opt/serena\"\nargs=[\"--port\",\"{port}\"]\nallowed_roots=[\" \"]\n",
                "allowed_roots entries must be non-empty",
            ),
            (
                "[instances.demo.backends.serena]\nkind=\"http\"\ncommand=\"/opt/serena\"\nargs=[\"--port\",\"19000\"]\nallowed_roots=[\"/c\"]\n",
                "must contain {port}",
            ),
            (
                "[instances.demo.backends.serena]\nkind=\"http\"\nurl=\"http://127.0.0.1:8893/mcp\"\ncommand=\"/opt/serena\"\nargs=[\"--port\",\"{port}\"]\nallowed_roots=[\"/c\"]\n",
                "cannot define both url and a supervisor command",
            ),
            (
                "[instances.demo.backends.serena]\nkind=\"http\"\nworkspace_routing=false\ncommand=\"/opt/serena\"\nargs=[\"--port\",\"{port}\"]\nallowed_roots=[\"/c\"]\n",
                "supervisor mode requires workspace_routing=true",
            ),
            (
                "[instances.demo.backends.docs]\nkind=\"http\"\nurl=\"http://127.0.0.1/mcp\"\nallowed_roots=[\"/c\"]\n",
                "allowed_roots is only valid",
            ),
            (
                "[instances.demo.backends.serena]\nkind=\"http\"\ncommand=\"/opt/serena\"\nargs=[\"--port\",\"{port}\"]\nallowed_roots=[\"/c\"]\nport_base=65500\nport_span=200\n",
                "valid port range",
            ),
            (
                "[instances.demo.backends.serena]\nkind=\"http\"\ncommand=\"/opt/serena\"\nargs=[\"--port\",\"{port}\"]\nallowed_roots=[\"/c\"]\nmax_processes=0\n",
                "max_processes",
            ),
            (
                "[instances.demo.backends.serena]\nkind=\"http\"\ncommand=\"/opt/serena\"\nargs=[\"--port\",\"{port}\"]\nallowed_roots=[\"/c\"]\nlru_min_age_s=0\n",
                "lru_min_age_s must be a positive number",
            ),
            (
                "[instances.demo.backends.serena]\nkind=\"http\"\ncommand=\"/opt/serena\"\nargs=[\"--port\",\"{port}\"]\nallowed_roots=[\"/c\"]\nlru_min_age_s=-1\n",
                "lru_min_age_s must be a positive number",
            ),
            (
                "[instances.demo.backends.serena]\nkind=\"http\"\ncommand=\"/opt/serena\"\nargs=[\"--port\",\"{port}\"]\nallowed_roots=[\"/c\"]\nlru_min_age_s=nan\n",
                "lru_min_age_s must be a positive number",
            ),
            (
                "[instances.demo.backends.serena]\nkind=\"http\"\ncommand=\"/opt/serena\"\nargs=[\"--port\",\"{port}\"]\nallowed_roots=[\"/c\"]\nready_timeout_s=1e30\n",
                "ready_timeout_s must be a usable duration",
            ),
            (
                "[instances.demo.backends.serena]\nkind=\"http\"\ncommand=\"/opt/serena\"\nargs=[\"--port\",\"{port}\"]\nallowed_roots=[\"/c\"]\nliveness_timeout_s=1e30\n",
                "liveness_timeout_s must be a usable duration",
            ),
            (
                "[instances.demo.backends.serena]\nkind=\"http\"\ncommand=\"/opt/serena\"\nargs=[\"--port\",\"{port}\"]\nallowed_roots=[\"/c\"]\nready_timeout_s=1e19\n",
                "ready_timeout_s must be at most",
            ),
            (
                "[instances.demo.backends.serena]\nkind=\"http\"\ncommand=\"/opt/serena\"\nargs=[\"--port\",\"{port}\"]\nallowed_roots=[\"/c\"]\nready_timeout_s=1e-20\n",
                "ready_timeout_s must be greater than zero",
            ),
            (
                "[instances.demo.backends.serena]\nkind=\"http\"\ncommand=\"/opt/serena\"\nargs=[\"--port\",\"{port}\",\"--project\",\"/fixed/checkout\"]\nallowed_roots=[\"/c\"]\n",
                "--project must be {workspace}",
            ),
            (
                "[instances.demo.backends.serena]\nkind=\"http\"\ncommand=\"/opt/serena\"\nargs=[\"--port\",\"{port}\",\"--project=/fixed\"]\nallowed_roots=[\"/c\"]\n",
                "--project must be {workspace}",
            ),
            (
                "[instances.demo.backends.serena]\nkind=\"http\"\ncommand=\"/opt/serena\"\nargs=[\"--port\",\"{port}\",\"--project\"]\nallowed_roots=[\"/c\"]\n",
                "--project must be {workspace}",
            ),
        ];
        for (contents, expected) in cases {
            let error = parse(contents).expect_err(contents);
            assert!(
                error.contains(expected),
                "expected {expected:?} in {error:?} for {contents:?}"
            );
        }
    }

    #[test]
    fn rejection_matrix() {
        let cases = [
            ("", "non-empty [instances]"),
            ("[instances.\"a/b\".backends.x]\nkind=\"http\"\nurl=\"http://127.0.0.1/mcp\"\n", "Invalid instance route"),
            ("[instances.demo]\nendpoint=\"http://127.0.0.1/mcp\"\n[instances.demo.backends.x]\nkind=\"http\"\nurl=\"http://127.0.0.1/mcp\"\n", "both endpoint and backends"),
            ("[instances.demo.backends.x]\nkind=\"grpc\"\n", "kind must be"),
            ("[instances.demo.backends.x]\nkind=\"http\"\nurl=\"ftp://example.com/x\"\n", "HTTP(S) URL"),
            ("[instances.demo.backends.x]\nkind=\"http\"\nurl=\"http://user:pass@example.com/x\"\n", "must not contain credentials"),
            ("[instances.demo.backends.hindsight]\nkind=\"http\"\nurl=\"http://127.0.0.1:8888/mcp/other\"\nallow_unscoped=true\n", "/mcp/shared-memory"),
            ("[instances.demo.backends.hindsight]\nkind=\"http\"\nurl=\"http://example.com/mcp/hindsight\"\nallow_unscoped=true\n", "must use HTTPS"),
            ("[instances.demo.backends.hindsight]\nkind=\"http\"\nurl=\"http://127.0.0.1:8888/mcp/hindsight\"\nallow_unscoped=false\n", "requires scope_tags"),
            ("[instances.demo.backends.hindsight]\nkind=\"stdio\"\ncommand=\"/opt/hindsight\"\n", "must use an HTTP Hindsight bank endpoint"),
            ("[instances.demo.backends.hindsight]\nkind=\"http\"\nurl=\"http://127.0.0.1:8888/mcp/hindsight\"\nscope_tags=[\"  \"]\n", "scope values must be non-empty"),
            ("[instances.demo.backends.hindsight]\nkind=\"http\"\nurl=\"http://127.0.0.1:8888/mcp/hindsight\"\nmental_model_ids=[\"\"]\nallow_unscoped=true\n", "scope values must be non-empty"),
            ("[instances.demo.backends.serena]\nkind=\"stdio\"\ncommand=\"/opt/serena\"\nworkspace_routing=true\n", "workspace_routing=true requires an HTTP Serena"),
            ("[instances.demo.backends.docs]\nkind=\"http\"\nurl=\"http://127.0.0.1/mcp\"\nheaders={ Authorization = 1 }\n", "headers must be a string-to-string table"),
            ("[instances.demo.backends.docs]\nkind=\"http\"\nurl=\"http://127.0.0.1/mcp\"\ntimeout_seconds=0\n", "timeout_seconds must be between"),
        ];
        for (contents, expected) in cases {
            let error = parse(contents).expect_err(contents);
            assert!(
                error.contains(expected),
                "expected {expected:?} in {error:?} for {contents:?}"
            );
        }
    }
}
