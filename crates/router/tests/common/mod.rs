//! The in-process start of a router that the suites of this directory share.

use std::future::Future;

use phoebis_router::app::{run_until, ShutdownDeadline};
use phoebis_router::config::Config;

/// `app::run_until` with a shutdown deadline that nobody reads: the case's runtime outlives the run, so no teardown
/// waits on the budget's end as `main`'s does.
pub async fn run(config: Config, shutdown: impl Future<Output = ()>) -> anyhow::Result<()> {
    run_until(config, shutdown, &ShutdownDeadline::default()).await
}
