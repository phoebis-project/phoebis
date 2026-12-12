#!/usr/bin/env bash
# Re-captures the inference-plane wire shape of a Claude Code build and diffs it against
# crates/profile/fixtures/, in one command, before re-pinning the profile.
#
# Usage: scripts/capture-baseline.sh <path-to-claude-binary> <output-dir>
#
# The whole capture runs in a loopback-only namespace: the script re-executes itself under `unshare -rnm` and brings
# `lo` up inside, so a client build that ignored ANTHROPIC_BASE_URL or HTTPS_PROXY could not reach the internet at all.
# The network namespace alone stops no name lookup, since glibc's resolve module asks systemd-resolved over its UNIX
# socket, so inside the mount namespace an nsswitch.conf reading `hosts: files` is bind-mounted over /etc/nsswitch.conf,
# and a tmpfs is mounted over /run/systemd/resolve where the bind is refused. Measured on this host: `unshare -rn` works
# for an unprivileged user, loopback connects succeed inside it, and an outbound connect fails with `Network is
# unreachable`. Under `unshare -rnm` the bind holds and `getent hosts api.anthropic.com` exits 2. The script refuses to
# start where `unshare -rnm` does not work, where the state root /tmp/cc-capture is a symlink or belongs to a user other
# than the caller or, under sudo, the invoking user, where neither mount holds, where that lookup still answers inside,
# or where getent exits with any other status (a check that never ran), rather than trusting the caller's environment.
#
# Two loopback receivers in scripts/capture/ record the traffic. http_raw.py answers each HTTP/1.1 request with a
# canned 400 and writes <output-dir>/clean_modes.json plus one clean_body_<i>.json per request, which is the
# layout scripts/build-fixtures.py reads. connect_capture.py answers CONNECT with a 200, records the ClientHello,
# closes without ever connecting anywhere, and writes <output-dir>/connect.json. The capture stops where a receiver is
# gone behind its start, and ends non-zero where a receiver exits with a failure.
#
# The runs, in order:
#   1. OAuth token
#   2. OAuth token with the first-party override
#   3. API key
#   4. OAuth token with the first-party override again, which is the second CCH vector
#   5. OAuth token with gzipped request bodies forced. Its request is evidence only, so it is recorded into
#      <output-dir>/gzip/ and its modes file moved to <output-dir>/gzip_modes.json, out of clean_modes.json.
#   6. OAuth token without CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC, recorded into <output-dir>/probe/ and its modes
#      file moved to <output-dir>/probe_modes.json, where scripts/build-fixtures.py reads the hello probe. The
#      2.1.310 client sends HEAD <ANTHROPIC_BASE_URL>/api/hello only without that variable, behind no proxy and
#      with a first-party provider. Leaving it out also frees calls the namespace refuses (the version lookup, the
#      Cloudflare probe, the bootstrap reads), which fail without reaching anything. The run's inference body
#      differs from the compared runs', so its post stays out of clean_modes.json, and its config name pr is new,
#      so no compared body changes.
#   7. one run with HTTPS_PROXY pointed at connect_capture.py and no ANTHROPIC_BASE_URL, so the client sends
#      CONNECT api.anthropic.com:443 and the recorded ClientHello carries the server name api.anthropic.com,
#      which is what makes it comparable to hello_inference.hex. This step depends on the client honoring
#      HTTPS_PROXY, measured on 2.1.269 and 2.1.310. A run that records no ClientHello fails the script.
#
# Runs 1 to 6 point ANTHROPIC_BASE_URL at http_raw.py. The client's working directory is fixed at
# /tmp/cc-capture/cwd and its config directory at /tmp/cc-capture/cfg-<name>, wiped before each run. The system
# prompt embeds both paths, in the working-directory line and in the auto-memory section, so a mktemp directory
# would show up as body drift on every capture. The four cfg names of the compared runs are pinned by the
# committed fixtures, which were captured under them; renaming one changes the body and its Content-Length.
#
# The script finishes by running `python3 -I scripts/build-fixtures.py --check <output-dir>` and exits with its
# status, so one command captures and compares.
#
# The control plane (the OAuth token, profile, usage, and roles calls) is not captured here: those calls hit
# hardcoded hosts that ANTHROPIC_BASE_URL cannot redirect, so scripts/capture-control.sh records them through a
# CONNECT tunnel of its own. Without that capture, --check reports the control-plane fixtures as not captured and
# compares the rest.
#
# Nothing here talks to Anthropic. Every receiver answers with a canned 400 or a canned 200, and the script
# refuses to start if the caller's environment holds a real credential.

source "$(dirname "$0")/capture/lib.sh"

HTTP_BASE="http://127.0.0.1:$HTTP_PORT"

start_receiver http_raw.py "$HTTP_PORT" "$OUT" "$CLEAN_DURATION"
runcli oauth co "$CAPTURE_PROMPT" \
  ANTHROPIC_BASE_URL="$HTTP_BASE" CLAUDE_CODE_OAUTH_TOKEN="$DUMMY_OAUTH_TOKEN"
runcli oauth-first-party cof "$CAPTURE_PROMPT" \
  ANTHROPIC_BASE_URL="$HTTP_BASE" CLAUDE_CODE_OAUTH_TOKEN="$DUMMY_OAUTH_TOKEN" \
  _CLAUDE_CODE_ASSUME_FIRST_PARTY_BASE_URL=1
runcli apikey ca "$CAPTURE_PROMPT" \
  ANTHROPIC_BASE_URL="$HTTP_BASE" ANTHROPIC_API_KEY="$DUMMY_API_KEY"
runcli oauth-first-party-again cog "$CAPTURE_PROMPT" \
  ANTHROPIC_BASE_URL="$HTTP_BASE" CLAUDE_CODE_OAUTH_TOKEN="$DUMMY_OAUTH_TOKEN" \
  _CLAUDE_CODE_ASSUME_FIRST_PARTY_BASE_URL=1
stop_receiver

LONG=$(python3 -I -c "print('word '*1400)")
start_receiver http_raw.py "$HTTP_PORT" "$OUT/gzip" "$SHORT_DURATION"
runcli gzip-forced gz "$LONG" \
  ANTHROPIC_BASE_URL="$HTTP_BASE" CLAUDE_CODE_OAUTH_TOKEN="$DUMMY_OAUTH_TOKEN" \
  CLAUDE_CODE_GZIP_REQUEST_BODIES=1
stop_receiver
mv "$OUT/gzip/clean_modes.json" "$OUT/gzip_modes.json"

start_receiver http_raw.py "$HTTP_PORT" "$OUT/probe" "$SHORT_DURATION"
ALLOW_NONESSENTIAL_TRAFFIC=1 runcli probe pr hi \
  ANTHROPIC_BASE_URL="$HTTP_BASE" CLAUDE_CODE_OAUTH_TOKEN="$DUMMY_OAUTH_TOKEN"
stop_receiver
mv "$OUT/probe/clean_modes.json" "$OUT/probe_modes.json"

start_receiver connect_capture.py "$CONNECT_PORT" "$OUT/connect.json" "$SHORT_DURATION"
runcli hello hello hi \
  HTTPS_PROXY="http://127.0.0.1:$CONNECT_PORT" CLAUDE_CODE_OAUTH_TOKEN="$DUMMY_OAUTH_TOKEN"
stop_receiver

python3 -I - "$OUT/connect.json" <<'PY'
import json, pathlib, sys
recorded = json.loads(pathlib.Path(sys.argv[1]).read_text())
hellos = [h for h in recorded if h.get("hello_len")]
if not hellos:
    sys.exit(f"capture-baseline.sh: no ClientHello recorded, so the client did not honor HTTPS_PROXY: {recorded}")
print(f"recorded {len(hellos)} ClientHello(s), lengths {sorted({h['hello_len'] for h in hellos})}")
PY

echo "ran $RUN_COUNT runs, $RUN_FAILURES exited non-zero"
echo "capture written under $OUT: clean_modes.json, clean_body_<i>.json, gzip_modes.json, probe_modes.json," \
  "connect.json"

trap - EXIT
cd "$ROOT" || exit 1
exec python3 -I scripts/build-fixtures.py --check "$OUT"
