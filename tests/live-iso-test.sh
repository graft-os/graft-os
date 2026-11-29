#!/usr/bin/env bash
# GraftOS live ISO test in QEMU (UEFI).
#
#   tests/live-iso-test.sh [ISO]                 automatic: live boot, unattended install, disk boot
#   tests/live-iso-test.sh --interactive [ISO]   boot the ISO in a window with an empty 16G disk
#   tests/live-iso-test.sh --disk                boot the disk installed by --interactive
#
# Without ISO, systems/live.graft is built into $WORK first (`graft-os live-iso`).
# Needs qemu-system-x86_64 (ships the edk2/OVMF UEFI firmware) and python3. On NixOS:
#   nix shell nixpkgs#qemu_kvm -c tests/live-iso-test.sh
set -euo pipefail
cd "$(dirname "$0")/.."

MODE=auto
case "${1:-}" in
  --interactive) MODE=interactive; shift ;;
  --disk) MODE=disk; shift ;;
esac
ISO="${1:-}"
WORK="${GRAFT_LIVETEST_DIR:-${TMPDIR:-/tmp}/graft-live-test}"
mkdir -p "$WORK"
QEMU="${QEMU:-qemu-system-x86_64}"
command -v "$QEMU" >/dev/null || { echo "qemu-system-x86_64 not found (nix shell nixpkgs#qemu_kvm)"; exit 1; }

# UEFI firmware: OVMF_CODE/OVMF_VARS, or the edk2 build that ships with QEMU
QSHARE="$(dirname "$(readlink -f "$(command -v "$QEMU")")")/../share/qemu"
CODE="${OVMF_CODE:-}"
VARS_TEMPLATE="${OVMF_VARS:-}"
for c in "$QSHARE/edk2-x86_64-code.fd" /usr/share/OVMF/OVMF_CODE.fd /usr/share/OVMF/OVMF_CODE_4M.fd /usr/share/edk2/x64/OVMF_CODE.fd; do
  [ -z "$CODE" ] && [ -f "$c" ] && CODE="$c"
done
for v in "$QSHARE/edk2-i386-vars.fd" /usr/share/OVMF/OVMF_VARS.fd /usr/share/OVMF/OVMF_VARS_4M.fd /usr/share/edk2/x64/OVMF_VARS.fd; do
  [ -z "$VARS_TEMPLATE" ] && [ -f "$v" ] && VARS_TEMPLATE="$v"
done
[ -n "$CODE" ] || { echo "no UEFI firmware found (set OVMF_CODE=/path/to/OVMF_CODE.fd)"; exit 1; }

if [ -z "$ISO" ] && [ "$MODE" != disk ]; then
  ISO="$WORK/graftos-live.iso"
  cargo build -q -p graft-os
  GRAFT_OS_STATE="$WORK/state" ./target/debug/graft-os live-iso systems/live.graft --autologin graft -o "$ISO"
fi

DISK="$WORK/disk.img"
VARS="$WORK/efivars.fd"
fresh_disk() {
  rm -f "$DISK"
  truncate -s 16G "$DISK"
  if [ -n "$VARS_TEMPLATE" ]; then cp "$VARS_TEMPLATE" "$VARS"; else truncate -s 128K "$VARS"; fi
  chmod u+w "$VARS"
}

COMMON=(-machine q35 -m 2048 -smp 2 -no-reboot
  -drive "if=pflash,format=raw,readonly=on,file=$CODE"
  -drive "if=pflash,format=raw,file=$VARS"
  -nic user,model=virtio-net-pci)
[ -w /dev/kvm ] && COMMON+=(-enable-kvm -cpu host)

case "$MODE" in
  interactive)
    [ -f "$DISK" ] || fresh_disk
    echo "==> Booting $ISO (disk: $DISK). Pick a boot entry; install with 'sudo graft-install'."
    exec "$QEMU" "${COMMON[@]}" -cdrom "$ISO" -drive "file=$DISK,format=raw,if=virtio" -boot d
    ;;
  disk)
    [ -f "$DISK" ] || { echo "no installed disk at $DISK (run --interactive first)"; exit 1; }
    exec "$QEMU" "${COMMON[@]}" -drive "file=$DISK,format=raw,if=virtio"
    ;;
esac

# run_until LOG TIMEOUT PATTERN qemu-args...: boot headless with the serial console on a pipe
# (output -> LOG), stop once PATTERN shows up. EXPECT=(pattern reply ...) answers prompts in
# order, like expect(1): each reply is typed once its pattern appears after the previous one.
EXPECT=()
run_until() {
  local log="$1" timeout="$2" pattern="$3"; shift 3
  rm -f "$log" "$log.in" "$log.out"
  mkfifo "$log.in" "$log.out"
  "$QEMU" "${COMMON[@]}" -display none -monitor none \
    -chardev "pipe,id=ser0,path=$log" -serial chardev:ser0 "$@" &
  local pid=$! t=0 step=0 off=1 rc=1
  exec 8<>"$log.out" 9<>"$log.in"
  cat <&8 > "$log" &
  local catpid=$!
  while :; do
    if grep -aqE "$pattern" "$log" 2>/dev/null; then rc=0; break; fi
    if [ "$step" -lt "${#EXPECT[@]}" ] && tail -c "+$off" "$log" | grep -aqE "${EXPECT[$step]}"; then
      off=$(( $(stat -c %s "$log") + 1 ))
      sleep 1
      printf '%s\r' "${EXPECT[$((step + 1))]}" >&9
      step=$((step + 2))
    fi
    if ! kill -0 "$pid" 2>/dev/null; then
      sleep 1; grep -aqE "$pattern" "$log" && rc=0
      [ "$rc" = 0 ] || echo "    QEMU exited early"
      break
    fi
    if [ "$t" -ge "$timeout" ]; then echo "    timed out after ${timeout}s"; break; fi
    sleep 1; t=$((t + 1))
  done
  kill "$pid" 2>/dev/null || true; wait "$pid" 2>/dev/null || true
  kill "$catpid" 2>/dev/null || true; wait "$catpid" 2>/dev/null || true
  exec 8>&- 9>&-
  rm -f "$log.in" "$log.out"
  EXPECT=()
  if [ "$rc" != 0 ]; then
    echo "    last console lines:"
    tr -d '\r' < "$log" | sed 's/\x1b\[[0-9;?]*[a-zA-Z]//g' | grep -av '^\s*$' | tail -n 25 | sed 's/^/    | /'
  fi
  return "$rc"
}

# Pull a file out of the ISO (plain ISO9660, as written by graft-os) without mounting it
iso_extract() {
  python3 -I - "$ISO" "$1" "$2" <<'EOF'
import struct, sys
iso, want, out = sys.argv[1], sys.argv[2].upper().strip("/").split("/"), sys.argv[3]
f = open(iso, "rb")
def sector(lba, n=2048):
    f.seek(lba * 2048); return f.read(n)
pvd = sector(16)
lba, size = struct.unpack_from("<I", pvd, 158)[0], struct.unpack_from("<I", pvd, 166)[0]
for i, part in enumerate(want):
    data, off, found = sector(lba, size), 0, None
    while off < len(data):
        ln = data[off]
        if ln == 0:
            off = (off // 2048 + 1) * 2048; continue
        name = data[off + 33: off + 33 + data[off + 32]].decode("ascii", "replace").split(";")[0]
        if name == part:
            found = struct.unpack_from("<I", data, off + 2)[0], struct.unpack_from("<I", data, off + 10)[0]
            break
        off += ln
    if not found:
        sys.exit("not in ISO: " + "/".join(want))
    lba, size = found
f.seek(lba * 2048)
open(out, "wb").write(f.read(size))
EOF
}

fail=0
echo "==> [1/3] UEFI boot of the ISO through GRUB into the live session (autologin)"
fresh_disk
# The motd only prints after a successful PAM login; a PAM/login failure must not pass
if run_until "$WORK/live.log" 300 'sudo graft-install --list|PAM failure|Login incorrect' \
     -drive "file=$ISO,format=raw,media=cdrom,readonly=on" -drive "file=$DISK,format=raw,if=virtio" -boot d \
   && grep -aq 'sudo graft-install --list' "$WORK/live.log"; then
  echo "    PASS: live session is up and logged in"
else
  echo "    FAIL: live session did not come up / log in ($WORK/live.log)"; fail=1
fi

echo "==> [2/3] Unattended install to a virtio disk (graft.install=/dev/vda)"
iso_extract BOOT/VMLINUZ "$WORK/vmlinuz"
iso_extract BOOT/INITRD.IMG "$WORK/initrd.img"
fresh_disk
if run_until "$WORK/install.log" 600 'is installed on /dev/vda|graft-install: error' \
     -kernel "$WORK/vmlinuz" -initrd "$WORK/initrd.img" \
     -append "graft.live init=/sbin/init graft.install=/dev/vda console=ttyS0,115200" \
     -drive "file=$ISO,format=raw,media=cdrom,readonly=on" -drive "file=$DISK,format=raw,if=virtio" \
   && grep -aq 'is installed on /dev/vda' "$WORK/install.log"; then
  echo "    PASS: graft-install finished"
else
  echo "    FAIL: install did not finish ($WORK/install.log)"; fail=1
fi

echo "==> [3/3] Boot the installed disk alone (UEFI -> systemd-boot -> GraftOS), log in, check"
# Arithmetic in the commands keeps the expected markers out of the echoed input
EXPECT=('graftos login:' 'graft'
        'Password:' 'graft'
        'graft@graftos:|bash-[0-9.]+\$' 'test -e /usr/local/sbin/graft-install || echo LIVE-FILES-GONE-$((1+1)); findmnt -no FSTYPE / | sed s/^/ROOT-FS-/; echo graft | sudo -S -p "" true && echo SUDO-OK-$((2+3))')
if run_until "$WORK/disk.log" 300 'SUDO-OK-5|emergency shell|Login incorrect|PAM failure' \
     -drive "file=$DISK,format=raw,if=virtio" \
   && grep -aq 'SUDO-OK-5' "$WORK/disk.log"; then
  echo "    PASS: installed system boots, password login and sudo work"
  grep -aq 'LIVE-FILES-GONE-2' "$WORK/disk.log" && echo "    PASS: live-only files are not on the installed disk" \
    || { echo "    FAIL: live-only files leaked onto the installed disk"; fail=1; }
  grep -aq 'ROOT-FS-ext4' "$WORK/disk.log" && echo "    PASS: / is the ext4 partition" \
    || { echo "    FAIL: / is not ext4"; fail=1; }
else
  echo "    FAIL: installed disk did not boot / log in ($WORK/disk.log)"; fail=1
fi

if [ "$fail" = 0 ]; then echo "Live ISO test PASSED"; else echo "Live ISO test FAILED (logs in $WORK)"; exit 1; fi
