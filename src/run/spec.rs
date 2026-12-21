//! The OCI runtime spec of the container.
//!
//! Isolation is what containerd's defaults give a container, with one
//! deliberate change: no network namespace, the container shares the host's.
//! Its own PID, mount, IPC and UTS namespaces, containerd's default
//! capabilities and default seccomp profile, masked and read-only kernel
//! paths, no devices beyond the ones runc always creates, and never
//! privileged.

use std::collections::BTreeMap;
use std::fmt;

use serde_json::{Value, json};

use super::seccomp;
use super::user::ResolvedUser;
use crate::config::model::{ContainerConfig, EnvValue};

/// containerd's default capabilities (`oci.defaultUnixCaps`).
pub const DEFAULT_CAPABILITIES: [&str; 14] = [
    "CAP_CHOWN",
    "CAP_DAC_OVERRIDE",
    "CAP_FSETID",
    "CAP_FOWNER",
    "CAP_MKNOD",
    "CAP_NET_RAW",
    "CAP_SETGID",
    "CAP_SETUID",
    "CAP_SETFCAP",
    "CAP_SETPCAP",
    "CAP_NET_BIND_SERVICE",
    "CAP_SYS_CHROOT",
    "CAP_KILL",
    "CAP_AUDIT_WRITE",
];

/// What Docker sets when neither the image nor the block does.
const DEFAULT_PATH: &str = "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

#[derive(Debug, PartialEq, Eq)]
pub struct SpecError(String);

impl fmt::Display for SpecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SpecError {}

/// A host path bound into the container.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bind {
    pub source: String,
    pub destination: String,
    pub read_only: bool,
}

/// The program to run, as Docker composes it: `command` replaces the image's
/// `ENTRYPOINT` and, when it is given, drops the image's `CMD`; `args`
/// replace `CMD`.
pub fn process_args(
    config: &ContainerConfig,
    image_entrypoint: &[String],
    image_cmd: &[String],
) -> Result<Vec<String>, SpecError> {
    let entrypoint = config.command.as_deref().unwrap_or(image_entrypoint);
    let cmd = match (&config.args, &config.command) {
        (Some(args), _) => args.as_slice(),
        (None, Some(_)) => &[],
        (None, None) => image_cmd,
    };
    let args: Vec<String> = entrypoint.iter().chain(cmd).cloned().collect();
    if args.is_empty() {
        return Err(SpecError(
            "there is nothing to run: the block sets no command and the image has no \
             ENTRYPOINT or CMD"
                .to_string(),
        ));
    }
    Ok(args)
}

/// The image's environment with the block's `env` merged over it, then
/// `PATH`, `HOSTNAME` and `HOME` when nothing sets them, as Docker does.
///
/// A secret value is never part of it: the spec is saved on disk. Its name is
/// left out, the image's variable of that name included, and the launcher
/// ([`crate::launch`]) sets it.
pub fn merge_env(
    image_env: &[String],
    block_env: &BTreeMap<String, EnvValue>,
    hostname: &str,
    home: &str,
) -> Vec<String> {
    let mut env: Vec<(String, String)> = Vec::new();
    let mut set = |name: &str, value: &str| match env.iter_mut().find(|(n, _)| n == name) {
        Some(entry) => entry.1 = value.to_string(),
        None => env.push((name.to_string(), value.to_string())),
    };
    for entry in image_env {
        let (name, value) = entry.split_once('=').unwrap_or((entry, ""));
        set(name, value);
    }
    for (name, value) in block_env {
        if let EnvValue::Plain(value) = value {
            set(name, value);
        }
    }
    env.retain(|(name, _)| !matches!(block_env.get(name), Some(EnvValue::Secret(_))));
    let has = |env: &[(String, String)], name: &str| env.iter().any(|(n, _)| n == name);
    if !has(&env, "PATH") {
        let (name, value) = DEFAULT_PATH.split_once('=').expect("a name and a value");
        env.push((name.to_string(), value.to_string()));
    }
    if !has(&env, "HOSTNAME") {
        env.push(("HOSTNAME".to_string(), hostname.to_string()));
    }
    if !has(&env, "HOME") {
        env.push(("HOME".to_string(), home.to_string()));
    }
    env.into_iter()
        .map(|(name, value)| format!("{name}={value}"))
        .collect()
}

pub struct SpecInput<'a> {
    pub args: Vec<String>,
    pub env: Vec<String>,
    pub cwd: String,
    pub user: &'a ResolvedUser,
    pub hostname: &'a str,
    /// Rust's `std::env::consts::ARCH`.
    pub arch: &'a str,
    pub binds: Vec<Bind>,
}

fn depth(path: &str) -> usize {
    path.split('/').filter(|part| !part.is_empty()).count()
}

pub fn build_spec(input: SpecInput<'_>) -> Result<Value, SpecError> {
    let seccomp = seccomp::default_profile(input.arch, &DEFAULT_CAPABILITIES).ok_or_else(|| {
        SpecError(format!(
            "there is no seccomp profile for the architecture {}",
            input.arch
        ))
    })?;

    // A mount below another must come after it.
    let mut binds = input.binds;
    binds.sort_by_key(|bind| depth(&bind.destination));

    let mut mounts = vec![
        json!({"destination": "/proc", "type": "proc", "source": "proc",
               "options": ["nosuid", "noexec", "nodev"]}),
        json!({"destination": "/dev", "type": "tmpfs", "source": "tmpfs",
               "options": ["nosuid", "strictatime", "mode=755", "size=65536k"]}),
        json!({"destination": "/dev/pts", "type": "devpts", "source": "devpts",
               "options": ["nosuid", "noexec", "newinstance", "ptmxmode=0666", "mode=0620",
                           "gid=5"]}),
        json!({"destination": "/dev/shm", "type": "tmpfs", "source": "shm",
               "options": ["nosuid", "noexec", "nodev", "mode=1777", "size=65536k"]}),
        json!({"destination": "/dev/mqueue", "type": "mqueue", "source": "mqueue",
               "options": ["nosuid", "noexec", "nodev"]}),
        json!({"destination": "/sys", "type": "sysfs", "source": "sysfs",
               "options": ["nosuid", "noexec", "nodev", "ro"]}),
        json!({"destination": "/sys/fs/cgroup", "type": "cgroup", "source": "cgroup",
               "options": ["nosuid", "noexec", "nodev", "relatime", "ro"]}),
    ];
    for bind in binds {
        mounts.push(json!({
            "destination": bind.destination,
            "type": "bind",
            "source": bind.source,
            "options": ["rbind", if bind.read_only { "ro" } else { "rw" }],
        }));
    }

    let capabilities = json!(DEFAULT_CAPABILITIES);
    Ok(json!({
        "ociVersion": "1.1.0",
        "process": {
            "terminal": false,
            "user": {
                "uid": input.user.uid,
                "gid": input.user.gid,
                "additionalGids": input.user.additional_gids,
            },
            "args": input.args,
            "env": input.env,
            "cwd": input.cwd,
            "capabilities": {
                "bounding": capabilities,
                "effective": capabilities,
                "permitted": capabilities,
            },
        },
        "root": {"path": "rootfs", "readonly": false},
        "hostname": input.hostname,
        "mounts": mounts,
        "linux": {
            // No "network": the host's.
            "namespaces": [
                {"type": "pid"},
                {"type": "ipc"},
                {"type": "uts"},
                {"type": "mount"},
            ],
            "resources": {"devices": [{"allow": false, "access": "rwm"}]},
            "seccomp": seccomp,
            "maskedPaths": [
                "/proc/acpi", "/proc/asound", "/proc/kcore", "/proc/keys",
                "/proc/latency_stats", "/proc/timer_list", "/proc/timer_stats",
                "/proc/sched_debug", "/proc/scsi", "/sys/firmware",
                "/sys/devices/virtual/powercap",
            ],
            "readonlyPaths": [
                "/proc/bus", "/proc/fs", "/proc/irq", "/proc/sys", "/proc/sysrq-trigger",
            ],
        },
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::model::{ImageRef, RestartPolicy, SecretRef};

    fn config() -> ContainerConfig {
        ContainerConfig {
            image: ImageRef {
                registry: "docker.io".into(),
                repository: "library/busybox".into(),
                tag: None,
                digest: None,
            },
            command: None,
            args: None,
            env: BTreeMap::new(),
            files: vec![],
            volume_mounts: vec![],
            working_dir: None,
            user: None,
            restart_policy: RestartPolicy::Always,
            registry_credentials: None,
        }
    }

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn the_image_decides_when_the_block_says_nothing() {
        let args = process_args(&config(), &strings(&["/e"]), &strings(&["a", "b"])).unwrap();
        assert_eq!(args, ["/e", "a", "b"]);
    }

    #[test]
    fn command_replaces_the_entrypoint_and_drops_the_cmd() {
        let mut block = config();
        block.command = Some(strings(&["/bin/sh", "-c"]));
        let args = process_args(&block, &strings(&["/e"]), &strings(&["a"])).unwrap();
        assert_eq!(args, ["/bin/sh", "-c"]);
    }

    #[test]
    fn args_replace_the_cmd_and_keep_the_entrypoint() {
        let mut block = config();
        block.args = Some(strings(&["x"]));
        let args = process_args(&block, &strings(&["/e"]), &strings(&["a"])).unwrap();
        assert_eq!(args, ["/e", "x"]);
        block.command = Some(strings(&["/c"]));
        let args = process_args(&block, &strings(&["/e"]), &strings(&["a"])).unwrap();
        assert_eq!(args, ["/c", "x"]);
    }

    #[test]
    fn nothing_to_run_is_refused() {
        let error = process_args(&config(), &[], &[]).unwrap_err();
        assert!(error.to_string().contains("nothing to run"), "{error}");
        let mut block = config();
        block.command = Some(vec![]);
        assert!(process_args(&block, &strings(&["/e"]), &[]).is_err());
    }

    #[test]
    fn the_block_env_wins_and_defaults_fill_the_gaps() {
        let mut block = BTreeMap::new();
        block.insert("A".to_string(), EnvValue::Plain("block".into()));
        block.insert("NEW".to_string(), EnvValue::Plain("n".into()));
        let env = merge_env(
            &strings(&["A=image", "B=2", "EMPTY"]),
            &block,
            "host",
            "/root",
        );
        assert_eq!(
            env,
            [
                "A=block",
                "B=2",
                "EMPTY=",
                "NEW=n",
                DEFAULT_PATH,
                "HOSTNAME=host",
                "HOME=/root"
            ]
        );
    }

    #[test]
    fn the_image_path_and_home_are_kept() {
        let env = merge_env(
            &strings(&["PATH=/bin", "HOME=/h", "HOSTNAME=x"]),
            &BTreeMap::new(),
            "host",
            "/root",
        );
        assert_eq!(env, ["PATH=/bin", "HOME=/h", "HOSTNAME=x"]);
    }

    #[test]
    fn a_secret_is_not_in_the_environment_and_neither_is_the_image_value() {
        let mut block = BTreeMap::new();
        block.insert("S".to_string(), EnvValue::Secret(SecretRef::new("ref")));
        let env = merge_env(&strings(&["S=image", "PATH=/bin"]), &block, "h", "/");
        assert_eq!(env, ["PATH=/bin", "HOSTNAME=h", "HOME=/"]);
    }

    fn spec(binds: Vec<Bind>) -> Value {
        let user = ResolvedUser {
            uid: 1000,
            gid: 1000,
            additional_gids: vec![50],
            home: None,
        };
        build_spec(SpecInput {
            args: strings(&["/bin/true"]),
            env: strings(&["A=1"]),
            cwd: "/w".into(),
            user: &user,
            hostname: "host",
            arch: "x86_64",
            binds,
        })
        .unwrap()
    }

    #[test]
    fn the_container_shares_the_host_network_and_nothing_else() {
        let spec = spec(vec![]);
        let types: Vec<&str> = spec["linux"]["namespaces"]
            .as_array()
            .unwrap()
            .iter()
            .map(|ns| ns["type"].as_str().unwrap())
            .collect();
        assert_eq!(types, ["pid", "ipc", "uts", "mount"]);
        assert!(
            spec["linux"]["namespaces"]
                .as_array()
                .unwrap()
                .iter()
                .all(|ns| ns.get("path").is_none())
        );
    }

    #[test]
    fn it_is_not_privileged() {
        let spec = spec(vec![]);
        let caps = spec["process"]["capabilities"]["effective"]
            .as_array()
            .unwrap();
        assert_eq!(caps.len(), DEFAULT_CAPABILITIES.len());
        assert!(!caps.iter().any(|cap| cap == "CAP_SYS_ADMIN"));
        assert!(spec["process"]["capabilities"].get("ambient").is_none());
        assert_eq!(spec["linux"]["seccomp"]["defaultAction"], "SCMP_ACT_ERRNO");
        assert_eq!(
            spec["linux"]["resources"]["devices"],
            json!([{"allow": false, "access": "rwm"}])
        );
        assert!(spec["linux"].get("devices").is_none());
        assert_eq!(spec["root"]["readonly"], false);
        assert_eq!(spec["process"]["user"]["additionalGids"], json!([50]));
        assert_eq!(spec["process"]["cwd"], "/w");
    }

    #[test]
    fn binds_come_after_the_defaults_and_parents_before_children() {
        let spec = spec(vec![
            Bind {
                source: "/run/f".into(),
                destination: "/data/conf/app.toml".into(),
                read_only: true,
            },
            Bind {
                source: "/var/lib/origin/volumes/v".into(),
                destination: "/data".into(),
                read_only: false,
            },
        ]);
        let mounts = spec["mounts"].as_array().unwrap();
        let binds: Vec<&Value> = mounts.iter().filter(|m| m["type"] == "bind").collect();
        assert_eq!(binds[0]["destination"], "/data");
        assert_eq!(binds[0]["options"], json!(["rbind", "rw"]));
        assert_eq!(binds[1]["destination"], "/data/conf/app.toml");
        assert_eq!(binds[1]["options"], json!(["rbind", "ro"]));
        assert_eq!(mounts[0]["destination"], "/proc");
    }

    #[test]
    fn an_architecture_without_a_seccomp_profile_is_refused() {
        let user = ResolvedUser {
            uid: 0,
            gid: 0,
            additional_gids: vec![],
            home: None,
        };
        let result = build_spec(SpecInput {
            args: strings(&["x"]),
            env: vec![],
            cwd: "/".into(),
            user: &user,
            hostname: "h",
            arch: "riscv64",
            binds: vec![],
        });
        assert!(result.is_err());
    }
}
