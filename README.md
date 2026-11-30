# `graft-os`

> **GraftOS** is an independent, declarative Linux distribution built with [`graft`](https://github.com/graft-os/graft).
> One `.graft` file describes the whole machine. It is assembled from prebuilt **Alpine Linux (musl)** packages without
> running any of their install scripts, boots into **`graft-init`, a Rust PID 1 (no systemd)**, and is installed as
> **immutable generations** that share a content-addressed store and switch or roll back by flipping a symlink.

[![License](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](LICENSE)

GraftOS sits with Void, Gentoo and NixOS rather than with Ubuntu or Fedora: it is opinionated and different on
purpose. **If you want a stable, conventional system, run Debian and install plain `graft` on it** for declarative
user environments and cross-distro apps; GraftOS is the place where graft owns everything, from PID 1 up.

| | GraftOS |
|---|---|
| Packages | Prebuilt Alpine `.apk`s, resolved and locked by graft, unpacked into a CAS. No install scripts, no package manager on the system |
| Init | `graft-init` (Rust): fstab, supervision with crash-loop backoff, ordered shutdown. Boot plumbing (devices, network, getty) is declared in `.graft` presets |
| `/etc` | Generated from the system file (accounts, fstab, timezone, locale, services, `files`); an overlay per generation keeps machine state |
| Updates | Build a generation, `deploy` it next to the running one, reboot. `rollback` = flip `/graft/current` |
| Other distros' apps | `isolate(...)` (Arch, Nix, ... CLI tools via `ld-linux` shims) and `sandbox(...)` (GUI/GPU apps in an FHS `bwrap` namespace) |

---

## How a GraftOS system boots

```text
UEFI ─► systemd-boot entry / GRUB (built from Alpine grub-efi)
      └► vmlinuz + Stage-1 initrd (busybox + only the storage/fs modules you declared)
           ├─ mount root=…  (UUID= / LABEL= resolved by busybox, no udev)
           ├─ pick graft.gen=<N> (else /graft/current)
           ├─ bind /graft/generations/<N>/root/{usr,bin,sbin,lib,…} read-only
           ├─ overlay /etc  = generation's etc + /graft/state/etc/<N>/upper
           └─ switch_root ─► graft-init (that generation's /init)
                              ├─ /etc/fstab, swap, hostname
                              ├─ services in topological order (mdevd, sysctl, dhcp, getty, …)
                              └─ on poweroff: services in reverse, swapoff, unmount, / read-only
```

On disk, an installed root keeps every deployed generation side by side; the persistent root only holds machine
state (`/home`, `/var`, `/root`, ...) and mount points:

```text
/graft/store/objects/<sha256>-<mode>-<uid>-<gid>   content-addressed files, hardlinked into generations
/graft/generations/<N>/root/                      immutable system tree of generation N
/graft/state/etc/<N>/{upper,work}                 per-generation /etc overlay upper
/graft/current -> generations/<N>                 default boot generation
```

`deploy` only writes below `/graft` (plus boot entries), so `--root /` upgrades a running system for the next boot,
and a new generation costs only its changed files. Machine state in `/etc` (machine-id, SSH host keys, changed
passwords, Wi-Fi/NetworkManager connections, ...) is carried into the new generation's upper; other local `/etc`
edits stay with the generation they were made in.

---

## A system file

```graft
import alpine from registry.alpine { release = "3.21", arch = "x86_64" }
import arch   from registry.arch   { release = "latest", arch = "x86_64" }
import base   from "./presets/base.graft"

let default = system {
  hostname = "graftos",
  timezone = "Asia/Seoul",
  kernel   = alpine.linux-lts,
  kernel_modules = { initrd = [ "nvme", "btrfs" ], boot = [] },
  filesystems = {
    "/" = { device = "/dev/disk/by-label/graftos", fsType = "btrfs", options = [ "subvol=@graftos" ] },
  },

  base = compose alpine.{ alpine-baselayout, busybox, busybox-binsh, musl, kmod, mdevd, mdev-conf, tzdata },
  apps = [ isolate arch.ripgrep ],

  users = {
    jihoo = { uid = 1000, groups = [ "wheel" ], is_normal_user = true, initial_password = "changeme" },
  },

  services = base.core & base.dhcp("eth0") & {
    hello = { description = "Example", exec = cmd "echo hello", restart = "no", after = [ "dhcp" ] },
  },
} & base.vt_login
```

See [`systems/`](systems) for complete, checked examples and
[`systems/presets/base.graft`](systems/presets/base.graft) for the base presets.

---

## Highlights

- **No install scripts**: Alpine `.pre/.post-install` scripts never run. Accounts start from the Rootstock's own
  `/etc/passwd`/`/etc/group` (Alpine `alpine-baselayout`) plus collision-free declared users (`wheel` gets sudo and
  doas); busybox applets are linked from the list busybox ships (`/etc/busybox-paths.d`); `depmod`, CA bundles and
  GSettings/icon/font/MIME caches run at build time in a throwaway `bwrap` overlay.
- **`graft-init` (Rust PID 1)**: mounts `/etc/fstab` and swap, starts services in build-time topological order
  (`after = [...]`, cycles rejected by `check`), supervises them with crash-loop backoff (5 instant restarts per
  10 s, then 1 s → 60 s exponential, give up after 10 rounds), reaps orphans, and shuts down in order.
  `graft-ctl {status|start|stop|restart|logs|reboot|poweroff|halt}` talks to it. The console is a root shell unless
  `/etc/graft/console` is `none` (set by the login presets); `graft.rescue` on the kernel command line always gets
  the shell. It is built static (`scripts/build-static-init.sh`, found automatically) and checked against the
  rootfs' libc at build time, like `graft-exec`.
- **Base presets** (`systems/presets/base.graft`): `base.core` (mdevd coldplug + `$MODALIAS` module autoload,
  sysctl, loopback, syslog), `base.dhcp("eth0")`, `base.vt_login`, `base.serial_login("ttyS0")`. App- or
  hardware-specific behaviour lives in `.graft`, not in Rust.
- **Cross-distro apps**:
  - `isolate(...)`: Arch/CachyOS (glibc), Nix (`cache.nixos.org`) or Alpine CLI tools under `/graft/apps/<hash>`
    with minimal `ld-linux` shims — zero `patchelf`, ABI domains checked at compile time.
  - `sandbox(...)`: cross-domain GUI/GPU/terminal apps (e.g. Arch `firefox`, `ghostty`, Mesa/Vulkan, NVIDIA host
    passthrough) in a canonical-FHS `bwrap` namespace via `graft-exec`, with an opt-in `graft-hostd` PTY bridge.
- **Generations**: `switch`, `generations`, `diff`, `inspect`, `audit` (CVE report from the lockfile),
  `rollback` and `gc` on the build store; `deploy`, `rollback --root`, `gc --root [--esp]` on an installed system
  (`gc` also frees store objects nothing links to). `switch --lock <generation>/graft.lock` replays exactly that
  generation's packages.
- **Offline validation**: `graft-os check` (and the first step of `plan`/`build`/`switch`) reports *all* semantic
  errors before anything is downloaded — service cycles with the full path, unknown `after` targets, RFC 1123
  hostnames, unsafe `files` paths, invalid `vars`, duplicate/reserved uids, and systemd-only keys (`init`,
  `enable_units`, `user_units`).
- **Small Stage-1 initrd**: only the declared modules plus their `modules.dep`/softdep closure (decompressed for
  busybox `modprobe`) and `overlay`, plus busybox with its ELF closure (Alpine's musl loader).
- **Pure-Rust bootable UEFI ISO** (`graft-os iso`): ISO9660 + El Torito (`0xEF`) + FAT ESP without `xorriso` or
  `grub-mkrescue`, for RAM-initramfs systems:
  - `--bootloader grub` *(default)*: a standalone `BOOTX64.EFI` built by the Rootstock's own `grub-mkimage`
    (Alpine `grub` + `grub-efi`, run in `bwrap`) with a multi-generation menu.
  - `--bootloader efi-stub`: the kernel itself as `/EFI/BOOT/BOOTX64.EFI` + `startup.nsh`.

---

## Quick Start

```bash
# 0. Format and check system files (offline: nothing is downloaded)
cargo run -p graft-os -- fmt --diff systems/*.graft
cargo run -p graft-os -- check systems/*.graft

# 1. Build the static PID 1 once (graft-os finds it automatically afterwards)
scripts/build-static-init.sh

# 2. Build a RAM-initramfs generation and boot it in QEMU
cargo run -p graft-os -- switch systems/minimal.graft
nix-shell -p qemu --run "$(cargo run -p graft-os -- qemu --dry-run)"

# 3. Inherit + extend it, compare generations, audit
cargo run -p graft-os -- switch systems/workstation.graft
cargo run -p graft-os -- generations
cargo run -p graft-os -- diff                  # previous -> current
cargo run -p graft-os -- plan systems/workstation.graft   # resolve + diff without downloading
cargo run -p graft-os -- audit --min-severity high

# 4. Bootable UEFI ISO (GRUB multi-generation menu, or the kernel's EFI stub)
cargo run -p graft-os -- iso -o graftos.iso
cargo run -p graft-os -- iso --bootloader efi-stub -o graftos-efistub.iso
# 4a. Live ISO for real UEFI hardware (linux-lts, framebuffer console, root login on tty1)
cargo run -p graft-os -- switch systems/live-hardware.graft && cargo run -p graft-os -- iso -o graftos-hardware.iso

# 5. Install a disk system (a generation with `filesystems`) onto an empty filesystem,
#    or upgrade a running GraftOS with --root / (takes effect at the next boot)
sudo ./target/debug/graft-os deploy --root /mnt --esp /boot --set-default
sudo graft-os rollback --root / --esp /boot     # on the installed system: previous generation
sudo graft-os gc --root / --esp /boot --keep 3
```

### Tests

```bash
# Unit tests + lints (CI)
cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace --all-targets

# PID 1 smoke test without a VM (graft-init under bwrap: services, backoff, stop, poweroff)
tests/init-smoke.sh

# Full VM test: deploys generations 1 and 2 onto one root, boots `current` and `graft.gen=1` in QEMU
# (read-only /usr, /etc overlay, state carried over, fstab by LABEL, mdevd module autoload, DHCP,
#  serial getty, accounts), then checks store dedup and clean ext4 journals on the host
nix shell nixpkgs#qemu_kvm nixpkgs#e2fsprogs -c tests/vm-test.sh
```

---

## Development

To hack on graft and graft-os together, temporarily add to `Cargo.toml` (never commit it):

```toml
[patch."https://github.com/graft-os/graft.git"]
graft = { path = "../graft" }
```

## License

Licensed under the [Apache License, Version 2.0](LICENSE).
