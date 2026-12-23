//! The read of a request's body, for the paragraphs "The content coding" and "The body is read under its bounds" of the
//! section "Admission" of `docs/site/relay.md`.

use axum::http::{header, header::CONTENT_ENCODING, HeaderMap};
use bytes::Bytes;
use phoebis_transport::decode::{decoder, request_encoding, Encoding};
use phoebis_transport::TransportError;

use super::Relay;
use crate::budget::Reservation;
use crate::errors::{body_budget_exhausted, relay_failure, Failure};
use crate::RelayError;

/// The declared body length, when the caller sent one the relay can read; a chunked body has none.
fn content_length(headers: &HeaderMap) -> Option<usize> {
    headers
        .get(header::CONTENT_LENGTH)?
        .to_str()
        .ok()?
        .trim()
        .parse()
        .ok()
}

impl Relay {
    /// The byte budget's reservation for a body still to read. A declared length past the per-body bound is refused
    /// ahead of it.
    pub(crate) fn reserve_body(&self, headers: &HeaderMap) -> Result<Reservation, Failure> {
        let bound = self.limits.max_request_bytes;
        let declared = content_length(headers);
        if declared.is_some_and(|length| length > bound) {
            return Err(relay_failure(&RelayError::BodyTooLarge));
        }
        // A chunked body may run to the per-body bound, so it holds that much until it has been read.
        self.body_budget
            .try_reserve(declared.unwrap_or(bound) as u64)
            .ok_or_else(body_budget_exhausted)
    }
}

/// A body read's bytes, or the error its failure is answered with: its deadline, the per-body bound, or a body that
/// ended early.
pub(crate) fn read_outcome(
    read: Result<Result<Bytes, axum::Error>, tokio::time::error::Elapsed>,
) -> Result<Bytes, RelayError> {
    match read {
        Ok(Ok(raw)) => Ok(raw),
        Err(_) => Err(RelayError::BodyTimeout),
        Ok(Err(error)) => {
            // axum wraps the limit and the body's own failure in one type. Only the limit is the caller's request
            // being too large, and the rest is the caller leaving before its body was complete.
            let too_large = error
                .into_inner()
                .downcast::<http_body_util::LengthLimitError>()
                .is_ok();
            Err(if too_large {
                RelayError::BodyTooLarge
            } else {
                RelayError::BodyIncomplete
            })
        }
    }
}

/// The coding of the caller's body, `None` for one the relay refuses: a token other than `gzip` or `identity`, a
/// value that is not visible ASCII, or more than one line, which leaves the coding ambiguous.
pub(super) fn request_coding(headers: &HeaderMap) -> Option<Encoding> {
    let mut lines = headers.get_all(CONTENT_ENCODING).iter();
    match (lines.next(), lines.next()) {
        (None, _) => Some(Encoding::Identity),
        (Some(line), None) => request_encoding(Some(line.to_str().ok()?)).ok(),
        (Some(_), Some(_)) => None,
    }
}

/// A gzip request body inflated within `bound`, the per-body bound the read held the compressed bytes to: past
/// it is the 413 an oversize body is, and anything else the decoder refuses is a body that is not gzip.
pub(super) fn inflate_request(raw: &[u8], bound: usize) -> Result<Vec<u8>, RelayError> {
    let refused = |error: TransportError| match error {
        TransportError::TooLarge(_) => RelayError::BodyTooLarge,
        _ => RelayError::BodyNotGzip,
    };
    let mut decoder = decoder(Encoding::Gzip);
    let mut plain = Vec::new();
    decoder.feed_into(&mut plain, raw, bound).map_err(refused)?;
    decoder.finish_into(&mut plain, bound).map_err(refused)?;
    Ok(plain)
}

#[cfg(test)]
mod tests {
    use axum::http::HeaderValue;

    use super::*;

    #[test]
    fn a_request_with_no_content_encoding_line_is_identity() {
        assert_eq!(request_coding(&HeaderMap::new()), Some(Encoding::Identity));
    }

    #[test]
    fn two_content_encoding_lines_leave_the_coding_ambiguous_and_are_refused() {
        let mut headers = HeaderMap::new();
        headers.append(CONTENT_ENCODING, HeaderValue::from_static("gzip"));
        headers.append(CONTENT_ENCODING, HeaderValue::from_static("gzip"));
        assert_eq!(request_coding(&headers), None);
    }

    #[test]
    fn a_content_encoding_value_that_is_not_visible_ascii_is_refused() {
        // A no-break space after `gzip` decodes as UTF-8 and trims away, so only the visible-ASCII rule refuses
        // it.
        let mut headers = HeaderMap::new();
        headers.insert(
            CONTENT_ENCODING,
            HeaderValue::from_bytes(b"gzip\xc2\xa0").unwrap(),
        );
        assert_eq!(request_coding(&headers), None);
    }

    #[test]
    fn a_plain_body_labelled_gzip_is_not_gzip() {
        assert!(matches!(
            inflate_request(br#"{"model":"claude-sonnet-4-5"}"#, 1 << 20),
            Err(RelayError::BodyNotGzip)
        ));
    }

    #[test]
    fn a_truncated_gzip_stream_is_not_gzip() {
        let plain = vec![b'x'; 8 << 10];
        let whole = phoebis_transport::encode::gzip(&plain);
        assert_eq!(inflate_request(&whole, 1 << 20).unwrap(), plain);
        assert!(matches!(
            inflate_request(&whole[..whole.len() - 4], 1 << 20),
            Err(RelayError::BodyNotGzip)
        ));
    }
}
