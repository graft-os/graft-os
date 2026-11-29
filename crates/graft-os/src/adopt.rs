//! `graft-os adopt`: declaratively manage an *existing* Debian/Ubuntu (or any systemd) install
//! from a `system { ... }` file, without replacing its root filesystem.
//!
//! The host keeps its own package manager, kernel and boot setup. graft-os owns only what the
//! system file declares on top of it:
//!
//! * `files`, `vars`, timezone, locale and (when set explicitly) the hostname
//! * `services` as `graft-<name>.service` systemd units (+ `enable_units` wants links)
//! * `apps` (`isolate ...`, any ABI domain incl. Nix) under `/opt/graft/apps/<hash>` with
//!   `/usr/local/bin` shims, and `builds` (same-domain builds into `/usr/local`)
//! * `users` (created when missing, groups added; never deleted)
//! * optionally the Rootstock packages via the host's apt (`--apt`)
//!
//! Every apply renders the managed state into a staging tree and reconciles the host against
//! the previous generation's manifest: new files are written atomically, pre-existing host
//! files are backed up the first time graft-os takes them over, files that are no longer
//! declared are removed (and their originals restored), and files changed behind graft-os'
//! back are reported as drift instead of being silently overwritten. Generations live under
//! `<root>/var/lib/graft-os/adopt` and support `rollback` and `release` (hand everything back).

use crate::fsx;
use crate::image::{self, BuildSystemOptions, EnvResolver};
use crate::services::{self, CompiledService};
use crate::systemd;
use graft::builder;
use graft::lang::eval::SystemSpec;
use graft::store::{sha256_hex, Store};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

const APPS_ROOT: &str = "opt/graft/apps";
const STATE_REL: &str = "var/lib/graft-os/adopt";
/// The default hostname of a `system {}` without one: adopt leaves the host's name alone then.
const DEFAULT_HOSTNAME: &str = "graftos";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Entry {
    File { sha256: String, mode: u32 },
    Symlink { target: String },
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AdoptManifest {
    pub generation: u64,
    pub created_unix: u64,
    pub source: String,
    /// Managed files and symlinks, by path relative to the root.
    pub files: BTreeMap<String, Entry>,
    /// Managed immutable directory trees (`opt/graft/apps/<hash>`).
    pub trees: BTreeSet<String>,
    /// App trees no longer declared but kept on disk so earlier generations can be rolled back
    /// to (deleted by `graft-os adopt gc` or `release`).
    #[serde(default)]
    pub retired_trees: BTreeSet<String>,
    /// Directories graft-os created (removed again once nothing managed lives in them).
    #[serde(default)]
    pub created_dirs: BTreeSet<String>,
    /// Paths that existed before graft-os took them over (originals are in `backups/`).
    pub backed_up: BTreeSet<String>,
    /// `graft-<name>.service` units this generation declares.
    pub services: Vec<CompiledService>,
    pub users_created: Vec<String>,
    pub apt_installed: Vec<String>,
    pub exposed_bins: Vec<String>,
}

pub struct AdoptOptions {
    pub root: PathBuf,
    pub base_dir: PathBuf,
    pub dry_run: bool,
    /// Install missing Rootstock packages with the host's apt.
    pub apt: bool,
    /// Overwrite managed files that were modified outside graft-os.
    pub force: bool,
    /// Restart changed services after applying.
    pub restart: bool,
    pub refresh: bool,
}

impl AdoptOptions {
    /// Live mode acts on the running system (systemctl, useradd, apt). With `--root DIR` the
    /// managed tree is only reconciled into that directory, which is how it is tested.
    fn live(&self) -> bool {
        self.root == Path::new("/")
    }
}

/// Everything the declared system wants on the host, rendered under `stage`.
pub struct RenderedState {
    pub services: Vec<CompiledService>,
    pub exposed_bins: Vec<String>,
    pub notes: Vec<String>,
}

/// Renders the managed part of `spec` into an empty staging directory.
pub fn render(spec: &SystemSpec, stage: &Path, opts: &AdoptOptions) -> Result<RenderedState, String> {
    let mut notes = Vec::new();
    fs::create_dir_all(stage.join("etc")).map_err(|e| format!("mkdir stage: {}", e))?;

    if spec.hostname != DEFAULT_HOSTNAME {
        crate::fsx::write(stage.join("etc/hostname"), format!("{}\n", spec.hostname))
            .map_err(|e| format!("write /etc/hostname: {}", e))?;
    } else {
        notes.push("hostname not declared: leaving the host's /etc/hostname alone".into());
    }
    systemd::write_timezone(stage, spec.timezone.as_deref())?;
    if let Some(loc) = &spec.locale {
        systemd::write_locale_config(stage, loc)?;
    }
    systemd::write_environment_d(stage, &spec.vars)?;
    systemd::write_modules_load(stage, &spec.kernel_modules.boot)?;
    if !spec.vars.is_empty() {
        let mut prof = String::new();
        for (k, v) in &spec.vars {
            prof.push_str(&format!("export {}='{}'\n", k, v.replace('\'', "'\\''")));
        }
        crate::fsx::write(stage.join("etc/profile.d/00-graft-vars.sh"), prof)
            .map_err(|e| format!("write graft-vars.sh: {}", e))?;
    }
    for (path, content) in &spec.files {
        let rel = path.trim_start_matches('/');
        if !safe_rel(rel) || is_state_path(rel) {
            return Err(format!("refusing to manage file path '{}'", path));
        }
        let target = stage.join(rel);
        if let Some(p) = target.parent() {
            fs::create_dir_all(p).map_err(|e| format!("mkdir {}: {}", p.display(), e))?;
        }
        crate::fsx::write(&target, content).map_err(|e| format!("write '{}': {}", path, e))?;
    }

    // Services -> native systemd units, enabled through tracked wants links.
    let compiled = services::compile_services(&spec.services)?;
    let units = stage.join("etc/systemd/system");
    let wants = units.join("multi-user.target.wants");
    if !compiled.is_empty() || !spec.enable_units.is_empty() {
        fs::create_dir_all(&wants).map_err(|e| format!("mkdir {}: {}", wants.display(), e))?;
    }
    for svc in &compiled {
        let unit = format!("graft-{}.service", svc.name);
        crate::fsx::write(units.join(&unit), systemd::render_service_unit(svc, ""))
            .map_err(|e| format!("write {}: {}", unit, e))?;
        if svc.enabled {
            symlink(format!("/etc/systemd/system/{}", unit), wants.join(&unit))
                .map_err(|e| format!("link {}: {}", unit, e))?;
        }
    }
    for unit in &spec.enable_units {
        if unit.contains('/') || !unit.contains('.') {
            return Err(format!("invalid enable_units entry '{}'", unit));
        }
        let target = systemd::resolve_systemd_unit_path(&opts.root, unit);
        symlink(&target, wants.join(unit)).map_err(|e| format!("link {}: {}", unit, e))?;
    }
    if !spec.user_units.is_empty() {
        notes.push(format!(
            "user_units ({}) are not managed by adopt; enable them with `systemctl --user enable`",
            spec.user_units.join(", ")
        ));
    }

    // Isolated & sandboxed apps and builds need the CAS.
    let any_sandbox = spec.apps.iter().any(|a| a.is_sandbox());
    let any_host_shell = spec
        .apps
        .iter()
        .any(|a| a.sandbox_options().is_some_and(|o| o.host_shell));
    let mut exposed_bins = Vec::new();
    if !spec.apps.is_empty() || !spec.builds.is_empty() {
        let cas = Store::open(Store::default_root())?;
        let bopts = BuildSystemOptions {
            base_dir: opts.base_dir.clone(),
            init_bin: None,
            exec_bin: None,
            refresh: opts.refresh,
            skip_kernel: true,
            lock: None,
        };
        if any_sandbox {
            let exec_src = graft::runtime::sandbox::find_graft_exec_binary(None).ok_or_else(|| {
                "`graft-exec` binary is required when `sandbox(...)` apps are declared in `adopt`.\n\
                 Build it with `cargo build --release -p graft-exec`."
                    .to_string()
            })?;
            let exec_dst = stage.join("opt/graft/bin/graft-exec");
            if let Some(parent) = exec_dst.parent() {
                fs::create_dir_all(parent).map_err(|e| format!("mkdir /opt/graft/bin: {}", e))?;
            }
            fs::copy(&exec_src, &exec_dst)
                .map_err(|e| format!("install /opt/graft/bin/graft-exec: {}", e))?;
            let _ = fs::set_permissions(&exec_dst, fs::Permissions::from_mode(0o755));

            let sysctl_p = stage.join("etc/sysctl.d/90-graft-userns.conf");
            if let Some(parent) = sysctl_p.parent() {
                let _ = fs::create_dir_all(parent);
            }
            fsx::write(&sysctl_p, graft::runtime::sandbox::render_userns_sysctl())
                .map_err(|e| format!("write 90-graft-userns.conf: {}", e))?;
            let aa_p = stage.join("etc/apparmor.d/graft-bwrap");
            if let Some(parent) = aa_p.parent() {
                let _ = fs::create_dir_all(parent);
            }
            fsx::write(&aa_p, graft::runtime::sandbox::render_bwrap_apparmor_profile())
                .map_err(|e| format!("write apparmor graft-bwrap: {}", e))?;
        }
        if any_host_shell {
            let unit_dir = stage.join("usr/lib/systemd/user");
            fs::create_dir_all(&unit_dir).map_err(|e| format!("mkdir systemd user dir: {}", e))?;
            fsx::write(
                unit_dir.join("graft-hostd.socket"),
                graft::runtime::sandbox::render_hostd_systemd_socket(),
            )
            .map_err(|e| format!("write graft-hostd.socket: {}", e))?;
            fsx::write(
                unit_dir.join("graft-hostd.service"),
                graft::runtime::sandbox::render_hostd_systemd_service("/opt/graft/bin/graft-exec"),
            )
            .map_err(|e| format!("write graft-hostd.service: {}", e))?;
            let wants = stage.join("etc/systemd/user/sockets.target.wants");
            fs::create_dir_all(&wants).map_err(|e| format!("mkdir sockets.target.wants: {}", e))?;
            let link = wants.join("graft-hostd.socket");
            if link.symlink_metadata().is_ok() {
                let _ = fs::remove_file(&link);
            }
            symlink("/usr/lib/systemd/user/graft-hostd.socket", &link)
                .map_err(|e| format!("enable graft-hostd.socket: {}", e))?;
        }

        let mut resolver = EnvResolver::new(&cas, &bopts);
        let apps_abs = format!("/{}", APPS_ROOT);
        let host_graphics_domain = graft::registry::solver::detect_host_graphics_domain();
        for (idx, app) in spec.apps.iter().enumerate() {
            let primary = app.primary_pkg.clone().unwrap_or_else(|| format!("app-{}", idx));
            let key = format!("app-{}-{}", idx, primary);
            let locked = if let Some(sopts) = app.sandbox_options() {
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
            if !app.is_sandbox()
                && !graft::registry::solver::domain_matches_host_graphics(
                    &locked.domain,
                    host_graphics_domain.as_deref(),
                )
            {
                let gui_pkgs = graft::registry::solver::detect_gui_or_gpu_packages(
                    locked.packages.iter().map(|p| &p.name),
                );
                if !gui_pkgs.is_empty() {
                    return Err(format!(
                        "adopt app '{}' ({}) uses `isolate(...)` across host graphics domain ({}) and pulls GUI/GPU libraries ({}).\n\
                         Use `sandbox(...)` instead of `isolate(...)` so it runs inside a canonical FHS namespace.",
                        primary,
                        locked.domain,
                        host_graphics_domain.as_deref().unwrap_or("unknown"),
                        gui_pkgs.join(", ")
                    ));
                }
            }
            let (base_hash, base_rootfs) =
                cas.materialize_fhs_env(&locked.domain, &locked.packages)?;
            let mut wanted: Vec<String> = Vec::new();
            for lp in &locked.packages {
                if locked.roots.contains(&lp.name) {
                    wanted.extend(cas.list_package_bins(&lp.sha256));
                }
            }
            let bins = if let Some(sopts) = app.sandbox_options() {
                let (act_hash, act_rootfs) =
                    graft::runtime::sandbox::materialize_activated_sandbox_rootfs(
                        &cas.root,
                        &base_hash,
                        &base_rootfs,
                    )?;
                let embedded = stage.join(APPS_ROOT).join(&act_hash);
                image::copy_rootfs_into_staging(&act_rootfs, &embedded)?;
                let app_prefix = format!("{}/{}", apps_abs, act_hash);
                let spec_dir_host = embedded.join(".graft-specs");
                let spec_dir_runtime = format!("{}/.graft-specs", app_prefix);
                let exposed = graft::runtime::sandbox::write_sandbox_shims(
                    &stage.join("usr/local/bin"),
                    &spec_dir_host,
                    &spec_dir_runtime,
                    &embedded,
                    &[app_prefix],
                    &[
                        "/opt/graft/bin/graft-exec".to_string(),
                        "graft-exec".to_string(),
                    ],
                    Some(&wanted),
                    sopts,
                    &[],
                )?;
                graft::runtime::sandbox::export_sandbox_assets(
                    &stage.join("usr/local/share"),
                    &embedded,
                    "/usr/local/bin",
                    &exposed,
                )?;
                exposed
            } else {
                let embedded = stage.join(APPS_ROOT).join(&base_hash);
                image::copy_rootfs_into_staging(&base_rootfs, &embedded)?;
                let exposed = image::install_in_os_shims_at(
                    stage,
                    &embedded,
                    &apps_abs,
                    &base_hash,
                    Some(&wanted),
                )?;
                image::install_app_desktop_assets(stage, &embedded, &exposed)?;
                exposed
            };
            exposed_bins.extend(bins);
        }
        for b in &spec.builds {
            let tc = b
                .toolchain
                .as_ref()
                .ok_or_else(|| format!("system build '{}' requires `toolchain`", b.name))?;
            let tc_locked = resolver.env(&format!("build-tc-{}", b.name), tc)?;
            let res = builder::run_build(b, &tc_locked, &opts.base_dir, &cas, None)?;
            if tc.domain == spec.base.domain {
                image::install_build_output_into_rootfs(&res.output_dir, stage)?;
                exposed_bins.extend(image::list_bins(&res.output_dir));
            } else {
                let (tc_hash, tc_rootfs) = cas.materialize_fhs_env(&tc_locked.domain, &tc_locked.packages)?;
                let hash = format!("{}-{}", &tc_hash[..12], &res.output_ca_hash[..12]);
                let embedded = stage.join(APPS_ROOT).join(&hash);
                image::copy_rootfs_into_staging(&tc_rootfs, &embedded)?;
                image::copy_rootfs_into_staging(&res.output_dir, &embedded)?;
                let out_bins = image::list_bins(&res.output_dir);
                exposed_bins.extend(image::install_in_os_shims_at(stage, &embedded, &apps_abs, &hash, Some(&out_bins))?);
            }
        }
    }
    exposed_bins.sort();
    exposed_bins.dedup();
    Ok(RenderedState {
        services: compiled,
        exposed_bins,
        notes,
    })
}

fn safe_rel(rel: &str) -> bool {
    !rel.is_empty()
        && Path::new(rel)
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
}

fn is_state_path(rel: &str) -> bool {
    rel == STATE_REL || rel.starts_with(&format!("{}/", STATE_REL))
}

/// Desired state of a staged tree: plain entries plus immutable app trees.
fn scan_stage(stage: &Path) -> Result<(BTreeMap<String, Entry>, BTreeSet<String>), String> {
    let mut files = BTreeMap::new();
    let mut trees = BTreeSet::new();
    if let Ok(rd) = fs::read_dir(stage.join(APPS_ROOT)) {
        for e in rd.flatten() {
            trees.insert(format!("{}/{}", APPS_ROOT, e.file_name().to_string_lossy()));
        }
    }
    walk(stage, stage, &trees, &mut files)?;
    Ok((files, trees))
}

fn walk(
    root: &Path,
    dir: &Path,
    trees: &BTreeSet<String>,
    out: &mut BTreeMap<String, Entry>,
) -> Result<(), String> {
    let rd = fs::read_dir(dir).map_err(|e| format!("read {}: {}", dir.display(), e))?;
    for e in rd.flatten() {
        let p = e.path();
        let rel = p.strip_prefix(root).unwrap().to_string_lossy().to_string();
        if trees.contains(&rel) {
            continue;
        }
        let m = p.symlink_metadata().map_err(|e| format!("stat {}: {}", p.display(), e))?;
        if m.file_type().is_symlink() {
            let t = fs::read_link(&p).map_err(|e| format!("readlink {}: {}", p.display(), e))?;
            out.insert(rel, Entry::Symlink { target: t.to_string_lossy().to_string() });
        } else if m.is_dir() {
            walk(root, &p, trees, out)?;
        } else if m.is_file() {
            let bytes = fs::read(&p).map_err(|e| format!("read {}: {}", p.display(), e))?;
            out.insert(rel, Entry::File { sha256: sha256_hex(&bytes), mode: m.mode() & 0o7777 });
        }
    }
    Ok(())
}

/// What is at `root/rel` right now, if anything.
fn current_entry(root: &Path, rel: &str) -> Option<Entry> {
    let p = root.join(rel);
    let m = p.symlink_metadata().ok()?;
    if m.file_type().is_symlink() {
        Some(Entry::Symlink { target: fs::read_link(&p).ok()?.to_string_lossy().to_string() })
    } else if m.is_file() {
        Some(Entry::File { sha256: sha256_hex(&fs::read(&p).ok()?), mode: m.mode() & 0o7777 })
    } else {
        None
    }
}

fn same_content(a: &Entry, b: &Entry) -> bool {
    match (a, b) {
        (Entry::File { sha256: x, .. }, Entry::File { sha256: y, .. }) => x == y,
        (Entry::Symlink { target: x }, Entry::Symlink { target: y }) => x == y,
        _ => false,
    }
}

/// Desired managed entries of a staged tree, by root-relative path.
type DesiredFiles = BTreeMap<String, Entry>;

#[derive(Debug, Default)]
pub struct Plan {
    pub add: Vec<String>,
    pub change: Vec<String>,
    pub remove: Vec<String>,
    /// Pre-existing host files graft-os would take over (backed up first).
    pub take_over: Vec<String>,
    /// Managed files modified outside graft-os since the last apply.
    pub drift: Vec<String>,
    pub add_trees: Vec<String>,
    pub remove_trees: Vec<String>,
}

pub fn plan(
    root: &Path,
    stage: &Path,
    prev: Option<&AdoptManifest>,
) -> Result<(Plan, DesiredFiles, BTreeSet<String>), String> {
    let (desired, trees) = scan_stage(stage)?;
    let empty = AdoptManifest::default();
    let prev = prev.unwrap_or(&empty);
    let mut p = Plan::default();
    for (rel, want) in &desired {
        let cur = current_entry(root, rel);
        match (prev.files.get(rel), &cur) {
            (Some(recorded), Some(c)) if !same_content(recorded, c) => p.drift.push(rel.clone()),
            (Some(recorded), None) => {
                let _ = recorded;
                p.add.push(rel.clone());
                continue;
            }
            _ => {}
        }
        match (&cur, prev.files.contains_key(rel)) {
            (None, _) => p.add.push(rel.clone()),
            (Some(c), true) if !same_content(c, want) || entry_mode(c) != entry_mode(want) => {
                p.change.push(rel.clone())
            }
            (Some(_), true) => {}
            (Some(c), false) => {
                if root.join(rel).is_dir() {
                    return Err(format!("/{} is a directory on the host; cannot manage it as a file", rel));
                }
                if !same_content(c, want) || entry_mode(c) != entry_mode(want) {
                    p.change.push(rel.clone());
                }
                p.take_over.push(rel.clone());
            }
        }
    }
    for (rel, recorded) in &prev.files {
        if desired.contains_key(rel) {
            continue;
        }
        match current_entry(root, rel) {
            Some(c) if !same_content(recorded, &c) => p.drift.push(rel.clone()),
            Some(_) => p.remove.push(rel.clone()),
            None => {}
        }
    }
    for t in &trees {
        // Trees are content-addressed (`<hash>`) and committed atomically: present means complete.
        if !root.join(t).is_dir() {
            p.add_trees.push(t.clone());
        }
    }
    for t in &prev.trees {
        if !trees.contains(t) {
            p.remove_trees.push(t.clone());
        }
    }
    p.drift.sort();
    p.drift.dedup();
    Ok((p, desired, trees))
}

fn entry_mode(e: &Entry) -> u32 {
    match e {
        Entry::File { mode, .. } => *mode,
        Entry::Symlink { .. } => 0,
    }
}

pub fn render_plan(p: &Plan) -> String {
    let mut out = String::new();
    for (sym, list) in [
        ("+", &p.add),
        ("~", &p.change),
        ("-", &p.remove),
        ("+", &p.add_trees),
        ("-", &p.remove_trees),
    ] {
        for rel in list {
            let tag = if p.take_over.contains(rel) { "  (take over; original backed up)" } else { "" };
            out.push_str(&format!("  {} /{}{}\n", sym, rel, tag));
        }
    }
    for rel in &p.drift {
        out.push_str(&format!("  ! /{}  (changed outside graft-os)\n", rel));
    }
    if !p.remove_trees.is_empty() {
        out.push_str("    (undeclared app trees stay on disk for rollback until `graft-os adopt gc`)\n");
    }
    if out.is_empty() {
        out.push_str("  (no file changes)\n");
    }
    out
}

/// Writes `stage/rel` to `root/rel` atomically (temp file + rename in the same directory).
/// Creates the missing ancestors of `root/rel`, recording each one created in `created`.
fn ensure_parents(root: &Path, rel: &str, created: &mut BTreeSet<String>) -> Result<(), String> {
    let mut missing = Vec::new();
    let mut cur = Path::new(rel).parent();
    while let Some(d) = cur {
        if d.as_os_str().is_empty() || root.join(d).symlink_metadata().is_ok() {
            break;
        }
        missing.push(d.to_path_buf());
        cur = d.parent();
    }
    for d in missing.into_iter().rev() {
        fs::create_dir(root.join(&d)).map_err(|e| format!("mkdir /{}: {}", d.display(), e))?;
        created.insert(d.to_string_lossy().to_string());
    }
    Ok(())
}

fn install_entry(stage: &Path, root: &Path, rel: &str, entry: &Entry) -> Result<(), String> {
    install_entry_tracked(stage, root, rel, entry, &mut BTreeSet::new())
}

fn install_entry_tracked(
    stage: &Path,
    root: &Path,
    rel: &str,
    entry: &Entry,
    created: &mut BTreeSet<String>,
) -> Result<(), String> {
    let dst = root.join(rel);
    ensure_parents(root, rel, created)?;
    let parent = dst.parent().ok_or_else(|| format!("bad path {}", rel))?;
    let tmp = parent.join(format!(
        ".graft-adopt-{}-{}",
        dst.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default(),
        std::process::id()
    ));
    let _ = fs::remove_file(&tmp);
    match entry {
        Entry::File { mode, .. } => {
            fs::copy(stage.join(rel), &tmp).map_err(|e| format!("copy {}: {}", rel, e))?;
            fs::set_permissions(&tmp, fs::Permissions::from_mode(*mode))
                .map_err(|e| format!("chmod {}: {}", rel, e))?;
        }
        Entry::Symlink { target } => {
            symlink(target, &tmp).map_err(|e| format!("symlink {}: {}", rel, e))?;
        }
    }
    fs::rename(&tmp, &dst).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("install /{}: {}", rel, e)
    })
}

fn copy_tree(src: &Path, dst: &Path) -> Result<(), String> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {}", parent.display(), e))?;
    }
    let tmp = dst.with_file_name(format!(
        ".tmp-{}-{}",
        dst.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default(),
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&tmp);
    let status = Command::new("cp")
        .arg("-a")
        .arg(src)
        .arg(&tmp)
        .status()
        .map_err(|e| format!("cp -a {}: {}", src.display(), e))?;
    if !status.success() {
        let _ = fs::remove_dir_all(&tmp);
        return Err(format!("cp -a {} {} failed", src.display(), tmp.display()));
    }
    let _ = fs::remove_dir_all(dst);
    fs::rename(&tmp, dst).map_err(|e| format!("commit {}: {}", dst.display(), e))
}

fn backup_path(state: &Path, rel: &str) -> PathBuf {
    state.join("backups").join(rel)
}

/// Saves the host's original `root/rel` before graft-os first overwrites it.
fn backup_original(root: &Path, state: &Path, rel: &str) -> Result<(), String> {
    let src = root.join(rel);
    let dst = backup_path(state, rel);
    if dst.symlink_metadata().is_ok() {
        return Ok(());
    }
    if let Some(p) = dst.parent() {
        fs::create_dir_all(p).map_err(|e| format!("mkdir {}: {}", p.display(), e))?;
    }
    let m = src.symlink_metadata().map_err(|e| format!("stat /{}: {}", rel, e))?;
    if m.file_type().is_symlink() {
        symlink(fs::read_link(&src).map_err(|e| e.to_string())?, &dst).map_err(|e| e.to_string())?;
    } else {
        fs::copy(&src, &dst).map_err(|e| format!("backup /{}: {}", rel, e))?;
    }
    Ok(())
}

fn restore_original(root: &Path, state: &Path, rel: &str) -> Result<bool, String> {
    let b = backup_path(state, rel);
    if b.symlink_metadata().is_err() {
        return Ok(false);
    }
    let dst = root.join(rel);
    let _ = fs::remove_file(&dst);
    if let Some(p) = dst.parent() {
        fs::create_dir_all(p).map_err(|e| format!("mkdir {}: {}", p.display(), e))?;
    }
    fs::rename(&b, &dst)
        .or_else(|_| fs::copy(&b, &dst).map(|_| ()).and_then(|_| fs::remove_file(&b)))
        .map_err(|e| format!("restore /{}: {}", rel, e))?;
    Ok(true)
}

/// Reconciles `root` with the staged tree. Returns the new manifest (not yet saved).
pub fn apply(
    root: &Path,
    stage: &Path,
    prev: Option<&AdoptManifest>,
    force: bool,
) -> Result<(AdoptManifest, Plan), String> {
    apply_with(root, stage, prev, force, false)
}

/// Like `apply`; `purge_trees` also deletes retired app trees (release / gc).
fn apply_with(
    root: &Path,
    stage: &Path,
    prev: Option<&AdoptManifest>,
    force: bool,
    purge_trees: bool,
) -> Result<(AdoptManifest, Plan), String> {
    let state = root.join(STATE_REL);
    let (p, desired, trees) = plan(root, stage, prev)?;
    if !p.drift.is_empty() && !force {
        return Err(format!(
            "these managed files were changed outside graft-os:\n{}\nmove the changes into the system file, or re-run with --force to overwrite them",
            p.drift.iter().map(|r| format!("  /{}", r)).collect::<Vec<_>>().join("\n")
        ));
    }
    let empty = AdoptManifest::default();
    let prev = prev.unwrap_or(&empty);
    let mut backed_up = prev.backed_up.clone();
    let mut created = prev.created_dirs.clone();

    for t in &p.add_trees {
        ensure_parents(root, &format!("{}/x", t), &mut created)?;
        copy_tree(&stage.join(t), &root.join(t))?;
    }
    for rel in &p.take_over {
        backup_original(root, &state, rel)?;
        backed_up.insert(rel.clone());
    }
    for (rel, entry) in &desired {
        if p.add.contains(rel) || p.change.contains(rel) || (force && p.drift.contains(rel)) {
            install_entry_tracked(stage, root, rel, entry, &mut created)?;
        }
    }
    for rel in p.remove.iter().chain(p.drift.iter().filter(|r| force && !desired.contains_key(*r))) {
        let _ = fs::remove_file(root.join(rel));
        if backed_up.remove(rel) {
            restore_original(root, &state, rel)?;
        }
    }
    let mut retired: BTreeSet<String> = prev.retired_trees.clone();
    retired.extend(p.remove_trees.iter().cloned());
    retired.retain(|t| !trees.contains(t));
    if purge_trees {
        for t in &retired {
            let _ = fs::remove_dir_all(root.join(t));
        }
        retired.clear();
    }
    // Paths that stopped being managed but whose drifted content was kept lose their backup claim.
    backed_up.retain(|r| desired.contains_key(r));
    prune_created_dirs(root, &mut created);

    let manifest = AdoptManifest {
        generation: prev.generation + 1,
        created_unix: crate::generations::now_unix(),
        source: String::new(),
        files: desired,
        trees,
        retired_trees: retired,
        created_dirs: created,
        backed_up,
        ..Default::default()
    };
    Ok((manifest, p))
}

/// Removes directories graft-os created once they are empty (deepest first).
fn prune_created_dirs(root: &Path, created: &mut BTreeSet<String>) {
    let mut dirs: Vec<String> = created.iter().cloned().collect();
    dirs.sort_by_key(|d| std::cmp::Reverse(d.matches('/').count()));
    for d in dirs {
        let p = root.join(&d);
        if p.symlink_metadata().is_err() || fs::remove_dir(&p).is_ok() {
            created.remove(&d);
        }
    }
}

pub fn load_current(root: &Path) -> Result<Option<AdoptManifest>, String> {
    let state = root.join(STATE_REL);
    let Ok(cur) = fs::read_to_string(state.join("current")) else {
        return Ok(None);
    };
    let id: u64 = cur.trim().parse().map_err(|_| "corrupt adopt state: `current`".to_string())?;
    load_generation(root, id).map(Some)
}

pub fn load_generation(root: &Path, id: u64) -> Result<AdoptManifest, String> {
    let p = root.join(STATE_REL).join("generations").join(id.to_string()).join("manifest.json");
    let text = fs::read_to_string(&p).map_err(|e| format!("read {}: {}", p.display(), e))?;
    serde_json::from_str(&text).map_err(|e| format!("parse {}: {}", p.display(), e))
}

/// Saves a generation (manifest + its staged tree, for rollback) and makes it current.
fn commit_generation(root: &Path, manifest: &AdoptManifest, stage: &Path) -> Result<(), String> {
    let state = root.join(STATE_REL);
    let gdir = state.join("generations").join(manifest.generation.to_string());
    let _ = fs::remove_dir_all(&gdir);
    fs::create_dir_all(&gdir).map_err(|e| format!("mkdir {}: {}", gdir.display(), e))?;
    // App trees are immutable and large: keep only the small managed files for rollback; trees
    // are re-copied from the live root (or the CAS) when rolling back.
    let tree = gdir.join("tree");
    fs::create_dir_all(&tree).map_err(|e| format!("mkdir {}: {}", tree.display(), e))?;
    for (rel, entry) in &manifest.files {
        install_entry(stage, &tree, rel, entry)?;
    }
    let json = serde_json::to_string_pretty(manifest).map_err(|e| e.to_string())?;
    fs::write(gdir.join("manifest.json"), json + "\n").map_err(|e| format!("write manifest: {}", e))?;
    let tmp = state.join(format!(".current-{}", std::process::id()));
    fs::write(&tmp, format!("{}\n", manifest.generation)).map_err(|e| e.to_string())?;
    fs::rename(&tmp, state.join("current")).map_err(|e| e.to_string())
}

fn run(cmd: &mut Command) -> Result<(), String> {
    let desc = format!("{:?}", cmd);
    let st = cmd.status().map_err(|e| format!("{}: {}", desc, e))?;
    if st.success() {
        Ok(())
    } else {
        Err(format!("{} exited with {}", desc, st))
    }
}

fn require_root(opts: &AdoptOptions) -> Result<(), String> {
    if opts.live() && !opts.dry_run && unsafe { libc::geteuid() } != 0 {
        return Err("graft-os adopt changes the running system and must run as root (use --dry-run to preview, or --root DIR to stage into a directory)".into());
    }
    Ok(())
}

/// Users declared but missing on the host (`root/etc/passwd`).
fn missing_users(root: &Path, spec: &SystemSpec) -> Vec<String> {
    let passwd = fs::read_to_string(root.join("etc/passwd")).unwrap_or_default();
    let existing: BTreeSet<&str> = passwd.lines().filter_map(|l| l.split(':').next()).collect();
    spec.users.keys().filter(|u| !existing.contains(u.as_str())).cloned().collect()
}

fn ensure_users(spec: &SystemSpec, created: &mut Vec<String>) -> Result<(), String> {
    for name in missing_users(Path::new("/"), spec) {
        let u = &spec.users[&name];
        let mut cmd = Command::new("useradd");
        cmd.arg("--create-home").arg("--home-dir").arg(&u.home).arg("--shell").arg(&u.shell);
        if !u.description.is_empty() {
            cmd.arg("--comment").arg(&u.description);
        }
        if let Some(uid) = u.uid {
            cmd.arg("--uid").arg(uid.to_string());
        }
        if !u.is_normal_user {
            cmd.arg("--system");
        }
        let pw = match (&u.password_hash, &u.initial_password) {
            (Some(h), _) => Some(h.clone()),
            (None, Some(p)) => Some(crate::crypt::sha512_crypt(p, &crate::crypt::deterministic_salt(&name, p))),
            _ => None,
        };
        if let Some(h) = pw {
            cmd.arg("--password").arg(h);
        }
        cmd.arg(&name);
        run(&mut cmd)?;
        created.push(name);
    }
    for (name, u) in &spec.users {
        if !u.groups.is_empty() {
            let groups = fs::read_to_string("/etc/group").unwrap_or_default();
            let have: BTreeSet<&str> = groups.lines().filter_map(|l| l.split(':').next()).collect();
            let wanted: Vec<&str> = u.groups.iter().map(String::as_str).filter(|g| have.contains(g)).collect();
            for g in u.groups.iter().filter(|g| !have.contains(g.as_str())) {
                eprintln!("  [warn] group '{}' for user '{}' does not exist on this host; skipped", g, name);
            }
            if !wanted.is_empty() {
                run(Command::new("usermod").arg("-aG").arg(wanted.join(",")).arg(name))?;
            }
        }
        if let Some(h) = &u.password_hash {
            run(Command::new("usermod").arg("--password").arg(h).arg(name))?;
        }
    }
    Ok(())
}

/// Rootstock packages not installed on a Debian/Ubuntu host.
fn missing_apt_packages(spec: &SystemSpec) -> Result<Vec<String>, String> {
    let os = fs::read_to_string("/etc/os-release").unwrap_or_default();
    let id = os
        .lines()
        .find_map(|l| l.strip_prefix("ID="))
        .unwrap_or("")
        .trim_matches('"')
        .to_string();
    if id != spec.base.domain.provider {
        return Err(format!(
            "--apt: host is '{}' but the system's base is {}; refusing to install foreign packages with apt",
            id, spec.base.domain
        ));
    }
    let out = Command::new("dpkg-query")
        .args(["-W", "-f=${Package} ${db:Status-Status}\n"])
        .output()
        .map_err(|e| format!("dpkg-query: {}", e))?;
    let text = String::from_utf8_lossy(&out.stdout);
    let installed: BTreeSet<&str> = text
        .lines()
        .filter(|l| l.ends_with(" installed"))
        .filter_map(|l| l.split(' ').next())
        .collect();
    let mut missing: Vec<String> = spec
        .base
        .packages
        .iter()
        .map(|p| graft::registry::strip_version_constraint(&p.name).replace('_', "-"))
        .filter(|n| !installed.contains(n.as_str()))
        .collect();
    if spec.apps.iter().any(|a| a.is_sandbox())
        && !installed.contains("bubblewrap")
        && !missing.iter().any(|p| p == "bubblewrap")
    {
        missing.push("bubblewrap".to_string());
    }
    Ok(missing)
}

/// `graft-os adopt apply`.
pub fn adopt(spec: &SystemSpec, source: &str, opts: &AdoptOptions) -> Result<(), String> {
    require_root(opts)?;
    let prev = load_current(&opts.root)?;
    let scratch = std::env::temp_dir().join(format!("graft-os-adopt-{}", std::process::id()));
    let _ = fs::remove_dir_all(&scratch);
    let stage = scratch.join("stage");
    fs::create_dir_all(&stage).map_err(|e| format!("mkdir {}: {}", stage.display(), e))?;
    let result = adopt_staged(spec, source, opts, prev.as_ref(), &stage);
    let _ = fs::remove_dir_all(&scratch);
    result
}

fn adopt_staged(
    spec: &SystemSpec,
    source: &str,
    opts: &AdoptOptions,
    prev: Option<&AdoptManifest>,
    stage: &Path,
) -> Result<(), String> {
    eprintln!("==> Rendering managed state for {}", opts.root.display());
    let rendered = render(spec, stage, opts)?;
    for n in &rendered.notes {
        eprintln!("  [note] {}", n);
    }
    let (p, _, _) = plan(&opts.root, stage, prev)?;
    println!("Managed files (root {}):", opts.root.display());
    print!("{}", render_plan(&p));

    let new_users = missing_users(&opts.root, spec);
    if !new_users.is_empty() {
        println!("Users to create: {}", new_users.join(", "));
    }
    let apt_missing = if opts.apt && opts.live() { missing_apt_packages(spec)? } else { Vec::new() };
    if !apt_missing.is_empty() {
        println!("apt packages to install: {}", apt_missing.join(" "));
    } else if !opts.apt && !spec.base.packages.is_empty() {
        println!(
            "Rootstock packages are left to the host's package manager (pass --apt to install missing ones with apt)"
        );
    }
    let prev_services: BTreeMap<String, &CompiledService> = prev
        .map(|m| m.services.iter().map(|s| (s.name.clone(), s)).collect())
        .unwrap_or_default();
    let stopped: Vec<String> = prev_services
        .keys()
        .filter(|n| !rendered.services.iter().any(|s| &&s.name == n && s.enabled))
        .cloned()
        .collect();
    if !stopped.is_empty() {
        println!("Services to stop: {}", stopped.join(", "));
    }

    if opts.dry_run {
        println!("(dry run: nothing changed)");
        return Ok(());
    }

    if opts.live() {
        for name in &stopped {
            let _ = Command::new("systemctl").arg("stop").arg(format!("graft-{}.service", name)).status();
        }
        if !apt_missing.is_empty() {
            run(Command::new("apt-get")
                .args(["install", "-y", "--no-install-recommends"])
                .args(&apt_missing)
                .env("DEBIAN_FRONTEND", "noninteractive"))?;
        }
    }

    let (mut manifest, applied) = apply(&opts.root, stage, prev, opts.force)?;
    manifest.source = source.to_string();
    manifest.services = rendered.services.clone();
    manifest.exposed_bins = rendered.exposed_bins.clone();
    manifest.apt_installed = prev.map(|m| m.apt_installed.clone()).unwrap_or_default();
    manifest.apt_installed.extend(apt_missing);
    manifest.users_created = prev.map(|m| m.users_created.clone()).unwrap_or_default();

    if opts.live() {
        ensure_users(spec, &mut manifest.users_created)?;
        let touched: BTreeSet<&String> = applied.add.iter().chain(applied.change.iter()).collect();
        if touched.iter().any(|r| r.starts_with("etc/locale.gen")) && Path::new("/usr/sbin/locale-gen").exists() {
            let _ = Command::new("locale-gen").status();
        }
        if touched.iter().any(|r| r.as_str() == "etc/hostname") {
            let _ = Command::new("hostname").arg(&spec.hostname).status();
        }
        if Path::new("/run/systemd/system").exists() {
            run(Command::new("systemctl").arg("daemon-reload"))?;
            for svc in rendered.services.iter().filter(|s| s.enabled) {
                let unit = format!("graft-{}.service", svc.name);
                let changed = touched.contains(&format!("etc/systemd/system/{}", unit));
                let verb = if changed && opts.restart && prev_services.contains_key(&svc.name) {
                    "restart"
                } else {
                    "start"
                };
                if let Err(e) = run(Command::new("systemctl").arg(verb).arg(&unit)) {
                    eprintln!("  [warn] {}", e);
                }
            }
            for unit in &spec.enable_units {
                if let Err(e) = run(Command::new("systemctl").arg("start").arg(unit)) {
                    eprintln!("  [warn] {}", e);
                }
            }
        }
    }

    commit_generation(&opts.root, &manifest, stage)?;
    println!(
        "==> Adopted: generation {} ({} managed file(s), {} app tree(s), {} service(s){})",
        manifest.generation,
        manifest.files.len(),
        manifest.trees.len(),
        manifest.services.len(),
        if manifest.exposed_bins.is_empty() {
            String::new()
        } else {
            format!(", bins: {}", manifest.exposed_bins.join(" "))
        }
    );
    Ok(())
}

/// Re-applies an earlier generation's managed files (rollback) without re-evaluating anything.
pub fn rollback(opts: &AdoptOptions, to: Option<u64>) -> Result<(), String> {
    require_root(opts)?;
    let cur = load_current(&opts.root)?.ok_or("nothing adopted yet")?;
    let target_id = match to {
        Some(id) => id,
        None => cur.generation.checked_sub(1).filter(|i| *i > 0).ok_or("no earlier generation to roll back to")?,
    };
    let target = load_generation(&opts.root, target_id)?;
    let gdir = opts.root.join(STATE_REL).join("generations").join(target_id.to_string());
    let stage_root = std::env::temp_dir().join(format!("graft-os-rollback-{}", std::process::id()));
    let _ = fs::remove_dir_all(&stage_root);
    let stage = stage_root.join("stage");
    copy_tree(&gdir.join("tree"), &stage)?;
    // App trees of the target generation must still exist on the host (they are kept until GC).
    for t in &target.trees {
        if !opts.root.join(t).is_dir() && !cur.retired_trees.contains(t) {
            let _ = fs::remove_dir_all(&stage_root);
            return Err(format!("/{} of generation {} is gone; re-run `graft-os adopt apply` with its system file instead", t, target_id));
        }
        fs::create_dir_all(stage.join(t)).map_err(|e| e.to_string())?;
    }
    println!("Rolling back generation {} -> {}", cur.generation, target_id);
    let result = (|| {
        let (p, _, _) = plan(&opts.root, &stage, Some(&cur))?;
        print!("{}", render_plan(&p));
        if opts.dry_run {
            println!("(dry run: nothing changed)");
            return Ok(());
        }
        // Trees present on both sides are untouched; trees only in `cur` are removed by apply.
        let (mut m, _) = apply(&opts.root, &stage, Some(&cur), opts.force)?;
        m.generation = cur.generation + 1;
        m.source = format!("rollback to {}", target_id);
        m.services = target.services.clone();
        m.exposed_bins = target.exposed_bins.clone();
        m.users_created = cur.users_created.clone();
        m.apt_installed = cur.apt_installed.clone();
        if opts.live() && Path::new("/run/systemd/system").exists() {
            for s in cur.services.iter().filter(|s| !target.services.iter().any(|t| t.name == s.name)) {
                let _ = Command::new("systemctl").arg("stop").arg(format!("graft-{}.service", s.name)).status();
            }
            run(Command::new("systemctl").arg("daemon-reload"))?;
        }
        commit_generation(&opts.root, &m, &stage)?;
        println!("==> Now at generation {} (contents of generation {})", m.generation, target_id);
        Ok(())
    })();
    let _ = fs::remove_dir_all(&stage_root);
    result
}

/// Removes everything graft-os manages and restores the host's original files.
/// Users and apt packages are left in place (listed so they can be removed by hand).
pub fn release(opts: &AdoptOptions) -> Result<(), String> {
    require_root(opts)?;
    let cur = load_current(&opts.root)?.ok_or("nothing adopted yet")?;
    let stage_root = std::env::temp_dir().join(format!("graft-os-release-{}", std::process::id()));
    let _ = fs::remove_dir_all(&stage_root);
    let stage = stage_root.join("stage");
    fs::create_dir_all(&stage).map_err(|e| e.to_string())?;
    let result = (|| {
        let (p, _, _) = plan(&opts.root, &stage, Some(&cur))?;
        println!("Releasing graft-os management of {}:", opts.root.display());
        print!("{}", render_plan(&p));
        if opts.dry_run {
            println!("(dry run: nothing changed)");
            return Ok(());
        }
        if opts.live() && Path::new("/run/systemd/system").exists() {
            for s in &cur.services {
                let _ = Command::new("systemctl").arg("stop").arg(format!("graft-{}.service", s.name)).status();
            }
        }
        let (m, _) = apply_with(&opts.root, &stage, Some(&cur), opts.force, true)?;
        if opts.live() && Path::new("/run/systemd/system").exists() {
            let _ = Command::new("systemctl").arg("daemon-reload").status();
        }
        // Keep the history (generations/backups) but record that nothing is managed now.
        let mut m = m;
        m.source = "released".into();
        commit_generation(&opts.root, &m, &stage)?;
        let _ = fs::remove_file(opts.root.join(STATE_REL).join("current"));
        if !cur.users_created.is_empty() {
            println!("Users created by graft-os were kept: {}", cur.users_created.join(", "));
        }
        if !cur.apt_installed.is_empty() {
            println!("apt packages installed by graft-os were kept: {}", cur.apt_installed.join(" "));
        }
        println!("==> Released: the host no longer has graft-os managed files");
        Ok(())
    })();
    let _ = fs::remove_dir_all(&stage_root);
    result
}

/// Deletes retired app trees and generations older than the newest `keep` ones.
pub fn gc(opts: &AdoptOptions, keep: usize) -> Result<(), String> {
    require_root(opts)?;
    let cur = load_current(&opts.root)?.ok_or("nothing adopted yet")?;
    let gens_dir = opts.root.join(STATE_REL).join("generations");
    let mut ids: Vec<u64> = fs::read_dir(&gens_dir)
        .map_err(|e| format!("read {}: {}", gens_dir.display(), e))?
        .flatten()
        .filter_map(|e| e.file_name().to_string_lossy().parse().ok())
        .collect();
    ids.sort_unstable();
    let keep = keep.max(1);
    let kept: Vec<u64> = ids.iter().rev().take(keep).copied().collect();
    let mut referenced: BTreeSet<String> = BTreeSet::new();
    for id in &kept {
        if let Ok(m) = load_generation(&opts.root, *id) {
            referenced.extend(m.trees);
        }
    }
    let doomed_trees: Vec<&String> = cur.retired_trees.iter().filter(|t| !referenced.contains(*t)).collect();
    let doomed_gens: Vec<u64> = ids.iter().filter(|i| !kept.contains(i) && **i != cur.generation).copied().collect();
    for t in &doomed_trees {
        println!("  - /{}", t);
    }
    for g in &doomed_gens {
        println!("  - generation {}", g);
    }
    if opts.dry_run {
        println!("(dry run: nothing changed)");
        return Ok(());
    }
    for t in &doomed_trees {
        let _ = fs::remove_dir_all(opts.root.join(t));
    }
    for g in &doomed_gens {
        let _ = fs::remove_dir_all(gens_dir.join(g.to_string()));
    }
    let mut m = cur.clone();
    m.retired_trees.retain(|t| referenced.contains(t));
    prune_created_dirs(&opts.root, &mut m.created_dirs);
    let json = serde_json::to_string_pretty(&m).map_err(|e| e.to_string())?;
    fs::write(gens_dir.join(m.generation.to_string()).join("manifest.json"), json + "\n")
        .map_err(|e| format!("write manifest: {}", e))?;
    println!("==> Removed {} app tree(s) and {} generation(s)", doomed_trees.len(), doomed_gens.len());
    Ok(())
}

pub fn status(root: &Path) -> Result<(), String> {
    match load_current(root)? {
        None => println!("{} is not adopted by graft-os", root.display()),
        Some(m) => {
            println!("Adopted generation : {}", m.generation);
            println!("Source             : {}", m.source);
            println!("Managed files      : {}", m.files.len());
            println!("App trees          : {}", m.trees.len());
            println!("Taken over (backed up): {}", m.backed_up.len());
            println!(
                "Services           : {}",
                m.services.iter().map(|s| s.name.as_str()).collect::<Vec<_>>().join(", ")
            );
            println!("Exposed bins       : {}", m.exposed_bins.join(" "));
            let mut drift = Vec::new();
            for (rel, e) in &m.files {
                match current_entry(root, rel) {
                    Some(c) if same_content(e, &c) => {}
                    _ => drift.push(rel.clone()),
                }
            }
            if drift.is_empty() {
                println!("Drift              : none");
            } else {
                println!("Drift              : {}", drift.iter().map(|r| format!("/{}", r)).collect::<Vec<_>>().join(" "));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("graft-adopt-{}-{}-{}", tag, std::process::id(), &sha256_hex(tag.as_bytes())[..6]));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn write(p: &Path, s: &str) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, s).unwrap();
    }

    #[test]
    fn apply_takes_over_backs_up_restores_and_detects_drift() {
        let root = tmpdir("root");
        write(&root.join("etc/motd"), "original motd\n");
        write(&root.join("etc/keep"), "untouched\n");

        // Generation 1: take over /etc/motd, add /etc/graft.conf
        let s1 = tmpdir("s1");
        write(&s1.join("etc/motd"), "managed motd\n");
        write(&s1.join("etc/graft.conf"), "a=1\n");
        let (m1, p1) = apply(&root, &s1, None, false).unwrap();
        commit_generation(&root, &m1, &s1).unwrap();
        assert_eq!(p1.take_over, vec!["etc/motd".to_string()]);
        assert_eq!(fs::read_to_string(root.join("etc/motd")).unwrap(), "managed motd\n");
        assert!(m1.backed_up.contains("etc/motd"));

        // Drift: someone edits a managed file -> apply refuses without force.
        write(&root.join("etc/graft.conf"), "hand edited\n");
        let s2 = tmpdir("s2");
        write(&s2.join("etc/graft.conf"), "a=2\n");
        let err = apply(&root, &s2, Some(&m1), false).unwrap_err();
        assert!(err.contains("/etc/graft.conf"), "{}", err);

        // Force: overwrite drift; /etc/motd no longer declared -> original restored.
        let (m2, p2) = apply(&root, &s2, Some(&m1), true).unwrap();
        commit_generation(&root, &m2, &s2).unwrap();
        assert!(p2.remove.contains(&"etc/motd".to_string()));
        assert_eq!(fs::read_to_string(root.join("etc/motd")).unwrap(), "original motd\n");
        assert_eq!(fs::read_to_string(root.join("etc/graft.conf")).unwrap(), "a=2\n");
        assert_eq!(fs::read_to_string(root.join("etc/keep")).unwrap(), "untouched\n");
        assert_eq!(load_current(&root).unwrap().unwrap().generation, 2);

        // Release: managed files vanish, originals stay.
        let empty = tmpdir("empty");
        apply(&root, &empty, Some(&m2), false).unwrap();
        assert!(!root.join("etc/graft.conf").exists());
        assert_eq!(fs::read_to_string(root.join("etc/motd")).unwrap(), "original motd\n");
        for d in [root, s1, s2, empty] {
            let _ = fs::remove_dir_all(d);
        }
    }

    #[test]
    fn symlinks_and_trees_are_tracked() {
        let root = tmpdir("root2");
        let s = tmpdir("s3");
        fs::create_dir_all(s.join("etc/systemd/system/multi-user.target.wants")).unwrap();
        symlink("/etc/systemd/system/graft-x.service", s.join("etc/systemd/system/multi-user.target.wants/graft-x.service")).unwrap();
        write(&s.join("opt/graft/apps/abc/usr/bin/tool"), "bin");
        let (m, p) = apply(&root, &s, None, false).unwrap();
        assert_eq!(p.add_trees, vec!["opt/graft/apps/abc".to_string()]);
        assert!(root.join("opt/graft/apps/abc/usr/bin/tool").exists());
        assert!(matches!(m.files.get("etc/systemd/system/multi-user.target.wants/graft-x.service"), Some(Entry::Symlink { .. })));
        assert!(!m.files.keys().any(|k| k.starts_with("opt/graft/apps")));
        let empty = tmpdir("empty2");
        // A plain apply keeps the undeclared tree for rollback; purging (release/gc) removes it.
        let (m2, _) = apply(&root, &empty, Some(&m), false).unwrap();
        assert!(root.join("opt/graft/apps/abc").exists());
        assert!(m2.retired_trees.contains("opt/graft/apps/abc"));
        // Re-declaring a retired tree (rollback stages an empty placeholder) must not touch it.
        let placeholder = tmpdir("placeholder");
        fs::create_dir_all(placeholder.join("opt/graft/apps/abc")).unwrap();
        let (m3, p3) = apply(&root, &placeholder, Some(&m2), false).unwrap();
        assert!(p3.add_trees.is_empty());
        assert!(root.join("opt/graft/apps/abc/usr/bin/tool").exists());
        assert!(!m3.retired_trees.contains("opt/graft/apps/abc"));
        let (m2, _) = apply(&root, &empty, Some(&m3), false).unwrap();
        let _ = fs::remove_dir_all(&placeholder);
        apply_with(&root, &empty, Some(&m2), false, true).unwrap();
        assert!(!root.join("opt/graft/apps/abc").exists());
        // Directories graft-os created are gone again; nothing else was there.
        assert!(!root.join("opt").exists() && !root.join("etc").exists());
        assert!(!root.join("etc/systemd/system/multi-user.target.wants").exists());
        for d in [root, s, empty] {
            let _ = fs::remove_dir_all(d);
        }
    }
}
