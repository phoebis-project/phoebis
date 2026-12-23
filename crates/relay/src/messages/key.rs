//! The key and the class gate of a request, for the paragraph "The key comes first" of the section "Admission" of
//! `docs/site/relay.md`.

use axum::http::HeaderMap;
use phoebis_routing::{ClientClass, Presented, RegistrySnapshot};
use phoebis_store::ApiKeyRow;

use super::{user_agent, Probe, Relay, LOG_TARGET};
use crate::auth::resolve_key;
use crate::errors::{relay_failure, Failure, KEY_REFUSED};
use crate::identity::{client_of, Client};
use crate::RelayError;

/// The key that the request runs under: a probe's by its id, a caller's by its credential header.
pub(super) fn authenticated(
    snapshot: &RegistrySnapshot,
    probe: Option<&Probe>,
    headers: &HeaderMap,
    received_at: i64,
) -> Result<(ApiKeyRow, Presented), Failure> {
    match probe {
        // Before the body, as for a caller: an unauthenticated probe never holds the request limit either. A
        // recipe retained under an earlier key of this id is that key's, so its probe never runs in the
        // replacement's pool.
        Some(probe) => snapshot
            .authenticate_id(&probe.key_id, probe.key_generation, received_at)
            // A probe authenticates by key id, never by secret, so it never presents a retired one.
            .map(|key| (key.clone(), Presented::Live))
            .map_err(|refusal| {
                tracing::debug!(
                    target: LOG_TARGET,
                    %refusal,
                    key = %probe.key_id,
                    "a probe's key was refused"
                );
                KEY_REFUSED
            }),
        None => resolve_key(snapshot, headers, received_at)
            .map(|(key, presented)| (key.clone(), presented)),
    }
}

/// The client off the user agent alone, refused outside Claude Code.
pub(super) fn admitted_client(headers: &HeaderMap, key: &ApiKeyRow) -> Result<Client, Failure> {
    // The class is read off the user agent alone, with no body read yet to justify: the router admits Claude
    // Code and refuses any other client before the bytes it would never use are even taken off the wire.
    let client = client_of(headers);
    if client.class != ClientClass::ClaudeCode {
        tracing::warn!(
            target: LOG_TARGET,
            user_agent = ?user_agent(headers),
            key = %key.id,
            "a client outside Claude Code sent a request the router admits from Claude Code alone",
        );
        return Err(relay_failure(&RelayError::ClientRefused));
    }
    Ok(client)
}

impl Relay {
    /// Marks the key used under the secret that the caller presented, and leaves it unmarked for a probe.
    pub(super) async fn note_key_use(&self, key: &ApiKeyRow, presented: Presented, probe: bool) {
        // A probe is the router's own traffic; "used" in the key list means a client presented the key.
        if !probe {
            self.router
                .touch_key(&key.id, presented, key.rotated_at)
                .await;
        }
    }
}
