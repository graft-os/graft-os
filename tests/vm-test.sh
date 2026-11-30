#!/usr/bin/env bash
# GraftOS VM smoke test: build systems/vm-test.graft, pack its disk rootfs into an ext4 image,
# boot it in QEMU through the Stage-1 switch_root initrd into graft-init and check the
# in-guest results.
#
# Needs: cargo, qemu-system-x86_64, mke2fs (e2fsprogs). On NixOS:
#   nix shell nixpkgs#qemu_kvm nixpkgs#e2fsprogs -c tests/vm-test.sh
set -euo pipefail
cd "$(dirname "$0")/.."

WORK="${GRAFT_VMTEST_DIR:-$(mktemp -d)}"
export GRAFT_OS_STATE="$WORK/state"
QEMU="${QEMU:-qemu-system-x86_64}"
MKE2FS="${MKE2FS:-mke2fs}"

cargo build -q -p graft-os
INIT_BIN="$(scripts/build-static-init.sh)"
./target/debug/graft-os switch systems/vm-test.graft --init-bin "$INIT_BIN"
GEN="$GRAFT_OS_STATE/current"

echo "==> Creating ext4 disk image from $GEN/rootfs"
rm -f "$WORK/disk.img"
truncate -s 3G "$WORK/disk.img"
"$MKE2FS" -q -t ext4 -d "$GEN/rootfs" -E root_owner=0:0 "$WORK/disk.img"
# Second disk, mounted from /etc/fstab by LABEL (no udev /dev/disk/by-label links)
rm -f "$WORK/data.img"
truncate -s 64M "$WORK/data.img"
"$MKE2FS" -q -t ext4 -L graftdata "$WORK/data.img"

echo "==> Booting in QEMU"
KVM=()
[ -w /dev/kvm ] && KVM=(-enable-kvm -cpu host)
timeout 300 "$QEMU" "${KVM[@]}" -m 1536 -nographic -no-reboot \
  -kernel "$GEN/vmlinuz" -initrd "$GEN/initrd.img" \
  -drive "file=$WORK/disk.img,format=raw,if=virtio" \
  -drive "file=$WORK/data.img,format=raw,if=virtio" \
  -nic user,model=virtio-net-pci \
  -append "root=/dev/vda rootfstype=ext4 rw init=/init console=ttyS0 panic=-1" \
  </dev/null | tee "$WORK/console.log" || true

echo
echo "==> Results"
grep -a 'GRAFT-VMTEST' "$WORK/console.log" || true
if ! grep -aq 'GRAFT-VMTEST DONE' "$WORK/console.log"; then
  echo "VM test did not complete (see $WORK/console.log)"; exit 1
fi
if grep -aq 'GRAFT-VMTEST FAIL' "$WORK/console.log"; then
  echo "VM test FAILED"; exit 1
fi
# graft-init's ordered shutdown must leave both filesystems cleanly unmounted
E2FSCK="${E2FSCK:-e2fsck}"
for img in disk data; do
  # A journal left with `needs_recovery` means the filesystem was still mounted at poweroff
  if dumpe2fs -h "$WORK/$img.img" 2>/dev/null | grep -q '^Filesystem features:.*needs_recovery'; then
    echo "GRAFT-VMTEST FAIL: clean-shutdown-$img (journal needs recovery)"; exit 1
  fi
  if "$E2FSCK" -n -f "$WORK/$img.img" >"$WORK/fsck-$img.log" 2>&1; then
    echo "GRAFT-VMTEST PASS: clean-shutdown-$img"
  else
    echo "GRAFT-VMTEST FAIL: clean-shutdown-$img (see $WORK/fsck-$img.log)"; exit 1
  fi
done
if ! debugfs -R 'cat /written-before-shutdown' "$WORK/data.img" 2>/dev/null | grep -q data-ok; then
  echo "GRAFT-VMTEST FAIL: data written before shutdown is missing"; exit 1
fi
echo "GRAFT-VMTEST PASS: data-persisted"
echo "VM test PASSED"
