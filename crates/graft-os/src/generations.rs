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

fn default_app_mode() -> String {
    "isolate".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IsolatedAppRecord {
    pub domain: String,
    pub primary_pkg: String,
    pub env_hash: String,
    pub exposed_bins: Vec<String>,
    #[serde(default = "default_app_mode")]
    pub mode: String,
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

/// First `n` characters of a hash (never panics on short/empty strings).
pub fn short_hash(h: &str, n: usize) -> &str {
    match h.char_indices().nth(n) {
        Some((i, _)) => &h[..i],
        None => h,
    }
}

/// `+ x` / `- x` lines for two string collections (order-insensitive).
fn set_diff<'a>(
    a: impl IntoIterator<Item = &'a String>,
    b: impl IntoIterator<Item = &'a String>,
) -> Vec<String> {
    let a: std::collections::BTreeSet<&String> = a.into_iter().collect();
    let b: std::collections::BTreeSet<&String> = b.into_iter().collect();
    let mut out: Vec<String> = b.difference(&a).map(|x| format!("+ {}", x)).collect();
    out.extend(a.difference(&b).map(|x| format!("- {}", x)));
    out
}

/// `+ name ver` / `- name ver` / `~ name old -> new` lines between two name -> version maps.
pub fn package_changes(
    a: &BTreeMap<String, String>,
    b: &BTreeMap<String, String>,
) -> (Vec<String>, Vec<String>, Vec<String>) {
    let mut added = Vec::new();
    let mut removed = Vec::new();
    let mut changed = Vec::new();
    for (k, vb) in b {
        match a.get(k) {
            None => added.push(format!("+ {} {}", k, vb)),
            Some(va) if va != vb => changed.push(format!("~ {} {} -> {}", k, va, vb)),
            _ => {}
        }
    }
    for (k, va) in a {
        if !b.contains_key(k) {
            removed.push(format!("- {} {}", k, va));
        }
    }
    (added, removed, changed)
}

/// Indented section listing [`package_changes`]; empty when nothing changed.
pub fn render_package_changes(
    label: &str,
    a: &BTreeMap<String, String>,
    b: &BTreeMap<String, String>,
) -> String {
    let (added, removed, changed) = package_changes(a, b);
    if added.is_empty() && removed.is_empty() && changed.is_empty() {
        return String::new();
    }
    let mut out = format!(
        "  {} ({} added, {} removed, {} changed):\n",
        label,
        added.len(),
        removed.len(),
        changed.len()
    );
    for line in added.into_iter().chain(removed).chain(changed) {
        out.push_str(&format!("    {}\n", line));
    }
    out
}

pub fn render_diff(a: &GenerationManifest, b: &GenerationManifest) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "Generation Diff: #{} ({}) -> #{} ({})\n",
        a.id, a.hostname, b.id, b.hostname
    ));
    let mut scalar = |label: &str, va: String, vb: String| {
        if va != vb {
            out.push_str(&format!("  {:<9}: {} -> {}\n", label, va, vb));
        }
    };
    scalar("hostname", a.hostname.clone(), b.hostname.clone());
    scalar(
        "rootstock",
        a.rootstock_domain.clone(),
        b.rootstock_domain.clone(),
    );
    let opt = |o: &Option<String>| o.clone().unwrap_or_else(|| "-".to_string());
    scalar("kernel", opt(&a.kernel_version), opt(&b.kernel_version));
    scalar("timezone", opt(&a.timezone), opt(&b.timezone));
    scalar("init", a.init_mode.clone(), b.init_mode.clone());
    scalar("root", opt(&a.root_device), opt(&b.root_device));
    scalar(
        "initramfs",
        short_hash(&a.initramfs_sha256, 12).to_string(),
        short_hash(&b.initramfs_sha256, 12).to_string(),
    );

    out.push_str(&render_package_changes(
        "base packages",
        &a.base_packages,
        &b.base_packages,
    ));

    let apps = |m: &GenerationManifest| -> Vec<String> {
        m.isolated_apps
            .iter()
            .map(|x| format!("{}({}:{})", x.mode, x.domain, x.primary_pkg))
            .collect()
    };
    let (apps_a, apps_b) = (apps(a), apps(b));
    let sections: [(&str, Vec<String>); 8] = [
        ("isolated apps", set_diff(&apps_a, &apps_b)),
        ("services", set_diff(&a.services, &b.services)),
        ("systemd units", set_diff(&a.enable_units, &b.enable_units)),
        ("users", set_diff(&a.users, &b.users)),
        ("kernel params", set_diff(&a.kernel_params, &b.kernel_params)),
        ("builds", set_diff(&a.builds, &b.builds)),
        ("alternatives", set_diff(&a.alternatives, &b.alternatives)),
        ("files", set_diff(&a.declarative_files, &b.declarative_files)),
    ];
    for (label, lines) in sections {
        if lines.is_empty() {
            continue;
        }
        out.push_str(&format!("  {}:\n", label));
        for line in lines {
            out.push_str(&format!("    {}\n", line));
        }
    }
    out
}

pub fn save_manifest(dir: &Path, manifest: &GenerationManifest) -> Result<(), String> {
    let json = serde_json::to_string_pretty(manifest)
        .map_err(|e| format!("serialize manifest: {}", e))?;
    fs::write(dir.join("manifest.json"), json + "\n")
        .map_err(|e| format!("write manifest.json: {}", e))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest(id: u64) -> GenerationManifest {
        GenerationManifest {
            id,
            created_unix: 0,
            hostname: "box".into(),
            init_mode: "posix".into(),
            disk_rootfs: false,
            timezone: None,
            rootstock_domain: "debian:trixie:x86_64".into(),
            kernel_package: None,
            kernel_version: Some("6.12".into()),
            kernel_sha256: None,
            initramfs_sha256: String::new(),
            initramfs_bytes: 0,
            initramfs_entries: 0,
            base_packages: BTreeMap::new(),
            isolated_apps: Vec::new(),
            builds: Vec::new(),
            users: Vec::new(),
            services: Vec::new(),
            enable_units: Vec::new(),
            kernel_params: Vec::new(),
            root_device: None,
            root_fs_type: None,
            special_modes: BTreeMap::new(),
            owners: BTreeMap::new(),
            alternatives: Vec::new(),
            build_time_activation: false,
            declarative_files: Vec::new(),
        }
    }

    fn store() -> (GenerationStore, PathBuf) {
        let root = std::env::temp_dir().join(format!(
            "graft-os-gen-test-{}-{}",
            std::process::id(),
            now_unix_nanos()
        ));
        let _ = fs::remove_dir_all(&root);
        (GenerationStore::open(root.clone()).unwrap(), root)
    }

    fn now_unix_nanos() -> u128 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    }

    fn add(store: &GenerationStore, id: u64) {
        let dir = store.gen_dir(id);
        fs::create_dir_all(&dir).unwrap();
        save_manifest(&dir, &manifest(id)).unwrap();
    }

    #[test]
    fn switch_rollback_and_gc_keep_the_active_generation() {
        let (st, root) = store();
        for id in 1..=4 {
            add(&st, id);
        }
        assert_eq!(st.next_id(), 5);
        st.switch_to(4).unwrap();
        assert_eq!(st.current_id(), Some(4));
        assert!(st.switch_to(9).is_err());
        assert_eq!(st.rollback(None).unwrap(), 3);
        assert_eq!(st.current_id(), Some(3));
        st.switch_to(1).unwrap();
        assert!(st.rollback(None).is_err(), "nothing before #1");

        // keep=2 keeps #3, #4 and the active #1.
        let dry = st.gc(2, true).unwrap();
        assert_eq!(dry, vec![2]);
        assert!(st.gen_dir(2).exists());
        assert_eq!(st.gc(2, false).unwrap(), vec![2]);
        let ids: Vec<u64> = st.list().unwrap().iter().map(|m| m.id).collect();
        assert_eq!(ids, vec![1, 3, 4]);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn diff_covers_packages_services_users_and_short_hashes() {
        let mut a = manifest(1);
        let mut b = manifest(2);
        a.base_packages.insert("bash".into(), "5.2".into());
        a.base_packages.insert("vim".into(), "9.0".into());
        b.base_packages.insert("bash".into(), "5.3".into());
        b.base_packages.insert("jq".into(), "1.7".into());
        b.services.push("sshd".into());
        a.users.push("alice".into());
        b.kernel_params.push("quiet".into());
        b.initramfs_sha256 = "abc".into(); // shorter than 12: must not panic
        let d = render_diff(&a, &b);
        assert!(d.contains("+ jq 1.7"), "{}", d);
        assert!(d.contains("- vim 9.0"));
        assert!(d.contains("~ bash 5.2 -> 5.3"));
        assert!(d.contains("services:\n    + sshd"));
        assert!(d.contains("users:\n    - alice"));
        assert!(d.contains("kernel params:\n    + quiet"));
        assert!(d.contains("initramfs:  -> abc"));
        assert!(!d.contains("hostname"));
    }
}
