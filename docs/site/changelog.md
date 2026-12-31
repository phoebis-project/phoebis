# Changelog

This page is for the operator reading what a release holds before an upgrade, with one section per release starting at
the first release, 0.1.0.

## Unreleased

- The release builds its bundled SQLite without SQLite's memory statistics, which take one lock of the whole process at
  each allocation and which nothing in the router reads. A build from source takes the same setting from
  `.cargo/config.toml` ([Build](installation.md#build)). An operator who builds with `LIBSQLITE3_FLAGS` set in the
  environment keeps that value, and the setting then does not apply.
- A SIGTERM or an interrupt, such as Ctrl-C, that arrives inside the start waits for the start's end, and the router
  then drains and ends with exit status 0 ([Commands](installation.md#commands)), where the releases up to 0.5.6 end at
  once by the signal's default action or, in the container, where the router is the first process, lose the signal and
  serve until the kill. A stop inside a long walk of the ledger ([Upgrades and renewals](operations.md#upgrades)) waits
  for the walk too, and the service manager's kill bounds that wait, 40 seconds behind the stop under the documented
  service unit and the example `compose.yaml`.
- The routing log ([Routing log](console.md#routing-log)) holds the registry's changes and the settled credential
  refreshes of the last seconds ahead of a clean stop, such as the pause of an account right before a restart. The
  releases up to 0.5.6 read the registry for the log every five seconds and lose what it gained behind the last read.
- A walk of the ledger ahead of the listeners ([Upgrades and renewals](operations.md#upgrades)) reads each retained
  request once. The first start of a build with a new fold rule, or a start behind an edited price list that moves a
  prompt-length threshold, therefore opens the listeners after a time that grows with the count of the requests. In the
  releases up to 0.5.6 that time grows with the square of the count.
- The shipped price table lists Claude Opus 4.7, Claude Opus 4.6 and Claude Opus 4.5 ([Pricing](statistics.md#pricing)).
  Each costs 5 dollars per million input tokens, 6.25 for a 5-minute cache write, 10 for a 1-hour cache write, 0.50 for
  a cache read and 25 for output. Their billed requests read dollars from 2026-10-01 on, the past ones at their next
  read, where the releases up to 0.5.6 read no cost for them. A pool member with a budget serves the three models
  ([Pools](routing.md#pools)), where the releases 0.5.4 to 0.5.6 read it as `budget_unknown` for a request that its
  budget counts. A running budget period counts its past requests on them at the next read, so a member can reach its
  budget right behind the upgrade. The shipped subscription cost model holds no weight for the three. An operator with a
  file at `stats.api_prices_path` adds the rows to that file, since it replaces the whole list.
- `landed_through` of `GET /admin/requests` names the newest write instant in the ledger, or the `landed_after` of the
  query where that is larger ([The ledger](statistics.md#the-ledger)), where the releases up to 0.5.6 name the newest
  one among the rows that the query's filters admit. The bound at `to` and the effect of `fixed_end` stay the same. A
  poller that passes `landed_through` back as `landed_after` under the same filters reads the same rows as before. A
  poll over a long range, such as the auto reload of the Requests view, reads the requests that landed since the poll
  before it, where those releases read each request of the range at each poll.
- The metric `phoebis_tokens_total` counts the tokens of an advisor's turns under the advisor's own model
  ([Metrics](statistics.md#metrics)), where the releases up to 0.5.6 leave them out. A scrape rises by the advisor's
  tokens, so an alert or a dashboard on the counter's rate can move without more traffic. The metric
  `phoebis_pricing_unknown_model_total` and `pricing_unknown_models` of `GET /admin/system` count a request with token
  usage once where the price entry in force lacks the request's own model or the model of an advisor's turn with a
  token, where those releases look at the request's own model alone.
- An account whose refresh token the token endpoint refused leaves the selection at the next request that selects it,
  also where the client that started the refresh had left
  ([Cooldowns and failover](routing.md#cooldowns-and-failover)). Where that client had left, the releases up to 0.5.6
  try the account first for each new session, ahead of the failover to another one, until another write of the registry.
- A `200` of the usage or the profile endpoint whose body does not parse, for example because the upstream changed a
  member of it, writes the `warn` line `a poll of the usage endpoint failed` or `a poll of the profile endpoint failed`
  and a `poll_failed` event with the status 200 ([Account states](pairing.md#account-states)). The releases up to 0.5.6
  write no line for such a usage answer and a `debug` line for such a profile answer. The account's state and the poll's
  interval stay as they are.
- A confirm of a pairing (`POST /admin/oauth/sessions/{id}/confirm`) that arrives ahead of the callback, or while the
  router still exchanges the code, answers `409 pairing session has no exchanged credential`
  ([With curl](pairing.md#with-curl)), where the releases up to 0.5.6 answer `409 pairing session already consumed`. The
  session stays usable, as before: it takes its callback, and a confirm behind the exchange completes the pairing. A
  confirmed, canceled or failed session, and one that another confirm holds, still answers
  `409 pairing session already consumed`.
- A request whose lookup of the upstream's host finds no address stays on its account
  ([Cooldowns and failover](routing.md#cooldowns-and-failover)). The router looks the host up once more after about a
  second and answers `502 upstream_unreachable` where that try fails too. The releases up to 0.5.6 move the request to
  the next account and answer `503 accounts_unavailable` where each lookup fails. The `warn` line of the failed request
  reads `the upstream did not answer` and names the host in its field `failure`, where those releases write
  `the upstream host does not resolve`.
- A new connection to the upstream tries each address that the lookup of the upstream's host answers, in the lookup's
  order, until one takes the connection. A router on a machine with a global IPv6 address whose network refuses outgoing
  IPv6 therefore reaches the upstream over IPv4, where the releases up to 0.5.6 try the first address alone and answer
  `502` to each request. The bound of 10 seconds on the connect and the TLS handshake
  ([The relay's waits](relay.md#the-relays-waits)) covers the tries together, so a first address that neither takes nor
  refuses the connection still spends the whole bound.
- A prompt past the standard context that needs usage credits gets the upstream's own `429`, whose message names the
  credits. The router cools no account for it and tries no other one
  ([Cooldowns and failover](routing.md#cooldowns-and-failover)). The releases up to 0.5.6 cool each OAuth account of the
  pool in turn and answer `429 accounts_exhausted`, to the pool's other sessions too until a cooldown ends.
- The restored `cc_prev_req` names the last whole answer of a conversation turn, a request of the class `main`,
  `subagent` or `workflow` ([The restoration](relay.md#the-restoration)). An answer that is cut short or ends with an
  error leaves the stored id as it was, and so does an answer of another class, such as an auxiliary call. The whole
  answer of a compaction clears the id that its account holds, so the next turn's line on that account carries no
  `cc_prev_req`. The releases up to 0.5.6 name the last answer that the client got the head of, whatever its class and
  its status.
- A keepalive probe that the upstream answers with a `5xx`, or with a `200` that names no cache read and no cache write,
  refreshes no pin. `warm_until` of `GET /admin/sessions` and of the companion's reads
  ([The companion routes](relay.md#the-companion-routes)) stays at the last real refresh plus the cache TTL, so a
  shedding round ([Moves](routing.md#moves)) reads the pin as cold from the expiry of its cache entry on. In the
  releases up to 0.5.6 such a probe extends `warm_until`, and the round reads the pin as warm past that expiry.
- The session memory ([The restoration](relay.md#the-restoration)) gives no `cc_prev_req` and no earlier message id to a
  session's first turn on an account that was deleted and created again under its id, or on an API-key account that took
  another key, by an edit or behind a disconnect. The releases up to 0.5.6 give that turn the ids that the earlier
  account or the earlier key left. Behind the upgrade the memory gives neither to the first turn of each running session
  on each account, once, since a record that those releases saved does not say which account or key wrote it.
- With a pool's `thinking_diagnostics` on, the token `thinking-binding-controls-2026-08-01` that the router adds to the
  `anthropic-beta` line goes right ahead of `extended-cache-ttl-2025-04-11` ([The betas](relay.md#the-betas)), and the
  token `cache-diagnosis-2026-04-07` that it adds under `cache_diagnostics` goes behind both, as in the first-party list
  of the pinned Claude Code build. The releases up to 0.5.6 write the thinking-binding token behind an
  `extended-cache-ttl-2025-04-11` that the client sent. They write the cache-diagnosis token ahead of the
  thinking-binding one and of an `extended-cache-ttl-2025-04-11` that the router adds.
- The router's own models read for an API-key account
  ([What the router sends on its own](relay.md#what-the-router-sends-on-its-own)) carries `x-api-key` as its third
  header, behind `User-Agent` and `anthropic-version`, as the pinned Claude Code build does in its gateway model
  discovery. The releases up to 0.5.6 send it as the first. The read for an OAuth account stays as it is, with
  `Authorization` first.
- The routing log's `reservation_expired` event ([Moves](routing.md#moves)) names the word `transport_error` for a
  request bound to its account whose upstream `429` comes in a content coding that the router cannot decode, where the
  releases up to 0.5.6 name `refused`. The client gets the `502` `upstream_undecodable`, as before.
- A request whose wait for a slot ran out ([In-flight caps](routing.md#in-flight-caps)) gets `429 accounts_at_cap` with
  a `Retry-After` of at most 19 seconds also where another account of the pool is cooled or stands at a line of the pool
  ([The ceiling line and the Fable line](routing.md#the-ceiling-line-and-the-fable-line)). The releases up to 0.5.6
  answer `429 accounts_exhausted` beside the cooled account and `429 accounts_protected` beside the one at the line,
  each with a `Retry-After` to the end of that cooldown or window, which can lie days ahead. A request that tried an
  account without a rejection of the model, while another account rejected it, gets `accounts_at_cap` too where it
  waited for a slot alone. Those releases answer it `404 model_rejected`. In both cases a request that dialed an account
  gets `503 accounts_unavailable`.
- A session that a failover takes off its account comes back with its own burn average, its thinking sums and the mark
  of a compaction, also where no request lands it on an account within a minute ([Selection](routing.md#selection)). The
  router keeps the three for 7 days after the pin's last use, as it does for a pin that expired for idleness. The
  releases up to 0.5.6 place such a session as a new one, with the pool's median burn. From the failover until the
  session lands, a request of it that references a file or a container goes to the account that the lost pin stood on,
  for those 7 days. While that account cannot serve, the client gets that account's refusal, such as `429`
  `accounts_exhausted`, where those releases place the request on another account. The companion's session read ([The
  companion routes](relay.md#the-companion-routes)) shows the lost pin as `lapsed`, where those releases show none.
- An OAuth account without a priced tier, such as one whose tier the profile has not named, takes no fresh session of
  the standard lane while its 5-hour or 7-day window is spent and another account that can take the session holds
  allowance ([Selection](routing.md#selection)). The same holds for the landing of a failover. The account's row in the
  decision record reads `spent`, as that of a spent account with a priced tier does. The releases up to 0.5.6 read such
  an account as `fits`, so a session can land there ahead of an account with allowance.
- The margin of a move, half the session's own burn over the time to the horizon ([Moves](routing.md#moves)), weighs
  that burn by the band of each hour up to the horizon ([Plan meter](statistics.md#plan-meter)). The releases up to
  0.5.6 take the rate of the instant for the whole time. Shortly before the peak band, a session outside the interactive
  regime therefore needs more 5-hour room on an account to fit it, and near the end of the band it needs less.
- A keepalive recipe behind a streamed answer with an advisor call keeps its probes. The router takes the count that a
  probe has to read back, and the cache TTL, from the stream's start. The releases up to 0.5.6 take both from the
  stream's end, whose counts are the sums of the turns around the call, so they pause the recipe at its first probe
  under `partial_cache_coverage` ([The five states](keepalive.md#the-five-states)) until the agent's next request.
- The `warn` and `error` lines on a model request's failure at an account, such as `the upstream did not answer` and
  `no credential for the selected account`, hold the request's id as `request_id` behind the field `account`. The
  releases up to 0.5.6 write the id on the line `the upstream body ended short after the head` alone ([How a head is
  classified](relay.md#how-a-head-is-classified)). The lines `the upstream response cannot be forwarded` and
  `the upstream response cannot be decoded` gain `account` too. The `warn` line
  `a feature call failed ahead of the upstream's answer` ([The records](claude-ai-features.md#the-records)) holds the
  error's text as `detail` for a refused or failed connection, for each cut and for a failed refresh. Those releases
  write `detail` for a call to an MCP server alone, behind a cut or a head whose length lines frame no body. A log
  filter or an alert that matches a whole line takes the added fields.
- The router's read of an account's models list ([What the router sends on its
  own](relay.md#what-the-router-sends-on-its-own)) that fails at the upstream writes the `warn` line
  `the account's models list could not be read` with the fields `account` and `error`, one for each try. A failed read
  of the ledger behind `GET /admin/pools` or behind the answer to a pool's write ([Pools](console.md#pools)) writes the
  `warn` line `the pool view could not read the ledger, so traffic and moves are empty` with the field `error`, and the
  answer shows no traffic and no moves, as before. The releases up to 0.5.6 write no line for either.
- The keepalive of a main conversation that is parked on a background command or a subagent, and whose idle window ends
  behind the park's ceiling, stops under `idle_limit` ([The ceilings](keepalive.md#the-ceilings)). Its unanswered
  probes stay pending until their entry lapses, so a return inside the last entry earns its credit. The releases up to
  0.5.6 stop such a recipe at the same instant under `parked_limit` and write its probes off as wasted at the stop.
- `burn` of `GET /admin/sessions` and of a pool's pins (`GET /admin/pools/{id}/pins`) reads null for a pin billed in
  dollars whose model the price list in force lacks ([Pricing](statistics.md#pricing)), and for one that carries the
  client's own classifier calls on such a model. The releases up to 0.5.6 price such a model there at the dearest listed
  rates. A shedding round in dollars still orders the pin by those rates.
- The admin API ([API reference](api-reference.md)) answers a JSON object that holds an unknown or a repeated member, or
  a value past its field's type, with `400 body holds a member this route does not take, or a value of another type`.
  This covers the edit of an account, the create, the edit and the test of a guardrail, the create and the edit of a
  key, the use of a limit reset, and the create and the edit of a pool. The member list of a pool answers the sentence
  to an entry of the list with an unknown field, a repeated field or a value past its type and to a repeated `members`,
  and it still ignores an unknown member beside `members`. In place of the sentence, the releases up to 0.5.6 answer
  `400 body must be a JSON object`, which stays the answer to a body that is no JSON or no object. The status stays
  `400`, and a client that matches the old text takes the new one. The account create still answers such an object with
  `400 body must carry id, kind, and label`.
- The log line `admin mutation` ([admin](installation.md#admin)) of a request without an admitted caller, such as one
  refused with `401` or `403`, stands at `debug`, except the line of an accepted login, which stays at `info`. The
  releases up to 0.5.6 write each of them at `info`. A log filter or an alert that counts lines with `status=401` or
  `status=403` reads none of them under the default `RUST_LOG=info`, and it reads them again under
  `RUST_LOG=info,phoebis_admin::routes=debug`. A wrong secret still writes the `warn` line `admin secret refused` with
  the sender's address.
- The router's log in a file or a pipe holds no color codes, so a search for `method=POST` finds the `admin mutation`
  lines ([admin](installation.md#admin)) of the `POST` requests. The releases up to 0.5.6 write the codes there too,
  around each field's name and its `=`, so the same search finds no line. A log filter or an alert that matches the
  codes takes the plain text. On a terminal the log keeps its colors.
- The help of `--json` for `phoebis status` and `phoebis tls reload` ([Commands](installation.md#commands)) reads
  `Print the answer as JSON on stdout`. The releases up to 0.5.6 promise the route's answer verbatim there and nothing
  on stderr but errors, which does not hold for `phoebis status`: it prints one object of its own over several reads and
  names a failed read in it under `errors`. The output of both commands stays as it is.
- `GET /admin/accounts` lists no window for an `unpaired` OAuth account ([Account states](pairing.md#account-states))
  until it pairs, where the releases up to 0.5.6 list the samples that an earlier account under its id left in the last
  day.
- With a companion mod newer than 0.2.6, a registration (`session_start`) that the router refuses with one of its codes
  under a `400` or a `413` goes out again under the lifecycle backoff, from 1 second up to one try in 30 seconds ([The
  companion protocol](relay.md#the-companion-protocol)). The mod's releases up to 0.2.6 drop the registration and send
  another one at once behind the next report, round after round.
- Each release archive and the container image hold the file `THIRD-PARTY-LICENSES.txt` with the notices of the
  third-party code in the binary, the console's packages among them. In the archive it stands beside `LICENSE`
  ([Download a release](installation.md#download-a-release)), and in the image at
  `/usr/share/doc/phoebis/THIRD-PARTY-LICENSES.txt`. The admin listener serves the console's own list at
  `/third-party-licenses.txt`, without a session. The releases up to 0.5.6 ship `LICENSE` alone.
- A list of the console whose read fails draws its error with "Try again" in place of the rows, on the
  [Requests](console.md#requests) view, in its [Feature calls](console.md#feature-calls) section and on the
  [Routing log](console.md#routing-log). In the releases up to 0.5.6 the table keeps the rows that it read before a
  change of a filter, the order, the page or the range. In the Feature calls section a failed auto reload draws the
  error too, until the next read answers. Under a preset range the two logs end at the last change of a filter, the
  order, the range, "Rows" or the search, the last two on Requests alone, where those releases keep the end at the
  moment the view opened or Refresh last ran.
- A dialog that adds or pairs an account, or creates or edits a guardrail, a key or a pool, stays open until the router
  has answered its write, with Cancel disabled ([The shell](console.md#the-shell)). In the releases up to 0.5.6 it can
  be closed while the write is out, and the answer lands in the dialog opened next. A save that lands there closes that
  dialog and loses the edit in it, and a second key created meanwhile replaces the one display of the first key's
  secret.
- "Create key" in the dialog of a [pool](console.md#pools) is disabled while a save of the pool is out. In the releases
  up to 0.5.6 it opens the key dialog there, and where the pool was renamed, the answer to the save clears what was
  typed in that dialog.
- The console tells a screen reader more of what it draws. A toast, such as "Label saved", enters a status region that
  stands on the page before it, so a screen reader announces it, also where a save closes its dialog. A text or number
  input, a select and a switch in a labeled field are described by the field's hint, and the rule list of a key or a
  pool and the conditions of a guardrail are described by theirs as a group. The field that edits an account's label,
  the row menus of the [Keys](console.md#keys) and [Guardrails](console.md#guardrails) views and the charts on
  [Accounts](console.md#accounts), [Analytics](console.md#analytics) and [Pools](console.md#pools) have a name. In the
  releases up to 0.5.6 the region of a toast arrives together with its text, which a screen reader can leave unread, no
  field is described by its hint, each of those row menus reads "Actions", and the label field and the time charts on
  those three views have no name.
- A control of the console that its own press leaves with nothing to do, such as Next on the last page of a table, keeps
  the keyboard focus. A removed row of a condition, guardrail or rule list, a closed label or end editor of an account
  and Submit of the pairing dialog hand the focus to the place that follows them, such as "Edit label" behind a saved
  label ([The shell](console.md#the-shell)). Enter or Space on a row of the [Requests](console.md#requests) view moves
  the focus to the title of the "Request details" drawer, a close from inside the drawer returns it to the row, and
  either key held down opens or closes the drawer once. In the releases up to 0.5.6 the focus falls to the page behind
  each of those presses and behind the drawer's close button, except that Enter or Space on a row leaves it on the row,
  where the key held down opens and closes the drawer by turns.
- A view of the console that is opened from the navigation starts at its top. On a narrow window the closed navigation
  takes no Tab stop, and opening it moves the focus to its first link. A control that takes the focus from the keyboard
  scrolls clear of the bars at the top of the window. While the router does not answer, a view whose code has not loaded
  yet reads "This page could not load" with the navigation in place, and a call that got no answer reads
  `the router did not answer` ([The shell](console.md#the-shell)). In the releases up to 0.5.6 a view opens at the
  scroll offset of the one before it, the links of the closed navigation take the focus out of sight, the bars can cover
  a focused control, the tab reloads into the browser's own error page, and the call reads the browser's own text, such
  as `Failed to fetch`.
- A view whose code does not load behind an upgrade reloads the console only while it is still the open view
  ([The shell](console.md#the-shell)). In the releases up to 0.5.6 the reload also comes once another view is open, and
  loses what was typed there.
- Enter held down in the "Admin secret" field of the console's login sends one login. In the releases up to 0.5.6 it
  sends one more each time the router refuses the last, and five failed logins in a minute refuse each login for the
  rest of it ([admin](installation.md#admin)).
- Several texts of the console match the state that they describe. On [Sessions](console.md#sessions), `seen {ago}`
  grows on from the companion's last report. On [Accounts](console.md#accounts), an API-key account names `PATCH
  /admin/accounts/{id}` as the way to a new key, its Secret row reads "none" once Disconnect has deleted the key, and a
  failed read of the card "7-day trend" draws its error with "Try again". The [Keys](console.md#keys) table reads "No
  keys match" where the search and the filters hide each key, and a key whose expiry lies past the range of a date reads
  "Never" in it. [Pools](console.md#pools) reads "No pools yet" with "Create pool" before the first pool, the pool
  dialog holds its save on a priority above 4,294,967,295, which the router refuses, and the hint of the "5-hour
  shedding" switch says what turning it off does. The dialog of a [guardrail](console.md#guardrails) names a failed read
  of the pools or the keys under its picker. In the releases up to 0.5.6 the age stands still while auto reload is off,
  a menu is open or the router does not answer, an API-key account is asked to pair, the trend card keeps its
  placeholder behind a failed read and the guardrail dialog opens an empty picker behind one, the two empty lists say
  nothing, one such expiry fails the whole key list, and the hint opens with "Off" under a switch that is on. The
  details of a lapsed prefix in the [Routing log](console.md#routing-log) lose the line "Listed", which is wrong in
  those releases.
- The columns of names and states on [Keys](console.md#keys), on [Guardrails](console.md#guardrails) and in the member
  table of a [pool's card](console.md#pools) keep a least width, and a table wider than its card scrolls sideways inside
  it. The state of a key, such as "disabled", reads whole from a window of 390 px up. In a window under about 1600 px
  the key table stands below the card "Lifetime cost by key" and takes the page's width. In the releases up to 0.5.6
  those columns can shrink to nothing on a phone, and at 1440 px, where the key table stands beside that card, the state
  of each key is cut.
- The Peak band card of the [cost reference](console.md#the-cost-reference) draws the bar of a window that the band
  reaches in the tint of the band's hours in the card's week. In the releases up to 0.5.6 the bar has the fill of a
  window that the band leaves whole, with a border in the band's color.
- A request with usage that is billed in dollars on a model that the price list lacks reads a dash in place of its
  dollars, with the hover "No estimate: the price list has no row for the model", in the Cost column of the
  [Requests](console.md#requests) view and of the Dashboard's "Recent requests" and in the "Request details" drawer. In
  the releases up to 0.5.6 it reads `$0.00` there.
- On the Cost tab of [Analytics](console.md#analytics) the figures per request of the subscription side leave out a
  request that no account served, which spent nothing. This holds for the tile Cost per request and for Per request in
  the Cost table, under Native and under Dollar equivalent. Under Native, a range or a group that holds billed requests
  beside such requests alone draws no subscription side. The routes `GET /admin/analytics/breakdown` and `GET
  /admin/analytics/series` answer the count of those requests in each group as `unserved_requests`, a part of
  `plan_requests`, which keeps its value. In the releases up to 0.5.6 the figures divide by those requests too and so
  read too low, and such a range or group draws a subscription side at zero.
- On the Burn tab of [Analytics](console.md#analytics) the cards "5-hour per hour", "Fable week per hour" and "Plan per
  hour" draw the groups past the seventh by tokens as one line, Other, with the sum of their figures. In the releases
  up to 0.5.6 the first two cards leave those groups out, and so does "Plan per hour" under Native.
- The amounts of extra usage on [Quota](console.md#quota) and [Accounts](console.md#accounts) print in the currency
  that the account's usage answer names, such as `€12.34 / €50.00`, and in dollars where it names none. In the releases
  up to 0.5.6 they carry a dollar sign whatever the currency.
- The [Settings](console.md#settings) page advises `CLAUDE_CODE_PROMPT_CACHE_TTL=5m` for Fable 5.2 and Fable 5.1
  sessions in a pool of API-key accounts with cache warming on, where a five-minute entry costs less than a one-hour
  entry for up to about 2.2 idle hours. It says to leave the variable unset in a pool of plan-funded accounts and
  without warming, and that the variable has no effect under a pool's cache TTL policy. In the releases up to 0.5.6 it
  advises the variable for each pool with warming on, also for one of plan-funded accounts, where a five-minute entry
  takes 15 probes an hour against 1.11 for a one-hour entry ([The four fields](keepalive.md#the-four-fields)).
- An affinity entry, the router's note of the account that holds a cached prefix, reads cold at the instant its marker's
  lifetime ends ([Selection](routing.md#selection)), as a pin of the same lifetime does, where the releases up to 0.5.6
  read it warm for that one millisecond. A request at that instant is placed by the next shallower entry or by the
  strategy.
- The saved form of a keepalive probe holds no unit, the word for a share of the 7-day window or for dollars, and no
  entrypoint. A registry of an earlier release loads as before ([A router restart](keepalive.md#a-router-restart)). A
  release from 0.4.0 to 0.5.6 that opens the registry behind this one credits no kept-warm request for a probe that
  landed here, which costs each agent one credit at most, in the statistics alone. The documented return to an older
  release restores the backup ([Upgrades and renewals](operations.md#upgrades)).

## 0.5.6

- A pin that ends with the rejection of its session's first request ([Moves](routing.md#moves)) is released also where
  the caller leaves while the routing loop's queue is full and the completion waits for the ledger's queue. The routing
  log shows the release under the reason `client_error`, and the session's next request is placed afresh. In that state
  the releases up to 0.5.5 lose the release with the caller and keep the pin until the session is idle past the pool's
  affinity TTL. A rejection renews a pin that served before in that state too, where those releases lose the renewal and
  leave the pin's last use at the selection of the rejected request.
- The `warn` line for an upstream rejection in a content coding that the router cannot decode reads
  `the upstream response cannot be decoded` where the router had read the whole rejection before it answered
  ([The edits toward the client](relay.md#the-edits-toward-the-client)). The releases up to 0.5.5 write
  `the upstream response cannot be forwarded` for it. The line's field `error` names the coding and the client gets the
  `502` `upstream_undecodable`, both as before. A log filter or an alert that matches the old text takes the new one.
- A control of the console keeps the keyboard focus while its own action runs, reads as unavailable to assistive
  technology through `aria-disabled` and takes no second press ([The shell](console.md#the-shell)), where the releases
  up to 0.5.5 disable it, so that the focus falls to the page behind a refused save and behind the login over the view.
  Enter held down presses Next under a paged table, or a row's move up or move down, once, where those releases move the
  row on while the key is down.

## 0.5.5

- `GET /admin/settings` answers no member `access`, and neither does the `settings` object of `phoebis status --json`
  ([API reference](api-reference.md)), where the releases up to 0.5.4 answer `access.admin_configured`, which reads
  true on every router, since a start without the admin secret is refused. A client whose decoder requires the member
  drops it. The About card of the Settings page loses its Admin secret line ([Settings](console.md#settings)).
- A "Log out" that the router did not carry out keeps the console's view open with a toast that says this browser is
  still logged in ([The shell](console.md#the-shell)), where the releases up to 0.5.4 show the login screen while the
  session stays valid.
- A session that ends while a view of the console is open draws the login over the view, and the login returns to the
  view with an open form as it was ([The shell](console.md#the-shell)), where the releases up to 0.5.4 replace the view
  with the login screen and lose what was typed.
- The editor of an account's subscription end refuses a date that names no instant, such as one with a year of five
  digits, with a sentence beside the field ([Accounts](console.md#accounts)), where Save does nothing and names no
  cause in the releases up to 0.5.4.

## 0.5.4

- The log names the sender of a wrong admin secret ([admin](installation.md#admin)). Each login or bearer refused with
  `401 secret does not match` writes the `warn` line `admin secret refused` with the sender's address as `peer` and the
  kind of credential, and the failure that starts the login throttle writes the `warn` line `admin logins throttled`
  behind it, which holds the throttle's 60 seconds and no address of its own. The releases up to 0.5.3 write no line for
  a refused read or for the throttle, and a refused mutation's `admin mutation` line names no sender.
- Six routes of the admin API answer a body with an unknown member by the `400` that each gives a body it cannot read,
  and write nothing ([API reference](api-reference.md)). They take seven bodies: the account create
  (`POST /admin/accounts`), the account edit (`PATCH /admin/accounts/{id}`), the use of a limit reset
  (`POST /admin/accounts/{id}/limit-resets/{grant}/use`), the login (`POST /admin/session`), the pairing start
  (`POST /admin/oauth/sessions`) with the account in its `new` member, and the pairing callback
  (`POST /admin/oauth/sessions/{id}/callback`). A client that sent an extra member to release 0.5.3 was answered as if
  the member were absent, so `{"enabeld": false}` on the account edit answered `200` and changed nothing. Such a client
  drops the member before the upgrade.
- A restart behind a token refresh whose answer was lost no longer asks for a new pairing
  ([Account states](pairing.md#account-states)). The first refresh behind the start sends the stored refresh token
  again, as it does without a restart, and a token endpoint that refuses it for good marks the account
  `reauth_required`. The same holds for an answer that the router could not read or could not store. The releases up to
  0.5.3 mark such an account `reauth_required` at the start. A refresh still in flight as the process stopped marks its
  account as before.
- The log names a registry write that fails as a token refresh settles its attempt, on a full disk for example. The
  `warn` line `a refresh attempt could not be settled in the registry` holds the account's id as `account`, the
  attempt's id as `attempt` and the error as `error`. The account then serves its stored token to the token's expiry and
  needs a new pairing behind it, as in the releases up to 0.5.3, which write no line for the failed write.
- A pool member with a budget no longer takes a request that its budget would count at zero dollars because the price
  list lacks the model ([Pools](routing.md#pools)). That holds for any request on an API key or a usage-based seat, for
  a fast request, for one on an account in overage and for one on an account whose allowance for the model is spent,
  unless the account's extra usage reads as blocked. The member reads `budget_unknown` for the request, and a member
  without a budget takes it. A pool whose members all carry budgets refuses a model that the list lacks with `503`
  `accounts_unavailable`, except where a subscription member serves it on plan quota. The releases up to 0.5.3 serve
  such a request, and its spend never reaches the budget, or they refuse it at a spent allowance with the date of the
  reset, which the `503` does not name. An operator with a file at `stats.api_prices_path` adds the model's row to that
  file, and one on the shipped list upgrades to a release that prices the model.
- An overage episode counts in the hours that it spans, once it has ended ([The ledger](statistics.md#the-ledger)). The
  column Time in overage of the Analytics view's table Accounts in range and the member `overage_seconds` of
  `GET /admin/analytics/accounts` read each part in its hour. The releases up to 0.5.3 book the whole episode to the
  hour in which it ended, so a range that holds the end can show more time in overage than it spans, and a range inside
  the episode shows none. An hour that such a release booked keeps its sum.
- A client that takes no byte of its answer for 600 seconds, because its process is suspended or its machine sleeps
  while the answer streams, no longer holds the upstream connection and the account's in-flight place
  ([The relay's waits](relay.md#the-relays-waits)). The request closes as canceled with the code `client_gone`, and such
  a client reads a cut connection when it wakes. The releases up to 0.5.3 hold both for as long as the client's
  connection stays open. The ledger waits 35 minutes, up from 15, before it files a silent request as a `ledger_gap`.
- The keepalive of a busy subagent ends once its last real request is as old as the pool's `max_parked_seconds`, or as
  the recipe's break-even where the pool names none ([The ceilings](keepalive.md#the-ceilings)). The case is a subagent
  that waits on an approval that nobody gives while the client stays up, which the releases up to 0.5.3 probe until the
  client exits, at 15 cache reads an hour on a five-minute entry. The recipe ends under `parked_limit`, and the
  subagent's next request arms it again. In a pool whose `migrate_when_spent` is on, a plan window or a line's window of
  the pinned account that resets only after the end of that ceiling now holds the subagent's recipe as `spent` and stops
  its probes, as it does for a parked subagent. The releases up to 0.5.3 hold a busy subagent's recipe only under a
  window that names no reset.
- A client's upload to Artifacts is admitted by its token while the grant that named the token is compressed and still
  open ([What the router forwards](claude-ai-features.md#what-the-router-forwards)). The releases up to 0.5.3 could
  answer such an upload `401` once, because they stored a token from a grant in gzip, deflate or zstd only at the next
  piece of the grant's body or at its end.
- The relay's `warn` lines write a client's user agent in quotes and cut to 256 bytes
  ([Client drift](relay.md#client-drift)), as in `user_agent="curl/8.5.0"`, with a quote or a backslash inside it
  escaped. The lines are the refusals of a client outside Claude Code, of a billing line that the router cannot
  reproduce, of a request without an item that the router requires and of a header in a form that it refuses. The
  releases up to 0.5.3 write the text bare and at its full length, so a user agent that holds ` key=other` reads as a
  field of the line. A parser of the journal that reads the bare text takes the quotes.
- A claude.ai feature call under a key that the router answers with its own `502` `upstream_unreachable` leaves a line
  in the default log ([The records](claude-ai-features.md#the-records)). The `warn` line
  `a feature call failed ahead of the upstream's answer` holds the cause as `case`, the method, the path without its
  query and the key's label. The releases up to 0.5.3 write it at `debug`. The `502` of a domain check, which needs no
  key, keeps its own line at `debug`.
- A request whose own text quotes the name of a field or a beta that the router adds no longer turns that item off for
  the account ([The body edits](relay.md#the-body-edits)). An upstream `400` that names the item still strips it for one
  retry, and the item now goes off for the account only where the retry's answer does not refuse it again. The releases
  up to 0.5.3 turn it off at the first `400`, for each key on the account, until the account's next write or a restart.
- The first start of a build that walks the retained requests before it opens the listeners names the walk in the log
  when it starts and, where a request moved, gives the count of the moved requests when it ends, and `phoebis status`
  gets no answer until then ([Upgrades and renewals](operations.md#upgrades)).
- A hangup, such as a closed terminal or a dropped SSH connection, stops the router through the same drain as Ctrl-C
  and SIGTERM ([Commands](installation.md#commands)). The releases up to 0.5.3 end at once on it and lose the ledger's
  queued rows and the last save of the session state. A router started with the signal ignored, as under `nohup`,
  keeps running, as before.
- `phoebis status` waits one `--timeout` on a router that accepts the connection and does not answer, 10 seconds by
  default ([Commands](installation.md#commands)). The first read that runs into the deadline ends the calls, and each
  read behind it prints the same line. The releases up to 0.5.3 wait the deadline for each of the six reads, a minute
  by default.
- The release's image carries a provenance attestation, as the archives do
  ([Run the container](installation.md#run-the-container)). The command
  `gh attestation verify oci://ghcr.io/phoebis-project/phoebis:<version> -R phoebis-project/phoebis` verifies it. The
  images of the releases up to 0.5.3 carry none.

## 0.5.3

- The shipped price table and the shipped subscription cost model price, weigh and tier Claude Opus 5.6 and Claude
  Sonnet 5.6 ([Pricing](statistics.md#pricing), [Plan meter](statistics.md#plan-meter)). The ledger's rows of the two
  models since their release on 2026-12-21 price at their next read, where the releases up to 0.5.2 read no cost and no
  share for them. An operator with a file at `stats.api_prices_path` or `stats.subscription_costs_path` adds the rows to
  that file, since each file replaces the whole list.

## 0.5.2

- The shipped subscription cost model halves each model's weight from 2026-12-21T19:00:00Z to 2027-01-04T00:00:00Z, the
  period of the upstream's [holiday 2026 usage
  promotion](https://support.claude.com/en/articles/19096155-holiday-2026-usage-promotion), which counts plan usage at
  half its rate ([Plan meter](statistics.md#plan-meter)). The ledger's rows of the period price at the halved weights at
  their next read, where the releases up to 0.5.1 price them at the full weights and read each share at about twice the
  meter. An operator with a file at `stats.subscription_costs_path` adds the two entries to that file, since the file
  replaces the whole list.

## 0.5.1

- A keepalive probe carries the items that the restoration gave the turn it replays ([The
  restoration](relay.md#the-restoration)), where the releases up to 0.5.0 send a probe without them. A probe of a turn
  in the reduced shape carries the `cch` placeholder and `cc_prompt_id` on its attribution line and a fresh
  `x-client-request-id`, and a probe of a turn of the class `main` carries `x-claude-1p-request-class: main` from client
  2.1.325 on and, toward an OAuth account, the beta token `tool-provenance-2026-10-26` from client 2.1.318 on, each
  where the turn's request lacks it. A probe writes the `cc_prev_req` that the leg of its turn wrote on the account that
  the probe goes to, which the kept request holds, and none where that leg wrote none, with no read of the session
  memory, and it leaves the session memory as its turn left it ([How a probe works](keepalive.md#how-a-probe-works)). A
  probe of a kept request that a release up to 0.5.0 saved writes no `cc_prev_req` until the next turn of its agent.
- The refusals of `PATCH /api/oauth/account/settings` and of the referral read
  `GET /api/oauth/organizations/{id}/referral/eligibility` write their line at `debug` ([The
  records](claude-ai-features.md#the-records)), where the releases up to 0.5.0 write each at `info` under a key that
  resolved.
- On the Pools card, while the account list is unread, its read failed or the list lacks the member, the status sentence
  leaves a member at a line that refuses a fresh session out of its count of the members that take fresh sessions
  ([Pools](console.md#pools)), where release 0.5.0, the first that serves the line, counts such a member.

## 0.5.0

- `GET /admin/pools` answers each member's `line`, `at_ceiling` or `fable_reserved` where a line closes the member to a
  new session of a model with no week of its own and null otherwise, from the router's close state whatever the member's
  `fit` reads, and so do `POST /admin/pools`, `PATCH /admin/pools/{id}` and `PUT /admin/pools/{id}/members` in the pool
  they answer ([API reference](api-reference.md)). The Pools card reads `line` for the members it refuses and ranks at a
  line, and a member's row reads the line's word in place of its fit's ([Pools](console.md#pools)). The releases up to
  0.4.1 answer no such member, and a member with a spent window reads `spent` in its `fit` with no word of its line.
- `POST /admin/guardrails` takes `preset_version` beside `preset`, a version of the preset that the router ships, and
  the guardrail carries that version's stamp and, where the body leaves them out, its name, mode and conditions
  ([API reference](api-reference.md)), where the releases up to 0.4.1 refuse the member on a create and stamp the
  preset's current version. The console's Duplicate sends the version of its source, so the copy of a guardrail stamped
  with an earlier version keeps that stamp and its offer of the update ([Guardrails](console.md#guardrails)).
- On the Pools card a member that reads `window spent` inside the pool's wind-down ranks behind the steady members that
  read it ([Pools](console.md#pools)), where the releases up to 0.4.1 rank it by the strategy alone.
- The pool option `load_shedding` reads `five_hour_shedding` in the pool body, in the pool answer and in `fields` of the
  warning `shedding_off`, and a pool body that sends `load_shedding` gets the `400` of an unknown member
  ([Pools](routing.md#pools)), where the releases up to 0.4.1 take and answer `load_shedding`. The console reads and
  writes the switch as `five_hour_shedding` ([Pools](console.md#pools)). The routing log's records and a pool's change
  records keep the name `load_shedding`, and `shed_cap` and `shed_dwell_seconds` keep their names, where the entry of
  0.4.0 calls the three names deprecated.
- The router passes the `safeguards` member and the beta `dangerous-tool-use-2026-09-03` through for each key, so a
  pool or key whose `auto_mode_server` stood off sends both upstream from the upgrade on and its sessions' tool uses
  are reviewed upstream ([Auto mode behind the router](relay.md#auto-mode-behind-the-router)), where the releases up to
  0.4.1 cut both under an off setting and record such a request `stripped`. The pool's and the key's `auto_mode_server`
  leave the body and the answer with the key's `effective_auto_mode_server`, and a pool or key body that sends
  `auto_mode_server` gets the `400` of an unknown member ([Pools](routing.md#pools), [Keys](routing.md#keys)), where the
  releases up to 0.4.1 take and answer the members. The console's pool dialog and key dialog lose the switch, and the
  Pools card its badge "server-side auto mode off" ([Pools](console.md#pools), [Keys](console.md#keys)). The registry
  stays at schema 18 and keeps each pool's and key's setting in a column that this release neither reads nor writes, so
  a return to 0.4.1 reads each pool and key as it stood at the upgrade.
- A pin's runway and a move's minutes read `0` at a line where the router moves the session or refuses its next
  request, with the line's window as the window that binds the pin: `runway_minutes` and `binding_window` of a pin on
  the allowance route, `own` and `moves` of the session route's `runway`, and `runway_ms` of `GET /admin/sessions`
  ([The allowance route](relay.md#the-allowance-route)), where the releases up to 0.4.1 read the runway to the window's
  ceiling at each line and a move's minutes by its fit alone. A pin that the router renews in place at a line keeps its
  runway to the window's ceiling, and a lapsed pin's runways follow the placement of its next request. On a pool whose
  `migrate_when_spent` is on, whose `overage_policy` is `prefer_plan` and whose `protect_fable_allowance` is `steer`, a
  keepalive probe of a session whose account stands at the Fable line goes out while each sibling open to the session
  holds overage evidence that names no reset, for `routing.cooldown_fallback_seconds` behind that evidence, since the
  router renews the pin in place there ([How a probe works](keepalive.md#how-a-probe-works)), where the releases up to
  0.4.1 hold the probe as `spent`.
- An account's burn, projection and runways keep the decaying burn of a pin whose agent ended
  ([Moves](routing.md#moves)), where the releases up to 0.4.1 drop that burn at the agent's end, so an account whose
  usage short-lived subagents carry reads a higher burn and a nearer wall. On such an account a 5-hour round can fire
  where 0.4.1 fires none, and a slow-down hold can run longer than in 0.4.1.
- A keyed call on the feature listener whose path spells a `%u` escape, in either case, with four hex digits answers
  `403 feature_not_allowed` under each method ([claude.ai features](claude-ai-features.md)), where the releases up to
  0.4.1 refuse it as a `POST` under `/api/frame/` alone, the excepted call's method and prefix, and forward each other
  such call.
- An answer whose usage carries `cache_creation` as null counts its write total, `cache_creation_input_tokens`, as a
  5-minute cache write ([Pricing](statistics.md#pricing), whose paragraph on `usage.iterations` states how the router
  reads the split), where the releases up to 0.4.1 count no write for it.
- A request's `cost_shares` and `cost_equivalent` on `GET /admin/requests` and `GET /admin/requests/{id}` hold the
  advisor turns of its serving attempt, each turn priced at its own model and the band of its own prompt ([Plan
  meter](statistics.md#plan-meter)), where the releases up to 0.4.1 leave them out. The values of both rise for a
  request with an advisor turn, a model week that the advisor's model alone draws joins `cost_shares`, and a session's
  `equivalent` on `GET /admin/sessions` equals the sum of its requests' `cost_equivalent`.
- The pool dialog's 5-hour shedding part shows no Preview line ([Pools](console.md#pools)), where the releases up to
  0.4.1 replay a 5-hour round there from the pool's pins.
- The router is re-pinned on Claude Code 2.1.352 ([The pinned client build](development.md#the-pinned-client-build)).
  Each connection toward the upstream offers the signature algorithms `mldsa65`, `mldsa87` and `mldsa44` at the head of
  the list in its ClientHello, on both planes. The router's usage read, its read of the limit resets and its use of a
  reset carry the user agent `claude-cli/2.1.352 (external, cli)`, and its profile, roles and models reads carry
  `claude-code/2.1.352`. `GET /admin/settings` and `GET /admin/system` answer the profile
  `claude-code-2.1.352-linux-x64`. A restored request of the class `main` carries `x-claude-1p-request-class: main`
  from client 2.1.325 on, toward both account kinds, and the beta token `tool-provenance-2026-10-26` from client
  2.1.318 on, toward an OAuth account alone, each where the client sent none ([The
  restoration](relay.md#the-restoration)). The router writes neither on a request of another class and no token toward
  an API-key account, and an item that the client sent travels as sent. The router restores no
  `x-claude-code-sandy-plover`, whose value names the tools of the request. A restored request of each client carries
  `x-client-request-id` behind the client's `x-claude-` lines that follow `x-app`. The releases up to 0.4.1 offer none
  of the three algorithms, name 2.1.310 in those agents, answer the profile `claude-code-2.1.310-linux-x64`, restore
  neither item and put `x-client-request-id` right behind `x-app`.

## 0.4.1

- A pool's Delete on the Pools view advises a move or a delete of the pool's keys: its confirm reads "Deletes the pool
  and its memberships. Its keys must be moved or deleted first.", and a delete that the router refuses shows the toast
  "Move or delete its keys first" ([Pools](console.md#pools)), where the releases up to 0.4.0 advise a revoke, which
  leaves the revoked key in the pool and the delete refused.
- On a pool whose `protect_fable_allowance` is `steer`, the Pools card ranks a member that reads `window spent` while
  its 7-day window stands at the Fable line on the rung of `Fable reserved`, and the hover of a spent member names the
  accounts at a line ([Pools](console.md#pools)), where the releases up to 0.4.0 rank that member on the rung of `window
  spent` and its hover names no line.
- The preset `subagent-status-summary` takes a version 2 whose last user condition also matches the short status
  summary of Claude Code 2.1.345 and later, a request of its own on `claude-haiku-5-5` with notes on the agent's recent
  steps ([The presets](guardrails.md#the-presets)), where the releases up to 0.4.0 ship version 1 alone. A guardrail
  made from version 1 keeps matching the long form alone and reads "update available".

## 0.4.0

- The router runs shedding rounds on the 5-hour window alone: no round fires on the 7-day window, on a model week or on
  the Fable reservation ([Moves](routing.md#moves)), where the releases up to 0.3.3 run those rounds. A session that
  such a round marked before the upgrade stays on its account at its next request, and its mark clears as `healed`. The
  pool warning `reservation_shedding_idle` leaves, where the releases up to 0.3.3 raise it on a pool whose option to
  shed on the Fable reservation does nothing.
- The pool option `fable_reservation_shedding` leaves the admin API, and a pool body that sends it gets the `400` of an
  unknown member, where the releases up to 0.3.3 take and answer it. After the upgrade a pool whose round on the Fable
  reservation ran, under the strategy `pace` with `load_shedding` and the option on, stands at `protect_fable_allowance`
  `steer`, and each other pool at `off` ([Pools](routing.md#pools)).
- A pool takes the option `protect_fable_allowance` under each strategy, at `off`, `refuse` or `steer`, and a new pool
  starts at `off` ([Pools](routing.md#pools)), where the releases up to 0.3.3 hold no such option.
- An account whose 7-day window or model week reads at or over the pool's `weekly_ceiling` under 1.0 takes no new
  session, and with `migrate_when_spent` on its sessions move to an account under the ceiling at their next request
  ([Moves](routing.md#moves)), where the releases up to 0.3.3 read the ceiling in the fit alone. The routing log names
  such an account `at_ceiling` as its row's fit and partition and as the reason of such a move, and each candidate row
  gains the member `closed`, which names the line, its window, the window's reset, the instant of the close, the
  prediction and the ceiling. An account that a line closed stays closed while its reading stands within two points
  under the line ([The ceiling line and the Fable line](routing.md#the-ceiling-line-and-the-fable-line)).
- On a pool whose `protect_fable_allowance` is `steer` or `refuse`, an account whose 7-day room reads under its whole
  Fable room, the cost model's week factor for the Fable week times the Fable week left, takes no new session of a
  model other than Fable while an open account can take it, and under `refuse` none where no open account can, an
  auxiliary call aside. With `migrate_when_spent` on, its sessions of other models move to an open account at their next
  request ([Moves](routing.md#moves)), where the releases up to 0.3.3 close no account for Fable and hold its room back
  in Pace's score. The routing log names such an account `fable_reserved` as its row's fit and partition and as the
  reason of such a move, and its member `closed` names the 7-day room and the figure in place of the prediction and the
  ceiling.
- A pool at a `weekly_ceiling` under 1.0 refuses a request where each account that could take it stands at the
  ceiling, and a pool whose `protect_fable_allowance` is `refuse` refuses a request of a model other than Fable where
  each such account keeps its 7-day room for Fable. Each answers `429` `accounts_protected` with a message that names
  the line, `Retry-After` and the `anthropic-ratelimit-unified-*` headers of the line's window
  ([Refusal codes](client.md#refusal-codes)). The ledger counts such a request as a refusal by policy, and it raises no
  `pool_exhausted`. With `migrate_when_spent` on, an account under such a ceiling never reaches its weekly wall through
  the router or the extra usage behind it, also where its weekly window reads spent, and with it off a session already
  on the account stays and is served there. At the 5-hour wall the pool's `overage_policy` decides as it does on each
  pool. The releases up to 0.3.3 send such a request to an account and let the upstream decide.
- On a pool whose `protect_fable_allowance` is `steer` or `refuse`, Pace's score of a request of a model other than
  Fable holds back the whole Fable room on an account open to the request, so new sessions leave an account ahead of
  its Fable line, and the forecast of the account's Fable use until the score's deadline on a closed one
  ([Selection](routing.md#selection)). A pool at `off` holds back the forecast on each account, as the releases up to
  0.3.3 do on each pool.
- `GET /admin/pools` and `GET /admin/pools/{id}` answer each member's `fable_line` whatever the pool's option: the
  share of 7-day room that the member keeps for Fable on a pool whose `protect_fable_allowance` is `steer` or `refuse`.
  A member's `fit` in `regime_fits` reads `at_ceiling` or `fable_reserved` where a line closes its 7-day window
  ([API reference](api-reference.md)). The companion's allowance route answers `fable_line` per account on a pool at
  `steer` or `refuse` and null on a pool at `off`, and a window's `fit` reads `at_ceiling` on a weekly window at the
  ceiling line and `fable_reserved` on a 7-day window at the Fable line. Its `protocol` stays 1
  ([The allowance route](relay.md#the-allowance-route)). The releases up to 0.3.3 answer no `fable_line` and word such a
  window by its own runway.
- A usage poll's figure of a plan window under the reset of the window's last reading takes the router's own figure,
  that reading plus the charges booked since, where that figure lies within half a point of the poll's, and the nearer
  end of that span otherwise. So a poll that reads a window at 100 % over a figure of the router's own under 100 % lands
  under 100 %, at 99.5 % or at the router's own figure where that is higher, and the spent rule moves no session off an
  account that the upstream still serves ([Moves](routing.md#moves)), where the releases up to 0.3.3 store the poll's
  figure as read and read the window spent on the poll.
- The `wall_reached` item of an account whose walls in the last 24 hours lie on weekly windows alone names
  `weekly_ceiling` alone among its settings, one whose newest wall lies on a weekly window reads `projection_error` and
  `early_ms` as null, and a cleared item names no setting
  ([Conditions and gauges](statistics.md#conditions-and-gauges)), where the releases up to 0.3.3 name `shed_cap` beside
  the weekly ceiling and on a cleared item and read `projection_error` off a weekly projection round before the wall.
- The pool dialog's rail parent Load reads Quota and holds the groups Burn, 5-hour window, Weekly windows, Failover and
  Overage and plan end ([Pools](console.md#pools)), where the releases up to 0.3.3 hold Windows, Load shedding,
  Slow-down, Failover and Overage and plan end. Burn holds the burn average in the expert view. 5-hour window holds the
  5-hour ceiling, then the slow-down and the shedding, each under a sub-heading, with the shedding's switch labelled
  "5-hour shedding" and a Preview that reads the 5-hour window alone. Weekly windows holds the weekly ceiling, the
  choice Protect Fable allowance in each view, Migrate when spent, which moves there from Failover, and a Preview that
  names the members at the weekly ceiling, or the one closest to it, and each member whose 7-day room stands under its
  Fable line. The Member utilization bar and the switch Fable reservation shedding leave the dialog, and a pool card's
  shedding chip names the 5-hour ceiling alone.
- The pool options `load_shedding`, `shed_cap` and `shed_dwell_seconds` keep their names in the admin API behind the
  dialog's labels "5-hour shedding", Shed cap and Shed dwell, where the releases up to 0.3.3 label the switch Load
  shedding. The three names are deprecated, and a later release replaces them.
- This release writes the registry at schema 18, where the releases up to 0.3.3 write schema 17 and refuse to open a
  registry at 18. Returning to one of them after the upgrade means restoring the backup taken before it
  ([Upgrades and renewals](operations.md#upgrades)).

## 0.3.3

- The description of a pool member's `pace_score` in the [API reference](api-reference.md) names the earlier of the
  window's reset and the account's end as the span that the score runs to, where the releases up to 0.3.2 name the
  window's reset alone.
- A refused write of the Accounts view's detail and a refused pool delete on the Pools view show one failure toast with
  the router's reason, which stays 6 s with Dismiss, where the releases up to 0.3.2 show the route's failure toast and
  then the reason as a confirmation for 2.4 s, and a write refused with 404 the confirmation alone. A Verify of an
  API-key account whose upstream answers other than 200 shows the upstream's status in such a failure toast, where the
  releases up to 0.3.2 show it as a confirmation for 2.4 s.
- A row write of the Keys, Guardrails, Accounts or Pools view that the router refuses with 401 at the end of a session
  shows no toast after the next login, where the releases up to 0.3.2 show its refusal there.
- The Quota view's Sort control loses "7-day Fable recovery" and the Accounts view's loses "7-day Fable reset", since a
  Fable week resets at its account's 7-day reset, and an address that names `sort=resetFable` opens the Quota view in
  Default order and the Accounts list by Name ([Quota](console.md#quota), [Accounts](console.md#accounts)), where the
  releases up to 0.3.2 offer both orders and open each view in its Fable order.

## 0.3.2

- A request under a method that the path does not serve on `/v1/usage`, `/v0/companion/allowance`,
  `/v0/companion/events` or `/v0/companion/session` answers 405 with the Anthropic-shaped error body, the code
  `method_not_allowed` and a `request_id`, as the relay's own paths answer it
  ([Refusal codes](client.md#refusal-codes)), where the releases up to 0.3.1 answer a bare 405.
- `status` and `tls reload` refuse a `--secret-env` value that is empty or holds `=` or a NUL byte with a message that
  holds no part of the value ([Environment variables](installation.md#environment-variables)), where the releases up to
  0.3.1 print the value in `environment variable {name} is unset or empty`. The same refusal of an `admin.secret_env` in
  a configuration file names the flag beside the key.
- The refusal `limit_reset_no_organization` of the use of a limit reset reads "the account's identity names no
  organization yet, and the next relayed answer that names one sets it"
  ([What the router sends on its own](relay.md#what-the-router-sends-on-its-own)), where the releases up to 0.3.1 told
  the operator to pair the account again.
- A `PATCH /admin/accounts/{id}` whose body names no field answers 200 with the account and starts no reload of the
  router, where the releases up to 0.3.1 answer 503 while the router is gone or the registry fails to load.
  `POST /admin/keys/{id}/rotate` reads the key right behind the rotation's write and ahead of its wait for the router's
  reload, where the releases up to 0.3.1 read it behind that wait and answer `404 key not found` when a delete of the
  key lands during the reload.
- A request that the relay refused, or whose rejection it forwarded, and whose client leaves, or that the router's
  shutdown cuts, while the ledger is behind is recorded with the status, the outcome and the error code of that answer
  ([The ledger](statistics.md#the-ledger)), where the releases up to 0.3.1 recorded it as `canceled`.
- The description of the Subagent status summary preset names `CLAUDE_CODE_DISABLE_AGENT_PROGRESS_SUMMARIES=1` in the
  client's environment as the switch that turns the summary fork off from Claude Code 2.1.318
  ([The presets](guardrails.md#the-presets)), where the releases up to 0.3.1 say that no client setting turns the fork
  off.
- A session view of the Analytics view on a custom range under auto reload raises the notice of a failed call once
  while the second or a later page of its request log keeps failing, where each reload raised one.
- Under a failure of the Analytics view's own reads the selected section tab names the panel that holds the failure, so
  a screen reader reads the failure as that tab's panel, where the tab named no panel.
- The auto reload of a session view of the Analytics view reads each request that landed since its last answer, where a
  request that landed late behind a page of newer rows stayed out of the view's figures until the view was entered
  again.
- Each row of the Add filter list of the console's filter bar speaks `aria-selected="false"` to a screen reader, where
  the row spoke no selected state.
- A refused write from a row menu of the Guardrails or the Keys view shows as one failure toast that stays 6 s with
  Dismiss, where it showed as a confirmation for 2.4 s. A refused delete, revoke or rotate no longer shows a second
  failure toast that names its route.
- While the Keys view's pool list is out, the key dialog's Inherit options of Server-side auto mode and Capture read
  `Inherit (waiting for the pool list)` and `Inherit from pool (waiting for the pool list)`, where they read `Inherit
  (on, the pool's setting)` and `Inherit from pool (off)` for any pool.
- The Routing log view's reason of a healed mark reads `at or under` the line or the threshold it names, such as
  `healed: the stretch read 24 min at or under the threshold 30 min`, where it read `under`. A mark the stretch made,
  healed once the window's reset or the account's end came within the threshold, reads `healed: the reset or the
  account's end came at or within the threshold 30 min`, where it read `healed: the reset came nearer than the threshold
  30 min`.

## 0.3.1

- The suffix check of [Client drift](relay.md#client-drift) reads each text block of the user messages ahead of the
  first assistant message. A session of Claude Code whose first prompt mentions a file with `@` passes the check, where
  the releases up to 0.3.0 refuse each of its requests as `client_drift`. The message of a `version_suffix` refusal
  names the anchors as any text block of the user messages ahead of the first assistant message, where it named the
  first user message.

## 0.3.0

The first start of 0.3.0 moves the registry to schema 17 and the ledger to schema 13, and neither 0.1.0 nor 0.2.0 opens
them afterwards. Take the backup of [Upgrades and renewals](operations.md#upgrades) before the upgrade, since restoring
it is the only way back to the earlier release.

- The Cache warming overview counts the probes whose next turn came back early. Each pool of
  `GET /admin/keepalive/overview` answers `early_return_24h`: the probes whose next turn arrived while the previous
  turn's own cache entry was still alive, which count as neither credited nor wasted.
- The routing log lists an agent's first report to the router as an event of the kind `agent_registered`, with the
  session, the agent and the key.
- An agent of a session whose lease ran out with no report reads `unknown` where it read `busy` or `registered`, and the
  busy count of the Cache warming overview leaves it out, until the mod reports again.
- A new agent's line on `GET /admin/keepalive/recipes` reads `retained` under `awaiting_selection` while its first
  request waits for an account, where it read `held` under `pin_moved` from the first tick.
- A key can register as many sessions without a request as `sessions.max_sessions` allows, and as many agents in them as
  `sessions.max_agents` allows. A registration past either count first removes the key's ended sessions, the one that
  ended longest ago first. Where none is left, it reads `session_limit` past the sessions' count and `agent_limit` past
  the agents' count, and an agent's start past the agents' count reads `agent_limit`. The releases 0.1.0 and 0.2.0
  admitted such a registration. A mod past the bound retries as it does at `session_limit` today, and an operator whose
  key registers more sessions than that raises `sessions.max_sessions`.
- `GET /admin/sessions` and `GET /admin/pools/{id}/pins` answer a null `move_cost` for a move that drops priced thinking
  under a cost model whose cache writes weigh nothing, as 0.1.0 did, where 0.2.0 answers 0.
- The analytics routes answer the `thinking` part of a group's `equivalent_split` as the thinking tokens' share of the
  group's output figure, as `cost` and `billed` show it, so the figure can move in its last digits.
- A request with web searches costs more in each dollar figure, a session's spend and its burn included. A price table's
  entry can hold `web_search`, the price per 1,000 searches, the shipped table holds it, and each cost split answers the
  fee as `web_search`. A spend budget counts the fee. An operator's own table without the cell prices no search. The
  members of a cost split sum to its total with `web_search` among them, so a script that adds up the token parts that
  0.1.0 or 0.2.0 answers adds the member too. A price file that holds the cell loads from this build on, and 0.1.0 and
  0.2.0 refuse it, so an operator who goes back to either release takes the cell out first.
- The cache writes of an answer of several turns are counted per tier, and an advisor's tokens are recorded and priced
  under the advisor's model. The advisor model's analytics row can then hold tokens and dollars beside 0 requests. A
  request's own cost, its session's figures and the burn grouped by session include its advisor's turns, and a spend
  budget counts them. The ledger moves to schema 13 at the first start of this build. The builds 0.1.0 and 0.2.0 refuse
  it afterwards, so the backup taken ahead of the upgrade is the way back.
- A session's placements count the conversation's own placements, for sessions placed since this build: a pin that a
  helper call placed or moved is left out, so most rows lose their count of 2 or more. Events stored by an earlier build
  count as they did.
- The routing log's start event names the instant of the previous run's clean stop in `stopped_at`, which is null behind
  a run that wrote none. A run that ended with no clean stop wrote none, and neither did a run of 0.1.0 or 0.2.0, so the
  first start of this build answers null. `down_since` keeps naming the ledger's newest row.
- A keepalive probe waits while its account's plan window reads spent until past the recipe's idle limit, or past the
  instant up to which a park keeps the recipe probed where that comes later. The recipe reads `spent` in that time, and
  a fast recipe, a window that the recipe's model does not draw and a pool with `migrate_when_spent` off are left out.
  In a pool whose overage policy is `allow`, the probe waits only while the spent rule would move the session to a
  sibling or while the account's extra usage reads as blocked, and it is sent as in 0.1.0 and 0.2.0 where the account
  can serve the next turn in overage.
- A request no longer waits for a reset on a pinned account that cannot serve after it: a paused, unready or deleted
  account, or one that another obstacle holds past the reset, moves the request or answers it at once.
- A request placed over a live pin on an account that its pool still lists and that cannot serve keeps the session's
  burn. The fit and the booking of that placement read the session's own burn, and its retry behind a client error books
  the session's own figures, where 0.2.0 read the pool's median for all three.
- A request sent fast is no longer refused for a spent plan window: under `never` and `prefer_plan` a fresh fast request
  for a model with a week of its own is placed on a pool whose plan windows are spent. Under `allow` an account whose
  plan window is spent no longer orders behind its plan-funded siblings for such a request. A move of a request sent
  fast can land on a sibling whose plan window is spent, so its cold pin leaves an account that is about to end. On an
  account whose plan window is spent, a request sent fast also lands with its parent under `with_main` and by the
  content rung. The static rung no longer refuses the account for its allowance and keeps its own gate, which asks for
  a fit of `fits`: an account with a priced tier and a spent window reads `least_bad` there and is refused as `no_fit`,
  and an account whose tier the cost model does not price reads `fits` and takes the request. The fit's ladder ranks
  the account as `least_bad` with its runway or as `ending`, so its row no longer reads `spent` with no runway. A
  classifier call sent fast goes to its judged turn's account there too.
- The decision record of a request that the router refused for its account's spent allowance lists that account with the
  verdict `out` and the partition `spent`, where 0.2.0 listed it as `not_needed` with no partition. The Routing log
  draws the account as out with `window spent`.
- The router learns an account's organization from the upstream's answers, so an account that is paired again or moves
  to another organization is read under its present one, and an API-key account has an organization from its first
  answer on. The cut of a credit token, the reading of what a move between two accounts drops and the claim of a limit
  reset follow it. `GET /admin/system` lists the report kind `organization` under `router.dropped_reports`, and the
  metric `phoebis_router_dropped_reports_total` gains the series `kind="organization"`.
- The relay decides for each request that carries a credit token whether the token goes upstream: it keeps the token on
  a request to the account that issued it and cuts it from each other request unless both accounts are known to share an
  organization. The releases 0.1.0 and 0.2.0 relayed the token on a portable request that landed on another account than
  its issuer. Such a request now goes upstream without the token, as does a portable request whose token the router no
  longer remembers, and one whose body spells the token twice or under an escaped key is answered `400 body_shape`. A
  request that reads no credit keeps the token toward the account that issued it where the router knows no organization
  for that account. An operator has nothing to change.
- A shedding round no longer fires on a window that already reads spent, under the projection's test, the stretch's or
  the Fable reservation's. On a pool with `migrate_when_spent` off a session on a spent window that carries no mark
  stays until the upstream refuses it, where an earlier build marked and moved it, and a session that an earlier round
  marked can still move under the shed rule. An operator who wants such a session to leave a spent window for an account
  with allowance turns `migrate_when_spent` on. A marked session whose window is back at its line reads healed: a mark
  clears where its window reads at its line, where it had to read under it, and where no test reads the window on its
  account any more.
- A new session is placed on a warm prefix by its content only where its tools and system prompt match that prefix too.
  An entry that an earlier build stored holds no record of them and places as before, until this build writes it again.
  An inference request that the upstream accepts, that repeats a warm message boundary under other tools or another
  system prompt than those that the boundary's entry records, and whose answer confirms no message boundary, ends that
  entry's warmth, and the routing log holds no `warm_prefix_expired` event for it.
- A shedding round plans each session where its own move would land: a nested subagent at its parent agent's account, a
  session whose requests carry no cache marker at the strategy's pick, and a session of another model among the accounts
  that serve that model. `move_cost` on the Sessions route and among a pool's pins reads that account too.
- When the companion mod reports a session's end, or a new instance of the mod takes a session over from a silent one,
  the router marks the pin of each agent of that session as ended. Such a pin reads `ended: true` on
  `GET /admin/sessions` and `GET /admin/pools/{id}/pins`, and the pool's figures and its shedding rounds leave it out
  until its agent's next request. The releases 0.1.0 and 0.2.0 counted such pins until they lapsed.
- The attention item `expired_between_turns` and the count `expired_between_turns_24h` of
  `GET /admin/keepalive/overview` leave out the expiry of an agent whose probes the keepalive stopped at the pool's idle
  limit, at its parked limit or under its horizon hold, as they leave out the expiry of an agent that ended or was
  released. The releases 0.1.0 and 0.2.0 counted such an expiry, and the item warned on it. `GET /admin/system` lists
  the report kind `keepalive_stop` under `router.dropped_reports`, and the metric `phoebis_router_dropped_reports_total`
  gains the series `kind="keepalive_stop"`.
- The routing log lists a session under a reservation's mark with the figures of the account that its own move would
  take.
- Behind a repeated rejection whose deadline is not later than the held one, the routing log's cooldown row and the
  cause of a pin's move name the deadline, the reason and the window that the router holds. The releases 0.1.0 and 0.2.0
  named those of the later rejection.
- A seat's model rate-limit cooldown lifts by the rule of its account cooldown, and a seat's cooldown keeps the highest
  share that a refusal brought while it stands. The releases 0.1.0 and 0.2.0 lifted a seat's model rate-limit cooldown
  at the first credits reading with room and kept the share of the refusal that was reported last. 0.2.0 took the share
  of a stream's head for a rate limit inside that stream.
- A plan change whose reload failed is read at the next profile read, and a weekly drop is listed with its cause in two
  cases where it read as a used limit reset or as no row. The detail of a `window_dropped` event gains `fell_at`, the
  instant of the first reading that showed the fall. An event that 0.1.0 or 0.2.0 stored holds none, and the unused
  allowance joins it by its own instant.
- A request whose only account state is advisor results, alone or beside web search results, is bound to its account as
  a request with web search results alone is. While its pinned account cannot serve, it waits only where the pool still
  lists the account and the account's obstacle ends before the pin's idle expiry, and otherwise the router places it on
  another account. Where that account refuses the advisor result, the refusal releases the pin that the placement wrote,
  and Claude Code 2.1.332 to 2.1.336 sends the request again without the advisor blocks. Where the account's allowance
  for a model with a week of its own is spent, such a request goes to its account, as one with web search results alone
  does. The releases 0.1.0 and 0.2.0 held such a request on its account whatever the obstacle, for up to 7 days after
  the pin's last use, or for the pool's affinity TTL where that is longer. Where that week or a shared window was spent,
  0.2.0 refused such a request under the overage policies `never` and `prefer_plan`, and under `allow` where the
  account's extra usage read as blocked. A token count, a keepalive probe and a request sent fast kept the pin's account
  there. An advisor result beside a file, a container or another server tool's result still holds its request on its
  account.
- At the byte cap the recipes of silent sessions leave first, then a key over its equal share loses its own, so an
  operator can read `evicted` on a recipe of a busy or parked agent.
- A failed request between two cold probes no longer resets the count that pauses a recipe.
- Probes that a gate withheld and kept-warm savings reach the Cache warming figures with the engine's next save, up to
  30 seconds later. The metric `phoebis_keepalive_skipped_total` counts such a probe at that save.
- A request whose caller leaves while the ledger's queue is full is recorded with each of its facts, and its row reads
  `canceled` with `client_gone`. The releases 0.1.0 and 0.2.0 lost the fact that waited for the queue, and where that
  was the request's first fact, they recorded no row for it. A full ledger queue also no longer delays a fact's copy to
  the other readers of the router's bus. The relay still waits for the ledger's room before it publishes the request's
  next fact.
- A read of an account's usage, its profile or its limit resets that fails before the whole request left the router is
  tried once more.
- After a restart, a usage-based seat's spend window takes its reset from the newest stored response head that named
  one, where that reset still lies ahead, and a spent seat waits for that reset. The releases 0.1.0 and 0.2.0 read an
  estimate there, the first of the next month, until the next head named a reset.
- On a Linux host, a hold on an account's usage reads ends on time behind a suspend of the host. The release 0.2.0 ran
  the hold on a clock that stops while the host is suspended, so a hold that was running at a suspend ended later by the
  time that the host slept.
- The keepalive's figures (the kept-warm savings, the skipped probes, the wasted probes and the early returns) file
  under the request class and the effort of their request, so a grouping by request class or by effort places them
  beside that request's own figures. The figures of the hours before the upgrade stay under no class and no effort, and
  so do the figures of each probe that a recipe retained across the upgrade sends or withholds before a turn of its
  agent arms the recipe again and answers.
- The label `client_version` of the metric `phoebis_keepalive_chain_contradictions_total` reads `other` for a client
  version that is no release, such as a prerelease build's, where 0.1.0 and 0.2.0 wrote the version's own text. The warn
  line of a chain contradiction still names the version, and the versions that are no release share one line per hour. A
  query or an alert on the series of such a version reads `other` instead.
- A pool's exhausted item clears at the next read of the conditions once a member of the pool is eligible again, and
  while 16 refused client versions hold, each further refused version reads under the shared item `other` and its
  series. The releases 0.1.0 and 0.2.0 held the exhausted item until a request of the pool succeeded. At 16 holding
  versions they gave the next refused version an item and a series of its own and took the version that had held longest
  off the list, so a query or an alert on one version's series reads a seventeenth version under `other`.
- The request detail and four more console reads answer one state of the ledger, where a request that landed twice could
  answer one landing's row with the other's attempts.
- The router writes a line at `warn` each time a periodic read of the registry changes, the refresh outcomes or the
  accounts for the Routing log's events fails, with the read's name and a running count of the failed reads. The
  releases 0.1.0 and 0.2.0 skipped such a read with no line. As in those releases, the Routing log lists none of the
  events of a read that fails until a read passes again.
- The router reads the storage key file through one open descriptor and stops one byte past the longest valid form, so a
  longer file is refused as an invalid key after its first 67 bytes, where the releases 0.1.0 and 0.2.0 read a file of
  any size to its end. The owner and mode warnings come from the open file, so for a key file that the process cannot
  open the start ends with the open's error alone, where the releases logged the warnings first.
- A re-paired account and an account deleted and created again under its id start with no refresh backoff. The releases
  0.1.0 and 0.2.0 kept the backoff that a failed refresh of the earlier credential armed, so a refresh that a `401`
  forced for the new credential sent no token request until that backoff ended, at most 15 minutes later.
- The Last error of an account's credential takes no refresh failure of an earlier sign-in. In the releases 0.1.0 and
  0.2.0 such a failure could land on the present credential where it arrived behind a disconnect and a new pairing, and
  the Credential list showed it until that credential's next refresh.
- A request no longer goes upstream with the token of another sign-in than the one that the router placed it on: a
  request to the model goes to another account, and a claude.ai feature call is refused as for an account that is not
  ready or whose refresh failed. In the releases 0.1.0 and 0.2.0 a request took the token of the sign-in that replaced
  its own where a disconnect and a new pairing, or a delete and a create under the same id, landed between the request's
  placement and its token, and the request then spent the allowance of the replacing sign-in where the router had not
  yet loaded the change.
- Where the refresh that finds out that an account has to be paired again ran for a request of the account's earlier
  sign-in, the router stops placing requests on the account at once. The release 0.2.0 marked the account in the
  registry there and kept placing requests on it, none of which the account served, until the router next loaded its
  accounts.
- A request inside a refresh backoff is served with the stored token while another process writes the registry. The
  release 0.2.0 held such a request for up to ten seconds, then moved a request to the model to another account, or
  refused it where the pool had no other, and refused a claude.ai feature call as for an account whose refresh failed.
- A registry or a ledger whose stored schema version is no number is refused with an error that names the stored text,
  by the start, `check-config` and `backup`, and such a registry by `recover-key` too. The releases 0.1.0 and 0.2.0 read
  such a file as one with no stored version: their start stopped with a database error that named a column,
  `check-config` passed the file, and `backup` wrote the default of a file with no stored version into its manifest. An
  operator whose start is refused for it restores the file from a backup.
- The `debug` line of a companion mod's session start that the router refuses because its key was created again after
  the start passed the key check is written under the log target `phoebis_relay::auth`, as the line of each key that the
  relay's key check refuses is, where 0.2.0 wrote it under `phoebis_session_engine::routes`. A log filter that selects
  the line under the session engine's target has to name the relay's.
- The relay refuses a request body that its parser cannot read, such as one with bytes behind its closing brace, with
  `400 invalid_body`, and a body that carries a top-level member more than once with `400 body_shape`. Under the
  releases 0.1.0 and 0.2.0 an unreadable body could reach the upstream where its top-level object was complete and it
  carried no billing hash. Of the repeats, both releases refused `metadata`, `model`, `stream` and `system`, and
  `safeguards` where a leg cut the member, and 0.2.0 also refused a repeated credit token where a leg cut the member.
  Claude Code sends neither, so an operator has nothing to do.
- The relay refuses a request body in which an object at any depth holds `$serde_json::private::RawValue` as its first
  key, raw or spelled with an escape, with `400 body_reserved_key` ahead of each parse. The relay's parser reads such an
  object as the JSON of the key's string value, so the relay's checks would read another tree than the bytes that go
  upstream. Claude Code writes no such key, so an operator has nothing to do.
- The relay reads the `cch=` field of the billing line as a JSON decoder reads the line, so a run of bytes that begins
  inside an escape no longer counts as the field. A line whose first `cch=` field, as a decoder reads it, is spelled
  with an escape is refused `400 body_shape`, whatever else the line holds. Each other line that holds such a run ahead
  of its field, or such a run and no field, is refused `client_drift`, and so is a line that holds a `cch=` name that
  reads as no field ahead of its field. The releases 0.1.0 and 0.2.0 took such a run for the field and could relay its
  body unchecked, and they relayed a line with such a name where the hash of its field reproduced. They refused a first
  field spelled with an escape `400 body_shape` only where the line's raw bytes held no `cch=`: elsewhere they checked
  another field or a run and could relay the body, or refused the line `client_drift` where they read no field, as for a
  line whose one field had a digit or its closing `;` spelled with an escape. Claude Code writes no such line, so an
  operator has nothing to do.
- On an inference request the relay reads the `metadata.user_id` string against the form that Claude Code writes, an
  object with one `account_uuid` key at its top level and a string behind it. A request whose string repeats the key,
  holds it in another place, holds a value that the relay cannot replace whole, or carries an object that the relay
  cannot read to its end or that the JSON grammar refuses, a second object behind the first among them, was relayed by
  the releases 0.1.0 and 0.2.0 and is refused at admission: with `403 client_contract` where the string's text is no
  object, or an object that the relay reads to its end with no such key at its top level, and with `400 body_shape` in
  each other case, an object that the relay cannot read to its end among them. A string that both releases refused with
  `403 client_contract` answers `400 body_shape` where the relay cannot read its object to its end, or where the object
  holds the key at its top level with a value that is no string, with a string value whose end their search did not
  find, or in a spelling that their search missed, one with a space ahead of its colon for one. Claude Code writes the
  key once, so an operator has nothing to do.
- A caller's repeated `Connection` line on an inference request goes upstream as one `connection: keep-alive` line. The
  relay reuses no upstream connection whose answer holds the token `close` on any `Connection` line, whose chunked
  answer also carries `Content-Length` lines that do not name one number, or behind whose body the relay had read more
  bytes.
- A request that the releases 0.1.0 and 0.2.0 relayed is refused with `403 client_contract` where it carries one of
  nine headers on more than one line, or with a value that is not visible ASCII: the agent id, the agent type, the two
  compaction hints, the parent agent id, the prompt id, the request class, the session id and the user agent. The
  releases read the first line of a repeated header and relayed each line, and they read a value outside visible ASCII
  as absent. Such a request that the releases refused at a later step, for a client drift, a body's shape or the
  selection, answers `403 client_contract` in place of that step's code, and so does one that an enforcing guardrail on
  `absent` for one of the nine blocked, where the request carries a line under that header which the relay reads as
  text. Claude Code sends each of the nine once, so the refusal asks nothing of an operator. A guardrail's
  `header` condition on another header reads each UTF-8 line that the request carries under its name, and a value
  outside visible ASCII as its text where the relay forwards the line. The releases read the first line alone and such a
  value as absent. A guardrail on `absent` for such a header therefore no longer blocks a request that carries a line
  under it which the relay reads as text, and an operator who relies on that block adds a condition on the value.
- An upstream answer coded with zstd that ends inside its frame no longer passes as a whole answer. The relay ends such
  a streamed answer with an error and, where no `error` event came ahead of the cut, files it as `stream_undecodable`,
  where the releases 0.1.0 and 0.2.0 filed `stream_incomplete` or the head's own outcome. For such an error answer it
  answers `502 upstream_undecodable`, where the releases forwarded what had decoded of the part that arrived, under the
  upstream's status.
- The router no longer passes on an upstream answer with no chunked coding whose `Content-Length` lines disagree or
  hold a value that is no number, a single such line included. A request to the model gets `502 upstream_cut` and
  reads `failed` with `stream_cut`, a claude.ai feature call gets `502 upstream_unreachable`, and a fetch of the model
  catalog or a call of the router's own on the control plane fails. The releases 0.1.0 and 0.2.0 framed such an answer
  by its first `Content-Length` line: they forwarded the bytes that the line named, or read the answer to the close of
  its connection where the line held no number.
- The file inputs of the Artifacts MCP server work through the feature listener. The router admits the `PUT` that
  sends a file of `publish_files` by the token that the keyed grant of the hidden tool `authorize_upload` handed out,
  and forwards it without a credential. It reads the token from the answer to a call whose lines
  `mcp-method: tools/call` and `mcp-name: authorize_upload` name that tool. The releases 0.1.0 and 0.2.0 refused that
  `PUT` with `401 auth_missing`, so each such call failed with `put_failed`. An upload that no token admits gets the
  same `401`, and `phoebis_feature_refusals_total` counts it under the new code `upload_token_unknown`.
- A model id of more than 256 characters in an upstream's listing leaves the router's listing, and the model rules of a
  key and a pool refuse a model name that long. The releases 0.1.0 and 0.2.0 listed such an id and allowed such a name
  under each list of model rules. The upstream lists no id that long, so an operator has nothing to do.
- The account routes refuse a secret that holds a control character with `400`. A token answer whose access token holds
  one fails the pairing that read it or ends the refresh that read it as uncertain, and the stored credential stays as
  it is. The router sends no upstream request whose header name or value holds a line break or a NUL byte.
- `GET /v1/models` with both `after_id` and `before_id` answers the rows strictly between the two ids, the last `limit`
  of them. The releases 0.1.0 and 0.2.0 answered such a request with the last `limit` rows after `after_id`, and the
  page did not end at `before_id`.
- The launch script on the claude.ai features page changed: its second run checks the file that it reads, it writes its
  shared env file and its CA bundle whole, and each start sets its state directory to mode `0700` and removes its own
  names there, and a link at one of its three shared files, ahead of its writes. Each user copies the script from the
  page again.
- A start that cannot load a certificate or bind a port fails ahead of its calls to the upstream, and a connection made
  while the start fetches waits for the listener. The releases 0.1.0 and 0.2.0 fetched each account's catalog and usage
  first, so a token refresh that such a start cut left its account in need of a new pairing, and they refused a
  connection made in that time. During a start's fetches `phoebis health` reports that the proxy sent no status line,
  after its 3 seconds, where it reported a refused connection at once, and `phoebis status` waits for each of its admin
  reads up to its `--timeout`.
- A feature CA file whose certificate is no CA, or whose key usage leaves out certificate signing, is refused at the
  start and by `check-config`. The releases 0.1.0 and 0.2.0 started on such a file, under which a client refuses each
  certificate that the router issues. A file that the router made passes. An operator whose start is refused removes
  both CA files, so that the next start makes a new CA, and gives each user the new fingerprint for
  `PHOEBIS_FEATURE_CA_SHA256`.
- A `POST` under `/api/frame/` whose path holds a `%u` escape, in either case, with four hex digits is refused with
  `403 feature_not_allowed`.
- An admin write without a bearer token whose `Origin` header holds a byte outside ASCII is refused with `403`, where
  the releases 0.1.0 and 0.2.0 treated it as a write with no `Origin`. A script that sends such a header sends an
  `Origin` in ASCII that names the request's own `Host`, none, or the admin secret as a bearer token in place of the
  session cookie. A logout clears the session cookie under the login's rule, with `Secure` where the admin listener
  terminates TLS or the request carries `X-Forwarded-Proto: https`.
- The `404` of a pairing session that another admin session owns reads `pairing session not found`, as the `404` of an
  unknown id does. A script that told the two texts apart reads one text. A pairing whose code exchange ends after the
  pairing's ten-minute deadline answers its callback as an expired session, where the releases 0.1.0 and 0.2.0 answered
  the callback with the account's identity, or with the `409` of a session closed during the exchange, and refused the
  confirm that followed as expired. Where the upstream rejects such an exchange, the callback still answers `502` with
  the upstream's detail, and the pairing's session reads `expired`, where it read `failed`.
- A pool's label past 256 bytes answers `400`, as an account's and a key's does. A pool that holds a longer label keeps
  it until a save names the label, which each save of the console does, and that save needs a shorter one.
  `check-config` refuses a configuration file that names one address for two listeners or an `admin.secret_env` that is
  no name of an environment variable (an empty name, or one with `=` or a NUL byte). The releases 0.1.0 and 0.2.0
  printed such a file as valid and failed at the start. Each other command that loads the file refuses it too.
- The request list and the Analytics reads answer a `keys` filter of a thousand keys and more. The releases 0.1.0 and
  0.2.0 answered `500` there, which the Requests and the Analytics view showed where "Select all" picked about a
  thousand keys.
- The warning that the account list writes when it cannot read the stored profiles and terms names no account, also
  where the registry holds one account. The releases 0.1.0 and 0.2.0 wrote the field `account` on that line for a
  registry of one account. A log filter that picks that line by the field picks it by its text instead.
- From this release on the release archives carry a provenance attestation, and the installation page gives the command
  that verifies one.
- A source build whose console step fails ends in an error, where 0.1.0 and 0.2.0 printed a warning and built a router
  with the placeholder page. A builder who wants the router without the console sets `PHOEBIS_SKIP_UI_BUILD=1`.
- The detail of an `account_state_changed` event in the routing log keeps the upstream's sentence in `detail` when the
  ledger's poll of the registry writes the move ahead of the router's event. The releases 0.1.0 and 0.2.0 wrote a null
  there. The registry moves to schema 17 at the first start of this build. The builds 0.1.0 and 0.2.0 refuse it
  afterwards, so the backup taken ahead of the upgrade is the way back.
- The proxy listener serves `GET /v0/companion/session`, the read behind the companion mod's session line. It answers
  the display pin of the asking session, which is the main agent's conversation pin or the record of that pin once the
  router took it away, with the pin's cache and the keepalive's plan for it, its runway on its own account and after a
  move, and its bind. A read that names a cursor in `after` also takes the actions that the router recorded for the
  session above it, such as a bind's start, a move of the pin or a stop of the keepalive's probes ([The session
  route](relay.md#the-session-route)). The route takes the key's `allowance` permission, as the allowance route does, so
  both routes answer a key with `allowance` off with `403 companion_not_permitted`. The session route writes no ledger
  row and counts in no request figure.
- The hint under Allowance tool in the key dialog names the companion's session line: "The model may read the pool's
  allowance through the companion, and the companion draws its session line." A key with the toggle off loses the
  session line of its sessions with the allowance tool.
- Each acknowledgment of `POST /v0/companion/events` carries `action_sequence`, the number of the newest action that the
  router keeps for the session, and 0 for a session that holds none. A reader of an acknowledgment passes over a member
  that it does not know, and the protocol number stays 1 ([The companion protocol](relay.md#the-companion-protocol)).
- Each pin of `GET /v0/companion/allowance` answers `bind`: what keeps the pin's session on its account (`class`, `hold`
  or `release`), what in the request decided that (`cause`, `block_type` and `message_index`) and the request that
  started it (`since` and `request_id`), or null for a pin that nothing binds ([The bind
  object](relay.md#the-bind-object)). On `GET /admin/sessions` a session's row and each of its pin lines answer the same
  `bind` beside `account_bound`, which stays, with `since` in Unix milliseconds. The releases 0.1.0 and 0.2.0 stored no
  cause, so a bind that one of them stored answers the class `hold` and null for the five other members until the pin's
  next conversation request that is not portable.
- The hover of the badge `bound` on the Sessions view names the bind's class, what decided it, and the request that
  started it with its instant. A pin of the class `release` no longer reads that the router keeps it on its account: its
  hover says that the router moves the session where its account cannot serve it in time.
- The console cancels a read that a newer one replaces, so a page whose filters change several times waits for the
  last read alone. A late answer of an earlier login no longer signs the operator out.
- The attention line's poll rests while the console's tab is hidden and reads once when the tab returns to view, as each
  other poll of the console does. After an upgrade from 0.1.0 or 0.2.0 a console left in a hidden tab past the idle
  bound asks for the login again on the return, unless the login was made with "Stay logged in", and nothing has to be
  set.
- An address of the console that names no view reads a "Page not found" page, and a view that fails while drawing reads
  the console's own error page on each view. Both keep the navigation in place.
- A front that answers `200` with a body that is no JSON reads as a failed call with a notice that names the route, and
  the page behind it draws no empty state for it.
- The Accounts view draws an extra usage line whose monthly limit is 0 with the hatched track of a meter that holds no
  share.
- The Analytics view's Burn tab reads the member budgets again with the view's auto reload.
- The Keys view's search finds a key by its prefix whatever the case of its letters.
- A Tab off the end of a row menu closes the menu.
- Each expanding row of the Meter view, the Routing log and the Sessions view opens from a button in its first cell,
  which names the row and says whether it is open.
- Escape closes the navigation drawer of a narrow window, and its toggle says whether the drawer is open.
- The pairing dialog's "Open in browser" link no longer moves the address while it is disabled.
- The Tab key stops once on a tab list, on its selected tab, and the arrow keys, Home and End move between the tabs.
- The 6-second notice of a failed call carries a Dismiss control, so it no longer has to stand its whole time over the
  buttons under it.
- The key dialog's Inherit option reads `Inherit (waiting for the pool list)` while the view's pool list is out, where
  it read `Inherit (None (refused))` for a pool that the dialog had not read yet.
- After a used limit reset the Accounts view's allowance block shows the use's row with no press on Refresh.
- The pool dialog's Wind down hint says that cold sessions move off once another account can serve.
- The Keys view's layout and the Requests view's drawer switch by the width of the content, as the Cache warming grid,
  the Dashboard's bottom row, the day tiles and the routing log's Model column do, so in a browser that draws a classic
  scrollbar both switch at a window that is wider by the scrollbar.
- An open Sessions row of a session that its companion mod ended says so. Where the session sent no request it reads
  "Nothing is scheduled because the session ended before it sent a request.", where it said that the session has sent no
  request yet. Where the session sent requests and holds no recipe line it reads "Nothing is scheduled because the
  session ended.", where it said that the last request left no cacheable prefix to replay.
- A long session view of the Analytics view on a custom range under auto reload keeps its sums to the newest 10,000 rows
  of the request log, where its log grew past the count that its "Partial" line names. Where more than one page of 500
  rows lands between two reloads, the reload reads further pages until it meets a row that the view holds, where the
  releases 0.1.0 and 0.2.0 read the first page alone and left the other new rows out of the sums.
- The candidates table of the Routing log view's decision card takes further lines in its window cells where the table
  would pass its card, as on a record with wide figures. The releases 0.1.0 and 0.2.0 let the table scroll sideways
  there, with its last columns past the card's edge.
- The pool dialog's shedding preview says where a member's stretch round waits for the pool's save.
- The pool dialog's shedding preview says where a reservation round cannot be read for a member in overage.
- The pool dialog's shedding preview opens with "No other member" beside a member that it holds back or cannot read.
- The pool dialog's shedding preview gives each member its own reason where the rounds of several members would mark
  nothing for different reasons.
- The pool dialog's shedding preview and a shedding round's row in the Routing log tell two sessions apart whose ids
  join to one text.
- A session view of the Analytics view with no request in the range reads a dash for each cost in the legend of "Write
  cost vs read cost", where it read $0.00, or 0% under the Unit switch's Native position. Under a dollar position the
  hover of a bucket draws nothing there, where it read $0.00, and both hold under Billed dollars or Dollar equivalent
  for a range with no request of that side too. Under the Native position the card's subtitle reads a dash for each
  figure of the billed requests in such a view, where it read $0.00, and the hover of a bucket with no request reads a
  dash for each cost, where it read 0%, in such a view and in each session view with subscription requests.
- The spoken label of the token bar in the Requests view's drawer reads "1 token" for a request of one token.
- With Include probes off, the Cache warming tab of a session view of the Analytics view reads no "No traffic in this
  range." where the session's range holds probes alone. Where none of them was a billed probe, the release 0.2.0 drew
  that sentence above a table that listed the session's pool, and 0.1.0 drew it above an empty table.
- With Include probes on, the Analytics view's Cache warming tab sends no second request for the view's breakdown and
  series to draw its tiles and charts under the Unit switch's Native and All in dollars positions. Under All in dollars
  the tab's tiles and charts draw from the view's own answers with no second load, and under Native the Probes by
  outcome chart does. The releases 0.1.0 and 0.2.0 requested both a second time and drew the tab's skeletons until the
  second answers arrived.
- Under a failed read the Analytics view draws no panel, and its selected tab names none. In the releases 0.1.0 and
  0.2.0 the tab's `aria-controls` named a panel that the page did not hold.
- With Include probes off, the Analytics view's Cache warming tab reads no "No traffic in this range." above a by-pool
  table that lists a pool. The releases 0.1.0 and 0.2.0 drew that sentence there for a range whose only rows were
  plan-funded probes.
- The Routing log's detail of a router start reads Down from at the previous run's clean stop, and Last ledger row at
  the ledger's last row where that run wrote no stop. It draws no Held requests line. The releases 0.1.0 and 0.2.0 drew
  Down from at the ledger's last row beside a Held requests line, and a start that either release wrote reads Last
  ledger row.
- The Cost tab lists the fee of a group's web searches as a part of its own, "Web search", in the dollar Cost by table
  and in each cost ring that draws dollars, so the listed parts sum to the cost.
- Cache by model keeps a model's row that counts no request while the row holds cache tokens, and the Native unit's Cost
  by table keeps a group that counts no request while it holds a Pro-week figure, so each table's rows sum to the totals
  beside it. A subscription group of that kind draws no billed `$0.00`. With one account named, the Native unit's Cost
  tile hover leaves out a shared window that such a row's shares lack, where it read the other rows' share of that
  window as the account's.
- The Cache warming details of an open Sessions row read `no allowance left` for a recipe under the cause `spent`, where
  they read `spend cap reached`, and the cause's sentence names a plan window that stays spent for as long as the recipe
  would be probed, beside the spend cap.
- The pool dialog's shedding preview reads no round on a window whose utilization reads 100 % or more, as the router
  runs none there, and reads the member's next window, where it drew a round on such a window or said that the member's
  stretch round could not be read.
- The Native unit's Cost by table and the Cost by chart keep a group that counts no request and that the cost model
  priced nothing, such as the row of an advisor's model with no weight, so the table and the chart's note name the row
  behind the dash of the Cost total.
- The pool dialog's shedding preview reads `A round there would mark no session: none burns.` for a round whose
  sessions are each served in dollars at a burn of zero, as the router leaves such a session out of its round, where it
  read `none is priced.`
- The router and the console build on the patched releases of the dependencies that `cargo audit` and `npm audit` named
  on 2026-12-06 and 2026-12-07, React Router, the JSON parser `serde_json`, the bundled SQLite, the URL parser `url`,
  Vite and the `zstd` crates among them. An operator has nothing to change.

## 0.2.0

The first start of 0.2.0 moves the registry to schema 12 and the ledger to schema 8, and 0.1.0 opens neither of them
afterwards. Take the backup of [Upgrades and renewals](operations.md#upgrades) before the upgrade, since restoring it is
the only way back to 0.1.0.

- The analytics routes answer `cache_write_5m`, `cache_write_1h` and `thinking` on a group's `cost`, `billed` and
  `equivalent_split`, beside the four parts, which still sum to the total.
- The unused allowance route orders the rows of one week by their observation, newest first. One week holds each row
  whose reset lies within a minute of the week's newest reset. A script that read the order as documented has nothing to
  change.
- A pin reads warm from a cold turn on, in the Sessions view and among a pool's pins, where it read cold until its next
  turn.
- A cold main turn ends the auxiliary-only state of a pin that only helper calls had used, so the Sessions view lists
  the pin from that turn.
- The turn that confirms a compaction carries no previous size and counts no expiry between turns.
- A pin keeps the cache TTL of the request that last refreshed it, so a helper call behind a turn no longer shortens it.
- The routing log's event for an expired warm prefix is written when the entry's cache lifetime ends, where it waited
  for the pool's affinity TTL before. An entry that the cache never confirmed writes no such event, and neither does a
  warm entry that a report of another cache lane overwrites, where 0.1.0 wrote one at the pool's affinity TTL.
- The routing log's event for an expired warm prefix names when its entry was written, as `written_at` on its `deepest`.
- The probe counts of the analytics routes and of the Cache warming overview answer `unsent_failed`, the failed probes
  that the router refused before any attempt.
- The series route answers `input_transformations_reported_from`, the instant from which its reported count of dropped
  thinking blocks is whole. The ledger moves to schema 8 at the first start of this build: 0.1.0 does not open it
  afterwards, and the backup taken ahead of the upgrade is the way back.
- The count of expiries between turns takes a short read past the entry's lifetime unless its miss reason names a
  change, so a turn whose answer reads `previous_message_not_found` or `unavailable` counts. The first start of this
  build folds the retained requests again under the rule, and an hour whose requests the request retention already
  dropped keeps its count.
- Time in cooldown on the Accounts tab counts the account's own cooldown alone, and a cooldown of its fast lane or of
  one model on it no longer adds to it. Hours that an earlier build booked keep that time, up to the cooldown's clear,
  until the rollup purge drops them.
- Each boundary of a static prefix that a destination holds takes the lifetime of the cache marker that covers it, so a
  shorter marker on a system block no longer shortens the time that the tools stay held. A move's `rewrite` in the
  routing log and `move_cost` on the Sessions route read the tools as held for that time. A marker on a tool that is not
  the last confirms no static boundary.
- Where a session's live pin is released off its account or left behind by its pool, the router books the session's
  cache write on its destination less the static prefix that the destination already holds, as it does for a rule's move
  and a failover's landing, and the placement reads that smaller write when it picks the account. A move that a helper
  call fires reads that prefix by the static boundary and the cache lane of the session's pin.
- A move rule no longer lands a session on an account whose shared window is spent, so a session on an account that
  winds down toward its subscription end stays there while each other account is spent. A decision record no longer
  lists such an account among the siblings that a move's gate read.
- A session marked by a reservation's round reads no move cost while each other account stands under its own
  reservation. Its `move_drop_size` and `move_drop_cost` then read null and its `move_size` reads the whole prompt with
  no held prefix, where 0.1.0 read the three at the refused sibling.
- A reservation's round no longer runs, and holds back no other round, on an account whose sessions of another model
  have no priced burn.
- A shedding round plans each session at the account its own move would take, so the round prices the move with the
  cache that this account holds, and `move_cost` on the Sessions route and among a pool's pins reads that account too.
- A reservation's round stops marking sessions onto an account once the rewrites that it planned there take that
  account's room under its reservation.
- A session with a 5-hour mark on a pool that slows its sessions keeps its account once the window's reset, or the
  account's end where it comes first, is nearer than the stretch threshold, and pays no rewrite.
- The attention item on an unavailable feature account leaves out the selection of a revoked key.
- `move_cost` on the Sessions route and among a pool's pins answers 0 for a move that costs nothing, where it answered
  null, and null where no price or no destination stands. A script that took a null as 0 reads the same figure.
- A session that returns after its pool's affinity TTL and more than 7 days after its last request is placed as a new
  session.
- The router refuses a request that holds account state for a model with a week of its own where its account's allowance
  for that model is spent, in the model's week or in a shared window: with `429` `accounts_exhausted` and the window's
  reset, or with `503` `accounts_unavailable` where the window names no reset. 0.1.0 sent such a request upstream. An
  operator who wants such requests served sets the pool's overage to `allow`. A request sent fast is not refused, since
  it draws usage credits and no plan window.
- The router prices the thinking that a move drops from the accounts' organizations where the pair of accounts holds no
  fact of its own, so such a move inside one organization is priced with no drop unless a pair of the model showed a
  drop under the end user's reason. A pair of two organizations can show such a drop too. The registry moves to schema
  12 at the first start of this build: 0.1.0 does not open it afterwards, and the backup taken ahead of the upgrade is
  the way back.
- For Fable 5.2, Haiku 5.5, Mythos 5.2 and Sonnet 5.5 the router prices the thinking that a move between accounts of two
  organizations drops from the first such move on, with no move that showed the drop first.
- For four kinds of request (a keepalive probe, a non-portable request, a request that follows a session's account state
  and a token count) the router no longer forwards a fallback credit token to an account of another organization than
  the one that issued it. The router also cuts the token where it knows the organization of neither account or of one
  alone, as for an API-key account, so such a request goes without a credit that the upstream would have applied inside
  one organization. A body of those four kinds that spells the token twice or with an escaped key toward such an account
  is refused `400` with the code `body_shape`.
- A session keeps its burn figures and, for a non-portable request that holds another reference than a web search
  result, its account across a request that the upstream refused with a client error. The burn figures stay where a
  move, a failover's landing or an agent's return carried them onto the refused request's pin.
- A usage reading no longer lifts the cooldown of a usage-based seat.
- A seat's cooldown keeps the spend share that its refusal named, so a credits reading taken between the refusal and its
  record no longer sets it.
- A window's drop now waits for the account's profile read to answer, so a plan change reads as one on the unused
  allowance: the drop is written at the first poll behind the read's answer, which is the same poll as before where the
  read answers ahead of the next poll, and at the first poll half an hour behind the fall where no read answers.
- `recover-key` prints the counts that it announced, and a failed recovery names the schema version that the registry
  stands at. A script that matched a failure text by its words has to match the new text.
- The report at the end of an ordinary turn is no longer refused once and sent again.
- A wasted probe is no longer counted twice where the router stops uncleanly. It reaches the figures with the next save
  of the engine's state, and a stop between that save and the ledger's write leaves it uncounted. A wasted probe that
  landed after the last successful save also stays uncounted where the router stops uncleanly ahead of the next save, or
  stops while saves fail.
- A mod that still holds a key's earlier secret no longer takes a session from the key's present holder.
- A step of the host's clock no longer lengthens or shortens the pause between usage reads of an account.
- The analytics reads price a boundary hour from one state of the ledger, so a figure no longer mixes the hour before
  and behind a write that lands during the read.
- The refusals of the client's routine feature calls write at `debug`. An operator who counted them in the default log
  raises the level for the relay's feature target (`RUST_LOG=info,phoebis_relay::features=debug`).
- The router refuses a `POST` under `/api/frame/` whose path holds a byte outside ASCII.
- A failed token refresh of an earlier sign-in no longer marks the account's current sign-in as needing a new pairing.
- The start, `backup`, `check-config` and `health` print a refused `keepalive.max_retained_bytes` once, where they
  repeated the line under `Caused by:`.
- A session expiry above 9,223,372,036,854,775 seconds no longer ends each session at once.
- The Cache warming overview's answer counts the requests that came from another instance than the session's registered
  one.
- A Sessions row's cache warming summary names the agent that it reads.
- An account that is deleted and created again under its id starts each agent's learned cache lifetime anew.
- `GET /admin/analytics/burn` answers an unknown `group_by` in the form `group_by: unknown variant ...`, the API
  document lists the parameter's words, and a script that compares the old sentence has to read the status.
- The API document types `waits_for` of a hold, `status` of an exhaustion, and `key_id` and `key_created_at` of an
  analytics group row as never null, and a client generated from the document loses the null case of the four.
- The log lines of the session engine's save and load name the session engine and its sessions and agents in place of
  "keepalive". A log filter or an alert that matches the old texts has to change.
- After an account is created or deleted, the Accounts page moves on once the list has been read again, where the
  operator still stands at the address of the action, and a failed read behind a new account shows the missing-account
  note at that account's address.
- The key dialog's notice on a pool move draws the warning icon and is announced when a move is picked.
- A failed read of the return rate, of the pool's pins or of a key's effective list offers Try again inside its dialog.
- The serving table's `winding down` standing on a pool card and the pool dialog's shedding preview read the plan-ended
  flag where it comes before the saved end.
- The pool dialog's shedding preview counts a slowed member's sessions at their unslowed burn, names the reason of a
  reservation round that would mark nothing, follows an edited stretch threshold, and reads a usage-based seat as a
  destination.
- The Dashboard's bottom row, the day tiles, the routing log's Model column and the Cache warming grid keep their fit in
  a browser that draws a classic scrollbar.
- A pool warning's link stands in its sentence with no gap ahead of the period.
- A failed call's toast draws above an open dialog.
- The definitions of `PLAN`, `PRIVATE_HOSTS` and `SETUP` on the Settings view's client configuration card quote the
  values that the terms hold.
- A reset dialog on the Quota view that opens on its confirmation announces to a screen reader that the reset has
  nothing to clear yet.
- The Features selects of the key dialog and the pool dialog name a stored account as waiting until the account list
  lands, and by its id alone when the list fails to load.
- The request drawer's Usage table keeps Server tool calls and Estimated cost, and the token bar's Thinking and Output
  legend rows and segments name the whole output count on hover.
- In a session view the Cache warming tab counts probe rows whatever the Include probes toggle says, and the partial
  note names its bound in rows of the request log.
- The Peak 5-hour utilization card of the Analytics view lists in its tooltip the accounts that its legend lists.
- The Analytics bars of moves by fit draw `ending` and `spent` at their place in the router's order, each in an ink of
  its own. In the Routing log view's decision card the Runway of a candidate inside its wind-down reads a dash and the
  verdict `no fit` gains a hover, and a pin moved panel draws no Runway for a landing on a member inside its wind-down.
- On the Sessions view a recipe's line under the cause `evicted` says that the cache warming evicted the recipe to make
  room, and one under `storage limit` that its evictions could not make room.
- The Sessions view's badge for a pin that holds state on its account reads `bound`, and its hover no longer says that
  no rule moves such a pin.
- The "+N" hover of a Sessions row names each agent with its id behind its label.
- An open Sessions row names a session that has sent no request and a session that no companion mod registered, each in
  a sentence of its own.
- The Accounts view's four weeks' total, where it reads a dash, names in its hover the plan of the first row of its
  column that prices nothing.
- The Pools view's Regime picker lists a pool's regimes in the cost file's order, as the Plan rates tab of the Cost
  reference dialog lists them.
- The Cache warming tiles of the Analytics view no longer count a probe that the router refused before any attempt as
  sent.
- The session view's count of expiries between turns takes a short read past the entry's lifetime unless its reason
  names a change, as the routes' count does.
- The Analytics view's Cost split draws six token kinds, and its Cost by table splits Cache write by lifetime, gains
  Thinking and leaves the thinking share out of its Output column. What an operator has to do: a saved link sorted by
  Cache write names one of the two new columns.
- The Time in cooldown column of the Analytics view's Accounts tab says on hover that it counts the account's own
  cooldown.
- The routing log's Shed station names a Fable reservation that fires no round because no session there holds a priced
  burn.
- The pool dialog's shedding preview names a member under its Fable reservation whose sessions of another model hold no
  priced burn, and predicts no round there.
- The Cache cell of a Sessions row reads the agent that the router's summary names. A row none of whose agents holds a
  recipe reads `no recipe`.
- In the Cache warming details of a Sessions row, a recipe's line with no measured cache lifetime reads a dash in TTL.
- The Dropped thinking blocks card of the Analytics view draws its uncovered state for a range that reaches back past
  the first whole hour of the reported count.
- The Dashboard's Cache warming overview counts the requests that came from another instance of the companion mod than
  the session's own.
- In the routing log, a mark cleared panel reads `healed: the reset came nearer than the threshold 30 min` for a mark
  that healed because its window's reset, or its account's end where it comes first, came nearer than the pool's stretch
  threshold.
- Behind a failed list read after a delete, the Accounts view no longer lists the deleted account or opens its detail.
- With auto reload off, the Accounts view's own reads for a paired account's first reading wait for a list read that is
  still out.
- The pool dialog's shedding preview no longer reads an account that the form adds as a destination while that account
  is paused or flagged.
- A session view of the Analytics view with no request in its range reads its cache warming figures as not available,
  where it read zeros.
- An open Sessions row no longer says that nothing is scheduled while the router's summary names an agent whose line the
  page has not read.
- `deploy/compose.yaml` names the router's image, and the proxy's in its commented service, by the tag `latest`, where
  it named `0.1.0`. With it, `docker compose pull` fetches the newest release, so an operator takes the backup of
  [Upgrades and renewals](operations.md#upgrades) ahead of the pull.

## 0.1.0

Initial release.
