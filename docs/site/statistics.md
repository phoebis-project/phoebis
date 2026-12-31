# Statistics

This page is for the operator reading a figure's meaning or alerting on a gauge: it describes what the ledger records
and how long it keeps it, how a request is priced in dollars and as a share of a subscription window, what the metrics
listener exports, and which conditions the router raises. The console's views are on [The console](console.md), and
the admin routes that serve their figures are in the [API reference](api-reference.md).

## The ledger

Every request that finished lands in the ledger, a second SQLite file beside the registry (`stats.ledger_path`): one row
for the client request, stamped with the instant the ledger wrote it, and one row for each upstream attempt it took.
`GET /admin/requests` filters on the stamp as `landed_after` and answers as `landed_through` the newest stamp that the
ledger holds, whatever rows its filters admit, or the `landed_after` that the read names where that is larger. The
answer stays at or under the read's `to` where the read names one, unless the read marks a fixed-end range with
`fixed_end`, which lets `landed_through` pass `to` so a row received before the end and landed after it is read once.
The Requests view's auto reload polls a preset range by that stamp with no `to`, so the route reads to its own clock.
The relay waits for the ledger's queue when it must, so a row is never lost to a busy moment. A request whose client
leaves before the head or while its answer streams lands as a canceled request with the code `client_gone`, keeping the
attempts it reached. A request the router's own shutdown ends past its drain window, after the head or before one, lands
the same way under the code `router_shutdown`. A request that the relay refused, or whose rejection it forwarded, keeps
the status, the outcome and the error code of that answer where its client leaves, or the router's shutdown cuts it,
while the completion waits for the ledger's queue. The analytics count a client's cancel among the requests and apart
from the failures and the error codes, while a cancel under `router_shutdown` or `account_canceled` and a probe's cancel
stay failures. Captured bodies are the one best-effort part, since a stream may outrun its recorder, and a capture whose
chunks were lost is stored as truncated with a `ledger_gap` event naming the request. Once a request finishes, it is
folded into the hour's rollup in the same transaction as its rows, which is what the analytics routes report, so a long
range costs one row per hour rather than one per request.

Every routing decision lands as its own row in a decisions table beside the attempt rows: one zstd-compressed record per
decision holding the request's facts, the settings in force, every pool member's standing at decision time, the rule
walk and the outcome, keyed by the request and the decision's place in it, so a hold and the placement after it are two
rows. The small trace on the attempt row stays for the analytics. The router emits the record as it emits its events,
and the ledger stores it.

A `ledger_gap` event names one of these reasons:

| Reason | Meaning |
| --- | --- |
| `attempt_missing` | The bus dropped an account's selection, so the trail is short an attempt row. |
| `capture_budget` | Past the 64 MiB capture budget, the largest capture, the oldest among equals, gave up its bodies. |
| `chunk_dropped` | The completion counted more published chunks than arrived, so the tail was dropped at the bus. |
| `chunk_skipped` | An interior chunk of a capture was dropped at the bus, and the capture is truncated from there on. |
| `expired` | The completion never reached the ledger within the 35-minute in-flight window. |
| `in_flight_cap` | The 16,384 requests in flight were reached, and the oldest entry was evicted to make room. |
| `poison` | A record without money failed on its own row after its batch's retries and was dropped. A priced one is parked instead and counted in `phoebis_ledger_parked_priced_total`. |

The request row names the key, the pool, the session, the agent and the model, the kind and transport of the call, the
status and outcome (`canceled`, which counts apart from the failures where the client left, `exhausted`, `failed`,
`incomplete` for a 200 answer whose body ended before its end, `rejected`, `succeeded`), and the error code
(`stream_cut`, `stream_incomplete`, `stream_stalled` or `stream_undecodable` under `incomplete`, and `stream_cut`,
`stream_stalled` or `stream_undecodable` under `failed` for a forwarded answer of another status whose body was cut,
went silent or did not decode). Any other forwarded answer of 400 or more files the upstream's `error.type` as its code
where that type is an identifier of at most 64 bytes, else `upstream_<status>`, and such an answer an earlier version
stored has no code. An `error` event inside a stream files its `error.type` under the same bound, else `error`. The row
carries the time to first byte and to first token, the duration, the bytes sent and received, whether the response was
served kept warm, and whether its body was captured. It names the client's user agent and class
(`claude-code/<entrypoint>` or `other`), the gateway hints it sent (the agent type, the compaction and context-compacted
markers, and the summed tool durations of the turn before), the turn origin off its attribution line, and its auto-mode
standing as admission read it: `server` for a request that asked for a server-side check, `stripped` for one whose
`safeguards` member a release up to 0.4.1 dropped, or `body_shape` for a refusal for the body's shape before any
upstream saw it. It names its classifier standing, `client` for the client's own auto-mode classifier call (the class
`auxiliary` with the beta), `client_off` for one whose committed attempt ran off its judged turn's account, or one with
no turn to judge, and the item or the header fault that a `client_contract` refusal named. The request's shape is
recorded as the effort, the thinking mode and budget, the output limit, the tool, system-block and message counts, the
context edits, the temperature, and the requested speed and service tier. The row also names a session that branched
from another conversation: that conversation's root and the matched depth. The session the row names is the client's
own, and the Sessions view groups a row by it. The request row records who put the cache diagnostics member on the body
the upstream compared: the client, the router, or none. It records the same for the thinking-binding token: the client,
the router, or none where no token went out. It records whether the body carried a `cache_control` marker or the pool's
cache TTL policy added one, so the hit ratio can leave out a request that could not read a cache. The request row
carries its serving attempt's account, speed, outcome, token counts and the thinking blocks its answer listed, written
when the request lands. A row an earlier version wrote fills in slices of up to 10,000 rows, the newest first. Each
start fills one slice, and its log line names the rows it filled and the rows left. While the router runs, the hourly
purge fills the rest, slice after slice, each ending after the row in progress once a write is waiting, and a log line
names the rows it filled once no row is left.

The attempt row names the account and its kind, whether the account is a usage-based seat, the upstream status, request
id and message id, the outcome, the cooldown the attempt set, the stop reason, the model the answer names when it
differs from the one the router resolved, the speed, the region inference ran in, the tokens a context edit cleared, and
a refusal's category and recommended model. It carries the five token counts, with the thinking share of the output and
the web search and fetch calls the answer made, the cache miss reason the diagnostics beta reports, the thinking blocks
the answer's `input_transformations` lists, per kind, the upstream's type and reason, as the blocks and the lowest
message they reach, an empty map for an answer that listed none and nothing for an answer without the member, the
unified rate-limit window readings, overage, and the serving account's rate-limit tier where the router prices by it
(none for a free organization, a usage-based seat or an account with no plan). An answer with a usage report that named
no miss reason reads `not_requested` where the attempt's body carried no diagnostics member and `not_returned` where it
carried one. The attempt also carries the prompt size of the session's previous request, the size the expiry count
halves, where the selection landed on that request's account in a turn the router read as none of `compacted`,
`lane_changed` and `static_restart`, other than the turn that confirms a compaction. The size is the last prompt of the
pin the selection read: a pin that carries the compaction mark keeps its compaction call's prompt until the agent's next
turn. A pin that a move rule or a failover placed holds its source pin's last prompt until its own first turn, as does
one that follows a deleted account's pin and one that a fallback credit token took off a live pin's account, unless that
account is past its subscription end. No dollar is stored: every price is computed when it is read, from these counts,
at the price revision in force when the request arrived, in the hourly sums too while the request's row is kept. An hour
whose request rows the purge took prices whole at the revision in force at the end of the hour.

The hourly rollup counts a request once under each kind its serving attempt lists, with three counts of their own: the
moved requests whose answer listed a block under an account reason (`end_user_binding_mismatch` or
`organization_binding_mismatch`), the answers whose member was empty, and the requests whose answer carried the member
at all. It keeps no count of blocks and no token estimate.

Placements are counted by rung, with a hit share from the trace and the response's cache-read tokens. A `content`
placement, by the conversation's own messages, is a hit when the response read the prefix the entry promised. A
`static` or `with_main` placement (by the static prefix, by a subagent's fallback to its parent agent's pin, or, with
every account at its cap, by any request's landing on another agent's pin of its session) is a hit when it read at all.

A budgeted pool member's spend sums the priced hourly rollups over each period it carries a budget for, the current UTC
day and the current month: an API-key member's rows whole, a subscription member's metered rows alone (`overage` and
`fast`, and `usage_based` for a usage-based seat). A keepalive probe's cost counts toward it the same as any other
request's, since a probe on an API-key member still draws real money. Six other rollup reads count a billed probe's
dollars too: the analytics breakdown and series, the Dashboard's day, a key's own usage answer, a key's totals and a
pool's traffic add the dollars of a probe the plan did not fund to their cost, and to their billed dollars where they
answer them, even where they count no probe as a request. There its request, its tokens and its failure stay out, and a
probe the plan funded adds nothing. A member's spend is the period's hourly sums priced at the revision in force at each
hour, so a revision that lands moves the spend at the next refresh, and a model priced by prompt length sums its hours
by the band each attempt fell in. In the hour a revision takes effect inside, each request prices at the revision in
force when it arrived while its row is kept, and the hour prices whole at the revision in force at its end once the
purge took its request rows. The rollups file each hour's traffic under who paid for it: the plan, overage, or a fast
answer's usage credits, as the response reported it, or a usage-based seat's dollars at the API rates. They key it by
five words, `plan`, `overage`, `fast`, an API-key account's `billed` and a usage-based seat's `usage_based`, the last
priced in dollars with no window share and kept by the analytics `billed` funding filter. They also count, per account
and pool, the time the slow-down held the hour's requests before their heads and how many requests it held, which the
Analytics view's held chart reads ([Slow-down](routing.md#slow-down)). An account's rollups also book the time of the
account's own cooldown when its announcement lands, each part to the hour it falls in, up to seven days past the
announcement, a later announcement booking on from the end already booked. A cooldown of the account's fast lane or of
one model on it books no time. A cooldown cleared early gives back the time after the clear and leaves no time behind:
an hour that held nothing but the returned time leaves the account's rollups. An open cooldown counts up to the moment
of the read: the Analytics view reads the account rollups up to the current hour and leaves out the part of that hour
the cooldown booked past the read. An overage episode of the account counts once it has ended, each part in the hour it
falls in, and an hour that a release up to 0.5.3 booked keeps its sum.

A model an upstream rejected leaves two events in the log: `model_rejected` names the refusing account and the
spelling the request carried, `model_permitted` the account that served the same request afterwards. The
[Routing log](console.md#routing-log) lists both.

Percentiles for every millisecond latency and for output tokens per second come from a fixed, log-spaced,
84-bucket histogram whose last bucket ends near 3,652,000, about 61 minutes for a latency. A range spanning several
hours merges its hourly histograms bucket by bucket before reading the percentile, and the value carries the error of
the bucket it falls in. A request records an output tokens per second sample only where its answer reports output tokens
above zero and at least 500 ms pass from its first content token to its end. Its time to first byte, time to first
content token and duration leave out the time the slow-down held it before its head, while a wait for any other reason
stays in them.

Every ledger read the admin routes, the usage page, and the metrics listener make runs on a blocking worker off
the request runtime, so a slow analytics query never delays proxy traffic.

## Refused requests

The ledger flags a request the router refused before any account was asked, for the client's or a policy's cause: a
missing, malformed or doubled key header, a refused key, a client outside Claude Code, a client drift or a contract
refusal, a guardrail block, a malformed, incomplete, late or oversized body, an unsupported encoding, an unknown route
or method, a model the key does not allow, one the body lacks or one that is not a usable model name, and a request that
the pool refused at a line before any attempt (`accounts_protected`, [When nothing can
serve](routing.md#when-nothing-can-serve)), never a keepalive probe. The router's own refusals stay in the figures,
`account_canceled`, `accounts_unavailable`, `body_budget_exhausted`, `key_body_reads`, `ledger_behind` and
`router_unavailable`, and so does every outcome after an account was asked. The hourly row counts a flagged request in a
map by error code and in no request, outcome, cache, latency or error figure, nor in the slow-down's held count or held
time, so every reader of the rollups, the Dashboard, the Analytics views, the pool cards and the key usage, leaves them
out without a rule of its own, and the scrape's request counter skips a flagged request by a rule of its own. The
refused requests show on the Dashboard's Refused tile, the Analytics view's Refused column and "Refusals by code" card,
the Guardrails card for a block, the Requests view and a session's request list, and in `phoebis_refusals_total`
([Metrics](#metrics)). A guardrail block (kind `guardrail`, code `guardrail_blocked`), a client drift, a contract
refusal, and a key or model refusal the router makes at selection, for a request admitted under an older registry, each
also write a `refused` decision row beside the request row, which the routing log lists ([Routing
log](console.md#routing-log)), a refusal at a line writes an exhausted decision row of the kind `protected`, which the
routing log lists too, and every other refusal above stays on the request row alone, the relay's own `model_not_allowed`
among them.

An upstream's refusal is a served request: the serving attempt records the answer's `stop_reason` `refusal` with the
`refusal_category` and the recommended model its `stop_details` named, the request's outcome stays `succeeded`, and the
figures count it as any served request. `GET /admin/requests` filters on `stop_reasons` and `refusal_categories`, each
read off the serving attempt with `-` for a request whose serving attempt carries none or that no attempt served, on
`fallback` (`true` or `false`), which keeps the requests whose row carries a fallback credit's digest or the ones whose
row carries none, and on `agent_id`, which keeps one agent's requests, as `GET /admin/routing-log` keeps one agent's
decisions and events and leaves out a session-level event, which names no agent. A request that presented the fallback
credit a refusal issued carries the credit's digest, and the refused attempt carries the digest it issued, never the
token, so the log links the two. `GET /admin/analytics/refusal_categories` counts the refused requests in range per
model and category, `-` for a refusal with none, and answers `fallbacks`, the requests in range and filter whose row
carries a fallback credit's digest, both read off the request row's columns, the serving attempt's facts and the digest
the request presented, written when the request lands. It narrows by `clients` and `user_agents` as the analytics series
do, over the client label and the agent's first product token, so a version picked from a breakdown counts that
version's refusals, and it holds `user_agent_groups` to the two lists' bound and narrows nothing by its patterns.

## Quota samples

Quota samples arrive from two sources. Every response head from an OAuth account carries the unified rate-limit
headers, which cost nothing to read and cover whichever accounts are in use at the moment. A poll of the usage
endpoint, every five minutes (300 seconds) per OAuth account with each account on its own phase across the interval,
fills the gaps an idle account leaves, is the only source of extra-usage credit totals, and hands every clean reading
to the router. The poll's lines on each account card, Refresh and Refresh all are on [Quota](console.md#quota).

A sample's window is one of the endpoint's keys: `five_hour`, `seven_day`, `seven_day_fable` (the poll's `limits` window
and the head's `7d_oi` week, which share one row per bucket) and any other `seven_day_*` key the poll reports. The
metric's `window` label uses the same spelling, and the console draws the windows it knows under its own labels and any
other key as it is. A head and a poll of the same five-minute bucket write one row per window, the head's where both
read it. The extra-usage rows are keyed by the source too, so a head and a poll of one bucket each keep a row, and
`GET /admin/accounts/{id}/quota` answers both samples at one instant, the head's first. The extra-usage rows hold the
share as a fraction from both sources, the poll's percent divided by a hundred as on its quota rows. A poll's row also
carries the body's `spend` figures where the body has the object: the cap and the spend in minor units, the percent, the
currency and its exponent. A usage-based seat's head row carries no in-use flag, since the seat's overage family is its
spend window. The account view answers the head's and the poll's Fable week under the one id `seven_day_fable`, the
newest reading winning, and a row an earlier build stored under `seven_day_overage_included` answers under the same id.

The usage endpoint is also read once at startup for every OAuth account with a credential, before the proxy listener
accepts requests and bounded by `routing.startup_fetch_seconds`, so selection holds a sample per account from the first
request after a restart. An account whose first answer is a 429 serves from the windows kept in the registry from its
last run, predicted forward, and its backoff starts at once. One whose first answer is a transport failure or another
error serves from them too and keeps the cadence. The poll counts that read as its own: it next reads each account five
minutes after the startup step, on the account's phase, or when its hold ends after a 429, and its profile a quarter
hour after, on every third poll. A pairing's confirm and the Quota view's Refresh read the endpoint at once, outside the
cadence, and hand the reading to the router and the ledger as a scheduled read does, under the same hold and coalescing,
and the card draws the reading the refresh took the moment it answers, its time the reading's own instant, and the
Accounts view shows the first reading once the poll lands, a few seconds after the confirm. Neither sends a usage
request while the account's plan-ended flag stands: a confirm whose profile still reports no plan keeps the flag and
reads nothing more, and Refresh reads the profile first, then the usage only where that profile finds a plan. A use of a
limit reset that reached the upstream and was not refused there reads the endpoint at once too, under the same hold, so
the routing and the cards read the cleared windows before the next slot, and once more where that reading was taken
before the use's answer arrived or its request failed. No read follows a use on an account whose plan ended while the
use was out.

The router reads the endpoint a second time for an account's one-time limit resets, with the query the client sends for
them, and stores what it reads on the account's row. That read runs after the usage reading in the poll's own slot once
an hour per account, in the slot whose reading shows another set of windows at their limit than the last read of the
resets saw while the account holds a reset, and in the slot after the upstream refused a use. It also runs when the
operator clicks "Use reset" on a Quota card, with the card's Refresh and "Refresh all", and after a use whose outcome
stayed open, once more where the row holds no read of the resets from after the use's answer arrived or its request
failed. A read whose answer could not be stored, because a pairing or a use changed the account while the read was out,
is made again in the account's next slot, and so is the read after an open outcome where it failed. A confirmed pairing
clears the stored resets, and the pairing's first reading reads them again. The read shares the account's hold and its
backoff with the usage read, so an account that waits out a 429 is not asked, and a slot whose profile read is due
leaves it to the next one. An account under a plan-ended pause is not asked, and the startup read asks for no resets. A
failed read logs one warning, writes no `poll_failed` event, moves the account to no re-pair whatever status it
answered, and leaves the stored resets as they were.

An account the endpoint answers 429 backs off alone. Its hold grows through two, four and eight minutes to fifteen, a
`Retry-After` honored up to the same fifteen, and the retry comes when the hold ends, sooner than the account's next
five-minute slot when the hold is shorter. Each 429 is logged as a warning naming the account and the endpoint that
answered it, `the {endpoint} endpoint rate-limited the account`, and the next clean answer returns the account to the
five minutes. A transport failure or another error keeps the cadence. The other accounts keep theirs throughout.

Each reading the router keeps carries the plan and the rate-limit tier the account held when the reading was taken. The
router announces a plan window's reset as a `window_reset` event with the utilization the window held before it, whether
a sample showed the reset or the clock walk found it, and the plan and the tier of the reading whose reset passed. A
profile read that moves the account between a reading and its reset therefore leaves the old week under the plan it ran
under. `GET /admin/analytics/unused_allowance` reads those events for the weekly windows, `seven_day` and each model
week, as the share of the allowance each subscription account left unused at its resets in range (the default range 30
days). Each reset answers the plan and the tier its event names, null where the event names none. An account's term end
inside a week reads as a reset of that week from its last reading before the end, with the plan and the tier of the
router's stored reading of the week, where it was read before the account's plan-ended flag or the account carries no
such flag, and null where the router holds no such reading. A week whose reset moved later while it still lay ahead has
no row, since no reset passed: the week ends at the reset that stands when it passes, and that reset's row reads the
share left then. The history reaches as far as the events the hourly purge still holds, which `stats.retention_days`
bounds, so a longer retention shows more weeks.

A weekly window whose reading falls by more than 5 points under an unchanged reset writes a `window_dropped` event on
the account, the trace that a used limit reset or a plan change leaves, with the figure before, the figure after, the
reset, the plan and the tier of the reading before, `pair_changed`, whether the plan or the tier of the reading that
writes the event differs from them, and `fell_at`, the instant of the first reading that showed the fall, which the
unused allowance joins a used claim by, absent on an event stored before the member existed. A plan or a tier that
either reading does not name counts as unchanged. The test alone compares in whole points, since a poll reads whole
percents, and each event keeps its figures as read. Two events of one reset can spell it up to a second apart, since a
head names its reset in whole seconds and a poll in milliseconds. The first reading that shows the fall, a head or a
poll, keeps the figure it fell from in memory and asks for a read of the account's profile. A read that had left before
that reading answers no fall, and the next read does. The first poll under the same reset behind that read's answer
writes the event from that figure where it still reads more than 5 points under it, so a fall that a poll reads first
writes its event one poll later at the soonest. Where no read answers, the first poll half an hour or more behind the
first reading writes it, and `pair_changed` then compares the plan and the tier that the account holds at that poll. A
response head right after a use can read 0.00 before the upstream's own figure settles. The selection routes on that
reading until a newer one lands, since the newest reading decides, and the event waits for the poll that writes it. A
restart before that poll loses the event. A window at its limit that a use or a plan change clears writes
`window_cleared` as well. The unused allowance lists each drop that cleared its window as a row: the share left before
the drop, the week's unchanged reset and the drop's instant, with the plan and the tier the event names, under the
source `plan_changed` where the event's `pair_changed` is true and no used claim names the window, and under `claim`
otherwise. Rows of one reset stand newest first, so a week's own reset precedes a drop inside it. A drop cleared its
window where the newest used `limit_reset_claimed` of the account, used no more than an hour before the first reading
that showed the fall and no later than the drop's own instant, names the window in its `cleared` list, or, for a reset
used outside the router, a plan change and a claim with no parsed answer, where the poll that wrote the event reads
under 5 percent. A drop stored before the member existed joins by its own instant. A drop that only lowered its window
lists no row, since its week runs on and gave nothing up.

Every use of a limit reset that reached the upstream writes a `limit_reset_claimed` event on the account, whatever the
upstream answered and where it answered nothing. Its detail carries the grant's id and label, the request id the claim
sent, the `incarnation` of the account row that held the id when the use was sent, the upstream's `result` and `reason`
as sent, the router's `outcome` (`refused`, `unsettled` or `used`), the windows the answer cleared, the count of resets
left, the cooldown's end and the weekly reset instant where the answer names them, and the HTTP status or the transport
error. A `window_cleared` after a use ([The windows the router works
from](routing.md#the-windows-the-router-works-from)) therefore has its cause in the routing log. A use the router
refused, or whose request never left, writes no event. Only an account's grant with no reset left shows a use, the
newest whose event carries the outcome `used` and names the account row's `incarnation`, or names none and is not older
than the row, so an account deleted and created again under the same id does not show the earlier holder's use.

## Pricing

A request's cost is an estimate at list prices, computed from its token counts at the entry's cells per million tokens
and from its web searches at the entry's cell per 1,000 searches when a page or a route reads it: an estimate rather
than a bill, since tier and batch modifiers are not known here and subscription quota is the rate-limit windows, never
this number. The estimate and the spend budgets leave out the factor of 1.1 by which the provider raises the token
prices for US-only inference. The shipped price table (`crates/ledger/api_prices.yaml`) is embedded in the binary. An
entry of the table can hold `web_search`, the price of the web search tool in dollars per 1,000 searches. A request's
cost then adds its count of web searches at that price, each cost split answers the fee as `web_search`, and an entry
without the cell prices none. A web fetch has no price. A session's spend and its burn count the fee of the session's
web searches too. `stats.api_prices_path` replaces its whole list with a file of the operator's own, Settings names each
table's source and date on its About card, the file the router read or the shipped table, and the cost reference dialog
the Sessions view opens draws the table ([The cost reference](console.md#the-cost-reference)). A request with usage on a
model the entry in force does not price reads no cost estimate and is counted in `phoebis_pricing_unknown_model_total`,
while a client classifier call the plan paid reads zero on any model.

The file is a list of revisions under its one key, `revisions`: each entry carries an `effective` and the whole table in
force from it, `models`. An `effective` is a date in `YYYY-MM-DD` form, in force from 00:00 UTC of that day, or an
instant in UTC written `YYYY-MM-DDTHH:MM:SSZ`, in force from that second, and two entries on one instant are refused,
whichever form each wrote. An entry is in force to the next entry's instant, and an instant before the first entry reads
the first. A request is priced at the entry in force when it arrived, so all its attempts price under one entry. The
hourly sums price each request at the entry in force when it arrived too, while its request row is kept, so the hour an
entry starts in prices its requests before the entry's instant at the entry before it. An hour whose request rows the
purge took is priced whole by the entry in force at the end of the hour. An entry added late re-prices the ledger's rows
from its instant on at their next read. An entry that takes effect after the one in force is held: every read takes it
from its instant on, and the burn rates the router builds at start for the shedding round take it at the first start
after that instant. A correction of a figure the file had wrong edits every entry that carries the row and adds no
entry, since the correction says what was always true, while a provider's price change, a new model or a moved threshold
adds one.

The seventeen rows of the shipped revision in force, in USD per million tokens, in the file's order (the fast cells of
Fable 5.2 and of Opus 5.6, 5.5, 5 and 4.8 are twice each figure):

| Model | Input | Cache read | Cache write 5m | Cache write 1h | Output |
| --- | --- | --- | --- | --- | --- |
| `claude-fable-5-2` | 8.00 | 0.20 | 10.00 | 16.00 | 40.00 |
| `claude-fable-5-1` | 10.00 | 0.25 | 12.50 | 20.00 | 50.00 |
| `claude-fable-5` | 10.00 | 1.00 | 12.50 | 20.00 | 50.00 |
| `claude-opus-5-6` | 4.00 | 0.20 | 5.00 | 8.00 | 20.00 |
| `claude-opus-5-5` | 4.00 | 0.20 | 5.00 | 8.00 | 20.00 |
| `claude-opus-5` | 5.00 | 0.50 | 6.25 | 10.00 | 25.00 |
| `claude-opus-4-8` | 5.00 | 0.50 | 6.25 | 10.00 | 25.00 |
| `claude-opus-4-7` | 5.00 | 0.50 | 6.25 | 10.00 | 25.00 |
| `claude-opus-4-6` | 5.00 | 0.50 | 6.25 | 10.00 | 25.00 |
| `claude-opus-4-5` | 5.00 | 0.50 | 6.25 | 10.00 | 25.00 |
| `claude-sonnet-5-6` | 2.00 | 0.10 | 2.50 | 4.00 | 10.00 |
| `claude-sonnet-5-5` | 2.00 | 0.10 | 2.50 | 4.00 | 10.00 |
| `claude-sonnet-5` | 2.00 | 0.20 | 2.50 | 4.00 | 10.00 |
| `claude-sonnet-4-6` | 3.00 | 0.30 | 3.75 | 6.00 | 15.00 |
| `claude-sonnet-4-5` | 3.00 | 0.30 | 3.75 | 6.00 | 15.00 |
| `claude-haiku-5-5` | 0.10 | 0.01 | 0.125 | 0.20 | 0.50 |
| `claude-haiku-5-5`, prompt over 100,000 tokens | 0.50 | 0.05 | 0.625 | 1.00 | 2.50 |
| `claude-haiku-4-5` | 1.00 | 0.10 | 1.25 | 2.00 | 5.00 |

`GET /admin/sessions/costs` adds a sixth figure per model, `reads_per_write_5m`, the 5-minute cache write price over
the cache read price of the standard cells: 50 for `claude-fable-5-2` and `claude-fable-5-1`, 25 for `claude-opus-5-6`,
`claude-opus-5-5`, `claude-sonnet-5-6` and `claude-sonnet-5-5`, and 12.5 for the other eleven.

A model that serves fast mode carries a second set of five cells at the fast rates under the same date. An attempt
whose answer reports `speed: fast` is priced at them, in dollars, as spend from usage credits, and one on a model
without them at the cells its prompt selects.

A model priced by prompt length carries a `long_context` block, a threshold `over` in tokens and a second set of the
five cells. An attempt whose prompt is longer than the threshold is priced at that set for all five counts, the output
included. The prompt is the attempt's uncached input, cache reads and cache writes together, as the answer's usage
reports them. A fast answer prices at the fast cells whatever its prompt. The shipped table lists Claude Haiku 5.5 with
both sets. The band an attempt's prompt selects is a dimension of the hourly rollups, so a range read from them prices
each band at its own cells.

The router reads an answer's two cache write tiers from the `cache_creation` object of its usage block in place of the
total, `cache_creation_input_tokens`, and counts the total as a 5-minute write where the object is null or missing. An
answer of several turns reports its usage per turn in `usage.iterations`. The router counts an attempt's two cache write
tiers as the sums over the entries of the type `message`, and keeps the split of the answer's own usage block where one
of those entries reports a write with no tier. An advisor's turn is recorded as a row of its own under the advisor's
model, priced at that model's cells and at the band of its own prompt. It counts as no request, so a model's row can
hold tokens and dollars beside 0 requests. A request's own cost and its session's figures include its advisor's turns,
and a spend budget counts them. The usage that the router books against an account's windows holds the executor's tokens
alone.

A keepalive probe's own row is priced from the table in dollars, whatever the account's funding, at the cells the
answer's reported speed selects, and reads no dollars on a model the table does not list, as the model's other requests
do. On a model priced by prompt length, a probe prices at the set its own prompt selects.

A price file whose cell is not a finite non-negative number is refused at start and by `check-config`, naming the
entry's `effective` and the cell, and the model for a token cell (`fast.<cell>` for a fast-mode cell,
`long_context.<cell>` for a cell over the threshold): a negative or `NaN` price would turn every estimate negative or
`NaN`, which no budget trips on. A `long_context.over` that is not a whole number of tokens above zero is refused the
same way, since a zero would price every prompt at the long-context cells. The list itself is refused when it is empty,
when an entry's `effective` is neither a date in `YYYY-MM-DD` form nor an instant in `YYYY-MM-DDTHH:MM:SSZ` form, naming
the entry's place in the list and its text, and when two entries take effect at one instant, naming both entries' texts
([stats](installation.md#stats) gives each message).

## Plan meter

A subscription account's plan-side figures read as one Pro-week figure, the share of a Pro 7-day window the same tokens
would spend, on every route but the burn's, which answers its figures once per plan tier. The console shows the figure
in the week the week control names, and where one account is named the figure's hint gives the request's shares of that
account's own windows, each a percent with the window named, over the windows the account's window set holds ([The
windows the router works from](routing.md#the-windows-the-router-works-from)). An API-key account, and a subscription
account in overage, read dollars, and an overage request adds to no window share. A usage-based seat reads dollars at
the API rates with no window share, since its spend is billed against its cap and draws no plan window.

A fast answer draws no plan window: it adds nothing to the share, the prediction, the projection, or the burn a shedding
round ranks by. It reads as a zero share in Plan per hour, and its dollars count toward the burn route's `usd`, which
Spend per minute charts under every grouping. An answer in overage reads the same in the burn figures, a zero share in
Plan per hour and its dollars in `usd`. A usage-based seat's answer counts its dollars in `usd` with no share, and the
burn route names its group's unit `usd`, as an API-key account's. A member's budget counts a fast answer at the fast
cells, a subscription member's as an API-key member's. The burn route's `usd` keeps the billed answers' dollars alone,
and `plan_usd` holds the list dollars of the plan-funded answers at the price list in force at each one. Each point
prices the plan-funded answers once per plan tier the cost model's `capacity` map names, under every grouping:
`equivalent_by_tier` as the share of each tier's 7-day window, `five_hour_equivalent_by_tier` as the share of its 5-hour
window under each request's own band, and `fable_equivalent_by_tier` as the share of its Fable week for the answers on
models that draw that week. Each request scales to each tier under its own regime and the cost revision in force when it
arrived, and a tier that revision does not size on a window reads null there. A client classifier call the plan paid
spends no window, so on a tier the cost model does not size on a window it leaves that window's share as the bucket's
other rows set it.

A client classifier call reads a zero share, a zero Pro-week figure and zero dollars on a subscription account, with the
reason `client_classifier` on the request, and its dollars in the overage, on an API key and on a usage-based seat. A
call recorded `client_off`, charged off its judged turn's account, prices at its model's weight as any call does
([Clients](routing.md#clients)).

The subscription cost model (`crates/ledger/subscription_costs.yaml`) ships beside the price table and holds constants:
a token costs its model's weight times its type's multiplier in units on every window, a window holds a capacity in
units per account tier, and a request's share of a window is the units it spent over that capacity, over the peak band's
capacity factor when the request completes inside the band. A unit is 1/90,000,000 of the Pro 7-day window, so one
percent of that window, the step the usage header moves in, is 900,000 units. A request prices under the regime that
lists its client's entrypoint (the interactive regime, below), and the unit stays the base Pro 7-day window, of which an
interactive window holds 112,500,000, so one percent of the Pro week is 1,125,000 units for an interactive request and
900,000 for any other. The admin routes other than the burn answer one figure per row beside the dollars, the Pro-week
figure: the share of a Pro 7-day window the same tokens would spend, the row's units over the Pro week of its regime, so
figures of different account tiers compare and add. A row's units read the revision in force at its instant, and the
figure divides them by the current revision's Pro week, so every figure on the console reads one yardstick. The
analytics routes answer a group's dollars as `cost` and `billed` and its Pro-week figure as `equivalent_split`, each
split into parts. The `thinking` part of each split is the thinking tokens' share of the group's output part, and 0 for
a group that counts no output. Where a route names one account, the request's shares of that account's own windows ride
beside the figure as its hint, the 5-hour window with the peak band's weight, the 7-day window and the model week where
the model has one on that plan, each only where the account's window set holds the window. The worked figures that
follow hold outside the period from 2026-12-21T19:00:00Z to 2027-01-04T00:00:00Z, in which the shipped weights, and so
each of these figures, are half. A Fable 5.1 request of 100,000 input tokens outside the band under the base regime is
1,000,000 units, 1.11% of a Pro week, 0.222% of a Max week and 0.111% of an Ultra week. One million plain input tokens
of Opus 5.5 are 2,200,000 units, 2.44% of a Pro week, 0.489% of a Max week and 0.244% of an Ultra week, and the same
request on a Pro account spends 29.3% of its own 5-hour window. Under the interactive regime the same million tokens are
1.96% of a Pro week, 0.391% of a Max week and 0.196% of an Ultra week, and 14.7% of a Pro 5-hour window against 29.3%.
The console reads the Pro-week figure in the week the top bar's Week control names, Ultra week until you pick one, under
the Unit switch, whose default Native position shows a subscription request in it and a billed request in dollars ([The
shell](console.md#the-shell)).

The base capacities the shipped file carries, in units per window, keyed by the tier the profile reports for the plans
the cost model prices (a Pro subscription reports `default_claude_ai`, and a free organization reports the same tier
with no priced capacity). The 5-hour column holds for an account whose reading carries the window, because an approved
Ultra account has no 5-hour window, so nothing is priced on it there:

| Tier | 5-hour | 7-day |
| --- | --- | --- |
| `default_claude_ai` (Pro) | 7,500,000 | 90,000,000 |
| `default_claude_max_5x` (Max) | 37,500,000 | 450,000,000 |
| `default_claude_max_20x` (Ultra) | 150,000,000 | 900,000,000 |

The interactive regime's capacities, in the same units, twice the base 5-hour window and 1.25 times the base 7-day
window on every tier:

| Tier | 5-hour | 7-day |
| --- | --- | --- |
| `default_claude_ai` (Pro) | 15,000,000 | 112,500,000 |
| `default_claude_max_5x` (Max) | 75,000,000 | 562,500,000 |
| `default_claude_max_20x` (Ultra) | 300,000,000 | 1,125,000,000 |

A request prices under the interactive regime when its client's entrypoint is `claude-desktop`, `claude-desktop-3p`,
`claude-vscode` or `cli` (the desktop app, the third-party desktop, the IDE extension and the terminal, which the plan
meter measured at one rate). The relay reads the entrypoint in its position inside the user agent's parenthesis, the
second comma-separated token, and reads `cli` where the parenthesis names no second token or one outside the entrypoint
alphabet (ASCII lowercase letters, digits, hyphens and underscores). `sdk-cli` and every entrypoint no regime lists
price at the base rows, as does a request from a client other than Claude Code, which carries no entrypoint. An
unmeasured entrypoint prices at the base rows because they charge more, so the router sheds early rather than late.

The tier the router prices the account by is recorded on each attempt when it lands and carried into the hourly rollups,
so a share reads under the tier the account had when it served the request, and a tier change lands on new rows only. A
plan the router does not price records no tier, so the requests of a free organization, a usage-based seat or an account
with no plan take no share of a plan window, while a Team or Enterprise seat records its tier word whether or not the
cost model holds it and prices no share until it does.

The weights of the same file, in units per plain input token, as the entries of 2026-10-05 and 2027-01-04T00:00:00Z hold
them, and the share one million input tokens spend outside the band, derived from the weight over the capacity: of the
Pro 5-hour window, the window the hint's 5-hour line reads in on a Pro account, and of the Pro, Max and Ultra weeks, the
figures the week control shows:

| Model | Weight | Pro 5-hour, input per million | Pro week | Max week | Ultra week |
| --- | --- | --- | --- | --- | --- |
| `claude-fable-5-2` | 8 | 107% | 8.89% | 1.78% | 0.889% |
| `claude-fable-5-1` | 10 | 133% | 11.1% | 2.22% | 1.11% |
| `claude-fable-5` | 10 | 133% | 11.1% | 2.22% | 1.11% |
| `claude-opus-5-6` | 2.2 | 29.3% | 2.44% | 0.489% | 0.244% |
| `claude-opus-5-5` | 2.2 | 29.3% | 2.44% | 0.489% | 0.244% |
| `claude-opus-5` | 2.75 | 36.7% | 3.06% | 0.611% | 0.306% |
| `claude-opus-4-8` | 3.25 | 43.3% | 3.61% | 0.722% | 0.361% |
| `claude-sonnet-5-6` | 1.5 | 20.0% | 1.67% | 0.333% | 0.167% |
| `claude-sonnet-5-5` | 1.5 | 20.0% | 1.67% | 0.333% | 0.167% |
| `claude-sonnet-5` | 1.5 | 20.0% | 1.67% | 0.333% | 0.167% |
| `claude-sonnet-4-6` | 3 | 40.0% | 3.33% | 0.667% | 0.333% |
| `claude-haiku-5-5` | 0.1 | 1.33% | 0.111% | 0.0222% | 0.0111% |
| `claude-haiku-4-5` | 1 | 13.3% | 1.11% | 0.222% | 0.111% |

The entry of 2026-12-21T19:00:00Z holds half of each weight, and so half of each share in the table, since the upstream
counts plan usage at half its rate for its [holiday 2026 usage
promotion](https://support.claude.com/en/articles/19096155-holiday-2026-usage-promotion).

Every priced model of the shipped table but four carries a weight. `claude-opus-4-7`, `claude-opus-4-6`,
`claude-opus-4-5` and `claude-sonnet-4-5`, priced and tiered, have no weight row and price nothing.

Under the interactive regime a request spends half the table's 5-hour share and 0.8 of its 7-day share, since the regime
doubles the 5-hour capacity and raises the 7-day by a quarter while the weights stay the same.

Every model shares one multiplier per token type: input 1, output 5, a cache write 1.25 whatever its TTL, and a cache
read 0.025. Thinking tokens count as output. A model that breaks a shared constant takes an `overrides` row, which may
name its own multiplier for a type or its own weight on a window. The shipped file has none.

The peak band covers weekdays from 5 to 11 AM Pacific time, read in the `America/Los_Angeles` zone the file names with
the end hour excluded, so its UTC hours move by an hour when daylight time starts and ends. A 5-hour window holds 0.7 of
its capacity inside the band, so a request completing inside it spends 1/0.7 of the share it would outside. The 7-day
window's factor is 1, so the week has no band. The interactive regime holds its whole capacity inside the band, so an
interactive request's 5-hour share does not move with it. The edges are steps, and Saturday and Sunday are outside the
band. The meter charges a request when it completes, so the prediction weighs a request's 5-hour share by the band in
force at its completion, and a session's burn, an average whose time constant is the pool's `burn_average_seconds`,
keeps a copy weighed by the band at each renewal, which the sessions route's burn reads while the account runs on its
plan, as the share the meter charged. The shedding round orders its pins by the plain copy: while the account runs on
its plan by its average share of the window that fired over the span the round covers, on the account's tier, and in
overage by its dollars. The projection reads the plain copy at the band in force when it reads, on every window the
session's model draws, and carries it forward weighing the band's hours inside the horizon as the band weighs them. A
projection, a runway and a stretch across a band edge weigh the in-band part of the horizon at one over the band factor
and the rest at the plain rate. The analytics routes read the hourly rollups instead, which fold a request under the
hour it arrived in, so their shares weigh it by that hour's band rather than by the band at its completion, and the
Pro-week figure does the same where the week's factor is not 1. The burn route groups by the analytics' ten dimensions,
read from the rollups the same way, and by session, which reads the attempts, each weighed by the band at its
completion. The shares answer under the account grouping, or under every grouping when the filter names exactly one
account, since shares of different accounts' windows do not add, and the figures per plan tier answer under every
grouping. The Tiers and peak band tab of the cost reference names this week's hours in your zone ([The cost
reference](console.md#the-cost-reference)).

The Fable-scoped week is a row of the file, `model_windows.seven_day_fable`, half the 7-day window of the request's
regime on every tier, so a Fable request's share of it is twice its 7-day share.

A model without a weight on a window prices nothing there: the request's figure is null, its tokens still count, and the
attention item Model unpriced names it until a weight lands. A model of no model tier has no weight and prices nothing
the same way. For such a model the prediction adds no charge, the projection adds no burn, the shedding round ranks the
pin after every priced one and never marks it, the analytics list the share under model unlisted, and the cost reference
shows a dash in its cells and "not weighed" in its weight cell. Once the catalog listing of an OAuth account that is no
usage-based seat adds the model to the account's previous listing, or once the model has served a plan-funded request
since the start, the ledger raises the `model_unpriced` attention item for the `phoebis_attention` gauge,
`GET /admin/attention` answers it, and the console lists it on the dashboard's attention line as a plain badge in the
info tone ([Conditions and gauges](#conditions-and-gauges)). An account tier without a capacity on a window prices no
share there either, and the prediction adds no charge and the projection no burn on that window. While the account runs
on its plan, a shedding round on that window reads that tier's pins as unpriced, after every priced pin, and marks none
of them, and in the analytics an account on a tier the file lacks reads tier unknown, while a window the file leaves
`null` on a listed tier reads model unlisted. A dated model id reads the weight of its undated name.

The file is a revision list in the price table's shape: `revisions`, each entry an `effective` and the whole model in
force from it to the next entry's, an instant before the first entry reading the first. An `effective` is a date in
`YYYY-MM-DD` form, in force from 00:00 UTC of that day, or an instant in UTC written `YYYY-MM-DDTHH:MM:SSZ`, in force
from that second, and two entries on one instant are refused, whichever form each wrote. The shipped file carries three
entries. The first is in force from 2026-10-05. The second, from 2026-12-21T19:00:00Z, halves each weight for the
holiday 2026 usage promotion, and the third, from 2027-01-04T00:00:00Z, returns to the figures of the first.
`stats.subscription_costs_path` replaces the whole list. A weight that corrects an entry's figure edits that entry and
each later one that carried the figure on, up to the first entry that names another, since it says what the weight was
from that entry's instant on.

Two members of each entry name the model tiers: `tier_order`, the tiers in display order (`fable`, `opus`, `sonnet` and
`haiku` on the shipped file), and `model_tier`, each model's tier by undated id. The tiers order the cost reference's
rows and the routing log's model order, so a listed model's tier is never guessed from its id, and `GET /admin/pricing`
answers both with the rest of the cost model, so a new model or a new family is an edit of the file. A model the map
does not name takes the tier its id names after `claude-` when `tier_order` lists it.

A new model is one weight line and its `model_tier` entry, in the revision in force at its first request and in each
later one: the weight is its plain input rate in percent of the Pro 7-day window per million tokens, measured outside
the band through the headless client (`sdk-cli`), times 0.9, or times 1.125 when the measurement ran through an
interactive one. The entry of 2026-12-21T19:00:00Z takes half that weight, and a rate measured from 2026-12-21T19:00:00Z
to 2027-01-04T00:00:00Z reads half, so it is doubled before the factor gives the full weight. An operator who cannot
wait for a release copies the shipped file, adds both lines and points `stats.subscription_costs_path` at the copy.

## Body capture

Body capture is off until a key or a pool asks for it. Once asked for, a capture holds the request and response
bodies of that key or pool in the ledger for the hours it names, the response cut at 8 MiB if the stream ran longer, the
row keeping the length it ran to so the drawer can say how much was dropped, and the request kept whole, up to
`proxy.max_request_bytes`. Each captured body is dropped once its hours run out. `stats.body_capture_max_hours` is the
ceiling a key or pool may ask for, because the bodies are prompts and how long they are kept is the operator's call
rather than the caller's. The console lists a captured body in the request drawer, with a control to copy it, and draws
it in the wide view. A captured request body is the body as the client sent it, so a session in auto mode shows its
`safeguards` member whole, which is the warning the capture control carries ([Keys](routing.md#keys)).

## The ledger writer

A batch the ledger cannot write is retried in place after 1, 2, 4 and 8 seconds, then one record at a time. A record
the file as a whole refuses (a corrupt, full, read-only or unopenable file, an I/O error) is held and retried every 10
seconds until it lands. A record that fails on its own is dropped with a `ledger_gap` when it carries no money and
parked in the ledger file when it does, and every parked record is tried again once at the next start or on the
dashboard's Replay, its parked row deleted in the transaction that lands the record, so its charge counts once. A parked
record keeps its request and attempt rows and not its captured bodies, so a parked request loses its capture and keeps
its cost. While a batch is under retry the ledger is degraded: the system page shows it,
`phoebis_ledger_degraded` reads 1, and routing treats every budgeted member's spend as unknown until a batch lands and
the spend is read again. On `GET /admin/system`, `ledger.write_retries` counts one per try the file refused, and
`ledger.write_failures` counts the batches a panicking write lost, whose records also count in `ledger.dropped`.
`ledger.last_gap_at` reads the instant of the writer's newest `ledger_gap` of dropped records, or null while the writer
has recorded none since the start. The same answer's `sessions.agents` counts the agent records that hold a slot under
`sessions.max_agents`, `sessions.entries` counts every session entry the session engine holds, an ended session's among
them until its expiry or until a registration of its key removes it, and `sessions.live` counts the sessions that hold a
slot under `sessions.max_sessions`, the count `GET /admin/keepalive/overview` answers beside the cap.

The routing state writer is bounded the same way: a stalled registry file leaves its writes in memory, coalesced per
row, and the system page's `router.writer` reads `degraded` until they drain. A batch the registry file as a whole
refuses is tried once more at the writer's next wake and counted under `router.writer.failed_batches`. A second
refusal drops it.

The attention reader, the console's routes, the metrics scrape and the proxy listener's `/v1/usage` read the ledger
through a pool of four read-only connections, each with its own 32 MiB page cache, so a slow read holds its own caller
and no other, and the writer reads its own budget figures on its own connection between two batches, so it never waits
for a console read. The ledger keeps planner statistics: the start analyzes a bounded sample of every table that has
none, about a thousand rows per index, so a first start on a large file waits seconds rather than minutes, and the
hourly purge refreshes the statistics of a table the purge reads that grew or shrank tenfold since they were taken, and
of a table that holds rows and has none. After a refresh the read-only connections reopen at their next read and plan on
the new figures.

## Retention

| Data | Kept for |
| --- | --- |
| Attempts, decisions, events, [feature calls](claude-ai-features.md#the-records), kept-warm marks, requests and their per-session totals | `stats.retention_days` (365 days by default, 0 keeps them forever) |
| Quota and extra-usage samples | `stats.retention_days` (365 days by default, 0 keeps them forever) |
| Resolved credential refresh attempts and registry changes | `stats.retention_days` (365 days by default, 0 keeps them forever) |
| Captured bodies | The hours the capture named |
| Hourly rollups and account rollups | `stats.rollup_retention_days` (365 days by default, 0 keeps them forever, otherwise at least `stats.retention_days`) |

A routing decision leaves in the purge that takes its request. One whose request never landed leaves at the same age.

The purge that enforces these runs once an hour on its own connection, in slices of 1,000 rows per transaction. A slice
of captured bodies frees about 32 MiB beside the 1,000 rows and deletes its bodies one at a time, ending after the body
in progress once a write is waiting, and the purge settles the totals of the sessions it touched one session per write
transaction, so the writer waits behind one slice of rows, one body or one session's totals at most and never behind a
whole pass, and the day's cut costs the WAL one slice at a time. A body above 32 MiB goes alone in a slice of its own,
since a slice always takes its first body, at most `proxy.max_request_bytes` plus the 8 MiB response cap. Every
five-minute poll's reading is kept for `stats.retention_days`, so an idle account adds 288 quota rows per window per
day. A request takes about 6 KB on the disk without captured bodies, and a placement in a long conversation adds its
cache map, about 20 KB for 300 messages. The same pass cuts the registry's history at the requests' cutoff, in slices of
1,000 rows: its resolved credential refresh attempts and its change log. It keeps what is read whatever its age: an
attempt whose outcome is still uncertain, each account's newest two resolved attempts, which the attention line reads,
and its newest attempt, which the account view reads, and each key id's newest create, which tells a re-created key from
its predecessor. A budgeted member's hourly rows stay from its period's start on, so a retention shorter than the period
never reopens an exhausted member.

The analytics and the burn chart read the hourly rollups in pages of a day, each page its own read, so a 400-day range
holds one day of rows in memory and a reader connection is free between pages. The dashboard reads its day in one
statement on one reader, as the pool cards' traffic does. That traffic read covers the bounded day the cards chart, so a
day with several pools reads the table once.

A prompt-length threshold that moves re-folds the hours whose attempts the ledger still holds at the next start, and the
older hours keep their split. Where the request retention is 0 the re-fold reads every request, and a request received
before the first hour the rollup purge keeps moves only where its hour's rows still stand, so an hour the purge removed
stays empty and one it kept for a budgeted member moves with the threshold. Under a request retention of some days the
same guard holds for a request received before the first hour boundary at or after the retention's cutoff, since under
an equal rollup retention the purge drops the hour that cutoff splits: that hour stays empty, and one the purge kept for
a budgeted member moves. The re-fold moves the request rows alone. A wasted probe's counts and a probe the keepalive
still holds keep the band they settled or were recorded in, so the waste of a probe whose prompt falls between the old
and the new threshold inside the retained window stays priced at that band. The first start after an upgrade that
changes what a request adds to its hour folds the retained requests again before the router serves. That fold takes back
what this build computes for a request. Where the request that it takes back leaves its hour's row with nothing that the
fold counts, the fold deletes the row, and a count that an earlier build added leaves with it. In an hour whose row the
fold keeps, a count that an earlier build added and this build does not compute can stay until the rollup purge drops
the hour, and the count of an hour whose requests the request retention already dropped stays as it is.

## Metrics

`stats.metrics_listen` (`127.0.0.1:9464` by default) serves `/metrics` in Prometheus text format and nothing else. It
speaks plain HTTP and asks for no credential, so it belongs behind a network only the scraper can reach. Twenty-seven
families are rendered, each with a `# TYPE` line and no `# HELP` line:

| Metric | Type | Labels |
| --- | --- | --- |
| `phoebis_account_cooldown_seconds` | gauge | `account`, `scope` |
| `phoebis_account_overage_in_use` | gauge | `account` |
| `phoebis_account_ratelimit_utilization` | gauge | `account`, `window` |
| `phoebis_attempts_total` | counter | `account`, `model`, `outcome` |
| `phoebis_attention` | gauge | `kind`, `subject` |
| `phoebis_bus_dropped_total` | counter | `subscriber` |
| `phoebis_bus_subscriber_panics_total` | counter | `subscriber` |
| `phoebis_feature_calls_total` | counter | `feature`, `key`, `outcome` |
| `phoebis_feature_refusals_total` | counter | `code`, `feature`, `key` |
| `phoebis_keepalive_agents` | gauge | `state` |
| `phoebis_keepalive_chain_contradictions_total` | counter | `client_version` |
| `phoebis_keepalive_probes_total` | counter | `outcome`, `pool` |
| `phoebis_keepalive_skipped_total` | counter | `pool`, `state` |
| `phoebis_ledger_behind_refusals_total` | counter | none |
| `phoebis_ledger_degraded` | gauge | none |
| `phoebis_ledger_dropped_total` | counter | `table` |
| `phoebis_ledger_parked_priced_total` | counter | none |
| `phoebis_ledger_queued` | gauge | none |
| `phoebis_pins_active` | gauge | `pool` |
| `phoebis_pricing_unknown_model_total` | counter | none |
| `phoebis_refusals_total` | counter | `code`, `key`, `kind` |
| `phoebis_requests_total` | counter | `key`, `kind`, `outcome` |
| `phoebis_router_dropped_reports_total` | counter | `kind` |
| `phoebis_router_writer_degraded` | gauge | none |
| `phoebis_router_writer_depth` | gauge | none |
| `phoebis_tokens_total` | counter | `account`, `kind`, `model` |
| `phoebis_upstream_ttfb_seconds` | histogram | `model` |

The `model` label is bounded by the price entry in force at the request: a model reads as the row that prices it, its
own id or, for a dated id priced under its undated base, that base, and every other model is reported as `other`, so a
downstream caller cannot grow the label set by naming models it likes. `phoebis_tokens_total` counts under five `kind`
values, `cache_read`, `cache_write_1h`, `cache_write_5m`, `input` and `output`, and `phoebis_upstream_ttfb_seconds` uses
the same 84 log-spaced buckets the rollups use, the last bound near 3,652 seconds, with an overflow bucket.
`phoebis_refusals_total` counts the requests the router refused before any account was asked, under the refusal's code,
the key and the kind, the requests `phoebis_requests_total` leaves out ([Refused requests](#refused-requests)).
`phoebis_keepalive_probes_total` counts each probe under its pool and one of four outcomes: `landed` when it read the
whole prefix back, or wrote it on the account a migration moved it to, `cold` when the upstream served it without that
read, `failed` when the upstream did not serve it, and `held` when the router refused it with `503 ledger_behind` while
its ledger caught up, which the engine sends again.
`phoebis_keepalive_skipped_total` counts a due probe the engine withheld, under its pool and the recipe's state, one of
[the five states](keepalive.md#the-five-states): `held` or `paused` for a gate that held it, `ended` for an entry that
lapsed before it. A gate's count moves with the probe's ledger row, at the engine's next save, up to 30 seconds behind
the hold.
`phoebis_account_cooldown_seconds`, `phoebis_account_overage_in_use`, `phoebis_keepalive_agents` (its `state` one of
`busy`, `idle` and `parked`), and `phoebis_pins_active` are the four routing-state gauges. Each is computed fresh from
the router's own snapshot on every scrape rather than accumulated between them. `phoebis_pins_active` is counted per
pool by the routing loop itself, so a scrape copies one count per pool rather than the pin table. Beside the four,
`phoebis_router_writer_depth` and `phoebis_router_writer_degraded` are read at the scrape from the router's writer
status: the batches waiting in the routing state writer's channel, and 1 while writes past its bound wait in memory
([the ledger writer](#the-ledger-writer)).
`phoebis_ledger_queued` reads the records waiting in the ledger's writer channel at the scrape, and
`phoebis_ledger_behind_refusals_total` counts the requests answered `ledger_behind` while the channel held 2,048
records or more, half its 4,096 ([Refusal codes](client.md#refusal-codes)).
`phoebis_ledger_degraded` reads 1 from a batch the ledger could not write until a batch lands and the spend is read
again, and `phoebis_ledger_parked_priced_total` counts the priced records parked since start
([the ledger writer](#the-ledger-writer)).

Each family means what its entry below says, the text a `# HELP` line would hold:

- `phoebis_account_cooldown_seconds` reads the seconds left on each cooldown an account is under, one series per scope.
- `phoebis_account_overage_in_use` reads 1 for an account in overage, billing extra usage past its plan, and 0 for any
  other account.
- `phoebis_account_ratelimit_utilization` reads the latest utilization each quota window of an account reported, 1 at
  the window's limit, and a shared window a clean poll dropped takes its series with it, as the router drops the
  window's reading.
- `phoebis_attempts_total` counts the attempts on the upstream, by account, model and the attempt's outcome.
- `phoebis_attention` reads 1 while an attention condition holds on its subject and 0 once it clears
  ([Conditions and gauges](#conditions-and-gauges)).
- `phoebis_bus_dropped_total` counts the events the in-process event bus dropped for a subscriber whose queue was full.
  A subscriber that reads some kinds of event counts those kinds alone: the attention reader's series counts lost
  completions, and the keepalive engine's series counts no claude.ai feature call, which the engine does not read.
- `phoebis_bus_subscriber_panics_total` counts the panics that stopped a subscriber of the event bus.
- `phoebis_feature_calls_total` counts the [claude.ai feature](claude-ai-features.md#the-records) calls the router sent
  upstream, by feature, key and outcome (`canceled`, `failed` or `forwarded`), with the domain check under the feature
  `domain_check` and the key `-`.
- `phoebis_feature_refusals_total` counts the claude.ai feature calls the router refused with a 401, a 403, the 429
  `domain_checks_at_cap` of a domain check, the 429 `key_sockets` or `sockets_at_cap` of a socket request or the 503
  `ledger_behind`, by code, feature and key, under the feature `none` for a call that matched no feature, each 401 and
  each refused domain check among them, and a 401 and a refused domain check under the key `-`. The 401 of a socket
  request that no token admits counts under the code `socket_token_unknown`, and the 401 of an upload that no token
  admits under `upload_token_unknown`, though the answer's header reads `auth_missing`.
- `phoebis_keepalive_agents` reads the agents the keepalive engine retains, one series per state. A busy agent of a
  session whose lease ran out with no report stands in no series.
- `phoebis_keepalive_probes_total` counts the keepalive engine's probes, by outcome and pool.
- `phoebis_keepalive_skipped_total` counts the due probes the keepalive engine withheld, by pool and recipe state.
- `phoebis_ledger_behind_refusals_total` counts the requests answered `ledger_behind` because the ledger's writer
  channel held half its capacity or more.
- `phoebis_ledger_degraded` reads 1 from a batch the ledger could not write until a batch lands and the spend is read
  again, and 0 otherwise.
- `phoebis_ledger_dropped_total` counts the records the ledger dropped unwritten, by the table each was bound for.
- `phoebis_ledger_parked_priced_total` counts the priced records the ledger parked since the start.
- `phoebis_ledger_queued` reads the records waiting in the ledger's writer channel.
- `phoebis_pins_active` reads the live session pins of each pool.
- `phoebis_pricing_unknown_model_total` counts the requests with token usage whose model, or the model of an advisor's
  turn with a token, the price entry in force does not price.
- `phoebis_refusals_total` counts the requests the router refused before any account was asked, by code, key and kind.
- `phoebis_requests_total` counts the requests the ledger recorded, by key, kind and outcome, a request the router
  refused before any account was asked left out.
- `phoebis_router_dropped_reports_total` counts the reports the routing loop's closed queue refused at shutdown, by
  report kind.
- `phoebis_router_writer_degraded` reads 1 while writes past the routing state writer's bound wait in memory, and 0
  otherwise.
- `phoebis_router_writer_depth` reads the batches waiting in the routing state writer's channel.
- `phoebis_tokens_total` counts the tokens the upstream reported, by account, kind and model.
- `phoebis_upstream_ttfb_seconds` measures the seconds from an upstream attempt's start to its response head, by model.

## The console's views

The views that show the figures above are described on [The console](console.md), each with its figures, filters and
controls: the [Dashboard](console.md#dashboard) with its attention line, five 24-hour tiles and two capacity rings,
and [Settings](console.md#settings) with the About card that names each price table's source and date.

### Quota

The subscription accounts' windows, their resets, extra usage and poll standing, read from the samples above, and their
one-time limit resets are on [Quota](console.md#quota).

### Requests

The request table, its filters and the drawer that opens a row, with the captured bodies and the phases a request went
through, are on [Requests](console.md#requests).

### Routing log

The decisions and events of the log, the decision card and the query the view keeps in the page's address are on
[Routing log](console.md#routing-log).

### Analytics

The Traffic, Burn, Latency, Cache, Cost, Cache warming and Accounts sections, their ranges and groupings, are on
[Analytics](console.md#analytics), the held time per bucket under Traffic's moves chart among them, which reads the
slow-down's two rollup counts above. Under the model grouping a request refused before it resolved a model keeps the
empty key and reads "no model".

## Conditions and gauges

The router exports what needs an operator as Prometheus gauges and shows the same conditions on the dashboard's
attention line and the pool cards, which read `GET /admin/attention` (see [API reference](api-reference.md)), worst
first and the oldest first within a kind. `phoebis_attention` carries the labels `kind` and `subject`, reads 1 while the
cause holds and 0 once it clears, and has a series for every subject the kind applies to, so a cleared condition reads 0
rather than vanishing. A deleted account or pool loses its series at the next read, except that a pool a parked record
names keeps a holding `ledger_record_parked` series after it is deleted, and the `-` subject's and a deleted pool's
`ledger_record_parked` series leave when their rows go. A deleted account or pool a routing condition holds on keeps
that series the same way, until the fold's trailing day lets its row go. A restart starts the conditions fed by the
request bus over, and the usage poll keeps its backoff in memory as well, so `poll_backoff` reads 0 until a new backoff
run is thirty minutes old. The conditions read from the registry, `limit_reset_ending` among them, and
`ledger_record_parked`, read from the ledger file, hold again at the first read. The four routing conditions,
`wall_reached`, `destination_spent`, `shed_no_runway` and `slowed_long`, read a table the ledger folds from its events
of the trailing 24 hours once an hour and at start, `slowed_long` also from the hourly rollups' held sums, so a restart
holds them again at the first fold. `meter_drift` lands in the same table by the same fold, from the reconciled windows
rather than the events, so a restart holds it again at the first fold too. Of the engine's four conditions,
`keepalive_bus_gaps` starts over, since the engine keeps its gaps in memory alone, `session_cap` and `keepalive_cap`
hold again once the engine has read its saved sessions, agents and recipes back from the registry at start, and only
where those still reach 90 percent of a cap ([A router restart](keepalive.md#a-router-restart)), and
`expired_between_turns`, read from the ledger's hourly rollups, holds again at the first read.

| Kind | Tone | Subject | Clears when |
| --- | --- | --- | --- |
| `pool_exhausted` | critical | the pool | a request of the pool succeeds, or a read finds a member of the pool eligible again |
| `client_drift` | serious | the client version, or `other` for a version that is no release and for each further version while 16 versions hold | an inference request from that version is relayed, or a re-pinned build starts |
| `writer_degraded` | serious | the ledger | a batch lands and the spend refresh after it succeeds |
| `writer_degraded` | serious | the routing state writer | the backlog drains |
| `certificate_reload_failed` | serious | the listener key | a reload lands or the router restarts |
| `reauth_required` | critical | the account | the account is paired again, or an API-key account gets a new secret |
| `funding_required` | serious | the API-key account | a retry succeeds after five minutes (or the [model rejection interval](routing.md#cooldowns-and-failover) when that is shorter), or the operator clears funding |
| `feature_account_unavailable` | serious | the account | the account can serve again, or the last selection that names it moves or its key is revoked |
| `refresh_failed` | serious | the OAuth account | a refresh commits, or a newer credential supersedes a pending one |
| `pairing_expiring` | warning | the OAuth account | a re-pair stores an end more than 3 days away, or the account is disconnected or deleted |
| `certificate_expiring` | warning | the listener key, or `features.ca` | a pair with more than 30 days left is loaded, or for `features.ca` a router runs that holds a new CA with more than 30 days left |
| `limit_reset_ending` | warning | the account | every reset that ends within the threshold is used or has ended, a confirmed pairing clears the stored resets until a read stores them again, the usage poll no longer reads the account, a plan-ended pause included, or the threshold is set to 0 |
| `ledger_record_parked` | serious | the pool, or `-` for a record without one | the next start or the Replay button lands them |
| `keepalive_bus_gaps` | serious | the keepalive engine | 24 hours pass without a gap, or the router restarts |
| `poll_backoff` | warning | the polled account | a poll answers clean, or the account is flagged plan ended |
| `model_unpriced` | info | the model | a read finds a cost model entry that weighs the model in force, a later plan-funded request on the model is priced at such an entry, or the router restarts |
| `meter_drift` | warning | the OAuth account | the newest reconciled window of each kind that ended in the last eight days with a rise of at least 5% reads a ratio inside 0.8 to 1.25 or a priced share under 5%, or no such window remains |
| `wall_reached` | warning | the account | no window of the account read spent in the last 24 hours |
| `destination_spent` | warning | the destination account | no move onto the account was followed by a spent window within an hour in the last 24 hours, or a `window_cleared` on the same window followed each such spent window |
| `shed_no_runway` | warning | the pool | no round of the pool marked nothing for want of a destination in the last 24 hours, or an event on its account that refunds its window followed each such round |
| `slowed_long` | warning | the account | the slow-down's held time of the last 24 hours comes to at most twice the pool's `slow_down_stretch_seconds`, at least an hour |
| `session_cap` | warning | the crossed cap | the count falls under 90 percent of its max |
| `keepalive_cap` | warning | the retained bytes' cap | the count falls under 90 percent of its max |
| `expired_between_turns` | warning | the keepalive engine | no expiry between turns of an agent that the keepalive still held stands in the 24 whole hours before the current hour and the current hour so far on a warming pool under a key with the `keepalive` permission |

Of the tones, critical, serious, warning and info, `info` is the mildest, a condition that holds while nothing is
broken: the dashboard's line draws such an item in the place the route ranks it, and no pool card draws it, since a
model belongs to no pool.

**`pool_exhausted`** holds while a request of the pool has ended exhausted, none of the pool's requests has succeeded
since and no read of the conditions has found a member of the pool eligible again. It is fed by the request bus, and a
read of the conditions asks the router for the members of each pool that holds. The read judges a member for a request
on no model in particular, so an item that a request on one model raised clears at the next read while a member can
serve another model. An `incomplete` answer neither raises nor clears it. The detail names the pool and the key of the
request that raised it.

**`client_drift`** holds while a request from that client version has been refused for drift since the process started
and no inference request from it has been relayed since. What the relay judges is on
[Client drift](relay.md#client-drift), and the cure, a build re-pinned to the client, on
[Re-pinning the client build](operations.md#re-pinning-the-client-build). The condition is fed by the request bus. A
token count or a keepalive request clears nothing: a count carries no stamp for the check to read, and a keepalive
request replays a body the router kept rather than the client's next one. The subject is the version the client's user
agent names when it reads as a release, one to four runs of digits joined by dots in at most 32 bytes. Any other value
is filed under `other`, and a request that named none under `unknown`. At most sixteen versions are kept: a new one
takes the place of the cleared version whose run started first, and while all sixteen hold it is filed under `other`, as
each further one is. A release version that was filed under `other` at the cap does not clear that item by a relayed
request of its own: the item clears when an inference request from a version that is no release is relayed, or when the
router starts again. The detail names the version, what drifted (`hash` or `version_suffix`) and the key of the newest
refusal, which the item opens. A refusal that named no key opens nothing.

**`writer_degraded`** holds for the ledger from a batch it could not write, through the batch's retries and the hold of
a record the file as a whole refuses, until a batch lands and the spend refresh after it succeeds. It holds for routing
while the routing loop keeps state writes in memory because the registry file is not taking them
([the ledger writer](#the-ledger-writer)). The subject is the component, `ledger` or `routing`, which the detail names.
Neither writer records when it degraded, so the item dates from the first read of this process that saw it, and it
opens nothing. While the ledger's holds, routing treats every budgeted member's spend as unknown
([routing](routing.md#pools)).

**`certificate_reload_failed`** holds from a `phoebis tls reload` whose pair the loader refused until a later reload
lands or the router restarts, and the listener keeps serving the pair it had
([TLS on the listeners](installation.md#tls-on-the-listeners)). The subject is the listener key, `proxy.tls` or
`admin.tls`, and the item opens nothing. It dates from the refused reload, and the detail names the two files, the
loader's line and when the pair still served was loaded.

**`reauth_required`** holds while the account's state is `reauth_required`, read from the registry
([account states](pairing.md#account-states)). The item dates from the instant the registry recorded for the change to
that state, so the date holds across a restart. The detail names the account and its label.

**`funding_required`** holds while the account's state is `funding_required`, set when the upstream refuses a request
over the account's credit balance. It clears when the operator clears funding or when the router's retry succeeds after
five minutes, or the model rejection interval when that is shorter ([cooldowns and
failover](routing.md#cooldowns-and-failover)). It is read from the registry and dated and detailed as `reauth_required`
is.

**`feature_account_unavailable`** holds while a feature selection of a pool or of a key names an OAuth account that the
feature listener refuses with its `403` `feature_account_unavailable`: the account is not ready, as a signed-out account
is, or it is past its subscription's end
([What the account's state does](claude-ai-features.md#what-the-accounts-state-does)). The item and the listener read
the same test, so a paused account or one in a cooldown raises nothing. The item, its cards and its detail leave out the
selection of a revoked key, which sends no call again, and count the selection of a disabled or an expired key, since
one edit makes such a key serve. Its cards are the pools whose own selection names the account and the pools of the keys
whose own selection names it, whether or not the account is their member, and a key that inherits its pool's choice adds
no card. The detail names the account, its label, the obstacle, `unready` or `ended`, and each selection with its
feature, its key (null for a pool's own) and its pool. While the account is not ready, the item dates from the instant
the registry recorded for the change to its state. Past its subscription's end, it dates from the earliest of the term's
ends, so it never dates later than the read. The item opens the Accounts page on the account.

**`refresh_failed`** holds while the account's newest two resolved credential refreshes both failed or went uncertain,
a run read from the registry. A refresh that commits ends the run, and so does one a newer credential superseded, as a
re-pairing settles a refresh still pending. A pairing records its own committed attempt, so it ends the run even when
nothing was pending. The detail counts the run's failures and gives the newest attempt's outcome and error.

**`pairing_expiring`** holds while an OAuth account's refresh token is within 3 days of its fixed end, past the end
included, and an OAuth account whose credential holds no end has no series for this kind. No refresh moves that end, so
the account needs a new pairing. The subject is the account, and the item opens the Accounts page on it. It dates from 3
days before the end, so a restart keeps the date, and the detail carries the account, its label, the end and the whole
days left, negative once the end passed.

**`certificate_expiring`** holds while the leaf a listener serves is within 30 days of its end, past the end included.
It reads the pair the router loaded rather than the files, so a pair replaced on disk counts once `phoebis tls reload`
loads it. The subject is the listener key, and the item opens nothing. It dates from 30 days before the leaf's end, so a
restart keeps the date, and the detail names the certificate file, the end and the whole days left, negative once past,
which the dashboard's line words as `expires in 12 days` or `expired 3 days ago`, and as `expires today` and
`expired today` in the day before the end and the day after it. The item also holds for [the feature
CA](claude-ai-features.md#the-ca-over-time) from 30 days ahead of its end, under the subject `features.ca`, with the
same detail. No reload reads a CA: the operator replaces it by removing `feature-ca.pem` and `feature-ca-key.pem` from
the data directory and starting the router again, which creates a new CA, and hands each user its new fingerprint from
the Settings view.

**`limit_reset_ending`** holds while an account the usage poll reads holds an unused limit reset whose grant ends within
`usage.limit_reset_warning_days` ([usage](installation.md#usage)), 5 days unless set, and for no account at 0. It reads
the resets stored on the account's row. The subject is the account, and the item is about the grant that ends first. It
dates from the threshold's days before that grant's end, or from the grant's start where the grant is shorter, so a
restart keeps the date. The detail names the account, the grant's id, its label as `grant_label`, the windows it clears,
its end, the whole days left, the count of resets that end inside the threshold and the account's count of resets left.
The dashboard's line reads it under the label "Reset ending" as `nightly: a reset ends in 4 days`, and it opens the
account's card on the [Quota](console.md#quota) view.

**`ledger_record_parked`** holds while the ledger file keeps priced records that failed to land on their own. Each is
tried again once at the next start or on the dashboard's Replay, and the condition clears when the table empties. The
subject is the pool the record was served under, or `-` for a record without one. A pool deleted since shows under its
id with nothing to open. The item dates from the oldest row, and the detail counts the rows and names the accounts.

**`keepalive_bus_gaps`** holds while the keepalive engine missed bus events in the last 24 hours. Such a gap means the
keepalive subscriber fell behind the router's in-process request bus and discarded the observations it had open, so
those agents wait for their next request while an armed recipe keeps its schedule
([Keepalive](keepalive.md#what-the-ledger-records)). The engine counts the gaps since the start and keeps the last one's
instant in memory, so the condition clears once 24 hours pass without a gap or the router restarts. The subject is the
engine, `keepalive`, and the item dates from the first read of this process that saw it. The detail gives the count and
the last gap's instant, which the dashboard's line reads as `Keepalive bus gaps: {n} since the start` in the serious
tone with the last gap on hover, and the item opens the [Sessions](console.md#sessions) view.

**`poll_backoff`** holds once the usage poll has been backing off from the endpoint's 429 answers on the account for
thirty minutes, counted from the run's first 429. The condition clears with the account's plan-ended pause as well,
since the paused poll sends no clean answer. The detail gives when the run started, when the next attempt comes, and how
many 429s the endpoint answered in a row. The `poll_backoff_ended` event that closes a run names its `cause`,
`clean_poll` for a clean answer or `plan_ended` for the pause.

**`model_unpriced`** holds from the catalog listing that adds a model the cost model does not weigh to the account's
previous listing, with 0 requests, or from the first plan-funded request on such a model since the start, each such
request priced at no window share, its figure null ([Plan meter](#plan-meter)). A listing raises it only for an OAuth
account that is not a usage-based seat, since an API-key account's and a usage-based seat's requests are billed at the
API rates. The ledger keeps the run in memory, so it starts over at a restart, and the next plan-funded request on the
model raises it again. An account's first listing after a start raises nothing, since no listing of the account stands
before it, so a model listed before a restart and not used since reads no item until a plan-funded request lands on it
or a later listing of such an account adds it to that account's previous one. The first read once a cost model entry
that weighs the model is in force clears it, as does a later plan-funded request priced at such an entry, and its series
reads 0 from then on. A client classifier call raises nothing, where a call recorded `client_off` on a model the cost
model does not weigh raises it as any plan-funded call does. The subject is the model, the dashboard's line reads the
item as "Model unpriced" in the info tone, and it carries no link, since the cost reference dialog shows the model's
cells as dashes with the weight cell "not weighed". It dates from the listing or the run's first request, whichever came
first, and the detail names the model and the plan-funded requests served since, 0 for a listed model no request has
used yet.

**`meter_drift`** holds while, for any window kind, the account's newest completed window with a rise of at least 5%
reads a ratio outside 0.8 to 1.25 between the rise the upstream's readings showed and the share the router priced for
its own requests in it, and only where the rise and the priced share both reach 5%, since one reading step over a
smaller priced share reads far off. The ledger reconciles each account's completed 5-hour, 7-day and Fable windows every
hour, prices the plan-funded attempts inside them under each attempt's regime, and keeps the rows for 30 days, which the
[Meter](console.md#meter) view lists. The priced share leaves the turns of an advisor out, since no measure shows that
the upstream's meter charges them to the plan windows, so a ratio that such turns explain is no reason to edit the cost
model. The condition reads only a window that ended inside the last eight days while the view keeps its rows for 30, so
an account that serves nothing leaves the condition within eight days of its newest window's end. A window's rise is
read between its first and last readings, a poll's or a head's, and the attempts priced are those completed between the
two. A fall inside a window splits its run, except a head at most one percent under the poll before it, since the head
truncates the percent the poll rounds, and the parts' rises and priced shares sum into the window's one row. A dip the
next readings reverse past what the attempts between its ends predict, a climb that reaches 5% and exceeds 1.25 times
their priced share, leaves the run as a fault of the readings, while a dip that never closes or whose climb the attempts
predict is a free reset and keeps its split. A window whose reset slid, a later reading naming a later reset while its
own still lay ahead, writes no row. A window whose first reading lies before the requests' retention cutoff, or within
the hour after it, writes no row, since the read prices attempts that started up to an hour before that reading and the
purge removes the requests before the cutoff. The subject is the account, and the item dates from the oldest off
window's end. The detail names the off windows with their ratios, the cost model's source and the revision in force,
since the fix is the cost model file. The dashboard's line reads it under the label "Meter drift against the table" as
`acct-a: 5h charged 2.0x the table, 7d 1.3x, since 14:20`, and it opens the Meter view on the account.

**`wall_reached`** holds while a window of the account read spent in the last 24 hours: a `window_spent` event of any
source, the prediction's among them, so a wall the router predicted counts before a head or the poll reads it. A wall is
announced once per reset cycle, since a newer head or poll of the same cycle within two points of 1.0 neither clears nor
repeats a wall that a reading announced, and two points cover a head, which reads the share up to a point under the
poll's whole percent, with one point of room. A head or a poll that names no reset, taken before the announced reset, is
of the announced cycle, so within the two points it neither clears nor repeats such a wall, and the cycle that holds a
head or a poll within the two points runs from the instant the wall was announced, from the stored instant of a wall a
restart restored, or from the reset's passing for a wall that goes on past its reset. The first reading of the same
cycle that lands under 1.0 clears a wall that the prediction announced ([The windows the router works
from](routing.md#the-windows-the-router-works-from)). The ledger folds the four routing conditions from its events once
an hour and at start into one table, which the gauge and `GET /admin/attention` read, so a condition clears at the first
fold whose trailing day holds none of its events. The subject is the account, and the item dates from the oldest wall of
the day. The detail counts the walls, names their windows and the settings `shed_cap` and `five_hour_ceiling` where they
list the 5-hour window and `weekly_ceiling` where they list a weekly one, with the values of the pool the account sits
in at the read, so an item of weekly walls alone names `weekly_ceiling` alone. Where the newest wall is on the 5-hour
window, the detail names one figure by the trigger of the newest shedding round on that window within five hours before
the wall: after a projection round the projection error, one less the round's projection, which reads zero or less
behind a round on a horizon at the wall, since such a round fires on a projection past the wall, after a slow-down round
the time the wall arrived before the reset (0 at or after it), and neither with no round. A newest wall on a weekly
window names neither, since rounds run on the 5-hour window alone, also where the ledger holds a weekly round of an
earlier release. The ledger also keeps each account's longest early wall of the hour under a slow-down round, so the
figure outlives the trailing day. The item opens the [routing log](console.md#routing-log) on the account's spent
windows since the condition began. A holding wall's detail also carries `reset` (`clears`, `grant` and `label`) while
the usage poll reads the account, a limit reset of the account is usable now and one of the windows it clears reads at
its limit in the account's newest usage reading. The member is joined at each read and never folded, so it leaves at the
read after the reset was used. The dashboard's line then adds `, a reset can clear it` and opens the account's card on
the [Quota](console.md#quota) view in place of the routing log.

**`destination_spent`** holds while a move landed on the account in the last 24 hours and a `window_spent` event of any
source followed on it within the hour, until a `window_cleared` event on the same account and window follows that spent
event. It is folded as `wall_reached` is. The subject is the destination account, and the item dates from the oldest
such move. The detail counts the moves, gives their destination fits with a count each and names the spent windows and
the ceiling of each one's kind, as `wall_reached` names them, with the value of the pool the account sits in at the
read. The item opens the routing log on the account's moves and spent windows since the condition began.

**`shed_no_runway`** holds while a shedding round of the pool marked nothing for want of a destination with runway (the
outcome `nothing_to_mark` with the reason `no_runway`) in the last 24 hours, one round being enough. A round stops
counting once an event on its account that refunds its window follows it: a `window_reset`, `window_cleared` or
`window_dropped` event on that window, or a `limit_reset_claimed` event whose `cleared` list names it. It is folded as
`wall_reached` is. The subject is the pool, and the item dates from the oldest round that still counts. The detail
counts those rounds and names the accounts they ran on and the settings `five_hour_ceiling` and `weekly_ceiling` with
the pool's values, since a round reads its siblings' runway over windows of both kinds. The item opens the routing log
on the pool's shedding rounds since the condition began.

**`slowed_long`** holds while the time the slow-down held the account's requests over the last 24 hours passes twice the
pool's `slow_down_stretch_seconds`, at least an hour (five hours at the default of 9000, the hour on a pool set to move
early at 1800). The held time sums the slow-down's waits of the account's requests across its pools and keys, read from
the hourly rollups whose hour starts inside the day, and the requests held are counted beside it. The account needs a
slow-down span in the day as well, each from its `slow_down_started` event to its `slow_down_ended` event, to the
previous run's last row where a `router_started` row closed it (or to that row where it names none), or to now while it
stands open: the spans name the pool and the start, the threshold the newest span's start row read sets the bar, and
held time with no span in the day raises nothing. It is folded as `wall_reached` is. The slow-down holds an account's
requests for as long as its demand runs ahead of its window, and the threshold is how long the operator lets it hold
before a round moves sessions, so two thresholds' worth of held time in a day says the pool's load exceeds that
account's windows, which is the pool's membership, its 5-hour ceiling or its threshold and not one turn, while an
account slowed for ten minutes at the end of a window is working as intended and raises nothing. The subject is the
account, and the item dates from the start of the oldest span counted. The detail gives the held time, the requests
held, the bar, whether a span is open and the count of spans, and names the setting `slow_down_stretch_seconds` with the
pool's value, which the dashboard's line words under the condition's label. The item opens the routing log on the
account's slow-down starts and ends since the condition began ([Slow-down](routing.md#slow-down)).

**`session_cap`** holds while one of the session engine's two caps, its live sessions or its agent records, stands at
90 percent of its max or more, each cap a series of its own. At a max the engine refuses what would pass it, a new
session or a new agent record ([Holds and lapses](keepalive.md#holds-and-lapses)), and the maxes are the two keys of
the bootstrap file's `sessions` block ([sessions](installation.md#sessions)). The subject is the key,
`sessions.max_sessions` or `sessions.max_agents`, and the item dates from the first read of this process that saw it.
The detail names the cap with its count, its max and the share, which the dashboard's line reads as
`Session engine cap at {pct}: {cap}` in the warning tone, and the item opens the [Sessions](console.md#sessions) view.

**`keepalive_cap`** holds while the retained prompts' bytes stand at 90 percent of their max or more. At the max the
cache warming refuses a recipe once its evictions cannot make room ([Holds and lapses](keepalive.md#holds-and-lapses)),
and the max is `max_retained_bytes` of the bootstrap file's `keepalive` block ([keepalive](installation.md#keepalive)).
The subject is `keepalive.retained`, and the item dates from the first read of this process that saw it. The detail
names the cap with its count, its max and the share, which the dashboard's line reads as `Keepalive cap at {pct}: {cap}`
in the warning tone, and the item opens the [Sessions](console.md#sessions) view.

**`expired_between_turns`** holds while a request of the 24 whole hours before the current hour and the current hour so
far missed the cache because its entry expired between two turns, the miss probing exists to prevent, and the request
ran on a pool whose keepalive policy is on, under a key that holds the `keepalive` permission. Such a request carried a
cache marker, arrived after the lifetime of the entry that the session's previous request on the same account had
written, a probe's refresh counted, read back under half the prompt of that previous request and named no miss reason or
one that names no change. The lifetime is the TTL that the pool's policy sets, else the longest TTL among the cache
markers of that previous request, where a marker that names no TTL counts as five minutes and so does a request with no
marker, so where a body carries markers at two TTLs the count leaves out an expiry of the shorter entry inside the
longer lifetime. A probe, a token count, a turn the router reads as `compacted`, `lane_changed` or `static_restart`, a
landing on another account and a reason that names a change (one that ends in `_changed`, such as `messages_changed` or
`tools_changed`) never count. The turn that confirms a compaction without the header, a `main` or `subagent` turn whose
body reads under half of the last prompt of a pin that a compaction call marked, hands on no previous size. Its attempt
stores no previous size, no expired entry and no released agent, and it counts no expiry. The item also leaves out the
expiry of an agent that had ended, that the companion had released or whose probes the keepalive had stopped at the
pool's idle limit, at its parked limit or under its horizon hold, since the keepalive no longer held its entry. On any
other pool or key such an expiry is the expected course, since the keepalive probes nothing there. The reader takes the
policy and the permission as they stand at each read, so an expiry stops counting at the next read once its pool's
policy is switched off or its key's permission withdrawn, and an expiry from before a policy was switched on counts for
up to 25 hours. The count is the ledger's, from its hourly rollups, over those requests alone, while
`GET /admin/keepalive/overview` answers every pool's count as `expired_between_turns_24h`, so the two figures can
differ. Both leave out the expiry of a released agent and of an agent whose probes the keepalive stopped at the pool's
idle limit, at its parked limit or under its horizon hold, which the Cache tab's count of expiries between turns keeps.
The subject is the engine, `keepalive`, and the item dates from the first read of this process that saw it. The detail
gives the count, which the dashboard's line reads as `Expired between turns: {n} in 24h` in the warning tone, and the
item opens the [Sessions](console.md#sessions) view.

A threshold is a Prometheus rule over the gauge:

```yaml title="prometheus rules"
groups:
  - name: phoebis
    rules:
      - alert: PhoebisNeedsAttention
        expr: phoebis_attention == 1
        for: 10m
        labels: { severity: page }
        annotations: { summary: "{{ $labels.kind }} on {{ $labels.subject }}" }
```
