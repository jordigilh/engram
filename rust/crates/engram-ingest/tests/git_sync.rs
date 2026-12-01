//! End-to-end proof that the Rust git-sync owner performs the Python flow's
//! `git pull --ff-only --quiet` against a real local remote (issue #259 / G3).
//!
//! The fixture is hermetic: no network, no global git config, and explicit
//! author/committer identity.

#![cfg(unix)]

use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use engram_ingest::{GitSync, GitSyncGroup, ProcessGitRunner};

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl Deref for TempDir {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn temp_dir(name: &str) -> TempDir {
    let path = std::env::temp_dir().join(format!(
        "engram-git-sync-e2e-{name}-{}-{}",
        std::process::id(),
        NEXT_DIR.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&path).expect("temp dir");
    TempDir(path)
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_COUNT", "0")
        .env("GIT_AUTHOR_NAME", "Engram Test")
        .env("GIT_AUTHOR_EMAIL", "engram@example.invalid")
        .env("GIT_COMMITTER_NAME", "Engram Test")
        .env("GIT_COMMITTER_EMAIL", "engram@example.invalid")
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {:?} failed: {}\n{}",
        args,
        String::from_utf8_lossy(&output.stderr),
        String::from_utf8_lossy(&output.stdout)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn commit(dir: &Path, message: &str) {
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-m", message]);
}

#[test]
fn pulls_new_commits_and_deletions_and_rejects_non_fast_forward() {
    let base = temp_dir("repo");
    let remote = base.join("remote.git");
    let producer = base.join("producer");
    let work = base.join("work");
    std::fs::create_dir_all(&remote).unwrap();
    std::fs::create_dir_all(&producer).unwrap();

    git(&remote, &["init", "--bare", "--initial-branch=main"]);
    git(&producer, &["init", "--initial-branch=main"]);
    std::fs::write(producer.join("doc.md"), "first\n").unwrap();
    commit(&producer, "first");
    git(
        &producer,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    git(&producer, &["push", "-u", "origin", "main"]);
    git(
        &base,
        &["clone", remote.to_str().unwrap(), work.to_str().unwrap()],
    );
    git(&work, &["config", "user.name", "Engram Test"]);
    git(&work, &["config", "user.email", "engram@example.invalid"]);

    let runner = ProcessGitRunner::new()
        .with_env("GIT_CONFIG_NOSYSTEM", "1")
        .with_env("GIT_CONFIG_GLOBAL", "/dev/null")
        .with_env("GIT_CONFIG_COUNT", "0")
        .with_env("HOME", base.as_os_str());
    let sync = GitSync::with_runner(
        vec![GitSyncGroup {
            project: "demo".to_string(),
            interval: Duration::from_secs(3600),
            roots: vec![work.clone()],
        }],
        std::sync::Arc::new(runner),
    );

    std::fs::write(producer.join("doc.md"), "second\n").unwrap();
    commit(&producer, "second");
    git(&producer, &["push", "origin", "main"]);
    let outcomes = sync.sync_all(None);
    assert_eq!(outcomes.len(), 1);
    assert!(outcomes[0].error.is_none(), "{:?}", outcomes[0].error);
    assert_eq!(
        std::fs::read_to_string(work.join("doc.md")).unwrap(),
        "second\n"
    );

    git(&producer, &["rm", "doc.md"]);
    git(&producer, &["commit", "-m", "remove"]);
    git(&producer, &["push", "origin", "main"]);
    let outcomes = sync.sync_all(None);
    assert!(outcomes[0].error.is_none(), "{:?}", outcomes[0].error);
    assert!(!work.join("doc.md").exists());

    // Diverge locally, then advance the remote. `--ff-only` must fail and
    // leave the local commit untouched.
    std::fs::write(work.join("local.md"), "local\n").unwrap();
    commit(&work, "local");
    let local_head = git(&work, &["rev-parse", "HEAD"]);
    std::fs::write(producer.join("remote-only.md"), "remote\n").unwrap();
    commit(&producer, "remote");
    git(&producer, &["push", "origin", "main"]);
    let outcomes = sync.sync_all(None);
    assert_eq!(outcomes.len(), 1);
    assert!(
        outcomes[0]
            .error
            .as_deref()
            .is_some_and(|error| error.contains("git pull exited")),
        "{:?}",
        outcomes[0].error
    );
    assert_eq!(git(&work, &["rev-parse", "HEAD"]), local_head);
}
