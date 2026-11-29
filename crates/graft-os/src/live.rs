//! Live + installer ISO (`graft-os live-iso`).
//!
//! One hybrid image (CD/DVD, or `dd` to a USB stick) that boots a generation straight from the
//! medium and can install it to a disk:
//!
//! ```text
//! EFI/BOOT/BOOTX64.EFI   Debian monolithic UEFI GRUB (also inside BOOT/EFIBOOT.IMG, the ESP)
//! BOOT/GRUB/GRUB.CFG     Live / Live (copy to RAM) / Install GraftOS to disk
//! BOOT/VMLINUZ           the generation's kernel
//! BOOT/INITRD.IMG        Stage-1 initrd with CD/USB/NVMe/SATA/virtio + squashfs/overlay modules
//! LIVE/ROOTFS.SFS        the generation's rootfs as zstd squashfs (ownership + SUID applied)
//! LIVE/SDBOOT.EFI        systemd-boot, installed on the target ESP by `graft-install`
//! ```
//!
//! The initrd's `graft.live` mode finds the medium, mounts the squashfs read-only under a tmpfs
//! overlay and switch_roots into it; the pristine squashfs stays at `/run/graft-live/rootfs`,
//! which is what `graft-install` copies to the target disk.

use crate::generations::{GenerationManifest, GenerationStore};
use crate::image;
use crate::iso::{self, IsoSource};
use backhand::compression::Compressor;
use backhand::{FilesystemCompressor, FilesystemWriter, NodeHeader};
use graft::store::Store;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::io::{BufWriter, Read};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

const INSTALLER: &str = include_str!("../assets/graft-install.sh");

pub struct LiveIsoOptions {
    /// Log this user in automatically on tty1 / serial consoles of the live session
    pub autologin: Option<String>,
    /// Extra kernel parameters for every live boot entry
    pub kernel_params: Vec<String>,
}

pub struct LiveIsoResult {
    pub iso_path: PathBuf,
    pub iso_bytes: u64,
    pub iso_sha256: String,
    pub squashfs_bytes: u64,
    pub gen_id: u64,
}

pub fn build_live_iso(
    gen_store: &GenerationStore,
    cas: &Store,
    gen_id: u64,
    out_path: &Path,
    opts: &LiveIsoOptions,
) -> Result<LiveIsoResult, String> {
    let manifest = gen_store.load_manifest(gen_id)?;
    let gen_dir = gen_store.gen_dir(gen_id);
    let rootfs = gen_dir.join("rootfs");
    let kernel = gen_dir.join("vmlinuz");
    if !manifest.disk_rootfs || !rootfs.is_dir() {
        return Err(format!(
            "generation #{} has no disk rootfs; a live ISO needs `init = \"systemd\"` \
             (see systems/live.graft)",
            gen_id
        ));
    }
    if !kernel.exists() {
        return Err(format!(
            "generation #{} has no vmlinuz kernel (rebuild without --skip-kernel)",
            gen_id
        ));
    }
    if let Some(user) = &opts.autologin {
        if !manifest.users.iter().any(|u| u == user) {
            return Err(format!(
                "--autologin {}: generation #{} declares no such user (users: {})",
                user,
                gen_id,
                manifest.users.join(", ")
            ));
        }
    }

    let work = gen_store
        .root
        .join(format!(".tmp-live-{}-{}", gen_id, std::process::id()));
    if work.exists() {
        let _ = fs::remove_dir_all(&work);
    }
    fs::create_dir_all(&work).map_err(|e| format!("mkdir {}: {}", work.display(), e))?;
    let res = build_in(&manifest, &rootfs, &kernel, &work, cas, out_path, opts);
    let _ = fs::remove_dir_all(&work);
    res
}

fn build_in(
    manifest: &GenerationManifest,
    rootfs: &Path,
    kernel: &Path,
    work: &Path,
    cas: &Store,
    out_path: &Path,
    opts: &LiveIsoOptions,
) -> Result<LiveIsoResult, String> {
    let init_bin = if manifest.init_mode == "systemd" {
        "/sbin/init"
    } else {
        "/init"
    };

    eprintln!("==> [1/5] Building the live Stage-1 initrd (CD/USB/NVMe/SATA/virtio + squashfs/overlay)...");
    let initrd = work.join("initrd.img");
    image::build_stage1_initrd(
        rootfs,
        image::LIVE_INITRD_MODULES
            .iter()
            .map(|s| s.to_string())
            .collect(),
        manifest.kernel_version.as_deref(),
        &initrd,
    )?;

    eprintln!("==> [2/5] Fetching UEFI GRUB (live menu) and systemd-boot (installed disks)...");
    let grub_efi = iso::fetch_debian_grub_efi(cas)?;
    let sdboot = iso::fetch_debian_file(
        cas,
        &["systemd-boot-efi"],
        &["usr/lib/systemd/boot/efi/systemd-bootx64.efi"],
    )?;

    eprintln!("==> [3/5] Packing the generation rootfs into a zstd squashfs...");
    let inject = work.join("inject");
    let injected = write_live_overlay(&inject, manifest, init_bin, opts)?;
    let sqfs = work.join("rootfs.sfs");
    let entries = write_squashfs(rootfs, &inject, manifest, &sqfs)?;
    let squashfs_bytes = fs::metadata(&sqfs).map(|m| m.len()).unwrap_or(0);
    eprintln!(
        "    {} entries ({} live-only), {:.1} MB",
        entries,
        injected,
        squashfs_bytes as f64 / 1048576.0
    );

    eprintln!("==> [4/5] Formatting the FAT32 EFI System Partition (efiboot.img)...");
    let grub_cfg = render_live_grub_cfg(manifest, init_bin, &opts.kernel_params);
    let esp = iso::build_fat_esp_image(&[
        ("EFI/BOOT/BOOTX64.EFI".to_string(), grub_efi.clone()),
        (
            "EFI/BOOT/GRUB.CFG".to_string(),
            grub_cfg.clone().into_bytes(),
        ),
        (
            "BOOT/GRUB/GRUB.CFG".to_string(),
            grub_cfg.clone().into_bytes(),
        ),
    ])?;

    eprintln!(
        "==> [5/5] Writing hybrid ISO9660 + El Torito image {}...",
        out_path.display()
    );
    let disk_info = format!(
        "GraftOS live generation #{} ({}, {})\n",
        manifest.id,
        manifest.hostname,
        manifest.kernel_version.as_deref().unwrap_or("linux")
    );
    let files: Vec<(String, IsoSource)> = vec![
        ("EFI/BOOT/BOOTX64.EFI".into(), IsoSource::Bytes(grub_efi)),
        (
            "BOOT/GRUB/GRUB.CFG".into(),
            IsoSource::Bytes(grub_cfg.into_bytes()),
        ),
        // Debian's monolithic GRUB locates its root by searching for /.disk/info
        (
            ".DISK/INFO".into(),
            IsoSource::Bytes(disk_info.into_bytes()),
        ),
        ("BOOT/VMLINUZ".into(), IsoSource::File(kernel.to_path_buf())),
        ("BOOT/INITRD.IMG".into(), IsoSource::File(initrd)),
        ("BOOT/EFIBOOT.IMG".into(), IsoSource::Bytes(esp)),
        ("LIVE/SDBOOT.EFI".into(), IsoSource::Bytes(sdboot)),
        ("LIVE/ROOTFS.SFS".into(), IsoSource::File(sqfs)),
    ];
    if let Some(parent) = out_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {}", parent.display(), e))?;
        }
    }
    let tmp_out = out_path.with_extension("iso.partial");
    {
        let f = fs::File::create(&tmp_out)
            .map_err(|e| format!("create {}: {}", tmp_out.display(), e))?;
        let mut w = BufWriter::with_capacity(1 << 20, f);
        iso::write_iso9660_el_torito("GRAFTOS_LIVE", &files, "BOOT/EFIBOOT.IMG", true, &mut w)?;
    }
    fs::rename(&tmp_out, out_path).map_err(|e| {
        format!(
            "rename {} -> {}: {}",
            tmp_out.display(),
            out_path.display(),
            e
        )
    })?;

    let (iso_bytes, iso_sha256) = sha256_file(out_path)?;
    Ok(LiveIsoResult {
        iso_path: out_path.to_path_buf(),
        iso_bytes,
        iso_sha256,
        squashfs_bytes,
        gen_id: manifest.id,
    })
}

fn sha256_file(path: &Path) -> Result<(u64, String), String> {
    let mut f = fs::File::open(path).map_err(|e| format!("open {}: {}", path.display(), e))?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut total = 0u64;
    loop {
        let n = f
            .read(&mut buf)
            .map_err(|e| format!("read {}: {}", path.display(), e))?;
        if n == 0 {
            break;
        }
        total += n as u64;
        h.update(&buf[..n]);
    }
    Ok((total, hex::encode(h.finalize())))
}

fn live_cmdline(manifest: &GenerationManifest, init_bin: &str, extra: &[String]) -> String {
    let mut args: Vec<String> = vec!["graft.live".into(), format!("init={}", init_bin)];
    for p in manifest.kernel_params.iter().chain(extra) {
        // Splash screens would hide the installer and boot messages of a live medium
        if matches!(p.as_str(), "quiet" | "splash") || args.contains(p) {
            continue;
        }
        args.push(p.clone());
    }
    // Unless consoles were given: the screen is /dev/console (the last console=), and the
    // serial port gets boot messages and a login too.
    if !args.iter().any(|a| a.starts_with("console=")) {
        args.push("console=ttyS0,115200".into());
        args.push("console=tty0".into());
    }
    args.join(" ")
}

pub(crate) fn render_live_grub_cfg(
    manifest: &GenerationManifest,
    init_bin: &str,
    extra: &[String],
) -> String {
    let base = live_cmdline(manifest, init_bin, extra);
    let what = format!(
        "gen #{}, {}, {}",
        manifest.id,
        manifest.hostname,
        manifest.kernel_version.as_deref().unwrap_or("linux")
    );
    let entry = |title: &str, args: &str| {
        format!(
            "menuentry \"{}\" {{\n\tlinux /BOOT/VMLINUZ {}\n\tinitrd /BOOT/INITRD.IMG\n}}\n\n",
            title, args
        )
    };
    let mut cfg = String::from(
        "set timeout=10\nset default=0\n\
         search --no-floppy --set=root --file /LIVE/ROOTFS.SFS\n\n",
    );
    cfg.push_str(&entry(&format!("GraftOS Live ({})", what), &base));
    cfg.push_str(&entry(
        "GraftOS Live - copy to RAM (medium can be removed)",
        &format!("{} graft.toram", base),
    ));
    cfg.push_str(&entry(
        "Install GraftOS to disk",
        &format!("{} graft.install", base),
    ));
    cfg.push_str("menuentry \"UEFI firmware settings\" {\n\tfwsetup\n}\n\n");
    cfg.push_str("menuentry \"Reboot\" {\n\treboot\n}\n");
    cfg
}

/// Live-only files layered over the generation rootfs inside the squashfs. Their paths are
/// listed in `/etc/graft/live-injected`, which `graft-install` deletes from the target.
fn write_live_overlay(
    dir: &Path,
    manifest: &GenerationManifest,
    init_bin: &str,
    opts: &LiveIsoOptions,
) -> Result<usize, String> {
    let mut files: Vec<(String, String, u32)> = vec![
        (
            "usr/local/sbin/graft-install".into(),
            INSTALLER.to_string(),
            0o755,
        ),
        (
            "etc/graft/live.conf".into(),
            format!(
                "GEN_ID={}\nKVER='{}'\nINIT_BIN='{}'\nKERNEL_PARAMS='{}'\nHOST='{}'\n",
                manifest.id,
                shell_safe(manifest.kernel_version.as_deref().unwrap_or("linux")),
                init_bin,
                manifest
                    .kernel_params
                    .iter()
                    .map(|p| shell_safe(p))
                    .collect::<Vec<_>>()
                    .join(" "),
                shell_safe(&manifest.hostname)
            ),
            0o644,
        ),
    ];
    if manifest.init_mode == "systemd" {
        files.push((
            "etc/systemd/system/graft-installer.service".into(),
            INSTALLER_UNIT.to_string(),
            0o644,
        ));
        // Pulled in only when booted with graft.install: the unit's Conflicts= with the gettys
        // would otherwise cancel their start jobs before its condition is even checked.
        files.push((
            "etc/systemd/system-generators/graft-installer-generator".into(),
            INSTALLER_GENERATOR.to_string(),
            0o755,
        ));
        if let Some(user) = &opts.autologin {
            for (unit, baud) in [
                ("getty@tty1", "--noclear"),
                ("serial-getty@", "--keep-baud 115200,57600,38400,9600"),
            ] {
                files.push((
                    format!("etc/systemd/system/{}.service.d/graft-live-autologin.conf", unit),
                    format!(
                        "[Service]\nExecStart=\nExecStart=-/sbin/agetty --autologin {} {} - $TERM\n",
                        user, baud
                    ),
                    0o644,
                ));
            }
        }
        files.push((
            "etc/issue.d/graft-live.issue".into(),
            "GraftOS live session. Install to disk: sudo graft-install\n\n".to_string(),
            0o644,
        ));
    }

    let mut listed: Vec<String> = Vec::new();
    for (rel, content, mode) in &files {
        let p = dir.join(rel);
        fs::create_dir_all(p.parent().unwrap())
            .map_err(|e| format!("mkdir {}: {}", p.display(), e))?;
        fs::write(&p, content).map_err(|e| format!("write {}: {}", p.display(), e))?;
        fs::set_permissions(&p, fs::Permissions::from_mode(*mode))
            .map_err(|e| format!("chmod {}: {}", p.display(), e))?;
        listed.push(format!("/{}", rel));
    }
    listed.push("/etc/graft/live-injected".to_string());
    let list_path = dir.join("etc/graft/live-injected");
    fs::write(&list_path, listed.join("\n") + "\n")
        .map_err(|e| format!("write {}: {}", list_path.display(), e))?;
    Ok(listed.len())
}

fn shell_safe(s: &str) -> String {
    s.chars().filter(|c| *c != '\'' && *c != '\n').collect()
}

const INSTALLER_GENERATOR: &str = "\
#!/bin/sh
# Starts graft-installer.service when the kernel command line has graft.install[=DISK]
for arg in $(cat /proc/cmdline); do
  case \"$arg\" in
    graft.install|graft.install=*)
      mkdir -p \"$1/multi-user.target.wants\"
      ln -sf /etc/systemd/system/graft-installer.service \"$1/multi-user.target.wants/graft-installer.service\"
      ;;
  esac
done
exit 0
";

const INSTALLER_UNIT: &str = "\
[Unit]
Description=GraftOS installer (graft.install boot entry)
ConditionKernelCommandLine=graft.install
After=systemd-user-sessions.service local-fs.target systemd-udev-settle.service
Wants=systemd-udev-settle.service
Before=getty@tty1.service serial-getty@ttyS0.service
Conflicts=getty@tty1.service serial-getty@ttyS0.service

[Service]
Type=idle
ExecStart=/usr/local/sbin/graft-install --boot
ExecStopPost=-/bin/systemctl --no-block start getty@tty1.service
StandardInput=tty
StandardOutput=tty
TTYPath=/dev/console
TTYReset=yes
TTYVHangup=yes
";

enum Src {
    Root(PathBuf),
    Inject(PathBuf),
}

/// Writes `rootfs` (+ the live overlay in `inject`, which wins on conflicts) as a zstd
/// squashfs, applying the generation's recorded package ownership and SUID/SGID modes that an
/// unprivileged build could not put on disk.
fn write_squashfs(
    rootfs: &Path,
    inject: &Path,
    manifest: &GenerationManifest,
    out: &Path,
) -> Result<usize, String> {
    let mut entries: BTreeMap<String, Src> = BTreeMap::new();
    walk(rootfs, rootfs, &mut |rel, p| {
        entries.insert(rel, Src::Root(p));
    })?;
    walk(inject, inject, &mut |rel, p| {
        entries.insert(rel, Src::Inject(p));
    })?;

    let mtime = manifest.created_unix.min(u32::MAX as u64) as u32;
    let mut w = FilesystemWriter::default();
    w.set_compressor(
        FilesystemCompressor::new(Compressor::Zstd, None)
            .map_err(|e| format!("squashfs: {}", e))?,
    );
    w.set_block_size(1 << 20);
    w.set_time(mtime);
    w.set_root_mode(0o755);
    w.set_root_uid(0);
    w.set_root_gid(0);

    let mut skipped = 0usize;
    let mut count = 0usize;
    for (rel, src) in &entries {
        let (path, injected) = match src {
            Src::Root(p) => (p, false),
            Src::Inject(p) => (p, true),
        };
        let meta =
            fs::symlink_metadata(path).map_err(|e| format!("lstat {}: {}", path.display(), e))?;
        let (uid, gid) = if injected {
            (0, 0)
        } else {
            manifest
                .owners
                .get(rel)
                .map(|(u, g)| (*u as u32, *g as u32))
                .unwrap_or((0, 0))
        };
        let perm = if injected {
            meta.mode() & 0o7777
        } else {
            manifest
                .special_modes
                .get(rel)
                .copied()
                .unwrap_or(meta.mode() & 0o7777)
        };
        let hdr = NodeHeader::new(perm as u16, uid, gid, mtime);
        let sq_path = format!("/{}", rel);
        let ft = meta.file_type();
        let r = if ft.is_dir() {
            w.push_dir(&sq_path, hdr)
        } else if ft.is_symlink() {
            let target =
                fs::read_link(path).map_err(|e| format!("readlink {}: {}", path.display(), e))?;
            w.push_symlink(target, &sq_path, NodeHeader::new(0o777, uid, gid, mtime))
        } else if ft.is_file() {
            if fs::File::open(path).is_err() {
                return Err(format!(
                    "cannot read {} (owned by uid {}, mode {:o}); fix its permissions and retry",
                    path.display(),
                    meta.uid(),
                    meta.mode() & 0o7777
                ));
            }
            w.push_file_from_path(path.clone(), &sq_path, hdr)
        } else {
            skipped += 1;
            continue;
        };
        r.map_err(|e| format!("squashfs add {}: {}", sq_path, e))?;
        count += 1;
    }
    if skipped > 0 {
        eprintln!("    [warn] skipped {} device/fifo/socket node(s)", skipped);
    }

    let f = fs::File::create(out).map_err(|e| format!("create {}: {}", out.display(), e))?;
    let mut bw = BufWriter::with_capacity(1 << 20, f);
    w.write(&mut bw)
        .map_err(|e| format!("write squashfs {}: {}", out.display(), e))?;
    Ok(count)
}

fn walk(root: &Path, dir: &Path, f: &mut dyn FnMut(String, PathBuf)) -> Result<(), String> {
    let rd = fs::read_dir(dir).map_err(|e| format!("read_dir {}: {}", dir.display(), e))?;
    for e in rd {
        let e = e.map_err(|e| format!("read_dir {}: {}", dir.display(), e))?;
        let p = e.path();
        let rel = p
            .strip_prefix(root)
            .map_err(|_| format!("{} outside {}", p.display(), root.display()))?
            .to_string_lossy()
            .to_string();
        let is_dir = e.file_type().map(|t| t.is_dir()).unwrap_or(false);
        f(rel, p.clone());
        if is_dir {
            walk(root, &p, f)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest() -> GenerationManifest {
        serde_json::from_value(serde_json::json!({
            "id": 7,
            "created_unix": 1_700_000_000u64,
            "hostname": "graft-live",
            "init_mode": "systemd",
            "disk_rootfs": true,
            "rootstock_domain": "debian:trixie:x86_64",
            "kernel_version": "6.12.0-amd64",
            "initramfs_sha256": "",
            "initramfs_bytes": 0,
            "initramfs_entries": 0,
            "base_packages": {},
            "isolated_apps": [],
            "builds": [],
            "users": ["graft"],
            "services": [],
            "enable_units": [],
            "kernel_params": ["quiet", "loglevel=4"],
            "declarative_files": [],
        }))
        .expect("manifest json")
    }

    #[test]
    fn grub_menu_has_live_toram_and_install_entries() {
        let cfg = render_live_grub_cfg(&manifest(), "/sbin/init", &[]);
        assert!(cfg.contains("search --no-floppy --set=root --file /LIVE/ROOTFS.SFS"));
        assert!(cfg.contains("linux /BOOT/VMLINUZ graft.live init=/sbin/init loglevel=4"));
        assert!(
            !cfg.contains(" quiet"),
            "splash/quiet must not hide the live boot"
        );
        assert!(cfg.contains("graft.toram"));
        assert!(cfg.contains("graft.install\n"));
        assert!(cfg.contains("initrd /BOOT/INITRD.IMG"));
        // the screen is /dev/console (last console=), serial still gets output
        let line = cfg.lines().find(|l| l.contains("linux /BOOT")).unwrap();
        assert!(
            line.ends_with("console=ttyS0,115200 console=tty0"),
            "{}",
            line
        );
    }

    #[test]
    fn user_console_params_replace_the_defaults() {
        let cfg = render_live_grub_cfg(&manifest(), "/sbin/init", &["console=ttyS0".to_string()]);
        let line = cfg.lines().find(|l| l.contains("linux /BOOT")).unwrap();
        assert!(line.ends_with("loglevel=4 console=ttyS0"), "{}", line);
    }

    #[test]
    fn squashfs_applies_owners_modes_and_live_overlay() {
        let tmp = std::env::temp_dir().join(format!("graft-live-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let root = tmp.join("rootfs");
        fs::create_dir_all(root.join("etc")).unwrap();
        fs::create_dir_all(root.join("usr/bin")).unwrap();
        fs::write(root.join("etc/shadow"), "root:*:1::::::\n").unwrap();
        fs::write(root.join("usr/bin/su"), "ELF").unwrap();
        std::os::unix::fs::symlink("usr/bin", root.join("bin")).unwrap();

        let mut m = manifest();
        m.owners.insert("etc/shadow".into(), (0, 42));
        m.special_modes.insert("usr/bin/su".into(), 0o4755);

        let inject = tmp.join("inject");
        let n = write_live_overlay(
            &inject,
            &m,
            "/sbin/init",
            &LiveIsoOptions {
                autologin: Some("graft".into()),
                kernel_params: vec![],
            },
        )
        .unwrap();
        assert!(n >= 5);
        let list = fs::read_to_string(inject.join("etc/graft/live-injected")).unwrap();
        assert!(list.contains("/usr/local/sbin/graft-install\n"));
        assert!(list.contains("/etc/systemd/system-generators/graft-installer-generator\n"));
        assert!(
            !inject
                .join("etc/systemd/system/multi-user.target.wants")
                .exists(),
            "the installer must only be pulled in by its generator (graft.install)"
        );
        assert!(list.contains("/etc/systemd/system/getty@tty1.service.d/graft-live-autologin.conf"));
        let conf = fs::read_to_string(inject.join("etc/graft/live.conf")).unwrap();
        assert!(conf.contains("GEN_ID=7\n") && conf.contains("KVER='6.12.0-amd64'"));

        let out = tmp.join("rootfs.sfs");
        write_squashfs(&root, &inject, &m, &out).unwrap();

        let f = std::io::BufReader::new(fs::File::open(&out).unwrap());
        let sq = backhand::FilesystemReader::from_reader(f).unwrap();
        let find = |p: &str| {
            sq.files()
                .find(|n| n.fullpath == Path::new(p))
                .unwrap_or_else(|| panic!("{} missing from squashfs", p))
        };
        let shadow = find("/etc/shadow");
        assert_eq!(shadow.header.gid, 42);
        assert_eq!(find("/usr/bin/su").header.permissions, 0o4755);
        assert_eq!(
            find("/usr/local/sbin/graft-install").header.permissions,
            0o755
        );
        assert!(matches!(
            find("/bin").inner,
            backhand::InnerNode::Symlink(_)
        ));
        let _ = fs::remove_dir_all(&tmp);
    }
}
