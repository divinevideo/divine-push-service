//! Account deletion purge.
//!
//! A NIP-62 request to vanish (kind 62) is the signal that an account was
//! deleted: it is signed by the account's own key, and divine-mobile publishes
//! one when a user deletes their Divine account. This module removes every
//! account-scoped key the push service holds for that signer, so a deleted
//! account's device tokens, notification preferences and delivery history go
//! with it, as the privacy policy's "option to completely delete account"
//! implies.
//!
//! Each key family is deleted by the module that owns it:
//!
//! - device tokens and their entries in the shared per-device hashes
//!   (`redis_store::remove_account_tokens`)
//! - notification preferences, the preference version stamp and campaign
//!   consent (`preferences::delete_user_preferences`)
//! - delivery budgets and visit generations for both delivery classes
//!   (`notification_delivery::delete_delivery_state`)
//! - visit state, presence, per-session records and work-generation markers
//!   (`activity::delete_account_state`)
//! - bell subscriptions, including this account's membership in every
//!   `notify_watchers:{creator}` set (`redis_store::remove_notify_subscriptions`)
//! - like/repost coalescing state: emission window, throttle, pending groups
//!   and per-event dispositions (`coalesce::purge_recipient_state`)
//! - per-recipient delivery claims
//!   (`redis_store::delete_recipient_delivery_claims`)
//!
//! Deliberately kept, with the reason:
//!
//! - `dedup:{event-id}` processing claims. They are event-scoped replay
//!   suppression, name no account, and expire within the replay horizon. The
//!   per-recipient claims with the account as recipient are removed; the ones
//!   naming a deleted account only as a video's author describe other
//!   recipients' delivery state and go inert once the relays erase the
//!   vanished account's events.
//! - `device_registration_order:{token-hash}` fences. They fence delayed or
//!   replayed device events after the purge and expire within the replay
//!   horizon.
//! - Live Activity state. The worker stops updating at `windowEndsAt` and
//!   every key in that module expires at the window's horizon, so nothing
//!   outlives the activity by more than its own grace period.
//!
//! The purge is a sequence of idempotent deletions, not one transaction. It
//! removes the account's tokens first so no delivery path can route to the
//! account while the rest of the purge runs, and the keyspace walks it uses
//! can miss a key created mid-walk — with tokens gone, nothing can create one
//! for this account except a replay that would have expired anyway.

use crate::activity;
use crate::coalesce;
use crate::error::Result;
use crate::notification_delivery;
use crate::preferences;
use crate::redis_store::{self, RedisPool};
use nostr_sdk::PublicKey;

/// What one purge removed, for the completion log.
#[derive(Debug)]
pub struct PurgeSummary {
    /// Device tokens deregistered, each with its shared-hash entries.
    pub tokens: usize,
    /// Preference, preference-version and campaign-consent keys deleted.
    pub preferences: u64,
    /// Delivery budget and generation keys deleted, both delivery classes.
    pub delivery_state: u64,
    /// Visit state, presence, session records and work-generation markers
    /// deleted.
    pub activity_state: u64,
    /// Bell subscription keys and reverse-index memberships removed.
    pub subscriptions: u64,
    /// Coalescing keys deleted for this account.
    pub coalescing: u64,
    /// Per-recipient delivery claims deleted.
    pub delivery_claims: u64,
}

/// Removes every account-scoped key the push service holds for `pubkey`.
///
/// Idempotent: keys that are already gone are simply gone, so a replayed or
/// concurrent purge produces the same end state.
pub async fn purge_account(pool: &RedisPool, pubkey: &PublicKey) -> Result<PurgeSummary> {
    // Tokens go first: with the registered devices gone, no delivery path can
    // route to the account while the rest of the purge runs.
    let tokens = redis_store::remove_account_tokens(pool, pubkey).await?;
    let preferences = preferences::delete_user_preferences(pool, &pubkey.to_hex()).await?;
    let delivery_state = notification_delivery::delete_delivery_state(pool, pubkey).await?;
    let activity_state = activity::delete_account_state(pool, pubkey).await?;
    let subscriptions = redis_store::remove_notify_subscriptions(pool, pubkey).await?;
    let coalescing = coalesce::purge_recipient_state(pool, pubkey).await?;
    let delivery_claims = redis_store::delete_recipient_delivery_claims(pool, pubkey).await?;

    Ok(PurgeSummary {
        tokens,
        preferences,
        delivery_state,
        activity_state,
        subscriptions,
        coalescing,
        delivery_claims,
    })
}
