# Phoebis Router web UI

The admin console for Phoebis Router: a self-hosted gateway that sits in front of Claude Code sessions, holds several
accounts, groups them into pools, issues keys, and records per-request statistics. The router's build embeds the bundle
(`crates/ui`) and serves it from the admin listener, where the console reads and writes the admin routes through
`HttpApi` in `src/api/http.ts`. `src/api/` also defines the response types, their decoders, and the `Api` interface.

`MockApi` in `src/mock/index.ts` implements the same interface from fixture data, for the mock's browser pass, the
smoke checks, the unit tests, and work on a view without a router. It is chosen only when `VITE_PHOEBIS_MOCK=1` is set
and never ships in the served bundle. A seeded pseudo-random generator produces seven days of quota history and a day
of request logs. The seed of the request logs reads the hour of the load, so charts look the same on each reload within
that hour. The mock refuses what the router refuses for the inputs the forms bound, in the route's own wording, so a
form that drifts from its route fails against the mock as well.

## Run it

```sh
npm install
npm run dev                        # http://127.0.0.1:5173, /admin and /api-reference/openapi.json proxied to a router
                                   # on 127.0.0.1:8081
VITE_PHOEBIS_MOCK=1 npm run dev    # the same page against the mock; sign in with the secret admin
npm run build                      # typecheck, then bundle into dist/
```

The other scripts:

- `npm run build:mock` bundles the console with the mock into `dist-mock/`.
- `npm run e2e` runs the browser pass against a running router ([e2e/README.md](e2e/README.md)).
- `npm run e2e:mock` runs `build:mock`, then the browser pass against that bundle on a loopback port. Its shots go to
  `PHOEBIS_SCREENSHOT_DIR`, or to `phoebis-screenshots` under the system's temporary directory when that is unset.
- `npm run e2e:reference` runs the browser smoke of the API reference page against `dist/`, so it needs a build first.
- `npm run e2e:styles` runs `build:mock`, then `e2e/styles.mjs`, which compares the computed style of every element each
  state draws, in both themes and under both palettes, against a baseline the same script writes. Pass the file as
  `npm run e2e:styles -- --baseline <path>`, with `--write` to write it.
- `npm run lint` runs ESLint over the sources, the tests, the smoke checks, the browser pass and the scripts.
- `npm run preview` serves `dist/` through Vite.
- `npm run smoke` mounts every view in jsdom against the mock and checks what it draws, or only the views listed in
  `SMOKE_ONLY`, a comma-separated list of view paths such as `/keys,/sessions`, and a path that no block names fails the
  run. A run that holds several views starts one runner per view side by side and prints each view's lines together.
  `SMOKE_JOBS` caps the runners, one per core by default, and `SMOKE_JOBS=1` keeps the run in one process.
- `npm run sync-mock` regenerates the mock's fixture module from the admin fixtures (see below).
- `npm test` type checks the TypeScript files under `smoke/` and `test/`, builds the test bundle and runs the unit tests
  under `test/`.

The console needs Node 26 or later (`.nvmrc` and the `engines` field say so). The dependency list is
`@scalar/api-reference` (the API reference page), React 18, react-router-dom 7 and Recharts. The styling is plain CSS
with custom properties.

## Where the mock's data comes from

`src/mock/generated/fixtures.ts` is written by `npm run sync-mock` from the admin fixtures under `test/fixtures/`,
which the Rust harness captures from the real routes (`PHOEBIS_WRITE_FIXTURES=1 cargo test -p phoebis-admin --test
fixtures`). `src/mock/samples.ts` decodes one row of each fixture with the console's own decoders, and the
hand-written story literals under `src/mock/` start from that sample and override the values the story needs. A
field the router adds therefore reaches the mock with the fixture's value on the next sync; a field it drops
fails the type check wherever the story still names it. A row that keeps one of a sample's nested objects has to
copy it before writing into it, or every row built from that sample writes through the same object
(`operations.ts` sets `pin.keepalive.nextProbeAt` in place; nothing is shared today because every literal
overwrites its nested objects). `test/mock-sync.test.mjs` fails `npm test` when the generated file is stale or
when what the mock answers for a route differs in shape from what the decoder reads off the fixture, which is
what holds the rows a fold computes rather than spreads (`buildRequestEvents`, `getOverview`, `groupOf`, and the
quota history's `sawtooth`) to the fixtures' shape.

`test/fixtures/routing/walk_steps.json` lists every step id a decision's walk records with the verdict words the engine
writes for it, and the three words a partition fact carries in place of a count. `PHOEBIS_WRITE_FIXTURES=1 cargo test -p
phoebis-routing --test walk_steps` writes it from the routing crate's table, which the recorder asserts each step
against, and the same test run without the variable fails when the file differs from the table. The recorder does not
see the refusal record's two steps, so the test checks those two against the table itself. `test/decisionStrip.test.mjs`
reads the file and fails `npm test` when a step lacks its station or its name, a verdict its tone, or a partition value
its word or its tone, and when the console's station table names a step the file does not list. Beside it,
`test/fixtures/routing/walk_steps_v1.json` is the frozen copy of the table version 1 records were written against,
with the `cool` step, which the legacy station map that draws a version 1 record is held to. Nothing regenerates it.
`npm run sync-mock` reads only the files directly under `test/fixtures/`, so it skips this subdirectory.

To add a route: capture its fixture in the Rust harness, run `npm run sync-mock`, write its decoder in
`src/api/decode.ts` and its `Api` method, add a `SYNC` row for it in `test/mock-sync.test.mjs` (the test names
the fixture that lacks one), and back it in `MockApi` from a story row that spreads its sample.

## What is in the mock

- Light, dark, and system themes, switchable from the top bar and stored in `localStorage`.
- Body capture is a pool setting in hours, which every key in the pool inherits unless it sets an override of its own
  or turns capture off for itself; the keys table shows the effective value and marks the inherited ones.
- Views for the dashboard, quota, accounts, pools, keys, guardrails, request logs, analytics, sessions, settings, the
  routing log and the meter. The sidebar lists the last two under Diagnostics, while the expert view is on or one of
  them is open. What the router holds is an account everywhere: the code, the API, the fixtures, the copy and the
  `/accounts` route. "Upstream" names the provider's host and the party that answered a request.
- The sessions view is one table of the sessions the router lists, whether or not a cache-keepalive companion registered
  for them. Each row carries its ledgered request count and last request, and the Companion column, which the Columns
  control shows, reads reporting, silent with the time since, or none. A row with no companion also says when it drops
  off the list, in a muted line under the last-used time. The Model and Account cells show the main agent's pin plus a
  "+N" badge for the agents pinned elsewhere, since subagents on another model may sit on another account.
- A session row expands into the session's facts (when it was created among them), its routing, a table of its agents
  and a "Cache warming" part that opens on a click. That part lists each agent's TTL, last request, last probe, next
  probe and recipe state, with the reason a held probe is not scheduled. An agent still waiting on the first stream
  event of its own request is armed with no time yet, and its next probe reads "on first stream event". A session whose
  companion went silent keeps its recipes and is probed under the pool's idle window. Once that runs out the router
  discards the prompts and the row reads "no recipe". A session also reads "no recipe" where no companion registered it,
  its pool keeps no caches warm, its key permits no warming, its companion switched the warming off, or no agent left a
  prompt to replay, and the expanded row says which cause holds.
- Each session row carries an overflow menu that opens analytics and the request log filtered to that session, and the
  routing log on that session around its last activity. Analytics reads the session from a `session` query parameter
  and shows it as a removable chip. A session with no ledgered request offers the analytics and request log items
  disabled.
- A "Cost reference" link stands on the Sessions page, on the Dashboard's "7d remaining" card, on cards of the Analytics
  page's Burn tab, and in the pool dialog at "Warm sessions" and at the cache TTL's "Write cost". Its dialog has three
  tabs: the windows by subscription tier with the peak band, the share of a window that a token count spends on each
  model, and the API list prices.
- The serving attempt of a request carries a cache diagnostics reading: why the prompt-cache prefix did not hit, and for
  a divergence, the part of the prompt it broke at. The request detail shows it, and the analytics Cache tab breaks the
  reasons down for the selected range and group-by. That tab and the Dashboard's Sessions card count the requests whose
  prefix expired between turns: the cache entry was past its lifetime, the request read under half of the previous
  prompt's size from the cache, and no divergence was diagnosed. The Cache warming tab counts wasted probes, the ones no
  real request came back for, split by why they were wasted.
- The attempts column in the request log counts the attempts of a request that took two or more, with the trail of
  badges on hover, one badge per attempt reading "account status" in the order the router tried them.
- Long forms open as a sectioned dialog: a rail of groups beside one group's body, one group shown at a time. The
  guardrail, key and pool dialogs use it, and small dialogs keep the plain `Dialog`.
- A key always belongs to a pool: the key dialog preselects one and locks it when opened from a pool, and the pool
  dialog's key rows offer "Move to…" and "Revoke" rather than a plain remove.
- Analytics percentiles are read from per-hour latency histograms (84 log-spaced buckets, `src/lib/histogram.ts`)
  merged over the selected range, so the percentile labels carry a "±1 bucket" hint on hover.
- The analytics view carries a sticky filter bar and, under it, a sticky tab strip that shows one section at a time.
  The URL hash names the chosen section (`/analytics#cache-warming`), and an address with no hash, or one naming no
  section, opens on Traffic. The filter bar's height is measured, so the strip docks against it.
