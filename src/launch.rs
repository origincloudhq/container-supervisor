//! The launcher: how a secret `env` value reaches the container's process
//! without being in its OCI spec.
//!
//! containerd saves a container's spec, `process.env` included, in its
//! database under `/var/lib/containerd`, on the instance's disk. So the spec
//! of a container with a secret `env` value does not name the value. It runs
//! this program instead, the supervisor's own static binary bound read-only
//! at [`LAUNCHER`], which reads the values from a file on the tmpfs, puts
//! them in its environment and replaces itself (`execve`) with the real
//! command. The command keeps PID 1, so signals and the exit code are as
//! without the launcher.
//!
//! When the command cannot be run, the launcher says why in the status file,
//! which tells the supervisor that the start failed and the exit code is not
//! the command's.

use std::ffi::{CString, OsStr, OsString};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::process::ExitCode;

use crate::secrets::Payload;

/// The argument that makes the binary a launcher.
pub const FLAG: &str = "--launch";

/// Where the container sees the launcher, the values and the status file.
pub const LAUNCHER: &str = "/.origin/launcher";
pub const ENV_FILE: &str = "/.origin/env";
pub const STATUS_FILE: &str = "/.origin/status";

/// The shell's codes for a command that is not there, and one that cannot be
/// executed.
const NOT_FOUND: u8 = 127;
const NOT_EXECUTABLE: u8 = 126;

/// The process's arguments that run `command` through the launcher.
pub fn wrap(command: Vec<String>) -> Vec<String> {
    [LAUNCHER, FLAG, ENV_FILE, STATUS_FILE, "--"]
        .into_iter()
        .map(str::to_string)
        .chain(command)
        .collect()
}

/// The values' file: `NAME=value`, each ended by a NUL byte, which neither a
/// name nor a value has.
pub fn encode_env(env: &[(String, Payload)]) -> Vec<u8> {
    let mut out = Vec::new();
    for (name, value) in env {
        out.extend_from_slice(name.as_bytes());
        out.push(b'=');
        out.extend_from_slice(value.expose());
        out.push(0);
    }
    out
}

/// Sets the values of an [`encode_env`] file over `env`.
fn merge(env: &mut Vec<(OsString, OsString)>, file: &[u8]) {
    for entry in file.split(|byte| *byte == 0).filter(|e| !e.is_empty()) {
        let mut parts = entry.splitn(2, |byte| *byte == b'=');
        let name = OsString::from_vec(parts.next().unwrap_or_default().to_vec());
        let value = OsString::from_vec(parts.next().unwrap_or_default().to_vec());
        env.retain(|(existing, _)| *existing != name);
        env.push((name, value));
    }
}

/// Runs the launcher with the arguments after [`FLAG`]:
/// `<env file> <status file> -- <command> [args…]`. Returns only if the
/// command could not be run.
pub fn run(args: Vec<OsString>) -> ExitCode {
    let (env_file, status_file, command) = match args.as_slice() {
        [env_file, status_file, separator, command @ ..]
            if separator == "--" && !command.is_empty() =>
        {
            (env_file, status_file, command)
        }
        _ => {
            eprintln!("usage: {FLAG} <env file> <status file> -- <command> [args...]");
            return ExitCode::from(NOT_EXECUTABLE);
        }
    };
    let (code, message) = match fs::read(env_file) {
        Ok(file) => {
            let mut env: Vec<(OsString, OsString)> = std::env::vars_os().collect();
            merge(&mut env, &file);
            let error = exec(command, &env);
            let code = match error.kind() {
                io::ErrorKind::NotFound => NOT_FOUND,
                _ => NOT_EXECUTABLE,
            };
            let name = command[0].to_string_lossy();
            (code, format!("cannot execute {name:?}: {error}"))
        }
        Err(error) => (
            NOT_EXECUTABLE,
            format!("the launcher cannot read the secret values: {error}"),
        ),
    };
    let told = OpenOptions::new()
        .write(true)
        .open(status_file)
        .and_then(|mut status| status.write_all(message.as_bytes()));
    if told.is_err() {
        eprintln!("{message}");
    }
    ExitCode::from(code)
}

/// `execve`, looking a command without a slash up in the environment's
/// `PATH` as runc does. Returns only with the error.
fn exec(command: &[OsString], env: &[(OsString, OsString)]) -> io::Error {
    let c_string = |bytes: &[u8]| {
        CString::new(bytes).map_err(|_| io::Error::other("a NUL byte in an argument"))
    };
    let argv: io::Result<Vec<CString>> = command.iter().map(|a| c_string(a.as_bytes())).collect();
    let envp: io::Result<Vec<CString>> = env
        .iter()
        .map(|(name, value)| c_string(&[name.as_bytes(), b"=", value.as_bytes()].concat()))
        .collect();
    let (argv, envp) = match (argv, envp) {
        (Ok(argv), Ok(envp)) => (argv, envp),
        (Err(error), _) | (_, Err(error)) => return error,
    };
    let pointers = |strings: &[CString]| {
        strings
            .iter()
            .map(|s| s.as_ptr())
            .chain([std::ptr::null()])
            .collect::<Vec<_>>()
    };
    let (argv_pointers, envp_pointers) = (pointers(&argv), pointers(&envp));

    // Rust's runtime ignores SIGPIPE, and an ignored signal stays ignored
    // through execve: the command gets the default, as without a launcher.
    // SAFETY: setting a disposition to the default has no preconditions.
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };

    let execute = |path: &CString| {
        // SAFETY: the path and every entry are NUL-terminated strings that
        // live through the call, and both arrays end with a null pointer.
        unsafe {
            libc::execve(
                path.as_ptr(),
                argv_pointers.as_ptr(),
                envp_pointers.as_ptr(),
            )
        };
        io::Error::last_os_error()
    };

    let program = command[0].as_bytes();
    if program.contains(&b'/') {
        return execute(&argv[0]);
    }
    let path = env
        .iter()
        .find(|(name, _)| name == OsStr::new("PATH"))
        .map(|(_, value)| value.as_bytes())
        .unwrap_or_default();
    let mut denied = None;
    for dir in path.split(|byte| *byte == b':') {
        let dir = if dir.is_empty() { &b"."[..] } else { dir };
        let Ok(candidate) = c_string(&[dir, b"/", program].concat()) else {
            continue;
        };
        let error = execute(&candidate);
        match error.raw_os_error() {
            Some(libc::ENOENT | libc::ENOTDIR) => {}
            Some(libc::EACCES) => denied = Some(error),
            _ => return error,
        }
    }
    denied.unwrap_or_else(|| io::Error::new(io::ErrorKind::NotFound, "not found in PATH"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair(name: &str, value: &str) -> (OsString, OsString) {
        (name.into(), value.into())
    }

    #[test]
    fn the_command_is_wrapped() {
        let args = wrap(vec!["nginx".into(), "-g".into()]);
        assert_eq!(
            args,
            [LAUNCHER, FLAG, ENV_FILE, STATUS_FILE, "--", "nginx", "-g"]
        );
    }

    #[test]
    fn the_values_are_read_back_byte_for_byte_and_replace_others() {
        let file = encode_env(&[
            ("A".to_string(), Payload::new(*b"x=y\nz \xff")),
            ("EMPTY".to_string(), Payload::new(*b"")),
        ]);
        let mut env = vec![pair("A", "image"), pair("B", "2")];
        merge(&mut env, &file);
        assert_eq!(
            env,
            [
                pair("B", "2"),
                ("A".into(), OsString::from_vec(b"x=y\nz \xff".to_vec())),
                pair("EMPTY", ""),
            ]
        );
    }
}
