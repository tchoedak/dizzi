use std::process::Command;

#[test]
fn missing_daemon_status_shows_start_command() {
    let home = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_dizzi"))
        .env("DIZZI_AUTOSTART", "off")
        .args(["status"])
        .env("DIZZI_HOME", home.path())
        .output()
        .unwrap();

    assert!(!output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("dizzid not running"), "{stdout}");
    assert!(stdout.contains("dizzi daemon &"), "{stdout}");
}
