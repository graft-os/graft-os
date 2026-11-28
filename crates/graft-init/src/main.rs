use std::ffi::CString;
use std::fs;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};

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
    for cand in ["/usr/bin/bash", "/bin/bash", "/bin/sh", "/usr/bin/sh", "/bin/busybox"] {
        if Path::new(cand).exists() {
            return cand;
        }
    }
    "/bin/sh"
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

    // 3. Print GraftOS banner & declarative MOTD
    println!();
    println!("============================================================");
    println!("  GraftOS — Declarative Immutable Linux (Debian Trixie)");
    println!("  PID 1: graft-init (Rust) | Host: {}", hostname);
    println!("============================================================");
    if let Ok(gen_info) = fs::read_to_string("/etc/graft/generation.txt") {
        print!("{}", gen_info);
    }
    if let Ok(motd) = fs::read_to_string("/etc/motd") {
        println!();
        print!("{}", motd);
    }
    println!();

    // 4. Spawn interactive shell and reap zombie processes as PID 1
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
                let _ = child.wait();
                // Reap any orphaned zombie children
                loop {
                    let mut status: libc::c_int = 0;
                    let pid = unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) };
                    if pid <= 0 {
                        break;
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
