#!/usr/bin/env bash
# Runs a scenario inside a dynamic-vms VM once a readiness command succeeds (for example "the Gnosis VPN client is
# connected"), and brings the outcome back out of the VM. A scenario is an ordered list of steps; each step is a script
# given as file content. Everything goes through the QEMU guest agent on the Proxmox host: no network path into the
# VM, so it works while the client's tunnel is up. This is the reference for what the fleet operator does with the
# `scenario` of a GvpnFleet client (see docs/vm-scenarios.md); the operator uses the Proxmox API instead of ssh.
#
# Usage: vm-run.sh --host root@100.64.0.20 --vmid 100 --script a.sh [--script b.sh ...]
#                  [--ready-cmd 'CMD'] [--ready-timeout 300] [--timeout 120] [--collect /dir/in/vm] [--out ./results]
#                  [--keep-going]
# Results: <out>/step-<n>-<name>/{stdout,stderr,exitcode,seconds,result.json}, <out>/files/ (collected), <out>/ready.log.
# Exit: 0 every step exited 0 | 1 a step failed or timed out | 2 usage | 3 the VM never got ready | 4 collect failed
set -uo pipefail

HOST="" VMID="" READY="" READY_TIMEOUT=300 TIMEOUT=120 COLLECT="" OUT="./vm-run-results" KEEP_GOING=0
SCRIPTS=()
while [ $# -gt 0 ]; do
  case "$1" in
    --host) HOST=$2; shift 2 ;; --vmid) VMID=$2; shift 2 ;; --script) SCRIPTS+=("$2"); shift 2 ;;
    --ready-cmd) READY=$2; shift 2 ;; --ready-timeout) READY_TIMEOUT=$2; shift 2 ;;
    --timeout) TIMEOUT=$2; shift 2 ;; --collect) COLLECT=$2; shift 2 ;; --out) OUT=$2; shift 2 ;;
    --keep-going) KEEP_GOING=1; shift ;;
    *) echo "unknown option: $1" >&2; exit 2 ;;
  esac
done
[ -n "$HOST" ] && [ -n "$VMID" ] && [ "${#SCRIPTS[@]}" -gt 0 ] || { echo "need --host, --vmid and at least one --script" >&2; exit 2; }
for f in "${SCRIPTS[@]}"; do [ -f "$f" ] || { echo "no such script: $f" >&2; exit 2; }; done
[[ "$VMID" =~ ^[0-9]+$ ]] || { echo "--vmid must be a number" >&2; exit 2; }
mkdir -p "$OUT"

ssh_host() { ssh -o BatchMode=yes -o ConnectTimeout=10 "$HOST" "$@"; }
# Run a command in the VM through the guest agent. stdin is passed to it. Prints the agent JSON.
vm_exec() { # timeout command...
  local t=$1; shift
  ssh_host "qm guest exec $VMID --pass-stdin 1 --timeout $t -- $*"
}
field() { python3 -c "import json,sys; d=json.load(sys.stdin); v=d.get('$1',''); print(v if v!='' else '')"; }
now() { date +%s; }

# 1. the agent
end=$(( $(now) + READY_TIMEOUT ))
until ssh_host "qm agent $VMID ping" >/dev/null 2>&1; do
  [ "$(now)" -lt "$end" ] || { echo "guest agent did not answer within ${READY_TIMEOUT}s" > "$OUT/ready.log"; echo "VM $VMID: agent not ready" >&2; exit 3; }
  sleep 5
done

# 2. the readiness command (for example: gnosis_vpn-ctl status | grep -qi connected)
if [ -n "$READY" ]; then
  while :; do
    R=$(printf '' | vm_exec 30 /bin/bash -c "'$READY'" 2>/dev/null || true)
    [ "$(printf '%s' "$R" | field exitcode)" = "0" ] && break
    printf '%s\n' "$R" > "$OUT/ready.log"
    [ "$(now)" -lt "$end" ] || { echo "VM $VMID: not ready within ${READY_TIMEOUT}s (see $OUT/ready.log)" >&2; exit 3; }
    sleep 5
  done
fi

# 3. the steps, each over stdin of the agent exec, with a hard timeout
FAILED=0
n=0
for f in "${SCRIPTS[@]}"; do
  n=$((n + 1))
  d="$OUT/step-$n-$(basename "$f" | tr -c 'A-Za-z0-9._-\n' '_')"
  mkdir -p "$d"
  start=$(now)
  vm_exec "$TIMEOUT" /bin/bash -s < "$f" > "$d/result.json" 2> "$d/ssh.err" || true
  python3 - "$d" <<'EOF'
import json, sys
o = sys.argv[1]
try:
    d = json.load(open(o + '/result.json'))
except Exception:
    d = {}
open(o + '/stdout', 'w').write(d.get('out-data', ''))
open(o + '/stderr', 'w').write(d.get('err-data', ''))
open(o + '/exitcode', 'w').write(str(d.get('exitcode', 'none' if d.get('exited') == 1 else 'timeout')) + '\n')
EOF
  echo "$(( $(now) - start ))" > "$d/seconds"
  rc=$(cat "$d/exitcode")
  echo "VM $VMID: step $n ($f) exit=$rc in $(cat "$d/seconds")s"
  if [ "$rc" != "0" ]; then
    FAILED=1
    [ "$KEEP_GOING" = "1" ] || break
  fi
done

# 4. files produced inside the VM (a directory comes back as a tarball)
if [ -n "$COLLECT" ]; then
  C=$(printf '' | vm_exec 60 /bin/bash -c "'set -o pipefail; tar czf - -C $COLLECT . | base64 -w0'" 2>/dev/null || true)
  if [ "$(printf '%s' "$C" | field exitcode)" = "0" ] && [ "$(printf '%s' "$C" | field out-truncated)" != "1" ]; then
    printf '%s' "$C" | field out-data | base64 -d > "$OUT/collected.tar.gz" 2>/dev/null && mkdir -p "$OUT/files" && tar xzf "$OUT/collected.tar.gz" -C "$OUT/files"
  else
    echo "collect of $COLLECT failed or was truncated (the agent output is size-limited)" > "$OUT/collect.err"; exit 4
  fi
fi

echo "VM $VMID: results in $OUT"
exit "$FAILED"
