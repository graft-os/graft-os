# `graft-os`

> **GraftOS** — A declarative, immutable Linux distribution powered by [`graft`](https://github.com/graft-os/graft), using **Debian 13 (`trixie`)** as its Rootstock, **zero-patch isolated cross-distro apps** (Alpine / Arch), a **declarative service manager**, and a **pure-Rust bootable UEFI ISO builder** (GRUB + EFI Stub).

[![License](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](LICENSE)

---

## Highlights

- **Zero World-Rebuilds**: Siphons prebuilt **Debian 13 (`trixie`)** kernel (`vmlinuz`) + glibc Rootstock directly into CAS.
- **Cross-Distro Isolated Apps (`isolate(...)`)**: Embeds Alpine (`musl`), Arch/CachyOS (`glibc`) or Nix (cache.nixos.org closures, linked at `/nix/store`) binaries under `/graft/apps/<hash>` with `/usr/local/bin/<bin>` shims — zero `patchelf`, compile-time ABI safety.
- **Declarative Service Manager (`services = { ... }`)**: Build-time topological dependency sorting (`after = [...]`) with cycle detection, Rust PID 1 supervision (`crates/graft-init`), and in-OS `graft-ctl {status|start|stop|restart|logs}`.
- **Rust PID 1 (`graft-init`, optional via `--init-bin`)**: signal-driven supervisor with crash-loop backoff (5 instant restarts per 10s, then 1s→60s exponential, give up after 10 rounds), `graft-ctl start/stop/restart` routed through PID 1 so services stay supervised, process-group stop, console job control, and clean `graft-ctl reboot|poweroff|halt` (busybox-compatible signals: `TERM`/`INT` reboot, `USR1` halt, `USR2` poweroff).
- **Pure-Rust Bootable UEFI ISO (`graft-os iso`)**: Builds spec-compliant **ISO9660 + El Torito (`0xEF`) + FAT32 ESP (`efiboot.img`)** without `xorriso` or `grub-mkrescue`:
  - `--bootloader grub` *(default)*: Siphons Debian Trixie's monolithic UEFI GRUB (`grub-efi-amd64-bin`) and generates a **multi-generation GRUB boot menu**!
  - `--bootloader efi-stub`: Direct Linux UEFI Stub boot (`vmlinuz` as `/EFI/BOOT/BOOTX64.EFI` + `startup.nsh`).
- **Live + installer ISO (`graft-os live-iso`)**: one hybrid image (CD/DVD, or `dd` to a USB stick) that boots a generation straight from the medium — zstd **squashfs** root (package ownership + SUID applied) under a tmpfs **overlay**, optional `graft.toram` — and installs it with **`graft-install`** (GPT: ESP + ext4, systemd-boot, `deploy`-compatible ESP layout). Boot menu: *Live*, *Live (copy to RAM)*, *Install GraftOS to disk*; unattended with `graft.install=/dev/vda`.
- **Offline system validation**: `graft-os check` (and the first step of `plan`/`build`/`switch`) evaluates every `system { ... }` and reports *all* semantic errors before anything is downloaded — service dependency cycles with the full path (`dns -> net -> dns`), unknown/disabled `after` targets, RFC 1123 hostnames, unknown `init` modes, unsafe `files` paths, invalid `vars` names, duplicate/reserved uids and relative home/shell paths.
- **Adopt an existing machine (`graft-os adopt`)**: manage a running Debian/Ubuntu (or any systemd) install from the same `system { ... }` file *without reinstalling it*. graft-os owns only what is declared (files, `vars`, timezone/locale/hostname, `services` as `graft-<name>.service`, `enable_units`, `users`, isolated `apps` of any ABI domain incl. Nix under `/opt/graft/apps/<hash>`, `builds`); `--apt` installs missing `base` packages with the host's apt. Pre-existing files are backed up before being taken over and restored on `release`; edits made behind graft-os' back are reported as drift instead of being overwritten; every apply is a generation (`status`, `rollback`, `gc`, `release`).
- **Atomic OS Generations**: `graft-os switch`, `graft-os generations`, `graft-os diff`, and `graft-os rollback [--esp /boot]` (also switches the systemd-boot default).
- **Build-time activation (no dpkg)**: every package's `postinst` is replayed in a throwaway `bwrap` overlay to harvest `update-alternatives` (`vi`, `awk`, `editor`, ...); `depmod`, `ldconfig`, `locale-gen`, `systemd-sysusers`, GSettings/icon/font/MIME caches and CA bundles run in a second overlay whose result is merged into the generation. Debian `Essential: yes` packages are always part of a Debian Rootstock.
- **Accounts**: Debian `base-passwd` master files + collision-free service accounts; `password_hash` (enforced) or `initial_password` (hashed at build time with SHA-512 crypt, only applied while no password exists on the target).
- **Small Stage-1 initrd**: only the requested modules + their `modules.dep`/softdep closure (decompressed for busybox `modprobe`).
- **Reproducible rebuilds**: `graft-os switch --lock ~/.graft-os/generations/<N>/graft.lock` replays exactly that generation's packages; `graft-os plan` resolves everything without downloading and diffs the planned Rootstock closure against the current generation (`+`/`-`/`~ old -> new`).

---

## Try it: live ISO (no setup)

Download `graftos-live-x86_64.iso` from the [latest release](https://github.com/graft-os/graft-os/releases/latest), or build it yourself:

```bash
cargo run -p graft-os -- live-iso systems/live.graft --autologin graft -o graftos-live.iso
```

- **VM**: `nix shell nixpkgs#qemu_kvm -c tests/live-iso-test.sh --interactive graftos-live.iso` (UEFI + an empty 16 GB disk; `--disk` afterwards boots the installed disk). Without arguments the script runs the whole thing headless: live boot → unattended install → boot of the installed disk.
- **USB stick**: `sudo dd if=graftos-live.iso of=/dev/sdX bs=4M conv=fsync status=progress`, boot it in UEFI mode (Secure Boot off).
- **Live session**: user `graft`, password `graft`. Install with `sudo graft-install` (or the *Install GraftOS to disk* menu entry). The whole target disk is erased: GPT, 512 MiB ESP (systemd-boot) + ext4 root.
- Any `init = "systemd"` system works: `graft-os live-iso systems/your-host.graft` (or `--gen N` for an existing generation).

## Quick Start

```bash
# 0. Format system files (comment-preserving; --diff for CI)
cargo run -p graft-os -- fmt --diff systems/*.graft

# 1. Static type check + offline semantic validation (no downloads)
cargo run -p graft-os -- check systems/minimal-debian.graft

# 2. Build & atomically switch to Generation #1 (Debian Trixie + Alpine jq + services)
cargo run -p graft-os -- switch systems/minimal-debian.graft

# 3. Build & switch to Workstation Generation #2 and diff against #1
cargo run -p graft-os -- switch systems/workstation.graft
cargo run -p graft-os -- generations
cargo run -p graft-os -- diff 1 2
cargo run -p graft-os -- diff                # no IDs: previous -> current generation

# 3a. CVE audit of a generation's locked packages (exit 1 on fixable >= --fail-on high)
cargo run -p graft-os -- audit            # current generation
cargo run -p graft-os -- audit 1 --min-severity high --json

# 3b. Adopt an existing Debian/Ubuntu install instead of replacing it
sudo graft-os adopt apply systems/adopt-debian.example.graft --dry-run
sudo graft-os adopt apply systems/adopt-debian.example.graft --apt --restart
graft-os adopt status                      # generation, managed files, drift
sudo graft-os adopt rollback               # previous generation's files/units/apps
sudo graft-os adopt release                # remove everything managed, restore originals
graft-os adopt apply systems/adopt-debian.example.graft --root /tmp/fake-root   # stage into a dir

# 4. Build a bootable UEFI ISO (GRUB multi-generation menu OR direct Linux EFI Stub!)
cargo run -p graft-os -- iso --bootloader grub -o graftos-grub.iso
cargo run -p graft-os -- iso --bootloader efi-stub -o graftos-efistub.iso

# 4a. Live + installer ISO (boots from CD/USB, `sudo graft-install` puts it on a disk)
cargo run -p graft-os -- live-iso systems/live.graft --autologin graft -o graftos-live.iso
nix shell nixpkgs#qemu_kvm -c tests/live-iso-test.sh graftos-live.iso   # live -> install -> disk boot

# 4b. Dry-run: resolve every environment (solver errors, download size) without fetching,
#     then show added/removed/upgraded Rootstock packages vs the current generation
cargo run -p graft-os -- plan systems/nixos-port.example.graft

# 4c. Deploy into a fresh Btrfs subvolume (as root) and make it the boot default
#     (--replace updates a non-empty root in place; /home, /var and machine state are kept)
sudo ./target/debug/graft-os deploy --root /mnt/@graft-gen-1 --esp /boot --subvol @graft-gen-1 --set-default

# 4d. VM smoke test: systemd disk rootfs through the Stage-1 initrd in QEMU
nix shell nixpkgs#qemu_kvm nixpkgs#e2fsprogs -c tests/vm-test.sh

# 4e. PID 1 smoke test without a VM (graft-init under bwrap: services, backoff, stop, poweroff)
tests/init-smoke.sh

# 5. Boot directly in QEMU (kernel+initrd)
nix-shell -p qemu --run "$(cargo run -p graft-os -- qemu --dry-run)"
```

---

## Development

To hack on graft and graft-os together, temporarily add to `Cargo.toml`:

```toml
[patch."https://github.com/graft-os/graft.git"]
graft = { path = "../graft" }
```

## License

Licensed under the [Apache License, Version 2.0](LICENSE).
