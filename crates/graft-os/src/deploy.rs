//! Installing a built generation onto a GraftOS root filesystem (see `layout.rs`) and its
//! systemd-boot entry on the EFI System Partition.

use crate::fsx;
use crate::generations::{GenerationManifest, GenerationStore};
use crate::layout::Layout;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

pub struct DeployOptions {
    pub gen_id: u64,
    pub target_root: PathBuf,
    /// EFI System Partition; `None` installs the generation without touching boot entries.
    pub esp_dir: Option<PathBuf>,
    pub dry_run: bool,
    /// Make this generation the default: `/graft/current` and the systemd-boot `default`.
    pub set_default: bool,
}

pub struct DeployResult {
    pub gen_id: u64,
    pub target_root: PathBuf,
    pub loader_entry_path: Option<PathBuf>,
    pub loader_entry_content: String,
    pub files: usize,
    pub objects_new: usize,
    pub objects_reused: usize,
    pub already_installed: bool,
    pub seeded_state: Vec<String>,
    pub homes_created: usize,
    pub default_set: bool,
    pub dry_run: bool,
}

/// Installs generation `opts.gen_id` from the build store into `opts.target_root`
/// (`/graft/generations/<id>`), seeds its `/etc` machine state from the current generation and
/// writes its boot entry. Only `/graft`, missing state dirs and the ESP are written, so the
/// running system (`--root /`) is a valid target.
pub fn deploy_generation(
    gen_store: &GenerationStore,
    opts: &DeployOptions,
) -> Result<DeployResult, String> {
    let manifest = gen_store.load_manifest(opts.gen_id)?;
    let gen_dir = gen_store.gen_dir(opts.gen_id);
    let rootfs_src = gen_dir.join("rootfs");
    if !manifest.disk_rootfs || !rootfs_src.is_dir() {
        return Err(format!(
            "generation #{} is a RAM-initramfs system (no `filesystems` declared): boot it with \
             `graft-os qemu` or `graft-os iso` instead of deploying it to a disk",
            opts.gen_id
        ));
    }
    let vmlinuz_src = gen_dir.join("vmlinuz");
    let initrd_src = gen_dir.join("initrd.img");
    if !vmlinuz_src.exists() || !initrd_src.exists() {
        return Err(format!(
            "generation #{} has no vmlinuz/initrd.img; rebuild without --skip-kernel",
            opts.gen_id
        ));
    }

    let layout = Layout::new(&opts.target_root);
    check_target_root_safety(&layout)?;
    let loader_entry_content = render_systemd_boot_entry(&manifest);
    let loader_entry_path = opts.esp_dir.as_ref().map(|esp| {
        esp.join("loader/entries")
            .join(format!("graft-gen-{}.conf", opts.gen_id))
    });
    let mut res = DeployResult {
        gen_id: opts.gen_id,
        target_root: opts.target_root.clone(),
        loader_entry_path: loader_entry_path.clone(),
        loader_entry_content: loader_entry_content.clone(),
        files: 0,
        objects_new: 0,
        objects_reused: 0,
        already_installed: false,
        seeded_state: Vec::new(),
        homes_created: 0,
        default_set: opts.set_default,
        dry_run: opts.dry_run,
    };
    if opts.dry_run {
        return Ok(res);
    }
    if unsafe { libc::geteuid() } != 0 {
        eprintln!(
            "  [warn] not running as root: file ownership (root:shadow, service users) and SUID \
             bits cannot be applied; the deployed system will be broken. Re-run with sudo."
        );
    }

    // The generation whose machine state the new one inherits: the booted one, else current
    let store = layout.store()?;
    let previous = layout.booted().or_else(|| store.current_id());
    let report = layout.install_generation(&manifest, &rootfs_src)?;
    res.files = report.files;
    res.objects_new = report.objects_new;
    res.objects_reused = report.objects_reused;
    res.already_installed = report.already_installed;
    if !report.already_installed {
        res.seeded_state = layout.seed_etc_state(previous, opts.gen_id)?;
    }
    res.homes_created = create_user_homes(&opts.target_root, &layout.gen_root(opts.gen_id))?;

    if let (Some(esp), Some(entry)) = (opts.esp_dir.as_ref(), loader_entry_path.as_ref()) {
        let efi_gen_dir = esp.join("EFI/graft").join(format!("gen-{}", opts.gen_id));
        fs::create_dir_all(&efi_gen_dir)
            .map_err(|e| format!("mkdir {}: {}", efi_gen_dir.display(), e))?;
        fs::copy(&vmlinuz_src, efi_gen_dir.join("vmlinuz"))
            .map_err(|e| format!("copy vmlinuz to ESP: {}", e))?;
        fs::copy(&initrd_src, efi_gen_dir.join("initrd.img"))
            .map_err(|e| format!("copy initrd to ESP: {}", e))?;
        if let Some(parent) = entry.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {}", parent.display(), e))?;
        }
        fsx::write(entry, &loader_entry_content)
            .map_err(|e| format!("write {}: {}", entry.display(), e))?;
    }
    if opts.set_default {
        store.switch_to(opts.gen_id)?;
        if let Some(esp) = opts.esp_dir.as_ref() {
            set_default_entry(esp, opts.gen_id)?;
        }
    }
    Ok(res)
}

/// Makes an installed generation the default on `target_root` (and the ESP, if given).
pub fn select_generation(target_root: &Path, esp: Option<&Path>, id: Option<u64>) -> Result<u64, String> {
    let layout = Layout::new(target_root);
    if !layout.is_graftos() {
        return Err(format!("{} holds no GraftOS generations", target_root.display()));
    }
    let id = layout.store()?.rollback(id)?;
    if let Some(esp) = esp {
        set_default_entry(esp, id)?;
    }
    Ok(id)
}

/// Removes old generations from `target_root` (keeping `current`, the booted one and the
/// newest `keep`), unreferenced store objects, and their ESP boot entries.
pub fn gc_target(
    target_root: &Path,
    esp: Option<&Path>,
    keep: usize,
    dry_run: bool,
) -> Result<(Vec<u64>, usize), String> {
    let layout = Layout::new(target_root);
    if !layout.is_graftos() {
        return Err(format!("{} holds no GraftOS generations", target_root.display()));
    }
    let (removed, freed) = layout.gc(keep, dry_run)?;
    if let (Some(esp), false) = (esp, dry_run) {
        for id in &removed {
            let _ = fs::remove_file(esp.join(format!("loader/entries/graft-gen-{}.conf", id)));
            let _ = fs::remove_dir_all(esp.join(format!("EFI/graft/gen-{}", id)));
        }
    }
    Ok((removed, freed))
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

/// Refuses a populated root that is not GraftOS: the Stage-1 initrd would mount generations
/// over its `/usr`, `/etc`, ... and hide another system.
fn check_target_root_safety(layout: &Layout) -> Result<(), String> {
    if layout.is_graftos() {
        return Ok(());
    }
    let populated = fs::read_dir(&layout.root)
        .map(|rd| {
            rd.flatten().any(|e| {
                let n = e.file_name().to_string_lossy().to_string();
                !matches!(n.as_str(), "lost+found" | "boot")
            })
        })
        .unwrap_or(false);
    if populated {
        return Err(format!(
            "refusing to deploy: {} is not empty and holds no GraftOS generations (/graft/generations). \
             Deploy onto an empty filesystem (or a fresh Btrfs subvolume) instead.",
            layout.root.display()
        ));
    }
    Ok(())
}

fn lchown(p: &Path, uid: u32, gid: u32) -> bool {
    std::os::unix::fs::lchown(p, Some(uid), Some(gid)).is_ok()
}

/// Creates missing home directories (`0700`, owned by the user) for normal users.
fn create_user_homes(target: &Path, gen_root: &Path) -> Result<usize, String> {
    let mut n = 0;
    let passwd = fs::read_to_string(gen_root.join("etc/passwd")).unwrap_or_default();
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

/// The generation's boot entry: the Stage-1 initrd mounts `root=` and boots `graft.gen=<id>`.
pub fn render_systemd_boot_entry(manifest: &GenerationManifest) -> String {
    let mut kopts: Vec<String> = Vec::new();
    if let Some(ref dev) = manifest.root_device {
        kopts.push(format!("root={}", crate::etc::fstab_device(dev)));
    }
    if let Some(ref fstype) = manifest.root_fs_type {
        kopts.push(format!("rootfstype={}", fstype));
    }
    let flags: Vec<&str> = manifest
        .root_options
        .iter()
        .map(String::as_str)
        .filter(|o| !matches!(*o, "rw" | "ro" | "defaults"))
        .collect();
    if !flags.is_empty() {
        kopts.push(format!("rootflags={}", flags.join(",")));
    }
    kopts.push("rw".to_string());
    kopts.push(format!("graft.gen={}", manifest.id));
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn test_render_systemd_boot_entry() {
        let m = GenerationManifest {
            id: 3,
            created_unix: 0,
            hostname: "graftos".into(),
            disk_rootfs: true,
            timezone: Some("Asia/Seoul".into()),
            rootstock_domain: "alpine:3.21:x86_64".into(),
            kernel_package: Some("linux-lts".into()),
            kernel_version: Some("6.12.119-0-lts".into()),
            kernel_sha256: None,
            initramfs_sha256: "0000000000000000".into(),
            initramfs_bytes: 1024,
            initramfs_entries: 10,
            base_packages: BTreeMap::new(),
            isolated_apps: vec![],
            builds: vec![],
            users: vec!["jihoo".into()],
            services: vec![],
            kernel_params: vec!["quiet".into()],
            root_device: Some("/dev/disk/by-uuid/00000000-0000-0000-0000-000000000001".into()),
            root_fs_type: Some("btrfs".into()),
            root_options: vec!["subvol=@graft".into(), "rw".into(), "compress=zstd".into()],
            special_modes: BTreeMap::new(),
            owners: BTreeMap::new(),
            build_time_activation: false,
            declarative_files: vec![],
        };
        let entry = render_systemd_boot_entry(&m);
        assert!(entry.contains("title   GraftOS Generation #3 (graftos)"));
        assert!(entry.contains("linux   /EFI/graft/gen-3/vmlinuz"));
        assert!(entry.contains("initrd  /EFI/graft/gen-3/initrd.img"));
        assert!(entry.contains(
            "options root=UUID=00000000-0000-0000-0000-000000000001 rootfstype=btrfs \
             rootflags=subvol=@graft,compress=zstd rw graft.gen=3 quiet"
        ), "{}", entry);
    }

    #[test]
    fn deploy_refuses_foreign_populated_roots() {
        let tmp = std::env::temp_dir().join(format!("graft-deploy-safety-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("foreign/usr/bin")).unwrap();
        fs::create_dir_all(tmp.join("empty/lost+found")).unwrap();
        fs::create_dir_all(tmp.join("graftos/graft/generations")).unwrap();
        fs::create_dir_all(tmp.join("graftos/usr")).unwrap();
        assert!(check_target_root_safety(&Layout::new(&tmp.join("foreign")))
            .unwrap_err()
            .contains("holds no GraftOS generations"));
        assert!(check_target_root_safety(&Layout::new(&tmp.join("empty"))).is_ok());
        assert!(check_target_root_safety(&Layout::new(&tmp.join("graftos"))).is_ok());
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_set_default_entry() {
        let tmp = std::env::temp_dir().join(format!("graft-esp-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("loader/entries")).unwrap();
        fs::write(tmp.join("loader/entries/graft-gen-2.conf"), "x").unwrap();
        fs::write(tmp.join("loader/loader.conf"), "timeout 5\ndefault nixos-*.conf\n").unwrap();
        set_default_entry(&tmp, 2).unwrap();
        let conf = fs::read_to_string(tmp.join("loader/loader.conf")).unwrap();
        assert_eq!(conf, "timeout 5\ndefault graft-gen-2.conf\n");
        assert!(set_default_entry(&tmp, 3).is_err());
        let _ = fs::remove_dir_all(&tmp);
    }
}
