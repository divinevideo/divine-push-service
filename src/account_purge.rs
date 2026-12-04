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
//! - Live Activities: each one is ended through the store's finish script,
//!   dropping its stored FCM token, its device and owner entries and its
//!   token binding (`live_activity::store::purge_owner`)
//! - notification preferences, the preference version stamp and campaign
//!   consent (`preferences::delete_user_preferences`)
//! - delivery budgets and visit generations for both delivery classes
//!   (`notification_delivery::delete_delivery_state`)
//! - visit state, presence, per-session records and work-generation markers
//!   (`activity::delete_account_state`)
//! - bell subscriptions, including this account's membership in every
//!   `notify_watchers:{creator}` set and its own set as a creator
//!   (`redis_store::remove_notify_subscriptions`)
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
//! - The Live Activity tombstone hashes. Ending an activity keeps
//!   `state = ended` (with the owner pubkey, no tokens) until
//!   `windowEndsAt` + 30 minutes, so a replayed `active` registration cannot
//!   restart a card for the deleted account; everything token-bearing in
//!   that module is removed at once.
//! - The account-deletion tombstone itself:
//!   `account_purge:tombstone:{blake3(pubkey)}`. Relay history replays
//!   forever, so the record that keeps replays from rebuilding the account's
//!   state — and late pre-deletion writes from recreating it — can never
//!   expire. It is keyed on a preimage-resistant hash and holds only a
//!   completion timestamp, so the one record the account asked to have
//!   forgotten retains no identifier anyone without the pubkey can use; its
//!   indefinite retention is a deliberate design point for the owner to
//!   sign off on.
//! - The `live_activity_token_owner` bindings of activities that ended before
//!   the purge. Ending erases the id from the owner set and the token from
//!   the hash, so the purge's walk over the account's records cannot name
//!   their key, and deleting a binding at end time would instead free a
//!   still-secret activity token for another signer before its horizon —
//!   the anti-hijack binding deliberately outlives a tombstone. They hold
//!   only the owner's pubkey and expire at their activity's horizon, a few
//!   hours after the vanished account's last post at most.
//! - Orphaned shared per-device entries: a `token_to_pubkey` field or
//!   timezone/capability/release metadata naming this account with no
//!   matching `user_tokens` membership. Every writer keeps the membership
//!   and the shared fields in one atomic script, so the purge cannot create
//!   one and neither can a registration racing the purge; finding
//!   pre-existing ones would mean walking the shared hashes field by field,
//!   O(total devices) per purge. They cannot route a push — delivery looks
//!   tokens up through `user_tokens` — and the stale-token sweep still
//!   removes the fields of any tracked token it reaps.
//!
//! The purge is a sequence of idempotent deletions, not one transaction. It
//! removes the account's tokens first so no delivery path can route to the
//! account while the rest of the purge runs, and the keyspace walks it uses
//! can miss a key created mid-walk. The tombstone the completion records
//! closes the *late* arrivals, which is the replay class the walks cannot:
//! `redis_store::gate_account_write` drops every registration, preference
//! update, and Live Activity write published at or before the recorded
//! completion time — a delayed delivery or relay replay would otherwise
//! rebuild the token, preference, or card state the purge removed, and the
//! completed vanish's claim suppresses the only purge replay. What remains
//! is the purge's own duration: a write landing *mid-purge* passes the
//! gate (the tombstone does not exist yet) and may survive its walk, so it
//! lives no longer than the write's own expiry — and for Live Activities
//! the bounded re-scan in `live_activity::store::purge_owner` closes the
//! window before the owner set is deleted.
//!
//! The handler runs the purge under the per-account in-progress lock of
//! `redis_store::gate_account_purge`, which bounds how often one signer can
//! force the keyspace walks, rejects vanish events older than the recorded
//! deletion, and enforces a global hourly budget against a flood of fresh
//! keys; it releases itself if a replica dies mid-purge. Completing the
//! purge also records a durable tombstone
//! (`account_purge:tombstone:{blake3(pubkey)}`, keyed on a
//! preimage-resistant hash because it never expires and must not retain the
//! raw pubkey the account asked to forget) stamped with the purge's
//! completion time: the notify-list replacement consults it so relay
//! replays cannot rebuild the deleted account's bells, the vanish gate
//! consults it so a stale distinct vanish cannot purge a re-registered
//! account, the write gate consults it to drop late pre-deletion writes,
//! and a same-key account that re-registers is restored by any write
//! published after the completion time. See `gate_account_purge` and
//! `handle_account_deletion` for the full claim lifecycle.

use crate::activity;
use crate::coalesce;
use crate::error::Result;
use crate::live_activity;
use crate::notification_delivery;
use crate::preferences;
use crate::redis_store::{self, RedisPool};
use nostr_sdk::PublicKey;

/// What one purge removed, for the completion log.
#[derive(Debug)]
pub struct PurgeSummary {
    /// Device tokens deregistered, each with its shared-hash entries.
    pub tokens: usize,
    /// Live Activities ended, with their token bindings and owner keys.
    pub live_activities: u64,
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
    let owner = pubkey.to_hex();
    // Tokens go first: with the registered devices gone, no delivery path can
    // route to the account while the rest of the purge runs. Live Activities
    // carry their own FCM tokens outside `user_tokens`, so they end next for
    // the same reason.
    let tokens = redis_store::remove_account_tokens(pool, pubkey).await?;
    let live_activities = live_activity::store::purge_owner(pool, &owner).await?;
    let preferences = preferences::delete_user_preferences(pool, &owner).await?;
    let delivery_state = notification_delivery::delete_delivery_state(pool, pubkey).await?;
    let activity_state = activity::delete_account_state(pool, pubkey).await?;
    let subscriptions = redis_store::remove_notify_subscriptions(pool, pubkey).await?;
    let coalescing = coalesce::purge_recipient_state(pool, pubkey).await?;
    let delivery_claims = redis_store::delete_recipient_delivery_claims(pool, pubkey).await?;

    Ok(PurgeSummary {
        tokens,
        live_activities,
        preferences,
        delivery_state,
        activity_state,
        subscriptions,
        coalescing,
        delivery_claims,
    })
}
