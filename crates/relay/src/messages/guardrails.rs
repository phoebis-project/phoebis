//! The request's headers as the guardrails read them, for the paragraph "Then every guardrail" of the section
//! "Admission" of `docs/site/relay.md`.

use axum::http::HeaderMap;
use phoebis_guardrails::HeaderLookup;

use crate::casing::OriginalHead;
use crate::headers::{sent_lines, values_named};

/// The live request's headers as the guardrail evaluator reads them: each line under a name among the lines that the
/// outbound head is built from, absent where the request carries none, and never unknown.
pub(super) struct HeaderMapLookup<'a>(Vec<(&'a str, &'a str)>);

impl<'a> HeaderMapLookup<'a> {
    pub(super) fn new(caller: &'a HeaderMap, original: Option<&'a OriginalHead>) -> Self {
        HeaderMapLookup(sent_lines(caller, original))
    }
}

impl HeaderLookup for HeaderMapLookup<'_> {
    fn values(&self, name: &str) -> Option<Vec<&str>> {
        Some(values_named(&self.0, name).collect())
    }
}
