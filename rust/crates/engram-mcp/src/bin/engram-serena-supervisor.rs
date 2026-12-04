//! Keep a launchd/systemd-owned Serena process tree together on stop.
//!
//! `uvx` can leave its Python child, and Serena can leave LSP children, behind
//! when the service manager stops only the top-level process. This supervisor
//! starts the command as its own process-group leader, forwards termination,
//! and reaps every descendant it observed before exiting.
//!
//! Usage: `engram-serena-supervisor COMMAND [ARG ...]`

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use std::os::unix::process::{CommandExt, ExitStatusExt};

const POLL_INTERVAL: Duration = Duration::from_millis(250);
const SCAN_INTERVAL: Duration = Duration::from_millis(500);
const TERM_GRACE: Duration = Duration::from_secs(4);

static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);

extern "C" fn request_stop(_signal: libc::c_int) {
    STOP_REQUESTED.store(true, Ordering::SeqCst);
}

fn install_signal_handlers() {
    unsafe {
        libc::signal(
            libc::SIGTERM,
            request_stop as *const () as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGINT,
            request_stop as *const () as libc::sighandler_t,
        );
    }
}

/// Best-effort parent-to-children map for this user session.
fn process_children() -> BTreeMap<i32, Vec<i32>> {
    let Ok(output) = Command::new("/bin/ps")
        .args(["-axo", "pid=,ppid="])
        .stdin(Stdio::null())
        .output()
    else {
        return BTreeMap::new();
    };
    let text = String::from_utf8_lossy(&output.stdout);
    parse_process_pairs(&text)
}

fn parse_process_pairs(text: &str) -> BTreeMap<i32, Vec<i32>> {
    let mut children: BTreeMap<i32, Vec<i32>> = BTreeMap::new();
    for line in text.lines() {
        let mut fields = line.split_whitespace();
        let (Some(pid), Some(ppid), None) = (fields.next(), fields.next(), fields.next()) else {
            continue;
        };
        let (Ok(pid), Ok(ppid)) = (pid.parse::<i32>(), ppid.parse::<i32>()) else {
            continue;
        };
        children.entry(ppid).or_default().push(pid);
    }
    children
}

fn descendants(root: i32, children: &BTreeMap<i32, Vec<i32>>) -> BTreeSet<i32> {
    let mut found = BTreeSet::new();
    let mut pending = VecDeque::from([root]);
    while let Some(parent) = pending.pop_front() {
        for child in children.get(&parent).into_iter().flatten() {
            if found.insert(*child) {
                pending.push_back(*child);
            }
        }
    }
    found
}

fn send(pid: i32, signal: libc::c_int) {
    if pid <= 1 || pid == std::process::id() as i32 {
        return;
    }
    unsafe {
        libc::kill(pid, signal);
    }
}

fn send_group(pgid: i32, signal: libc::c_int) {
    if pgid <= 1 {
        return;
    }
    unsafe {
        libc::kill(-pgid, signal);
    }
}

fn terminate_tree(pgid: i32, known: &BTreeSet<i32>, signal: libc::c_int) {
    if signal == libc::SIGTERM {
        send_group(pgid, signal);
    }
    for pid in known.iter().rev() {
        send(*pid, signal);
    }
}

fn exit_code(status: ExitStatus) -> i32 {
    match status.code() {
        Some(code) => code,
        None => 128 + status.signal().unwrap_or(0),
    }
}

fn supervise(mut child: Child) -> i32 {
    let pgid = child.id() as i32;
    let mut known: BTreeSet<i32> = BTreeSet::from([pgid]);
    let mut stopping = false;
    let mut deadline = Instant::now() + TERM_GRACE;
    let mut last_scan = Instant::now() - SCAN_INTERVAL;

    loop {
        if !stopping && STOP_REQUESTED.load(Ordering::SeqCst) {
            stopping = true;
            deadline = Instant::now() + TERM_GRACE;
            terminate_tree(pgid, &known, libc::SIGTERM);
        }

        if let Ok(Some(status)) = child.try_wait() {
            terminate_tree(pgid, &known, libc::SIGTERM);
            std::thread::sleep(Duration::from_millis(100));
            terminate_tree(pgid, &known, libc::SIGKILL);
            return exit_code(status);
        }

        if stopping && Instant::now() >= deadline {
            terminate_tree(pgid, &known, libc::SIGKILL);
            // One deadline only: keep waiting for the leader until it exits.
            deadline = Instant::now() + Duration::from_secs(86_400);
        }

        if last_scan.elapsed() >= SCAN_INTERVAL {
            known.extend(descendants(pgid, &process_children()));
            last_scan = Instant::now();
        }

        std::thread::sleep(POLL_INTERVAL);
    }
}

fn main() -> std::process::ExitCode {
    let command: Vec<String> = std::env::args().skip(1).collect();
    let Some((program, arguments)) = command.split_first() else {
        eprintln!("usage: engram-serena-supervisor COMMAND [ARG ...]");
        return std::process::ExitCode::from(64);
    };

    install_signal_handlers();

    let child = match Command::new(program)
        .args(arguments)
        .process_group(0)
        .spawn()
    {
        Ok(child) => child,
        Err(error) => {
            eprintln!("unable to start supervised command: {error}");
            return std::process::ExitCode::from(127);
        }
    };

    std::process::ExitCode::from(supervise(child) as u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_pid_ppid_pairs_and_ignores_malformed_lines() {
        let children =
            parse_process_pairs("  10   1\n  11  10\nbad line\n  12  10 extra\n  13  11\n");
        assert_eq!(children.get(&1), Some(&vec![10]));
        assert_eq!(children.get(&10), Some(&vec![11]));
        assert_eq!(children.get(&11), Some(&vec![13]));
    }

    #[test]
    fn descendants_follow_the_whole_tree_and_terminate_cycles() {
        let children = parse_process_pairs("2 1\n3 2\n4 3\n5 2\n4 99\n");
        let found = descendants(1, &children);
        assert_eq!(found, BTreeSet::from([2, 3, 4, 5]));
        // A self/cycle entry must not loop forever.
        let cycle = parse_process_pairs("2 2\n");
        assert_eq!(descendants(2, &cycle), BTreeSet::from([2]));
    }

    #[test]
    fn signal_exit_maps_to_shell_exit_code() {
        assert_eq!(exit_code(ExitStatus::from_raw(15 << 8)), 15);
        assert_eq!(exit_code(ExitStatus::from_raw(9)), 128 + 9);
    }
}
