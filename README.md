# `graft-os`

> **GraftOS** — A declarative, immutable Linux distribution powered by [`graft`](https://github.com/graft-os/graft), using **Debian 13 (`trixie`)** as its Rootstock and **zero-patch isolated cross-distro apps** (Alpine / Arch) side-by-side.

[![License](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](LICENSE)

---

## What makes GraftOS different from NixOS?

| | NixOS | **GraftOS** |
| :--- | :--- | :--- |
| **Packages** | Must rebuild the entire Linux ecosystem from source (`nixpkgs` + Hydra) | **Siphons prebuilt binaries** from **Debian 13 (`trixie`)** as Rootstock — zero world-rebuilds |
| **Configuration Language** | Untyped Nix DSL (`lib.mkMerge`, `lib.mkForce`, `overlays`) | Statically typed **`graft`** functional DSL (`&` algebraic merge, `self`/`super`, local imports, `Pkg<AbiDomain>`) |
| **Cross-Distro Mixing** | Hardcoded `/nix/store` `patchelf` | **`isolate(...)` shims** embed Alpine (`musl`) or Arch (`glibc`) apps under `/graft/apps/<hash>` with **zero `patchelf`** |
| **System Generations** | Atomic `/nix/var/nix/profiles/system` | Atomic `~/.graft-os/generations/<N>` (`vmlinuz` + reproducible pure-Rust `initramfs.cpio.gz` + `graft.lock`) |

---

## Workspace Layout

- `crates/graft-os`: Declarative OS image builder (`check`, `build`, `switch`, `generations`, `rollback`, `diff`, `inspect`, `qemu`) + reproducible pure-Rust SVR4 `newc` `cpio.gz` initramfs writer
- `crates/graft-init`: Minimal Rust PID 1 (`/init`) — mounts `/proc`, `/sys`, `/dev`, `/tmp`, `/run`, applies `/etc/hostname`, renders GraftOS banner & `/etc/motd`, spawns interactive shell & reaps zombies
- `systems/minimal-debian.graft`: Bootable **Debian 13 (`trixie`)** Rootstock + isolated **Alpine 3.21 (`musl`) `jq`**
- `systems/workstation.graft`: Inherits `minimal-debian.graft` via local module `import` + `&` merge

---

## Example: `systems/minimal-debian.graft`

```ml
import debian from registry.debian { release = "trixie", arch = "x86_64" }
import alpine from registry.alpine { release = "3.21", arch = "x86_64" }

let default = system {
  hostname = "graft-trixie",
  kernel   = debian.linux-image-cloud-amd64,

  base = compose debian.{
    busybox-static,
    bash,
    coreutils,
    mawk,
  },

  -- Alpine musl `jq` runs right inside Debian Trixie glibc OS via zero-patch shim!
  apps = [
    isolate alpine.jq,
  ],

  files = {
    "/etc/motd" = "Welcome to GraftOS (Debian 13 Trixie Rootstock)!\n",
  },
}
```

---

## Quick Start

```bash
# 1. Static type check
cargo run -p graft-os -- check systems/minimal-debian.graft

# 2. Build & atomically switch to Generation #1 (downloads Debian Trixie kernel + userland + Alpine jq)
cargo run -p graft-os -- switch systems/minimal-debian.graft

# 3. Build & switch to Workstation Generation #2 and diff against #1
cargo run -p graft-os -- switch systems/workstation.graft
cargo run -p graft-os -- generations
cargo run -p graft-os -- diff 1 2
cargo run -p graft-os -- rollback

# 4. Boot GraftOS in QEMU!
cargo run -p graft-os -- qemu
# Or on NixOS without global QEMU installed:
nix-shell -p qemu --run "$(cargo run -p graft-os -- qemu --dry-run)"
```

---

## License

Licensed under the [Apache License, Version 2.0](LICENSE).
