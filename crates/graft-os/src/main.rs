mod adopt;
mod cpio;
mod crypt;
mod deploy;
mod fsx;
mod activate;
mod kmod;
mod generations;
mod image;
mod iso;
mod live;
mod services;
mod systemd;
mod validate;

use clap::{Parser, Subcommand, ValueEnum};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum CheckFormat {
    Human,
    Github,
}
use deploy::DeployOptions;
use generations::{render_diff, GenerationStore};
use graft::lang;
use graft::lang::eval::{SystemSpec, Value};
use graft::store::Store;
use image::BuildSystemOptions;
use iso::Bootloader;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

#[derive(Parser)]
#[command(
    name = "graft-os",
    version,
    about = "Declarative immutable Linux distribution builder powered by graft (Debian Trixie Rootstock + isolated cross-distro apps)"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum AdoptAction {
    /// Render the system file's managed state and reconcile the host with it
    Apply {
        /// System file (defaults to ./system.graft)
        file: Option<PathBuf>,
        #[arg(long)]
        target: Option<String>,
        /// Root to manage (default `/`, the running system; another directory only stages files)
        #[arg(long, default_value = "/")]
        root: PathBuf,
        /// Show what would change without changing anything
        #[arg(long)]
        dry_run: bool,
        /// Install missing Rootstock (`base`) packages with the host's apt
        #[arg(long)]
        apt: bool,
        /// Overwrite managed files that were edited outside graft-os
        #[arg(long)]
        force: bool,
        /// Restart services whose unit changed
        #[arg(long)]
        restart: bool,
        #[arg(long)]
        refresh: bool,
    },
    /// Show the adopted generation and any drift of managed files
    Status {
        #[arg(long, default_value = "/")]
        root: PathBuf,
    },
    /// Re-apply an earlier adopted generation (default: the previous one)
    Rollback {
        id: Option<u64>,
        #[arg(long, default_value = "/")]
        root: PathBuf,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        force: bool,
    },
    /// Delete undeclared app trees and old adopted generations (keeps the newest `--keep`)
    Gc {
        #[arg(long, default_value = "3")]
        keep: usize,
        #[arg(long, default_value = "/")]
        root: PathBuf,
        #[arg(long)]
        dry_run: bool,
    },
    /// Stop managing the host: remove managed files and restore the originals
    Release {
        #[arg(long, default_value = "/")]
        root: PathBuf,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        force: bool,
    },
}

#[derive(Subcommand)]
enum Commands {
    /// Statically type-check a system.graft definition (catches ABI domain mismatches before building!)
    Check {
        #[arg(required = true)]
        files: Vec<PathBuf>,
        /// Output format: human (default) or github (Actions `::error` annotations)
        #[arg(long, value_enum, default_value = "human")]
        format: CheckFormat,
    },
    /// Format system .graft files in place (comment-preserving, AST-verified graft fmt)
    Fmt {
        files: Vec<PathBuf>,
        /// Do not write; exit non-zero if any file is not formatted
        #[arg(long)]
        check: bool,
        /// Show a unified diff of what would change (implies --check)
        #[arg(long)]
        diff: bool,
    },
    /// Resolve every environment of a system without downloading packages (dry run):
    /// prints package counts, download size and any solver errors
    Plan {
        file: PathBuf,
        #[arg(short, long)]
        target: Option<String>,
        #[arg(long)]
        refresh: bool,
    },
    /// Build a new immutable OS generation (vmlinuz + reproducible initramfs.cpio.gz)
    Build {
        file: PathBuf,
        /// Target System binding name (defaults to `default` or first System)
        #[arg(short, long)]
        target: Option<String>,
        /// Optional static Rust `graft-init` binary to embed as PID 1 (/init)
        #[arg(long)]
        init_bin: Option<PathBuf>,
        /// Optional `graft-exec` binary to embed for `sandbox(...)` apps (/graft/bin/graft-exec)
        #[arg(long)]
        exec_bin: Option<PathBuf>,
        /// Force refresh of cached upstream registry indices
        #[arg(long)]
        refresh: bool,
        /// Skip downloading the Linux kernel image (useful for fast rootfs/initramfs iteration)
        #[arg(long)]
        skip_kernel: bool,
        /// Replay the exact packages of a lockfile (e.g. ~/.graft-os/generations/<N>/graft.lock)
        #[arg(long)]
        lock: Option<PathBuf>,
    },
    /// Build a new OS generation and atomically switch `current` to it
    Switch {
        file: PathBuf,
        #[arg(short, long)]
        target: Option<String>,
        #[arg(long)]
        init_bin: Option<PathBuf>,
        #[arg(long)]
        exec_bin: Option<PathBuf>,
        #[arg(long)]
        refresh: bool,
        #[arg(long)]
        skip_kernel: bool,
        /// Replay the exact packages of a lockfile (e.g. ~/.graft-os/generations/<N>/graft.lock)
        #[arg(long)]
        lock: Option<PathBuf>,
    },
    /// List all built OS generations
    Generations {
        /// Machine-readable output (id, current, host, rootstock, kernel, counts, created)
        #[arg(long)]
        json: bool,
    },
    /// Atomically roll back to the previous (or specified) generation
    Rollback {
        /// Optional generation ID to roll back to
        id: Option<u64>,
        /// Also make the rolled-back generation the systemd-boot default on this ESP
        /// (requires that generation to have been deployed there)
        #[arg(long)]
        esp: Option<PathBuf>,
    },
    /// Show package, kernel, and isolated-app differences between two generations
    ///
    /// With no IDs, compares the generation before the current one with the current one;
    /// with one ID, compares it with the current one.
    Diff { from: Option<u64>, to: Option<u64> },
    /// Inspect manifest details of a generation (defaults to current)
    Inspect { id: Option<u64> },
    /// Build a bootable UEFI ISO9660 image (pure Rust, zero xorriso/grub-mkrescue required!)
    Iso {
        /// Optional generation ID to boot by default (defaults to current)
        #[arg(long)]
        gen: Option<u64>,
        /// Bootloader mode: `grub` (Debian Trixie UEFI GRUB with multi-generation menu) or `efi-stub` (direct Linux UEFI Stub)
        #[arg(long, default_value = "grub")]
        bootloader: String,
        /// Output .iso file path
        #[arg(short, long, default_value = "graftos.iso")]
        output: PathBuf,
    },
    /// Build a hybrid live + installer ISO (CD/DVD or `dd` to USB): boots the generation from
    /// the medium (squashfs + tmpfs overlay) and installs it to a disk with `graft-install`
    LiveIso {
        /// System file to build first (a new generation; `current` is not switched). Without
        /// it, the generation from --gen (or the current one) is packed.
        file: Option<PathBuf>,
        /// Target System binding name in FILE (defaults to `default` or first System)
        #[arg(long)]
        target: Option<String>,
        /// Existing generation to pack instead of building FILE
        #[arg(long, conflicts_with = "file")]
        gen: Option<u64>,
        /// Output .iso file path
        #[arg(short, long, default_value = "graftos-live.iso")]
        output: PathBuf,
        /// Log this user in automatically in the live session (console + serial)
        #[arg(long)]
        autologin: Option<String>,
        /// Extra kernel parameter for the live boot entries (repeatable)
        #[arg(long = "kernel-param")]
        kernel_params: Vec<String>,
        /// Force refresh of cached upstream registry indices (when building FILE)
        #[arg(long)]
        refresh: bool,
        /// Replay the exact packages of a lockfile (when building FILE)
        #[arg(long)]
        lock: Option<PathBuf>,
    },
    /// Boot a generation in QEMU (or print the exact QEMU command if qemu-system-x86_64 isn't installed)
    Qemu {
        /// Optional generation ID (defaults to current)
        id: Option<u64>,
        /// RAM in MB for QEMU
        #[arg(long, default_value = "512")]
        memory: u32,
        /// Print the QEMU command instead of executing it
        #[arg(long)]
        dry_run: bool,
    },
    /// Deploy a built OS generation onto a real disk / Btrfs subvolume and register a systemd-boot entry
    Deploy {
        /// Generation ID to deploy (defaults to current)
        #[arg(long)]
        gen: Option<u64>,
        /// Target root mountpoint (e.g. /mnt/graft-root)
        #[arg(long)]
        root: PathBuf,
        /// EFI System Partition mountpoint (e.g. /boot)
        #[arg(long, default_value = "/boot")]
        esp: PathBuf,
        /// Optional Btrfs subvolume name (e.g. @graft-gen-1)
        #[arg(long)]
        subvol: Option<String>,
        /// Print the systemd-boot entry and plan without modifying disk or /boot
        #[arg(long)]
        dry_run: bool,
        /// Allow deploying into a non-empty root: files not part of this generation are pruned
        /// (state dirs /home /var /root /srv /mnt /media and other mountpoints are never touched)
        #[arg(long)]
        replace: bool,
        /// Make this generation the default systemd-boot entry (`default` in loader.conf)
        #[arg(long)]
        set_default: bool,
    },
    /// Report known vulnerabilities in a generation's locked packages (default: current)
    Audit {
        id: Option<u64>,
        /// Hide findings below this severity (unknown, negligible, low, medium, high, critical)
        #[arg(long, default_value = "low")]
        min_severity: String,
        /// Exit 1 when a fixable finding at or above this severity exists (`none` never fails)
        #[arg(long, default_value = "high")]
        fail_on: String,
        /// Let `--fail-on` also count vulnerabilities without a fix
        #[arg(long)]
        strict: bool,
        /// Only list vulnerabilities that already have a fixed version
        #[arg(long)]
        fixable: bool,
        #[arg(long)]
        refresh: bool,
        #[arg(long)]
        json: bool,
    },
    /// Manage an existing Debian/Ubuntu (or any systemd) install from a system file without
    /// replacing it: files, services, users, isolated apps; with generations and rollback
    Adopt {
        #[command(subcommand)]
        action: AdoptAction,
    },
    /// Garbage-collect old GraftOS generations while keeping the active + latest N generations
    Gc {
        /// Number of recent generations to retain
        #[arg(long, default_value = "3")]
        keep: usize,
        /// Preview which generations would be deleted without removing anything
        #[arg(long)]
        dry_run: bool,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match dispatch(cli) {
        Ok(code) => code,
        Err(msg) => {
            eprintln!("error: {}", msg);
            ExitCode::FAILURE
        }
    }
}

fn dispatch(cli: Cli) -> Result<ExitCode, String> {
    match cli.command {
        Commands::Check { files, format } => {
            let mut failed = 0;
            for file in &files {
                if let Err(e) = check_file(file, format) {
                    eprintln!("error: {}", e);
                    failed += 1;
                }
            }
            if failed > 0 {
                return Err(format!("{} of {} file(s) failed", failed, files.len()));
            }
            Ok(ExitCode::SUCCESS)
        }
        Commands::Fmt { files, check, diff } => {
            let check = check || diff;
            let mut unformatted = 0usize;
            let mut errors = 0usize;
            for file in &files {
                let src = read_source(file)?;
                let filename = file.display().to_string();
                let formatted = match lang::fmt::format_source(&src) {
                    Ok(f) => f,
                    Err(d) => {
                        errors += 1;
                        eprintln!("{}", d.render(&filename, &src));
                        continue;
                    }
                };
                if formatted == src {
                    continue;
                }
                unformatted += 1;
                if diff {
                    print!("{}", lang::fmt::unified_diff(&src, &formatted, &filename));
                } else if check {
                    println!("would reformat {}", filename);
                } else {
                    fs::write(file, &formatted)
                        .map_err(|e| format!("failed writing {}: {}", filename, e))?;
                    println!("formatted {}", filename);
                }
            }
            Ok(if errors > 0 || (check && unformatted > 0) {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            })
        }
        Commands::Plan {
            file,
            target,
            refresh,
        } => {
            let spec = eval_system(&file, target.as_deref())?;
            let cas = Store::open(Store::default_root())?;
            let mut envs: Vec<(String, &graft::lang::eval::EnvSpec)> =
                vec![("rootstock".to_string(), &spec.base)];
            if let Some(ref fw) = spec.firmware {
                envs.push(("firmware".to_string(), fw));
            }
            for (i, a) in spec.apps.iter().enumerate() {
                envs.push((
                    format!("app-{}-{}", i, a.primary_pkg.clone().unwrap_or_default()),
                    &a.env,
                ));
            }
            for b in &spec.builds {
                if let Some(ref tc) = b.toolchain {
                    envs.push((format!("build-tc-{}", b.name), tc));
                }
            }
            let mut indices = std::collections::BTreeMap::new();
            let mut failed = false;
            let mut total_bytes = 0u64;
            let mut planned_rootstock: Option<std::collections::BTreeMap<String, String>> = None;
            for (key, env) in envs {
                let dkey = env.domain.to_string();
                if !indices.contains_key(&dkey) {
                    indices.insert(
                        dkey.clone(),
                        graft::registry::load_registry_index(&env.domain, &cas.root, refresh)?,
                    );
                }
                let mut names: Vec<String> = env.packages.iter().map(|p| p.name.clone()).collect();
                if key == "rootstock" && matches!(env.domain.provider.as_str(), "debian" | "ubuntu") {
                    for e in indices[&dkey].essential_packages() {
                        if !names.contains(&e) {
                            names.push(e);
                        }
                    }
                }
                match graft::registry::solver::resolve(&indices[&dkey], &names) {
                    Ok(g) => {
                        let bytes: u64 = g.packages.iter().map(|p| p.size).sum();
                        total_bytes += bytes;
                        if key == "rootstock" {
                            planned_rootstock = Some(
                                g.packages
                                    .iter()
                                    .map(|p| (p.name.clone(), p.version.clone()))
                                    .collect(),
                            );
                        }
                        println!(
                            "  {:<28} {:<22} {:>4} pkgs  {:>8.1} MB",
                            key,
                            dkey,
                            g.packages.len(),
                            bytes as f64 / 1048576.0
                        );
                    }
                    Err(e) => {
                        failed = true;
                        println!("  {:<28} {:<22} ERROR: {}", key, dkey, e);
                    }
                }
            }
            println!("  total download (upper bound): {:.1} MB", total_bytes as f64 / 1048576.0);
            if let Some(planned) = planned_rootstock {
                print_plan_vs_current(&spec, &planned);
            }
            Ok(if failed { ExitCode::FAILURE } else { ExitCode::SUCCESS })
        }
        Commands::Build {
            file,
            target,
            init_bin,
            exec_bin,
            refresh,
            skip_kernel,
            lock,
        } => {
            let spec = eval_system(&file, target.as_deref())?;
            let cas = Store::open(Store::default_root())?;
            let gen_store = GenerationStore::open(GenerationStore::default_root())?;
            let built = image::build_system_generation(
                &spec,
                &cas,
                &gen_store,
                &BuildSystemOptions {
                    base_dir: file.parent().unwrap_or_else(|| Path::new(".")).to_path_buf(),
                    init_bin,
                    exec_bin,
                    refresh,
                    skip_kernel,
                    lock: load_lock(lock.as_deref())?,
                },
            )?;
            print_built_summary(&built, false);
            Ok(ExitCode::SUCCESS)
        }
        Commands::Audit {
            id,
            min_severity,
            fail_on,
            strict,
            fixable,
            refresh,
            json,
        } => {
            use graft::audit;
            let gen_store = GenerationStore::open(GenerationStore::default_root())?;
            let id = id
                .or_else(|| gen_store.current_id())
                .ok_or("no current generation (pass a generation id)")?;
            let lock = gen_store.gen_dir(id).join("graft.lock");
            let lf = graft::store::lockfile::Lockfile::load(&lock)?;
            let store = Store::open(Store::default_root())?;
            eprintln!("==> Auditing generation {} ({})", id, lock.display());
            let pkgs = audit::packages_from_lockfile(&lf, &store.root, refresh);
            let report = audit::audit(&pkgs, &store.root, refresh)?;
            let failing = audit::print_report(
                &report,
                &audit::ReportOptions {
                    min_severity: audit::parse_threshold("--min-severity", &min_severity)?
                        .unwrap_or(audit::Severity::Unknown),
                    fail_on: audit::parse_threshold("--fail-on", &fail_on)?,
                    strict,
                    fixable_only: fixable,
                    json,
                },
            )?;
            Ok(if failing { ExitCode::FAILURE } else { ExitCode::SUCCESS })
        }
        Commands::Adopt { action } => {
            let opts_for = |root: PathBuf, dry_run: bool, force: bool| adopt::AdoptOptions {
                root,
                base_dir: PathBuf::from("."),
                dry_run,
                apt: false,
                force,
                restart: false,
                refresh: false,
            };
            match action {
                AdoptAction::Apply {
                    file,
                    target,
                    root,
                    dry_run,
                    apt,
                    force,
                    restart,
                    refresh,
                } => {
                    let file = file.unwrap_or_else(|| PathBuf::from("system.graft"));
                    check_file(&file, CheckFormat::Human)?;
                    let spec = eval_system(&file, target.as_deref())?;
                    let opts = adopt::AdoptOptions {
                        root,
                        base_dir: file.parent().unwrap_or_else(|| Path::new(".")).to_path_buf(),
                        dry_run,
                        apt,
                        force,
                        restart,
                        refresh,
                    };
                    let source = fs::canonicalize(&file).unwrap_or(file).display().to_string();
                    adopt::adopt(&spec, &source, &opts)?;
                }
                AdoptAction::Status { root } => adopt::status(&root)?,
                AdoptAction::Rollback { id, root, dry_run, force } => {
                    adopt::rollback(&opts_for(root, dry_run, force), id)?
                }
                AdoptAction::Gc { keep, root, dry_run } => {
                    adopt::gc(&opts_for(root, dry_run, false), keep)?
                }
                AdoptAction::Release { root, dry_run, force } => {
                    adopt::release(&opts_for(root, dry_run, force))?
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Commands::Switch {
            file,
            target,
            init_bin,
            exec_bin,
            refresh,
            skip_kernel,
            lock,
        } => {
            let spec = eval_system(&file, target.as_deref())?;
            let cas = Store::open(Store::default_root())?;
            let gen_store = GenerationStore::open(GenerationStore::default_root())?;
            let built = image::build_system_generation(
                &spec,
                &cas,
                &gen_store,
                &BuildSystemOptions {
                    base_dir: file.parent().unwrap_or_else(|| Path::new(".")).to_path_buf(),
                    init_bin,
                    exec_bin,
                    refresh,
                    skip_kernel,
                    lock: load_lock(lock.as_deref())?,
                },
            )?;
            gen_store.switch_to(built.manifest.id)?;
            print_built_summary(&built, true);
            Ok(ExitCode::SUCCESS)
        }
        Commands::Generations { json } => {
            let gen_store = GenerationStore::open(GenerationStore::default_root())?;
            let cur = gen_store.current_id();
            let gens = gen_store.list()?;
            if json {
                let rows: Vec<serde_json::Value> = gens
                    .iter()
                    .map(|m| {
                        serde_json::json!({
                            "id": m.id,
                            "current": cur == Some(m.id),
                            "created_unix": m.created_unix,
                            "hostname": m.hostname,
                            "rootstock": m.rootstock_domain,
                            "init": m.init_mode,
                            "kernel": m.kernel_version,
                            "packages": m.base_packages.len(),
                            "isolated_apps": m.isolated_apps.len(),
                            "services": m.services,
                            "initramfs_sha256": m.initramfs_sha256,
                            "initramfs_bytes": m.initramfs_bytes,
                        })
                    })
                    .collect();
                println!(
                    "{}",
                    serde_json::to_string_pretty(&rows).map_err(|e| e.to_string())?
                );
                return Ok(ExitCode::SUCCESS);
            }
            if gens.is_empty() {
                println!("No GraftOS generations built yet. Run `graft-os switch systems/minimal-debian.graft`.");
                return Ok(ExitCode::SUCCESS);
            }
            for m in gens {
                let marker = if cur == Some(m.id) { "*" } else { " " };
                println!(
                    "{} #{:<3} host={:<18} rootstock={:<22} pkgs={:<3} apps={:<2} initramfs={:.2}MB [{}]",
                    marker,
                    m.id,
                    m.hostname,
                    m.rootstock_domain,
                    m.base_packages.len(),
                    m.isolated_apps.len(),
                    m.initramfs_bytes as f64 / (1024.0 * 1024.0),
                    generations::short_hash(&m.initramfs_sha256, 12),
                );
            }
            Ok(ExitCode::SUCCESS)
        }
        Commands::Rollback { id, esp } => {
            let gen_store = GenerationStore::open(GenerationStore::default_root())?;
            let new_id = gen_store.rollback(id)?;
            println!("Rolled back current GraftOS generation to #{}.", new_id);
            if let Some(esp) = esp {
                deploy::set_default_entry(&esp, new_id)?;
                println!(
                    "systemd-boot default -> graft-gen-{}.conf ({}/loader/loader.conf)",
                    new_id,
                    esp.display()
                );
            } else {
                println!("(Boot menu default unchanged; pass --esp /boot to also switch the next boot.)");
            }
            Ok(ExitCode::SUCCESS)
        }
        Commands::Diff { from, to } => {
            let gen_store = GenerationStore::open(GenerationStore::default_root())?;
            let current = gen_store.current_id();
            let to = match to.or(if from.is_some() { current } else { None }) {
                Some(t) => t,
                None => current.ok_or("no current generation; pass explicit generation IDs")?,
            };
            let from = match from {
                Some(f) => f,
                None => gen_store
                    .list()?
                    .iter()
                    .map(|m| m.id)
                    .filter(|&id| id < to)
                    .max()
                    .ok_or_else(|| format!("no generation older than #{} to diff against", to))?,
            };
            let ma = gen_store.load_manifest(from)?;
            let mb = gen_store.load_manifest(to)?;
            print!("{}", render_diff(&ma, &mb));
            Ok(ExitCode::SUCCESS)
        }
        Commands::Inspect { id } => {
            let gen_store = GenerationStore::open(GenerationStore::default_root())?;
            let target_id = id
                .or_else(|| gen_store.current_id())
                .ok_or("no current generation; pass an explicit generation ID")?;
            let manifest = gen_store.load_manifest(target_id)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&manifest).unwrap_or_default()
            );
            Ok(ExitCode::SUCCESS)
        }
        Commands::Iso {
            gen,
            bootloader,
            output,
        } => {
            let gen_store = GenerationStore::open(GenerationStore::default_root())?;
            let cas = Store::open(Store::default_root())?;
            let target_id = gen
                .or_else(|| gen_store.current_id())
                .ok_or("no current generation; run `graft-os switch` first")?;
            let bl = match bootloader.as_str() {
                "grub" => Bootloader::Grub,
                "efi-stub" | "efistub" => Bootloader::EfiStub,
                other => {
                    return Err(format!(
                        "unknown bootloader '{}' (expected 'grub' or 'efi-stub')",
                        other
                    ))
                }
            };
            let res = iso::build_bootable_iso(&gen_store, &cas, target_id, bl, &output)?;
            println!();
            println!(
                "CREATED Bootable UEFI ISO: {} ({:.2} MB)",
                res.iso_path.display(),
                res.iso_bytes as f64 / (1024.0 * 1024.0)
            );
            println!("  Bootloader  : {}", res.bootloader.label());
            println!("  Generations : {:?}", res.included_generations);
            println!("  SHA256      : {}", res.iso_sha256);
            println!("  Boot in QEMU (UEFI/OVMF):");
            println!(
                "    qemu-system-x86_64 -m 512M -bios /usr/share/OVMF/OVMF_CODE.fd -cdrom '{}' -nographic",
                res.iso_path.display()
            );
            Ok(ExitCode::SUCCESS)
        }
        Commands::LiveIso {
            file,
            target,
            gen,
            output,
            autologin,
            kernel_params,
            refresh,
            lock,
        } => {
            let gen_store = GenerationStore::open(GenerationStore::default_root())?;
            let cas = Store::open(Store::default_root())?;
            let gen_id = if let Some(file) = file {
                check_file(&file, CheckFormat::Human)?;
                let spec = eval_system(&file, target.as_deref())?;
                let built = image::build_system_generation(
                    &spec,
                    &cas,
                    &gen_store,
                    &BuildSystemOptions {
                        base_dir: file.parent().unwrap_or_else(|| Path::new(".")).to_path_buf(),
                        init_bin: None,
                        exec_bin: None,
                        refresh,
                        skip_kernel: false,
                        lock: load_lock(lock.as_deref())?,
                    },
                )?;
                print_built_summary(&built, false);
                built.manifest.id
            } else {
                gen.or_else(|| gen_store.current_id()).ok_or(
                    "no generation to pack: pass a system file (e.g. systems/live.graft) or --gen",
                )?
            };
            let res = live::build_live_iso(
                &gen_store,
                &cas,
                gen_id,
                &output,
                &live::LiveIsoOptions { autologin, kernel_params },
            )?;
            println!();
            println!(
                "CREATED GraftOS live + installer ISO: {} ({:.1} MB, rootfs squashfs {:.1} MB)",
                res.iso_path.display(),
                res.iso_bytes as f64 / 1048576.0,
                res.squashfs_bytes as f64 / 1048576.0
            );
            println!("  Generation : #{}", res.gen_id);
            println!("  SHA256     : {}", res.iso_sha256);
            println!("  Boot menu  : Live | Live (copy to RAM) | Install GraftOS to disk");
            println!("  USB stick  : sudo dd if='{}' of=/dev/sdX bs=4M conv=fsync status=progress", res.iso_path.display());
            println!("  Try in QEMU: tests/live-iso-test.sh --interactive '{}'", res.iso_path.display());
            Ok(ExitCode::SUCCESS)
        }
        Commands::Qemu {
            id,
            memory,
            dry_run,
        } => {
            let gen_store = GenerationStore::open(GenerationStore::default_root())?;
            let target_id = id
                .or_else(|| gen_store.current_id())
                .ok_or("no current generation; run `graft-os switch` first")?;
            let dir = gen_store.gen_dir(target_id);
            let kernel = dir.join("vmlinuz");
            let initrd = dir.join("initramfs.cpio.gz");
            if !kernel.exists() {
                return Err(format!(
                    "generation #{} does not contain a vmlinuz kernel (built with --skip-kernel?)",
                    target_id
                ));
            }
            if !initrd.exists() {
                return Err(format!("generation #{} missing initramfs.cpio.gz", target_id));
            }

            let args = vec![
                "-m".to_string(),
                format!("{}M", memory),
                "-kernel".to_string(),
                kernel.display().to_string(),
                "-initrd".to_string(),
                initrd.display().to_string(),
                "-nographic".to_string(),
                "-append".to_string(),
                "console=ttyS0 rdinit=/init".to_string(),
            ];

            let cmd_preview = format!(
                "qemu-system-x86_64 -m {}M -kernel '{}' -initrd '{}' -nographic -append 'console=ttyS0 rdinit=/init'",
                memory,
                kernel.display(),
                initrd.display()
            );
            if dry_run {
                println!("{}", cmd_preview);
                return Ok(ExitCode::SUCCESS);
            }

            match Command::new("qemu-system-x86_64").args(&args).status() {
                Ok(st) => Ok(ExitCode::from(st.code().unwrap_or(0) as u8)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    println!("qemu-system-x86_64 is not in PATH. Run with Nix or install QEMU:");
                    println!("  nix-shell -p qemu --run '{}'", cmd_preview);
                    Ok(ExitCode::SUCCESS)
                }
                Err(e) => Err(format!("failed launching qemu-system-x86_64: {}", e)),
            }
        }
        Commands::Deploy {
            gen,
            root,
            esp,
            subvol,
            dry_run,
            replace,
            set_default,
        } => {
            let gen_store = GenerationStore::open(GenerationStore::default_root())?;
            let target_id = gen
                .or_else(|| gen_store.current_id())
                .ok_or("no current generation; run `graft-os switch` first")?;
            let res = deploy::deploy_generation(
                &gen_store,
                &DeployOptions {
                    gen_id: target_id,
                    target_root: root,
                    esp_dir: esp,
                    subvol,
                    dry_run,
                    replace,
                    set_default,
                },
            )?;
            println!(
                "{} GraftOS Generation #{} -> {}",
                if res.dry_run { "[DRY-RUN] DEPLOY" } else { "DEPLOYED" },
                res.gen_id,
                res.target_root.display()
            );
            println!("  Boot entry  : {}", res.loader_entry_path.display());
            println!("  SUID modes  : {} restored", res.restored_special_modes);
            println!("  Ownership   : {} path(s) chowned", res.chowned);
            if res.pruned > 0 {
                println!("  Pruned      : {} stale path(s) from the previous deployment", res.pruned);
            }
            if res.default_set {
                println!("  Default     : graft-gen-{}.conf is now the boot default", res.gen_id);
            }
            println!("--- systemd-boot entry ---\n{}", res.loader_entry_content);
            Ok(ExitCode::SUCCESS)
        }
        Commands::Gc { keep, dry_run } => {
            let gen_store = GenerationStore::open(GenerationStore::default_root())?;
            let removed = gen_store.gc(keep, dry_run)?;
            if removed.is_empty() {
                println!("No old GraftOS generations to remove (keep={}).", keep);
            } else {
                println!(
                    "{} removed {} generation(s): {:?}",
                    if dry_run { "[DRY-RUN]" } else { "GC" },
                    removed.len(),
                    removed
                );
            }
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn load_lock(path: Option<&Path>) -> Result<Option<graft::store::lockfile::Lockfile>, String> {
    match path {
        Some(p) => Ok(Some(graft::store::lockfile::Lockfile::load(p)?)),
        None => Ok(None),
    }
}

fn read_source(file: &Path) -> Result<String, String> {
    fs::read_to_string(file).map_err(|e| format!("failed reading {}: {}", file.display(), e))
}

fn eval_system(file: &Path, target: Option<&str>) -> Result<SystemSpec, String> {
    let src = read_source(file)?;
    let filename = file.display().to_string();
    let (_, output) =
        lang::check_and_eval_file(&src, file).map_err(|d| d.render(&filename, &src))?;

    let val = if let Some(name) = target {
        output
            .bindings
            .get(name)
            .cloned()
            .ok_or_else(|| format!("binding '{}' not found in {}", name, filename))?
    } else if let Some(v) = output.bindings.get("default") {
        v.clone()
    } else {
        output
            .bindings
            .values()
            .find(|v| matches!(v, Value::System(_)))
            .cloned()
            .ok_or_else(|| format!("no `system {{ ... }}` binding found in {}", filename))?
    };

    let spec = match val {
        Value::System(spec) => spec,
        other => return Err(format!("expected System, found {}", other)),
    };
    let binding = target.map(str::to_string).unwrap_or_else(|| {
        output
            .bindings
            .iter()
            .find(|(k, v)| k.as_str() == "default" || matches!(v, Value::System(_)))
            .map(|(k, _)| k.clone())
            .unwrap_or_else(|| "default".to_string())
    });
    let report = validate::validate_system(&spec);
    for line in render_report(&binding, &report, &filename, &src, false) {
        eprintln!("{}", line);
    }
    if !report.is_ok() {
        return Err(format!(
            "{} system validation error(s) in {} (nothing was downloaded)",
            report.errors.len(),
            filename
        ));
    }
    Ok(spec)
}

/// Compares a planned Rootstock closure with the current generation (like `nvd diff`).
fn print_plan_vs_current(spec: &SystemSpec, planned: &std::collections::BTreeMap<String, String>) {
    let Ok(store) = GenerationStore::open(GenerationStore::default_root()) else {
        return;
    };
    let Some(cur) = store.current_id().and_then(|id| store.load_manifest(id).ok()) else {
        println!("  (no current generation to compare against)");
        return;
    };
    println!();
    println!("Changes vs current generation #{} ({}):", cur.id, cur.hostname);
    let mut any = false;
    if cur.hostname != spec.hostname {
        println!("  hostname : {} -> {}", cur.hostname, spec.hostname);
        any = true;
    }
    if cur.rootstock_domain != spec.base.domain.to_string() {
        println!("  rootstock: {} -> {}", cur.rootstock_domain, spec.base.domain);
        any = true;
    }
    if cur.init_mode != spec.init {
        println!("  init     : {} -> {}", cur.init_mode, spec.init);
        any = true;
    }
    let pkgs = generations::render_package_changes("rootstock packages", &cur.base_packages, planned);
    if !pkgs.is_empty() {
        print!("{}", pkgs);
        any = true;
    }
    if !any {
        println!("  rootstock packages unchanged");
    }
}

/// Type-checks, evaluates and validates one system file.
fn check_file(file: &Path, format: CheckFormat) -> Result<(), String> {
    let src = read_source(file)?;
    let filename = file.display().to_string();
    let github = format == CheckFormat::Github;
    match lang::check_all_file(&src, file) {
        Ok(types) => {
            if !github {
                println!("OK: {} passed static GraftOS type check.", filename);
                for (k, t) in types {
                    println!("  {} : {}", k, t);
                }
            }
            // Evaluate every `system { ... }` binding and validate it offline.
            let (_, output) = match lang::check_and_eval_file(&src, file) {
                Ok(o) => o,
                Err(d) if github => {
                    println!("{}", d.to_github_annotation(&filename, &src));
                    return Err(format!("evaluation failed in {}", filename));
                }
                Err(d) => return Err(d.render(&filename, &src)),
            };
            let mut errors = 0;
            for (name, v) in &output.bindings {
                if let Value::System(spec) = v {
                    let report = validate::validate_system(spec);
                    if github || !report.is_ok() || !report.warnings.is_empty() {
                        for line in render_report(name, &report, &filename, &src, github) {
                            if github {
                                println!("{}", line);
                            } else {
                                eprintln!("{}", line);
                            }
                        }
                    } else {
                        println!("OK: system `{}` passed offline validation.", name);
                    }
                    errors += report.errors.len();
                }
            }
            if errors > 0 {
                return Err(format!("{} system validation error(s) in {}", errors, filename));
            }
            Ok(())
        }
        Err(diags) => {
            for d in &diags {
                if github {
                    println!("{}", d.to_github_annotation(&filename, &src));
                } else {
                    eprintln!("{}", d.render(&filename, &src));
                }
            }
            Err(format!("{} error(s) in {}", diags.len(), filename))
        }
    }
}

/// Renders validation findings pointing at the offending key (`let <system> = system {
/// ... services = { dns = ...`) with source excerpts, or as GitHub annotations.
fn render_report(
    system: &str,
    report: &validate::Report,
    filename: &str,
    src: &str,
    github: bool,
) -> Vec<String> {
    use graft::lang::span::{Diagnostic, DiagnosticKind};
    let mut out = Vec::new();
    let issues = report
        .errors
        .iter()
        .map(|i| (true, i))
        .chain(report.warnings.iter().map(|i| (false, i)));
    for (is_error, issue) in issues {
        let mut path: Vec<&str> = vec![system];
        path.extend(issue.path.iter().map(String::as_str));
        let message = format!("system `{}`: {}", system, issue.message);
        let line = match lang::find_field_definition(src, &path) {
            Some(span) => {
                let d = Diagnostic::new(DiagnosticKind::ValidationError, message, span);
                if github {
                    d.to_github_annotation(filename, src)
                } else {
                    d.render(filename, src).trim_end().to_string()
                }
            }
            None if github => format!(
                "::error file={},title=graft-os validation error::{}",
                filename,
                message.replace('%', "%25").replace('\n', "%0A")
            ),
            None => format!("error[validation error]: {}\n  --> {}", message, filename),
        };
        out.push(if is_error {
            line
        } else if github {
            line.replacen("::error", "::warning", 1)
        } else {
            line.replacen("error[", "warning[", 1)
        });
    }
    out
}

fn print_built_summary(built: &image::BuiltGeneration, switched: bool) {
    let m = &built.manifest;
    println!();
    println!(
        "{} GraftOS Generation #{} ({})",
        if switched { "SWITCHED ->" } else { "BUILT" },
        m.id,
        m.hostname
    );
    println!("  Directory  : {}", built.gen_dir.display());
    println!(
        "  Init Mode  : {} ({})",
        m.init_mode,
        if m.disk_rootfs { "disk rootfs + stage1 switch_root initrd" } else { "RAM initramfs" }
    );
    println!("  Rootstock  : {} ({} packages)", m.rootstock_domain, m.base_packages.len());
    if let Some(ref rf) = built.rootfs_path {
        println!("  Disk RootFS: {}", rf.display());
    }
    if let Some(ref kv) = m.kernel_version {
        println!(
            "  Kernel     : {} ({}) -> {}",
            m.kernel_package.as_deref().unwrap_or("kernel"),
            kv,
            built
                .vmlinuz_path
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_default()
        );
    }
    println!(
        "  Initrd     : {} ({:.2} MB, {} entries, sha256:{})",
        built.initramfs_path.display(),
        m.initramfs_bytes as f64 / (1024.0 * 1024.0),
        m.initramfs_entries,
        generations::short_hash(&m.initramfs_sha256, 16)
    );
    if !m.builds.is_empty() {
        println!("  Builds     : {:?}", m.builds);
    }
    if !m.users.is_empty() {
        println!("  Users      : {:?}", m.users);
    }
    if !m.enable_units.is_empty() {
        println!("  Systemd    : {:?}", m.enable_units);
    }
    if !m.isolated_apps.is_empty() {
        for app in &m.isolated_apps {
            println!(
                "  Isolated   : {}:{} -> /usr/local/bin/{:?}",
                app.domain, app.primary_pkg, app.exposed_bins
            );
        }
    }
    if !m.services.is_empty() {
        println!("  Services   : {:?}", m.services);
    }
}
