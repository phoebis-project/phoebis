//! The in-process start of a router and the port helper that the suites of this directory share.
//!
//! Each integration test binary compiles this module separately, so a helper that one binary does not call looks dead
//! to it.
#![allow(dead_code)]

use std::future::Future;
use std::sync::atomic::{AtomicU16, Ordering};

use phoebis_router::app::{run_until, ShutdownDeadline};
use phoebis_router::config::Config;

/// `app::run_until` with a shutdown deadline that nobody reads: the case's runtime outlives the run, so no teardown
/// waits on the budget's end as `main`'s does.
pub async fn run(config: Config, shutdown: impl Future<Output = ()>) -> anyhow::Result<()> {
    run_until(config, shutdown, &ShutdownDeadline::default()).await
}

/// A port from a hundred-port slice below the kernel's ephemeral range (32768 upward on Linux), spread by pid as
/// `end_to_end.rs` spreads its own, so no outbound connection takes it between the probe and the router's bind.
pub fn free_port() -> u16 {
    static NEXT: AtomicU16 = AtomicU16::new(0);
    let base = 20_000 + (std::process::id() % 100) as u16 * 100;
    loop {
        let offset = NEXT.fetch_add(1, Ordering::SeqCst);
        assert!(
            offset < 100,
            "{}.rs drew past its port slice",
            env!("CARGO_CRATE_NAME")
        );
        if std::net::TcpListener::bind(("127.0.0.1", base + offset)).is_ok() {
            return base + offset;
        }
    }
}
