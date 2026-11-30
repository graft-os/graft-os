//! `graft-init`: minimal Rust PID 1 for GraftOS.
//!
//! Responsibilities:
//! * mount the core virtual filesystems (`/proc`, `/sys`, `/dev`, `/dev/pts`, `/dev/shm`, `/run`, `/tmp`)
//! * remount `/` as declared in `/etc/fstab`, mount the rest of it and enable swap
//! * start declarative services from `/etc/graft/services.json` in topological order
//! * supervise them (`restart = always | on-failure | no`) with crash-loop backoff
//! * reap every orphaned zombie
//! * console: an interactive root shell (`/etc/graft/console` = `shell`, the default) or nothing
//!   (`none`, when gettys are declared as services); `graft.rescue` on the kernel command line
//!   always gets the shell
//! * shut down cleanly on signals (busybox-compatible):
//!   `SIGTERM`/`SIGINT` (Ctrl-Alt-Del) = reboot, `SIGUSR1` = halt, `SIGUSR2` = poweroff:
//!   services stop in reverse start order, then swap is disabled, filesystems unmounted and `/`
//!   remounted read-only
//! * `SIGHUP` = process `graft-ctl` requests (`/run/graft-sv/<name>.want`)

mod backoff;

use backoff::RestartTracker;
use serde::Deserialize;
use std::collections::HashMap;
use std::ffi::CString;
use std::fs::{self, OpenOptions};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const RUN_DIR: &str = "/run/graft-sv";
const LOG_DIR: &str = "/var/log/graft";
const DEFAULT_PATH: &str = "/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin";

#[derive(Debug, Clone, Deserialize)]
struct ServiceEntry {
    name: String,
    #[serde(default)]
    description: String,
    exec: String,
    #[serde(default = "default_restart")]
    restart: String,
    #[serde(default = "default_true")]
    enabled: bool,
}

fn default_restart() -> String {
    "always".to_string()
}
fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shutdown {
    Reboot,
    Halt,
    Poweroff,
}

/// Whether `target` is already a mount point (e.g. moved over by the Stage-1 initrd, which
/// keeps `/run/graft/booted-generation`): a second tmpfs would hide it.
fn is_mounted(target: &str) -> bool {
    fs::read_to_string("/proc/self/mounts")
        .map(|m| m.lines().any(|l| l.split_whitespace().nth(1) == Some(target)))
        .unwrap_or(false)
}

fn mount_fs(source: &str, target: &str, fstype: &str, flags: libc::c_ulong, data: Option<&str>) {
    if is_mounted(target) {
        return;
    }
    let _ = fs::create_dir_all(target);
    let c_src = CString::new(source).unwrap();
    let c_tgt = CString::new(target).unwrap();
    let c_fs = CString::new(fstype).unwrap();
    let c_data = data.map(|d| CString::new(d).unwrap());
    let rc = unsafe {
        libc::mount(
            c_src.as_ptr(),
            c_tgt.as_ptr(),
            c_fs.as_ptr(),
            flags,
            c_data
                .as_ref()
                .map(|d| d.as_ptr() as *const libc::c_void)
                .unwrap_or(std::ptr::null()),
        )
    };
    if rc != 0 {
        let err = std::io::Error::last_os_error();
        // Already mounted by the Stage-1 initrd (moved with switch_root): not an error.
        if err.raw_os_error() != Some(libc::EBUSY) {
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

/// One `/etc/fstab` line: (device, mount point, type, options).
fn parse_fstab(text: &str) -> Vec<(String, String, String, Vec<String>)> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            if f.len() < 3 {
                return None;
            }
            let opts = f.get(3).unwrap_or(&"defaults");
            Some((
                f[0].to_string(),
                f[1].to_string(),
                f[2].to_string(),
                opts.split(',').map(str::to_string).collect(),
            ))
        })
        .collect()
}

/// Root is mounted by the Stage-1 initrd; honour `ro`/`rw` of its fstab entry.
fn remount_root(fstab: &[(String, String, String, Vec<String>)]) {
    let Some((_, _, _, opts)) = fstab.iter().find(|(_, mp, _, _)| mp == "/") else {
        return;
    };
    let mut flags = libc::MS_REMOUNT;
    if opts.iter().any(|o| o == "ro") {
        flags |= libc::MS_RDONLY;
    }
    let root = CString::new("/").unwrap();
    let rc = unsafe {
        libc::mount(std::ptr::null(), root.as_ptr(), std::ptr::null(), flags, std::ptr::null())
    };
    if rc != 0 {
        eprintln!(
            "[graft-init] warning: remount / ({}): {}",
            if flags & libc::MS_RDONLY != 0 { "ro" } else { "rw" },
            std::io::Error::last_os_error()
        );
    }
}

/// Runs a sysinit helper (e.g. `mount -a`) to completion, reporting failures.
fn run_sysinit(what: &str, argv: &[&str]) {
    if !Path::new(argv[0]).exists() {
        return;
    }
    let mut cmd = Command::new(argv[0]);
    cmd.args(&argv[1..]).env("PATH", DEFAULT_PATH).stdin(Stdio::null());
    child_pre_exec(&mut cmd, false);
    match cmd.status() {
        Ok(s) if s.success() => {}
        Ok(s) => eprintln!("[graft-init] warning: {} exited with {}", what, s),
        Err(e) => eprintln!("[graft-init] warning: {}: {}", what, e),
    }
}

/// Mounts `/etc/fstab` (UUID=/LABEL= resolution is left to `mount`) and enables its swap.
fn mount_fstab() {
    let Ok(text) = fs::read_to_string("/etc/fstab") else {
        return;
    };
    let fstab = parse_fstab(&text);
    remount_root(&fstab);
    for (_, mp, fstype, _) in &fstab {
        if mp.starts_with('/') && fstype != "swap" {
            let _ = fs::create_dir_all(mp);
        }
    }
    run_sysinit("mount -a", &["/bin/mount", "-a"]);
    if fstab.iter().any(|(_, _, t, _)| t == "swap") {
        run_sysinit("swapon -a", &["/sbin/swapon", "-a"]);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Console {
    Shell,
    None,
}

/// `/etc/graft/console` (`shell` | `none`); `graft.rescue` on the kernel command line wins.
fn console_policy(config: &str, cmdline: &str) -> Console {
    if cmdline.split_whitespace().any(|a| a == "graft.rescue") {
        return Console::Shell;
    }
    match config.trim() {
        "none" | "login" => Console::None,
        _ => Console::Shell,
    }
}

fn pick_shell() -> &'static str {
    for cand in ["/usr/bin/bash", "/bin/bash", "/bin/sh", "/usr/bin/sh", "/bin/busybox"] {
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
    match serde_json::from_str(&data) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("[graft-init] warning: invalid /etc/graft/services.json: {}", e);
            Vec::new()
        }
    }
}

fn write_state(name: &str, state: &str) {
    let _ = fs::create_dir_all(RUN_DIR);
    let _ = fs::write(format!("{}/{}.state", RUN_DIR, name), format!("{}\n", state));
}

fn read_state(name: &str) -> String {
    fs::read_to_string(format!("{}/{}.state", RUN_DIR, name))
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

/// Signals handled synchronously through `sigtimedwait`.
fn handled_signals() -> libc::sigset_t {
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for sig in [
            libc::SIGCHLD,
            libc::SIGTERM,
            libc::SIGINT,
            libc::SIGHUP,
            libc::SIGUSR1,
            libc::SIGUSR2,
        ] {
            libc::sigaddset(&mut set, sig);
        }
        set
    }
}

/// Child setup: own session/process group and default signal mask.
fn child_pre_exec(cmd: &mut Command, controlling_tty: bool) {
    unsafe {
        cmd.pre_exec(move || {
            let mut empty: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut empty);
            libc::sigprocmask(libc::SIG_SETMASK, &empty, std::ptr::null_mut());
            libc::setsid();
            if controlling_tty {
                // Take the console as controlling terminal so job control / Ctrl-C work.
                libc::ioctl(0, libc::TIOCSCTTY as _, 1);
            }
            Ok(())
        });
    }
}

fn service_command(svc: &ServiceEntry) -> Command {
    let mut cmd = Command::new("/bin/sh");
    cmd.args(["-c", &svc.exec])
        .env("PATH", DEFAULT_PATH)
        .stdin(Stdio::null());
    let _ = fs::create_dir_all(LOG_DIR);
    if let Ok(f) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(format!("{}/{}.log", LOG_DIR, svc.name))
    {
        if let Ok(f2) = f.try_clone() {
            cmd.stdout(Stdio::from(f)).stderr(Stdio::from(f2));
        }
    }
    child_pre_exec(&mut cmd, false);
    cmd
}

fn spawn_service(svc: &ServiceEntry) -> Option<i32> {
    match service_command(svc).spawn() {
        Ok(child) => {
            let pid = child.id() as i32;
            let _ = fs::write(format!("{}/{}.pid", RUN_DIR, svc.name), format!("{}\n", pid));
            write_state(&svc.name, "running");
            println!("  [ OK ] Started {} ({}, pid={})", svc.name, svc.description, pid);
            Some(pid)
        }
        Err(e) => {
            write_state(&svc.name, "failed");
            eprintln!("  [FAIL] Could not start {}: {}", svc.name, e);
            None
        }
    }
}

fn run_oneshot(svc: &ServiceEntry) {
    let status = service_command(svc).status();
    match status {
        Ok(s) if s.success() => {
            write_state(&svc.name, "exited(ok)");
            println!("  [ OK ] Completed oneshot {} ({})", svc.name, svc.description);
        }
        _ => {
            write_state(&svc.name, "failed");
            eprintln!("  [FAIL] Oneshot {} failed", svc.name);
        }
    }
}

fn spawn_shell(shell_bin: &str, hostname: &str) -> Option<i32> {
    let mut cmd = Command::new(shell_bin);
    if shell_bin.ends_with("busybox") {
        cmd.arg("sh");
    }
    cmd.env("PATH", DEFAULT_PATH)
        .env("HOME", "/root")
        .env("TERM", "xterm-256color")
        .env("PS1", format!("root@{} # ", hostname))
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    child_pre_exec(&mut cmd, true);
    match cmd.spawn() {
        Ok(child) => Some(child.id() as i32),
        Err(e) => {
            eprintln!("[graft-init] failed to spawn {}: {}", shell_bin, e);
            None
        }
    }
}

struct Init {
    services: HashMap<String, ServiceEntry>,
    /// Topological start order (stopped in reverse at shutdown)
    order: Vec<String>,
    console: Console,
    /// pid -> service name
    running: HashMap<i32, String>,
    /// service name -> earliest restart time
    pending: HashMap<String, Instant>,
    tracker: RestartTracker,
    shell_bin: &'static str,
    hostname: String,
    shell_pid: Option<i32>,
    shell_started: Instant,
    shell_respawn_at: Option<Instant>,
}

impl Init {
    fn start(&mut self, name: &str) {
        if self.running.values().any(|n| n == name) {
            return;
        }
        let Some(svc) = self.services.get(name).cloned() else {
            eprintln!("[graft-init] unknown service '{}'", name);
            return;
        };
        self.pending.remove(name);
        if svc.restart == "no" {
            run_oneshot(&svc);
        } else if let Some(pid) = spawn_service(&svc) {
            self.running.insert(pid, svc.name.clone());
        }
    }

    fn stop(&mut self, name: &str) {
        self.pending.remove(name);
        write_state(name, "stopped");
        let pids: Vec<i32> = self
            .running
            .iter()
            .filter(|(_, n)| n.as_str() == name)
            .map(|(p, _)| *p)
            .collect();
        for pid in pids {
            unsafe {
                // Services run in their own process group (setsid): stop the whole group.
                libc::kill(-pid, libc::SIGTERM);
            }
        }
    }

    fn on_exit(&mut self, pid: i32, status: libc::c_int) {
        if Some(pid) == self.shell_pid {
            self.shell_pid = None;
            let delay = if self.shell_started.elapsed() < Duration::from_secs(2) {
                Duration::from_secs(2)
            } else {
                Duration::ZERO
            };
            println!("[graft-init] shell exited; respawning...");
            self.shell_respawn_at = Some(Instant::now() + delay);
            return;
        }
        let Some(name) = self.running.remove(&pid) else {
            return; // orphan reaped
        };
        let _ = fs::remove_file(format!("{}/{}.pid", RUN_DIR, name));
        let Some(svc) = self.services.get(&name).cloned() else { return };
        let exited_ok = libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0;
        // `graft-ctl stop` marks the service stopped before signalling it: honour that.
        if read_state(&name) == "stopped" {
            return;
        }
        let should_restart =
            svc.restart == "always" || (svc.restart == "on-failure" && !exited_ok);
        if !should_restart {
            write_state(&name, if exited_ok { "stopped" } else { "failed" });
            return;
        }
        let now = Instant::now();
        match self.tracker.record_exit(&name, now) {
            Some(delay) => {
                if delay > Duration::ZERO {
                    eprintln!(
                        "  [WARN] {} is crash-looping; restarting in {}s",
                        name,
                        delay.as_secs()
                    );
                    write_state(&name, "backoff");
                }
                self.pending.insert(name, now + delay);
            }
            None => {
                eprintln!("  [FAIL] {} restarted too often; giving up", name);
                write_state(&name, "failed");
            }
        }
    }

    fn reap(&mut self) {
        loop {
            let mut status: libc::c_int = 0;
            let pid = unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) };
            if pid <= 0 {
                break;
            }
            self.on_exit(pid, status);
        }
    }

    /// Handle `graft-ctl` requests: `/run/graft-sv/<name>.want` containing start|stop|restart.
    fn process_requests(&mut self) {
        let Ok(rd) = fs::read_dir(RUN_DIR) else { return };
        let mut reqs = Vec::new();
        for e in rd.flatten() {
            let fname = e.file_name().to_string_lossy().to_string();
            if let Some(name) = fname.strip_suffix(".want") {
                let action = fs::read_to_string(e.path()).unwrap_or_default();
                let _ = fs::remove_file(e.path());
                reqs.push((name.to_string(), action.trim().to_string()));
            }
        }
        for (name, action) in reqs {
            match action.as_str() {
                "start" => {
                    self.tracker.reset(&name);
                    self.start(&name);
                }
                "stop" => self.stop(&name),
                "restart" => {
                    self.stop(&name);
                    // Started once the old instance has been reaped (see run loop).
                    self.tracker.reset(&name);
                    self.pending.insert(name, Instant::now() + Duration::from_millis(200));
                }
                other => eprintln!("[graft-init] unknown request '{}' for {}", other, name),
            }
        }
    }

    fn run_due(&mut self) {
        let now = Instant::now();
        let due: Vec<String> = self
            .pending
            .iter()
            .filter(|(_, t)| **t <= now)
            .map(|(n, _)| n.clone())
            .collect();
        for name in due {
            if self.running.values().any(|n| *n == name) {
                // Old instance still shutting down; retry shortly.
                self.pending.insert(name, now + Duration::from_millis(200));
                continue;
            }
            self.pending.remove(&name);
            self.start(&name);
        }
        if let Some(t) = self.shell_respawn_at {
            if t <= now {
                self.shell_respawn_at = None;
                self.shell_started = Instant::now();
                self.shell_pid = spawn_shell(self.shell_bin, &self.hostname);
                if self.shell_pid.is_none() {
                    self.shell_respawn_at = Some(now + Duration::from_secs(2));
                }
            }
        }
    }

    fn next_deadline(&self) -> Option<Instant> {
        self.pending
            .values()
            .copied()
            .chain(self.shell_respawn_at)
            .min()
    }
}

/// Waits up to `timeout` for `pid` to exit, reaping (and dropping) anything else meanwhile.
fn wait_for_exit(pid: i32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        let mut status = 0;
        let r = unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) };
        if r == pid || (r < 0 && unsafe { libc::kill(pid, 0) } != 0) {
            return true;
        }
        if r <= 0 {
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

/// Mount points to unmount at shutdown, innermost first. `/` and the kernel's virtual
/// filesystems stay (`/` is remounted read-only afterwards).
fn unmount_order(mounts: &str) -> Vec<String> {
    const KEEP: &[&str] = &["/", "/proc", "/sys", "/dev", "/dev/pts", "/dev/shm", "/run"];
    let mut out: Vec<String> = mounts
        .lines()
        .filter_map(|l| l.split_whitespace().nth(1))
        // /proc/mounts escapes spaces etc. as octal (`\040`)
        .map(|m| m.replace("\\040", " "))
        .filter(|m| !KEEP.contains(&m.as_str()) && !m.starts_with("/sys/") && !m.starts_with("/proc/"))
        .collect();
    out.reverse();
    out
}

fn shutdown(how: Shutdown, init: &mut Init) -> ! {
    println!("[graft-init] shutting down ({:?})...", how);
    // 1. Services in reverse start order, each given a moment to exit cleanly
    for name in init.order.clone().iter().rev() {
        let pids: Vec<i32> = init
            .running
            .iter()
            .filter(|(_, n)| *n == name)
            .map(|(p, _)| *p)
            .collect();
        for pid in pids {
            write_state(name, "stopped");
            unsafe {
                libc::kill(-pid, libc::SIGTERM);
            }
            if !wait_for_exit(pid, Duration::from_secs(3)) {
                eprintln!("[graft-init] {} did not stop in time; killing", name);
                unsafe {
                    libc::kill(-pid, libc::SIGKILL);
                }
                wait_for_exit(pid, Duration::from_secs(1));
            }
            init.running.remove(&pid);
        }
    }
    // 2. Everything else (shell, gettys' children, stray daemons)
    unsafe {
        libc::kill(-1, libc::SIGTERM);
    }
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        let mut status = 0;
        let pid = unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) };
        if pid < 0 {
            break; // ECHILD: everything is gone
        }
        if pid == 0 {
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    unsafe {
        libc::kill(-1, libc::SIGKILL);
        while libc::waitpid(-1, std::ptr::null_mut(), libc::WNOHANG) > 0 {}
        libc::sync();
    }
    // 3. Swap, filesystems, then `/` read-only
    if let Ok(swaps) = fs::read_to_string("/proc/swaps") {
        for dev in swaps.lines().skip(1).filter_map(|l| l.split_whitespace().next()) {
            if let Ok(c) = CString::new(dev) {
                unsafe {
                    libc::swapoff(c.as_ptr());
                }
            }
        }
    }
    for mp in unmount_order(&fs::read_to_string("/proc/mounts").unwrap_or_default()) {
        if let Ok(c) = CString::new(mp.as_str()) {
            if unsafe { libc::umount2(c.as_ptr(), 0) } != 0 {
                // Busy (e.g. a lazy reference): detach so `/` can still go read-only
                unsafe {
                    libc::umount2(c.as_ptr(), libc::MNT_DETACH);
                }
            }
        }
    }
    unsafe {
        libc::sync();
        let root = CString::new("/").unwrap();
        libc::mount(
            std::ptr::null(),
            root.as_ptr(),
            std::ptr::null(),
            libc::MS_REMOUNT | libc::MS_RDONLY,
            std::ptr::null(),
        );
        libc::sync();
        let cmd = match how {
            Shutdown::Reboot => libc::RB_AUTOBOOT,
            Shutdown::Halt => libc::RB_HALT_SYSTEM,
            Shutdown::Poweroff => libc::RB_POWER_OFF,
        };
        libc::reboot(cmd);
    }
    // reboot(2) only returns on failure (e.g. not running as PID 1).
    eprintln!("[graft-init] reboot(2) failed: {}", std::io::Error::last_os_error());
    std::process::exit(1);
}

fn main() {
    let sigset = handled_signals();
    unsafe {
        libc::sigprocmask(libc::SIG_BLOCK, &sigset, std::ptr::null_mut());
        // Ctrl-Alt-Del sends SIGINT to PID 1 instead of rebooting immediately.
        if libc::getpid() == 1 {
            libc::reboot(libc::RB_DISABLE_CAD);
        }
    }

    // 1. Mount core virtual Linux filesystems
    let nosuid_nodev = libc::MS_NOSUID | libc::MS_NODEV;
    mount_fs("proc", "/proc", "proc", nosuid_nodev | libc::MS_NOEXEC, None);
    mount_fs("sysfs", "/sys", "sysfs", nosuid_nodev | libc::MS_NOEXEC, None);
    mount_fs("devtmpfs", "/dev", "devtmpfs", libc::MS_NOSUID, Some("mode=0755"));
    mount_fs("devpts", "/dev/pts", "devpts", libc::MS_NOSUID | libc::MS_NOEXEC, Some("gid=5,mode=620,ptmxmode=000"));
    mount_fs("tmpfs", "/dev/shm", "tmpfs", nosuid_nodev, Some("mode=1777"));
    mount_fs("tmpfs", "/run", "tmpfs", nosuid_nodev, Some("mode=0755"));
    mount_fs("tmpfs", "/tmp", "tmpfs", nosuid_nodev, Some("mode=1777"));
    let _ = fs::create_dir_all(RUN_DIR);
    let _ = fs::write(format!("{}/.graft-init", RUN_DIR), format!("{}\n", std::process::id()));

    // 2. Declared filesystems + swap, hostname
    mount_fstab();
    let hostname = set_hostname_from_etc();
    let console = console_policy(
        &fs::read_to_string("/etc/graft/console").unwrap_or_default(),
        &fs::read_to_string("/proc/cmdline").unwrap_or_default(),
    );

    // 3. Print GraftOS banner
    println!();
    println!("============================================================");
    println!("  GraftOS — Declarative Immutable Linux");
    println!("  PID 1: graft-init (Rust) | Host: {}", hostname);
    println!("============================================================");
    if let Ok(gen_info) = fs::read_to_string("/etc/graft/generation.txt") {
        print!("{}", gen_info);
    }

    let list = load_services();
    let mut init = Init {
        services: list.iter().map(|s| (s.name.clone(), s.clone())).collect(),
        order: list.iter().map(|s| s.name.clone()).collect(),
        console,
        running: HashMap::new(),
        pending: HashMap::new(),
        tracker: RestartTracker::default(),
        shell_bin: pick_shell(),
        hostname: hostname.clone(),
        shell_pid: None,
        shell_started: Instant::now(),
        shell_respawn_at: None,
    };

    // 4. Start declarative services in topological order
    if !list.is_empty() {
        println!("[graft-init] Starting declarative services...");
        for svc in &list {
            if svc.enabled {
                init.start(&svc.name);
            } else {
                write_state(&svc.name, "disabled");
            }
        }
    }

    if let Ok(motd) = fs::read_to_string("/etc/motd") {
        println!();
        print!("{}", motd);
    }
    println!();

    // 5. Console shell + supervision loop
    if init.console == Console::Shell {
        init.shell_pid = spawn_shell(init.shell_bin, &hostname);
        if init.shell_pid.is_none() {
            init.shell_respawn_at = Some(Instant::now() + Duration::from_secs(2));
        }
    }
    loop {
        // Reap anything that exited before we started waiting.
        init.reap();
        init.run_due();
        let timeout = init
            .next_deadline()
            .map(|t| t.saturating_duration_since(Instant::now()))
            .unwrap_or(Duration::from_secs(60))
            .max(Duration::from_millis(10));
        let ts = libc::timespec {
            tv_sec: timeout.as_secs() as libc::time_t,
            tv_nsec: timeout.subsec_nanos() as libc::c_long,
        };
        let sig = unsafe { libc::sigtimedwait(&sigset, std::ptr::null_mut(), &ts) };
        match sig {
            libc::SIGCHLD => init.reap(),
            libc::SIGHUP => init.process_requests(),
            libc::SIGTERM | libc::SIGINT => shutdown(Shutdown::Reboot, &mut init),
            libc::SIGUSR1 => shutdown(Shutdown::Halt, &mut init),
            libc::SIGUSR2 => shutdown(Shutdown::Poweroff, &mut init),
            _ => {} // timeout (EAGAIN) or EINTR
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_fstab() {
        let t = "# c\nUUID=abc\t/\text4\trw,noatime\t0\t1\n\nLABEL=d /data btrfs\n/dev/sda2 none swap sw 0 0\nbad\n";
        let f = parse_fstab(t);
        assert_eq!(f.len(), 3);
        assert_eq!(f[0], ("UUID=abc".into(), "/".into(), "ext4".into(), vec!["rw".into(), "noatime".into()]));
        assert_eq!(f[1].3, vec!["defaults".to_string()]);
        assert_eq!(f[2].2, "swap");
    }

    #[test]
    fn test_console_policy() {
        assert_eq!(console_policy("", "quiet"), Console::Shell);
        assert_eq!(console_policy("none\n", "quiet"), Console::None);
        assert_eq!(console_policy("none", "root=/dev/vda graft.rescue"), Console::Shell);
        assert_eq!(console_policy("none", "graft.rescuex"), Console::None);
    }

    #[test]
    fn test_unmount_order() {
        let m = "/dev/vda / ext4 rw 0 0\nproc /proc proc rw 0 0\nsysfs /sys sysfs rw 0 0\n\
                 cgroup2 /sys/fs/cgroup cgroup2 rw 0 0\ndevtmpfs /dev devtmpfs rw 0 0\n\
                 tmpfs /run tmpfs rw 0 0\ntmpfs /tmp tmpfs rw 0 0\n/dev/vdb /data ext4 rw 0 0\n\
                 /dev/vdc /data/my\\040disk ext4 rw 0 0\n";
        assert_eq!(unmount_order(m), vec!["/data/my disk", "/data", "/tmp"]);
    }
}
