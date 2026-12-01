#!/usr/bin/env bash
# Runs a scenario inside a dynamic-vms VM once a readiness command succeeds (for example "the Gnosis VPN client is
# connected"), and brings the outcome back out of the VM. A scenario is an ordered list of steps; each step is a script
# given as file content. Everything goes through the QEMU guest agent on the Proxmox host: no network path into the
# VM, so it works while the client's tunnel is up. This is the reference for what the fleet operator does with the
# `scenario` of a GvpnFleet client (see docs/vm-scenarios.md); the operator uses the Proxmox API instead of ssh.
#
# Usage: vm-run.sh --host root@100.64.0.20 --vmid 100 --script a.sh [--script b.sh ...]
#                  [--ready-cmd 'CMD'] [--ready-timeout 300] [--timeout 120] [--collect /dir/in/vm]
#                  [--out ./results] [--keep-going]
# --out must not exist or must be empty (a run never mixes with an older one); the default is ./vm-run-<vmid>-<epoch>.
# Results: <out>/step-<n>-<name>/{stdout,stderr,exitcode,seconds,ssh.err,result.json}, <out>/files/ (collected),
#          <out>/ready.log, <out>/collect.err.
# A step's exitcode file holds the script's exit code, `timeout` (killed by the limit inside the VM), or
# `transport-error` (ssh or the agent gave no usable answer: the script may not have run).
# Exit: 0 every step exited 0 | 1 a step failed or timed out | 2 usage | 3 the VM never got ready
#       | 4 collect failed | 5 transport error
set -uo pipefail

HOST="" VMID="" READY="" READY_TIMEOUT=300 TIMEOUT=120 COLLECT="" OUT="" KEEP_GOING=0
SCRIPTS=()
while [ $# -gt 0 ]; do
  case "$1" in
  --host)
    HOST=$2
    shift 2
    ;;
  --vmid)
    VMID=$2
    shift 2
    ;;
  --script)
    SCRIPTS+=("$2")
    shift 2
    ;;
  --ready-cmd)
    READY=$2
    shift 2
    ;;
  --ready-timeout)
    READY_TIMEOUT=$2
    shift 2
    ;;
  --timeout)
    TIMEOUT=$2
    shift 2
    ;;
  --collect)
    COLLECT=$2
    shift 2
    ;;
  --out)
    OUT=$2
    shift 2
    ;;
  --keep-going)
    KEEP_GOING=1
    shift
    ;;
  *)
    echo "unknown option: $1" >&2
    exit 2
    ;;
  esac
done
usage() {
  echo "$1" >&2
  exit 2
}
{ [ -n "$HOST" ] && [ -n "$VMID" ] && [ "${#SCRIPTS[@]}" -gt 0 ]; } || usage "need --host, --vmid and at least one --script"
for f in "${SCRIPTS[@]}"; do [ -f "$f" ] || usage "no such script: $f"; done
[[ "$VMID" =~ ^[0-9]+$ ]] || usage "--vmid must be a number"
[[ "$TIMEOUT" =~ ^[0-9]+$ ]] && [[ "$READY_TIMEOUT" =~ ^[0-9]+$ ]] || usage "--timeout and --ready-timeout must be numbers"
[ -n "$OUT" ] || OUT="./vm-run-$VMID-$(date +%s)"
if [ -d "$OUT" ] && [ -n "$(ls -A "$OUT")" ]; then usage "--out $OUT is not empty: a run never mixes with an older one"; fi
mkdir -p "$OUT"

# A local deadline for every complete ssh call (ConnectTimeout only covers the connection). `timeout` is GNU
# coreutils (gtimeout on macOS); without it the keepalive options still end a dead connection after about 15 s.
if command -v timeout >/dev/null 2>&1; then
  LOCAL_TIMEOUT=timeout
elif command -v gtimeout >/dev/null 2>&1; then
  LOCAL_TIMEOUT=gtimeout
else
  LOCAL_TIMEOUT=""
fi
# ssh_host SECONDS ARG... : run the command on the host. Each ARG is serialized with %q for the host shell, so
# spaces and quotes inside an argument survive the ssh command string. Expiry ends the local ssh only (the guest
# command has its own limit, see below).
ssh_host() {
  local limit=$1 cmd
  shift
  printf -v cmd '%q ' "$@"
  ${LOCAL_TIMEOUT:+$LOCAL_TIMEOUT "$limit"} ssh -o BatchMode=yes -o ConnectTimeout=10 \
    -o ServerAliveInterval=5 -o ServerAliveCountMax=3 "$HOST" "$cmd"
}
# vm_exec LIMIT ARG... : run a command in the VM through the guest agent, stdin passed on. The limit is enforced
# INSIDE the VM by `timeout` (qm's own --timeout only stops waiting and leaves the process running), which kills the
# process group after the limit, so nothing keeps running into a later step or the collection. Prints the agent JSON.
vm_exec() {
  local limit=$1
  shift
  ssh_host $((limit + 40)) qm guest exec "$VMID" --pass-stdin 1 --timeout $((limit + 30)) -- \
    timeout --kill-after=5 "$limit" "$@"
}
field() { python3 -c "import json,sys; d=json.load(sys.stdin); v=d.get('$1',''); print(v if v!='' else '')"; }
now() { date +%s; }

# 1. the agent
end=$(($(now) + READY_TIMEOUT))
until ssh_host 20 qm agent "$VMID" ping >/dev/null 2>&1; do
  if [ "$(now)" -ge "$end" ]; then
    echo "guest agent did not answer within ${READY_TIMEOUT}s" >"$OUT/ready.log"
    echo "VM $VMID: agent not ready" >&2
    exit 3
  fi
  sleep 5
done

# 2. the readiness command (for example: gnosis_vpn-ctl status | grep -qi connected)
if [ -n "$READY" ]; then
  while :; do
    R=$(printf '' | vm_exec 30 /bin/bash -c "$READY" 2>/dev/null || true)
    [ "$(printf '%s' "$R" | field exitcode)" = "0" ] && break
    printf '%s\n' "$R" >"$OUT/ready.log"
    if [ "$(now)" -ge "$end" ]; then
      echo "VM $VMID: not ready within ${READY_TIMEOUT}s (see $OUT/ready.log)" >&2
      exit 3
    fi
    sleep 5
  done
fi

# 3. the steps, each over stdin of the agent exec
FAILED=0
n=0
for f in "${SCRIPTS[@]}"; do
  n=$((n + 1))
  d="$OUT/step-$n-$(basename "$f" | tr -c 'A-Za-z0-9._\n-' '_')"
  mkdir -p "$d"
  start=$(now)
  vm_exec "$TIMEOUT" /bin/bash -s <"$f" >"$d/result.json" 2>"$d/ssh.err"
  transport=$?
  python3 - "$d" "$transport" <<'EOF'
import json, sys
o, transport = sys.argv[1], int(sys.argv[2])
try:
    d = json.load(open(o + '/result.json'))
except Exception:
    d = None
if d is None or transport != 0 or d.get('exited') != 1:
    # no usable answer from ssh or the agent: the script may not have run, which is not a step timeout
    code = 'transport-error'
    d = d or {}
else:
    code = str(d.get('exitcode', 'transport-error'))
    if code in ('124', '137'):  # timeout(1): 124 on the limit, 137 when it had to kill
        code = 'timeout'
open(o + '/stdout', 'w').write(d.get('out-data', ''))
open(o + '/stderr', 'w').write(d.get('err-data', ''))
open(o + '/exitcode', 'w').write(code + '\n')
EOF
  echo "$(($(now) - start))" >"$d/seconds"
  rc=$(cat "$d/exitcode")
  echo "VM $VMID: step $n ($f) exit=$rc in $(cat "$d/seconds")s"
  if [ "$rc" != "0" ]; then
    if [ "$rc" = "transport-error" ]; then FAILED=5; elif [ "$FAILED" = "0" ]; then FAILED=1; fi
    [ "$KEEP_GOING" = "1" ] || break
  fi
done

# 4. files produced inside the VM (a directory comes back as a tarball). The directory is a separate argument of the
# guest shell, so a path with spaces stays one operand.
if [ -n "$COLLECT" ]; then
  collect_fail() {
    echo "collect of $COLLECT failed: $1" >"$OUT/collect.err"
    rm -rf "$OUT/files" "$OUT/collected.tar.gz"
    echo "VM $VMID: $(cat "$OUT/collect.err")" >&2
    exit 4
  }
  # shellcheck disable=SC2016 # the single quotes are on purpose: $1 expands in the guest shell, not here
  C=$(printf '' | vm_exec 60 /bin/bash -c 'set -o pipefail; tar czf - -C "$1" . | base64 -w0' _ "$COLLECT" 2>/dev/null) || collect_fail "transport error"
  [ "$(printf '%s' "$C" | field exitcode)" = "0" ] || collect_fail "tar failed in the VM (does the directory exist?)"
  [ "$(printf '%s' "$C" | field out-truncated)" != "1" ] || collect_fail "the guest agent output is size-limited and was truncated"
  printf '%s' "$C" | field out-data | base64 -d >"$OUT/collected.tar.gz" || collect_fail "could not decode the result"
  mkdir -p "$OUT/files" || collect_fail "could not create the files directory"
  tar xzf "$OUT/collected.tar.gz" -C "$OUT/files" || collect_fail "could not extract the result"
fi

echo "VM $VMID: results in $OUT"
exit "$FAILED"
