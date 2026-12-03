//! Per-call gateway metrics ported from `engram_gateway.py`.
//!
//! Every `tools/call` that reaches a backend appends one JSON line to
//! `gateway-calls.jsonl`. The log is observational: a missing or unwritable
//! path degrades to a stderr warning and must never fail the call it observes.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use chrono::Utc;
use serde::Serialize;
use serde_json::Value;

use crate::log_rotation::{append_jsonl, timestamp, RetentionPolicy};
use crate::shaping::json_truthy;

/// Environment override for the metrics file path.
pub const METRICS_LOG_ENV: &str = "ENGRAM_METRICS_LOG";
/// Stable schema version for `gateway-calls.jsonl`.
pub const GATEWAY_CALLS_SCHEMA_VERSION: &str = "gateway-calls.v1";

#[derive(Debug, Serialize, PartialEq, Eq)]
struct GatewayCall {
    schema_version: &'static str,
    ts: String,
    project: String,
    backend: String,
    tool: String,
    is_error: bool,
    result_chars: usize,
    est_tokens: usize,
    /// Workspace-routed calls carry the canonical workspace so an operator can
    /// attribute a failure to a checkout, not only to a backend.
    #[serde(skip_serializing_if = "Option::is_none")]
    workspace: Option<String>,
    /// Supervisor process generation for the upstream that served the call.
    /// A generation change between calls identifies a recycle/respawn.
    #[serde(skip_serializing_if = "Option::is_none")]
    upstream_generation: Option<u64>,
    latency_ms: u64,
    /// `ok`, `tool_error`, or `error` (transport/dispatch failure).
    outcome: &'static str,
}

/// Non-token context attached to one observed call. Defaults preserve the
/// Python gateway log shape for callers that have no workspace.
#[derive(Debug, Clone, Copy, Default)]
pub struct CallObservation<'a> {
    pub workspace: Option<&'a str>,
    pub upstream_generation: Option<u64>,
    pub latency_ms: u64,
}

/// Append-only sink for `gateway-calls.jsonl`.
#[derive(Debug, Clone)]
pub struct MetricsLog {
    path: PathBuf,
    policy: RetentionPolicy,
}

impl MetricsLog {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            policy: RetentionPolicy::default(),
        }
    }

    pub fn with_policy(path: impl Into<PathBuf>, policy: RetentionPolicy) -> Self {
        Self {
            path: path.into(),
            policy,
        }
    }

    /// `$ENGRAM_METRICS_LOG`, else `$HOME/.engram/logs/gateway-calls.jsonl`.
    pub fn from_environment() -> Option<Self> {
        let policy = RetentionPolicy::from_environment();
        if let Some(path) = std::env::var_os(METRICS_LOG_ENV) {
            let path = PathBuf::from(path);
            if !path.as_os_str().is_empty() {
                return Some(Self::with_policy(path, policy));
            }
        }
        let home = std::env::var_os("HOME")?;
        Some(Self::with_policy(
            PathBuf::from(home).join(".engram/logs/gateway-calls.jsonl"),
            policy,
        ))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Log a successful backend result using the same text extraction and
    /// token estimate Python applies after response shaping.
    pub fn record_result(&self, project: &str, backend: &str, tool: &str, result: &Value) {
        self.record_result_with(project, backend, tool, result, &CallObservation::default());
    }

    /// Result row with workspace/generation/latency attribution.
    pub fn record_result_with(
        &self,
        project: &str,
        backend: &str,
        tool: &str,
        result: &Value,
        observation: &CallObservation<'_>,
    ) {
        let text = extract_result_text(result);
        let is_error = json_truthy(result.get("isError"));
        let entry = GatewayCall {
            schema_version: GATEWAY_CALLS_SCHEMA_VERSION,
            ts: timestamp(Utc::now()),
            project: project.to_string(),
            backend: backend.to_string(),
            tool: tool.to_string(),
            is_error,
            result_chars: text.chars().count(),
            est_tokens: estimate_tokens(&text),
            workspace: observation.workspace.map(str::to_string),
            upstream_generation: observation.upstream_generation,
            latency_ms: observation.latency_ms,
            outcome: if is_error { "tool_error" } else { "ok" },
        };
        self.append(&entry);
    }

    /// Python logs a failed backend call with zero chars/tokens: the response
    /// never existed, so there is nothing to count.
    pub fn record_error(&self, project: &str, backend: &str, tool: &str) {
        self.record_error_with(project, backend, tool, &CallObservation::default());
    }

    /// Failure row with workspace/generation/latency attribution.
    pub fn record_error_with(
        &self,
        project: &str,
        backend: &str,
        tool: &str,
        observation: &CallObservation<'_>,
    ) {
        let entry = GatewayCall {
            schema_version: GATEWAY_CALLS_SCHEMA_VERSION,
            ts: timestamp(Utc::now()),
            project: project.to_string(),
            backend: backend.to_string(),
            tool: tool.to_string(),
            is_error: true,
            result_chars: 0,
            est_tokens: 0,
            workspace: observation.workspace.map(str::to_string),
            upstream_generation: observation.upstream_generation,
            latency_ms: observation.latency_ms,
            outcome: "error",
        };
        self.append(&entry);
    }

    fn append(&self, entry: &GatewayCall) {
        if let Err(error) = append_jsonl(&self.path, entry, &self.policy, Utc::now()) {
            eprintln!(
                "engram-mcp: failed to write gateway call metrics to {}: {error}",
                self.path.display()
            );
        }
    }
}

/// Concatenate every `type: "text"` content item, matching Python's
/// `_extract_result_text`. Non-text content contributes nothing.
pub fn extract_result_text(result: &Value) -> String {
    let Some(content) = result.get("content").and_then(Value::as_array) else {
        return String::new();
    };
    let mut text = String::new();
    for item in content {
        if item.get("type").and_then(Value::as_str) != Some("text") {
            continue;
        }
        if let Some(part) = item.get("text").and_then(Value::as_str) {
            text.push_str(part);
        }
    }
    text
}

/// Best-effort `cl100k_base` token count with Python's chars/4 fallback.
pub fn estimate_tokens(text: &str) -> usize {
    if text.is_empty() {
        return 0;
    }
    match encoding() {
        Some(encoding) => encoding.encode_ordinary(text).len(),
        None => text.chars().count() / 4,
    }
}

fn encoding() -> Option<&'static tiktoken_rs::CoreBPE> {
    static ENCODING: OnceLock<Option<tiktoken_rs::CoreBPE>> = OnceLock::new();
    ENCODING
        .get_or_init(|| {
            tiktoken_rs::cl100k_base()
                .map_err(|error| {
                    eprintln!("engram-mcp: tiktoken initialization failed, using chars/4: {error}");
                    error
                })
                .ok()
        })
        .as_ref()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn temp_path(name: &str) -> PathBuf {
        let dir = std::env::temp_dir()
            .canonicalize()
            .expect("canonical temp dir")
            .join(format!("engram-metrics-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("gateway-calls.jsonl")
    }

    #[test]
    fn extracts_only_text_items_in_order() {
        let result = json!({
            "content": [
                {"type": "text", "text": "alpha"},
                {"type": "image", "data": "..."},
                {"type": "text", "text": "beta"},
                {"type": "text"}
            ]
        });
        assert_eq!(extract_result_text(&result), "alphabeta");
        assert_eq!(extract_result_text(&json!({})), "");
    }

    #[test]
    fn empty_text_is_zero_tokens() {
        assert_eq!(estimate_tokens(""), 0);
    }

    #[test]
    fn token_estimate_uses_cl100k_for_known_text() {
        assert_eq!(estimate_tokens("hello world"), 2);
        assert!(estimate_tokens(&"token ".repeat(100)) > 50);
    }

    #[test]
    fn result_chars_counts_characters_not_bytes() {
        let log = MetricsLog::new(temp_path("chars"));
        log.record_result(
            "demo",
            "docs",
            "demo_recall",
            &json!({"content": [{"type": "text", "text": "héllo"}]}),
        );
        let line = std::fs::read_to_string(log.path()).expect("log");
        let entry: serde_json::Value = serde_json::from_str(line.trim()).expect("json");
        assert_eq!(entry["schema_version"], GATEWAY_CALLS_SCHEMA_VERSION);
        assert!(entry["ts"].as_str().unwrap().ends_with('Z'));
        assert_eq!(entry["result_chars"], 5);
        assert_eq!(entry["project"], "demo");
        assert_eq!(entry["backend"], "docs");
        assert_eq!(entry["tool"], "demo_recall");
        assert_eq!(entry["is_error"], false);
        assert_eq!(entry["est_tokens"], 3);
    }

    #[test]
    fn workspace_outcome_generation_and_latency_are_attributable() {
        let log = MetricsLog::new(temp_path("attribution"));
        log.record_result_with(
            "demo",
            "serena",
            "find_symbol",
            &json!({"content": [{"type": "text", "text": "ok"}], "isError": false}),
            &CallObservation {
                workspace: Some("/checkout/a"),
                upstream_generation: Some(12),
                latency_ms: 37,
            },
        );
        log.record_result_with(
            "demo",
            "serena",
            "find_symbol",
            &json!({"content": [], "isError": true}),
            &CallObservation {
                workspace: Some("/checkout/a"),
                upstream_generation: Some(12),
                latency_ms: 5,
            },
        );
        log.record_error_with(
            "demo",
            "serena",
            "find_symbol",
            &CallObservation {
                workspace: Some("/checkout/a"),
                upstream_generation: Some(12),
                latency_ms: 9,
            },
        );
        let text = std::fs::read_to_string(log.path()).expect("log");
        let rows: Vec<serde_json::Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).expect("json"))
            .collect();
        assert_eq!(rows[0]["workspace"], "/checkout/a");
        assert_eq!(rows[0]["upstream_generation"], 12);
        assert_eq!(rows[0]["latency_ms"], 37);
        assert_eq!(rows[0]["outcome"], "ok");
        assert_eq!(rows[1]["outcome"], "tool_error");
        assert_eq!(rows[2]["outcome"], "error");
        assert_eq!(rows[2]["is_error"], true);
    }

    #[test]
    fn error_rows_are_zeroed_and_flagged() {
        let log = MetricsLog::new(temp_path("error"));
        log.record_error("demo", "code", "demo_search");
        let line = std::fs::read_to_string(log.path()).expect("log");
        let entry: serde_json::Value = serde_json::from_str(line.trim()).expect("json");
        assert_eq!(entry["is_error"], true);
        assert_eq!(entry["result_chars"], 0);
        assert_eq!(entry["est_tokens"], 0);
    }

    #[test]
    fn unwritable_path_does_not_panic() {
        let log = MetricsLog::new("/dev/null/not-a-dir/gateway-calls.jsonl");
        log.record_result(
            "demo",
            "docs",
            "demo_recall",
            &json!({"content": [{"type": "text", "text": "ok"}]}),
        );
    }

    #[test]
    fn metrics_log_reads_environment_path_and_policy() {
        let _guard = crate::ENV_TEST_LOCK.lock().unwrap();
        let previous_path = std::env::var_os(METRICS_LOG_ENV);
        let previous_max = std::env::var_os("ENGRAM_LOG_MAX_BYTES");
        std::env::set_var(METRICS_LOG_ENV, temp_path("environment"));
        std::env::set_var("ENGRAM_LOG_MAX_BYTES", "2048");
        let log = MetricsLog::from_environment().expect("environment metrics");
        assert_eq!(log.path(), temp_path("environment"));
        assert_eq!(log.policy.max_family_bytes, 2048);
        match previous_path {
            Some(value) => std::env::set_var(METRICS_LOG_ENV, value),
            None => std::env::remove_var(METRICS_LOG_ENV),
        }
        match previous_max {
            Some(value) => std::env::set_var("ENGRAM_LOG_MAX_BYTES", value),
            None => std::env::remove_var("ENGRAM_LOG_MAX_BYTES"),
        }
    }

    #[test]
    fn with_policy_keeps_the_custom_bound() {
        let log = MetricsLog::with_policy(
            temp_path("policy"),
            RetentionPolicy {
                max_family_bytes: 123,
                retention_days: 1,
            },
        );
        assert_eq!(log.policy.max_family_bytes, 123);
        assert_eq!(log.policy.retention_days, 1);
    }

    #[test]
    fn is_error_uses_python_truthiness() {
        let log = MetricsLog::new(temp_path("truthy"));
        for (index, is_error) in [json!(1), json!("yes"), json!([]), json!(0)]
            .into_iter()
            .enumerate()
        {
            log.record_result(
                "demo",
                "docs",
                &format!("tool{index}"),
                &json!({"isError": is_error, "content": []}),
            );
        }
        let text = std::fs::read_to_string(log.path()).expect("log");
        let rows: Vec<serde_json::Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).expect("json"))
            .collect();
        assert_eq!(
            rows.iter()
                .map(|row| row["is_error"].clone())
                .collect::<Vec<_>>(),
            vec![json!(true), json!(true), json!(false), json!(false)]
        );
    }
}
