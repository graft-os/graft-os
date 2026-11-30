//! Finishing a Rootstock without running package install scripts.
//!
//! graft unpacks Alpine `.apk`s but never runs their `.pre-install`/`.post-install`/`.trigger`
//! scripts. The few effects a bootable system needs are reproduced declaratively here:
//!
//! - busybox applet links, from the list busybox itself ships in `/etc/busybox-paths.d/`
//!   (exactly what `busybox --install -s` would create);
//! - removal of graft's build-sandbox mount points, which have no place in an OS rootfs;
//! - the ELF closure (interpreter + `DT_NEEDED`) of binaries copied into the Stage-1 initrd.

use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

/// Applets linked when busybox ships no `busybox-paths.d` list (e.g. a non-Alpine busybox).
const FALLBACK_APPLETS: &[&str] = &[
    "bin/ash", "bin/cat", "bin/chmod", "bin/cp", "bin/dmesg", "bin/echo", "bin/grep",
    "bin/hostname", "bin/ip", "bin/kill", "bin/ln", "bin/login", "bin/ls", "bin/mkdir",
    "bin/mount", "bin/mv", "bin/ps", "bin/rm", "bin/sed", "bin/sleep", "bin/umount", "bin/vi",
    "sbin/blkid", "sbin/findfs", "sbin/getty", "sbin/halt", "sbin/ifconfig", "sbin/mdev",
    "sbin/poweroff", "sbin/reboot", "sbin/switch_root", "sbin/swapon", "usr/bin/awk",
    "usr/bin/env", "usr/bin/find", "usr/bin/free", "usr/bin/head", "usr/bin/less",
    "usr/bin/tail", "usr/bin/top", "usr/bin/tr", "usr/bin/wc", "usr/bin/xargs",
];

/// Links busybox applets into `rootfs`. Existing files (real binaries from other packages,
/// such as kmod's `modprobe`) always win. Returns the number of links created.
pub fn install_busybox_applets(rootfs: &Path) -> Result<usize, String> {
    let busybox = ["bin/busybox", "usr/bin/busybox"]
        .into_iter()
        .find(|p| rootfs.join(p).symlink_metadata().is_ok_and(|m| m.is_file()));
    let Some(busybox) = busybox else {
        return Ok(0);
    };
    let target = format!("/{}", busybox);

    let mut applets: BTreeSet<String> = BTreeSet::new();
    if let Ok(rd) = fs::read_dir(rootfs.join("etc/busybox-paths.d")) {
        for e in rd.flatten() {
            let Ok(text) = fs::read_to_string(e.path()) else { continue };
            applets.extend(
                text.lines()
                    .map(|l| l.trim().trim_start_matches('/'))
                    .filter(|l| !l.is_empty() && !l.starts_with('#'))
                    .map(str::to_string),
            );
        }
    }
    if applets.is_empty() {
        applets.extend(FALLBACK_APPLETS.iter().map(|s| s.to_string()));
    }

    let mut created = 0;
    for rel in &applets {
        if !is_safe_rel(rel) || rel == busybox {
            continue;
        }
        let link = rootfs.join(rel);
        if link.symlink_metadata().is_ok() {
            continue;
        }
        if let Some(parent) = link.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {}", parent.display(), e))?;
        }
        symlink(&target, &link).map_err(|e| format!("link applet /{}: {}", rel, e))?;
        created += 1;
    }
    Ok(created)
}

/// Mount points graft creates for its own build/run sandboxes (`materialize_fhs_env`).
const BUILD_MOUNTPOINTS: &[&str] = &[
    "work",
    "out",
    "inputs",
    "graft-shims",
    "graft-envs",
    "graft-out",
    "nix/store",
    "nix",
];

/// Removes graft's sandbox mount points from an OS rootfs when they are empty (a populated
/// `/nix/store`, e.g. from an embedded Nix app, is kept).
pub fn prune_build_mountpoints(rootfs: &Path) {
    for rel in BUILD_MOUNTPOINTS {
        let p = rootfs.join(rel);
        if p.symlink_metadata().is_ok_and(|m| m.is_dir()) {
            // `remove_dir` only succeeds on an empty directory
            let _ = fs::remove_dir(&p);
        }
    }
}

/// Dynamic-linking facts of an ELF64 little-endian executable.
#[derive(Debug, Default, PartialEq)]
pub struct ElfDeps {
    pub interp: Option<String>,
    pub needed: Vec<String>,
}

/// Parses `PT_INTERP` and `DT_NEEDED` of an ELF64 LE file; `None` for anything else.
pub fn elf_deps(data: &[u8]) -> Option<ElfDeps> {
    if data.len() < 64 || &data[..4] != b"\x7fELF" || data[4] != 2 || data[5] != 1 {
        return None;
    }
    let u16_at = |o: usize| data.get(o..o + 2).map(|b| u16::from_le_bytes([b[0], b[1]]));
    let u64_at = |o: usize| {
        data.get(o..o + 8)
            .map(|b| u64::from_le_bytes(b.try_into().unwrap()))
    };
    let u32_at = |o: usize| {
        data.get(o..o + 4)
            .map(|b| u32::from_le_bytes(b.try_into().unwrap()))
    };
    let phoff = u64_at(0x20)? as usize;
    let phentsize = u16_at(0x36)? as usize;
    let phnum = u16_at(0x38)? as usize;

    let mut deps = ElfDeps::default();
    let mut loads: Vec<(u64, u64, u64)> = Vec::new(); // (vaddr, offset, filesz)
    let mut dynamic: Option<(usize, usize)> = None;
    for i in 0..phnum {
        let ph = phoff + i * phentsize;
        let p_type = u32_at(ph)?;
        let off = u64_at(ph + 8)?;
        let vaddr = u64_at(ph + 16)?;
        let filesz = u64_at(ph + 32)?;
        match p_type {
            1 => loads.push((vaddr, off, filesz)),
            2 => dynamic = Some((off as usize, filesz as usize)),
            3 => {
                let raw = data.get(off as usize..(off + filesz) as usize)?;
                let s = raw.split(|&b| b == 0).next().unwrap_or(&[]);
                deps.interp = Some(String::from_utf8_lossy(s).into_owned());
            }
            _ => {}
        }
    }
    let Some((doff, dsize)) = dynamic else {
        return Some(deps);
    };
    let vaddr_to_off = |v: u64| {
        loads
            .iter()
            .find(|(va, _, sz)| v >= *va && v < va + sz)
            .map(|(va, off, _)| (v - va + off) as usize)
    };
    let mut strtab = None;
    let mut needed_offs = Vec::new();
    let mut o = doff;
    while o + 16 <= doff + dsize {
        let tag = u64_at(o)?;
        let val = u64_at(o + 8)?;
        match tag {
            0 => break,
            1 => needed_offs.push(val as usize),
            5 => strtab = vaddr_to_off(val),
            _ => {}
        }
        o += 16;
    }
    if let Some(st) = strtab {
        for n in needed_offs {
            let raw = data.get(st + n..)?;
            let s = raw.split(|&b| b == 0).next().unwrap_or(&[]);
            deps.needed.push(String::from_utf8_lossy(s).into_owned());
        }
    }
    Some(deps)
}

const LIB_DIRS: &[&str] = &[
    "lib",
    "usr/lib",
    "lib64",
    "usr/lib64",
    "lib/x86_64-linux-gnu",
    "usr/lib/x86_64-linux-gnu",
    "lib/aarch64-linux-gnu",
    "usr/lib/aarch64-linux-gnu",
];

/// Resolves `rel` inside `rootfs`, following symlinks *within* the rootfs (absolute targets
/// are rootfs-relative, never host paths). Returns the rootfs-relative path of the file.
fn resolve_in_rootfs(rootfs: &Path, rel: &str) -> Option<String> {
    let mut cur = rel.trim_start_matches('/').to_string();
    for _ in 0..32 {
        let p = rootfs.join(&cur);
        let meta = p.symlink_metadata().ok()?;
        if !meta.file_type().is_symlink() {
            return Some(cur);
        }
        let t = fs::read_link(&p).ok()?;
        let t = t.to_string_lossy();
        cur = if let Some(abs) = t.strip_prefix('/') {
            abs.to_string()
        } else {
            let parent = Path::new(&cur).parent().unwrap_or(Path::new(""));
            normalize(&parent.join(t.as_ref()))
        };
    }
    None
}

fn normalize(p: &Path) -> String {
    let mut out: Vec<String> = Vec::new();
    for c in p.components() {
        match c {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::Normal(s) => out.push(s.to_string_lossy().into_owned()),
            _ => {}
        }
    }
    out.join("/")
}

/// The rootfs-relative files a binary needs at runtime: its ELF interpreter and the transitive
/// `DT_NEEDED` libraries, each as `(path the loader opens, resolved file)`. Errors when the
/// interpreter or a library is missing from the rootfs.
pub fn elf_closure(rootfs: &Path, bin_rel: &str) -> Result<Vec<(String, String)>, String> {
    let mut out: Vec<(String, String)> = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut queue: Vec<String> = vec![bin_rel.trim_start_matches('/').to_string()];
    while let Some(rel) = queue.pop() {
        let real = resolve_in_rootfs(rootfs, &rel)
            .ok_or_else(|| format!("/{} is missing from the rootfs", rel))?;
        let data = fs::read(rootfs.join(&real)).map_err(|e| format!("read /{}: {}", real, e))?;
        let Some(deps) = elf_deps(&data) else { continue };
        if let Some(interp) = deps.interp {
            let irel = interp.trim_start_matches('/').to_string();
            if seen.insert(irel.clone()) {
                let ireal = resolve_in_rootfs(rootfs, &irel).ok_or_else(|| {
                    format!("/{} needs the ELF interpreter {}, which the rootfs lacks", rel, interp)
                })?;
                out.push((irel, ireal));
            }
        }
        for lib in deps.needed {
            // musl's libc is the interpreter itself
            let found = LIB_DIRS
                .iter()
                .map(|d| format!("{}/{}", d, lib))
                .find(|cand| resolve_in_rootfs(rootfs, cand).is_some())
                .ok_or_else(|| format!("/{} needs {}, which the rootfs lacks", rel, lib))?;
            if seen.insert(found.clone()) {
                let freal = resolve_in_rootfs(rootfs, &found).unwrap();
                out.push((found.clone(), freal.clone()));
                queue.push(freal);
            }
        }
    }
    Ok(out)
}

/// Copies the ELF closure of `bin_rel` (from `rootfs`) into `stage`, at the paths the loader
/// opens (plain files, no symlinks back into the rootfs).
pub fn copy_elf_closure(rootfs: &Path, bin_rel: &str, stage: &Path) -> Result<usize, String> {
    let closure = elf_closure(rootfs, bin_rel)?;
    for (open_path, real) in &closure {
        let dst: PathBuf = stage.join(open_path);
        if dst.symlink_metadata().is_ok() {
            continue;
        }
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {}", parent.display(), e))?;
        }
        fs::copy(rootfs.join(real), &dst)
            .map_err(|e| format!("copy /{} into initrd: {}", real, e))?;
    }
    Ok(closure.len())
}

fn is_safe_rel(rel: &str) -> bool {
    !rel.is_empty()
        && !rel.starts_with('/')
        && Path::new(rel)
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("graft-rootstock-{}-{}", tag, std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    /// A minimal ELF64 with PT_INTERP, one PT_LOAD and a PT_DYNAMIC naming `needed`.
    fn fake_elf(interp: Option<&str>, needed: &[&str]) -> Vec<u8> {
        let mut strtab = vec![0u8];
        let mut offs = Vec::new();
        for n in needed {
            offs.push(strtab.len() as u64);
            strtab.extend_from_slice(n.as_bytes());
            strtab.push(0);
        }
        let phnum = 3u16;
        let ph_start = 64usize;
        let data_start = ph_start + 56 * phnum as usize;
        let interp_bytes = interp.map(|i| [i.as_bytes(), &[0]].concat()).unwrap_or_default();
        let interp_off = data_start;
        let strtab_off = interp_off + interp_bytes.len();
        let dyn_off = strtab_off + strtab.len();
        let mut dynamic = Vec::new();
        for o in &offs {
            dynamic.extend_from_slice(&1u64.to_le_bytes());
            dynamic.extend_from_slice(&o.to_le_bytes());
        }
        dynamic.extend_from_slice(&5u64.to_le_bytes());
        dynamic.extend_from_slice(&(0x400000u64 + strtab_off as u64).to_le_bytes());
        dynamic.extend_from_slice(&[0u8; 16]);
        let total = dyn_off + dynamic.len();

        let mut d = vec![0u8; 64];
        d[..4].copy_from_slice(b"\x7fELF");
        d[4] = 2;
        d[5] = 1;
        d[0x20..0x28].copy_from_slice(&(ph_start as u64).to_le_bytes());
        d[0x36..0x38].copy_from_slice(&56u16.to_le_bytes());
        d[0x38..0x3a].copy_from_slice(&phnum.to_le_bytes());
        let ph = |t: u32, off: usize, vaddr: u64, sz: usize| {
            let mut p = vec![0u8; 56];
            p[..4].copy_from_slice(&t.to_le_bytes());
            p[8..16].copy_from_slice(&(off as u64).to_le_bytes());
            p[16..24].copy_from_slice(&vaddr.to_le_bytes());
            p[32..40].copy_from_slice(&(sz as u64).to_le_bytes());
            p
        };
        d.extend(ph(1, 0, 0x400000, total));
        d.extend(if interp.is_some() {
            ph(3, interp_off, 0, interp_bytes.len())
        } else {
            ph(4, 0, 0, 0)
        });
        d.extend(ph(2, dyn_off, 0x400000 + dyn_off as u64, dynamic.len()));
        d.extend(interp_bytes);
        d.extend(strtab);
        d.extend(dynamic);
        d
    }

    #[test]
    fn test_busybox_applets_from_paths_list() {
        let r = tmpdir("applets");
        fs::create_dir_all(r.join("bin")).unwrap();
        fs::create_dir_all(r.join("sbin")).unwrap();
        fs::create_dir_all(r.join("etc/busybox-paths.d")).unwrap();
        fs::write(r.join("bin/busybox"), "").unwrap();
        fs::write(r.join("sbin/modprobe"), "kmod").unwrap();
        fs::write(
            r.join("etc/busybox-paths.d/busybox"),
            "bin/ls\nsbin/switch_root\nsbin/modprobe\nusr/bin/[[\n../escape\n",
        )
        .unwrap();
        assert_eq!(install_busybox_applets(&r).unwrap(), 3);
        assert_eq!(fs::read_link(r.join("bin/ls")).unwrap(), Path::new("/bin/busybox"));
        assert_eq!(fs::read_link(r.join("usr/bin/[[")).unwrap(), Path::new("/bin/busybox"));
        assert!(r.join("sbin/switch_root").symlink_metadata().is_ok());
        assert_eq!(fs::read_to_string(r.join("sbin/modprobe")).unwrap(), "kmod");
        assert!(r.parent().unwrap().join("escape").symlink_metadata().is_err());
        let _ = fs::remove_dir_all(&r);
    }

    #[test]
    fn test_prune_keeps_populated_nix_store() {
        let r = tmpdir("prune");
        for d in ["work", "out", "graft-out", "nix/store/abc-foo"] {
            fs::create_dir_all(r.join(d)).unwrap();
        }
        prune_build_mountpoints(&r);
        assert!(!r.join("work").exists());
        assert!(!r.join("graft-out").exists());
        assert!(r.join("nix/store/abc-foo").exists());
        let _ = fs::remove_dir_all(&r);
    }

    #[test]
    fn test_elf_deps_and_closure() {
        let elf = fake_elf(Some("/lib/ld-musl-x86_64.so.1"), &["libc.musl-x86_64.so.1", "libz.so.1"]);
        assert_eq!(
            elf_deps(&elf).unwrap(),
            ElfDeps {
                interp: Some("/lib/ld-musl-x86_64.so.1".into()),
                needed: vec!["libc.musl-x86_64.so.1".into(), "libz.so.1".into()],
            }
        );
        assert_eq!(elf_deps(&fake_elf(None, &[])).unwrap(), ElfDeps::default());
        assert!(elf_deps(b"#!/bin/sh\n").is_none());

        let r = tmpdir("closure");
        fs::create_dir_all(r.join("bin")).unwrap();
        fs::create_dir_all(r.join("lib")).unwrap();
        fs::create_dir_all(r.join("usr/lib")).unwrap();
        fs::write(r.join("bin/busybox"), &elf).unwrap();
        fs::write(r.join("lib/ld-musl-x86_64.so.1"), fake_elf(None, &[])).unwrap();
        symlink("ld-musl-x86_64.so.1", r.join("lib/libc.musl-x86_64.so.1")).unwrap();
        fs::write(r.join("usr/lib/libz.so.1.3"), fake_elf(None, &[])).unwrap();
        // absolute symlinks are rootfs-relative, never host paths
        symlink("/usr/lib/libz.so.1.3", r.join("usr/lib/libz.so.1")).unwrap();

        let stage = r.join("stage");
        assert_eq!(copy_elf_closure(&r, "bin/busybox", &stage).unwrap(), 3);
        for p in ["lib/ld-musl-x86_64.so.1", "lib/libc.musl-x86_64.so.1", "usr/lib/libz.so.1"] {
            assert!(stage.join(p).symlink_metadata().unwrap().is_file(), "{}", p);
        }

        fs::remove_file(r.join("usr/lib/libz.so.1.3")).unwrap();
        let err = elf_closure(&r, "bin/busybox").unwrap_err();
        assert!(err.contains("libz.so.1"), "{}", err);
        let _ = fs::remove_dir_all(&r);
    }
}
