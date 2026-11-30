//! On-disk generation layout of an installed GraftOS root filesystem.
//!
//! ```text
//! /graft/store/objects/<sha256>-<mode>-<uid>-<gid>   content-addressed files (one inode each)
//! /graft/generations/<N>/root/                      immutable generation tree; every regular
//!                                                   file is a hardlink to a store object
//! /graft/generations/<N>/manifest.json
//! /graft/state/etc/<N>/{upper,work}                 per-generation /etc overlay upper
//! /graft/current -> generations/<N>                 default boot generation
//! /home /root /var /srv ...                         machine state, shared by all generations
//! ```
//!
//! The Stage-1 initrd bind-mounts the generation's top-level directories (`/usr`, `/bin`,
//! `/sbin`, `/lib`, ...) read-only, mounts `/etc` as an overlay of the generation's `etc` and
//! its upper dir, and starts the generation's own `/init`. Installing, switching and rolling
//! back therefore only ever write below `/graft` (plus the boot entries), which makes deploying
//! onto the running system safe, and makes a switch a symlink flip.
//!
//! Machine state in `/etc` (machine-id, SSH host keys, password changes, ...) follows the
//! system from one generation's upper to the next (`seed_etc_state`); every other local `/etc`
//! edit belongs to the generation it was made in.

use crate::fsx;
use crate::generations::{GenerationManifest, GenerationStore};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Read;
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// Top-level directories of a generation tree that are machine state, not generation content:
/// never bind-mounted (the Stage-1 initrd skips the same names).
pub const STATE_DIRS: &[&str] = &[
    "home", "root", "var", "srv", "mnt", "media", "tmp", "proc", "sys", "dev", "run", "boot",
    "lost+found",
];

/// `/etc` paths that hold per-machine state and follow the system across generations.
pub fn is_etc_state(rel: &str) -> bool {
    matches!(
        rel,
        "machine-id" | "adjtime" | "hostid" | "subuid" | "subgid" | "random-seed"
    ) || rel.starts_with("ssh/ssh_host_")
        || rel.starts_with("NetworkManager/system-connections/")
        || rel.starts_with("iwd/")
        || rel.starts_with("wpa_supplicant/")
        || rel == "cups/printers.conf"
        || rel.starts_with("fwupd/")
}

pub struct Layout {
    pub root: PathBuf,
}

#[derive(Debug, Default)]
pub struct InstallReport {
    pub files: usize,
    pub objects_new: usize,
    pub objects_reused: usize,
    pub var_seeded: usize,
    pub already_installed: bool,
}

impl Layout {
    pub fn new(root: &Path) -> Self {
        Layout {
            root: root.to_path_buf(),
        }
    }

    fn graft(&self) -> PathBuf {
        self.root.join("graft")
    }

    pub fn store(&self) -> Result<GenerationStore, String> {
        GenerationStore::open(self.graft())
    }

    pub fn gen_root(&self, id: u64) -> PathBuf {
        self.graft().join("generations").join(id.to_string()).join("root")
    }

    pub fn etc_state(&self, id: u64) -> PathBuf {
        self.graft().join("state/etc").join(id.to_string())
    }

    fn objects(&self) -> PathBuf {
        self.graft().join("store/objects")
    }

    /// Whether `root` already holds a GraftOS generation layout.
    pub fn is_graftos(&self) -> bool {
        self.graft().join("generations").is_dir()
    }

    /// Installs a built generation (`rootfs_src` + `manifest`) as `generations/<id>`. Files are
    /// deduplicated through the store; `chown` (manifest ownership) is only applied as root.
    pub fn install_generation(
        &self,
        manifest: &GenerationManifest,
        rootfs_src: &Path,
    ) -> Result<InstallReport, String> {
        let mut report = InstallReport::default();
        let gen_dir = self.graft().join("generations").join(manifest.id.to_string());
        if gen_dir.join("manifest.json").exists() {
            let existing: GenerationManifest = self.store()?.load_manifest(manifest.id)?;
            if existing.initramfs_sha256 == manifest.initramfs_sha256
                && existing.created_unix == manifest.created_unix
            {
                report.already_installed = true;
                return Ok(report);
            }
            return Err(format!(
                "{} already holds a different generation #{} (built {}); generations are \
                 immutable: remove it with `graft-os gc --root` first",
                gen_dir.display(),
                manifest.id,
                existing.created_unix
            ));
        }
        for d in [self.objects(), self.graft().join("state/etc")] {
            fs::create_dir_all(&d).map_err(|e| format!("mkdir {}: {}", d.display(), e))?;
        }
        let tmp = self
            .graft()
            .join("generations")
            .join(format!(".tmp-{}-{}", manifest.id, std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let tmp_root = tmp.join("root");
        fs::create_dir_all(&tmp_root).map_err(|e| format!("mkdir {}: {}", tmp_root.display(), e))?;

        let mut ctx = Ctx {
            objects: self.objects(),
            owners: &manifest.owners,
            modes: &manifest.special_modes,
            as_root: unsafe { libc::geteuid() } == 0,
            report: &mut report,
        };
        ctx.copy_dir(rootfs_src, &tmp_root, "")?;
        crate::generations::save_manifest(&tmp, manifest)?;
        fs::rename(&tmp, &gen_dir)
            .map_err(|e| format!("commit {}: {}", gen_dir.display(), e))?;

        self.prepare_root(&gen_dir.join("root"))?;
        report.var_seeded = seed_missing(&gen_dir.join("root/var"), &self.root.join("var"))?;
        Ok(report)
    }

    /// Mount points for the generation's top-level dirs, the generation's top-level symlinks
    /// (e.g. usrmerge `bin -> usr/bin`) and the state dirs on the persistent root.
    fn prepare_root(&self, gen_root: &Path) -> Result<(), String> {
        for d in STATE_DIRS.iter().filter(|d| !matches!(**d, "lost+found" | "boot")) {
            let p = self.root.join(d);
            if p.symlink_metadata().is_err() {
                fs::create_dir_all(&p).map_err(|e| format!("mkdir {}: {}", p.display(), e))?;
            }
        }
        let _ = fs::set_permissions(self.root.join("root"), fs::Permissions::from_mode(0o700));
        let _ = fs::set_permissions(self.root.join("tmp"), fs::Permissions::from_mode(0o1777));
        let rd = fs::read_dir(gen_root).map_err(|e| format!("read {}: {}", gen_root.display(), e))?;
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if STATE_DIRS.contains(&name.as_str()) || name == "graft" || name == "init" {
                continue;
            }
            let dst = self.root.join(&name);
            let meta = e.path().symlink_metadata().map_err(|e| e.to_string())?;
            if meta.file_type().is_symlink() {
                let target = fs::read_link(e.path()).map_err(|e| e.to_string())?;
                if fs::read_link(&dst).ok().as_deref() != Some(target.as_path()) {
                    if dst.symlink_metadata().is_ok_and(|m| !m.is_dir()) {
                        let _ = fs::remove_file(&dst);
                    }
                    if dst.symlink_metadata().is_err() {
                        symlink(&target, &dst)
                            .map_err(|e| format!("symlink {}: {}", dst.display(), e))?;
                    }
                }
            } else if meta.is_dir() && dst.symlink_metadata().is_err() {
                fs::create_dir_all(&dst).map_err(|e| format!("mkdir {}: {}", dst.display(), e))?;
            }
        }
        for d in ["graft/apps", "graft/bin"] {
            if gen_root.join(d).is_dir() {
                let _ = fs::create_dir_all(self.root.join(d));
            }
        }
        Ok(())
    }

    /// Seeds generation `to`'s `/etc` upper with the machine state of generation `from`
    /// (its upper, i.e. what the machine changed): allowlisted state files, plus password
    /// hashes for accounts that are locked or only have an `initial_password` in `to`.
    /// Returns the seeded paths (relative to `/etc`).
    pub fn seed_etc_state(&self, from: Option<u64>, to: u64) -> Result<Vec<String>, String> {
        let to_upper = self.etc_state(to).join("upper");
        for d in [&to_upper, &self.etc_state(to).join("work")] {
            fs::create_dir_all(d).map_err(|e| format!("mkdir {}: {}", d.display(), e))?;
        }
        let Some(from) = from.filter(|f| *f != to) else {
            return Ok(Vec::new());
        };
        let from_upper = self.etc_state(from).join("upper");
        let mut seeded = Vec::new();
        let mut files = Vec::new();
        walk_files(&from_upper, "", &mut files);
        for rel in files.iter().filter(|r| is_etc_state(r)) {
            let src = from_upper.join(rel);
            let dst = to_upper.join(rel);
            if let Some(parent) = dst.parent() {
                fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
            let _ = fs::remove_file(&dst);
            let meta = src.symlink_metadata().map_err(|e| e.to_string())?;
            if meta.file_type().is_symlink() {
                symlink(fs::read_link(&src).map_err(|e| e.to_string())?, &dst)
                    .map_err(|e| e.to_string())?;
            } else {
                fs::copy(&src, &dst).map_err(|e| format!("seed /etc/{}: {}", rel, e))?;
                let _ = fs::set_permissions(&dst, meta.permissions());
                lchown(&dst, meta.uid(), meta.gid());
            }
            seeded.push(rel.clone());
        }

        // Effective shadow of `from` (upper wins over its generation's etc)
        let from_shadow = [from_upper.join("shadow"), self.gen_root(from).join("etc/shadow")]
            .into_iter()
            .find(|p| p.exists());
        let to_lower_shadow = self.gen_root(to).join("etc/shadow");
        if let (Some(fs_), Ok(lower)) = (from_shadow, fs::read_to_string(&to_lower_shadow)) {
            let existing = read_shadow_hashes(&fs::read_to_string(fs_).unwrap_or_default());
            let initial_only: BTreeSet<String> =
                fs::read_to_string(self.gen_root(to).join("etc/graft/initial-password-users"))
                    .unwrap_or_default()
                    .lines()
                    .map(str::to_string)
                    .collect();
            let merged = merge_shadow(&lower, &existing, &initial_only);
            if merged != lower {
                let dst = to_upper.join("shadow");
                fsx::write(&dst, &merged).map_err(|e| format!("seed /etc/shadow: {}", e))?;
                let lmeta = to_lower_shadow.metadata().map_err(|e| e.to_string())?;
                let _ = fs::set_permissions(&dst, fs::Permissions::from_mode(lmeta.mode() & 0o7777));
                lchown(&dst, lmeta.uid(), lmeta.gid());
                seeded.push("shadow".to_string());
            }
        }
        Ok(seeded)
    }

    /// The generation the running system booted (only meaningful when `root` is `/`).
    pub fn booted(&self) -> Option<u64> {
        if self.root != Path::new("/") {
            return None;
        }
        fs::read_to_string("/run/graft/booted-generation")
            .ok()
            .and_then(|s| s.trim().parse().ok())
    }

    /// Removes generations beyond the newest `keep` (never `current` or the booted one), their
    /// `/etc` state, and every store object no generation links to anymore.
    pub fn gc(&self, keep: usize, dry_run: bool) -> Result<(Vec<u64>, usize), String> {
        let store = self.store()?;
        let gens = store.list()?;
        let protect: BTreeSet<u64> = [store.current_id(), self.booted()].into_iter().flatten().collect();
        let cutoff = gens.len().saturating_sub(keep.max(1));
        let victims: Vec<u64> = gens[..cutoff]
            .iter()
            .map(|m| m.id)
            .filter(|id| !protect.contains(id))
            .collect();
        if dry_run {
            return Ok((victims, 0));
        }
        for id in &victims {
            let _ = fs::remove_dir_all(store.gen_dir(*id));
            let _ = fs::remove_dir_all(self.etc_state(*id));
        }
        // An object only the store links to (st_nlink == 1) is garbage
        let mut freed = 0;
        if let Ok(rd) = fs::read_dir(self.objects()) {
            for e in rd.flatten() {
                if e.metadata().is_ok_and(|m| m.nlink() == 1) && fs::remove_file(e.path()).is_ok() {
                    freed += 1;
                }
            }
        }
        Ok((victims, freed))
    }
}

struct Ctx<'a> {
    objects: PathBuf,
    owners: &'a BTreeMap<String, (u64, u64)>,
    modes: &'a BTreeMap<String, u32>,
    as_root: bool,
    report: &'a mut InstallReport,
}

impl Ctx<'_> {
    fn owner(&self, rel: &str) -> (u32, u32) {
        if !self.as_root {
            return unsafe { (libc::geteuid(), libc::getegid()) };
        }
        self.owners
            .get(rel)
            .map(|(u, g)| (*u as u32, *g as u32))
            .unwrap_or((0, 0))
    }

    fn copy_dir(&mut self, src: &Path, dst: &Path, rel_prefix: &str) -> Result<(), String> {
        let rd = fs::read_dir(src).map_err(|e| format!("read {}: {}", src.display(), e))?;
        for e in rd {
            let e = e.map_err(|e| e.to_string())?;
            let name = e.file_name().to_string_lossy().to_string();
            let rel = if rel_prefix.is_empty() {
                name.clone()
            } else {
                format!("{}/{}", rel_prefix, name)
            };
            let s = e.path();
            let d = dst.join(&name);
            let meta = s.symlink_metadata().map_err(|e| e.to_string())?;
            let (uid, gid) = self.owner(&rel);
            if meta.file_type().is_symlink() {
                symlink(fs::read_link(&s).map_err(|e| e.to_string())?, &d)
                    .map_err(|e| format!("symlink {}: {}", d.display(), e))?;
                if self.as_root {
                    lchown(&d, uid, gid);
                }
            } else if meta.is_dir() {
                fs::create_dir(&d).map_err(|e| format!("mkdir {}: {}", d.display(), e))?;
                self.copy_dir(&s, &d, &rel)?;
                if self.as_root {
                    lchown(&d, uid, gid);
                }
                let mode = self.modes.get(&rel).copied().unwrap_or(meta.mode() & 0o7777);
                let _ = fs::set_permissions(&d, fs::Permissions::from_mode(mode));
            } else if meta.is_file() {
                let mode = self.modes.get(&rel).copied().unwrap_or(meta.mode() & 0o7777);
                self.link_object(&s, &d, mode, uid, gid)?;
                self.report.files += 1;
            }
            // device nodes, fifos and sockets have no place in a generation tree
        }
        Ok(())
    }

    /// Hardlinks `dst` to the store object for (`src` content, mode, owner), creating it first.
    fn link_object(&mut self, src: &Path, dst: &Path, mode: u32, uid: u32, gid: u32) -> Result<(), String> {
        let sha = sha256_file(src)?;
        let obj = self.objects.join(format!("{}-{:o}-{}-{}", sha, mode, uid, gid));
        if obj.exists() {
            self.report.objects_reused += 1;
        } else {
            let tmp = self.objects.join(format!(".tmp-{}-{}", sha, std::process::id()));
            fs::copy(src, &tmp).map_err(|e| format!("copy {}: {}", src.display(), e))?;
            if self.as_root {
                lchown(&tmp, uid, gid);
            }
            // after chown, which clears SUID/SGID
            fs::set_permissions(&tmp, fs::Permissions::from_mode(mode)).map_err(|e| e.to_string())?;
            fs::rename(&tmp, &obj).map_err(|e| format!("commit object {}: {}", obj.display(), e))?;
            self.report.objects_new += 1;
        }
        match fs::hard_link(&obj, dst) {
            Ok(()) => Ok(()),
            // EMLINK (e.g. one empty file linked from everywhere): a private copy is fine
            Err(_) => {
                fs::copy(&obj, dst).map_err(|e| format!("copy {}: {}", dst.display(), e))?;
                if self.as_root {
                    lchown(dst, uid, gid);
                }
                fs::set_permissions(dst, fs::Permissions::from_mode(mode)).map_err(|e| e.to_string())
            }
        }
    }
}

fn sha256_file(p: &Path) -> Result<String, String> {
    let mut f = fs::File::open(p).map_err(|e| format!("open {}: {}", p.display(), e))?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 16];
    loop {
        let n = f.read(&mut buf).map_err(|e| format!("read {}: {}", p.display(), e))?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(hex::encode(h.finalize()))
}

fn lchown(p: &Path, uid: u32, gid: u32) -> bool {
    std::os::unix::fs::lchown(p, Some(uid), Some(gid)).is_ok()
}

/// Copies entries of `src` missing from `dst` (real copies: `/var` is mutable). Existing
/// entries are never touched. Returns the number of entries created.
fn seed_missing(src: &Path, dst: &Path) -> Result<usize, String> {
    let Ok(rd) = fs::read_dir(src) else { return Ok(0) };
    let mut n = 0;
    if dst.symlink_metadata().is_err() {
        fs::create_dir_all(dst).map_err(|e| format!("mkdir {}: {}", dst.display(), e))?;
    }
    for e in rd.flatten() {
        let s = e.path();
        let d = dst.join(e.file_name());
        let Ok(meta) = s.symlink_metadata() else { continue };
        if meta.is_dir() {
            if d.symlink_metadata().is_err() {
                fs::create_dir(&d).map_err(|e| format!("mkdir {}: {}", d.display(), e))?;
                let _ = fs::set_permissions(&d, meta.permissions());
                lchown(&d, meta.uid(), meta.gid());
                n += 1;
            }
            if d.is_dir() {
                n += seed_missing(&s, &d)?;
            }
        } else if d.symlink_metadata().is_err() {
            if meta.file_type().is_symlink() {
                let _ = symlink(fs::read_link(&s).map_err(|e| e.to_string())?, &d);
            } else {
                fs::copy(&s, &d).map_err(|e| format!("copy {}: {}", d.display(), e))?;
                let _ = fs::set_permissions(&d, meta.permissions());
            }
            lchown(&d, meta.uid(), meta.gid());
            n += 1;
        }
    }
    Ok(n)
}

fn walk_files(dir: &Path, rel_prefix: &str, out: &mut Vec<String>) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        let rel = if rel_prefix.is_empty() {
            name
        } else {
            format!("{}/{}", rel_prefix, name)
        };
        match e.path().symlink_metadata() {
            Ok(m) if m.is_dir() => walk_files(&e.path(), &rel, out),
            Ok(_) => out.push(rel),
            Err(_) => {}
        }
    }
}

fn read_shadow_hashes(content: &str) -> BTreeMap<String, String> {
    content
        .lines()
        .filter_map(|l| {
            let mut p = l.split(':');
            let (name, hash) = (p.next()?, p.next()?);
            (!hash.is_empty() && hash != "!" && hash != "*").then(|| (name.to_string(), hash.to_string()))
        })
        .collect()
}

/// Keeps password hashes the machine already has for accounts that are locked or only have an
/// `initial_password` in the new generation (a declared `password_hash` always wins).
fn merge_shadow(
    lower: &str,
    existing: &BTreeMap<String, String>,
    initial_only: &BTreeSet<String>,
) -> String {
    let mut out = String::new();
    for line in lower.lines() {
        let mut parts: Vec<String> = line.split(':').map(str::to_string).collect();
        if parts.len() >= 2
            && (parts[1] == "!" || parts[1] == "*" || initial_only.contains(&parts[0]))
        {
            if let Some(prev) = existing.get(&parts[0]) {
                parts[1] = prev.clone();
            }
        }
        out.push_str(&parts.join(":"));
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::generations::GenerationManifest;

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("graft-layout-{}-{}", tag, std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn manifest(id: u64) -> GenerationManifest {
        serde_json::from_value(serde_json::json!({
            "id": id, "created_unix": id, "hostname": "box", "rootstock_domain": "alpine:3.21:x86_64",
            "kernel_package": null, "kernel_version": null, "kernel_sha256": null,
            "initramfs_sha256": format!("sha{}", id), "initramfs_bytes": 0, "initramfs_entries": 0,
            "base_packages": {}, "isolated_apps": [], "declarative_files": [],
        }))
        .unwrap()
    }

    fn rootfs(dir: &Path, motd: &str, shadow: &str) {
        for d in ["bin", "usr/lib", "etc/graft", "var/lib/misc", "home"] {
            fs::create_dir_all(dir.join(d)).unwrap();
        }
        fs::write(dir.join("bin/busybox"), "BUSYBOX").unwrap();
        symlink("/bin/busybox", dir.join("bin/sh")).unwrap();
        fs::write(dir.join("usr/lib/libfoo.so"), "FOO").unwrap();
        fs::write(dir.join("etc/motd"), motd).unwrap();
        fs::write(dir.join("etc/shadow"), shadow).unwrap();
        fs::write(dir.join("etc/graft/initial-password-users"), "tester\n").unwrap();
        fs::write(dir.join("var/lib/misc/seed"), "var-seed").unwrap();
        fs::write(dir.join("init"), "INIT").unwrap();
        symlink("usr/lib", dir.join("lib")).unwrap();
    }

    #[test]
    fn test_install_dedupes_and_prepares_root() {
        let t = tmpdir("install");
        let (s1, s2, target) = (t.join("src1"), t.join("src2"), t.join("target"));
        rootfs(&s1, "gen1", "root:!:1::::::\ntester:$6$a:1::::::\n");
        rootfs(&s2, "gen2", "root:!:1::::::\ntester:$6$a:1::::::\n");
        let lay = Layout::new(&target);
        let r1 = lay.install_generation(&manifest(1), &s1).unwrap();
        assert_eq!(r1.objects_new, r1.files);
        let r2 = lay.install_generation(&manifest(2), &s2).unwrap();
        // only motd differs between the two generations
        assert_eq!((r2.objects_new, r2.objects_reused), (1, r2.files - 1));
        let bb1 = lay.gen_root(1).join("bin/busybox").metadata().unwrap();
        let bb2 = lay.gen_root(2).join("bin/busybox").metadata().unwrap();
        assert_eq!(bb1.ino(), bb2.ino());
        assert_eq!(bb1.nlink(), 3);
        assert!(lay.install_generation(&manifest(2), &s2).unwrap().already_installed);
        assert!(lay.store().unwrap().load_manifest(2).is_ok());

        // persistent root: mount points, state dirs, top-level symlinks, seeded /var
        assert!(target.join("usr").is_dir() && target.join("bin").is_dir() && target.join("etc").is_dir());
        assert!(target.join("home").is_dir() && target.join("root").is_dir());
        assert_eq!(fs::read_link(target.join("lib")).unwrap(), Path::new("usr/lib"));
        assert!(!target.join("usr/lib/libfoo.so").exists(), "generation content is not copied to /");
        assert_eq!(fs::read_to_string(target.join("var/lib/misc/seed")).unwrap(), "var-seed");
        assert!(!lay.gen_root(1).join("var").exists() || lay.gen_root(1).join("var").is_dir());
        let _ = fs::remove_dir_all(&t);
    }

    #[test]
    fn test_seed_etc_state_and_gc() {
        let t = tmpdir("seed");
        let (s1, s2, target) = (t.join("src1"), t.join("src2"), t.join("target"));
        rootfs(&s1, "gen1", "root:!:1::::::\ntester:$6$initial:1::::::\n");
        rootfs(&s2, "gen2", "root:!:1::::::\ntester:$6$initial:1::::::\n");
        let lay = Layout::new(&target);
        lay.install_generation(&manifest(1), &s1).unwrap();
        assert!(lay.seed_etc_state(None, 1).unwrap().is_empty());
        // the machine changed state while running generation 1
        let up1 = lay.etc_state(1).join("upper");
        fs::create_dir_all(up1.join("ssh")).unwrap();
        fs::write(up1.join("ssh/ssh_host_ed25519_key"), "KEY").unwrap();
        fs::write(up1.join("machine-id"), "abc\n").unwrap();
        fs::write(up1.join("motd"), "local edit").unwrap();
        fs::write(up1.join("shadow"), "root:$6$rootpw:2::::::\ntester:$6$changed:2::::::\n").unwrap();

        lay.install_generation(&manifest(2), &s2).unwrap();
        let mut seeded = lay.seed_etc_state(Some(1), 2).unwrap();
        seeded.sort();
        assert_eq!(seeded, vec!["machine-id", "shadow", "ssh/ssh_host_ed25519_key"]);
        let up2 = lay.etc_state(2).join("upper");
        assert_eq!(fs::read_to_string(up2.join("ssh/ssh_host_ed25519_key")).unwrap(), "KEY");
        assert!(!up2.join("motd").exists(), "ordinary /etc edits stay with their generation");
        let shadow = fs::read_to_string(up2.join("shadow")).unwrap();
        assert!(shadow.contains("root:$6$rootpw:1"), "{}", shadow);
        assert!(shadow.contains("tester:$6$changed:1"), "{}", shadow);
        assert!(lay.etc_state(2).join("work").is_dir());

        lay.store().unwrap().switch_to(2).unwrap();
        let (removed, freed) = lay.gc(1, false).unwrap();
        assert_eq!(removed, vec![1]);
        assert_eq!(freed, 1, "only gen 1's motd object became unreferenced");
        assert!(!lay.etc_state(1).exists());
        assert_eq!(fs::read_to_string(lay.gen_root(2).join("etc/motd")).unwrap(), "gen2");
        let _ = fs::remove_dir_all(&t);
    }

    #[test]
    fn test_merge_shadow() {
        let existing = read_shadow_hashes("root:$6$r:1::\nlocked:!:1::\nalice:$6$a:1::\n");
        let initial: BTreeSet<String> = ["alice".to_string()].into();
        let merged = merge_shadow("root:*:9::\nalice:$6$new:9::\nbob:$6$b:9::\n", &existing, &initial);
        assert_eq!(merged, "root:$6$r:9::\nalice:$6$a:9::\nbob:$6$b:9::\n");
    }
}
