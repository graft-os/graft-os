use crate::cpio;
use crate::generations::{
    now_unix, save_manifest, GenerationManifest, GenerationStore, IsolatedAppRecord,
};
use crate::services;
use graft::lang::eval::{EnvSpec, PkgRef, SystemSpec};
use graft::registry::{self, solver, PackageMeta, RegistryIndex};
use graft::store::lockfile::{LockedEnv, LockedPackage, Lockfile};
use graft::store::{sha256_hex, Store};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};

pub struct BuildSystemOptions {
    pub init_bin: Option<PathBuf>,
    pub refresh: bool,
    pub skip_kernel: bool,
}

pub struct BuiltGeneration {
    pub manifest: GenerationManifest,
    pub gen_dir: PathBuf,
    pub vmlinuz_path: Option<PathBuf>,
    pub initramfs_path: PathBuf,
}

/// Builds a complete, bootable GraftOS generation from a declarative `SystemSpec`:
/// 1. Siphons kernel `.deb`/`.apk` (resolving metapackages like `linux-image-cloud-amd64` -> `vmlinuz`)
/// 2. Siphons Rootstock userland (`Debian 13 Trixie` or Alpine/Arch) into CAS
/// 3. Embeds cross-distro `isolate(...)` apps under `/graft/apps/<hash>` + zero-patch `/usr/local/bin/<bin>` shims
/// 4. Writes declarative `/etc/hostname`, `/etc/os-release`, `/etc/motd`, `/etc/graft/*`, custom `files`
/// 5. Injects PID 1 (`/init` — static Rust `graft-init` if provided, or POSIX busybox init bootstrapper)
/// 6. Packs a reproducible pure-Rust `initramfs.cpio.gz` and commits the immutable generation!
pub fn build_system_generation(
    spec: &SystemSpec,
    cas: &Store,
    gen_store: &GenerationStore,
    opts: &BuildSystemOptions,
) -> Result<BuiltGeneration, String> {
    let gen_id = gen_store.next_id();
    let gen_dir = gen_store.gen_dir(gen_id);
    let tmp_dir = gen_store
        .root
        .join(format!(".tmp-gen-{}-{}", gen_id, std::process::id()));
    let stage_rootfs = tmp_dir.join("rootfs");
    fs::create_dir_all(&stage_rootfs).map_err(|e| format!("mkdir stage rootfs: {}", e))?;

    let mut lockfile = Lockfile::new();

    // 1. Siphon Rootstock base environment
    eprintln!(
        "==> [1/5] Resolving Rootstock base ({})...",
        spec.base.domain
    );
    let base_index = registry::load_registry_index(&spec.base.domain, &cas.root, opts.refresh)?;
    let base_locked = resolve_and_fetch_env_with_index(&spec.base, &base_index, cas)?;
    lockfile
        .environments
        .insert("rootstock".to_string(), base_locked.clone());

    let (_base_hash, base_cas_rootfs) =
        cas.materialize_fhs_env(&base_locked.domain, &base_locked.packages)?;
    copy_rootfs_into_staging(&base_cas_rootfs, &stage_rootfs)?;

    // Ensure Debian Trixie usrmerge compatibility & essential mountpoints inside initramfs
    ensure_bootable_fhs_layout(&stage_rootfs)?;

    // 2. Siphon Kernel package (kernel-only extraction — avoids pulling initramfs-tools!)
    let mut kernel_pkg_name = None;
    let mut kernel_ver = None;
    let mut kernel_sha = None;
    let mut vmlinuz_out: Option<PathBuf> = None;

    if !opts.skip_kernel {
        if let Some(ref kref) = spec.kernel {
            eprintln!(
                "==> [2/5] Resolving kernel {} ({})...",
                kref.name, kref.domain
            );
            let k_index = if kref.domain == spec.base.domain {
                base_index
            } else {
                registry::load_registry_index(&kref.domain, &cas.root, opts.refresh)?
            };
            let kmeta = resolve_kernel_meta(&k_index, kref)?;
            let klocked = cas.fetch_and_store_package(&kmeta, None)?;
            let kdir = cas.package_dir(&klocked.sha256);

            let vmlinuz_src = find_vmlinuz(&kdir).ok_or_else(|| {
                format!(
                    "no boot/vmlinuz* found inside kernel package {}-{}",
                    kmeta.name, kmeta.version
                )
            })?;
            let dst = tmp_dir.join("vmlinuz");
            fs::copy(&vmlinuz_src, &dst)
                .map_err(|e| format!("copy vmlinuz: {}", e))?;
            eprintln!(
                "    extracted kernel: {} ({:.2} MB)",
                vmlinuz_src.file_name().unwrap().to_string_lossy(),
                fs::metadata(&dst).map(|m| m.len()).unwrap_or(0) as f64 / (1024.0 * 1024.0)
            );

            kernel_pkg_name = Some(kmeta.name.clone());
            kernel_ver = Some(kmeta.version.clone());
            kernel_sha = Some(klocked.sha256.clone());
            vmlinuz_out = Some(gen_dir.join("vmlinuz"));

            lockfile.environments.insert(
                "kernel".to_string(),
                LockedEnv {
                    domain: kref.domain.to_string(),
                    provider: kref.domain.provider.clone(),
                    release: kref.domain.release.clone(),
                    arch: kref.domain.arch.clone(),
                    roots: vec![kmeta.name.clone()],
                    packages: vec![klocked],
                },
            );
        }
    } else {
        eprintln!("==> [2/5] Skipping kernel download (--skip-kernel)");
    }

    // 3. Embed cross-distro isolated apps under `/graft/apps/<hash>` + zero-patch `/usr/local/bin/<bin>` shims!
    eprintln!(
        "==> [3/5] Embedding {} isolated cross-distro app(s)...",
        spec.apps.len()
    );
    let mut app_records = Vec::new();
    for (idx, app) in spec.apps.iter().enumerate() {
        let app_index = registry::load_registry_index(&app.env.domain, &cas.root, opts.refresh)?;
        let app_locked = resolve_and_fetch_env_with_index(&app.env, &app_index, cas)?;
        let (app_hash, app_rootfs) =
            cas.materialize_fhs_env(&app_locked.domain, &app_locked.packages)?;

        let primary = app
            .primary_pkg
            .clone()
            .unwrap_or_else(|| format!("app-{}", idx));
        lockfile
            .environments
            .insert(format!("app-{}-{}", idx, primary), app_locked);

        let embedded_dir = stage_rootfs.join("graft/apps").join(&app_hash);
        copy_rootfs_into_staging(&app_rootfs, &embedded_dir)?;

        let exposed_bins =
            install_in_os_shims(&stage_rootfs, &embedded_dir, &app_hash)?;
        eprintln!(
            "    embedded {}:{} -> /graft/apps/{} (shims: {:?})",
            app.env.domain, primary, &app_hash[..12], exposed_bins
        );

        app_records.push(IsolatedAppRecord {
            domain: app.env.domain.to_string(),
            primary_pkg: primary,
            env_hash: app_hash,
            exposed_bins,
        });
    }

    // 4. Compile declarative services, write system files & PID 1 (/init)
    eprintln!(
        "==> [4/5] Compiling {} declarative service(s), files & PID 1 (/init)...",
        spec.services.len()
    );
    let compiled_services = services::compile_services(&spec.services)?;
    services::install_services_into_rootfs(&stage_rootfs, &compiled_services)?;
    let service_names: Vec<String> = compiled_services
        .iter()
        .map(|s| {
            format!(
                "{}({})",
                s.name,
                if s.enabled { s.restart.as_str() } else { "disabled" }
            )
        })
        .collect();
    write_declarative_etc(
        &stage_rootfs,
        spec,
        gen_id,
        kernel_ver.as_deref(),
        &app_records,
        &service_names,
    )?;
    install_init(&stage_rootfs, spec, opts.init_bin.as_deref())?;

    // 5. Pack reproducible SVR4 newc initramfs.cpio.gz
    eprintln!("==> [5/5] Packing reproducible initramfs.cpio.gz...");
    let tmp_initramfs = tmp_dir.join("initramfs.cpio.gz");
    let entry_count = cpio::pack_dir_to_initramfs_gz(&stage_rootfs, &tmp_initramfs)?;
    let initramfs_bytes_vec = fs::read(&tmp_initramfs)
        .map_err(|e| format!("read initramfs: {}", e))?;
    let initramfs_sha256 = sha256_hex(&initramfs_bytes_vec);
    let initramfs_bytes = initramfs_bytes_vec.len() as u64;

    // Commit generation atomically
    let mut base_pkgs_map = BTreeMap::new();
    for p in &base_locked.packages {
        base_pkgs_map.insert(p.name.clone(), p.version.clone());
    }

    let manifest = GenerationManifest {
        id: gen_id,
        created_unix: now_unix(),
        hostname: spec.hostname.clone(),
        rootstock_domain: spec.base.domain.to_string(),
        kernel_package: kernel_pkg_name,
        kernel_version: kernel_ver,
        kernel_sha256: kernel_sha,
        initramfs_sha256,
        initramfs_bytes,
        initramfs_entries: entry_count,
        base_packages: base_pkgs_map,
        isolated_apps: app_records,
        services: service_names,
        declarative_files: spec.files.keys().cloned().collect(),
    };

    if gen_dir.exists() {
        let _ = fs::remove_dir_all(&gen_dir);
    }
    fs::create_dir_all(&gen_dir).map_err(|e| format!("mkdir gen_dir: {}", e))?;
    fs::rename(&tmp_initramfs, gen_dir.join("initramfs.cpio.gz"))
        .map_err(|e| format!("commit initramfs: {}", e))?;
    if tmp_dir.join("vmlinuz").exists() {
        fs::rename(tmp_dir.join("vmlinuz"), gen_dir.join("vmlinuz"))
            .map_err(|e| format!("commit vmlinuz: {}", e))?;
    }
    save_manifest(&gen_dir, &manifest)?;
    lockfile.save(&gen_dir.join("graft.lock"))?;
    let _ = fs::remove_dir_all(&tmp_dir);

    Ok(BuiltGeneration {
        manifest,
        gen_dir: gen_dir.clone(),
        vmlinuz_path: vmlinuz_out,
        initramfs_path: gen_dir.join("initramfs.cpio.gz"),
    })
}

fn resolve_and_fetch_env_with_index(
    env: &EnvSpec,
    index: &RegistryIndex,
    cas: &Store,
) -> Result<LockedEnv, String> {
    let requested: Vec<String> = env.packages.iter().map(|p| p.name.clone()).collect();
    let resolved = solver::resolve(index, &requested)?;
    let mut locked_pkgs: Vec<LockedPackage> = Vec::with_capacity(resolved.packages.len());
    for meta in &resolved.packages {
        locked_pkgs.push(cas.fetch_and_store_package(meta, None)?);
    }
    Ok(LockedEnv {
        domain: env.domain.to_string(),
        provider: env.domain.provider.clone(),
        release: env.domain.release.clone(),
        arch: env.domain.arch.clone(),
        roots: resolved.roots,
        packages: locked_pkgs,
    })
}

/// Resolves a Debian/Alpine kernel package — if it's a metapackage like `linux-image-cloud-amd64`,
/// follows its `linux-image-6.*` dependency to the actual kernel image package!
fn resolve_kernel_meta(index: &RegistryIndex, kref: &PkgRef) -> Result<PackageMeta, String> {
    let hyphenated = kref.name.replace('_', "-");
    let first = index
        .get_latest(&kref.name)
        .or_else(|| index.get_latest(&hyphenated))
        .ok_or_else(|| {
            format!(
                "kernel package '{}' not found in {}",
                kref.name, index.domain
            )
        })?
        .clone();

    // Debian metapackages like `linux-image-cloud-amd64` or `linux-image-amd64` depend on `linux-image-<ver>-...`
    for dep in &first.depends {
        let primary = dep.split('|').next().unwrap_or(dep).trim();
        let cap = registry::strip_version_constraint(primary);
        if cap.starts_with("linux-image-") && cap != first.name {
            if let Some(real_kernel) = index.get_latest(cap) {
                eprintln!(
                    "    resolved kernel metapackage {} -> {}-{}",
                    first.name, real_kernel.name, real_kernel.version
                );
                return Ok(real_kernel.clone());
            }
        }
    }
    Ok(first)
}

fn find_vmlinuz(pkg_dir: &Path) -> Option<PathBuf> {
    for sub in ["boot", "usr/lib/modules"] {
        let dir = pkg_dir.join(sub);
        if let Ok(rd) = fs::read_dir(&dir) {
            for entry in rd.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if name.starts_with("vmlinuz") {
                    return Some(entry.path());
                }
            }
        }
    }
    None
}

fn ensure_bootable_fhs_layout(rootfs: &Path) -> Result<(), String> {
    for dir in [
        "proc",
        "sys",
        "dev",
        "tmp",
        "run",
        "root",
        "etc",
        "etc/graft",
        "etc/profile.d",
        "bin",
        "sbin",
        "usr/bin",
        "usr/local/bin",
        "lib",
        "lib64",
        "usr/lib",
        "graft/apps",
    ] {
        fs::create_dir_all(rootfs.join(dir)).map_err(|e| format!("mkdir {}: {}", dir, e))?;
    }

    // Ensure `/lib64/ld-linux-x86-64.so.2` exists for Debian Trixie glibc binaries!
    let ld_dst = rootfs.join("lib64/ld-linux-x86-64.so.2");
    if ld_dst.symlink_metadata().is_err() {
        for cand in [
            "usr/lib/x86_64-linux-gnu/ld-linux-x86-64.so.2",
            "lib/x86_64-linux-gnu/ld-linux-x86-64.so.2",
            "usr/lib64/ld-linux-x86-64.so.2",
        ] {
            if rootfs.join(cand).symlink_metadata().is_ok() {
                let _ = symlink(format!("/{}", cand), &ld_dst);
                break;
            }
        }
    }

    // Ensure `/bin/sh` exists (prefer `/usr/bin/bash`, `/bin/bash`, or `busybox`)
    let bin_sh = rootfs.join("bin/sh");
    if bin_sh.symlink_metadata().is_err() {
        for cand in [
            ("usr/bin/bash", "/usr/bin/bash"),
            ("bin/bash", "/bin/bash"),
            ("usr/bin/dash", "/usr/bin/dash"),
            ("bin/busybox", "/bin/busybox"),
            ("usr/bin/busybox", "/usr/bin/busybox"),
        ] {
            if rootfs.join(cand.0).symlink_metadata().is_ok() {
                let _ = symlink(cand.1, &bin_sh);
                break;
            }
        }
    }

    // Wire essential busybox applets (mount, hostname, poweroff, reboot, ps, etc.) when busybox-static is present
    let busybox_target = if rootfs.join("bin/busybox").symlink_metadata().is_ok() {
        Some("/bin/busybox")
    } else if rootfs.join("usr/bin/busybox").symlink_metadata().is_ok() {
        Some("/usr/bin/busybox")
    } else {
        None
    };

    if let Some(bb) = busybox_target {
        for applet in [
            "mount", "umount", "hostname", "uname", "ps", "ip", "ifconfig", "ping", "vi",
            "poweroff", "reboot", "halt", "dmesg", "clear", "top", "free", "df", "less",
            "grep", "sed", "find", "xargs", "tar", "gzip",
        ] {
            let p_bin = rootfs.join("bin").join(applet);
            let p_usr = rootfs.join("usr/bin").join(applet);
            if p_bin.symlink_metadata().is_err() && p_usr.symlink_metadata().is_err() {
                let _ = symlink(bb, &p_bin);
            }
        }
    }

    Ok(())
}

/// Generates zero-patch executable shims in `/usr/local/bin/<name>` inside the booted OS
/// that run each cross-distro binary via its own embedded dynamic linker under `/graft/apps/<hash>`.
fn install_in_os_shims(
    os_rootfs: &Path,
    embedded_dir: &Path,
    app_hash: &str,
) -> Result<Vec<String>, String> {
    let loader_rel = find_relative_loader(embedded_dir).ok_or_else(|| {
        format!(
            "no dynamic loader found inside isolated app {}",
            embedded_dir.display()
        )
    })?;

    let app_prefix = format!("/graft/apps/{}", app_hash);
    let lib_paths = collect_relative_lib_dirs(embedded_dir, &app_prefix);
    let shim_dir = os_rootfs.join("usr/local/bin");
    fs::create_dir_all(&shim_dir).map_err(|e| format!("mkdir /usr/local/bin: {}", e))?;

    let mut exposed = Vec::new();
    for bin_sub in ["usr/bin", "bin"] {
        let dir = embedded_dir.join(bin_sub);
        if let Ok(entries) = fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                // Skip generic shell/busybox shims so isolated apps don't shadow the base OS shell
                if matches!(name.as_str(), "sh" | "ash" | "busybox" | "ldd") {
                    continue;
                }
                let is_elf = fs::read(entry.path())
                    .map(|b| b.len() >= 4 && &b[..4] == b"\x7fELF")
                    .unwrap_or(false);
                if !is_elf {
                    continue;
                }
                let shim_path = shim_dir.join(&name);
                let script = format!(
                    "#!/bin/sh\nexec '{}/{}' --argv0 '{}' --library-path '{}' '{}/{}/{}' \"$@\"\n",
                    app_prefix, loader_rel, name, lib_paths, app_prefix, bin_sub, name
                );
                fs::write(&shim_path, script)
                    .map_err(|e| format!("write in-OS shim {}: {}", name, e))?;
                let _ = fs::set_permissions(&shim_path, fs::Permissions::from_mode(0o755));
                exposed.push(name);
            }
        }
    }
    exposed.sort();
    Ok(exposed)
}

fn find_relative_loader(app_root: &Path) -> Option<String> {
    for dir in [
        "lib",
        "usr/lib",
        "lib64",
        "lib/x86_64-linux-gnu",
        "usr/lib/x86_64-linux-gnu",
    ] {
        let full = app_root.join(dir);
        if let Ok(entries) = fs::read_dir(&full) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if name.starts_with("ld-musl-") || name.starts_with("ld-linux") {
                    return Some(format!("{}/{}", dir, name));
                }
            }
        }
    }
    None
}

fn collect_relative_lib_dirs(app_root: &Path, prefix: &str) -> String {
    let mut dirs = Vec::new();
    for rel in [
        "lib",
        "usr/lib",
        "lib64",
        "lib/x86_64-linux-gnu",
        "usr/lib/x86_64-linux-gnu",
    ] {
        if app_root.join(rel).exists() {
            dirs.push(format!("{}/{}", prefix, rel));
        }
    }
    dirs.join(":")
}

fn write_declarative_etc(
    rootfs: &Path,
    spec: &SystemSpec,
    gen_id: u64,
    kernel_ver: Option<&str>,
    apps: &[IsolatedAppRecord],
    service_names: &[String],
) -> Result<(), String> {
    fs::write(rootfs.join("etc/hostname"), format!("{}\n", spec.hostname))
        .map_err(|e| format!("write /etc/hostname: {}", e))?;

    let os_release = format!(
        "NAME=\"GraftOS\"\n\
         ID=graftos\n\
         PRETTY_NAME=\"GraftOS (Rootstock: {})\"\n\
         VERSION_ID=\"0.2-gen{}\"\n\
         HOME_URL=\"https://github.com/graft-os\"\n",
        spec.base.domain, gen_id
    );
    fs::write(rootfs.join("etc/os-release"), os_release)
        .map_err(|e| format!("write /etc/os-release: {}", e))?;

    let mut gen_txt = format!(
        "  Generation : #{}\n  Rootstock  : {}\n  Kernel     : {}\n",
        gen_id,
        spec.base.domain,
        kernel_ver.unwrap_or("external")
    );
    if !apps.is_empty() {
        let app_summary: Vec<String> = apps
            .iter()
            .map(|a| format!("{} ({})", a.primary_pkg, a.domain))
            .collect();
        gen_txt.push_str(&format!("  Isolated   : {}\n", app_summary.join(", ")));
    }
    if !service_names.is_empty() {
        gen_txt.push_str(&format!("  Services   : {}\n", service_names.join(", ")));
    }
    fs::write(rootfs.join("etc/graft/generation.txt"), gen_txt)
        .map_err(|e| format!("write generation.txt: {}", e))?;

    // Write declarative environment vars into /etc/profile.d/graft-vars.sh
    if !spec.vars.is_empty() {
        let mut prof = String::new();
        for (k, v) in &spec.vars {
            prof.push_str(&format!("export {}='{}'\n", k, v.replace('\'', "'\\''")));
        }
        fs::write(rootfs.join("etc/profile.d/00-graft-vars.sh"), prof)
            .map_err(|e| format!("write graft-vars.sh: {}", e))?;
    }

    // Write all user-declared `system.files`
    for (path_str, content) in &spec.files {
        let rel = path_str.trim_start_matches('/');
        if rel.is_empty() || rel.contains("..") {
            return Err(format!("invalid declarative file path '{}'", path_str));
        }
        let target = rootfs.join(rel);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("mkdir {}: {}", parent.display(), e))?;
        }
        fs::write(&target, content)
            .map_err(|e| format!("write declarative file '{}': {}", path_str, e))?;
    }

    Ok(())
}

fn install_init(
    rootfs: &Path,
    spec: &SystemSpec,
    custom_init_bin: Option<&Path>,
) -> Result<(), String> {
    let init_path = rootfs.join("init");
    if let Some(bin) = custom_init_bin {
        fs::copy(bin, &init_path)
            .map_err(|e| format!("copy custom init binary {}: {}", bin.display(), e))?;
        let _ = fs::set_permissions(&init_path, fs::Permissions::from_mode(0o755));
        return Ok(());
    }

    // Default zero-dependency POSIX PID 1 bootstrapper (uses Debian Trixie's busybox-static / bash)
    let mut env_exports = String::new();
    for (k, v) in &spec.vars {
        env_exports.push_str(&format!("export {}='{}'\n", k, v.replace('\'', "'\\''")));
    }

    let script = format!(
        r#"#!/bin/sh
export PATH="/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin"
export HOME="/root"
export TERM="xterm-256color"
{env_exports}
mount -t proc proc /proc 2>/dev/null || true
mount -t sysfs sysfs /sys 2>/dev/null || true
mount -t devtmpfs devtmpfs /dev 2>/dev/null || true
mount -t tmpfs tmpfs /tmp 2>/dev/null || true
mount -t tmpfs tmpfs /run 2>/dev/null || true

if [ -f /etc/hostname ]; then
  hostname "$(cat /etc/hostname)" 2>/dev/null || true
fi

echo ""
echo "============================================================"
echo "  GraftOS — Declarative Immutable Linux"
echo "  Host: $(cat /etc/hostname 2>/dev/null || echo graftos)"
echo "============================================================"
[ -f /etc/graft/generation.txt ] && cat /etc/graft/generation.txt
if [ -x /usr/local/bin/graft-ctl ]; then
  echo "[graft-init] Starting declarative services..."
  /usr/local/bin/graft-ctl boot
fi
echo ""
[ -f /etc/motd ] && cat /etc/motd
echo ""

for f in /etc/profile.d/*.sh; do
  [ -r "$f" ] && . "$f"
done

SHELL_BIN="/bin/sh"
[ -x /usr/bin/bash ] && SHELL_BIN="/usr/bin/bash"
[ -x /bin/bash ] && SHELL_BIN="/bin/bash"

export PS1="root@$(cat /etc/hostname 2>/dev/null || echo graftos) # "
while true; do
  "$SHELL_BIN"
  echo "[graft-init] shell exited; respawning..."
done
"#,
        env_exports = env_exports
    );

    fs::write(&init_path, script).map_err(|e| format!("write /init: {}", e))?;
    let _ = fs::set_permissions(&init_path, fs::Permissions::from_mode(0o755));
    Ok(())
}

fn copy_rootfs_into_staging(src: &Path, dst: &Path) -> Result<(), String> {
    fs::create_dir_all(dst).map_err(|e| format!("mkdir {}: {}", dst.display(), e))?;
    for entry_res in fs::read_dir(src).map_err(|e| format!("read_dir {}: {}", src.display(), e))? {
        let entry = entry_res.map_err(|e| format!("dir entry: {}", e))?;
        let fname = entry.file_name();
        if fname == ".graft-complete" {
            continue;
        }
        let s = entry.path();
        let d = dst.join(&fname);
        let meta = fs::symlink_metadata(&s)
            .map_err(|e| format!("lstat {}: {}", s.display(), e))?;
        let ft = meta.file_type();
        if ft.is_symlink() {
            let target = fs::read_link(&s).map_err(|e| format!("read_link: {}", e))?;
            if d.symlink_metadata().map(|m| m.file_type().is_dir()).unwrap_or(false) {
                continue;
            }
            if d.symlink_metadata().is_ok() {
                let _ = fs::remove_file(&d);
            }
            let _ = symlink(&target, &d);
        } else if ft.is_dir() {
            copy_rootfs_into_staging(&s, &d)?;
        } else if ft.is_file() {
            if d.symlink_metadata().is_ok() {
                let _ = fs::remove_file(&d);
            }
            if fs::hard_link(&s, &d).is_err() {
                fs::copy(&s, &d).map_err(|e| format!("copy {}: {}", s.display(), e))?;
            }
        }
    }
    Ok(())
}
