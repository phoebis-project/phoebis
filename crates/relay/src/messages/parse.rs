//! The checks around the parse of a request's body, for the paragraph "A body holding more than 1,000,000 elements" of
//! the section "Admission" of `docs/site/relay.md`.

use phoebis_cch::{CchError, TopLevelMembers};

use super::{Relay, Trace};
use crate::body::RepeatedMember;
use crate::budget::Reservation;
use crate::errors::{body_budget_exhausted, body_over_budget, relay_failure, Failure};
use crate::facts::{element_count, reserved_first_key, MAX_BODY_ELEMENTS, TREE_BYTES_PER_ELEMENT};
use crate::{BodyMember, RelayError};

impl Relay {
    /// The checks on the body's bytes ahead of its parse, and the budget's reservation for the tree. `reserved` is
    /// whether the body itself holds a reservation, which a probe's does not.
    pub(super) fn reserve_tree(
        &self,
        raw: &[u8],
        reserved: bool,
    ) -> Result<Option<Reservation>, Failure> {
        // A body of many tiny elements builds a tree far larger than itself, so the count is read off the bytes
        // before the first parse.
        let elements = element_count(raw, MAX_BODY_ELEMENTS);
        if elements > MAX_BODY_ELEMENTS {
            return Err(relay_failure(&RelayError::BodyTooManyElements));
        }
        // The parser reads an object whose first key is serde_json's private `RawValue` key as the JSON of that
        // key's string, so the tree that the later checks read would differ from the bytes that leave.
        if reserved_first_key(raw) {
            return Err(relay_failure(&RelayError::BodyReservedKey));
        }
        if !reserved {
            return Ok(None);
        }
        // The parsed tree is held from here to the guardrail step, across the catalog's lookup, so the budget
        // counts it before it is built and a budget that cannot grant it refuses here.
        let tree_bytes = elements as u64 * TREE_BYTES_PER_ELEMENT;
        // The body's reservation holds `raw.len()` here, after the shrinks of the read. Above the whole budget no
        // wait makes room for the body and its tree, so the refusal is for good.
        if raw.len() as u64 + tree_bytes > self.limits.body_budget_bytes {
            return Err(body_over_budget());
        }
        self.body_budget
            .try_reserve(tree_bytes)
            .map(Some)
            .ok_or_else(body_budget_exhausted)
    }

    /// The ledger's standing, the repeated members and a body that the parse could not read, in this order.
    pub(super) fn judge_standing(
        &self,
        trace: &Trace,
        members: &TopLevelMembers<'_>,
        parsed: bool,
    ) -> Result<(), RelayError> {
        // Read after the body, so the refusal's row carries the request's shape, and before the first fact is
        // published, so no probe is paid for and no request is accepted that the ledger cannot record while its
        // writer is behind. The refusal's own facts go best-effort: the bus queue fills behind a writer that
        // stopped draining, and a 503 that waited for it would hold the very client it is meant to release.
        let behind = self.ledger_standing(trace, true);
        // Each top-level member is refused where the body spells it twice: admission and the body edit act on the
        // first spelling of a member, and a last-wins parser upstream would act on the second, which reaches the
        // wire untouched. The billing line's path counts as well: the drift check and its placeholder exemption
        // read the first `system` and the first `text` of its first block, so a second spelling would carry a hash
        // nothing verified. So does `metadata.user_id`, the one `metadata` member the relay reads and splices the
        // account into. Refused whole rather than repaired: the caller's body is not edited on its way through. A
        // scan that could not finish proves nothing about the members past where it stopped, so it refuses as
        // well. Behind them a body that the parse cannot read is refused: the walk checks no grammar, so each later
        // reader of it would meet bytes that no parser read.
        let repeated = repeated_member(members);
        if behind {
            return Err(RelayError::LedgerBehind);
        }
        match repeated {
            Ok(Some(error)) => Err(error),
            Err(CchError::TooDeep(_)) => Err(RelayError::BodyTooDeep),
            Err(error) => Err(RelayError::Cch(error)),
            Ok(None) if parsed => Ok(()),
            Ok(None) => Err(RelayError::UnreadableBody),
        }
    }
}

/// The refusal of the first member admission finds spelled twice: a top-level member, then the billing line's `text`,
/// then `metadata.user_id`. A top-level member is refused as `RelayError::RepeatedTopLevelMember`.
fn repeated_member(members: &TopLevelMembers<'_>) -> Result<Option<RelayError>, CchError> {
    let refusal = |member| RelayError::BodyShape(BodyMember::Repeated(member));
    if let Some(key) = members.first_repeated_top_level_member()? {
        return Ok(Some(RelayError::RepeatedTopLevelMember(key)));
    }
    if members.first_system_block_member_count("text")? > 1 {
        return Ok(Some(refusal(RepeatedMember::BillingLine)));
    }
    Ok(members
        .repeated_member_within("metadata", &["user_id"])?
        .map(|_| refusal(RepeatedMember::MetadataUserId)))
}
