# The preamble scripts/capture-baseline.sh, scripts/capture-control.sh, scripts/capture-count-tokens.sh and
# scripts/capture-feature-hellos.sh share, so one loopback-only namespace, one credential refusal, one set of client
# state directories, and one runcli serve every capture and a change to any of them cannot land in one script and not
# the others.
# scripts/capture-through-router.sh shares the state root with the client's working directory, the model of its client
# runs, the four compared runs, the dummy credentials with the refusal of a real one, the namespace, the refusal of an
# output below that root, and the start and the stop of its receiver alone: it keeps its own other checks and state.
#
# Sourced, never run on its own: it reads the sourcing script's own arguments and re-executes that script
# inside the namespace. A script that sets PHOEBIS_CAPTURE_LIB_FUNCTIONS_ONLY=1 for the source gets CAPTURE_MODEL,
# CAPTURE_PROMPT, CLIENT_CWD, DUMMY_API_KEY, DUMMY_OAUTH_TOKEN, RECEIVER_PID, STATE, compared_runs,
# enter_capture_namespace, refuse_output_under_state_root, refuse_real_credentials, start_receiver and stop_receiver
# alone, the file returning before its checks and the rest of its state. Such a script sets CAPTURE_DIR and SCRIPT_NAME
# itself, which start_receiver and stop_receiver read.
#
# What a sourcing script may read from here, since a shell file declares no interface of its own: BINARY,
# CAPTURE_DIR, CAPTURE_MODEL, CLEAN_DURATION, CLIENT_CWD, CLIENT_ENV, CONNECT_PORT, CONTROL_RECEIVER_PID,
# CONTROL_RECEIVER_PORT, DUMMY_API_KEY, DUMMY_OAUTH_TOKEN, HTTP_PORT, OUT, RECEIVER_PID, ROOT, RUN_COUNT, RUN_FAILURES,
# SCRIPT_NAME, SELF, SHORT_DURATION, STATE, and the functions client_env, compared_runs, enter_capture_namespace,
# refuse_output_under_state_root, refuse_real_credentials, runcli, start_control_receiver, start_receiver,
# stop_control_receiver, and stop_receiver.

# shellcheck shell=bash
# The sourcing scripts read the values defined here, as the header lists, so a lint of this file alone flags them.
# shellcheck disable=SC2034

# The state root holds the client's working and config directories. Its path is fixed, since the system prompt embeds
# the paths of those directories and the committed fixtures were captured under /tmp/cc-capture.
STATE=/tmp/cc-capture
CLIENT_CWD="$STATE/cwd"

DUMMY_API_KEY="sk-ant-api03-capture-dummy"
DUMMY_OAUTH_TOKEN="sk-ant-oat01-DUMMYOAUTH"

# CAPTURE_MODEL is the model of each client run that runcli here or in capture-through-router.sh starts, and
# CAPTURE_PROMPT the prompt of the four compared runs of capture-baseline.sh and capture-through-router.sh, so the two
# captures cannot differ in either. The model is the one of the main turns that the router relays, so a re-pin pins that
# model's thinking and effort shape. The version suffix samples the UTF-16 code units 4, 7 and 20 of the first user
# message's text (crates/relay/src/billing.rs), and this ASCII prompt holds three different letters there, so a capture
# shows which text a client samples.
CAPTURE_MODEL=claude-fable-5-2
CAPTURE_PROMPT="answer briefly with a single color name"

# The four runs whose bodies the fixture check compares, through the sourcing script's runcli, which
# capture-through-router.sh defines for itself. The committed fixtures were captured under these cfg names, so a rename
# changes the bodies.
compared_runs() { # $1=base URL $2=OAuth token $3=API key
  runcli oauth co "$CAPTURE_PROMPT" \
    ANTHROPIC_BASE_URL="$1" CLAUDE_CODE_OAUTH_TOKEN="$2"
  runcli oauth-first-party cof "$CAPTURE_PROMPT" \
    ANTHROPIC_BASE_URL="$1" CLAUDE_CODE_OAUTH_TOKEN="$2" \
    _CLAUDE_CODE_ASSUME_FIRST_PARTY_BASE_URL=1
  runcli apikey ca "$CAPTURE_PROMPT" \
    ANTHROPIC_BASE_URL="$1" ANTHROPIC_API_KEY="$3"
  runcli oauth-first-party-again cog "$CAPTURE_PROMPT" \
    ANTHROPIC_BASE_URL="$1" CLAUDE_CODE_OAUTH_TOKEN="$2" \
    _CLAUDE_CODE_ASSUME_FIRST_PARTY_BASE_URL=1
}

# Re-executes the calling script inside a user, network and mount namespace with the loopback up and name lookups
# kept to the hosts file. A network namespace alone stops every connection off the host but no lookup: glibc's
# resolve module reaches systemd-resolved over its UNIX socket, and resolved asks its upstream for any name the hosts
# file lacks. Refuses to capture where a name outside the hosts file still resolves.
enter_capture_namespace() { # $1 the script's name for its messages, $2 the script's path, then its arguments
  local name=$1 self=$2
  shift 2
  # The re-executed script calls this again inside. The capture tooling's harness exports PHOEBIS_CAPTURE_NETNS=1 to
  # skip it, so its cases keep the ports that they hold and the state root that they read back.
  [[ "${PHOEBIS_CAPTURE_NETNS:-}" != "1" ]] || return 0
  if ! command -v unshare >/dev/null || ! command -v ip >/dev/null; then
    echo "$name: unshare and ip are needed to build the loopback-only namespace" >&2
    exit 1
  fi
  if ! unshare -rnm true 2>/dev/null; then
    echo "$name: unshare -rnm does not work here, refusing to capture with the internet reachable" >&2
    exit 1
  fi
  # The tmpfs that the namespace mounts over the state root stands on this entry, and the entry's owner can rename it
  # and put another tree at the path behind the mount. Under sudo the root of the invoking user's own capture passes.
  local owner=
  if [[ ! -L "$STATE" ]]; then
    mkdir -p "$STATE"
    owner=$(stat -c %u "$STATE")
  fi
  if [[ -L "$STATE" || ("$owner" != "$(id -u)" && "$owner" != "${SUDO_UID:-}") ]]; then
    echo "$name: the state root $STATE is a symlink or another user's, refusing to mount over it" >&2
    exit 1
  fi
  export PHOEBIS_CAPTURE_NETNS=1
  # The mounts and the check run in the namespace's own shell ahead of the script, so a caller's
  # PHOEBIS_CAPTURE_NETNS=1 skips them with the namespace. The bind closes every resolver path the host's
  # nsswitch.conf names, and the tmpfs, where the bind is refused, hides resolved's socket and the stub resolv.conf.
  # A tmpfs over the state root, which holds the client's working and config directories, keeps from the client each
  # file that stood there, another user's or an earlier run's. unshare -m keeps each of these mounts off the host's
  # mount table, and the bind holds its file after the directory goes.
  # shellcheck disable=SC2016 # the inner shell expands its own variables
  exec unshare -rnm bash -c '
    set -eu
    state=$1 self=$2
    shift 2
    ip link set lo up
    conf=$(mktemp -d)
    printf "hosts: files\n" >"$conf/nsswitch.conf"
    PHOEBIS_CAPTURE_RESOLVER=
    if mount --bind "$conf/nsswitch.conf" /etc/nsswitch.conf 2>/dev/null; then
      PHOEBIS_CAPTURE_RESOLVER=nsswitch
    elif mount -t tmpfs tmpfs /run/systemd/resolve 2>/dev/null; then
      PHOEBIS_CAPTURE_RESOLVER=tmpfs
    fi
    rm -rf "$conf"
    if [[ -z "$PHOEBIS_CAPTURE_RESOLVER" ]]; then
      echo "$0: neither the nsswitch bind nor the resolve tmpfs holds here," \
        "refusing to capture with name lookups reachable" >&2
      exit 1
    fi
    export PHOEBIS_CAPTURE_RESOLVER
    # getent exits 2 for a name it did not find, and any other failure is a check that never ran.
    lookup=0
    getent hosts api.anthropic.com >/dev/null || lookup=$?
    if [[ "$lookup" -eq 0 ]]; then
      echo "$0: name lookups leave the namespace, refusing to capture" >&2
      exit 1
    elif [[ "$lookup" -ne 2 ]]; then
      echo "$0: getent exited $lookup, refusing to capture with name lookups unchecked" >&2
      exit 1
    fi
    echo "capture namespace: name lookups kept to the hosts file through $PHOEBIS_CAPTURE_RESOLVER" >&2
    mount -t tmpfs tmpfs "$state"
    exec bash "$self" "$@"
  ' "$name" "$STATE" "$self" "$@"
}

# The namespace mounts a tmpfs over the state root, so a capture written at or below it would be gone once the
# namespace exits. The root is resolved as the scripts resolve their output, so the two compare as paths.
refuse_output_under_state_root() { # $1 the script's name for its messages, $2 the resolved output directory
  local root
  root=$(realpath -m "$STATE")
  if [[ "$2" == "$root" || "$2" == "$root"/* ]]; then
    echo "$1: the output directory $2 is at or below the state root $root," \
      "refusing to write the capture onto its tmpfs" >&2
    exit 1
  fi
}

# A stray real credential in the environment would otherwise be sent, in full, to a receiver that writes every
# header it is handed to disk: reject the run instead of trusting a caller to have unset it.
refuse_real_credentials() { # $1=the script's name, for the message
  if [[ -n "${ANTHROPIC_API_KEY:-}" && "${ANTHROPIC_API_KEY}" != "$DUMMY_API_KEY" ]]; then
    echo "$1: refusing to run with a real ANTHROPIC_API_KEY set" >&2
    exit 1
  fi
  if [[ -n "${CLAUDE_CODE_OAUTH_TOKEN:-}" && "${CLAUDE_CODE_OAUTH_TOKEN}" != "$DUMMY_OAUTH_TOKEN" ]]; then
    echo "$1: refusing to run with a real CLAUDE_CODE_OAUTH_TOKEN set" >&2
    exit 1
  fi
}

RECEIVER_PID=

start_receiver() { # $1=script $2=port $3=output $4=seconds, then any further arguments the receiver takes
  local status=0
  # -I also leaves the script's own directory off sys.path, so a receiver that imports hello_lib puts it there itself.
  python3 -I "$CAPTURE_DIR/$1" "${@:2}" &
  RECEIVER_PID=$!
  sleep 1
  # The inference receiver serves the whole variant or run, so one gone after the one-second wait failed to start, as
  # on a port another loopback socket holds. The posts of the client or of the router would then find no listener, and
  # the capture would go on with no inference recording.
  if ! kill -0 "$RECEIVER_PID" 2>/dev/null; then
    wait "$RECEIVER_PID" || status=$?
    RECEIVER_PID=
    echo "$SCRIPT_NAME: inference receiver exited $status" >&2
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
    echo "$SCRIPT_NAME: inference receiver exited $status" >&2
  fi
  return "$status"
}

[[ "${PHOEBIS_CAPTURE_LIB_FUNCTIONS_ONLY:-}" != "1" ]] || return 0

set -euo pipefail

# BASH_SOURCE[1] is the sourcing script, where BASH_SOURCE[0] would be this file. The re-exec below has to
# restart the caller inside the namespace, and the paths and the messages here name the caller too.
SELF=$(realpath "${BASH_SOURCE[1]}")
SCRIPT_NAME=$(basename "$SELF")

refuse_real_credentials "$SCRIPT_NAME"

if [[ $# -ne 2 ]]; then
  echo "usage: $0 <path-to-claude-binary> <output-dir>" >&2
  exit 1
fi

CAPTURE_DIR="$(cd "$(dirname "$SELF")/capture" && pwd)"
ROOT="$(cd "$(dirname "$SELF")/.." && pwd)"
BINARY=$(realpath "$1")
OUT=$(realpath -m "$2")
refuse_output_under_state_root "$SCRIPT_NAME" "$OUT"

if [[ ! -x "$BINARY" ]]; then
  echo "$SCRIPT_NAME: $BINARY is not an executable file" >&2
  exit 1
fi

enter_capture_namespace "$SCRIPT_NAME" "$SELF" "$@"

# runcli and client_env read these two from a call's prefix, and a value exported in the operator's shell would
# otherwise reach every run of the baseline and count scripts too.
unset KEEP_CONFIG ALLOW_NONESSENTIAL_TRAFFIC

HTTP_PORT=48442
CONNECT_PORT=48443
CONTROL_RECEIVER_PORT=48444
CLEAN_DURATION=400
SHORT_DURATION=120
mkdir -p "$OUT" "$CLIENT_CWD"

CONTROL_RECEIVER_PID=

# The control capture starts this receiver per phase, and the feature capture once per client run, while the inference
# receiver of start_receiver serves the whole variant or run, so each keeps a pid of its own. The receiver writes its
# empty recording once its port is bound, so the file's appearance is its readiness, and a receiver that exits first, as
# on a port already held, fails the start.
start_control_receiver() { # $1=output $2=seconds $3=certs dir $4=responses dir [$5=hellos file [$6=artifacts-session]]
  local status=0 step
  # A recording an earlier run left would read as a receiver already listening.
  rm -f "$1"
  python3 -I "$CAPTURE_DIR/control_receiver.py" "$CONTROL_RECEIVER_PORT" "$@" &
  CONTROL_RECEIVER_PID=$!
  for ((step = 0; step < 100; step++)); do
    if [[ -e "$1" ]]; then
      return 0
    fi
    if ! kill -0 "$CONTROL_RECEIVER_PID" 2>/dev/null; then
      wait "$CONTROL_RECEIVER_PID" || status=$?
      CONTROL_RECEIVER_PID=
      echo "control receiver exited $status" >&2
      return "$status"
    fi
    sleep 0.1
  done
  echo "control receiver not ready after 10 seconds" >&2
  stop_control_receiver || true
  return 1
}

stop_control_receiver() {
  [[ -n "$CONTROL_RECEIVER_PID" ]] || return 0
  local status=0
  kill "$CONTROL_RECEIVER_PID" 2>/dev/null || true
  # SIGTERM has the receiver write its recording and exit 0, so any other status is a receiver that failed.
  wait "$CONTROL_RECEIVER_PID" 2>/dev/null || status=$?
  CONTROL_RECEIVER_PID=
  if [[ "$status" -ne 0 ]]; then
    echo "control receiver exited $status" >&2
  fi
  return "$status"
}

# Under set -e a non-zero return inside the trap would end it and replace the script's exit status, so both receivers'
# statuses are dropped. A stop that read a failure has printed its receiver's line by then.
trap 'stop_receiver || true; stop_control_receiver || true' EXIT

RUN_COUNT=0
RUN_FAILURES=0

# The environment a client run starts from, shared by runcli and the control capture's login phases so every run of
# a capture carries the same flags. ALLOW_NONESSENTIAL_TRAFFIC=1 for the call leaves
# CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC out, since an empty value appended later would leave it set.
client_env() { # $1=config dir, fills CLIENT_ENV
  CLIENT_ENV=(PATH="$PATH" HOME="$HOME" CLAUDE_CONFIG_DIR="$1"
    DISABLE_TELEMETRY=1 DISABLE_ERROR_REPORTING=1 DISABLE_AUTOUPDATER=1)
  if [[ "${ALLOW_NONESSENTIAL_TRAFFIC:-}" != 1 ]]; then
    CLIENT_ENV+=(CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1)
  fi
  CLIENT_ENV+=(DISABLE_COST_WARNINGS=1)
}

# A caller that needs extra client flags sets CLI_ARGS; bash expands an array that was never declared to
# nothing even under set -u, so the baseline never has to declare an empty one.
runcli() { # $1=label $2=config dir name $3=prompt; remaining args are VAR=value assignments for the client
  local name=$1 prompt=$3 status=0
  local cfg="$STATE/cfg-$2"
  shift 3
  # A refresh run needs the credentials its login phase wrote, so KEEP_CONFIG=1 for the call skips the reset.
  if [[ "${KEEP_CONFIG:-}" != 1 ]]; then
    rm -rf "$cfg"
    mkdir -p "$cfg"
  fi
  # ALLOW_NONESSENTIAL_TRAFFIC=1 for the call reaches client_env, for a run that shows the calls the flag suppresses.
  client_env "$cfg"
  echo "=== $name ==="
  # Every receiver answers with an error or drops the connection, so the client is expected to fail here;
  # capture the status explicitly (the `||` keeps `set -e` from aborting the whole script on that failure).
  ( cd "$CLIENT_CWD" && env -i "${CLIENT_ENV[@]}" "$@" \
      timeout 45 "$BINARY" -p "$prompt" "${CLI_ARGS[@]}" --model "$CAPTURE_MODEL" 2>&1 | tail -3 ) || status=$?
  echo "run $name: client exited $status"
  RUN_COUNT=$((RUN_COUNT + 1))
  if [[ "$status" -ne 0 ]]; then
    RUN_FAILURES=$((RUN_FAILURES + 1))
  fi
  return 0
}
