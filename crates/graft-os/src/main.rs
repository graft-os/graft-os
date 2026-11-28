mod cpio;
mod deploy;
mod generations;
mod image;
mod iso;
mod services;
mod systemd;

use clap::{Parser, Subcommand};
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
enum Commands {
    /// Statically type-check a system.graft definition (catches ABI domain mismatches before building!)
    Check { file: PathBuf },
    /// Build a new immutable OS generation (vmlinuz + reproducible initramfs.cpio.gz)
    Build {
        file: PathBuf,
        /// Target System binding name (defaults to `default` or first System)
        #[arg(short, long)]
        target: Option<String>,
        /// Optional static Rust `graft-init` binary to embed as PID 1 (/init)
        #[arg(long)]
        init_bin: Option<PathBuf>,
        /// Force refresh of cached upstream registry indices
        #[arg(long)]
        refresh: bool,
        /// Skip downloading the Linux kernel image (useful for fast rootfs/initramfs iteration)
        #[arg(long)]
        skip_kernel: bool,
    },
    /// Build a new OS generation and atomically switch `current` to it
    Switch {
        file: PathBuf,
        #[arg(short, long)]
        target: Option<String>,
        #[arg(long)]
        init_bin: Option<PathBuf>,
        #[arg(long)]
        refresh: bool,
        #[arg(long)]
        skip_kernel: bool,
    },
    /// List all built OS generations
    Generations,
    /// Atomically roll back to the previous (or specified) generation
    Rollback {
        /// Optional generation ID to roll back to
        id: Option<u64>,
    },
    /// Show package, kernel, and isolated-app differences between two generations
    Diff { from: u64, to: u64 },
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
        Commands::Check { file } => {
            let src = read_source(&file)?;
            let filename = file.display().to_string();
            match lang::check_only_file(&src, &file) {
                Ok(types) => {
                    println!("OK: {} passed static GraftOS type check.", filename);
                    for (k, t) in types {
                        println!("  {} : {}", k, t);
                    }
                    Ok(ExitCode::SUCCESS)
                }
                Err(d) => Err(d.render(&filename, &src)),
            }
        }
        Commands::Build {
            file,
            target,
            init_bin,
            refresh,
            skip_kernel,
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
                    refresh,
                    skip_kernel,
                },
            )?;
            print_built_summary(&built, false);
            Ok(ExitCode::SUCCESS)
        }
        Commands::Switch {
            file,
            target,
            init_bin,
            refresh,
            skip_kernel,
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
                    refresh,
                    skip_kernel,
                },
            )?;
            gen_store.switch_to(built.manifest.id)?;
            print_built_summary(&built, true);
            Ok(ExitCode::SUCCESS)
        }
        Commands::Generations => {
            let gen_store = GenerationStore::open(GenerationStore::default_root())?;
            let cur = gen_store.current_id();
            let gens = gen_store.list()?;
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
                    &m.initramfs_sha256[..12],
                );
            }
            Ok(ExitCode::SUCCESS)
        }
        Commands::Rollback { id } => {
            let gen_store = GenerationStore::open(GenerationStore::default_root())?;
            let new_id = gen_store.rollback(id)?;
            println!("Rolled back current GraftOS generation to #{}.", new_id);
            Ok(ExitCode::SUCCESS)
        }
        Commands::Diff { from, to } => {
            let gen_store = GenerationStore::open(GenerationStore::default_root())?;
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

    match val {
        Value::System(spec) => Ok(spec),
        other => Err(format!("expected System, found {}", other)),
    }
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
        &m.initramfs_sha256[..16]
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
