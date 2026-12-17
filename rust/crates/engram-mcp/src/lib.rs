//! MCP lifecycle and HTTP gateway scaffold for the native Engram runtime.
//!
//! Issue #211 slice 1 owns transport/session lifecycle. Slice 2 adds HTTP
//! backend routing, catalog aggregation, and Hindsight scope enforcement.
//! The Rust gateway is the production path; the Python gateway is deprecated.

#[cfg(test)]
pub(crate) static ENV_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub mod aggregate;
pub mod audit;
pub mod backend;
pub mod catalog;
pub mod error;
pub mod freshness;
pub mod log_rotation;
pub mod metrics;
pub mod protocol;
pub mod registry;
pub mod serena;
pub mod serena_freshness;
pub mod server;
pub mod session;
pub mod shaping;
pub mod stdio;

pub use aggregate::{aggregate_tools_list, Aggregation};
pub use audit::{AuditEvent, AuditLog, AUDIT_LOG_ENV};
pub use backend::{
    build_project_adapters, build_project_adapters_with_cache, AdapterCache, BackendAdapter,
    BackendError, HttpRelayAdapter, ManualMentalModelAdapter, ObservedCall, ScopedHindsightAdapter,
};
pub use catalog::{build_catalog, Catalog};
pub use error::{ErrorKind, TypedError};
pub use freshness::{FreshnessEnvelope, FRESHNESS_SCHEMA_VERSION};
pub use log_rotation::{append_jsonl, RetentionPolicy};
pub use metrics::{estimate_tokens, extract_result_text, CallObservation, MetricsLog};
pub use protocol::{
    classify_era, decode_mcp_name, discover_result, header_mismatch_error, initialize_result,
    internal_error_error, invalid_params_error, invalid_request_error, is_legacy_version,
    method_not_found_error, modernize_payload, modernize_result, parse_error, tools_list_result,
    unsupported_protocol_version_error, Era, LEGACY_PROTOCOL_VERSION, MODERN_PROTOCOL_VERSION,
    SUPPORTED_MODERN_VERSIONS,
};
pub use registry::{BackendKind, BackendSpec, ProjectSpec, Registry, SerenaSupervisorSpec};
pub use serena::{
    SerenaSupervisor, SerenaWorkspaceAdapter, SerenaWorkspaceAuthorizer, WorkspaceAuthError,
    WorkspaceAuthorizer,
};
pub use server::{
    router, router_with_admin, router_with_options, router_with_policy, AdminConfig, BackendSet,
    OriginPolicy, Project, SessionPolicy,
};
pub use session::SessionStore;
pub use shaping::{
    coerce_max_answer_chars, normalize_recall_result, normalize_recall_result_with_mode,
    truncate_pattern_result, RecallSummaryMode, RECALL_SUMMARY_MODE_ENV,
};
pub use stdio::StdioSubprocessAdapter;
