//! The session engine's lease and its two caps.

/// How long the companion's lease over a session lasts before the pool's idle limits take over.
pub const LEASE_SECONDS: u64 = 90;
pub const LEASE_MS: i64 = LEASE_SECONDS as i64 * 1_000;

/// The two caps of the session engine, which the bootstrap file's `sessions` block sets.
#[derive(Clone, Debug)]
pub struct SessionCaps {
    /// Bounds the agents that hold a slot, and per key also the agents of its sessions that have taken no slot.
    pub max_agents: usize,
    /// Bounds the sessions that hold a slot, and per key also its sessions that hold no slot, the ended ones included.
    pub max_sessions: usize,
}

impl Default for SessionCaps {
    fn default() -> Self {
        SessionCaps {
            max_agents: 1_024,
            max_sessions: 128,
        }
    }
}
