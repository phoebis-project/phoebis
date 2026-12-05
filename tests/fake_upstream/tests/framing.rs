use fake_upstream::{FakeUpstream, Respond, Rule};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// The head declares a length of 0 and no body follows it. A double that reads the length then answers at once
/// instead of waiting for a body, and the refusal leaves no unread byte that would turn the close into a reset.
/// `Connection: close` ends the connection behind an answer by the rule, so the read reaches its end either way.
#[tokio::test]
async fn a_request_with_both_framings_is_refused_and_not_recorded() {
    let up = FakeUpstream::start_plain(vec![Rule {
        path_prefix: "/x".into(),
        respond: Respond::Json {
            status: 200,
            headers: vec![],
            body: b"{}".to_vec(),
        },
    }])
    .await;

    let mut conn = TcpStream::connect(up.addr()).await.unwrap();
    let head = concat!(
        "POST /x HTTP/1.1\r\n",
        "Host: x\r\n",
        "Connection: close\r\n",
        "Content-Length: 0\r\n",
        "Transfer-Encoding: chunked\r\n",
        "\r\n",
    );
    conn.write_all(head.as_bytes()).await.unwrap();
    let mut answer = Vec::new();
    conn.read_to_end(&mut answer).await.unwrap();

    let answer = String::from_utf8_lossy(&answer);
    // One comparison, so a failure shows the status and the recorded request together.
    assert_eq!(
        (answer.starts_with("HTTP/1.1 400 "), up.requests().len()),
        (true, 0),
        "the double answered {answer:?}"
    );

    up.shutdown().await;
}
