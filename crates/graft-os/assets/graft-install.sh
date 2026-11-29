#!/bin/sh
# graft-install: install the running GraftOS live system onto a disk.
#
# Layout (the whole disk is erased):
#   GPT  p1  ESP   (vfat, 512 MiB, mounted at /boot)  systemd-boot + kernel/initrd
#        p2  root  (ext4, rest of the disk)           the live generation's pristine rootfs
#
# The ESP follows `graft-os deploy` conventions (/EFI/graft/gen-<N>/, loader/entries/
# graft-gen-<N>.conf), so `graft-os deploy --esp /boot ... --set-default` and
# `graft-os rollback --esp /boot` keep working on the installed machine.
#
# Usage: graft-install [--disk /dev/sdX] [--yes] [--reboot|--poweroff]
#        graft-install --list
# Unattended (kernel command line of the live ISO): graft.install=/dev/vda [graft.install.reboot]
set -eu

LIVE=/run/graft-live
CONF=/etc/graft/live.conf
TARGET=/mnt/graft-install
ESP_MIB=512

GEN_ID=0
KVER=linux
INIT_BIN=/sbin/init
KERNEL_PARAMS=""
HOST=graftos
# shellcheck disable=SC1090
[ -r "$CONF" ] && . "$CONF"

DISK=""
YES=""
AFTER=""
BOOT_MODE=""
LIST=""

say() { printf '%s\n' "$*"; }
warn() { printf 'graft-install: warning: %s\n' "$*" >&2; }
die() { printf 'graft-install: error: %s\n' "$*" >&2; exit 1; }

usage() {
  cat <<EOF
graft-install - install this GraftOS live system to a disk (ERASES the disk)

  graft-install                 interactive: pick a disk, confirm, install
  graft-install --disk DEV      install to DEV (asks for confirmation)
  graft-install --disk DEV --yes [--reboot|--poweroff]
  graft-install --list          list candidate disks

Layout: GPT, ${ESP_MIB} MiB EFI System Partition (systemd-boot) + ext4 root.
EOF
}

while [ $# -gt 0 ]; do
  case "$1" in
    --disk) [ $# -ge 2 ] || die "--disk needs a device"; DISK="$2"; shift 2 ;;
    --disk=*) DISK="${1#*=}"; shift ;;
    -y|--yes) YES=1; shift ;;
    --reboot) AFTER=reboot; shift ;;
    --poweroff) AFTER=poweroff; shift ;;
    --list) LIST=1; shift ;;
    --boot) BOOT_MODE=1; shift ;;
    -h|--help) usage; exit 0 ;;
    *) usage >&2; die "unknown option: $1" ;;
  esac
done

if [ -n "$BOOT_MODE" ]; then
  # Started by graft-installer.service from the "Install GraftOS" boot menu entry
  for arg in $(cat /proc/cmdline); do
    case "$arg" in
      graft.install=*) DISK="${arg#graft.install=}"; YES=1; AFTER="${AFTER:-poweroff}" ;;
      graft.install.reboot) AFTER=reboot ;;
    esac
  done
  AFTER="${AFTER:-ask}"
fi

[ "$(id -u)" = 0 ] || die "run as root: sudo graft-install"
[ -d "$LIVE/rootfs/etc" ] || die "not running from a GraftOS live medium ($LIVE/rootfs is missing)"

for t in sfdisk wipefs mkfs.vfat mkfs.ext4 blkid lsblk mount umount cp sync; do
  command -v "$t" >/dev/null 2>&1 || die "'$t' is missing from the live system (add fdisk, dosfstools, e2fsprogs and util-linux to its base)"
done

# Files on the medium (kernel isofs shows lowercase names; graft.toram copies them to RAM)
pick() {
  for c in "$LIVE/ram/boot/$(basename "$1")" "$LIVE/medium/$1" "$LIVE/medium/$(echo "$1" | tr a-z A-Z)"; do
    [ -f "$c" ] && { echo "$c"; return 0; }
  done
  return 1
}
KERNEL="$(pick boot/vmlinuz)" || die "kernel (boot/vmlinuz) not found on the live medium"
INITRD="$(pick boot/initrd.img)" || die "initrd (boot/initrd.img) not found on the live medium"
SDBOOT="$(pick live/sdboot.efi)" || die "systemd-boot (live/sdboot.efi) not found on the live medium"

# The disk we booted from must never be offered
LIVE_DISK=""
if [ -r "$LIVE/device" ]; then
  ld="$(cat "$LIVE/device")"
  pk="$(lsblk -ndo PKNAME "$ld" 2>/dev/null || true)"
  if [ -n "$pk" ]; then LIVE_DISK="/dev/$pk"; else LIVE_DISK="$ld"; fi
fi

candidates() {
  lsblk -dnpo NAME,TYPE,RO 2>/dev/null | while read -r name type ro; do
    [ "$type" = disk ] || continue
    [ "$ro" = 0 ] || continue
    [ "$name" = "$LIVE_DISK" ] && continue
    case "$name" in /dev/zram*|/dev/loop*|/dev/sr*) continue ;; esac
    echo "$name"
  done
}

describe() {
  size="$(lsblk -dnbo SIZE "$1" 2>/dev/null || echo 0)"
  model="$(lsblk -dno MODEL "$1" 2>/dev/null | sed 's/[[:space:]]*$//')"
  printf '%s  %s GiB  %s' "$1" "$((size / 1073741824))" "${model:-(no model)}"
}

if [ -n "$LIST" ]; then
  candidates | while read -r d; do describe "$d"; echo; done
  exit 0
fi

if [ -z "$DISK" ]; then
  say ""
  say "=== GraftOS installer (generation #$GEN_ID, $HOST, kernel $KVER) ==="
  say ""
  set -- $(candidates)
  [ $# -gt 0 ] || die "no installable disk found"
  i=1
  for d in "$@"; do printf '  %d) ' "$i"; describe "$d"; echo; i=$((i + 1)); done
  say ""
  printf 'Install to which disk? [1-%d, q to quit] ' "$#"
  read -r choice || exit 1
  case "$choice" in q|Q|"") die "aborted" ;; esac
  case "$choice" in *[!0-9]*) die "not a number: $choice" ;; esac
  [ "$choice" -ge 1 ] && [ "$choice" -le $# ] || die "no such disk: $choice"
  eval "DISK=\${$choice}"
fi

[ -b "$DISK" ] || die "$DISK is not a block device"
[ "$DISK" = "$LIVE_DISK" ] && die "$DISK holds the running live system"
case "$(lsblk -dno TYPE "$DISK" 2>/dev/null)" in
  disk) ;;
  *) die "$DISK is not a whole disk (pass e.g. /dev/sda, not a partition)" ;;
esac
size="$(lsblk -dnbo SIZE "$DISK")"
need=$(( (ESP_MIB + 2048) * 1048576 ))
[ "$size" -ge "$need" ] || die "$DISK is too small ($((size / 1048576)) MiB; need at least $((need / 1048576)) MiB)"

if [ -z "$YES" ]; then
  say ""
  say "ALL DATA on $(describe "$DISK") WILL BE ERASED."
  printf 'Type "yes" to continue: '
  read -r ans || exit 1
  [ "$ans" = yes ] || die "aborted"
fi

say "==> Partitioning $DISK (GPT: ${ESP_MIB} MiB ESP + ext4 root)"
for p in $(lsblk -lnpo NAME "$DISK" | tail -n +2); do
  umount "$p" 2>/dev/null || true
  swapoff "$p" 2>/dev/null || true
done
wipefs -q -a "$DISK" || true
printf 'label: gpt\nsize=%sMiB, type=U, name="GRAFT_ESP"\ntype=L, name="graftos"\n' "$ESP_MIB" \
  | sfdisk -q --wipe always --wipe-partitions always "$DISK"
command -v udevadm >/dev/null 2>&1 && udevadm settle 2>/dev/null || true
command -v partx >/dev/null 2>&1 && partx -u "$DISK" 2>/dev/null || true

case "$DISK" in
  *[0-9]) P="${DISK}p" ;;
  *) P="$DISK" ;;
esac
ESP="${P}1"
ROOT="${P}2"
n=0
while [ ! -b "$ESP" ] || [ ! -b "$ROOT" ]; do
  n=$((n + 1))
  [ "$n" -le 40 ] || die "partitions $ESP / $ROOT did not appear"
  sleep 0.25
done

say "==> Formatting $ESP (vfat) and $ROOT (ext4)"
mkfs.vfat -F 32 -n GRAFT_ESP "$ESP" >/dev/null
mkfs.ext4 -F -q -L graftos "$ROOT"

cleanup() {
  umount "$TARGET/boot" 2>/dev/null || true
  umount "$TARGET" 2>/dev/null || true
}
trap cleanup EXIT

mkdir -p "$TARGET"
mount "$ROOT" "$TARGET"

say "==> Copying the GraftOS root filesystem (generation #$GEN_ID)..."
cp -a "$LIVE/rootfs/." "$TARGET/"

# Live-only files injected by `graft-os live-iso` are not part of the installed generation
if [ -r "$LIVE/rootfs/etc/graft/live-injected" ]; then
  while read -r f; do
    case "$f" in /*) rm -f "$TARGET$f" ;; esac
  done < "$LIVE/rootfs/etc/graft/live-injected"
fi

mkdir -p "$TARGET/boot"
mount "$ESP" "$TARGET/boot"

ROOT_UUID="$(blkid -s UUID -o value "$ROOT")"
ESP_UUID="$(blkid -s UUID -o value "$ESP")"
[ -n "$ROOT_UUID" ] || die "could not read the UUID of $ROOT"

say "==> Writing /etc/fstab"
FSTAB="$TARGET/etc/fstab"
KEEP=""
# Keep the generation's virtual mounts (tmpfs, ...); disk mounts are replaced by this disk's
[ -f "$FSTAB" ] && KEEP="$(awk '!/^[[:space:]]*#/ && NF >= 3 && $2 != "/" && $2 != "/boot" && $3 ~ /^(tmpfs|proc|sysfs|devpts|efivarfs|cgroup2?|debugfs|securityfs)$/' "$FSTAB")"
{
  echo "# /etc/fstab written by graft-install"
  printf 'UUID=%s\t/\text4\trw,errors=remount-ro\t0\t1\n' "$ROOT_UUID"
  printf 'UUID=%s\t/boot\tvfat\tumask=0077\t0\t2\n' "$ESP_UUID"
  if [ -n "$KEEP" ]; then echo "$KEEP"; fi
} > "$FSTAB"

say "==> Installing systemd-boot and the kernel on the ESP"
B="$TARGET/boot"
mkdir -p "$B/EFI/BOOT" "$B/EFI/systemd" "$B/EFI/graft/gen-$GEN_ID" "$B/loader/entries"
cp "$KERNEL" "$B/EFI/graft/gen-$GEN_ID/vmlinuz"
cp "$INITRD" "$B/EFI/graft/gen-$GEN_ID/initrd.img"
cp "$SDBOOT" "$B/EFI/BOOT/BOOTX64.EFI"
cp "$SDBOOT" "$B/EFI/systemd/systemd-bootx64.efi"

# Consoles the live system was booted with carry over (e.g. console=ttyS0 in a VM)
CONSOLES=""
for arg in $(cat /proc/cmdline); do
  case "$arg" in console=*) CONSOLES="$CONSOLES $arg" ;; esac
done
OPTIONS="root=UUID=$ROOT_UUID rootfstype=ext4 rw init=$INIT_BIN"
for p in $KERNEL_PARAMS $CONSOLES; do
  case " $OPTIONS " in *" $p "*) ;; *) OPTIONS="$OPTIONS $p" ;; esac
done

cat > "$B/loader/loader.conf" <<EOF
default graft-gen-$GEN_ID.conf
timeout 3
editor no
EOF
cat > "$B/loader/entries/graft-gen-$GEN_ID.conf" <<EOF
title   GraftOS Generation #$GEN_ID ($HOST)
version $KVER
linux   /EFI/graft/gen-$GEN_ID/vmlinuz
initrd  /EFI/graft/gen-$GEN_ID/initrd.img
options $OPTIONS
EOF

if command -v efibootmgr >/dev/null 2>&1 && [ -d /sys/firmware/efi/efivars ]; then
  efibootmgr -q -c -d "$DISK" -p 1 -L "GraftOS" -l '\EFI\systemd\systemd-bootx64.efi' 2>/dev/null \
    || warn "could not add a UEFI boot entry (the disk still boots via \\EFI\\BOOT\\BOOTX64.EFI)"
fi

sync
cleanup
trap - EXIT

say ""
say "GraftOS generation #$GEN_ID is installed on $DISK."
say "  root: $ROOT (UUID=$ROOT_UUID)   ESP: $ESP (/boot)"
say "Remove the live medium before rebooting."

case "$AFTER" in
  reboot) systemctl reboot ;;
  poweroff) systemctl poweroff ;;
  ask)
    printf 'Press Enter to reboot (or type "shell" for a shell): '
    read -r ans || ans=""
    [ "$ans" = shell ] || systemctl reboot
    ;;
esac
