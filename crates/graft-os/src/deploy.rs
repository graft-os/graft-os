use crate::fsx;
use crate::generations::{GenerationManifest, GenerationStore};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

pub struct DeployOptions {
    pub gen_id: u64,
    pub target_root: PathBuf,
    pub esp_dir: PathBuf,
    pub subvol: Option<String>,
    pub dry_run: bool,
    /// Permit deploying over an existing (non-empty) root, pruning files that are no longer
    /// part of the generation.
    pub replace: bool,
    /// Make this generation the systemd-boot default.
    pub set_default: bool,
}

pub struct DeployResult {
    pub gen_id: u64,
    pub target_root: PathBuf,
    pub loader_entry_path: PathBuf,
    pub loader_entry_content: String,
    pub restored_special_modes: usize,
    pub chowned: usize,
    pub pruned: usize,
    pub default_set: bool,
    pub dry_run: bool,
}

/// Top-level directories holding machine state: never pruned, never overwritten.
const STATE_DIRS: &[&str] = &[
    "home", "root", "srv", "mnt", "media", "tmp", "proc", "sys", "dev", "run", "boot",
    "lost+found", "nix",
];

/// Files under /etc that hold per-machine state and survive redeployment if already present.
fn is_preserved_state(rel: &str) -> bool {
    rel.starts_with("var/")
        || matches!(
            rel,
            "etc/machine-id" | "etc/adjtime" | "etc/hostid" | "etc/subuid" | "etc/subgid"
        )
        || rel.starts_with("etc/ssh/ssh_host_")
        || rel.starts_with("etc/NetworkManager/system-connections/")
        || rel.starts_with("etc/cups/printers.conf")
        || rel.starts_with("etc/fwupd/")
}

/// Deploys a built GraftOS generation onto a real disk mountpoint (e.g. a Btrfs subvolume)
/// and installs a non-destructive `systemd-boot` entry alongside any existing entries.
pub fn deploy_generation(
    gen_store: &GenerationStore,
    opts: &DeployOptions,
) -> Result<DeployResult, String> {
    let manifest = gen_store.load_manifest(opts.gen_id)?;
    let gen_dir = gen_store.gen_dir(opts.gen_id);
    let rootfs_src = gen_dir.join("rootfs");
    let vmlinuz_src = gen_dir.join("vmlinuz");
    let initrd_src = if gen_dir.join("initrd.img").exists() {
        gen_dir.join("initrd.img")
    } else {
        gen_dir.join("initramfs.cpio.gz")
    };

    if !vmlinuz_src.exists() {
        return Err(format!(
            "generation #{} has no vmlinuz kernel; rebuild without --skip-kernel",
            opts.gen_id
        ));
    }
    if !initrd_src.exists() {
        return Err(format!(
            "generation #{} has no initrd/initramfs image",
            opts.gen_id
        ));
    }

    let entry_name = format!("graft-gen-{}.conf", opts.gen_id);
    let loader_entry_path = opts.esp_dir.join("loader/entries").join(&entry_name);
    let loader_entry_content = render_systemd_boot_entry(&manifest, opts.subvol.as_deref());

    check_target_root_safety(&opts.target_root, opts.replace)?;
    let target_has_content = target_is_populated(&opts.target_root);
    if rootfs_src.exists() && target_has_content && !opts.replace {
        return Err(format!(
            "{} is not empty. Deploy each generation into a fresh Btrfs subvolume \
             (e.g. `btrfs subvolume create /mnt/@graft-gen-{}`), or pass --replace to update \
             it in place (stale files are pruned; /home, /var and machine state are kept).",
            opts.target_root.display(),
            opts.gen_id
        ));
    }
    let is_root = unsafe { libc::geteuid() } == 0;
    if !opts.dry_run && rootfs_src.exists() && !is_root {
        eprintln!(
            "  [warn] not running as root: file ownership (root:shadow, service users) and SUID \
             bits cannot be applied; the deployed system will be broken. Re-run with sudo."
        );
    }

    if opts.dry_run {
        return Ok(DeployResult {
            gen_id: opts.gen_id,
            target_root: opts.target_root.clone(),
            loader_entry_path,
            loader_entry_content,
            restored_special_modes: manifest.special_modes.len(),
            chowned: manifest.owners.len(),
            pruned: 0,
            default_set: opts.set_default,
            dry_run: true,
        });
    }

    let mut restored_special_modes = 0usize;
    let mut chowned = 0usize;
    let mut pruned = 0usize;
    if rootfs_src.exists() {
        // Preserve existing password hashes in target `/etc/shadow` so users are never locked out!
        let existing_shadow = read_shadow_hashes(&opts.target_root.join("etc/shadow"));
        fs::create_dir_all(&opts.target_root)
            .map_err(|e| format!("mkdir {}: {}", opts.target_root.display(), e))?;
        let root_dev = fs::metadata(&opts.target_root).map(|m| m.dev()).unwrap_or(0);

        let mut deployed: BTreeSet<String> = BTreeSet::new();
        copy_tree_preserving(
            &rootfs_src,
            &opts.target_root,
            "",
            target_has_content,
            &mut deployed,
        )?;
        if opts.replace && target_has_content {
            pruned = prune_stale(&opts.target_root, "", &deployed, root_dev)?;
        }
        if !existing_shadow.is_empty() {
            let initial_only: BTreeSet<String> =
                fs::read_to_string(rootfs_src.join("etc/graft/initial-password-users"))
                    .unwrap_or_default()
                    .lines()
                    .map(str::to_string)
                    .collect();
            merge_preserved_shadow(
                &opts.target_root.join("etc/shadow"),
                &existing_shadow,
                &initial_only,
            )?;
        }
        if let Some(sv) = opts.subvol.as_deref() {
            patch_fstab_root_subvol(&opts.target_root.join("etc/fstab"), sv)?;
        }

        // Ownership first (chown clears SUID/SGID), then special modes.
        if is_root {
            for (rel, (uid, gid)) in &manifest.owners {
                let p = opts.target_root.join(rel);
                if lchown(&p, *uid as u32, *gid as u32) {
                    chowned += 1;
                }
            }
            chowned += create_user_homes(&opts.target_root)?;
        }
        for (rel, mode) in &manifest.special_modes {
            let p = opts.target_root.join(rel);
            if p.exists() && fs::set_permissions(&p, fs::Permissions::from_mode(*mode)).is_ok() {
                restored_special_modes += 1;
            }
        }
    }

    // Copy kernel + initrd to EFI System Partition (`/boot/EFI/graft/gen-<id>/`)
    let efi_gen_dir = opts
        .esp_dir
        .join("EFI/graft")
        .join(format!("gen-{}", opts.gen_id));
    fs::create_dir_all(&efi_gen_dir)
        .map_err(|e| format!("mkdir {}: {}", efi_gen_dir.display(), e))?;
    fs::copy(&vmlinuz_src, efi_gen_dir.join("vmlinuz"))
        .map_err(|e| format!("copy vmlinuz to ESP: {}", e))?;
    fs::copy(&initrd_src, efi_gen_dir.join("initrd.img"))
        .map_err(|e| format!("copy initrd to ESP: {}", e))?;

    if let Some(parent) = loader_entry_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("mkdir {}: {}", parent.display(), e))?;
    }
    fsx::write(&loader_entry_path, &loader_entry_content)
        .map_err(|e| format!("write {}: {}", loader_entry_path.display(), e))?;
    if opts.set_default {
        set_default_entry(&opts.esp_dir, opts.gen_id)?;
    }

    Ok(DeployResult {
        gen_id: opts.gen_id,
        target_root: opts.target_root.clone(),
        loader_entry_path,
        loader_entry_content,
        restored_special_modes,
        chowned,
        pruned,
        default_set: opts.set_default,
        dry_run: false,
    })
}

/// Points systemd-boot's `default` at `graft-gen-<id>.conf` (other loader.conf lines are kept).
pub fn set_default_entry(esp: &Path, gen_id: u64) -> Result<(), String> {
    let entry = format!("graft-gen-{}.conf", gen_id);
    if !esp.join("loader/entries").join(&entry).exists() {
        return Err(format!(
            "{}/loader/entries/{} does not exist; deploy generation #{} first",
            esp.display(),
            entry,
            gen_id
        ));
    }
    let conf = esp.join("loader/loader.conf");
    let existing = fs::read_to_string(&conf).unwrap_or_default();
    let mut out = String::new();
    let mut replaced = false;
    for line in existing.lines() {
        if line.trim_start().starts_with("default") {
            if !replaced {
                out.push_str(&format!("default {}\n", entry));
                replaced = true;
            }
        } else {
            out.push_str(line);
            out.push('\n');
        }
    }
    if !replaced {
        out.insert_str(0, &format!("default {}\n", entry));
    }
    fsx::write(&conf, out).map_err(|e| format!("write {}: {}", conf.display(), e))
}

/// Refuses targets where a deploy (and especially `--replace` pruning) would destroy a live or
/// foreign system: the running root filesystem, or a populated root that is not GraftOS.
fn check_target_root_safety(target: &Path, replace: bool) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;
    let same_as_running_root = match (fs::metadata(target), fs::metadata("/")) {
        (Ok(t), Ok(r)) => t.dev() == r.dev() && t.ino() == r.ino(),
        _ => false,
    };
    if same_as_running_root && std::env::var_os("GRAFT_OS_ALLOW_LIVE_ROOT").is_none() {
        return Err(format!(
            "refusing to deploy onto the running root filesystem ({}). Mount a fresh Btrfs \
             subvolume (e.g. /mnt/@graft-gen-N) and deploy there instead.",
            target.display()
        ));
    }
    if replace && target_is_populated(target) && !looks_like_graftos_root(target) {
        return Err(format!(
            "refusing --replace: {} is not empty and does not look like a GraftOS root \
             (no /etc/graft, os-release ID is not graftos). Pruning would delete another \
             system's files; deploy into a fresh subvolume instead.",
            target.display()
        ));
    }
    Ok(())
}

fn looks_like_graftos_root(root: &Path) -> bool {
    root.join("etc/graft").is_dir()
        || fs::read_to_string(root.join("etc/os-release"))
            .map(|s| s.lines().any(|l| l.trim() == "ID=graftos"))
            .unwrap_or(false)
}

fn target_is_populated(root: &Path) -> bool {
    fs::read_dir(root)
        .map(|rd| {
            rd.flatten().any(|e| {
                let n = e.file_name().to_string_lossy().to_string();
                !matches!(n.as_str(), "lost+found" | "home" | "boot")
            })
        })
        .unwrap_or(false)
}

fn lchown(p: &Path, uid: u32, gid: u32) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(c) = std::ffi::CString::new(p.as_os_str().as_bytes()) else { return false };
    unsafe { libc::lchown(c.as_ptr(), uid, gid) == 0 }
}

/// Rewrites `subvol=` of the `/` entry in fstab to the subvolume this generation boots from.
fn patch_fstab_root_subvol(fstab: &Path, subvol: &str) -> Result<(), String> {
    let Ok(content) = fs::read_to_string(fstab) else { return Ok(()) };
    let mut out = String::new();
    for line in content.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() >= 4 && !line.trim_start().starts_with('#') && fields[1] == "/" {
            let mut opts: Vec<String> = fields[3]
                .split(',')
                .filter(|o| !o.starts_with("subvol=") && !o.starts_with("subvolid="))
                .map(str::to_string)
                .collect();
            opts.retain(|o| o != "defaults" || fields[3] == "defaults");
            opts.push(format!("subvol={}", subvol));
            let mut f: Vec<String> = fields.iter().map(|s| s.to_string()).collect();
            f[3] = opts.join(",");
            out.push_str(&f.join("\t"));
        } else {
            out.push_str(line);
        }
        out.push('\n');
    }
    fsx::write(fstab, out).map_err(|e| format!("write {}: {}", fstab.display(), e))
}

/// Creates missing home directories (`0700`, owned by the user) for normal users.
fn create_user_homes(target: &Path) -> Result<usize, String> {
    let mut n = 0;
    let passwd = fs::read_to_string(target.join("etc/passwd")).unwrap_or_default();
    for line in passwd.lines() {
        let f: Vec<&str> = line.split(':').collect();
        if f.len() < 7 {
            continue;
        }
        let (Ok(uid), Ok(gid)) = (f[2].parse::<u32>(), f[3].parse::<u32>()) else { continue };
        if !(1000..60000).contains(&uid) || !f[5].starts_with("/home/") {
            continue;
        }
        let home = target.join(f[5].trim_start_matches('/'));
        if home.exists() {
            continue;
        }
        fs::create_dir_all(&home).map_err(|e| format!("mkdir {}: {}", home.display(), e))?;
        let _ = fs::set_permissions(&home, fs::Permissions::from_mode(0o700));
        if lchown(&home, uid, gid) {
            n += 1;
        }
    }
    Ok(n)
}

pub fn render_systemd_boot_entry(manifest: &GenerationManifest, subvol: Option<&str>) -> String {
    let mut kopts: Vec<String> = Vec::new();
    if manifest.disk_rootfs {
        if let Some(ref dev) = manifest.root_device {
            if let Some(uuid) = dev.strip_prefix("/dev/disk/by-uuid/") {
                kopts.push(format!("root=UUID={}", uuid));
            } else {
                kopts.push(format!("root={}", dev));
            }
        }
        if let Some(ref fstype) = manifest.root_fs_type {
            kopts.push(format!("rootfstype={}", fstype));
        }
        if let Some(sv) = subvol {
            kopts.push(format!("rootflags=subvol={}", sv));
        }
        kopts.push("rw".to_string());
        if manifest.init_mode == "systemd" {
            kopts.push("init=/sbin/init".to_string());
        } else {
            kopts.push("init=/init".to_string());
        }
    } else {
        kopts.push("rdinit=/init".to_string());
    }
    for p in &manifest.kernel_params {
        if !kopts.contains(p) {
            kopts.push(p.clone());
        }
    }

    format!(
        "title   GraftOS Generation #{} ({})\n\
         version {}\n\
         linux   /EFI/graft/gen-{}/vmlinuz\n\
         initrd  /EFI/graft/gen-{}/initrd.img\n\
         options {}\n",
        manifest.id,
        manifest.hostname,
        manifest.kernel_version.as_deref().unwrap_or("linux"),
        manifest.id,
        manifest.id,
        kopts.join(" ")
    )
}

fn read_shadow_hashes(path: &Path) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    if let Ok(content) = fs::read_to_string(path) {
        for line in content.lines() {
            let parts: Vec<&str> = line.split(':').collect();
            if parts.len() >= 2 && !parts[1].is_empty() && parts[1] != "!" && parts[1] != "*" {
                out.insert(parts[0].to_string(), parts[1].to_string());
            }
        }
    }
    out
}

/// Keeps password hashes already present on the target for locked accounts and for accounts
/// whose declared password is only an `initial_password` (a declared `password_hash` wins).
fn merge_preserved_shadow(
    path: &Path,
    existing: &BTreeMap<String, String>,
    initial_only: &BTreeSet<String>,
) -> Result<(), String> {
    let Ok(content) = fs::read_to_string(path) else {
        return Ok(());
    };
    let mut out = Vec::new();
    for line in content.lines() {
        let mut parts: Vec<String> = line.split(':').map(str::to_string).collect();
        if parts.len() >= 2
            && (parts[1] == "!" || parts[1] == "*" || initial_only.contains(&parts[0]))
        {
            if let Some(prev_hash) = existing.get(&parts[0]) {
                parts[1] = prev_hash.clone();
            }
        }
        out.push(parts.join(":"));
    }
    fsx::write(path, out.join("\n") + "\n").map_err(|e| format!("merge shadow: {}", e))?;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o640));
    Ok(())
}

fn copy_tree_preserving(
    src: &Path,
    dst: &Path,
    rel_prefix: &str,
    keep_state: bool,
    deployed: &mut BTreeSet<String>,
) -> Result<(), String> {
    fs::create_dir_all(dst).map_err(|e| format!("mkdir {}: {}", dst.display(), e))?;
    for entry_res in fs::read_dir(src).map_err(|e| format!("read_dir {}: {}", src.display(), e))? {
        let entry = entry_res.map_err(|e| format!("dir entry: {}", e))?;
        let name = entry.file_name().to_string_lossy().to_string();
        let rel = if rel_prefix.is_empty() {
            name.clone()
        } else {
            format!("{}/{}", rel_prefix, name)
        };
        if rel_prefix.is_empty() && STATE_DIRS.contains(&name.as_str()) && name != "boot" {
            // Create the mountpoint/state dir but never copy over its content
            let d = dst.join(&name);
            if d.symlink_metadata().is_err() {
                let _ = fs::create_dir_all(&d);
            }
            deployed.insert(rel);
            continue;
        }
        let s = entry.path();
        let d = dst.join(&name);
        deployed.insert(rel.clone());
        let meta = fs::symlink_metadata(&s).map_err(|e| format!("lstat {}: {}", s.display(), e))?;
        let ft = meta.file_type();
        if keep_state && is_preserved_state(&rel) && d.symlink_metadata().is_ok() && !ft.is_dir() {
            continue;
        }
        if ft.is_symlink() {
            let target = fs::read_link(&s).map_err(|e| format!("read_link: {}", e))?;
            if d.symlink_metadata().map(|m| m.is_dir() && !m.file_type().is_symlink()).unwrap_or(false) {
                let _ = fs::remove_dir_all(&d);
            } else if d.symlink_metadata().is_ok() {
                let _ = fs::remove_file(&d);
            }
            symlink(&target, &d).map_err(|e| format!("symlink {}: {}", d.display(), e))?;
        } else if ft.is_dir() {
            if d.symlink_metadata().map(|m| !m.is_dir()).unwrap_or(false) {
                let _ = fs::remove_file(&d);
            }
            copy_tree_preserving(&s, &d, &rel, keep_state, deployed)?;
            let _ = fs::set_permissions(&d, meta.permissions());
        } else if ft.is_file() {
            if d.symlink_metadata().map(|m| m.is_dir()).unwrap_or(false) {
                let _ = fs::remove_dir_all(&d);
            } else if d.symlink_metadata().is_ok() {
                let _ = fs::remove_file(&d);
            }
            fs::copy(&s, &d).map_err(|e| format!("copy {} -> {}: {}", s.display(), d.display(), e))?;
            let _ = fs::set_permissions(&d, meta.permissions());
        }
    }
    Ok(())
}

/// Removes entries under `dir` that are not part of the deployed generation. Never descends into
/// state dirs, `/var`, `/etc` machine state, or other filesystems (mountpoints).
fn prune_stale(
    dir: &Path,
    rel_prefix: &str,
    deployed: &BTreeSet<String>,
    root_dev: u64,
) -> Result<usize, String> {
    let mut n = 0;
    let Ok(rd) = fs::read_dir(dir) else { return Ok(0) };
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let rel = if rel_prefix.is_empty() {
            name.clone()
        } else {
            format!("{}/{}", rel_prefix, name)
        };
        if rel_prefix.is_empty() && (STATE_DIRS.contains(&name.as_str()) || name == "var") {
            continue;
        }
        if is_preserved_state(&rel) || rel.starts_with("etc/NetworkManager/system-connections") {
            continue;
        }
        let p = entry.path();
        let Ok(meta) = p.symlink_metadata() else { continue };
        if meta.dev() != root_dev {
            continue; // another filesystem mounted here
        }
        if deployed.contains(&rel) {
            if meta.is_dir() {
                n += prune_stale(&p, &rel, deployed, root_dev)?;
            }
            continue;
        }
        if meta.is_dir() {
            let _ = fs::remove_dir_all(&p);
        } else {
            let _ = fs::remove_file(&p);
        }
        n += 1;
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_render_systemd_boot_entry_btrfs_subvol() {
        let m = GenerationManifest {
            id: 3,
            created_unix: 0,
            hostname: "nixos".into(),
            init_mode: "systemd".into(),
            disk_rootfs: true,
            timezone: Some("Asia/Seoul".into()),
            rootstock_domain: "debian:trixie:x86_64".into(),
            kernel_package: Some("linux-image-amd64".into()),
            kernel_version: Some("6.12.10-amd64".into()),
            kernel_sha256: None,
            initramfs_sha256: "0000000000000000".into(),
            initramfs_bytes: 1024,
            initramfs_entries: 10,
            base_packages: BTreeMap::new(),
            isolated_apps: vec![],
            builds: vec![],
            users: vec!["jihoo".into()],
            services: vec![],
            enable_units: vec!["gdm.service".into()],
            kernel_params: vec!["quiet".into()],
            root_device: Some("/dev/disk/by-uuid/00000000-0000-0000-0000-000000000001".into()),
            root_fs_type: Some("btrfs".into()),
            special_modes: BTreeMap::new(),
            owners: BTreeMap::new(),
            alternatives: vec![],
            build_time_activation: false,
            declarative_files: vec![],
        };
        let entry = render_systemd_boot_entry(&m, Some("@graft-gen-3"));
        let _ = &entry;
        assert!(entry.contains("title   GraftOS Generation #3 (nixos)"));
        assert!(entry.contains("linux   /EFI/graft/gen-3/vmlinuz"));
        assert!(entry.contains("initrd  /EFI/graft/gen-3/initrd.img"));
        assert!(entry.contains(
            "options root=UUID=00000000-0000-0000-0000-000000000001 rootfstype=btrfs rootflags=subvol=@graft-gen-3 rw init=/sbin/init quiet"
        ));
    }
}

#[cfg(test)]
mod deploy_fs_tests {
    use super::*;

    #[test]
    fn test_patch_fstab_root_subvol() {
        let tmp = std::env::temp_dir().join(format!("graft-fstab-{}", std::process::id()));
        fs::create_dir_all(&tmp).unwrap();
        let f = tmp.join("fstab");
        fs::write(
            &f,
            "# x\n/dev/disk/by-uuid/A\t/\tbtrfs\tsubvol=@graft\t0\t1\n/dev/disk/by-uuid/A\t/home\tbtrfs\tsubvol=home\t0\t2\n",
        )
        .unwrap();
        patch_fstab_root_subvol(&f, "@graft-gen-7").unwrap();
        let out = fs::read_to_string(&f).unwrap();
        assert!(out.contains("/\tbtrfs\tsubvol=@graft-gen-7\t"), "{}", out);
        assert!(out.contains("subvol=home"));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn deploy_refuses_running_root_and_foreign_replace_targets() {
        assert!(check_target_root_safety(Path::new("/"), false)
            .unwrap_err()
            .contains("running root"));

        let tmp = std::env::temp_dir().join(format!("graft-deploy-safety-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("etc")).unwrap();
        fs::write(tmp.join("etc/os-release"), "ID=nixos\n").unwrap();
        // Populated foreign root: plain deploy is handled later (non-empty error), --replace refused.
        assert!(check_target_root_safety(&tmp, true).unwrap_err().contains("GraftOS root"));
        assert!(check_target_root_safety(&tmp, false).is_ok());
        fs::write(tmp.join("etc/os-release"), "NAME=\"GraftOS\"\nID=graftos\n").unwrap();
        assert!(check_target_root_safety(&tmp, true).is_ok());
        // Empty targets are always fine.
        let empty = tmp.join("empty");
        fs::create_dir_all(&empty).unwrap();
        assert!(check_target_root_safety(&empty, true).is_ok());
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_set_default_entry_and_replace_prune() {
        let tmp = std::env::temp_dir().join(format!("graft-esp-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("loader/entries")).unwrap();
        fs::write(tmp.join("loader/entries/graft-gen-2.conf"), "x").unwrap();
        fs::write(tmp.join("loader/loader.conf"), "timeout 5\ndefault nixos-*.conf\n").unwrap();
        set_default_entry(&tmp, 2).unwrap();
        let conf = fs::read_to_string(tmp.join("loader/loader.conf")).unwrap();
        assert_eq!(conf, "timeout 5\ndefault graft-gen-2.conf\n");
        assert!(set_default_entry(&tmp, 3).is_err());

        // prune: stale file in /usr removed, /var and preserved /etc state kept
        let src = tmp.join("src");
        let dst = tmp.join("dst");
        fs::create_dir_all(src.join("usr/bin")).unwrap();
        fs::create_dir_all(src.join("etc")).unwrap();
        fs::write(src.join("usr/bin/new"), "n").unwrap();
        fs::write(src.join("etc/machine-id"), "").unwrap();
        fs::create_dir_all(dst.join("usr/bin")).unwrap();
        fs::create_dir_all(dst.join("var/lib")).unwrap();
        fs::create_dir_all(dst.join("etc")).unwrap();
        fs::write(dst.join("usr/bin/old"), "o").unwrap();
        fs::write(dst.join("var/lib/state"), "s").unwrap();
        fs::write(dst.join("etc/machine-id"), "abc\n").unwrap();
        let mut deployed = BTreeSet::new();
        copy_tree_preserving(&src, &dst, "", true, &mut deployed).unwrap();
        let dev = fs::metadata(&dst).unwrap().dev();
        let pruned = prune_stale(&dst, "", &deployed, dev).unwrap();
        assert_eq!(pruned, 1);
        assert!(!dst.join("usr/bin/old").exists());
        assert!(dst.join("usr/bin/new").exists());
        assert!(dst.join("var/lib/state").exists());
        assert_eq!(fs::read_to_string(dst.join("etc/machine-id")).unwrap(), "abc\n");
        let _ = fs::remove_dir_all(&tmp);
    }
}
