//! The launcher mode of the binary, run as the container runs it.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output, Stdio};

const BINARY: &str = env!("CARGO_BIN_EXE_origin-container-supervisor");

/// Launches `command` with `env` as the values' file. Answers the output and
/// what the status file got.
fn launch(dir: &Path, env: &[u8], command: &[&str]) -> (Output, String) {
    let (env_file, status) = (dir.join("env"), dir.join("status"));
    fs::write(&env_file, env).unwrap();
    fs::write(&status, "").unwrap();
    let output = Command::new(BINARY)
        .arg("--launch")
        .arg(&env_file)
        .arg(&status)
        .arg("--")
        .args(command)
        .env("FROM_SPEC", "spec")
        .env("SECRET", "from-the-image")
        .output()
        .unwrap();
    (output, fs::read_to_string(status).unwrap())
}

#[test]
fn the_command_gets_the_values_and_gives_its_exit_code() {
    let dir = tempfile::tempdir().unwrap();
    // `sh` is found on PATH, not by a path.
    let (output, status) = launch(
        dir.path(),
        b"SECRET=s3 $cr=t\0",
        &[
            "sh",
            "-c",
            "printf '%s/%s' \"$SECRET\" \"$FROM_SPEC\"; exit 7",
        ],
    );
    assert_eq!(output.status.code(), Some(7), "{output:?}");
    assert_eq!(output.stdout, b"s3 $cr=t/spec");
    assert_eq!(status, "");
}

#[test]
fn the_command_replaces_the_launcher_and_does_not_ignore_sigpipe() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("env"), "").unwrap();
    let child = Command::new(BINARY)
        .arg("--launch")
        .arg(dir.path().join("env"))
        .arg(dir.path().join("status"))
        .args([
            "--",
            "/bin/sh",
            "-c",
            "echo $$; grep SigIgn /proc/$$/status",
        ])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let pid = child.id();
    let output = child.wait_with_output().unwrap();
    let text = String::from_utf8(output.stdout).unwrap();
    let mut lines = text.lines();
    assert_eq!(lines.next().unwrap(), pid.to_string());
    let ignored = lines.next().unwrap().split_whitespace().nth(1).unwrap();
    let ignored = u64::from_str_radix(ignored, 16).unwrap();
    assert_eq!(ignored & (1 << (libc::SIGPIPE - 1)), 0, "{text}");
}

#[test]
fn a_command_that_is_not_found_is_told_to_the_supervisor() {
    let dir = tempfile::tempdir().unwrap();
    for command in ["no-such-command-here", "/no/such/command"] {
        let (output, status) = launch(dir.path(), b"SECRET=hidden-value\0", &[command]);
        assert_eq!(output.status.code(), Some(127), "{output:?}");
        assert!(status.contains(command), "{status}");
        assert!(!status.contains("hidden-value"), "{status}");
    }
}

#[test]
fn a_command_that_cannot_be_executed_is_told_to_the_supervisor() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("data");
    fs::write(&file, "not a program").unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
    let (output, status) = launch(dir.path(), b"", &[file.to_str().unwrap()]);
    assert_eq!(output.status.code(), Some(126), "{output:?}");
    assert!(status.contains("cannot execute"), "{status}");
}
