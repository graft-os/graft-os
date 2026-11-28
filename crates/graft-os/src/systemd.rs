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
    fs::write(rootfs.join("etc/fstab"), out).map_err(|e| format!("write /etc/fstab: {}", e))?;
    Ok(())
}

fn write_timezone(rootfs: &Path, timezone: Option<&str>) -> Result<(), String> {
    let Some(tz) = timezone else {
        return Ok(());
    };
    fs::create_dir_all(rootfs.join("etc")).map_err(|e| format!("mkdir /etc: {}", e))?;
    fs::write(rootfs.join("etc/timezone"), format!("{}\n", tz))
        .map_err(|e| format!("write /etc/timezone: {}", e))?;
    let localtime = rootfs.join("etc/localtime");
    if localtime.symlink_metadata().is_ok() {
        let _ = fs::remove_file(&localtime);
    }
    let _ = symlink(format!("/usr/share/zoneinfo/{}", tz), &localtime);
    Ok(())
}

fn write_locale_config(rootfs: &Path, loc: &LocaleSpec) -> Result<(), String> {
    fs::create_dir_all(rootfs.join("etc")).map_err(|e| format!("mkdir /etc: {}", e))?;
    let mut conf = format!("LANG={}\n", loc.default);
    let mut locales_to_gen = vec![loc.default.clone()];
    for (k, v) in &loc.extra {
        conf.push_str(&format!("{}={}\n", k, v));
        if !locales_to_gen.contains(v) {
            locales_to_gen.push(v.clone());
        }
    }
    fs::write(rootfs.join("etc/locale.conf"), &conf)
        .map_err(|e| format!("write /etc/locale.conf: {}", e))?;
    fs::write(rootfs.join("etc/default/locale"), &conf).ok();

    let mut gen = String::from("# Generated declaratively by GraftOS\n");
    for l in &locales_to_gen {
        gen.push_str(&format!("{} UTF-8\n", l));
    }
    fs::write(rootfs.join("etc/locale.gen"), gen)
        .map_err(|e| format!("write /etc/locale.gen: {}", e))?;
    Ok(())
}

fn write_modules_load(rootfs: &Path, boot_mods: &[String]) -> Result<(), String> {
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
    fs::write(dir.join("graft.conf"), content)
        .map_err(|e| format!("write modules-load.d/graft.conf: {}", e))?;
    Ok(())
}

fn write_environment_d(rootfs: &Path, vars: &BTreeMap<String, String>) -> Result<(), String> {
    if vars.is_empty() {
        return Ok(());
    }
    let dir = rootfs.join("etc/environment.d");
    fs::create_dir_all(&dir).map_err(|e| format!("mkdir environment.d: {}", e))?;
    let mut out = String::from("# Generated declaratively by GraftOS\n");
    for (k, v) in vars {
        out.push_str(&format!("{}={}\n", k, v));
    }
    fs::write(dir.join("50-graft.conf"), out)
        .map_err(|e| format!("write environment.d/50-graft.conf: {}", e))?;
    Ok(())
}

fn write_users_and_groups(rootfs: &Path, users: &BTreeMap<String, UserSpec>) -> Result<(), String> {
    if users.is_empty() {
        return Ok(());
    }
    fs::create_dir_all(rootfs.join("etc/sudoers.d"))
        .map_err(|e| format!("mkdir sudoers.d: {}", e))?;

    // Baseline Linux + Debian system accounts required by systemd, dbus, gdm, pipewire, cups
    let mut passwd_lines = vec![
        "root:x:0:0:root:/root:/bin/bash".to_string(),
        "daemon:x:1:1:daemon:/usr/sbin:/usr/sbin/nologin".to_string(),
        "bin:x:2:2:bin:/bin:/usr/sbin/nologin".to_string(),
        "sys:x:3:3:sys:/dev:/usr/sbin/nologin".to_string(),
        "nobody:x:65534:65534:nobody:/nonexistent:/usr/sbin/nologin".to_string(),
        "messagebus:x:100:101:D-Bus:/nonexistent:/usr/sbin/nologin".to_string(),
        "systemd-network:x:101:102:systemd Network Management:/:/usr/sbin/nologin".to_string(),
        "systemd-resolve:x:102:103:systemd Resolver:/:/usr/sbin/nologin".to_string(),
        "systemd-timesync:x:103:104:systemd Time Synchronization:/:/usr/sbin/nologin".to_string(),
        "polkitd:x:104:105:polkit:/:/usr/sbin/nologin".to_string(),
        "rtkit:x:105:106:RealtimeKit:/proc:/usr/sbin/nologin".to_string(),
        "Debian-gdm:x:106:107:Gnome Display Manager:/var/lib/gdm3:/bin/false".to_string(),
        "lp:x:7:7:lp:/var/spool/lpd:/usr/sbin/nologin".to_string(),
        "_apt:x:107:65534::/nonexistent:/usr/sbin/nologin".to_string(),
    ];

    let mut shadow_lines = vec![
        "root:*:19900:0:99999:7:::".to_string(),
        "nobody:*:19900:0:99999:7:::".to_string(),
        "messagebus:*:19900:0:99999:7:::".to_string(),
        "polkitd:*:19900:0:99999:7:::".to_string(),
        "rtkit:*:19900:0:99999:7:::".to_string(),
        "Debian-gdm:*:19900:0:99999:7:::".to_string(),
    ];

    let mut group_members: BTreeMap<String, (u32, Vec<String>)> = BTreeMap::new();
    for (gname, gid) in [
        ("root", 0u32),
        ("daemon", 1),
        ("bin", 2),
        ("sys", 3),
        ("tty", 5),
        ("disk", 6),
        ("lp", 7),
        ("wheel", 10),
        ("sudo", 27),
        ("audio", 29),
        ("video", 44),
        ("plugdev", 46),
        ("users", 100),
        ("messagebus", 101),
        ("systemd-network", 102),
        ("systemd-resolve", 103),
        ("systemd-timesync", 104),
        ("polkitd", 105),
        ("rtkit", 106),
        ("Debian-gdm", 107),
        ("input", 108),
        ("render", 109),
        ("kvm", 110),
        ("netdev", 111),
        ("networkmanager", 112),
        ("lpadmin", 113),
        ("nogroup", 65534),
    ] {
        group_members.insert(gname.to_string(), (gid, Vec::new()));
    }

    let mut next_uid = 1000u32;
    let mut next_custom_gid = 2000u32;

    for (uname, u) in users {
        let uid = u.uid.unwrap_or_else(|| {
            let v = next_uid;
            next_uid += 1;
            v
        });
        let gid = if u.is_normal_user { 100 } else { uid }; // `users` group (gid 100, NixOS-compatible!)
        passwd_lines.push(format!(
            "{}:x:{}:{}:{}:{}:{}",
            uname, uid, gid, u.description, u.home, u.shell
        ));
        let pw = u.password_hash.as_deref().unwrap_or("!");
        shadow_lines.push(format!("{}:{}:19900:0:99999:7:::", uname, pw));

        // Add user to declared groups + standard desktop hardware groups for normal users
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
            let entry = group_members.entry(g).or_insert_with(|| {
                let assigned = next_custom_gid;
                next_custom_gid += 1;
                (assigned, Vec::new())
            });
            if !entry.1.contains(uname) {
                entry.1.push(uname.clone());
            }
        }

        let _ = fs::create_dir_all(rootfs.join(u.home.trim_start_matches('/')));
    }

    let mut group_vec: Vec<(u32, String, Vec<String>)> = group_members
        .into_iter()
        .map(|(name, (gid, members))| (gid, name, members))
        .collect();
    group_vec.sort_by_key(|(gid, _, _)| *gid);

    let mut group_lines = Vec::new();
    for (gid, name, members) in group_vec {
        group_lines.push(format!("{}:x:{}:{}", name, gid, members.join(",")));
    }

    fs::write(rootfs.join("etc/passwd"), passwd_lines.join("\n") + "\n")
        .map_err(|e| format!("write /etc/passwd: {}", e))?;
    fs::write(rootfs.join("etc/group"), group_lines.join("\n") + "\n")
        .map_err(|e| format!("write /etc/group: {}", e))?;
    let shadow_path = rootfs.join("etc/shadow");
    fs::write(&shadow_path, shadow_lines.join("\n") + "\n")
        .map_err(|e| format!("write /etc/shadow: {}", e))?;
    let _ = fs::set_permissions(&shadow_path, fs::Permissions::from_mode(0o640));

    // Allow `wheel` and `sudo` groups to run sudo (just like NixOS)
    let sudoers_path = rootfs.join("etc/sudoers.d/10-graft-wheel");
    fs::write(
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
    fs::write(&act_path, script).map_err(|e| format!("write graft-activate: {}", e))?;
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
    fs::write(sys_units.join("graft-activate.service"), act_unit)
        .map_err(|e| format!("write graft-activate.service: {}", e))?;
    let _ = symlink(
        "/etc/systemd/system/graft-activate.service",
        sysinit_wants.join("graft-activate.service"),
    );

    // Compile each declarative `system.services` entry into a native systemd `.service` unit!
    for svc in compiled_services {
        let unit_name = format!("graft-{}.service", svc.name);
        let svc_type = if svc.restart == "no" { "oneshot" } else { "simple" };
        let after_units: Vec<String> = svc
            .after
            .iter()
            .map(|dep| {
                if dep.contains('.') {
                    dep.clone()
                } else {
                    format!("graft-{}.service", dep)
                }
            })
            .collect();
        let after_line = if after_units.is_empty() {
            "After=local-fs.target graft-activate.service".to_string()
        } else {
            format!("After=graft-activate.service {}", after_units.join(" "))
        };
        let unit_content = format!(
            "[Unit]\n\
             Description={}\n\
             {}\n\n\
             [Service]\n\
             Type={}\n\
             ExecStart=/bin/sh -c '{}'\n\
             Restart={}\n\n\
             [Install]\n\
             WantedBy=multi-user.target\n",
            svc.description,
            after_line,
            svc_type,
            svc.exec.replace('\'', "'\\''"),
            svc.restart
        );
        fs::write(sys_units.join(&unit_name), unit_content)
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

fn resolve_systemd_unit_path(rootfs: &Path, unit: &str) -> String {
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
        fs::write(tmp.join("usr/lib/systemd/system/gdm3.service"), "[Unit]\n").unwrap();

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
        };

        install_system_configuration(&tmp, &spec, &[], 7, Some("6.12.0-amd64")).unwrap();

        let fstab = fs::read_to_string(tmp.join("etc/fstab")).unwrap();
        assert!(fstab.contains("/dev/disk/by-uuid/abc-123\t/\tbtrfs\tsubvol=@graft"));
        assert!(fstab.contains("/dev/disk/by-uuid/swap-1\tnone\tswap"));

        let passwd = fs::read_to_string(tmp.join("etc/passwd")).unwrap();
        assert!(passwd.contains("jihoo:x:1000:100:jihoo:/home/jihoo:/bin/bash"));

        let group = fs::read_to_string(tmp.join("etc/group")).unwrap();
        assert!(group.contains("wheel:x:10:jihoo"));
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
