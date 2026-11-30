//! Offline semantic validation of an evaluated `system { ... }`.
//!
//! Everything here runs before any package index is fetched, so `graft-os check`,
//! `plan`, `build` and `switch` reject a broken system in milliseconds instead of
//! after downloading the Rootstock.

use crate::services;
use graft::lang::eval::SystemSpec;
use std::collections::BTreeMap;

/// One finding, with the record-key path it is about (`["services", "dns"]`) so the
/// CLI can point at its definition in the source.
#[derive(Debug, Clone)]
pub struct Issue {
    pub message: String,
    pub path: Vec<String>,
}

impl std::fmt::Display for Issue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

#[derive(Debug, Default)]
pub struct Report {
    pub errors: Vec<Issue>,
    pub warnings: Vec<Issue>,
}

impl Report {
    pub fn is_ok(&self) -> bool {
        self.errors.is_empty()
    }

    fn err(&mut self, path: &[&str], message: String) {
        self.errors.push(Issue {
            message,
            path: path.iter().map(|s| s.to_string()).collect(),
        });
    }

    fn warn(&mut self, path: &[&str], message: String) {
        self.warnings.push(Issue {
            message,
            path: path.iter().map(|s| s.to_string()).collect(),
        });
    }
}

pub fn validate_system(spec: &SystemSpec) -> Report {
    let mut r = Report::default();

    if !is_valid_hostname(&spec.hostname) {
        r.err(&["hostname"], format!(
            "hostname '{}' is not a valid RFC 1123 host name (1-63 chars of [a-zA-Z0-9-], not starting or ending with '-')",
            spec.hostname
        ));
    }

    // graft-init is the only PID 1; "posix" is the evaluator's default when `init` is unset.
    if !matches!(spec.init.as_str(), "posix" | "graft-init") {
        r.err(&["init"], format!(
            "init = \"{}\" is not supported: GraftOS always boots graft-init (declare `services` instead; drop the `init` key)",
            spec.init
        ));
    }
    if !spec.enable_units.is_empty() {
        r.err(&["enable_units"], format!(
            "enable_units ({}) is not supported: GraftOS has no systemd, declare `services` instead",
            spec.enable_units.join(", ")
        ));
    }
    if !spec.user_units.is_empty() {
        r.err(&["user_units"], format!(
            "user_units ({}) is not supported: GraftOS has no systemd user manager",
            spec.user_units.join(", ")
        ));
    }

    if let Err(e) = services::compile_services(&spec.services) {
        // Point at the first service the message names (`'x'` or the start of a cycle).
        let named = spec
            .services
            .keys()
            .find(|n| e.contains(&format!("'{}'", n)) || e.contains(&format!(": {} ->", n)));
        match named {
            Some(n) => r.err(&["services", n], format!("services: {}", e)),
            None => r.err(&["services"], format!("services: {}", e)),
        }
    }
    for (name, svc) in &spec.services {
        // Names become file names (/etc/graft/services/<name>.sh, /run/graft-sv/<name>.*).
        if !is_valid_service_name(name) {
            r.err(&["services", name], format!(
                "services.\"{}\": service names must match [A-Za-z0-9_][A-Za-z0-9_.@-]* (they become file names)",
                name
            ));
        }
        if svc.exec.trim().is_empty() {
            r.err(&["services", name, "exec"], format!("services.{}: `exec` is empty", name));
        }
        // services.list is a `|`-separated, line-oriented table.
        if svc.description.contains(['|', '\n', '\r']) {
            r.err(&["services", name, "description"], format!(
                "services.{}: description must not contain '|' or line breaks",
                name
            ));
        }
    }

    for path in spec.files.keys() {
        if !is_safe_absolute_path(path) {
            r.err(&["files", path], format!(
                "files.\"{}\": paths must be absolute and must not contain '.', '..' or empty components",
                path
            ));
        }
    }

    for key in spec.vars.keys() {
        if !is_shell_identifier(key) {
            r.err(&["vars", key], format!(
                "vars.{}: not a valid environment variable name ([A-Za-z_][A-Za-z0-9_]*), it would break /etc/profile.d",
                key
            ));
        }
    }

    validate_users(spec, &mut r);

    for (mountpoint, fs) in &spec.filesystems {
        if !is_safe_absolute_path(mountpoint) && mountpoint != "/" {
            r.err(&["filesystems", mountpoint], format!(
                "filesystems.\"{}\": mountpoint must be an absolute path",
                mountpoint
            ));
        }
        if fs.device.trim().is_empty() {
            r.err(&["filesystems", mountpoint, "device"], format!("filesystems.\"{}\": `device` is empty", mountpoint));
        }
        if fs.fs_type.trim().is_empty() {
            r.err(&["filesystems", mountpoint, "fsType"], format!("filesystems.\"{}\": `fsType` is empty", mountpoint));
        }
    }
    if !spec.filesystems.is_empty() && !spec.filesystems.contains_key("/") {
        r.warn(
            &["filesystems"],
            "filesystems declares mounts but no \"/\" entry: the root device must come from the kernel command line"
                .to_string(),
        );
    }

    // Warn when headless system services point at a `sandbox(...)` GUI app or when sandbox options conflict.
    let sandbox_primaries: Vec<&str> = spec
        .apps
        .iter()
        .filter(|a| a.is_sandbox())
        .filter_map(|a| a.primary_pkg.as_deref())
        .collect();
    for app in &spec.apps {
        if let Some(opts) = app.sandbox_options() {
            if !opts.host_shell && !opts.host_shell_args.is_empty() {
                r.warn(
                    &["apps"],
                    format!(
                        "sandbox app '{}' sets `host_shell_args` but `host_shell = false`; `host_shell_args` will be ignored",
                        app.primary_pkg.as_deref().unwrap_or("app")
                    ),
                );
            }
        }
    }
    if !sandbox_primaries.is_empty() {
        for (svc_name, svc) in &spec.services {
            let first_tok = svc.exec.split_whitespace().next().unwrap_or("");
            let bin = first_tok.rsplit('/').next().unwrap_or(first_tok);
            if sandbox_primaries.contains(&bin) {
                r.warn(
                    &["services", svc_name, "exec"],
                    format!(
                        "services.{}: exec '{}' references sandbox(...) app '{}'; system services run headless without a Wayland/X11 session",
                        svc_name, svc.exec, bin
                    ),
                );
            }
        }
    }

    r
}

fn validate_users(spec: &SystemSpec, r: &mut Report) {
    let mut uids: BTreeMap<u32, &str> = BTreeMap::new();
    for (name, u) in &spec.users {
        if !is_valid_username(name) {
            r.err(&["users", name], format!(
                "users.{}: not a valid user name (lowercase [a-z_][a-z0-9_-]*, at most 32 chars)",
                name
            ));
        }
        if let Some(uid) = u.uid {
            if uid == 0 && name != "root" {
                r.err(&["users", name, "uid"], format!("users.{}: uid 0 is reserved for root", name));
            }
            if let Some(other) = uids.insert(uid, name) {
                r.err(&["users", name, "uid"], format!(
                    "users.{} and users.{} both declare uid {}",
                    other, name, uid
                ));
            }
        }
        if !u.home.starts_with('/') {
            r.err(&["users", name, "home"], format!("users.{}: home '{}' must be an absolute path", name, u.home));
        }
        if !u.shell.starts_with('/') {
            r.err(&["users", name, "shell"], format!("users.{}: shell '{}' must be an absolute path", name, u.shell));
        }
        if u.password_hash.is_some() && u.initial_password.is_some() {
            r.warn(&["users", name], format!(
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
            "import alpine from registry.alpine {{ release = \"3.21\", arch = \"x86_64\" }}\n{}",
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
                base = compose alpine.{ busybox },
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
                base = compose alpine.{ busybox },
                files = { "etc/relative" = "x", "/etc/../shadow" = "y" },
                vars = { "MY-VAR" = "1" },
                services = {
                    a = { exec = "x", after = ["b"] },
                    b = { exec = "y", after = ["a"] },
                },
            }"#,
        );
        let r = validate_system(&s);
        let all = r.errors.iter().map(|e| e.message.clone()).collect::<Vec<_>>().join("\n");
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
                base = compose alpine.{ busybox },
                services = { "../evil" = { exec = "x", description = "a|b" } },
            }"#,
        );
        let all = validate_system(&s).errors.iter().map(|e| e.message.clone()).collect::<Vec<_>>().join("\n");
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
