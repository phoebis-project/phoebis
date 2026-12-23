//! The read of a request's body, for the paragraphs "The content coding" and "The body is read under its bounds" of the
//! section "Admission" of `docs/site/relay.md`.

use axum::body::Body;
use axum::http::{header, header::CONTENT_ENCODING, HeaderMap};
use bytes::Bytes;
use phoebis_bus::Kind;
use phoebis_store::ApiKeyRow;
use phoebis_transport::decode::{decoder, request_encoding, Encoding};
use phoebis_transport::TransportError;

use super::Relay;
use crate::budget::{ReadPermit, Reservation};
use crate::errors::{body_budget_exhausted, key_body_reads, relay_failure, Failure};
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

    /// The coding, the key's read slot and the body's reservation, ahead of the read. Answers whether the body is gzip.
    pub(super) fn reserve_read(
        &self,
        headers: &HeaderMap,
        key: &ApiKeyRow,
        kind: Kind,
        read_permit: &mut Option<ReadPermit>,
        reservation: &mut Option<Reservation>,
    ) -> Result<bool, Failure> {
        let Some(coding) = request_coding(headers) else {
            return Err(relay_failure(&RelayError::UnsupportedEncoding));
        };
        let client_gzip = coding == Encoding::Gzip;
        // The bodies arriving on a key and the bytes of them the process holds are bounded before the read, so
        // a flood of slow or large bodies is refused rather than buffered. A probe's body is the router's own
        // and already in memory, so it takes neither and has no deadline to keep.
        match kind {
            Kind::Probe => {}
            Kind::CountTokens | Kind::Inference => {
                let Some(permit) = self
                    .body_reads
                    .try_acquire(&key.id, self.limits.key_body_reads)
                else {
                    return Err(key_body_reads());
                };
                *read_permit = Some(permit);
                *reservation = Some(self.reserve_body(headers)?);
            }
        }
        Ok(client_gzip)
    }

    /// The body off the wire and, for a gzip one, inflated.
    pub(super) async fn read_body(
        &self,
        body: Body,
        client_gzip: bool,
        kind: Kind,
        read_permit: &mut Option<ReadPermit>,
        reservation: &mut Option<Reservation>,
    ) -> Result<Bytes, Failure> {
        // A caller that stops sending holds a task and a buffer for nothing, so the read has its own deadline,
        // under the stream's idle bound.
        let read = axum::body::to_bytes(body, self.limits.max_request_bytes);
        let read = match kind {
            Kind::Probe => Ok(read.await),
            Kind::CountTokens | Kind::Inference => {
                tokio::time::timeout(self.limits.body_read_timeout, read).await
            }
        };
        drop(read_permit.take());
        let raw = read_outcome(read).map_err(|error| relay_failure(&error))?;
        if let Some(reservation) = reservation {
            // The declared length frames the body and the per-body bound caps a chunked one, so the read never
            // holds more than was reserved: this only shrinks, and a shrink never fails.
            let shrunk = reservation.resize(raw.len() as u64);
            debug_assert!(shrunk.is_ok(), "the read outgrew its reservation");
        }
        if !client_gzip {
            return Ok(raw);
        }
        // Every later read of the request, the edits and the stamp included, sees the plaintext with the client's
        // tail after the JSON in place, as an identity body is seen.
        let bound = self.limits.max_request_bytes;
        if let Some(reservation) = reservation {
            // The inflated worst case is reserved before a byte is inflated: a budget that cannot grant it
            // refuses here, never after the decoder has already allocated it.
            if reservation.resize(bound as u64).is_err() {
                return Err(body_budget_exhausted());
            }
        }
        let plain = inflate_request(&raw, bound).map_err(|error| relay_failure(&error))?;
        // Once the shrink below counts the inflated bytes alone, the compressed copy kept to the end of this function
        // would hold up to the per-body bound the budget no longer sees.
        drop(raw);
        if let Some(reservation) = reservation {
            // The inflated bytes are what the bound and the budget measure from here, and a shrink never fails.
            let shrunk = reservation.resize(plain.len() as u64);
            debug_assert!(shrunk.is_ok(), "the inflated body outgrew its reservation");
        }
        Ok(Bytes::from(plain))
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
fn request_coding(headers: &HeaderMap) -> Option<Encoding> {
    let mut lines = headers.get_all(CONTENT_ENCODING).iter();
    match (lines.next(), lines.next()) {
        (None, _) => Some(Encoding::Identity),
        (Some(line), None) => request_encoding(Some(line.to_str().ok()?)).ok(),
        (Some(_), Some(_)) => None,
    }
}

/// A gzip request body inflated within `bound`, the per-body bound the read held the compressed bytes to: past
/// it is the 413 an oversize body is, and anything else the decoder refuses is a body that is not gzip.
fn inflate_request(raw: &[u8], bound: usize) -> Result<Vec<u8>, RelayError> {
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
