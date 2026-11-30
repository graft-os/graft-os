#!/usr/bin/env bash
# Builds a statically linked graft-init (PID 1) that runs on any Rootstock libc (Alpine musl,
# glibc, ...) and prints its path. graft-os refuses an --init-bin that cannot run in the rootfs.
#
# Prefers the musl target; falls back to glibc `crt-static` (graft-init uses no NSS, so a
# static glibc build is safe). On NixOS the static glibc comes from `nixpkgs#glibc.static`.
set -euo pipefail
cd "$(dirname "$0")/.."

PROFILE="${PROFILE:-release}"
SYSROOT="$(rustc --print sysroot)"

if [ -d "$SYSROOT/lib/rustlib/x86_64-unknown-linux-musl" ]; then
  TARGET=x86_64-unknown-linux-musl
  cargo build -q -p graft-init --profile "$PROFILE" --target "$TARGET" >&2
else
  TARGET=x86_64-unknown-linux-gnu
  FLAGS="-C target-feature=+crt-static"
  if [ -z "${GLIBC_STATIC:-}" ] && command -v nix >/dev/null 2>&1; then
    GLIBC_STATIC="$(nix build --no-link --print-out-paths nixpkgs#glibc.static | head -1)"
  fi
  [ -n "${GLIBC_STATIC:-}" ] && FLAGS="$FLAGS -L native=$GLIBC_STATIC/lib"
  RUSTFLAGS="$FLAGS" cargo build -q -p graft-init --profile "$PROFILE" --target "$TARGET" >&2
fi

DIR="$PROFILE"
[ "$PROFILE" = dev ] && DIR=debug
BIN="target/$TARGET/$DIR/graft-init"
# A static binary has no PT_INTERP program header
if LC_ALL=C grep -aq 'ld-linux\|ld-musl' <(head -c 4096 "$BIN"); then
  echo "error: $BIN is dynamically linked" >&2
  exit 1
fi
echo "$PWD/$BIN"
