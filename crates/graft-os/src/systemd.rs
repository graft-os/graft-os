use crate::fsx;
use crate::services::CompiledService;
use graft::lang::eval::{LocaleSpec, SystemSpec, UserSpec};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::Path;

/// Configures a full desktop-ready Linux rootfs with systemd, `/etc/fstab`, timezone,
/// locales, users/groups/sudoers, kernel modules-load, and a deterministic first-boot/switch
/// activation service (`graft-activate.service`) replacing Debian maintainer postinst triggers.
pub fn install_system_configuration(
    rootfs: &Path,
    spec: &SystemSpec,
    compiled_services: &[CompiledService],
    gen_id: u64,
    kernel_ver: Option<&str>,
) -> Result<(), String> {
    write_fstab(rootfs, spec)?;
    write_timezone(rootfs, spec.timezone.as_deref())?;
    if let Some(ref loc) = spec.locale {
        write_locale_config(rootfs, loc)?;
    }
    write_modules_load(rootfs, &spec.kernel_modules.boot)?;
    write_users_and_groups(rootfs, &spec.users)?;
    write_environment_d(rootfs, &spec.vars)?;
    write_activation_script(rootfs, gen_id, kernel_ver)?;

    if spec.init == "systemd" {
        configure_systemd_units(rootfs, spec, compiled_services)?;
    }

    Ok(())
}

fn write_fstab(rootfs: &Path, spec: &SystemSpec) -> Result<(), String> {
    if spec.filesystems.is_empty() && spec.swap.is_empty() {
        return Ok(());
    }
    let mut out = String::from("# Generated declaratively by GraftOS (do not edit manually)\n");
    for (mp, f) in &spec.filesystems {
        let opts = if f.options.is_empty() {
            "defaults".to_string()
        } else {
            f.options.join(",")
        };
        let pass = if mp == "/" {
            "1"
        } else if f.fs_type == "tmpfs" || f.fs_type == "proc" || f.fs_type == "sysfs" {
            "0"
        } else {
            "2"
        };
        out.push_str(&format!(
            "{}\t{}\t{}\t{}\t0\t{}\n",
            f.device, mp, f.fs_type, opts, pass
        ));
    }
    for sw in &spec.swap {
        out.push_str(&format!("{}\tnone\tswap\tsw\t0\t0\n", sw));
    }
    fs::create_dir_all(rootfs.join("etc")).map_err(|e| format!("mkdir /etc: {}", e))?;
    fsx::write(rootfs.join("etc/fstab"), out).map_err(|e| format!("write /etc/fstab: {}", e))?;
    Ok(())
}

pub(crate) fn write_timezone(rootfs: &Path, timezone: Option<&str>) -> Result<(), String> {
    let Some(tz) = timezone else {
        return Ok(());
    };
    fs::create_dir_all(rootfs.join("etc")).map_err(|e| format!("mkdir /etc: {}", e))?;
    fsx::write(rootfs.join("etc/timezone"), format!("{}\n", tz))
        .map_err(|e| format!("write /etc/timezone: {}", e))?;
    let localtime = rootfs.join("etc/localtime");
    if localtime.symlink_metadata().is_ok() {
        let _ = fs::remove_file(&localtime);
    }
    let _ = symlink(format!("/usr/share/zoneinfo/{}", tz), &localtime);
    Ok(())
}

pub(crate) fn write_locale_config(rootfs: &Path, loc: &LocaleSpec) -> Result<(), String> {
    fs::create_dir_all(rootfs.join("etc")).map_err(|e| format!("mkdir /etc: {}", e))?;
    let mut conf = format!("LANG={}\n", loc.default);
    let mut locales_to_gen = vec![loc.default.clone()];
    for (k, v) in &loc.extra {
        conf.push_str(&format!("{}={}\n", k, v));
        if !locales_to_gen.contains(v) {
            locales_to_gen.push(v.clone());
        }
    }
    fsx::write(rootfs.join("etc/locale.conf"), &conf)
        .map_err(|e| format!("write /etc/locale.conf: {}", e))?;
    fsx::write(rootfs.join("etc/default/locale"), &conf).ok();

    let mut gen = String::from("# Generated declaratively by GraftOS\n");
    for l in &locales_to_gen {
        gen.push_str(&format!("{} UTF-8\n", l));
    }
    fsx::write(rootfs.join("etc/locale.gen"), gen)
        .map_err(|e| format!("write /etc/locale.gen: {}", e))?;
    Ok(())
}

pub(crate) fn write_modules_load(rootfs: &Path, boot_mods: &[String]) -> Result<(), String> {
    if boot_mods.is_empty() {
        return Ok(());
    }
    let dir = rootfs.join("etc/modules-load.d");
    fs::create_dir_all(&dir).map_err(|e| format!("mkdir modules-load.d: {}", e))?;
    let mut content = String::from("# Generated declaratively by GraftOS\n");
    for m in boot_mods {
        content.push_str(m);
        content.push('\n');
    }
    fsx::write(dir.join("graft.conf"), content)
        .map_err(|e| format!("write modules-load.d/graft.conf: {}", e))?;
    Ok(())
}

pub(crate) fn write_environment_d(rootfs: &Path, vars: &BTreeMap<String, String>) -> Result<(), String> {
    if vars.is_empty() {
        return Ok(());
    }
    let dir = rootfs.join("etc/environment.d");
    fs::create_dir_all(&dir).map_err(|e| format!("mkdir environment.d: {}", e))?;
    let mut out = String::from("# Generated declaratively by GraftOS\n");
    for (k, v) in vars {
        out.push_str(&format!("{}={}\n", k, v));
    }
    fsx::write(dir.join("50-graft.conf"), out)
        .map_err(|e| format!("write environment.d/50-graft.conf: {}", e))?;
    Ok(())
}

/// Debian static accounts (`base-passwd`), used when the rootfs doesn't ship the master files.
const FALLBACK_PASSWD: &[&str] = &[
    "root:x:0:0:root:/root:/bin/bash",
    "daemon:x:1:1:daemon:/usr/sbin:/usr/sbin/nologin",
    "bin:x:2:2:bin:/bin:/usr/sbin/nologin",
    "sys:x:3:3:sys:/dev:/usr/sbin/nologin",
    "sync:x:4:65534:sync:/bin:/bin/sync",
    "lp:x:7:7:lp:/var/spool/lpd:/usr/sbin/nologin",
    "mail:x:8:8:mail:/var/mail:/usr/sbin/nologin",
    "www-data:x:33:33:www-data:/var/www:/usr/sbin/nologin",
    "nobody:x:65534:65534:nobody:/nonexistent:/usr/sbin/nologin",
];
const FALLBACK_GROUP: &[&str] = &[
    "root:x:0:", "daemon:x:1:", "bin:x:2:", "sys:x:3:", "adm:x:4:", "tty:x:5:", "disk:x:6:",
    "lp:x:7:", "mail:x:8:", "kmem:x:15:", "dialout:x:20:", "cdrom:x:24:", "floppy:x:25:",
    "tape:x:26:", "sudo:x:27:", "audio:x:29:", "www-data:x:33:", "shadow:x:42:", "utmp:x:43:",
    "video:x:44:", "plugdev:x:46:", "staff:x:50:", "users:x:100:", "nogroup:x:65534:",
];

/// Service accounts whose Debian packages create them from `postinst` (adduser) rather than
/// `sysusers.d`; anything else is created at build time by `systemd-sysusers`.
const SERVICE_USERS: &[(&str, &str, &str, &str)] = &[
    // name, gecos, home, shell
    ("messagebus", "System Message Bus", "/nonexistent", "/usr/sbin/nologin"),
    ("polkitd", "polkit", "/nonexistent", "/usr/sbin/nologin"),
    ("rtkit", "RealtimeKit", "/proc", "/usr/sbin/nologin"),
    ("Debian-gdm", "Gnome Display Manager", "/var/lib/gdm3", "/bin/false"),
    ("colord", "colord colour management daemon", "/var/lib/colord", "/usr/sbin/nologin"),
    ("avahi", "Avahi mDNS daemon", "/run/avahi-daemon", "/usr/sbin/nologin"),
    ("geoclue", "Geoclue service", "/var/lib/geoclue", "/usr/sbin/nologin"),
    ("saned", "SANE daemon", "/var/lib/saned", "/usr/sbin/nologin"),
    ("cups-pk-helper", "user for cups-pk-helper service", "/nonexistent", "/usr/sbin/nologin"),
    ("_apt", "", "/nonexistent", "/usr/sbin/nologin"),
];
const SYSTEM_GROUPS: &[&str] = &[
    "wheel", "input", "render", "kvm", "netdev", "lpadmin", "sgx", "bluetooth", "scanner",
    "pipewire",
];

struct Table {
    rows: Vec<Vec<String>>,
}

impl Table {
    fn parse(text: &str) -> Self {
        Self {
            rows: text
                .lines()
                .filter(|l| !l.trim().is_empty() && !l.starts_with('#'))
                .map(|l| l.split(':').map(str::to_string).collect())
                .collect(),
        }
    }
    fn has(&self, name: &str) -> bool {
        self.rows.iter().any(|r| r[0] == name)
    }
    fn id_taken(&self, id: u32) -> bool {
        self.rows.iter().any(|r| r.get(2).and_then(|v| v.parse::<u32>().ok()) == Some(id))
    }
    fn id_of(&self, name: &str) -> Option<u32> {
        self.rows.iter().find(|r| r[0] == name).and_then(|r| r.get(2)?.parse().ok())
    }
    /// Highest free id in Debian's dynamic system range (999 downward, like adduser --system).
    fn free_system_id(&self, other: &Table) -> u32 {
        (100..1000u32)
            .rev()
            .find(|id| !self.id_taken(*id) && !other.id_taken(*id))
            .unwrap_or(999)
    }
    fn render(&self) -> String {
        let mut rows = self.rows.clone();
        rows.sort_by_key(|r| r.get(2).and_then(|v| v.parse::<u32>().ok()).unwrap_or(u32::MAX));
        rows.iter().map(|r| r.join(":")).collect::<Vec<_>>().join("\n") + "\n"
    }
}

fn write_users_and_groups(rootfs: &Path, users: &BTreeMap<String, UserSpec>) -> Result<(), String> {
    if users.is_empty() {
        return Ok(());
    }
    fs::create_dir_all(rootfs.join("etc/sudoers.d"))
        .map_err(|e| format!("mkdir sudoers.d: {}", e))?;

    // 1. Debian's static accounts are the source of truth (`base-passwd` master files)
    let master_dir = rootfs.join("usr/share/base-passwd");
    let mut passwd = match fs::read_to_string(master_dir.join("passwd.master")) {
        Ok(t) => Table::parse(&t),
        Err(_) => Table::parse(&FALLBACK_PASSWD.join("\n")),
    };
    let mut group = match fs::read_to_string(master_dir.join("group.master")) {
        Ok(t) => Table::parse(&t),
        Err(_) => Table::parse(&FALLBACK_GROUP.join("\n")),
    };
    for g in FALLBACK_GROUP {
        let name = g.split(':').next().unwrap_or("");
        if !group.has(name) {
            let gid: u32 = g.split(':').nth(2).and_then(|v| v.parse().ok()).unwrap_or(0);
            let gid = if group.id_taken(gid) { group.free_system_id(&Table { rows: vec![] }) } else { gid };
            group.rows.push(vec![name.into(), "x".into(), gid.to_string(), String::new()]);
        }
    }

    // base-passwd master files use `*` in the password field; on a live system that field must be
    // `x` so that /etc/shadow (and /etc/gshadow) are consulted.
    for row in passwd.rows.iter_mut().chain(group.rows.iter_mut()) {
        if row.len() > 1 {
            row[1] = "x".to_string();
        }
    }

    // 2. Service accounts created by maintainer scripts (dynamic system ids, no collisions)
    for (name, gecos, home, shell) in SERVICE_USERS {
        if passwd.has(name) {
            continue;
        }
        let gid = match group.id_of(name) {
            Some(g) => g,
            None => {
                let g = group.free_system_id(&passwd);
                group.rows.push(vec![name.to_string(), "x".into(), g.to_string(), String::new()]);
                g
            }
        };
        let uid = if passwd.id_taken(gid) { passwd.free_system_id(&group) } else { gid };
        passwd.rows.push(vec![
            name.to_string(),
            "x".into(),
            uid.to_string(),
            gid.to_string(),
            gecos.to_string(),
            home.to_string(),
            shell.to_string(),
        ]);
    }
    for g in SYSTEM_GROUPS {
        if !group.has(g) {
            let gid = group.free_system_id(&passwd);
            group.rows.push(vec![g.to_string(), "x".into(), gid.to_string(), String::new()]);
        }
    }

    // 3. Declared users
    let mut shadow: BTreeMap<String, String> = BTreeMap::new();
    let mut initial_pw_users: Vec<String> = Vec::new();
    let users_gid = group.id_of("users").unwrap_or(100);
    let mut next_uid = 1000u32;
    let mut members: BTreeMap<String, Vec<String>> = BTreeMap::new();

    for (uname, u) in users {
        let hash = if let Some(h) = &u.password_hash {
            h.clone()
        } else if let Some(pw) = &u.initial_password {
            initial_pw_users.push(uname.clone());
            crate::crypt::sha512_crypt(pw, &crate::crypt::deterministic_salt(uname, pw))
        } else {
            if u.is_normal_user || uname == "root" {
                eprintln!(
                    "    [warn] user '{}' has no `password_hash`/`initial_password`: the account is locked \
                     (an existing hash is kept on `deploy`, otherwise login is impossible)",
                    uname
                );
            }
            "!".to_string()
        };
        if uname == "root" {
            shadow.insert("root".into(), hash);
            if let Some(row) = passwd.rows.iter_mut().find(|r| r[0] == "root") {
                if u.shell != "/bin/bash" || row.len() < 7 {
                    row.resize(7, String::new());
                    row[6] = u.shell.clone();
                }
            }
            continue;
        }
        let uid = u.uid.unwrap_or_else(|| {
            while passwd.id_taken(next_uid) {
                next_uid += 1;
            }
            next_uid
        });
        if passwd.id_taken(uid) && !passwd.has(uname) {
            return Err(format!("users.{}: uid {} is already used by another account", uname, uid));
        }
        let gid = if u.is_normal_user {
            users_gid // `users` group (gid 100, NixOS-compatible!)
        } else {
            match group.id_of(uname) {
                Some(g) => g,
                None => {
                    group.rows.push(vec![uname.clone(), "x".into(), uid.to_string(), String::new()]);
                    uid
                }
            }
        };
        passwd.rows.retain(|r| r[0] != *uname);
        passwd.rows.push(vec![
            uname.clone(),
            "x".into(),
            uid.to_string(),
            gid.to_string(),
            u.description.clone(),
            u.home.clone(),
            u.shell.clone(),
        ]);
        shadow.insert(uname.clone(), hash);

        let mut all_groups = u.groups.clone();
        if u.is_normal_user {
            for default_g in ["video", "render", "audio", "input", "kvm"] {
                if !all_groups.iter().any(|g| g == default_g) {
                    all_groups.push(default_g.to_string());
                }
            }
            // Mirror NixOS `wheel` -> Debian `sudo` and `networkmanager` -> Debian `netdev`
            if all_groups.iter().any(|g| g == "wheel") && !all_groups.iter().any(|g| g == "sudo") {
                all_groups.push("sudo".to_string());
            }
            if all_groups.iter().any(|g| g == "networkmanager")
                && !all_groups.iter().any(|g| g == "netdev")
            {
                all_groups.push("netdev".to_string());
            }
        }
        for g in all_groups {
            if !group.has(&g) {
                let gid = group.free_system_id(&passwd);
                group.rows.push(vec![g.clone(), "x".into(), gid.to_string(), String::new()]);
            }
            let m = members.entry(g).or_default();
            if !m.contains(uname) {
                m.push(uname.clone());
            }
        }
        let _ = fs::create_dir_all(rootfs.join(u.home.trim_start_matches('/')));
    }
    for row in group.rows.iter_mut() {
        if let Some(m) = members.get(&row[0]) {
            row.resize(4, String::new());
            let mut all: Vec<String> =
                row[3].split(',').filter(|s| !s.is_empty()).map(str::to_string).collect();
            for x in m {
                if !all.contains(x) {
                    all.push(x.clone());
                }
            }
            row[3] = all.join(",");
        }
    }

    let shadow_text: String = passwd
        .rows
        .iter()
        .map(|r| {
            let h = shadow.get(&r[0]).cloned().unwrap_or_else(|| "*".to_string());
            format!("{}:{}:19900:0:99999:7:::", r[0], h)
        })
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    let gshadow_text: String = group
        .rows
        .iter()
        .map(|r| format!("{}:*::{}", r[0], r.get(3).cloned().unwrap_or_default()))
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";

    fsx::write(rootfs.join("etc/passwd"), passwd.render())
        .map_err(|e| format!("write /etc/passwd: {}", e))?;
    fsx::write(rootfs.join("etc/group"), group.render())
        .map_err(|e| format!("write /etc/group: {}", e))?;
    for (f, text) in [("etc/shadow", shadow_text), ("etc/gshadow", gshadow_text)] {
        let path = rootfs.join(f);
        fsx::write(&path, text).map_err(|e| format!("write /{}: {}", f, e))?;
        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o640));
    }
    // Users whose password is only an *initial* one: `deploy` keeps any hash already set.
    fsx::write(
        rootfs.join("etc/graft/initial-password-users"),
        initial_pw_users.join("\n") + if initial_pw_users.is_empty() { "" } else { "\n" },
    )
    .map_err(|e| format!("write initial-password-users: {}", e))?;

    // Allow `wheel` and `sudo` groups to run sudo (just like NixOS)
    let sudoers_path = rootfs.join("etc/sudoers.d/10-graft-wheel");
    fsx::write(
        &sudoers_path,
        "# Managed declaratively by GraftOS\n%wheel ALL=(ALL:ALL) ALL\n%sudo ALL=(ALL:ALL) ALL\n",
    )
    .map_err(|e| format!("write sudoers: {}", e))?;
    let _ = fs::set_permissions(&sudoers_path, fs::Permissions::from_mode(0o440));

    Ok(())
}

/// Installs `/usr/local/sbin/graft-activate`: deterministic activation hook replacing Debian's
/// imperative dpkg postinst triggers (`ldconfig`, `depmod`, `update-ca-certificates`, `locale-gen`,
/// `glib-compile-schemas`, `gdk-pixbuf-query-loaders`, `gtk-update-icon-cache`, `fc-cache`,
/// `update-mime-database`, `systemd-sysusers`, `systemd-tmpfiles`).
fn write_activation_script(
    rootfs: &Path,
    gen_id: u64,
    kernel_ver: Option<&str>,
) -> Result<(), String> {
    let sbin = rootfs.join("usr/local/sbin");
    fs::create_dir_all(&sbin).map_err(|e| format!("mkdir /usr/local/sbin: {}", e))?;

    let kver_str = kernel_ver.unwrap_or("");
    let script = format!(
        r#"#!/bin/sh
# GraftOS Declarative Activation Hook (Generation #{gen_id})
# Rebuilds system caches deterministically (replaces dpkg postinst triggers).
set -u

MARKER="/var/lib/graft/activated-gen-{gen_id}"
mkdir -p /var/lib/graft /run /tmp /var/log /var/cache /var/tmp
chmod 1777 /tmp /var/tmp 2>/dev/null || true

if [ "${{1:-}}" != "--force" ] && [ -f "$MARKER" ]; then
  exit 0
fi

echo "[graft-activate] Running declarative system activation for Generation #{gen_id}..."

command -v ldconfig >/dev/null 2>&1 && ldconfig || true

KVER="{kver_str}"
if [ -z "$KVER" ]; then
  KVER="$(uname -r 2>/dev/null || true)"
fi
if [ -n "$KVER" ] && [ -d "/lib/modules/$KVER" ] && command -v depmod >/dev/null 2>&1; then
  depmod -a "$KVER" 2>/dev/null || true
fi

command -v systemd-sysusers >/dev/null 2>&1 && systemd-sysusers || true
command -v systemd-tmpfiles >/dev/null 2>&1 && systemd-tmpfiles --create || true
command -v update-ca-certificates >/dev/null 2>&1 && update-ca-certificates --fresh 2>/dev/null || true
command -v locale-gen >/dev/null 2>&1 && locale-gen 2>/dev/null || true

if [ -d /usr/share/glib-2.0/schemas ] && command -v glib-compile-schemas >/dev/null 2>&1; then
  glib-compile-schemas /usr/share/glib-2.0/schemas 2>/dev/null || true
fi

if command -v update-gdk-pixbuf-loaders >/dev/null 2>&1; then
  update-gdk-pixbuf-loaders 2>/dev/null || true
elif [ -x /usr/lib/x86_64-linux-gnu/gdk-pixbuf-2.0/gdk-pixbuf-query-loaders ]; then
  /usr/lib/x86_64-linux-gnu/gdk-pixbuf-2.0/gdk-pixbuf-query-loaders --update-cache 2>/dev/null || true
fi

if command -v gtk-update-icon-cache >/dev/null 2>&1; then
  for d in /usr/share/icons/* /usr/local/share/icons/*; do
    [ -f "$d/index.theme" ] && gtk-update-icon-cache -q -f "$d" 2>/dev/null || true
  done
fi

command -v fc-cache >/dev/null 2>&1 && fc-cache -f 2>/dev/null || true
command -v update-mime-database >/dev/null 2>&1 && [ -d /usr/share/mime ] && update-mime-database /usr/share/mime 2>/dev/null || true
command -v update-desktop-database >/dev/null 2>&1 && update-desktop-database /usr/share/applications /usr/local/share/applications 2>/dev/null || true

date -u +%s > "$MARKER"
echo "[graft-activate] Activation complete for Generation #{gen_id}."
"#,
        gen_id = gen_id,
        kver_str = kver_str
    );

    let act_path = sbin.join("graft-activate");
    fsx::write(&act_path, script).map_err(|e| format!("write graft-activate: {}", e))?;
    let _ = fs::set_permissions(&act_path, fs::Permissions::from_mode(0o755));
    Ok(())
}

fn configure_systemd_units(
    rootfs: &Path,
    spec: &SystemSpec,
    compiled_services: &[CompiledService],
) -> Result<(), String> {
    let sys_units = rootfs.join("etc/systemd/system");
    let multi_wants = sys_units.join("multi-user.target.wants");
    let sysinit_wants = sys_units.join("sysinit.target.wants");
    let user_wants = rootfs.join("etc/systemd/user/default.target.wants");

    for d in [&sys_units, &multi_wants, &sysinit_wants, &user_wants] {
        fs::create_dir_all(d).map_err(|e| format!("mkdir {}: {}", d.display(), e))?;
    }

    // Ensure `/sbin/init` points to systemd
    let sbin_init = rootfs.join("sbin/init");
    for cand in [
        ("usr/lib/systemd/systemd", "/usr/lib/systemd/systemd"),
        ("lib/systemd/systemd", "/lib/systemd/systemd"),
    ] {
        if rootfs.join(cand.0).symlink_metadata().is_ok() {
            if sbin_init.symlink_metadata().is_ok() {
                let _ = fs::remove_file(&sbin_init);
            }
            let _ = symlink(cand.1, &sbin_init);
            break;
        }
    }

    // Install `graft-activate.service` so caches are rebuilt before display-manager / network
    let act_unit = "\
[Unit]
Description=GraftOS Declarative System Activation
DefaultDependencies=no
After=local-fs.target
Before=sysinit.target display-manager.service NetworkManager.service

[Service]
Type=oneshot
ExecStart=/usr/local/sbin/graft-activate
RemainAfterExit=yes

[Install]
WantedBy=sysinit.target
";
    fsx::write(sys_units.join("graft-activate.service"), act_unit)
        .map_err(|e| format!("write graft-activate.service: {}", e))?;
    let _ = symlink(
        "/etc/systemd/system/graft-activate.service",
        sysinit_wants.join("graft-activate.service"),
    );

    // Compile each declarative `system.services` entry into a native systemd `.service` unit!
    for svc in compiled_services {
        let unit_name = format!("graft-{}.service", svc.name);
        let unit_content = render_service_unit(svc, "graft-activate.service");
        fsx::write(sys_units.join(&unit_name), unit_content)
            .map_err(|e| format!("write {}: {}", unit_name, e))?;
        if svc.enabled {
            let link = multi_wants.join(&unit_name);
            if link.symlink_metadata().is_ok() {
                let _ = fs::remove_file(&link);
            }
            let _ = symlink(format!("/etc/systemd/system/{}", unit_name), link);
        }
    }

    // Enable declared upstream systemd units (`NetworkManager.service`, `gdm.service`, `cups.service`, ...)
    let mut has_display_manager = false;
    for unit in &spec.enable_units {
        let resolved_unit = resolve_systemd_unit_path(rootfs, unit);
        if matches!(
            unit.as_str(),
            "gdm.service" | "gdm3.service" | "sddm.service" | "lightdm.service" | "greetd.service"
        ) {
            has_display_manager = true;
            let dm_link = sys_units.join("display-manager.service");
            if dm_link.symlink_metadata().is_ok() {
                let _ = fs::remove_file(&dm_link);
            }
            let _ = symlink(&resolved_unit, dm_link);
        } else {
            let link = multi_wants.join(unit);
            if link.symlink_metadata().is_ok() {
                let _ = fs::remove_file(&link);
            }
            let _ = symlink(&resolved_unit, link);
        }
    }

    // A login prompt on tty1, as Debian's systemd postinst enables (`systemctl enable
    // getty@tty1.service`); graft does not run dpkg, so nothing else would.
    if rootfs.join("usr/lib/systemd/system/getty@.service").exists() {
        let getty_wants = sys_units.join("getty.target.wants");
        fs::create_dir_all(&getty_wants)
            .map_err(|e| format!("mkdir {}: {}", getty_wants.display(), e))?;
        let link = getty_wants.join("getty@tty1.service");
        if link.symlink_metadata().is_err() {
            let _ = symlink("/usr/lib/systemd/system/getty@.service", link);
        }
    }

    // Set default systemd target (graphical.target if a DM is enabled, else multi-user.target)
    let default_target = sys_units.join("default.target");
    if default_target.symlink_metadata().is_ok() {
        let _ = fs::remove_file(&default_target);
    }
    let target_dest = if has_display_manager {
        "/usr/lib/systemd/system/graphical.target"
    } else {
        "/usr/lib/systemd/system/multi-user.target"
    };
    let _ = symlink(target_dest, default_target);

    // Enable user systemd units (e.g. `pipewire.service`, `pipewire-pulse.service`, `wireplumber.service`)
    for uunit in &spec.user_units {
        let link = user_wants.join(uunit);
        if link.symlink_metadata().is_ok() {
            let _ = fs::remove_file(&link);
        }
        let target = format!("/usr/lib/systemd/user/{}", uunit);
        let _ = symlink(target, link);
    }

    Ok(())
}

/// Renders a declarative service as a native systemd unit (`graft-<name>.service`).
/// `ordering_anchor` is an extra unit every service starts after (`graft-activate.service` in
/// GraftOS images; empty for `graft-os adopt` on a foreign host).
pub(crate) fn render_service_unit(svc: &CompiledService, ordering_anchor: &str) -> String {
    let svc_type = if svc.restart == "no" { "oneshot" } else { "simple" };
    let mut after: Vec<String> = Vec::new();
    if !ordering_anchor.is_empty() {
        after.push(ordering_anchor.to_string());
    }
    if svc.after.is_empty() {
        after.insert(0, "local-fs.target".to_string());
    }
    for dep in &svc.after {
        after.push(if dep.contains('.') {
            dep.clone()
        } else {
            format!("graft-{}.service", dep)
        });
    }
    format!(
        "[Unit]\n\
         Description={}\n\
         After={}\n\n\
         [Service]\n\
         Type={}\n\
         ExecStart=/bin/sh -c '{}'\n\
         Restart={}\n\n\
         [Install]\n\
         WantedBy=multi-user.target\n",
        svc.description,
        after.join(" "),
        svc_type,
        svc.exec.replace('\'', "'\\''"),
        svc.restart
    )
}

pub(crate) fn resolve_systemd_unit_path(rootfs: &Path, unit: &str) -> String {
    for prefix in [
        "usr/lib/systemd/system",
        "lib/systemd/system",
        "etc/systemd/system",
    ] {
        if rootfs.join(prefix).join(unit).symlink_metadata().is_ok() {
            return format!("/{}/{}", prefix, unit);
        }
    }
    // Debian names GDM's unit `gdm3.service` or `gdm.service`
    if unit == "gdm.service" {
        for prefix in ["usr/lib/systemd/system", "lib/systemd/system"] {
            if rootfs
                .join(prefix)
                .join("gdm3.service")
                .symlink_metadata()
                .is_ok()
            {
                return format!("/{}/gdm3.service", prefix);
            }
        }
    }
    format!("/usr/lib/systemd/system/{}", unit)
}

#[cfg(test)]
mod tests {
    use super::*;
    use graft::lang::eval::{
        BootloaderSpec, EnvSpec, FilesystemSpec, KernelModulesSpec, SystemSpec,
    };
    use graft::lang::types::AbiDomain;

    #[test]
    fn test_systemd_users_fstab_locale_generation() {
        let tmp = std::env::temp_dir().join(format!("graft-systemd-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("usr/lib/systemd/system")).unwrap();
        fsx::write(tmp.join("usr/lib/systemd/system/gdm3.service"), "[Unit]\n").unwrap();
        fsx::write(tmp.join("usr/lib/systemd/system/getty@.service"), "[Unit]\n").unwrap();

        let mut filesystems = BTreeMap::new();
        filesystems.insert(
            "/".into(),
            FilesystemSpec {
                device: "/dev/disk/by-uuid/abc-123".into(),
                fs_type: "btrfs".into(),
                options: vec!["subvol=@graft".into()],
            },
        );
        let mut users = BTreeMap::new();
        users.insert(
            "jihoo".into(),
            UserSpec {
                name: "jihoo".into(),
                uid: Some(1000),
                description: "jihoo".into(),
                home: "/home/jihoo".into(),
                shell: "/bin/bash".into(),
                groups: vec!["wheel".into(), "networkmanager".into()],
                password_hash: None,
                initial_password: Some("changeme".into()),
                is_normal_user: true,
            },
        );
        let mut extra_loc = BTreeMap::new();
        extra_loc.insert("LC_TIME".into(), "ko_KR.UTF-8".into());

        let spec = SystemSpec {
            hostname: "nixos".into(),
            init: "systemd".into(),
            timezone: Some("Asia/Seoul".into()),
            locale: Some(LocaleSpec {
                default: "en_US.UTF-8".into(),
                extra: extra_loc,
            }),
            bootloader: Some(BootloaderSpec {
                kind: "systemd-boot".into(),
                efi_can_touch_variables: true,
                kernel_params: vec!["quiet".into()],
                timeout: 5,
            }),
            kernel_modules: KernelModulesSpec {
                initrd: vec!["nvme".into(), "btrfs".into()],
                boot: vec!["kvm-amd".into()],
            },
            kernel: None,
            firmware: None,
            base: EnvSpec {
                domain: AbiDomain {
                    provider: "debian".into(),
                    release: "trixie".into(),
                    arch: "x86_64".into(),
                    repos: Default::default(),
                },
                packages: vec![],
            },
            apps: vec![],
            builds: vec![],
            filesystems,
            swap: vec!["/dev/disk/by-uuid/swap-1".into()],
            users,
            files: BTreeMap::new(),
            vars: BTreeMap::from([("EDITOR".into(), "nvim".into())]),
            services: BTreeMap::new(),
            enable_units: vec!["gdm.service".into(), "NetworkManager.service".into()],
            user_units: vec!["pipewire.service".into()],
            input_method: None,
        };

        install_system_configuration(&tmp, &spec, &[], 7, Some("6.12.0-amd64")).unwrap();

        assert_eq!(
            fs::read_link(tmp.join("etc/systemd/system/getty.target.wants/getty@tty1.service"))
                .unwrap(),
            Path::new("/usr/lib/systemd/system/getty@.service"),
            "a tty1 login prompt is enabled like Debian's systemd postinst does"
        );

        let fstab = fs::read_to_string(tmp.join("etc/fstab")).unwrap();
        assert!(fstab.contains("/dev/disk/by-uuid/abc-123\t/\tbtrfs\tsubvol=@graft"));
        assert!(fstab.contains("/dev/disk/by-uuid/swap-1\tnone\tswap"));

        let passwd = fs::read_to_string(tmp.join("etc/passwd")).unwrap();
        assert!(passwd.contains("jihoo:x:1000:100:jihoo:/home/jihoo:/bin/bash"));

        let group = fs::read_to_string(tmp.join("etc/group")).unwrap();
        assert!(group
            .lines()
            .any(|l| l.starts_with("wheel:x:") && l.ends_with(":jihoo")));
        assert!(group.contains("shadow:x:42:"));
        let shadow = fs::read_to_string(tmp.join("etc/shadow")).unwrap();
        assert!(shadow.lines().any(|l| l.starts_with("jihoo:$6$")), "{}", shadow);
        assert!(shadow.lines().any(|l| l.starts_with("root:!:") || l.starts_with("root:*:")));
        // no duplicate gids
        let mut gids: Vec<&str> = group.lines().map(|l| l.split(':').nth(2).unwrap()).collect();
        let n = gids.len();
        gids.sort();
        gids.dedup();
        assert_eq!(gids.len(), n, "{}", group);
        assert!(group.contains("sudo:x:27:jihoo"));

        assert_eq!(
            fs::read_link(tmp.join("etc/localtime")).unwrap(),
            Path::new("/usr/share/zoneinfo/Asia/Seoul")
        );
        assert_eq!(
            fs::read_link(tmp.join("etc/systemd/system/display-manager.service")).unwrap(),
            Path::new("/usr/lib/systemd/system/gdm3.service")
        );
        assert_eq!(
            fs::read_link(tmp.join("etc/systemd/system/default.target")).unwrap(),
            Path::new("/usr/lib/systemd/system/graphical.target")
        );
        assert!(tmp.join("usr/local/sbin/graft-activate").exists());

        let _ = fs::remove_dir_all(&tmp);
    }
}
