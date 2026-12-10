//! The in-place body edits: the bound account's identity, the model the upstream is asked for, the billing hash
//! that has to follow both, and the first-party fields a reduced-shape request lacks.

use phoebis_cch::{find, Cut, Stamp, TopLevelMembers};
use serde::de::IgnoredAny;

use crate::billing::{restore_billing_line, CarriedVersion, Restore};
use crate::identity::is_valid_id;
use crate::memory::Injected;
use crate::{CacheTtl, DriftKind, RelayError};

#[derive(Debug)]
pub struct BodyEdits {
    pub cch_restamped: bool,
    pub restored: Vec<Injected>,
    pub cache_ttl_edited: bool,
    /// The TTL rewrite found a `cache_control` marker the client sent, false when no TTL was coupled.
    pub cache_ttl_marked: bool,
    /// A client-sent id was set to `null`, so a captured null can be told from one the client sent itself.
    pub diagnostics_detached: bool,
}

/// What a body carrying no `cache_control` marker of its own does under a cache TTL policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Markerless {
    /// The API's top-level member is added, so the policy's TTL reaches a message the client left unmarked.
    TakesTheMember,
    /// The body travels as sent: the client asked for no cache, and the operator's toggle leaves it that way.
    GoesAsSent,
}

/// The native edit's inputs: the account uuid spliced in, blanked or kept as sent, the model every request needs,
/// the restoration a `claude-cli/` inference request carries, the diagnostics member the pool's
/// `cache_diagnostics` switch forces, and the pool's cache TTL policy.
pub struct NativeEdit<'a> {
    pub account_uuid: AccountUuidEdit<'a>,
    pub upstream_model: &'a str,
    pub restore: Option<Restore<'a>>,
    /// Outer `None` leaves the body alone; the inner option is the previous `message_start` id on this account,
    /// `None` writing a JSON `null` for a first turn, a migration, or a failover.
    pub diagnostics: Option<Option<&'a str>>,
    /// `None` leaves every marker as sent; `Some` rewrites every marker the body carries to this TTL.
    pub cache_ttl: Option<CacheTtl>,
    /// What the TTL rewrite does to a body carrying no marker at all.
    pub markerless: Markerless,
    pub safeguards: SafeguardsEdit,
    /// Cuts a top-level `fallback_credit_token` with one comma, for a request that carries the token toward another
    /// account than its issuer, unless the router knows both accounts to belong to one organization. A member spelled
    /// twice or with an escaped key refuses the request rather than travel.
    pub cut_credit_token: bool,
    /// Admission's read of the client's stamp: a hash it checked, which the edit re-signs over the bytes it moves.
    /// The client's own placeholder (its unpatched paths send `00000`, which the server accepts) is none. Read once
    /// on the body as sent, so no offset into bytes an edit moves reaches a leg.
    pub client_hash: bool,
    /// Whether a restored `cch=00000` is signed with this build's formula; off, the placeholder travels as the
    /// client's own unpatched paths send it.
    pub sign_placeholder: bool,
    /// Sets a client-sent `diagnostics.previous_message_id` that names a message to `null`, on the first request a
    /// session sends to an account other than the one its previous request landed on, whose named message only the
    /// account it left can find, and on a probe, whose replayed member names a message older than the upstream keeps
    /// from a chain's second probe on. Independent of `diagnostics`, since the client's member is the one that misses.
    pub detach_diagnostics: bool,
}

/// What the edit does to the client's `safeguards` member under the pool's or key's auto-mode setting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SafeguardsEdit {
    /// The setting is on: the member travels as sent.
    Keep,
    /// The setting is off: the member is cut with one comma, and a member the raw walk cannot reach refuses the
    /// request rather than travelling.
    Drop,
}

/// What the edit does to the account uuid inside `metadata.user_id`: the selected account's on an OAuth leg, the
/// empty string on an API-key leg (the shape the native client writes on an API key), or the member as sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccountUuidEdit<'a> {
    Splice(&'a str),
    Blank,
    Keep,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct VersionCheck<'a> {
    pub client_version: &'a str,
    /// One sample per text block of the user messages ahead of the first assistant message, since the wire marks
    /// neither the blocks the client prepends to the prompt nor the user message a first prompt's file mention adds
    /// ahead of it. The suffix reproduces when any sample does.
    pub prompt_units: &'a [[u16; 3]],
}

/// The beta the relay claims for itself under the pool's `cache_diagnostics` switch; a client-sent one is never
/// reported as injected, since its 400 is the client's to handle.
pub const CACHE_DIAGNOSIS_BETA: &str = Injected::CacheDiagnosisBeta.wire_name();
/// The beta a one-hour cache TTL pairs with; dropped from the caller's list for a five-minute body.
pub const EXTENDED_TTL_BETA: &str = Injected::ExtendedTtlBeta.wire_name();
/// The beta that asks the upstream to review each tool use; dropped with the `safeguards` member under an off
/// auto-mode setting.
pub const DANGEROUS_TOOL_USE_BETA: &str = phoebis_profile::DANGEROUS_TOOL_USE_BETA;
/// The beta the client's auto-mode classifier sends, on both of its stages. With the class header `auxiliary` it
/// marks the call.
pub const CLASSIFIER_BETA: &str = "auto-mode-classifier-2026-07-16";

/// A member an edit needs to find. A body toward the measured host that lacks such a member is refused rather than
/// sent on: the account it would be billed against, or the model it would be served by, is not the one the router
/// resolved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BodyMember {
    /// A billing line at `system[0].text` the strict decoder cannot read, a lone surrogate escape among its causes:
    /// the restoration decodes the line to fill its absent fields.
    BillingLine,
    /// A billing stamp in `system[0].text` the decoded walk reads and the raw walk cannot reach, or a line whose first
    /// field the two place differently, refused at admission. `stamp_of` says why.
    BillingStamp,
    /// A `cache_control` marker the decoder reads and the raw walk cannot reach, or one it reaches and cannot
    /// read.
    CacheControl,
    /// A `fallback_credit_token` member the decoded top-level key count finds and the raw walk cannot reach, where the
    /// edit cuts the token.
    CreditToken,
    MetadataUserId,
    Model,
    /// A member that `RepeatedMember` lists, carried more than once in the caller's body, raw or escaped: one of the
    /// two top-level members that the body edit cuts, `metadata.user_id`, whose first raw spelling the account splice
    /// writes, `metadata.user_id.account_uuid`, the key at the top level of that string whose first raw match the
    /// splice edits, or `BILLING_LINE_PATH`, whose first spelling alone the drift check reads. Admission refuses each
    /// top-level member carried more than once as `RelayError::RepeatedTopLevelMember`.
    Repeated(RepeatedMember),
    /// A `safeguards` member the decoded top-level key count finds and the raw walk cannot reach.
    Safeguards,
    /// A `metadata.user_id` string of an inference request that `user_id_form` reads as `UserIdForm::Departs`, refused
    /// at admission.
    UserIdForm,
}

/// The member `BodyMember::Repeated` names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RepeatedMember {
    AccountUuid,
    BillingLine,
    CreditToken,
    MetadataUserId,
    Safeguards,
}

impl RepeatedMember {
    pub fn path(self) -> &'static str {
        match self {
            RepeatedMember::AccountUuid => "metadata.user_id.account_uuid",
            RepeatedMember::BillingLine => BILLING_LINE_PATH,
            RepeatedMember::CreditToken => "fallback_credit_token",
            RepeatedMember::MetadataUserId => "metadata.user_id",
            RepeatedMember::Safeguards => "safeguards",
        }
    }

    fn is_top_level(self) -> bool {
        !matches!(
            self,
            RepeatedMember::AccountUuid
                | RepeatedMember::BillingLine
                | RepeatedMember::MetadataUserId
        )
    }

    /// The sentence the `Display` text and the refusal's message share, naming the member the way the caller's body
    /// spells it.
    pub(crate) fn carried_twice(self) -> String {
        carried_twice_at(self.is_top_level(), self.path())
    }
}

pub(crate) fn carried_twice_at(top_level: bool, path: &str) -> String {
    format!(
        "carries the {} \"{}\" more than once",
        if top_level {
            "top-level member"
        } else {
            "member"
        },
        path
    )
}

impl BodyMember {
    pub fn path(self) -> &'static str {
        match self {
            BodyMember::BillingLine | BodyMember::BillingStamp => BILLING_LINE_PATH,
            BodyMember::CacheControl => "cache_control",
            BodyMember::CreditToken => RepeatedMember::CreditToken.path(),
            BodyMember::MetadataUserId | BodyMember::UserIdForm => {
                RepeatedMember::MetadataUserId.path()
            }
            BodyMember::Model => "model",
            BodyMember::Repeated(member) => member.path(),
            BodyMember::Safeguards => RepeatedMember::Safeguards.path(),
        }
    }

    /// `RelayError::BodyShape`'s `Display` text: a billing line the restoration cannot decode, a billing stamp the
    /// restamp cannot reach, a `cache_control` marker the rewrite cannot place, a repeated member, a `safeguards`
    /// member the cut cannot place, a `fallback_credit_token` member the cut cannot take out, or a `metadata.user_id`
    /// whose `account_uuid` the splice cannot place, was found rather than absent, so none reads like the other two
    /// variants' "has no ... member to edit".
    pub(crate) fn shape_message(self) -> String {
        match self {
            BodyMember::BillingLine => {
                "request body carries a billing line the router cannot decode".into()
            }
            BodyMember::BillingStamp => {
                "request body carries a billing stamp the router cannot restamp".into()
            }
            BodyMember::CacheControl => {
                "request body carries a cache_control marker the router cannot place".into()
            }
            BodyMember::CreditToken => {
                "request body carries a fallback_credit_token member the router cannot cut".into()
            }
            BodyMember::Repeated(member) => format!("request body {}", member.carried_twice()),
            BodyMember::Safeguards => {
                "request body carries a safeguards member the router cannot place".into()
            }
            BodyMember::UserIdForm => {
                "request body carries a metadata.user_id whose account_uuid the router cannot place"
                    .into()
            }
            other => format!("request body has no {} member to edit", other.path()),
        }
    }
}

/// What a splice found where it expected a member.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Spliced {
    /// The member is not there, or not in the shape the scanner reads.
    Absent,
    Replaced,
    /// The member is already what the relay would have written.
    Unchanged,
}

/// The key of the account's value inside the `metadata.user_id` string, as its text decodes.
const UUID_KEY: &str = "account_uuid";

/// `"account_uuid":"` as it appears escaped inside the `metadata.user_id` string.
const ESCAPED_UUID_KEY: &[u8] = br#"\"account_uuid\":\""#;

pub(crate) const BILLING_LINE_PATH: &str = "system[0].text";

/// Length of the hash after `cch=`, the only bytes `phoebis_cch::sign` rewrites.
const CCH_DIGITS: usize = 5;

pub fn edit_body(body: &mut Vec<u8>, edit: &NativeEdit<'_>) -> Result<BodyEdits, RelayError> {
    // A full parse would walk a body of up to the request limit a second time to learn what the upstream
    // validates anyway; the edits below fail closed on a body their scanner cannot walk.
    if !starts_with_object(body) {
        return Err(RelayError::NotAnObject);
    }
    // Judged at admission on the body the client sent; a leg never meets a drift.
    debug_assert!(
        matches!(drift(body), Ok(None)),
        "a drifted stamp reached a leg"
    );
    if edit.safeguards == SafeguardsEdit::Drop {
        cut_sole(body, RepeatedMember::Safeguards, BodyMember::Safeguards)?;
    }
    if edit.cut_credit_token {
        cut_sole(body, RepeatedMember::CreditToken, BodyMember::CreditToken)?;
    }
    match edit.account_uuid {
        AccountUuidEdit::Keep => {}
        AccountUuidEdit::Splice(uuid) => {
            // The uuid is spliced into an escaped JSON string, so a value needing escaping would corrupt the
            // body rather than identify the account.
            if !is_valid_id(uuid) {
                return Err(RelayError::AccountUuid);
            }
            match replace_account_uuid(body, uuid) {
                // The contract refuses an inference request without the member before an account is chosen, and a
                // keepalive probe replays a recipe taken from an admitted inference request, so this arm guards that
                // invariant rather than answering a client: a body here carries the member.
                Spliced::Absent => return Err(RelayError::BodyShape(BodyMember::MetadataUserId)),
                Spliced::Replaced | Spliced::Unchanged => {}
            }
        }
        // An API-key account binds no identity, so the value is blanked where the member is present.
        AccountUuidEdit::Blank => {
            replace_account_uuid(body, "");
        }
    }
    match replace_model(body, edit.upstream_model) {
        Spliced::Absent => return Err(RelayError::BodyShape(BodyMember::Model)),
        Spliced::Replaced | Spliced::Unchanged => {}
    }
    let mut restored = match &edit.restore {
        Some(restore) => restore_billing_line(body, restore)?,
        None => Vec::new(),
    };
    // A body with no restoration context still gets the member under the option: it names the operator's
    // choice and the host, not the client.
    let skip_diagnostics = edit
        .restore
        .as_ref()
        .is_some_and(|r| r.skip.contains(&Injected::Diagnostics));
    if let Some(previous) = edit.diagnostics {
        if !skip_diagnostics && insert_diagnostics(body, previous) {
            restored.push(Injected::Diagnostics);
        }
    }
    let diagnostics_detached = edit.detach_diagnostics && detach_diagnostics(body);
    let (cache_ttl_edited, cache_ttl_marked) = match edit.cache_ttl {
        Some(ttl) => set_cache_ttl(body, ttl, edit.markerless)?,
        None => (false, false),
    };
    // A client hash is re-signed over the edited bytes it no longer covers. The placeholder, restored or sent by
    // the client, travels unsigned, as the client's unpatched paths send it and the server accepts it; the switch
    // signs a restored one with this build's formula, for a server that rejects the placeholder.
    let cch_restamped =
        if edit.client_hash || (edit.sign_placeholder && restored.contains(&Injected::Cch)) {
            phoebis_cch::restamp_if_present(body)?
        } else {
            false
        };
    Ok(BodyEdits {
        cch_restamped,
        restored,
        cache_ttl_edited,
        cache_ttl_marked,
        diagnostics_detached,
    })
}

/// Cuts the top-level `member` with one comma where the body carries it once. A second spelling would reach the
/// upstream behind the cut, where a last-wins parser acts on it, and an escaped one is out of the raw walk's reach,
/// so both refuse rather than send a member that the edit takes out. The admission refuses each repeated top-level
/// member ahead of any leg, so no request reaches the arm of a repeat, which the match over `Cut` keeps, and the arm
/// of a member that the raw walk cannot reach is the cut's own refusal.
fn cut_sole(
    body: &mut Vec<u8>,
    member: RepeatedMember,
    unreachable: BodyMember,
) -> Result<(), RelayError> {
    match phoebis_cch::cut_sole_top_level_member(body, member.path())? {
        Cut::Absent | Cut::Removed => Ok(()),
        Cut::Repeated => Err(RelayError::BodyShape(BodyMember::Repeated(member))),
        Cut::Unreachable => Err(RelayError::BodyShape(unreachable)),
    }
}

/// The rewrite with its fail-closed guard. The walk reads the client's own spelling of `cache_control` and a
/// decoder reads it through its escapes, so a body spelling the key any other way carries a marker the rewrite
/// never reaches: its hour would outlive a five-minute policy, unenforced and unreported. Where the two
/// readings disagree the request is refused. Answers `rewrite_cache_ttl`'s pair.
///
/// The decoder's count comes from a key-decoding walk over the same scanner, never a parse of the whole body: a
/// strict parser refuses a body for a lone surrogate escape (a client emits one for a string cut mid-pair) that
/// says nothing about its markers.
pub fn set_cache_ttl(
    body: &mut Vec<u8>,
    ttl: CacheTtl,
    markerless: Markerless,
) -> Result<(bool, bool), RelayError> {
    let rewritten = rewrite_cache_ttl(body, ttl, markerless)?;
    let enforced = match (
        phoebis_cch::decoded_cache_control_count(body),
        phoebis_cch::cache_control_spans(body),
    ) {
        (Ok(decoded), Ok(walked)) => decoded == walked.len(),
        _ => false,
    };
    if !enforced {
        return Err(RelayError::BodyShape(BodyMember::CacheControl));
    }
    Ok(rewritten)
}

/// Every `cache_control` member at the five positions the Messages API takes one from: the top level,
/// `system[]`, `tools[]`, `messages[].content[]`, and the blocks inside a content block's own `content`. One
/// object of that name anywhere else (a tool's input schema, a tool call's input) is the client's data.
pub fn schema_cache_controls(
    root: &serde_json::Map<String, serde_json::Value>,
) -> Vec<&serde_json::Value> {
    let mut found: Vec<&serde_json::Value> = root.get("cache_control").into_iter().collect();
    found.extend(blocks(root.get("system")));
    found.extend(blocks(root.get("tools")));
    let messages = root
        .get("messages")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten();
    for message in messages {
        found.extend(message_cache_controls(message));
    }
    found
}

/// The `cache_control` members of one entry of `messages`: on its content blocks, then on the blocks of each such
/// block's own `content`.
pub(crate) fn message_cache_controls(
    message: &serde_json::Value,
) -> impl Iterator<Item = &serde_json::Value> {
    let content = message.get("content");
    // The walk reads a `tool_result`'s own blocks one level down, so this reading does too, or the facts would miss
    // a marker the rewrite edits.
    let nested = content
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .flat_map(|block| blocks(block.get("content")));
    blocks(content).chain(nested)
}

fn blocks(value: Option<&serde_json::Value>) -> impl Iterator<Item = &serde_json::Value> {
    value
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|block| block.get("cache_control"))
}

/// Rewrites every ephemeral marker to `ttl`: `1h` writes `"ttl":"1h"` right after `"type":"ephemeral"`, `5m`
/// removes the `ttl` member, and every other member of the marker keeps its place. A marker whose `type` is not
/// `ephemeral` is left as sent. A body with no marker anywhere gets the top-level `cache_control` member with
/// the TTL, before `stream`, where `markerless` allows it. Returns whether any byte changed and whether the body
/// carried a marker of its own.
///
/// Every marker is read before any is written: one the parser cannot read (a number out of range, a value that
/// is no object) would keep its own TTL beside rewritten ones, and the dispatch would report the policy's TTL for
/// the whole body, so the request is refused as a marker the rewrite cannot place.
fn rewrite_cache_ttl(
    body: &mut Vec<u8>,
    ttl: CacheTtl,
    markerless: Markerless,
) -> Result<(bool, bool), RelayError> {
    let spans = phoebis_cch::cache_control_spans(body)?;
    if spans.is_empty() {
        if markerless == Markerless::GoesAsSent {
            return Ok((false, false));
        }
        add_top_level_cache_control(body, ttl);
        return Ok((true, false));
    }
    let markers = spans
        .into_iter()
        .map(|(start, end)| {
            serde_json::from_slice::<serde_json::Map<String, serde_json::Value>>(&body[start..end])
                .map(|marker| (start, end, marker))
        })
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| RelayError::BodyShape(BodyMember::CacheControl))?;
    let mut changed = false;
    // Last to first so an earlier span's offsets still hold after a later one is spliced.
    for (start, end, marker) in markers.into_iter().rev() {
        if marker.get("type").and_then(serde_json::Value::as_str) != Some("ephemeral") {
            continue;
        }
        let mut rebuilt = serde_json::Map::new();
        rebuilt.insert(
            "type".to_string(),
            serde_json::Value::String("ephemeral".into()),
        );
        if ttl == CacheTtl::OneHour {
            rebuilt.insert(
                "ttl".to_string(),
                serde_json::Value::String(ttl.as_str().into()),
            );
        }
        for (key, value) in &marker {
            if key == "type" || key == "ttl" {
                continue;
            }
            rebuilt.insert(key.clone(), value.clone());
        }
        let rewritten = serde_json::to_string(&rebuilt).expect("a map serializes");
        if rewritten.as_bytes() != &body[start..end] {
            body.splice(start..end, rewritten.into_bytes());
            changed = true;
        }
    }
    Ok((changed, true))
}

/// The top-level `cache_control` member for a body with no marker anywhere, placed as `insert_diagnostics` places
/// its member.
fn add_top_level_cache_control(body: &mut Vec<u8>, ttl: CacheTtl) {
    let member = match ttl {
        CacheTtl::OneHour => r#""cache_control":{"type":"ephemeral","ttl":"1h"}"#,
        CacheTtl::FiveMinutes => r#""cache_control":{"type":"ephemeral"}"#,
    };
    let stream = phoebis_cch::object_member_span(body, &["stream"]);
    // The rewrite calls this only after the marker walk answered, and that walk fails unless the object closes.
    let placed = insert_top_level_member(body, member, stream);
    assert!(placed, "checked to be an object");
}

/// Inserts a top-level `member` before the `stream` member spanning `stream` when the body has one, so it lands where
/// the measured client puts it, and last otherwise, answering whether it found a place. `starts_with_object` only
/// checked the first byte and `edit_body` skips a full parse, so a body that opens with `{` and never closes
/// reaches here. The upstream would refuse it either way, so nothing is inserted rather than guessing at a
/// position that does not exist.
fn insert_top_level_member(
    body: &mut Vec<u8>,
    member: &str,
    stream: Option<(usize, usize)>,
) -> bool {
    match stream {
        Some((start, _)) => {
            body.splice(start..start, format!("{member},").bytes());
            true
        }
        None => {
            let Some(end) = body.iter().rposition(|b| *b == b'}') else {
                return false;
            };
            let empty = body[..end]
                .iter()
                .rev()
                .find(|b| !phoebis_cch::JSON_WS.contains(b))
                == Some(&b'{');
            body.splice(
                end..end,
                format!("{}{member}", if empty { "" } else { "," }).bytes(),
            );
            true
        }
    }
}

/// The marker TTLs in ms of a body as it was sent, read in one walk of its markers.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct MarkerTtls {
    /// The lifetime of the deepest marker on each tier, `(static, message)`: a marker inside `tools[]` or `system[]`
    /// is the static tier's, one inside `messages[]` the message tier's, a top-level member both. `None` for a
    /// tier without a marker.
    pub tiers: (Option<i64>, Option<i64>),
    /// The TTL every marker carries, `None` for a body without a marker or with markers at both TTLs.
    pub uniform: Option<i64>,
    /// The lifetime of the last marker inside `tools[]`, `None` for a tools array without one.
    pub tools: Option<i64>,
    /// How many markers the walk read inside `tools[]`.
    pub tool_markers: usize,
    /// The lifetime of each marker inside `system[]` with the place of the entry that holds it, counted over every
    /// entry of the array, in the order of their offsets.
    pub system: Vec<(usize, i64)>,
}

/// Each marker's TTL is parsed once, and a body without a marker answers before the walk for its containers.
pub(crate) fn marker_ttls(body: &[u8]) -> MarkerTtls {
    let spans = match phoebis_cch::cache_control_spans_with_system_places(body) {
        Ok(spans) if !spans.is_empty() => spans,
        _ => return MarkerTtls::default(),
    };
    let ttls: Vec<i64> = spans
        .iter()
        .map(|&(span, _)| span_ttl_ms(body, span))
        .collect();
    // Every marker rather than the deepest per tier: two tiers whose deepest markers agree can still hold a
    // marker at the other TTL further up, and the cache writes that prefix at that TTL.
    let uniform = ttls.iter().all(|&ttl| ttl == ttls[0]).then_some(ttls[0]);
    let members = TopLevelMembers::read(body);
    let tools = members.object_member_span("tools");
    let messages = members.object_member_span("messages");
    let within = |span: Option<(usize, usize)>, at: usize| {
        span.is_some_and(|(start, end)| (start..end).contains(&at))
    };
    // The deepest marker per tier, the tail the pin's warmth reads. The static tier ranks by the cached prefix's
    // own order (tools, then system, then a top-level marker) before the offset within a tier, so a body that
    // serializes `system` ahead of `tools` reads the same. The message tier is one array, whose body order is
    // its prefix order. A marker inside no container is a top-level member and counts for both tiers.
    let mut static_marker: Option<((u8, usize), i64)> = None;
    let mut message_marker: Option<(usize, i64)> = None;
    let mut tools_ttl = None;
    let mut tool_markers = 0;
    let mut system_ttls = Vec::new();
    for (&((start, _), place), &ttl) in spans.iter().zip(&ttls) {
        let is_message = within(messages, start);
        let static_rank = if within(tools, start) {
            tools_ttl = Some(ttl);
            tool_markers += 1;
            Some(0)
        } else if let Some(place) = place {
            system_ttls.push((place, ttl));
            Some(1)
        } else if is_message {
            None
        } else {
            Some(2)
        };
        let is_top_level = static_rank == Some(2);
        if let Some(rank) = static_rank {
            if static_marker.is_none_or(|(deepest, _)| (rank, start) > deepest) {
                static_marker = Some(((rank, start), ttl));
            }
        }
        if (is_message || is_top_level) && message_marker.is_none_or(|(s, _)| start > s) {
            message_marker = Some((start, ttl));
        }
    }
    MarkerTtls {
        tiers: (
            static_marker.map(|(_, ttl)| ttl),
            message_marker.map(|(_, ttl)| ttl),
        ),
        uniform,
        tools: tools_ttl,
        tool_markers,
        system: system_ttls,
    }
}

fn span_ttl_ms(body: &[u8], (start, end): (usize, usize)) -> i64 {
    serde_json::from_slice::<serde_json::Value>(&body[start..end])
        .ok()
        .map_or(CacheTtl::FiveMinutes.ms(), |marker| {
            crate::facts::marker_ttl_ms(&marker)
        })
}

/// Placed by `insert_top_level_member`. Never rewrites a member the client sent.
fn insert_diagnostics(body: &mut Vec<u8>, previous: Option<&str>) -> bool {
    let members = TopLevelMembers::read(body);
    if members.object_member_span("diagnostics").is_some() {
        return false;
    }
    let stream = members.object_member_span("stream");
    let member = format!(
        r#""diagnostics":{{"previous_message_id":{}}}"#,
        previous.map_or("null".to_string(), |p| serde_json::to_string(p)
            .expect("a string encodes"))
    );
    insert_top_level_member(body, &member, stream)
}

/// Sets a client-sent `diagnostics.previous_message_id` that names a message to `null`. A member already `null`, a
/// `diagnostics` member without the id and an absent member name no message and are left as sent. Walked by the raw
/// scanner the insert and the strip use, which answers the string value's span alone, so each left-alone case falls out
/// of the one call with no second parse.
fn detach_diagnostics(body: &mut Vec<u8>) -> bool {
    match phoebis_cch::string_member_span(body, &["diagnostics", "previous_message_id"]) {
        Some((start, end)) => {
            body.splice(start..end, b"null".iter().copied());
            true
        }
        None => false,
    }
}

/// Whether the hash the client stamped differs from the one this build computes over the body as received.
/// A body that stamped no hash has nothing to protect and never drifts, and the client's placeholder is no hash
/// to check while it is the line's only `cch=`. A stamp the router cannot verify never travels under an account's
/// credential, edited or not: a wrong hash is indistinguishable from tampering and the cost falls on the account
/// rather than on the request, so a drifted one is refused rather than relayed under the client's stamp or
/// stripped.
///
/// `find_cch` reads lowercase hex only, so a client stamping uppercase digits leaves a stamp that scanner
/// cannot read at all, which counts as drift rather than as a body carrying no hash. Errs as `stamp_of` errs, on a
/// stamp only the decoded walk reaches and on a first field that the two walks place differently.
pub(crate) fn drift(body: &[u8]) -> Result<Option<DriftKind>, RelayError> {
    drift_of(body, stamp_of(&TopLevelMembers::read(body))?)
}

/// `drift` on the stamp `stamp_of` read, for admission, which reads the stamp once for this check, the suffix check's
/// gate and every leg's re-sign.
pub(crate) fn drift_of(body: &[u8], stamp: Stamp) -> Result<Option<DriftKind>, RelayError> {
    let location = match stamp {
        Stamp::None | Stamp::Placeholder(_) => return Ok(None),
        Stamp::Unreadable => return Ok(Some(DriftKind::Hash)),
        Stamp::Hash(location) => location,
    };
    let digits = location.digits_start..location.digits_start + CCH_DIGITS;
    let expected = phoebis_cch::expected_digits(body, &location)?;
    Ok((expected[..] != body[digits]).then_some(DriftKind::Hash))
}

/// Whether the version suffix the client stamped reproduces from a text block of the body's user messages ahead of
/// its first assistant message and the version its user agent names. The client anchors on its first non-meta user
/// message, which the wire does not mark, and it sends what a first prompt attaches, such as the Read call of a file
/// mention, as a user message of its own ahead of the one that holds the prompt. So the check accepts any block of
/// those messages, and a foreign formula still fails with a handful of candidates against 4096 values. Every body's
/// candidates add the empty prompt: the client stamps a resumed request before it writes the resume placeholder over
/// a message of tool results, and a custom agent of a forked skill stamps its first request over the empty prompt. A
/// line with no `cc_version`, a bare version with no suffix, or a version other than the agent's is not this drift:
/// the first two carry nothing to check, and the third is the hash check's to judge. `cc_version` is the value as
/// `BodyFacts` reads it off the tolerant parse, so a line holding a lone surrogate escape, which a strict decoder
/// refuses, is checked all the same.
pub(crate) fn version_drift(
    cc_version: Option<&str>,
    check: VersionCheck<'_>,
) -> Option<DriftKind> {
    let value = cc_version?;
    if !matches!(
        crate::billing::carried_version(value, check.client_version),
        CarriedVersion::Suffixed(_)
    ) {
        return None;
    }
    let reproduced = check
        .prompt_units
        .iter()
        .chain([&crate::facts::EMPTY_PROMPT_UNITS])
        .any(|units| crate::billing::cc_version(check.client_version, *units) == value);
    (!reproduced).then_some(DriftKind::VersionSuffix)
}

/// The billing block's stamp as `checked_stamp` reads `system[0].text`, the one read of it admission makes.
/// `Err(BodyShape(BillingStamp))` when the decoded walk, which sees a key spelled with an escape, finds a stamp
/// the raw walk cannot reach, or when the line's first field, as a decoder reads it, is not the field the scan reads.
/// Edited, such a body would carry the client's hash over bytes it was not computed for, and unedited, a hash
/// nothing verified.
pub(crate) fn stamp_of(members: &TopLevelMembers<'_>) -> Result<Stamp, RelayError> {
    members
        .checked_stamp()
        .map_err(|_| RelayError::BodyShape(BodyMember::BillingStamp))
}

fn starts_with_object(body: &[u8]) -> bool {
    body.iter().find(|b| !phoebis_cch::JSON_WS.contains(b)) == Some(&b'{')
}

/// How the `metadata.user_id` string reads against the form the client writes: an object that holds the key
/// `account_uuid` once at its top level with a string behind it, which is the value the splice writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UserIdForm {
    /// The stock form, where the search's match is the top-level key and the splice's span is its value.
    Stock,
    /// No key of that name at the top level of an object that the walk reads to its end, a string whose text opens no
    /// object among the causes.
    NoKey,
    /// The key more than once at the top level.
    RepeatedKey,
    /// The key once at the top level in a form that the relay cannot place: a value that is no string, a search that
    /// finds no end of the value, whose match is another place or whose span is not the whole value, a spelling of the
    /// key that the search misses, or an object whose text the JSON grammar refuses, a byte behind its closing brace
    /// among the causes. An object that the walk cannot read to its end reads so too, whatever its keys.
    Departs,
}

/// The form of the `metadata.user_id` string whose span, quotes included, is `user_id`, `None` where the body carries
/// no such string. The key is counted over the decoded text's tokens, so a spelling with an escape counts and a repeat
/// shows, which a parse into a map would hide behind its last key.
pub(crate) fn user_id_form(body: &[u8], user_id: Option<(usize, usize)>) -> UserIdForm {
    let Some((start, end)) = user_id else {
        return UserIdForm::NoKey;
    };
    let Some(text) = phoebis_cch::decode_tolerant::<String>(&body[start..end]) else {
        return UserIdForm::NoKey;
    };
    if !starts_with_object(text.as_bytes()) {
        return UserIdForm::NoKey;
    }
    let members = TopLevelMembers::read(text.as_bytes());
    match members.top_level_member_count(UUID_KEY) {
        Err(_) => return UserIdForm::Departs,
        Ok(0) => return UserIdForm::NoKey,
        Ok(1) => {}
        Ok(_) => return UserIdForm::RepeatedKey,
    }
    // The walk ends at the object's closing brace and checks no grammar, so the parse alone reads a second object
    // behind it, whose key the splice would leave as the caller wrote it.
    if serde_json::from_str::<IgnoredAny>(&text).is_err() {
        return UserIdForm::Departs;
    }
    let (Some((key_start, _)), Some((_, value_end)), Some((span_start, span_end))) = (
        members.object_member_span(UUID_KEY),
        members.string_member_span(&[UUID_KEY]),
        account_uuid_in(body, (start, end)),
    ) else {
        return UserIdForm::Departs;
    };
    // The search reads raw bytes, so its match is the top-level key, and its span that key's whole value, only where
    // the raw string up to each decodes to the text up to the key's opening quote and up to the value's closing
    // quote. The span ends at the first escaped quote, short of a value that holds a quote of its own and past one
    // whose closing quote the string spells as a unicode escape.
    let decodes_to = |raw_end: usize, text_end: usize| {
        phoebis_cch::decode_token_prefix(body, start, raw_end).as_deref() == Some(&text[..text_end])
    };
    if decodes_to(span_start - ESCAPED_UUID_KEY.len(), key_start)
        && decodes_to(span_end, value_end - 1)
    {
        UserIdForm::Stock
    } else {
        UserIdForm::Departs
    }
}

/// The span of the `account_uuid` value inside the escaped `metadata.user_id` string, `None` where the body
/// has no such string member, the member has no `account_uuid` key, or the value never closes.
fn account_uuid_value_span(body: &[u8]) -> Option<(usize, usize)> {
    account_uuid_in(
        body,
        phoebis_cch::string_member_span(body, &["metadata", "user_id"])?,
    )
}

/// The span of the `account_uuid` value inside the `metadata.user_id` string whose span, quotes included, is
/// `user_id`, `None` where the string has no `account_uuid` key or the value never closes. The admission admits an
/// inference request only where this span is the value of the string's one top-level `account_uuid` key.
fn account_uuid_in(body: &[u8], user_id: (usize, usize)) -> Option<(usize, usize)> {
    let (start, end) = user_id;
    let key_at = find(&body[start..end], ESCAPED_UUID_KEY)?;
    let value_start = start + key_at + ESCAPED_UUID_KEY.len();
    // The value ends at the first `\"` that opens an escape of its own. Stepping over each escape pair keeps the
    // second backslash of a `\\` from pairing with the next quote, which on a value ending in that pair is the
    // member's own closing quote, so a splice there would leave the outer string unterminated.
    let raw = &body[value_start..end];
    let mut at = 0;
    let value_len = loop {
        match raw.get(at) {
            None => return None,
            Some(b'\\') if raw.get(at + 1) == Some(&b'"') => break at,
            Some(b'\\') => at += 2,
            Some(_) => at += 1,
        }
    };
    Some((value_start, value_start + value_len))
}

fn replace_account_uuid(body: &mut Vec<u8>, uuid: &str) -> Spliced {
    let Some((value_start, value_end)) = account_uuid_value_span(body) else {
        return Spliced::Absent;
    };
    if body[value_start..value_end] == *uuid.as_bytes() {
        return Spliced::Unchanged;
    }
    body.splice(value_start..value_end, uuid.bytes());
    Spliced::Replaced
}

fn replace_model(body: &mut Vec<u8>, upstream_model: &str) -> Spliced {
    let Some((start, end)) = phoebis_cch::string_member_span(body, &["model"]) else {
        return Spliced::Absent;
    };
    if serde_json::from_slice::<String>(&body[start..end])
        .ok()
        .as_deref()
        == Some(upstream_model)
    {
        return Spliced::Unchanged;
    }
    let encoded = serde_json::to_string(upstream_model).expect("a string always encodes as JSON");
    body.splice(start..end, encoded.bytes());
    Spliced::Replaced
}

#[cfg(test)]
mod tests {
    use super::*;
    use phoebis_profile::fixtures::{body as fixture_body, with_safeguards, BodyFixture};

    const UUID: &str = "00000000-0000-4000-8000-000000000001";

    fn native(uuid: &str, model: &str) -> Vec<u8> {
        format!(
            r#"{{"model":"{model}","metadata":{{"user_id":"{{\"account_uuid\":\"{uuid}\",\"session_id\":\"s-1\"}}"}}}}"#
        )
        .into_bytes()
    }

    #[test]
    fn a_body_that_already_names_the_account_and_the_model_keeps_its_bytes() {
        let mut body = native(UUID, "claude-sonnet-4-5");
        let before = body.clone();
        let edits = edit_body(
            &mut body,
            &NativeEdit {
                account_uuid: AccountUuidEdit::Splice(UUID),
                ..drop_edit(SafeguardsEdit::Keep)
            },
        )
        .expect("a JSON object is editable");
        assert!(!edits.cch_restamped);
        assert_eq!(body, before);
    }

    #[test]
    fn an_oauth_body_with_no_account_uuid_target_is_refused() {
        let mut body = br#"{"model":"claude-sonnet-4-5","messages":[]}"#.to_vec();
        assert!(matches!(
            edit_body(
                &mut body,
                &NativeEdit {
                    account_uuid: AccountUuidEdit::Splice(UUID),
                    ..drop_edit(SafeguardsEdit::Keep)
                },
            ),
            Err(RelayError::BodyShape(BodyMember::MetadataUserId))
        ));
    }

    #[test]
    fn a_body_with_no_top_level_model_is_refused_for_either_account_kind() {
        let mut body = br#"{"messages":[]}"#.to_vec();
        assert!(matches!(
            edit_body(&mut body, &drop_edit(SafeguardsEdit::Keep)),
            Err(RelayError::BodyShape(BodyMember::Model))
        ));
        let mut oauth = String::from_utf8(native(UUID, "claude-sonnet-4-5"))
            .unwrap()
            .replacen(r#""model""#, r#""mdl""#, 1)
            .into_bytes();
        assert!(matches!(
            edit_body(
                &mut oauth,
                &NativeEdit {
                    account_uuid: AccountUuidEdit::Splice(UUID),
                    ..drop_edit(SafeguardsEdit::Keep)
                },
            ),
            Err(RelayError::BodyShape(BodyMember::Model))
        ));
    }

    #[test]
    fn a_token_count_body_needs_no_account_uuid() {
        let mut body = br#"{"model":"claude-sonnet-4-5","messages":[]}"#.to_vec();
        edit_body(&mut body, &drop_edit(SafeguardsEdit::Keep))
            .expect("a token count's body has no slot for the account identity");
        assert_eq!(body, br#"{"model":"claude-sonnet-4-5","messages":[]}"#);
    }

    #[test]
    fn the_uuid_and_the_model_are_spliced_in_place() {
        let mut body = br#"{"model":"claude-sonnet-4-5[1m]","metadata":{"user_id":"{\"account_uuid\":\"\",\"session_id\":\"s-1\"}"}}"#.to_vec();
        edit_body(
            &mut body,
            &NativeEdit {
                account_uuid: AccountUuidEdit::Splice("acct-uuid"),
                ..drop_edit(SafeguardsEdit::Keep)
            },
        )
        .expect("a JSON object is editable");
        assert_eq!(
            String::from_utf8(body).unwrap(),
            r#"{"model":"claude-sonnet-4-5","metadata":{"user_id":"{\"account_uuid\":\"acct-uuid\",\"session_id\":\"s-1\"}"}}"#
        );
    }

    #[test]
    fn a_body_that_is_not_an_object_is_refused() {
        let mut body = b"[1,2,3]".to_vec();
        assert!(matches!(
            edit_body(&mut body, &drop_edit(SafeguardsEdit::Keep)),
            Err(RelayError::NotAnObject)
        ));
    }

    #[test]
    fn insert_diagnostics_places_the_member_last_with_correct_comma_handling() {
        let mut non_empty = br#"{"model":"m"}"#.to_vec();
        assert!(insert_diagnostics(&mut non_empty, None));
        assert_eq!(
            non_empty,
            br#"{"model":"m","diagnostics":{"previous_message_id":null}}"#
        );

        let mut empty = br#"{}"#.to_vec();
        assert!(insert_diagnostics(&mut empty, Some("msg_1")));
        assert_eq!(empty, br#"{"diagnostics":{"previous_message_id":"msg_1"}}"#);
    }

    #[test]
    fn insert_diagnostics_does_nothing_rather_than_panicking_on_an_unterminated_body() {
        let mut body = br#"{"model":"m""#.to_vec();
        assert!(!insert_diagnostics(&mut body, None));
        assert_eq!(
            body, br#"{"model":"m""#,
            "left untouched rather than guessed at"
        );
    }

    #[test]
    fn detach_diagnostics_sets_a_named_id_to_null() {
        let mut body = br#"{"diagnostics":{"previous_message_id":"msg_1"},"stream":true}"#.to_vec();
        assert!(detach_diagnostics(&mut body));
        assert_eq!(
            body,
            br#"{"diagnostics":{"previous_message_id":null},"stream":true}"#
        );
    }

    #[test]
    fn detach_diagnostics_leaves_an_absent_member_as_sent() {
        let sent = br#"{"model":"m","stream":true}"#;
        let mut body = sent.to_vec();
        assert!(!detach_diagnostics(&mut body));
        assert_eq!(body, sent);
    }

    #[test]
    fn detach_diagnostics_leaves_a_member_without_the_id_as_sent() {
        let sent = br#"{"diagnostics":{}}"#;
        let mut body = sent.to_vec();
        assert!(!detach_diagnostics(&mut body));
        assert_eq!(body, sent);
    }

    /// The recorded first-party body with its own member naming `previous`, signed as the client signs it.
    fn client_hashed_naming(previous: Option<&str>) -> Vec<u8> {
        let mut body = fixture_body(BodyFixture::FirstParty).to_vec();
        phoebis_cch::remove_top_level_member(&mut body, "diagnostics")
            .expect("the fixture carries the client's own member");
        assert!(insert_diagnostics(&mut body, previous));
        phoebis_cch::sign(&body).unwrap()
    }

    #[test]
    fn edit_body_detaches_and_re_signs_a_client_hashed_body() {
        let mut body = client_hashed_naming(Some("msg_1"));
        let edits = edit_body(
            &mut body,
            &NativeEdit {
                client_hash: true,
                detach_diagnostics: true,
                ..drop_edit(SafeguardsEdit::Keep)
            },
        )
        .expect("a signed body is editable");
        assert!(edits.diagnostics_detached);
        let root: serde_json::Value =
            serde_json::from_slice(&body).expect("the edited body parses");
        assert!(
            root["diagnostics"]["previous_message_id"].is_null(),
            "the id reads null: {}",
            String::from_utf8_lossy(&body)
        );
        assert_eq!(
            phoebis_cch::sign(&body).unwrap(),
            body,
            "the stamp covers the null"
        );
    }

    #[test]
    fn edit_body_with_the_flag_over_a_null_id_matches_the_call_without_it() {
        let sent = client_hashed_naming(None);
        let mut flagged = sent.clone();
        let with_flag = edit_body(
            &mut flagged,
            &NativeEdit {
                client_hash: true,
                detach_diagnostics: true,
                ..drop_edit(SafeguardsEdit::Keep)
            },
        )
        .expect("a signed body is editable");
        let mut plain = sent;
        let without_flag = edit_body(
            &mut plain,
            &NativeEdit {
                client_hash: true,
                detach_diagnostics: false,
                ..drop_edit(SafeguardsEdit::Keep)
            },
        )
        .expect("a signed body is editable");
        assert!(!with_flag.diagnostics_detached && !without_flag.diagnostics_detached);
        assert_eq!(flagged, plain, "a null id names no message to detach");
    }

    #[test]
    fn set_cache_ttl_rewrites_a_bare_marker_both_ways() {
        let mut to_hour = br#"{"cache_control":{"type":"ephemeral"}}"#.to_vec();
        assert!(
            set_cache_ttl(&mut to_hour, CacheTtl::OneHour, Markerless::TakesTheMember)
                .unwrap()
                .0
        );
        assert_eq!(
            to_hour,
            br#"{"cache_control":{"type":"ephemeral","ttl":"1h"}}"#
        );

        let mut stays_five = br#"{"cache_control":{"type":"ephemeral"}}"#.to_vec();
        assert!(
            !set_cache_ttl(
                &mut stays_five,
                CacheTtl::FiveMinutes,
                Markerless::TakesTheMember
            )
            .unwrap()
            .0,
            "already the requested shape"
        );
        assert_eq!(stays_five, br#"{"cache_control":{"type":"ephemeral"}}"#);
    }

    #[test]
    fn set_cache_ttl_rewrites_an_hour_marker_both_ways_and_keeps_a_third_members_place() {
        let mut to_five =
            br#"{"cache_control":{"type":"ephemeral","ttl":"1h","scope":"global"}}"#.to_vec();
        assert!(
            set_cache_ttl(
                &mut to_five,
                CacheTtl::FiveMinutes,
                Markerless::TakesTheMember
            )
            .unwrap()
            .0
        );
        assert_eq!(
            to_five, br#"{"cache_control":{"type":"ephemeral","scope":"global"}}"#,
            "ttl is dropped, scope keeps its place after type"
        );

        let mut to_hour =
            br#"{"cache_control":{"type":"ephemeral","ttl":"1h","scope":"global"}}"#.to_vec();
        assert!(
            !set_cache_ttl(&mut to_hour, CacheTtl::OneHour, Markerless::TakesTheMember)
                .unwrap()
                .0,
            "already an hour"
        );
    }

    #[test]
    fn set_cache_ttl_leaves_a_marker_of_another_type_as_sent() {
        let mut body = br#"{"cache_control":{"type":"persistent"}}"#.to_vec();
        assert!(
            !set_cache_ttl(&mut body, CacheTtl::OneHour, Markerless::TakesTheMember)
                .unwrap()
                .0
        );
        assert_eq!(body, br#"{"cache_control":{"type":"persistent"}}"#);
    }

    #[test]
    fn set_cache_ttl_adds_the_top_level_member_before_stream_when_no_marker_is_present() {
        let mut with_stream = br#"{"model":"m","stream":true}"#.to_vec();
        assert!(
            set_cache_ttl(
                &mut with_stream,
                CacheTtl::OneHour,
                Markerless::TakesTheMember
            )
            .unwrap()
            .0
        );
        assert_eq!(
            with_stream,
            br#"{"model":"m","cache_control":{"type":"ephemeral","ttl":"1h"},"stream":true}"#
        );

        let mut without_stream = br#"{"model":"m"}"#.to_vec();
        assert!(
            set_cache_ttl(
                &mut without_stream,
                CacheTtl::FiveMinutes,
                Markerless::TakesTheMember
            )
            .unwrap()
            .0
        );
        assert_eq!(
            without_stream,
            br#"{"model":"m","cache_control":{"type":"ephemeral"}}"#
        );
    }

    #[test]
    fn set_cache_ttl_leaves_a_body_with_no_marker_as_sent_where_the_member_is_not_accepted() {
        let mut body = br#"{"model":"m","messages":[],"tools":[]}"#.to_vec();
        assert!(
            !set_cache_ttl(&mut body, CacheTtl::OneHour, Markerless::GoesAsSent)
                .unwrap()
                .0
        );
        assert_eq!(body, br#"{"model":"m","messages":[],"tools":[]}"#);
    }

    #[test]
    fn set_cache_ttl_rewrites_every_wire_position_and_keeps_the_marker_count() {
        // No fixture body carries a marker inside `tools[]`; this synthetic body covers all three container
        // positions in one pass.
        let mut body = br#"{"system":[{"type":"text","cache_control":{"type":"ephemeral"}}],"tools":[{"name":"t","cache_control":{"type":"ephemeral"}}],"messages":[{"role":"user","content":[{"type":"text","cache_control":{"type":"ephemeral"}}]}]}"#.to_vec();
        assert!(
            set_cache_ttl(&mut body, CacheTtl::OneHour, Markerless::TakesTheMember)
                .unwrap()
                .0
        );
        let spans = phoebis_cch::cache_control_spans(&body).unwrap();
        assert_eq!(spans.len(), 3, "the rewrite adds and removes no marker");
        for (start, end) in spans {
            assert_eq!(&body[start..end], br#"{"type":"ephemeral","ttl":"1h"}"#);
        }
    }

    #[test]
    fn set_cache_ttl_refuses_a_marker_the_walk_cannot_reach() {
        let escaped = br#"{"system":[{"type":"text","text":"s","cache_contr\u006fl":{"type":"ephemeral","ttl":"1h"}}],"messages":[]}"#;
        assert!(
            escaped.windows(6).any(|w| w == br"\u006f"),
            "the escape is in the raw bytes"
        );
        assert_eq!(
            phoebis_cch::decoded_cache_control_count(escaped).unwrap(),
            1,
            "the decoder reads the marker"
        );
        assert!(
            phoebis_cch::cache_control_spans(escaped)
                .unwrap()
                .is_empty(),
            "the walk does not reach it"
        );
        let mut body = escaped.to_vec();
        assert!(matches!(
            set_cache_ttl(&mut body, CacheTtl::FiveMinutes, Markerless::TakesTheMember),
            Err(RelayError::BodyShape(BodyMember::CacheControl))
        ));

        let repeated = br#"{"system":[{"type":"text","text":"s","cache_control":{"type":"ephemeral"},"cache_contr\u006fl":{"type":"ephemeral","ttl":"1h"}}],"messages":[]}"#;
        let mut body = repeated.to_vec();
        assert!(matches!(
            set_cache_ttl(&mut body, CacheTtl::FiveMinutes, Markerless::TakesTheMember),
            Err(RelayError::BodyShape(BodyMember::CacheControl))
        ));
    }

    #[test]
    fn set_cache_ttl_places_every_marker_of_a_body_a_strict_decoder_refuses() {
        let surrogate = br#"{"system":[{"type":"text","text":"\udc00","cache_control":{"type":"ephemeral","ttl":"1h"}}],"messages":[{"role":"user","content":[{"type":"text","text":"x","cache_control":{"type":"ephemeral","ttl":"1h"}}]}]}"#;
        assert!(
            serde_json::from_slice::<serde_json::Value>(surrogate).is_err(),
            "a lone surrogate escape is one the decoder refuses"
        );
        let mut body = surrogate.to_vec();
        assert!(
            set_cache_ttl(&mut body, CacheTtl::FiveMinutes, Markerless::TakesTheMember)
                .unwrap()
                .0
        );
        let spans = phoebis_cch::cache_control_spans(&body).unwrap();
        assert_eq!(spans.len(), 2, "no marker added or refused");
        for (start, end) in spans {
            assert_eq!(&body[start..end], br#"{"type":"ephemeral"}"#);
        }
    }

    #[test]
    fn set_cache_ttl_refuses_a_marker_its_parser_cannot_read_beside_a_readable_one() {
        let unreadable = br#"{"system":[{"type":"text","text":"s","cache_control":{"type":1e400,"type":"ephemeral","ttl":"1h"}}],"messages":[{"role":"user","content":[{"type":"text","text":"x","cache_control":{"type":"ephemeral","ttl":"1h"}}]}]}"#;
        let spans = phoebis_cch::cache_control_spans(unreadable).unwrap();
        assert_eq!(
            (
                phoebis_cch::decoded_cache_control_count(unreadable).unwrap(),
                spans.len()
            ),
            (2, 2),
            "the walks agree, so the count guard alone passes the body"
        );
        let (start, end) = spans[0];
        assert!(
            serde_json::from_slice::<serde_json::Map<String, serde_json::Value>>(
                &unreadable[start..end]
            )
            .is_err(),
            "a number out of range is one the marker parser refuses"
        );
        for ttl in [CacheTtl::FiveMinutes, CacheTtl::OneHour] {
            let mut body = unreadable.to_vec();
            assert!(
                matches!(
                    set_cache_ttl(&mut body, ttl, Markerless::TakesTheMember),
                    Err(RelayError::BodyShape(BodyMember::CacheControl))
                ),
                "{ttl:?}"
            );
        }

        let not_an_object = br#"{"system":[{"type":"text","text":"s","cache_control":"ephemeral"}],"messages":[{"role":"user","content":[{"type":"text","text":"x","cache_control":{"type":"ephemeral","ttl":"1h"}}]}]}"#;
        let mut body = not_an_object.to_vec();
        assert!(matches!(
            set_cache_ttl(&mut body, CacheTtl::FiveMinutes, Markerless::TakesTheMember),
            Err(RelayError::BodyShape(BodyMember::CacheControl))
        ));
    }

    #[test]
    fn set_cache_ttl_places_both_plain_spellings_of_a_repeated_marker() {
        let mut body = br#"{"system":[{"type":"text","text":"s","cache_control":{"type":"ephemeral","ttl":"1h"},"cache_control":{"type":"ephemeral","ttl":"1h"}}],"messages":[]}"#.to_vec();
        assert!(
            set_cache_ttl(&mut body, CacheTtl::FiveMinutes, Markerless::TakesTheMember)
                .unwrap()
                .0
        );
        assert_eq!(
            body,
            br#"{"system":[{"type":"text","text":"s","cache_control":{"type":"ephemeral"},"cache_control":{"type":"ephemeral"}}],"messages":[]}"#,
            "whichever spelling a parser keeps carries the policy's TTL"
        );
    }

    fn tier_ttls(body: &[u8]) -> (Option<i64>, Option<i64>) {
        marker_ttls(body).tiers
    }

    fn uniform_ttl(body: &[u8]) -> Option<i64> {
        marker_ttls(body).uniform
    }

    #[test]
    fn tier_ttls_reads_the_deepest_marker_per_tier_and_a_top_level_marker_counts_for_both() {
        let mixed = br#"{"tools":[{"name":"t","cache_control":{"type":"ephemeral"}}],"system":[{"type":"text","text":"a","cache_control":{"type":"ephemeral","ttl":"1h"}}],"messages":[{"role":"user","content":[{"type":"text","text":"x","cache_control":{"type":"ephemeral"}}]},{"role":"assistant","content":[{"type":"text","text":"y","cache_control":{"type":"ephemeral","ttl":"1h"}}]}]}"#;
        assert_eq!(
            tier_ttls(mixed),
            (Some(3_600_000), Some(3_600_000)),
            "the deepest marker of each tier wins: the last system block and the last message"
        );
        let tail_only = br#"{"messages":[{"role":"user","content":[{"type":"text","text":"x","cache_control":{"type":"ephemeral"}}]}]}"#;
        assert_eq!(
            tier_ttls(tail_only),
            (None, Some(300_000)),
            "a marker on the tail alone leaves the static tier unrecorded"
        );
        let top_level = br#"{"cache_control":{"type":"ephemeral"}}"#;
        assert_eq!(tier_ttls(top_level), (Some(300_000), Some(300_000)));
        assert_eq!(tier_ttls(br#"{"messages":[]}"#), (None, None));
        assert_eq!(tier_ttls(b"not json"), (None, None));
    }

    #[test]
    fn uniform_ttl_reads_every_marker_not_the_deepest_per_tier() {
        let mixed = br#"{"tools":[{"name":"t","cache_control":{"type":"ephemeral","ttl":"1h"}}],"system":[{"type":"text","text":"a","cache_control":{"type":"ephemeral"}}],"messages":[{"role":"user","content":[{"type":"text","text":"x","cache_control":{"type":"ephemeral"}}]}]}"#;
        assert_eq!(tier_ttls(mixed), (Some(300_000), Some(300_000)));
        assert_eq!(
            uniform_ttl(mixed),
            None,
            "the hour marker in the tools is above the deepest static marker and still makes the request mixed"
        );
        let hour = br#"{"tools":[{"name":"t","cache_control":{"type":"ephemeral","ttl":"1h"}}],"system":[{"type":"text","text":"a","cache_control":{"type":"ephemeral","ttl":"1h"}}],"messages":[{"role":"user","content":[{"type":"text","text":"x","cache_control":{"type":"ephemeral","ttl":"1h"}}]}]}"#;
        assert_eq!(uniform_ttl(hour), Some(3_600_000));
        assert_eq!(uniform_ttl(br#"{"messages":[]}"#), None);
    }

    #[test]
    fn the_static_tiers_deepest_marker_follows_the_prefix_order_whatever_the_member_order() {
        // The cached prefix runs tools, then system, so the system block's five minutes is the deeper marker
        // even where the body serializes `system` first.
        let system_first = br#"{"system":[{"type":"text","text":"a","cache_control":{"type":"ephemeral"}}],"tools":[{"name":"t","cache_control":{"type":"ephemeral","ttl":"1h"}}],"messages":[]}"#;
        let tools_first = br#"{"tools":[{"name":"t","cache_control":{"type":"ephemeral","ttl":"1h"}}],"system":[{"type":"text","text":"a","cache_control":{"type":"ephemeral"}}],"messages":[]}"#;
        assert_eq!(tier_ttls(system_first).0, Some(300_000));
        assert_eq!(
            tier_ttls(tools_first).0,
            Some(300_000),
            "the usual member order reads the same"
        );
    }

    fn drop_edit(safeguards: SafeguardsEdit) -> NativeEdit<'static> {
        NativeEdit {
            account_uuid: AccountUuidEdit::Keep,
            upstream_model: "claude-sonnet-4-5",
            restore: None,
            diagnostics: None,
            cache_ttl: None,
            markerless: Markerless::TakesTheMember,
            safeguards,
            cut_credit_token: false,
            client_hash: false,
            sign_placeholder: false,
            detach_diagnostics: false,
        }
    }

    /// The recorded first-party body with the member spliced in and re-signed, as a client in auto mode sends it.
    fn stamped_with_safeguards() -> Vec<u8> {
        phoebis_cch::sign(&with_safeguards(fixture_body(BodyFixture::FirstParty))).unwrap()
    }

    #[test]
    fn edit_body_cuts_the_safeguards_member_under_drop_and_restamps() {
        let mut body = stamped_with_safeguards();
        let edits = edit_body(
            &mut body,
            &NativeEdit {
                client_hash: true,
                ..drop_edit(SafeguardsEdit::Drop)
            },
        )
        .expect("the member is cut");
        assert!(edits.cch_restamped);
        let root: serde_json::Value = serde_json::from_slice(&body).expect("the cut body parses");
        assert!(root.get("safeguards").is_none());
        assert_eq!(
            phoebis_cch::sign(&body).unwrap(),
            body,
            "the stamp is current"
        );
        assert!(
            body == fixture_body(BodyFixture::FirstParty),
            "one comma went with the member, so the body is the recording again"
        );
    }

    /// The recorded first-party body naming `u-1` in its identity slot and signed again, as a client signed in to
    /// an account sends it. The raw splice signs nothing, and a stale stamp would stop the drift assertion before
    /// the edit runs.
    fn stamped_with_a_uuid() -> Vec<u8> {
        let mut body = fixture_body(BodyFixture::FirstParty).to_vec();
        assert_eq!(replace_account_uuid(&mut body, "u-1"), Spliced::Replaced);
        phoebis_cch::sign(&body).unwrap()
    }

    /// The members of `metadata.user_id`, decoded from the string the client escapes them in.
    fn user_id_of(body: &[u8]) -> serde_json::Value {
        let root: serde_json::Value = serde_json::from_slice(body).expect("the body parses");
        serde_json::from_str(
            root["metadata"]["user_id"]
                .as_str()
                .expect("user_id is a string"),
        )
        .expect("user_id holds JSON")
    }

    fn blank_edit() -> NativeEdit<'static> {
        NativeEdit {
            account_uuid: AccountUuidEdit::Blank,
            ..drop_edit(SafeguardsEdit::Keep)
        }
    }

    #[test]
    fn blank_empties_the_uuid_keeps_the_other_members_and_re_signs() {
        let sent = stamped_with_a_uuid();
        let mut body = sent.clone();
        let edits = edit_body(
            &mut body,
            &NativeEdit {
                client_hash: true,
                ..blank_edit()
            },
        )
        .expect("a signed body is editable");
        let (before, after) = (user_id_of(&sent), user_id_of(&body));
        assert_eq!(after["account_uuid"], "", "the uuid is blanked");
        assert_eq!(after["device_id"], before["device_id"]);
        assert_eq!(after["session_id"], before["session_id"]);
        assert!(edits.cch_restamped);
        assert_eq!(
            phoebis_cch::sign(&body).unwrap(),
            body,
            "the stamp covers the blank"
        );
        assert!(
            body == fixture_body(BodyFixture::FirstParty),
            "blanked and signed again, the body is the recording again"
        );
    }

    #[test]
    fn blank_on_an_empty_uuid_moves_no_byte_and_re_signs_nothing() {
        let sent = fixture_body(BodyFixture::ApiKey);
        assert_eq!(
            user_id_of(sent)["account_uuid"],
            "",
            "the recording names no account"
        );
        let mut body = sent.to_vec();
        let edits = edit_body(&mut body, &blank_edit()).expect("an unsigned body is editable");
        assert!(!edits.cch_restamped);
        assert!(body == sent, "no byte moved");
    }

    #[test]
    fn blank_on_a_body_without_metadata_and_on_a_user_id_without_the_key_leaves_the_body_as_sent() {
        for sent in [
            br#"{"model":"claude-sonnet-4-5","messages":[]}"#.as_slice(),
            br#"{"model":"claude-sonnet-4-5","metadata":{"user_id":"{\"device_id\":\"d-1\",\"session_id\":\"s-1\"}"},"messages":[]}"#.as_slice(),
        ] {
            let mut body = sent.to_vec();
            edit_body(&mut body, &blank_edit())
                .expect("an API-key leg sends a body without the member");
            assert_eq!(body, sent);
        }
    }

    /// A decoded `user_id` that ends inside the uuid's value on an escaped backslash: the raw bytes end `\\"`, where
    /// the pair's second backslash and the member's own closing quote read as the value's `\"`.
    #[test]
    fn blank_on_a_user_id_ending_in_an_escaped_backslash_leaves_the_body_well_formed() {
        let sent = br#"{"model":"claude-sonnet-4-5","metadata":{"user_id":"{\"account_uuid\":\"abc\\"},"messages":[]}"#;
        serde_json::from_slice::<serde_json::Value>(sent).expect("the body as sent parses");
        let mut body = sent.to_vec();
        edit_body(&mut body, &blank_edit())
            .expect("an API-key leg sends a body whose uuid it cannot find");
        serde_json::from_slice::<serde_json::Value>(&body).unwrap_or_else(|e| {
            panic!(
                "the edited body parses ({e}): {}",
                String::from_utf8_lossy(&body)
            )
        });
        assert_eq!(body, sent);
    }

    #[test]
    fn edit_body_keeps_the_member_under_keep() {
        let stamped = stamped_with_safeguards();
        let mut body = stamped.clone();
        edit_body(
            &mut body,
            &NativeEdit {
                client_hash: true,
                ..drop_edit(SafeguardsEdit::Keep)
            },
        )
        .expect("editable");
        assert!(body == stamped, "no byte moved");
    }

    #[test]
    fn edit_body_refuses_a_present_member_the_walk_cannot_reach() {
        let spliced = String::from_utf8(with_safeguards(fixture_body(BodyFixture::Oauth))).unwrap();
        let escaped = spliced
            .replacen(r#""safeguards""#, r#""safeg\u0075ards""#, 1)
            .into_bytes();
        assert!(
            escaped.windows(6).any(|w| w == br"\u0075"),
            "the escape is in the raw bytes"
        );
        let root: serde_json::Value = serde_json::from_slice(&escaped).unwrap();
        assert!(
            root.get("safeguards").is_some(),
            "the decoder reads the escaped key as the plain one"
        );
        let mut body = escaped.clone();
        assert!(matches!(
            edit_body(&mut body, &drop_edit(SafeguardsEdit::Drop)),
            Err(RelayError::BodyShape(BodyMember::Safeguards))
        ));

        let twice = spliced
            .replacen(r#""stream":"#, r#""safeguards":[],"stream":"#, 1)
            .into_bytes();
        let mut body = twice;
        assert!(matches!(
            edit_body(&mut body, &drop_edit(SafeguardsEdit::Drop)),
            Err(RelayError::BodyShape(BodyMember::Repeated(
                RepeatedMember::Safeguards
            )))
        ));

        let without = fixture_body(BodyFixture::Oauth);
        let mut body = without.to_vec();
        edit_body(&mut body, &drop_edit(SafeguardsEdit::Drop)).expect("nothing to cut");
        assert!(body == without);
    }

    #[test]
    fn a_member_in_a_body_the_decoder_refuses_is_cut_or_refused_never_passed_through() {
        let surrogate = String::from_utf8(fixture_body(BodyFixture::Oauth).to_vec())
            .unwrap()
            .replacen(r#""text":""#, r#""text":"\udc00"#, 1);
        assert!(
            serde_json::from_slice::<serde_json::Value>(surrogate.as_bytes()).is_err(),
            "a lone surrogate escape is one the decoder refuses"
        );
        let spliced = with_safeguards(surrogate.as_bytes());

        let mut body = spliced.clone();
        edit_body(&mut body, &drop_edit(SafeguardsEdit::Drop)).expect("the member is cut");
        assert!(
            body == surrogate.as_bytes(),
            "the member left with one comma"
        );

        let escaped = String::from_utf8(spliced)
            .unwrap()
            .replacen(r#""safeguards""#, r#""safeg\u0075ards""#, 1)
            .into_bytes();
        let mut body = escaped;
        assert!(matches!(
            edit_body(&mut body, &drop_edit(SafeguardsEdit::Drop)),
            Err(RelayError::BodyShape(BodyMember::Safeguards))
        ));
    }

    /// The digits a client writes after `cch=` over `body` as it serialized it, hashed from the bytes alone so a
    /// stamp `find_cch` cannot reach is hashed too.
    fn client_stamp(body: &[u8]) -> String {
        let at = find(body, b"cch=").expect("a stamped body") + 4;
        let mut zeroed = body.to_vec();
        zeroed[at..at + CCH_DIGITS].copy_from_slice(b"00000");
        let view = phoebis_cch::normalize(&zeroed).expect("the body parses");
        format!(
            "{:05x}",
            xxhash_rust::xxh64::xxh64(&view, phoebis_cch::SEED) & 0xF_FFFF
        )
    }

    fn carried_stamp(body: &[u8]) -> String {
        let at = find(body, b"cch=").expect("a stamped body") + 4;
        String::from_utf8(body[at..at + CCH_DIGITS].to_vec()).unwrap()
    }

    /// The recorded first-party body with the member, its billing line under a `text` key spelled with an
    /// escape, stamped as a client serializing that spelling stamps it.
    fn escaped_stamp_with_safeguards() -> Vec<u8> {
        let mut body = String::from_utf8(with_safeguards(fixture_body(BodyFixture::FirstParty)))
            .unwrap()
            .replacen(
                r#""text":"x-anthropic-billing-header"#,
                r#""te\u0078t":"x-anthropic-billing-header"#,
                1,
            )
            .into_bytes();
        let at = find(&body, b"cch=").unwrap() + 4;
        let stamp = client_stamp(&body);
        body[at..at + CCH_DIGITS].copy_from_slice(stamp.as_bytes());
        body
    }

    /// The client hashes the first text of its first non-meta user message, and the meta flag never reaches the
    /// wire: a slash command run before the first prompt lands its blocks ahead of the prompt in one wire message,
    /// and the command's own block is the anchor, behind a reminder and a caveat and ahead of the output and the
    /// prompt. Measured on 2.1.292 from a captured body.
    #[test]
    fn a_suffix_anchored_on_a_command_block_ahead_of_the_prompt_reproduces() {
        let blocks = [
            "<system-reminder>\nCodebase and user instructions are shown below.</system-reminder>",
            "<local-command-caveat>Caveat: the messages below were generated by the user while running local commands.</local-command-caveat>",
            "<command-name>/model</command-name>\n<command-message>model</command-message>\n<command-args></command-args>",
            "<local-command-stdout>Set model to claude-opus-5-5</local-command-stdout>",
            "hi",
        ];
        let units = |text: &str| {
            let u: Vec<u16> = text.encode_utf16().collect();
            let at = |i: usize| u.get(i).copied().unwrap_or(b'0' as u16);
            [at(4), at(7), at(20)]
        };
        let body_with = |version: &str| {
            let content: Vec<serde_json::Value> = blocks
                .iter()
                .map(|t| serde_json::json!({"type": "text", "text": t}))
                .collect();
            serde_json::to_vec(&serde_json::json!({
                "model": "claude-opus-5-5",
                "system": [{"type": "text", "text": format!("x-anthropic-billing-header: cc_version={version}; cc_entrypoint=cli; cch=00000;")}],
                "messages": [{"role": "user", "content": content}]
            }))
            .unwrap()
        };
        let suffix_of = |text: &str| {
            crate::billing::cc_version("2.1.292", units(text))
                .rsplit('.')
                .next()
                .unwrap()
                .to_string()
        };
        let anchored = body_with(&crate::billing::cc_version("2.1.292", units(blocks[2])));
        let facts = crate::facts::BodyFacts::read(&anchored);
        assert_eq!(facts.prompt_units.len(), 5, "one candidate per text block");
        assert_eq!(
            version_drift(
                facts.cc_version.as_deref(),
                VersionCheck {
                    client_version: "2.1.292",
                    prompt_units: &facts.prompt_units,
                }
            ),
            None,
            "the command block's suffix reproduces"
        );
        let taken: Vec<String> = blocks.iter().map(|t| suffix_of(t)).collect();
        let foreign = ["000", "111", "222", "333", "444", "555"]
            .into_iter()
            .find(|s| !taken.iter().any(|t| t == s))
            .unwrap();
        let foreign = body_with(&format!("2.1.292.{foreign}"));
        let facts = crate::facts::BodyFacts::read(&foreign);
        assert_eq!(
            version_drift(
                facts.cc_version.as_deref(),
                VersionCheck {
                    client_version: "2.1.292",
                    prompt_units: &facts.prompt_units,
                }
            ),
            Some(DriftKind::VersionSuffix),
            "a suffix no block reproduces is drift"
        );
    }

    #[test]
    fn a_stamp_the_raw_walk_cannot_reach_is_refused_at_admissions_read() {
        let sent = escaped_stamp_with_safeguards();
        assert!(
            phoebis_cch::find_cch(&sent).is_none(),
            "the raw walk misses the stamp"
        );
        assert!(
            matches!(
                stamp_of(&TopLevelMembers::read(&sent)),
                Err(RelayError::BodyShape(BodyMember::BillingStamp))
            ),
            "the decoded walk reads the stamp the raw walk misses"
        );
        let root: serde_json::Value = serde_json::from_slice(&sent).unwrap();
        assert!(
            root["system"][0]["text"]
                .as_str()
                .is_some_and(|text| text.contains("cch=")),
            "a decoder reads the billing line under the escaped key"
        );
        // Hashed without the relay: the client's digits hold for the bytes it sent, and the bytes the cut leaves
        // need others, which no restamp writes since none reaches the stamp.
        let mut cut = sent.clone();
        phoebis_cch::remove_top_level_member(&mut cut, "safeguards").expect("the member is there");
        assert_eq!(
            (
                carried_stamp(&sent),
                client_stamp(&sent),
                client_stamp(&cut)
            ),
            ("7c7db".into(), "7c7db".into(), "00eea".into())
        );
    }

    #[test]
    fn a_lone_surrogate_beside_an_escaped_cch_is_refused_before_anything_is_sent() {
        let sent = br#"{"model":"m","system":[{"type":"text","text":"x-anthropic-billing-header: v=1 \udc00 cch\u003d01234;"}],"messages":[]}"#;
        assert!(
            phoebis_cch::find_cch(sent).is_none(),
            "the raw walk misses the stamp"
        );
        assert!(
            matches!(
                stamp_of(&TopLevelMembers::read(sent)),
                Err(RelayError::BodyShape(BodyMember::BillingStamp))
            ),
            "the decoded walk reads the stamp beside the lone surrogate"
        );
    }

    /// The recorded first-party body with `stamps` in place of its one `cch=` field.
    fn a_line_stamped(stamps: &str) -> Vec<u8> {
        let native = fixture_body(BodyFixture::FirstParty);
        let field = format!("cch={};", carried_stamp(native));
        String::from_utf8(native.to_vec())
            .unwrap()
            .replacen(&field, stamps, 1)
            .into_bytes()
    }

    /// `find_cch` skips the uppercase stamp and reads the placeholder behind it, which vouches for nothing the
    /// first one claims.
    #[test]
    fn a_placeholder_behind_a_stamp_find_cch_cannot_read_is_drift() {
        let body = a_line_stamped("cch=9B244; cch=00000;");
        assert!(matches!(drift(&body), Ok(Some(DriftKind::Hash))));
    }

    /// The second stamp would travel unverified behind a placeholder honoured as the line's only one.
    #[test]
    fn a_placeholder_ahead_of_a_second_stamp_is_drift() {
        let body = a_line_stamped("cch=00000; cch=abcde;");
        assert!(matches!(drift(&body), Ok(Some(DriftKind::Hash))));
    }
}
