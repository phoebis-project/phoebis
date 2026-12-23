# Guardrails

A guardrail is the operator's filter on the requests a key may send: a named list of conditions over a request, attached
to pools and keys, that records the requests it matches or refuses them before any account is touched. This page is for
the operator blocking a request shape, the client's subagent summary fork first. It covers what a guardrail is, the fork
and the three presets the build ships, every condition the editor offers, the path from observing to enforcing, the test
against captured bodies, what a blocked client receives and what guardrails do not do. The view that edits a guardrail
is on [The console](console.md#guardrails), the admin routes are in the [API reference](api-reference.md), and the
refusal a blocked client meets is on [Refusal codes](client.md#refusal-codes).

## What a guardrail is

A guardrail is a named object of the registry: an id the console derives from the name, a description, an enabled
switch, a mode of `observe` or `enforce`, and one to sixteen conditions in the order the operator wrote them, every one
of which must hold for the guardrail to match. A condition reads one thing about a request: a header, a fact the router
derives from the request (its kind, its request class, its agent type, its client, its model or its user agent), a
member of the parsed body, or the text of a selected message ([The conditions](#the-conditions)). The name and the
description are at most 256 bytes each.

A guardrail applies where it is attached. A pool's guardrails cover every key of the pool and run first, in the pool's
order, and the key's own run after them in the key's order. A key cannot drop a guardrail its pool attached, no
guardrail applies router-wide, and a guardrail attached to both a key and its pool is evaluated once, at its pool
position. A disabled guardrail stays attached and runs nowhere. A new pool and a new key start with no guardrail: the
guardrail dialog's "Applies to" group attaches the guardrail to saved pools and keys, and the pool and key dialogs
attach saved guardrails from their side and arrange the order ([Pools](console.md#pools), [Keys](console.md#keys)). An
attachment written from either dialog moves the stamps of every row whose list it changes, so a pool, key or guardrail
save opened before it is refused as stale and its Reload reads the new list.

In observe mode a match is recorded on the request row and the request goes on as if nothing had matched. In enforce
mode a match refuses the request with a 403 before any account is selected ([What a blocked client
receives](#what-a-blocked-client-receives)). Every attached guardrail is evaluated on every request it applies to,
whatever an earlier one answered, so an observed match lands on the row beside an enforced one and a candidate can be
compared with the guardrail in force. The first enforcing guardrail that matches decides the refusal, and the row
records every match in evaluation order with the one that blocked marked.

The evaluation is one step of the relay's admission ([Admission](relay.md#admission)): after the key is authenticated,
the body is read and the conversation is climbed, and before the request's facts are published and before any candidate
account is resolved. It runs for an inference request and a token count and never for a keepalive probe. A blocked
request touches no account, no pin, no hold, no window and no burn, so the slow-down never holds it and it refreshes no
pin ([Slow-down](routing.md#slow-down)). The router reads its guardrails with the registry snapshot, so a save in the
console takes effect on the next request without a restart. Deleting a guardrail removes its attachments, moves the
stamps of the pools and keys it was attached to, so a save of one of them opened before the delete is refused as stale,
and leaves the request rows that name it, which the Requests view marks `{id} (deleted)`.

## The subagent summary fork

While a subagent runs, Claude Code's Agent tool shows a status line under it. The client writes that line with a request
of the class `auxiliary` in one of two forms. The long form forks the subagent's whole conversation every 30 seconds,
with one user block appended that asks for a description of the most recent action in three to five words. The fork
reads the subagent's full cached context for about 24 output tokens. From Claude Code 2.1.318,
`CLAUDE_CODE_DISABLE_AGENT_PROGRESS_SUMMARIES=1` in the client's environment turns the fork off.

The short form of Claude Code 2.1.345 and later is a request of its own on `claude-haiku-5-5`, with `max_tokens` 2108
and an empty `tools` array. Its one user text starts `<task>`, holds short notes on the agent's recent steps and then
asks "Describe the agent's most recent action in 3-5 words" at the start of a line. The client reads the notes every 30
seconds and sends the request at each tick where they changed. A run of Claude Code 2.1.350 with
`_CLAUDE_CODE_ASSUME_FIRST_PARTY_BASE_URL=1` sent the short form under the class `auxiliary`.

The long form's cost is in the cache reads. On one router over three days, 2026-10-13 to 2026-10-16, 9,459 such forks
read 2.94 billion cached tokens and 26.3 million input tokens, 22 percent of every cached token the router read in those
days and 39 percent of the cached tokens its subagent traffic read. The figures are that router's over those days, since
a session with no running subagent sends no fork and a session with several sends one per subagent every 30 seconds. The
Subagent status summary preset below catches both forms, and the Requests view shows what they cost on your router
before any request is refused ([Observe, then enforce](#observe-then-enforce)).

## The presets

The build ships three presets, each a complete definition the binary carries: an id, a version, a name, a description,
the client versions it was measured on, three conditions and a suggested mode, observe for all three. "Create guardrail"
on the Guardrails view opens a menu with "Blank guardrail" and, under "From a preset", one row per preset in the order
of their ids: Away recap, Prompt suggestion, Subagent status summary. Choosing a row opens the dialog with the preset's
name, mode and conditions filled in and the Description field empty for the operator's own words, and the preset's
explanation reads muted under the line `From the preset {name} v{n}`. The saved guardrail is stamped with the preset's
id and version whatever was changed before saving, so the row and the dialog always say where it came from.

The stamp is read against the shipped table whenever the guardrail is read. Where the conditions differ from the stamped
version's, the row and the dialog show "customized". Where the build ships a newer version of the preset, they show
"update available", and the dialog's Identity group names the version with the button "Update to the current preset",
which replaces the conditions with the current version's and makes the save take that version ("Saving takes version
{m}."). The build never changes a saved guardrail on its own, since the conditions may have been changed on purpose: a
newer preset is an offer the operator takes. Every shipped version stays in the table, so a stamp always resolves, and a
guardrail created without a preset carries no stamp.

`Subagent status summary`, version 2, measured on Claude Code 2.1.296 to 2.1.302 and 2.1.350, catches both forms of the
section above with three conditions: `request_class` equals `auxiliary`, the body member `tools` is present, and the
last user message matches this pattern:

```text
^(Describe your most recent action in 3-5 words|<task>[\s\S]*\nDescribe the agent's most recent action in 3-5 words)
```

The short form's empty `tools` array meets the second condition. The pattern anchors each form at the start of the text:
the long form's sentence opens the text, and the short form's text opens with `<task>` and holds its sentence at the
start of a later line. The anchors keep out the client's other auxiliary calls with an empty `tools`, the session-naming
requests among them, which carry text of the conversation and can quote either sentence. Its description reads: "Claude
Code asks for a status line of three to five words for each running subagent, in one of two forms. The long form forks
the subagent's whole conversation every 30 seconds, and each fork reads the subagent's full cached context for about 24
output tokens. The short form of Claude Code 2.1.345 and later is a request of its own on claude-haiku-5-5 with short
notes on the agent's recent steps, which the client sends at each 30-second tick whose notes changed. From Claude Code
2.1.318, setting CLAUDE_CODE_DISABLE_AGENT_PROGRESS_SUMMARIES=1 in the client's environment turns the forks off.
Blocking the forks leaves the Agent tool's status line static and changes nothing else."

Version 1, measured on Claude Code 2.1.296 to 2.1.302, stays in the table with the same first two conditions and the
pattern `^Describe your most recent action in 3-5 words`, so it matches the long form alone. A guardrail stamped from
it reads "update available".

`Prompt suggestion`, version 1, measured on Claude Code 2.1.296 to 2.1.301, catches a second fork of the same shape. In
an interactive session the client forks the main thread's whole conversation to predict what the user types next and
shows the answer in the input. The appended user block starts `[SUGGESTION MODE: Suggest what the user might naturally
type next into Claude Code.]`, so the preset's third condition matches the last user message against `^\[SUGGESTION
MODE: Suggest what the user might naturally type next`, after the same `request_class` and `tools` conditions. On the
same router over three days, 2026-10-14 to 2026-10-17, 154 such forks read 48.2 million cached tokens for about seven
output tokens each. The client setting `promptSuggestionEnabled` turns the feature off on one machine.

`Away recap`, version 1, measured on the same client versions, catches the third. When the user steps away and comes
back, the client forks the main thread's whole conversation to ask for a recap of the session in under 40 words. The
appended block starts `The user stepped away and is coming back. Recap in under 40 words`, and the pattern is `^The user
stepped away and is coming back\. Recap in under 40 words`. Over the same three days 59 recaps read 20.6 million cached
tokens for about 90 output tokens each. The setting `awaySummaryEnabled` turns the feature off on one machine.

## The conditions

A condition is one row of the dialog's Conditions group: a subject, the subject's own cell where it takes one (a header
name, a body path or a message selector), an operator from the subject's row below and, for `equals`, `gt`, `lt` and
`matches`, a value. Every member is text, so the API carries no typed value. A guardrail holds 1 to 16 conditions, and
the admin API refuses a condition it cannot read with a 400 reading `conditions[{i}]: {reason}`, `{i}` counting from
zero, which the dialog shows under row `i + 1`. The count is checked first, so a list of the wrong length answers
`conditions holds 1 to 16 entries` whatever its conditions hold, and an unknown subject, operator or selector word is
named before any other fault of a condition.

| Subject | What it reads | Operators |
| --- | --- | --- |
| `agent_type` | The `x-claude-code-agent-type` hint, absent where the request carries none or its value is not 1 to 256 bytes of ASCII letters, digits and `-./:_` | `absent`, `equals`, `matches` |
| `body` | The value at a path into the parsed body, the grammar below | `absent`, `equals`, `gt`, `lt`, `matches`, `present` |
| `client` | The client class read off the user agent, `claude-code/<entrypoint>` or `other` ([Clients](routing.md#clients)). A condition on `other` matches no request that travels, since the router refuses such a client with `client_not_allowed` ahead of each guardrail | `equals`, `matches` |
| `header` | The header `name` names, read from each line that the request carries under that name. A line whose value is not UTF-8 is skipped. A UTF-8 value outside visible ASCII reads as its text, except on a request with a chunked body or with a head of more than 64 lines or 64 KiB and on each later request of its connection, where the line is skipped and the relay forwards the request without it. `present` holds where one line stands and `absent` where none does, and `equals` and `matches` hold where one line's value passes | `absent`, `equals`, `matches`, `present` |
| `kind` | `inference` or `count_tokens` | `equals` |
| `message` | The text blocks of the entries a selector picks out of `messages`, the selectors below | `matches` |
| `model` | The canonical model the request is routed under, an undated id resolved to its dated snapshot ([Catalogs](routing.md#catalogs)) | `equals`, `matches` |
| `request_class` | The `x-claude-code-request-class` hint, read as the agent type is | `absent`, `equals`, `matches` |
| `user_agent` | The `User-Agent` header cut to 256 bytes at a character boundary, the cut the request row keeps, absent where the request carries none | `absent`, `equals`, `matches` |

`equals` compares bytes, case-sensitive, so a case-insensitive match is `matches` with `(?i)`. `absent` holds where the
subject reads nothing and `present` where it reads anything. `matches` runs the pattern as an unanchored search, so a
pattern that means the start of the text anchors itself with `^`. An unanchored pattern that finds no match has scanned
the whole text its subject reads, on the thread that serves the request, so a pattern over a long conversation adds its
scan to each request of the keys that the guardrail covers. A `^` at the head of the whole pattern lets a match begin at
the start of the text alone, so the search reads only as far as the pattern itself reaches, and a condition on a subject
that runs earlier, such as `request_class`, spares the scan on each request that fails it (the order closes this
section). A `header` condition's `name` is stored as written and matched without regard to case, and it must be a header
token, 1 to 128 bytes of letters, digits and the punctuation ``!#$%&'*+.^_`|~-``, since a name outside that set can
never arrive. A `kind` condition compares against one of its two words, which the dialog offers as Inference and Count
tokens. The agent type, the request class and the user agent take one value: a request that carries one of them on more
than one line, or with a value that is not visible ASCII, is refused and never travels ([the required
set](client.md#the-required-set)).

A body path is a member name followed by any number of segments, each a `.` and a member name or an index in brackets:
`tools`, `max_tokens`, `metadata.user_id`, `system[0].text`, `messages[-1].role`, `tools[*].name`,
`messages[*].content[*].type`. A member name is one or more characters other than `.`, `[` and `]`, so a key with a
space or a hyphen needs no quoting. An index is `[n]` counted from zero, `[-n]` counted from the end with `n` at least
1, or `[*]` for any element. A path is at most 256 characters and 32 segments. The walk reads the parsed body, never the
raw bytes, so an escaped spelling and a raw one read the same. A member segment on a value that is not an object, an
index on a value that is not an array and an index past either end make the path absent. `[*]` fans out over the array's
elements: the condition holds when the rest of the path holds on any element, `absent` holds when no element has it, and
nested `[*]` segments fan out in turn.

`present` and `absent` test whether the path resolves to any value, `null` included. `equals` holds where the value is a
scalar whose JSON text equals the condition's value: a string without its quotes (`fast`), a number as the parser
renders it (`64`, `0.5`), `true`, `false` or `null`. An object or an array never equals. `gt` and `lt` hold where the
value is a number greater than or less than the condition's value, which must itself parse as a number, and fail on
anything else. `matches` holds where the value is a string the pattern finds a match in, and fails on anything else.

A `message` condition names a selector over the `messages` array and a pattern over the text of the selected entries.
The selectors are `any` (every entry, whatever its role), `any_assistant`, `any_user`, `first_user`, `last` (the last
entry, whatever its role), `last_assistant` and `last_user`. Claude Code appends a per-turn control entry of role
`system` after the user's turn, so `last_user` skips it and reads the user's own last entry, while `last` reads the
control entry. The pattern runs on each text block of each selected entry, a string content as one block and an array's
`text` blocks one by one, and the condition holds when one block of one selected entry matches. A body without a
`messages` array, or with no entry the selector picks, fails the condition. Tool results, tool inputs, images and
documents are not read ([What guardrails do not do](#what-guardrails-do-not-do)).

A pattern is in Rust's `regex` dialect: linear time in the text it searches, no lookaround, no backreferences, Unicode
on, case-insensitive through an inline `(?i)`. A pattern is at most 2,048 characters and compiles under a 1 MiB size
limit, since a key holds up to 64 guardrails of 16 patterns and a pattern of the presets' shape compiles under a few
kilobytes. The admin API refuses a pattern that does not compile with `conditions[{i}]: pattern does not compile:
{message}` and one past the bound with `conditions[{i}]: pattern is longer than 2048 characters`. The patterns compile
once, when the registry snapshot loads, and the dialog leaves the compile to the router, so a bad pattern is refused on
save.

Inside one guardrail the conditions run in a fixed cost order whatever order they were written in, since the cheap facts
decide most requests before any tree walk: `kind`, `request_class`, `agent_type`, `client`, `model`, `user_agent`,
`header`, then `body`, then `message`. Conditions of one subject keep their written order, and the walk stops at the
first condition that fails. The written order is the one the dialog shows and the one every refusal and the test name a
condition by.

## Observe, then enforce

A guardrail starts in observe mode, the suggested mode of every preset. Create it, attach it to a pool or a key in its
"Applies to" group, and let an hour of traffic run. Each request the guardrail matched then carries it: on the Requests
view the Guardrail filter in the Outcome group lists every guardrail of the registry and `none` for a request no
guardrail matched, and the drawer's Guardrails section names each match in evaluation order with an `observed` or
`blocked` badge ([Requests](console.md#requests)). The Analytics view's Traffic section carries a Guardrails card with
the observed and blocked counts and the blocked bytes per guardrail over the range ([Analytics](console.md#analytics)),
and the Guardrails view's "Matches, 24h" column reads the same counts for the 24 whole hours before the current hour and
the current hour so far.

When the matches are the requests you meant, run the test of the next section against the captured bodies of the pool or
the key, which answers for each sampled request whether the definition matches and which condition decided. Then switch
the mode: the row's menu offers "Switch to enforce", and the dialog's Mode field does the same. From the next request
on, a match is refused before any account is selected.

A block is a refusal the router issued before any account was asked, and the ledger flags every such refusal on its row,
a guardrail's beside the client's drift, a key's refusal and a malformed body. A block also writes a `refused` decision
row beside its request row, with the kind `guardrail`, the code `guardrail_blocked` and the guardrail's name, so the
routing log shows it ([Routing log](console.md#routing-log)). The hourly figures file a flagged request under a refusals
map by code and under nothing else, so no request count, outcome, cache figure, latency or error rate carries it. The
refused requests show where they are asked for: the Dashboard's "Refused, 24h" tile, the Analytics Traffic table's
"Refused" column and its "Refusals by code" card, the Guardrails card by guardrail, and the Requests view, which lists
every request the router answered ([Statistics](statistics.md#refused-requests)).

## Testing a guardrail

The dialog's Test group runs the form's current conditions, saved or not, against the bodies the ledger captured.
"Sample from" picks a pool or a key and Sample the size, 50, 200 or 500, and "Run test" asks the router for the most
recent requests of that pool or key that have a captured body, newest first, no further back than the longest capture
window (`stats.body_capture_max_hours`), since no older body exists. A body past its own key's capture window is left
out of the sample, even before the ledger's purge removes it. A keepalive probe is never sampled. The router evaluates
the definition over the bodies in pages of 50 and keeps the verdicts alone, so no body leaves the ledger and a console
read waits for at most one page. The route is `POST /admin/guardrails/test`, which a script calls with a saved
guardrail's id or an unsaved list of conditions ([API reference](api-reference.md)).

The verdicts read `{matched} matched, {unmatched} unmatched, {indeterminate} indeterminate of {sampled} sampled` over a
table of Time, Request and Verdict, the matched rows first and each request linked to its row on the
[Requests](console.md#requests) view. The body conditions, the message conditions and the facts the row records (the
kind, the model, the client, the request class, the agent type and the user agent) evaluate as they would live. A
sampled body that the relay's parser cannot read evaluates with no tree: a `body` or `message` condition on it fails,
and `absent` holds. A live request with such a body is refused ahead of each guardrail. A `header` condition evaluates
from the row too where the header is one of the five the row keeps: `x-claude-code-request-class`,
`x-claude-code-agent-type`, `user-agent`, `x-claude-code-compaction` and `x-claude-code-context-compacted`. Any other
header is unknown to the test: the condition is set aside, the rest run, and a request whose other conditions all held
reads `condition {n} needs the live header`, while a request a later condition fails reads `failed at condition {n}`
whatever the header would have said. The hint columns hold the filtered read the router makes of a hint, so a hint the
client sent malformed reads absent in the test and present under the raw `header` subject live.

An empty sample reads `No captured bodies for {name} in the last {h} hours.` where capture is on, and where the key's
effective capture hours or the pool's read zero, "Body capture is off, so there is nothing to test against. Turn it on
in the key's Capture group." with the link "The pool's keys" to the Keys view filtered to the pool. Capture is a key's
setting, inherited from its pool ([Keys](console.md#keys)), and what the bodies hold and how long they stay is on [Body
capture](statistics.md#body-capture).

## What a blocked client receives

An enforcing match answers HTTP 403 in Anthropic's error shape with the type `permission_error`, the message
`blocked by guardrail "{name}"`, the header `x-phoebis-error-code: guardrail_blocked` and the header `x-should-retry:
false`, so a client that retries its 4xx answers does not send the request again unchanged. The answer names the
guardrail and nothing else about it: the request row records its id, and the drawer shows it. The message never reads
"prompt is too long", the phrase the client reads in a 400 as its compaction trigger, and a guardrail's name may not
contain it, nor "model:" or "OAuth token has been revoked", the two phrases the client reads in a 403 as a model-access
or a credential matter. A guardrail whose stored name carries one of the three phrases is named by its id in the
message, so the answer does not carry the phrase. The status and the type are fixed: Claude Code reads a 403 as final,
so it neither heals the request by resending it without a header, as it does for a 400 it cannot attribute, nor retries
it, nor tries a fallback model, and a blocked request costs one request per tick. The row is on
[Refusal codes](client.md#refusal-codes) beside the router's other refusals.

A session that runs an `apiKeyHelper`, or one on Bedrock, Vertex or a Mantle gateway, reads a 403 as a credential
failure and runs its helper once before one more attempt, so a refusal there costs one script run and one more blocked
request.

A blocked summary fork is no visible turn, and the client reads its 403 as final, so the fork is sent once per tick and
neither healed, retried nor moved to a fallback model. What the client shows for a blocked fork is not measured, so run
a preset in observe until the Requests view has shown its matches.

## What guardrails do not do

A guardrail blocks a request and edits nothing: it makes no regex replace within a selected text, drops no message or
member and sets no member or header, since each would change the bytes toward the upstream, which the billing hash and
the drift checks guard ([Client drift](relay.md#client-drift)). No guardrail answers with an empty success in place of
the 403, a shape that would let a fork fail silently, and the action word is `block`.

A condition reads text blocks alone. Tool results, tool inputs, images and documents are not read, since every fork the
presets catch is told apart by a text block. A guardrail has no logical OR, since two guardrails give one and the
editor's one row per condition stays flat. No guardrail reads a response, since the block runs before any account is
touched and a response-side rule would act after the window was spent. No guardrail applies router-wide and no key opts
out of its pool's: a guardrail is attached where it applies, and the console shows every attachment on the pool and the
key.

The record is the count and the bytes. The Analytics card reports the blocked requests' bytes and no token estimate of
what a block saved, since a token figure would be a guess over a body the upstream never read. A block writes one
`refused` decision record carrying the guardrail's name, and no route lists a guardrail's matches, since the Requests
view with the Guardrail filter lists them. The dry run has no rate limit, since its cap of 500 requests, its pages of 50
and a reader connection held for one page at a time bound the work.
