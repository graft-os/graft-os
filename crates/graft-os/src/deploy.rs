use crate::generations::{GenerationManifest, GenerationStore};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};

pub struct DeployOptions {
    pub gen_id: u64,
    pub target_root: PathBuf,
    pub esp_dir: PathBuf,
    pub subvol: Option<String>,
    pub dry_run: bool,
}

pub struct DeployResult {
    pub gen_id: u64,
    pub target_root: PathBuf,
    pub loader_entry_path: PathBuf,
    pub loader_entry_content: String,
    pub restored_special_modes: usize,
    pub dry_run: bool,
}

/// Deploys a built GraftOS generation onto a real disk mountpoint (e.g. a Btrfs subvolume)
/// and installs a non-destructive `systemd-boot` entry alongside any existing NixOS entries!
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

    if opts.dry_run {
        return Ok(DeployResult {
            gen_id: opts.gen_id,
            target_root: opts.target_root.clone(),
            loader_entry_path,
            loader_entry_content,
            restored_special_modes: manifest.special_modes.len(),
            dry_run: true,
        });
    }

    // 1. Deploy rootfs tree if disk_rootfs mode was built
    let mut restored_special_modes = 0usize;
    if rootfs_src.exists() {
        // Preserve existing password hashes in target `/etc/shadow` so users are never locked out!
        let existing_shadow = read_shadow_hashes(&opts.target_root.join("etc/shadow"));
        fs::create_dir_all(&opts.target_root)
            .map_err(|e| format!("mkdir {}: {}", opts.target_root.display(), e))?;
        copy_tree_preserving(&rootfs_src, &opts.target_root)?;

        if !existing_shadow.is_empty() {
            merge_preserved_shadow(&opts.target_root.join("etc/shadow"), &existing_shadow)?;
        }

        // Restore SUID/SGID/sticky modes recorded during rootless CAS extraction (`04755`, `02755`, ...)
        for (rel, mode) in &manifest.special_modes {
            let p = opts.target_root.join(rel);
            if p.exists() {
                if fs::set_permissions(&p, fs::Permissions::from_mode(*mode)).is_ok() {
                    restored_special_modes += 1;
                }
            }
        }
    }

    // 2. Copy kernel + initrd to EFI System Partition (`/boot/EFI/graft/gen-<id>/`)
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

    // 3. Write systemd-boot loader entry
    if let Some(parent) = loader_entry_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("mkdir {}: {}", parent.display(), e))?;
    }
    fs::write(&loader_entry_path, &loader_entry_content)
        .map_err(|e| format!("write {}: {}", loader_entry_path.display(), e))?;

    Ok(DeployResult {
        gen_id: opts.gen_id,
        target_root: opts.target_root.clone(),
        loader_entry_path,
        loader_entry_content,
        restored_special_modes,
        dry_run: false,
    })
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

fn merge_preserved_shadow(path: &Path, existing: &BTreeMap<String, String>) -> Result<(), String> {
    let Ok(content) = fs::read_to_string(path) else {
        return Ok(());
    };
    let mut out = Vec::new();
    for line in content.lines() {
        let mut parts: Vec<String> = line.split(':').map(str::to_string).collect();
        if parts.len() >= 2 && (parts[1] == "!" || parts[1] == "*") {
            if let Some(prev_hash) = existing.get(&parts[0]) {
                parts[1] = prev_hash.clone();
            }
        }
        out.push(parts.join(":"));
    }
    fs::write(path, out.join("\n") + "\n").map_err(|e| format!("merge shadow: {}", e))?;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o640));
    Ok(())
}

fn copy_tree_preserving(src: &Path, dst: &Path) -> Result<(), String> {
    fs::create_dir_all(dst).map_err(|e| format!("mkdir {}: {}", dst.display(), e))?;
    for entry_res in fs::read_dir(src).map_err(|e| format!("read_dir {}: {}", src.display(), e))? {
        let entry = entry_res.map_err(|e| format!("dir entry: {}", e))?;
        let s = entry.path();
        let d = dst.join(entry.file_name());
        let meta = fs::symlink_metadata(&s).map_err(|e| format!("lstat {}: {}", s.display(), e))?;
        let ft = meta.file_type();
        if ft.is_symlink() {
            let target = fs::read_link(&s).map_err(|e| format!("read_link: {}", e))?;
            if d.symlink_metadata().is_ok() {
                let _ = fs::remove_file(&d);
            }
            let _ = symlink(&target, &d);
        } else if ft.is_dir() {
            copy_tree_preserving(&s, &d)?;
            let _ = fs::set_permissions(&d, meta.permissions());
        } else if ft.is_file() {
            if d.symlink_metadata().is_ok() {
                let _ = fs::remove_file(&d);
            }
            fs::copy(&s, &d).map_err(|e| format!("copy {} -> {}: {}", s.display(), d.display(), e))?;
            let _ = fs::set_permissions(&d, meta.permissions());
        }
    }
    Ok(())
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
            root_device: Some("/dev/disk/by-uuid/8ecbe27a-0f17-4ffa-aa23-24a85cddefb8".into()),
            root_fs_type: Some("btrfs".into()),
            special_modes: BTreeMap::new(),
            declarative_files: vec![],
        };
        let entry = render_systemd_boot_entry(&m, Some("@graft-gen-3"));
        assert!(entry.contains("title   GraftOS Generation #3 (nixos)"));
        assert!(entry.contains("linux   /EFI/graft/gen-3/vmlinuz"));
        assert!(entry.contains("initrd  /EFI/graft/gen-3/initrd.img"));
        assert!(entry.contains(
            "options root=UUID=8ecbe27a-0f17-4ffa-aa23-24a85cddefb8 rootfstype=btrfs rootflags=subvol=@graft-gen-3 rw init=/sbin/init quiet"
        ));
    }
}
