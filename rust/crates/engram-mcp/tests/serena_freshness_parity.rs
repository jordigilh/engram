//! Differential oracle for the Rust freshness state machine (#287).
//!
//! Runs `tests/fixtures/serena_freshness_reference.py` (the Python
//! implementation) and the same admission/settle/abort scenarios against
//! `serena_freshness::WorkspaceRuntime`. The outcomes must match field for
//! field. Skipped only when `python3` is unavailable.

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use engram_mcp::serena_freshness::{
    ProbeResult, RecoveryError, WorkspaceBusy, WorkspaceRuntime, WorkspaceRuntimeConfig,
    WorktreeProbe,
};
use serde_json::{json, Value};

const WORKSPACE: &str = "/tmp/ws";

fn probe(head: &str, lock: bool) -> ProbeResult {
    ProbeResult {
        head: Some(head.into()),
        fingerprint: format!("{head}|ref:refs/heads/main"),
        lock_held: lock,
        error: None,
    }
}

struct ScriptedProbe;

impl WorktreeProbe for ScriptedProbe {
    fn probe(&self, _workspace: &std::path::Path, _timeout: std::time::Duration) -> ProbeResult {
        probe("a", false)
    }
}

fn runtime() -> WorkspaceRuntime {
    runtime_with_config(WorkspaceRuntimeConfig {
        queue_timeout_s: 0.1,
        barrier_timeout_s: 0.1,
        ..Default::default()
    })
}

fn runtime_with_config(config: WorkspaceRuntimeConfig) -> WorkspaceRuntime {
    WorkspaceRuntime::new(WORKSPACE, Arc::new(ScriptedProbe), config)
}

async fn serve_once(runtime: &WorkspaceRuntime, refreshes: &AtomicUsize) {
    let mut admission = runtime.admit().await.unwrap();
    if runtime.needs_refresh(&admission) {
        runtime
            .ensure_ready(&mut admission, async {
                refreshes.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
            .await
            .unwrap();
    }
    runtime.finish(&admission, true).await.unwrap();
}

async fn scenarios() -> HashMap<String, Value> {
    let mut results = HashMap::new();

    let first = runtime();
    let applied = first.invalidate(Some("m1"));
    let epoch = first.epoch();
    let duplicate = first.invalidate(Some("m1"));
    let other = runtime();
    other.invalidate(Some("m1"));
    results.insert(
        "invalidate_dedup".into(),
        json!({
            "first": applied,
            "duplicate": duplicate,
            "epoch": epoch,
            "other_epoch": other.epoch(),
        }),
    );

    let ready = runtime();
    let refreshes = AtomicUsize::new(0);
    serve_once(&ready, &refreshes).await;
    ready.invalidate(Some("m1"));
    let epoch = ready.epoch();
    serve_once(&ready, &refreshes).await;
    results.insert(
        "read_after_invalidation".into(),
        json!({
            "restarts": refreshes.load(Ordering::SeqCst),
            "epoch": epoch,
            "state": ready.phase().as_str(),
        }),
    );

    let read_mid = runtime();
    let mut admission = read_mid.admit().await.unwrap();
    read_mid
        .ensure_ready(&mut admission, async { Ok(()) })
        .await
        .unwrap();
    read_mid.invalidate(Some("m-during"));
    let busy = read_mid.finish(&admission, true).await.unwrap_err();
    results.insert(
        "read_mid_epoch".into(),
        json!({"kind": busy.kind.as_str(), "retryable": busy.retryable}),
    );

    let write_mid = runtime();
    let mut admission = write_mid.admit().await.unwrap();
    write_mid
        .ensure_ready(&mut admission, async { Ok(()) })
        .await
        .unwrap();
    write_mid.invalidate(Some("m-during"));
    let busy = write_mid.finish(&admission, false).await.unwrap_err();
    results.insert(
        "write_mid_epoch".into(),
        json!({"kind": busy.kind.as_str(), "retryable": busy.retryable}),
    );

    let failing = runtime();
    let mut admission = failing.admit().await.unwrap();
    let busy = failing
        .ensure_ready(&mut admission, async {
            Err("restart unavailable".to_string())
        })
        .await
        .unwrap_err();
    results.insert(
        "activation_failure".into(),
        json!({"kind": busy.kind.as_str(), "state": failing.phase().as_str()}),
    );

    struct LockedProbe;
    impl WorktreeProbe for LockedProbe {
        fn probe(
            &self,
            _workspace: &std::path::Path,
            _timeout: std::time::Duration,
        ) -> ProbeResult {
            probe("a", true)
        }
    }
    let locked = WorkspaceRuntime::new(
        WORKSPACE,
        Arc::new(LockedProbe),
        WorkspaceRuntimeConfig {
            queue_timeout_s: 0.1,
            ..Default::default()
        },
    );
    let mut admission = locked.admit().await.unwrap();
    let busy = locked
        .ensure_ready(&mut admission, async { Ok(()) })
        .await
        .unwrap_err();
    results.insert("lock_held".into(), json!({"kind": busy.kind.as_str()}));

    let queued = runtime();
    let held = queued.admit().await.unwrap();
    let busy: WorkspaceBusy = queued.admit().await.unwrap_err();
    drop(held);
    results.insert(
        "queue_wait".into(),
        json!({
            "kind": busy.kind.as_str(),
            "retry_after_ms": busy.retry_after_ms,
        }),
    );

    let barrier_dir = std::env::temp_dir().join(format!(
        "engram-287-parity-barrier-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&barrier_dir).unwrap();
    let barrier = WorkspaceRuntime::new(
        WORKSPACE,
        Arc::new(ScriptedProbe),
        WorkspaceRuntimeConfig {
            queue_timeout_s: 0.1,
            barrier_timeout_s: 0.1,
            barrier_dir: Some(barrier_dir.clone()),
            ..Default::default()
        },
    );
    let mut admission = barrier.admit().await.unwrap();
    barrier
        .ensure_ready(&mut admission, async { Ok(()) })
        .await
        .unwrap();
    let lock_path = barrier_dir.join(format!(
        "{}.lock",
        engram_mcp::serena_freshness::workspace_digest(WORKSPACE)
    ));
    let hook = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .unwrap();
    use std::os::unix::io::AsRawFd;
    assert_eq!(
        unsafe { libc::flock(hook.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        0
    );
    let busy = barrier
        .acquire_write_barrier(&mut admission)
        .await
        .unwrap_err();
    unsafe {
        libc::flock(hook.as_raw_fd(), libc::LOCK_UN);
    }
    results.insert(
        "barrier_busy".into(),
        json!({"kind": busy.kind.as_str(), "workspace": busy.workspace}),
    );

    let tombstoned = runtime();
    let event = json!({
        "version": 1,
        "workspace": WORKSPACE,
        "mutation_id": "m1",
        "transaction_id": "t1",
        "phase": "ref_committed"
    });
    let first_outcome = tombstoned.apply_event(&event).unwrap();
    let epoch = tombstoned.epoch();
    let second_outcome = tombstoned.apply_event(&event).unwrap();
    results.insert(
        "tombstone".into(),
        json!({
            "first_applied": first_outcome.applied,
            "second_applied": second_outcome.applied,
            "reason": second_outcome.reason,
            "epoch": epoch,
        }),
    );

    let recoverable = runtime();
    for (mutation, transaction) in [("m1", "t1"), ("m2", "t2")] {
        recoverable
            .apply_event(&json!({
                "version": 1,
                "workspace": WORKSPACE,
                "mutation_id": mutation,
                "transaction_id": transaction,
                "phase": "begin",
            }))
            .unwrap();
    }
    let (cleared, recovery_epoch) = recoverable.recover(None, false).await.unwrap();
    let replay = recoverable
        .apply_event(&json!({
            "version": 1,
            "workspace": WORKSPACE,
            "mutation_id": "m1",
            "transaction_id": "t1",
            "phase": "begin",
        }))
        .unwrap();
    results.insert(
        "recover_stranded".into(),
        json!({
            "cleared": cleared,
            "epoch": recovery_epoch,
            "state": recoverable.phase().as_str(),
            "replay_applied": replay.applied,
            "reason": replay.reason,
        }),
    );

    struct RecoveryLockedProbe;
    impl WorktreeProbe for RecoveryLockedProbe {
        fn probe(
            &self,
            _workspace: &std::path::Path,
            _timeout: std::time::Duration,
        ) -> ProbeResult {
            probe("a", true)
        }
    }
    let locked_recovery = WorkspaceRuntime::new(
        WORKSPACE,
        Arc::new(RecoveryLockedProbe),
        WorkspaceRuntimeConfig {
            queue_timeout_s: 0.1,
            ..Default::default()
        },
    );
    let RecoveryError::Busy(busy) = locked_recovery.recover(None, false).await.unwrap_err() else {
        panic!("locked recovery must be busy");
    };
    results.insert(
        "recover_locked".into(),
        json!({"kind": busy.kind.as_str(), "state": locked_recovery.phase().as_str()}),
    );

    results
}

fn python_reference() -> Option<HashMap<String, Value>> {
    // Skip only when the interpreter itself is absent. Once python3 exists, a
    // non-zero reference exit or malformed output is a test failure: silently
    // skipping would make the differential oracle vacuous.
    if Command::new("python3").arg("--version").output().is_err() {
        eprintln!("python3 unavailable; skipping the differential freshness check");
        return None;
    }
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("serena_freshness_reference.py");
    let output = Command::new("python3")
        .arg(script)
        .output()
        .expect("python3 exists but the reference process could not start");
    assert!(
        output.status.success(),
        "python reference exited {:?}: {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
    Some(
        serde_json::from_slice::<HashMap<String, Value>>(&output.stdout)
            .expect("python reference emitted invalid JSON"),
    )
}

#[tokio::test]
async fn rust_freshness_outcomes_match_the_python_contract() {
    let Some(reference) = python_reference() else {
        return;
    };
    let rust = scenarios().await;
    for name in reference.keys() {
        assert_eq!(
            rust.get(name),
            reference.get(name),
            "freshness scenario {name:?} diverges between Rust and Python"
        );
    }
    assert_eq!(rust.len(), reference.len());
}
