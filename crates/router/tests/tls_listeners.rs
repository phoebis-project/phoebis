//! Both public listeners terminate TLS from an operator's certificate pair: the router started in-process with a
//! pair the test generates and trusts from its own clients alone, `phoebis health` probing its proxy listener over
//! TLS, a pair the start cannot serve refused before any port is taken, and `POST /admin/tls/reload` putting a new pair
//! in front of the next connection or keeping the old one when the new one does not load, with an attention item until
//! a reload lands. The feature listener serves each feature host its own certificate under the feature CA, which a
//! client trusts by the download's bytes and which signs for no other name. The settings answer names the digest of
//! those bytes, and a CA near its end raises its attention item.

use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use boring::asn1::Asn1Time;
use boring::bn::BigNum;
use boring::ec::{EcGroup, EcKey};
use boring::hash::MessageDigest;
use boring::nid::Nid;
use boring::pkey::{PKey, Private};
use boring::ssl::{ConnectConfiguration, SslConnector, SslMethod};
use boring::stack::Stack;
use boring::x509::extension::SubjectAlternativeName;
use boring::x509::store::X509StoreBuilder;
use boring::x509::{X509Builder, X509NameBuilder, X509StoreContext, X509};
use fake_upstream::{
    connector_trusting, generate_pair, generate_pair_valid_between, FakeUpstream, GeneratedPair,
};
use hyper::Method;
use phoebis_router::admin_client::{AdminClient, Answer, Common};
use phoebis_router::app::{run_until, ShutdownDeadline};
use phoebis_router::config::{Config, FeaturesConfig};
use phoebis_router::status;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_boring::SslStream;

/// `app::run_until` reads the admin secret from the process environment, so each test holds this across its
/// set-then-run sequence.
static ENV: Mutex<()> = Mutex::new(());

/// How long a boot may take to bind its listeners; generous because it is reached only when the boot never ends.
const SETTLE: Duration = Duration::from_secs(30);

/// A port from a hundred-port slice below the kernel's ephemeral range (32768 upward on Linux), spread by pid as
/// `end_to_end.rs` spreads its own, so no outbound connection takes it between the probe and the router's bind.
fn free_port() -> u16 {
    static NEXT: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(0);
    let base = 20_000 + (std::process::id() % 100) as u16 * 100;
    loop {
        let offset = NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        assert!(offset < 100, "tls_listeners.rs drew past its port slice");
        if std::net::TcpListener::bind(("127.0.0.1", base + offset)).is_ok() {
            return base + offset;
        }
    }
}

/// Both listeners on loopback under the one pair; the upstream overrides point at the fake, so nothing leaves the
/// host.
fn configured(
    dir: &Path,
    up: &FakeUpstream,
    ports: (u16, u16),
    cert_file: &Path,
    key_file: &Path,
) -> Config {
    let tls = tls_block(cert_file, key_file);
    configured_with(dir, up, ports, &tls, &tls)
}

/// A listener's `tls` block naming the pair.
fn tls_block(cert_file: &Path, key_file: &Path) -> String {
    format!(
        "  tls:\n    cert_file: {}\n    key_file: {}\n",
        cert_file.display(),
        key_file.display()
    )
}

/// Both listeners on loopback, each under the `tls` block its argument spells, an empty one serving plain HTTP.
fn configured_with(
    dir: &Path,
    up: &FakeUpstream,
    ports: (u16, u16),
    admin_tls: &str,
    proxy_tls: &str,
) -> Config {
    let (proxy_port, admin_port) = ports;
    std::fs::write(dir.join("ca.pem"), up.ca_pem()).unwrap();
    std::fs::write(
        dir.join("storage.key"),
        "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
    )
    .unwrap();
    let yaml = format!(
        r#"admin:
  listen: 127.0.0.1:{admin_port}
  secret_env: TEST_ADMIN_SECRET
{admin_tls}proxy:
  listen: 127.0.0.1:{proxy_port}
{proxy_tls}stats:
  ledger_path: {ledger}
  metrics_listen: 127.0.0.1:{metrics_port}
storage:
  encryption_key_file: {storage_key}
  path: {db}
upstream:
  resolve_override: {addr}
  extra_ca_pem: {ca}
"#,
        metrics_port = free_port(),
        ledger = dir.join("ledger.sqlite").display(),
        storage_key = dir.join("storage.key").display(),
        db = dir.join("phoebis.sqlite").display(),
        addr = up.addr(),
        ca = dir.join("ca.pem").display()
    );
    let path = dir.join("config.yaml");
    std::fs::write(&path, yaml).unwrap();
    let _env = ENV.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    std::env::set_var("TEST_ADMIN_SECRET", "admin-secret-001");
    phoebis_router::config::load_unresolved(&path).unwrap()
}

#[tokio::test]
async fn both_listeners_serve_an_operators_pair_and_a_plain_request_gets_no_http_answer() {
    let up = FakeUpstream::start(vec![]).await;
    let dir = tempfile::tempdir().unwrap();
    let pair = generate_pair(&["localhost", "127.0.0.1"]);
    let (cert, key) = pair.write_to(dir.path(), "proxy");
    let (proxy_port, admin_port) = (free_port(), free_port());
    let config = configured(dir.path(), &up, (proxy_port, admin_port), &cert, &key);
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        run_until(
            config,
            async {
                let _ = stop_rx.await;
            },
            &ShutdownDeadline::default(),
        )
        .await
    });

    // The listeners bind on the server task's first turns, so the first connect is retried until one accepts.
    let socket = fake_upstream::wait_for_async(SETTLE, || async {
        TcpStream::connect(("127.0.0.1", proxy_port)).await.ok()
    })
    .await;
    let mut ready = tokio::time::timeout(
        SETTLE,
        tokio_boring::connect(connector_trusting(&pair), "localhost", socket),
    )
    .await
    .expect("the handshake finished")
    .unwrap();
    assert_eq!(ready.ssl().selected_alpn_protocol(), Some(&b"http/1.1"[..]));
    ready
        .write_all(b"GET /api/ready HTTP/1.1\r\nhost: localhost\r\nconnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut answer = Vec::new();
    let _ = tokio::time::timeout(SETTLE, ready.read_to_end(&mut answer)).await;
    let answer = String::from_utf8_lossy(&answer);
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");

    let client = reqwest::Client::builder()
        .add_root_certificate(reqwest::Certificate::from_pem(pair.ca_pem.as_bytes()).unwrap())
        .build()
        .unwrap();
    let console = client
        .get(format!("https://127.0.0.1:{admin_port}/"))
        .send()
        .await
        .unwrap();
    assert_eq!(console.status(), 200);
    let shell = console.text().await.unwrap();
    assert!(shell.contains("<div id=\"root\">"), "{shell}");
    let login = client
        .post(format!("https://127.0.0.1:{admin_port}/admin/session"))
        .header("content-type", "application/json")
        .body(r#"{"secret":"admin-secret-001"}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(login.status(), 204);
    let cookie = login
        .headers()
        .get("set-cookie")
        .expect("a login sets the session cookie")
        .to_str()
        .unwrap();
    // The attributes alone in the message: the value is a live session.
    let attributes = cookie
        .split_once(';')
        .map_or("", |(_, attributes)| attributes);
    assert!(
        cookie.ends_with("; Secure"),
        "the admin listener terminates TLS, so its cookie is Secure:{attributes}"
    );

    let mut plain = TcpStream::connect(("127.0.0.1", proxy_port)).await.unwrap();
    plain
        .write_all(b"GET /api/ready HTTP/1.1\r\n\r\n")
        .await
        .unwrap();
    let mut buf = [0u8; 64];
    let read = tokio::time::timeout(Duration::from_secs(3), plain.read(&mut buf))
        .await
        .expect("the listener ended the plain connection at the handshake");
    if let Ok(n) = read {
        assert!(
            !buf[..n].starts_with(b"HTTP/"),
            "a plain request got an HTTP answer: {:?}",
            String::from_utf8_lossy(&buf[..n])
        );
    }

    let _ = stop_tx.send(());
    server.await.unwrap().unwrap();
    up.shutdown().await;
}

#[tokio::test]
async fn a_listener_serves_the_intermediates_of_its_pair() {
    let up = FakeUpstream::start(vec![]).await;
    let dir = tempfile::tempdir().unwrap();
    let ca_params = |common_name: &str| {
        let mut params = rcgen::CertificateParams::default();
        params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let mut name = rcgen::DistinguishedName::new();
        name.push(rcgen::DnType::CommonName, common_name);
        params.distinguished_name = name;
        params
    };
    let root_key = rcgen::KeyPair::generate().unwrap();
    let root = ca_params("Invented root").self_signed(&root_key).unwrap();
    let intermediate_key = rcgen::KeyPair::generate().unwrap();
    let intermediate = ca_params("Invented intermediate")
        .signed_by(&intermediate_key, &root, &root_key)
        .unwrap();
    let leaf_key = rcgen::KeyPair::generate().unwrap();
    let leaf = rcgen::CertificateParams::new(vec!["localhost".to_owned()])
        .unwrap()
        .signed_by(&leaf_key, &intermediate, &intermediate_key)
        .unwrap();
    let (cert, key) = (dir.path().join("proxy.pem"), dir.path().join("proxy.key"));
    std::fs::write(&cert, format!("{}{}", leaf.pem(), intermediate.pem())).unwrap();
    std::fs::write(&key, leaf_key.serialize_pem()).unwrap();
    let (proxy_port, admin_port) = (free_port(), free_port());
    let config = configured(dir.path(), &up, (proxy_port, admin_port), &cert, &key);
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        run_until(
            config,
            async {
                let _ = stop_rx.await;
            },
            &ShutdownDeadline::default(),
        )
        .await
    });

    let socket = fake_upstream::wait_for_async(SETTLE, || async {
        TcpStream::connect(("127.0.0.1", proxy_port)).await.ok()
    })
    .await;
    // The client trusts the root alone, so it builds a chain only through the intermediate the listener sends.
    tokio::time::timeout(
        SETTLE,
        tokio_boring::connect(trusting_alone(root.pem().as_bytes()), "localhost", socket),
    )
    .await
    .expect("the handshake finished")
    .unwrap_or_else(|error| panic!("the handshake under the root alone failed: {error}"));

    let _ = stop_tx.send(());
    server.await.unwrap().unwrap();
    up.shutdown().await;
}

#[tokio::test]
async fn the_health_subcommand_speaks_tls_to_a_proxy_listener_serving_a_pair() {
    let up = FakeUpstream::start(vec![]).await;
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = generate_pair(&["localhost", "127.0.0.1"]).write_to(dir.path(), "proxy");
    let (proxy_port, admin_port) = (free_port(), free_port());
    let config = configured(dir.path(), &up, (proxy_port, admin_port), &cert, &key);
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        run_until(
            config,
            async {
                let _ = stop_rx.await;
            },
            &ShutdownDeadline::default(),
        )
        .await
    });
    fake_upstream::wait_for_async(SETTLE, || async {
        TcpStream::connect(("127.0.0.1", proxy_port)).await.ok()
    })
    .await;

    // The subcommand is a child process, so the runtime keeps serving the router while it probes.
    let out = tokio::process::Command::new(env!("CARGO_BIN_EXE_phoebis"))
        .args(["health", "--config"])
        .arg(dir.path().join("config.yaml"))
        .env("TEST_ADMIN_SECRET", "admin-secret-001")
        .env_remove("PHOEBIS_CONFIG")
        .output()
        .await
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{stdout}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        stdout.trim(),
        format!("proxy answers on 127.0.0.1:{proxy_port}")
    );

    let _ = stop_tx.send(());
    server.await.unwrap().unwrap();
    up.shutdown().await;
}

#[tokio::test]
async fn a_key_that_does_not_match_the_certificate_refuses_the_start_naming_the_key_file() {
    let up = FakeUpstream::start(vec![]).await;
    let dir = tempfile::tempdir().unwrap();
    let (cert, _) = generate_pair(&["localhost"]).write_to(dir.path(), "proxy");
    let (_, other_key) = generate_pair(&["localhost"]).write_to(dir.path(), "other");
    let (proxy_port, admin_port) = (free_port(), free_port());
    let config = configured(dir.path(), &up, (proxy_port, admin_port), &cert, &other_key);
    // Held across the start: a start that bound before it judged the pair would refuse with `binding proxy.listen`
    // rather than with the key's line.
    let _held = std::net::TcpListener::bind(("127.0.0.1", proxy_port)).unwrap();
    let refused = tokio::time::timeout(
        SETTLE,
        run_until(config, std::future::pending(), &ShutdownDeadline::default()),
    )
    .await
    .expect("the start refused rather than serving")
    .unwrap_err();
    let line = refused.to_string();
    assert!(
        line.starts_with("proxy.tls.key_file") && line.contains("does not match"),
        "{line}"
    );
    up.shutdown().await;
}

/// The admin client of `status` and `tls reload` under the bearer, on the plain admin listener.
fn admin_client(admin_port: u16, config: &Path) -> AdminClient {
    let common = Common {
        ca: None,
        json: false,
        secret_env: Some("TEST_ADMIN_SECRET".to_owned()),
        timeout: 10,
        url: Some(format!("http://127.0.0.1:{admin_port}")),
    };
    let _env = ENV.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    AdminClient::from_flags(&common, config).unwrap()
}

/// `POST /admin/tls/reload` through the admin client.
async fn reload(admin_port: u16, config: &Path) -> Answer {
    admin_client(admin_port, config)
        .call(Method::POST, "/admin/tls/reload", None)
        .await
        .unwrap_or_else(|error| panic!("the reload call failed: {error}"))
}

/// The items `GET /admin/attention` answers, and the `attention:` block of the `status` screen over the same router:
/// the label's line, then one line per item.
async fn attention(admin_port: u16, config: &Path) -> (Vec<serde_json::Value>, Vec<String>) {
    let client = admin_client(admin_port, config);
    let answer = client
        .call(Method::GET, "/admin/attention", None)
        .await
        .unwrap_or_else(|error| panic!("the attention call failed: {error}"));
    assert_eq!(answer.status, 200, "{}", answer.body);
    let reads = status::read(&client, None).await;
    let listeners = status::Listeners {
        admin: format!("http://127.0.0.1:{admin_port}"),
        certificates: Vec::new(),
        features: None,
        metrics: None,
        proxy: None,
    };
    let screen = status::render(
        &reads,
        &listeners,
        "0.1.0",
        "unknown",
        jiff::Timestamp::now(),
        &jiff::tz::TimeZone::UTC,
        false,
    );
    let block: Vec<String> = screen
        .lines()
        .skip_while(|line| !line.starts_with("  attention"))
        .enumerate()
        .take_while(|(at, line)| *at == 0 || line.starts_with("    "))
        .map(|(_, line)| line.to_owned())
        .collect();
    assert!(!block.is_empty(), "no attention line:\n{screen}");
    (answer.body["items"].as_array().unwrap().clone(), block)
}

/// A connection to the proxy listener whose handshake finished under a client trusting `pair`'s CA alone.
async fn handshaken(proxy_port: u16, pair: &GeneratedPair) -> SslStream<TcpStream> {
    let socket = TcpStream::connect(("127.0.0.1", proxy_port)).await.unwrap();
    tokio::time::timeout(
        SETTLE,
        tokio_boring::connect(connector_trusting(pair), "localhost", socket),
    )
    .await
    .expect("the handshake finished")
    .unwrap()
}

/// The `not_after` of the leaf the listener served on `stream`, as BoringSSL prints it.
fn served_not_after(stream: &SslStream<TcpStream>) -> String {
    stream
        .ssl()
        .peer_certificate()
        .expect("the listener served a leaf")
        .not_after()
        .to_string()
}

/// The `not_after` of `pair`'s leaf, as BoringSSL prints it.
fn not_after(pair: &GeneratedPair) -> String {
    X509::from_pem(pair.cert_pem.as_bytes())
        .unwrap()
        .not_after()
        .to_string()
}

/// `GET /api/ready` on `stream`, answered `200`.
async fn assert_ready(stream: &mut SslStream<TcpStream>) {
    stream
        .write_all(b"GET /api/ready HTTP/1.1\r\nhost: localhost\r\nconnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut answer = Vec::new();
    let _ = tokio::time::timeout(SETTLE, stream.read_to_end(&mut answer)).await;
    let answer = String::from_utf8_lossy(&answer);
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
}

#[tokio::test]
async fn a_reload_with_a_new_pair_at_the_same_paths_serves_the_new_leaf_to_the_next_connection() {
    let up = FakeUpstream::start(vec![]).await;
    let dir = tempfile::tempdir().unwrap();
    let hosts = ["localhost", "127.0.0.1"];
    let old = generate_pair_valid_between(&hosts, (2020, 1, 1), (2098, 1, 1));
    let new = generate_pair_valid_between(&hosts, (2020, 1, 1), (2099, 1, 1));
    let (cert, key) = old.write_to(dir.path(), "proxy");
    let (proxy_port, admin_port) = (free_port(), free_port());
    let config = configured_with(
        dir.path(),
        &up,
        (proxy_port, admin_port),
        "",
        &tls_block(&cert, &key),
    );
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        run_until(
            config,
            async {
                let _ = stop_rx.await;
            },
            &ShutdownDeadline::default(),
        )
        .await
    });
    fake_upstream::wait_for_async(SETTLE, || async {
        TcpStream::connect(("127.0.0.1", admin_port)).await.ok()
    })
    .await;

    let mut held = handshaken(proxy_port, &old).await;
    assert_eq!(served_not_after(&held), not_after(&old));
    new.write_to(dir.path(), "proxy");
    let answer = reload(admin_port, &dir.path().join("config.yaml")).await;
    assert_eq!(answer.status, 200, "{}", answer.body);
    let listeners = answer.body["listeners"].as_array().unwrap();
    assert_eq!(listeners.len(), 2, "{}", answer.body);
    let proxy = &listeners[0];
    assert_eq!(
        (
            &proxy["listener"],
            &proxy["serving"],
            &proxy["reloaded"],
            &proxy["cert_file"],
            &proxy["expires"],
        ),
        (
            &json!("proxy"),
            &json!("tls"),
            &json!(true),
            &json!(cert.display().to_string()),
            &json!("2099-01-01T00:00:00Z"),
        ),
        "{}",
        answer.body
    );
    assert!(
        proxy["days_left"].as_i64().is_some_and(|days| days > 0),
        "{proxy}"
    );
    assert_eq!(
        listeners[1],
        json!({"listener": "admin", "serving": "plain"})
    );

    let mut next = handshaken(proxy_port, &new).await;
    assert_eq!(served_not_after(&next), not_after(&new));
    assert_ready(&mut next).await;
    // The connection handshaken before the reload finishes its request on the leaf it took.
    assert_ready(&mut held).await;

    let _ = stop_tx.send(());
    server.await.unwrap().unwrap();
    up.shutdown().await;
}

#[tokio::test]
async fn a_reload_with_a_mismatched_key_keeps_the_old_pair_serving() {
    let up = FakeUpstream::start(vec![]).await;
    let dir = tempfile::tempdir().unwrap();
    let old = generate_pair(&["localhost", "127.0.0.1"]);
    let (cert, key) = old.write_to(dir.path(), "proxy");
    let (proxy_port, admin_port) = (free_port(), free_port());
    let config = configured_with(
        dir.path(),
        &up,
        (proxy_port, admin_port),
        "",
        &tls_block(&cert, &key),
    );
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        run_until(
            config,
            async {
                let _ = stop_rx.await;
            },
            &ShutdownDeadline::default(),
        )
        .await
    });
    fake_upstream::wait_for_async(SETTLE, || async {
        TcpStream::connect(("127.0.0.1", admin_port)).await.ok()
    })
    .await;

    std::fs::write(&key, generate_pair(&["localhost"]).key_pem).unwrap();
    let answer = reload(admin_port, &dir.path().join("config.yaml")).await;
    assert_eq!(answer.status, 200, "{}", answer.body);
    let listeners = answer.body["listeners"].as_array().unwrap();
    assert_eq!(listeners.len(), 2, "{}", answer.body);
    let proxy = &listeners[0];
    assert_eq!(
        (&proxy["listener"], &proxy["serving"], &proxy["reloaded"]),
        (&json!("proxy"), &json!("tls"), &json!(false)),
        "{proxy}"
    );
    let error = proxy["error"].as_str().unwrap_or_default();
    assert!(
        error.starts_with("proxy.tls.key_file") && error.contains("does not match"),
        "{proxy}"
    );
    assert_eq!(
        listeners[1],
        json!({"listener": "admin", "serving": "plain"})
    );
    let (items, block) = attention(admin_port, &dir.path().join("config.yaml")).await;
    assert_eq!(items.len(), 1, "{items:?}");
    assert_eq!(
        (
            &items[0]["kind"],
            &items[0]["subject"],
            &items[0]["link"],
            &items[0]["pools"],
            &items[0]["detail"]["error"],
        ),
        (
            &json!("certificate_reload_failed"),
            &json!({"type": "router", "id": "proxy.tls", "label": "proxy.tls"}),
            &json!(null),
            &json!([]),
            &json!(error),
        ),
        "the refused reload raises the item on the listener's subject"
    );
    assert!(
        block.len() == 2
            && block[0] == "  attention:"
            && block[1].starts_with("    certificate_reload_failed proxy.tls since "),
        "{block:?}"
    );

    let mut next = handshaken(proxy_port, &old).await;
    assert_eq!(served_not_after(&next), not_after(&old));
    assert_ready(&mut next).await;

    std::fs::write(&key, &old.key_pem).unwrap();
    let answer = reload(admin_port, &dir.path().join("config.yaml")).await;
    assert_eq!(
        answer.body["listeners"][0]["reloaded"],
        json!(true),
        "{}",
        answer.body
    );
    let (items, block) = attention(admin_port, &dir.path().join("config.yaml")).await;
    assert_eq!(
        (items.len(), block),
        (0, vec!["  attention: none".to_owned()]),
        "a reload that lands clears the item: {items:?}"
    );

    let _ = stop_tx.send(());
    server.await.unwrap().unwrap();
    up.shutdown().await;
}

/// The ports of a router started with a `features` block.
struct FeaturePorts {
    admin: u16,
    features: u16,
    proxy: u16,
}

/// The router on loopback with both public listeners on plain HTTP and a `features` block, its data directory at
/// `dir`, started and waited for until its feature listener accepts.
async fn start_with_features(
    dir: &Path,
    up: &FakeUpstream,
) -> (
    tokio::sync::oneshot::Sender<()>,
    tokio::task::JoinHandle<anyhow::Result<()>>,
    FeaturePorts,
) {
    let (proxy_port, admin_port, features_port) = (free_port(), free_port(), free_port());
    let mut config = configured_with(dir, up, (proxy_port, admin_port), "", "");
    config.features = Some(FeaturesConfig {
        listen: ([127, 0, 0, 1], features_port).into(),
    });
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        run_until(
            config,
            async {
                let _ = stop_rx.await;
            },
            &ShutdownDeadline::default(),
        )
        .await
    });
    fake_upstream::wait_for_async(SETTLE, || async {
        TcpStream::connect(("127.0.0.1", features_port)).await.ok()
    })
    .await;
    (
        stop_tx,
        server,
        FeaturePorts {
            admin: admin_port,
            features: features_port,
            proxy: proxy_port,
        },
    )
}

/// The body of `GET /v0/features/ca.pem` on the proxy listener, asked without a key.
async fn download(proxy_port: u16) -> Vec<u8> {
    let mut stream = TcpStream::connect(("127.0.0.1", proxy_port)).await.unwrap();
    stream
        .write_all(
            b"GET /v0/features/ca.pem HTTP/1.1\r\nhost: localhost\r\nconnection: close\r\n\r\n",
        )
        .await
        .unwrap();
    let mut answer = Vec::new();
    tokio::time::timeout(SETTLE, stream.read_to_end(&mut answer))
        .await
        .expect("the answer ended")
        .unwrap();
    let split = answer
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("the answer has a head");
    let head = String::from_utf8_lossy(&answer[..split]);
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    answer[split + 4..].to_vec()
}

/// A client that trusts the CA in `ca_pem` and no other certificate, and checks the name it connects to.
fn trusting_alone(ca_pem: &[u8]) -> ConnectConfiguration {
    let mut store = X509StoreBuilder::new().unwrap();
    store.add_cert(X509::from_pem(ca_pem).unwrap()).unwrap();
    let mut builder = SslConnector::builder(SslMethod::tls()).unwrap();
    builder.set_cert_store(store.build());
    builder.build().configure().unwrap()
}

/// A handshake with the feature listener that names `host`, under a client that trusts `ca_pem` alone.
async fn feature_handshake(features_port: u16, ca_pem: &[u8], host: &str) -> SslStream<TcpStream> {
    let socket = TcpStream::connect(("127.0.0.1", features_port))
        .await
        .unwrap();
    tokio::time::timeout(
        SETTLE,
        tokio_boring::connect(trusting_alone(ca_pem), host, socket),
    )
    .await
    .expect("the handshake finished")
    .unwrap_or_else(|error| panic!("the handshake that names {host} failed: {error}"))
}

/// A certificate for the one name `name` puts in its subject alternative names, signed by `ca_key` under `ca`'s
/// subject. Its subject holds no common name, so no verifier reads a name from there in place of the one under test.
fn signed_under(
    ca: &X509,
    ca_key: &PKey<Private>,
    name: impl Fn(&mut SubjectAlternativeName),
) -> X509 {
    let group = EcGroup::from_curve_name(Nid::X9_62_PRIME256V1).unwrap();
    let key = PKey::from_ec_key(EcKey::generate(&group).unwrap()).unwrap();
    let mut subject = X509NameBuilder::new().unwrap();
    subject
        .append_entry_by_nid(Nid::ORGANIZATIONNAME, "Invented leaf")
        .unwrap();
    let subject = subject.build();
    let mut builder = X509Builder::new().unwrap();
    builder.set_version(2).unwrap();
    builder
        .set_serial_number(&BigNum::from_u32(7).unwrap().to_asn1_integer().unwrap())
        .unwrap();
    builder.set_subject_name(&subject).unwrap();
    builder.set_issuer_name(ca.subject_name()).unwrap();
    builder.set_pubkey(&key).unwrap();
    builder
        .set_not_before(&Asn1Time::days_from_now(0).unwrap())
        .unwrap();
    builder
        .set_not_after(&Asn1Time::days_from_now(1).unwrap())
        .unwrap();
    let mut names = SubjectAlternativeName::new();
    name(&mut names);
    let names = names
        .build(&builder.x509v3_context(Some(ca), None))
        .unwrap();
    builder.append_extension(&names).unwrap();
    builder.sign(ca_key, MessageDigest::sha256()).unwrap();
    builder.build()
}

/// Whether a standard verifier that trusts `ca` alone accepts `cert`.
fn verifies(ca: &X509, cert: &X509) -> bool {
    let mut store = X509StoreBuilder::new().unwrap();
    store.add_cert(ca.clone()).unwrap();
    let store = store.build();
    let mut context = X509StoreContext::new().unwrap();
    context
        .init(&store, cert, &Stack::new().unwrap(), |context| {
            context.verify_cert()
        })
        .unwrap()
}

#[tokio::test]
async fn each_feature_host_gets_its_own_certificate() {
    let up = FakeUpstream::start(vec![]).await;
    let dir = tempfile::tempdir().unwrap();
    let (stop_tx, server, ports) = start_with_features(dir.path(), &up).await;

    let ca_pem = download(ports.proxy).await;
    feature_handshake(ports.features, &ca_pem, "api.anthropic.com").await;
    feature_handshake(ports.features, &ca_pem, "mcp-proxy.anthropic.com").await;

    let _ = stop_tx.send(());
    server.await.unwrap().unwrap();
    up.shutdown().await;
}

#[tokio::test]
async fn the_feature_ca_is_bound_to_the_two_hosts() {
    let up = FakeUpstream::start(vec![]).await;
    let dir = tempfile::tempdir().unwrap();
    let (stop_tx, server, ports) = start_with_features(dir.path(), &up).await;

    let ca_pem = download(ports.proxy).await;
    let served = feature_handshake(ports.features, &ca_pem, "api.anthropic.com")
        .await
        .ssl()
        .peer_certificate()
        .expect("the listener served a certificate");
    let _ = stop_tx.send(());
    server.await.unwrap().unwrap();

    let ca = X509::from_pem(&ca_pem).unwrap();
    let ca_key =
        PKey::private_key_from_pem(&std::fs::read(dir.path().join("feature-ca-key.pem")).unwrap())
            .unwrap();
    let other_host = signed_under(&ca, &ca_key, |names| {
        names.dns("other.example");
    });
    let address = signed_under(&ca, &ca_key, |names| {
        names.ip("203.0.113.9");
    });
    assert!(
        !verifies(&ca, &other_host),
        "the CA's key signs for other.example"
    );
    assert!(
        !verifies(&ca, &address),
        "the CA's key signs for 203.0.113.9"
    );
    assert!(
        verifies(&ca, &served),
        "the certificate served for api.anthropic.com"
    );
    up.shutdown().await;
}

#[tokio::test]
async fn the_served_certificate_matches_the_fingerprint() {
    let up = FakeUpstream::start(vec![]).await;
    let dir = tempfile::tempdir().unwrap();
    let (stop_tx, server, ports) = start_with_features(dir.path(), &up).await;

    let served = download(ports.proxy).await;
    let digest: String = boring::sha::sha256(&served)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let settings = admin_client(ports.admin, &dir.path().join("config.yaml"))
        .call(Method::GET, "/admin/settings", None)
        .await
        .unwrap_or_else(|error| panic!("the settings call failed: {error}"));
    assert_eq!(settings.status, 200, "{}", settings.body);
    assert_eq!(
        settings.body["features"]["ca_fingerprint"],
        json!(digest),
        "{}",
        settings.body["features"]
    );

    let _ = stop_tx.send(());
    server.await.unwrap().unwrap();
    up.shutdown().await;
}

/// Each `features.ca` item of the list, as its kind and its whole days left.
fn feature_ca_items(items: &[serde_json::Value]) -> Vec<(serde_json::Value, serde_json::Value)> {
    items
        .iter()
        .filter(|item| item["subject"]["id"] == "features.ca")
        .map(|item| (item["kind"].clone(), item["detail"]["days_left"].clone()))
        .collect()
}

#[tokio::test]
async fn the_cas_end_raises_the_item() {
    let up = FakeUpstream::start(vec![]).await;
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.yaml");

    let (stop_tx, server, ports) = start_with_features(dir.path(), &up).await;
    let (created, _) = attention(ports.admin, &config).await;
    let _ = stop_tx.send(());
    server.await.unwrap().unwrap();
    assert!(
        feature_ca_items(&created).is_empty(),
        "a CA the start created: {created:?}"
    );

    // Under the router's own subject and name constraint, since the start refuses a CA under another subject or
    // without that constraint. The reader counts whole days to the end, so the half day keeps 20 for the first 12
    // hours after the making.
    let key = rcgen::KeyPair::generate().unwrap();
    let mut params = rcgen::CertificateParams::default();
    params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Constrained(0));
    let mut name = rcgen::DistinguishedName::new();
    name.push(rcgen::DnType::CommonName, "Phoebis feature CA");
    params.distinguished_name = name;
    params.name_constraints = Some(rcgen::NameConstraints {
        permitted_subtrees: vec![
            rcgen::GeneralSubtree::DnsName("api.anthropic.com".to_owned()),
            rcgen::GeneralSubtree::DnsName("mcp-proxy.anthropic.com".to_owned()),
        ],
        excluded_subtrees: vec![
            rcgen::GeneralSubtree::IpAddress(rcgen::CidrSubnet::V4([0; 4], [0; 4])),
            rcgen::GeneralSubtree::IpAddress(rcgen::CidrSubnet::V6([0; 16], [0; 16])),
        ],
    });
    let end = jiff::Timestamp::now().as_second() + 20 * 86_400 + 12 * 3_600;
    params.not_after = rcgen::date_time_ymd(1970, 1, 1) + Duration::from_secs(end as u64);
    std::fs::write(
        dir.path().join("feature-ca.pem"),
        params.self_signed(&key).unwrap().pem(),
    )
    .unwrap();
    std::fs::write(dir.path().join("feature-ca-key.pem"), key.serialize_pem()).unwrap();

    let (stop_tx, server, ports) = start_with_features(dir.path(), &up).await;
    let (ending, _) = attention(ports.admin, &config).await;
    assert_eq!(
        feature_ca_items(&ending),
        vec![(json!("certificate_expiring"), json!(20))],
        "{ending:?}"
    );

    let _ = stop_tx.send(());
    server.await.unwrap().unwrap();
    up.shutdown().await;
}
