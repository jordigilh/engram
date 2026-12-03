use std::process::Command;

#[test]
fn version_reports_the_package_version_without_serving() {
    let output = Command::new(env!("CARGO_BIN_EXE_engram-proxy"))
        .arg("--version")
        .output()
        .expect("run engram-proxy --version");

    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("engram-proxy"));
    assert!(stdout.contains(env!("CARGO_PKG_VERSION")));
}

#[test]
fn help_exits_without_serving() {
    let output = Command::new(env!("CARGO_BIN_EXE_engram-proxy"))
        .arg("--help")
        .output()
        .expect("run engram-proxy --help");

    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("Usage"));
}
