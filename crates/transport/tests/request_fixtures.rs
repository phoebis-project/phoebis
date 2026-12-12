use std::pin::Pin;
use std::task::{Context, Poll};

use bytes::Bytes;
use fake_upstream::parse_head;
use phoebis_profile::fixtures::{control_head, inference_head, ControlFixture, FixtureKind};
use phoebis_transport::request::{write_request, RawRequest, WriteProgress};

async fn roundtrip(raw: &[u8]) {
    let (line, headers) = parse_head(raw);
    let (method, rest) = line.split_once(' ').unwrap();
    let target = rest.trim_end_matches(" HTTP/1.1").to_string();
    let req = RawRequest {
        method: Box::leak(method.to_string().into_boxed_str()),
        target,
        headers,
        body: Bytes::new(),
    };
    let head_len = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
    let mut wire = Vec::new();
    write_request(&mut wire, &req, None)
        .await
        .expect("a Vec takes the whole request");
    assert_eq!(wire, &raw[..head_len]);
}

#[tokio::test]
async fn inference_heads_serialize_byte_identical() {
    for k in [
        FixtureKind::OauthNonFirstParty,
        FixtureKind::OauthFirstParty,
        FixtureKind::ApiKey,
        FixtureKind::Hello,
    ] {
        roundtrip(inference_head(k)).await;
    }
}

#[tokio::test]
async fn control_heads_serialize_byte_identical() {
    for k in [
        ControlFixture::Token,
        ControlFixture::TokenCode,
        ControlFixture::Profile,
        ControlFixture::Roles,
        ControlFixture::Usage,
    ] {
        roundtrip(control_head(k)).await;
    }
}

/// Takes every byte offered up to `limit`, then fails; `fail_flush` fails the flush instead of a write.
struct Budget {
    limit: usize,
    taken: Vec<u8>,
    fail_flush: bool,
}

impl Budget {
    fn new(limit: usize, fail_flush: bool) -> Budget {
        Budget {
            limit,
            taken: Vec::new(),
            fail_flush,
        }
    }
}

impl tokio::io::AsyncWrite for Budget {
    fn poll_write(
        mut self: Pin<&mut Self>,
        _: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        if self.taken.len() >= self.limit {
            return Poll::Ready(Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "budget",
            )));
        }
        let n = buf.len().min(self.limit - self.taken.len());
        self.taken.extend_from_slice(&buf[..n]);
        Poll::Ready(Ok(n))
    }
    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        if self.fail_flush {
            Poll::Ready(Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "flush",
            )))
        } else {
            Poll::Ready(Ok(()))
        }
    }
    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

#[tokio::test]
async fn every_write_failure_reports_the_progress_it_reached() {
    let req = RawRequest {
        method: "POST",
        target: "/v1/messages".into(),
        headers: vec![("Host".into(), "api.anthropic.com".into())],
        body: Bytes::from_static(b"0123456789"),
    };
    let mut wire = Vec::new();
    write_request(&mut wire, &req, None)
        .await
        .expect("a Vec takes the whole request");
    let head = wire.len() - req.body.len();
    let cases = [
        (head + 3, false, WriteProgress::Unsent),
        (head + req.body.len(), true, WriteProgress::Written),
    ];
    for (limit, fail_flush, want) in cases {
        let mut w = Budget::new(limit, fail_flush);
        let err = write_request(&mut w, &req, None)
            .await
            .expect_err("the writer fails");
        assert_eq!(err.progress, want, "limit {limit}");
        if want == WriteProgress::Written {
            assert_eq!(w.taken, wire, "the head and then the body, every byte");
        }
    }
    let mut w = Budget::new(usize::MAX, false);
    write_request(&mut w, &req, None)
        .await
        .expect("a healthy writer succeeds");
}

#[tokio::test]
async fn a_head_that_would_split_is_refused_with_nothing_written() {
    let request = |name: &str, value: &str| RawRequest {
        method: "GET",
        target: "/v1/models".into(),
        headers: vec![
            ("Host".into(), "api.anthropic.com".into()),
            (name.into(), value.into()),
        ],
        body: Bytes::new(),
    };
    for (name, value) in [
        ("x-api-key", "key-part\rkey-tail"),
        ("x-api-key", "key-part\nkey-tail"),
        ("x-api-key", "key-part\0key-tail"),
        ("x-api\nkey", "key-part"),
    ] {
        let mut w = Budget::new(usize::MAX, false);
        let err = write_request(&mut w, &request(name, value), None)
            .await
            .expect_err("a head that would split is refused");
        assert_eq!(err.progress, WriteProgress::Unsent, "{name:?}: {value:?}");
        assert!(
            w.taken.is_empty(),
            "nothing is written for {name:?}: {value:?}"
        );
    }
    let mut w = Budget::new(usize::MAX, false);
    let err = write_request(&mut w, &request("x-api-key", "key-part\nkey-tail"), None)
        .await
        .expect_err("a value with a line feed is refused");
    let text = err.error.to_string();
    assert!(text.contains("x-api-key"), "{text}");
    assert!(
        !text.contains("key-part") && !text.contains("key-tail"),
        "{text}"
    );
}

#[tokio::test]
async fn a_head_whose_value_holds_a_tab_is_written() {
    let req = RawRequest {
        method: "GET",
        target: "/v1/models".into(),
        headers: vec![
            ("Host".into(), "api.anthropic.com".into()),
            ("x-api-key".into(), "key-part\tkey-tail".into()),
        ],
        body: Bytes::new(),
    };
    let mut w = Budget::new(usize::MAX, false);
    write_request(&mut w, &req, None)
        .await
        .expect("a tab is written as given");
    assert_eq!(
        w.taken,
        b"GET /v1/models HTTP/1.1\r\nHost: api.anthropic.com\r\nx-api-key: key-part\tkey-tail\r\n\r\n"
    );
}
