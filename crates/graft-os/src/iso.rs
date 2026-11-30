use crate::generations::{GenerationManifest, GenerationStore};
use fatfs::{format_volume, FileSystem, FormatVolumeOptions, FsOptions};
use crate::image::{BuildSystemOptions, EnvResolver};
use graft::lang::eval::{EnvSpec, PkgRef};
use graft::lang::types::AbiDomain;
use graft::store::{sha256_hex, Store};
use std::collections::BTreeMap;
use std::fs;
use std::io::{Cursor, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

const SECTOR_SIZE: usize = 2048;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bootloader {
    /// GRUB UEFI built with the Rootstock's own `grub-mkimage` (Alpine `grub` + `grub-efi`),
    /// with a multi-generation menu
    Grub,
    /// Direct UEFI Linux EFI Stub (`vmlinuz` installed directly as `/EFI/BOOT/BOOTX64.EFI` + `startup.nsh`)
    EfiStub,
}

impl Bootloader {
    pub fn label(&self) -> &'static str {
        match self {
            Bootloader::Grub => "grub (UEFI GRUB built from Alpine grub-efi)",
            Bootloader::EfiStub => "efi-stub (Direct Linux UEFI Stub)",
        }
    }
}

pub struct IsoBuildResult {
    pub iso_path: PathBuf,
    pub iso_bytes: u64,
    pub iso_sha256: String,
    pub bootloader: Bootloader,
    pub included_generations: Vec<u64>,
}

/// Builds a 100% pure-Rust, rootless, bootable UEFI ISO9660 + El Torito (`0xEF`) image
/// containing an embedded FAT32 EFI System Partition (`efiboot.img`), kernel(s), initramfs,
/// and either GRUB UEFI (with multi-generation menu!) or Linux EFI Stub!
pub fn build_bootable_iso(
    gen_store: &GenerationStore,
    cas: &Store,
    target_gen_id: u64,
    bootloader: Bootloader,
    out_path: &Path,
) -> Result<IsoBuildResult, String> {
    let target_manifest = gen_store.load_manifest(target_gen_id)?;
    let target_dir = gen_store.gen_dir(target_gen_id);
    let kernel_path = target_dir.join("vmlinuz");
    let initrd_path = target_dir.join("initramfs.cpio.gz");

    if !kernel_path.exists() {
        return Err(format!(
            "generation #{} has no vmlinuz kernel (cannot create bootable ISO)",
            target_gen_id
        ));
    }
    if !initrd_path.exists() {
        return Err(format!(
            "generation #{} has no initramfs.cpio.gz",
            target_gen_id
        ));
    }

    let kernel_bytes =
        fs::read(&kernel_path).map_err(|e| format!("read vmlinuz: {}", e))?;
    let initrd_bytes =
        fs::read(&initrd_path).map_err(|e| format!("read initramfs: {}", e))?;

    // Collect all bootable generations (up to latest 5) for multi-generation GRUB menu!
    let mut all_gens = gen_store.list()?;
    all_gens.retain(|m| {
        let d = gen_store.gen_dir(m.id);
        d.join("vmlinuz").exists() && d.join("initramfs.cpio.gz").exists()
    });
    all_gens.reverse(); // newest first
    all_gens.truncate(5);
    if !all_gens.iter().any(|m| m.id == target_gen_id) {
        all_gens.insert(0, target_manifest.clone());
    }

    // Build files for both the FAT32 EFI System Partition and the ISO9660 filesystem
    let mut esp_files: Vec<(String, Vec<u8>)> = Vec::new();
    let mut iso_files: Vec<(String, Vec<u8>)> = Vec::new();
    let mut included_gens = Vec::new();

    match bootloader {
        Bootloader::Grub => {
            let domain = bootloader_domain(&target_manifest.rootstock_domain);
            eprintln!("==> Building UEFI GRUB with grub-mkimage from {} (grub, grub-efi)...", domain);
            let grub_efi_bytes = build_grub_efi(cas, &domain)?;
            let grub_cfg = render_grub_cfg(&all_gens, target_gen_id);
            // Only the ISO9660 volume carries this file: GRUB's embedded config searches for it
            // so `root` is the volume holding the kernels, not the El Torito ESP image.
            iso_files.push((GRUB_MARKER.to_string(), b"GraftOS\n".to_vec()));

            // Put GRUB at /EFI/BOOT/BOOTX64.EFI and grub.cfg in standard search locations inside ESP & ISO
            esp_files.push(("EFI/BOOT/BOOTX64.EFI".to_string(), grub_efi_bytes.clone()));
            esp_files.push(("EFI/BOOT/GRUB.CFG".to_string(), grub_cfg.as_bytes().to_vec()));
            esp_files.push(("BOOT/GRUB/GRUB.CFG".to_string(), grub_cfg.as_bytes().to_vec()));

            iso_files.push(("EFI/BOOT/BOOTX64.EFI".to_string(), grub_efi_bytes));
            iso_files.push(("BOOT/GRUB/GRUB.CFG".to_string(), grub_cfg.as_bytes().to_vec()));

            // Include each generation's kernel + initramfs on the ISO volume!
            for m in &all_gens {
                let d = gen_store.gen_dir(m.id);
                let kb = fs::read(d.join("vmlinuz"))
                    .map_err(|e| format!("read gen {} vmlinuz: {}", m.id, e))?;
                let ib = fs::read(d.join("initramfs.cpio.gz"))
                    .map_err(|e| format!("read gen {} initramfs: {}", m.id, e))?;
                iso_files.push((format!("BOOT/G{}_VMLINUZ", m.id), kb));
                iso_files.push((format!("BOOT/G{}_INITRD.GZ", m.id), ib));
                included_gens.push(m.id);
            }
        }
        Bootloader::EfiStub => {
            eprintln!("==> Configuring direct UEFI Linux EFI Stub bootloader...");
            // Distribution kernels (Alpine's included) have CONFIG_EFI_STUB=y: vmlinuz is a valid PE/COFF EFI binary
            let startup_nsh = format!(
                "\\EFI\\BOOT\\BOOTX64.EFI initrd=\\INITRD.GZ console=tty0 console=ttyS0 rdinit=/init # GraftOS gen #{}\r\n",
                target_gen_id
            );
            esp_files.push(("EFI/BOOT/BOOTX64.EFI".to_string(), kernel_bytes.clone()));
            esp_files.push(("INITRD.GZ".to_string(), initrd_bytes.clone()));
            esp_files.push(("EFI/BOOT/STARTUP.NSH".to_string(), startup_nsh.as_bytes().to_vec()));
            esp_files.push(("STARTUP.NSH".to_string(), startup_nsh.as_bytes().to_vec()));

            iso_files.push(("BOOT/VMLINUZ".to_string(), kernel_bytes));
            iso_files.push(("BOOT/INITRD.GZ".to_string(), initrd_bytes));
            iso_files.push(("STARTUP.NSH".to_string(), startup_nsh.into_bytes()));
            included_gens.push(target_gen_id);
        }
    }

    // Build FAT32 EFI System Partition image (`efiboot.img`) in pure Rust!
    eprintln!("==> Formatting pure-Rust FAT32 EFI System Partition (efiboot.img)...");
    let efiboot_img = build_fat_esp_image(&esp_files)?;
    iso_files.push(("BOOT/EFIBOOT.IMG".to_string(), efiboot_img));

    // Write ISO9660 + El Torito UEFI Bootable ISO!
    eprintln!(
        "==> Writing ISO9660 + El Torito UEFI image ({})...",
        out_path.display()
    );
    let iso_data = build_iso9660_el_torito("GRAFTOS", &iso_files, "BOOT/EFIBOOT.IMG")?;
    let iso_sha256 = sha256_hex(&iso_data);
    let iso_bytes = iso_data.len() as u64;

    if let Some(parent) = out_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| format!("mkdir iso parent: {}", e))?;
        }
    }
    fs::write(out_path, &iso_data)
        .map_err(|e| format!("write ISO {}: {}", out_path.display(), e))?;

    Ok(IsoBuildResult {
        iso_path: out_path.to_path_buf(),
        iso_bytes,
        iso_sha256,
        bootloader,
        included_generations: included_gens,
    })
}

/// ISO9660-only marker file located by GRUB's embedded config.
const GRUB_MARKER: &str = "BOOT/GRAFTOS.ID";

/// Modules linked into the standalone GRUB image (CD/ESP boot, linux loader, menu, console).
const GRUB_MODULES: &[&str] = &[
    "iso9660", "fat", "part_gpt", "part_msdos", "normal", "linux", "boot", "configfile", "search",
    "search_fs_file", "echo", "ls", "cat", "test", "all_video", "efi_gop", "efi_uga", "gfxterm",
    "font", "gzio", "xzio", "serial", "terminal",
];

/// The Alpine domain whose `grub` builds the bootloader: the generation's own Rootstock when it
/// is Alpine, else Alpine 3.21.
fn bootloader_domain(rootstock: &str) -> AbiDomain {
    let parts: Vec<&str> = rootstock.split(':').collect();
    let (release, arch) = match parts.as_slice() {
        ["alpine", rel, arch, ..] => (rel.to_string(), arch.to_string()),
        _ => ("3.21".to_string(), "x86_64".to_string()),
    };
    AbiDomain {
        provider: "alpine".into(),
        release,
        arch,
        repos: Default::default(),
    }
}

/// Builds a standalone `BOOTX64.EFI` with the Rootstock's `grub-mkimage`, run inside a `bwrap`
/// sandbox over the materialized Alpine environment (no host GRUB tools, nothing prebuilt).
pub(crate) fn build_grub_efi(cas: &Store, domain: &AbiDomain) -> Result<Vec<u8>, String> {
    let opts = BuildSystemOptions {
        base_dir: PathBuf::from("."),
        init_bin: None,
        exec_bin: None,
        refresh: false,
        skip_kernel: true,
        lock: None,
    };
    let mut resolver = EnvResolver::new(cas, &opts);
    let env = EnvSpec {
        domain: domain.clone(),
        packages: ["grub", "grub-efi"]
            .iter()
            .map(|n| PkgRef {
                domain: domain.clone(),
                name: n.to_string(),
                version_req: None,
            })
            .collect(),
    };
    let locked = resolver.env("bootloader", &env)?;
    let (_, rootfs) = cas.materialize_fhs_env(&locked.domain, &locked.packages)?;

    let work = std::env::temp_dir().join(format!("graft-grub-{}", std::process::id()));
    let _ = fs::remove_dir_all(&work);
    fs::create_dir_all(&work).map_err(|e| format!("mkdir {}: {}", work.display(), e))?;
    let early = format!(
        "search --no-floppy --set=root --file /{m}\nset prefix=($root)/BOOT/GRUB\nconfigfile ($root)/BOOT/GRUB/GRUB.CFG\n",
        m = GRUB_MARKER
    );
    fs::write(work.join("early.cfg"), early).map_err(|e| format!("write early.cfg: {}", e))?;

    let status = std::process::Command::new("bwrap")
        .args(["--unshare-all", "--die-with-parent", "--ro-bind"])
        .arg(&rootfs)
        .args(["/", "--dev", "/dev", "--proc", "/proc", "--tmpfs", "/tmp", "--bind"])
        .arg(&work)
        .args(["/out", "--clearenv", "--setenv", "PATH", "/usr/bin:/bin:/usr/sbin:/sbin", "--"])
        .args([
            "grub-mkimage",
            "-O",
            "x86_64-efi",
            "-d",
            "/usr/lib/grub/x86_64-efi",
            "-p",
            "/BOOT/GRUB",
            "-c",
            "/out/early.cfg",
            "-o",
            "/out/BOOTX64.EFI",
        ])
        .args(GRUB_MODULES)
        .status()
        .map_err(|e| format!("failed to run bwrap for grub-mkimage (is bubblewrap installed?): {}", e))?;
    if !status.success() {
        let _ = fs::remove_dir_all(&work);
        return Err(format!("grub-mkimage failed ({})", status));
    }
    let efi = fs::read(work.join("BOOTX64.EFI")).map_err(|e| format!("read BOOTX64.EFI: {}", e))?;
    let _ = fs::remove_dir_all(&work);
    eprintln!("    built BOOTX64.EFI ({:.1} KB, {} modules)", efi.len() as f64 / 1024.0, GRUB_MODULES.len());
    Ok(efi)
}

fn render_grub_cfg(gens: &[GenerationManifest], default_id: u64) -> String {
    let default_idx = gens
        .iter()
        .position(|m| m.id == default_id)
        .unwrap_or(0);
    let mut cfg = format!(
        "set timeout=5\nset default={}\n\n",
        default_idx
    );
    for m in gens {
        cfg.push_str(&format!(
            "menuentry \"GraftOS Generation #{} ({}, {})\" {{\n\
             \tlinux /BOOT/G{}_VMLINUZ console=tty0 console=ttyS0 rdinit=/init\n\
             \tinitrd /BOOT/G{}_INITRD.GZ\n\
             }}\n\n",
            m.id,
            m.hostname,
            m.kernel_version.as_deref().unwrap_or("linux"),
            m.id,
            m.id
        ));
    }
    cfg
}

/// Builds a FAT16/FAT32 EFI System Partition image in memory using pure-Rust `fatfs`.
pub fn build_fat_esp_image(files: &[(String, Vec<u8>)]) -> Result<Vec<u8>, String> {
    let total_payload: usize = files.iter().map(|(_, b)| b.len()).sum();
    // Ensure enough headroom for FAT tables + directory entries (minimum 4 MB, rounded to 2048-byte ISO sector)
    let raw_size = (total_payload + 4 * 1024 * 1024).max(4 * 1024 * 1024);
    let img_size = raw_size.div_ceil(SECTOR_SIZE) * SECTOR_SIZE;

    let mut img = vec![0u8; img_size];
    {
        let mut cur = Cursor::new(&mut img[..]);
        format_volume(
            &mut cur,
            FormatVolumeOptions::new().volume_label(*b"GRAFT_ESP  "),
        )
        .map_err(|e| format!("fatfs format_volume error: {}", e))?;
    }

    {
        let cur = Cursor::new(&mut img[..]);
        let fs = FileSystem::new(cur, FsOptions::new())
            .map_err(|e| format!("fatfs mount error: {}", e))?;
        let root = fs.root_dir();

        for (path, bytes) in files {
            let parts: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
            if parts.is_empty() {
                continue;
            }
            let mut dir = root.clone();
            for &sub in &parts[..parts.len() - 1] {
                dir = dir
                    .create_dir(sub)
                    .map_err(|e| format!("fatfs mkdir {}: {}", sub, e))?;
            }
            let fname = parts[parts.len() - 1];
            let mut f = dir
                .create_file(fname)
                .map_err(|e| format!("fatfs create {}: {}", path, e))?;
            f.write_all(bytes)
                .map_err(|e| format!("fatfs write {}: {}", path, e))?;
            f.flush().map_err(|e| format!("fatfs flush {}: {}", path, e))?;
        }
    }

    Ok(img)
}

// ============================================================================
// Pure-Rust ISO9660 + El Torito (UEFI Platform 0xEF) Image Writer
// ============================================================================

/// Contents of one ISO file.
pub enum IsoSource {
    Bytes(Vec<u8>),
}

impl IsoSource {
    fn len(&self) -> Result<u64, String> {
        match self {
            IsoSource::Bytes(b) => Ok(b.len() as u64),
        }
    }
}

#[derive(Default)]
struct IsoDirNode {
    subdirs: BTreeMap<String, IsoDirNode>,
    files: BTreeMap<String, u64>,
}

impl IsoDirNode {
    fn insert_file(&mut self, path: &str, len: u64) {
        let parts: Vec<String> = path
            .split('/')
            .filter(|s| !s.is_empty())
            .map(|s| s.to_ascii_uppercase())
            .collect();
        if parts.is_empty() {
            return;
        }
        let mut cur = self;
        for dir in &parts[..parts.len() - 1] {
            cur = cur.subdirs.entry(dir.clone()).or_default();
        }
        cur.files.insert(parts[parts.len() - 1].clone(), len);
    }
}

struct DirLayout {
    lba: u32,
    bytes: Vec<u8>,
}

/// Generates a valid ISO9660 + El Torito UEFI (`0xEF`) bootable `.iso` byte buffer.
pub fn build_iso9660_el_torito(
    volume_id: &str,
    files: &[(String, Vec<u8>)],
    boot_img_path: &str,
) -> Result<Vec<u8>, String> {
    let sources: Vec<(String, IsoSource)> = files
        .iter()
        .map(|(p, d)| (p.clone(), IsoSource::Bytes(d.clone())))
        .collect();
    let mut cur = Cursor::new(Vec::new());
    write_iso9660_el_torito(volume_id, &sources, boot_img_path, false, &mut cur)?;
    Ok(cur.into_inner())
}

/// Writes an ISO9660 + El Torito UEFI image to `out`, streaming `IsoSource::File` payloads
/// (a multi-GB live squashfs never has to fit in memory).
///
/// With `hybrid`, sector 0 also carries an MBR whose only partition (type `0xEF`) is the
/// embedded FAT ESP, so the same file boots when written raw to a USB stick (`dd`): UEFI
/// firmware finds the ESP through the MBR, Linux still mounts the whole device as ISO9660.
pub fn write_iso9660_el_torito<W: Write + Seek>(
    volume_id: &str,
    files: &[(String, IsoSource)],
    boot_img_path: &str,
    hybrid: bool,
    out: &mut W,
) -> Result<(), String> {
    let mut root = IsoDirNode::default();
    let mut sources: BTreeMap<String, &IsoSource> = BTreeMap::new();
    for (p, src) in files {
        let len = src.len()?;
        if len > u32::MAX as u64 {
            return Err(format!(
                "{} is {:.1} GB; ISO9660 single-extent files are limited to 4 GB",
                p,
                len as f64 / 1e9
            ));
        }
        root.insert_file(p, len);
        sources.insert(p.to_ascii_uppercase().trim_start_matches('/').to_string(), src);
    }

    // Reserve fixed LBA layout:
    // 0..15: System Area (32 KB; sector 0 holds the hybrid MBR)
    // 16: Primary Volume Descriptor
    // 17: El Torito Boot Record Volume Descriptor
    // 18: Volume Descriptor Set Terminator
    // 19: El Torito Boot Catalog
    // 20..: File extents + Directory extents
    let mut next_lba: u32 = 20;

    // 1. Assign LBAs for all files first (collecting path -> (lba, len))
    let mut file_extents: BTreeMap<String, (u32, u32)> = BTreeMap::new();
    assign_file_lbas(&root, "", &mut next_lba, &mut file_extents);

    // 2. Assign LBAs for directories (two-pass so every directory knows child dir LBAs & sizes)
    let mut dir_sizes: BTreeMap<String, u32> = BTreeMap::new();
    compute_dir_sizes(&root, "", &mut dir_sizes);

    let mut dir_lbas: BTreeMap<String, u32> = BTreeMap::new();
    assign_dir_lbas(&root, "", &dir_sizes, &mut next_lba, &mut dir_lbas);

    // 3. Serialize all directory sectors now that all file & dir LBAs are known
    let mut dir_layouts: Vec<DirLayout> = Vec::new();
    serialize_dirs(
        &root,
        "",
        "",
        &dir_lbas,
        &dir_sizes,
        &file_extents,
        &mut dir_layouts,
    );

    let total_sectors = next_lba;
    let boot_key = boot_img_path.to_ascii_uppercase();
    let (boot_lba, boot_len) = *file_extents.get(&boot_key).ok_or_else(|| {
        format!(
            "boot image '{}' missing from ISO file table",
            boot_img_path
        )
    })?;

    let io = |e: std::io::Error| format!("write ISO: {}", e);
    let put = |out: &mut W, lba: u32, data: &[u8]| -> Result<(), String> {
        out.seek(SeekFrom::Start(lba as u64 * SECTOR_SIZE as u64)).map_err(io)?;
        out.write_all(data).map_err(io)
    };

    // System area (+ hybrid MBR), then sectors 16..20
    let mut system_area = vec![0u8; 16 * SECTOR_SIZE];
    if hybrid {
        system_area[..512].copy_from_slice(&build_hybrid_mbr(boot_lba, boot_len, total_sectors));
    }
    put(out, 0, &system_area)?;

    // Sector 16: Primary Volume Descriptor
    let root_lba = dir_lbas[""];
    let root_size = dir_sizes[""];
    put(out, 16, &build_pvd(volume_id, total_sectors, root_lba, root_size))?;

    // Sector 17: El Torito Boot Record Volume Descriptor (points to Catalog at LBA 19)
    put(out, 17, &build_el_torito_brvd(19))?;

    // Sector 18: Volume Descriptor Set Terminator
    let mut term = [0u8; SECTOR_SIZE];
    term[0] = 255;
    term[1..6].copy_from_slice(b"CD001");
    term[6] = 1;
    put(out, 18, &term)?;

    // Sector 19: El Torito UEFI Boot Catalog (Platform ID 0xEF)
    put(out, 19, &build_el_torito_catalog(boot_lba, boot_len))?;

    // File payloads
    for (key, (lba, _len)) in &file_extents {
        match sources.get(key) {
            Some(IsoSource::Bytes(b)) => put(out, *lba, b)?,
            None => return Err(format!("internal: no source for ISO file {}", key)),
        }
    }

    // Directory sectors
    for dl in dir_layouts {
        put(out, dl.lba, &dl.bytes)?;
    }

    // Pad the image to its full sector count (the last extent may end mid-sector)
    let end = total_sectors as u64 * SECTOR_SIZE as u64;
    out.seek(SeekFrom::Start(end - 1)).map_err(io)?;
    out.write_all(&[0]).map_err(io)?;
    out.flush().map_err(io)
}

/// MBR (sector 0) for isohybrid-style USB boot: one `0xEF` (EFI System) partition covering the
/// embedded FAT image, in 512-byte LBAs.
fn build_hybrid_mbr(esp_lba: u32, esp_len: u32, total_sectors: u32) -> [u8; 512] {
    let mut mbr = [0u8; 512];
    // Disk signature (deterministic, derived from the layout)
    let sig = esp_lba ^ total_sectors.rotate_left(16) ^ 0x4752_4654;
    mbr[440..444].copy_from_slice(&sig.to_le_bytes());
    let start = esp_lba as u64 * 4;
    let count = (esp_len as u64).div_ceil(512);
    let e = &mut mbr[446..462];
    e[0] = 0x00; // not active
    e[1..4].copy_from_slice(&[0xFE, 0xFF, 0xFF]); // CHS: use LBA
    e[4] = 0xEF;
    e[5..8].copy_from_slice(&[0xFE, 0xFF, 0xFF]);
    e[8..12].copy_from_slice(&(start as u32).to_le_bytes());
    e[12..16].copy_from_slice(&(count as u32).to_le_bytes());
    mbr[510] = 0x55;
    mbr[511] = 0xAA;
    mbr
}

fn assign_file_lbas(
    node: &IsoDirNode,
    prefix: &str,
    next_lba: &mut u32,
    extents: &mut BTreeMap<String, (u32, u32)>,
) {
    for (name, len) in &node.files {
        let key = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{}/{}", prefix, name)
        };
        let lba = *next_lba;
        let sectors = (*len as usize).div_ceil(SECTOR_SIZE).max(1) as u32;
        *next_lba += sectors;
        extents.insert(key, (lba, *len as u32));
    }
    for (sub_name, sub) in &node.subdirs {
        let next_prefix = if prefix.is_empty() {
            sub_name.clone()
        } else {
            format!("{}/{}", prefix, sub_name)
        };
        assign_file_lbas(sub, &next_prefix, next_lba, extents);
    }
}

fn compute_dir_sizes(node: &IsoDirNode, prefix: &str, sizes: &mut BTreeMap<String, u32>) {
    let mut sector_off = 0usize;
    let mut total_sectors = 1usize;

    let mut push_len = |rec_len: usize| {
        if sector_off + rec_len > SECTOR_SIZE {
            total_sectors += 1;
            sector_off = 0;
        }
        sector_off += rec_len;
    };

    push_len(dir_record_len(1)); // "."
    push_len(dir_record_len(1)); // ".."
    for sub_name in node.subdirs.keys() {
        push_len(dir_record_len(sub_name.len()));
    }
    for file_name in node.files.keys() {
        // ISO9660 file identifiers carry `;1` version suffix
        push_len(dir_record_len(file_name.len() + 2));
    }

    sizes.insert(prefix.to_string(), (total_sectors * SECTOR_SIZE) as u32);

    for (sub_name, sub) in &node.subdirs {
        let next_prefix = if prefix.is_empty() {
            sub_name.clone()
        } else {
            format!("{}/{}", prefix, sub_name)
        };
        compute_dir_sizes(sub, &next_prefix, sizes);
    }
}

fn assign_dir_lbas(
    node: &IsoDirNode,
    prefix: &str,
    sizes: &BTreeMap<String, u32>,
    next_lba: &mut u32,
    lbas: &mut BTreeMap<String, u32>,
) {
    let size = sizes[prefix];
    let sectors = (size as usize).div_ceil(SECTOR_SIZE);
    lbas.insert(prefix.to_string(), *next_lba);
    *next_lba += sectors as u32;

    for (sub_name, sub) in &node.subdirs {
        let next_prefix = if prefix.is_empty() {
            sub_name.clone()
        } else {
            format!("{}/{}", prefix, sub_name)
        };
        assign_dir_lbas(sub, &next_prefix, sizes, next_lba, lbas);
    }
}

fn serialize_dirs(
    node: &IsoDirNode,
    prefix: &str,
    parent_prefix: &str,
    dir_lbas: &BTreeMap<String, u32>,
    dir_sizes: &BTreeMap<String, u32>,
    file_extents: &BTreeMap<String, (u32, u32)>,
    out: &mut Vec<DirLayout>,
) {
    let my_lba = dir_lbas[prefix];
    let my_size = dir_sizes[prefix];
    let parent_lba = dir_lbas[parent_prefix];
    let parent_size = dir_sizes[parent_prefix];

    let mut buf = vec![0u8; my_size as usize];
    let mut cursor = 0usize;

    let mut emit = |rec: &[u8]| {
        let rem_in_sector = SECTOR_SIZE - (cursor % SECTOR_SIZE);
        if rec.len() > rem_in_sector {
            cursor += rem_in_sector;
        }
        buf[cursor..cursor + rec.len()].copy_from_slice(rec);
        cursor += rec.len();
    };

    emit(&make_dir_record(&[0x00], my_lba, my_size, true));
    emit(&make_dir_record(&[0x01], parent_lba, parent_size, true));

    for sub_name in node.subdirs.keys() {
        let key = if prefix.is_empty() {
            sub_name.clone()
        } else {
            format!("{}/{}", prefix, sub_name)
        };
        emit(&make_dir_record(
            sub_name.as_bytes(),
            dir_lbas[&key],
            dir_sizes[&key],
            true,
        ));
    }

    for file_name in node.files.keys() {
        let key = if prefix.is_empty() {
            file_name.clone()
        } else {
            format!("{}/{}", prefix, file_name)
        };
        let (flba, flen) = file_extents[&key];
        let iso_name = format!("{};1", file_name);
        emit(&make_dir_record(iso_name.as_bytes(), flba, flen, false));
    }

    out.push(DirLayout {
        lba: my_lba,
        bytes: buf,
    });

    for (sub_name, sub) in &node.subdirs {
        let next_prefix = if prefix.is_empty() {
            sub_name.clone()
        } else {
            format!("{}/{}", prefix, sub_name)
        };
        serialize_dirs(
            sub,
            &next_prefix,
            prefix,
            dir_lbas,
            dir_sizes,
            file_extents,
            out,
        );
    }
}

fn dir_record_len(id_len: usize) -> usize {
    let base = 33 + id_len;
    if base % 2 == 1 {
        base + 1
    } else {
        base
    }
}

fn make_dir_record(ident: &[u8], lba: u32, size: u32, is_dir: bool) -> Vec<u8> {
    let len = dir_record_len(ident.len());
    let mut rec = vec![0u8; len];
    rec[0] = len as u8;
    rec[1] = 0; // extended attribute length
    put_both_u32(&mut rec[2..10], lba);
    put_both_u32(&mut rec[10..18], size);
    // Recording timestamp: 2026-01-01 00:00:00 UTC (deterministic!)
    rec[18] = 126; // years since 1900
    rec[19] = 1;
    rec[20] = 1;
    rec[25] = if is_dir { 0x02 } else { 0x00 };
    put_both_u16(&mut rec[28..32], 1); // volume sequence number
    rec[32] = ident.len() as u8;
    rec[33..33 + ident.len()].copy_from_slice(ident);
    rec
}

fn build_pvd(volume_id: &str, total_sectors: u32, root_lba: u32, root_size: u32) -> [u8; SECTOR_SIZE] {
    let mut pvd = [0u8; SECTOR_SIZE];
    pvd[0] = 1; // Primary Volume Descriptor
    pvd[1..6].copy_from_slice(b"CD001");
    pvd[6] = 1; // version
    put_str_padded(&mut pvd[8..40], "LINUX");
    put_str_padded(&mut pvd[40..72], volume_id);
    put_both_u32(&mut pvd[80..88], total_sectors);
    put_both_u16(&mut pvd[120..124], 1); // volume set size
    put_both_u16(&mut pvd[124..128], 1); // volume seq number
    put_both_u16(&mut pvd[128..132], SECTOR_SIZE as u16); // logical block size = 2048
    // Root directory record at offset 156 (34 bytes)
    let root_rec = make_dir_record(&[0x00], root_lba, root_size, true);
    pvd[156..156 + root_rec.len()].copy_from_slice(&root_rec);
    put_str_padded(&mut pvd[574..702], "GRAFT-OS ISO BUILDER");
    pvd[881] = 1; // file structure version
    pvd
}

fn build_el_torito_brvd(catalog_lba: u32) -> [u8; SECTOR_SIZE] {
    let mut br = [0u8; SECTOR_SIZE];
    br[0] = 0; // Boot Record
    br[1..6].copy_from_slice(b"CD001");
    br[6] = 1;
    let spec = b"EL TORITO SPECIFICATION";
    br[7..7 + spec.len()].copy_from_slice(spec);
    br[71..75].copy_from_slice(&catalog_lba.to_le_bytes());
    br
}

fn build_el_torito_catalog(boot_lba: u32, boot_len_bytes: u32) -> [u8; SECTOR_SIZE] {
    let mut cat = [0u8; SECTOR_SIZE];

    // 1. Validation Entry (32 bytes)
    cat[0] = 0x01; // Header ID
    cat[1] = 0xEF; // Platform ID: 0xEF = UEFI!
    let id_str = b"GRAFT-OS";
    cat[4..4 + id_str.len()].copy_from_slice(id_str);
    cat[30] = 0x55;
    cat[31] = 0xAA;

    // 16-bit little-endian checksum over bytes 0..32 must sum to 0x0000
    let mut sum: u16 = 0;
    for i in (0..32).step_by(2) {
        if i == 28 {
            continue;
        }
        let word = u16::from_le_bytes([cat[i], cat[i + 1]]);
        sum = sum.wrapping_add(word);
    }
    let checksum = 0u16.wrapping_sub(sum);
    cat[28..30].copy_from_slice(&checksum.to_le_bytes());

    // 2. Initial / Default Entry (32 bytes at offset 32)
    cat[32] = 0x88; // Bootable
    cat[33] = 0x00; // No Emulation (required for UEFI ESP)
    // Sector count in 512-byte virtual sectors (0 means entire FAT image if > 65535)
    let sectors_512 = boot_len_bytes.div_ceil(512);
    let count_u16: u16 = if sectors_512 <= u16::MAX as u32 {
        sectors_512 as u16
    } else {
        0
    };
    cat[38..40].copy_from_slice(&count_u16.to_le_bytes());
    cat[40..44].copy_from_slice(&boot_lba.to_le_bytes());

    cat
}

fn put_both_u16(dst: &mut [u8], v: u16) {
    dst[0..2].copy_from_slice(&v.to_le_bytes());
    dst[2..4].copy_from_slice(&v.to_be_bytes());
}

fn put_both_u32(dst: &mut [u8], v: u32) {
    dst[0..4].copy_from_slice(&v.to_le_bytes());
    dst[4..8].copy_from_slice(&v.to_be_bytes());
}

fn put_str_padded(dst: &mut [u8], s: &str) {
    dst.fill(b' ');
    let bytes = s.as_bytes();
    let n = bytes.len().min(dst.len());
    dst[..n].copy_from_slice(&bytes[..n]);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_pure_rust_uefi_iso_and_el_torito_checksum() {
        let esp = build_fat_esp_image(&[
            ("EFI/BOOT/BOOTX64.EFI".into(), b"MZ-FAKE-EFI".to_vec()),
            ("EFI/BOOT/STARTUP.NSH".into(), b"BOOTX64.EFI\r\n".to_vec()),
        ])
        .expect("fat esp must format");

        // Verify FAT boot sector signature 0x55 0xAA
        assert_eq!(&esp[510..512], &[0x55, 0xAA]);

        let iso = build_iso9660_el_torito(
            "GRAFTOS",
            &[
                ("BOOT/EFIBOOT.IMG".into(), esp),
                ("BOOT/VMLINUZ".into(), b"FAKE-KERNEL".to_vec()),
            ],
            "BOOT/EFIBOOT.IMG",
        )
        .expect("iso must build");

        // Verify Primary Volume Descriptor magic at sector 16
        assert_eq!(&iso[16 * 2048..16 * 2048 + 6], b"\x01CD001");
        // Verify El Torito Boot Record at sector 17
        assert_eq!(&iso[17 * 2048 + 7..17 * 2048 + 30], b"EL TORITO SPECIFICATION");
        // Verify El Torito UEFI Validation Entry at sector 19 (Platform 0xEF, checksum == 0)
        let cat = &iso[19 * 2048..19 * 2048 + 64];
        assert_eq!(cat[0], 0x01);
        assert_eq!(cat[1], 0xEF);
        assert_eq!(cat[30], 0x55);
        assert_eq!(cat[31], 0xAA);
        let mut sum: u16 = 0;
        for i in (0..32).step_by(2) {
            sum = sum.wrapping_add(u16::from_le_bytes([cat[i], cat[i + 1]]));
        }
        assert_eq!(sum, 0, "El Torito validation entry checksum must sum to 0");
        assert_eq!(cat[32], 0x88, "UEFI boot entry must be bootable");
    }
}
