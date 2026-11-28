use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GenerationManifest {
    pub id: u64,
    pub created_unix: u64,
    pub hostname: String,
    #[serde(default = "default_init_mode")]
    pub init_mode: String,
    #[serde(default)]
    pub disk_rootfs: bool,
    #[serde(default)]
    pub timezone: Option<String>,
    pub rootstock_domain: String,
    pub kernel_package: Option<String>,
    pub kernel_version: Option<String>,
    pub kernel_sha256: Option<String>,
    pub initramfs_sha256: String,
    pub initramfs_bytes: u64,
    pub initramfs_entries: usize,
    pub base_packages: BTreeMap<String, String>,
    pub isolated_apps: Vec<IsolatedAppRecord>,
    #[serde(default)]
    pub builds: Vec<String>,
    #[serde(default)]
    pub users: Vec<String>,
    #[serde(default)]
    pub services: Vec<String>,
    #[serde(default)]
    pub enable_units: Vec<String>,
    #[serde(default)]
    pub kernel_params: Vec<String>,
    #[serde(default)]
    pub root_device: Option<String>,
    #[serde(default)]
    pub root_fs_type: Option<String>,
    #[serde(default)]
    pub special_modes: BTreeMap<String, u32>,
    /// Non-root ownership recorded from package archives (`path -> (uid, gid)`)
    #[serde(default)]
    pub owners: BTreeMap<String, (u64, u64)>,
    /// `update-alternatives` links applied at build time (`name -> path`)
    #[serde(default)]
    pub alternatives: Vec<String>,
    /// Whether postinst-equivalent activation ran at build time (else at first boot)
    #[serde(default)]
    pub build_time_activation: bool,
    pub declarative_files: Vec<String>,
}

fn default_init_mode() -> String {
    "posix".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IsolatedAppRecord {
    pub domain: String,
    pub primary_pkg: String,
    pub env_hash: String,
    pub exposed_bins: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct GenerationStore {
    pub root: PathBuf,
}

impl GenerationStore {
    pub fn open(root: PathBuf) -> Result<Self, String> {
        fs::create_dir_all(root.join("generations"))
            .map_err(|e| format!("failed creating graft-os state dir: {}", e))?;
        Ok(Self { root })
    }

    pub fn default_root() -> PathBuf {
        if let Ok(p) = std::env::var("GRAFT_OS_STATE") {
            return PathBuf::from(p);
        }
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home).join(".graft-os");
        }
        PathBuf::from(".graft-os")
    }

    pub fn gen_dir(&self, id: u64) -> PathBuf {
        self.root.join("generations").join(id.to_string())
    }

    pub fn next_id(&self) -> u64 {
        self.list()
            .unwrap_or_default()
            .into_iter()
            .map(|m| m.id)
            .max()
            .unwrap_or(0)
            + 1
    }

    pub fn current_id(&self) -> Option<u64> {
        let link = self.root.join("current");
        let target = fs::read_link(link).ok()?;
        target
            .file_name()
            .and_then(|s| s.to_str())
            .and_then(|s| s.parse::<u64>().ok())
    }

    /// Atomically swaps the `current` symlink to point to `generations/<id>`.
    pub fn switch_to(&self, id: u64) -> Result<(), String> {
        let target_dir = self.gen_dir(id);
        if !target_dir.join("manifest.json").exists() {
            return Err(format!("generation {} does not exist", id));
        }
        let tmp_link = self
            .root
            .join(format!(".current-tmp-{}", std::process::id()));
        if tmp_link.symlink_metadata().is_ok() {
            let _ = fs::remove_file(&tmp_link);
        }
        let rel_target = PathBuf::from("generations").join(id.to_string());
        symlink(&rel_target, &tmp_link)
            .map_err(|e| format!("failed creating generation symlink: {}", e))?;
        fs::rename(&tmp_link, self.root.join("current"))
            .map_err(|e| format!("failed atomic generation switch: {}", e))?;
        Ok(())
    }

    pub fn load_manifest(&self, id: u64) -> Result<GenerationManifest, String> {
        let path = self.gen_dir(id).join("manifest.json");
        let data = fs::read_to_string(&path)
            .map_err(|e| format!("failed reading {}: {}", path.display(), e))?;
        serde_json::from_str(&data)
            .map_err(|e| format!("failed parsing {}: {}", path.display(), e))
    }

    pub fn list(&self) -> Result<Vec<GenerationManifest>, String> {
        let mut out = Vec::new();
        let dir = self.root.join("generations");
        if let Ok(rd) = fs::read_dir(&dir) {
            for entry in rd.flatten() {
                let mpath = entry.path().join("manifest.json");
                if mpath.exists() {
                    if let Ok(data) = fs::read_to_string(&mpath) {
                        if let Ok(m) = serde_json::from_str::<GenerationManifest>(&data) {
                            out.push(m);
                        }
                    }
                }
            }
        }
        out.sort_by_key(|m| m.id);
        Ok(out)
    }

    pub fn rollback(&self, target: Option<u64>) -> Result<u64, String> {
        let gens = self.list()?;
        if gens.is_empty() {
            return Err("no generations available".to_string());
        }
        let chosen = match target {
            Some(id) => id,
            None => {
                let cur = self.current_id().unwrap_or(0);
                gens.iter()
                    .rev()
                    .find(|m| m.id < cur)
                    .map(|m| m.id)
                    .ok_or_else(|| format!("no previous generation before #{}", cur))?
            }
        };
        self.switch_to(chosen)?;
        Ok(chosen)
    }

    /// Removes old generations while always preserving the active generation and the latest `keep` generations.
    pub fn gc(&self, keep: usize, dry_run: bool) -> Result<Vec<u64>, String> {
        let gens = self.list()?;
        let cur = self.current_id();
        let keep_count = keep.max(1);
        let cutoff = gens.len().saturating_sub(keep_count);
        let mut removed = Vec::new();
        for m in &gens[..cutoff] {
            if cur == Some(m.id) {
                continue;
            }
            removed.push(m.id);
            if !dry_run {
                let _ = fs::remove_dir_all(self.gen_dir(m.id));
            }
        }
        Ok(removed)
    }
}

pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn render_diff(a: &GenerationManifest, b: &GenerationManifest) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "Generation Diff: #{} ({}) -> #{} ({})\n",
        a.id, a.hostname, b.id, b.hostname
    ));
    if a.hostname != b.hostname {
        out.push_str(&format!("  hostname : {} -> {}\n", a.hostname, b.hostname));
    }
    if a.kernel_version != b.kernel_version {
        out.push_str(&format!(
            "  kernel   : {:?} -> {:?}\n",
            a.kernel_version, b.kernel_version
        ));
    }
    if a.initramfs_sha256 != b.initramfs_sha256 {
        out.push_str(&format!(
            "  initramfs: {} -> {}\n",
            &a.initramfs_sha256[..12],
            &b.initramfs_sha256[..12]
        ));
    }

    let mut added = Vec::new();
    let mut removed = Vec::new();
    let mut changed = Vec::new();

    for (k, vb) in &b.base_packages {
        match a.base_packages.get(k) {
            None => added.push(format!("+ {} {}", k, vb)),
            Some(va) if va != vb => changed.push(format!("~ {} {} -> {}", k, va, vb)),
            _ => {}
        }
    }
    for (k, va) in &a.base_packages {
        if !b.base_packages.contains_key(k) {
            removed.push(format!("- {} {}", k, va));
        }
    }

    if !added.is_empty() || !removed.is_empty() || !changed.is_empty() {
        out.push_str("  base packages:\n");
        for line in added.into_iter().chain(removed).chain(changed) {
            out.push_str(&format!("    {}\n", line));
        }
    }

    let apps_a: Vec<String> = a
        .isolated_apps
        .iter()
        .map(|x| format!("{}:{}", x.domain, x.primary_pkg))
        .collect();
    let apps_b: Vec<String> = b
        .isolated_apps
        .iter()
        .map(|x| format!("{}:{}", x.domain, x.primary_pkg))
        .collect();
    if apps_a != apps_b {
        out.push_str(&format!("  isolated apps: {:?} -> {:?}\n", apps_a, apps_b));
    }
    if a.services != b.services {
        out.push_str(&format!("  services : {:?} -> {:?}\n", a.services, b.services));
    }

    out
}

pub fn save_manifest(dir: &Path, manifest: &GenerationManifest) -> Result<(), String> {
    let json = serde_json::to_string_pretty(manifest)
        .map_err(|e| format!("serialize manifest: {}", e))?;
    fs::write(dir.join("manifest.json"), json + "\n")
        .map_err(|e| format!("write manifest.json: {}", e))
}
