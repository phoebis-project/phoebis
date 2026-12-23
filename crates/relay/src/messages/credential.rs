//! The credential that a leg dispatches with.

use phoebis_oauth::{AccessToken, AcquireError};
use phoebis_routing::{Report, RouterHandle};
use phoebis_store::{AccountKind, AccountRow, Secret};

use super::{Relay, LOG_TARGET};
use crate::headers::CredentialKind;

/// A cached API key and the lineage it was read under: the holder's incarnation and lifecycle generation
/// beside the credential generation, since a deleted and recreated id and a disconnected and reconnected one both
/// restart the generation at 1, and an entry keyed on the generation alone would serve the old holder's secret.
pub(super) struct SecretEntry {
    incarnation: u64,
    lifecycle_generation: u64,
    generation: u64,
    secret: Secret,
}

// A poisoned cache mutex means a prior panic happened mid-update, so an entry may not describe its secret.
const SECRETS_POISONED: &str = "relay secret cache mutex poisoned by a prior panic";

/// The credential a request goes out with, and the two facts that go with it: the account identity spliced
/// into the body, and the generation a verdict about it has to name.
pub(super) struct Credential {
    pub(super) account_uuid: Option<String>,
    pub(super) generation: u64,
    pub(super) kind: CredentialKind,
}

impl From<AccessToken> for Credential {
    fn from(token: AccessToken) -> Credential {
        let AccessToken {
            secret,
            generation,
            account_uuid,
            ..
        } = token;
        Credential {
            account_uuid: (!account_uuid.is_empty()).then_some(account_uuid),
            generation,
            kind: CredentialKind {
                kind: AccountKind::Oauth,
                secret,
            },
        }
    }
}

impl Relay {
    /// The credential to dispatch with, from the same snapshot lineage as the row the selection chose: the row
    /// (the router's snapshot at selection), the secret or bundle (the cache entry of that row's holder and
    /// credential generation, read from the registry on a miss alone) and the fence (the router's snapshot once
    /// the credential is in hand), so a worker never waits behind the session memory's flush or an admin write
    /// while the lineage holds. A reload between selection and dispatch that moved the holder, the revision or the
    /// generation past the credential refuses `Stale`. A write landed but not yet swapped passes with the old row
    /// and the cached credential, which belong together. A miss inside that window reads the newer credential. One of
    /// the row's own sign-in goes out under the old row for the one load the reload takes, and for one of another
    /// sign-in the acquisition answers `Stale`, so nothing of it goes out.
    pub(super) async fn credential(
        &self,
        account: &AccountRow,
    ) -> Result<Credential, NoCredential> {
        let expected = self.router.snapshot().credential_generation(&account.id);
        let credential = match account.kind {
            AccountKind::Oauth => match self.manager.acquire_for(account, expected).await {
                Ok(token) => Credential::from(token),
                Err(error) => {
                    tracing::warn!(
                        target: LOG_TARGET,
                        account = %account.id, %error,
                        "no credential for the selected account",
                    );
                    if report_landed(&self.router, &error).await {
                        return Err(NoCredential::Marked);
                    }
                    return Err(NoCredential::Unavailable);
                }
            },
            // The generation comes along so an api_key verdict is fenced by the same rule an OAuth one is.
            AccountKind::ApiKey => match self.api_key_secret(account, expected).await {
                Ok(Some((secret, generation))) => Credential {
                    account_uuid: None,
                    generation,
                    kind: CredentialKind {
                        kind: AccountKind::ApiKey,
                        secret,
                    },
                },
                Ok(None) => {
                    tracing::warn!(
                        target: LOG_TARGET,
                        account = %account.id,
                        "the account has no API key stored",
                    );
                    return Err(NoCredential::Unavailable);
                }
                Err(error) => {
                    tracing::error!(
                        target: LOG_TARGET,
                        account = %account.id, %error,
                        "the stored API key is unreadable",
                    );
                    return Err(NoCredential::Unavailable);
                }
            },
        };
        // Read after the awaits, on the snapshot in force now: an edit and a reload that landed while the
        // credential was being acquired moved the row or its holder, and the credential in hand may be the old
        // one. A generation ahead of the snapshot's under the same holder and revision is a refresh the reload has
        // not caught up with and passes; one behind it is a cache a rotation outran and refuses.
        let current = self.router.snapshot();
        match current.account(&account.id) {
            Some(row)
                if row.incarnation == account.incarnation
                    && row.revision == account.revision
                    && current
                        .credential_generation(&account.id)
                        .is_none_or(|snapshot| credential.generation >= snapshot) =>
            {
                Ok(credential)
            }
            _ => {
                tracing::warn!(
                    target: LOG_TARGET,
                    account = %account.id,
                    "the account changed while its credential was being acquired",
                );
                Err(NoCredential::Stale)
            }
        }
    }

    /// The account's API key and its generation: the cached entry while its holder and lifecycle are the
    /// row's and its generation is at or above the snapshot's, else one store read on a blocking thread, which
    /// replaces the entry under the row's lineage and the generation the store returned. The snapshot's figure
    /// catches up with the store's at the next reload, so a mismatch between the two costs one more read at most.
    async fn api_key_secret(
        &self,
        account: &AccountRow,
        expected: Option<u64>,
    ) -> Result<Option<(Secret, u64)>, String> {
        let cached = self
            .secrets
            .lock()
            .expect(SECRETS_POISONED)
            .get(&account.id)
            .filter(|entry| {
                entry.incarnation == account.incarnation
                    && entry.lifecycle_generation == account.lifecycle_generation
                    && expected.is_none_or(|expected| entry.generation >= expected)
            })
            .map(|entry| (Secret::new(entry.secret.expose()), entry.generation));
        if cached.is_some() {
            return Ok(cached);
        }
        let store = self.store.clone();
        let id = account.id.clone();
        let read = tokio::task::spawn_blocking(move || store.api_key_credential(&id))
            .await
            .map_err(|error| format!("the key read failed: {error}"))?
            .map_err(|error| error.to_string())?;
        // The walk reads its own snapshot: a reload's purge is what takes an id out, and the next miss drops its
        // entry here.
        let current = self.router.snapshot();
        let mut secrets = self.secrets.lock().expect(SECRETS_POISONED);
        secrets.retain(|id, _| current.account(id).is_some());
        let Some((secret, generation)) = read else {
            return Ok(None);
        };
        // A read that lost a race to a newer one of the same holder would put the older key back.
        let newer = secrets.get(&account.id).is_some_and(|entry| {
            entry.incarnation == account.incarnation
                && entry.lifecycle_generation == account.lifecycle_generation
                && entry.generation > generation
        });
        if !newer {
            secrets.insert(
                account.id.clone(),
                SecretEntry {
                    incarnation: account.incarnation,
                    lifecycle_generation: account.lifecycle_generation,
                    generation,
                    secret: Secret::new(secret.expose()),
                },
            );
        }
        Ok(Some((secret, generation)))
    }
}

/// Reports the mark a failed acquisition's refresh landed on the account, and answers whether one had landed. The
/// manager's store write starts no reload, so the mark reaches the routing through this report.
pub(crate) async fn report_landed(router: &RouterHandle, error: &AcquireError) -> bool {
    let Some(mark) = error.landed_mark() else {
        return false;
    };
    router.report(Report::from(mark)).await;
    true
}

/// Why a selected account produced nothing to dispatch with. No answer reaches the caller: the account is
/// already in `attempted`, so each sends the loop back to select without a wire submission.
pub(super) enum NoCredential {
    /// The acquisition's refresh landed the account's `reauth_required` mark, which is already reported.
    Marked,
    /// The account row moved between the selection and the acquisition.
    Stale,
    /// The manager or the store has no credential to hand out.
    Unavailable,
}
