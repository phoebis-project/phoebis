# The relay

What the router changes on the wire between Claude Code and Anthropic, what it sends on its own, its contract with the
companion mod and how long it waits on an upstream. The client's environment block, the refusal table and the models
listing are on [The client](client.md), the cooldown tables on [Pools, keys and
routing](routing.md#cooldowns-and-failover), and the mod's install and settings on [The companion
mod](../companion/install.md).

## The frame

The request the upstream receives is the one Claude Code sent, header order and spelling included ([Headers and
transport](#headers-and-transport)). The router edits the body and the head where the account requires it (the
credential, the account's identity, the OAuth claim), where the operator switched an edit on (a pool field or a
bootstrap key), and where it owns the value (the framing headers, the folded model, the restored billing fields). Three
request kinds pass the same handler: an inference request (`POST /v1/messages`), a token count (a path ending in
`/count_tokens`) and a probe, the keepalive engine's replay of a kept request ([How a probe
works](keepalive.md#how-a-probe-works)).

A request body arrives as `gzip` or identity, and the router inflates a gzip body before any read or edit, so every
check and every edit sees the plain bytes. A token count gets the cut of a fallback credit token
([Admission](#admission)), the model fold, the credential and the OAuth claim, and none of the uuid splice, the cache
TTL rewrite, the `diagnostics` member, the billing restoration or `x-client-request-id`: its public schema has no
`metadata` member for the identity to go in, and it is not billed. Fast mode changes no byte: `speed` travels as sent,
and a fast request differs in its cache lane key and in the fast lane's own cooldown. The models listing is not relayed
at all: the router builds it from the accounts' catalogs ([The models listing](client.md#the-models-listing)).

## Admission

Before a request is relayed, the handler admits it in a fixed order, and each step refuses with the code its row of
[Refusal codes](client.md#refusal-codes) names, so a refused request's row in the ledger says which refusal turned it
away. An inference request and a token count take every step. A keepalive probe's key is read by its id, its body is the
router's own, and the guardrails never evaluate it.

The key comes first: the credential header is read (`auth_missing`, `auth_malformed`, `auth_ambiguous`) and the key it
names is looked up, with a key that is unknown, revoked, retired, disabled or expired, or whose pool is disabled or
gone, refused as `auth_unknown`. The class gate follows, off the user agent alone: any client outside Claude Code is
refused (`client_not_allowed`) before a byte of the body is taken off the wire, under every key. The content coding must
be gzip or identity (`unsupported_content_encoding`).

The body is read under its bounds: the key's slot for arriving bodies (`key_body_reads`), the declared length against
`proxy.max_request_bytes` (`request_too_large`), the process's byte budget (`body_budget_exhausted`), the read deadline
of `proxy.body_read_seconds` (`request_timeout`), a connection that closes before the body ends (`request_incomplete`)
and a body that runs past the bound (`request_too_large`). A gzip body is then inflated under the same bound
(`body_budget_exhausted` where the budget cannot hold the inflated bound, `invalid_body` where the bytes are not valid
gzip, and `request_too_large`), so every later read and edit sees the plain bytes.

A body holding more than 1,000,000 elements, each `[`, `{` and `,` outside a string, is refused before it is parsed
(`body_shape`), since a body of many tiny elements builds a parsed tree far larger than itself ([Compiled-in
limits](installation.md#compiled-in-limits)), and so is a body in which an object at any depth holds
`$serde_json::private::RawValue` as its first key (`body_reserved_key`), since the relay's parser reads such an object
as the JSON of the key's string value and its checks would read another tree than the bytes that leave. Before the parse
the budget also takes 363 bytes for each element of the body, the measured size of the parsed tree, and gives them back
when the relay drops the tree. A body whose bytes and tree are more than the whole budget answers `body_over_budget`
with `x-should-retry: false`, since no wait makes room for it, and a body whose tree the budget cannot hold beside the
bodies in flight answers `body_budget_exhausted`. Neither is parsed. The body's facts are read once, the parsed tree
beside them, and the ledger's standing is checked before the first fact is published, so no request is accepted that the
writer cannot record (`ledger_behind`). The repeated-member check refuses a body that carries a top-level member, the
first system block's `text` or `metadata.user_id` more than once (`body_shape`), and a body that nests deeper than the
relay reads, that the relay's parser cannot read or that is not a Messages request at all (`invalid_body`), since the
relay edits the first spelling of a member and a last-wins parser upstream would act on the second ([The body
edits](#the-body-edits)).

The model and the identity are read from the body and the headers (`missing_model` for a body without a model,
`invalid_model` for one that is not a usable model name), the catalog resolves the canonical model the request is routed
under, and the conversation climb reads the boundary chains to place the request in its conversation ([The boundary
chains](#the-boundary-chains)).

Then every guardrail attached to the pool and then the key is evaluated, in their order, before the facts are published,
so the facts carry the matches, and an enforcing match then refuses the request with `guardrail_blocked` before any
account is read ([Guardrails](guardrails.md)). A key with no guardrail pays one lookup here and nothing else.

The candidates are resolved from the key's model rules (`model_not_allowed`). The contract check follows
(`client_contract`), with its seven items on an inference request and its two header items, the version and the session
header, on a token count and on a keepalive probe ([the required set](client.md#the-required-set)), before any account
is read. On an inference request the relay also reads the `metadata.user_id` string against the form that Claude Code
writes, an object that holds `account_uuid` once at its top level with a string behind it: a string whose text is no
object, or an object that the relay reads to its end with no such key at its top level, fails the contract
(`client_contract`), and each other departure is refused `body_shape`. Nine headers take one value, the agent id, the
agent type, the two compaction hints, the parent agent id, the prompt id, the request class, the session id and the
user agent: behind the items, a request that carries one of them more than once, or with a value that is not visible
ASCII, is refused `client_contract`. The drift checks judge the billing stamp and the version suffix
once, before any account is selected (`client_drift`, [Client drift](#client-drift)), and the selection takes over: the
session's pin or the pool's strategy, whose own refusals are on [When nothing can
serve](routing.md#when-nothing-can-serve).

A refusal's answer can carry a fallback credit token in its `stop_details`, which the client sends at the top of its
next body. The router keeps the issuing account for that token in memory for an hour, as a digest and nothing of the
token itself, and places the next body carrying it on that account where the account is eligible and under its cap, or
already holds the session's live pin, ahead of a live pin's renewal, the moves and the pool's strategy. The router
assumes the credit applies on the issuing account, which is what the upstream's `400` on another organization says. A
request that reads no credit keeps its own account. Four kinds of request read no credit. A keepalive probe warms the
pin that it was sent for. A non-portable request is bound to the account that its session's pin stands on, and one that
nothing binds runs the normal selection. A request that follows a session's account state, an auxiliary request of a
session that holds account state, follows that session's live pin, and is placed for itself where the session holds none
or the pin's account cannot serve it. A token count creates no pin and follows its session's pin, or lands by the
strategy where the session holds none. The relay decides for each request that carries a token whether the token goes
upstream. It stays on a request to the account that issued it, whatever the router knows of that account's organization.
On each other request it stays only where the router knows both accounts to belong to one organization, and the relay
cuts it from the body otherwise. The router learns an account's organization from the `anthropic-organization-id` header
of the upstream's answers and keeps the one that it read last, so an account that was paired again or moved to another
organization is read under its present one. It knows none for an account that has not answered since the router started
and whose stored identity names none, as an API-key account ahead of its first answer. A token names no issuer where the
router no longer remembers it, or where the registry deleted its issuer or created an account again under the issuer's
id, which is another account than the issuer, and the relay cuts such a token from each request. A body that spells the
token twice is answered `400 body_shape` at admission, whatever the leg's account. Where the cut would run, a body that
spells the token's one key with an escape is answered `400 body_shape` by the relay on the leg that cannot cut it ([The
body edits](#the-body-edits)). Nothing of the token reaches a log line, a decision record or a request row, a body
capture keeping it as it keeps every other byte of the body.

## The body edits

The edits run in this order on every leg, on the plain bytes. For a member whose key stands in its raw spelling, each
edit fails closed: a body whose member the edit cannot find or walk is refused rather than sent on under the account's
credential ([refusal codes](client.md#refusal-codes)). The cut of `fallback_credit_token` keeps that rule for a key that
is spelled with an escape too. Three edits send such a body on:

- The insert of `diagnostics` adds a second member beside one whose key is escaped.
- The edit that detaches the client's `diagnostics` sets the one `previous_message_id` that it finds in the raw spelling
  to `null`, and leaves an id as sent where its own key or the `diagnostics` key is escaped.
- The restoration leaves a billing line without a `cch` under an escaped `text` key as sent.

| Edit | Purpose | Request kinds | Account kinds | Switch and its home |
| --- | --- | --- | --- | --- |
| Cut the top-level `fallback_credit_token` member, refusing a body that spells its key with an escape | Send a credit token to the account that issued it, or to an account that the router knows to belong to the issuer's organization, and to no other | Each request that carries the member ([Admission](#admission)) | Both | None |
| Splice the account's uuid into `metadata.user_id` on an OAuth leg, or blank it on an API-key leg (the empty uuid the client itself writes on an API key) | Bill the request to the selected account, and send an API-key leg the shape the native client sends | Inference and probe (the `count_tokens` schema has no `metadata`) | Both | None |
| Replace `model` with the folded spelling: the `[1m]` suffix removed, ASCII lowercased | The long-context marker is a client-side routing hint | All three | Both | None |
| Restore the absent fields of the billing line at `system[0].text`: `cch=00000` on every line, `cc_prev_req={id}` on a conversation class and on a conversation-shaped fork, and `cc_prompt_id={id}` from the client's `x-claude-code-prompt-id` header, each at its place in the client's own field order | Give a reduced-shape request the first-party fields, never rewriting a present one | Inference and probe from a `claude-cli/` agent whose version the client itself would spell, when the line is there and `system` is an array, with `cc_prev_req` from the session memory on an inference and from the kept request on a probe | Both | None, but a field an account refused once is latched off for that account |
| Insert the top-level `diagnostics` member before `stream` (else last), naming the previous message id on this account or `null` | Ask the upstream for cache diagnostics, naming `null` on the first request after a move and on a probe | Inference and probe, where the client sent cache markers and at least one tool and no `diagnostics` of its own | Both | The pool's `cache_diagnostics` |
| Set a present `diagnostics.previous_message_id` to `null` | Name no message the account cannot find | The first request a session sends to an account other than the one its previous request landed on, whatever model the two requests named (a move, a failover's leg or its landing, a pin released or passed over, a session that switched model between its turns), an auxiliary request reading its own model's landing alone and a pin only auxiliary requests have used counting as no other model's landing, a request that carries the classifier marker reading no landing, since it holds no pin and the client sends it without the member, a request that takes no pin reading no landing, and every probe | Both | None |
| Rewrite every ephemeral `cache_control` marker to the policy's TTL (`1h` writes `"ttl":"1h"` after `"type":"ephemeral"`, `5m` removes `ttl`), and under `inject_when_absent` add a top-level marker to a body with none, never on an auxiliary request | Apply the pool's cache TTL policy | Inference and probe | Both: the `metered` rules for an API-key account, a usage-based seat or an account in overage, else the `plan` rules, per model and per main or subagent branch | The pool's cache TTL policy ([Cache TTL](routing.md#cache-ttl)), off by default |
| Re-sign the `cch=` hash over the edited bytes | Keep a client's own hash valid after the edits moved the bytes it covered | All three, where the client stamped a real hash, and a restored placeholder only under the switch | Both | `proxy.sign_cch_placeholder` in the bootstrap file, default `false`, for the restored placeholder alone |
| Gzip the edited body, or send it as identity | The outbound coding | All three | Both | `proxy.upstream_gzip` in the bootstrap file: `auto` mirrors the client, `on` always gzip, `off` never |

The restored placeholder travels unsigned because the client itself sends `cch=00000` wherever its native patch does not
run, and the upstream accepts it. `proxy.sign_cch_placeholder` signs it with this build's formula instead, for an
upstream that rejects the placeholder, and is off until such a rejection shows. A client's own hash is re-signed
whatever the switch says.

A latched refusal: an upstream `400` naming a field or a beta this leg injected strips it for one more try on the same
account ([How a head is classified](#how-a-head-is-classified)). The item is latched off for that account where the try
draws an answer that does not refuse it again. A second refusal of the same item latches nothing, since the name then
stood in the request's own text, and neither does a `400` whose body the router cannot decode or reads only in part. The
latch is keyed on the account row, so an edit of the account in the console clears it, and a restart forgets it. The
session memory behind `cc_prev_req` keeps the request id of the last whole answer of a conversation turn, for a key, a
session, an agent and an account, in process and written behind to the registry, and holds it for
`sessions.memory_retention_days` ([sessions](installation.md#sessions)).

## The header edits

| Edit | Request kinds | Account kinds | Switch |
| --- | --- | --- | --- |
| The client's `authorization` or `x-api-key` slot carries the account's credential: `Authorization: Bearer {token}` for an OAuth account, `x-api-key: {secret}` for an API-key account. A request with no slot gets it right after `anthropic-version`, where the pinned client puts its key | All | Both | None |
| Never copied: `cookie`, `expect`, `forwarded`, `keep-alive`, `proxy-authenticate`, `proxy-authorization`, `proxy-connection`, `te`, `trailer`, `transfer-encoding`, `upgrade`, `via`, `x-forwarded-for`, `x-forwarded-host`, `x-forwarded-port`, `x-forwarded-proto`, `x-forwarded-server`, `x-phoebis-instance-id`, `x-real-ip` | All | Both | None |
| `connection` becomes `keep-alive` | All | Both | None |
| `content-encoding` names the router's own coding, or is dropped when the body leaves as identity, and is appended when the client sent none | All | Both | `proxy.upstream_gzip` |
| `content-length` is the length of the body the router sends | All | Both | None |
| `host` is `api.anthropic.com` | All | Both | None |
| `x-claude-1p-request-class: main` when the client sent none: right behind the client's `x-app` line, from client 2.1.325 on ([The restoration](#the-restoration)) | Inference and probe of the class `main` with a restoration context | Both | None, latched off for an account that refused it |
| `x-client-request-id`, a v4 uuid, when the client sent none: behind the last of the `x-claude-` lines that follow the client's `x-app` line, the restored one among them, right behind `x-app` where no such line follows, else right before the credential | Inference and probe with a restoration context | Both | None, latched off for an account that refused it |
| Several `anthropic-beta` lines merge into one, each token once in the order sent, the betas below applied to the whole list once, and a line left empty is not sent | All | Both | None |
| Everything else travels as sent, in the client's order and spelling | All | Both | None |

The never-copied set has its reasons: the hop-by-hop headers describe the client's connection rather than the payload,
cookies and proxy credentials are the client's own secrets, the forwarding headers would disclose the client's network,
and `x-phoebis-instance-id` is the router's marker of the client process's instance, which the companion mod writes and
the router reads. A client's `Expect: 100-continue` goes for the reason [Headers and transport](#headers-and-transport)
gives. `connection` is the router's own because its upstream connection is pooled and independent of the client's, which
ends at the router.

A call of the claude.ai features, which arrives on the feature listener, takes fewer edits than a model request. Its
head keeps each line in the client's place and spelling. The client's first `authorization` or `x-api-key` line carries
the feature account's credential as `Authorization: Bearer {token}`, and a second such line is dropped. The domain
check, which takes no key, loses each such line and gets none. The never-copied set is left out. `host` names the
feature host the call was sent to, and `content-length` is the router's count of the body it read, with no such line for
a call that framed no body. `connection` becomes `keep-alive` in the client's own line on the two kinds of call the
router sends over its pooled connections, the Artifacts MCP server's and a connector session's. On each other call it
becomes `close`, in the client's line or appended, since the router opens a connection for that call alone. The router
merges no `anthropic-beta` lines and applies none of the betas below, generates no `x-client-request-id`, and sends the
body unchanged in the coding the client gave it ([What the router
forwards](claude-ai-features.md#what-the-router-forwards)).

## The betas

| Token | Action | Request kinds | Setting |
| --- | --- | --- | --- |
| `oauth-2025-04-20` | Injected first in the list for an OAuth account when the client's line lacks it (the whole line when the line is empty), dropped for an API-key account, and never added when the client sent no line at all | All three | None, the account's kind |
| `extended-cache-ttl-2025-04-11` | Injected at the end of the list when the leg's TTL is one hour, dropped when it is five minutes, else passed through. Stripped after a `400` naming it, after which the leg sends five minutes, and latched behind that retry ([The body edits](#the-body-edits)) | Inference and probe (a count carries no TTL, so its token passes) | The pool's cache TTL policy |
| `cache-diagnosis-2026-04-07` | Injected with the `diagnostics` member at the end of the list, behind an injected `extended-cache-ttl-2025-04-11`, else passed through. A client-sent one is never reported as injected | Inference and probe | The pool's `cache_diagnostics` |
| `thinking-binding-controls-2026-08-01` | Injected where thinking is on and the client's line lacks it: right ahead of `extended-cache-ttl-2025-04-11`, the client's or an injected one, as in the pinned build's first-party list, or at the end of a line without that token. Else passed through. A client-sent one is never reported as injected | Inference and probe | The pool's `thinking_diagnostics` |
| `tool-provenance-2026-10-26` | Injected from client 2.1.318 on where the client's line lacks it: behind the last of the tokens ahead of it in the pinned build's first-party list that the line holds, or at the end of a line that holds none of them ([The restoration](#the-restoration)). A client-sent one is passed through and never reported as injected | Inference and probe of the class `main` with a restoration context | None, an OAuth account alone |
| `per-turn-control-2026-07-01` | Read for the cache lane key, passed through | All three | None |
| `auto-mode-classifier-2026-07-16` | Read with the `auxiliary` class as the marker of a Claude Code client's own classifier call, passed through | All three | None |
| Any other token | Passed through | All three | None |

The OAuth claim is a claim about the credential rather than about the client's feature set, so it leads the list and the
client's own entries keep their order behind it, and an API key that sends it is rejected upstream, so the router strips
it there. A beta the router injects is reported as its own, so an upstream `400` naming it strips it for one retry, and
an answer to the retry that does not refuse it again latches it off for the account. A `400` naming a beta the client
sent is the client's to handle and reaches it as sent. The one-hour body and its beta stand or fall together: an
upstream that refused the beta cannot serve the hour, so a leg that stripped it, or an account latched against it, sends
five minutes and reports that.

## The restoration

Under `_CLAUDE_CODE_ASSUME_FIRST_PARTY_BASE_URL` Claude Code sends the full first-party shape, the attribution line with
every field and `x-client-request-id` among them ([The client](client.md)). The one item that the router restores on
such a request is the beta token `tool-provenance-2026-10-26`, under the rules below and where the client's list lacks
it, as the list of a client that presents its key in `x-api-key` does. Without the variable the client sends the reduced
shape, and the router restores toward `api.anthropic.com` the fields that line lacks: the `cch` billing hash as the
placeholder `cch=00000`, `cc_prev_req`, `cc_prompt_id` and the `x-client-request-id` header, each only when absent and
under the rules below, at the place the client's own field order gives it. A present field is never rewritten. A Claude
Code request whose `system` is an array and carries no line, as under `CLAUDE_CODE_ATTRIBUTION_HEADER=0`, is refused
`403` `client_contract` before the restoration reads it ([The required set](client.md#the-required-set)), and the router
still writes no line the client did not, so every restoration carries the client's own stamp.

The restoration applies to an inference request and a keepalive probe whose body carries the line, and the version the
contract admitted lands in it: `claude-cli/` followed by a version the client itself would spell, digits and dots with
at most one `-` and a prerelease suffix of letters, digits, dots and hyphens, as in
`claude-cli/2.1.352 (external, cli)`, any other spelling refused `403` `client_contract` under the item `client_version`
([The required set](client.md#the-required-set)). A request without the class header is refused before the restoration
reads it, so the restoration reads the class from every request and falls back on nothing. A token count has no line to
fill. A probe takes the restoration of the turn it replays ([How a probe works](keepalive.md#how-a-probe-works)): the
router reads the probe's replayed head and body by the same rules, so the probe carries the items that the restoration
gave its turn, and it leaves the session memory as the turn left it. The probe writes the `cc_prev_req` that the leg of
its turn wrote on the account that the probe goes to, which the kept request holds, and none where that leg wrote none.
It reads no session memory for the value, since by then the session memory holds the turn's own request id as the
previous request, an id that the turn's line did not name.

The restoration also writes an item of the pinned build's first-party head that the reduced shape lacks, where the
request alone gives the value that the first-party client writes for the same request and the item asks nothing of the
client that a client in the reduced shape does not do. Two items pass that rule, each written only where the request
lacks it, from the first client build whose first-party head is on record with it:

- `tool-provenance-2026-10-26`, a beta token, at its place in the first-party list ([The betas](#the-betas)), from
  client 2.1.318 on and toward an OAuth account alone.
- `x-claude-1p-request-class: main`, a header, right behind the client's `x-app` line, from client 2.1.325 on and
  toward both account kinds.

The router compares the version that the client's user agent names by the numbers between its dots, so a client before
an item's first build leaves without that item and keeps the rest of the restoration. The builds from 2.1.311 to
2.1.317, and from 2.1.319 to 2.1.324 for the header, are not on record, so a build that sent an item first can stand
before the build the router starts at. Both items go on a request of the class `main` alone: the client pairs its other
classes with other values of the header, as `auxiliary` with `summary-extraction` and `subagent` with
`blocking-subagent`, which the request does not give, and each recorded first-party head with the token is an OAuth
request of the class `main`. The router writes neither item on a request of another class and no token toward an API-key
account, and an item that the client sent travels as sent.

The generated `x-client-request-id` goes behind the last of the `x-claude-` lines that follow the client's `x-app` line,
the restored `x-claude-1p-request-class` among them, and right behind `x-app` where no such line follows, as the
client's own first-party head orders it. This holds for each client version, the ones before both items' first builds
included.

The previous request id comes from the router's session memory, keyed on the client's own session id
([Clients](routing.md#clients)), and the memory survives a restart ([sessions](installation.md#sessions)). It is filled
on the conversation classes (`compaction`, `main`, `subagent`, `workflow`) and on a class `auxiliary` request that
carries an agent id or a prompt id, the conversation-shaped forks, never on a side query, since the client's own builder
writes the field on its conversation sites alone. The memory takes the id from a whole answer of the class `main`,
`subagent` or `workflow`: a stream that reaches `message_stop` with no `error` event, or another body under a status
from 200 to 299 that arrives to its end. An answer that is cut short or ends with an error leaves the id as it was, and
so does an answer of another class, such as `auxiliary`. The whole answer of a `compaction` clears the id that its
account holds, so the next turn's line on that account carries no `cc_prev_req`.

The prompt id comes from the `x-claude-code-prompt-id` header, which the client sets from the same id it writes into the
line, so a request without the header gets no `cc_prompt_id`, as the native client writes none. The auto mode classifier
requests are side queries, so the restoration writes no line field on them beyond the `cch` placeholder where the line
lacks it, and the router records the ones that carry the classifier marker as the client's classifier calls, which take
no share of a plan window on the account their judged turn ended on ([Auto mode behind the
router](#auto-mode-behind-the-router)). Five things are not restored, because the router cannot: the
`advanced-tool-use-2025-11-20` beta, since the client has to run its tool search (`ENABLE_TOOL_SEARCH=true` selects it),
the global cache scope on the static system block, the header `x-claude-code-sandy-plover` of the first-party head,
whose value names the tools of the request (`[{"name":"Read"}]` behind one Read call) by rules that no capture shows
past one request, such as the order of two names, `cc_turn_origin` with the five fields after it in the client's order
(the turn position, the gateway and the project fields), which the router never writes and whose turn origin it records
when the line carries it, and the header `x-cc-compaction-request`, whose place and values are not on record, since no
first-party head of a compaction is.

## Client drift

Two checks guard the restoration against a client build the router was not pinned to. The hash check refuses a stamped
`cch=` hash this build's formula does not reproduce over the body, and the suffix check refuses, on a Claude Code
inference request, a `cc_version` suffix that does not reproduce from any text block of the user messages ahead of the
first assistant message, the empty prompt or the version the user agent names. The empty prompt is an anchor for every
request: the client stamps a resumed conversation over a message of tool results alone and writes the resume placeholder
afterwards, and a custom agent of a forked skill stamps its first request over the empty prompt. The hash goes first. A
body whose billing line carries the placeholder `cch=00000` as its one field passes, and a line with no `cc_version`, a
bare version with no suffix, or a version other than the agent's is not the suffix drift: the first two carry nothing to
check, and the third is the hash check's to judge. The relay finds the field as a JSON decoder reads the line, so a run
of bytes that begins inside an escape is no field. A line whose first field is spelled with an escape is refused for its
shape, and each other line with such a run ahead of its field or with such a run and no field, or with a `cch=` name
that is no field ahead of its field, is refused as drift. The suffix check reads the billing line as the tolerant parse
carries it, a lone surrogate escape reading as the replacement character, so a line the strict decoder refuses for a
lone surrogate escape is checked all the same. Both run once per request, after the key's client and model checks and
before any account is chosen, so the refusal names no account and no leg ever meets a drift. The contract check runs
before both, so a body without the line is a contract refusal and never a drift, and a request that fails the contract
and a drift check is refused for the contract ([The required set](client.md#the-required-set)).

Either refuses the request as `403` `permission_error` with the code `client_drift`, the headers
`x-phoebis-error-code: client_drift` and `x-should-retry: false`, and the message of its kind ([refusal
codes](client.md#refusal-codes)):

| Drift kind | Message |
| --- | --- |
| `hash` | `the client's billing hash does not reproduce under the Claude Code release this build is measured against. Re-pin the router to this client version` |
| `version_suffix` | `the client's version suffix does not reproduce from any text block of the user messages ahead of the first assistant message, the empty prompt or the version the user agent names, the anchors this build tries for every request. Where the session's main turns pass, re-pinning the router does not help: the refused body shows where this client anchored the suffix, and its billing line's cc_is_subagent and the x-claude-code-agent-id, x-claude-code-request-class and x-claude-code-agent-type headers, where the client sends them, tell a subagent's request apart` |
| `version_suffix`, resumed conversation | `the conversation was resumed, and the client's version suffix does not reproduce from the resume placeholder, the empty prompt or the user agent. Re-pin the router to this client version` |

The suffix check tries the same anchors for every request, each text block of the user messages ahead of the first
assistant message, the empty prompt and the version the user agent names, and the `version_suffix` message names them. A
custom agent of Claude Code 2.1.318, captured in print mode, anchors its suffix on the last text block of the first wire
user message, as the main turn does, so its suffix reproduces. A custom agent of a forked skill (Claude Code 2.1.319)
stamps its suffix over the empty prompt, which no text block of its first user message yields, so its request passes on
that anchor. Claude Code 2.1.341 sends a first prompt with a file mention as two user messages, the reminder of the Read
call and then the message with the prompt, and anchors its suffix on the prompt, so its suffix reproduces from a block
of the second message. The message also names the marks that tell a subagent's request apart from a moved client's:
`cc_is_subagent` on the billing line, the `x-claude-code-agent-id` header, and the hint headers
`x-claude-code-agent-type` and `x-claude-code-request-class` where the client sends them. The refused body shows where
the client anchored the suffix, so the operator captures it. With [body capture](statistics.md#body-capture) on for the
key or its pool, the ledger keeps the body of a request this check refuses, since the relay records the body before the
check runs. A capture holds the requests observed after it is asked for, so the operator turns it on before the refusal
recurs.

The refusal logs `a caller stamped a billing line this build cannot reproduce.` at warn level with the drift kind, the
user agent and the profile name, followed by `Re-pin the router to that client` for a hash drift and for a resumed
conversation's suffix, and by `Where the session's main turns pass, re-pinning the router does not help` for a suffix on
a conversation that was not resumed. The refusal also records itself as the request's one decision, of kind `client`
with the code `drift` and the check as its reason, so the request log names which check refused.

The warning also carries `resume`, `true` where the first user message is the client's resume placeholder, and the
suffix check's refusal of such a body names the resume in its message while it stays a real non-reproduction, since the
router reproduces a resumed conversation's stamp over the empty prompt.

The router fails closed because a stamp it cannot verify never travels under an account's credential, edited or not: a
wrong hash is indistinguishable from tampering, and the cost would fall on the account rather than on the request, which
is why neither relaying the body unedited under the client's stamp nor stripping the stamp is an answer. No setting
clears the refusal. The formula comes from the profile compiled into the build, `claude-code-2.1.352-linux-x64`, and
every reader takes it from there, so the cure is a build re-pinned to the client's version where the session's main
turns fail too ([Re-pinning the client build](operations.md#re-pinning-the-client-build)), and the refused body's
capture where they pass. The user agent's version itself is recorded for the ledger and never judged: every version is
relayed the same way.

## The boundary chains

The router reads two cumulative boundary-hash chains off every request body: a static chain over the tools array and the
system blocks, and a message chain with one boundary per entry of `messages`. Both are computed on the client's own
bytes as canonical JSON with every `cache_control` member removed at every level, so a marker that moves changes no
boundary, and the two chains start from different seeds so they never collide: an MCP server joining mid-session changes
every static boundary and leaves every message boundary equal. A message's text-only content array, its `content` or a
`tool_result` block's holding only text blocks with no member beyond `type`, `text` and `cache_control`, hashes as its
blocks up to the last one carrying `cache_control`, a single remaining block as its text, and every other array keeps
its shape. Neither chain gates the request. Both ride with the observation and the selection, so a warm pin's
continuation and a keepalive's guard read the same hashes: the session's pin compares its own hashes against a later
request's to tell a continuation from a restart, and the keepalive engine reads them as its guard ([The guard
field](keepalive.md#the-guard-field)).

## Auto mode behind the router

Claude Code in auto mode reviews each tool use before it runs. Behind the router, with or without
`_CLAUDE_CODE_ASSUME_FIRST_PARTY_BASE_URL` and in `-p` mode alike, the client asks the upstream to do that review on the
model's own turn: every session post carries a `safeguards` member near the end of its body (the machine's permission
rules with their literal text, the working and home directories, the trusted directories, the git state and the user
identity) and the `dangerous-tool-use-2026-09-03` beta, and the answer's `message_delta` carries one verdict per tool
use.

The router passes the member, the beta and the verdict through unchanged for each key, and the request log and the
drawer record the request as a server-side check, `server` ([Requests](console.md#requests)).

The client also sends classifier requests of its own, on its Sonnet default rather than the session's model, for a tool
input a PreToolUse hook rewrote, since the server's verdict is bound to the input the model wrote. Where such a request
carries the classifier marker (the `auxiliary` class with the beta `auto-mode-classifier-2026-07-16` the client sends
under the first-party assumption with experimental betas allowed), the router records it with the standing `client`
under Classifier and prices it at no share of a plan window on a subscription account where its committed attempt runs
on the account and incarnation its judged turn ended on, as the client's documentation says a Pro, Max or Team plan is
never charged for them, and at its model's price in the account's overage and on an API-key account
([Requests](console.md#requests), [Statistics](statistics.md#plan-meter)). One whose committed attempt runs off that
account and incarnation, or in a session with no turn to judge, is charged as any call, recorded with the standing
`client_off` and priced at its model's weight ([Clients](routing.md#clients)).

The client's own classifier runs in two stages: a stage-1 request that stops at `</block>` and answers `<block>no` or
`<block>yes`, and, after a `yes` or an unreadable answer, a stage-2 request with no stop sequence that reasons in
`<thinking>` before its `<block>` answer, with an optional `<reason>` and `<category>`. A stage-1 block followed by a
refused stage 2 stands as a block. On Sonnet 5 the first stage answers `<severity>N` under the stop sequence
`</severity>`, where Sonnet 5.5 answers the older `<block>` shape, so a first-stage call ends after a few output tokens
either way. Behind a plain base URL without the hint gate the classifier requests carry neither the beta nor the class
header, and the router refuses them for the missing header. Under the first-party assumption with experimental betas
allowed (`CLAUDE_CODE_DISABLE_EXPERIMENTAL_BETAS` unset) they carry `auto-mode-classifier-2026-07-16` and the
`auxiliary` request class on both stages, the pair the router reads as the marker. A call that carries the class without
the beta, as under the hint gate alone or under `CLAUDE_CODE_DISABLE_EXPERIMENTAL_BETAS=1`, is an ordinary auxiliary
request to the router and takes its model's share. The classifier bodies carry no `stream` and no `tools`, a
security-monitor system block, and `stop_sequences` at stage 1. They carry the session's own id like any request, on
the Sonnet default, and no agent header, so the router sends a marked call, best effort and without a pin, to the
account its judged turn ended on where it can, the session's turn that ended last ([Clients](routing.md#clients) names
the cases the read misses), because the upstream charges a classifier call that lands on another account than the turn
it judges.

The router never adds the member or the beta to a request that did not carry them, and never answers a verdict itself. A
body that carries the member twice is refused at admission, as a body that carries any top-level member twice is
([What the proxy accepts](client.md#what-the-proxy-accepts)).

## The per-turn effort form

On a model the client marks for it, Claude Code sends `per-turn-control-2026-07-01` on `anthropic-beta` and carries the
effort of each turn in a `role: "system"` entry appended to `messages`, beside the top-level `output_config.effort`. The
router relays both as sent and never rewrites one form into the other. It reads the newest such entry's level as the
request's effort, since the upstream applies the newest control entry over the top-level member, and judges the user's
turn on the last entry the user or the assistant wrote, so the control entry after the user's turn is the client's and
not a turn of its own. To the message chain the entry is one more entry of `messages`. Under the beta the lane's effort
part is `*`, since the upstream keeps the cache across a per-turn change, so an effort change under this form keeps the
session's cache lane. On a model the client sends no such entry for, the effort is part of the cache lane and a change
of it reads the session's prefix as cold ([Selection](routing.md#selection)).

## How a head is classified

Every upstream response head is classified before a byte reaches the client, by account kind. A streamed `200` is held
until its `message_start` or its first `error` event, at most 64 KiB and 30 seconds, so a rate-limit error delivered as
a `200` stream can still fail over without a byte having reached the client. A stream that has not reached its first
committing event by then is forwarded as it stands, because the client is waiting and a longer hold buys no better
verdict. Past the commit, the router's own reading of a stream, the copy the ledger and the other bus readers take their
phases and usage from, holds at most 512 KiB of one event while that event is still arriving. An event that outgrows
the bound before its end is skipped in that copy and the events after it are still read, while one that arrives whole
in one decoded piece is parsed whatever its size. The relay logs one warning at the end of a stream that had an event
skipped, and the client receives the whole stream either way, decoded where the upstream coded it. A stream the upstream
cuts, stalls or sends undecodable after the head, and one the account's cancel ends, for an account disconnected,
unpaired, deleted or re-created under its id, logs one warning with the account, the request id, the upstream request
id, the bytes the client received, the cut's code and the error's words, and lands in the ledger as a
`stream_interrupted` event the request's drawer shows. Every cooldown deadline carries a second of margin, so a request
sent at the reset is not refused by a clock a hair behind.

| Head | Verdict | What follows |
| --- | --- | --- |
| `400` `invalid_request_error` naming a field or a beta this leg injected, on a leg that has not stripped yet | `StripInjected` | One more try on the same account without the named items, each latched off for the account where the try's answer does not refuse it again |
| `404` `not_found_error` naming the model sent | `FailOver` | Another account, the model cooled on this one for `routing.model_rejection_seconds` under the window `model_rejection` |
| `429` whose message holds `required for long context` | `Commit` | The upstream's answer reaches the client and no account cools, since the refusal is about the prompt: it is past the standard context, and the account has no usage credits |
| A fast request rate limited, with the credits refused or no plan window rejected | `FailOver` | The fast lane cools apart from the account: refused credits until the overage reset the head names, else an hour (a spend cap until the month turns), and a rate limit until the fast bucket's reset, else `Retry-After`, else ten minutes |
| OAuth `429`, or a `200` whose first event is `rate_limit_error` | `FailOver` | Another account, this one or the model cooled until the rejected window's reset, else `Retry-After`, else `routing.cooldown_fallback_seconds` |
| API-key `429`, or a `200` whose first event is `rate_limit_error`, naming the spend limit | `FailOver` | Another account, this one cooled until 00:00 UTC on the first day of the next month, reason `spend_cap` |
| API-key `429`, or a `200` whose first event is `rate_limit_error` | `FailOver` | Another account, the model cooled from `Retry-After`, or the account for `routing.cooldown_fallback_seconds` without one |
| API-key `400` naming the credit balance | `FailOver` | Another account, this one marked `funding_required` |
| `401`, or `403` `authentication_error` | `Refresh` for OAuth, `FailOver` for an API key | OAuth: the token is refreshed and the request tried again on the same account. A `401` that came under an earlier sign-in of the account is not refreshed, and the request goes to another account. API key: another account, this one marked `reauth_required` |
| `403` `permission_error` | `FailOver` | Another account, the model cooled on this one for an hour, reason `permission` |
| Anything else (a `2xx`, any other `4xx` or `5xx`) | `Commit` | The upstream's answer reaches the client, decoded where the upstream coded it |

The cooldown tables, the windows and the reasons are on [Cooldowns and failover](routing.md#cooldowns-and-failover).
The rate-limit families the router reads off a head are `anthropic-ratelimit-unified-*`, `anthropic-ratelimit-*` and
`anthropic-fast-*`. A connection that fails before the whole request was written is retried once on a fresh connection,
after about a second when no connection could be opened and at once when a reused connection died, and one that may
have reached the upstream is never sent again: an upstream that read the request and closed without answering is
indistinguishable from one that never saw it, and sending it again could bill it twice.

## The edits toward the client

The response head the client receives drops `anthropic-organization-id`, `connection`, `content-length`, `keep-alive`,
`proxy-authenticate`, `proxy-authorization`, `set-cookie`, `te`, `trailer`, `transfer-encoding` and `upgrade`: the
connection and framing headers describe the upstream hop, and the framing does not match the body the client is sent,
while the upstream's own identity and cookies name the account behind the key, never the key holder. It hides the
`anthropic-ratelimit-` and `anthropic-fast-` families on every answer that is not a `429` or a `200` whose first event
is a `rate_limit_error`, so an organization's standing never reads as the key holder's own, and a rate limit keeps them
so the client's continue arms on the reset the upstream named. The router decodes every coded body (gzip, deflate,
brotli and zstd), forwards it as identity and drops `content-encoding`, whatever the client's `Accept-Encoding`, and
answers any other coding with a `502` `upstream_undecodable` before any byte reaches the client. Everything else in the
head reaches the client as the upstream wrote it. The answer's body reaches the client as the upstream wrote it too, the
`input_transformations` member with it, which the router reads for its ledger and to settle a pair's binding, and never
edits. A refusal the router answers itself is in Anthropic's error shape with the header `x-phoebis-error-code` naming
the code ([refusal codes](client.md#refusal-codes)).

## Headers and transport

Request headers travel as the client sent them, in the client's own order and spelling: the router records the head off
the wire before its HTTP parser reads it, since the parser keeps no spelling a server can read back. The router drops
the hop-by-hop and forwarding headers, puts the account's credential where the client put the key, and edits
`anthropic-beta` as [The betas](#the-betas) lists. It owns `Host` and `Content-Length`, and adds nothing for a header
the client left out beyond what [The header edits](#the-header-edits) lists: the credential slot a request without one
gets, a `content-encoding` line when the body leaves gzip and the client sent none, the restored
`x-claude-1p-request-class` and `x-client-request-id`, and an `anthropic-beta` line for a beta it injects, so any Claude
Code version relays on its own shape rather than a guessed one. A client's `Expect: 100-continue` is dropped: the router
writes the body right behind the head, so the upstream would otherwise wait for a continue the router never sends.

The proxy listener speaks HTTP/1.1 and no HTTP/2. An HTTP/2 client's head would reach the router through its HTTP
library's own map, in that library's own spelling, which is the silently different outbound shape the pass-through
exists to prevent, so the connection is refused instead.

## What the router sends on its own

The polls, the fetches and the probes leave the router with no client behind them, and a use of a limit reset leaves on
the operator's click alone. A poll and a fetch have no switch, and the credential refresh that a poll or a fetch draws
ahead of the token's expiry has none either. A probe has the pool's.

**The usage poll.** Every 300 seconds the router reads the usage endpoint of every OAuth account that holds a
credential, a paused account included, because a paused account's quota is still the operator's to watch. The call
carries `anthropic-beta: oauth-2025-04-20`. The interval is often enough that a routing decision lags use of the account
outside the router by about that long, longer while the endpoint rate-limits the poll, and rare enough that the poll
alone never reaches the endpoint's per-account limit. No key or field turns the poll off.

**The profile.** On every third poll of an account, a quarter hour apart, the router reads the account's profile again.
The reads are that far apart because the profile endpoint shares the usage endpoint's per-account limit and a profile
429 pauses the account's usage poll for up to fifteen minutes. The profile read rides on the poll and has no switch of
its own. A reading that shows a plan window started again out of turn, as a plan change or a used limit reset starts it,
brings the read forward. The router reads the profile at that reading, at most once per account in a poll interval, and
a weekly window's fall asks again at each poll until a read answers or half an hour has passed. A read that answers
counts the next third poll from it. Where the router could not reload after a read that changed the stored plan, the
next profile read asks for the reload again.

**The limit resets.** The router reads the usage endpoint a second time per account for the account's one-time limit
resets, with the query Claude Code sends for them. The read leaves in the poll's own slot, after the usage reading: once
an hour, in the slot whose reading shows another set of windows at their limit than the last read of the resets saw
while the account holds a reset, and in the slot after the upstream refused a use. A confirmed pairing's first reading
takes the resets too, behind its usage, and the account's slot counts that reading as its first poll where it draws the
slot after the reading lands. The console's "Use reset", Refresh and "Refresh all" read them too, and so does a use
whose outcome stayed open, once more where the account's row holds no read of them from after the use's answer arrived
or its request failed. A read whose answer could not be stored leaves again in the account's next slot, and so does the
read after an open outcome where it failed. The read counts against the usage endpoint's per-account limit and waits out
its hold, and a slot that reads the profile sends none, so a slot sends two requests at most against that limit. An
account under a plan-ended pause is sent none, and the startup fetch reads none. No key or field turns the read off:
`usage.limit_reset_warning_days` sets the warning alone ([Quota samples](statistics.md#quota-samples)).

**The use of a limit reset.** The router uses a reset on the operator's word alone: a click on "Use reset" on a Quota
card, confirmed in its dialog ([Quota](console.md#quota)), sends one `POST` to the usage endpoint's host, the call
Claude Code sends for a reset, with the usage read's head. The router sends it once and never sends it again by itself.
The usage reads' hold does not stop it, and its answer arms no hold and moves the account to no re-pair, whatever its
status. After it the router reads the account's usage at once, under the usage reads' hold, and once more where that
reading was taken before the use's answer arrived or its request failed, unless the upstream refused the use or the
account's plan ended while the use was out ([Quota samples](statistics.md#quota-samples)). No setting and no schedule
uses a reset.

**The catalog fetch.** The router reads each enabled account's model listing with `GET /v1/models?limit=1000`, under the
agent of the one Claude Code release that the profile records, every `routing.catalog_refresh_seconds` (default 21600,
60 to 604800, the bootstrap file refused at start with
`routing.catalog_refresh_seconds must be between 60 and 604800, not {value}`), on demand when the account has none, and
holds a failed read for sixty seconds before the account is read again ([routing](installation.md#routing)). No switch:
the key sets the interval alone.

**The startup fetch.** Before the proxy listener accepts a connection, the router fetches every enabled account's
catalog and samples every polled account's usage, each bounded by `routing.startup_fetch_seconds` (default 30, 1 to 60,
the bootstrap file refused at start with `routing.startup_fetch_seconds must be between 1 and 60, not {value}`), so the
first request finds the dated ids and the samples in place. The ports are bound ahead of the fetch, so a connection made
during it waits for the listener. What is still running at the bound finishes in the background, and the scheduled
poll's first slots lie one interval from there. The key bounds the wait and nothing turns the fetch off.

**The keepalive probes.** Under the pool's `keepalive.enabled` the router replays a kept request through the same
handler as the client's own, as a probe, to keep its prompt cache warm ([Turning it on](keepalive.md#turning-it-on)). A
probe costs a cache read ([How a probe works](keepalive.md#how-a-probe-works)) and is the one request of this list with
a switch.

## The companion protocol

The companion mod reports to one route, `POST /v0/companion/events` on the proxy listener, with `Authorization: Bearer
<router key>`, `Content-Type: application/json` and a JSON body of at most 16 KiB. The key is resolved exactly as
`/v1/messages` resolves it, with the generation it was created under, so a key id created again reaches none of the
previous holder's sessions. Every body carries five fields, `protocol` (the integer `1`), `event`, `session_id`,
`instance_id` and `sequence`, then the fields of its event, and a field an event does not take is refused rather than
ignored, so a report the mod got wrong never reads as one it got right. `sequence` rises with every report of a session:
the mod sends the clock in epoch milliseconds, or one more than the previous report's when that is higher, so a session
the mod registers again after a reload or a return to an earlier id never falls behind the sequence the router took
last. An agent's reports carry `request_generation` once the router has named a generation for that agent. The
generation of an agent's reports moves when the agent is released, when a released agent restarts, when a report sets
the state `unknown` and when the session ends, and at no request. Main's agent id is `main`.

| Event | Fields | What the router does |
| --- | --- | --- |
| `session_start` | `cache_warming` (whether the session's own option holds the cache warming on), `reported_facts`, and `previous_instance_id` when it takes over from another instance | Registers the session under the key, or takes it back after a lapse or an end, and answers with the agents it holds |
| `heartbeat` | none | Renews the lease, the one event besides a `session_start` that does |
| `agent_start` | `agent_id`, and `request_generation` when known | Starts the agent `busy`, or restarts a released one under the generation the start names |
| `activity` | `agent_id`, `kind` (`prompt` or `presence`), and `request_generation` when known | A prompt sets the agent `busy` and resets its idle clock. A presence moves the idle clock alone |
| `state` | `agent_id`, `state`, `request_generation` when known, and the park fields of a `parked` state | Moves the agent to the state |
| `session_facts` | `branch`, `cwd`, `project`, `repository`, `repository_root` and `title`, each optional | Replaces the session's reported facts with the set |
| `agent_facts` | `agent_id`, `request_generation` when known, and `agent_type`, `description` and `name`, each optional | Replaces the agent's reported facts with the set |
| `session_end` | none | Releases every agent of the session and ends it |

`session_facts` and `agent_facts` each state the whole set, so a field the report leaves out or sends as null clears
that fact, and neither renews the lease or counts as activity. The router cleans each value before it keeps it: each run
of line breaks and tabs folds to one space, each other control and format character goes, white space at both ends goes,
and a value left empty is absent. A `description`, a `name` or a `title` over 256 bytes is cut to its longest prefix of
whole characters, an `agent_type` or a `branch` over 256 bytes is left out, and so is a `cwd`, a `project`, a
`repository_root` or a reduced `repository` over 1,024 bytes. The `repository` is kept as `host/path` with the ASCII
letters of the host in lower case, without the scheme, the user information, the port, the query, the fragment, one
trailing `.git` and each trailing slash, and a value already in the form `host/path` is kept as it is given. A `file`
URL, a local path, a remote with an `@` behind its host part and each other remote the rule cannot read are left out. A
registration names the kinds of facts that its instance reports in `reported_facts`, a list of the words `agents` (each
agent's description, name and type), `project` (the session's branch, project, repository, repository root and working
directory) and `title`. An empty list says that the instance reports none. When the router accepts the registration, it
drops each stored kind of the session that the list leaves out. The facts are display values of the console's Sessions
view, and the router never refuses a report over a fact's content.

The router accepts five states. `busy` is an agent at work. `idle` is an agent between requests: a prompt that sent no
request, such as a local command, lets the idle window go on, and a park that ended restarts it. `parked` is an agent
waiting on a background command, a subagent or a scheduled wakeup, and carries `park_kind` (`background`, `scheduled` or
`both`), `wake_at`, the earliest scheduled wakeup, required under `scheduled` and `both` and refused under `background`,
and `deadline`, the latest deadline across the background commands the park waits on, taken under `background` and
`both` and refused under `scheduled`. `released` ends the agent's run and discards its recipe, and a released main ends
its session's idle window. `unknown` discards the recipe too, under its own reason. The mod sends the first four. The
lease a `session_start` or a `heartbeat` renews runs 90 seconds, and the pool's idle limits take over when it lapses.

A `200` carries an acknowledgment with `session_id`, `instance_id`, `sequence`, `lease_expires_ms` and
`request_generation`: for an agent event the named agent's generation beside its `agent_id`, and for a session-level
event, a `session_start`, a `heartbeat`, a `session_facts` or a `session_end`, main's generation, which the mod adopts
for main. The acknowledgment of a `session_start` adds `agents`, a list of `{agent_id, request_generation, state}` for
every agent the router holds for the session, main included. A parked agent's entry carries what the router still holds
of its park: `park_kind`, `wake_at` and `deadline`, each where the router has it. The mod adopts every generation the
answer names and reconciles that list with its own agents. An agent only the router holds is adopted when the client's
own agent list reads it live, and released otherwise. A live row that reads `idle` is adopted at rest: the mod parks the
agent under `background` on the subagents it started that are adopted with it, and releases it where it has none or
where each of them is released as well. Each other live row is adopted as busy. Without the client's list the router's
entry stays as it is. An agent the mod released in this session, which the client has not spawned or given a turn since,
is not adopted again whatever the list reads, since that release ends the run the router holds, and the mod sends the
release once more when none is still queued, so a router restored from a save older than the release learns of it. A
state the router holds wrongly is sent again. An agent only the mod holds is announced with `agent_start` and its state.
An entry the router holds as `released` is skipped both ways, so a subagent the mod holds as parked stays released on
the router until its next report starts it again with `agent_start`, which registers it anew where the record left one
pool cache TTL after the release ([The five states](keepalive.md#the-five-states)). When a later answer omits an entry
the router named `released` for a subagent the mod still holds, the subagent stays unannounced until its next report, so
the record's departure frees its slot. If the mod releases it before then, it sends no report, since the router released
it already. An `agent_released` answer marks the subagent as released by the router where no report for it waits, so the
mod does not send that release again, and the agent's next report starts it with `agent_start`. An agent the
acknowledgment names while the mod's release of it still waits in the queue stays unannounced, so the agent's next run
starts it again with `agent_start`.

Each acknowledgment also carries `action_sequence`, the number of the newest action that the router keeps for the
session, which is that action's `seq` on [the session route](#the-session-route), and `0` for a session that holds no
action. Each answer to a report thus tells the mod whether the route holds an action that it has not read.

A refusal takes one of two shapes. A missing, malformed, ambiguous or refused key is answered the relay's way, the same
`401` in Anthropic's error shape that `/v1/messages` answers, with `x-phoebis-error-code` naming an `auth_*` code
([refusal codes](client.md#refusal-codes)), so a mod pointed at the wrong port sees the answer the client would, and
never a `403`. A `session_start` under a key that was created again since the mod read its secret is refused by the key
check with the same `401`, and the session of the key's present holder stays as it is. A start whose key is created
again after the start passed the key check gets that `401` too where the router holds the session under the key's later
generation. Where the router holds no such entry, the start is registered as any other start, and the first tick that
reads the key's deletion or its later generation ends its session. Every other refusal is the route's own JSON,
`{"code": "<code>"}`, without the `x-phoebis-error-code` header, under `Cache-Control: no-store`, which every answer of
the route carries. An `instance_conflict` adds `instance_id` when the instance that holds the session has ended or gone
silent, so the mod can take it over, and `stale_request_generation` and `agent_released` add the agent's current
`request_generation`, so the mod adopts it without a registration. The eighteen codes, by status:

| Code | Status | When |
| --- | --- | --- |
| `invalid_event` | 400 | The body is not typed `application/json`, is not this protocol's JSON, names no `protocol`, names one that is no unsigned integer or names a member twice, carries a field its event does not take (such as a `title` on a `heartbeat`, whatever its value) or lacks one it requires, names a kind in `reported_facts` that is none of the three, carries a park field on a state other than `parked`, reports `parked` without `park_kind` or, outside `background`, without `wake_at`, or carries a `wake_at` on a `background` park or a `deadline` on a `scheduled` park |
| `invalid_identity` | 400 | `session_id`, `instance_id`, `agent_id` or `previous_instance_id` is not a valid id, or `sequence` is 0. An `agent_id` may also hold an `@`, since a teammate of an agent team names itself `<name>@<team>` |
| `invalid_state` | 400 | `kind` is neither `prompt` nor `presence`, `state` is none of the five, or `park_kind` is none of the three |
| `unknown_event` | 400 | `event` is none of the eight |
| `unsupported_protocol` | 400 | `protocol` is an unsigned integer other than `1` |
| `agent_exists` | 409 | An `agent_start` for an agent the router holds that is not released under the generation the start names |
| `agent_released` | 409 | An `activity`, an `agent_facts` or a `state` for an agent the router holds as released |
| `instance_conflict` | 409 | A `session_start` for a session another instance holds, without the holder's id as `previous_instance_id` |
| `instance_ended` | 409 | A report for a session that ended or whose lease lapsed, which only a `session_start` takes back |
| `stale_request_generation` | 409 | An `activity`, an `agent_facts` or a `state` whose `request_generation` is not the agent's current one, which moves at a release, at the restart of a released agent, at an `unknown` state and at the session's end |
| `stale_sequence` | 409 | A `sequence` at or below the session's last |
| `unknown_agent` | 409 | An `activity`, an `agent_facts` or a `state` for an agent the session does not hold |
| `unknown_instance` | 409 | A report for a session the router does not hold under this key and its generation, or from an instance other than the holder |
| `unknown_previous_instance` | 409 | A `session_start` naming a `previous_instance_id` for a session the router does not hold |
| `event_too_large` | 413 | The body exceeds 16 KiB |
| `agent_limit` | 429 | The engine's agent cap is reached, on an `agent_start` or on a `session_start` that would add main, or the key holds as many agents in sessions that have taken no slot as that cap allows |
| `session_limit` | 429 | On a `session_start`: the engine's session cap is reached, counting the sessions that hold a slot, or the key holds as many sessions with no slot as that cap allows and none of them has ended |
| `quiesced` | 503 | The engine is closing, so a late report is counted and not applied |

The mod sends one request at a time. Reports queue in order, and the next goes out when the answer to the one in flight
lands. A heartbeat and each other lifecycle report that may go out, which is each report but a `session_facts` or an
`agent_facts`, go ahead of a facts report that waits, wherever the two stand in the queue. No hook waits for a request,
so a stalled router never holds up a tool call or a prompt. A request with no answer within 10 seconds counts as a
transport failure, and an answer that arrives later changes nothing. A report that repeats what the queue already holds
collapses into it: the queue keeps one activity per agent (a prompt over a presence), one heartbeat, the newest
`session_facts`, and the newest state and the newest `agent_facts` per agent. The answer to a `session_start` or a
`heartbeat` arms the next heartbeat at a third of the remaining lease, between 1 and 25 seconds. No other answer moves
it, and no heartbeat goes out before a registration has been acknowledged. What each answer makes the mod do:

- A `2xx`: the report is done and the backoff starts over.
- A transport failure, a `403`, a `429` with no code of the table above, a `5xx`, a `session_limit`, or an `agent_limit`
  on a `session_start`: the report goes back to the head of the queue and the whole queue is retried after 1, 2, 4, 8
  and 16 seconds, then every 30 seconds. A facts report that fails this way waits along the same steps under a backoff
  of its own and holds no other report.
- An `agent_limit` on an `agent_start`: the start goes back and that agent's reports wait behind it, retried along the
  same backoff under the agent's own retry time, while the heartbeats and the other agents' reports go on.
- A `401`: the mod empties its queue and reports nothing more until a later start's check no longer refuses the key
  ([The start check](../companion/start-check.md)), and the allowance tool stays unconfigured until such a start. A
  `403` has no such effect. The router answers none on this route, so it comes from a front ahead of the router, and it
  counts as a failed send while the allowance tool goes on reading. The mod's releases up to 0.2.4 empty the queue on a
  `403` too and report nothing more until such a start.
- `agent_exists`: the mod drops the report, counts the agent as announced and registers again.
- `agent_released` with a generation: the mod drops the report and adopts the generation, and the agent's next report
  starts it again with `agent_start`. Without a generation the mod drops the report and registers again.
- `instance_conflict` naming the holding instance: the mod retries the registration with `previous_instance_id`, and
  again with each newly named holder. One that names no instance keeps the session: the start goes back to the head of
  the queue and is retried along the same backoff until the router names the holder.
- `instance_ended`, `stale_sequence` and `unknown_instance`: the report goes back behind one `session_start` with the
  same instance. A registration refused again with the same code waits along the same backoff before it goes out
  again, rather than going out at once round after round.
- `stale_request_generation` with a generation: the mod adopts it and sends the report once more, and drops it on a
  second refusal. Without a generation the mod drops the report and registers again.
- `unknown_agent`: the report goes back with an `agent_start` right before it. An `agent_facts` is dropped in place of
  that, so a facts report never registers an agent.
- `unknown_previous_instance`: the mod registers again without `previous_instance_id`.
- Any other answer, such as a `400` or a `413`: a `session_start` that the router refuses with a code of the table above
  under another status than `409` goes back to the head of the queue under the backoff of 1 to 30 seconds, and the other
  lifecycle reports wait behind it. The mod's releases up to 0.2.6 drop such a `session_start`, and as their next report
  then meets `unknown_instance`, they register again at once, round after round. The mod drops each other report that is
  refused with a code of the table, since the router never takes it. An answer with no code, or with one that the table
  lacks, such as a front's `not_found` or `conflict`, comes from a front in the router's place. A `session_start` or a
  `heartbeat` answered that way counts as a failed send and goes back under the same backoff, since the session would
  otherwise lose its registration or its lease, and each other report is dropped. The mod's releases up to 0.2.4 drop a
  `session_start` and a `heartbeat` on such an answer too.

At the end of a session the mod sends one `session_end` at once, ahead of the queue and past a request in flight, and
drops what is still queued. Every `session.end` hook shares one short budget, so the end is a single request that is
never retried. The router's lease covers whatever it misses, a crash or a killed process included.

The protocol grows without a new number. A reader of an acknowledgment, or of the body of one of [the companion
routes](#the-companion-routes), passes over a member that it does not know, so the router can add a member to either
under `protocol` `1`. The router keeps refusing a report that carries a member it does not know, with `invalid_event`.
The number rises only when a member leaves or changes its meaning.

## The companion routes

The companion mod reads two routes beside the events route, each with `GET` on the proxy listener and with
`Authorization: Bearer <router key>`. The allowance route answers the key's pool and the asking session's pins, and the
session route answers one pin of the asking session with its cache, its runways and the router's actions on it. Both
resolve the key exactly as `/v1/messages` and the events route resolve it, with the generation it was created under, and
both take the key's `allowance` permission ([The key's permissions](companion-mod.md#the-keys-permissions)).

### The allowance route

The allowance route is `GET /v0/companion/allowance?session_id=<id>`. `session_id` is the route's one query parameter,
the session's id as the client's session header carries it, taken as sent and never percent-decoded, and it has to be a
valid id. The answer is the key's pool as the router reads it at that instant, each active account under a pseudonym and
the asking session's pins, as JSON under `Cache-Control: no-store`, which every answer of the route carries. The route
writes no ledger row and counts in no request figure, so a read shows in no statistic and no view. The mod reads it once
at session start and then at the model's call, from a cache of ten seconds ([The allowance
tool](../companion/allowance-tool.md)), and the router holds no limiter of its own on the route.

A refusal takes the two shapes of the events route. A missing, malformed, ambiguous or refused key is answered the
relay's way, the same `401` in Anthropic's error shape that `/v1/messages` answers, with `x-phoebis-error-code` naming
an `auth_*` code ([refusal codes](client.md#refusal-codes)). Every other refusal is the route's own JSON,
`{"code": "<code>"}`, without the `x-phoebis-error-code` header. The checks run in the table's order, so a `400` says
the key was accepted and a `403` that the session id was too:

| Code | Status | When |
| --- | --- | --- |
| `invalid_identity` | 400 | `session_id` is missing or is not a valid id |
| `companion_not_permitted` | 403 | The key's permission set lacks `allowance` ([Keys](routing.md#keys)) |
| `router_unavailable` | 503 | The router is not ready: it holds no pool for the key yet, its loop has stopped answering, or the registry changed under the read three times in a row |

The body carries `protocol`, the integer `1`, which the mod checks before it reads any other field, `now`, the instant
of the read, and the three objects below. Every instant in the body is RFC 3339 at UTC, every share runs from 0 to 1 of
its window, and every figure is the one the router computes for the shedding round and the console's pool view, read at
one instant.

`pool` describes the key's pool:

| Field | Value |
| --- | --- |
| `pinning` | The pool's affinity mode, `always` or `when_cached`, or `off` when the pool's affinity TTL is zero, which keeps no pin past its request |
| `strategy` | `pace`, `priority` or `round_robin` ([Pools](routing.md#pools)) |

`accounts` holds one entry per active member of the pool, ordered by pseudonym. Active means the account is enabled, its
state is `ready`, so a `disconnected`, `funding_required`, `reauth_required` or `unpaired` account is out ([Account
states](pairing.md#account-states)), and its plan has not ended. A cooling account, one held on a budget and one in
overage stay in, with the hold as their obstacle. Each entry:

| Field | Value |
| --- | --- |
| `id` | The account's pseudonym |
| `funding` | `plan`, `usage_based` or `api_key` |
| `tier` | The rate-limit tier the router prices the account under, `null` where it has none |
| `obstacle` | A hold on the whole account, what the selector holds against it for a request on no model in particular: `budget`, `budget_unknown`, `cooldown`, `overage` or `spent`, the last for a usage-based seat at its spend cap. `null` means no such hold, and each window's `fit` says whether new work lands on it |
| `slow_down` | `null` without an entry in force, else `factor`, the target, `speed`, the realized speed the holds reached, and `since`, when the span the factor reads under 1 for began, or `null` outside a span ([Slow-down](routing.md#slow-down)) |
| `fable_line` | The share of the 7-day window that the account keeps for Fable on a pool whose `protect_fable_allowance` is `steer` or `refuse`: the cost model's week factor for the Fable week times the Fable week left ([The ceiling line and the Fable line](routing.md#the-ceiling-line-and-the-fable-line)). The account stands at the Fable line while its 7-day room, 1 less the 7-day window's prediction, reads under it. `null` on a pool at `off`, for an API-key account and a usage-based seat, for an account with no Fable reading and under a cost model with no week factor for the Fable week |
| `windows` | A map from the window id (`five_hour`, `seven_day`, a model's own week) to the window's figures, one entry per plan window the account has a reading of, empty for an account with no plan window |
| `spend` | One row per spend budget the ledger has reported for the member, empty without one ([Pools](routing.md#pools)) |

Each window:

| Field | Value |
| --- | --- |
| `utilization` | The share of the window used now |
| `horizon_at` | The window's reset, or the account's subscription end when that comes first, the instant the quota left is lost, and `null` with neither |
| `burn_per_hour` | The share the account's sessions burn an hour on the window |
| `demand_per_hour` | The share they would burn an hour with no slow-down holding them |
| `projected_at_horizon` | The predicted share at the earlier of `horizon_at` and five hours from now |
| `ceiling` | The share of the window the router fills an account to: the pool's `five_hour_ceiling` on `five_hour` and its `weekly_ceiling` on the 7-day window and each model week ([Pools](routing.md#pools)) |
| `fit` | The fit a fresh placement reads on the window, for a request that prices no rewrite ([Selection](routing.md#selection)): `fits`, a fresh session at the pool's usual burn stays under the window's `ceiling` until the earlier of `horizon_at` and five hours from now. `rewrite_only`, a request still lands under the `ceiling`, and the usual burn after it reaches the `ceiling` before the earlier of `horizon_at` and five hours from now. `least_bad`, the window stands at or over its `ceiling`. `ending`, the window has allowance left and its account is inside its wind-down ([Subscription end](routing.md#subscription-end)). `fable_reserved`, on `seven_day` alone, the account stands at the Fable line, so it takes no new work of a model with no week of its own, except under `steer` where no other account is open to that work ([The ceiling line and the Fable line](routing.md#the-ceiling-line-and-the-fable-line)). `at_ceiling`, a weekly window stands at the ceiling line, its share at or over a `ceiling` under 1.0, so the account takes no new work that draws the window, and the pool refuses such work where no other account can take it. `spent`, the share stands at 1.0 or more, whatever the account's end, so the window holds no allowance until `horizon_at` |
| `runway_minutes` | The whole minutes until the share reaches the window's `ceiling` at the account's burn, with the band's hours weighed as the projection weighs them ([The windows the router works from](routing.md#the-windows-the-router-works-from)): `0` at or above it, and `null` where nothing burns or where the window resets or the account's subscription ends before it is reached |

A window's `fit` prices no rewrite, so a session with a large first prompt can land one word worse than the window
reads. A model week's `fit` holds for the models that draw that week alone, and `fable_reserved` on `seven_day` for the
models other than Fable alone. An account that a selection closed at a line reads the line's word while its reading
stays within two points under the line.

Each spend row:

| Field | Value |
| --- | --- |
| `period` | `day` or `month`, the period the budget resets over |
| `spent_usd` | The dollars spent in the period so far |
| `budget_usd` | The budget |
| `period_end` | When the period ends |

`pins` holds one entry per pin of the asking session under the key and its generation, ordered by agent, then model:

| Field | Value |
| --- | --- |
| `agent` | `main` or the subagent's id |
| `model` | The model the pin is for |
| `account` | The pseudonym of the account the pin names |
| `placed_at` | When the pin was placed |
| `last_used_at` | When a request last used it |
| `warm` | Whether the pin's cache entry is alive at `now`, by the selector's own reading |
| `warm_until` | The first instant `warm` reads false: the last refresh, or the last use for a pin only auxiliary requests have used since its placement, plus the cache TTL |
| `runway_minutes` | `0` where the router would move the pin off its account or refuse its next request at a line ([The ceiling line and the Fable line](routing.md#the-ceiling-line-and-the-fable-line)). Otherwise the whole minutes until the account's projection reaches the ceiling of the window that binds among those the pin's model draws, each window's runway read by the rule of a window's `runway_minutes` with the account's subscription end counted only while it lies ahead, and `null` where no window bounds it. A pin that the router renews in place at a line keeps that runway, as at a steering line where no open account can take its session or a bind of the class `hold` keeps it, and with `migrate_when_spent` off |
| `binding_window` | The window the runway reads, the line's window where the runway is `0` at a line, and `null` unless the runway is bounded |
| `slow_down` | `null` without an entry in force on the account, else `factor` and `speed` |
| `bind` | What keeps the pin's session on its account and the request that started it, as [the bind object](#the-bind-object), and `null` for a pin that nothing binds |

A pin's own burn is inside its account's `burn_per_hour`, so the pin carries none.

The pseudonym is eight lowercase hexadecimal characters, the head of a keyed digest of the account's id under a key the
router derives from the registry's storage key with a label of its own. It is the same across sessions and restarts on
one installation, differs between two installations, and reverses to nothing. The console shows it as the account's
Companion id ([Accounts](console.md#accounts)), and the admin API's account resource carries it as `companion_id`. No
label, email, account id, key id or notes field appears anywhere in the body.

The route's answer on the test rig, for a pool of one API-key account with a daily budget and one idle plan account the
session's main agent is pinned to, at the default `protect_fable_allowance` of `off`:

```json
{
  "protocol": 1,
  "now": "1970-01-01T00:16:40Z",
  "pool": { "pinning": "always", "strategy": "priority" },
  "accounts": [
    {
      "id": "aaaaaaaa", "funding": "api_key", "tier": null, "obstacle": null, "slow_down": null, "fable_line": null,
      "windows": {},
      "spend": [{ "period": "day", "spent_usd": 2.5, "budget_usd": 10.0, "period_end": "1970-01-02T00:00:00Z" }]
    },
    {
      "id": "bbbbbbbb", "funding": "plan", "tier": "default_claude_max_20x", "obstacle": null, "slow_down": null,
      "fable_line": null,
      "windows": {
        "five_hour": { "utilization": 0.25, "horizon_at": "1970-01-01T02:16:40Z", "burn_per_hour": 0.0,
                       "demand_per_hour": 0.0, "projected_at_horizon": 0.25, "ceiling": 0.95, "fit": "fits",
                       "runway_minutes": null },
        "seven_day": { "utilization": 0.4, "horizon_at": "1970-01-04T00:16:40Z", "burn_per_hour": 0.0,
                       "demand_per_hour": 0.0, "projected_at_horizon": 0.4, "ceiling": 1.0, "fit": "fits",
                       "runway_minutes": null }
      },
      "spend": []
    }
  ],
  "pins": [
    {
      "agent": "main", "model": "claude-sonnet-4-5", "account": "bbbbbbbb",
      "placed_at": "1970-01-01T00:16:40Z", "last_used_at": "1970-01-01T00:16:40Z",
      "warm": true, "warm_until": "1970-01-01T00:21:40Z",
      "runway_minutes": null, "binding_window": null, "slow_down": null, "bind": null
    }
  ]
}
```

### The bind object

A pin's `bind` on the allowance route and the `bind` of the session route are one object. It says what keeps the pin's
session on its account and which request started that ([Selection](routing.md#selection)). A bind starts at a
conversation request of the pin whose body is not portable, where a conversation request is each request but a token
count, a keepalive probe and an auxiliary request.

| Field | Value |
| --- | --- |
| `class` | `hold` or `release`. `release` where the request's references to account state are all web search results or advisor results: another account refuses that request once, and the client then drops what bound it. `hold` where the request holds any other reference: it fails on another account, so the pin stays |
| `cause` | What decided the class in the request that started the bind: `container` for the request's top-level `container`, `file` for a block that names a `file_id`, `tool_result` for a server tool's result block and `web_search` for a web search result block. `null` for a bind that the release 0.1.0 or 0.2.0 stored |
| `block_type` | The `type` of the deciding block, or `other` where that `type` is no word of 1 to 64 bytes of ASCII letters, digits, `-`, `.`, `/`, `:` and `_`. `null` for `container`, for a block that names a `file_id` and holds no `type`, and with a null `cause` |
| `message_index` | The index in `messages` of the message that holds the deciding block. `null` for `container` and with a null `cause` |
| `since` | When the relay received the request that started the bind. `null` with a null `cause` |
| `request_id` | The router's id of that request, as the console's request drawer shows it. `null` with a null `cause` |

A top-level `container` decides ahead of each block. Among the blocks the first one of the stronger class decides, in
the order of the messages and of their blocks, and `hold` is the stronger. An advisor result block
(`advisor_tool_result`) gives the class `release` as a web search result block does, and the cause has no word of its
own for it: a bind that such a block decides answers the class `release`, the cause `tool_result` and the block type
`advisor_tool_result`.

The members name what started the bind. While each next conversation request of the pin states the same class, the bind
keeps them, whichever member or block decides the class in those requests. A conversation request of the other class
starts a bind of its own, and a portable one ends the bind.

The releases 0.1.0 and 0.2.0 stored the fact of a bind and no cause. A bind that one of them stored answers the class
`hold` and `null` for the five other members, until the pin's next conversation request that is not portable gives it a
start.

The admin API's `GET /admin/sessions` answers the same object on a session's row and on each of its pin lines, with
`since` in Unix milliseconds, as the admin API answers each instant ([API reference](api-reference.md)).

### The session route

The session route is `GET /v0/companion/session?session_id=<id>&after=<seq>`. It answers the asking session's display
pin, the one pin that the companion mod's session line follows, with its cache, its runways and its bind, and the
actions that the router recorded for the session. It follows the allowance route's rules: the same resolution of the
key, the same `allowance` permission, JSON under `Cache-Control: no-store` on every answer, no ledger row, no count in a
request figure and no limiter of the router's own. `session_id` leads the query and is read as the allowance route reads
it. `after` is optional and stands behind it: the cursor, a non-negative integer, which is the `seq` of the newest
action that the reader holds. The answer lists the actions whose `seq` is above `after`, oldest first, and no action
without `after`, so a reader that just started takes the pin's facts and none of the session's earlier actions.

A refusal takes the allowance route's two shapes, with one code more. The checks run in the table's order:

| Code | Status | When |
| --- | --- | --- |
| `invalid_identity` | 400 | `session_id` is missing, does not lead the query or is not a valid id |
| `invalid_cursor` | 400 | `after` is not a non-negative integer, or the query holds anything else behind `session_id` |
| `companion_not_permitted` | 403 | The key's permission set lacks `allowance` ([Keys](routing.md#keys)) |
| `router_unavailable` | 503 | The router is not ready: its loop has stopped answering, or the registry changed under the read three times in a row |

The route refuses no session id for being unknown. A session whose main agent holds no display pin answers `200` with
`pin`, `cache`, `runway`, `bind` and `last_request` `null`, and so does a session id that the router holds nothing of,
with `action_sequence` `0` and no action.

The body carries `protocol` and `now` as the allowance route's body does, and its instants, its shares and its
pseudonyms have the forms of that body. A runway is a count of whole minutes, floored, where `0` means none and `null`
means unbounded, as `runway_minutes` reads on the allowance route.

| Field | Value |
| --- | --- |
| `protocol` | The integer `1` |
| `now` | The instant of the read |
| `action_sequence` | The `seq` of the session's newest action, the number that an acknowledgment of the events route carries at that instant, and `0` where the session holds no action |
| `pin` | The display pin, `null` where the session has none |
| `cache` | The pin's cache entry and the keepalive's plan for it, `null` with a null `pin` |
| `runway` | The pin's runway on its own account and after a move to each other account, `null` with a null `pin` |
| `bind` | [The bind object](#the-bind-object) of the pin, `null` for a pin that nothing binds and with a null `pin` |
| `last_request` | The newest turn that ended on the pin with its usage: `at`, when it ended, and `cache_read_share`, the share of its prompt that the cache served. `null` until a turn of the pin has ended since the router started, for a lapsed pin and with a null `pin` |
| `actions` | The actions above `after`, oldest first, and empty without `after` |

**The display pin.** The display pin is the conversation pin of main, the session's main agent: the newest by last use
where main holds two, as after a change of its model, with a pin that only auxiliary requests have used left out. Where
main holds no such pin, it is the record that the router keeps of main's conversation pin once that pin expired for
idleness, was released because the request that created it ended in a client error ([Moves](routing.md#moves)) or was
taken by a failover that has landed main on no account since, for 7 days after the pin's last use
([Selection](routing.md#selection)), and the body calls it a lapsed pin. `pin` is `null` where main holds neither, as
before its first conversation request and after those 7 days. It is `null` too where the record names an account that
the registry no longer holds, and from a move of main's conversation pin that the selection of an auxiliary request made
until main's next conversation turn, since the pin of such a landing counts as one that only auxiliary requests have
used until a turn uses it.

`pin` describes the display pin:

| Field | Value |
| --- | --- |
| `state` | `live` for a pin and `lapsed` for the record of a pin that the router took away |
| `agent` | `main` |
| `model` | The model the pin is for |
| `account` | The pseudonym of the account the pin stands on, and for a lapsed pin of the one it stood on |
| `funding` | The account's `funding` as the allowance route answers it: `plan`, `usage_based` or `api_key` |
| `tier` | The rate-limit tier the router prices the account under, `null` where it has none |
| `placed_at` | When the pin was placed, `null` for a lapsed pin |
| `last_used_at` | When a request last used the pin |
| `slow_down` | `factor` and `speed` of the slow-down entry on the pin's account while that entry holds an open slow-down span ([Slow-down](routing.md#slow-down)). `null` outside a span, where the allowance route's pin still answers the entry, and for a lapsed pin |
| `hold` | `{"reason": "reset", "until": "<instant>"}` while the router holds a request of the pin for the reset of a window, which `until` names. `null` otherwise and for a lapsed pin |
| `agents` | The count of the session's agents that hold a pin, main among them while the display pin is live |
| `agents_elsewhere` | The count of those agents that hold a pin on another account than the display pin's |

`cache` holds the pin's cache entry and the keepalive's plan for it:

| Field | Value |
| --- | --- |
| `state` | `warm` while the pin's cache entry is alive at `now`, as `warm` reads on the allowance route, else `cold`. `cold` for a lapsed pin |
| `warm_until` | The pin's `warm_until` as the allowance route answers it. For a lapsed pin, the instant of `cold_at` |
| `cold_at` | When the entry goes cold where no new turn comes: the expiry that the plan's final probe gives it, for a warm cache whose plan sends a probe, and `warm_until` otherwise. For a lapsed pin, the earlier of the pin's `warm_until` and the instant at which the router took the pin away. It lies in the past for a cold cache |
| `next_probe_at` | The plan's first probe after `now`. `null` where the plan sends none after `now`, for a cold cache and for a lapsed pin |
| `last_probe_at` | When the router last sent a probe for main, `null` where it sent none |
| `final_probe_at` | The last probe that the plan's ceilings let through. `null` where the plan sends no probe, for a cold cache and for a lapsed pin |
| `stop` | What ends the probes, `null` where the keepalive holds no state of main |

The plan is what the keepalive does for main where no new turn comes and the client keeps its session's lease: the
probes that the ceilings still let through, read from the schedule and the ceilings that the scheduler itself reads
([The ceilings](keepalive.md#the-ceilings)). The scheduler draws the jitter of each probe anew, so the instants of the
later probes are an estimate, and their count can differ by one where the end of the idle window falls inside that
drift. The route takes the plan for the display pin's own model alone. Where the keepalive's recipe of main is for
another model, it answers the pin's `warm_until` as `cold_at` and `null` for `next_probe_at`, `last_probe_at`,
`final_probe_at` and `stop`. For a lapsed pin `last_probe_at` and `stop` come from the keepalive's state of main where
the router still holds one.

`stop` names what ends the probes:

| Field | Value |
| --- | --- |
| `reason` | `horizon`, `idle_limit` or `parked_limit` for a plan that a ceiling ends, else the cause in force on the keepalive's state of main, such as `session_opted_out` ([The five states](keepalive.md#the-five-states)) |
| `limit_seconds` | The length of the ceiling for `horizon`, `idle_limit` and `parked_limit`. `null` for each other reason, and for these three from a start of the router until the router has resolved a ceiling of main's recipe |
| `break_even` | Whether that length is the recipe's break-even, `false` with a null `limit_seconds` |

`runway` holds the pin's runway on its own account and after a move:

| Field | Value |
| --- | --- |
| `session_minutes` | The session's runway: the own runway under a bind of the class `hold`, which keeps the pin on its account, else the longer of the own runway and `best_move_minutes`, where an unbounded runway is longer than each bounded one. A null `own` counts as `0` |
| `cut_by_bind` | `true` where the bind's class is `hold` and the own runway is shorter than `best_move_minutes` |
| `own` | The pin's runway on its own account: `minutes`, and `window`, `utilization`, `ceiling` and `reset_at` of the window that binds it. `null` for a lapsed pin whose account is no longer eligible for the pin's model in the key's pool |
| `best_move_minutes` | The longest `minutes` of `moves`, and `0` where the list is empty |
| `moves` | One entry per account that the selector could move the pin to, which are the eligible accounts of the key's pool for the pin's model and lane without the pin's own, ordered by pseudonym and listed under a bind too: `account`, the pseudonym, and `minutes`, the pin's runway after a move there |

Of `own`, `window` is `null` where no window binds the runway, and then `utilization`, `ceiling` and `reset_at` are
`null` too. `utilization` is the share of the window used at `now`, as the allowance route's `utilization` reads,
`ceiling` the pool's ceiling on it, and `reset_at` the window's reset, `null` where its reading names none. For a pin,
`own` is the runway that the allowance route answers as the pin's `runway_minutes` and `binding_window`: `0` with the
line's window where the router would move the pin or refuse its next request at a line, and the runway to the ceiling
where the router renews the pin in place. A move's runway is the one the destination gate reads for the moving session
on that account, with the move's cache write counted ([Moves](routing.md#moves)). A move's `minutes` is `0` on an
account that a line closes to the pin's next request, since the destination gate drops it, and on an account on which
the selector reads another fit than `fits` or `rewrite_only`, as on an account that holds no reading of a window that
the pin's model draws. For a lapsed pin each runway is the read of a placement of main's next request with the record's
figures, as the selector reads the record for that request: `own` on the account that the pin stood on and `moves` on
each other eligible account. Such a read is `0`, with the line's window for `own`, on an account where a line refuses
the request, or where a steering line closes the account while another eligible account stands at no line, and it
keeps its figure where a steering line closes each eligible account, since the placement then takes the closed
accounts. Where the record keeps a bind of the class `hold`, `own` is `0` at a refusing line with `migrate_when_spent`
on alone, since the router sends that session's next request to the account that the pin stood on. A read that grants a
request nothing on an account answers `0` for it, as inside the account's wind-down ([Subscription
end](routing.md#subscription-end)), so a lapsed pin can answer `minutes` `0` beside a null `window`.

Each entry of `actions` is one action that the router recorded for a conversation pin of main. It carries `seq`, its
number, `at`, its instant, and `kind` with the members of its kind:

| Kind | When | Members |
| --- | --- | --- |
| `bind_ended` | A conversation request of the pin is portable while the pin holds a bind | `class` and `cause` of the bind that ended. `cause` is `null` where that bind held no start |
| `bound` | A bind of the pin starts | `class`, `cause`, `block_type` and `message_index` of the bind, and `own_minutes` and `best_move_minutes`, the pin's own runway and its longest runway after a move at that request, read as in `runway` |
| `bound_account_full` | A conversation request of a pin under a bind of the class `hold` is selected while the pin's runway to the ceiling of the window that binds it is `0`: the first such request since that runway stood above `0`, and each one whose window or reset differs from the ones of the last such action | `window`, the window that binds the runway, `state`, `spent` where that window's share stands at 1 or above and `ceiling` below it, and `reset_at`, the window's reset, `null` where its reading names none |
| `hold_ended` | A hold period of the pin ends | `reason`, `reset` or `slow_down`, `window`, `requests`, the count of the pin's requests that the router held in the period, `waited_ms`, the sum of their waits in milliseconds, and `from` and `to`, the period's start and its end |
| `hold_started` | A hold period of the pin starts | `reason`, `window`, and for the reason `reset` alone `until`, the reset that the hold waits for. A period of the reason `slow_down` carries no `until` |
| `keepalive_stopped` | A ceiling ends or holds the keepalive's probes for main while its cache entry is warm | `reason`, `horizon`, `idle_limit` or `parked_limit`, `break_even`, whether the ceiling's length is the recipe's break-even, and `cold_at`, when the entry goes cold with no new turn |
| `pin_moved` | A selection moves main's conversation pin to another account, whichever request of main it serves, or a conversation request of main lands on another account than the record of its lapsed pin names | `rule`, `account`, `rewrite_tokens` and `dropped_thinking_tokens`, below |

**The hold periods.** A period of the reason `slow_down` is an open slow-down span on the pin's account, the condition
under which `pin.slow_down` holds a value, and its `window` is `five_hour`. A period of the reason `reset` is one wait
of a request of the pin for the resets of the account's spent windows and of the windows of a line that closes it
([The ceiling line and the Fable line](routing.md#the-ceiling-line-and-the-fable-line)), to the latest of them, whose
window its `window` names. A retry in place and the wait for a moved pin's first head are no hold period. A period ends
with no `hold_ended` where the client abandons the request in a reset wait, where a failover takes the pin off a slowed
account and where the router drops the pin. A reset hold then ends at its `until`, and `pin.hold` and `pin.slow_down` of
the next read state the end of each. A pin that lands on an account inside an open slow-down span records no
`hold_started`, and `pin.slow_down` of the next read states the span. The span's end still records `hold_ended` for the
pin, with the start of the span on the account as `from`.

**A move.** `rule` of `pin_moved` is the word that the request's `moved` carries in the routing log
([Moves](routing.md#moves)): the rule that moved the pin (`at_ceiling`, `drain`, `fable_reserved`, `overage`,
`return_to_plan`, `shed` or `spent`, where `at_ceiling` and `fable_reserved` name a move of the spent rule off an
account at that line), a failover's reason, or the reason for which a replaced pin left its account. It reads `expired`
where the selection names no such word, as where main returns from a lapsed pin's record onto another account. Where an
auxiliary request is main's first request after its pin lapsed, it takes the record, and neither it nor the
conversation turn behind it records `pin_moved`, so the pin can stand on another account than the record named with no
action. `account` is the pseudonym of the account that the pin landed on. `rewrite_tokens` is the cache write that the
selection priced for the landing, in tokens, and `0` where the cache that the request moved away from was cold at the
selection. `dropped_thinking_tokens` is the thinking that the move drops, in tokens, where the router reads the pair of
the two accounts as bound, and `null` where it does not ([What a move drops](routing.md#what-a-move-drops)).

**The keepalive's stop.** `cold_at` of `keepalive_stopped` is the expiry that the router holds for the entry at the tick
of the stop. A probe in flight at that tick can renew the entry after the action, and the cache then stays warm for up
to one probe interval past that instant.

**The number and the list.** `seq` rises strictly within a session. It is the action's instant in epoch milliseconds, or
one more than the session's newest `seq` where that is higher, as a report's `sequence` is built, so a router that
starts again answers no number below one that it gave before while its clock does not step back. The router keeps the
newest 64 actions of a session, in memory alone, and the list ends with the session. A router that stops loses the
actions that no reader took. Each other member of the body is read from the router's state at the read, so a lost action
changes none of them. An action compares two states of one pin, so a change of the display pin from one pin to another,
as after a change of main's model, records none. A reader passes over a kind of action that it does not know, as it does
a member.

On the test rig the route answers a read with `after=0` as below, for a pool of two plan accounts whose 5-hour windows
stand at 0.8 under a ceiling of 0.95 and a main agent whose first request named a file in a document. The rig writes one
action of each kind but `keepalive_stopped` into the session, so the six show the members of their kinds and tell no
story of the pin above them:

```json
{
  "protocol": 1,
  "now": "1970-01-01T00:21:10Z",
  "action_sequence": 1270005,
  "pin": {
    "state": "live", "agent": "main", "model": "claude-sonnet-4-5", "account": "aaaaaaaa", "funding": "plan",
    "tier": "default_claude_max_20x", "placed_at": "1970-01-01T00:16:40Z", "last_used_at": "1970-01-01T00:21:10Z",
    "slow_down": null, "hold": null, "agents": 1, "agents_elsewhere": 0
  },
  "cache": {
    "state": "warm", "warm_until": "1970-01-01T00:26:10Z", "cold_at": "1970-01-01T01:20:10Z",
    "next_probe_at": "1970-01-01T00:25:40Z", "last_probe_at": "1970-01-01T00:21:10Z",
    "final_probe_at": "1970-01-01T01:15:10Z",
    "stop": { "reason": "idle_limit", "limit_seconds": 3600, "break_even": false }
  },
  "runway": {
    "session_minutes": 104, "cut_by_bind": false,
    "own": { "minutes": 104, "window": "five_hour", "utilization": 0.8, "ceiling": 0.95,
             "reset_at": "1970-01-01T02:16:40Z" },
    "best_move_minutes": 46,
    "moves": [{ "account": "bbbbbbbb", "minutes": 46 }]
  },
  "bind": {
    "class": "hold", "cause": "file", "block_type": "document", "message_index": 0,
    "since": "1970-01-01T00:16:40Z", "request_id": "req_phoebis_3ecd99cecfbc50ce497acfda21d054a1"
  },
  "last_request": { "at": "1970-01-01T00:16:40Z", "cache_read_share": 1.0 },
  "actions": [
    { "seq": 1270000, "at": "1970-01-01T00:21:10Z", "kind": "bind_ended", "class": "release", "cause": "web_search" },
    { "seq": 1270001, "at": "1970-01-01T00:21:10Z", "kind": "bound", "class": "hold", "cause": "file",
      "block_type": "document", "message_index": 2, "own_minutes": 48, "best_move_minutes": 330 },
    { "seq": 1270002, "at": "1970-01-01T00:21:10Z", "kind": "bound_account_full", "window": "five_hour",
      "state": "ceiling", "reset_at": "1970-01-01T02:16:40Z" },
    { "seq": 1270003, "at": "1970-01-01T00:21:10Z", "kind": "hold_started", "reason": "reset", "window": "five_hour",
      "until": "1970-01-01T00:22:10Z" },
    { "seq": 1270004, "at": "1970-01-01T00:21:10Z", "kind": "hold_ended", "reason": "reset", "window": "five_hour",
      "requests": 1, "waited_ms": 30000, "from": "1970-01-01T00:21:10Z", "to": "1970-01-01T00:21:40Z" },
    { "seq": 1270005, "at": "1970-01-01T00:21:10Z", "kind": "pin_moved", "rule": "drain", "account": "bbbbbbbb",
      "rewrite_tokens": 2000, "dropped_thinking_tokens": 0 }
  ]
}
```

## The relay's waits

| Wait | Bound | Why |
| --- | --- | --- |
| The upstream connect and TLS handshake | 10 seconds | A first handshake on a cold host runs well under it, and a stalled one costs at most twice it plus the one-second wait between the two tries before the `502` |
| The upstream response head | 600 seconds | The relay's own ceiling on a silent upstream, above the client's wait with the client's default timeouts: Claude Code gives the head 180 seconds plus 1 second per 32 KiB of body under its own 600-second cap, so the client leaves no later than this guard |
| The gap between two stream events | 600 seconds | The same ceiling: Claude Code aborts a stream after 180 seconds without a byte while its watchdog is on, so the client leaves no later than this guard |
| The wait for a client that takes no byte of its answer | 600 seconds, from each piece | A suspended client would else hold the upstream connection and the account's in-flight place with no bound. Behind the wait the request closes as canceled with the code `client_gone`, and the client's connection is cut |
| The pre-commit hold | 30 seconds and 64 KiB | The client is waiting, and a longer hold buys no better verdict |
| A retry in place | The pool's `retry_in_place_seconds`, 0 to 300, default 60 | The operator's bound on waiting out a throttle on the same account |
| The hold for a slot or for a window's reset | The pool's `retry_in_place_seconds`, one bound for every such hold of a request, counted from the first | Before the head, so the client's first-byte window covers it |
| The slow-down's hold | The pool's `slow_down_hold_seconds`, 1 to 300, default 120 | Before the head, so the client's first-byte window covers it |
| The wait for a moved pin's first head | The pool's `slow_down_hold_seconds` from the first request's dispatch, never past the request's deadline | Before the head, so the client's first-byte window covers it |

A connect or handshake that times out counts as unsent, so the request is written once more on a fresh connection after
a wait of about a second. A retry in place sleeps the throttle's delay on the same account, with the same credential,
before any byte of the answer's head reaches the client ([Retry in place](routing.md#retry-in-place)). The slow-down's
hold sleeps to the pin's deadline, which a retry or a sibling request of the pin rejoins, before the request is selected
again ([Slow-down](routing.md#slow-down)). A reset wait and the slow-down and rewrite holds end inside the head guard
whatever its length: at the request's deadline where the guard leaves one, else at the guard itself.

Beneath these sit Claude Code's own waits. The client cuts a stream that has gone silent for 180 seconds with its
watchdog on, and gives the first byte of an answer a window of at least 180 seconds ([The client](client.md)). The five
relay waits that meet them differ. The head and idle guards sit above the client's window, so a dead upstream stream is
the client's cut at 180 seconds, and the router's 600 seconds stand behind the client's window while the watchdog is on.
A retry in place holds the head back for the throttle's delay, up to the pool's bound, so a bound above the client's
first-byte window makes the client end the request and send it again. The hold for a slot or for a window's reset holds
the head back as well, for at most the pool's `retry_in_place_seconds` from the request's first such hold ([In-flight
caps](routing.md#in-flight-caps)). The slow-down's hold holds the head back too, served before any slot or reset wait
and under its own bound, the pin's cycle times the slow-down up to `slow_down_hold_seconds`, whose default of 120
seconds leaves 60 of the window for the upstream's head and the pre-commit hold. The wait for a moved pin's first head
holds the head back too, under the same bound counted from the first request's dispatch and never past the request's own
deadline, with the pool's `slow_down` on or off. The operator's choice is to keep each bound at or under the window, or
to switch the watchdog off for a client whose requests may wait that long ([The client](client.md)).
