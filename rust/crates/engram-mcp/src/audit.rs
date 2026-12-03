//! Structured audit log for Serena control-plane actions.
//!
//! Operator recovery and invalidation are privileged state changes. Python
//! writes a `serena recovery ...` log line; the Rust gateway writes one JSON
//! object per authorized action so retention and review can be automated.
//! This supports FedRAMP AU-2 (event logging) and AU-9 (protection of audit
//! information) without making the action depend on the log: a missing or
//! unwritable sink falls back to a stderr JSON line, never to a failed
//! recovery. The shared control token identifies the deployment, not an
//! individual operator; deployments that need per-user attribution front the
//! gateway with an authenticating proxy that supplies its own audit trail.
//!
//! OWASP ASVS 5.2.1/5.3.4: the caller is authenticated before this module is
//! reached, and the reason/outcome context is recorded for accountability.
//! Token-denied requests never reach this module. An authorized action that
//! resolves to a workspace without freshness is audited with outcome `error`
//! so the rejected privileged attempt is still reviewable.

use std::fs::OpenOptions;
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use chrono::Utc;
use serde::Serialize;

/// Environment override for the audit file path.
pub const AUDIT_LOG_ENV: &str = "ENGRAM_SERENA_ADMIN_AUDIT_LOG";

#[derive(Debug, Serialize, PartialEq, Eq)]
struct AuditEntry<'a> {
    ts: String,
    action: &'a str,
    workspace: &'a str,
    project: Option<&'a str>,
    cleared_transactions: &'a [String],
    force: bool,
    reason: &'a str,
    outcome: &'a str,
    epoch: Option<u64>,
}

/// One audit event supplied by a control-plane handler.
#[derive(Debug, Clone)]
pub struct AuditEvent<'a> {
    pub action: &'a str,
    pub workspace: &'a str,
    pub project: Option<&'a str>,
    pub cleared_transactions: &'a [String],
    pub force: bool,
    pub reason: &'a str,
    pub outcome: &'a str,
    pub epoch: Option<u64>,
}

/// Owned audit event for a non-blocking writer task.
#[derive(Debug, Clone)]
pub struct AuditEventOwned {
    pub action: String,
    pub workspace: String,
    pub project: Option<String>,
    pub cleared_transactions: Vec<String>,
    pub force: bool,
    pub reason: String,
    pub outcome: String,
    pub epoch: Option<u64>,
}

/// Append-only JSONL sink for control-plane audit events.
#[derive(Debug, Clone)]
pub struct AuditLog {
    /// `None` writes the same JSON object to stderr instead of dropping the
    /// record when no durable sink is configured.
    path: Option<PathBuf>,
    write_lock: Arc<Mutex<()>>,
}

impl AuditLog {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: Some(path.into()),
            write_lock: Arc::new(Mutex::new(())),
        }
    }

    /// Fallback sink for a deployment without `HOME` or an explicit audit
    /// path. The record still reaches the service log.
    pub fn stderr() -> Self {
        Self {
            path: None,
            write_lock: Arc::new(Mutex::new(())),
        }
    }

    /// `$ENGRAM_SERENA_ADMIN_AUDIT_LOG`, else
    /// `$HOME/.engram/logs/serena-admin-audit.jsonl`.
    pub fn from_environment() -> Option<Self> {
        if let Some(path) = std::env::var_os(AUDIT_LOG_ENV) {
            let path = PathBuf::from(path);
            if !path.as_os_str().is_empty() {
                return Some(Self::new(path));
            }
        }
        let home = std::env::var_os("HOME")?;
        Some(Self::new(
            PathBuf::from(home).join(".engram/logs/serena-admin-audit.jsonl"),
        ))
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub fn record_owned(&self, event: AuditEventOwned) {
        self.record(&AuditEvent {
            action: &event.action,
            workspace: &event.workspace,
            project: event.project.as_deref(),
            cleared_transactions: &event.cleared_transactions,
            force: event.force,
            reason: &event.reason,
            outcome: &event.outcome,
            epoch: event.epoch,
        });
    }

    pub fn record(&self, event: &AuditEvent<'_>) {
        let entry = AuditEntry {
            ts: Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            action: event.action,
            workspace: event.workspace,
            project: event.project,
            cleared_transactions: event.cleared_transactions,
            force: event.force,
            reason: event.reason,
            outcome: event.outcome,
            epoch: event.epoch,
        };
        let line = match serde_json::to_string(&entry) {
            Ok(line) => line,
            Err(error) => {
                eprintln!("engram-mcp: cannot serialize Serena audit event: {error}");
                return;
            }
        };
        let _write = self
            .write_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // One buffer + write_all: O_APPEND makes each write atomic in
        // position, but a formatted multi-write can interleave concurrent
        // records and corrupt JSONL.
        let mut record = line.clone().into_bytes();
        record.push(b'\n');
        let Some(path) = &self.path else {
            let _ = std::io::stderr().write_all(&record);
            return;
        };
        if let Some(parent) = path.parent() {
            if let Err(error) = std::fs::create_dir_all(parent) {
                eprintln!(
                    "engram-mcp: failed to create Serena audit dir {}: {error}",
                    parent.display()
                );
                let _ = std::io::stderr().write_all(&record);
                return;
            }
        }
        let mut options = OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        options.mode(0o600);
        let write = options.open(path).and_then(|mut file| {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                // Tighten a pre-existing file too; create mode alone would
                // leave an older 0644 sink world-readable.
                file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
            }
            file.write_all(&record)?;
            file.sync_data()
        });
        if let Err(error) = write {
            eprintln!(
                "engram-mcp: failed to write Serena audit event to {}: {error}",
                path.display()
            );
            let _ = std::io::stderr().write_all(&record);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn temp_path(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("engram-audit-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("audit.jsonl")
    }

    #[test]
    fn recovery_audit_records_every_operator_field() {
        let log = AuditLog::new(temp_path("recovery"));
        let cleared = vec!["t1".to_string(), "t2".to_string()];
        log.record(&AuditEvent {
            action: "recover",
            workspace: "/checkout",
            project: Some("family"),
            cleared_transactions: &cleared,
            force: true,
            reason: "operator cleared a stranded begin",
            outcome: "ok",
            epoch: Some(7),
        });
        let text = std::fs::read_to_string(log.path().expect("audit path")).expect("audit log");
        let entry: serde_json::Value = serde_json::from_str(text.trim()).expect("json");
        assert_eq!(entry["action"], "recover");
        assert_eq!(entry["workspace"], "/checkout");
        assert_eq!(entry["project"], "family");
        assert_eq!(
            entry["cleared_transactions"],
            serde_json::json!(["t1", "t2"])
        );
        assert_eq!(entry["force"], true);
        assert_eq!(entry["reason"], "operator cleared a stranded begin");
        assert_eq!(entry["outcome"], "ok");
        assert_eq!(entry["epoch"], 7);
        assert!(entry["ts"].as_str().is_some_and(|ts| !ts.is_empty()));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(log.path().expect("audit path"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "audit records must not be world-readable");
        }
    }

    #[test]
    fn denied_actions_are_recorded_without_cleared_transactions() {
        let log = AuditLog::new(temp_path("denied"));
        log.record(&AuditEvent {
            action: "recover",
            workspace: "/outside",
            project: None,
            cleared_transactions: &[],
            force: false,
            reason: "operator",
            outcome: "denied",
            epoch: None,
        });
        let text = std::fs::read_to_string(log.path().expect("audit path")).expect("audit log");
        let entry: serde_json::Value = serde_json::from_str(text.trim()).expect("json");
        assert_eq!(entry["outcome"], "denied");
        assert_eq!(entry["cleared_transactions"], serde_json::json!([]));
    }

    #[test]
    fn stderr_fallback_keeps_the_record_instead_of_dropping_it() {
        let log = AuditLog::stderr();
        assert!(log.path().is_none());
        log.record(&AuditEvent {
            action: "recover",
            workspace: "/checkout",
            project: None,
            cleared_transactions: &[],
            force: false,
            reason: "no durable sink",
            outcome: "ok",
            epoch: None,
        });
    }

    #[test]
    fn concurrent_audit_writes_remain_parseable_jsonl() {
        let log = Arc::new(AuditLog::new(temp_path("concurrent")));
        let mut handles = Vec::new();
        for worker in 0..8 {
            let log = Arc::clone(&log);
            handles.push(std::thread::spawn(move || {
                let cleared = vec![format!("t{worker}")];
                for index in 0..25 {
                    log.record(&AuditEvent {
                        action: "recover",
                        workspace: "/checkout",
                        project: None,
                        cleared_transactions: &cleared,
                        force: false,
                        reason: &format!("worker-{worker}-{index}"),
                        outcome: "ok",
                        epoch: Some(index),
                    });
                }
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }
        let text = std::fs::read_to_string(log.path().expect("audit path")).expect("audit log");
        let rows: Vec<serde_json::Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).expect("each audit line is valid JSON"))
            .collect();
        assert_eq!(rows.len(), 200);
    }

    #[test]
    fn unwritable_path_does_not_panic() {
        let log = AuditLog::new("/dev/null/not-a-dir/audit.jsonl");
        log.record(&AuditEvent {
            action: "recover",
            workspace: "/checkout",
            project: None,
            cleared_transactions: &[],
            force: false,
            reason: "test",
            outcome: "ok",
            epoch: None,
        });
    }

    #[test]
    fn empty_environment_override_falls_back_to_home() {
        // The default helper is exercised in a subprocess-free way: an empty
        // override must not select the CWD as a log path.
        std::env::set_var(AUDIT_LOG_ENV, "");
        let log = AuditLog::from_environment().expect("HOME is set in the test environment");
        std::env::remove_var(AUDIT_LOG_ENV);
        assert!(log
            .path()
            .expect("audit path")
            .ends_with("serena-admin-audit.jsonl"));
    }
}
