use std::sync::Arc;

use bytes::BytesMut;
use phoebis_transport::response::{
    framing, keep_alive, read_head, BodyReader, Framing, ResponseHead,
};
use phoebis_transport::TransportError;
use tokio::io::duplex;
use tokio::io::AsyncWriteExt;
use tokio::sync::Notify;

async fn collect(raw: &'static [u8]) -> Vec<Vec<u8>> {
    let (mut tx, mut rx) = duplex(64);
    tokio::spawn(async move {
        tx.write_all(raw).await.unwrap();
    });
    let mut buf = BytesMut::new();
    let head = read_head(&mut rx, &mut buf).await.unwrap();
    let f = framing(&head).unwrap();
    let mut body = BodyReader::new(rx, buf, f);
    let mut chunks = Vec::new();
    while let Some(c) = body.next_chunk().await.unwrap() {
        chunks.push(c.to_vec());
    }
    chunks
}

/// A 200 head that holds `lines` in their order.
fn head(lines: &[(&str, &str)]) -> ResponseHead {
    ResponseHead {
        status: 200,
        headers: lines
            .iter()
            .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
            .collect(),
    }
}

/// `keep_alive` under the framing that `head` itself gives, as each caller reads it. A head that frames no body keeps
/// no connection, since each caller drops the connection of such an answer.
fn kept(head: &ResponseHead) -> bool {
    framing(head).is_ok_and(|framing| keep_alive(head, &framing))
}

#[tokio::test]
async fn chunked_body_streams_payload_before_the_terminator_arrives() {
    let (mut tx, mut rx) = duplex(256);
    let gate = Arc::new(Notify::new());
    let writer_gate = gate.clone();
    tokio::spawn(async move {
        tx.write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n")
            .await
            .unwrap();
        writer_gate.notified().await;
        tx.write_all(b"6\r\n world\r\n0\r\n\r\n").await.unwrap();
    });
    let mut buf = BytesMut::new();
    let head = read_head(&mut rx, &mut buf).await.unwrap();
    let mut body = BodyReader::new(rx, buf, framing(&head).unwrap());
    let first = body
        .next_chunk()
        .await
        .unwrap()
        .expect("payload arrives before the terminator is written");
    assert!(!first.is_empty());
    gate.notify_one();
    let mut all = first.to_vec();
    while let Some(c) = body.next_chunk().await.unwrap() {
        all.extend_from_slice(&c);
    }
    assert_eq!(all, b"hello world");
}

#[tokio::test]
async fn sse_events_split_across_chunks_arrive_in_order() {
    // 0x16 is the 22 bytes of the first fragment, 0xd the 13 bytes of the second.
    let raw = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n16\r\nevent: ping\ndata: {\"ty\r\nd\r\npe\":\"ping\"}\n\n\r\n0\r\n\r\n";
    let chunks = collect(raw).await;
    assert_eq!(
        chunks.concat(),
        b"event: ping\ndata: {\"type\":\"ping\"}\n\n"
    );
}

#[test]
fn framing_prefers_chunked_over_content_length() {
    let head = phoebis_transport::response::ResponseHead {
        status: 200,
        headers: vec![
            ("Content-Length".into(), "5".into()),
            ("Transfer-Encoding".into(), "chunked".into()),
        ],
    };
    assert!(matches!(framing(&head), Ok(Framing::Chunked)));
}

#[test]
fn chunked_is_read_as_a_token_of_any_transfer_encoding_line() {
    let on_a_second_line = head(&[
        ("Transfer-Encoding", "gzip"),
        ("Transfer-Encoding", "chunked"),
    ]);
    assert!(
        matches!(framing(&on_a_second_line), Ok(Framing::Chunked)),
        "chunked on the second line"
    );
    let inside_a_token = head(&[("Transfer-Encoding", "x-chunked"), ("Content-Length", "5")]);
    assert!(
        matches!(framing(&inside_a_token), Ok(Framing::ContentLength(5))),
        "the word inside another token"
    );
}

#[test]
fn content_length_lines_that_name_no_one_number_frame_no_body() {
    let two_numbers = head(&[("Content-Length", "5"), ("Content-Length", "10")]);
    assert!(
        matches!(framing(&two_numbers), Err(TransportError::Response(_))),
        "two numbers"
    );
    let no_number_beside_one = head(&[("Content-Length", "5"), ("Content-Length", "ten")]);
    assert!(
        matches!(
            framing(&no_number_beside_one),
            Err(TransportError::Response(_))
        ),
        "a line that is no number beside one that is"
    );
    let one_line_no_number = head(&[("Content-Length", "ten")]);
    assert!(
        matches!(
            framing(&one_line_no_number),
            Err(TransportError::Response(_))
        ),
        "one line that is no number"
    );
    let one_number_twice = head(&[("Content-Length", "5"), ("Content-Length", "5")]);
    assert!(
        matches!(framing(&one_number_twice), Ok(Framing::ContentLength(5))),
        "one number twice"
    );
}

#[test]
fn a_close_token_on_any_connection_line_keeps_no_connection() {
    let in_a_list = head(&[("Content-Length", "0"), ("Connection", "keep-alive, close")]);
    assert!(!kept(&in_a_list), "close beside keep-alive on one line");
    let on_a_second_line = head(&[
        ("Content-Length", "0"),
        ("Connection", "keep-alive"),
        ("Connection", "close"),
    ]);
    assert!(!kept(&on_a_second_line), "close on the second line");
    let keep_alive_alone = head(&[("Content-Length", "0"), ("Connection", "keep-alive")]);
    assert!(kept(&keep_alive_alone), "keep-alive alone");
}

#[test]
fn two_content_length_lines_that_disagree_keep_no_connection() {
    let two_numbers = head(&[("Content-Length", "5"), ("Content-Length", "10")]);
    assert!(framing(&two_numbers).is_err(), "no line frames the body");
    assert!(!kept(&two_numbers), "two numbers");
    let no_number_beside_one = head(&[("Content-Length", "5"), ("Content-Length", "ten")]);
    assert!(
        !kept(&no_number_beside_one),
        "a line that is no number beside one that is"
    );
    let beside_a_chunked_coding = head(&[
        ("Transfer-Encoding", "chunked"),
        ("Content-Length", "5"),
        ("Content-Length", "10"),
    ]);
    assert!(
        !kept(&beside_a_chunked_coding),
        "two numbers beside a chunked coding"
    );
    let one_number_twice = head(&[("Content-Length", "5"), ("Content-Length", "5")]);
    assert!(kept(&one_number_twice), "one number twice");
}

#[tokio::test]
async fn a_reader_with_bytes_behind_its_ended_body_hands_no_connection_back() {
    let mut behind = BodyReader::new(
        tokio::io::empty(),
        BytesMut::from(&b"helloHT"[..]),
        Framing::ContentLength(5),
    );
    assert_eq!(
        behind.next_chunk().await.unwrap().as_deref(),
        Some(&b"hello"[..])
    );
    assert!(behind.next_chunk().await.unwrap().is_none());
    assert!(
        behind.into_inner().is_none(),
        "two bytes of the next message stand in the reader"
    );

    let mut exact = BodyReader::new(
        tokio::io::empty(),
        BytesMut::from(&b"hello"[..]),
        Framing::ContentLength(5),
    );
    assert_eq!(
        exact.next_chunk().await.unwrap().as_deref(),
        Some(&b"hello"[..])
    );
    assert!(exact.next_chunk().await.unwrap().is_none());
    assert!(
        exact.into_inner().is_some(),
        "the body ended with nothing behind it"
    );
}
