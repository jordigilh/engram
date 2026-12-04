//! Process behavior of the `engram-serena-supervisor` binary.

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn supervisor() -> Command {
    Command::new(env!("CARGO_BIN_EXE_engram-serena-supervisor"))
}

#[test]
fn passes_the_child_exit_code_through() {
    let status = supervisor()
        .args(["/bin/sh", "-c", "exit 7"])
        .status()
        .expect("run supervisor");
    assert_eq!(status.code(), Some(7));
}

#[test]
fn rejects_a_missing_command() {
    let status = supervisor().status().expect("run supervisor");
    assert_eq!(status.code(), Some(64));
}

#[test]
fn reports_an_unlaunchable_command() {
    let status = supervisor()
        .args(["/nonexistent/serena-command"])
        .status()
        .expect("run supervisor");
    assert_eq!(status.code(), Some(127));
}

#[test]
fn forwards_termination_and_does_not_outlive_the_child() {
    let mut child = supervisor()
        .args(["/bin/sh", "-c", "sleep 30"])
        .stdin(Stdio::null())
        .spawn()
        .expect("spawn supervisor");
    std::thread::sleep(Duration::from_millis(300));
    let killed = Command::new("/bin/kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .expect("send SIGTERM");
    assert!(killed.success(), "kill -TERM failed");

    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().expect("try_wait") {
            break status;
        }
        assert!(
            started.elapsed() < Duration::from_secs(8),
            "supervisor did not stop after SIGTERM"
        );
        std::thread::sleep(Duration::from_millis(100));
    };
    // The child was terminated by SIGTERM, so the supervisor reports 128 + 15.
    assert_eq!(status.code(), Some(143));
}
