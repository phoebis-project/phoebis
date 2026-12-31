use boring::ssl::SslConnector;
use fake_upstream::{wait_for, FakeUpstream};
use phoebis_profile::claude_code_2_1_352_linux_x64;
use phoebis_transport::control::{ResolveFuture, Resolver};
use phoebis_transport::pool::{Pool, PoolKey};
use phoebis_transport::{connector_builder, trust_extra_ca, Plane};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

const HOST: &str = "api.anthropic.com";

fn resolving_to(addr: SocketAddr) -> Resolver {
    Arc::new(move |_: &str| Box::pin(async move { vec![addr] }) as ResolveFuture)
}

fn connector(up: &FakeUpstream) -> SslConnector {
    let profile = claude_code_2_1_352_linux_x64();
    let mut builder = connector_builder(profile, Plane::Inference).unwrap();
    trust_extra_ca(&mut builder, up.ca_pem()).unwrap();
    builder.build()
}

#[tokio::test]
async fn checkout_reports_whether_the_connection_came_from_the_idle_list() {
    let up = FakeUpstream::start(vec![]).await;
    let connector = || {
        let profile = claude_code_2_1_352_linux_x64();
        let mut builder = connector_builder(profile, Plane::Inference).unwrap();
        trust_extra_ca(&mut builder, up.ca_pem()).unwrap();
        builder.build()
    };
    let key = PoolKey {
        account_id: "acct".into(),
        host: HOST.into(),
    };
    let resolver = resolving_to(up.addr());

    let pool = Pool::new(connector(), resolver.clone(), 4, Duration::from_secs(60));
    let (conn, reused) = pool.checkout(&key).await.unwrap();
    assert!(!reused, "the first checkout has to open a connection");
    pool.checkin(key.clone(), conn);
    let (conn, reused) = pool.checkout(&key).await.unwrap();
    assert!(reused, "an idle connection comes back marked as reused");
    assert_eq!(up.connections(), 1, "both checkouts shared one connection");
    drop(conn);

    // An entry past its TTL is dropped rather than served, so the caller must be told it got a new connection
    // and not one that has been sitting idle.
    let expiring = Pool::new(connector(), resolver, 4, Duration::from_millis(0));
    let (conn, _) = expiring.checkout(&key).await.unwrap();
    expiring.checkin(key.clone(), conn);
    let (conn, reused) = expiring.checkout(&key).await.unwrap();
    assert!(!reused, "an expired entry is not a reused connection");
    assert_eq!(
        up.connections(),
        3,
        "the expired entry forced a third connection"
    );
    drop(conn);

    up.shutdown().await;
}

#[tokio::test]
async fn an_idle_connection_serves_a_host_that_stopped_resolving() {
    let up = FakeUpstream::start(vec![]).await;
    let profile = claude_code_2_1_352_linux_x64();
    let mut builder = connector_builder(profile, Plane::Inference).unwrap();
    trust_extra_ca(&mut builder, up.ca_pem()).unwrap();
    let key = PoolKey {
        account_id: "acct".into(),
        host: HOST.into(),
    };
    let addr = up.addr();
    let resolving = Arc::new(AtomicBool::new(true));
    let resolver: Resolver = {
        let resolving = resolving.clone();
        Arc::new(move |_: &str| {
            let answer = Vec::from_iter(resolving.load(Ordering::SeqCst).then_some(addr));
            Box::pin(async move { answer }) as ResolveFuture
        })
    };

    let pool = Pool::new(builder.build(), resolver, 4, Duration::from_secs(60));
    let (conn, _) = pool.checkout(&key).await.unwrap();
    pool.checkin(key.clone(), conn);
    resolving.store(false, Ordering::SeqCst);
    let (conn, reused) = pool.checkout(&key).await.unwrap();
    assert!(reused, "the idle connection served the host");
    drop(conn);

    up.shutdown().await;
}

#[tokio::test]
async fn a_checkout_goes_on_to_the_next_address_of_the_name() {
    let up = FakeUpstream::start(vec![]).await;
    let open = up.addr();
    // Bound only to learn a free port, then dropped, so the first dial is refused rather than accepted.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let closed = listener.local_addr().unwrap();
    drop(listener);
    let resolver: Resolver =
        Arc::new(move |_: &str| Box::pin(async move { vec![closed, open] }) as ResolveFuture);
    let pool = Pool::new(connector(&up), resolver, 4, Duration::from_secs(60));

    let (conn, _) = pool
        .checkout(&PoolKey {
            account_id: "acct".into(),
            host: HOST.into(),
        })
        .await
        .expect("the second address takes the connection");
    drop(conn);

    up.shutdown().await;
}

#[tokio::test]
async fn a_list_full_of_expired_entries_takes_a_fresh_check_in() {
    let up = FakeUpstream::start(vec![]).await;
    let key = PoolKey {
        account_id: "acct".into(),
        host: HOST.into(),
    };
    let pool = Pool::new(
        connector(&up),
        resolving_to(up.addr()),
        1,
        Duration::from_secs(60),
    );
    let (first, _) = pool.checkout(&key).await.unwrap();
    let (second, _) = pool.checkout(&key).await.unwrap();

    tokio::time::pause();
    pool.checkin(key.clone(), first);
    tokio::time::advance(Duration::from_secs(61)).await;
    pool.checkin(key.clone(), second);
    tokio::time::resume();

    let (conn, reused) = pool.checkout(&key).await.unwrap();
    assert!(reused, "the fresh check-in took the expired entry's place");
    assert_eq!(
        up.connections(),
        2,
        "the checkout opened no third connection"
    );
    drop(conn);

    up.shutdown().await;
}

#[tokio::test]
async fn a_removed_accounts_list_leaves_the_pool_and_another_accounts_stays() {
    let up = FakeUpstream::start(vec![]).await;
    let removed = PoolKey {
        account_id: "removed".into(),
        host: HOST.into(),
    };
    let other = PoolKey {
        account_id: "other".into(),
        host: HOST.into(),
    };
    let pool = Pool::new(
        connector(&up),
        resolving_to(up.addr()),
        4,
        Duration::from_secs(60),
    );
    let (conn, _) = pool.checkout(&other).await.unwrap();
    pool.checkin(other.clone(), conn);
    let (conn, _) = pool.checkout(&removed).await.unwrap();
    pool.checkin(removed.clone(), conn);

    pool.forget_account("removed");

    let (_, reused) = pool.checkout(&removed).await.unwrap();
    assert!(!reused, "the removed account's connection left the pool");
    let (_, reused) = pool.checkout(&other).await.unwrap();
    assert!(reused, "the other account's connection stayed");

    up.shutdown().await;
}

#[tokio::test]
async fn a_removed_accounts_socket_checked_in_late_closes_at_the_next_check_in_past_its_ttl() {
    let up = FakeUpstream::start(vec![]).await;
    let removed = PoolKey {
        account_id: "removed".into(),
        host: HOST.into(),
    };
    let other = PoolKey {
        account_id: "other".into(),
        host: HOST.into(),
    };
    let pool = Pool::new(
        connector(&up),
        resolving_to(up.addr()),
        4,
        Duration::from_secs(60),
    );
    let (late, _) = pool.checkout(&removed).await.unwrap();
    let (conn, _) = pool.checkout(&other).await.unwrap();
    // The fake counts a connection behind its TLS accept, so a late count would read as the fall below.
    wait_for(Duration::from_secs(5), || {
        (up.open_connections() == 2).then_some(())
    })
    .await;

    pool.forget_account("removed");
    // A response that ended behind the removal hands its socket back after the forget.
    pool.checkin(removed, late);
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(61)).await;
    pool.checkin(other, conn);
    tokio::time::resume();

    wait_for(Duration::from_secs(5), || {
        (up.open_connections() == 1).then_some(())
    })
    .await;

    up.shutdown().await;
}
