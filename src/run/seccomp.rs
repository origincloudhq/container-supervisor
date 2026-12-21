//! The default seccomp profile of the container.
//!
//! containerd's default profile is Docker's, built in Go; the OCI spec
//! wants it expanded, so the same profile is kept here as data
//! (`seccomp-default.json`, `seccomp/default.json` of github.com/moby/profiles,
//! Apache-2.0) and expanded for the host's architecture and the container's
//! capabilities the way Docker does: an entry that names architectures
//! applies only on those, and an entry that depends on a capability applies
//! only if the container has it, or only if it lacks it. Entries that need
//! a minimum kernel (`ptrace` from 4.8) are taken as met: the OS ships a
//! current kernel.

use serde_json::{Value, json};

const PROFILE: &str = include_str!("seccomp-default.json");

/// The OCI `linux.seccomp` object for `arch` (Rust's `std::env::consts::ARCH`)
/// and the capabilities the container is granted (`CAP_…` names), or `None`
/// for an architecture the profile does not cover.
pub fn default_profile(arch: &str, capabilities: &[&str]) -> Option<Value> {
    let (go_arch, native) = match arch {
        "x86_64" => ("amd64", "SCMP_ARCH_X86_64"),
        "aarch64" => ("arm64", "SCMP_ARCH_AARCH64"),
        _ => return None,
    };
    let profile: Value = serde_json::from_str(PROFILE).expect("the embedded profile is JSON");

    let mut architectures = vec![json!(native)];
    for entry in profile["archMap"].as_array()? {
        if entry["architecture"] == native {
            architectures.extend(entry["subArchitectures"].as_array()?.iter().cloned());
        }
    }

    let syscalls: Vec<Value> = profile["syscalls"]
        .as_array()?
        .iter()
        .filter(|entry| applies(entry, go_arch, capabilities))
        .map(rule)
        .collect();

    Some(json!({
        "defaultAction": profile["defaultAction"],
        "defaultErrnoRet": profile["defaultErrnoRet"],
        "architectures": architectures,
        "syscalls": syscalls,
    }))
}

fn strings(value: &Value) -> Vec<&str> {
    value
        .as_array()
        .map(|items| items.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default()
}

fn applies(entry: &Value, arch: &str, capabilities: &[&str]) -> bool {
    let (includes, excludes) = (&entry["includes"], &entry["excludes"]);
    let included_arches = strings(&includes["arches"]);
    if !included_arches.is_empty() && !included_arches.contains(&arch) {
        return false;
    }
    if strings(&excludes["arches"]).contains(&arch) {
        return false;
    }
    if !strings(&includes["caps"])
        .iter()
        .all(|cap| capabilities.contains(cap))
    {
        return false;
    }
    !strings(&excludes["caps"])
        .iter()
        .any(|cap| capabilities.contains(cap))
}

/// The OCI form of a profile entry.
fn rule(entry: &Value) -> Value {
    let mut rule = json!({
        "names": entry["names"],
        "action": entry["action"],
    });
    if let Some(errno) = entry.get("errnoRet").filter(|value| !value.is_null()) {
        rule["errnoRet"] = errno.clone();
    }
    if let Some(args) = entry["args"].as_array().filter(|args| !args.is_empty()) {
        rule["args"] = Value::Array(args.clone());
    }
    rule
}

#[cfg(test)]
mod tests {
    use super::*;

    fn allowed(profile: &Value, name: &str) -> bool {
        profile["syscalls"].as_array().unwrap().iter().any(|rule| {
            rule["action"] == "SCMP_ACT_ALLOW"
                && rule.get("args").is_none()
                && rule["names"].as_array().unwrap().iter().any(|n| n == name)
        })
    }

    #[test]
    fn the_default_action_refuses_what_is_not_listed() {
        let profile = default_profile("x86_64", &[]).unwrap();
        assert_eq!(profile["defaultAction"], "SCMP_ACT_ERRNO");
        assert_eq!(profile["defaultErrnoRet"], 1);
        assert_eq!(profile["architectures"][0], "SCMP_ARCH_X86_64");
        assert!(profile["architectures"].as_array().unwrap().len() > 1);
    }

    #[test]
    fn dangerous_calls_follow_the_capabilities() {
        let without = default_profile("x86_64", &[]).unwrap();
        assert!(!allowed(&without, "mount"));
        assert!(!allowed(&without, "chroot"));
        assert!(allowed(&without, "read"));
        assert!(!allowed(&without, "reboot"));
        assert!(!allowed(&without, "kexec_load"));

        let with = default_profile("x86_64", &["CAP_SYS_ADMIN", "CAP_SYS_CHROOT"]).unwrap();
        assert!(allowed(&with, "mount"));
        assert!(allowed(&with, "chroot"));
    }

    #[test]
    fn entries_for_other_architectures_are_left_out() {
        let amd64 = default_profile("x86_64", &[]).unwrap();
        let arm64 = default_profile("aarch64", &[]).unwrap();
        // arch_prctl exists on x86 only, the profile names it for amd64.
        assert!(allowed(&amd64, "arch_prctl"));
        assert!(!allowed(&arm64, "arch_prctl"));
        assert_eq!(arm64["architectures"][0], "SCMP_ARCH_AARCH64");
    }

    #[test]
    fn an_architecture_without_a_profile_has_none() {
        assert!(default_profile("riscv64", &[]).is_none());
    }
}
