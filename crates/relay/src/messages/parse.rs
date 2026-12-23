//! The check for a repeated member, for the paragraph "A body holding more than 1,000,000 elements" of the section
//! "Admission" of `docs/site/relay.md`.

use crate::body::RepeatedMember;
use crate::{BodyMember, RelayError};

/// The refusal of the first member admission finds spelled twice: a top-level member, then the billing line's `text`,
/// then `metadata.user_id`. A top-level member is refused as `RelayError::RepeatedTopLevelMember`.
pub(super) fn repeated_member(
    members: &phoebis_cch::TopLevelMembers<'_>,
) -> Result<Option<RelayError>, phoebis_cch::CchError> {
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
