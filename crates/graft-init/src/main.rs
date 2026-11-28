use serde::Deserialize;
use std::collections::HashMap;
use std::ffi::CString;
use std::fs::{self, OpenOptions};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};

#[derive(Debug, Clone, Deserialize)]
struct ServiceEntry {
    name: String,
    description: String,
    exec: String,
    restart: String,
    enabled: bool,
}

fn mount_fs(source: &str, target: &str, fstype: &str, flags: libc::c_ulong) {
    let _ = fs::create_dir_all(target);
    let c_src = CString::new(source).unwrap();
    let c_tgt = CString::new(target).unwrap();
    let c_fs = CString::new(fstype).unwrap();
    unsafe {
        let rc = libc::mount(
            c_src.as_ptr(),
            c_tgt.as_ptr(),
            c_fs.as_ptr(),
            flags,
            std::ptr::null(),
        );
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            eprintln!("[graft-init] warning: mount {} on {}: {}", fstype, target, err);
        }
    }
}

fn set_hostname_from_etc() -> String {
    let host = fs::read_to_string("/etc/hostname")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "graftos".to_string());
    unsafe {
        let _ = libc::sethostname(host.as_ptr() as *const libc::c_char, host.len());
    }
    host
}

fn pick_shell() -> &'static str {
    for cand in [
        "/usr/bin/bash",
        "/bin/bash",
        "/bin/sh",
        "/usr/bin/sh",
        "/bin/busybox",
    ] {
        if Path::new(cand).exists() {
            return cand;
        }
    }
    "/bin/sh"
}

fn load_services() -> Vec<ServiceEntry> {
    let Ok(data) = fs::read_to_string("/etc/graft/services.json") else {
        return Vec::new();
    };
    serde_json::from_str(&data).unwrap_or_default()
}

fn spawn_service(svc: &ServiceEntry) -> Option<u32> {
    let _ = fs::create_dir_all("/run/graft-sv");
    let _ = fs::create_dir_all("/var/log/graft");
    let log_path = format!("/var/log/graft/{}.log", svc.name);
    let log_file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .ok();

    let mut cmd = Command::new("/bin/sh");
    cmd.args(["-c", &svc.exec])
        .env("PATH", "/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin")
        .stdin(Stdio::null());

    if let Some(f) = log_file {
        if let Ok(f2) = f.try_clone() {
            cmd.stdout(Stdio::from(f)).stderr(Stdio::from(f2));
        }
    }

    match cmd.spawn() {
        Ok(child) => {
            let pid = child.id();
            let _ = fs::write(format!("/run/graft-sv/{}.pid", svc.name), format!("{}\n", pid));
            let _ = fs::write(format!("/run/graft-sv/{}.state", svc.name), "running\n");
            println!("  [ OK ] Started {} ({}, pid={})", svc.name, svc.description, pid);
            Some(pid)
        }
        Err(e) => {
            let _ = fs::write(format!("/run/graft-sv/{}.state", svc.name), "failed\n");
            eprintln!("  [FAIL] Could not start {}: {}", svc.name, e);
            None
        }
    }
}

fn main() {
    // 1. Mount core virtual Linux filesystems
    mount_fs("proc", "/proc", "proc", 0);
    mount_fs("sysfs", "/sys", "sysfs", 0);
    mount_fs("devtmpfs", "/dev", "devtmpfs", 0);
    mount_fs("tmpfs", "/tmp", "tmpfs", 0);
    mount_fs("tmpfs", "/run", "tmpfs", 0);

    // 2. Apply declarative hostname
    let hostname = set_hostname_from_etc();

    // 3. Print GraftOS banner
    println!();
    println!("============================================================");
    println!("  GraftOS — Declarative Immutable Linux (Debian Trixie)");
    println!("  PID 1: graft-init (Rust) | Host: {}", hostname);
    println!("============================================================");
    if let Ok(gen_info) = fs::read_to_string("/etc/graft/generation.txt") {
        print!("{}", gen_info);
    }

    // 4. Start declarative services in topological order & track supervised PIDs
    let services = load_services();
    let mut supervised: HashMap<i32, ServiceEntry> = HashMap::new();
    if !services.is_empty() {
        println!("[graft-init] Starting declarative services...");
        for svc in services {
            if !svc.enabled {
                let _ = fs::create_dir_all("/run/graft-sv");
                let _ = fs::write(format!("/run/graft-sv/{}.state", svc.name), "disabled\n");
                continue;
            }
            if svc.restart == "no" {
                // Oneshot: run synchronously in dependency order
                let status = Command::new("/bin/sh")
                    .args(["-c", &svc.exec])
                    .env("PATH", "/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin")
                    .status();
                let _ = fs::create_dir_all("/run/graft-sv");
                match status {
                    Ok(s) if s.success() => {
                        let _ = fs::write(format!("/run/graft-sv/{}.state", svc.name), "exited(ok)\n");
                        println!("  [ OK ] Completed oneshot {} ({})", svc.name, svc.description);
                    }
                    _ => {
                        let _ = fs::write(format!("/run/graft-sv/{}.state", svc.name), "failed\n");
                        eprintln!("  [FAIL] Oneshot {} failed", svc.name);
                    }
                }
            } else if let Some(pid) = spawn_service(&svc) {
                supervised.insert(pid as i32, svc);
            }
        }
    }

    if let Ok(motd) = fs::read_to_string("/etc/motd") {
        println!();
        print!("{}", motd);
    }
    println!();

    // 5. Spawn interactive shell and supervise services + reap zombies in PID 1 loop
    let shell_bin = pick_shell();
    loop {
        let mut cmd = Command::new(shell_bin);
        if shell_bin.ends_with("busybox") {
            cmd.arg("sh");
        }
        cmd.env("PATH", "/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin")
            .env("HOME", "/root")
            .env("TERM", "xterm-256color")
            .env("PS1", format!("root@{} # ", hostname))
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit());

        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }

        match cmd.spawn() {
            Ok(mut child) => {
                let shell_pid = child.id() as i32;
                loop {
                    let mut status: libc::c_int = 0;
                    let pid = unsafe { libc::waitpid(-1, &mut status, 0) };
                    if pid <= 0 {
                        break;
                    }
                    if pid == shell_pid {
                        let _ = child.try_wait();
                        break;
                    }
                    if let Some(svc) = supervised.remove(&pid) {
                        let exited_ok = libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0;
                        let should_restart = svc.restart == "always"
                            || (svc.restart == "on-failure" && !exited_ok);
                        if should_restart {
                            if let Some(new_pid) = spawn_service(&svc) {
                                supervised.insert(new_pid as i32, svc);
                            }
                        } else {
                            let _ = fs::write(
                                format!("/run/graft-sv/{}.state", svc.name),
                                if exited_ok { "stopped\n" } else { "failed\n" },
                            );
                        }
                    }
                }
                println!("[graft-init] shell exited; respawning...");
            }
            Err(e) => {
                eprintln!("[graft-init] failed to spawn {}: {}", shell_bin, e);
                std::thread::sleep(std::time::Duration::from_secs(2));
            }
        }
    }
}
