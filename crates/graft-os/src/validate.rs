//! Offline semantic validation of an evaluated `system { ... }`.
//!
//! Everything here runs before any package index is fetched, so `graft-os check`,
//! `plan`, `build` and `switch` reject a broken system in milliseconds instead of
//! after downloading the Rootstock.

use crate::services;
use graft::lang::eval::SystemSpec;
use std::collections::BTreeMap;

#[derive(Debug, Default)]
pub struct Report {
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
}

impl Report {
    pub fn is_ok(&self) -> bool {
        self.errors.is_empty()
    }
}

pub fn validate_system(spec: &SystemSpec) -> Report {
    let mut r = Report::default();

    if !is_valid_hostname(&spec.hostname) {
        r.errors.push(format!(
            "hostname '{}' is not a valid RFC 1123 host name (1-63 chars of [a-zA-Z0-9-], not starting or ending with '-')",
            spec.hostname
        ));
    }

    if !matches!(spec.init.as_str(), "posix" | "graft-init" | "systemd") {
        r.errors.push(format!(
            "init = \"{}\" is unknown (expected \"posix\", \"graft-init\" or \"systemd\")",
            spec.init
        ));
    }
    if spec.init != "systemd" {
        if !spec.enable_units.is_empty() {
            r.warnings.push(format!(
                "enable_units ({}) has no effect unless init = \"systemd\"",
                spec.enable_units.join(", ")
            ));
        }
        if !spec.user_units.is_empty() {
            r.warnings.push(format!(
                "user_units ({}) has no effect unless init = \"systemd\"",
                spec.user_units.join(", ")
            ));
        }
    }

    if let Err(e) = services::compile_services(&spec.services) {
        r.errors.push(format!("services: {}", e));
    }
    for (name, svc) in &spec.services {
        // Names become file names (/etc/graft/services/<name>.sh, /run/graft-sv/<name>.*).
        if !is_valid_service_name(name) {
            r.errors.push(format!(
                "services.\"{}\": service names must match [A-Za-z0-9_][A-Za-z0-9_.@-]* (they become file names)",
                name
            ));
        }
        if svc.exec.trim().is_empty() {
            r.errors.push(format!("services.{}: `exec` is empty", name));
        }
        // services.list is a `|`-separated, line-oriented table.
        if svc.description.contains(['|', '\n', '\r']) {
            r.errors.push(format!(
                "services.{}: description must not contain '|' or line breaks",
                name
            ));
        }
    }

    for path in spec.files.keys() {
        if !is_safe_absolute_path(path) {
            r.errors.push(format!(
                "files.\"{}\": paths must be absolute and must not contain '.', '..' or empty components",
                path
            ));
        }
    }

    for key in spec.vars.keys() {
        if !is_shell_identifier(key) {
            r.errors.push(format!(
                "vars.{}: not a valid environment variable name ([A-Za-z_][A-Za-z0-9_]*), it would break /etc/profile.d",
                key
            ));
        }
    }

    validate_users(spec, &mut r);

    for (mountpoint, fs) in &spec.filesystems {
        if !is_safe_absolute_path(mountpoint) && mountpoint != "/" {
            r.errors.push(format!(
                "filesystems.\"{}\": mountpoint must be an absolute path",
                mountpoint
            ));
        }
        if fs.device.trim().is_empty() {
            r.errors.push(format!("filesystems.\"{}\": `device` is empty", mountpoint));
        }
        if fs.fs_type.trim().is_empty() {
            r.errors.push(format!("filesystems.\"{}\": `fsType` is empty", mountpoint));
        }
    }
    if !spec.filesystems.is_empty() && !spec.filesystems.contains_key("/") {
        r.warnings.push(
            "filesystems declares mounts but no \"/\" entry: the root device must come from the kernel command line"
                .to_string(),
        );
    }

    r
}

fn validate_users(spec: &SystemSpec, r: &mut Report) {
    let mut uids: BTreeMap<u32, &str> = BTreeMap::new();
    for (name, u) in &spec.users {
        if !is_valid_username(name) {
            r.errors.push(format!(
                "users.{}: not a valid user name (lowercase [a-z_][a-z0-9_-]*, at most 32 chars)",
                name
            ));
        }
        if let Some(uid) = u.uid {
            if uid == 0 && name != "root" {
                r.errors.push(format!("users.{}: uid 0 is reserved for root", name));
            }
            if let Some(other) = uids.insert(uid, name) {
                r.errors.push(format!(
                    "users.{} and users.{} both declare uid {}",
                    other, name, uid
                ));
            }
        }
        if !u.home.starts_with('/') {
            r.errors.push(format!("users.{}: home '{}' must be an absolute path", name, u.home));
        }
        if !u.shell.starts_with('/') {
            r.errors.push(format!("users.{}: shell '{}' must be an absolute path", name, u.shell));
        }
        if u.password_hash.is_some() && u.initial_password.is_some() {
            r.warnings.push(format!(
                "users.{}: both password_hash and initial_password are set; password_hash wins",
                name
            ));
        }
    }
}

fn is_valid_service_name(n: &str) -> bool {
    n.len() <= 64
        && n.chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
        && n.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '@' | '-'))
}

fn is_valid_hostname(h: &str) -> bool {
    (1..=63).contains(&h.len())
        && !h.starts_with('-')
        && !h.ends_with('-')
        && h.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

fn is_valid_username(n: &str) -> bool {
    let mut chars = n.chars();
    (1..=32).contains(&n.len())
        && chars
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c == '_')
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

fn is_shell_identifier(k: &str) -> bool {
    let mut chars = k.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// `/etc/foo.conf` yes; `etc/foo`, `/etc/../shadow`, `/etc//x`, `/` no.
fn is_safe_absolute_path(p: &str) -> bool {
    let Some(rel) = p.strip_prefix('/') else {
        return false;
    };
    !rel.is_empty() && !rel.split('/').any(|seg| matches!(seg, "" | "." | ".."))
}

#[cfg(test)]
mod tests {
    use super::*;
    use graft::lang;

    fn spec_of(src: &str) -> SystemSpec {
        let full = format!(
            "import debian from registry.debian {{ release = \"trixie\", arch = \"x86_64\" }}\n{}",
            src
        );
        let (_, out) = lang::check_and_eval(&full).expect("eval");
        match out.bindings.get("default") {
            Some(graft::lang::eval::Value::System(s)) => s.clone(),
            other => panic!("expected System, got {:?}", other.map(|v| v.to_string())),
        }
    }

    #[test]
    fn valid_system_passes() {
        let s = spec_of(
            r#"let default = system {
                hostname = "graft-box",
                base = compose debian.{ bash },
                files = { "/etc/motd" = "hi" },
                vars = { EDITOR = "vi" },
                services = {
                    a = { exec = "sleep 1" },
                    b = { exec = "sleep 2", after = ["a"] },
                },
            }"#,
        );
        let r = validate_system(&s);
        assert!(r.is_ok(), "{:?}", r);
    }

    #[test]
    fn reports_every_problem_at_once() {
        let s = spec_of(
            r#"let default = system {
                hostname = "-bad_host",
                init = "sytemd",
                base = compose debian.{ bash },
                files = { "etc/relative" = "x", "/etc/../shadow" = "y" },
                vars = { "MY-VAR" = "1" },
                services = {
                    a = { exec = "x", after = ["b"] },
                    b = { exec = "y", after = ["a"] },
                },
            }"#,
        );
        let r = validate_system(&s);
        let all = r.errors.join("\n");
        assert!(all.contains("hostname '-bad_host'"), "{}", all);
        assert!(all.contains("init = \"sytemd\""), "{}", all);
        assert!(all.contains("files.\"etc/relative\""), "{}", all);
        assert!(all.contains("files.\"/etc/../shadow\""), "{}", all);
        assert!(all.contains("vars.MY-VAR"), "{}", all);
        assert!(all.contains("a -> b -> a"), "{}", all);
    }

    #[test]
    fn rejects_unsafe_service_names_and_descriptions() {
        let s = spec_of(
            r#"let default = system {
                hostname = "box",
                base = compose debian.{ bash },
                services = { "../evil" = { exec = "x", description = "a|b" } },
            }"#,
        );
        let all = validate_system(&s).errors.join("\n");
        assert!(all.contains("services.\"../evil\": service names must match"), "{}", all);
        assert!(all.contains("description must not contain '|'"), "{}", all);
    }

    #[test]
    fn path_and_name_helpers() {
        assert!(is_safe_absolute_path("/etc/x.conf"));
        assert!(!is_safe_absolute_path("/"));
        assert!(!is_safe_absolute_path("/etc//x"));
        assert!(!is_safe_absolute_path("/etc/./x"));
        assert!(is_valid_username("jihoo"));
        assert!(!is_valid_username("Root"));
        assert!(is_valid_hostname("a-b1"));
        assert!(is_valid_service_name("getty@tty1"));
        assert!(is_valid_service_name("nginx.main"));
        assert!(!is_valid_service_name("../etc"));
        assert!(!is_valid_service_name(".hidden"));
        assert!(!is_valid_service_name("has space"));
        assert!(!is_valid_hostname("a.b"));
    }
}
