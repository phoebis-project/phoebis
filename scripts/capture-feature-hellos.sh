#!/usr/bin/env bash
# Records the TLS ClientHello a Claude Code build sends on each connection toward the feature hosts, and compares the
# one toward mcp-proxy.anthropic.com with the one its fetch path sends toward api.anthropic.com. The router sends both
# hosts' pooled feature calls through its inference connector, which holds only while the two hellos are equal apart
# from what follows the host or the connection.
#
# Usage: scripts/capture-feature-hellos.sh <path-to-claude-binary> <output-dir>
#
# It sources scripts/capture/lib.sh, so it runs in the loopback-only namespace of the other captures, refuses a real
# credential in the environment, and gives the client lib.sh's dummy OAuth token. Two print-mode runs of the client
# carry the variables of a feature setup: HTTPS_PROXY at scripts/capture/control_receiver.py on port 48444, which
# presents the leaf scripts/capture/mkcerts.sh makes for the feature hosts, NODE_EXTRA_CA_CERTS at that run's CA, and
# ANTHROPIC_BASE_URL at scripts/capture/count_receiver.py on port 48442, which answers the first model request with a
# tool call that publishes an invented page, and each later one with its canned 400. CLAUDE_CODE_ARTIFACT=1 opens the
# artifacts MCP session in print mode, and CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC, which closes that session, stays
# unset, so the session's POST /api/artifacts/mcp carries the fetch path's hello toward api.anthropic.com. The control
# receiver answers the connector list with one invented connector, whose session then opens toward
# mcp-proxy.anthropic.com.
#
# The first run's tool call is one of the Artifact tool, and its control receiver leaves the artifacts session
# unanswered, since a client whose session lists its tools takes them in place of the Artifact tool. The runs set
# CLAUDE_CODE_ENTRYPOINT=sdk-ts, the entry point of an Agent SDK session, since a plain print-mode run of 2.1.327 arms
# no artifact watch. The receiver answers the publish and the page read with invented bodies, and the watch then
# resolves api.anthropic.com itself ahead of its socket's dial, so the script binds a private hosts file over
# /etc/hosts that adds a 127.0.0.1 line for that name. The bind lands only in the capture's own mount namespace, and a
# run that stands in none, as under a caller's PHOEBIS_CAPTURE_NETNS=1, stops with one line ahead of it.
#
# The second run's tool call is one of the artifacts session's publish_files, and its control receiver answers three
# calls of that session with invented bodies: server/discover, tools/list with the hidden authorize_upload and
# publish_files, and the tools/call of authorize_upload with a grant per named file toward api.anthropic.com. The call
# of publish_files then sends the page's bytes as PUT /api/artifacts/mcp/upload/<id>, which the receiver records and
# answers with its 404, as it answers a tools/call of publish_files.
#
# Into <output-dir> the first run writes recording.json, the receiver's entry per request, hellos.json, the receiver's
# hello per connection, and feature_hellos.json, which joins the two: one entry per connection with the CONNECT
# authority, the hello as hex, and the first request's line and User-Agent. The second run writes the same three files
# into <output-dir>/upload. The five hellos the compares read go beside the first run's files: fetch.hex, axios.hex,
# connector.hex and sync.hex from the first run, where sync.hex comes from the connection whose first request is the
# artifact watch's socket, GET /api/frame/sync, and upload.hex from the second run's first connection whose request is
# the upload's PUT.
#
# The compares run through `python3 -I scripts/capture/hello_lib.py <first.hex> <second.hex>`, which masks the random,
# the session id, the server name and the key shares. The fetch path's hello against
# crates/profile/fixtures/hello_inference.hex and the axios path's against hello_control.hex are reported and decide
# nothing. The socket's hello is set against both pinned files, and the socket verdict line ahead of the last compare
# names the one it equals, and with it the connector the router's upstream leg of the socket takes, or says that it
# equals neither or was not recorded. The upload's hello is set against both in the same way, and the upload verdict
# line behind the socket's names the connector that sends the upload's PUT. Neither line decides the exit, so a build
# that dials no socket or sends no PUT fails no caller. The last compare, the fetch path's hello against the one toward
# mcp-proxy.anthropic.com, gives the exit status: 0 where the two are equal under the masks, 3 where they differ, after
# the two masked hellos and the first part that differs, and 4 where one of the two was not recorded. Exit 1 is lib.sh's
# refusal, a run outside the capture's namespace or a step that failed. The capture stops where its inference receiver
# is gone behind its start, and ends non-zero where that receiver exits with a failure. The log ends with one verdict
# line.
#
# Nothing here talks to Anthropic. The recordings hold each header the client sent, its dummy token among them, and
# stay out of the repository.

source "$(dirname "$0")/capture/lib.sh"

# PHOEBIS_CAPTURE_NETNS=1 in a caller's environment skips the namespace, so the variable proves none. unshare -r
# writes a map of one id, and only a mount namespace that such a user namespace owns takes the bind below.
mapfile -t id_map </proc/self/uid_map
read -r inside _ count <<<"${id_map[0]:-}"
if [[ "${#id_map[@]}" -ne 1 || "$inside" != 0 || "$count" != 1 ]]; then
  echo "$SCRIPT_NAME: no namespace of this capture stands, so no hosts file is bound" >&2
  exit 1
fi
# The client resolves api.anthropic.com itself ahead of its dial, under a proxy too, and loopback passes its guard.
hosts=$(mktemp)
{ cat /etc/hosts; echo "127.0.0.1 api.anthropic.com"; } >"$hosts"
# A refused bind ends the run, and its copy of the hosts file goes first.
if ! mount --bind "$hosts" /etc/hosts; then
  rm -f "$hosts"
  exit 1
fi
rm -f "$hosts"

CA="$OUT/certs/ca.pem"
FIXTURES="$ROOT/crates/profile/fixtures"
HELLO_LIB="$CAPTURE_DIR/hello_lib.py"
PAGE="$CLIENT_CWD/capture-page.html"
PROXY="http://127.0.0.1:$CONTROL_RECEIVER_PORT"

# As in scripts/capture-control.sh: the keys go once the receiver no longer presents the leaf, and the receivers'
# statuses are dropped, since a non-zero return inside the trap would skip the removal under set -e.
trap 'stop_receiver || true; stop_control_receiver || true; rm -f "$OUT"/certs/*.key' EXIT

"$CAPTURE_DIR/mkcerts.sh" "$OUT"

# An earlier run's files in the same directory would read as this run's.
rm -f "$OUT"/{,upload/}{recording,hellos,feature_hellos}.json "$OUT"/{fetch,axios,connector,sync,upload}.hex
mkdir -p "$OUT/upload"
# A print-mode run sends no Bash command, so the env file of a feature setup stays empty.
: >"$STATE/feature-env"
# The model receiver's canned tool call publishes this invented page.
printf '%s\n' '<!doctype html><title>Capture page</title><p>An invented page of the feature capture.</p>' >"$PAGE"

# One client run with receivers of its own: $1 labels it, $2 is the folder of its files, $3 and $4 are the tool and the
# input of the model receiver's call, and a further argument goes to the control receiver behind its hellos file.
feature_run() {
  local label=$1 dir=$2 tool=$3 input=$4
  shift 4
  # The receiver records every header, so the client gets an empty HOME in place of the operator's.
  rm -rf "${STATE:?}/home"
  mkdir -p "$STATE/home"
  # A print-mode run has no one to approve the call.
  CLI_ARGS=(--allowedTools "$tool")
  start_receiver count_receiver.py "$HTTP_PORT" "$dir/inference" "$CLEAN_DURATION" "$PAGE" "$tool" "$input"
  start_control_receiver "$dir/recording.json" "$CLEAN_DURATION" "$OUT/certs" "$FIXTURES/responses" \
    "$dir/hellos.json" "$@" || { echo "$SCRIPT_NAME: the control receiver did not start" >&2; exit 1; }
  ALLOW_NONESSENTIAL_TRAFFIC=1 runcli "$label" feature-hellos hi \
    ANTHROPIC_BASE_URL="http://127.0.0.1:$HTTP_PORT" CLAUDE_CODE_ARTIFACT=1 CLAUDE_CODE_ENTRYPOINT=sdk-ts \
    CLAUDE_CODE_GATEWAY_HINT_HEADERS=1 \
    CLAUDE_CODE_OAUTH_SCOPES="user:profile user:inference user:sessions:claude_code user:mcp_servers user:file_upload" \
    CLAUDE_CODE_OAUTH_TOKEN="$DUMMY_OAUTH_TOKEN" CLAUDE_CODE_SKIP_FAST_MODE_ORG_CHECK=1 \
    CLAUDE_CODE_SUBSCRIPTION_TYPE=max CLAUDE_ENV_FILE="$STATE/feature-env" DISABLE_TELEMETRY=1 HOME="$STATE/home" \
    HTTPS_PROXY="$PROXY" NODE_EXTRA_CA_CERTS="$CA" NO_PROXY=127.0.0.1,localhost,::1 \
    _CLAUDE_CODE_ASSUME_FIRST_PARTY_BASE_URL=1
  stop_control_receiver || { echo "$SCRIPT_NAME: the control receiver failed" >&2; exit 1; }
  stop_receiver
}

# $1 is a run's folder, and each further argument names a hello to pick from that run into <output-dir>. Writes the
# run's feature_hellos.json and prints its connections in the order the client opened them. A pick is the first
# connection of its kind, since the receiver sends no ticket a later one could resume.
join_run() {
  python3 -I - "$OUT" "$@" <<'PY'
import json, pathlib, sys

out, run, wanted = pathlib.Path(sys.argv[1]), pathlib.Path(sys.argv[2]), sys.argv[3:]
requests = {}
for entry in json.load(open(run / "recording.json")):
    if "request_line" in entry:
        requests.setdefault(entry["seq"], entry)
joined = []
for hello in sorted(json.load(open(run / "hellos.json")), key=lambda hello: hello["seq"]):
    request = requests.get(hello["seq"], {})
    lines = request.get("headers", [])
    agent = next((line.split(":", 1)[1].strip() for line in lines if line.lower().startswith("user-agent:")), None)
    joined.append({
        "authority": hello["target"],
        "hello": hello["hello"],
        "request_line": request.get("request_line"),
        "user_agent": agent,
    })
with open(run / "feature_hellos.json", "w") as f:
    json.dump(joined, f, indent=1)
for entry in joined:
    print(f"connection {entry['authority']}: {entry['request_line']}, User-Agent {entry['user_agent']}")


def first(authority, line):
    return next(
        (e for e in joined if e["authority"] == authority and (e["request_line"] or "").startswith(line)),
        None,
    )


picks = {
    "axios": first("api.anthropic.com:443", "GET /v1/mcp_servers"),
    "connector": first("mcp-proxy.anthropic.com:443", ""),
    "fetch": first("api.anthropic.com:443", "POST /api/artifacts/mcp "),
    "sync": first("api.anthropic.com:443", ("GET /api/frame/sync ", "GET /api/frame/sync?")),
    "upload": first("api.anthropic.com:443", "PUT /api/artifacts/mcp/upload/"),
}
for name in wanted:
    if picks[name] is not None:
        (out / f"{name}.hex").write_text(picks[name]["hello"] + "\n")
PY
}

feature_run feature-hellos "$OUT" Artifact "{\"file_path\": \"$PAGE\", \"icon\": \"page\"}"
join_run "$OUT" axios connector fetch sync
# The model's call names publish_files as the client's model request lists it in tools.
feature_run feature-hellos-upload "$OUT/upload" mcp__claude-artifacts__publish_files \
  "{\"files\": [{\"as\": \"index.html\", \"path\": \"$PAGE\"}], \"title\": \"Capture page\"}" artifacts-session
join_run "$OUT/upload" upload

# $1 names the compare, $2 and $3 are the two hex files. Prints the masked hellos of a difference and then the
# compare's own line, keeps that line in VERDICT and answers the compare's status.
compare() {
  local status=0 out
  out=$(python3 -I "$HELLO_LIB" "$2" "$3" 2>&1) || status=$?
  if [[ "$status" -ne 0 && "$status" -ne 3 ]]; then
    echo "$SCRIPT_NAME: the compare of $1 failed: $out" >&2
    exit 1
  fi
  sed '$d; s/^/  /' <<<"$out"
  VERDICT=$(tail -n 1 <<<"$out")
  echo "$1: $VERDICT"
  return "$status"
}

# $1 names the hello, $2 is its hex file and $3 the pinned fixture it is set against. Answers the compare's status,
# or 4 where the hello was not recorded.
against_pinned() {
  if [[ -e "$2" ]]; then
    compare "$1 with $3" "$2" "$FIXTURES/$3"
  else
    echo "$1 with $3: not recorded"
    return 4
  fi
}

# $1 names the verdict, $2 the hello and $3 is its hex file. Sets the hello against both pinned files and prints the
# verdict line. The pinned file the hello equals names the connector of the router that sends the hello's connection.
# The two pinned hellos differ at the cipher list, so at most one of them can be equal.
pinned_verdict() {
  local found="equals neither pinned hello"
  [[ -e "$3" ]] || found="was not recorded"
  against_pinned "$2" "$3" hello_control.hex && found="equals hello_control.hex under the masks"
  against_pinned "$2" "$3" hello_inference.hex && found="equals hello_inference.hex under the masks"
  echo "$1 verdict: $2 $found"
}

against_pinned "the fetch path's hello" "$OUT/fetch.hex" hello_inference.hex || true
against_pinned "the axios path's hello" "$OUT/axios.hex" hello_control.hex || true
pinned_verdict socket "the socket's hello" "$OUT/sync.hex"
pinned_verdict upload "the upload's hello" "$OUT/upload.hex"

if [[ ! -e "$OUT/fetch.hex" || ! -e "$OUT/connector.hex" ]]; then
  [[ -e "$OUT/fetch.hex" ]] || echo "not recorded: the fetch path's hello toward api.anthropic.com"
  [[ -e "$OUT/connector.hex" ]] || echo "not recorded: the hello toward mcp-proxy.anthropic.com"
  echo "verdict: one of the two hellos the compare reads was not recorded"
  exit 4
fi
status=0
compare "the fetch path's hello toward api.anthropic.com with the one toward mcp-proxy.anthropic.com" \
  "$OUT/fetch.hex" "$OUT/connector.hex" || status=$?
if [[ "$status" -eq 0 ]]; then
  echo "verdict: the hello toward mcp-proxy.anthropic.com equals the fetch path's toward api.anthropic.com" \
    "under the masks"
else
  echo "verdict: the fetch path's hello toward api.anthropic.com (first) and the one toward" \
    "mcp-proxy.anthropic.com (second) ${VERDICT/differs/differ}"
fi
exit "$status"
