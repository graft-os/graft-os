#!/usr/bin/env bash
# graft-init (Rust PID 1) smoke test without a VM: runs the binary as PID 1 inside a bwrap
# pid/user namespace with a tiny rootfs, then checks oneshot services, crash-loop backoff,
# graft-ctl-style stop requests (SIGHUP + .want files) and signal-driven shutdown.
#
# Needs: cargo, bwrap, and host coreutils/procps (sleep, cat, grep, pgrep, kill).
set -euo pipefail
cd "$(dirname "$0")/.."

command -v bwrap >/dev/null || { echo "SKIP: bwrap not found"; exit 0; }
cargo build -q -p graft-init

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
mkdir -p "$WORK/etc-graft" "$WORK/log" "$WORK/bin"
for t in sh sleep cat echo grep pgrep kill ls; do
  ln -s "$(readlink -f "$(command -v "$t")")" "$WORK/bin/$t"
done
cat > "$WORK/etc-graft/services.json" <<'JSON'
[{"name":"hello","description":"oneshot","exec":"echo hi-from-oneshot","restart":"no","enabled":true},
 {"name":"crasher","description":"crashes","exec":"echo crash; exit 1","restart":"always","enabled":true},
 {"name":"sleeper","description":"long","exec":"sleep 1000","restart":"always","enabled":true},
 {"name":"off","description":"disabled","exec":"echo never","restart":"always","enabled":false}]
JSON
# The console "shell" reads this script from stdin.
cat > "$WORK/console.sh" <<'SH'
sleep 3
for f in /run/graft-sv/*.state; do n="${f##*/}"; echo "STATE ${n%.state}=$(cat "$f")"; done
echo stop > /run/graft-sv/sleeper.want; kill -HUP 1; sleep 1
echo "AFTER_STOP sleeper=$(cat /run/graft-sv/sleeper.state) sleeps=$(pgrep -c sleep || true)"
echo "LOG hello=$(cat /var/log/graft/hello.log)"
echo "CRASHES $(grep -c crash /var/log/graft/crasher.log)"
kill -USR2 1
sleep 10
SH

# Shell for the console must be at a path graft-init probes (/bin/sh).
OUT="$WORK/out.txt"
# Host runtime for the linked tools: /nix on NixOS, the usual FHS dirs elsewhere.
HOST=()
for d in /nix /usr /lib /lib64 /lib32; do
  [ -e "$d" ] && HOST+=(--ro-bind "$d" "$d")
done
timeout 40 bwrap \
  "${HOST[@]}" \
  --ro-bind "$WORK/bin" /bin \
  --ro-bind "$PWD/target/debug/graft-init" /init \
  --dir /usr/local/bin --ro-bind "$WORK/bin" /usr/local/bin \
  --dir /etc --bind "$WORK/etc-graft" /etc/graft \
  --bind "$WORK/log" /var/log/graft \
  --dev /dev --proc /proc --tmpfs /run --tmpfs /tmp \
  --unshare-pid --unshare-user --unshare-uts --as-pid-1 \
  /init < "$WORK/console.sh" > "$OUT" 2>&1 || true

fail=0
check() {
  if grep -q -- "$1" "$OUT"; then echo "ok   - $2"; else echo "FAIL - $2"; fail=1; fi
}
check "Completed oneshot hello" "oneshot service ran"
check "STATE hello=exited(ok)" "oneshot state recorded"
check "STATE off=disabled" "disabled service not started"
check "STATE sleeper=running" "long-running service supervised"
check "crash-looping; restarting in" "crash-loop backoff kicked in"
check "AFTER_STOP sleeper=stopped sleeps=0" "stop request honoured without restart"
check "LOG hello=hi-from-oneshot" "service output logged"
check "shutting down (Poweroff)" "SIGUSR2 triggers poweroff path"
if [ "$fail" != 0 ]; then
  echo "---- graft-init output ----"; cat "$OUT"; exit 1
fi
echo "graft-init smoke test passed"
