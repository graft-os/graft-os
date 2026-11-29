use flate2::write::GzEncoder;
use flate2::Compression;
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

const CPIO_NEWC_MAGIC: &[u8; 6] = b"070701";

const S_IFDIR: u32 = 0o040000;
const S_IFREG: u32 = 0o100000;
const S_IFLNK: u32 = 0o120000;

/// Packs an entire staged rootfs directory into a reproducible, deterministic
/// Linux initramfs (`SVR4 newc cpio` compressed with `gzip`), with `uid=0, gid=0, mtime=0`.
/// Requires zero root privileges and zero external `cpio`/`fakeroot` binaries.
pub fn pack_dir_to_initramfs_gz(root: &Path, out_path: &Path) -> Result<usize, String> {
    pack_dir_to_initramfs_gz_with_modes(root, out_path, &BTreeMap::new())
}

/// Same as `pack_dir_to_initramfs_gz`, additionally applying recorded special permission bits
/// (`0o7777`: setuid/setgid/sticky) from `special_modes` so SUID binaries remain functional even
/// when built completely rootless.
#[allow(dead_code)]
pub fn pack_dir_to_initramfs_gz_with_modes(
    root: &Path,
    out_path: &Path,
    special_modes: &BTreeMap<String, u32>,
) -> Result<usize, String> {
    pack_dir_to_initramfs_gz_with_meta(root, out_path, special_modes, &BTreeMap::new())
}

/// Like `pack_dir_to_initramfs_gz_with_modes`, also applying recorded package ownership
/// (`uid`, `gid`) so files the distro ships as non-root (e.g. `root:shadow /etc/shadow`) keep it.
pub fn pack_dir_to_initramfs_gz_with_meta(
    root: &Path,
    out_path: &Path,
    special_modes: &BTreeMap<String, u32>,
    owners: &BTreeMap<String, (u64, u64)>,
) -> Result<usize, String> {
    let mut entries = Vec::new();
    collect_sorted(root, root, &mut entries)?;

    let file = File::create(out_path)
        .map_err(|e| format!("failed creating initramfs {}: {}", out_path.display(), e))?;
    let buf = BufWriter::new(file);
    let mut gz = GzEncoder::new(buf, Compression::fast());

    let mut ino: u32 = 1;
    let mut count: usize = 0;

    for (rel, full) in entries {
        let meta = fs::symlink_metadata(&full)
            .map_err(|e| format!("lstat {}: {}", full.display(), e))?;
        let ft = meta.file_type();
        let override_mode = special_modes.get(&rel).copied();
        let (uid, gid) = owners
            .get(&rel)
            .map(|(u, g)| (*u as u32, *g as u32))
            .unwrap_or((0, 0));

        if ft.is_dir() {
            let perm = override_mode.unwrap_or_else(|| meta.permissions().mode() & 0o7777);
            let mode = S_IFDIR | perm;
            write_newc_entry(&mut gz, ino, mode, uid, gid, 2, &rel, &[])?;
        } else if ft.is_symlink() {
            let target = fs::read_link(&full)
                .map_err(|e| format!("read_link {}: {}", full.display(), e))?;
            let payload = target.to_string_lossy().as_bytes().to_vec();
            let mode = S_IFLNK | 0o777;
            write_newc_entry(&mut gz, ino, mode, uid, gid, 1, &rel, &payload)?;
        } else if ft.is_file() {
            let payload = fs::read(&full)
                .map_err(|e| format!("read {}: {}", full.display(), e))?;
            let perm = override_mode.unwrap_or_else(|| meta.permissions().mode() & 0o7777);
            let mode = S_IFREG | perm;
            write_newc_entry(&mut gz, ino, mode, uid, gid, 1, &rel, &payload)?;
        } else {
            continue;
        }
        ino = ino.wrapping_add(1);
        count += 1;
    }

    // End-of-archive TRAILER!!! record
    write_newc_entry(&mut gz, 0, 0, 0, 0, 1, "TRAILER!!!", &[])?;

    gz.finish()
        .map_err(|e| format!("failed finalizing gzip stream: {}", e))?;
    Ok(count)
}

fn collect_sorted(
    root: &Path,
    cur: &Path,
    out: &mut Vec<(String, PathBuf)>,
) -> Result<(), String> {
    let mut children: Vec<PathBuf> = fs::read_dir(cur)
        .map_err(|e| format!("read_dir {}: {}", cur.display(), e))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .collect();
    children.sort();

    for path in children {
        let rel = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .to_string_lossy()
            .to_string();
        if rel.is_empty() || rel == ".graft-complete" || rel.ends_with("/.graft-complete") {
            continue;
        }
        let meta = fs::symlink_metadata(&path)
            .map_err(|e| format!("lstat {}: {}", path.display(), e))?;
        let is_dir = meta.file_type().is_dir();
        out.push((rel, path.clone()));
        if is_dir {
            collect_sorted(root, &path, out)?;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn write_newc_entry<W: Write>(
    w: &mut W,
    ino: u32,
    mode: u32,
    uid: u32,
    gid: u32,
    nlink: u32,
    name: &str,
    data: &[u8],
) -> Result<(), String> {
    let name_bytes = name.as_bytes();
    let namesize = (name_bytes.len() + 1) as u32; // includes NUL terminator
    let filesize = data.len() as u32;

    // 110-byte SVR4 newc header (magic + 13 x 8-hex fields)
    let header = format!(
        "{}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}",
        std::str::from_utf8(CPIO_NEWC_MAGIC).unwrap(),
        ino,
        mode,
        uid,
        gid,
        nlink,
        0u32,     // deterministic mtime = 0
        filesize,
        0u32,     // devmajor
        0u32,     // devminor
        0u32,     // rdevmajor
        0u32,     // rdevminor
        namesize,
        0u32,     // check
    );

    w.write_all(header.as_bytes())
        .map_err(|e| format!("cpio write header: {}", e))?;
    w.write_all(name_bytes)
        .map_err(|e| format!("cpio write name: {}", e))?;
    w.write_all(&[0u8])
        .map_err(|e| format!("cpio write name nul: {}", e))?;

    // Pad header + name + NUL to 4-byte boundary
    let header_plus_name = 110 + namesize as usize;
    let name_pad = (4 - (header_plus_name % 4)) % 4;
    if name_pad > 0 {
        w.write_all(&vec![0u8; name_pad])
            .map_err(|e| format!("cpio write name pad: {}", e))?;
    }

    if !data.is_empty() {
        w.write_all(data)
            .map_err(|e| format!("cpio write payload: {}", e))?;
        let data_pad = (4 - (data.len() % 4)) % 4;
        if data_pad > 0 {
            w.write_all(&vec![0u8; data_pad])
                .map_err(|e| format!("cpio write data pad: {}", e))?;
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::read::GzDecoder;
    use std::io::Read;

    #[test]
    fn test_pack_newc_initramfs_deterministic() {
        let dir = std::env::temp_dir().join(format!("graft-cpio-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("etc")).unwrap();
        fs::write(dir.join("etc/hostname"), "graft-trixie\n").unwrap();
        std::os::unix::fs::symlink("/bin/busybox", dir.join("init")).unwrap();

        let out1 = dir.with_extension("1.cpio.gz");
        let out2 = dir.with_extension("2.cpio.gz");
        let n1 = pack_dir_to_initramfs_gz(&dir, &out1).unwrap();
        let n2 = pack_dir_to_initramfs_gz(&dir, &out2).unwrap();
        assert_eq!(n1, n2);
        assert_eq!(n1, 3); // etc, etc/hostname, init

        let b1 = fs::read(&out1).unwrap();
        let b2 = fs::read(&out2).unwrap();
        assert_eq!(b1, b2, "initramfs.cpio.gz must be bit-for-bit reproducible");

        let mut dec = GzDecoder::new(&b1[..]);
        let mut raw = Vec::new();
        dec.read_to_end(&mut raw).unwrap();
        assert!(raw.starts_with(b"070701"));
        assert!(raw.windows(10).any(|w| w == b"TRAILER!!!"));

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_file(&out1);
        let _ = fs::remove_file(&out2);
    }
}
