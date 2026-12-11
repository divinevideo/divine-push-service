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
//! - notification preferences, the preference version stamp, campaign
//!   consent, and the DM push-ticket state — active registrations, monotonic
//!   revocations, the permanent contact stop, and both halves' ordering
//!   stamps (`preferences::delete_user_preferences_before`)
//! - delivery budgets and visit generations for every delivery class —
//!   nonurgent, direct-message, and contact reservations with their
//!   per-ticket decision windows (`notification_delivery::delete_delivery_state`)
//! - visit state, presence, per-session records and work-generation markers
//!   (`activity::delete_account_state`)
//! - bell subscriptions, including this account's membership in every
//!   `notify_watchers:{creator}` set and its own set as a creator, and its
//!   series bells with it: the series forward set, every series watcher set
//!   it is a member of, and the watcher sets of the series it authored
//!   (`redis_store::remove_notify_subscriptions`)
//! - the account's own mute list and its ordering stamp (`mute_list::remove`);
//!   other people's lists that name this account are theirs and stay
//! - like/repost coalescing state: emission window, throttle, pending groups
//!   and per-event dispositions (`coalesce::purge_recipient_state`)
//! - per-recipient delivery claims
//!   (`redis_store::delete_recipient_delivery_claims`)
//! - delivery claims where the deleted account is the video's *author*
//!   (`redis_store::delete_author_delivery_claims`): the owner segment names
//!   the deleted pubkey and the claims can otherwise live for the coordinate's
//!   one-year TTL
//! - orphaned per-device state: fields in the shared per-token hashes and
//!   `stale_tokens` members that name this account with no `user_tokens`
//!   membership pointing at them — from crashed registrations, a lost set, or
//!   state predating this purge itself. The walk is over `token_to_pubkey`,
//!   a field-per-token hash whose fields cannot be named directly
//!   (`redis_store::remove_orphan_device_state`)
//! - the mention-parser's cached copy of the account's public profile
//!   (`delete_profile_cache`)
//!
//! Deliberately kept, with the reason:
//!
//! - `dedup:{event-id}` processing claims. They are event-scoped replay
//!   suppression, name no account, and expire within the replay horizon —
//!   except a vanish's own completion claim, which the handler holds for the
//!   deletion fetch window plus the future skew: a vanish stamped into the
//!   skew is never subsumed by the deletion record, so its claim is the
//!   only thing keeping a completed purge from being re-admitted while the
//!   listener can still fetch the event. The
//!   per-recipient claims with the account as recipient are removed, as are
//!   the author-side coordinate claims; only the bare per-event claims stay.
//! - `device_registration_order:{token-hash}` fences. They fence delayed or
//!   replayed device events after the purge, and their retention spans the
//!   deletion fetch window (the replay horizon at minimum): a vanish is
//!   fetched over that window and exempt from the horizon, so a purge
//!   honoring one still finds the fence that says whether a device
//!   registered before or after the deletion.
//! - The timestamp-less recipient bookkeeping of an account the purge
//!   itself judged *restored* — a post-vanish device token or Live
//!   Activity survived, so the account re-registered from a deletion that
//!   was fetched late. Its delivery budgets and generations, coalescing,
//!   and per-recipient claims are kept as one unit: wiping dedup claims,
//!   coalescing state, or delivery budgets while live endpoints remain
//!   would cause replayed lookback and NIP-33 video edits to re-send
//!   pushes the account already received. The visit state is deliberately
//!   not part of that keep: the owner chose to delete
//!   `notification_activity:{pubkey}` — with presence, the session
//!   records and the work-generation markers — on every purge, restored
//!   account or not, so a restore is treated like a fresh account and its
//!   pre-deletion visit history never survives a deletion.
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
//!   completion timestamp. The hash is enumeration resistance, not
//!   anonymity: anyone holding the pubkey can hash it and confirm the record
//!   is theirs, which is fine because the record reveals nothing the vanish
//!   does not — the NIP-62 request is a public event signed by the account's
//!   own key and already names the account. What the hash does keep is a
//!   never-expiring key that cannot serve as a directory of deleted
//!   accounts; the record's indefinite retention is a deliberate design
//!   point for the owner to sign off on.
//! - The `live_activity_token_owner` bindings of activities that ended before
//!   the purge. Ending erases the id from the owner set and the token from
//!   the hash, so the purge's walk over the account's records cannot name
//!   their key, and deleting a binding at end time would instead free a
//!   still-secret activity token for another signer before its horizon —
//!   the anti-hijack binding deliberately outlives a tombstone. They hold
//!   only the owner's pubkey and expire at their activity's horizon, a few
//!   hours after the vanished account's last post at most.
//!
//! The purge is a sequence of idempotent deletions, not one transaction. It
//! removes the account's tokens first so no delivery path can route to the
//! account while the rest of the purge runs, and the keyspace walks it uses
//! can miss a key created mid-walk. The deletion record closes that class
//! from the moment the purge *starts*: `gate_account_purge` writes it before
//! the purge runs (stamped with the vanish's publication instant clamped to
//! the current Redis time), and every registration, preference update, and
//! Live Activity write consults it inside the same atomic Redis script that
//! applies the write — the device-control script, the preference
//! replacement, the Live Activity upsert — so a write published at or
//! before the recorded instant cannot land between the purge's walk and its
//! completion and survive with no TTL; a write that postdates the record is
//! a live signer's and applies. Redis's single-threaded script ordering
//! closes the remaining window: a write that ran before the record write is
//! swept by the walk that follows it, and a write that runs after is dropped
//! by the record it can now see. For Live Activities the atomic finalize
//! loop in `live_activity::store::purge_owner` additionally keeps a
//! late-arriving card's membership from being deleted out from under it.
//!
//! The handler runs the purge under the per-account in-progress lock of
//! `redis_store::gate_account_purge`, which rejects vanish events older than
//! the recorded deletion, probes the account-scoped families before *every*
//! admission to decide which hourly budget the purge bills, and enforces two
//! global hourly budgets — counting only admitted purges — against a flood of
//! fresh keys; it releases itself if a replica dies mid-purge. A probe-empty
//! account still purges — the scan-swept families are reachable only through
//! the purge's keyspace scans — but it bills the sweep budget, so a flood
//! from fresh keys cannot starve real deletions. The durable deletion record
//! (`account_purge:tombstone:{blake3(pubkey)}`, keyed on a
//! preimage-resistant hash because it never expires and must not retain the
//! raw pubkey the account asked to forget) is written before the budget
//! decision when the probe finds direct state — so a rate-denied deferral of
//! a real account still fences its history — and at admission otherwise, so
//! a fresh-key flood that is rate-denied writes no durable key at all; the
//! record is stamped with the purge's completion when it finishes, and it is
//! never cleared: the notify-list replacement consults it so relay replays cannot
//! rebuild the deleted account's bells — creator or series — the vanish gate consults it so a
//! stale distinct vanish cannot purge a re-registered account, the write
//! scripts consult it to drop late pre-deletion writes, the recipient claim
//! consults it so content arriving after a purge accumulates no delivery
//! state, and a same-key account that
//! re-registers works again through any write published after the record —
//! its replayed pre-deletion history stays dropped. The purge itself receives
//! the vanish's publication instant and keeps any family whose stored
//! instant postdates it, so a deletion fetched late cannot delete a restore.
//! See `gate_account_purge` and `handle_account_deletion` for the full claim
//! lifecycle.

use crate::activity;
use crate::coalesce;
use crate::error::Result;
use crate::live_activity;
use crate::mute_list;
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
    /// Preference, preference-version, campaign-consent and DM push-ticket
    /// keys deleted.
    pub preferences: u64,
    /// Delivery budget and generation keys deleted, every delivery class.
    pub delivery_state: u64,
    /// Visit state, presence, session records and work-generation markers
    /// deleted.
    pub activity_state: u64,
    /// Bell subscription keys and reverse-index memberships removed,
    /// creator bells and series bells together.
    pub subscriptions: u64,
    /// Mute list keys deleted.
    pub mute_list: u64,
    /// Coalescing keys deleted for this account.
    pub coalescing: u64,
    /// Per-recipient delivery claims deleted.
    pub delivery_claims: u64,
    /// Delivery claims deleted where the account was the author.
    pub author_claims: u64,
    /// Orphaned per-device metadata entries removed.
    pub orphan_device_state: u64,
    /// Mention-parser profile cache entries deleted.
    pub profile_cache: u64,
}

/// Removes every account-scoped key the push service holds for `pubkey`.
///
/// `vanish_created_at` is the publication instant of the vanish event being
/// honored. A completed vanish's `dedup` claim outlasts the deletion fetch
/// window — see the module docs — so this purge runs once per deletion.
/// Each stateful family keeps the instant of the write that last
/// applied it — the registration fence for tokens, the preference version,
/// the bell and mute lists' ordering stamps, the Live Activity's `last_at` — and a
/// family whose stored instant postdates the vanish is *newer* state: a
/// historical vanish fetched after the account re-registered must not
/// delete the restore, and a live signer's write landing while the purge
/// runs is kept the same way.
///
/// Families with no per-write instant (delivery budgets, coalescing,
/// per-recipient delivery claims) are removed only when zero live
/// post-vanish tokens or Live Activities survive: wiping dedup claims,
/// coalescing state, or delivery budgets while live endpoints remain would
/// cause reconnect lookback and NIP-33 video edits to re-send duplicate
/// pushes. The visit and session state is the owner-decided exception: it
/// is deleted on every purge, restored account or not, so a restore is
/// treated like a fresh account and its pre-deletion visit history never
/// survives a deletion — the kept list in the module docs records the
/// split. Likewise, author-side video claims
/// are preserved when post-vanish endpoints or watchers survive — the
/// account's own watchers, or the watcher sets of its series — so editing
/// an existing `d-tag` video cannot re-spam followers, and the legacy
/// `SCAN dedup:*` fallback only runs for accounts that held direct state in
/// Redis.
///
/// Idempotent: keys that are already gone are simply gone, so a replayed or
/// concurrent purge produces the same end state.
pub async fn purge_account(
    pool: &RedisPool,
    pubkey: &PublicKey,
    vanish_created_at: u64,
) -> Result<PurgeSummary> {
    let owner = pubkey.to_hex();
    // Tokens go first: with the registered devices gone, no delivery path can
    // route to the account while the rest of the purge runs. Live Activities
    // carry their own FCM tokens outside `user_tokens`, so they end next for
    // the same reason. Both compare the family's stored instant with the
    // vanish: a post-vanish registration or card is a restore, not residue.
    let tokens = redis_store::remove_account_tokens(pool, pubkey, vanish_created_at).await?;
    let live_activities =
        live_activity::store::purge_owner(pool, &owner, vanish_created_at).await?;
    let restored_recipient = redis_store::has_live_account_endpoints(pool, pubkey).await?;
    let preferences =
        preferences::delete_user_preferences_before(pool, &owner, vanish_created_at).await?;
    // The owner's call on the restored account's activity history: the
    // visit state goes on every purge, restored account or not, so a
    // restore is treated like a fresh account — the pre-deletion lifetime
    // visit count, presence, session records and work-generation markers
    // never survive a deletion. The dedup-shaped families below are the
    // only ones a restore still keeps.
    let activity_state = activity::delete_account_state(pool, pubkey).await?;
    let (delivery_state, coalescing, delivery_claims) = if restored_recipient {
        tracing::debug!(
            pubkey = %owner,
            "Preserving delivery budgets and dedup state because post-vanish endpoints survived"
        );
        (0, 0, 0)
    } else {
        let delivery_state = notification_delivery::delete_delivery_state(pool, pubkey).await?;
        let coalescing = coalesce::purge_recipient_state(pool, pubkey).await?;
        let delivery_claims = redis_store::delete_recipient_delivery_claims(pool, pubkey).await?;
        (delivery_state, coalescing, delivery_claims)
    };
    let subscriptions =
        redis_store::remove_notify_subscriptions(pool, pubkey, vanish_created_at).await?;
    let mute_list = mute_list::remove(pool, pubkey, vanish_created_at).await?;
    // A restored author is one whose audience survived the bell sweep:
    // followers (or series subscribers) whose bell lists postdate the
    // vanish re-belled the account after it re-registered, so its
    // author-side claims must be preserved like any other restore.
    let restored_author = restored_recipient
        || redis_store::has_notify_watchers(pool, pubkey).await?
        || subscriptions.authored_series_watchers_remain;
    let had_direct_state = tokens > 0
        || live_activities > 0
        || preferences > 0
        || delivery_state > 0
        || activity_state > 0
        || subscriptions.removed > 0
        || mute_list > 0;
    let author_claims = redis_store::delete_author_delivery_claims(
        pool,
        pubkey,
        vanish_created_at,
        had_direct_state && !restored_author,
    )
    .await?;
    let orphan_device_state = redis_store::remove_orphan_device_state(pool, pubkey).await?;
    let profile_cache = delete_profile_cache(pool, pubkey).await?;

    Ok(PurgeSummary {
        tokens,
        live_activities,
        preferences,
        delivery_state,
        activity_state,
        subscriptions: subscriptions.removed,
        mute_list,
        coalescing,
        delivery_claims,
        author_claims,
        orphan_device_state,
        profile_cache,
    })
}

/// Delete the mention-parser's cached profile for `pubkey`.
///
/// The cache holds the account's public kind-0 metadata — name and picture,
/// fetched from relays while parsing someone else's mentions — under a
/// per-pubkey key, so the purge removes it like any other account-scoped
/// key. The cache write itself is skipped while a deletion record stands
/// (see [`crate::services::mention_parser`]), so this cannot be recreated by
/// a replay; only a profile published after the deletion, cached for a
/// live signer, is fetched again.
async fn delete_profile_cache(pool: &RedisPool, pubkey: &PublicKey) -> Result<u64> {
    let mut conn = match pool.get().await {
        Ok(conn) => conn,
        Err(e) => {
            return Err(crate::error::ServiceError::Internal(format!(
                "Failed to get Redis connection: {}",
                e
            )))
        }
    };
    let deleted: i64 = redis::cmd("DEL")
        .arg(format!("profile_cache:{}", pubkey.to_hex()))
        .query_async(&mut *conn)
        .await
        .map_err(crate::error::ServiceError::Redis)?;
    Ok(deleted.max(0) as u64)
}

/// Redis round-trip tests for the purge and the vanish gate.
///
/// Compiled as an in-crate `#[cfg(test)]` module rather than a
/// `tests/` integration binary on purpose: these tests exercise APIs
/// this change introduces (the `account_purge` module, the gate, the
/// guarded deletes), and the parent verification that demonstrates this
/// fix behaviorally overlays only `tests/` — which must therefore carry
/// files the base commit can compile, so the behavioral tests can run
/// there and fail on the missing behavior instead of failing to build.
/// The in-crate tests run under the same `cargo test` either way.
#[cfg(test)]
#[path = "account_purge_tests.rs"]
mod account_purge_tests;
