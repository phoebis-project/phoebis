//! Keep-alive pool for the inference plane: one idle list per (account, host), bounded, with an idle TTL.

use boring::ssl::SslConnector;
use std::collections::HashMap;
use std::io::ErrorKind;
use std::sync::Mutex;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::time::Instant;

use crate::control::{address, send_upgrade, Resolver, StreamFailure, UpgradeAnswer};
use crate::request::RawRequest;
use crate::{connect_tls, TransportError};

#[derive(Clone, Debug, Hash, PartialEq, Eq)]
pub struct PoolKey {
    pub account_id: String,
    pub host: String,
}
pub type Conn = tokio_boring::SslStream<TcpStream>;

pub struct Pool {
    connector: SslConnector,
    idle: Mutex<HashMap<PoolKey, Vec<(Conn, Instant)>>>,
    max_idle: usize,
    resolver: Resolver,
    ttl: Duration,
}

impl Pool {
    pub fn new(
        connector: SslConnector,
        resolver: Resolver,
        max_idle_per_key: usize,
        idle_ttl: Duration,
    ) -> Self {
        Self {
            connector,
            idle: Mutex::new(HashMap::new()),
            max_idle: max_idle_per_key,
            resolver,
            ttl: idle_ttl,
        }
    }

    /// Hands out a connection for the key, and reports whether it came from the idle list. An idle entry is
    /// probed before it is handed out and dropped unless the socket is open and quiet, because a request
    /// written into a connection the upstream closed while it sat idle looks exactly like a lost response and
    /// so has to be failed rather than sent again. The lookup runs on a miss alone, with the key's host as the
    /// resolver's input.
    pub async fn checkout(&self, key: &PoolKey) -> Result<(Conn, bool), TransportError> {
        let reused = {
            let mut idle = self.idle.lock().unwrap();
            idle.get_mut(key).and_then(|v| {
                while let Some((c, at)) = v.pop() {
                    if at.elapsed() < self.ttl && alive(&c) {
                        return Some(c);
                    }
                }
                None
            })
        };
        if let Some(c) = reused {
            return Ok((c, true));
        }
        let addrs = address(&self.resolver, &key.host).await?;
        connect_tls(&self.connector, &key.host, &addrs)
            .await
            .map(|c| (c, false))
    }

    pub fn checkin(&self, key: PoolKey, conn: Conn) {
        let mut idle = self.idle.lock().unwrap();
        let now = Instant::now();
        // Each list, not the checked one alone: a key that no later call reaches, a removed account's among them,
        // would hold its sockets to the end of the process.
        idle.retain(|_, list| {
            list.retain(|(_, at)| now.duration_since(*at) < self.ttl);
            !list.is_empty()
        });
        let list = idle.entry(key).or_default();
        if list.len() < self.max_idle {
            list.push((conn, now));
        }
    }

    /// Takes each idle list of the account out of the map. Dropping the lists closes their sockets.
    pub fn forget_account(&self, account_id: &str) {
        self.idle
            .lock()
            .unwrap()
            .retain(|key, _| key.account_id != account_id);
    }

    /// `send_upgrade` over the pool's connector and its resolver. The connection enters no idle list.
    pub async fn send_upgrade(
        &self,
        req: RawRequest,
        host: &str,
        connect_timeout: Duration,
        head_timeout: Duration,
    ) -> Result<UpgradeAnswer, StreamFailure> {
        send_upgrade(
            &self.connector,
            &self.resolver,
            req,
            host,
            connect_timeout,
            head_timeout,
        )
        .await
    }
}

/// Whether an idle connection can still carry a request. `WouldBlock` is the only answer an open and quiet
/// socket gives; an end of stream, a close_notify alert, or any other byte waiting on a connection nobody has
/// a request on all mean the same thing, that the next request must go somewhere else.
fn alive(conn: &Conn) -> bool {
    let mut probe = [0u8; 1];
    matches!(conn.get_ref().try_read(&mut probe), Err(error) if error.kind() == ErrorKind::WouldBlock)
}
