//! Minimal kernel-module closure for the Stage-1 initrd.
//!
//! Instead of copying the whole `/usr/lib/modules/<kver>` tree (hundreds of MB for
//! `linux-image-amd64`) into every initrd, this resolves the requested modules through
//! `modules.dep` / `modules.alias` / `modules.softdep` (generated at build time by `depmod`),
//! copies only that closure, decompresses `.ko.xz` / `.ko.zst` so busybox `modprobe` can load
//! them, and writes a matching `modules.dep` for the initrd.

use crate::fsx;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{Cursor, Read};
use std::path::Path;

pub struct ModuleClosure {
    /// Modules (by normalized name) in load order: soft pre-deps first, then requested ones
    pub load_order: Vec<String>,
    pub files: usize,
    pub bytes: u64,
}

fn normalize(name: &str) -> String {
    name.replace('-', "_")
}

fn module_name_from_path(path: &str) -> String {
    let base = path.rsplit('/').next().unwrap_or(path);
    let base = base
        .trim_end_matches(".xz")
        .trim_end_matches(".zst")
        .trim_end_matches(".gz");
    normalize(base.trim_end_matches(".ko"))
}

fn strip_compression(path: &str) -> String {
    path.trim_end_matches(".xz")
        .trim_end_matches(".zst")
        .trim_end_matches(".gz")
        .to_string()
}

struct ModIndex {
    /// name -> (relative path, deps as relative paths)
    deps: BTreeMap<String, (String, Vec<String>)>,
    aliases: BTreeMap<String, Vec<String>>,
    softdeps: BTreeMap<String, Vec<String>>,
    builtin: BTreeSet<String>,
}

fn load_index(moddir: &Path) -> Result<ModIndex, String> {
    let dep_text = fs::read_to_string(moddir.join("modules.dep"))
        .map_err(|e| format!("read {}/modules.dep: {}", moddir.display(), e))?;
    let mut deps = BTreeMap::new();
    for line in dep_text.lines() {
        let Some((m, rest)) = line.split_once(':') else { continue };
        let d: Vec<String> = rest.split_whitespace().map(|s| s.to_string()).collect();
        deps.insert(module_name_from_path(m), (m.trim().to_string(), d));
    }
    let mut aliases: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for line in fs::read_to_string(moddir.join("modules.alias")).unwrap_or_default().lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() == 3 && parts[0] == "alias" && !parts[1].contains('*') {
            aliases
                .entry(normalize(parts[1]))
                .or_default()
                .push(normalize(parts[2]));
        }
    }
    let mut softdeps: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for line in fs::read_to_string(moddir.join("modules.softdep")).unwrap_or_default().lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 3 || parts[0] != "softdep" {
            continue;
        }
        let mut pre = false;
        for p in &parts[2..] {
            match *p {
                "pre:" => pre = true,
                "post:" => pre = false,
                m if pre => softdeps.entry(normalize(parts[1])).or_default().push(normalize(m)),
                _ => {}
            }
        }
    }
    let builtin = fs::read_to_string(moddir.join("modules.builtin"))
        .unwrap_or_default()
        .lines()
        .map(module_name_from_path)
        .collect();
    Ok(ModIndex {
        deps,
        aliases,
        softdeps,
        builtin,
    })
}

fn resolve_name(idx: &ModIndex, name: &str) -> Option<String> {
    let n = normalize(name);
    if idx.deps.contains_key(&n) {
        return Some(n);
    }
    idx.aliases
        .get(&n)
        .and_then(|targets| targets.iter().find(|t| idx.deps.contains_key(*t)).cloned())
}

fn decompress(path: &Path) -> Result<Vec<u8>, String> {
    let bytes = fs::read(path).map_err(|e| format!("read {}: {}", path.display(), e))?;
    let name = path.to_string_lossy();
    let mut out = Vec::new();
    if name.ends_with(".xz") {
        lzma_rs::xz_decompress(&mut Cursor::new(&bytes), &mut out)
            .map_err(|e| format!("xz {}: {}", name, e))?;
    } else if name.ends_with(".zst") {
        let mut dec = ruzstd::StreamingDecoder::new(Cursor::new(&bytes))
            .map_err(|e| format!("zstd {}: {}", name, e))?;
        dec.read_to_end(&mut out).map_err(|e| format!("zstd {}: {}", name, e))?;
    } else if name.ends_with(".gz") {
        flate2::read::GzDecoder::new(Cursor::new(&bytes))
            .read_to_end(&mut out)
            .map_err(|e| format!("gz {}: {}", name, e))?;
    } else {
        out = bytes;
    }
    Ok(out)
}

/// Copies the closure of `wanted` from `src_moddir` into `dst_moddir`.
pub fn install_module_closure(
    src_moddir: &Path,
    dst_moddir: &Path,
    wanted: &[String],
) -> Result<ModuleClosure, String> {
    let idx = load_index(src_moddir)?;
    let mut load_order: Vec<String> = Vec::new();
    let mut needed: BTreeSet<String> = BTreeSet::new(); // relative paths

    let add = |name: &str, load_order: &mut Vec<String>, needed: &mut BTreeSet<String>| {
        let Some(n) = resolve_name(&idx, name) else { return false };
        let (path, deps) = &idx.deps[&n];
        needed.insert(path.clone());
        for d in deps {
            needed.insert(d.clone());
        }
        if !load_order.contains(&n) {
            load_order.push(n);
        }
        true
    };

    for w in wanted {
        let n = normalize(w);
        if idx.builtin.contains(&n) {
            continue;
        }
        if let Some(r) = resolve_name(&idx, &n) {
            for pre in idx.softdeps.get(&r).cloned().unwrap_or_default() {
                add(&pre, &mut load_order, &mut needed);
            }
        }
        if !add(&n, &mut load_order, &mut needed) {
            eprintln!("    [warn] initrd module '{}' not found for this kernel (skipped)", w);
        }
    }

    // Soft deps of dependencies (e.g. btrfs -> crc32c) are loaded explicitly as well
    let dep_names: Vec<String> = needed.iter().map(|p| module_name_from_path(p)).collect();
    for n in dep_names {
        for pre in idx.softdeps.get(&n).cloned().unwrap_or_default() {
            if let Some(r) = resolve_name(&idx, &pre) {
                let (path, deps) = &idx.deps[&r];
                needed.insert(path.clone());
                needed.extend(deps.iter().cloned());
                if !load_order.contains(&r) {
                    load_order.insert(0, r);
                }
            }
        }
    }

    let mut files = 0usize;
    let mut bytes = 0u64;
    for rel in &needed {
        let data = decompress(&src_moddir.join(rel))?;
        let dst = dst_moddir.join(strip_compression(rel));
        bytes += data.len() as u64;
        fsx::write(&dst, data).map_err(|e| format!("write {}: {}", dst.display(), e))?;
        files += 1;
    }

    // modules.dep for the initrd (uncompressed paths)
    let mut dep_out = String::new();
    for rel in &needed {
        let n = module_name_from_path(rel);
        let deps = idx.deps.get(&n).map(|(_, d)| d.clone()).unwrap_or_default();
        dep_out.push_str(&strip_compression(rel));
        dep_out.push(':');
        for d in deps {
            dep_out.push(' ');
            dep_out.push_str(&strip_compression(&d));
        }
        dep_out.push('\n');
    }
    fsx::write(dst_moddir.join("modules.dep"), dep_out).map_err(|e| e.to_string())?;
    for f in ["modules.builtin", "modules.builtin.modinfo", "modules.order"] {
        if src_moddir.join(f).exists() {
            let _ = fs::copy(src_moddir.join(f), dst_moddir.join(f));
        }
    }

    Ok(ModuleClosure {
        load_order,
        files,
        bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_closure_with_deps_softdeps_and_aliases() {
        let tmp = std::env::temp_dir().join(format!("graft-kmod-{}", std::process::id()));
        let src = tmp.join("src");
        let dst = tmp.join("dst");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(src.join("kernel/fs/btrfs")).unwrap();
        fs::create_dir_all(src.join("kernel/lib")).unwrap();
        fs::create_dir_all(src.join("kernel/crypto")).unwrap();
        fs::write(src.join("kernel/fs/btrfs/btrfs.ko"), "btrfs").unwrap();
        fs::write(src.join("kernel/lib/libcrc32c.ko"), "lib").unwrap();
        fs::write(src.join("kernel/crypto/crc32c_generic.ko"), "crc").unwrap();
        fs::write(
            src.join("modules.dep"),
            "kernel/fs/btrfs/btrfs.ko: kernel/lib/libcrc32c.ko\nkernel/lib/libcrc32c.ko:\nkernel/crypto/crc32c_generic.ko:\n",
        )
        .unwrap();
        fs::write(src.join("modules.alias"), "alias crc32c crc32c_generic\n").unwrap();
        fs::write(src.join("modules.softdep"), "softdep btrfs pre: crc32c\n").unwrap();
        fs::write(src.join("modules.builtin"), "kernel/fs/ext4/ext4.ko\n").unwrap();

        let c = install_module_closure(&src, &dst, &["btrfs".into(), "ext4".into(), "nope".into()])
            .unwrap();
        assert_eq!(c.load_order, vec!["crc32c_generic".to_string(), "btrfs".to_string()]);
        assert_eq!(c.files, 3);
        let dep = fs::read_to_string(dst.join("modules.dep")).unwrap();
        assert!(dep.contains("kernel/fs/btrfs/btrfs.ko: kernel/lib/libcrc32c.ko"));
        let _ = fs::remove_dir_all(&tmp);
    }
}
