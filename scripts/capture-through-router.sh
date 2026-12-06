#!/usr/bin/env bash
# Re-captures the wire shape the router hands its own upstream, from a real paired account, and diffs it
# against scripts/build-fixtures.py --check --through-router, in one command.
#
# Usage: PHOEBIS_CAPTURE_OAUTH_KEY=<router key> PHOEBIS_CAPTURE_API_KEY=<router key> \
#        PHOEBIS_ADMIN_SECRET=<secret> [PHOEBIS_CAPTURE_BASELINE=<dir>] \
#        scripts/capture-through-router.sh <path-to-claude-binary> <output-dir> <config.yaml>
#
# Mirrors scripts/capture-baseline.sh: the same credential refusal, the same `unshare -rnm` re-exec through
# scripts/capture/lib.sh's enter_capture_namespace (so this capture instance can neither reach the real internet
# nor have a name looked up off the host, even if the interception below were bypassed), and the same five client
# runs under the same cfg names. It differs in these ways:
#
# - PHOEBIS_CAPTURE_OAUTH_KEY must name a router key whose pool holds exactly one paired oauth account, and
#   PHOEBIS_CAPTURE_API_KEY a key whose pool holds one api_key account toward api.anthropic.com. Both are router
#   keys minted through the admin API ahead of time, never Anthropic credentials, and both are required.
# - PHOEBIS_CAPTURE_BASELINE, if set, names a native capture directory (a fresh scripts/capture-baseline.sh run on
#   the same host and the same day) to grade the router's capture against; --check without --baseline grades
#   against the committed fixtures, which carry a different date in the client's own system reminder.
# - The router's own service must be stopped before this runs: the capture instance opens the same store (storage.path
#   in <config.yaml>), and the store's lock file refuses a second process with
#   `the data directory is locked by another process`. The lock keeps a second router off the work that the service does
#   on that store: the cache warming's probes for the restored recipes, the refresh attempts on the accounts and the
#   writes of the session engine's saved state, among other work. The capture instance does that work on the
#   deployment's registry and ledger while it runs: its runs land in that ledger as requests answered with 400, and the
#   receiver writes the body of a restored recipe's probe that comes due beside the capture's own bodies. Run this as
#   the store's owner, with the four variables exported in the calling shell:
#     sudo -u phoebis \
#       --preserve-env=PHOEBIS_ADMIN_SECRET,PHOEBIS_CAPTURE_API_KEY,PHOEBIS_CAPTURE_BASELINE,PHOEBIS_CAPTURE_OAUTH_KEY \
#       scripts/capture-through-router.sh <binary> <output-dir> <config.yaml>
#   A value behind `env` or on an argument list is readable by each local user for the length of the run, and sudo
#   drops each variable that the list leaves out. The baseline's name leaves the list where the run names none.
# - Each run mounts a private tmpfs over the client state root (/tmp/cc-capture), the path that
#   scripts/capture-baseline.sh's header pins, so the fixture bodies keep that path (and its cfg-<name> children) in
#   the system prompt, and no run reads another run's files or a file that another user placed there. A capture rooted
#   anywhere else fails --check on every body as drift no mask touches. The capture refuses a root that is a symlink or
#   that belongs to a user other than the caller or, under sudo, the invoking user, since the owner of that entry can
#   move it behind the mount.
# - Every connection the router makes toward api.anthropic.com is redirected, inside this network namespace, to
#   a throwaway TLS receiver on loopback: scripts/capture/rewrite_config.py writes $OUT/config.yaml from the
#   given <config.yaml>, moving the admin, proxy, and metrics listeners to loopback ports this capture owns and
#   pointing upstream.resolve_override and upstream.extra_ca_pem at the receiver and its CA. The `features` section
#   leaves, so the capture instance binds no feature listener. The router authenticates with the real paired
#   account's stored credential, but that credential never leaves loopback, and scripts/capture/tls_raw.py redacts
#   it before it ever reaches disk.
# - The receiver's throwaway leaf carries only DNS:api.anthropic.com, and the OAuth token endpoint lives on a
#   different host (crates/oauth/src/exchange.rs's `ControlKind::host`), so a token refresh the router attempts
#   mid-run fails at the TLS handshake rather than reaching the receiver at all. This is deliberate, not a gap:
#   pair the account (or otherwise ensure its stored token has plenty of life left) immediately before a run, or
#   the whole capture fails wherever the refresh would have landed.
# - The CONNECT run capture-baseline.sh's step 6 performs has nothing to record here: the router answers
#   HEAD /api/hello itself rather than forwarding it, and the router's own ClientHello toward its upstream is
#   graded by crates/transport/tests/client_hello.rs, not by this capture.
#
# The script ends by running `python3 -I scripts/build-fixtures.py --check --through-router` (plus --baseline, when
# PHOEBIS_CAPTURE_BASELINE is set) against $OUT, and exits with its status; that check re-signs every captured body
# through `cargo run -p phoebis-cch --example resign` unless --skip-hash-check is added by hand, so cargo must be on
# this host, or the check must be finished by hand elsewhere.

set -euo pipefail

DUMMY_API_KEY="sk-ant-api03-capture-dummy"
DUMMY_OAUTH_TOKEN="sk-ant-oat01-DUMMYOAUTH"

# A stray real Anthropic credential in the environment would otherwise be sent, in full, to a receiver that
# writes every header it is handed to disk (tls_raw.py's redaction covers the router's own forwarded requests,
# not this ambient check): reject the run instead of trusting a caller to have unset it.
if [[ -n "${ANTHROPIC_API_KEY:-}" && "${ANTHROPIC_API_KEY}" != "$DUMMY_API_KEY" ]]; then
  echo "capture-through-router.sh: refusing to run with a real ANTHROPIC_API_KEY set" >&2
  exit 1
fi
if [[ -n "${CLAUDE_CODE_OAUTH_TOKEN:-}" && "${CLAUDE_CODE_OAUTH_TOKEN}" != "$DUMMY_OAUTH_TOKEN" ]]; then
  echo "capture-through-router.sh: refusing to run with a real CLAUDE_CODE_OAUTH_TOKEN set" >&2
  exit 1
fi

if [[ -z "${PHOEBIS_CAPTURE_OAUTH_KEY:-}" || -z "${PHOEBIS_CAPTURE_API_KEY:-}" ]]; then
  echo "capture-through-router.sh: PHOEBIS_CAPTURE_OAUTH_KEY and PHOEBIS_CAPTURE_API_KEY must both be set" >&2
  exit 1
fi
if [[ -z "${PHOEBIS_ADMIN_SECRET:-}" ]]; then
  echo "capture-through-router.sh: PHOEBIS_ADMIN_SECRET must be set; the capture instance loads the same config" >&2
  exit 1
fi

if [[ $# -ne 3 ]]; then
  echo "usage: $0 <path-to-claude-binary> <output-dir> <config.yaml>" >&2
  exit 1
fi

SELF=$(realpath "${BASH_SOURCE[0]}")
CAPTURE_DIR="$(cd "$(dirname "$SELF")/capture" && pwd)"
ROOT="$(cd "$(dirname "$SELF")/.." && pwd)"
BINARY=$(realpath "$1")
OUT=$(realpath -m "$2")
CONFIG_IN=$(realpath "$3")
# Resolved before the cd at the end, so a relative PHOEBIS_CAPTURE_BASELINE still names the directory the caller meant.
BASELINE=
if [[ -n "${PHOEBIS_CAPTURE_BASELINE:-}" ]]; then
  BASELINE=$(realpath -m "$PHOEBIS_CAPTURE_BASELINE")
fi

if [[ ! -x "$BINARY" ]]; then
  echo "capture-through-router.sh: $BINARY is not an executable file" >&2
  exit 1
fi

PHOEBIS_BIN=$(command -v phoebis || echo /usr/local/bin/phoebis)
if [[ ! -x "$PHOEBIS_BIN" ]]; then
  echo "capture-through-router.sh: no phoebis binary on PATH or at /usr/local/bin/phoebis" >&2
  exit 1
fi

# The namespace and the output's refusal alone: the rest of lib.sh serves the native captures, and this script keeps
# its own.
PHOEBIS_CAPTURE_LIB_FUNCTIONS_ONLY=1 source "$CAPTURE_DIR/lib.sh"
refuse_output_under_state_root capture-through-router.sh "$OUT"
enter_capture_namespace capture-through-router.sh "$SELF" "$@"

# A test points PHOEBIS_CAPTURE_STATE at a throwaway tree. A real capture leaves it unset: the system prompt embeds
# the paths of the working and config directories, and the committed fixtures were captured under /tmp/cc-capture.
STATE=${PHOEBIS_CAPTURE_STATE:-/tmp/cc-capture}
CLIENT_CWD="$STATE/cwd"
TLS_PORT=48444
ROUTER_BASE="http://127.0.0.1:48317"
CLEAN_DURATION=400
SHORT_DURATION=120

RECEIVER_PID=
ROUTER_PID=

start_receiver() { # $1=output-dir $2=seconds
  local status=0
  python3 -I "$CAPTURE_DIR/tls_raw.py" "$TLS_PORT" "$1" "$2" "$OUT/ca/leaf.pem" "$OUT/ca/leaf.key" &
  RECEIVER_PID=$!
  sleep 1
  # The receiver serves the client runs that follow its start, so one gone after the one-second wait failed to start,
  # as on a port another loopback socket holds. The router's requests would then find no listener, and the capture
  # would go on with no recording.
  if ! kill -0 "$RECEIVER_PID" 2>/dev/null; then
    wait "$RECEIVER_PID" || status=$?
    RECEIVER_PID=
    echo "capture-through-router.sh: inference receiver exited $status" >&2
    exit 1
  fi
}

stop_receiver() {
  [[ -n "$RECEIVER_PID" ]] || return 0
  local status=0
  # SIGTERM flushes the receiver's JSON, so a run stopped early keeps whatever it already captured.
  kill "$RECEIVER_PID" 2>/dev/null || true
  # The receiver exits 0 on SIGTERM, so any other status is a receiver that failed: one that bound nothing behind the
  # start's read, or one that died in the run.
  wait "$RECEIVER_PID" 2>/dev/null || status=$?
  RECEIVER_PID=
  if [[ "$status" -ne 0 ]]; then
    echo "capture-through-router.sh: inference receiver exited $status" >&2
  fi
  return "$status"
}

stop_router() {
  [[ -n "$ROUTER_PID" ]] || return 0
  kill "$ROUTER_PID" 2>/dev/null || true
  wait "$ROUTER_PID" 2>/dev/null || true
  ROUTER_PID=
}

cleanup() {
  # The capture CA's keys have no use once the run is over, and they go once the receiver no longer presents the leaf.
  # Under set -e a non-zero return of the receiver's stop would skip the rest, and a stop that read a failure has
  # printed its receiver's line already.
  stop_receiver || true
  stop_router
  rm -f "$OUT/ca/ca.key" "$OUT/ca/leaf.key"
}
# Armed ahead of the keys' creation, so a run that stops at the signing or at the rewrite leaves neither key.
trap cleanup EXIT

mkdir -p "$OUT/ca" "$CLIENT_CWD"

openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -subj /CN=capture-ca \
  -addext basicConstraints=critical,CA:TRUE -addext keyUsage=critical,keyCertSign,cRLSign \
  -keyout "$OUT/ca/ca.key" -out "$OUT/ca/ca.pem" -days 1 >/dev/null 2>&1
openssl req -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -subj /CN=api.anthropic.com \
  -addext subjectAltName=DNS:api.anthropic.com -keyout "$OUT/ca/leaf.key" -out "$OUT/ca/leaf.csr" >/dev/null 2>&1
openssl x509 -req -CA "$OUT/ca/ca.pem" -CAkey "$OUT/ca/ca.key" -copy_extensions copy \
  -in "$OUT/ca/leaf.csr" -out "$OUT/ca/leaf.pem" -days 1 -CAcreateserial >/dev/null 2>&1

python3 -I "$CAPTURE_DIR/rewrite_config.py" "$CONFIG_IN" "$OUT/config.yaml" "$TLS_PORT" "$OUT/ca/ca.pem"

# admin.secret_env names the environment variable the config loader resolves; an empty or unset one makes
# phoebis exit at load, before it ever opens a socket, which the readiness poll below would otherwise misreport
# as "never answered" with no clue that the variable was the problem.
while read -r key var; do
  if [[ -z "${!var:-}" ]]; then
    echo "capture-through-router.sh: $OUT/config.yaml's $key names $var, which is unset or empty" >&2
    exit 1
  fi
done < <(grep -E '^\s*secret_env:' "$OUT/config.yaml" | sed -E 's/^\s*([a-z_]+):\s*(\S+)\s*$/\1 \2/')

# Exported inside the subshell rather than passed to `env`, so the secret never sits in a process's argv
# between the assignment and the exec.
(
  export PHOEBIS_ADMIN_SECRET="$PHOEBIS_ADMIN_SECRET"
  exec "$PHOEBIS_BIN" --config "$OUT/config.yaml"
) >"$OUT/phoebis.log" 2>&1 &
ROUTER_PID=$!

# The router loads its configuration and binds its three listeners before answering anything; HEAD /api/hello
# needs no credential, so it doubles as a readiness probe here. kill -0 tells a dead process from one still
# starting, so a config error reported after this loop's own last curl attempt is not read as a timeout. Bounded
# by wall clock, not by a fixed iteration count: curl's own --connect-timeout/--max-time already spend up to a
# second waiting, and adding a full second's sleep on top of that on every miss could run to twice this bound.
ready=0
deadline=$((SECONDS + 15))
while [[ "$SECONDS" -lt "$deadline" ]]; do
  if curl -fsS -o /dev/null --connect-timeout 1 --max-time 1 -I "$ROUTER_BASE/api/hello" 2>/dev/null; then
    ready=1
    break
  fi
  if ! kill -0 "$ROUTER_PID" 2>/dev/null; then
    break
  fi
  sleep 0.2
done
if [[ "$ready" -ne 1 ]]; then
  echo "capture-through-router.sh: phoebis never answered on $ROUTER_BASE; its log:" >&2
  tail -20 "$OUT/phoebis.log" >&2 || true
  exit 1
fi

RUN_COUNT=0
RUN_FAILURES=0

runcli() { # $1=label $2=config dir name $3=prompt; remaining args are VAR=value assignments for the client
  local name=$1 prompt=$3 status=0
  local cfg="$STATE/cfg-$2"
  shift 3
  rm -rf "$cfg"
  mkdir -p "$cfg"
  echo "=== $name ==="
  # The router answers 400 to every relayed run here (tls_raw.py's canned response), so the client is expected
  # to fail; capture the status explicitly (the `||` keeps `set -e` from aborting the whole script on that
  # failure). The client's credentials in "$@" are exported inside the subshell rather than passed to `env`,
  # so they never sit in a process's argv between the assignment and the exec.
  ( cd "$CLIENT_CWD" && (
      # Snapshot the two the client needs before the sweep: `compgen -e` lists PATH and HOME too, and under
      # `set -u` re-exporting them from the unset names would abort the subshell before the client starts.
      keep_path=$PATH keep_home=$HOME
      for var in $(compgen -e); do unset "$var"; done
      export PATH="$keep_path" HOME="$keep_home" CLAUDE_CONFIG_DIR="$cfg" \
        DISABLE_TELEMETRY=1 DISABLE_ERROR_REPORTING=1 DISABLE_AUTOUPDATER=1 \
        CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1 DISABLE_COST_WARNINGS=1
      # shellcheck disable=SC2163 # "$@" holds the caller's VAR=value assignments, not a literal name
      export "$@"
      exec timeout 45 "$BINARY" -p "$prompt" --model claude-sonnet-4-5
    ) 2>&1 | tail -3 ) || status=$?
  echo "run $name: client exited $status"
  RUN_COUNT=$((RUN_COUNT + 1))
  if [[ "$status" -ne 0 ]]; then
    RUN_FAILURES=$((RUN_FAILURES + 1))
  fi
  return 0
}

start_receiver "$OUT" "$CLEAN_DURATION"
runcli oauth co hi \
  ANTHROPIC_BASE_URL="$ROUTER_BASE" CLAUDE_CODE_OAUTH_TOKEN="$PHOEBIS_CAPTURE_OAUTH_KEY"
runcli oauth-first-party cof hi \
  ANTHROPIC_BASE_URL="$ROUTER_BASE" CLAUDE_CODE_OAUTH_TOKEN="$PHOEBIS_CAPTURE_OAUTH_KEY" \
  _CLAUDE_CODE_ASSUME_FIRST_PARTY_BASE_URL=1
runcli apikey ca hi \
  ANTHROPIC_BASE_URL="$ROUTER_BASE" ANTHROPIC_API_KEY="$PHOEBIS_CAPTURE_API_KEY"
runcli oauth-first-party-again cog hi \
  ANTHROPIC_BASE_URL="$ROUTER_BASE" CLAUDE_CODE_OAUTH_TOKEN="$PHOEBIS_CAPTURE_OAUTH_KEY" \
  _CLAUDE_CODE_ASSUME_FIRST_PARTY_BASE_URL=1
stop_receiver

# Its request is evidence only, so it is recorded into $OUT/gzip/ and its modes file moved to
# $OUT/gzip_modes.json, out of clean_modes.json, exactly as capture-baseline.sh keeps it out of the four
# fixture-bound runs there.
LONG=$(python3 -I -c "print('word '*1400)")
start_receiver "$OUT/gzip" "$SHORT_DURATION"
runcli gzip-forced gz "$LONG" \
  ANTHROPIC_BASE_URL="$ROUTER_BASE" CLAUDE_CODE_OAUTH_TOKEN="$PHOEBIS_CAPTURE_OAUTH_KEY" \
  CLAUDE_CODE_GZIP_REQUEST_BODIES=1
stop_receiver
mv "$OUT/gzip/clean_modes.json" "$OUT/gzip_modes.json"

echo "ran $RUN_COUNT runs, $RUN_FAILURES exited non-zero"
echo "capture written under $OUT: clean_modes.json, clean_body_<i>.json, gzip_modes.json"

# The builder's exec runs no exit trap, so the router's stop and the keys' removal come here.
cleanup
trap - EXIT
cd "$ROOT"
baseline_args=()
if [[ -n "$BASELINE" ]]; then
  baseline_args=(--baseline "$BASELINE")
fi
exec python3 -I scripts/build-fixtures.py --check --through-router "${baseline_args[@]}" "$OUT"
