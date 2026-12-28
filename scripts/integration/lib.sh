#!/usr/bin/env bash
# Shared helpers for the integration scripts. Source it, or call one function directly:
#   bash scripts/integration/lib.sh reap_nodes
#
# Deliberately no `set -euo pipefail` here — it would leak into every sourcing caller,
# including justfile recipes. Every caller sets its own.
# shellcheck shell=bash

LIB_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"

# The defaults every runner shares. Previously copied into five places, which is how
# HOPRD_PUMP_MBPS ended up at 0.5 in four of them and 1.0 in the fifth.
it_env() {
  export REPO_ROOT="${LIB_ROOT}"
  export HOPRD_BIN="${HOPRD_BIN:-${LIB_ROOT}/result-hoprd/bin/hoprd}"
  export HOPRD_LOCALCLUSTER_BIN="${HOPRD_LOCALCLUSTER_BIN:-${LIB_ROOT}/result-localcluster/bin/hoprd-localcluster}"
  export BLOKLI_API_PORT="${BLOKLI_API_PORT:-8080}"
  export HOPRD_CHAIN_URL="${HOPRD_CHAIN_URL:-http://localhost:${BLOKLI_API_PORT}}"
  export RUST_LOG="${RUST_LOG:-info,edgli=debug}"
  export RUST_MIN_STACK="${RUST_MIN_STACK:-33554432}"
  export HOPRD_PUMP_MBPS="${HOPRD_PUMP_MBPS:-0.5}"
  export ANVIL_PORT="${ANVIL_PORT:-8545}"
  export CHAIN_DATA_DIR="${CHAIN_DATA_DIR:-${IT_TMP_ROOT:-/tmp}/hopr-chain}"
  grep -qa 'frozen-identities' "${HOPRD_LOCALCLUSTER_BIN}" 2>/dev/null && export HOPRD_FROZEN_IDENTITIES=1
  return 0
}

# The PR whose `Requires:` lines name the rest of a breaking change-set; see README.
companion_source_pr() {
  [ -n "${GITHUB_EVENT_PATH:-}" ] || return 0
  python3 - "${GITHUB_EVENT_PATH}" <<'PY'
import json, re, sys

event = json.load(open(sys.argv[1]))
pr = ((event.get("client_payload") or {}).get("tests_pr")
      or (event.get("inputs") or {}).get("tests_pr")
      or (event.get("pull_request") or {}).get("number"))
if not pr:
    queued = re.search(r"/pr-([0-9]+)-", (event.get("merge_group") or {}).get("head_ref", ""))
    pr = queued and queued.group(1)
print(pr or "")
PY
}

# Sets EDGLI_REF / HOPRD_REF / BLOKLI_REF to the open companions. Read from the checkout,
# not the workflow: a dispatch runs main's workflow, but this script from the tests PR.
# shellcheck disable=SC2034  # read by run.sh
companion_refs() {
  local source_pr body companions repo num state base sha fork
  source_pr="$(companion_source_pr)"
  [ -n "${source_pr}" ] || return 0
  body="$(gh pr view "${source_pr}" -R "${GITHUB_REPOSITORY}" --json body -q .body)"
  companions="$(sed -nE 's/^[[:space:]]*Requires: hoprnet\/(hoprd|edge-client|blokli)#([0-9]+).*/\1 \2/p' <<<"${body}")"
  if [ -z "${companions}" ] && grep -qE '^[[:space:]]*Requires:' <<<"${body}"; then
    echo "::error::#${source_pr} has a Requires: line that does not parse as 'Requires: hoprnet/<hoprd|edge-client|blokli>#<n>'" >&2
    return 1
  fi
  while read -r repo num; do
    [ -n "${repo}" ] || continue
    read -r state base sha fork < <(gh pr view "${num}" -R "hoprnet/${repo}" \
      --json state,baseRefName,headRefOid,isCrossRepository \
      -q '"\(.state) \(.baseRefName) \(.headRefOid) \(.isCrossRepository)"')
    if [ "${fork}" != false ]; then
      echo "::error::hoprnet/${repo}#${num} is a fork PR; its head must not run on the self-hosted box" >&2
      return 1
    fi
    case "${state}" in
    MERGED)
      echo "hoprnet/${repo}#${num} is merged: using the ${base} head"
      continue
      ;;
    OPEN) ;;
    *)
      echo "::error::hoprnet/${repo}#${num} is ${state}" >&2
      return 1
      ;;
    esac
    if [ "${base}" != main ]; then
      echo "::error::hoprnet/${repo}#${num} targets '${base}'; companions must target main" >&2
      return 1
    fi
    if [ "${GITHUB_EVENT_NAME:-}" = merge_group ]; then
      echo "::error::merge hoprnet/${repo}#${num} first: main must not get ahead of ${repo}" >&2
      return 1
    fi
    case "${repo}" in
    edge-client) EDGLI_REF="${sha}" ;;
    hoprd) HOPRD_REF="${sha}" ;;
    blokli) BLOKLI_REF="${sha}" ;;
    esac
    echo "companion: ${repo} at ${sha} (hoprnet/${repo}#${num}, from #${source_pr})" |
      tee -a "${GITHUB_STEP_SUMMARY:-/dev/null}"
  done <<<"${companions}"
}

# Cargo git `rev` needs a commit, not a branch. `gh api` rather than `git ls-remote`: the dev
# shell's LD_LIBRARY_PATH makes the system `git-remote-https` die on `GLIBC_ABI_DT_X86_64_PLT`.
resolve_sha() { # owner/repo ref
  local ref="$2"
  if [[ $ref =~ ^[0-9a-f]{7,40}$ ]]; then
    echo "$ref"
    return
  fi
  gh api "repos/$1/commits/${ref}" --jq '.sha' 2>/dev/null
}

# Test the hoprnet edge-client locks, not the branch tip: a hoprnet merge must reach us through an
# edge-client lock bump, which its gate then tests.
locked_hoprlib_rev() { # repo ref
  gh api -H "Accept: application/vnd.github.raw" "repos/hoprnet/$1/contents/Cargo.lock?ref=$2" 2>/dev/null |
    sed -n '/^name = "hopr-lib"$/,/^source/ s/.*#\([0-9a-f]\{40\}\)"$/\1/p'
}

# The nightly's cross-version legs (#115) pair main with what runs in the field.
# The release list also carries v4 tags.
latest_hoprd_release() {
  gh api --paginate repos/hoprnet/hoprd/releases \
    --jq '.[] | select((.tag_name | startswith("v5.")) and (.prerelease | not) and (.draft | not)) | .tag_name' 2>/dev/null |
    sed -n 1p
}

# Prints `<tag> <edgli sha>`. gnosis_vpn-client pins edgli by branch, so only its lock names the rev.
shipped_edgli_rev() {
  local tag sha
  tag="$(gh api repos/gnosis/gnosis_vpn-client/releases/latest --jq .tag_name 2>/dev/null)" || return 1
  sha="$(gh api -H "Accept: application/vnd.github.raw" "repos/gnosis/gnosis_vpn-client/contents/Cargo.lock?ref=${tag}" 2>/dev/null |
    sed -n '/^name = "edgli"$/,/^source/ s/.*#\([0-9a-f]\{40\}\)"$/\1/p')"
  [ -n "${tag}" ] && [ -n "${sha}" ] && echo "${tag} ${sha}"
}

# hopr-lib and hopr-strategy carry the wire and PIX protocol: two hoprd refs that lock the same pair
# differ in hoprd alone.
protocol_locks() { # repo ref
  gh api -H "Accept: application/vnd.github.raw" "repos/hoprnet/$1/contents/Cargo.lock?ref=$2" 2>/dev/null |
    awk '/^name = "(hopr-lib|hopr-strategy)"$/ { name = $3; getline version; getline source; print name, version, source }'
}

# Pin edgli in integration/Cargo.toml to a sha, and hopr-lib / hopr-strategy to what that edgli
# pins. Sets EDGLI_HOPRLIB_REV.
pin_edgli() {
  local sha="${1:?usage: pin_edgli <edge-client sha>}" crate="${LIB_ROOT}/integration" manifest
  echo "pinning edgli to ${sha} ..."
  manifest="$(gh api "repos/hoprnet/edge-client/contents/Cargo.toml?ref=${sha}" \
    --jq '.content' 2>/dev/null | base64 -d)" || true
  [ -n "${manifest}" ] || {
    echo "could not read edge-client's Cargo.toml at ${sha}" >&2
    return 1
  }
  EDGLI_MANIFEST="${manifest}" python3 - "${crate}/Cargo.toml" "${sha}" <<'PY' || return 1
import os, re, sys

path, rev = sys.argv[1], sys.argv[2]
src = open(path).read()

# The committed manifest pins edgli by BRANCH, so this replaces whichever key the stanza carries.
stanza = re.search(r'^edgli\s*=\s*\{.*?\}', src, re.S | re.M)
if not stanza:
    sys.exit(f"pin_edgli: no `edgli = {{ ... }}` dependency stanza in {path}")

pinned, n = re.subn(r'\b(?:branch|rev|tag)\s*=\s*"[^"]*"', f'rev = "{rev}"',
                    stanza.group(0), count=1)
if n == 0:
    sys.exit(f"pin_edgli: the edgli stanza in {path} carries no branch/rev/tag to pin")

src = src[: stanza.start()] + pinned + src[stanza.end() :]
print(f"  edgli pinned: {pinned.splitlines()[0]}")

# The direct `hopr-lib` / `hopr-strategy` MUST name what edgli resolves, else the lock carries two
# copies and metrics are registered by one and incremented by the other.
KEY = r'\b(?:branch|rev|tag)\s*=\s*"[^"]*"'
# hopr-strategy is a released version on edge-client's main. A PR that needs an unreleased one
# names its git source instead, so the whole source is mirrored, whichever form it has.
SOURCE = r'\b(?:version|git|branch|rev|tag)\s*=\s*"[^"]*"'
for dep, keypat in (("hopr-lib", KEY), ("hopr-strategy", SOURCE)):
    stanza_re = r'^' + dep + r'\s*=\s*\{.*?\}'
    ours = re.search(stanza_re, src, re.S | re.M)
    if not ours:
        sys.exit(f"pin_edgli: no `{dep}` stanza in {path} to mirror onto")
    theirs = re.search(stanza_re, os.environ['EDGLI_MANIFEST'], re.S | re.M)
    if not theirs:
        sys.exit(f"pin_edgli: edge-client's manifest has no `{dep}` stanza to mirror")
    keys = re.findall(keypat, theirs.group(0))
    if not keys:
        sys.exit(f"pin_edgli: edge-client pins {dep} without a key this can mirror")
    key = ", ".join(keys)
    # Our first key takes all of theirs, our other source keys go.
    mirrored, n = re.subn(keypat, key, ours.group(0), count=1)
    if n == 0:
        sys.exit(f"pin_edgli: our `{dep}` stanza carries no key to mirror onto")
    head, tail = mirrored.split(key, 1)
    mirrored = head + key + re.sub(r',\s*' + keypat, '', tail)
    src = src[: ours.start()] + mirrored + src[ours.end() :]
    print(f"  {dep} mirrored from edge-client: {key}")

# Older edge-client revisions (such as COMPAT=old-edge from gnosis_vpn-client releases) predate
# the `tile-pipeline` feature. Disable the default feature and clear its forwarding target while
# keeping the feature name declared so rustc `--check-cfg` stays warning-free.
try:
    import tomllib
    has_tile_pipeline = "tile-pipeline" in tomllib.loads(os.environ['EDGLI_MANIFEST']).get("features", {})
except ImportError:
    features_sec = re.search(r'(?ms)^\[features\]\s*(.*?)(?:^\[|\Z)', os.environ['EDGLI_MANIFEST'])
    has_tile_pipeline = bool(features_sec and re.search(r'(?m)^tile-pipeline\s*=', features_sec.group(1)))

def update_default(match):
    items = [t.strip() for t in match.group(2).split(",") if t.strip() and t.strip() != '"tile-pipeline"']
    if has_tile_pipeline:
        items.append('"tile-pipeline"')
    return match.group(1) + ", ".join(items) + match.group(3)

src, n_def = re.subn(
    r'^(default\s*=\s*\[)([^\]]*)(\])',
    update_default,
    src,
    count=1,
    flags=re.M,
)
feat_target = '["edgli/tile-pipeline"]' if has_tile_pipeline else "[]"
src, n_feat = re.subn(
    r'^tile-pipeline\s*=\s*\[[^\]]*\]',
    f'tile-pipeline = {feat_target}',
    src,
    count=1,
    flags=re.M,
)
if n_def == 0 or n_feat == 0:
    sys.exit(f"pin_edgli: expected default and tile-pipeline entries under [features] in {path}")
if not has_tile_pipeline:
    print("  tile-pipeline disabled (absent from pinned edge-client manifest)")

open(path, 'w').write(src)
PY
  EDGLI_HOPRLIB_REV="$(locked_hoprlib_rev edge-client "${sha}")" || true
  [ -n "${EDGLI_HOPRLIB_REV}" ] || {
    echo "could not read edge-client's locked hopr-lib rev at ${sha}" >&2
    return 1
  }
  echo "  hopr-lib pinned to edge-client's lock: ${EDGLI_HOPRLIB_REV}"
  (cd "${crate}" &&
    cargo update -p edgli &&
    cargo update -p hopr-lib --precise "${EDGLI_HOPRLIB_REV}") || return 1

  # Two copies is invisible at runtime: readings come back all-zero rather than erroring.
  local dep n
  for dep in hopr-lib hopr-strategy; do
    n="$(grep -c "^name = \"${dep}\"$" "${crate}/Cargo.lock" || true)"
    if [ "${n}" -gt 1 ]; then
      echo "error: ${n} copies of ${dep} in the lock after pinning — the direct dep and" >&2
      echo "edge-client's do not name the same source. Reconcile them before running." >&2
      grep -n -A2 "^name = \"${dep}\"$" "${crate}/Cargo.lock" >&2
      return 1
    fi
  done
}

# Runs a command, then restores the committed manifest and lock that `pin_edgli` rewrites in place.
# A subshell, so its traps never replace the caller's.
with_restored_manifest() (
  crate="${LIB_ROOT}/integration" backup="$(mktemp -d)"
  cp "${crate}/Cargo.toml" "${crate}/Cargo.lock" "${backup}/"
  # shellcheck disable=SC2329  # invoked indirectly via the trap below
  restore() {
    cp "${backup}/Cargo.toml" "${backup}/Cargo.lock" "${crate}/"
    rm -rf "${backup}"
  }
  # A handler does not end the shell, hence the explicit exit.
  trap restore EXIT
  trap 'exit 143' HUP INT TERM
  "$@"
)

# The PR checks' entry point: the edgli run.sh would test, without building anything.
pin_deps() {
  local sha
  companion_refs || return 1
  EDGLI_REF="${EDGLI_REF:-main}"
  sha="$(resolve_sha hoprnet/edge-client "${EDGLI_REF}")"
  [ -n "${sha}" ] || {
    echo "could not resolve edge-client ref '${EDGLI_REF}'" >&2
    return 1
  }
  pin_edgli "${sha}"
}

# The PR checks' entry point for the `old-edge` leg: the suites it runs (`run_tier`'s pr tier without
# `dead_last_hop`) must build against the edgli the latest gnosis_vpn-client release ships.
check_shipped_edgli() {
  local tag sha
  read -r tag sha < <(shipped_edgli_rev) || {
    echo "could not read the edgli rev of the latest gnosis_vpn-client release" >&2
    return 1
  }
  echo "gnosis_vpn-client ${tag} ships edge-client ${sha}"
  pin_edgli "${sha}" || return 1
  cargo check --manifest-path "${LIB_ROOT}/integration/Cargo.toml" \
    --test integration --test wireguard --test pix --test pix_shapes || {
    echo "::error::the tests no longer build against edge-client ${sha:0:8}, which gnosis_vpn-client ${tag} ships. Bridge the change in integration/src/edge_api.rs (docs/test-matrix.md, Cross-version legs)." >&2
    return 1
  }
}

# Bring up a docker-free local HOPR chain: anvil, the contract deploy, then bloklid
# serving GraphQL. Blocks until killed. Run it backgrounded via chain_start.
chain_up() {
  local anvil="${ANVIL_BIN:-${LIB_ROOT}/result-foundry/bin/anvil}"
  local bloklid="${BLOKLID_BIN:-${LIB_ROOT}/result-bloklid/bin/bloklid}"
  local deployer="${DEPLOYER_BIN:-${LIB_ROOT}/result-bloklid/bin/blokli-contract-deployer}"
  local dir="${CHAIN_DATA_DIR:-${IT_TMP_ROOT:-/tmp}/hopr-chain}"
  local anvil_port="${ANVIL_PORT:-8545}"
  local api_port="${BLOKLI_API_PORT:-8080}"
  local rpc_url="http://127.0.0.1:${anvil_port}"
  local config="${dir}/bloklid-config.toml"

  local bin
  for bin in "${anvil}" "${bloklid}" "${deployer}"; do
    [ -x "${bin}" ] || {
      echo "chain_up: missing binary '${bin}'" >&2
      return 1
    }
  done

  rm -rf "${dir}"
  mkdir -p "${dir}"

  local anvil_pid="" bloklid_pid=""
  # Both children are killed here. The old chain-up.sh `exec`d bloklid, which replaced the
  # shell and its trap, so anvil was orphaned on every teardown and the callers' `pkill -f
  # anvil` was doing the actual work.
  # shellcheck disable=SC2329  # invoked indirectly via the trap below
  chain_up_cleanup() {
    [ -n "${bloklid_pid}" ] && kill "${bloklid_pid}" 2>/dev/null || true
    [ -n "${anvil_pid}" ] && kill "${anvil_pid}" 2>/dev/null || true
  }
  trap chain_up_cleanup EXIT INT TERM

  # anvil to a file, not the console. At --block-time 1 it narrates every block and every RPC
  # call: 4354 of 6973 lines in a two-scenario run came from anvil alone.
  echo "chain_up: starting anvil on ${rpc_url} (log: ${dir}/anvil.log)"
  "${anvil}" --host 127.0.0.1 --port "${anvil_port}" --block-time 1 --mixed-mining --accounts 10 --balance 10000 \
    >"${dir}/anvil.log" 2>&1 &
  anvil_pid=$!

  for _ in $(seq 1 60); do
    curl -sf -X POST "${rpc_url}" -H 'content-type: application/json' \
      --data '{"jsonrpc":"2.0","method":"eth_blockNumber","params":[],"id":1}' >/dev/null && break
    sleep 0.5
  done

  echo "chain_up: deploying HOPR contracts"
  if ! "${deployer}" --rpc-url "${rpc_url}" --output "${dir}/contracts-deploy.toml" \
    >"${dir}/deployer.log" 2>&1; then
    echo "chain_up: contract deployment failed — last 40 lines:" >&2
    tail -40 "${dir}/deployer.log" >&2
    return 1
  fi

  cat >"${config}" <<EOF
data_directory = "${dir}"
network = "anvil-localhost"
rpc_url = "${rpc_url}"
max_rpc_requests_per_sec = 0

[database]
type = "sqlite"
index_path = "${dir}/bloklid-index.db"
logs_path = "${dir}/bloklid-logs.db"
max_connections = 10

[indexer]
fast_sync = false
enable_logs_snapshot = false

[indexer.subscription]
event_bus_capacity = 100
shutdown_signal_capacity = 10

[api]
bind_address = "0.0.0.0:${api_port}"
enabled = true
playground_enabled = true

[api.health]
max_indexer_lag = 10
timeout = "5s"
readiness_check_interval = "5s"
EOF
  cat "${dir}/contracts-deploy.toml" >>"${config}"
  rm -f "${dir}/contracts-deploy.toml"

  # bloklid also to a file: its indexer logs every block it ingests. Readiness is polled over
  # GraphQL (chain_start), never parsed out of this.
  echo "chain_up: starting bloklid on 0.0.0.0:${api_port} (log: ${dir}/bloklid.log, Ctrl-C to stop)"
  "${bloklid}" -c "${config}" >"${dir}/bloklid.log" 2>&1 &
  bloklid_pid=$!
  wait "${bloklid_pid}"
}

# Tails of the chain logs, at the moment they are worth reading. chain_up keeps them in files,
# so a startup failure is otherwise a bare "chain died" with no cause.
chain_logs() {
  local dir="${CHAIN_DATA_DIR:-${IT_TMP_ROOT:-/tmp}/hopr-chain}" f
  for f in bloklid.log anvil.log deployer.log; do
    [ -s "${dir}/${f}" ] || continue
    echo "── last 40 lines of ${dir}/${f} ──" >&2
    tail -40 "${dir}/${f}" >&2
  done
}

CHAIN_PID=""
chain_start() {
  local api_port="${BLOKLI_API_PORT:-8080}"
  bash "${LIB_ROOT}/scripts/integration/lib.sh" chain_up &
  CHAIN_PID=$!
  for _ in $(seq 1 60); do
    curl -sf -X POST "http://localhost:${api_port}/graphql" \
      -H 'content-type: application/json' --data '{"query":"{__typename}"}' >/dev/null 2>&1 && return 0
    kill -0 "${CHAIN_PID}" 2>/dev/null || {
      echo "chain died during startup" >&2
      chain_logs
      return 1
    }
    sleep 2
  done
  echo "chain did not become ready in time" >&2
  chain_logs
  return 1
}

# Every line is `|| true`: a caller runs under `set -e`, and killing an already-dead chain or
# pkill matching nothing is the normal case, not a failure.
chain_stop() {
  [ -n "${CHAIN_PID}" ] && kill "${CHAIN_PID}" 2>/dev/null || true
  # Safety net for a chain whose wrapper died without running its trap. Scoped to this
  # checkout's binaries: another job on the same host runs the same ones from its own.
  pkill -f "$(ere_escape "${LIB_ROOT}/result-bloklid/bin/bloklid")" 2>/dev/null || true
  pkill -f "$(ere_escape "${LIB_ROOT}/result-foundry/bin/anvil")" 2>/dev/null || true
  wait "${CHAIN_PID}" 2>/dev/null || true
  CHAIN_PID=""
}

# `pkill -f`/`pgrep -f` read an ERE, so a `+`, `(` or `[` in a path would either stop the
# pattern matching or make pgrep error.
ere_escape() {
  printf '%s' "$1" | sed 's/[][\.^$*+?(){}|]/\\&/g'
}

# The cargo test process tears its own cluster down, but localcluster's SIGINT→hoprd reaping is
# async and can lag. Stray nodes steal CPU from the next scenario — on the crypto-heavy 1-hop
# path that alone tanks arrival — so force-reap and let the machine idle first.
#
# Matched against the full binary paths rather than names: `just pix` points them at a cargo
# target dir, and another job on the same host runs the same binaries from its own checkout.
reap_nodes() {
  local bin_re lc_re
  bin_re="$(ere_escape "${HOPRD_BIN:-result-hoprd/bin/hoprd}")"
  lc_re="$(ere_escape "${HOPRD_LOCALCLUSTER_BIN:-hoprd-localcluster}")"
  pkill -f "${lc_re}" 2>/dev/null || true
  pkill -f "${bin_re}" 2>/dev/null || true
  for _ in $(seq 1 30); do
    pgrep -f "${bin_re}|${lc_re}" >/dev/null 2>&1 || break
    sleep 1
  done
  sleep 5
}

# Start a standalone cluster against an already-running chain; sets CLUSTER_PID.
CLUSTER_PID=""
cluster_up() {
  local data_dir="${1:?usage: cluster_up <data-dir>}"
  # --api-host must match what the Rust readiness poll uses (API_HOST in cluster.rs): the
  # default "localhost" binds [::1], which 127.0.0.1 never reaches.
  "${HOPRD_LOCALCLUSTER_BIN}" \
    --size "${HOPRD_CLUSTER_SIZE:-3}" --extra-identities 1 \
    --api-host 127.0.0.1 \
    --api-port-base "${HOPRD_API_PORT_BASE:-13000}" --p2p-port-base "${HOPRD_P2P_PORT_BASE:-19000}" \
    --api-token test-token-localcluster \
    --hoprd-bin "${HOPRD_BIN}" \
    --chain-url "${HOPRD_CHAIN_URL}" \
    --data-dir "${data_dir}" &
  CLUSTER_PID=$!
}

cluster_wait() {
  local data_dir="${1:?usage: cluster_wait <data-dir> [tries]}" tries="${2:-120}"
  for _ in $(seq 1 "${tries}"); do
    kill -0 "${CLUSTER_PID}" 2>/dev/null || {
      echo "localcluster exited before becoming ready" >&2
      return 1
    }
    [ "$("${HOPRD_LOCALCLUSTER_BIN}" status --data-dir "${data_dir}" 2>/dev/null | jq -r '.state' 2>/dev/null)" = running ] && return 0
    sleep 5
  done
  echo "localcluster did not reach 'running' in time" >&2
  return 1
}

# The one cargo invocation. Skips the dev-shell wrap when already inside one — `just ci` and CI
# both enter it before calling the runner, which used to open a second shell per scenario.
# Extra args after the target are libtest filters; SKIP_SCENARIOS names tests to hold out.
# The test binary builds in release unless TEST_PROFILE=debug: in debug, return_path at three hops
# pins the test process at ~1800 % CPU and the in-process PIX Entry starves and over-fills.
# `list_scenarios` takes the same profile, so listing and running share one binary.
cargo_it() {
  local target="${1:?usage: cargo_it <test-target> [filter...]}"
  shift
  local -a wrap=()
  [ -z "${IN_NIX_SHELL:-}" ] && [ "${HOPRNET_SHELL:-}" != none ] &&
    wrap=(nix develop "${HOPRNET_SHELL:-github:hoprnet/hoprnet}" -c)
  local -a test_args cargo_features profile=() skips=()
  [ "${TEST_PROFILE:-release}" = release ] && profile=(--release)
  read -r -a test_args <<<"${TEST_ARGS:-}"
  read -r -a cargo_features <<<"${CARGO_FEATURES:-}"
  local held
  for held in ${SKIP_SCENARIOS:-}; do skips+=(--skip "${held}"); done
  # Bash 3.2 (macOS /bin/bash) treats empty arrays as unset under `set -u`.
  ${wrap[@]+"${wrap[@]}"} cargo test --manifest-path "${LIB_ROOT}/integration/Cargo.toml" \
    ${profile[@]+"${profile[@]}"} ${cargo_features[@]+"${cargo_features[@]}"} --test "${target}" "$@" \
    --no-fail-fast -- --include-ignored --test-threads=1 ${skips[@]+"${skips[@]}"} ${test_args[@]+"${test_args[@]}"}
}

# Runs TIER's suites on the chain the caller started, then prints the summary; non-zero if any
# suite failed. Suites do not short-circuit, so a red run reports everything broken. Tiered
# (#65, docs/test-matrix.md): `pr` gates merges on the happy paths, `nightly` runs the rest.
# PIX_BIN, a hoprd with the deposit pool, enables the PIX suites.
# `rotsee` needs a funded Gnosis identity and `profiling` emits traces, so neither is a suite here.
run_tier() {
  local suite_rc=0 nodes_bin="${HOPRD_BIN}" mixed tcp scenarios scenario held_out lab
  export CHAIN_SHARED=1
  IT_RESULTS="$(mktemp)" IT_STEP_LOG="$(mktemp)"
  export IT_RESULTS IT_STEP_LOG
  # A step timeout kills this shell before print_summary; the workflow renders these files instead.
  [ -z "${GITHUB_ENV:-}" ] ||
    printf 'IT_RESULTS=%s\nIT_STEP_LOG=%s\nIT_STARTED=%s\n' "${IT_RESULTS}" "${IT_STEP_LOG}" "$(date +%s)" >>"${GITHUB_ENV}"

  in_tier() { [ "${TIER}" = "$1" ]; }
  # The nightly runs as two shards on two runners, ~90 and ~120 min: a = exit_origination,
  # wireguard, pix_relay_loss; b = pix_shapes, return_path, pix_resume. No SHARD runs both.
  in_shard() { [ -z "${SHARD:-}" ] || [ "${SHARD}" = "$1" ]; }
  run_suite() { # target, then any scenarios to HOLD OUT of it
    local target="$1"
    shift
    echo "═══════ suite: ${target} ═══════"
    if ! TEST_TARGETS="${target}" SCENARIOS="${SCENARIOS:-}" SCENARIOS_EXCEPT="$*" \
      bash "${LIB_ROOT}/scripts/integration/run-binchain.sh"; then
      echo "suite ${target} FAILED" >&2
      suite_rc=1
    fi
  }

  echo "running integration tests (binary chain, tier ${TIER}) ..."
  in_tier pr && run_suite integration
  # Tests the entry's probing, which an old edgli runs on its own defaults: a cross leg red here
  # would name a missing fix, not a wire break.
  in_tier pr && [ "${COMPAT:-same}" = same ] && run_suite dead_last_hop
  in_tier nightly && in_shard a && run_suite exit_origination
  # gnosis_vpn-testenv's diagnostic tests on the client's session (#49). Short TCP transfers gate PRs.
  tcp=short_tcp_transfers_should_keep_their_rate_and_latency
  in_tier pr && SCENARIOS="${tcp}" run_suite wireguard
  in_tier nightly && in_shard a && run_suite wireguard "${tcp}"

  if [ -n "${PIX_BIN:-}" ]; then
    HOPRD_BIN="${PIX_BIN}"
    in_tier pr && run_suite pix
    # `pix_shapes` also needs a localcluster that takes `--pix-config`: the bare `--enable-pix` is
    # a 32-packet demo cycle no traffic shape fits inside, so it is probed rather than assumed.
    if pix_check_localcluster "${HOPRD_LOCALCLUSTER_BIN}" 2>/dev/null; then
      # The mixed shape also proves the production geometry completes a cycle, so it gates PRs.
      mixed=a_mixed_session_sustains_its_cycles
      in_tier pr && SCENARIOS="${mixed}" run_suite pix_shapes
      in_tier nightly && in_shard b && run_suite pix_shapes "${mixed}"
      # Each scenario kills a cluster node, so one cluster each, like return_path.
      if in_tier nightly && in_shard a; then
        for scenario in $(list_scenarios pix_relay_loss); do
          SCENARIOS="${scenario}" run_suite pix_relay_loss
        done
      fi
      if in_tier nightly && in_shard b; then
        # Needs a localcluster that takes `resume_window` (hoprd#293).
        if pix_check_resume_window "${HOPRD_LOCALCLUSTER_BIN}"; then
          for scenario in $(list_scenarios pix_resume); do
            SCENARIOS="${scenario}" run_suite pix_resume
          done
        else
          echo "::error::${HOPRD_LOCALCLUSTER_BIN} has no resume_window (hoprd#293), so pix_resume cannot run." >&2
          suite_rc=1
        fi
      fi
    else
      echo "::error::${HOPRD_LOCALCLUSTER_BIN} has no --pix-config, so the pix_shapes suite cannot" >&2
      echo "state its geometry. Use a newer hoprd ref." >&2
      suite_rc=1
    fi
    HOPRD_BIN="${nodes_bin}"
  fi

  # `return_path` last and on a fresh chain: its clusters leave nodes channelled but offline, and
  # the scenarios kill nodes or cut links, so one cluster each. The tempering finding is held out:
  # its busiest/least-busy ratio follows the run's live scores (1.27 to 4.47 over 40 runs against a
  # bound of 3.0), so a red says nothing.
  if in_tier nightly && in_shard b; then
    chain_stop
    chain_start
    scenarios="$(list_scenarios return_path)"
    held_out="return_paths_should_track_the_tempered_score"
    # Last: it closes the exit's channels, and every later cluster's frozen identities would find
    # them pending-to-close and time out opening their full mesh (nightly of 2026-11-27).
    lab=a_one_hop_session_should_hold_steady_once_its_dead_return_relayer_is_on_probation
    for scenario in ${scenarios}; do
      case " ${held_out} ${lab} " in *" ${scenario} "*) continue ;; esac
      SCENARIOS="${scenario}" run_suite return_path
    done
    case " ${scenarios} " in
    *" ${lab} "*) SCENARIOS="${lab}" run_suite return_path ;;
    *)
      echo "::error::return_path has no '${lab}' to run last; was it renamed?" >&2
      suite_rc=1
      ;;
    esac
  fi

  print_summary
  return "${suite_rc}"
}

# Appends `target<TAB>test<TAB>ok|FAILED<TAB>error` to IT_RESULTS from one cargo run's output. With
# one test thread libtest prints `test NAME ... `, then the test's own output, then `ok`/`FAILED`
# (on the same line only when the test printed nothing). The error is the test's `Error:` line or
# panic message, inline under --nocapture or in the `---- NAME stdout ----` block otherwise.
record_results() { # target, captured output, cargo rc
  local target="$1" out="$2" rc="$3" before
  [ -n "${IT_RESULTS:-}" ] || return 0
  before="$(wc -l <"${IT_RESULTS}")"
  awk -v target="${target}" '
    {
      line = $0
      if (match(line, /^test [^ ]+ \.\.\. /)) {
        split(line, f, " "); cur = f[2]; line = substr(line, RLENGTH + 1)
      }
      if (line == "ok" || line == "FAILED") {
        if (cur != "" && !(cur in status)) { order[++n] = cur; status[cur] = line }
        if (!(cur in err) && pending != "") err[cur] = pending
        pending = ""
        next
      }
      if (match(line, /^---- [^ ]+ stdout ----$/)) { split(line, f, " "); cur = f[2]; failures = 1; next }
      msg = ""
      if ((i = index(line, "Error: ")) > 0) msg = substr(line, i + 7)
      else if (index(line, "panicked at") > 0 && (getline nxt) > 0) msg = nxt
      # Printed before its `test NAME` line when stdout and stderr reach the log separately.
      if (msg == "") next
      if (failures || (cur != "" && !(cur in status))) err[cur] = msg
      else pending = msg
    }
    END {
      for (i = 1; i <= n; i++) {
        t = order[i]
        printf "%s\t%s\t%s\t%s\n", target, t, status[t], (status[t] == "FAILED" ? err[t] : "")
      }
    }
  ' "${out}" >>"${IT_RESULTS}"
  if [ "${rc}" != 0 ] && [ "$(wc -l <"${IT_RESULTS}")" = "${before}" ]; then
    printf '%s\t*\tFAILED\tno test ran (build or harness error)\n' "${target}" >>"${IT_RESULTS}"
  fi
}

# pytest-style end-of-run report from IT_RESULTS, naming the failing step from IT_STEP_LOG. Mirrored
# into the job summary, and its failures into IT_SUMMARY for the failure notification.
print_summary() {
  [ -s "${IT_RESULTS:-}" ] || return 0
  local report
  report="$(awk -F'\t' -v steps="${IT_STEP_LOG:-/dev/null}" -v secs="${IT_ELAPSED:-${SECONDS}}" '
    BEGIN {
      while ((getline l < steps) > 0) {
        split(l, s, "\t")
        if (s[3] == "failed") step[s[1]] = "step `" s[2] "`: " s[4]
      }
    }
    $3 == "ok" { print "PASSED " $1 "::" $2; p++; next }
    {
      print "FAILED " $1 "::" $2; f++
      why = ($2 in step) ? step[$2] : $4
      if (why != "") print "       " why
    }
    END { printf "%d passed, %d failed in %dm%02ds\n", p, f, secs / 60, secs % 60 }
  ' "${IT_RESULTS}")"
  printf '═══════ summary ═══════\n%s\n' "${report}"
  if [ -n "${GITHUB_STEP_SUMMARY:-}" ]; then
    local fence='```'
    printf '### Integration (%s)\n%s\n%s\n%s\n' "${TIER:-}" "${fence}" "${report}" "${fence}" >>"${GITHUB_STEP_SUMMARY}"
  fi
  if [ -n "${GITHUB_ENV:-}" ]; then
    {
      echo "IT_SUMMARY<<IT_SUMMARY_EOF"
      grep -vE '^PASSED ' <<<"${report}"
      echo "IT_SUMMARY_EOF"
    } >>"${GITHUB_ENV}"
  fi
}

# Ask the binary what it carries, so a new scenario runs the moment it is written.
list_scenarios() {
  local target="${1:?usage: list_scenarios <test-target>}"
  local -a wrap=() cargo_features profile=()
  [ -z "${IN_NIX_SHELL:-}" ] && [ "${HOPRNET_SHELL:-}" != none ] &&
    wrap=(nix develop "${HOPRNET_SHELL:-github:hoprnet/hoprnet}" -c)
  [ "${TEST_PROFILE:-release}" = release ] && profile=(--release)
  read -r -a cargo_features <<<"${CARGO_FEATURES:-}"
  ${wrap[@]+"${wrap[@]}"} cargo test --manifest-path "${LIB_ROOT}/integration/Cargo.toml" \
    ${profile[@]+"${profile[@]}"} ${cargo_features[@]+"${cargo_features[@]}"} --test "${target}" -- --list |
    sed -n 's/: test$//p' | tr '\n' ' '
}

# The deposit pool is a build-time choice, and a binary carrying the other one bootstraps
# normally and then simply never deposits — minutes into a run. `POOL` in hoprd::strategy is a
# &str compiled in for exactly this check.
pix_check_hoprd() {
  local bin="${1:?usage: pix_check_hoprd <hoprd>}"
  grep -qa 'non-anonymous-secp256k1' "${bin}" || {
    echo "${bin} was not built with the secp256k1 deposit pool. Rebuild it:" >&2
    echo "    cargo build --release -p hoprd --features strategy-pix-test" >&2
    return 1
  }
}

# A localcluster without --pix-config ignores the geometry and silently runs the demo one,
# which every shape assertion would then be measuring.
pix_check_localcluster() {
  local bin="${1:?usage: pix_check_localcluster <hoprd-localcluster>}"
  grep -qa 'pix-config' "${bin}" || {
    echo "${bin} has no --pix-config; HOPRD_SRC is behind the geometry seam." >&2
    return 1
  }
}

# `pix_resume` states the Exit's resume window through `--pix-config`, and localcluster's raw PIX
# settings are `deny_unknown_fields`: a localcluster that predates `resume_window` rejects the
# YAML at start-up. Probed up front so the failure names the cause instead of a cluster that never
# came up. `resume_window` is a serde field name, so it is compiled into the binary as a string.
# Only a hint: hopr-lib's own serde field of the same name can make this a false positive. The real
# guard is that localcluster's `RawPixSettings` is `deny_unknown_fields`, so a binary that does not
# know the key fails fast on the YAML.
pix_check_resume_window() {
  local bin="${1:?usage: pix_check_resume_window <hoprd-localcluster>}"
  grep -qa 'resume_window' "${bin}" || {
    echo "${bin} does not know \`resume_window\` in --pix-config; HOPRD_SRC is behind hoprd#293." >&2
    return 1
  }
}

# Build the PIX binaries from a hoprd checkout; the flake has no PIX output for darwin.
# Release rather than debug: debug builds distort the SSA cycle the scenarios rest on.
pix_build() {
  local src
  src="$(cd "${1:?usage: pix_build <hoprd-src>}" 2>/dev/null && pwd)" || {
    echo "HOPRD_SRC '${1}' is not a directory — point it at a hoprd checkout." >&2
    return 2
  }
  echo "building PIX-enabled hoprd + hoprd-localcluster from ${src}"
  (cd "${src}" && nix develop -c cargo build --release -p hoprd --features strategy-pix-test) || return 1
  (cd "${src}" && nix develop -c cargo build --release -p hoprd-localcluster) || return 1
  export HOPRD_BIN="${src}/target/release/hoprd"
  export HOPRD_LOCALCLUSTER_BIN="${src}/target/release/hoprd-localcluster"
}

# Build hoprd + hoprd-localcluster from a hoprd checkout with TRACE logs compiled in.
#
# hopr-lib turns on `tracing/release_max_level_debug`, which removes every TRACE call from a
# release build. That cap only applies while debug assertions are off, so this build turns them
# on (the same trick as `[profile.tracer]` in integration/Cargo.toml). Cargo reads profile
# settings from the environment, so hoprd needs no change for it.
#
# Debug assertions change the binary: `debug_assert!` checks run, and code under
# `cfg(debug_assertions)` is compiled in. LTO is also off and codegen units are up, to keep the
# build fast. These binaries are for reading logs, never a performance baseline.
#
# They go to `<hoprd>/target/trace/`, apart from a normal release build. The settings and the exact
# hopr-* dependency revisions are written next to them in `trace-build.txt`.
#
# Args: <hoprd-src> [expected-branch]. With an expected branch (the justfile's `hoprd_ref`),
# a checkout on another branch is reported, because the binaries would not match what CI builds.
trace_build() {
  local src expected_ref="${2:-}"
  src="$(cd "${1:?usage: trace_build <hoprd-src> [expected-branch]}" 2>/dev/null && pwd)" || {
    echo "HOPRD_SRC '${1}' is not a directory — point it at a hoprd checkout." >&2
    return 2
  }
  local target_dir="${src}/target/trace"
  local branch rev dirty=""
  branch="$(git -C "${src}" rev-parse --abbrev-ref HEAD 2>/dev/null)"
  rev="$(git -C "${src}" rev-parse HEAD 2>/dev/null)"
  git -C "${src}" diff --quiet HEAD 2>/dev/null || dirty="-dirty"
  # A detached checkout (e.g. a worktree of origin/main) has no branch name; it matches the
  # expected branch when it is at the tip of the remote one.
  [ "${branch}" = HEAD ] && branch="(detached)"
  if [ -n "${expected_ref}" ] && [ "${branch}" != "${expected_ref}" ] &&
    [ "${rev}" != "$(git -C "${src}" rev-parse --verify -q "origin/${expected_ref}" 2>/dev/null)" ]; then
    echo "note: ${src} is on '${branch}', not '${expected_ref}' (the expected hoprd branch)." >&2
  fi
  echo "building hoprd + hoprd-localcluster with TRACE logs from ${src} (${branch} ${rev:0:10}${dirty})"
  (
    cd "${src}" || exit 1
    export CARGO_PROFILE_RELEASE_DEBUG_ASSERTIONS=true \
      CARGO_PROFILE_RELEASE_LTO=false \
      CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16 \
      CARGO_TARGET_DIR="${target_dir}"
    # Same package and feature selection as the flake's binary-hoprd and
    # binary-hoprd-localcluster: default features, no PIX test strategy (see `just pix`).
    nix develop -c cargo build --release -p hoprd -p hoprd-api &&
      nix develop -c cargo build --release -p hoprd-localcluster
  ) || return 1
  export HOPRD_BIN="${target_dir}/release/hoprd"
  export HOPRD_LOCALCLUSTER_BIN="${target_dir}/release/hoprd-localcluster"
  export HOPRD_TRACE_BUILD_INFO="${target_dir}/release/trace-build.txt"
  {
    echo "hoprd_src=${src}"
    echo "hoprd_branch=${branch}"
    echo "hoprd_rev=${rev}${dirty}"
    echo "profile=release debug-assertions=true lto=false codegen-units=16"
    # The dev shell prints a banner first; keep only rustc's own line.
    echo "rustc=$(cd "${src}" && nix develop -c rustc --version 2>/dev/null | grep '^rustc ' | tail -1)"
    echo "cargo_lock_sha256=$({ sha256sum "${src}/Cargo.lock" || shasum -a 256 "${src}/Cargo.lock"; } 2>/dev/null | cut -d' ' -f1)"
    echo "# hopr-* crates in Cargo.lock: name version source"
    awk '/^name = "hopr-/ { n = $3; getline; v = $3; getline; s = ($1 == "source") ? $3 : "(workspace)"; gsub(/"/, "", n); gsub(/"/, "", v); gsub(/"/, "", s); print n, v, s }' \
      "${src}/Cargo.lock"
  } >"${HOPRD_TRACE_BUILD_INFO}"
  echo "build settings and dependency revisions: ${HOPRD_TRACE_BUILD_INFO}"
}

# Says so when a run asked for TRACE logs but a binary was built without them. tracing prints
# "the static max level is `debug`" at start-up in that case, and otherwise nothing changes.
# With a marker file, only logs written after it are checked, so older runs in the same
# folder do not count.
warn_if_trace_capped() {
  local dir="${1:?usage: warn_if_trace_capped <log-dir> [marker-file]}" marker="${2:-}"
  local -a newer=()
  [ -n "${marker}" ] && newer=(-newer "${marker}")
  find "${dir}" -name '*.log' ${newer[@]+"${newer[@]}"} -exec grep -qs 'the static max level is' {} \; -print |
    grep -q . || return 0
  echo "note: RUST_LOG asks for TRACE, but some binaries were built without TRACE logs." >&2
  echo "      Run \`just integration-trace\` to build hoprd with TRACE logs." >&2
}

# What "the state" is, in one place. Was four divergent lists. Under IT_TMP_ROOT, which CI sets
# per runner, so a job never deletes the live state of another job on the same host.
clean_tmp() {
  local root="${IT_TMP_ROOT:-/tmp}"
  rm -rf "${root}/hopr-chain" "${root}/hopr-nodes" "${root}/hopr-it" "${root}"/hoprd-it-* 2>/dev/null || true
  find "${root}" -maxdepth 3 -type d -name 'hoprd-it-*' -exec rm -rf {} + 2>/dev/null || true
}

# Called as a script rather than sourced: dispatch to the named function. An `if` rather than
# `[ ... ] && ...`, whose false branch would make `source` return non-zero and abort a caller
# running under `set -e`.
if [ "${BASH_SOURCE[0]}" = "$0" ]; then
  "$@"
fi
