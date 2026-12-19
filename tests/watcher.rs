#[test]
fn desktop_integration() {
    let status = std::process::Command::new("python3")
        .args(["tests/watcher.py", env!("CARGO_BIN_EXE_autodnd")])
        .status()
        .expect("run integration tests with python3");
    assert!(status.success(), "integration suite: {status}");
}
