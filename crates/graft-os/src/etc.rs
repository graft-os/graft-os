//! Declarative `/etc`: fstab, timezone, locale, modules-load, and accounts.

use crate::fsx;
use graft::lang::eval::{LocaleSpec, SystemSpec, UserSpec};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::Path;

pub fn install_system_configuration(rootfs: &Path, spec: &SystemSpec) -> Result<(), String> {
    write_fstab(rootfs, spec)?;
    write_timezone(rootfs, spec.timezone.as_deref())?;
    if let Some(ref loc) = spec.locale {
        write_locale_config(rootfs, loc)?;
    }
    write_modules_load(rootfs, &spec.kernel_modules.boot)?;
    write_users_and_groups(rootfs, &spec.users)?;
    Ok(())
}

/// `/dev/disk/by-*` links are a udev convention; mdevd/busybox don't create them, so fstab
/// names devices by tag instead (resolved by `mount`/`swapon` via libblkid or busybox volume_id).
pub(crate) fn fstab_device(dev: &str) -> String {
    for (prefix, tag) in [
        ("/dev/disk/by-uuid/", "UUID"),
        ("/dev/disk/by-label/", "LABEL"),
        ("/dev/disk/by-partuuid/", "PARTUUID"),
        ("/dev/disk/by-partlabel/", "PARTLABEL"),
    ] {
        if let Some(v) = dev.strip_prefix(prefix) {
            return format!("{}={}", tag, v);
        }
    }
    dev.to_string()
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
            fstab_device(&f.device),
            mp,
            f.fs_type,
            opts,
            pass
        ));
    }
    for sw in &spec.swap {
        out.push_str(&format!("{}\tnone\tswap\tsw\t0\t0\n", fstab_device(sw)));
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

/// Static accounts used when the rootfs doesn't ship `/etc/passwd` / `/etc/group`
/// (matching Alpine's `alpine-baselayout-data` ids).
const FALLBACK_PASSWD: &[&str] = &[
    "root:x:0:0:root:/root:/bin/sh",
    "bin:x:1:1:bin:/bin:/sbin/nologin",
    "daemon:x:2:2:daemon:/sbin:/sbin/nologin",
    "nobody:x:65534:65534:nobody:/:/sbin/nologin",
];
const FALLBACK_GROUP: &[&str] = &[
    "root:x:0:", "bin:x:1:", "daemon:x:2:", "sys:x:3:", "adm:x:4:", "tty:x:5:", "disk:x:6:",
    "lp:x:7:", "kmem:x:9:", "wheel:x:10:", "floppy:x:11:", "mail:x:12:", "audio:x:18:",
    "cdrom:x:19:", "dialout:x:20:", "tape:x:26:", "video:x:27:", "netdev:x:28:", "kvm:x:34:",
    "shadow:x:42:", "users:x:100:", "input:x:997:", "render:x:998:", "nogroup:x:65533:",
    "nobody:x:65534:",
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

    // 1. The rootfs' own static accounts (e.g. Alpine's baselayout), else a minimal fallback
    let mut passwd = match fs::read_to_string(rootfs.join("etc/passwd")) {
        Ok(t) if !t.trim().is_empty() => Table::parse(&t),
        _ => Table::parse(&FALLBACK_PASSWD.join("\n")),
    };
    let mut group = match fs::read_to_string(rootfs.join("etc/group")) {
        Ok(t) if !t.trim().is_empty() => Table::parse(&t),
        _ => Table::parse(&FALLBACK_GROUP.join("\n")),
    };
    for g in FALLBACK_GROUP {
        let name = g.split(':').next().unwrap_or("");
        if !group.has(name) {
            let gid: u32 = g.split(':').nth(2).and_then(|v| v.parse().ok()).unwrap_or(0);
            let gid = if group.id_taken(gid) { group.free_system_id(&Table { rows: vec![] }) } else { gid };
            group.rows.push(vec![name.into(), "x".into(), gid.to_string(), String::new()]);
        }
    }

    // `/etc/shadow` (and `/etc/gshadow`) are always written, so point every account at them
    for row in passwd.rows.iter_mut().chain(group.rows.iter_mut()) {
        if row.len() > 1 {
            row[1] = "x".to_string();
        }
    }

    // 2. Declared users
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

    // Allow `wheel` to run sudo/doas (just like NixOS)
    let sudoers_path = rootfs.join("etc/sudoers.d/10-graft-wheel");
    fsx::write(
        &sudoers_path,
        "# Managed declaratively by GraftOS\n%wheel ALL=(ALL:ALL) ALL\n",
    )
    .map_err(|e| format!("write sudoers: {}", e))?;
    let _ = fs::set_permissions(&sudoers_path, fs::Permissions::from_mode(0o440));
    let doas_path = rootfs.join("etc/doas.d/10-graft-wheel.conf");
    fsx::write(&doas_path, "# Managed declaratively by GraftOS\npermit persist :wheel\n")
        .map_err(|e| format!("write doas.d: {}", e))?;
    let _ = fs::set_permissions(&doas_path, fs::Permissions::from_mode(0o600));

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use graft::lang::eval::{
        BootloaderSpec, EnvSpec, FilesystemSpec, KernelModulesSpec, SystemSpec,
    };
    use graft::lang::types::AbiDomain;

    fn spec(users: BTreeMap<String, UserSpec>) -> SystemSpec {
        let mut filesystems = BTreeMap::new();
        filesystems.insert(
            "/".into(),
            FilesystemSpec {
                device: "/dev/disk/by-uuid/abc-123".into(),
                fs_type: "btrfs".into(),
                options: vec!["subvol=@graft".into()],
            },
        );
        let mut extra_loc = BTreeMap::new();
        extra_loc.insert("LC_TIME".into(), "ko_KR.UTF-8".into());
        SystemSpec {
            hostname: "graftos".into(),
            init: "graft-init".into(),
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
                    provider: "alpine".into(),
                    release: "3.21".into(),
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
            vars: BTreeMap::new(),
            services: BTreeMap::new(),
            enable_units: vec![],
            user_units: vec![],
            input_method: None,
        }
    }

    #[test]
    fn test_users_fstab_locale_generation() {
        let tmp = std::env::temp_dir().join(format!("graft-etc-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        // Alpine baselayout ships its own static accounts, which must be kept
        fsx::write(
            tmp.join("etc/passwd"),
            "root:x:0:0:root:/root:/bin/sh\nnobody:x:65534:65534:nobody:/:/sbin/nologin\n",
        )
        .unwrap();
        fsx::write(
            tmp.join("etc/group"),
            "root:x:0:root\nwheel:x:10:root\nshadow:x:42:\nusers:x:100:games\n",
        )
        .unwrap();

        let mut users = BTreeMap::new();
        users.insert(
            "jihoo".into(),
            UserSpec {
                name: "jihoo".into(),
                uid: Some(1000),
                description: "jihoo".into(),
                home: "/home/jihoo".into(),
                shell: "/bin/sh".into(),
                groups: vec!["wheel".into()],
                password_hash: None,
                initial_password: Some("changeme".into()),
                is_normal_user: true,
            },
        );
        install_system_configuration(&tmp, &spec(users)).unwrap();

        let fstab = fs::read_to_string(tmp.join("etc/fstab")).unwrap();
        assert!(fstab.contains("UUID=abc-123\t/\tbtrfs\tsubvol=@graft"), "{}", fstab);
        assert!(fstab.contains("UUID=swap-1\tnone\tswap"), "{}", fstab);

        let passwd = fs::read_to_string(tmp.join("etc/passwd")).unwrap();
        assert!(passwd.contains("root:x:0:0:root:/root:/bin/sh"));
        assert!(passwd.contains("jihoo:x:1000:100:jihoo:/home/jihoo:/bin/sh"));
        assert!(!passwd.contains("_apt"), "no Debian service accounts: {}", passwd);

        let group = fs::read_to_string(tmp.join("etc/group")).unwrap();
        assert!(group.contains("wheel:x:10:root,jihoo"), "{}", group);
        assert!(group.contains("users:x:100:games\n"), "primary group is not a member list: {}", group);
        assert!(group.contains("shadow:x:42:"));
        assert!(!group.lines().any(|l| l.starts_with("sudo:")), "{}", group);
        let shadow = fs::read_to_string(tmp.join("etc/shadow")).unwrap();
        assert!(shadow.lines().any(|l| l.starts_with("jihoo:$6$")), "{}", shadow);
        let mut gids: Vec<&str> = group.lines().map(|l| l.split(':').nth(2).unwrap()).collect();
        let n = gids.len();
        gids.sort();
        gids.dedup();
        assert_eq!(gids.len(), n, "no duplicate gids: {}", group);

        assert!(tmp.join("etc/doas.d/10-graft-wheel.conf").exists());
        assert_eq!(
            fs::read_to_string(tmp.join("etc/modules-load.d/graft.conf")).unwrap(),
            "# Generated declaratively by GraftOS\nkvm-amd\n"
        );
        assert_eq!(
            fs::read_link(tmp.join("etc/localtime")).unwrap(),
            Path::new("/usr/share/zoneinfo/Asia/Seoul")
        );
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_fallback_accounts_without_baselayout() {
        let tmp = std::env::temp_dir().join(format!("graft-etc-fb-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let mut users = BTreeMap::new();
        users.insert(
            "root".into(),
            UserSpec {
                name: "root".into(),
                uid: Some(0),
                description: "root".into(),
                home: "/root".into(),
                shell: "/bin/sh".into(),
                groups: vec![],
                password_hash: Some("$6$x$y".into()),
                initial_password: None,
                is_normal_user: false,
            },
        );
        install_system_configuration(&tmp, &spec(users)).unwrap();
        let passwd = fs::read_to_string(tmp.join("etc/passwd")).unwrap();
        assert!(passwd.starts_with("root:x:0:0:root:/root:/bin/sh\n"), "{}", passwd);
        let shadow = fs::read_to_string(tmp.join("etc/shadow")).unwrap();
        assert!(shadow.starts_with("root:$6$x$y:"), "{}", shadow);
        let _ = fs::remove_dir_all(&tmp);
    }
}
