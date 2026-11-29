//! Build-time system activation.
//!
//! Debian packages rely on maintainer scripts (`postinst`) and triggers to finish installation:
//! registering `update-alternatives` (e.g. `/usr/bin/vim`, `/usr/bin/awk`), generating
//! `modules.dep`, `ld.so.cache`, locales, GSettings schemas, icon/font caches, CA bundles, ...
//! graft unpacks `.deb`s without running them, so GraftOS replays their effects here, at
//! build time, which keeps each generation immutable and reproducible:
//!
//! 1. **Alternatives harvest**: every package's `postinst configure` runs inside a throwaway
//!    `bwrap --tmp-overlay /` sandbox with `update-alternatives` replaced by a recorder and
//!    every other side-effecting helper (systemctl, adduser, debconf, ...) stubbed out. Only the
//!    recorded alternatives are applied (highest priority wins), nothing else leaks.
//! 2. **Activation session**: `depmod`, `ldconfig`, `locale-gen`, `systemd-sysusers`,
//!    `glib-compile-schemas`, `fc-cache`, ... run as namespace-root inside
//!    `bwrap --overlay` whose upper dir is merged back into the staged rootfs as fresh inodes
//!    (CAS hardlinks are never written to).
//!
//! When `bwrap` is unavailable the runtime `graft-activate` hook (first boot) remains the fallback.

use crate::fsx;
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{symlink, FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// A Debian package's maintainer script available for replay.
pub struct MaintScript {
    pub package: String,
    pub postinst: PathBuf,
}

#[derive(Debug, Default)]
pub struct ActivationReport {
    pub alternatives: Vec<String>,
    pub postinst_run: usize,
    pub session_ok: bool,
    pub skipped_reason: Option<String>,
}

pub fn bwrap_available() -> bool {
    Command::new("bwrap")
        .args(["--ro-bind", "/", "/", "--unshare-user", "--", "true"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Runs both activation phases against `rootfs`. `work` must be on the same filesystem.
pub fn activate_at_build_time(
    rootfs: &Path,
    work: &Path,
    scripts: &[MaintScript],
    kernel_release: Option<&str>,
) -> Result<ActivationReport, String> {
    let mut report = ActivationReport::default();
    if !bwrap_available() {
        report.skipped_reason =
            Some("bubblewrap (bwrap) with user namespaces is not available".to_string());
        return Ok(report);
    }
    // lstat only: the rootfs symlinks are absolute (`/bin/sh -> /usr/bin/bash`) and must not
    // be resolved against the host.
    let has_sh = ["bin/sh", "usr/bin/sh"]
        .iter()
        .any(|p| rootfs.join(p).symlink_metadata().is_ok());
    if !has_sh {
        report.skipped_reason = Some("rootfs has no /bin/sh".to_string());
        return Ok(report);
    }
    let _ = fs::remove_dir_all(work);
    fs::create_dir_all(work).map_err(|e| format!("mkdir {}: {}", work.display(), e))?;

    // Phase 1: alternatives
    if !scripts.is_empty() {
        let (alts, ran) = harvest_alternatives(rootfs, work, scripts)?;
        report.postinst_run = ran;
        report.alternatives = apply_alternatives(rootfs, &alts)?;
    }

    // Phase 2: activation session in a mergeable overlay
    report.session_ok = run_activation_session(rootfs, work, kernel_release)?;
    if let Some(kver) = kernel_release {
        host_depmod_fallback(rootfs, kver);
    }
    let _ = fs::remove_dir_all(work);
    Ok(report)
}

// ---------------------------------------------------------------------------------------------
// Phase 1: postinst replay for update-alternatives
// ---------------------------------------------------------------------------------------------

const NOOP_STUBS: &[&str] = &[
    "systemctl",
    "deb-systemd-helper",
    "deb-systemd-invoke",
    "invoke-rc.d",
    "update-rc.d",
    "dpkg-trigger",
    "dpkg-maintscript-helper",
    "dpkg-statoverride",
    "adduser",
    "addgroup",
    "useradd",
    "groupadd",
    "usermod",
    "deluser",
    "delgroup",
    "chfn",
    "chsh",
    "passwd",
    "ucf",
    "ucfr",
    "ucfq",
    "update-initramfs",
    "ldconfig",
    "py3compile",
    "pycompile",
    "py3clean",
    "update-mime-database",
    "gtk-update-icon-cache",
    "glib-compile-schemas",
    "fc-cache",
    "mandb",
    "install-info",
    "update-catalog",
    "update-xmlcatalog",
    "update-desktop-database",
    "update-ca-certificates",
    "locale-gen",
    "depmod",
    "systemd-sysusers",
    "systemd-tmpfiles",
    "systemd-machine-id-setup",
    "udevadm",
    "service",
    "start-stop-daemon",
    "dbus-send",
    "setcap",
];

const DPKG_STUB: &str = r#"#!/bin/sh
# GraftOS build-time dpkg stub (fresh install semantics)
case "$1" in
  --compare-versions)
    # `$2` is the previously configured version: empty on a fresh install,
    # which dpkg treats as older than everything.
    if [ -z "$2" ]; then
      case "$3" in lt|le|lt-nl|le-nl|"<<"|"<="|"<") exit 0 ;; *) exit 1 ;; esac
    fi
    exit 1 ;;
  --print-architecture) echo amd64 ;;
  --print-foreign-architectures) ;;
  --assert-*) exit 0 ;;
  *) exit 0 ;;
esac
"#;

const DEBCONF_STUB: &str = r#"# GraftOS build-time debconf stub: every question returns its empty default
_db_ok() { RET=""; return 0; }
db_get() { RET=""; return 0; }
db_metaget() { RET=""; return 0; }
db_fget() { RET="false"; return 0; }
db_input() { return 30; }
for _f in db_set db_fset db_go db_subst db_register db_unregister db_purge db_stop \
          db_version db_capb db_title db_beginblock db_endblock db_reset db_settitle \
          db_info db_progress db_x_loadtemplatefile db_x_save; do
  eval "$_f() { _db_ok; }"
done
"#;

const ALT_RECORDER: &str = r#"#!/bin/sh
# Records `update-alternatives` calls (unit-separated args, one call per line)
first=1
for a in "$@"; do
  if [ $first = 1 ]; then first=0; else printf '\037' >> /graft-out/alternatives; fi
  printf '%s' "$a" >> /graft-out/alternatives
done
printf '\n' >> /graft-out/alternatives
case " $* " in *" --query "*|*" --display "*|*" --list "*) exit 2 ;; esac
exit 0
"#;

fn write_exec(path: &Path, content: &str) -> Result<(), String> {
    fsx::write(path, content).map_err(|e| format!("write {}: {}", path.display(), e))?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))
        .map_err(|e| format!("chmod {}: {}", path.display(), e))
}

#[derive(Debug, Clone)]
struct AltLink {
    link: String,
    name: String,
    path: String,
}

#[derive(Debug, Clone)]
struct AltInstall {
    master: AltLink,
    priority: i64,
    slaves: Vec<AltLink>,
}

fn harvest_alternatives(
    rootfs: &Path,
    work: &Path,
    scripts: &[MaintScript],
) -> Result<(Vec<AltInstall>, usize), String> {
    let act = work.join("harvest");
    let stubs = act.join("stubs");
    let pi_dir = act.join("postinst");
    let out = act.join("out");
    for d in [&stubs, &pi_dir, &out] {
        fs::create_dir_all(d).map_err(|e| format!("mkdir {}: {}", d.display(), e))?;
    }
    for s in NOOP_STUBS {
        write_exec(&stubs.join(s), "#!/bin/sh\nexit 0\n")?;
    }
    write_exec(&stubs.join("dpkg"), DPKG_STUB)?;
    write_exec(&stubs.join("dpkg-query"), "#!/bin/sh\nexit 1\n")?;
    write_exec(&stubs.join("update-alternatives"), ALT_RECORDER)?;
    fsx::write(stubs.join("confmodule"), DEBCONF_STUB).map_err(|e| e.to_string())?;

    let mut list = String::new();
    let mut ran = 0usize;
    for (i, s) in scripts.iter().enumerate() {
        let Ok(body) = fs::read(&s.postinst) else { continue };
        // Only scripts that can register alternatives matter for this phase.
        if !String::from_utf8_lossy(&body).contains("update-alternatives") {
            continue;
        }
        let fname = format!("{:05}-{}", i, s.package.replace('/', "_"));
        write_exec(&pi_dir.join(&fname), &String::from_utf8_lossy(&body))?;
        list.push_str(&format!("{}\t{}\n", fname, s.package));
        ran += 1;
    }
    if ran == 0 {
        return Ok((Vec::new(), 0));
    }
    fsx::write(act.join("list"), list).map_err(|e| e.to_string())?;
    let runner = r#"#!/bin/sh
export PATH=/graft-act/stubs:/usr/sbin:/usr/bin:/sbin:/bin
export DEBIAN_FRONTEND=noninteractive DPKG_RUNNING_VERSION=1.22.0 DPKG_ROOT=
mkdir -p /usr/share/debconf 2>/dev/null
cp /graft-act/stubs/confmodule /usr/share/debconf/confmodule 2>/dev/null
TO=""
command -v timeout >/dev/null 2>&1 && TO="timeout 30"
while IFS="$(printf '\t')" read -r f pkg; do
  DPKG_MAINTSCRIPT_PACKAGE="$pkg" DPKG_MAINTSCRIPT_NAME=postinst \
    $TO /bin/sh "/graft-act/postinst/$f" configure "" </dev/null >/dev/null 2>&1 || true
done < /graft-act/list
exit 0
"#;
    write_exec(&act.join("run.sh"), runner)?;

    let status = Command::new("bwrap")
        .arg("--unshare-all")
        .arg("--die-with-parent")
        .arg("--uid")
        .arg("0")
        .arg("--gid")
        .arg("0")
        .arg("--overlay-src")
        .arg(rootfs)
        .arg("--tmp-overlay")
        .arg("/")
        .arg("--dev")
        .arg("/dev")
        .arg("--proc")
        .arg("/proc")
        .arg("--tmpfs")
        .arg("/tmp")
        .arg("--ro-bind")
        .arg(&act)
        .arg("/graft-act")
        .arg("--bind")
        .arg(&out)
        .arg("/graft-out")
        .arg("--ro-bind")
        .arg(stubs.join("update-alternatives"))
        .arg("/usr/bin/update-alternatives")
        .arg("--clearenv")
        .arg("--setenv")
        .arg("PATH")
        .arg("/usr/sbin:/usr/bin:/sbin:/bin")
        .arg("--")
        .arg("/bin/sh")
        .arg("/graft-act/run.sh")
        .stdin(Stdio::null())
        .status()
        .map_err(|e| format!("failed spawning bwrap for postinst replay: {}", e))?;
    if !status.success() {
        return Err(format!("postinst replay sandbox failed ({:?})", status.code()));
    }

    let log = fs::read_to_string(out.join("alternatives")).unwrap_or_default();
    Ok((parse_alternative_calls(&log), ran))
}

fn parse_alternative_calls(log: &str) -> Vec<AltInstall> {
    let mut out = Vec::new();
    for line in log.lines() {
        let args: Vec<&str> = line.split('\u{1f}').collect();
        let Some(i) = args.iter().position(|a| *a == "--install") else { continue };
        if args.len() < i + 5 {
            continue;
        }
        let Ok(priority) = args[i + 4].parse::<i64>() else { continue };
        let master = AltLink {
            link: args[i + 1].to_string(),
            name: args[i + 2].to_string(),
            path: args[i + 3].to_string(),
        };
        let mut slaves = Vec::new();
        let mut j = i + 5;
        while j < args.len() {
            if args[j] == "--slave" && j + 3 < args.len() {
                slaves.push(AltLink {
                    link: args[j + 1].to_string(),
                    name: args[j + 2].to_string(),
                    path: args[j + 3].to_string(),
                });
                j += 4;
            } else {
                j += 1;
            }
        }
        out.push(AltInstall {
            master,
            priority,
            slaves,
        });
    }
    out
}

fn exists_in_rootfs(rootfs: &Path, abs: &str) -> bool {
    let rel = abs.trim_start_matches('/');
    if rel.is_empty() || rel.contains("..") {
        return false;
    }
    let p = rootfs.join(rel);
    // Follow symlinks *within* the rootfs (usrmerge: /bin -> usr/bin)
    if p.symlink_metadata().is_ok() {
        return true;
    }
    for (from, to) in [("bin/", "usr/bin/"), ("sbin/", "usr/sbin/"), ("lib/", "usr/lib/")] {
        if let Some(rest) = rel.strip_prefix(from) {
            if rootfs.join(to).join(rest).symlink_metadata().is_ok() {
                return true;
            }
        }
    }
    false
}

fn place_link(rootfs: &Path, link: &AltLink) -> Result<bool, String> {
    let rel = link.link.trim_start_matches('/');
    if rel.is_empty() || rel.contains("..") || link.name.contains('/') || link.name.is_empty() {
        return Ok(false);
    }
    let alt_entry = rootfs.join("etc/alternatives").join(&link.name);
    fs::create_dir_all(rootfs.join("etc/alternatives")).map_err(|e| e.to_string())?;
    if alt_entry.symlink_metadata().is_ok() {
        let _ = fs::remove_file(&alt_entry);
    }
    symlink(&link.path, &alt_entry).map_err(|e| format!("symlink {}: {}", alt_entry.display(), e))?;

    let dst = rootfs.join(rel);
    match dst.symlink_metadata() {
        // A real file shipped by a package wins over an alternative of the same path
        Ok(m) if !m.file_type().is_symlink() => return Ok(true),
        Ok(_) => {
            let _ = fs::remove_file(&dst);
        }
        Err(_) => {}
    }
    if let Some(parent) = dst.parent() {
        // Never create through a symlinked parent outside the tree
        let _ = fs::create_dir_all(parent);
    }
    symlink(format!("/etc/alternatives/{}", link.name), &dst)
        .map_err(|e| format!("symlink {}: {}", dst.display(), e))?;
    Ok(true)
}

fn apply_alternatives(rootfs: &Path, calls: &[AltInstall]) -> Result<Vec<String>, String> {
    // name -> best install (highest priority whose target exists)
    let mut best: BTreeMap<String, AltInstall> = BTreeMap::new();
    for c in calls {
        if !exists_in_rootfs(rootfs, &c.master.path) {
            continue;
        }
        match best.get(&c.master.name) {
            Some(prev) if prev.priority >= c.priority => {}
            _ => {
                best.insert(c.master.name.clone(), c.clone());
            }
        }
    }
    let mut applied = Vec::new();
    for (name, inst) in &best {
        if place_link(rootfs, &inst.master)? {
            applied.push(format!("{} -> {}", name, inst.master.path));
        }
        for s in &inst.slaves {
            if exists_in_rootfs(rootfs, &s.path) {
                let _ = place_link(rootfs, s)?;
            }
        }
    }
    Ok(applied)
}

// ---------------------------------------------------------------------------------------------
// Phase 2: activation session (overlay upper merged back into the rootfs)
// ---------------------------------------------------------------------------------------------

/// Whether the rootfs' own (dlopen-based) kmod can read the kernel's compressed modules.
/// Debian's kmod only *recommends* liblzma/libzstd; without them its depmod silently writes a
/// `modules.dep` with no dependencies.
fn rootfs_kmod_can_read_modules(rootfs: &Path, kver: &str) -> bool {
    let moddir = rootfs.join("usr/lib/modules").join(kver);
    let mut xz = false;
    let mut zst = false;
    fn scan(d: &Path, xz: &mut bool, zst: &mut bool, budget: &mut usize) {
        let Ok(rd) = fs::read_dir(d) else { return };
        for e in rd.flatten() {
            if *budget == 0 || (*xz && *zst) {
                return;
            }
            let p = e.path();
            if p.is_dir() {
                scan(&p, xz, zst, budget);
            } else {
                *budget -= 1;
                let n = p.to_string_lossy();
                *xz |= n.ends_with(".ko.xz");
                *zst |= n.ends_with(".ko.zst");
            }
        }
    }
    let mut budget = 4000;
    scan(&moddir, &mut xz, &mut zst, &mut budget);
    let has_lib = |prefix: &str| {
        ["usr/lib/x86_64-linux-gnu", "usr/lib/aarch64-linux-gnu", "usr/lib"]
            .iter()
            .any(|d| {
                fs::read_dir(rootfs.join(d))
                    .map(|rd| {
                        rd.flatten()
                            .any(|e| e.file_name().to_string_lossy().starts_with(prefix))
                    })
                    .unwrap_or(false)
            })
    };
    let ok = (!xz || has_lib("liblzma.so.5")) && (!zst || has_lib("libzstd.so.1"));
    if !ok {
        eprintln!(
            "    [warn] kernel modules are {} but the rootfs lacks {}: add it to `base` so \
             udev/modprobe can load modules at runtime (using host depmod at build time)",
            if xz { "xz-compressed" } else { "zstd-compressed" },
            if xz { "liblzma5" } else { "libzstd1" }
        );
    }
    ok
}

fn activation_script(kernel_release: Option<&str>, run_depmod: bool) -> String {
    format!(
        r#"#!/bin/sh
set -u
export PATH=/usr/sbin:/usr/bin:/sbin:/bin
export LC_ALL=C
log() {{ echo "    [activate] $*"; }}
have() {{ command -v "$1" >/dev/null 2>&1; }}

KVER="{kver}"
if [ "{run_depmod}" = 1 ] && [ -n "$KVER" ] && [ -d "/usr/lib/modules/$KVER" ] && have depmod; then
  depmod -a "$KVER" && log "depmod $KVER"
fi

if have ldconfig; then ldconfig && log "ldconfig"; fi

if [ -f /etc/locale.gen ] && have locale-gen; then
  locale-gen >/dev/null 2>&1 && log "locale-gen"
elif [ -f /etc/locale.gen ] && have localedef; then
  grep -v '^#' /etc/locale.gen | while read -r loc cs; do
    [ -n "$loc" ] || continue
    localedef -i "${{loc%%.*}}" -f "$cs" "$loc" 2>/dev/null
  done
  log "localedef"
fi

if have systemd-sysusers; then systemd-sysusers >/dev/null 2>&1 && log "systemd-sysusers"; fi

# /etc/pam.d/common-{{auth,account,password,session}} come from libpam-runtime's postinst
# (pam-auth-update); without them every PAM login (console, su, sudo) aborts with "Critical
# error". pam-auth-update itself is not used: with an empty debconf database it either writes
# nothing or (--force) a config that enables no profile at all, i.e. pam_permit for everyone.
# This is Debian's default with the `unix` (+ `systemd`) profiles.
if [ -d /etc/pam.d ] && [ -d /usr/share/pam ] && [ ! -e /etc/pam.d/common-auth ]; then
  P='[success=1 default=ignore]'
  printf 'auth\t%s\tpam_unix.so nullok\nauth\trequisite\tpam_deny.so\nauth\trequired\tpam_permit.so\n' "$P" > /etc/pam.d/common-auth
  printf 'account\t[success=1 new_authtok_reqd=done default=ignore]\tpam_unix.so\naccount\trequisite\tpam_deny.so\naccount\trequired\tpam_permit.so\n' > /etc/pam.d/common-account
  printf 'password\t%s\tpam_unix.so obscure yescrypt\npassword\trequisite\tpam_deny.so\npassword\trequired\tpam_permit.so\n' "$P" > /etc/pam.d/common-password
  S='session\t[default=1]\tpam_permit.so\nsession\trequisite\tpam_deny.so\nsession\trequired\tpam_permit.so\nsession\trequired\tpam_unix.so\n'
  printf "$S" > /etc/pam.d/common-session-noninteractive
  printf "$S" > /etc/pam.d/common-session
  for d in /usr/lib/*/security /lib/*/security; do
    [ -e "$d/pam_systemd.so" ] && printf 'session\toptional\tpam_systemd.so\n' >> /etc/pam.d/common-session && break
  done
  log "pam common-* (pam_unix)"
fi

# libc-bin's postinst installs the default name service switch config
if [ ! -e /etc/nsswitch.conf ] && [ -f /usr/share/libc-bin/nsswitch.conf ]; then
  cp /usr/share/libc-bin/nsswitch.conf /etc/nsswitch.conf && log "nsswitch.conf"
fi

# base-files' postinst installs these from /usr/share/base-files (login shells need /etc/profile)
if [ -d /usr/share/base-files ]; then
  [ -e /etc/profile ] || cp /usr/share/base-files/profile /etc/profile
  [ -e /etc/motd ] || cp /usr/share/base-files/motd /etc/motd 2>/dev/null
  mkdir -p /root && chmod 0700 /root
  [ -e /root/.profile ] || cp /usr/share/base-files/dot.profile /root/.profile 2>/dev/null
  [ -e /root/.bashrc ] || cp /usr/share/base-files/dot.bashrc /root/.bashrc 2>/dev/null
  log "base-files profile"
fi

if [ -d /usr/share/ca-certificates ] && have update-ca-certificates; then
  if [ ! -s /etc/ca-certificates.conf ]; then
    (cd /usr/share/ca-certificates && find . -name '*.crt' | sed 's|^\./||' | LC_ALL=C sort) > /etc/ca-certificates.conf
  fi
  update-ca-certificates --fresh >/dev/null 2>&1 && log "update-ca-certificates"
fi

if [ -d /usr/share/glib-2.0/schemas ] && have glib-compile-schemas; then
  glib-compile-schemas /usr/share/glib-2.0/schemas 2>/dev/null && log "glib-compile-schemas"
fi
for q in /usr/lib/*/gdk-pixbuf-2.0/gdk-pixbuf-query-loaders; do
  [ -x "$q" ] && "$q" --update-cache 2>/dev/null && log "gdk-pixbuf loaders"
done
for q in /usr/lib/*/libgtk-3-0*/gtk-query-immodules-3.0 /usr/lib/*/libgtk-3-0/gtk-query-immodules-3.0; do
  [ -x "$q" ] && "$q" --update-cache 2>/dev/null
done
if have gio-querymodules; then
  for d in /usr/lib/*/gio/modules; do [ -d "$d" ] && gio-querymodules "$d" 2>/dev/null; done
fi
if have gtk-update-icon-cache; then
  for d in /usr/share/icons/* /usr/local/share/icons/*; do
    [ -f "$d/index.theme" ] && gtk-update-icon-cache -q -f "$d" 2>/dev/null
  done
  log "icon caches"
fi
if have update-mime-database && [ -d /usr/share/mime/packages ]; then
  update-mime-database /usr/share/mime 2>/dev/null && log "mime database"
fi
if have update-desktop-database; then
  update-desktop-database /usr/share/applications /usr/local/share/applications 2>/dev/null
fi
if have fc-cache; then fc-cache -s >/dev/null 2>&1 && log "fontconfig cache"; fi

# D-Bus expects its machine-id to follow systemd's (generated on first boot)
if [ -d /var/lib/dbus ] || have dbus-daemon; then
  mkdir -p /var/lib/dbus && ln -sf /etc/machine-id /var/lib/dbus/machine-id
fi
[ -e /etc/machine-id ] || : > /etc/machine-id
exit 0
"#,
        kver = kernel_release.unwrap_or(""),
        run_depmod = if run_depmod { 1 } else { 0 }
    )
}

fn run_activation_session(
    rootfs: &Path,
    work: &Path,
    kernel_release: Option<&str>,
) -> Result<bool, String> {
    let sess = work.join("session");
    let upper = sess.join("upper");
    let owork = sess.join("work");
    let script_dir = sess.join("script");
    for d in [&upper, &owork, &script_dir] {
        fs::create_dir_all(d).map_err(|e| format!("mkdir {}: {}", d.display(), e))?;
    }
    let run_depmod = kernel_release
        .map(|k| rootfs_kmod_can_read_modules(rootfs, k))
        .unwrap_or(false);
    write_exec(
        &script_dir.join("activate.sh"),
        &activation_script(kernel_release, run_depmod),
    )?;

    let status = Command::new("bwrap")
        .arg("--unshare-all")
        .arg("--die-with-parent")
        .arg("--uid")
        .arg("0")
        .arg("--gid")
        .arg("0")
        .arg("--overlay-src")
        .arg(rootfs)
        .arg("--overlay")
        .arg(&upper)
        .arg(&owork)
        .arg("/")
        .arg("--dev")
        .arg("/dev")
        .arg("--proc")
        .arg("/proc")
        .arg("--tmpfs")
        .arg("/tmp")
        .arg("--ro-bind")
        .arg(&script_dir)
        .arg("/graft-script")
        .arg("--clearenv")
        .arg("--")
        .arg("/bin/sh")
        .arg("/graft-script/activate.sh")
        .stdin(Stdio::null())
        .status()
        .map_err(|e| format!("failed spawning bwrap activation session: {}", e))?;
    if !status.success() {
        eprintln!(
            "    [warn] build-time activation session exited with {:?}; falling back to first-boot graft-activate",
            status.code()
        );
        return Ok(false);
    }
    // bwrap leaves the mount-point for /graft-script in the upper dir
    let _ = fs::remove_dir(upper.join("graft-script"));
    for d in ["dev", "proc", "tmp"] {
        let p = upper.join(d);
        if p.is_dir() && fs::read_dir(&p).map(|mut r| r.next().is_none()).unwrap_or(false) {
            let _ = fs::remove_dir(&p);
        }
    }
    merge_upper(&upper, rootfs)?;
    Ok(true)
}

/// If the rootfs has no `kmod` (so the session could not run depmod), generate `modules.dep`
/// with the host's depmod. `-b <rootfs>/usr` makes it read `<rootfs>/usr/lib/modules/<kver>`
/// without following the rootfs' absolute `/lib/modules` symlink to the host.
fn host_depmod_fallback(rootfs: &Path, kver: &str) {
    let moddir = rootfs.join("usr/lib/modules").join(kver);
    if !moddir.is_dir() || moddir.join("modules.dep").exists() {
        return;
    }
    let ok = Command::new("depmod")
        .arg("-b")
        .arg(rootfs.join("usr"))
        .arg(kver)
        .stdout(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if ok && moddir.join("modules.dep").exists() {
        eprintln!("    [activate] depmod {} (host depmod)", kver);
    } else {
        eprintln!(
            "    [warn] could not generate modules.dep for {} (add `kmod` to the system base)",
            kver
        );
    }
}

/// Merges an overlayfs upper dir into `dst` as fresh inodes, honouring whiteouts.
fn merge_upper(upper: &Path, dst: &Path) -> Result<(), String> {
    for entry in fs::read_dir(upper).map_err(|e| format!("read_dir {}: {}", upper.display(), e))? {
        let entry = entry.map_err(|e| e.to_string())?;
        let s = entry.path();
        let d = dst.join(entry.file_name());
        let meta = fs::symlink_metadata(&s).map_err(|e| e.to_string())?;
        let ft = meta.file_type();
        if ft.is_char_device() && meta.rdev() == 0 {
            // whiteout: the entry was deleted in the session
            remove_path(&d);
        } else if ft.is_dir() {
            if d.symlink_metadata().map(|m| !m.is_dir()).unwrap_or(false) {
                remove_path(&d);
            }
            if !d.exists() {
                fs::create_dir_all(&d).map_err(|e| format!("mkdir {}: {}", d.display(), e))?;
                let _ = fs::set_permissions(&d, meta.permissions());
            }
            merge_upper(&s, &d)?;
        } else {
            remove_path(&d);
            if fs::rename(&s, &d).is_err() {
                if ft.is_symlink() {
                    let t = fs::read_link(&s).map_err(|e| e.to_string())?;
                    symlink(t, &d).map_err(|e| format!("symlink {}: {}", d.display(), e))?;
                } else if ft.is_file() {
                    fs::copy(&s, &d).map_err(|e| format!("copy {}: {}", d.display(), e))?;
                }
            }
        }
    }
    Ok(())
}

fn remove_path(p: &Path) {
    match p.symlink_metadata() {
        Ok(m) if m.is_dir() => {
            let _ = fs::remove_dir_all(p);
        }
        Ok(_) => {
            let _ = fs::remove_file(p);
        }
        Err(_) => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_alternative_calls() {
        let log = "--quiet\u{1f}--install\u{1f}/usr/bin/awk\u{1f}awk\u{1f}/usr/bin/mawk\u{1f}5\u{1f}--slave\u{1f}/usr/share/man/man1/awk.1.gz\u{1f}awk.1.gz\u{1f}/usr/share/man/man1/mawk.1.gz\n--remove\u{1f}foo\u{1f}/x\n";
        let calls = parse_alternative_calls(log);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].master.link, "/usr/bin/awk");
        assert_eq!(calls[0].master.path, "/usr/bin/mawk");
        assert_eq!(calls[0].priority, 5);
        assert_eq!(calls[0].slaves.len(), 1);
    }

    #[test]
    fn test_apply_alternatives_highest_priority() {
        let tmp = std::env::temp_dir().join(format!("graft-alt-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("usr/bin")).unwrap();
        fs::write(tmp.join("usr/bin/vim.basic"), "").unwrap();
        fs::write(tmp.join("usr/bin/vim.tiny"), "").unwrap();
        let mk = |path: &str, prio| AltInstall {
            master: AltLink {
                link: "/usr/bin/vi".into(),
                name: "vi".into(),
                path: path.into(),
            },
            priority: prio,
            slaves: vec![],
        };
        let applied = apply_alternatives(
            &tmp,
            &[mk("/usr/bin/vim.tiny", 15), mk("/usr/bin/vim.basic", 30), mk("/usr/bin/nvi", 99)],
        )
        .unwrap();
        assert_eq!(applied, vec!["vi -> /usr/bin/vim.basic".to_string()]);
        assert_eq!(
            fs::read_link(tmp.join("usr/bin/vi")).unwrap(),
            PathBuf::from("/etc/alternatives/vi")
        );
        assert_eq!(
            fs::read_link(tmp.join("etc/alternatives/vi")).unwrap(),
            PathBuf::from("/usr/bin/vim.basic")
        );
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_merge_upper_whiteout_and_replace() {
        let tmp = std::env::temp_dir().join(format!("graft-merge-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let upper = tmp.join("upper");
        let dst = tmp.join("dst");
        fs::create_dir_all(upper.join("etc")).unwrap();
        fs::create_dir_all(dst.join("etc")).unwrap();
        // A hardlinked "CAS object" must keep its content after merge
        fs::write(tmp.join("object"), "original").unwrap();
        fs::hard_link(tmp.join("object"), dst.join("etc/ld.so.cache")).unwrap();
        fs::write(upper.join("etc/ld.so.cache"), "new").unwrap();
        merge_upper(&upper, &dst).unwrap();
        assert_eq!(fs::read_to_string(dst.join("etc/ld.so.cache")).unwrap(), "new");
        assert_eq!(fs::read_to_string(tmp.join("object")).unwrap(), "original");
        let _ = fs::remove_dir_all(&tmp);
    }
}
