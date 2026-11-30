#!/usr/bin/env bash
# GraftOS VM smoke test.
#
# Builds systems/vm-test.graft twice (generations 1 and 2), deploys both onto one root
# directory with `graft-os deploy` (generation layout: /graft/store + /graft/generations/<N>),
# packs it into an ext4 image and boots it twice in QEMU through the Stage-1 initrd:
#   boot A: no `graft.gen=` -> /graft/current (generation 2)
#   boot B: `graft.gen=1`   -> rollback target (generation 1)
# The in-guest script (`/usr/local/sbin/graft-vmtest`) checks graft-init, fstab mounts, mdevd,
# DHCP, getty, the read-only generation mounts and the per-generation /etc overlay. The host
# then checks store dedup, clean unmounts (ext4 journals) and data persistence.
#
# Needs: cargo, qemu-system-x86_64, e2fsprogs. On NixOS:
#   nix shell nixpkgs#qemu_kvm nixpkgs#e2fsprogs -c tests/vm-test.sh
set -euo pipefail
cd "$(dirname "$0")/.."

WORK="${GRAFT_VMTEST_DIR:-$(mktemp -d)}"
export GRAFT_OS_STATE="$WORK/state"
QEMU="${QEMU:-qemu-system-x86_64}"
MKE2FS="${MKE2FS:-mke2fs}"
E2FSCK="${E2FSCK:-e2fsck}"
ROOT="$WORK/root"
fail() { echo "GRAFT-VMTEST FAIL: $*"; echo "VM test FAILED"; exit 1; }
pass() { echo "GRAFT-VMTEST PASS: $*"; }

cargo build -q -p graft-os
INIT_BIN="$(scripts/build-static-init.sh)"
OS=./target/debug/graft-os

rm -rf "$ROOT" "$WORK/esp"
mkdir -p "$ROOT" "$WORK/esp"
for gen in 1 2; do
  "$OS" switch systems/vm-test.graft --init-bin "$INIT_BIN"
  if [ "$gen" = 2 ]; then
    # Machine state generation 1 "created" (e.g. an SSH host key): must follow to generation 2
    mkdir -p "$ROOT/graft/state/etc/1/upper/ssh"
    echo seeded-host-key > "$ROOT/graft/state/etc/1/upper/ssh/ssh_host_ed25519_key"
  fi
  "$OS" deploy --root "$ROOT" --esp "$WORK/esp" --set-default
done
GEN_DIR="$GRAFT_OS_STATE/current"

echo "==> Host-side layout checks"
[ "$(readlink "$ROOT/graft/current")" = generations/2 ] || fail "current-points-to-gen2"
pass current-points-to-gen2
links=$(stat -c %h "$ROOT/graft/generations/1/root/bin/busybox")
[ "$links" -ge 3 ] || fail "store-dedup (busybox has $links links)"
pass "store-dedup ($links links to one busybox object)"
[ -f "$ROOT/graft/state/etc/2/upper/ssh/ssh_host_ed25519_key" ] || fail "etc-state-seeded-on-deploy"
pass etc-state-seeded-on-deploy
grep -q 'graft.gen=2' "$WORK/esp/loader/entries/graft-gen-2.conf" || fail "boot-entry"
grep -q '^default graft-gen-2.conf' "$WORK/esp/loader/loader.conf" || fail "loader-default"
pass boot-entry
[ ! -e "$ROOT/usr/bin" ] || fail "generation content leaked onto the persistent root"
pass persistent-root-has-only-mountpoints

echo "==> Creating ext4 disk images"
rm -f "$WORK/disk.img" "$WORK/data.img"
truncate -s 3G "$WORK/disk.img"
"$MKE2FS" -q -t ext4 -d "$ROOT" -E root_owner=0:0 "$WORK/disk.img"
# Second disk, mounted from /etc/fstab by LABEL (no udev /dev/disk/by-label links)
truncate -s 64M "$WORK/data.img"
"$MKE2FS" -q -t ext4 -L graftdata "$WORK/data.img"

KVM=()
[ -w /dev/kvm ] && KVM=(-enable-kvm -cpu host)
boot() { # <name> <extra kernel args>
  echo "==> Boot $1 ($2)"
  timeout 300 "$QEMU" "${KVM[@]}" -m 1536 -nographic -no-reboot \
    -kernel "$GEN_DIR/vmlinuz" -initrd "$GEN_DIR/initrd.img" \
    -drive "file=$WORK/disk.img,format=raw,if=virtio" \
    -drive "file=$WORK/data.img,format=raw,if=virtio" \
    -nic user,model=virtio-net-pci \
    -append "root=/dev/vda rootfstype=ext4 rw console=ttyS0 panic=-1 $2" \
    </dev/null | tee "$WORK/console-$1.log" || true
  grep -a 'GRAFT-VMTEST' "$WORK/console-$1.log" | sed "s/^/[$1] /" || true
  grep -aq 'GRAFT-VMTEST DONE' "$WORK/console-$1.log" || fail "boot $1 did not complete (see $WORK/console-$1.log)"
  if grep -aq 'GRAFT-VMTEST FAIL' "$WORK/console-$1.log"; then fail "boot $1 (see above)"; fi
}
boot A "graft.expect=2"
boot B "graft.gen=1 graft.expect=1"

echo
echo "==> Host-side results"
# graft-init's ordered shutdown must leave both filesystems cleanly unmounted
for img in disk data; do
  # A journal left with `needs_recovery` means the filesystem was still mounted at poweroff
  if dumpe2fs -h "$WORK/$img.img" 2>/dev/null | grep -q '^Filesystem features:.*needs_recovery'; then
    fail "clean-shutdown-$img (journal needs recovery)"
  fi
  "$E2FSCK" -n -f "$WORK/$img.img" >"$WORK/fsck-$img.log" 2>&1 || fail "clean-shutdown-$img (see $WORK/fsck-$img.log)"
  pass "clean-shutdown-$img"
done
debugfs -R 'cat /written-before-shutdown' "$WORK/data.img" 2>/dev/null | grep -q 'data-ok' \
  || fail "data written before shutdown is missing"
pass data-persisted
# Each boot's local /etc edit landed in its own generation's upper dir
for g in 1 2; do
  debugfs -R "cat /graft/state/etc/$g/upper/graft-vmtest-edit" "$WORK/disk.img" 2>/dev/null | grep -q "edited-in-gen-$g" \
    || fail "etc-edit-in-upper-$g"
done
pass etc-edits-in-per-generation-uppers
echo "VM test PASSED"
