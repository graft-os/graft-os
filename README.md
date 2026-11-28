# `graft-os`

> **GraftOS** — A declarative, immutable Linux distribution powered by [`graft`](https://github.com/graft-os/graft), using **Debian 13 (`trixie`)** as its Rootstock, **zero-patch isolated cross-distro apps** (Alpine / Arch), a **declarative service manager**, and a **pure-Rust bootable UEFI ISO builder** (GRUB + EFI Stub).

[![License](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](LICENSE)

---

## Highlights

- **Zero World-Rebuilds**: Siphons prebuilt **Debian 13 (`trixie`)** kernel (`vmlinuz`) + glibc Rootstock directly into CAS.
- **Cross-Distro Isolated Apps (`isolate(...)`)**: Embeds Alpine (`musl`) or Arch (`glibc`) binaries under `/graft/apps/<hash>` with `/usr/local/bin/<bin>` shims — zero `patchelf`, compile-time ABI safety.
- **Declarative Service Manager (`services = { ... }`)**: Build-time topological dependency sorting (`after = [...]`) with cycle detection, Rust PID 1 supervision (`crates/graft-init`), and in-OS `graft-ctl {status|start|stop|restart|logs}`.
- **Pure-Rust Bootable UEFI ISO (`graft-os iso`)**: Builds spec-compliant **ISO9660 + El Torito (`0xEF`) + FAT32 ESP (`efiboot.img`)** without `xorriso` or `grub-mkrescue`:
  - `--bootloader grub` *(default)*: Siphons Debian Trixie's monolithic UEFI GRUB (`grub-efi-amd64-bin`) and generates a **multi-generation GRUB boot menu**!
  - `--bootloader efi-stub`: Direct Linux UEFI Stub boot (`vmlinuz` as `/EFI/BOOT/BOOTX64.EFI` + `startup.nsh`).
- **Atomic OS Generations**: `graft-os switch`, `graft-os generations`, `graft-os diff`, and `graft-os rollback`.

---

## Quick Start

```bash
# 1. Static type check
cargo run -p graft-os -- check systems/minimal-debian.graft

# 2. Build & atomically switch to Generation #1 (Debian Trixie + Alpine jq + services)
cargo run -p graft-os -- switch systems/minimal-debian.graft

# 3. Build & switch to Workstation Generation #2 and diff against #1
cargo run -p graft-os -- switch systems/workstation.graft
cargo run -p graft-os -- generations
cargo run -p graft-os -- diff 1 2

# 4. Build a bootable UEFI ISO (GRUB multi-generation menu OR direct Linux EFI Stub!)
cargo run -p graft-os -- iso --bootloader grub -o graftos-grub.iso
cargo run -p graft-os -- iso --bootloader efi-stub -o graftos-efistub.iso

# 5. Boot directly in QEMU (kernel+initrd)
nix-shell -p qemu --run "$(cargo run -p graft-os -- qemu --dry-run)"
```

---

## License

Licensed under the [Apache License, Version 2.0](LICENSE).
