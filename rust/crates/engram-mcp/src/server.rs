//! HTTP transport for the MCP lifecycle slice.
//!
//! Shape is deliberately the same as the Python gateway: one endpoint per
//! project, SSE-framed JSON-RPC responses, `202` for notifications, and a
//! stable `initialize` result. Additions required by #211 are session ids,
//! `DELETE` termination, cancellation, and project-bound session isolation.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use axum::body::Bytes;
use axum::extract::{Path, Query, Request, State};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{json, Map, Value};

use crate::aggregate::{aggregate_tools_list, Aggregation};
use crate::backend::{is_write_tool, prepare_arguments, tool_error, BackendAdapter};
use crate::catalog::{zvec_rg_arguments, Catalog, Route};
use crate::error::TypedError;
use crate::freshness::{
    attach_freshness, freshness_for_static, now_ms, CatalogState, FreshnessEnvelope, FreshnessState,
};
use crate::metrics::MetricsLog;
use crate::protocol::{
    initialize_result, method_not_found_error, request_cancelled_error, tools_list_result,
};
use crate::serena::{WorkspaceAuthError, WorkspaceAuthorizer};
use crate::session::{request_id_key, BindWorkspace, SessionStore, MAX_SESSIONS_PER_PROJECT};
use crate::shaping::{coerce_max_answer_chars, normalize_recall_result, truncate_pattern_result};

pub const SESSION_HEADER: &str = "mcp-session-id";

/// Whether a non-`initialize` request must carry a session header.
///
/// MCP-compliant clients always use the header after `initialize`. `Optional`
/// matches the Python gateway's stateless behavior and is the runtime default;
/// `Required` is the opt-in strict policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionPolicy {
    Required,
    Optional,
}

/// One project route. Static projects carry a fixed catalog (slice-1 tests);
/// registry-backed projects aggregate HTTP backends.
#[derive(Clone)]
pub struct Project {
    pub name: String,
    pub tools: Vec<Value>,
    pub backends: Option<Arc<BackendSet>>,
    pub metrics: Option<Arc<MetricsLog>>,
}

pub struct BackendSet {
    pub adapters: Vec<(String, Arc<dyn BackendAdapter>)>,
    pub catalog: tokio::sync::RwLock<Catalog>,
    reservations: tokio::sync::RwLock<BTreeMap<String, Route>>,
    refresh_lock: tokio::sync::Mutex<()>,
    freshness: std::sync::Mutex<FreshnessState>,
    generation: AtomicU64,
    published_generation: AtomicU64,
    workspace_authorizer: Option<Arc<dyn WorkspaceAuthorizer>>,
}

struct FreshnessGuard<'a> {
    state: &'a std::sync::Mutex<FreshnessState>,
    previous: FreshnessState,
    published: bool,
}

impl Drop for FreshnessGuard<'_> {
    fn drop(&mut self) {
        if !self.published {
            *self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = self.previous.clone();
        }
    }
}

fn lock_freshness(
    state: &std::sync::Mutex<FreshnessState>,
) -> std::sync::MutexGuard<'_, FreshnessState> {
    state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl BackendSet {
    pub fn new(adapters: Vec<(String, Arc<dyn BackendAdapter>)>) -> Self {
        let workspace_authorizer = adapters
            .iter()
            .find_map(|(_, adapter)| adapter.workspace_authorizer());
        Self {
            adapters,
            catalog: tokio::sync::RwLock::new(Catalog::default()),
            reservations: tokio::sync::RwLock::new(BTreeMap::new()),
            refresh_lock: tokio::sync::Mutex::new(()),
            freshness: std::sync::Mutex::new(FreshnessState {
                state: Some(CatalogState::Refreshing),
                ..Default::default()
            }),
            generation: AtomicU64::new(0),
            published_generation: AtomicU64::new(0),
            workspace_authorizer,
        }
    }

    pub fn workspace_authorizer(&self) -> Option<Arc<dyn WorkspaceAuthorizer>> {
        self.workspace_authorizer.clone()
    }

    /// Idle eviction runs on request admission, matching the Python
    /// multiplex's per-request sweep. In-flight calls are lease-pinned.
    pub async fn evict_idle(&self) {
        for (_, adapter) in &self.adapters {
            adapter.evict_idle().await;
        }
    }

    /// Aggregate and publish only if no later-started refresh already won.
    /// Refreshes are serialized so a concurrent refresh cannot publish a
    /// catalog built from stale name reservations.
    pub async fn refresh(&self) -> (Aggregation, FreshnessState) {
        let _refresh = self.refresh_lock.lock().await;
        let start = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        let previous = {
            let mut state = lock_freshness(&self.freshness);
            let previous = state.clone();
            state.state = Some(CatalogState::Refreshing);
            previous
        };
        let mut guard = FreshnessGuard {
            state: &self.freshness,
            previous,
            published: false,
        };
        let reservations = self.reservations.read().await.clone();
        let mut aggregation = aggregate_tools_list(&self.adapters, &reservations).await;
        let mut catalog = self.catalog.write().await;
        let published_state = if self.published_generation.load(Ordering::SeqCst) < start {
            *catalog = aggregation.catalog.clone();
            *self.reservations.write().await = aggregation.reservations.clone();
            self.published_generation.store(start, Ordering::SeqCst);
            let state = FreshnessState {
                state: Some(CatalogState::Ready),
                generation: start,
                refreshed_at_ms: Some(now_ms()),
                backend_errors: aggregation.errors.clone(),
            };
            *lock_freshness(&self.freshness) = state.clone();
            guard.published = true;
            state
        } else {
            aggregation.catalog = catalog.clone();
            lock_freshness(&self.freshness).clone()
        };
        (aggregation, published_state)
    }

    pub fn freshness(&self, project: &str, workspace: Option<&str>) -> FreshnessEnvelope {
        let state = lock_freshness(&self.freshness).clone();
        FreshnessEnvelope::from_state(project, workspace, state)
    }

    #[cfg(test)]
    pub fn needs_flushing(&self) -> bool {
        lock_freshness(&self.freshness).state == Some(CatalogState::Refreshing)
    }
}

impl Project {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            tools: Vec::new(),
            backends: None,
            metrics: None,
        }
    }

    pub fn with_tools(name: impl Into<String>, tools: Vec<Value>) -> Self {
        Self {
            name: name.into(),
            tools,
            backends: None,
            metrics: None,
        }
    }

    pub fn with_backends(
        name: impl Into<String>,
        adapters: Vec<(String, Arc<dyn BackendAdapter>)>,
    ) -> Self {
        Self {
            name: name.into(),
            tools: Vec::new(),
            backends: Some(Arc::new(BackendSet::new(adapters))),
            metrics: None,
        }
    }

    /// Attach the process-wide call metrics sink. Tests and the static project
    /// constructors leave this unset.
    pub fn with_metrics(mut self, metrics: Arc<MetricsLog>) -> Self {
        self.metrics = Some(metrics);
        self
    }

    /// Supervised Serena owners for this project, deduplicated by pointer.
    pub fn serena_supervisors(&self) -> Vec<Arc<crate::serena::SerenaSupervisor>> {
        let mut supervisors = Vec::new();
        if let Some(backends) = &self.backends {
            for (_, adapter) in &backends.adapters {
                if let Some(supervisor) = adapter.serena_supervisor() {
                    if !supervisors
                        .iter()
                        .any(|existing| Arc::ptr_eq(existing, &supervisor))
                    {
                        supervisors.push(supervisor);
                    }
                }
            }
        }
        supervisors
    }

    /// Best-effort catalog warm-up. A dead backend is simply absent from the
    /// catalog; prewarm never fails the process.
    pub async fn prewarm(&self) {
        let Some(backends) = &self.backends else {
            return;
        };
        let aggregation = backends.refresh().await.0;
        for (backend, error) in &aggregation.errors {
            eprintln!(
                "engram-mcp: project {:?} backend {backend:?} prewarm failed: {error}",
                self.name
            );
        }
    }
}

struct AppState {
    projects: BTreeMap<String, Arc<Project>>,
    sessions: Mutex<SessionStore>,
    in_flight: Arc<Mutex<HashMap<(String, String), tokio_util::sync::CancellationToken>>>,
    policy: SessionPolicy,
    origins: OriginPolicy,
}

struct InFlightGuard {
    map: Arc<Mutex<HashMap<(String, String), tokio_util::sync::CancellationToken>>>,
    key: (String, String),
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if let Ok(mut map) = self.map.lock() {
            map.remove(&self.key);
        }
    }
}

/// DNS-rebinding defense. A browser-originated request is accepted only when
/// its `Origin` is explicitly configured or is itself a loopback origin.
/// Requests without `Origin` are native MCP clients and stay allowed by
/// default.
#[derive(Debug, Clone)]
pub struct OriginPolicy {
    pub allow_no_origin: bool,
    pub allowed_origins: Vec<String>,
}

impl Default for OriginPolicy {
    fn default() -> Self {
        Self {
            allow_no_origin: true,
            allowed_origins: Vec::new(),
        }
    }
}

impl OriginPolicy {
    pub fn allows(&self, headers: &HeaderMap) -> bool {
        match headers.get(header::ORIGIN) {
            None => self.allow_no_origin,
            Some(value) => value
                .to_str()
                .map(|origin| {
                    self.allowed_origins
                        .iter()
                        .any(|allowed| allowed.eq_ignore_ascii_case(origin))
                        || is_loopback_origin(origin)
                })
                .unwrap_or(false),
        }
    }
}

/// Build the project-scoped MCP router with the MCP-default session policy.
pub fn router(projects: impl IntoIterator<Item = Project>) -> Router {
    router_with_policy(projects, SessionPolicy::Required)
}

/// Build the router with an explicit session policy. Unknown project names
/// return 404 rather than falling through to another route.
pub fn router_with_policy(
    projects: impl IntoIterator<Item = Project>,
    policy: SessionPolicy,
) -> Router {
    router_with_options(projects, policy, OriginPolicy::default())
}

/// Build the router with explicit session and origin policy.
pub fn router_with_options(
    projects: impl IntoIterator<Item = Project>,
    policy: SessionPolicy,
    origins: OriginPolicy,
) -> Router {
    let projects: BTreeMap<String, Arc<Project>> = projects
        .into_iter()
        .map(|project| (project.name.clone(), Arc::new(project)))
        .collect();
    let max_sessions = MAX_SESSIONS_PER_PROJECT * projects.len().max(1);
    let state = Arc::new(AppState {
        projects,
        sessions: Mutex::new(SessionStore::with_max_sessions(max_sessions)),
        in_flight: Arc::new(Mutex::new(HashMap::new())),
        policy,
        origins,
    });

    Router::new()
        .route(
            "/mcp/{project}",
            get(get_endpoint)
                .post(post_endpoint)
                .delete(delete_endpoint),
        )
        .layer(middleware::from_fn_with_state(state.clone(), origin_guard))
        .with_state(state)
}

async fn origin_guard(
    State(state): State<Arc<AppState>>,
    request: Request,
    next: Next,
) -> Response {
    if state.origins.allows(request.headers()) && host_is_loopback(request.headers(), request.uri())
    {
        next.run(request).await
    } else {
        StatusCode::FORBIDDEN.into_response()
    }
}

/// A missing authority is accepted for minimal HTTP clients; a present
/// authority must be loopback. HTTP/2 carries it in the URI, HTTP/1.1 in the
/// `Host` header.
fn host_is_loopback(headers: &HeaderMap, uri: &axum::http::Uri) -> bool {
    match headers.get(header::HOST) {
        Some(value) => value.to_str().map(is_loopback_authority).unwrap_or(false),
        None => uri
            .authority()
            .map(|authority| is_loopback_authority(authority.as_str()))
            .unwrap_or(true),
    }
}

/// Loopback origins are safe by construction for a loopback-bound server. A
/// rebinding attack carries the attacker's external origin and is rejected.
fn is_loopback_origin(origin: &str) -> bool {
    let lower = origin.to_ascii_lowercase();
    let Some(rest) = lower
        .strip_prefix("http://")
        .or_else(|| lower.strip_prefix("https://"))
    else {
        return false;
    };
    let authority = rest.split('/').next().unwrap_or("");
    is_loopback_authority(authority)
}

fn is_loopback_authority(authority: &str) -> bool {
    let lower = authority.to_ascii_lowercase();
    let authority = lower.rsplit('@').next().unwrap_or(&lower);
    let host = if let Some(after_bracket) = authority.strip_prefix('[') {
        after_bracket.split(']').next().unwrap_or("")
    } else {
        authority.split(':').next().unwrap_or("")
    };
    matches!(
        host.trim_end_matches('.'),
        "localhost" | "127.0.0.1" | "::1"
    )
}

async fn get_endpoint(State(state): State<Arc<AppState>>, Path(project): Path<String>) -> Response {
    if !state.projects.contains_key(&project) {
        return StatusCode::NOT_FOUND.into_response();
    }
    (
        StatusCode::METHOD_NOT_ALLOWED,
        [(header::ALLOW, "POST, DELETE")],
    )
        .into_response()
}

async fn delete_endpoint(
    State(state): State<Arc<AppState>>,
    Path(project): Path<String>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let Some(configured) = state.projects.get(&project) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let mut authorized_workspace = None;
    if let (Some(raw), Some(authorizer)) = (
        query.get("workspace"),
        configured
            .backends
            .as_ref()
            .and_then(|backends| backends.workspace_authorizer()),
    ) {
        match authorizer.authorize(raw).await {
            Ok(workspace) => authorized_workspace = Some(workspace),
            Err(WorkspaceAuthError::Timeout) => return auth_timeout_response(),
            Err(WorkspaceAuthError::Denied(message)) => {
                return (StatusCode::FORBIDDEN, message).into_response()
            }
        }
    }
    if let Some(backends) = &configured.backends {
        backends.evict_idle().await;
    }
    let session_id = match session_header(&headers) {
        Ok(Some(session_id)) => session_id,
        Ok(None) | Err(()) => return StatusCode::BAD_REQUEST.into_response(),
    };

    let mut sessions = lock_sessions(&state);
    if !sessions.validate(&session_id, &project) {
        return StatusCode::NOT_FOUND.into_response();
    }
    if let Some(workspace) = authorized_workspace {
        if sessions
            .workspace(&session_id, &project)
            .is_some_and(|bound| bound != workspace)
        {
            return (
                StatusCode::CONFLICT,
                "MCP session is bound to another workspace",
            )
                .into_response();
        }
    }
    if sessions.remove(&session_id) {
        StatusCode::OK.into_response()
    } else {
        StatusCode::NOT_FOUND.into_response()
    }
}

async fn post_endpoint(
    State(state): State<Arc<AppState>>,
    Path(project): Path<String>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let Some(configured) = state.projects.get(&project) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Ok(message) = serde_json::from_slice::<Value>(&body) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let Some(method) = message.get("method").and_then(Value::as_str) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    // Python parity: an explicit `"id": null` is a notification.
    let message_id = message.get("id").filter(|value| !value.is_null()).cloned();

    // Workspace authorization happens at the HTTP boundary so an unauthorized
    // root keeps the Python contract: 403 for a denial, typed 503 for a
    // timed-out check. Backends without per-workspace routing keep the legacy
    // passthrough behavior.
    let raw_workspace = query.get("workspace").cloned();
    let authorizer = configured
        .backends
        .as_ref()
        .and_then(|backends| backends.workspace_authorizer());
    let managed_workspace = authorizer.is_some();
    let requested_workspace: Option<String> = match (raw_workspace.as_deref(), authorizer.clone()) {
        (Some(raw), Some(authorizer)) => match authorizer.authorize(raw).await {
            Ok(workspace) => Some(workspace),
            Err(WorkspaceAuthError::Timeout) => return auth_timeout_response(),
            Err(WorkspaceAuthError::Denied(message)) => {
                return (StatusCode::FORBIDDEN, message).into_response()
            }
        },
        _ => raw_workspace,
    };

    if let Some(backends) = &configured.backends {
        backends.evict_idle().await;
    }
    let mut session_id = match session_header(&headers) {
        Ok(session_id) => session_id,
        Err(()) if state.policy == SessionPolicy::Required => {
            return StatusCode::BAD_REQUEST.into_response()
        }
        Err(()) => None,
    };

    // A session presented on a route must belong to that route. In strict mode
    // unknown, deleted, or cross-project sessions are 404. In stateless parity
    // mode an unusable header is ignored, exactly as Python ignores it.
    if let Some(id) = &session_id {
        if !lock_sessions(&state).validate(id, &project) {
            if state.policy == SessionPolicy::Required {
                return StatusCode::NOT_FOUND.into_response();
            }
            session_id = None;
        }
    }

    if method == "initialize" {
        let Some(id) = message_id else {
            return StatusCode::ACCEPTED.into_response();
        };
        // Reuse a validated session instead of orphaning it; a reconnect loop
        // with a persisted session id must not grow the store.
        let new_session = if let Some(existing) = &session_id {
            if managed_workspace {
                if let Some(workspace) = &requested_workspace {
                    match lock_sessions(&state).bind_workspace(existing, &project, workspace) {
                        BindWorkspace::Bound | BindWorkspace::Unchanged => {}
                        BindWorkspace::Conflict => {
                            return (
                                StatusCode::CONFLICT,
                                "MCP session is bound to another workspace",
                            )
                                .into_response()
                        }
                        BindWorkspace::Unknown => return StatusCode::NOT_FOUND.into_response(),
                    }
                }
            }
            existing.clone()
        } else {
            let created = if managed_workspace {
                lock_sessions(&state).create_for_workspace(&project, requested_workspace.as_deref())
            } else {
                lock_sessions(&state).create(&project)
            };
            match created {
                Ok(new_session) => new_session,
                Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
            }
        };
        let Ok(header_value) = HeaderValue::from_str(&new_session) else {
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        };
        let mut response = sse(initialize_result(id));
        response
            .headers_mut()
            .insert(HeaderName::from_static(SESSION_HEADER), header_value);
        return response;
    }

    if session_id.is_none() && state.policy == SessionPolicy::Required {
        return StatusCode::BAD_REQUEST.into_response();
    }

    if method == "notifications/cancelled" {
        // MCP notifications must carry the protocol version and must not carry
        // a request id. Reject malformed envelopes before mutating state.
        if message.get("jsonrpc").and_then(Value::as_str) != Some("2.0")
            || message.get("id").is_some()
        {
            return StatusCode::BAD_REQUEST.into_response();
        }
        if let (Some(session_id), Some(request_id)) = (
            session_id.as_deref(),
            message
                .get("params")
                .and_then(|params| params.get("requestId")),
        ) {
            let key = request_id_key(request_id);
            let token = state
                .in_flight
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .get(&(session_id.to_string(), key))
                .cloned();
            if let Some(token) = token {
                // An in-flight call consumes its own cancellation entry, so a
                // later request id reuse starts clean.
                token.cancel();
                lock_sessions(&state).take_cancelled(session_id, request_id);
            } else {
                lock_sessions(&state).cancel(session_id, request_id);
            }
        }
        return StatusCode::ACCEPTED.into_response();
    }

    let Some(id) = message_id else {
        // Any other notification (including notifications/initialized) has no
        // response body by MCP contract.
        return StatusCode::ACCEPTED.into_response();
    };

    if !matches!(method, "ping" | "tools/list" | "tools/call") {
        return sse(method_not_found_error(id, method));
    }

    // Validate the cancellation envelope before binding a workspace: an
    // invalid notification must not leave the session pinned.
    let effective_workspace = if managed_workspace {
        if let (Some(session_id), Some(workspace)) = (session_id.as_deref(), &requested_workspace) {
            match lock_sessions(&state).bind_workspace(session_id, &project, workspace) {
                BindWorkspace::Bound | BindWorkspace::Unchanged => {}
                BindWorkspace::Conflict => {
                    return (
                        StatusCode::CONFLICT,
                        "MCP session is bound to another workspace",
                    )
                        .into_response()
                }
                BindWorkspace::Unknown => return StatusCode::NOT_FOUND.into_response(),
            }
        }
        let bound = requested_workspace.clone().or_else(|| {
            session_id
                .as_deref()
                .and_then(|session_id| lock_sessions(&state).workspace(session_id, &project))
        });
        if let (Some(workspace), Some(authorizer)) = (bound.as_deref(), authorizer.clone()) {
            if requested_workspace.is_none() {
                match authorizer.authorize(workspace).await {
                    Ok(canonical) if canonical == workspace => {}
                    Ok(_) => {
                        return (
                            StatusCode::CONFLICT,
                            "MCP session workspace is no longer authorized",
                        )
                            .into_response()
                    }
                    Err(WorkspaceAuthError::Timeout) => return auth_timeout_response(),
                    Err(WorkspaceAuthError::Denied(message)) => {
                        return (StatusCode::FORBIDDEN, message).into_response()
                    }
                }
            }
        }
        bound
    } else {
        // URL-relay routes keep the historical request-scoped forwarding and
        // never store the raw query on the session.
        requested_workspace.clone()
    };

    match method {
        "ping" => sse(json!({"jsonrpc": "2.0", "id": id, "result": {}})),
        "tools/list" => {
            if let Some(backends) = configured.backends.clone() {
                let (aggregation, published_state) = backends.refresh().await;
                for (backend, error) in &aggregation.errors {
                    eprintln!(
                        "engram-mcp: project {project:?} backend {backend:?} unavailable: {error}"
                    );
                }
                let freshness = FreshnessEnvelope::from_state(&project, None, published_state);
                let mut payload = tools_list_result(id, &aggregation.catalog.tools);
                attach_to_payload(&mut payload, &freshness);
                sse(payload)
            } else {
                let freshness = freshness_for_static(&project, None);
                let mut payload = tools_list_result(id, &configured.tools);
                attach_to_payload(&mut payload, &freshness);
                sse(payload)
            }
        }
        "tools/call" => {
            if configured.backends.is_none() {
                let cancelled = session_id
                    .as_deref()
                    .map(|session_id| lock_sessions(&state).take_cancelled(session_id, &id))
                    .unwrap_or(false);
                if cancelled {
                    return sse(request_cancelled_error(id));
                }
                return sse(method_not_found_error(
                    id,
                    "tools/call is not available for static projects",
                ));
            }
            let backends = configured.backends.clone().expect("checked above");
            // Python has no refresh busy state: serve the last published
            // catalog while a refresh runs. Freshness metadata reports the
            // in-progress state instead of rejecting the call.
            let workspace = effective_workspace.as_deref();
            let params = message.get("params");
            let tool_name = params
                .and_then(|params| params.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("");
            // Python: `arguments = params.get("arguments") or {}`.
            let arguments = params
                .and_then(|params| params.get("arguments"))
                .filter(|value| !json_falsy(value))
                .cloned()
                .unwrap_or_else(|| json!({}));
            let request_key = request_id_key(&id);
            // Resolve the route and freshness from one catalog snapshot so
            // cancellation classification and dispatch cannot disagree.
            let (route, freshness) = {
                let catalog = backends.catalog.read().await;
                let route = catalog.route(tool_name).cloned();
                let freshness = backends.freshness(&project, workspace);
                (route, freshness)
            };
            let dispatched_write = route
                .as_ref()
                .map(|(_, raw_name)| is_write_tool(raw_name))
                .unwrap_or(false);
            if let Some(session_id) = session_id.clone() {
                let token = tokio_util::sync::CancellationToken::new();
                let key = (session_id.clone(), request_key);
                state
                    .in_flight
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .insert(key.clone(), token.clone());
                let _guard = InFlightGuard {
                    map: Arc::clone(&state.in_flight),
                    key,
                };
                // A cancellation that arrived before token registration is
                // consumed here; one that arrives after registration cancels
                // the token and is observed by select!.
                if lock_sessions(&state).take_cancelled(&session_id, &id) {
                    return sse(request_cancelled_error(id));
                }
                let call_id = id.clone();
                tokio::select! {
                    result = handle_backend_call(
                        &backends,
                        call_id,
                        BackendCall {
                            project: &project,
                            metrics: configured.metrics.as_deref(),
                            tool_name,
                            arguments,
                            workspace,
                            route,
                            freshness,
                        },
                    ) => result,
                    _ = token.cancelled() => cancelled_response(
                        id.clone(),
                        dispatched_write,
                        workspace,
                    ),
                }
            } else {
                handle_backend_call(
                    &backends,
                    id,
                    BackendCall {
                        project: &project,
                        metrics: configured.metrics.as_deref(),
                        tool_name,
                        arguments,
                        workspace,
                        route,
                        freshness,
                    },
                )
                .await
            }
        }
        _ => sse(method_not_found_error(id, method)),
    }
}

struct BackendCall<'a> {
    project: &'a str,
    metrics: Option<&'a MetricsLog>,
    tool_name: &'a str,
    arguments: Value,
    workspace: Option<&'a str>,
    route: Option<Route>,
    freshness: FreshnessEnvelope,
}

async fn handle_backend_call(backends: &BackendSet, id: Value, call: BackendCall<'_>) -> Response {
    let BackendCall {
        project,
        metrics,
        tool_name,
        arguments,
        workspace,
        route,
        freshness,
    } = call;
    let Some((backend_key, raw_name)) = route else {
        return tool_result(
            id,
            tool_error(format!(
                "Unknown tool: {tool_name:?} (never existed, or its backend is currently down)"
            )),
            &freshness,
        );
    };
    let Some((_, adapter)) = backends
        .adapters
        .iter()
        .find(|(key, _)| key == &backend_key)
    else {
        return tool_result(
            id,
            tool_error(format!(
                "Backend {backend_key:?} for tool {tool_name:?} is not wired up"
            )),
            &freshness,
        );
    };

    // Python forwards a workspace-routed call without `?workspace`; only an
    // upstream typed `workspace_unbound` becomes a 409.

    let pattern_alias = tool_name == "search_for_pattern" && raw_name == "zvec_grep_rg";
    let outcome = if pattern_alias {
        let max_answer_chars = coerce_max_answer_chars(arguments.get("max_answer_chars"));
        let empty = Map::new();
        match zvec_rg_arguments(arguments.as_object().unwrap_or(&empty), workspace) {
            Ok(arguments) => adapter
                .call_tool(&raw_name, arguments)
                .await
                .map(|result| truncate_pattern_result(result, max_answer_chars)),
            Err(error) => {
                if let Some(metrics) = metrics {
                    metrics.record_error(project, &backend_key, tool_name);
                }
                return tool_result(
                    id,
                    tool_error(format!("search_for_pattern failed: {error}")),
                    &freshness,
                );
            }
        }
    } else {
        let arguments = prepare_arguments(&raw_name, arguments);
        if workspace.is_some() && adapter.supports_workspace() {
            adapter
                .call_tool_with_workspace(&raw_name, arguments, workspace.unwrap_or_default())
                .await
        } else {
            adapter.call_tool(&raw_name, arguments).await
        }
    };

    match outcome {
        Ok(mut result) => {
            if raw_name == "recall" || raw_name.ends_with("_recall") {
                result = normalize_recall_result(result);
            }
            if let Some(metrics) = metrics {
                metrics.record_result(project, &backend_key, tool_name, &result);
            }
            tool_result(id, result, &freshness)
        }
        Err(error) => {
            if let Some(metrics) = metrics {
                metrics.record_error(project, &backend_key, tool_name);
            }
            if let Some(typed) = error.typed {
                typed_response(id, typed)
            } else if pattern_alias {
                tool_result(
                    id,
                    tool_error(format!("search_for_pattern failed: {}", error.message)),
                    &freshness,
                )
            } else if error.uncertain && is_write_tool(&raw_name) {
                typed_response(
                    id,
                    TypedError::outcome_unknown(workspace.map(str::to_string))
                        .with_epoch(freshness.generation),
                )
            } else {
                tool_result(
                    id,
                    tool_error(format!("backend '{backend_key}' failed: {}", error.message)),
                    &freshness,
                )
            }
        }
    }
}

fn tool_result(id: Value, mut result: Value, freshness: &FreshnessEnvelope) -> Response {
    attach_freshness(&mut result, freshness);
    sse(json!({"jsonrpc": "2.0", "id": id, "result": result}))
}

fn attach_to_payload(payload: &mut Value, freshness: &FreshnessEnvelope) {
    if let Some(result) = payload.get_mut("result") {
        attach_freshness(result, freshness);
    }
}

fn cancelled_response(id: Value, dispatched_write: bool, workspace: Option<&str>) -> Response {
    if dispatched_write {
        return typed_response(
            id,
            TypedError::outcome_unknown(workspace.map(str::to_string)),
        );
    }
    sse(request_cancelled_error(id))
}

fn typed_response(id: Value, error: TypedError) -> Response {
    let status =
        StatusCode::from_u16(error.kind.http_status()).unwrap_or(StatusCode::SERVICE_UNAVAILABLE);
    let mut response = (status, Json(error.payload(id))).into_response();
    for (name, value) in error.headers() {
        if let (Ok(name), Ok(value)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(&value),
        ) {
            response.headers_mut().insert(name, value);
        }
    }
    response
}

fn json_falsy(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::Bool(value) => !*value,
        Value::Number(value) => value.as_f64().is_some_and(|value| value == 0.0),
        Value::String(value) => value.is_empty(),
        Value::Array(value) => value.is_empty(),
        Value::Object(value) => value.is_empty(),
    }
}

fn session_header(headers: &HeaderMap) -> Result<Option<String>, ()> {
    match headers.get(SESSION_HEADER) {
        None => Ok(None),
        Some(value) => value
            .to_str()
            .map(|value| Some(value.to_string()))
            .map_err(|_| ()),
    }
}

fn lock_sessions(state: &AppState) -> MutexGuard<'_, SessionStore> {
    state
        .sessions
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn auth_timeout_response() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        [
            (
                HeaderName::from_static("x-engram-error"),
                HeaderValue::from_static("workspace_auth_timeout"),
            ),
            (header::RETRY_AFTER, HeaderValue::from_static("1")),
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            ),
        ],
        Json(json!({"detail": "workspace authorization check timed out; retry"})),
    )
        .into_response()
}

fn sse(value: Value) -> Response {
    let body = format!("event: message\ndata: {value}\n\n");
    ([(header::CONTENT_TYPE, "text/event-stream")], body).into_response()
}

/// Convenience for tests and future registry wiring: a tool definition with
/// the minimal JSON Schema shape MCP clients accept.
pub fn tool_definition(name: &str, description: &str) -> Value {
    json!({
        "name": name,
        "description": description,
        "inputSchema": { "type": "object", "properties": {} }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::BackendError;
    use async_trait::async_trait;
    use std::sync::atomic::AtomicUsize;
    use tower::util::ServiceExt;

    #[test]
    fn tool_definition_has_required_fields() {
        let tool = tool_definition("alpha_search", "Alpha search");
        assert_eq!(tool["name"], "alpha_search");
        assert_eq!(tool["inputSchema"]["type"], "object");
    }

    struct SlowBackend {
        current: Arc<AtomicUsize>,
        max: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl BackendAdapter for SlowBackend {
        async fn list_tools(&self) -> Result<Vec<Value>, BackendError> {
            let current = self.current.fetch_add(1, Ordering::SeqCst) + 1;
            self.max.fetch_max(current, Ordering::SeqCst);
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            self.current.fetch_sub(1, Ordering::SeqCst);
            Ok(vec![tool_definition("recall", "recall")])
        }

        async fn call_tool(&self, _name: &str, _arguments: Value) -> Result<Value, BackendError> {
            Ok(json!({}))
        }
    }

    struct PanicOnce {
        calls: AtomicUsize,
    }

    #[async_trait]
    impl BackendAdapter for PanicOnce {
        async fn list_tools(&self) -> Result<Vec<Value>, BackendError> {
            if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                Ok(vec![tool_definition("recall", "recall")])
            } else {
                panic!("adapter panic during refresh")
            }
        }

        async fn call_tool(&self, _name: &str, _arguments: Value) -> Result<Value, BackendError> {
            Ok(json!({}))
        }
    }

    struct WorkspaceAdapter {
        authorizer: Arc<dyn crate::serena::WorkspaceAuthorizer>,
        seen: Arc<Mutex<Vec<String>>>,
        tools: Vec<Value>,
    }

    #[async_trait]
    impl BackendAdapter for WorkspaceAdapter {
        async fn list_tools(&self) -> Result<Vec<Value>, BackendError> {
            Ok(self.tools.clone())
        }

        async fn call_tool(&self, name: &str, _arguments: Value) -> Result<Value, BackendError> {
            Ok(json!({"content": [{"type": "text", "text": name}], "isError": false}))
        }

        async fn call_tool_with_workspace(
            &self,
            name: &str,
            _arguments: Value,
            workspace: &str,
        ) -> Result<Value, BackendError> {
            self.seen.lock().unwrap().push(workspace.to_string());
            Ok(json!({
                "content": [{"type": "text", "text": format!("{name}@{workspace}")}],
                "isError": false
            }))
        }

        fn supports_workspace(&self) -> bool {
            true
        }

        fn workspace_authorizer(&self) -> Option<Arc<dyn crate::serena::WorkspaceAuthorizer>> {
            Some(Arc::clone(&self.authorizer))
        }
    }

    struct TimeoutAuthorizer;

    #[async_trait]
    impl crate::serena::WorkspaceAuthorizer for TimeoutAuthorizer {
        async fn authorize(
            &self,
            _raw_workspace: &str,
        ) -> Result<String, crate::serena::WorkspaceAuthError> {
            Err(crate::serena::WorkspaceAuthError::Timeout)
        }
    }

    fn workspace_temp_dir(label: &str) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!(
            "engram-server-workspace-{label}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        std::fs::canonicalize(path).unwrap()
    }

    fn workspace_project(
        roots: &[String],
        tools: Vec<Value>,
    ) -> (Project, Arc<Mutex<Vec<String>>>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let authorizer: Arc<dyn crate::serena::WorkspaceAuthorizer> =
            Arc::new(crate::serena::SerenaWorkspaceAuthorizer::new(roots).unwrap());
        let adapter: Arc<dyn BackendAdapter> = Arc::new(WorkspaceAdapter {
            authorizer,
            seen: Arc::clone(&seen),
            tools,
        });
        (
            Project::with_backends("alpha", vec![("serena".into(), adapter)]),
            seen,
        )
    }

    #[tokio::test]
    async fn workspace_outside_the_allowlist_is_a_403_with_the_python_message() {
        let root = workspace_temp_dir("denied");
        let outside = workspace_temp_dir("outside");
        let (project, _) = workspace_project(&[root.to_string_lossy().into_owned()], vec![]);
        let app = router([project]);
        let response = app
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri(format!(
                        "/mcp/alpha?workspace={}",
                        urlencoding(&outside.to_string_lossy())
                    ))
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(
                        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&body),
            "workspace is outside the configured Serena root allowlist"
        );
    }

    #[tokio::test]
    async fn blank_workspace_uses_the_python_absolute_path_message() {
        let root = workspace_temp_dir("blank");
        let (project, _) = workspace_project(&[root.to_string_lossy().into_owned()], vec![]);
        let app = router([project]);
        let response = app
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/mcp/alpha?workspace=")
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(
                        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&body),
            "workspace must be an absolute authorized checkout path"
        );
    }

    #[tokio::test]
    async fn authorization_timeout_is_a_typed_503_not_a_denial() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let adapter: Arc<dyn BackendAdapter> = Arc::new(WorkspaceAdapter {
            authorizer: Arc::new(TimeoutAuthorizer),
            seen,
            tools: vec![],
        });
        let project = Project::with_backends("alpha", vec![("serena".into(), adapter)]);
        let app = router([project]);
        let response = app
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/mcp/alpha?workspace=%2Fwork")
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(
                        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            response.headers()["x-engram-error"],
            "workspace_auth_timeout"
        );
        assert_eq!(response.headers()["retry-after"], "1");
    }

    #[tokio::test]
    async fn a_session_cannot_move_between_workspaces() {
        let alpha = workspace_temp_dir("alpha");
        let beta = workspace_temp_dir("beta");
        let (project, seen) = workspace_project(
            &[
                alpha.to_string_lossy().into_owned(),
                beta.to_string_lossy().into_owned(),
            ],
            vec![tool_definition("find_symbol", "find")],
        );
        project.prewarm().await;
        let app = router([project]);
        let init = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri(format!(
                        "/mcp/alpha?workspace={}",
                        urlencoding(&alpha.to_string_lossy())
                    ))
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(
                        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(init.status(), StatusCode::OK);
        let session = init.headers()[SESSION_HEADER].to_str().unwrap().to_string();

        let moved = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri(format!(
                        "/mcp/alpha?workspace={}",
                        urlencoding(&beta.to_string_lossy())
                    ))
                    .header("content-type", "application/json")
                    .header(SESSION_HEADER, &session)
                    .body(axum::body::Body::from(
                        json!({
                            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
                            "params": {"name": "find_symbol", "arguments": {}}
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(moved.status(), StatusCode::CONFLICT);
        assert!(seen.lock().unwrap().is_empty());

        // Re-initializing an already-bound session for another workspace is
        // also a conflict; it must not silently keep routing to alpha.
        let rebound = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri(format!(
                        "/mcp/alpha?workspace={}",
                        urlencoding(&beta.to_string_lossy())
                    ))
                    .header("content-type", "application/json")
                    .header(SESSION_HEADER, &session)
                    .body(axum::body::Body::from(
                        json!({"jsonrpc": "2.0", "id": 9, "method": "initialize"}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(rebound.status(), StatusCode::CONFLICT);

        let outside = workspace_temp_dir("delete-outside");
        let denied_delete = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method("DELETE")
                    .uri(format!(
                        "/mcp/alpha?workspace={}",
                        urlencoding(&outside.to_string_lossy())
                    ))
                    .header(SESSION_HEADER, &session)
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(denied_delete.status(), StatusCode::FORBIDDEN);
        let conflicting_delete = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method("DELETE")
                    .uri(format!(
                        "/mcp/alpha?workspace={}",
                        urlencoding(&beta.to_string_lossy())
                    ))
                    .header(SESSION_HEADER, &session)
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(conflicting_delete.status(), StatusCode::CONFLICT);

        // Without a workspace query, the bound workspace is reused.
        let bound = app
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/mcp/alpha")
                    .header("content-type", "application/json")
                    .header(SESSION_HEADER, &session)
                    .body(axum::body::Body::from(
                        json!({
                            "jsonrpc": "2.0", "id": 3, "method": "tools/call",
                            "params": {"name": "find_symbol", "arguments": {}}
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bound.status(), StatusCode::OK);
        assert_eq!(
            seen.lock().unwrap().as_slice(),
            [alpha.to_string_lossy().into_owned()]
        );
    }

    fn urlencoding(value: &str) -> String {
        value
            .bytes()
            .map(|byte| match byte {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                    (byte as char).to_string()
                }
                other => format!("%{other:02X}"),
            })
            .collect()
    }

    #[tokio::test]
    async fn refresh_returns_the_same_freshness_snapshot_it_publishes() {
        let set = Arc::new(BackendSet::new(vec![(
            "docs".into(),
            Arc::new(SlowBackend {
                current: Arc::new(AtomicUsize::new(0)),
                max: Arc::new(AtomicUsize::new(0)),
            }) as Arc<dyn BackendAdapter>,
        )]));
        let (_aggregation, published) = set.refresh().await;
        let current = set.freshness("alpha", None);
        assert_eq!(published.generation, current.generation);
        assert_eq!(published.state, Some(CatalogState::Ready));
        assert_eq!(published.refreshed_at_ms, current.refreshed_at_ms);
        assert_eq!(published.backend_errors, current.backend_errors);
    }

    #[tokio::test]
    async fn refresh_panic_restores_the_previous_freshness_state() {
        let set = Arc::new(BackendSet::new(vec![(
            "docs".into(),
            Arc::new(PanicOnce {
                calls: AtomicUsize::new(0),
            }) as Arc<dyn BackendAdapter>,
        )]));
        set.refresh().await;
        assert!(!set.needs_flushing());
        let generation = set.freshness("alpha", None).generation;

        let refreshing = Arc::clone(&set);
        let outcome = tokio::spawn(async move { refreshing.refresh().await }).await;
        assert!(
            outcome.is_err(),
            "adapter panic must abort the refresh task"
        );

        assert!(!set.needs_flushing());
        let freshness = set.freshness("alpha", None);
        assert_eq!(freshness.state, CatalogState::Ready);
        assert_eq!(freshness.generation, generation);
    }

    #[tokio::test]
    async fn concurrent_refreshes_are_serialized() {
        let current = Arc::new(AtomicUsize::new(0));
        let max = Arc::new(AtomicUsize::new(0));
        let set = Arc::new(BackendSet::new(vec![(
            "docs".into(),
            Arc::new(SlowBackend {
                current: Arc::clone(&current),
                max: Arc::clone(&max),
            }) as Arc<dyn BackendAdapter>,
        )]));
        let first = Arc::clone(&set);
        let second = Arc::clone(&set);
        let (one, two) = tokio::join!(
            tokio::spawn(async move { first.refresh().await }),
            tokio::spawn(async move { second.refresh().await })
        );
        one.expect("first refresh");
        two.expect("second refresh");
        assert_eq!(max.load(Ordering::SeqCst), 1);
    }
    #[tokio::test]
    async fn a_rejected_method_does_not_bind_the_session_workspace() {
        let alpha = workspace_temp_dir("method-alpha");
        let beta = workspace_temp_dir("method-beta");
        let (project, seen) = workspace_project(
            &[
                alpha.to_string_lossy().into_owned(),
                beta.to_string_lossy().into_owned(),
            ],
            vec![tool_definition("find_symbol", "find")],
        );
        project.prewarm().await;
        let app = router([project]);
        let init = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/mcp/alpha")
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(
                        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        let session = init.headers()[SESSION_HEADER].to_str().unwrap().to_string();

        let unknown = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri(format!(
                        "/mcp/alpha?workspace={}",
                        urlencoding(&alpha.to_string_lossy())
                    ))
                    .header("content-type", "application/json")
                    .header(SESSION_HEADER, &session)
                    .body(axum::body::Body::from(
                        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/mispelled"}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unknown.status(), StatusCode::OK);

        let call = app
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri(format!(
                        "/mcp/alpha?workspace={}",
                        urlencoding(&beta.to_string_lossy())
                    ))
                    .header("content-type", "application/json")
                    .header(SESSION_HEADER, &session)
                    .body(axum::body::Body::from(
                        json!({
                            "jsonrpc": "2.0", "id": 3, "method": "tools/call",
                            "params": {"name": "find_symbol", "arguments": {}}
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(call.status(), StatusCode::OK);
        assert_eq!(
            seen.lock().unwrap().as_slice(),
            [beta.to_string_lossy().into_owned()]
        );
    }

    #[test]
    fn project_exposes_its_serena_supervisors_for_shutdown() {
        let root = workspace_temp_dir("shutdown-supervisor");
        let spec = crate::registry::SerenaSupervisorSpec {
            command: vec!["serena".into(), "--port".into(), "{port}".into()],
            env: Default::default(),
            allowed_roots: vec![root.to_string_lossy().into_owned()],
            port_base: 19_000,
            port_span: 10,
            idle_ttl_s: 1_800.0,
            max_processes: Some(1),
            ready_timeout_s: 30.0,
            liveness_timeout_s: 15.0,
            liveness_cache_s: 30.0,
            freshness: Default::default(),
        };
        let adapter: Arc<dyn BackendAdapter> =
            Arc::new(crate::serena::SerenaWorkspaceAdapter::from_spec(&spec, 5.0).unwrap());
        let project = Project::with_backends("alpha", vec![("serena".into(), adapter)]);
        assert_eq!(project.serena_supervisors().len(), 1);
    }
}
