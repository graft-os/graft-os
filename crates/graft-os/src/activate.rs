//! Build-time system activation.
//!
//! graft unpacks packages without running their install scripts, so the caches those scripts
//! would build (`modules.dep`, CA bundle, GSettings schemas, icon/font/MIME caches, ...) are
//! generated here, at build time, which keeps each generation immutable and reproducible.
//! Accounts, `/etc` and links are declared by the system file instead (see `etc.rs`).
//!
//! The tools run as namespace-root inside `bwrap --overlay`, whose upper dir is merged back
//! into the staged rootfs as fresh inodes (CAS hardlinks are never written to).

use crate::fsx;
use std::fs;
use std::os::unix::fs::{symlink, FileTypeExt, MetadataExt, PermissionsExt};
use std::path::Path;
use std::process::{Command, Stdio};

#[derive(Debug, Default)]
pub struct ActivationReport {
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

/// Runs the activation session against `rootfs`. `work` must be on the same filesystem.
pub fn activate_at_build_time(
    rootfs: &Path,
    work: &Path,
    kernel_release: Option<&str>,
) -> Result<ActivationReport, String> {
    let mut report = ActivationReport::default();
    if !bwrap_available() {
        report.skipped_reason =
            Some("bubblewrap (bwrap) with user namespaces is not available".to_string());
    } else if !["bin/sh", "usr/bin/sh"]
        .iter()
        // lstat only: rootfs symlinks are absolute and must not be resolved against the host
        .any(|p| rootfs.join(p).symlink_metadata().is_ok())
    {
        report.skipped_reason = Some("rootfs has no /bin/sh".to_string());
    } else {
        let _ = fs::remove_dir_all(work);
        fs::create_dir_all(work).map_err(|e| format!("mkdir {}: {}", work.display(), e))?;
        report.session_ok = run_activation_session(rootfs, work, kernel_release)?;
        let _ = fs::remove_dir_all(work);
    }
    if let Some(kver) = kernel_release {
        host_depmod_fallback(rootfs, kver);
    }
    Ok(report)
}

fn write_exec(path: &Path, content: &str) -> Result<(), String> {
    fsx::write(path, content).map_err(|e| format!("write {}: {}", path.display(), e))?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))
        .map_err(|e| format!("chmod {}: {}", path.display(), e))
}

/// Whether the rootfs' own (dlopen-based) kmod can read the kernel's compressed modules.
/// A kmod built without liblzma/libzstd silently writes a `modules.dep` with no dependencies.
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
            if xz { "xz-libs" } else { "zstd-libs" }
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
            "    [warn] build-time activation session exited with {:?}",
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
