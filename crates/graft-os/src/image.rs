use crate::fsx;
use crate::activate;
use crate::cpio;
use crate::kmod;
use crate::generations::{
    now_unix, save_manifest, GenerationManifest, GenerationStore, IsolatedAppRecord,
};
use crate::services;
use crate::systemd;
use graft::builder;
use graft::lang::eval::{EnvSpec, PkgRef, SystemSpec};
use graft::registry::{self, solver, PackageMeta, RegistryIndex};
use graft::store::lockfile::{LockedEnv, LockedPackage, Lockfile};
use graft::store::{sha256_hex, Store};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};

pub struct BuildSystemOptions {
    pub base_dir: PathBuf,
    pub init_bin: Option<PathBuf>,
    /// Optional path to `graft-exec` (required only when `sandbox(...)` apps are declared;
    /// auto-discovered next to `graft-os`, in `~/.graft/bin`, or on `$PATH` if omitted).
    pub exec_bin: Option<PathBuf>,
    pub refresh: bool,
    pub skip_kernel: bool,
    /// Replay exactly the packages recorded in this lockfile (e.g. a previous generation's
    /// `graft.lock`) instead of resolving against the live registry index.
    pub lock: Option<Lockfile>,
}

/// Per-build bookkeeping shared by every environment that lands in the rootfs.
#[derive(Default)]
struct RootfsMeta {
    special_modes: BTreeMap<String, u32>,
    owners: BTreeMap<String, (u64, u64)>,
    scripts: Vec<activate::MaintScript>,
}

impl RootfsMeta {
    fn absorb(&mut self, cas: &Store, env: &LockedEnv, prefix: &str, with_scripts: bool) {
        for lp in &env.packages {
            for (k, v) in cas.load_package_special_modes(&lp.sha256) {
                self.special_modes.insert(format!("{}{}", prefix, k), v);
            }
            for (k, v) in cas.load_package_owners(&lp.sha256) {
                self.owners.insert(format!("{}{}", prefix, k), v);
            }
            if with_scripts {
                let pi = cas.package_meta_dir(&lp.sha256).join("postinst");
                if pi.exists() {
                    self.scripts.push(activate::MaintScript {
                        package: lp.name.clone(),
                        postinst: pi,
                    });
                }
            }
        }
    }
}

pub struct BuiltGeneration {
    pub manifest: GenerationManifest,
    pub gen_dir: PathBuf,
    pub vmlinuz_path: Option<PathBuf>,
    pub initramfs_path: PathBuf,
    pub rootfs_path: Option<PathBuf>,
}

/// Builds a complete, bootable GraftOS generation from a declarative `SystemSpec`:
/// 1. Siphons Rootstock userland (`Debian 13 Trixie` or Alpine/Arch) + optional firmware into CAS
/// 2. Siphons kernel `vmlinuz` AND `/usr/lib/modules/<kver>` into the rootfs
/// 3. Embeds cross-distro `isolate(...)` apps (CLI + GUI `.desktop`/icons) + custom `builds` (e.g. `shady`, `shady-mcp`)
/// 4. Compiles declarative services, systemd units, users, fstab, timezone, locales, and `graft-activate`
/// 5. Produces either:
///    - **Disk RootFS mode** (`init = "systemd"` or `filesystems` declared): full `rootfs/` + Stage-1 `switch_root` `initrd.img`
///    - **RAM Initramfs mode** (minimal/live): reproducible pure-Rust `initramfs.cpio.gz`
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
    let mut meta = RootfsMeta::default();
    let mut resolver = EnvResolver::new(cas, opts);

    // 1. Siphon Rootstock base environment (+ optional firmware)
    let any_sandbox = spec.apps.iter().any(|a| a.is_sandbox());
    let any_host_shell = spec
        .apps
        .iter()
        .any(|a| a.sandbox_options().is_some_and(|o| o.host_shell));
    let mut base_spec = spec.base.clone();
    if any_sandbox
        && matches!(
            base_spec.domain.provider.as_str(),
            "debian" | "ubuntu" | "arch" | "cachyos" | "alpine"
        )
        && !base_spec.packages.iter().any(|p| p.name == "bubblewrap")
    {
        base_spec.packages.push(PkgRef {
            domain: base_spec.domain.clone(),
            name: "bubblewrap".to_string(),
            version_req: None,
        });
    }
    eprintln!(
        "==> [1/6] Resolving Rootstock base ({})...",
        base_spec.domain
    );
    let base_locked = resolver.env_full("rootstock", &base_spec, true)?;
    meta.absorb(cas, &base_locked, "", true);
    lockfile
        .environments
        .insert("rootstock".to_string(), base_locked.clone());

    let (_base_hash, base_cas_rootfs) =
        cas.materialize_fhs_env(&base_locked.domain, &base_locked.packages)?;
    copy_rootfs_into_staging(&base_cas_rootfs, &stage_rootfs)?;

    if let Some(ref fw_env) = spec.firmware {
        eprintln!(
            "==> [1b/6] Resolving hardware firmware ({}, {} pkg(s))...",
            fw_env.domain,
            fw_env.packages.len()
        );
        let fw_locked = resolver.env("firmware", fw_env)?;
        meta.absorb(cas, &fw_locked, "", true);
        let (_, fw_rootfs) = cas.materialize_fhs_env(&fw_locked.domain, &fw_locked.packages)?;
        copy_rootfs_into_staging(&fw_rootfs, &stage_rootfs)?;
        lockfile.environments.insert("firmware".to_string(), fw_locked);
    }

    ensure_bootable_fhs_layout(&stage_rootfs)?;

    // 2. Siphon Kernel package (`vmlinuz` + `/lib/modules/<kver>`)
    let mut kernel_pkg_name = None;
    let mut kernel_ver = None;
    let mut kernel_release_dir: Option<String> = None;
    let mut kernel_sha = None;
    let mut vmlinuz_out: Option<PathBuf> = None;

    if !opts.skip_kernel {
        if let Some(ref kref) = spec.kernel {
            eprintln!(
                "==> [2/6] Resolving kernel {} ({})...",
                kref.name, kref.domain
            );
            let (kmeta, klocked) = resolver.kernel(kref)?;
            let kdir = cas.package_dir(&klocked.sha256);

            let vmlinuz_src = find_vmlinuz(&kdir).ok_or_else(|| {
                format!(
                    "no boot/vmlinuz* found inside kernel package {}-{}",
                    kmeta.name, kmeta.version
                )
            })?;
            let dst = tmp_dir.join("vmlinuz");
            fs::copy(&vmlinuz_src, &dst).map_err(|e| format!("copy vmlinuz: {}", e))?;
            eprintln!(
                "    extracted kernel: {} ({:.2} MB)",
                vmlinuz_src.file_name().unwrap().to_string_lossy(),
                fs::metadata(&dst).map(|m| m.len()).unwrap_or(0) as f64 / (1024.0 * 1024.0)
            );

            // Copy kernel modules into rootfs (`/usr/lib/modules/<kver>`) so real hardware drivers load!
            if let Some(krel) = copy_kernel_modules(&kdir, &stage_rootfs)? {
                eprintln!("    installed kernel modules: /usr/lib/modules/{}", krel);
                kernel_release_dir = Some(krel);
            }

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
                    variant: None,
                },
            );
        }
    } else {
        eprintln!("==> [2/6] Skipping kernel download (--skip-kernel)");
    }

    // 3. Embed cross-distro isolated & sandboxed apps under `/graft/apps/<hash>` + shims + exports
    eprintln!(
        "==> [3/6] Embedding {} cross-distro app(s)...",
        spec.apps.len()
    );
    if any_sandbox {
        let exec_src = graft::runtime::sandbox::find_graft_exec_binary(opts.exec_bin.as_deref())
            .ok_or_else(|| {
                "`graft-exec` binary is required when `sandbox(...)` apps are declared in `system.apps`.\n\
                 Build it with `cargo build --release -p graft-exec` (or pass `--exec-bin <path>`)."
                    .to_string()
            })?;
        let exec_dst = stage_rootfs.join("graft/bin/graft-exec");
        if let Some(parent) = exec_dst.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("mkdir /graft/bin: {}", e))?;
        }
        fs::copy(&exec_src, &exec_dst)
            .map_err(|e| format!("install /graft/bin/graft-exec: {}", e))?;
        let _ = fs::set_permissions(&exec_dst, fs::Permissions::from_mode(0o755));

        // Provision unprivileged userns sysctl + AppArmor profile for bwrap
        let sysctl_p = stage_rootfs.join("etc/sysctl.d/90-graft-userns.conf");
        if let Some(parent) = sysctl_p.parent() {
            let _ = fs::create_dir_all(parent);
        }
        fsx::write(&sysctl_p, graft::runtime::sandbox::render_userns_sysctl())
            .map_err(|e| format!("write 90-graft-userns.conf: {}", e))?;
        let aa_p = stage_rootfs.join("etc/apparmor.d/graft-bwrap");
        if let Some(parent) = aa_p.parent() {
            let _ = fs::create_dir_all(parent);
        }
        fsx::write(&aa_p, graft::runtime::sandbox::render_bwrap_apparmor_profile())
            .map_err(|e| format!("write apparmor graft-bwrap: {}", e))?;
    }
    if any_host_shell {
        if spec.init == "systemd" {
            let unit_dir = stage_rootfs.join("usr/lib/systemd/user");
            fs::create_dir_all(&unit_dir).map_err(|e| format!("mkdir systemd user dir: {}", e))?;
            fsx::write(
                unit_dir.join("graft-hostd.socket"),
                graft::runtime::sandbox::render_hostd_systemd_socket(),
            )
            .map_err(|e| format!("write graft-hostd.socket: {}", e))?;
            fsx::write(
                unit_dir.join("graft-hostd.service"),
                graft::runtime::sandbox::render_hostd_systemd_service("/graft/bin/graft-exec"),
            )
            .map_err(|e| format!("write graft-hostd.service: {}", e))?;
            let wants = stage_rootfs.join("etc/systemd/user/sockets.target.wants");
            fs::create_dir_all(&wants).map_err(|e| format!("mkdir sockets.target.wants: {}", e))?;
            let link = wants.join("graft-hostd.socket");
            if link.symlink_metadata().is_ok() {
                let _ = fs::remove_file(&link);
            }
            symlink("/usr/lib/systemd/user/graft-hostd.socket", &link)
                .map_err(|e| format!("enable graft-hostd.socket: {}", e))?;
        } else {
            let autostart = stage_rootfs.join("etc/xdg/autostart");
            fs::create_dir_all(&autostart).map_err(|e| format!("mkdir autostart: {}", e))?;
            fsx::write(
                autostart.join("graft-hostd.desktop"),
                graft::runtime::sandbox::render_hostd_xdg_autostart("/graft/bin/graft-exec"),
            )
            .map_err(|e| format!("write graft-hostd.desktop: {}", e))?;
        }
    }

    let mut app_records = Vec::new();
    for (idx, app) in spec.apps.iter().enumerate() {
        let primary = app
            .primary_pkg
            .clone()
            .unwrap_or_else(|| format!("app-{}", idx));
        let key = format!("app-{}-{}", idx, primary);
        let app_locked = if let Some(sopts) = app.sandbox_options() {
            resolver.sandbox_env(
                &key,
                &app.env,
                sopts,
                spec.input_method.as_deref(),
                &spec.vars,
            )?
        } else {
            resolver.env(&key, &app.env)?
        };
        if !app.is_sandbox() && app.env.domain != spec.base.domain {
            let gui_pkgs = graft::registry::solver::detect_gui_or_gpu_packages(
                app_locked.packages.iter().map(|p| &p.name),
            );
            if !gui_pkgs.is_empty() {
                return Err(format!(
                    "system.apps entry '{}' ({}) uses `isolate(...)` across graphics ABI domain (base is {}) and pulls GUI/GPU libraries ({}).\n\
                     Use `sandbox(...)` instead of `isolate(...)` so it runs inside a canonical FHS namespace.",
                    primary,
                    app.env.domain,
                    spec.base.domain,
                    gui_pkgs.join(", ")
                ));
            }
        }
        let (base_hash, base_rootfs) =
            cas.materialize_fhs_env(&app_locked.domain, &app_locked.packages)?;

        // Only expose binaries shipped by the requested (root) packages, never those of their
        // dependency closure (e.g. Arch glibc's `ldd`/`locale`/`iconv` must not shadow Debian's).
        let mut wanted_bins: Vec<String> = Vec::new();
        for lp in &app_locked.packages {
            if app_locked.roots.contains(&lp.name) {
                wanted_bins.extend(cas.list_package_bins(&lp.sha256));
            }
        }

        let (app_hash, exposed_bins) = if let Some(sopts) = app.sandbox_options() {
            let (act_hash, act_rootfs) =
                graft::runtime::sandbox::materialize_activated_sandbox_rootfs(
                    &cas.root,
                    &base_hash,
                    &base_rootfs,
                )?;
            let embedded_dir = stage_rootfs.join("graft/apps").join(&act_hash);
            copy_rootfs_into_staging(&act_rootfs, &embedded_dir)?;
            meta.absorb(cas, &app_locked, &format!("graft/apps/{}/", act_hash), false);
            let app_prefix = format!("/graft/apps/{}", act_hash);
            let spec_dir_host = embedded_dir.join(".graft-specs");
            let spec_dir_runtime = format!("{}/.graft-specs", app_prefix);
            let exposed = graft::runtime::sandbox::write_sandbox_shims(
                &stage_rootfs.join("usr/local/bin"),
                &spec_dir_host,
                &spec_dir_runtime,
                &embedded_dir,
                &[app_prefix],
                &["/graft/bin/graft-exec".to_string(), "graft-exec".to_string()],
                Some(&wanted_bins),
                sopts,
                &[],
            )?;
            graft::runtime::sandbox::export_sandbox_assets(
                &stage_rootfs.join("usr/local/share"),
                &embedded_dir,
                "/usr/local/bin",
                &exposed,
            )?;
            (act_hash, exposed)
        } else {
            let embedded_dir = stage_rootfs.join("graft/apps").join(&base_hash);
            copy_rootfs_into_staging(&base_rootfs, &embedded_dir)?;
            meta.absorb(cas, &app_locked, &format!("graft/apps/{}/", base_hash), false);
            link_nix_store_paths(
                &stage_rootfs,
                &embedded_dir,
                &format!("/graft/apps/{}", base_hash),
            )?;
            let exposed =
                install_in_os_shims(&stage_rootfs, &embedded_dir, &base_hash, Some(&wanted_bins))?;
            install_app_desktop_assets(&stage_rootfs, &embedded_dir, &exposed)?;
            (base_hash, exposed)
        };

        eprintln!(
            "    embedded {} {}:{} -> /graft/apps/{} (shims: {:?})",
            app.mode.label(),
            app.env.domain,
            primary,
            &app_hash[..12],
            exposed_bins
        );
        lockfile.environments.insert(key, app_locked);

        app_records.push(IsolatedAppRecord {
            domain: app.env.domain.to_string(),
            primary_pkg: primary,
            env_hash: app_hash,
            exposed_bins,
            mode: app.mode.label().to_string(),
        });
    }

    // 4. Execute & embed custom `system.builds` (e.g. `shady`, `shady-mcp`, self-hosted tools)
    let mut built_names = Vec::new();
    if !spec.builds.is_empty() {
        eprintln!(
            "==> [4/6] Building & embedding {} custom source build(s)...",
            spec.builds.len()
        );
        for bspec in &spec.builds {
            let tc = bspec
                .toolchain
                .as_ref()
                .ok_or_else(|| format!("system build '{}' requires `toolchain`", bspec.name))?;
            let tc_locked = resolver.env(&format!("build-tc-{}", bspec.name), tc)?;
            let res = builder::run_build(bspec, &tc_locked, &opts.base_dir, cas, None)?;
            if tc.domain == spec.base.domain {
                install_build_output_into_rootfs(&res.output_dir, &stage_rootfs)?;
                eprintln!(
                    "    embedded build '{}' ({}) -> /usr/local",
                    bspec.name,
                    if res.cached { "cached" } else { "fresh" }
                );
            } else {
                // Built against a different ABI domain (e.g. Arch toolchain on a Debian
                // Rootstock): linking it into /usr/local would load Debian's libraries.
                // Embed it together with its toolchain runtime as an isolated app instead.
                let (tc_hash, tc_rootfs) =
                    cas.materialize_fhs_env(&tc_locked.domain, &tc_locked.packages)?;
                let app_hash = format!("{}-{}", &tc_hash[..12], &res.output_ca_hash[..12]);
                let embedded_dir = stage_rootfs.join("graft/apps").join(&app_hash);
                copy_rootfs_into_staging(&tc_rootfs, &embedded_dir)?;
                copy_rootfs_into_staging(&res.output_dir, &embedded_dir)?;
                meta.absorb(cas, &tc_locked, &format!("graft/apps/{}/", app_hash), false);
                let out_bins = list_bins(&res.output_dir);
                let exposed =
                    install_in_os_shims(&stage_rootfs, &embedded_dir, &app_hash, Some(&out_bins))?;
                install_isolated_build_sessions(&res.output_dir, &stage_rootfs, &exposed)?;
                eprintln!(
                    "    embedded foreign-ABI build '{}' ({}) as isolated app /graft/apps/{} (shims: {:?})",
                    bspec.name, tc.domain, app_hash, exposed
                );
            }
            built_names.push(format!("{}@{}", bspec.name, &res.output_ca_hash[..12]));
            lockfile
                .environments
                .insert(format!("build-tc-{}", bspec.name), tc_locked);
        }
    } else {
        eprintln!("==> [4/6] No custom source builds declared");
    }

    // 5. Compile declarative services, systemd/users/fstab/locale/timezone, files & PID 1
    eprintln!(
        "==> [5/6] Compiling {} service(s), init='{}', users={}, files={}...",
        spec.services.len(),
        spec.init,
        spec.users.len(),
        spec.files.len()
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
    systemd::install_system_configuration(
        &stage_rootfs,
        spec,
        &compiled_services,
        gen_id,
        kernel_release_dir.as_deref().or(kernel_ver.as_deref()),
    )?;
    write_declarative_etc(
        &stage_rootfs,
        spec,
        gen_id,
        kernel_ver.as_deref(),
        &app_records,
        &service_names,
    )?;

    let disk_rootfs = spec.init == "systemd" || !spec.filesystems.is_empty();
    if !disk_rootfs {
        install_init(&stage_rootfs, spec, opts.init_bin.as_deref())?;
    }

    // 5b. Build-time activation: replay postinst alternatives + depmod/ldconfig/locales/caches
    eprintln!(
        "==> [5b/6] Build-time activation ({} maintainer script(s))...",
        meta.scripts.len()
    );
    let act = activate::activate_at_build_time(
        &stage_rootfs,
        &tmp_dir.join("activate"),
        &meta.scripts,
        kernel_release_dir.as_deref(),
    )?;
    if let Some(ref why) = act.skipped_reason {
        eprintln!(
            "    [warn] build-time activation skipped: {} (first-boot graft-activate will run instead)",
            why
        );
    } else {
        eprintln!(
            "    replayed {} postinst script(s), {} alternative(s), activation session: {}",
            act.postinst_run,
            act.alternatives.len(),
            if act.session_ok { "ok" } else { "failed" }
        );
        if act.session_ok {
            fsx::write(
                stage_rootfs.join(format!("var/lib/graft/activated-gen-{}", gen_id)),
                "build-time\n",
            )
            .map_err(|e| format!("write activation marker: {}", e))?;
        }
    }
    // Debian's /etc/shadow & /etc/gshadow are root:shadow 0640 (read by sgid `unix_chkpwd`,
    // which screen lockers use to authenticate).
    if let Some(shadow_gid) = lookup_group_gid(&stage_rootfs, "shadow") {
        for f in ["etc/shadow", "etc/gshadow"] {
            if stage_rootfs.join(f).exists() {
                meta.owners.insert(f.to_string(), (0, shadow_gid));
            }
        }
    }

    // 6. Pack initramfs (full RAM rootfs OR Stage-1 switch_root boot initrd)
    let tmp_initramfs = tmp_dir.join("initramfs.cpio.gz");
    let entry_count = if disk_rootfs {
        eprintln!("==> [6/6] Packing Stage-1 switch_root boot initrd + committing disk rootfs...");
        build_stage1_switch_root_initrd(
            &stage_rootfs,
            spec,
            kernel_release_dir.as_deref(),
            &tmp_initramfs,
        )?
    } else {
        eprintln!("==> [6/6] Packing reproducible initramfs.cpio.gz...");
        cpio::pack_dir_to_initramfs_gz_with_meta(
            &stage_rootfs,
            &tmp_initramfs,
            &meta.special_modes,
            &meta.owners,
        )?
    };

    let initramfs_bytes_vec =
        fs::read(&tmp_initramfs).map_err(|e| format!("read initramfs: {}", e))?;
    let initramfs_sha256 = sha256_hex(&initramfs_bytes_vec);
    let initramfs_bytes = initramfs_bytes_vec.len() as u64;

    // Commit generation atomically
    let mut base_pkgs_map = BTreeMap::new();
    for p in &base_locked.packages {
        base_pkgs_map.insert(p.name.clone(), p.version.clone());
    }

    let root_fs_spec = spec.filesystems.get("/");
    let manifest = GenerationManifest {
        id: gen_id,
        created_unix: now_unix(),
        hostname: spec.hostname.clone(),
        init_mode: spec.init.clone(),
        disk_rootfs,
        timezone: spec.timezone.clone(),
        rootstock_domain: spec.base.domain.to_string(),
        kernel_package: kernel_pkg_name,
        kernel_version: kernel_release_dir.or(kernel_ver),
        kernel_sha256: kernel_sha,
        initramfs_sha256,
        initramfs_bytes,
        initramfs_entries: entry_count,
        base_packages: base_pkgs_map,
        isolated_apps: app_records,
        builds: built_names,
        users: spec.users.keys().cloned().collect(),
        services: service_names,
        enable_units: spec.enable_units.clone(),
        kernel_params: spec
            .bootloader
            .as_ref()
            .map(|b| b.kernel_params.clone())
            .unwrap_or_default(),
        root_device: root_fs_spec.map(|f| f.device.clone()),
        root_fs_type: root_fs_spec.map(|f| f.fs_type.clone()),
        special_modes: meta.special_modes,
        owners: meta.owners,
        alternatives: act.alternatives,
        build_time_activation: act.session_ok,
        declarative_files: spec.files.keys().cloned().collect(),
    };

    if gen_dir.exists() {
        let _ = fs::remove_dir_all(&gen_dir);
    }
    fs::create_dir_all(&gen_dir).map_err(|e| format!("mkdir gen_dir: {}", e))?;

    let final_initrd_path = if disk_rootfs {
        fs::rename(&tmp_initramfs, gen_dir.join("initrd.img"))
            .map_err(|e| format!("commit initrd.img: {}", e))?;
        let _ = symlink("initrd.img", gen_dir.join("initramfs.cpio.gz"));
        fs::rename(&stage_rootfs, gen_dir.join("rootfs"))
            .map_err(|e| format!("commit disk rootfs: {}", e))?;
        gen_dir.join("initrd.img")
    } else {
        fs::rename(&tmp_initramfs, gen_dir.join("initramfs.cpio.gz"))
            .map_err(|e| format!("commit initramfs: {}", e))?;
        gen_dir.join("initramfs.cpio.gz")
    };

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
        initramfs_path: final_initrd_path,
        rootfs_path: if disk_rootfs {
            Some(gen_dir.join("rootfs"))
        } else {
            None
        },
    })
}

/// Builds a compact Stage-1 boot initrd capable of loading storage/btrfs/usb kernel modules
/// (`nvme`, `xhci_pci`, `ahci`, `usb_storage`, `usbhid`, `sd_mod`, `btrfs`), locating the
/// root filesystem by `UUID`, mounting Btrfs subvolumes, and running `exec switch_root`.
fn build_stage1_switch_root_initrd(
    full_rootfs: &Path,
    spec: &SystemSpec,
    kernel_release: Option<&str>,
    out_path: &Path,
) -> Result<usize, String> {
    let mut wanted: Vec<String> = spec.kernel_modules.initrd.clone();
    for fs_spec in spec.filesystems.values() {
        if !matches!(fs_spec.fs_type.as_str(), "tmpfs" | "proc" | "sysfs" | "devtmpfs" | "swap") {
            wanted.push(fs_spec.fs_type.clone());
        }
    }
    build_stage1_initrd(full_rootfs, wanted, kernel_release, out_path)
}

/// Kernel modules a live ISO's initrd needs to find its medium on CD/USB/NVMe/SATA/virtio,
/// mount the squashfs root under a tmpfs overlay, and (as the installed system's initrd)
/// mount ext4/btrfs roots on any of those disks.
pub(crate) const LIVE_INITRD_MODULES: &[&str] = &[
    "sr_mod", "cdrom", "isofs", "squashfs", "overlay", "loop", "ahci", "ata_piix", "nvme",
    "virtio_pci", "virtio_blk", "virtio_scsi", "scsi_mod", "sd_mod", "xhci_pci", "xhci_hcd",
    "ehci_pci", "ohci_pci", "uhci_hcd", "usb_storage", "uas", "mmc_block", "sdhci_pci",
    "hid_generic", "usbhid", "ext4", "btrfs", "vfat", "nls_cp437", "nls_iso8859_1",
];

/// Builds the Stage-1 initrd with the closure of `wanted` kernel modules. Besides `root=`
/// switch_root it understands `graft.live` (find the ISO medium, overlay its squashfs on tmpfs)
/// and `graft.toram` (copy the squashfs into RAM first so the medium can be removed).
pub(crate) fn build_stage1_initrd(
    full_rootfs: &Path,
    mut wanted: Vec<String>,
    kernel_release: Option<&str>,
    out_path: &Path,
) -> Result<usize, String> {
    let stage = out_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("stage1-initrd");
    if stage.exists() {
        let _ = fs::remove_dir_all(&stage);
    }
    for d in [
        "bin",
        "sbin",
        "usr/bin",
        "usr/sbin",
        "lib",
        "lib64",
        "usr/lib",
        "proc",
        "sys",
        "dev",
        "run",
        "newroot",
        "etc",
    ] {
        fs::create_dir_all(stage.join(d)).map_err(|e| format!("mkdir stage1 {}: {}", d, e))?;
    }

    // Embed busybox (prefer static busybox so Stage-1 initrd has zero dynamic library risk)
    for cand in ["bin/busybox", "usr/bin/busybox"] {
        let src = full_rootfs.join(cand);
        if src.exists() {
            fs::copy(&src, stage.join("bin/busybox"))
                .map_err(|e| format!("copy busybox into stage1: {}", e))?;
            let _ = fs::set_permissions(stage.join("bin/busybox"), fs::Permissions::from_mode(0o755));
            for applet in [
                "sh", "mount", "umount", "switch_root", "modprobe", "insmod", "sleep", "blkid",
                "findfs", "mkdir", "cat", "grep", "sed", "ls", "mdev", "echo", "poweroff", "reboot",
                "losetup", "cp", "free", "awk", "head", "test", "[",
            ] {
                let _ = symlink("/bin/busybox", stage.join("bin").join(applet));
            }
            break;
        }
    }

    // Copy only the requested storage/fs modules (+ dependency closure, decompressed) into the
    // Stage-1 initrd so busybox `modprobe` can load `nvme`, `btrfs`, `xhci_pci`, etc.
    for m in ["vfat", "nls_cp437", "nls_iso8859_1"] {
        wanted.push(m.to_string());
    }
    let mut seen = std::collections::BTreeSet::new();
    wanted.retain(|m| seen.insert(m.clone()));
    let mut load_order: Vec<String> = wanted.clone();
    if let Some(krel) = kernel_release {
        let mod_src = full_rootfs.join("usr/lib/modules").join(krel);
        let mod_dst = stage.join("lib/modules").join(krel);
        if mod_src.join("modules.dep").exists() {
            let closure = kmod::install_module_closure(&mod_src, &mod_dst, &wanted)?;
            eprintln!(
                "    stage-1 initrd modules: {} file(s), {:.1} MB (load order: {})",
                closure.files,
                closure.bytes as f64 / (1024.0 * 1024.0),
                closure.load_order.join(" ")
            );
            load_order = closure.load_order;
        } else if mod_src.exists() {
            eprintln!(
                "    [warn] {}/modules.dep missing (build-time depmod did not run); copying the full module tree into the initrd",
                mod_src.display()
            );
            copy_rootfs_into_staging(&mod_src, &mod_dst)?;
        }
    }
    if !stage.join("bin/busybox").exists() {
        return Err(
            "Stage-1 initrd needs busybox: add `busybox-static` to the system `base`".to_string(),
        );
    }

    let initrd_mods = load_order.join(" ");
    let init_script = format!(
        r#"#!/bin/sh
export PATH="/bin:/sbin:/usr/bin:/usr/sbin"

mount -t proc proc /proc 2>/dev/null || true
mount -t sysfs sysfs /sys 2>/dev/null || true
mount -t devtmpfs devtmpfs /dev 2>/dev/null || true
mount -t tmpfs tmpfs /run 2>/dev/null || true

echo "[graft-initrd] Loading initrd kernel modules..."
for mod in {initrd_mods}; do
  modprobe "$mod" 2>/dev/null || echo "[graft-initrd] warning: could not load module $mod"
done

ROOT_DEV=""
ROOT_FSTYPE=""
ROOT_FLAGS=""
INIT_BIN="/sbin/init"

LIVE=""
TORAM=""
for arg in $(cat /proc/cmdline); do
  case "$arg" in
    graft.live|graft.live=*) LIVE=1 ;;
    graft.toram) TORAM=1 ;;
    root=*) ROOT_DEV="${{arg#root=}}" ;;
    rootfstype=*) ROOT_FSTYPE="${{arg#rootfstype=}}" ;;
    rootflags=*) ROOT_FLAGS="${{arg#rootflags=}}" ;;
    init=*) INIT_BIN="${{arg#init=}}" ;;
  esac
done

# ---- Live ISO: find the medium carrying live/rootfs.sfs, overlay it on tmpfs ----
if [ -n "$LIVE" ]; then
  L=/run/graft-live
  mkdir -p $L/medium $L/rootfs $L/rw
  SQ=""
  echo "[graft-initrd] Live boot: looking for the GraftOS medium..."
  TRIES=0
  while [ -z "$SQ" ] && [ "$TRIES" -lt 40 ]; do
    for dev in /dev/sr* /dev/vd* /dev/sd* /dev/nvme*n* /dev/mmcblk* /dev/xvd*; do
      [ -b "$dev" ] || continue
      mount -t iso9660 -o ro "$dev" $L/medium 2>/dev/null || continue
      for f in live/rootfs.sfs LIVE/ROOTFS.SFS; do
        if [ -f "$L/medium/$f" ]; then SQ="$L/medium/$f"; echo "$dev" > $L/device; break; fi
      done
      [ -n "$SQ" ] && break
      umount $L/medium 2>/dev/null
    done
    [ -n "$SQ" ] && break
    sleep 0.5
    TRIES=$((TRIES + 1))
  done
  if [ -z "$SQ" ]; then
    echo "[graft-initrd] ERROR: no medium with live/rootfs.sfs found. Dropping to emergency shell."
    exec /bin/sh
  fi
  echo "[graft-initrd] Found live medium $(cat $L/device)"
  if [ -n "$TORAM" ]; then
    echo "[graft-initrd] Copying the live root filesystem into RAM..."
    mkdir -p $L/ram
    mount -t tmpfs -o mode=0755 tmpfs $L/ram
    mkdir -p $L/ram/boot
    for f in boot/vmlinuz boot/initrd.img live/sdboot.efi BOOT/VMLINUZ BOOT/INITRD.IMG LIVE/SDBOOT.EFI; do
      [ -f "$L/medium/$f" ] && cp "$L/medium/$f" $L/ram/boot/ 2>/dev/null
    done
    if cp "$SQ" $L/ram/rootfs.sfs; then
      SQ=$L/ram/rootfs.sfs
      umount $L/medium 2>/dev/null
    else
      echo "[graft-initrd] warning: not enough RAM for graft.toram, running from the medium"
    fi
  fi
  if ! mount -t squashfs -o ro,loop "$SQ" $L/rootfs; then
    echo "[graft-initrd] ERROR: cannot mount $SQ (squashfs/loop modules?). Dropping to emergency shell."
    exec /bin/sh
  fi
  mount -t tmpfs -o mode=0755 tmpfs $L/rw
  mkdir -p $L/rw/upper $L/rw/work
  if ! mount -t overlay overlay -o lowerdir=$L/rootfs,upperdir=$L/rw/upper,workdir=$L/rw/work /newroot; then
    echo "[graft-initrd] ERROR: overlay mount failed. Dropping to emergency shell."
    exec /bin/sh
  fi
  mount --move /dev /newroot/dev 2>/dev/null || true
  mount --move /proc /newroot/proc 2>/dev/null || true
  mount --move /sys /newroot/sys 2>/dev/null || true
  mount --move /run /newroot/run 2>/dev/null || true
  echo "[graft-initrd] Switching root (live) -> $INIT_BIN"
  exec switch_root /newroot "$INIT_BIN"
fi

resolve_root() {{
  case "$1" in
    UUID=*)
      findfs "$1" 2>/dev/null || echo "/dev/disk/by-uuid/${{1#UUID=}}"
      ;;
    LABEL=*)
      findfs "$1" 2>/dev/null || echo "/dev/disk/by-label/${{1#LABEL=}}"
      ;;
    *)
      echo "$1"
      ;;
  esac
}}

# Wait up to 15 seconds for NVMe / USB block devices to settle
TRIES=0
RESOLVED=""
while [ "$TRIES" -lt 30 ]; do
  RESOLVED="$(resolve_root "$ROOT_DEV")"
  if [ -n "$RESOLVED" ] && [ -b "$RESOLVED" ]; then
    break
  fi
  sleep 0.5
  TRIES=$((TRIES + 1))
done

if [ -z "$RESOLVED" ] || [ ! -b "$RESOLVED" ]; then
  echo "[graft-initrd] ERROR: root device '$ROOT_DEV' not found. Dropping to emergency shell."
  exec /bin/sh
fi

MOUNT_ARGS=""
[ -n "$ROOT_FSTYPE" ] && MOUNT_ARGS="$MOUNT_ARGS -t $ROOT_FSTYPE"
[ -n "$ROOT_FLAGS" ] && MOUNT_ARGS="$MOUNT_ARGS -o $ROOT_FLAGS"

echo "[graft-initrd] Mounting $RESOLVED on /newroot ($MOUNT_ARGS)..."
if ! mount $MOUNT_ARGS "$RESOLVED" /newroot; then
  echo "[graft-initrd] ERROR: failed mounting $RESOLVED. Dropping to emergency shell."
  exec /bin/sh
fi

mount --move /dev /newroot/dev 2>/dev/null || true
mount --move /proc /newroot/proc 2>/dev/null || true
mount --move /sys /newroot/sys 2>/dev/null || true
mount --move /run /newroot/run 2>/dev/null || true

echo "[graft-initrd] Switching root -> $INIT_BIN"
exec switch_root /newroot "$INIT_BIN"
"#,
        initrd_mods = initrd_mods
    );

    let init_path = stage.join("init");
    fsx::write(&init_path, init_script).map_err(|e| format!("write stage1 /init: {}", e))?;
    let _ = fs::set_permissions(&init_path, fs::Permissions::from_mode(0o755));

    let count = cpio::pack_dir_to_initramfs_gz(&stage, out_path)?;
    let _ = fs::remove_dir_all(&stage);
    Ok(count)
}

fn copy_kernel_modules(kdir: &Path, stage_rootfs: &Path) -> Result<Option<String>, String> {
    for sub in ["usr/lib/modules", "lib/modules"] {
        let src = kdir.join(sub);
        if src.exists() {
            let mut krel = None;
            if let Ok(rd) = fs::read_dir(&src) {
                for entry in rd.flatten() {
                    if entry.path().is_dir() {
                        krel = Some(entry.file_name().to_string_lossy().to_string());
                        break;
                    }
                }
            }
            let dst = stage_rootfs.join("usr/lib/modules");
            copy_rootfs_into_staging(&src, &dst)?;
            let lib_mods = stage_rootfs.join("lib/modules");
            if lib_mods.symlink_metadata().is_err() {
                let _ = symlink("/usr/lib/modules", &lib_mods);
            }
            return Ok(krel);
        }
    }
    Ok(None)
}

pub(crate) fn install_build_output_into_rootfs(out_dir: &Path, rootfs: &Path) -> Result<(), String> {
    let usr_local = rootfs.join("usr/local");
    copy_rootfs_into_staging(out_dir, &usr_local)?;

    // Mirror Wayland sessions (e.g. `shady.desktop`, `shady-safe.desktop`) into `/usr/share/wayland-sessions`
    // so GDM automatically offers them on the login screen!
    let ws_src = out_dir.join("share/wayland-sessions");
    if ws_src.exists() {
        copy_rootfs_into_staging(&ws_src, &rootfs.join("usr/share/wayland-sessions"))?;
    }
    // Mirror systemd user targets (e.g. `shady-session.target`) into `/usr/lib/systemd/user`
    let su_src = out_dir.join("lib/systemd/user");
    if su_src.exists() {
        copy_rootfs_into_staging(&su_src, &rootfs.join("usr/lib/systemd/user"))?;
    }
    Ok(())
}

pub(crate) fn install_app_desktop_assets(
    os_rootfs: &Path,
    embedded_dir: &Path,
    exposed_bins: &[String],
) -> Result<(), String> {
    let apps_src = embedded_dir.join("usr/share/applications");
    if apps_src.exists() {
        let apps_dst = os_rootfs.join("usr/local/share/applications");
        fs::create_dir_all(&apps_dst).map_err(|e| format!("mkdir applications: {}", e))?;
        if let Ok(rd) = fs::read_dir(&apps_src) {
            for entry in rd.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if !name.ends_with(".desktop") {
                    continue;
                }
                if let Ok(mut content) = fs::read_to_string(entry.path()) {
                    for bin in exposed_bins {
                        content = content.replace(
                            &format!("Exec=/usr/bin/{}", bin),
                            &format!("Exec=/usr/local/bin/{}", bin),
                        );
                    }
                    let _ = fsx::write(apps_dst.join(&name), content);
                }
            }
        }
    }
    let icons_src = embedded_dir.join("usr/share/icons");
    if icons_src.exists() {
        let _ = copy_rootfs_into_staging(&icons_src, &os_rootfs.join("usr/local/share/icons"));
    }
    Ok(())
}

/// Resolves environments either from a replayed lockfile or from (cached) registry indices.
pub(crate) struct EnvResolver<'a> {
    cas: &'a Store,
    refresh: bool,
    lock: Option<&'a Lockfile>,
    indices: BTreeMap<String, RegistryIndex>,
}

impl<'a> EnvResolver<'a> {
    pub(crate) fn new(cas: &'a Store, opts: &'a BuildSystemOptions) -> Self {
        Self {
            cas,
            refresh: opts.refresh,
            lock: opts.lock.as_ref(),
            indices: BTreeMap::new(),
        }
    }

    fn index(&mut self, domain: &graft::lang::types::AbiDomain) -> Result<&RegistryIndex, String> {
        let key = domain.to_string();
        if !self.indices.contains_key(&key) {
            let idx = registry::load_registry_index(domain, &self.cas.root, self.refresh)?;
            self.indices.insert(key.clone(), idx);
        }
        Ok(&self.indices[&key])
    }

    /// Locked environment for `key` if it matches the requested domain & roots.
    fn locked(&self, key: &str, domain: &str, roots: &[String], subset: bool) -> Option<LockedEnv> {
        let env = self.lock?.environments.get(key)?;
        if env.domain != domain {
            return None;
        }
        let mut want: Vec<String> = roots.iter().map(|r| r.replace('_', "-")).collect();
        let mut have: Vec<String> = env.roots.iter().map(|r| r.replace('_', "-")).collect();
        want.sort();
        have.sort();
        let matches = if subset {
            want.iter().all(|w| have.contains(w))
        } else {
            want == have
        };
        if !matches {
            return None;
        }
        Some(env.clone())
    }

    pub(crate) fn env(&mut self, key: &str, env: &EnvSpec) -> Result<LockedEnv, String> {
        self.env_full(key, env, false)
    }

    pub(crate) fn sandbox_env(
        &mut self,
        key: &str,
        env: &EnvSpec,
        sopts: &graft::lang::eval::SandboxOptions,
        input_method: Option<&str>,
        vars: &BTreeMap<String, String>,
    ) -> Result<LockedEnv, String> {
        let orig_roots: Vec<String> = env.packages.iter().map(|p| p.name.clone()).collect();
        let variant = graft::runtime::sandbox::sandbox_lock_variant(sopts, input_method, vars);
        if let Some(locked) = self
            .locked(key, &env.domain.to_string(), &orig_roots, true)
            .filter(|l| l.variant.as_deref() == Some(variant.as_str()))
        {
            eprintln!("    [lock] replaying {} ({} pkgs)", key, locked.packages.len());
            for lp in &locked.packages {
                self.cas.ensure_locked_package(lp)?;
            }
            return Ok(locked);
        }
        let index = self.index(&env.domain)?;
        let augmented =
            graft::runtime::sandbox::augment_sandbox_env(env, sopts, input_method, vars, index);
        let requested: Vec<String> = augmented.packages.iter().map(|p| p.name.clone()).collect();
        let resolved = solver::resolve(index, &requested)?;
        let locked_pkgs = self.cas.fetch_and_store_packages(&resolved.packages, 6)?;
        Ok(LockedEnv {
            domain: env.domain.to_string(),
            provider: env.domain.provider.clone(),
            release: env.domain.release.clone(),
            arch: env.domain.arch.clone(),
            // Keep only the user's requested packages as `roots` so Mesa/IM helper binaries don't leak to PATH
            roots: orig_roots,
            packages: locked_pkgs,
            variant: Some(variant),
        })
    }

    /// `with_essential`: for a Debian rootstock, also install every `Essential: yes` package
    /// (bash/dash, coreutils, libc-bin, login, ...), which Debian never lists as dependencies.
    fn env_full(&mut self, key: &str, env: &EnvSpec, with_essential: bool) -> Result<LockedEnv, String> {
        let mut requested: Vec<String> = env.packages.iter().map(|p| p.name.clone()).collect();
        let with_essential = with_essential && matches!(env.domain.provider.as_str(), "debian" | "ubuntu");
        if let Some(locked) = self
            .locked(key, &env.domain.to_string(), &requested, with_essential)
            .filter(|l| l.variant.is_none())
        {
            eprintln!("    [lock] replaying {} ({} pkgs)", key, locked.packages.len());
            for lp in &locked.packages {
                self.cas.ensure_locked_package(lp)?;
            }
            return Ok(locked);
        }
        if self.lock.is_some() {
            eprintln!("    [lock] '{}' changed since the lockfile; resolving fresh", key);
        }
        let cas = self.cas;
        let index = self.index(&env.domain)?;
        if with_essential {
            for e in index.essential_packages() {
                if !requested.contains(&e) {
                    requested.push(e);
                }
            }
        }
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
            variant: None,
        })
    }

    fn kernel(&mut self, kref: &PkgRef) -> Result<(PackageMeta, LockedPackage), String> {
        if let Some(env) = self.lock.and_then(|l| l.environments.get("kernel")) {
            if env.domain == kref.domain.to_string() && env.packages.len() == 1 {
                let lp = env.packages[0].clone();
                self.cas.ensure_locked_package(&lp)?;
                eprintln!("    [lock] replaying kernel {}-{}", lp.name, lp.version);
                let meta = PackageMeta {
                    name: lp.name.clone(),
                    version: lp.version.clone(),
                    arch: lp.arch.clone(),
                    description: String::new(),
                    license: String::new(),
                    size: lp.size,
                    installed_size: 0,
                    upstream_checksum: lp.upstream_checksum.clone(),
                    download_url: lp.url.clone(),
                    depends: lp.depends.clone(),
                    recommends: Vec::new(),
                    provides: Vec::new(),
                    provider_priority: 0,
                    conflicts: Vec::new(),
                    essential: false,
                    source: None,
                    source_version: None,
                };
                return Ok((meta, lp));
            }
        }
        let cas = self.cas;
        let index = self.index(&kref.domain)?;
        let kmeta = resolve_kernel_meta(index, kref)?;
        let klocked = cas.fetch_and_store_package(&kmeta, None)?;
        Ok((kmeta, klocked))
    }
}

pub(crate) fn list_bins(out_dir: &Path) -> Vec<String> {
    let mut bins = Vec::new();
    for sub in ["bin", "usr/bin", "sbin", "usr/sbin"] {
        if let Ok(rd) = fs::read_dir(out_dir.join(sub)) {
            for e in rd.flatten() {
                bins.push(e.file_name().to_string_lossy().to_string());
            }
        }
    }
    bins
}

/// Wayland session files / systemd user units of a foreign-ABI build, rewritten to its shims.
fn install_isolated_build_sessions(
    out_dir: &Path,
    rootfs: &Path,
    exposed: &[String],
) -> Result<(), String> {
    let ws_src = out_dir.join("share/wayland-sessions");
    if let Ok(rd) = fs::read_dir(&ws_src) {
        let dst = rootfs.join("usr/share/wayland-sessions");
        fs::create_dir_all(&dst).map_err(|e| e.to_string())?;
        for e in rd.flatten() {
            let Ok(mut content) = fs::read_to_string(e.path()) else { continue };
            content = rewrite_exec_lines(&content, exposed);
            fsx::write(dst.join(e.file_name()), content).map_err(|e| e.to_string())?;
        }
    }
    let su_src = out_dir.join("lib/systemd/user");
    if let Ok(rd) = fs::read_dir(&su_src) {
        let dst = rootfs.join("usr/lib/systemd/user");
        fs::create_dir_all(&dst).map_err(|e| e.to_string())?;
        for e in rd.flatten() {
            let Ok(mut content) = fs::read_to_string(e.path()) else { continue };
            content = rewrite_exec_lines(&content, exposed);
            fsx::write(dst.join(e.file_name()), content).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

/// Points `Exec=`/`ExecStart=` lines at `/usr/local/bin/<bin>` shims for exposed binaries.
fn rewrite_exec_lines(content: &str, exposed: &[String]) -> String {
    let mut out = String::new();
    for line in content.lines() {
        let mut l = line.to_string();
        if let Some((key, val)) = line.split_once('=') {
            if matches!(key.trim(), "Exec" | "TryExec" | "ExecStart" | "ExecStartPre") {
                let mut parts = val.trim().splitn(2, ' ');
                let cmd = parts.next().unwrap_or("");
                let rest = parts.next();
                let base = cmd.rsplit('/').next().unwrap_or(cmd);
                if exposed.iter().any(|b| b == base) {
                    l = format!("{}=/usr/local/bin/{}", key, base);
                    if let Some(r) = rest {
                        l.push(' ');
                        l.push_str(r);
                    }
                }
            }
        }
        out.push_str(&l);
        out.push('\n');
    }
    out
}

/// A non-empty relative path with only normal components (no `..`, `.` or root).
fn is_safe_relative_path(rel: &str) -> bool {
    !rel.is_empty()
        && Path::new(rel)
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
}

fn lookup_group_gid(rootfs: &Path, group: &str) -> Option<u64> {
    fs::read_to_string(rootfs.join("etc/group"))
        .ok()?
        .lines()
        .find_map(|l| {
            let parts: Vec<&str> = l.split(':').collect();
            if parts.len() >= 3 && parts[0] == group {
                parts[2].parse().ok()
            } else {
                None
            }
        })
}

/// Resolves a Debian/Alpine kernel package — if it's a metapackage like `linux-image-cloud-amd64`
/// or `linux-image-amd64`, follows its `linux-image-6.*` dependency to the actual kernel image package!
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
        "home",
        "boot",
        "var/log",
        "var/lib/graft",
        "etc",
        "etc/graft",
        "etc/profile.d",
        "bin",
        "sbin",
        "usr/bin",
        "usr/sbin",
        "usr/local/bin",
        "usr/local/sbin",
        "usr/local/share/applications",
        "usr/share/wayland-sessions",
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

    for multiarch in ["x86_64-linux-gnu", "aarch64-linux-gnu"] {
        let usr_ma = rootfs.join("usr/lib").join(multiarch);
        let lib_ma = rootfs.join("lib").join(multiarch);
        if usr_ma.exists() && lib_ma.symlink_metadata().is_err() {
            let _ = symlink(format!("/usr/lib/{}", multiarch), &lib_ma);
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

/// Installs `/usr/local/bin` shims for an isolated app embedded at `<apps_root>/<app_hash>`
/// (`/graft/apps` in GraftOS images, `/opt/graft/apps` for `graft-os adopt`) via the unified
/// `graft::runtime::launch` renderer.
pub(crate) fn install_in_os_shims(
    os_rootfs: &Path,
    embedded_dir: &Path,
    app_hash: &str,
    only: Option<&[String]>,
) -> Result<Vec<String>, String> {
    install_in_os_shims_at(os_rootfs, embedded_dir, "/graft/apps", app_hash, only)
}

pub(crate) fn install_in_os_shims_at(
    os_rootfs: &Path,
    embedded_dir: &Path,
    apps_root: &str,
    app_hash: &str,
    only: Option<&[String]>,
) -> Result<Vec<String>, String> {
    let app_prefix = format!("{}/{}", apps_root, app_hash);
    let shim_dir = os_rootfs.join("usr/local/bin");
    graft::runtime::launch::write_app_shims(
        &shim_dir,
        embedded_dir,
        &[app_prefix],
        only,
        true,
    )
}

/// Links an embedded Nix closure into the OS's own `/nix/store` (GraftOS images own their
/// root filesystem, so Nix shims then run without a sandbox).
pub(crate) fn link_nix_store_paths(os_rootfs: &Path, embedded_dir: &Path, app_prefix: &str) -> Result<(), String> {
    let Ok(rd) = fs::read_dir(embedded_dir.join("nix/store")) else {
        return Ok(());
    };
    let store = os_rootfs.join("nix/store");
    fs::create_dir_all(&store).map_err(|e| format!("mkdir /nix/store: {}", e))?;
    for e in rd.flatten() {
        let name = e.file_name();
        let link = store.join(&name);
        if link.symlink_metadata().is_ok() {
            continue;
        }
        std::os::unix::fs::symlink(
            format!("{}/nix/store/{}", app_prefix, name.to_string_lossy()),
            &link,
        )
        .map_err(|e| format!("link /nix/store/{}: {}", name.to_string_lossy(), e))?;
    }
    Ok(())
}

/// `/etc/hosts` with localhost entries and `127.0.1.1 <hostname>` unless the name already resolves.
fn with_hostname_entry(existing: &str, hostname: &str) -> String {
    let mut out = if existing.trim().is_empty() {
        "127.0.0.1\tlocalhost\n::1\t\tlocalhost ip6-localhost ip6-loopback\n".to_string()
    } else {
        existing.to_string()
    };
    let known = out.lines().any(|l| {
        let l = l.split('#').next().unwrap_or("");
        l.split_whitespace().skip(1).any(|n| n == hostname)
    });
    if !known && !hostname.is_empty() {
        if !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&format!("127.0.1.1\t{}\n", hostname));
    }
    out
}

fn write_declarative_etc(
    rootfs: &Path,
    spec: &SystemSpec,
    gen_id: u64,
    kernel_ver: Option<&str>,
    apps: &[IsolatedAppRecord],
    service_names: &[String],
) -> Result<(), String> {
    fsx::write(rootfs.join("etc/hostname"), format!("{}\n", spec.hostname))
        .map_err(|e| format!("write /etc/hostname: {}", e))?;
    // The hostname must resolve (sudo, hostname -f): Debian's installer adds `127.0.1.1 <host>`
    let hosts_path = rootfs.join("etc/hosts");
    let hosts = with_hostname_entry(
        &fs::read_to_string(&hosts_path).unwrap_or_default(),
        &spec.hostname,
    );
    fsx::write(&hosts_path, hosts).map_err(|e| format!("write /etc/hosts: {}", e))?;

    let os_release = format!(
        "NAME=\"GraftOS\"\n\
         ID=graftos\n\
         ID_LIKE=debian\n\
         PRETTY_NAME=\"GraftOS (Rootstock: {})\"\n\
         VERSION_ID=\"0.4-gen{}\"\n\
         HOME_URL=\"https://github.com/graft-os\"\n",
        spec.base.domain, gen_id
    );
    fsx::write(rootfs.join("etc/os-release"), os_release)
        .map_err(|e| format!("write /etc/os-release: {}", e))?;

    let mut gen_txt = format!(
        "  Generation : #{}\n  Init       : {}\n  Rootstock  : {}\n  Kernel     : {}\n",
        gen_id,
        spec.init,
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
    fsx::write(rootfs.join("etc/graft/generation.txt"), gen_txt)
        .map_err(|e| format!("write generation.txt: {}", e))?;

    if !spec.vars.is_empty() {
        let mut prof = String::new();
        for (k, v) in &spec.vars {
            prof.push_str(&format!("export {}='{}'\n", k, v.replace('\'', "'\\''")));
        }
        fsx::write(rootfs.join("etc/profile.d/00-graft-vars.sh"), prof)
            .map_err(|e| format!("write graft-vars.sh: {}", e))?;
    }

    for (path_str, content) in &spec.files {
        let rel = path_str.trim_start_matches('/');
        if !is_safe_relative_path(rel) {
            return Err(format!("invalid declarative file path '{}'", path_str));
        }
        let target = rootfs.join(rel);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("mkdir {}: {}", parent.display(), e))?;
        }
        fsx::write(&target, content)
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

    fsx::write(&init_path, script).map_err(|e| format!("write /init: {}", e))?;
    let _ = fs::set_permissions(&init_path, fs::Permissions::from_mode(0o755));
    Ok(())
}

pub(crate) fn copy_rootfs_into_staging(src: &Path, dst: &Path) -> Result<(), String> {
    copy_into_root(src, dst, dst)
}

/// Hardlink-copies `src` into `dst` (inside staging root `root`). Directories landing on a
/// symlink (usrmerge `bin -> usr/bin`, `lib64 -> /usr/lib64`) are merged into the link target
/// resolved *inside* `root`, never on the host.
fn copy_into_root(src: &Path, dst: &Path, root: &Path) -> Result<(), String> {
    fs::create_dir_all(dst).map_err(|e| format!("mkdir {}: {}", dst.display(), e))?;
    for entry_res in fs::read_dir(src).map_err(|e| format!("read_dir {}: {}", src.display(), e))? {
        let entry = entry_res.map_err(|e| format!("dir entry: {}", e))?;
        let fname = entry.file_name();
        if graft::store::is_graft_metadata_name(&fname) {
            continue;
        }
        let s = entry.path();
        let d = dst.join(&fname);
        let meta = fs::symlink_metadata(&s)
            .map_err(|e| format!("lstat {}: {}", s.display(), e))?;
        let ft = meta.file_type();
        let dmeta = d.symlink_metadata().ok();
        if ft.is_symlink() {
            let target = fs::read_link(&s).map_err(|e| format!("read_link: {}", e))?;
            if dmeta.as_ref().map(|m| m.file_type().is_dir()).unwrap_or(false) {
                continue;
            }
            if dmeta.is_some() {
                let _ = fs::remove_file(&d);
            }
            let _ = symlink(&target, &d);
        } else if ft.is_dir() {
            let real = if dmeta.as_ref().map(|m| m.file_type().is_symlink()).unwrap_or(false) {
                graft::store::resolve_dir_in_root(root, &d)
            } else {
                d.clone()
            };
            if !real.starts_with(root) {
                continue;
            }
            copy_into_root(&s, &real, root)?;
        } else if ft.is_file() {
            if dmeta.is_some() {
                let _ = fs::remove_file(&d);
            }
            if fs::hard_link(&s, &d).is_err() {
                fs::copy(&s, &d).map_err(|e| format!("copy {}: {}", s.display(), e))?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use graft::lang::types::AbiDomain;

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "graft-os-image-{}-{}-{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn declarative_paths_reject_traversal_but_allow_dots_in_names() {
        assert!(is_safe_relative_path("etc/foo.d/a..b.conf"));
        assert!(!is_safe_relative_path(""));
        assert!(!is_safe_relative_path("etc/../../root/.ssh"));
        assert!(!is_safe_relative_path("./etc/x"));
    }

    #[test]
    fn exec_lines_point_at_exposed_shims_only() {
        let src = "[Desktop Entry]\nExec=/opt/app/bin/sway --debug\nTryExec=sway\nExecStart=/usr/bin/other\nName=Sway\n";
        let out = rewrite_exec_lines(src, &["sway".to_string()]);
        assert!(out.contains("Exec=/usr/local/bin/sway --debug\n"));
        assert!(out.contains("TryExec=/usr/local/bin/sway\n"));
        assert!(out.contains("ExecStart=/usr/bin/other\n"), "unexposed binaries untouched");
        assert!(out.contains("Name=Sway\n"));
    }

    #[test]
    fn in_os_shims_delegate_to_unified_launcher_with_ssl_and_no_xdg_leak() {
        let root = tmpdir("in-os-shims");
        let os_rootfs = root.join("os");
        let embedded = os_rootfs.join("graft/apps/abc123");
        fs::create_dir_all(embedded.join("usr/bin")).unwrap();
        fs::create_dir_all(embedded.join("lib")).unwrap();
        fs::create_dir_all(embedded.join("etc/ssl/certs")).unwrap();
        let mut fake_dyn = vec![0u8; 128];
        fake_dyn[0..4].copy_from_slice(b"\x7fELF");
        fake_dyn[4] = 2;
        fake_dyn[5] = 1;
        fake_dyn[32..40].copy_from_slice(&64u64.to_le_bytes());
        fake_dyn[54..56].copy_from_slice(&56u16.to_le_bytes());
        fake_dyn[56..58].copy_from_slice(&1u16.to_le_bytes());
        fake_dyn[64..68].copy_from_slice(&3u32.to_le_bytes());
        let mut fake_loader = fake_dyn.clone();
        fake_loader[64..68].copy_from_slice(&1u32.to_le_bytes());
        fs::write(embedded.join("lib/ld-musl-x86_64.so.1"), &fake_loader).unwrap();
        fs::write(embedded.join("usr/bin/curl"), &fake_dyn).unwrap();
        fs::write(embedded.join("etc/ssl/certs/ca-certificates.crt"), b"CA").unwrap();

        let exposed =
            install_in_os_shims(&os_rootfs, &embedded, "abc123", Some(&["curl".to_string()]))
                .unwrap();
        assert_eq!(exposed, vec!["curl"]);

        let shim = fs::read_to_string(os_rootfs.join("usr/local/bin/curl")).unwrap();
        assert!(shim.contains("SSL_CERT_FILE=\"$R/etc/ssl/certs/ca-certificates.crt\""), "{}", shim);
        assert!(shim.contains("R='/graft/apps/abc123'"), "{}", shim);
        assert!(!shim.contains("XDG_DATA_DIRS"), "Loader shim must not leak XDG_DATA_DIRS: {}", shim);

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn hosts_file_resolves_the_hostname() {
        let netbase = "127.0.0.1\tlocalhost\n::1\tlocalhost ip6-localhost ip6-loopback\n";
        let h = with_hostname_entry(netbase, "graftos");
        assert!(h.starts_with(netbase));
        assert!(h.ends_with("127.0.1.1\tgraftos\n"));
        // idempotent, and a hostname already mapped (e.g. via declared files) is left alone
        assert_eq!(with_hostname_entry(&h, "graftos"), h);
        let custom = "10.0.0.5 graftos.lan graftos\n";
        assert_eq!(with_hostname_entry(custom, "graftos"), custom);
        assert!(with_hostname_entry("", "box").ends_with("ip6-loopback\n127.0.1.1\tbox\n"));
    }

    #[test]
    fn group_gid_lookup_reads_etc_group() {
        let root = tmpdir("group");
        fs::create_dir_all(root.join("etc")).unwrap();
        fs::write(root.join("etc/group"), "root:x:0:\nvideo:x:44:alice\n").unwrap();
        assert_eq!(lookup_group_gid(&root, "video"), Some(44));
        assert_eq!(lookup_group_gid(&root, "audio"), None);
        let _ = fs::remove_dir_all(root);
    }

    fn meta(name: &str, version: &str, depends: &[&str]) -> PackageMeta {
        PackageMeta {
            name: name.into(),
            version: version.into(),
            arch: "amd64".into(),
            description: String::new(),
            license: String::new(),
            size: 0,
            installed_size: 0,
            upstream_checksum: String::new(),
            download_url: String::new(),
            depends: depends.iter().map(|d| d.to_string()).collect(),
            recommends: Vec::new(),
            provides: Vec::new(),
            provider_priority: 0,
            conflicts: Vec::new(),
            essential: false,
            source: None,
            source_version: None,
        }
    }

    #[test]
    fn kernel_metapackage_resolves_to_real_image() {
        let domain = AbiDomain {
            provider: "debian".into(),
            release: "trixie".into(),
            arch: "x86_64".into(),
            repos: Default::default(),
        };
        let mut idx = RegistryIndex::new(domain.clone());
        idx.insert(meta("linux-image-amd64", "6.12.1", &["linux-image-6.12.1-amd64=6.12.1"]));
        idx.insert(meta("linux-image-6.12.1-amd64", "6.12.1", &["kmod"]));
        let kref = PkgRef {
            domain: domain.clone(),
            name: "linux-image-amd64".into(),
            version_req: None,
        };
        assert_eq!(resolve_kernel_meta(&idx, &kref).unwrap().name, "linux-image-6.12.1-amd64");
        let missing = PkgRef {
            domain,
            name: "linux-image-nope".into(),
            version_req: None,
        };
        assert!(resolve_kernel_meta(&idx, &missing).is_err());
    }

    #[test]
    fn copy_into_root_merges_through_usrmerge_symlinks_inside_root() {
        let base = tmpdir("copy");
        let dst = base.join("root");
        fs::create_dir_all(dst.join("usr/bin")).unwrap();
        symlink("usr/bin", dst.join("bin")).unwrap();
        // A hostile absolute symlink must resolve inside the staging root, never on the host.
        symlink("/etc", dst.join("etc-link")).unwrap();

        let src = base.join("pkg");
        fs::create_dir_all(src.join("bin")).unwrap();
        fs::write(src.join("bin/tool"), "#!/bin/sh\n").unwrap();
        fs::create_dir_all(src.join("etc-link")).unwrap();
        fs::write(src.join("etc-link/evil"), "x").unwrap();
        symlink("tool", src.join("bin/tool-alias")).unwrap();

        copy_rootfs_into_staging(&src, &dst).unwrap();
        assert!(dst.join("usr/bin/tool").is_file(), "merged into usr/bin");
        assert!(dst.join("bin").symlink_metadata().unwrap().file_type().is_symlink());
        assert_eq!(fs::read_link(dst.join("usr/bin/tool-alias")).unwrap(), PathBuf::from("tool"));
        assert!(!Path::new("/etc/evil").exists());
        assert!(dst.join("etc/evil").is_file(), "absolute link target re-rooted");
        let _ = fs::remove_dir_all(base);
    }
}
