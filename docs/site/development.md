# Development

This page is for building the router from its sources, running the tests and the browser pass, regenerating the
fixtures, re-pinning the client build, checking this site, and releasing. What a drift refusal is and what ends it is on
[Operations](operations.md#re-pinning-the-client-build), and the relay's own checks are on
[The relay](relay.md#client-drift).

## Build

```sh
cargo build --release
```

The binary lands at `target/release/phoebis`, as [Installation](installation.md#build) says for the operator who builds
from source. `rust-toolchain.toml` pins the channel to 1.96.1 with the `clippy` and `rustfmt` components, which `rustup
toolchain install` reads. BoringSSL builds from source through the `boring` and `boring-sys` crates, both at 5.2.0, and
its bindings need clang, cmake, libclang and pkg-config on the host.

The console is embedded at build time. The UI crate's build script builds `web/dist` when the bundle is missing or older
than its sources: it checks `node --version` against `>=26.0.0` and stops with
`the console build needs Node >=26.0.0, and {found} was found` outside that range, then runs
`npm ci --no-audit --no-fund` in `web/` unless `node_modules` carries the stamp of an install at least as new as the
lockfile, and `npm run build`. The `allowScripts` key of `web/package.json` lists the packages whose install scripts are
reviewed, so `npm ci` runs them without its warning. `web/.nvmrc` names 26.11.1, the version the workflows install. When
`npm ci` or `npm run build` fails, the script discards `web/dist` and ends the build with `` the console build failed at
`{step}`, so web/dist was discarded. Fix the step, or set PHOEBIS_SKIP_UI_BUILD=1 to build the router with the
placeholder page in place of the console. ``, since a build that quietly embeds the previous console, or none, reports
nothing wrong and ships the wrong router. `PHOEBIS_SKIP_UI_BUILD=1` skips the Node step and embeds `web/dist` as it
stands, and a tree without a bundle then embeds the placeholder page, which the admin listener serves in place of the
console.

## The tests

The `Tests` workflow's `rust` and `web` jobs are the commands below, each run from the directory the job runs in. The
`rust` job, from the repository root, builds the console first and sets `PHOEBIS_SKIP_UI_BUILD=1` for every step after
it, so the bundle it built is embedded as it stands:

```sh
(cd web && npm ci --no-audit --no-fund && npm run build)
export PHOEBIS_SKIP_UI_BUILD=1
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
PHOEBIS_UI_EXPECT=bundle cargo test --workspace --locked
python3 -I scripts/third-party-licenses.py x86_64-unknown-linux-musl > /dev/null
scripts/tests/capture-tooling.sh
scripts/tests/release-workflow.sh
python3 -I scripts/build-fixtures.py --self-test
```

`PHOEBIS_UI_EXPECT=bundle` makes the UI crate's test assert that the build embedded the bundle rather than the
placeholder. Without the variable the test accepts either and checks only that the embedded shell and its assets agree.
The last three lines run the harnesses of the capture tooling, of the release workflow and of the fixture builder. On a
developer's host the capture harness needs `curl`, `openssl`, Python's `yaml` module and a user namespace that the host
grants to a user without privileges, and it fails where the host grants none. It binds the loopback ports 48442 to
48444, which the workflow reserves in a step of its own. The release harness needs `jq` and that module or `yq`.

The `Tests` workflow does not run the next line, which a developer runs beside the commands above. It builds the admin
crate's keepalive suite alone. In the workspace's run the router's and the session engine's dev-dependencies turn the
engine's `debug-hooks` feature on, so that run cannot show a count that is raised under the feature alone:

```sh
cargo test -p phoebis-admin --locked --test keepalive
```

The `web` job, from `web/`:

```sh
npm ci --no-audit --no-fund
npm run build
node scripts/check-build.mjs
npm run lint
npm test
```

`npm run build` is `tsc --noEmit && vite build`. `node scripts/check-build.mjs` reads the built files and fails when the
build emitted one chunk, the entry and the chunks it loads statically pass 900 kB together, or the entry or a chunk it
loads carries Recharts code, so the chart pages stay chunks of their own and the first paint loads none of them, and it
holds the API reference page's entry to the same Recharts rule and to loading neither entry from the other, and the
console's entry and the chunks it loads to no Vue code, a marker check that also fails when no chunk the reference loads
carries the marker. `npm run lint` is `eslint . --max-warnings 0`. `npm test` type checks the TypeScript files under
`web/smoke` and `web/test` (`tsc --noEmit -p tsconfig.test.json`), builds the test bundle and runs
`node --test --localstorage-file test/dist/localstorage.json test/*.test.mjs`.

The smoke and the mock pass run from `web/` on a developer's host before a merge, since on the hosted runner they run
past the `web` job's cap. The reference smoke runs there too and in the `reference` job of `Tests`, and the one
check to read ahead of a push or a merge covers that job:

```sh
npx playwright install chromium
npm run smoke
PHOEBIS_SCREENSHOT_DIR=/tmp/phoebis-mock-shots npm run e2e:mock
npm run e2e:reference
```

`npm run smoke` builds the smoke bundle and runs `smoke/run.mjs` under jsdom with `TZ=UTC`. A run that holds several
views starts one runner per view side by side and prints each view's lines together, then the sums over all of them. A
whole run side by side takes about 10 minutes, against 15 to 30 minutes in one process. `SMOKE_JOBS` caps the runners,
one per core by default, and `SMOKE_JOBS=1` keeps the run in one process. `SMOKE_ONLY`, a comma-separated list of view
paths as in `SMOKE_ONLY=/keys,/sessions npm run smoke`, runs only the blocks that name those views, and a path that no
block names fails the run and lists the names the blocks give. A new top-level block in the script takes its own
`forView` call, since a bare block runs under every filter. The last two lines are the browser pass against the mock and
the reference smoke, both in the next section. The screenshot directory has to lie outside the repository.

## The browser pass

`web/e2e/views.mjs` drives a headless Chromium over every view of the console in the light and the dark theme. It logs
in, then per theme visits the fifteen views `VIEWS` lists (the dashboard, quota, the quota windows section, accounts,
pools, keys, guardrails, requests, the feature calls section of requests, analytics, the analytics cache warming tab,
sessions, settings, the routing log and the meter, four of them in the mock pass alone), waits for one element per view,
asserts the document title, records every console error and page error, writes a full-page screenshot to
`$PHOEBIS_SCREENSHOT_DIR/<theme>/<view>.png`, and runs the layout assertions its README lists, one function each,
exiting non-zero with the list of failures. The README beside the script,
[web/e2e/README.md](https://github.com/phoebis-project/phoebis/blob/main/web/e2e/README.md), lists every assertion and
names the Playwright image for a host without Chromium.

The screenshot directory must lie outside the repository and outside every checkout `git worktree list` reports: the
script resolves the directory's symlinks, reads the checkouts from `git worktree list --porcelain` (or takes the tree
holding the nearest `Cargo.toml` when `git` cannot answer), and refuses a directory inside any of them with
`PHOEBIS_SCREENSHOT_DIR must lie outside the repository ({inside})`, exit 2. Unset, the directory is
`phoebis-screenshots` under the system's temporary directory. The page runs on Playwright's clock: it starts at
`PHOEBIS_E2E_CLOCK` (an ISO instant) or at the launch instant, and moves only in the fixed steps the script takes while
a view loads and again before its shot, with animations off and the time zone UTC, so two passes over one tree at one
clock origin draw the same pixels.

Against the mock, from `web/`, with Chromium installed once per host:

```sh
npx playwright install chromium
PHOEBIS_SCREENSHOT_DIR=/tmp/phoebis-mock-shots npm run e2e:mock
```

`e2e:mock` builds the console with the fixture-backed mock into `dist-mock/` (`npm run build:mock`), serves that bundle
from a static server on a loopback port, and runs `mock-pass.mjs`, which drives `views.mjs` against it with the mock's
admin secret and the clock pinned at `2026-09-16T14:30:00Z`. The mock's random draws are seeded, so two runs write the
same screenshots byte for byte, which `diff -r` over the two directories shows. Beside the views' shots it writes
eleven more per theme: the open catalog popup as `<theme>/accounts-catalog.png`, the pool dialog open on its claude.ai
features group as `<theme>/pools-features.png`, the open cost reference's three tabs as
`<theme>/cost-reference-tiers.png`, `cost-reference-plan-rates.png` and `cost-reference-api-prices.png`, the Analytics
page's Burn tab as `<theme>/analytics-burn.png`, the Analytics page's Cost tab under a dollar unit as
`<theme>/analytics-cost.png`, the written session's open row on the Sessions view as `<theme>/sessions-open.png` and at
375 by 800 as `<theme>/sessions-phone.png`, and the Quota view's reset dialog on its two pages as
`<theme>/quota-reset-pick.png` and `<theme>/quota-reset-confirm.png`.

Against a running router, from `web/`:

```sh
PHOEBIS_E2E_BASE=http://127.0.0.1:8081 PHOEBIS_E2E_SECRET=... PHOEBIS_SCREENSHOT_DIR=/tmp/phoebis-shots npm run e2e
```

`PHOEBIS_E2E_BASE` is the admin listener's URL (`http://127.0.0.1:8081` when unset) and `PHOEBIS_E2E_SECRET` the admin
secret, without which the script stops with `set PHOEBIS_E2E_SECRET`. The router seeds its registry at real time, so
the clock origin there is the launch instant, and the pass skips the four mock-only views and writes none of the eleven
extra shots. `cargo test -p phoebis-router --test end_to_end the_ui_passes` runs the same script against a router the
test starts and seeds itself when `PHOEBIS_E2E_BROWSER=1` is set, and prints `skipped: set PHOEBIS_E2E_BROWSER=1 to run
the browser pass` otherwise, so a build host without Chromium still runs the rest of that suite.

`npm run e2e:reference` is the reference smoke: it serves `dist/` on a loopback port with a stub document, opens
`/api-reference/` in both color schemes, and asserts that the page loads with no console error, lists the stub's
operations, sends a typed token as `Authorization: Bearer` to the server's origin and no other, and keeps the token out
of the browser's storage. The README lists its assertions, and
`cargo test -p phoebis-router --test end_to_end the_reference_page` runs it through the router it starts when
`PHOEBIS_E2E_BROWSER=1` is set.

The site's screenshots are the mock pass's. The mock pass draws the sidebar's version row and the version in the About
card of the Settings page with no text, so the shots carry no version and a release that changes the version leaves them
as they are. The committed names are `docs/site/assets/<view>-light.png` and `<view>-dark.png`, so after a pass that
exited 0, copy `light/<view>.png` to `docs/site/assets/<view>-light.png` and `dark/<view>.png` to
`docs/site/assets/<view>-dark.png` for the twenty pairs the pages embed: `accounts`, `analytics`, `analytics-burn`,
`analytics-cache-warming`, `cost-reference-plan-rates`, `dashboard`, `guardrails`, `keys`, `meter`, `pools`,
`pools-features`, `quota`, `quota-reset-confirm`, `quota-reset-pick`, `quota-windows`, `requests`,
`requests-feature-calls`, `routing-log`, `sessions` and `settings`. The six other shots the pass writes take no page.

## The fixtures

The console's fixtures under `web/test/fixtures/` are written by two crate tests and never edited by hand.
`PHOEBIS_WRITE_FIXTURES=1 cargo test -p phoebis-admin --test fixtures` rewrites the admin fixtures. Without the variable
the test compares each committed file's shape with the live answer and fails a missing one with
`{name}.json is missing; run with PHOEBIS_WRITE_FIXTURES=1`, and every captured body is searched for the secrets the
test planted before it is written, since a committed capture that picked a credential up would publish it.
`PHOEBIS_WRITE_FIXTURES=1 cargo test -p phoebis-routing --test walk_steps` rewrites
`web/test/fixtures/routing/walk_steps.json`, the walk's step ids and verdict words, and without the variable fails when
the committed file differs from the engine's table. After a capture, `npm run sync-mock` from `web/` renders the admin
fixtures into `web/src/mock/generated/` as one module, so every mock row starts from a real answer and a test tells a
stale copy from a fresh one byte for byte.

The profile fixtures under `crates/profile/fixtures/` are the pinned client build's wire shape.
`scripts/build-fixtures.py` writes them from a capture, as [Re-pinning](#re-pinning) describes, and nothing else does.
The exception is the four files under `responses/`, the control receiver's canned answers, kept by hand.

## The pinned client build

The router is measured against one Claude Code release, the profile `claude-code-2.1.352-linux-x64` compiled into the
build, and reproduces the client's own billing stamp after its edits. The binary the profile was measured from:

| Field | Value |
| --- | --- |
| Path | `~/.local/share/claude/versions/2.1.352` |
| SHA-256 | `8bc94a846d365351c589c3e249b3c15de0f4fa7b17e32b903ad137d9cfdfa2fa` |

`phoebis` links BoringSSL through the `boring` and `boring-sys` crates, both pinned at 5.2.0. `boring-sys` vendors its
own copy of BoringSSL under `deps/boringssl/` rather than linking a system build, and that vendored tree carries no
revision id of the BoringSSL project: no commit file exists anywhere under it. `include/openssl/base.h` in it declares
`BORINGSSL_API_VERSION 41`, the only revision marker the vendored source carries.

Every fixture under `crates/profile/fixtures/` but the four files under `responses/` belongs to one capture of
2026-12-18 of the pinned 2.1.352 binary running against loopback receivers with dummy credentials, never against
`api.anthropic.com`, its client runs on the model `claude-fable-5-2` (`CAPTURE_MODEL` of `scripts/capture/lib.sh`):
`scripts/build-fixtures.py` wrote the 19 captured fixtures of that capture, and the four files under `responses/` are
the canned answers the control receiver read during the capture, kept by hand. The inference plane (the TLS ClientHello,
the `HEAD /api/hello` probe and the `/v1/messages` request head and body) came from `-p` print-mode runs pointed at
loopback receivers over `ANTHROPIC_BASE_URL`, once per credential mode: an API key, an OAuth token, and an OAuth token
with the first-party override. The count fixtures (the one `/v1/messages/count_tokens` body that the three modes send
and the three heads) came from three more print-mode runs past a receiver that answers with a canned tool call. The
control plane (the OAuth code and refresh grants and the profile, roles and usage reads) came from a scripted `/login`,
`/status` and `/usage` session driven in a pseudo-terminal and a print-mode run started on an expired token, every
control call tunneled through `HTTPS_PROXY` to a TLS-terminating receiver that answered with canned responses while
recording what it received.

`scripts/capture-baseline.sh` reproduces the inference-plane half of this recipe in one command. It re-executes itself
under `unshare -rnm`, so the client runs with loopback as its only route and looks names up in the hosts file alone. A
network namespace by itself still lets glibc ask systemd-resolved, which asks its upstream for any name the hosts file
lacks, so inside the mount namespace the script bind-mounts an `nsswitch.conf` reading `hosts: files` over the host's,
or mounts a tmpfs over `/run/systemd/resolve` where the bind is refused. It then drives six runs: the three credential
modes, the first-party override a second time as a second hash vector, and a probe run, each past
`scripts/capture/http_raw.py`, and one more run past `scripts/capture/connect_capture.py` over `HTTPS_PROXY` for the
ClientHello. The probe run alone leaves `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC` unset, since the client sends
`HEAD /api/hello` only without that variable, and the builder keeps that run's inference post out of the written
bodies. Into the output directory the script writes `clean_modes.json` with one entry per recorded request, one
`clean_body_<i>.json` per request holding that body's raw bytes, `probe_modes.json` for the probe run, and
`connect.json` for the hello. It finishes by running `python3 -I scripts/build-fixtures.py --check <output-dir>` and
exits with that status, so capturing and comparing are the same command. The system prompt carries the current date, so
a re-capture on a later day differs there, and `--check` prints a bounded diff of each changed body to tell that apart
from a change in the request shape. `scripts/capture-count-tokens.sh` reproduces the count half beside it, in the same
namespace and with the same dummy credentials: three runs, one per credential mode, past
`scripts/capture/http_raw.py`, which the script starts with the Read tool and its input, so the receiver answers the
first request with a canned call of that tool and the count the tool sends before a large file reaches the wire. It
finishes by running `python3 -I scripts/build-fixtures.py --count <output-dir> --check`.

`scripts/capture-control.sh` records the control plane in the same namespace. The control hosts are ones the client
dials by name, which `ANTHROPIC_BASE_URL` cannot redirect, so `scripts/capture/mkcerts.sh` writes a throwaway CA into
the output directory and every client run gets `HTTPS_PROXY` pointed at `scripts/capture/control_receiver.py` and
`NODE_EXTRA_CA_CERTS` at that CA. `scripts/capture/drive_login.py` runs the client's `/login`, `/status` and `/usage` in
a pseudo-terminal with no human at it, pasting a dummy code the receiver accepts and, behind a `#`, the state that the
client's sign-in form takes: the `state` parameter of an authorize address that carries one, and otherwise the whole
query of the address. Build 2.1.352 shows the short address `https://claude.ai/oauth/authorize?z-<43 characters>`, and
its form takes the whole query, `z-` included, though its code grant then carries a state of the client's own, which
the address does not show. The form refuses a code without the `#` part, as build 2.1.351 refused the bare code with
the line `That doesn't look like the full code.` under its paste box. The capture runs in two variants: into
`control/` with `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1`, as the compared inference runs and the count runs have it,
and into `control-unflagged/` without it. Each variant runs three phases, a login with a Claude account, a login with a
Console account and a print-mode run whose stored token has expired so it starts with the refresh grant, each recorded
into `<variant>/<phase>.json`. Build 2.1.352 ends the Console phase on its refusal of the canned profile answer
(`responses/profile.json`), whose organization is of the type `claude_max`, where the build's Console login takes an
organization of the type `api_individual` or `api_team`. The phase's file then holds the code grant, the profile read
and the revoke, with no roles read and no usage read, and the script logs the driver's exit and runs the next phase. The
usage read appears in the second variant alone: with the switch set the client's `/usage` dialog opens on an error row
and sends nothing, so the control fixtures are written from `control-unflagged/`.
With `CAPTURE_BASELINE` naming a baseline capture directory the script ends with
`python3 -I scripts/build-fixtures.py --check --control <variant-dir> <baseline-dir>` for each variant, writes each
output to `<variant>/check.txt` and exits with the first non-zero status of the two, and without it prints the two
commands to run later. A baseline check without control recordings still compares: `--check` lists the control-plane
fixtures under `not captured (control plane):` and grades everything it could reach.

`scripts/capture-feature-hellos.sh <path-to-claude-binary> <output-dir>` records the TLS hellos of the claude.ai
features in the same namespace, with the same throwaway CA and the dummy OAuth token. Two print-mode runs carry the
variables of a feature setup with `CLAUDE_CODE_ARTIFACT=1` and the nonessential traffic left on, so the client opens the
artifacts MCP session through its fetch path and, past an invented connector list the control receiver answers, a
connector session toward `mcp-proxy.anthropic.com`. In the first run the model receiver,
`scripts/capture/http_raw.py`, answers the turn with a call of the Artifact tool that publishes an invented page, and
the control receiver answers the publish and the page's read with invented bodies, so the client arms the page's watch
and dials its socket, `GET /api/frame/sync` on `api.anthropic.com`. This run leaves the artifacts session unanswered,
since a client whose session lists its tools takes them in place of the Artifact tool. In the second run
the model receiver answers with a call of the session's `publish_files` on the same page, and the control receiver
answers the session's `server/discover`, its `tools/list` with `authorize_upload` and `publish_files`, and the
`tools/call` of `authorize_upload` with invented bodies in the form the server sends, so the client sends the page's
bytes as `PUT /api/artifacts/mcp/upload/<id>` to `api.anthropic.com`. The runs set `CLAUDE_CODE_ENTRYPOINT=sdk-ts`, the
entry point of an Agent SDK session, since a plain print-mode run of 2.1.327 arms no watch. The client resolves
`api.anthropic.com` itself ahead of the socket's dial, so the script binds a private hosts file with a loopback line
for that name over `/etc/hosts`, inside the capture's namespace alone. The control receiver writes each connection's
ClientHello beside its recording, and the script joins the two into `feature_hellos.json`: one entry per connection
with the `CONNECT` authority, the hello as hex, and the first request's line and `User-Agent`. The first run's files
stand in the output directory and the second run's in its folder `upload/`.
`python3 -I scripts/capture/hello_lib.py <first.hex> <second.hex>` compares two hellos with the random, the session id,
the server name and the key shares masked, and names the first part that differs: the cipher list, the compression
methods, or an extension by its type and place. The script reports the fetch path's hello toward `api.anthropic.com`
against `hello_inference.hex` and the axios path's against `hello_control.hex`. It compares the socket's hello and the
upload's hello with both pinned files and prints, ahead of the last compare, a socket verdict line and an upload
verdict line, each of which names the file the hello equals, or says that it equals neither or was not recorded. It
exits with the compare of the hello toward `mcp-proxy.anthropic.com` against the fetch path's: 0 where the two are
equal under the masks, 3 where they differ, and 4 where one of them was not recorded. Its log ends with one verdict
line. Measured on 2.1.352, the two are equal, which is why the router's inference connector serves the connectors'
sessions toward `mcp-proxy.anthropic.com` as it serves `api.anthropic.com`. Measured on the same build, the socket's
hello equals `hello_inference.hex` under the masks, so it is the hello of the router's inference connector, and the
upload's hello equals `hello_control.hex` under the masks, so it is the hello of the router's control connector.

The written fixtures are redacted. `scripts/build-fixtures.py` puts a placeholder in for the device id, the session id
(one value in the session header and in `metadata.user_id`), the prompt id (one value in the prompt id header and in
the billing line's `cc_prompt_id`), the request id header, the tokens and the code grant's `code`, `code_verifier` and
`state`, empties `account_uuid`, rewrites the receiver's loopback `Host` to `api.anthropic.com`, and re-signs the `cch`
of each body that carries one over the redacted bytes. Everything else is the client's bytes.

### The fixture manifest

SHA-256 of every file under `crates/profile/fixtures/`. Regenerate the table with:

```sh
cd crates/profile/fixtures && find . -type f | sort | sed 's#^\./##' | xargs sha256sum
```

| File | SHA-256 |
| --- | --- |
| `body_apikey.json` | `a21f077f8af427e70e1e44941509fccdad872211606266fc25c940957e1f1ac9` |
| `body_fp.json` | `d9f5dd43756372b30f850ebbe28daae4bfa546cb93b4956a8795b4018f49ded5` |
| `body_fp_again.json` | `404ab4a62a7be0b4516d6cca8004766629ca8e022cd516cd2be71c16d79c2235` |
| `body_oauth.json` | `9f5c4c707b27f33f263278cae1eae560015f6c2a1c270634f8846bcba4822893` |
| `control_profile.http` | `0362dbe5b12fbf78f4440b8182344cacde641ac55714192021b9cef1b44e6012` |
| `control_roles.http` | `1c30916e233a61dd438e7a4579664bfce4825708e86ea9595000072ed18e341e` |
| `control_token.http` | `a010fa9435cfd0c3b103751d4739afd323454b00ea3f5b09bcf41bc3216a07dc` |
| `control_token_code.http` | `6b925cc82048bd4743ebaa82e3b9b2698002bd84d312f11e19be1c490bfc6a8c` |
| `control_usage.http` | `170ea8cb185bc2877fa2cf0c3df6b20fbbfb0d677a21dbae4a77733e0b3cdc0b` |
| `count.json` | `aea854e5d707d36ee87255efb89d0a9992bfb2454d785160d01c77c587baa2db` |
| `count_apikey.http` | `6632158a9f3cf3a9451cb71d9ef4e43017385e6097755144ff53e0a4f049a0a2` |
| `count_oauth.http` | `e38373252267a2fd3c8257192089a1577cbe5355ef733d1179f766fc436f6ab5` |
| `count_oauth_fp.http` | `70f57326e9df700482d683f04d9ada18947d03358f7b399103d9138784d5a30f` |
| `hello.http` | `a58379eb09dc23d51fb37676e328e371791a898878e42fd2d9cc53c62cddcd39` |
| `hello_control.hex` | `ffe9fb0f2552ad1bc062dccd86615a518101cb474292df0e1e4599a650da4ac2` |
| `hello_inference.hex` | `11b2ed08a41d9a03cdb2add752c9b0fcb9a04dfdd61f7a64afb83ed759cf2bb5` |
| `inference_apikey.http` | `d3b02de7aba2d4bc73d569790e5cfcaf1dd65b94f5312f5026dd73084fb61de9` |
| `inference_oauth.http` | `3d82f1831be68decbb02d5cc6fa564f13ffc21a072d2e9fdb72be2183e26e696` |
| `inference_oauth_fp.http` | `6f5b1e4f706b786d66d704772d8f49cceff2409bbec6cf8616f10b3cab07a07d` |
| `responses/profile.json` | `d7a6b9a21e3bfca907fbfaa1174e9eb702bc238e53a82fb0d00bbb0b6d900523` |
| `responses/roles.json` | `37c38c5aba8ccfc67152aed9b511b1e3e688b314ac9f4c3544c8402e0a7c155e` |
| `responses/token.json` | `d76c5a74acdf3855eea8c5f745de13fe13e5e66c798a0de5596c42a195c3f668` |
| `responses/usage.json` | `5793d218829234389178c83b42c23e7586c8d557dbb6ffbf7a9c542a0eca331b` |

A build that changes this manifest without a matching change here has drifted from what this page backs. Regenerate
the table after any accepted re-pin.

### What remains unmeasured

- A connector stream that runs for minutes.
- Inference requests from the interactive (`cli`) and background (`cli-bg`) entrypoints, `x-cc-atis`,
  `anthropic-usage-limit: slow`, fallback headers, `x-anthropic-additional-protection`, and the `x-stainless-helper`
  markers.
- Live acceptance by Anthropic of any request the relay emits, and any account-restriction consequence.
- Outbound gzip on the wire (gated by the exact first-party host).
- Session resumption over longer sessions. None was observed within the capture windows.
- The Console login's client id and scopes. Build 2.1.352 shows the Console sign-in address
  `https://platform.claude.com/oauth/authorize?` with a query of 44 characters and no client id, scope list or `state`
  parameter, and its code grant carries the client id `41077d10-94b8-4194-be48-d251e9eb21b4`, where the router's
  Console pairing sends the claude.ai client id and the full login scope list.
- The head of the models read. Build 2.1.352 sends `GET /v1/models?limit=1000` as its gateway model discovery under
  `CLAUDE_CODE_ENABLE_GATEWAY_MODEL_DISCOVERY=1` with an `ANTHROPIC_AUTH_TOKEN` or an API key, and no run of the capture
  tooling sets the variable, so no capture holds the read. A run of the build under the variable, with
  `ANTHROPIC_BASE_URL` at a loopback listener, carried `User-Agent: claude-code/2.1.352`, the agent that the router's
  own models read sends ([What the router sends on its own](relay.md#what-the-router-sends-on-its-own)).
- The paths under `/api/frame/` that no capture and no session sent. A session of Claude Code 2.1.327 that ran with
  `CLAUDE_CODE_ARTIFACT_ASSETS=1`, `CLAUDE_CODE_ARTIFACT_DB=1`, `CLAUDE_CODE_ARTIFACT_PRESENCE=1`,
  `CLAUDE_CODE_ARTIFACT_ROOM=1`, `CLAUDE_CODE_ARTIFACT_SHARE=1` and `CLAUDE_CODE_ARTIFACT_VERSIONS=1` in its environment
  printed the line `Artifact gates frozen` with `comments=true`, `db=true`, `files=true` and `versions=true` among its
  gates, and with `delete=false`, `room=false` and `share=false`. Without the six variables the line reads the same but
  for `versions=false`. The session sent `POST /api/frame/blob/{id}/agent-list` for the assets,
  `POST /api/frame/db/agent` for the database, `GET /api/frame/versions/{id}` for a page's versions and
  `GET /api/frame/contract/latest` ahead of its reads, and the feature listener's path rules passed each. The upstream
  answered the assets call with `403` and the database call with `404`, since the page's published version declares
  neither capability. Unmeasured are an asset call and a database call past that check. Unsent, and so unmeasured too,
  are the comment calls, since the page held no comment, and the sharing calls, since the tool offered no action that
  reads or changes a page's sharing.
- The quota-wall usage variant of token counting on the wire. The Read tool's pre-turn count is the measured one
  (`count.json` and the three `count_*.http` heads under the fixtures).
- The sign-in address of build 2.1.352 against the one that the router's pairing builds. The build shows
  `https://claude.ai/oauth/authorize?` with a query of 45 characters and no client id, scope list or `state` parameter,
  where the router's pairing builds the profile's authorize address with its client id, its login scopes and a state.
  No capture shows which of the two the upstream takes.
- The split of a request head and body between the model of a capture and the build. The beta tokens
  `per-turn-control-2026-07-01`, `mid-conversation-tool-changes-2026-07-01` and `effort-2025-11-24`, the member
  `output_config` and the adaptive thinking form stand in each inference head and body of the capture, whose runs all
  used one model, `claude-fable-5-2`, so no capture tells whether the model or the build brings them.
- The usage read under `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1`. With the switch set the `/usage` dialog opens on
  the row `Error: Failed to load usage data` and no request reaches the wire, so `control_usage.http` is the read of
  the capture variant without the switch.
- TLS record-level behavior after the ClientHello (key update, ticket handling) and the ServerHello path.
- Whether a connector answer carries the upstream's rate-limit headers, and whether the client reads them there. The
  answers that the feature listener passed back for a keyed read of an artifact's page and for a socket request, a `101`
  and a `403`, carry none.

## Re-pinning

A profile records the measured build's wire constants: its CLI user agent, its Axios user agent and the
`claude-code/<version>` agent of its profile and roles reads, the control-plane URLs, client id and login scopes, and
the TLS curves, cipher list and signature algorithms, each a field of the `Profile` value in
`crates/profile/src/lib.rs`, with the fixtures under `crates/profile/fixtures/` as its record. The router's own calls
send them: the control-plane calls go to the profile's URLs, the token call with its Axios user agent, the profile and
roles reads with its `claude-code/2.1.352` agent and the usage call, the read of the limit resets and the use of a reset
with its CLI user agent, the token exchange and the refresh carry its client id in their bodies as the authorize URL
does in its query, and the connections toward the upstream offer its curves and signature algorithms, with its cipher
list on the control plane. The client's Stainless headers and beta lists are recorded in the fixtures alone, which the
fixture suites compare against, and the relay emits none of them: headers travel as the client sends them, and the beta
edits and the restored fields are the relay's fixed rules ([The betas](relay.md#the-betas) and [The
restoration](relay.md#the-restoration)), which do not follow a newer build. Among the restored fields are the items of
the pinned build's first-party head that the restoration admits, `x-claude-1p-request-class` and the beta token
`tool-provenance-2026-10-26`, which the relay writes for each client from the first build on record with the item:
2.1.325 for the header and 2.1.318 for the token. A request the profile cannot reproduce is refused until the router
runs a build re-pinned to the client. To re-pin the profile against a new build:

1. With the build installed under `~/.local/share/claude/versions/<version>`, run
   `scripts/capture-baseline.sh <path-to-claude-binary> <output-dir>`. It refuses to start with a real
   `ANTHROPIC_API_KEY` or a real `CLAUDE_CODE_OAUTH_TOKEN` in the environment
   (`capture-baseline.sh: refusing to run with a real ANTHROPIC_API_KEY set`), where `unshare -rnm` does not work or
   neither of its mounts holds, where the client state root `/tmp/cc-capture` is a symlink or belongs to a user other
   than the caller or, under `sudo`, the invoking user (`capture-baseline.sh: the state root /tmp/cc-capture is a
   symlink or another user's, refusing to mount over it`), where the output directory lies at or below that state root,
   over which the namespace mounts a tmpfs (`capture-baseline.sh: the output directory /tmp/cc-capture/out is at or
   below the state root /tmp/cc-capture, refusing to write the capture onto its tmpfs`), where a name outside the hosts
   file still resolves inside the namespace (`capture-baseline.sh: name lookups leave the namespace, refusing to
   capture`), and where `getent` exits with a status other than 0 or 2, so the lookup check did not run
   (`capture-baseline.sh: getent exited 127, refusing to capture with name lookups unchecked`). Otherwise it re-executes
   itself in the loopback-only namespace, drives the three credential modes, the first-party override a second time, and
   a probe run without the nonessential-traffic switch past the recording receiver, records the ClientHello through the
   CONNECT receiver, and ends with `python3 -I scripts/build-fixtures.py --check <output-dir>`, exiting with that
   command's status. The system prompt the client sends embeds the current date, so a re-capture taken on another day
   differs there, and `--check` prints a bounded diff per body so that shows as a date difference rather than a shape
   change.
2. Read the diff. A header added or renamed, a beta list that changed, or a new body field is the signal that the
   client has moved past the pinned profile.
3. `scripts/capture-control.sh <path-to-claude-binary> <output-dir>` records the control plane (the code and refresh
   grants and the profile, roles and usage reads) in its two variants, with and without
   `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC`, as [The pinned client build](#the-pinned-client-build) describes. With
   `CAPTURE_BASELINE=<baseline-dir>` it ends with
   `python3 -I scripts/build-fixtures.py --check --control <variant-dir> <baseline-dir>` for each variant and writes
   each output to `<variant>/check.txt`. Without control recordings `--check` lists those fixtures under
   `not captured (control plane):` rather than failing on them.
4. Read the feature table of the `Profile` value again from the new build: its rows, the methods each row takes and the
   plane each row leaves on, which follow the client's own code for each call of Artifacts and the connectors. Then run
   `scripts/capture-feature-hellos.sh <path-to-claude-binary> <output-dir>` again, whose verdict line says whether the
   hello toward `mcp-proxy.anthropic.com` still equals the fetch path's toward `api.anthropic.com`, which the inference
   connector's use for both hosts rests on. Its socket verdict line has to read that the socket's hello still equals
   `hello_inference.hex` under the masks, which the inference connector's use for the artifact watch's socket rests on.
   Its upload verdict line has to read that the upload's hello still equals `hello_control.hex` under the masks, which
   the control connector's use for the artifacts upload rests on.
5. Land the re-pin as a change to the repository.
   `python3 -I scripts/build-fixtures.py --control <variant-dir> <baseline-dir>` writes the inference and control
   fixtures from the variant that recorded the usage read, and
   `python3 -I scripts/build-fixtures.py --count <count-dir>` writes the count fixtures. A new `Profile` value in
   `crates/profile/src/lib.rs` carries the new constants. The fixture manifest is the table under
   [The fixture manifest](#the-fixture-manifest), which the profile crate's test
   `every_fixture_matches_the_development_page_manifest` reads, so the re-pin regenerates it with the command shown
   there. The tests in the profile, relay and router crates grade the relay against the new fixtures. Until that change
   lands, the router is measured against the one profile this build carries.
6. `scripts/capture-through-router.sh` captures what the router hands its own upstream from a real paired account and
   grades it with `--through-router`. With the service stopped, take a fresh native capture on the same host and the
   same day as in step 1, export `PHOEBIS_ADMIN_SECRET=<secret>`, `PHOEBIS_CAPTURE_API_KEY=<router key>`,
   `PHOEBIS_CAPTURE_BASELINE=<baseline-dir>` and `PHOEBIS_CAPTURE_OAUTH_KEY=<router key>`, then run
   `scripts/capture-through-router.sh <path-to-claude-binary> <output-dir> <config.yaml>` as the store's owner
   (`sudo -u phoebis
   --preserve-env=PHOEBIS_ADMIN_SECRET,PHOEBIS_CAPTURE_API_KEY,PHOEBIS_CAPTURE_BASELINE,PHOEBIS_CAPTURE_OAUTH_KEY ...`),
   so that no secret stands on an argument list. `PHOEBIS_CAPTURE_OAUTH_KEY` names a pool holding exactly one paired
   OAuth account and `PHOEBIS_CAPTURE_API_KEY` a pool holding one API-key account toward `api.anthropic.com`, both
   router keys minted through the admin API ahead of time and never Anthropic credentials. The service must be stopped
   while it runs, since the capture instance opens the same store, and the store's lock file refuses a second process
   with `the data directory is locked by another process`. The lock keeps a second router off the work that the service
   does on that store: the cache warming's probes for the restored recipes, the refresh attempts on the accounts and the
   writes of the session engine's saved state, among other work. The capture instance does that work on the deployment's
   registry and ledger while it runs: its runs land in that ledger as requests answered with 400, and the receiver
   writes the body of a restored recipe's probe that comes due beside the capture's own bodies. A probe that comes due
   while the receiver records the three credential modes and the second run of the first-party override counts as a
   session of its own, so the check at the script's end stops with a line such as `holds 5 POST /v1/messages sessions,
   want 4`, and the capture is taken again. Such a body holds a prompt of a real session, so the script creates its
   output readable by the service user alone, and another user reads it with `sudo`. Each run mounts a private tmpfs
   over the client state root `/tmp/cc-capture`, so the fixture bodies keep that path and no run reads another run's
   files or a file that another user placed there. The script refuses a root that is a symlink or that belongs to a user
   other than the caller or, under `sudo`, the invoking user. Each of its client runs sets
   `CLAUDE_CODE_GATEWAY_HINT_HEADERS=1`, since the router refuses a reduced-shape request without the
   `x-claude-code-request-class` header that the switch adds ([The required
   set](client.md#the-required-set)). The script ends with `python3 -I scripts/build-fixtures.py --check
   --through-router --baseline <baseline-dir> <output-dir>`, which must print `fixtures match`. The `Content-Length`
   and `account_uuid` masks are the only differences the check allows, and it treats the billing fields,
   `x-client-request-id`, `x-claude-1p-request-class` and the beta token `tool-provenance-2026-10-26` that the relay
   restores on a reduced-shape request as absent rather than masking them, since a field moving from absent to present
   is the restoration at work. It treats the `x-claude-code-request-class` and `x-claude-code-prompt-id` lines that the
   switch adds to a reduced-shape head as absent too, since the native capture of step 1 runs without the switch. The
   fresh capture is the baseline because a client run stamps today's date into its own system reminder, which no mask
   touches. The check re-signs every captured body through `cargo run -p phoebis-cch --example resign` unless
   `--skip-hash-check` is added by hand, so cargo must be on the host. Pair the account right before a run: the
   receiver's throwaway certificate carries `api.anthropic.com` alone, so a token refresh the router attempts mid-run
   fails at the TLS handshake and the capture fails with it.
7. `scripts/capture-count-tokens.sh <path-to-claude-binary> <output-dir>` records the client's own token count in each
   credential mode, inside the same namespace and past a receiver that answers the first request with a canned tool
   call, so the count the Read tool sends before a large file reaches the wire. `python3 -I scripts/build-fixtures.py
   --count <output-dir>` writes `count.json`, the one body the three modes send byte for byte, and the three
   `count_*.http` heads, and stops before its first write when the three bodies differ, naming the two modes and the
   first differing byte. `--check` beside it grades a new build against them.

## The documentation

The pages of this part live in this repository under `docs/site/`, with their navigation in `docs/nav.toml`. The
documentation repository, [`phoebis-project/phoebis-docs`](https://github.com/phoebis-project/phoebis-docs), holds the
site's configuration, its fonts, its scripts, its start page, its theme and its workflows. Its build copies the
`docs/site/` of each product into one tree under the product's folder, `router/` for these pages, merges the nav files
and runs Zensical over the result. The build refuses a page that no nav entry names, and its link check fails on a nav
entry whose page is gone, so a page that is added, renamed or removed changes `docs/nav.toml` in the same pull request.

From a checkout of `phoebis-docs`, with a checkout of each product beside it, one command assembles the tree, serves it
and assembles again when a page changes:

```sh
python3 scripts/preview.py --checkout router=../phoebis --checkout companion=../phoebis-companion --checkout proxy=../phoebis-proxy
```

The build a pull request gets is the strict one, which a warning fails, with two checks behind it: the link check over
the built site and the prose check over the assembled pages. The README of `phoebis-docs` holds the commands of that
build and of the two checks, with the version of Zensical the workflow pins, so a local build passes or fails as the
workflow's does. The assembly writes `build/`, and the build writes `build/site/`. The two checks are arms of
`scripts/check-site.py` in `phoebis-docs`. They print one line per problem, exit 1 on any and 2 on a usage error:

- `links` walks the built site for an internal link or an image that resolves to nothing, for a fragment that names no
  heading or anchor on the page it lands on, for a `url()` or an `@import` of a style sheet that resolves to nothing and
  for the name of one of Google's two font hosts in any file of the built site.
- `prose` holds the site's prose to its mechanical rules, by path or, with no path, over each page of the build tree and
  the README of `phoebis-docs`: a bare `api_key` outside a code span, an em-dash or an en-dash, a line over 120 columns
  that is not a table row, a semicolon on a prose line, and a word from its list of words no page carries. It reads no
  fenced block, counts a line's columns as the line is written, and drops code spans and HTML comments before it looks
  for the four others. The workflow hands it the README of each product too, and `python3 scripts/check-site.py prose
  ../phoebis/README.md` reads this repository's.

The checks that compare a page with the code stay in this repository. From the repository root:

```sh
python3 scripts/check-docs.py check-config
python3 scripts/check-docs.py client
python3 scripts/check-docs.py codes
python3 scripts/check-docs.py example
python3 scripts/check-docs.py hrefs
python3 scripts/check-docs.py schema
python3 scripts/check-docs.py unit
```

They read files and print one line per problem, exit 1 on any and 2 on a usage error, and fail on a source shape they
cannot read rather than dropping it:

- `check-config` compares the lines the binary's `check-config` arm prints with the list under
  [Commands](installation.md#commands) on Installation.
- `client` compares the proxy listener's route table with the table on [The client](client.md#what-the-proxy-accepts),
  so a route added or removed in the router fails the workflow until the page follows.
- `codes` compares the refusal codes the `x-phoebis-error-code` header carries on the proxy listener and on the feature
  listener with the table under [Refusal codes](client.md#refusal-codes) on The client.
- `example` compares the installation page's quoted example with `deploy/config.example.yaml`.
- `hrefs` compares each documentation link that the console builds, and the address in `deploy/phoebis.service`, with
  the pages: the page stands in `docs/nav.toml` and its file under `docs/site/`, and an anchor is the id of a heading on
  that page.
- `schema` compares the schema versions the operations page states with the last step of the registry's and the ledger's
  migration tables.
- `unit` compares the installation page's quoted unit with `deploy/phoebis.service`.

`bash scripts/tests/check-docs.sh` runs the checker's own cases against throwaway trees, and the favicon case at the end
against the real one, so the checker fails on what it exists to catch.

`bash scripts/tests/launch-script.sh` takes the launch script from its block on [claude.ai
features](claude-ai-features.md#the-launch-script), which is the script's one copy, and runs it under `sh` with the
host's curl. It needs `openssl` beside `python3`, since at its start it makes a CA with the router's name constraint and
a leaf under that CA. Loopback stubs play the router's download of that CA's certificate, three states of the proxy's
address, a proxy that reaches a TLS stub under the CA, and a stand-in of the router's feature listener, which also
answers on `::1`, at the download's port and at its own. The three states are a port where nothing listens, a proxy that
answers the `CONNECT` with `403`, and a proxy whose upstream is down, and in each of them the script has to stop with
the message of that state and print no other line. Seven more cases show that a sound proxy gets the script as far as
the client's start, that a fingerprint of another value stops the start at the compare, that an empty `ROUTER_KEY` stops
it ahead of the fetch, that a `.curlrc` in the user's home leads no probe, that a start sets a state directory that
stood at mode `0755` to `0700`, that a start writes nothing through a link at a name that carries its process id, and
that a start puts the env file in place of a link at `claude-env.sh` that leads to a directory. One more shows that a
redirect stops the start where one address family reaches the router and the other reaches another peer. Another shows
that a redirect under `PRIVATE_HOSTS=no` names the family over which nothing answered, `ipv4` or `ipv6`, in a notice and
still starts the client, and that a start whose two families reach the router prints the client's line alone. The
script's curl calls read no `.curlrc`, so the test leads curl through a stand-in that adds the test's `--connect-to`
rules and stops where they lack the rule that keeps a connection on loopback, and no connection leaves loopback.

Under `PRIVATE_HOSTS=yes` the script meets stand-ins of `sudo`, `unshare`, `mount` and `setpriv`. The test stops ahead
of its first case where the `PATH` it hands the script finds one of the four tools ahead of its stand-in, since a `sudo`
that asks for no password would then run the script's root part as root. Ten cases there show that the client gets the
caller's variables, umask and arguments, with none of the arguments on `sudo`'s command line and no `SUDO_UID` in its
environment, that a bind that fails stops the start ahead of the second run, that `SETUP=proxy` reads no word of the
input, that the private hosts file holds the machine's lines less the two feature names, that a caller's marker word
outside that road reads no file, that a start with the marker word beside a file outside the state directory stops and
leaves the file unread and in place, that a file of another owner behind a link of the state file's form stops the start
the same way, and that no variable of the calling shell makes the second run remove a file. The case of the other peer,
and the sides of the notice's case where IPv6 reaches the router, need `::1` on the loopback interface, the case of the
private file needs a user namespace that the host grants to a user without privileges, and the case of a file of another
owner needs a harness user that does not own `/etc/hostname`, as root does. Where a run lacks what one of the four
needs, that case prints one line and does not run. With `LAUNCH_SCRIPT_REQUIRE_NAMESPACE=1` in its environment, as the
`Documentation` workflow sets it, the test fails where the case of the private file did not run.

### Links to another product

A page of this part links to a page of the companion or the proxy with a relative path through the built tree, such as
`../companion/install.md#configure`, and their pages link here the same way. The strict build checks the page and the
anchor, and a failure names the linking file with its product's folder. A page links to a file outside `docs/site/` by
its address on GitHub.

The three folder names, `companion`, `proxy` and `router`, are therefore a contract between the repositories, and so is
each page and each anchor of this part that another product links to. A change to such a target stays green in one
repository at a time under two rules:

- A heading that another product links to keeps its anchor when its text changes, through an explicit id on the heading,
  as `## Upgrades and renewals { #upgrades }` on the operations page has one.
- A page or an anchor that is renamed or removed goes in three steps: the new target beside the old one, then the links
  in the other repository, then the removal of the old one.

Each step waits for the green `Documentation` run on `main` of the step before it, since a build reads the other
products at their newest green commits. The green run of that step's pull request does not count, since the build reads
the runs that a push to `main` started.

The site's mark and favicon belong to the same contract. They are this repository's `docs/site/assets/favicon.svg`,
`docs/site/assets/phoebis-router-light.svg` and `docs/site/assets/phoebis-router.svg`, which the site's configuration
and its theme name under `router/assets/`, so each of the three keeps its path.

## Continuous checks

Two GitHub Actions workflows run on every pull request and every push to `main`. `Tests` runs the `rust` and `web` jobs
of [The tests](#the-tests), the `reference` job, and a fourth job, also named `Tests`, that reports what the three
did, a canceled or skipped job included. This fourth job is the one check to read ahead of a push or a merge. The
`web` job runs the console's build, `check-build`, lint and unit tests. The `reference` job builds the console and runs
the reference smoke in headless Chromium. The smoke and the mock pass run on a developer's host before a merge, since on
the hosted runner they run past the `web` job's cap. A newer push to a pull request cancels its older run.
`Documentation` runs the checks that compare a page with the code and calls the build workflow of the documentation
repository, which builds the site with this repository's pages at the run's commit
([Publishing the site](#publishing-the-site)). The third workflow, `Release`, runs on a release, a manual dispatch, and
a pull request that touches the image's or the binary's inputs ([Releasing](#releasing)). A fourth workflow, `Audit`,
checks `Cargo.lock` and `web/package-lock.json` against the published advisories on a weekly schedule and on a change of
either file, and no push or merge waits for it. The four are separate workflows, so a failed test never blocks the
site's build.

Beside the commands of [The tests](#the-tests), the `rust` job runs the router's four cases that need root in a step of
their own. Each hands a file to another uid, so the workspace's run leaves it out as ignored. A developer can run the
four without root in a user namespace. That needs `newuidmap` (Debian's package `uidmap`), a range for the user in
`/etc/subuid` and in `/etc/subgid`, and a user namespace that the host grants to a user without privileges:

```sh
PHOEBIS_SKIP_UI_BUILD=1 unshare --map-root-user --map-auto \
  cargo test --workspace --locked --test backup --test init --test recover_key -- --ignored
```

The release workflow's jobs run with a read-only token except `build`, which writes packages, `publish`, which writes
packages, the release's archives and the attestations of the archives and the image under the run's own identity, and
`smoke`, which reads packages.
The `Audit` and `Tests` jobs read alone, and so do the jobs of `Documentation`. Its last job starts the deploy with a
GitHub App's token that is scoped to the Actions of the documentation repository, and the job that writes to Pages runs
in that repository.

## Publishing the site

The `Documentation` workflow runs on every push to `main` and every pull request, in three jobs. `checks` runs
`scripts/tests/check-docs.sh`, `scripts/tests/launch-script.sh` and the seven checks under `scripts/check-docs.py`.
`site` calls the build workflow of `phoebis-docs`, which checks out this repository at the run's commit, `phoebis-docs`
at `main`, and the companion and the proxy each at its newest commit on `main` whose `Documentation` run ended green,
and runs its scripts' cases, the assembly, `zensical build --clean --strict`, the link check and the prose check. The
built site holds the pages of each product, so the build uploads it as an artifact in one run alone, the `Deploy` run of
`phoebis-docs` that publishes it. On a pull request the run's commit is GitHub's merge of the pull request into its base
branch, so the build reads the pages as they stand once merged. `start-deploy` runs on a push to `main` once both passed
and starts the `Deploy` workflow of `phoebis-docs`.

The two jobs that reach another repository each use a token of a GitHub App, under a credential of their own. The build
reads the four repositories, and the `Documentation` runs of the companion and the proxy, with the read credential: the
organization holds its client id as the variable `DOCS_APP_CLIENT_ID` and its private key as the secret
`DOCS_APP_PRIVATE_KEY`, each open to the four. Where either is not set, the build uses the job's own token. A pull
request from a fork gets no secret and builds on that path. `start-deploy` writes to the Actions of `phoebis-docs` with
the start credential. The organization holds its client id as the variable `DOCS_DEPLOY_APP_CLIENT_ID`, and each product
repository holds its private key as the secret `DOCS_DEPLOY_APP_PRIVATE_KEY` of the environment `docs-deploy`. That
environment allows `main` alone, so a workflow on another branch gets no key. The job runs in the organization's
repository alone, so a fork's own `main` starts nothing. Where a half of the start credential is not set, the job fails
with a line that says which.

The site deploys from `phoebis-docs` alone. Its `Deploy` workflow runs on a push to its `main`, on a manual start and on
the start a product's push sends. It builds `phoebis-docs` at `main` and each product at its newest commit on `main`
whose `Documentation` run ended green, and deploys to Pages. A commit of this repository that fails a job of
`Documentation` is therefore not published: a deploy builds these pages from the last commit that passed. No build of
the companion or the proxy reads the failed commit either, with one exception: a product with no green run, the case
later in this paragraph. A run that is still in progress when a deploy starts gets about five minutes to end. A run that
failed for a reason outside its commit, such as a link to a page that the other product's newest green commit does not
hold yet, stays red until someone starts it again, and its last job then starts the deploy. Where a product has no green
run on `main` among its 100 newest, the deploy stops and the site keeps its last state, and the `Documentation` runs of
the other products and the pull requests of `phoebis-docs` read that product at `main`. The README of `phoebis-docs`
holds the rules in full. The deploy job runs only from `main`.

## Releasing

A GitHub release publishes the container image and a static binary per Linux architecture. The `Release` workflow runs
on a published release, on a manual dispatch, and on a pull request that touches the image's or the binary's inputs
(`.cargo/config.toml`, `.dockerignore`, the workflow, `Cargo.lock`, `Cargo.toml`, `Cross.toml`, the Dockerfile,
`LICENSE`, each crate's manifest under `crates/`, `deploy/compose.yaml`, `deploy/config.container.yaml`,
`rust-toolchain.toml`, `scripts/third-party-licenses.py`, the manifest of `tests/fake_upstream`, and `web/.nvmrc`,
`web/package-lock.json` and `web/package.json`). It runs on no push, so a change to another file gets its release build
with the next dry run or release, and `Tests` covers it until then. To release:

1. Resolve the Dockerfile's three pinned digests again on the day of the release: the node stage's, the builder stage's
   and the runtime base's, each under the tag its comment names. `docker buildx imagetools inspect <tag>` prints the
   tag's current digest. Where one moved, write the new digest into the `FROM` line and the day into the comment above
   it, and commit the change to `main`. For a release on a later day than the dry run of step 3, resolve the digests
   again, and a tag that moved by then takes a new commit and a new dry run. A base update reaches a published image
   with the next release and no earlier, and a version tag stays on the one build its release made.
2. Set `[workspace.package].version` in `Cargo.toml` to the version (`X.Y.Z`, or `X.Y.Z-rc.1` for a prerelease), and
   rename the changelog's `## Unreleased` heading to `## X.Y.Z` or write that section where no change opened one. The
   version change moves `Cargo.lock` too: run `cargo update --workspace` to write it and commit both files with the
   changelog, since each build runs with `--locked`. The captured answers of `GET /admin/settings` and
   `GET /admin/system` hold the version as well, so run the admin capture,
   `PHOEBIS_WRITE_FIXTURES=1 cargo test -p phoebis-admin --test fixtures`, and after it the mock sync,
   `npm run sync-mock` from `web/`, as [The fixtures](#the-fixtures) describes. Add the three files that the two runs
   move to that commit: `web/src/mock/generated/fixtures.ts`, `web/test/fixtures/settings.json` and
   `web/test/fixtures/system.json`. Then merge that one commit to `main`. The changelog's heading and the release's tag
   are the version exactly as this step sets it, a suffix included: `## X.Y.Z-rc.1` and the tag `X.Y.Z-rc.1` for a
   prerelease. A version with a suffix is a prerelease: its image takes none of the tags `X.Y`, `X` and `latest`, and
   step 3 creates its release as a prerelease.
3. Run the manual dispatch below as a dry run on the head of `main` once the changes of steps 1 and 2 are on it, and run
   it for a release with no moved pin too. Then create the release on GitHub with the tag `X.Y.Z`, no `v` prefix, at the
   commit that the dry run proved, with the version as its title and a link to the changelog page in its notes. Create
   the release of a version with a suffix as a prerelease. Publishing it starts the workflow.
4. On each event the workflow's guard refuses a workspace version that is not `X.Y.Z` or `X.Y.Z-suffix`, a number with a
   leading zero and a suffix with an empty part among them
   (`Cargo.toml states a workspace version that is not X.Y.Z or X.Y.Z-suffix`). It refuses a version of that form past
   128 bytes too (`Cargo.toml states a version of more than 128 bytes, which an image tag cannot hold`). On a pull
   request and on a dry run it refuses a changelog with no section for that version
   (`docs/site/changelog.md has no '## {version}' section for the workspace version`), so the dry run of step 3 shows a
   missed heading before the release exists. On a release it refuses the release before anything builds when the tag has
   another form (`release tag '{TAG}' is not X.Y.Z or X.Y.Z-suffix`), differs from the workspace version
   (`release tag '{TAG}' differs from the workspace version '{version}' in Cargo.toml`), or has no section in the
   changelog (`docs/site/changelog.md has no '## {TAG}' section for this release`). It refuses a release whose
   prerelease mark disagrees with its tag too: a tag with a suffix on a release that is not marked as a prerelease
   (`release tag '{TAG}' has a suffix, and the release is not marked as a prerelease`), and a tag with no suffix on a
   release that is marked as one (`release tag '{TAG}' has no suffix, and the release is marked as a prerelease`).
   Otherwise it builds `linux/amd64` and `linux/arm64` on native runners and pushes each by digest, and runs each image
   on a runner of its own platform through `--version` (which must print `phoebis {VERSION}`), `check-config` against
   `deploy/config.container.yaml`, a container that the smoke starts through the shipped `deploy/compose.yaml` in a
   compose directory that `init --container` writes from the image, and that must reach `healthy` within 30 seconds with
   no warning of the store on the data directory, answer on the published proxy and metrics ports, serve the built
   console (the page from the admin listener is not the placeholder and one of its assets is served) and the API
   reference page with a document of OpenAPI 3.1.0 holding the admin listener's paths, answer `phoebis status` inside
   the container with a first line ending in `, ready`, take a `phoebis backup` onto the volume and stop within the
   40-second grace period, and a second container under a certificate pair the smoke generates, whose certificate
   verifies the console over TLS. Beside the images it builds the console and checks its bundle with
   `scripts/check-build.mjs`, failing before the static binaries build.
   Then it builds a static binary for `x86_64-unknown-linux-musl` and `aarch64-unknown-linux-musl` inside the `cross`
   tool's images (`cross` 0.2.5, the console embedded as built), runs each on its own platform (`--version`, a static
   link check, an embedded bundle, `init --non-interactive` and `check-config` in a temporary directory) and packs it
   with the license and `THIRD-PARTY-LICENSES.txt` as `phoebis-{VERSION}-{TARGET}.tar.gz`.
   `scripts/third-party-licenses.py` writes that file after the build of each binary, and the image's builder stage runs
   the script for the image. The `cross` images install clang, cmake and libclang without tzdata's time zone prompt, so
   the build runs through rather than waiting for an answer. Once every smoke passes it
   checks that the archive of each target is among the downloaded ones, that the version's own tag is among the tags to
   write and that the pushed digests make a manifest list with amd64 and arm64, and it writes no tag where one of the
   checks fails. It writes no tag either where the version's tag holds another list in the registry, so a second run
   that built the images again leaves a released version as it is. Directly ahead of the tags it reads the release
   again, and it writes no tag where the release is gone or a draft, where its tag or its mark differs from the
   published one's, or where the tag is gone or names another commit than the run's. Behind the check of the archives
   and ahead of each other check, it attests the provenance of both archives, so a failed attestation of them leaves no
   tag and no archive on the release. It then publishes the run's list at `ghcr.io/phoebis-project/phoebis` under
   `X.Y.Z`, `X.Y`, `X` (from major 1), `latest` and `sha-<short sha>`, with none of `X.Y`, `X` and `latest` for a
   prerelease. Behind the tags it attests the provenance of the image's manifest list, and a failed attestation of it
   leaves the tags with no statement and no archive on the release. Last, it uploads the two archives with `SHA256SUMS`
   to the release. The Dockerfile pins the image's node stage, its builder stage and its runtime base by digest, each
   with its tag and the day it was resolved in the comment above its `FROM` line.

`scripts/third-party-licenses.py <target>` prints the notices of the third-party code for one target. It reads the
crates of the router's dependency graph with the license files of their sources, the table in the script, and the list
of the console's packages that `npm run build` writes to `web/dist/third-party-licenses.txt`, so it runs from the top of
the tree after that build. A crate or a package of the console that ships no license text needs an entry in the table,
under its name. Without one the script prints no notices and ends with
`{name} {version} has no license text, and the table has no entry for it`. The `rust` job of `Tests` runs the script for
`x86_64-unknown-linux-musl`, so a pull request that adds such a package fails there. The table also holds the texts of
what the toolchain links, such as musl and the packages of the standard library, so check them again with each new
channel in `rust-toolchain.toml`.

A failed smoke, of the image or of a binary, or a failed bundle check leaves untagged digests in the registry, no tag
and no archive on the release. A failed guard builds nothing and pushes nothing, and on a release the published release
and its tag exist when the guard fails. A release whose run fails for a reason in its commit keeps its tag on that
commit, and the correction ships as the next patch version, whether or not an image tag or an archive of the version is
public: the repository is public, so GitHub serves the tag and its source archive from the publication on, and a reader
who took them keeps that tree under the version. The same holds where the tag stands at a commit of another version: the
guard refuses the release, the tag stays on that commit, and the next patch version is released from the right commit.
The changelog section of the failed version stays as the tree at its tag holds it, and the next patch version gets a
section of its own. A release that the guard refuses for its prerelease mark is deleted alone, and its tag stays on its
commit. A release is then created again for that tag with the right mark, and its publication starts a new run. A second
start of the first run does not help, since that run reads the first event, and a changed mark starts no run. Where
GitHub refuses the second release for the kept tag, the release ships as the next patch version. A manual dispatch
(Actions, Release, Run workflow) is the dry run: it builds both platforms and runs the smoke checks without pushing. Run
it on `main` after a change to one of the image's or the binary's inputs, since a pull request builds the amd64 side
alone, and ahead of each release. The package is public, so a pull needs no login, and GitHub does not let a public
package become private again. The image name is derived from the repository that runs the workflow, so a renamed
repository publishes under its new name without a workflow change. A change that an operator sees writes its entry under
`## Unreleased`, the first section of the [changelog](changelog.md), and step 2 renames that heading to the version.
