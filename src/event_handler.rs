//! Event handler for diVine Push Service
//!
//! Handles Nostr events and routes them to appropriate notification handlers.
//! Supports:
//! - Token registration/deregistration (kinds 3079/3080)
//! - Account deletion (NIP-62 request to vanish, kind 62)
//! - Notification types: likes, comments, mentions, reposts, direct messages,
//!   and new posts

use crate::{
    coalesce,
    crypto::CryptoService,
    deleted_target,
    error::Result,
    fcm_sender, live_activity,
    models::FcmPayload,
    mute_list::{self, KIND_MUTE_LIST},
    preferences::{self, NotificationType, UserPreferences},
    redis_store,
    series::{self, SeriesCoordinate},
    state::AppState,
};
use futures_util::{stream, StreamExt};
use nostr_sdk::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc::Receiver;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, instrument, trace, warn};

/// Context for event processing to distinguish historical from live events
#[derive(Debug, Clone, Copy)]
pub enum EventContext {
    /// Historical event being replayed (e.g., during startup or reconnection)
    Historical,
    /// Durable preference replay, acknowledged after its Redis application.
    PreferenceReplay(u64),
    /// Live event received in real-time
    Live,
}

// Control event kinds for push notification management
const KIND_REGISTRATION: u16 = 3079;
const KIND_DEREGISTRATION: u16 = 3080;
const KIND_PREFERENCES_UPDATE: u16 = 3083;
/// NIP-62 request to vanish: the signer asks for everything held about their
/// key to be erased. divine-mobile publishes one when a user deletes their
/// Divine account, and this service answers it by purging the account's data.
const KIND_ACCOUNT_DELETE: u16 = 62;
const KIND_VIDEO: u16 = 34236;
const MAX_FANOUT_ATTEMPTS: u16 = 12;

/// NIP-51 people list carrying new-post ("bell") subscriptions: creators as
/// `p` tags and, as a Divine extension, series as `a` tags.
const KIND_NOTIFY_LIST: u16 = 30000;

/// Reserved `d` tag identifying a notify list among the user's kind 30000 lists.
pub const NOTIFY_LIST_D_TAG: &str = "notify";

// Replay horizon: ignore events older than this
const REPLAY_HORIZON_DAYS: u64 = 7;
pub(crate) const REPLAY_HORIZON_SECS: u64 = REPLAY_HORIZON_DAYS * 24 * 60 * 60;
pub(crate) const CONTROL_EVENT_FUTURE_SKEW_SECS: u64 = 300;

/// Whether this event is a notify list, which is exempt from the replay horizon.
///
/// Notify lists are replaceable: a list published three months ago and never
/// touched since is still the user's current subscription set. Aging one out
/// would silently drop every bell on it until the user happened to republish.
///
/// Checks the `d` tag as well as the kind, for the same reason
/// `handle_notify_list_update` does: the relay-side `#d` filter should already
/// guarantee it, but a buggy or hostile relay can send any kind 30000 it likes,
/// and the exemption should cover exactly the events it exists for.
pub fn is_notify_list(event: &Event) -> bool {
    event.kind.as_u16() == KIND_NOTIFY_LIST && event.tags.identifier() == Some(NOTIFY_LIST_D_TAG)
}

/// Whether this event is a NIP-62 request to vanish that this service must
/// honor: kind 62 with a `relay` tag naming `ALL_RELAYS` (the NIP's global
/// form) or the configured relay URL itself.
///
/// NIP-62 scopes a vanish to the relays it tags: one addressed only to some
/// other relay deletes that relay's copies, not this service's push data, and
/// must be ignored here. The relay-side subscription cannot filter on the
/// multi-letter `relay` tag, so the scoping runs client-side.
///
/// Checked here and again in `handle_account_deletion`, for the same reason
/// `is_notify_list` checks the `d` tag: the relay-side filter should already
/// guarantee the shape, but a buggy or hostile relay can send any kind 62 it
/// likes, and the replay-horizon exemption below should cover exactly the
/// events it exists for.
pub fn is_account_delete(event: &Event, relay_url: &str) -> bool {
    event.kind.as_u16() == KIND_ACCOUNT_DELETE
        && event
            .tags
            .iter()
            .any(|tag| relay_tag_targets(tag, relay_url))
}

/// Whether one `relay` tag addresses this service's relay: the NIP-62 global
/// marker `ALL_RELAYS` (the NIP requires it in exactly that uppercase form),
/// or the configured relay URL — compared ignoring a trailing slash, the one
/// spelling difference a client's tag and this service's config can carry
/// for the same relay.
fn relay_tag_targets(tag: &Tag, relay_url: &str) -> bool {
    if tag.kind() != TagKind::Relay {
        return false;
    }
    let Some(value) = tag.content() else {
        return false;
    };
    let value = value.trim();
    value == "ALL_RELAYS" || value.trim_end_matches('/') == relay_url.trim().trim_end_matches('/')
}

/// Whether a kind 62 carries any non-empty `relay` tag at all — the shape
/// NIP-62 requires of a vanish request, with no relay of its own attached.
fn has_any_relay_tag(event: &Event) -> bool {
    event.tags.iter().any(|tag| {
        tag.kind() == TagKind::Relay && tag.content().is_some_and(|v| !v.trim().is_empty())
    })
}

/// Whether the handler loop should drop this event as beyond the replay
/// horizon.
///
/// Extracted from `run()` so the exemptions are covered by a test. Getting
/// this composition wrong is silent: bells set more than
/// `REPLAY_HORIZON_DAYS` ago simply never rebuild, a preference snapshot
/// arriving late never lands, and a vanish published during a long outage
/// never purges, and nothing logs an error.
///
/// Notify lists and mute lists are exempt because they are replaceable state
/// that never goes stale. Preference updates are exempt because a snapshot
/// orders against its stored version and the contact-alert replay depends on
/// landing every one.
/// Vanish requests are exempt because they are one-shot deletion
/// signals: the account is gone whatever the event's age, the purge is
/// idempotent, and aging the event out would permanently strand whatever the
/// service still holds for the signer. The listener gives kind 62 its own,
/// longer fetch window (`account_deletion_window_days`) and re-fetches it on
/// every reconnect, so the exemption is paired with a path that can actually
/// deliver old events.
///
/// This unscoped form treats every `relay`-tagged kind 62 as exempt, whatever
/// relay the tag names. The handler loop uses the relay-scoped form
/// [`is_beyond_replay_horizon_scoped`], which exempts only the vanishes
/// NIP-62 addresses to this service; this signature and its semantics are the
/// base-compatible surface the overlaid `tests/` files compile against — the
/// parent verification that demonstrates this change behaviorally rebuilds
/// the base commit with the changed `tests/` files, so those files can only
/// call what the base library already exports (see the convention note in
/// `src/account_purge_tests.rs`).
pub fn is_beyond_replay_horizon(event: &Event) -> bool {
    is_event_too_old(event)
        && !is_notify_list(event)
        && event.kind.as_u16() != KIND_MUTE_LIST
        && event.kind.as_u16() != KIND_PREFERENCES_UPDATE
        && !(event.kind.as_u16() == KIND_ACCOUNT_DELETE && has_any_relay_tag(event))
}

/// The relay-scoped replay-horizon check the handler loop applies: identical
/// to [`is_beyond_replay_horizon`] except that a kind 62 is exempt only when
/// `is_account_delete` accepts it — a vanish NIP-62 addresses to this service
/// (`ALL_RELAYS` or `relay_url`, the configured relay URL). One tagged only
/// with another relay's URL is not this service's to honor, so it ages out
/// like any other event instead of being routed just to be ignored, and a
/// fresh copy is still turned away by the handler's own scoping check.
pub fn is_beyond_replay_horizon_scoped(event: &Event, relay_url: &str) -> bool {
    is_event_too_old(event)
        && !is_notify_list(event)
        && event.kind.as_u16() != KIND_MUTE_LIST
        && event.kind.as_u16() != KIND_PREFERENCES_UPDATE
        && !is_account_delete(event, relay_url)
}

/// Whether the handler loop should claim this event before routing it.
///
/// Device events retain the coarse claim. Preference events order replacements
/// and persist them atomically, so a failed update must remain retryable.
/// Content delivery instead claims `(event_id, recipient)` immediately before
/// FCM, so a failed or interrupted recipient cannot consume every recipient
/// behind it. Notify lists remain idempotent through their atomic replacement
/// script, and unrelated event kinds do no work here.
///
/// Vanish requests (kind 62) also claim inside their own handler instead of
/// here, but in the opposite direction: the completion claim is written only
/// after the purge succeeds, while the handler holds a short per-account
/// in-progress lock. A replay therefore retries any purge that did not
/// complete, while a completed one stays suppressed even if the account
/// re-registered in the meantime, and a repeat vanish that would find nothing
/// is throttled away without re-walking the keyspace.
pub fn requires_event_claim(event: &Event) -> bool {
    matches!(event.kind.as_u16(), KIND_REGISTRATION | KIND_DEREGISTRATION)
}

/// Check if event is targeted to this service via p tag
fn is_event_for_service(event: &Event, service_pubkey: &PublicKey) -> bool {
    event
        .tags
        .iter()
        .filter(|t| t.kind() == TagKind::p())
        .filter_map(|t| t.content())
        .any(|pubkey_str| {
            PublicKey::from_str(pubkey_str)
                .map(|pk| pk == *service_pubkey)
                .unwrap_or(false)
        })
}

/// Check if an event is too old based on the replay horizon
pub fn is_event_too_old(event: &Event) -> bool {
    use std::time::Duration;

    let horizon = Timestamp::now() - Duration::from_secs(REPLAY_HORIZON_SECS);
    event.created_at < horizon
}

/// Main event handler loop
pub async fn run(
    state: Arc<AppState>,
    mut event_rx: Receiver<(Box<Event>, EventContext)>,
    token: CancellationToken,
) -> Result<()> {
    info!("Starting diVine event handler...");

    loop {
        tokio::select! {
            biased;
            _ = token.cancelled() => {
                info!("Event handler cancellation received. Shutting down...");
                break;
            }

            maybe_event = event_rx.recv() => {
                let Some((event, context)) = maybe_event else {
                    info!("Event channel closed. Event handler shutting down.");
                    break;
                };

                let event_id = event.id;
                let event_kind = event.kind;
                let pubkey = event.pubkey;

                debug!(event_id = %event_id, kind = %event_kind, pubkey = %pubkey, context = ?context, "Event handler received event");

                // Check replay horizon - ignore events that are too old.
                // Notify lists are exempt: they are replaceable subscription
                // state, not a timely trigger, so age says nothing about
                // whether they are current.
                if is_beyond_replay_horizon_scoped(&event, &state.settings.nostr.relay_url) {
                    debug!(event_id = %event_id, created_at = %event.created_at, "Ignoring old event beyond replay horizon");
                    continue;
                }

                // Atomically claim the event to prevent duplicate processing across
                // replicas. Notify lists and account preferences apply their own
                // atomic replacement, so a storage failure is safe to replay.
                if requires_event_claim(&event) {
                    let claimed = tokio::select! {
                        biased;
                        _ = token.cancelled() => {
                            info!("Event handler cancelled while claiming event {}.", event_id);
                            break;
                        }
                        claim_result = redis_store::try_claim_event(
                            &state.redis_pool,
                            &event_id,
                            state.settings.service.processed_event_ttl_secs,
                        ) => {
                            match claim_result {
                                Ok(claimed) => claimed,
                                Err(e) => {
                                    error!(event_id = %event_id, error = %e, "Failed to claim event");
                                    continue;
                                }
                            }
                        }
                    };

                    if !claimed {
                        trace!(event_id = %event_id, "Skipping already claimed event");
                        continue;
                    }
                }

                // Route the event based on its type
                let handler_result = route_event(&state, &event, context, token.clone()).await;

                if let EventContext::PreferenceReplay(generation) = context {
                    state.fcm_client.contact_readiness().applied(generation, handler_result.is_ok());
                }

                match handler_result {
                    Ok(_) => {
                        trace!(event_id = %event_id, kind = %event_kind, "Handler finished successfully");
                    }
                    Err(e) => {
                        error!(event_id = %event_id, error = %e, "Failed to handle event");
                    }
                }

                crate::metrics::event_processed();

                if token.is_cancelled() {
                    info!(event_id = %event_id, "Event handler cancellation detected after processing event.");
                    break;
                }
            }
        }
    }

    info!("Event handler shut down.");
    Ok(())
}

/// Route event to appropriate handler based on event kind
async fn route_event(
    state: &AppState,
    event: &Event,
    context: EventContext,
    token: CancellationToken,
) -> Result<()> {
    let event_kind = event.kind;
    let event_id = event.id;
    let kind_num = event_kind.as_u16();

    // Notify lists are addressed to the world, not to this service, so they are
    // routed before the control-event block and deliberately outside its p-tag
    // gate. They are also processed in both the historical and live paths: the
    // reverse index must be rebuilt from history or a restart drops every
    // subscription until each user happens to republish.
    if kind_num == KIND_NOTIFY_LIST {
        return handle_notify_list_update(state, event).await;
    }

    // Mute lists are the same: published to the world, and loaded from history
    // as well as live.
    if kind_num == KIND_MUTE_LIST {
        let applied = mute_list::apply(&state.redis_pool, event).await?;
        debug!(event_id = %event_id, applied, "Handled a mute list update");
        return Ok(());
    }

    // A vanish request is addressed to relays, not to this service, so like
    // notify lists it is routed before the control-event block and outside its
    // p-tag gate. It is also processed in the historical path: a deletion
    // published while the service was down must still purge on the next
    // startup replay.
    if kind_num == KIND_ACCOUNT_DELETE {
        return handle_account_deletion(state, event).await;
    }

    // Check for push notification management events (3079/3080/3083)
    let is_control_event = kind_num == KIND_REGISTRATION
        || kind_num == KIND_DEREGISTRATION
        || kind_num == KIND_PREFERENCES_UPDATE;

    if is_control_event {
        debug!(event_id = %event_id, kind = %event_kind, "Processing control event");

        // Check if this event is targeted to our service via p tag
        if let Some(ref service_keys) = state.service_keys {
            if !is_event_for_service(event, &service_keys.public_key()) {
                debug!(event_id = %event_id, kind = %event_kind, "Ignoring control event not targeted to our service");
                return Ok(());
            }
            debug!(event_id = %event_id, "Control event is for this service");
        } else {
            warn!("No service keys configured - cannot filter by p tag");
        }

        // Route to appropriate control handler
        if kind_num == KIND_REGISTRATION {
            return handle_registration(state, event).await;
        } else if kind_num == KIND_DEREGISTRATION {
            return handle_deregistration(state, event).await;
        } else if kind_num == KIND_PREFERENCES_UPDATE {
            return handle_preferences_update(state, event).await;
        } else {
            return Ok(());
        }
    }

    // Skip notification processing for historical events
    if matches!(
        context,
        EventContext::Historical | EventContext::PreferenceReplay(_)
    ) {
        debug!(event_id = %event_id, "Skipping notification processing for historical event");
        return Ok(());
    }

    // Handle content events that may trigger notifications
    handle_content_event(state, event, token).await
}

/// Handle token registration (kind 3079)
async fn handle_registration(state: &AppState, event: &Event) -> Result<()> {
    assert!(event.kind.as_u16() == KIND_REGISTRATION);

    // Validate that content is NIP-44 encrypted
    if let Err(e) = CryptoService::validate_encrypted_content(&event.content) {
        error!(
            event_id = %event.id, pubkey = %event.pubkey, error = %e,
            "Received registration with plaintext token - rejecting"
        );
        return Ok(()); // Don't process plaintext tokens
    }

    // Get crypto service from state
    let crypto_service = match &state.crypto_service {
        Some(service) => service,
        None => {
            error!(event_id = %event.id, "No crypto service configured - cannot decrypt tokens");
            return Ok(());
        }
    };

    // A recorded deletion outranks anything the account published before it:
    // a delayed delivery or relay replay of a pre-deletion registration would
    // otherwise rebuild the token state the purge removed, and the completed
    // vanish's claim suppresses the only purge replay, so the recreation
    // would survive. The record exists from the moment a purge starts, so a
    // registration racing a running purge is fenced too. A registration
    // published *after* the recorded instant can only come from the signer
    // being alive again — it applies, and it is the account's restore; the
    // record deliberately stays, so the account's replayed pre-deletion
    // history stays dropped and stale vanishes stay subsumed. The Live
    // Activity route is gated here too: its card writes carry the device's
    // FCM token independent of `user_tokens`, so the purge has to fence them
    // as well.
    if redis_store::gate_account_write(&state.redis_pool, &event.pubkey, event.created_at.as_secs())
        .await?
        == redis_store::AccountWriteGate::DeletedAccount
    {
        debug!(
            event_id = %event.id, pubkey = %event.pubkey, created_at = %event.created_at,
            "Dropping registration published before the account's recorded deletion"
        );
        return Ok(());
    }

    // Decrypt the NIP-44 content
    let (token_payload, route) =
        match crypto_service.decrypt_registration_payload(&event.content, &event.pubkey) {
            Ok(decrypted) => decrypted,
            Err(e) => {
                error!(
                    event_id = %event.id, pubkey = %event.pubkey, error = %e,
                    "Failed to decrypt registration token"
                );
                return Ok(()); // Don't fail the whole handler for decryption errors
            }
        };

    let fcm_token = token_payload.token.trim();
    if fcm_token.is_empty() {
        warn!(
            event_id = %event.id, pubkey = %event.pubkey,
            "Received registration event with empty token after decryption"
        );
        return Ok(());
    }

    // A Live Activity registration never registers the device, whatever the
    // feature flag or `notificationsAuthorized` say: a phone that declined
    // notifications must not land in `user_tokens:*`.
    if route.is_live_activity() {
        return live_activity::registration::handle(
            state,
            event,
            fcm_token,
            route.activity.as_ref(),
        )
        .await;
    }

    // An invalid optional timezone must not drop the registration. Legacy
    // social delivery remains available without it; campaigns still require it.
    let timezone_offset_minutes = token_payload
        .timezone_offset_minutes
        .filter(|offset| (-720..=840).contains(offset));
    if token_payload.timezone_offset_minutes.is_some() && timezone_offset_minutes.is_none() {
        warn!(
            event_id = %event.id,
            pubkey = %event.pubkey,
            "Ignoring an out-of-range optional timezone offset"
        );
    }

    let release_metadata = crate::release_eligibility::DeviceReleaseMetadata::from_registration(
        token_payload.platform.as_deref(),
        token_payload.install_channel.as_deref(),
        token_payload.app_version.as_deref(),
    );
    match redis_store::apply_device_registration(
        &state.redis_pool,
        event,
        &token_payload,
        release_metadata.as_ref(),
        // Fence retention must cover the vanish fetch window, so a
        // late-fetched deletion can still tell a restored device's
        // registration from residue the registration predates.
        state.settings.service.account_deletion_window_secs(),
    )
    .await
    {
        Ok(redis_store::DeviceControlOutcome::Applied { previous_owner }) => {
            if let Some(previous_owner) =
                previous_owner.filter(|owner| *owner != event.pubkey.to_hex())
            {
                warn!(
                    event_id = %event.id, pubkey = %event.pubkey, %previous_owner,
                    "Token re-registration: token moved from a different pubkey"
                );
            }
            info!(event_id = %event.id, pubkey = %event.pubkey, "Registered/Updated encrypted token");
        }
        Ok(redis_store::DeviceControlOutcome::InvalidTimestamp) => {
            warn!(event_id = %event.id, pubkey = %event.pubkey, "Rejected device registration outside accepted time window");
        }
        // Registrations are never ownership-checked, so only superseded ones land here.
        Ok(
            redis_store::DeviceControlOutcome::Superseded
            | redis_store::DeviceControlOutcome::NotOwner { .. },
        ) => {
            debug!(event_id = %event.id, "Ignored superseded device registration");
        }
        // The registration lost the race with a purge: the deletion record
        // appeared between the handler's early gate and this script.
        Ok(redis_store::DeviceControlOutcome::DeletedAccount) => {
            debug!(
                event_id = %event.id, pubkey = %event.pubkey, created_at = %event.created_at,
                "Dropping registration raced by the account's deletion record"
            );
        }
        Err(e) => {
            return Err(e);
        }
    }
    Ok(())
}

/// Handle token deregistration (kind 3080)
async fn handle_deregistration(state: &AppState, event: &Event) -> Result<()> {
    assert!(event.kind.as_u16() == KIND_DEREGISTRATION);

    // Validate that content is NIP-44 encrypted
    if let Err(e) = CryptoService::validate_encrypted_content(&event.content) {
        error!(
            event_id = %event.id, pubkey = %event.pubkey, error = %e,
            "Received deregistration with plaintext token - rejecting"
        );
        return Ok(()); // Don't process plaintext tokens
    }

    // Get crypto service from state
    let crypto_service = match &state.crypto_service {
        Some(service) => service,
        None => {
            error!(event_id = %event.id, "No crypto service configured - cannot decrypt tokens");
            return Ok(());
        }
    };

    // Decrypt the NIP-44 content
    let token_payload = match crypto_service.decrypt_token_payload(&event.content, &event.pubkey) {
        Ok(payload) => payload,
        Err(e) => {
            error!(
                event_id = %event.id, pubkey = %event.pubkey, error = %e,
                "Failed to decrypt deregistration token"
            );
            return Ok(()); // Don't fail the whole handler for decryption errors
        }
    };

    let fcm_token = token_payload.token.trim();
    if fcm_token.is_empty() {
        warn!(
            event_id = %event.id, pubkey = %event.pubkey,
            "Received deregistration event with empty token after decryption"
        );
        return Ok(());
    }

    match redis_store::apply_device_deregistration(
        &state.redis_pool,
        event,
        fcm_token,
        state.settings.service.account_deletion_window_secs(),
    )
    .await?
    {
        redis_store::DeviceControlOutcome::Applied {
            previous_owner: Some(_),
        } => {
            info!(event_id = %event.id, pubkey = %event.pubkey, "Deregistered encrypted token");
        }
        redis_store::DeviceControlOutcome::Applied {
            previous_owner: None,
        }
        | redis_store::DeviceControlOutcome::NotOwner { owner: None } => {
            debug!(
                event_id = %event.id, pubkey = %event.pubkey,
                "Token not found for deregistration"
            );
        }
        redis_store::DeviceControlOutcome::NotOwner { owner: Some(owner) } => {
            warn!(
                event_id = %event.id, pubkey = %event.pubkey, %owner,
                "Deregistration rejected: token belongs to a different pubkey"
            );
        }
        redis_store::DeviceControlOutcome::Superseded => {
            debug!(event_id = %event.id, "Ignored superseded device deregistration");
        }
        redis_store::DeviceControlOutcome::InvalidTimestamp => {
            warn!(event_id = %event.id, pubkey = %event.pubkey, "Rejected device deregistration outside accepted time window");
        }
        // The deletion-record check inside the control script is
        // register-only — a deregistration removes state and can never
        // rebuild a deleted account's — so this arm is unreachable for
        // deregistrations and exists only to satisfy the match.
        redis_store::DeviceControlOutcome::DeletedAccount => {
            debug!(event_id = %event.id, "Ignored deregistration against a deleted account");
        }
    }

    // Preferences are identity-scoped, while deregistration removes one device token.
    // Keep the account's choices so signing out or switching accounts cannot reset them.

    Ok(())
}

/// How long the per-account in-progress purge lock is held. It must
/// comfortably outlast one purge — a bounded walk of the keyspace's SCAN
/// pages plus a bounded set of per-token and per-activity writes. A purge
/// that somehow outlives it only risks a second concurrent purge of the same
/// account, which is idempotent; a crashed replica's lock always expires,
/// which is what lets a replay retry.
const ACCOUNT_PURGE_LOCK_SECS: u64 = 600;

/// Handle an account deletion (NIP-62 request to vanish, kind 62).
///
/// divine-mobile publishes a kind 62 vanish request when a user deletes their
/// Divine account, and the signer is the account being deleted, so the
/// signature is the authorization. NIP-62 scopes a vanish to the relays its
/// `relay` tags name, so only a request tagging `ALL_RELAYS` or this
/// service's configured relay URL is honored; a kind 62 addressed only to
/// some other relay is ignored.
///
/// Claim lifecycle: the purge runs under the short per-account in-progress
/// lock that `redis_store::gate_account_purge` takes, and the seven-day
/// `dedup:{event.id}` completion claim is written only after the purge
/// succeeds — last, inside the completion script, so a partial failure can
/// never claim the event without the protection the rest of the record
/// provides. A crash mid-purge, a purge error, or a failure while recording
/// the completion all leave the event unclaimed, so the next replay retries
/// the idempotent purge; only a purge that finished ever suppresses the
/// event. Passing the gate's stale check writes the durable deletion record
/// immediately — before the probe and the budgets decide anything else, so
/// an empty-account admission and a rate-denied deferral fence the account's
/// history too — stamped with the vanish's publication instant clamped to the
/// current Redis time, so pre-deletion writes racing the purge on another
/// replica are dropped rather than landing between the purge's walk and its
/// completion, and completing the purge raises the record to the finish time.
/// The record is never cleared: older vanish events — a different id fetched
/// after the account re-registered — are claimed and skipped instead of
/// purging the re-registered data, the notify-list replacement consults it so
/// relay replays cannot rebuild the deleted account's bells — creator or
/// series — and a same-key
/// account that re-registers works again through any write published after
/// the record. The purge runs for every admitted vanish — empty accounts on
/// the sweep budget, accounts with state on the real-deletion budget — and
/// keeps any family whose stored instant postdates the vanish, so a deletion
/// fetched late cannot delete a restore; see `gate_account_purge` and
/// `purge_account` for the exact rules.
async fn handle_account_deletion(state: &AppState, event: &Event) -> Result<()> {
    assert!(event.kind.as_u16() == KIND_ACCOUNT_DELETE);

    if !is_account_delete(event, &state.settings.nostr.relay_url) {
        debug!(
            event_id = %event.id, pubkey = %event.pubkey,
            "Ignoring kind 62 not addressed to this relay; not a NIP-62 request this service honors"
        );
        return Ok(());
    }

    // As with the other control events, a far-future timestamp cannot keep a
    // claim alive beyond the skew window. A vanish does not order against
    // later writes, so this only bounds how long a hostile timestamp can hold
    // the lock before a corrected request can replace it.
    if event.created_at.as_secs()
        > Timestamp::now()
            .as_secs()
            .saturating_add(CONTROL_EVENT_FUTURE_SKEW_SECS)
    {
        debug!(
            event_id = %event.id, pubkey = %event.pubkey,
            "Ignoring kind 62 with a future timestamp beyond the accepted skew"
        );
        return Ok(());
    }

    // A completed vanish's claim must outlast every window that can still
    // fetch the event: the listener re-fetches the deletion window hourly,
    // and a vanish stamped into the future skew is never subsumed by the
    // deletion record (its stamp sits above the record forever), so the
    // claim is the only thing keeping a completed purge from being
    // re-admitted while the event can still arrive. A distinct newer
    // vanish — even one published inside the first event's future window —
    // carries its own event id, so it is never mistaken for this replay.
    let claim_ttl = state.settings.service.processed_event_ttl_secs.max(
        state.settings.service.account_deletion_window_secs() + CONTROL_EVENT_FUTURE_SKEW_SECS,
    );
    match redis_store::gate_account_purge(
        &state.redis_pool,
        &event.id,
        &event.pubkey,
        event.created_at.as_secs(),
        ACCOUNT_PURGE_LOCK_SECS,
        claim_ttl,
        state.settings.service.account_purge_max_per_hour,
    )
    .await?
    {
        redis_store::AccountPurgeGate::Run => {}
        redis_store::AccountPurgeGate::AlreadyCompleted => {
            debug!(
                event_id = %event.id, pubkey = %event.pubkey,
                "Skipping already processed vanish request"
            );
            return Ok(());
        }
        redis_store::AccountPurgeGate::InProgress => {
            debug!(
                event_id = %event.id, pubkey = %event.pubkey,
                "Skipping vanish request; another purge for this account is in progress"
            );
            return Ok(());
        }
        redis_store::AccountPurgeGate::SubsumedVanish => {
            debug!(
                event_id = %event.id, pubkey = %event.pubkey,
                "Skipping vanish request older than the recorded deletion"
            );
            return Ok(());
        }
        redis_store::AccountPurgeGate::RateLimited => {
            // Deliberately unclaimed: the listener's hourly vanish refetch,
            // every relay reconnect, and every restart all re-fetch the same
            // thirty-day vanish window, so a denied event retries as soon as
            // budget frees up. The deferral is counted and warned rather than
            // debugged: a deletion that stays deferred through every retry
            // would otherwise leave no trace anywhere. Vanishes that age out
            // of the fetch window entirely are not per-event detectable — the
            // listener stops offering them without naming one — so the
            // counter covers what the handler can see.
            crate::metrics::account_purge_deferred();
            warn!(
                event_id = %event.id, pubkey = %event.pubkey,
                "Deferring vanish request; the hourly purge budget is exhausted"
            );
            return Ok(());
        }
    }

    match crate::account_purge::purge_account(
        &state.redis_pool,
        &event.pubkey,
        event.created_at.as_secs(),
    )
    .await
    {
        Ok(summary) => {
            // Record completion before reporting success: if this fails the
            // event stays unclaimed, and the next replay — not this replica
            // looping — is what retries the idempotent purge.
            if let Err(e) = redis_store::complete_account_purge(
                &state.redis_pool,
                &event.id,
                &event.pubkey,
                claim_ttl,
            )
            .await
            {
                error!(
                    event_id = %event.id, pubkey = %event.pubkey, error = %e,
                    "Purge succeeded but recording its completion failed; a replay will retry it"
                );
                return Err(e);
            }
            info!(
                event_id = %event.id, pubkey = %event.pubkey, ?summary,
                "Purged account data for a NIP-62 vanish request"
            );
            crate::metrics::account_purged();
            crate::metrics::tokens_pruned("account_deleted", summary.tokens as u64);
            Ok(())
        }
        Err(e) => {
            error!(
                event_id = %event.id, pubkey = %event.pubkey, error = %e,
                "Failed to purge account data"
            );
            if let Err(release_error) =
                redis_store::abandon_account_purge(&state.redis_pool, &event.id, &event.pubkey)
                    .await
            {
                error!(
                    event_id = %event.id, error = %release_error,
                    "Failed to release the in-progress purge lock after a failed purge; it expires on its own"
                );
            }
            Err(e)
        }
    }
}

/// Handle preferences update (kind 3083)
async fn handle_preferences_update(state: &AppState, event: &Event) -> Result<()> {
    assert!(event.kind.as_u16() == KIND_PREFERENCES_UPDATE);

    // Validate that content is NIP-44 encrypted
    if let Err(e) = CryptoService::validate_encrypted_content(&event.content) {
        error!(
            event_id = %event.id, pubkey = %event.pubkey, error = %e,
            "Received preferences update with plaintext content - rejecting"
        );
        return Ok(());
    }

    // Get crypto service from state
    let crypto_service = match &state.crypto_service {
        Some(service) => service,
        None => {
            error!(event_id = %event.id, "No crypto service configured - cannot decrypt preferences");
            return Ok(());
        }
    };

    // Decrypt the NIP-44 content
    let decrypted = match crypto_service.decrypt_nip44(&event.content, &event.pubkey) {
        Ok(content) => content,
        Err(e) => {
            error!(
                event_id = %event.id, pubkey = %event.pubkey, error = %e,
                "Failed to decrypt preferences update"
            );
            return Ok(());
        }
    };

    // Parse preferences from decrypted content
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct PreferencesPayload {
        #[serde(default)]
        kinds: Option<Vec<u16>>,
        #[serde(default)]
        campaigns_enabled: bool,
        // Belongs to the kind-list group: applied only with `kinds`, and an
        // omitted or unknown value is Instant. Read as a loose JSON value so a
        // non-string cannot discard the rest of the snapshot.
        #[serde(default)]
        delivery_mode: Option<serde_json::Value>,
        // Read leniently so malformed ticket entries cannot discard valid
        // entries or ordinary preference changes in the same snapshot.
        // `None` (omitted, null or not a list) leaves the stored set unchanged.
        #[serde(
            default,
            deserialize_with = "crate::dm_ticket::lenient_optional_hash_list"
        )]
        dm_ticket_hashes: Option<Vec<String>>,
        #[serde(
            default,
            deserialize_with = "crate::dm_ticket::lenient_optional_hash_list"
        )]
        dm_ticket_revoked_hashes: Option<Vec<String>>,
    }

    let payload: PreferencesPayload = match serde_json::from_str(&decrypted) {
        Ok(p) => p,
        Err(e) => {
            error!(
                event_id = %event.id, pubkey = %event.pubkey,
                error_kind = ?e.classify(), line = e.line(), column = e.column(),
                "Failed to parse preferences JSON"
            );
            return Ok(());
        }
    };
    let delivery_mode = preferences::DeliveryMode::from_wire(
        payload
            .delivery_mode
            .as_ref()
            .and_then(serde_json::Value::as_str),
    );
    let prefs = payload.kinds.map(|kinds| UserPreferences {
        kinds,
        delivery_mode,
    });
    // Keep enough candidates to fill the active cap after subtracting all
    // retained revocations atomically in Redis. Incoming lists are validated
    // and deduplicated here; the final active cap is applied in that script.
    let registered = payload.dm_ticket_hashes.as_deref().map(|hashes| {
        crate::dm_ticket::registered_hashes(
            hashes,
            payload
                .dm_ticket_revoked_hashes
                .as_deref()
                .unwrap_or_default(),
            crate::dm_ticket::MAX_TICKET_HASHES + crate::dm_ticket::MAX_REVOKED_TICKET_HASHES,
        )
    });
    let revoked = payload.dm_ticket_revoked_hashes.as_deref().map(|hashes| {
        crate::dm_ticket::registered_hashes(
            hashes,
            &[],
            crate::dm_ticket::MAX_REVOKED_TICKET_HASHES,
        )
    });

    // As with other device controls, a far-future timestamp cannot pin the
    // version forever and prevent the owner from withdrawing consent, so such
    // an event's ordered groups (the kind list and the active list) are
    // ignored. Revocations are an order-independent union that can only stop
    // delivery, so they still apply.
    let far_future = event.created_at.as_secs()
        > Timestamp::now()
            .as_secs()
            .saturating_add(CONTROL_EVENT_FUTURE_SKEW_SECS);
    if far_future && revoked.is_none() {
        return Ok(());
    }

    let written = preferences::apply_preference_event(
        &state.redis_pool,
        event,
        prefs.as_ref().filter(|_| !far_future),
        payload.campaigns_enabled,
        registered
            .as_ref()
            .filter(|_| !far_future)
            .map(|set| set.hashes.as_slice()),
        revoked.as_ref().map(|set| set.hashes.as_slice()),
    )
    .await?;
    if let Some(registered) = registered.as_ref().filter(|_| written.dm_ticket_hashes) {
        let overflow = registered.overflow as u64 + written.dm_ticket_hashes_overflow;
        if overflow > 0 {
            crate::metrics::dm_ticket_hashes_dropped("overflow", overflow);
        }
        if registered.invalid > 0 {
            crate::metrics::dm_ticket_hashes_dropped("invalid", registered.invalid as u64);
        }
    }
    if let Some(revoked) = revoked
        .as_ref()
        .filter(|_| written.dm_ticket_revoked_hashes)
    {
        if revoked.overflow > 0 {
            crate::metrics::dm_ticket_hashes_dropped("revoked_overflow", revoked.overflow as u64);
        }
        if revoked.invalid > 0 {
            crate::metrics::dm_ticket_hashes_dropped("revoked_invalid", revoked.invalid as u64);
        }
    }
    if written.any() {
        info!(
            event_id = %event.id,
            pubkey = %event.pubkey,
            preferences_applied = written.preferences,
            dm_ticket_count = ?registered
                .as_ref()
                .filter(|_| written.dm_ticket_hashes)
                .map(|_| written.dm_ticket_hashes_count),
            dm_ticket_revoked_count = ?revoked
                .as_ref()
                .filter(|_| written.dm_ticket_revoked_hashes)
                .map(|_| written.dm_ticket_revoked_hashes_count),
            "Updated user preferences"
        );
    }

    Ok(())
}

/// Extract the subscribed creators from a notify list, deduplicated.
///
/// Drops self-references (belling yourself is meaningless) and unparseable `p`
/// tags, preserving the client's tag order otherwise.
///
/// Bounded at `max_creators`. `replace_notify_list` applies the whole
/// diff in a single Lua script and Redis is single-threaded, so an unbounded
/// list would let one user with an absurd number of bells stall the instance for
/// everyone. Truncating rather than rejecting degrades gracefully: the excess
/// bells simply do not deliver, instead of the user losing all of them. `p` tags
/// are ordered by the client, so which ones survive is deterministic and under
/// the client's control.
fn collect_notify_creators(event: &Event, max_creators: usize) -> Vec<PublicKey> {
    let mut creators: Vec<PublicKey> = Vec::new();

    for tag in event.tags.iter().filter(|t| t.kind() == TagKind::p()) {
        let Some(pubkey) = tag.content().and_then(|c| PublicKey::from_str(c).ok()) else {
            continue;
        };
        if pubkey == event.pubkey {
            continue;
        }
        if creators.contains(&pubkey) {
            continue;
        }
        if creators.len() == max_creators {
            warn!(
                event_id = %event.id,
                pubkey = %event.pubkey,
                max_creators,
                "Notify list exceeds the creator cap; ignoring the remainder"
            );
            break;
        }
        creators.push(pubkey);
    }

    creators
}

/// Handle a notify-list update (kind 30000, `d=notify`).
///
/// Rebuilds this subscriber's slice of both reverse indexes, creators from `p`
/// tags and series from `a` tags, from the replacement list. The list is public
/// and unencrypted by design — the service has to be able to read it — so there
/// is no decryption step here, unlike the control events above.
async fn handle_notify_list_update(state: &AppState, event: &Event) -> Result<()> {
    assert!(event.kind.as_u16() == KIND_NOTIFY_LIST);

    // Defense in depth. The relay-side `#d` filter should already guarantee
    // this, but a buggy or hostile relay can send any kind 30000 it likes, and
    // applying someone's unrelated people list as their bell list would be
    // both wrong and destructive.
    let d_tag = event.tags.identifier();
    if d_tag != Some(NOTIFY_LIST_D_TAG) {
        debug!(
            event_id = %event.id,
            pubkey = %event.pubkey,
            d_tag = ?d_tag,
            "Ignoring kind 30000 list without the reserved notify d tag"
        );
        return Ok(());
    }

    let creators = collect_notify_creators(event, state.settings.service.notify_list_max_creators);
    let series =
        series::collect_notify_series(event, state.settings.service.notify_list_max_series);

    // An empty list is legitimate: the user unbelled everyone. It must clear
    // the index rather than be treated as malformed and skipped. The same holds
    // for each half: a list with `p` tags and no `a` tags clears every series
    // bell, and the other way round.
    let applied = redis_store::replace_notify_list(
        &state.redis_pool,
        &event.pubkey,
        &creators,
        &series,
        event.created_at.as_secs(),
        &event.id,
    )
    .await?;

    if applied {
        info!(
            event_id = %event.id,
            pubkey = %event.pubkey,
            creator_count = creators.len(),
            series_count = series.len(),
            "Applied notify list update"
        );
    } else {
        // Two refusals land here and they need the same operator response —
        // leave it alone, a newer state or a completed deletion won: the
        // ordering guard rejected this list as stale, or the deletion
        // tombstone rejected it as published before the account's purge
        // completed. Either way this list must not rebuild anything.
        debug!(
            event_id = %event.id,
            pubkey = %event.pubkey,
            created_at = %event.created_at,
            "Ignoring notify list update; a newer applied list or a completed deletion wins"
        );
    }

    Ok(())
}

/// Handle content events that may trigger notifications
async fn handle_content_event(
    state: &AppState,
    event: &Event,
    token: CancellationToken,
) -> Result<()> {
    let event_id = event.id;
    let event_kind = event.kind;

    // Determine notification type and find recipients based on event kind
    let kind_num = event_kind.as_u16();

    if kind_num == KIND_VIDEO {
        return handle_video_content_event(state, event, token).await;
    }

    let Some(targets) = content_notification_targets(event) else {
        trace!(event_id = %event_id, kind = %event_kind, "Ignoring event kind - no notification handler");
        return Ok(());
    };

    // Drop self-targets before anything downstream reads the list. Several of
    // the `find_*` helpers return the author when an event `p`-tags its own
    // sender, and the send loop used to skip those one at a time — which was
    // free while the payload was built per recipient, but now sits after the
    // event-scoped copy has been resolved. Filtering here keeps a self-only
    // event from paying for a profile lookup it can never use, and makes the
    // count and per-type breakdown logged below describe real deliveries.
    let targets = deliverable_targets(targets, &event.pubkey);

    if targets.is_empty() {
        debug!(event_id = %event_id, kind = %event_kind, "No recipients found for event");
        return Ok(());
    }

    if matches!(
        redis_store::gate_author_content(
            &state.redis_pool,
            &event.pubkey,
            event.created_at.as_secs(),
        )
        .await?,
        redis_store::AccountWriteGate::DeletedAccount
    ) {
        debug!(
            event_id = %event_id,
            kind = %event_kind,
            author = %event.pubkey,
            "Skipping pre-deletion content event from vanished author"
        );
        return Ok(());
    }

    // A single event can now yield more than one notification type, so the log
    // carries the per-type breakdown rather than one type for the whole event.
    // A bare count would leave the type most likely to need operational
    // attention -- NewPost, with its fan-out and rate limiting -- invisible.
    let mut type_counts: Vec<(&str, usize)> = Vec::new();
    for target in &targets {
        let name = target.notification_type.display_name();
        match type_counts.iter_mut().find(|(n, _)| *n == name) {
            Some((_, count)) => *count += 1,
            None => type_counts.push((name, 1)),
        }
    }

    info!(
        event_id = %event_id,
        kind = %event_kind,
        recipient_count = targets.len(),
        notification_types = ?type_counts,
        "Processing notification event"
    );

    // The recipient-independent copy resolves at most once for the event, and
    // only if some recipient survives the gates in `send_notification_to_user`.
    let copy = LazyEventData::for_targets(&targets);

    send_notifications_sequential(state, event, targets, &copy, token).await
}

fn content_notification_targets(event: &Event) -> Option<Vec<NotificationTarget>> {
    let targets = match event.kind.as_u16() {
        // Kind 7: notify the author of the event being reacted to.
        7 => targets_of(NotificationType::Like, find_reaction_recipients(event)),
        // Divine video comments use NIP-22 rather than kind-1 text notes. Notify
        // the root author (`P`) and direct parent author (`p`).
        1111 => targets_of(NotificationType::Comment, find_comment_recipients(event)),
        // Kind 16: notify the author of the reposted event.
        16 => targets_of(NotificationType::Repost, find_repost_recipients(event)),
        // Kind 30023: notify mentioned users.
        30023 => targets_of(NotificationType::Mention, find_mentioned_pubkeys(event)),
        _ => return None,
    };

    Some(targets)
}

async fn send_notifications_sequential(
    state: &AppState,
    event: &Event,
    targets: Vec<NotificationTarget>,
    copy: &LazyEventData,
    token: CancellationToken,
) -> Result<()> {
    let mut first_error = None;
    for target in targets {
        if token.is_cancelled() {
            info!(event_id = %event.id, "Notification sending cancelled");
            return Err(crate::error::ServiceError::Cancelled);
        }

        let recipient_pubkey = target.recipient;

        if let Err(e) = send_notification_to_user(
            state,
            event,
            &recipient_pubkey,
            target.notification_type,
            copy,
            token.clone(),
        )
        .await
        {
            if matches!(e, crate::error::ServiceError::Cancelled) {
                return Err(e);
            }
            error!(
                event_id = %event.id,
                recipient = %recipient_pubkey,
                error = %e,
                "Failed to send notification"
            );
            first_error.get_or_insert(e);
        }
    }

    match first_error {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

async fn send_notifications_bounded(
    state: &AppState,
    event: &Event,
    targets: Vec<NotificationTarget>,
    copy: &LazyEventData,
    token: CancellationToken,
    concurrency: usize,
) -> Result<()> {
    let mut deliveries = stream::iter(targets)
        .map(|target| {
            let token = token.clone();
            async move {
                let recipient = target.recipient;
                (
                    recipient,
                    deliver_notification_target(state, event, target, copy, token).await,
                )
            }
        })
        .buffer_unordered(concurrency);

    // Drain on cancellation rather than returning at the first `Cancelled`.
    //
    // Returning early drops the `buffer_unordered` stream, and with it every
    // still-running delivery, at whatever await point it had reached. Up to
    // `concurrency - 1` of them can be sitting between the FCM send and the
    // bookkeeping that follows it: the rate-limit window, the coordinate claim,
    // invalid-token removal. Those pushes have already shipped, so dropping
    // them there double-pushes on restart and leaves tokens FCM has already
    // rejected registered — the same failure the post-send writes were made
    // log-and-continue to avoid, arriving through the other door. Sequential
    // delivery could strand one recipient this way; bounded delivery strands a
    // page's worth, and silently, because a dropped future logs nothing.
    //
    // Draining costs little on shutdown: every in-flight delivery holds the
    // same token and bails at its own next checkpoint, so the ones that have
    // not sent yet return immediately. It does not close the window inside
    // `send_notification_to_user`, which still returns `Cancelled` between the
    // FCM send and the writes below it; that one predates this branch.
    let mut first_error = None;
    while let Some((recipient, result)) = deliveries.next().await {
        if let Err(e) = result {
            if matches!(e, crate::error::ServiceError::Cancelled) {
                first_error.get_or_insert(e);
                continue;
            }
            error!(
                event_id = %event.id,
                recipient = %recipient,
                error = %e,
                "Failed to send notification"
            );
            first_error.get_or_insert(e);
        }
    }

    match first_error {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

async fn deliver_notification_target(
    state: &AppState,
    event: &Event,
    target: NotificationTarget,
    copy: &LazyEventData,
    token: CancellationToken,
) -> Result<()> {
    let recipient_pubkey = target.recipient;

    // Skip if recipient is the sender
    if recipient_pubkey == event.pubkey {
        trace!(event_id = %event.id, "Skipping notification to sender");
        return Ok(());
    }

    send_notification_to_user(
        state,
        event,
        &recipient_pubkey,
        target.notification_type,
        copy,
        token,
    )
    .await
}

async fn handle_video_content_event(
    state: &AppState,
    event: &Event,
    token: CancellationToken,
) -> Result<()> {
    if matches!(
        redis_store::gate_author_content(
            &state.redis_pool,
            &event.pubkey,
            event.created_at.as_secs(),
        )
        .await?,
        redis_store::AccountWriteGate::DeletedAccount
    ) {
        debug!(
            event_id = %event.id,
            kind = %event.kind,
            author = %event.pubkey,
            "Skipping pre-deletion video event from vanished author"
        );
        return Ok(());
    }

    let mention_targets = deliverable_targets(video_mention_targets(event), &event.pubkey);
    // Mentions remain inline and small. The resolved sender name, when mentions
    // needed it, is carried into the durable watcher job so later pages do not
    // repeat profile lookup work.
    let copy = LazyEventData::for_targets(&mention_targets);

    let mention_result = if !mention_targets.is_empty() {
        info!(
            event_id = %event.id,
            kind = %event.kind,
            recipient_count = mention_targets.len(),
            notification_types = ?vec![(NotificationType::Mention.display_name(), mention_targets.len())],
            "Processing notification event"
        );
        send_notifications_sequential(state, event, mention_targets, &copy, token.clone()).await
    } else {
        Ok(())
    };

    let job = NewPostFanoutJob {
        event_json: serde_json::to_string(event)?,
        cursor: 0,
        sender_name: copy.cell.get().map(|resolved| resolved.sender_name.clone()),
        attempt: 0,
        expires_at: Timestamp::now()
            .as_secs()
            .saturating_add(state.settings.service.processed_event_ttl_secs),
        series: None,
    };
    let job_json = serde_json::to_string(&job)?;
    let enqueued = redis_store::enqueue_initial_fanout_job(
        &state.redis_pool,
        &event.id,
        &job_json,
        state.settings.service.processed_event_ttl_secs,
    )
    .await?;
    debug!(event_id = %event.id, enqueued, "Queued durable new-post fan-out");

    mention_result
}

/// One durable page of new-post fan-out.
///
/// A video's fan-out walks the creator's watchers first and then, when the
/// video is an episode, the series' watchers, as one chain of pages. `series`
/// names the set this page reads; `None` is the creator's. It is omitted from
/// creator pages so they serialize exactly as before this stage existed.
/// Series pages are not readable that way: a replica built before this field
/// ignores it, walks a series page as a creator page, and never queues the
/// series stage itself. While old and new replicas share the queue, during a
/// rolling deploy or a rollback, an episode's series watchers can be skipped;
/// nobody is pushed twice.
///
/// A subscriber in both sets is pushed at most once: the second walk finds the
/// per-event recipient claim the first one took, whether or not that walk
/// delivered. Both sets also share the per-recipient video claim and the
/// per-(subscriber, creator) rate limit.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct NewPostFanoutJob {
    event_json: String,
    cursor: u64,
    sender_name: Option<String>,
    attempt: u16,
    expires_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    series: Option<String>,
}

/// Runs durable cursor-paged new-post fan-out outside the event-handler loop.
pub async fn run_new_post_fanout(state: Arc<AppState>, token: CancellationToken) -> Result<()> {
    info!("Starting durable new-post fan-out worker...");
    let poll_interval = Duration::from_millis(state.settings.service.new_post_fanout_poll_millis);

    loop {
        if token.is_cancelled() {
            break;
        }

        let job = tokio::select! {
            biased;
            _ = token.cancelled() => break,
            result = redis_store::claim_fanout_job(
                &state.redis_pool,
                state.settings.service.new_post_fanout_lease_secs,
            ) => result,
        };

        match job {
            Ok(Some(job_json)) => {
                if let Err(e) = process_fanout_job(&state, &job_json, token.clone()).await {
                    if matches!(e, crate::error::ServiceError::Cancelled) {
                        if let Err(retry_error) =
                            redis_store::rescore_fanout_job(&state.redis_pool, &job_json, 0).await
                        {
                            error!(error = %retry_error, "Failed to release cancelled fan-out page lease; lease expiry will recover it");
                        }
                        break;
                    }

                    error!(error = %e, "Durable fan-out page processing failed; preserving the leased page");
                    // Keep the same member here: this path means the atomic
                    // attempt swap itself may have failed, so constructing a
                    // second swap only repeats the operation we cannot trust.
                    if let Err(retry_error) = redis_store::rescore_fanout_job(
                        &state.redis_pool,
                        &job_json,
                        state.settings.service.new_post_fanout_retry_secs,
                    )
                    .await
                    {
                        error!(error = %retry_error, "Failed to reschedule fan-out page after processing error; lease expiry will recover it");
                    } else {
                        crate::metrics::new_post_fanout_retry("worker_error", "preserved");
                    }
                }
            }
            Ok(None) => {
                tokio::select! {
                    biased;
                    _ = token.cancelled() => break,
                    _ = tokio::time::sleep(poll_interval) => {}
                }
            }
            Err(e) => {
                error!(error = %e, "Failed to claim durable new-post fan-out job");
                tokio::select! {
                    biased;
                    _ = token.cancelled() => break,
                    _ = tokio::time::sleep(poll_interval) => {}
                }
            }
        }
    }

    info!("Durable new-post fan-out worker shut down.");
    Ok(())
}

async fn process_fanout_job(
    state: &AppState,
    job_json: &str,
    token: CancellationToken,
) -> Result<()> {
    let job: NewPostFanoutJob = match serde_json::from_str(job_json) {
        Ok(job) => job,
        Err(e) => {
            error!(error = %e, "Discarding malformed durable new-post fan-out job");
            redis_store::complete_fanout_job(&state.redis_pool, job_json, None).await?;
            return Ok(());
        }
    };
    let event: Event = match serde_json::from_str::<Event>(&job.event_json) {
        Ok(event) if event.kind.as_u16() == KIND_VIDEO => event,
        Ok(event) => {
            error!(event_id = %event.id, kind = %event.kind, "Discarding non-video fan-out job");
            redis_store::complete_fanout_job(&state.redis_pool, job_json, None).await?;
            return Ok(());
        }
        Err(e) => {
            error!(error = %e, "Discarding fan-out job with malformed event");
            redis_store::complete_fanout_job(&state.redis_pool, job_json, None).await?;
            return Ok(());
        }
    };

    if fanout_job_expired(&job, Timestamp::now().as_secs()) {
        warn!(event_id = %event.id, series = job.series.as_deref(), cursor = job.cursor, attempts = job.attempt, "Discarding expired durable fan-out page");
        redis_store::complete_fanout_job(&state.redis_pool, job_json, None).await?;
        crate::metrics::new_post_fanout_retry("lifetime", "expired");
        return Ok(());
    }

    if matches!(
        redis_store::gate_author_content(
            &state.redis_pool,
            &event.pubkey,
            event.created_at.as_secs(),
        )
        .await?,
        redis_store::AccountWriteGate::DeletedAccount
    ) {
        debug!(
            event_id = %event.id,
            author = %event.pubkey,
            cursor = job.cursor,
            "Discarding pre-deletion durable fan-out page for vanished author"
        );
        redis_store::complete_fanout_job(&state.redis_pool, job_json, None).await?;
        return Ok(());
    }

    // Recomputed from the event rather than trusted from the job, so the
    // author check in `episode_series` governs every series page.
    let episode = series::episode_series(&event);
    let page_size = state.settings.service.new_post_fanout_page_size;
    let page_result = match (&job.series, &episode) {
        (None, _) => {
            redis_store::get_notify_watchers_page(
                &state.redis_pool,
                &event.pubkey,
                job.cursor,
                page_size,
            )
            .await
        }
        (Some(stage), Some(episode)) if stage == episode.as_str() => {
            redis_store::get_series_watchers_page(&state.redis_pool, episode, job.cursor, page_size)
                .await
        }
        (Some(stage), _) => {
            error!(event_id = %event.id, series = stage.as_str(), "Discarding series fan-out page the video does not claim");
            redis_store::complete_fanout_job(&state.redis_pool, job_json, None).await?;
            return Ok(());
        }
    };
    let page = match page_result {
        Ok(page) => page,
        Err(e) => {
            error!(event_id = %event.id, series = job.series.as_deref(), cursor = job.cursor, error = %e, "Failed to read durable watcher page; scheduling retry");
            // The rest of an unreadable set is unknown, but the next set is
            // not: if this page exhausts its retries, an episode still moves on
            // to its series' watchers instead of silencing them too.
            let next_stage =
                fanout_successor_job(&job, 0, episode.as_ref(), &LazyEventData::for_targets(&[]))?;
            schedule_fanout_retry(
                state,
                job_json,
                &job,
                &event.id,
                0,
                "watcher_page_read",
                next_stage.as_deref(),
            )
            .await?;
            return Ok(());
        }
    };

    let mentioned: HashSet<PublicKey> = video_mention_targets(&event)
        .into_iter()
        .map(|target| target.recipient)
        .collect();
    let targets = watcher_page_targets(page.watchers, &event.pubkey, &mentioned);
    let copy = match &job.sender_name {
        Some(sender_name) => LazyEventData::resolved(EventScopedCopy {
            sender_name: sender_name.clone(),
            formatted_content: None,
        }),
        None => LazyEventData::for_targets(&targets),
    };

    if !targets.is_empty() {
        info!(
            event_id = %event.id,
            series = job.series.as_deref(),
            recipient_count = targets.len(),
            cursor = job.cursor,
            next_cursor = page.next_cursor,
            "Processing durable new-post notification page"
        );
        if let Err(e) = send_notifications_bounded(
            state,
            &event,
            targets,
            &copy,
            token,
            state.settings.service.new_post_delivery_concurrency,
        )
        .await
        {
            if matches!(e, crate::error::ServiceError::Cancelled) {
                return Err(e);
            }
            let provider_delay = match &e {
                crate::error::ServiceError::RetryableDelivery(delay) => delay.as_secs(),
                _ => 0,
            };
            let exhausted_next_job =
                fanout_successor_job(&job, page.next_cursor, episode.as_ref(), &copy)?;
            error!(event_id = %event.id, series = job.series.as_deref(), cursor = job.cursor, error = %e, "Durable watcher page was incomplete; scheduling retry");
            schedule_fanout_retry(
                state,
                job_json,
                &job,
                &event.id,
                provider_delay,
                "delivery",
                exhausted_next_job.as_deref(),
            )
            .await?;
            return Ok(());
        }
    }

    let next_job = fanout_successor_job(&job, page.next_cursor, episode.as_ref(), &copy)?;
    redis_store::complete_fanout_job(&state.redis_pool, job_json, next_job.as_deref()).await
}

/// The page that follows `job`, if any.
///
/// Continues the current set while SSCAN has more, then moves from the
/// creator's watchers to the episode's series watchers, starting that set at
/// cursor 0. A series page that finishes ends the chain.
fn fanout_successor_job(
    job: &NewPostFanoutJob,
    next_cursor: u64,
    episode: Option<&SeriesCoordinate>,
    copy: &LazyEventData,
) -> Result<Option<String>> {
    let (series, cursor) = match (next_cursor, &job.series, episode) {
        (0, None, Some(episode)) => (Some(episode.as_str().to_string()), 0),
        (0, _, _) => return Ok(None),
        (cursor, stage, _) => (stage.clone(), cursor),
    };

    let next = NewPostFanoutJob {
        event_json: job.event_json.clone(),
        cursor,
        sender_name: job
            .sender_name
            .clone()
            .or_else(|| copy.cell.get().map(|resolved| resolved.sender_name.clone())),
        attempt: 0,
        expires_at: job.expires_at,
        series,
    };
    Ok(Some(serde_json::to_string(&next)?))
}

async fn schedule_fanout_retry(
    state: &AppState,
    current_job: &str,
    job: &NewPostFanoutJob,
    event_id: &EventId,
    minimum_delay_secs: u64,
    reason: &'static str,
    exhausted_next_job: Option<&str>,
) -> Result<()> {
    let Some((retry, delay)) = next_fanout_retry(
        job,
        state.settings.service.new_post_fanout_retry_secs,
        minimum_delay_secs,
        Timestamp::now().as_secs(),
    ) else {
        if let Some(successor) = exhausted_next_job {
            let delay = fanout_retry_delay(
                state.settings.service.new_post_fanout_retry_secs,
                MAX_FANOUT_ATTEMPTS,
                minimum_delay_secs,
            )
            .min(job.expires_at.saturating_sub(Timestamp::now().as_secs()));
            redis_store::retry_fanout_job(&state.redis_pool, current_job, successor, delay).await?;
        } else {
            redis_store::complete_fanout_job(&state.redis_pool, current_job, None).await?;
        }
        crate::metrics::new_post_fanout_retry(reason, "exhausted");
        error!(
            event_id = %event_id,
            series = job.series.as_deref(),
            cursor = job.cursor,
            attempts = MAX_FANOUT_ATTEMPTS,
            reason,
            continued = exhausted_next_job.is_some(),
            "Discarding durable new-post fan-out page after its retry budget was exhausted"
        );
        return Ok(());
    };
    let retry_json = serde_json::to_string(&retry)?;
    redis_store::retry_fanout_job(&state.redis_pool, current_job, &retry_json, delay).await?;
    crate::metrics::new_post_fanout_retry(reason, "scheduled");
    Ok(())
}

fn next_fanout_retry(
    job: &NewPostFanoutJob,
    base_delay_secs: u64,
    minimum_delay_secs: u64,
    now: u64,
) -> Option<(NewPostFanoutJob, u64)> {
    // Twelve total attempts span about 30 minutes of default scheduled backoff
    // and 5-minute local cap. That rides out sustained provider backpressure
    // without letting one permanently bad page churn for the seven-day event TTL.
    if job.attempt.saturating_add(1) >= MAX_FANOUT_ATTEMPTS {
        return None;
    }
    let mut retry = job.clone();
    retry.attempt = retry.attempt.saturating_add(1);
    let delay = fanout_retry_delay(base_delay_secs, retry.attempt, minimum_delay_secs)
        .min(job.expires_at.saturating_sub(now));
    Some((retry, delay))
}

fn fanout_retry_delay(base_secs: u64, attempt: u16, minimum_delay_secs: u64) -> u64 {
    const MAX_RETRY_DELAY_SECS: u64 = 300;
    let exponent = u32::from(attempt.saturating_sub(1).min(6));
    base_secs
        .saturating_mul(1u64 << exponent)
        .min(MAX_RETRY_DELAY_SECS)
        // The cap applies to our exponential backoff, not the provider's explicit
        // floor. Retrying before FCM's Retry-After would amplify backpressure.
        .max(minimum_delay_secs)
}

fn fanout_job_expired(job: &NewPostFanoutJob, now: u64) -> bool {
    now >= job.expires_at
}

/// Whether `subscriber` would receive this video's new-post push: they bell its
/// author, or the video is an episode of a series they bell.
///
/// Only the muted-mention fallback asks, and there a lookup that fails counts
/// as no bell. A bell confirmed by the other index still counts. Each failure
/// is logged with the index it read, so the log points at the key that failed.
async fn is_video_watcher(state: &AppState, event: &Event, subscriber: &PublicKey) -> bool {
    match redis_store::is_notify_watcher(&state.redis_pool, &event.pubkey, subscriber).await {
        Ok(true) => return true,
        Ok(false) => {}
        Err(e) => error!(
            event_id = %event.id,
            target_pubkey = %subscriber,
            creator = %event.pubkey,
            error = %e,
            "Failed to check bell fallback for muted video mention"
        ),
    }
    let Some(episode) = series::episode_series(event) else {
        return false;
    };
    match redis_store::is_series_watcher(&state.redis_pool, &episode, subscriber).await {
        Ok(is_watcher) => is_watcher,
        Err(e) => {
            error!(
                event_id = %event.id,
                target_pubkey = %subscriber,
                series = episode.as_str(),
                error = %e,
                "Failed to check bell fallback for muted video mention"
            );
            false
        }
    }
}

/// Find recipients for a reaction event (kind 7)
/// Returns the author of the event being reacted to
fn find_reaction_recipients(event: &Event) -> Vec<PublicKey> {
    // Look for 'e' tag pointing to the event being reacted to
    // and 'p' tag pointing to the author of that event
    event
        .tags
        .iter()
        .filter(|t| t.kind() == TagKind::p())
        .filter_map(|t| t.content())
        .filter_map(|content| PublicKey::from_str(content).ok())
        .collect()
}

/// Find recipients for a repost event (kind 16)
/// Returns the author of the reposted event
fn find_repost_recipients(event: &Event) -> Vec<PublicKey> {
    // Look for 'p' tag pointing to the author of the reposted event
    event
        .tags
        .iter()
        .filter(|t| t.kind() == TagKind::p())
        .filter_map(|t| t.content())
        .filter_map(|content| PublicKey::from_str(content).ok())
        .collect()
}

/// Extract all mentioned pubkeys from p-tags
fn find_mentioned_pubkeys(event: &Event) -> Vec<PublicKey> {
    event
        .tags
        .iter()
        .filter(|t| t.kind() == TagKind::p())
        .filter_map(|t| t.content())
        .filter_map(|content| PublicKey::from_str(content).ok())
        .collect()
}

/// One notification to deliver: who gets it, and what kind it is.
///
/// A single event can now yield more than one notification *type* — a video both
/// mentions someone and reaches the author's bell subscribers — so recipients
/// carry their own type rather than sharing one for the whole event.
#[derive(Debug, Clone, Copy)]
struct NotificationTarget {
    recipient: PublicKey,
    notification_type: NotificationType,
}

/// Source data needed by the common recipient-delivery path.
enum DeliveryTrigger<'a> {
    Nostr(&'a Event),
    DirectMessage(EventId),
    /// A contact's `direct_message`, authorized by a registered push ticket.
    ContactMessage(EventId, &'a ContactContext),
}

impl DeliveryTrigger<'_> {
    fn event_id(&self) -> EventId {
        match self {
            Self::Nostr(event) => event.id,
            Self::DirectMessage(event_id) | Self::ContactMessage(event_id, _) => *event_id,
        }
    }

    fn kind(&self) -> Kind {
        match self {
            Self::Nostr(event) => event.kind,
            Self::DirectMessage(_) | Self::ContactMessage(..) => Kind::from(1059),
        }
    }

    fn nostr_event(&self) -> Option<&Event> {
        match self {
            Self::Nostr(event) => Some(event),
            Self::DirectMessage(_) | Self::ContactMessage(..) => None,
        }
    }

    fn contact(&self) -> Option<&ContactContext> {
        match self {
            Self::ContactMessage(_, contact) => Some(contact),
            Self::Nostr(_) | Self::DirectMessage(_) => None,
        }
    }
}

/// Classification of a trusted internal direct-message request.
#[derive(Debug)]
pub enum DirectMessageKind {
    ModerationNotice,
    ReportOutcome,
    CreatorRecap,
    /// A contact's message, carrying the push ticket the recipient issued them.
    Contact(crate::dm_ticket::PushTicket),
}

/// The derived, log-unsafe identifiers of one contact message. Deliberately
/// not `Debug`: neither value may reach a log or trace.
struct ContactContext {
    /// Registered form of the presented ticket, checked against the set.
    ticket_hash: String,
    /// Keyed pseudonym of recipient and ticket: the collapse identity and the
    /// decision-window key.
    pseudonym: String,
}

/// Drop targets that are the event's own author.
///
/// An event that `p`-tags its own sender — a self-reaction, a self-repost —
/// resolves to the author as a recipient, and nobody should be notified about
/// their own activity. Kept as a pure function, like `watcher_page_targets`,
/// so the rule is testable without an `AppState`.
fn deliverable_targets(
    targets: Vec<NotificationTarget>,
    author: &PublicKey,
) -> Vec<NotificationTarget> {
    targets
        .into_iter()
        .filter(|target| target.recipient != *author)
        .collect()
}

/// Give every recipient the same notification type.
fn targets_of(
    notification_type: NotificationType,
    recipients: Vec<PublicKey>,
) -> Vec<NotificationTarget> {
    recipients
        .into_iter()
        .map(|recipient| NotificationTarget {
            recipient,
            notification_type,
        })
        .collect()
}

/// The parts of a push payload that depend on the event rather than the recipient.
///
/// Resolved once per event and shared across the fan-out. Both fields used to be
/// computed inside `create_fcm_payload`, which runs per recipient, so both cost
/// scaled with the recipient count while their inputs did not.
///
/// That was affordable when an event reached one to three `p`-tagged recipients.
/// A bell reaches every watcher of the creator, and `get_display_name` is not a
/// cheap repeat: on a profile-cache miss it does a relay `fetch_events` with a
/// five-second timeout, and misses are never cached — only profiles that were
/// found are written back. So a creator with no kind-0 metadata paid one relay
/// round-trip per watcher, serially, on the single event-handler loop, delaying
/// every other user's notifications behind it.
struct EventScopedCopy {
    /// Display name of the event author, or a short npub when unresolvable.
    sender_name: String,
    /// Event content with mentions resolved, when any target renders it.
    ///
    /// `None` means "not resolved" — either no target needed it or the parse
    /// failed — and callers fall back to the raw content, as they did before.
    formatted_content: Option<String>,
}

/// Whether this notification type renders the event's content in its body.
///
/// Exhaustive rather than a `matches!` so a new notification type has to state
/// its answer here instead of silently defaulting to "no" and reaching
/// `create_fcm_payload` without the content it needs.
fn renders_event_content(notification_type: NotificationType) -> bool {
    match notification_type {
        NotificationType::Comment | NotificationType::Mention => true,
        NotificationType::Like
        | NotificationType::Repost
        | NotificationType::DirectMessage
        | NotificationType::NewPost => false,
    }
}

/// Lazy event-scoped delivery data: payload copy and target deletion status.
/// Both are resolved at most once, when a recipient reaches the relevant gate.
///
/// Resolving once per event rather than once per recipient is the point of the
/// `EventScopedCopy` split. Resolving it *eagerly* is not: every gate in
/// `send_notification_to_user` — allowlist, registered tokens, preferences,
/// coordinate record, rate limit — can drop a recipient, and on a public relay
/// the token gate alone drops nearly all of them, because the subscription has
/// no `#p` narrowing and most tagged users have never registered for push.
///
/// An eager resolve therefore pays `get_display_name` for events that deliver
/// nothing. That is a Redis GET plus, on a cache miss, a relay `fetch_events`
/// bounded by the five seconds hard-coded in `MentionParser::fetch_from_relays`
/// — not by `query_timeout_secs`, which is declared in config and read nowhere,
/// so it is not a knob an operator can turn on this path. Misses are never
/// written back either, so an author with no kind-0 pays it on every event
/// forever. All of it on the single sequential handler task, ahead of every
/// other user's notifications.
///
/// Deferring the resolve to the first recipient that actually reaches payload
/// construction keeps the once-per-event property and restores the property the
/// per-recipient version had for free: an event nobody can be pushed for costs
/// no profile work at all.
///
/// What it gives up: the cell caches whatever `resolve_event_scoped_copy`
/// returns, and that includes the short-npub fallback it returns when the
/// profile lookup fails. On `main` the lookup sat inside `create_fcm_payload`,
/// so one recipient's timeout did not spoil the next one's — each retried.
/// Here the first recipient to resolve fixes the sender name for the whole
/// fan-out, so a single timed-out lookup shows every remaining watcher a short
/// npub instead of the creator's name.
///
/// That is the trade rather than an oversight. Retrying per recipient is what
/// made one unreachable profile relay cost five seconds *per recipient*, and a
/// bell fan-out is precisely where that multiplies. A degraded name on one
/// event is cheaper than stalling the handler for every other user's
/// notifications.
struct LazyEventData {
    cell: tokio::sync::OnceCell<EventScopedCopy>,
    /// Whether the owner deleted the content this event interacts with. Looked
    /// up once, by the first recipient to reach `stop_for_deleted_target`, and
    /// reused for the other recipients.
    target_deleted: tokio::sync::OnceCell<bool>,
    /// Whether any target renders the event body, decided over the whole target
    /// list rather than the one recipient that happens to resolve it first.
    needs_content: bool,
}

impl LazyEventData {
    fn for_targets(targets: &[NotificationTarget]) -> Self {
        Self {
            cell: tokio::sync::OnceCell::new(),
            target_deleted: tokio::sync::OnceCell::new(),
            needs_content: targets
                .iter()
                .any(|target| renders_event_content(target.notification_type)),
        }
    }

    /// Pre-resolved copy for durable pages and focused delivery tests.
    fn resolved(copy: EventScopedCopy) -> Self {
        Self {
            cell: tokio::sync::OnceCell::new_with(Some(copy)),
            target_deleted: tokio::sync::OnceCell::new(),
            needs_content: false,
        }
    }

    fn is_resolved(&self) -> bool {
        self.cell.initialized()
    }

    async fn is_target_deleted(&self, state: &AppState, event: &Event) -> bool {
        *self
            .target_deleted
            .get_or_init(|| async {
                // Not `nostr_client`: what a lookup fetches there would never
                // reach the live listener. `profile_client` also holds the
                // main relay, and nothing reads its notifications.
                let deleted = deleted_target::content_was_deleted(
                    &state.profile_client,
                    &state.settings.nostr.relay_url,
                    event,
                    deleted_target::DELETION_LOOKUP_TIMEOUT,
                )
                .await;
                if deleted {
                    debug!(
                        event_id = %event.id,
                        kind = %event.kind,
                        "Skipping notification about content its owner deleted"
                    );
                }
                deleted
            })
            .await
    }

    async fn get(&self, state: &AppState, event: Option<&Event>) -> &EventScopedCopy {
        self.cell
            .get_or_init(|| {
                let event = event.expect("only pre-resolved copies omit a Nostr event");
                resolve_event_scoped_copy(state, event, self.needs_content)
            })
            .await
    }
}

/// Resolve the recipient-independent copy for an event, once.
///
/// The content parse is skipped entirely unless some target actually renders the
/// body, so a pure bell fan-out does not pay for mention parsing it never uses.
async fn resolve_event_scoped_copy(
    state: &AppState,
    event: &Event,
    needs_content: bool,
) -> EventScopedCopy {
    let Some(mention_parser) = state.mention_parser_service.as_ref() else {
        return EventScopedCopy {
            sender_name: format_short_npub(&event.pubkey),
            formatted_content: None,
        };
    };

    let sender_name = match mention_parser
        .get_display_name(&event.pubkey.to_hex())
        .await
    {
        Ok(Some(name)) => name,
        Ok(None) => format_short_npub(&event.pubkey),
        Err(e) => {
            warn!(error = %e, "Failed to get sender display name");
            format_short_npub(&event.pubkey)
        }
    };

    let formatted_content = if needs_content {
        match mention_parser.format_content_for_push(&event.content).await {
            Ok(formatted) => Some(formatted),
            Err(e) => {
                warn!(event_id = %event.id, error = %e, "Failed to format content for push");
                None
            }
        }
    } else {
        None
    };

    EventScopedCopy {
        sender_name,
        formatted_content,
    }
}

/// User-visible copy for a new-post push.
///
/// The body is required by the mobile client: an empty value makes foreground
/// handling return early without displaying a notification.
fn new_post_copy(sender_name: &str) -> (String, String) {
    (
        "New vine".to_string(),
        format!("{} posted a new vine", sender_name),
    )
}

/// Mention targets for a video event: p-tagged users other than the author.
fn video_mention_targets(event: &Event) -> Vec<NotificationTarget> {
    find_mentioned_pubkeys(event)
        .into_iter()
        .filter(|recipient| *recipient != event.pubkey)
        .map(|recipient| NotificationTarget {
            recipient,
            notification_type: NotificationType::Mention,
        })
        .collect()
}

/// Turn one page of bell watchers into new-post targets.
///
/// Mention wins on overlap: someone reached by a bell who is also mentioned
/// in the video gets exactly one push, typed `Mention`, because that is the more
/// specific signal. The mention pass runs first and hands its recipients here as
/// `mentioned`, so watchers it already covered are dropped rather than belled.
///
/// Kept separate from the Redis read so the rule is testable on its own.
fn watcher_page_targets(
    watchers: Vec<PublicKey>,
    author: &PublicKey,
    mentioned: &HashSet<PublicKey>,
) -> Vec<NotificationTarget> {
    watchers
        .into_iter()
        .filter(|watcher| watcher != author)
        .filter(|watcher| !mentioned.contains(watcher))
        .map(|recipient| NotificationTarget {
            recipient,
            notification_type: NotificationType::NewPost,
        })
        .collect()
}

/// Build the coordinate-and-recipient key used to deduplicate video edits.
///
/// Scoped by notification type as well as coordinate, because the two are
/// orthogonal: an edit does not change which *kind* of notification a recipient
/// is owed, so keying on type keeps the stable-across-edits property while
/// stopping one type from consuming another's record.
///
/// Without the type, a watcher who got a NewPost push for a video and was then
/// `p`-tagged in an edit of that same video had the mention suppressed for
/// `video_coordinate_dedup_ttl_secs` — a year by default. Belling a creator
/// quietly cost you mention notifications from them. `watcher_page_targets`
/// already makes mention win over bell within a single event; this extends the
/// same rule across edits, where the two pushes carry genuinely different
/// information ("X posted a vine" versus "X mentioned you").
fn video_recipient_claim_key(
    event: &Event,
    recipient: &PublicKey,
    notification_type: NotificationType,
) -> Option<String> {
    let d_tag = event.tags.identifier()?;
    Some(format!(
        "{}:{}:{}:{d_tag}:{}",
        event.kind.as_u16(),
        notification_type.display_name(),
        event.pubkey.to_hex(),
        recipient.to_hex()
    ))
}

/// Legacy video-coordinate key written before the claim was scoped by type.
///
/// Those keys live for `video_coordinate_dedup_ttl_secs`, one year by default,
/// so a deploy must keep reading them for one full TTL cycle. A legacy record
/// came from a video mention, which also satisfies a bell for the same
/// coordinate; see `satisfied_video_claims`.
fn legacy_video_recipient_claim_key(event: &Event, recipient: &PublicKey) -> Option<String> {
    let d_tag = event.tags.identifier()?;
    Some(format!(
        "{}:{}:{d_tag}:{}",
        event.kind.as_u16(),
        event.pubkey.to_hex(),
        recipient.to_hex()
    ))
}

/// The video-coordinate records a delivered push satisfies.
///
/// Type-scoping the claim key made the two directions independent, but they are
/// not: a mention push names the video, so it necessarily tells the recipient
/// that video exists — which is the entire content of a bell. Delivering one
/// therefore satisfies the bell's record too. The converse does not hold, since
/// "X posted a vine" says nothing about being mentioned, and that asymmetry is
/// why the key carries the type at all.
///
/// This is `watcher_page_targets`'s "mention wins on overlap" rule extended
/// across edits. Without it, a watcher who was `p`-tagged in the original and
/// dropped from an edit resolves to a bare `NewPost` target on the edit and is
/// told "posted a new vine" about a video they were already pushed about.
///
/// The guarantee is per-replica, not global. An event and its edit carry
/// different ids, so `try_claim_event` does not serialise them, and production
/// runs two replicas: two handlers reaching the coordinate check in the same
/// moment both read it absent and both send. What makes it hold on one replica
/// is that `run` awaits `route_event` inline, so the original's record is
/// written before the edit is read. Closing the cross-replica case means
/// `SET NX EX` on the claim, which costs the same thing the rate-limit comment
/// in `send_notification_to_user` declines to pay: a failed send would burn the
/// record and that recipient would never get the push at all.
///
/// Pure, so the rule is testable without Redis.
fn satisfied_video_claims(notification_type: NotificationType) -> Vec<NotificationType> {
    match notification_type {
        NotificationType::Mention => vec![NotificationType::Mention, NotificationType::NewPost],
        other => vec![other],
    }
}

async fn has_video_claim(
    state: &AppState,
    event: &Event,
    target_pubkey: &PublicKey,
    notification_type: NotificationType,
    token: &CancellationToken,
) -> Result<bool> {
    let Some(claim_key) = video_recipient_claim_key(event, target_pubkey, notification_type) else {
        warn!(
            event_id = %event.id,
            target_pubkey = %target_pubkey,
            "Skipping video notification without an addressable d-tag"
        );
        return Ok(true);
    };
    let redis_key = format!("dedup:{claim_key}");
    let already_notified = tokio::select! {
        biased;
        _ = token.cancelled() => {
            info!(event_id = %event.id, target_pubkey = %target_pubkey, "Cancelled while checking video recipient delivery.");
            return Err(crate::error::ServiceError::Cancelled);
        }
        lookup_result = redis_store::get_cached_string(&state.redis_pool, &redis_key) => {
            lookup_result?.is_some()
        }
    };
    if already_notified {
        return Ok(true);
    }

    let Some(legacy_claim_key) = legacy_video_recipient_claim_key(event, target_pubkey) else {
        return Ok(false);
    };
    let legacy_redis_key = format!("dedup:{legacy_claim_key}");
    tokio::select! {
        biased;
        _ = token.cancelled() => {
            info!(event_id = %event.id, target_pubkey = %target_pubkey, "Cancelled while checking legacy video recipient delivery.");
            Err(crate::error::ServiceError::Cancelled)
        }
        lookup_result = redis_store::get_cached_string(&state.redis_pool, &legacy_redis_key) => {
            Ok(lookup_result?.is_some())
        }
    }
}

/// Record the video-coordinate claims a decision about `target_pubkey` settles.
///
/// Infallible on purpose. Every caller reaches this after the delivery decision
/// is final — the push has shipped, or the rate limit has deliberately dropped
/// it — so a failed write here is bookkeeping loss, not a reason to abandon the
/// work that follows. `a10a02b`'s `return` in the old inline loop skipped
/// invalid-token removal for the same reason `726bd1e` had to make it a
/// `break`; returning `()` keeps that class of bug from coming back through a
/// `?` at a call site.
async fn record_video_claims(
    state: &AppState,
    event: &Event,
    target_pubkey: &PublicKey,
    notification_type: NotificationType,
    log_message: &'static str,
) {
    if event.kind.as_u16() != KIND_VIDEO {
        return;
    }

    for satisfied in satisfied_video_claims(notification_type) {
        let Some(claim_key) = video_recipient_claim_key(event, target_pubkey, satisfied) else {
            warn!(
                event_id = %event.id,
                target_pubkey = %target_pubkey,
                "Video notification lacked an addressable d-tag"
            );
            return;
        };
        let redis_key = format!("dedup:{claim_key}");
        if let Err(e) = redis_store::record_video_coordinate_claim(
            &state.redis_pool,
            &event.pubkey,
            &redis_key,
            event.created_at.as_secs(),
            state.settings.service.video_coordinate_dedup_ttl_secs,
        )
        .await
        {
            error!(
                event_id = %event.id,
                target_pubkey = %target_pubkey,
                claim = %redis_key,
                error = %e,
                message = log_message,
                "Failed to record a video-coordinate claim"
            );
        }
    }
}

/// Find recipients for a NIP-22 comment event (kind 1111).
///
/// Per NIP-22 the uppercase `P` tag is the root-scope author (for a video
/// comment, the video owner) and the lowercase `p` tag is the parent-item
/// author (for a reply, the parent comment's author — *not* the owner). Both
/// are notified so the owner hears about comments on their video and the
/// replied-to author hears about the reply; the two coincide for a top-level
/// comment, so the result is deduplicated. The authoritative routing target
/// (the root video) is attached separately by `create_fcm_payload` from the
/// uppercase `A`/`E` root scope.
fn find_comment_recipients(event: &Event) -> Vec<PublicKey> {
    let root_author = TagKind::single_letter(Alphabet::P, true);
    let parent_author = TagKind::p();

    let mut recipients: Vec<PublicKey> = Vec::new();
    for tag in event.tags.iter() {
        let tag_kind = tag.kind();
        if tag_kind != root_author && tag_kind != parent_author {
            continue;
        }
        if let Some(pubkey) = tag.content().and_then(|c| PublicKey::from_str(c).ok()) {
            if !recipients.contains(&pubkey) {
                recipients.push(pubkey);
            }
        }
    }
    recipients
}

/// What one FCM send result means for the delivery summary.
#[derive(Debug, PartialEq, Eq)]
enum SendOutcome {
    Delivered,
    /// Not delivered *and* the token should be pruned. It is both — counting it
    /// only as a prune is what let a total delivery failure report zero
    /// failures.
    FailedAndPrune,
    Failed,
    Suppressed,
    /// The per-device contact check could not read Redis. Nothing reached the
    /// provider, so it is neither an FCM failure nor a refusal; it is retried.
    CheckFailed,
}

fn classify_send_outcome(result: &std::result::Result<(), fcm_sender::FcmError>) -> SendOutcome {
    match result {
        Ok(()) => SendOutcome::Delivered,
        Err(fcm_sender::FcmError::TokenNotRegistered) => SendOutcome::FailedAndPrune,
        Err(fcm_sender::FcmError::Suppressed) => SendOutcome::Suppressed,
        Err(fcm_sender::FcmError::DispatchCheckFailed) => SendOutcome::CheckFailed,
        Err(_) => SendOutcome::Failed,
    }
}

struct ContactDispatchGuard {
    pool: redis_store::RedisPool,
    recipient: PublicKey,
    identity: String,
    window: String,
    generation: u64,
    hash: String,
    readiness: Arc<crate::contact_readiness::ContactReadiness>,
}

#[async_trait::async_trait]
impl fcm_sender::FcmDispatchGuard for ContactDispatchGuard {
    async fn eligible(&self, device: &str) -> std::result::Result<bool, fcm_sender::FcmError> {
        self.readiness
            .check_dispatch(async {
                crate::notification_delivery::validate_contact_dispatch(
                    &self.pool,
                    &self.recipient,
                    &self.identity,
                    &self.window,
                    Some(self.generation),
                    &self.hash,
                    device,
                )
                .await
                .map_err(|error| {
                    // The token stays out of the log; the Redis error carries
                    // no ticket, hash or token.
                    error!(
                        target_pubkey = %self.recipient,
                        error = %error,
                        "Contact dispatch check could not read Redis; nothing was sent to this device"
                    );
                    fcm_sender::FcmError::DispatchCheckFailed
                })
            })
            .await
    }
}

/// Send a notification to a specific user
#[instrument(skip_all, fields(target_pubkey = %target_pubkey.to_string(), notification_type = ?notification_type))]
async fn send_notification_to_user(
    state: &AppState,
    event: &Event,
    target_pubkey: &PublicKey,
    notification_type: NotificationType,
    copy: &LazyEventData,
    token: CancellationToken,
) -> Result<()> {
    send_notification_trigger_to_user(
        state,
        DeliveryTrigger::Nostr(event),
        target_pubkey,
        notification_type,
        copy,
        token,
    )
    .await
}

/// Deliver a classified direct-message push from a trusted internal caller.
///
/// The caller supplies the published gift-wrap id for replay deduplication. No
/// wrapped content or sender metadata enters the push payload.
///
/// A contact message delivers only while the rollout switch is on, the
/// collapse secret is configured, and the ticket's hash is registered in the
/// recipient's preferences. Every refusal returns `Ok`, the same result as a
/// delivered push, with a coarse outcome counter. Only a registered ticket goes
/// on to delivery, which takes longer and can fail retryably, so the caller
/// must not pass the result or its timing back to the sender.
pub async fn send_direct_message_notification(
    state: &AppState,
    event_id: EventId,
    target_pubkey: &PublicKey,
    kind: DirectMessageKind,
    token: CancellationToken,
) -> Result<()> {
    let copy = LazyEventData::resolved(EventScopedCopy {
        sender_name: String::new(),
        formatted_content: None,
    });
    let contact = match kind {
        DirectMessageKind::ModerationNotice
        | DirectMessageKind::ReportOutcome
        | DirectMessageKind::CreatorRecap => None,
        DirectMessageKind::Contact(ticket) => {
            if !state.settings.dm.contact_enabled {
                crate::notification_delivery::outcome("dm_contact_disabled");
                return Ok(());
            }
            if !state.fcm_client.contact_readiness().is_ready() {
                crate::notification_delivery::outcome("dm_contact_not_ready");
                return Ok(());
            }
            let Some(secret) = state.settings.dm.collapse_secret.as_deref() else {
                crate::notification_delivery::outcome("dm_contact_unconfigured");
                return Ok(());
            };
            let hash = ticket.hash();
            let ticket_hash = hash.encoded();
            // Checked before any delivery state (work generation, claim or
            // budget) is written, so a made-up ticket leaves nothing behind.
            if !redis_store::contact_ticket_allowed(&state.redis_pool, target_pubkey, &ticket_hash)
                .await?
            {
                crate::notification_delivery::outcome("dm_ticket_rejected");
                return Ok(());
            }
            Some(ContactContext {
                ticket_hash,
                pseudonym: crate::dm_ticket::collapse_id(secret.as_bytes(), target_pubkey, &hash),
            })
        }
    };
    let trigger = match &contact {
        Some(contact) => DeliveryTrigger::ContactMessage(event_id, contact),
        None => DeliveryTrigger::DirectMessage(event_id),
    };
    send_notification_trigger_to_user(
        state,
        trigger,
        target_pubkey,
        NotificationType::DirectMessage,
        &copy,
        token,
    )
    .await
}

async fn delivery_tokens(
    state: &AppState,
    recipient: &PublicKey,
    notification_type: NotificationType,
    ticket_hash: Option<&str>,
) -> Result<Vec<String>> {
    let awake = crate::notification_delivery::social_tokens(
        &state.redis_pool,
        recipient,
        &state.settings.service.delivery,
    )
    .await?;
    if notification_type == NotificationType::DirectMessage {
        redis_store::direct_message_tokens(&state.redis_pool, recipient, awake, ticket_hash).await
    } else {
        Ok(awake)
    }
}

/// Emit a structured `info!` line when presence, budget, visit, or
/// deleted-target checks stop one recipient's individually sent push.
///
/// Matches `"Found FCM tokens for recipient"` / `"No eligible FCM tokens for
/// recipient"` at `INFO` level so operators can distinguish foreground-presence
/// drops from cap, cooldown, or deleted-target drops directly in logs. The
/// exception is `reservation_invalidated`: the final recheck reports only that
/// the reservation no longer holds, not why. Mute skips are deliberately not
/// logged, and devices refused at dispatch appear as `suppressed_count` in the
/// send summary. Never receives or emits tokens, DM tickets/hashes/pseudonyms,
/// or mute-list data.
fn log_delivery_suppressed(
    event_id: &EventId,
    target_pubkey: &PublicKey,
    notification_type: NotificationType,
    outcome: &'static str,
    stage: &'static str,
    retry_after_secs: Option<u64>,
) {
    let target_pubkey = target_pubkey
        .to_bech32()
        .unwrap_or_else(|_| target_pubkey.to_hex());
    if let Some(retry_after_secs) = retry_after_secs {
        info!(
            event_id = %event_id,
            target_pubkey = %target_pubkey,
            notification_type = ?notification_type,
            outcome,
            stage,
            retry_after_secs,
            "Suppressing push notification"
        );
    } else {
        info!(
            event_id = %event_id,
            target_pubkey = %target_pubkey,
            notification_type = ?notification_type,
            outcome,
            stage,
            "Suppressing push notification"
        );
    }
}

/// Whether to stop one recipient's delivery because the owner deleted the
/// content the event interacts with.
///
/// The event loop is sequential, and most public relay interactions have no
/// eligible push recipient, so the relay lookup waits until the token, mute
/// and preference gates pass. It also waits for the recipient's claim: a
/// replayed event, or the same event on another replica, stops at
/// `AlreadyClaimed` instead of repeating it. A deleted target keeps the claim,
/// so a replay does not ask again; a push skipped wrongly, as for a video
/// posted again at a deleted address before the relay stored it, is therefore
/// not retried. A cancelled lookup releases the claim.
async fn stop_for_deleted_target(
    state: &AppState,
    trigger: &DeliveryTrigger<'_>,
    copy: &LazyEventData,
    token: &CancellationToken,
    recipient_claim: &redis_store::RecipientEventClaim,
    target_pubkey: &PublicKey,
    notification_type: NotificationType,
) -> Result<bool> {
    let Some(event) = trigger.nostr_event() else {
        return Ok(false);
    };
    let deleted = tokio::select! {
        biased;
        _ = token.cancelled() => {
            info!(event_id = %event.id, target_pubkey = %target_pubkey, "Cancelled while checking for a deleted target.");
            if let Err(e) = redis_store::release_recipient_event_claim(
                &state.redis_pool,
                recipient_claim,
            ).await {
                error!(event_id = %event.id, target_pubkey = %target_pubkey, error = %e, "Failed to release unstarted recipient claim during cancellation");
            }
            return Err(crate::error::ServiceError::Cancelled);
        }
        deleted = copy.is_target_deleted(state, event) => deleted,
    };
    if deleted {
        crate::notification_delivery::outcome("deleted_target");
        log_delivery_suppressed(
            &event.id,
            target_pubkey,
            notification_type,
            "deleted_target",
            "deleted_target",
            None,
        );
    }
    Ok(deleted)
}

async fn send_notification_trigger_to_user(
    state: &AppState,
    trigger: DeliveryTrigger<'_>,
    target_pubkey: &PublicKey,
    notification_type: NotificationType,
    copy: &LazyEventData,
    token: CancellationToken,
) -> Result<()> {
    let event_id = trigger.event_id();
    let pubkey_hex = target_pubkey.to_hex();
    if let Some(event) = trigger.nostr_event() {
        if Timestamp::now()
            .as_secs()
            .saturating_sub(event.created_at.as_secs())
            > state.settings.service.delivery.max_event_age_secs
        {
            crate::notification_delivery::outcome("expired");
            return Ok(());
        }
    }

    // Check pubkey allowlist (for non-production environments)
    let allowed = &state.settings.service.allowed_pubkeys;
    if !allowed.is_empty() && !allowed.contains(&pubkey_hex) {
        debug!(
            event_id = %event_id,
            target_pubkey = %pubkey_hex,
            "Skipping notification - pubkey not in allowed list"
        );
        return Ok(());
    }

    let work_identity = format!("event:{event_id}");
    let retention_secs = state
        .settings
        .service
        .delivery
        .max_event_age_secs
        .max(
            state
                .settings
                .service
                .coalesce_group_ttl_secs
                .saturating_add(state.settings.service.coalesce_logical_expiry_grace_secs),
        )
        .max(86_400);
    // Internal DM hooks have no public-event age fence. Preserve their prior
    // retry horizon rather than applying the shorter public-event retention.
    let retention_secs = if trigger.nostr_event().is_none() {
        retention_secs.max(7 * 86_400)
    } else {
        retention_secs
    };
    let visit_generation = crate::activity::generation_for_work(
        &state.redis_pool,
        target_pubkey,
        &work_identity,
        retention_secs,
    )
    .await?;
    // Check if user has tokens registered
    let tokens = tokio::select! {
        biased;
        _ = token.cancelled() => {
            info!(event_id = %event_id, target_pubkey = %target_pubkey, "Cancelled while fetching tokens.");
            return Err(crate::error::ServiceError::Cancelled);
        }
        res = delivery_tokens(
            state,
            target_pubkey,
            notification_type,
            trigger.contact().map(|contact| contact.ticket_hash.as_str()),
        ) => {
            res?
        }
    };

    if tokens.is_empty() {
        info!(
            event_id = %event_id,
            target_pubkey = %target_pubkey.to_bech32().unwrap_or_else(|_| "unknown".to_string()),
            "No eligible FCM tokens for recipient (unregistered or quiet) - skipping notification"
        );
        return Ok(());
    }

    // Nothing a muted or blocked person does may notify the person who muted
    // them. Checked before the event is claimed, counted or charged, so a
    // skipped event costs the recipient nothing, and checked here so a queued
    // page or a retry sees a mute made in the meantime. Notices from Divine
    // carry no acting person and never reach this. An unreadable list stops
    // the push, as an unreadable preference does below. Count the skip but do
    // not log it: the event leads to its author, and the pair is private.
    if let Some(event) = trigger.nostr_event() {
        if mute_list::is_muted(&state.redis_pool, target_pubkey, &event.pubkey).await? {
            crate::notification_delivery::outcome("muted");
            return Ok(());
        }
    }

    // A DM's explicit account preference was read alongside its device
    // capabilities. Other notification types retain configurable defaults.
    let prefs = if notification_type == NotificationType::DirectMessage {
        None
    } else {
        Some(
            preferences::get_user_preferences(
                &state.redis_pool,
                &pubkey_hex,
                &state.settings.notification.default_preferences,
            )
            .await?,
        )
    };

    // Direct messages carry no stored preferences here; their bypasses are
    // decided by their delivery class instead.
    let delivery_mode = prefs
        .as_ref()
        .map_or(preferences::DeliveryMode::Instant, |prefs| {
            prefs.delivery_mode
        });

    let mut delivery_type = notification_type;
    if let Some(prefs) = prefs.filter(|prefs| !delivery_type.is_enabled(prefs)) {
        let can_fall_back_to_bell = if trigger.kind().as_u16() == KIND_VIDEO
            && delivery_type == NotificationType::Mention
            && NotificationType::NewPost.is_enabled(&prefs)
        {
            let event = trigger
                .nostr_event()
                .expect("video notifications always originate from a Nostr event");
            is_video_watcher(state, event, target_pubkey).await
        } else {
            false
        };

        if can_fall_back_to_bell {
            delivery_type = NotificationType::NewPost;
            info!(
                event_id = %event_id,
                target_pubkey = %target_pubkey.to_bech32().unwrap_or_else(|_| "unknown".to_string()),
                "Video mention disabled but bell enabled for watcher - delivering new-post notification"
            );
        } else {
            info!(
                event_id = %event_id,
                target_pubkey = %target_pubkey.to_bech32().unwrap_or_else(|_| "unknown".to_string()),
                notification_type = ?delivery_type,
                "Notification type disabled by user preferences - skipping"
            );
            return Ok(());
        }
    }

    if trigger.kind().as_u16() == KIND_VIDEO {
        let event = trigger
            .nostr_event()
            .expect("video notifications always originate from a Nostr event");
        if has_video_claim(state, event, target_pubkey, delivery_type, &token).await? {
            trace!(
                event_id = %event_id,
                target_pubkey = %target_pubkey,
                "Skipping video recipient already notified for this coordinate"
            );
            return Ok(());
        }
    }

    if delivery_type == NotificationType::NewPost {
        let event = trigger
            .nostr_event()
            .expect("new-post notifications always originate from a Nostr event");
        let rate_key = redis_store::build_notify_rate_key(target_pubkey, &event.pubkey);
        let within_window = tokio::select! {
            biased;
            _ = token.cancelled() => {
                info!(event_id = %event_id, target_pubkey = %target_pubkey, "Cancelled while checking the new-post rate limit.");
                return Err(crate::error::ServiceError::Cancelled);
            }
            lookup_result = redis_store::get_cached_string(&state.redis_pool, &rate_key) => {
                lookup_result?.is_some()
            }
        };

        // In Instant mode an episode of a series the recipient belled is
        // always pushed; the per-creator window only spaces out other videos.
        let belled_episode = within_window
            && delivery_mode == preferences::DeliveryMode::Instant
            && match series::episode_series(event) {
                Some(episode) => {
                    redis_store::is_series_watcher(&state.redis_pool, &episode, target_pubkey)
                        .await?
                }
                None => false,
            };

        if within_window && !belled_episode {
            info!(
                event_id = %event_id,
                target_pubkey = %target_pubkey,
                creator = %event.pubkey,
                "Skipping new-post notification inside the per-creator rate-limit window"
            );
            record_video_claims(
                state,
                event,
                target_pubkey,
                delivery_type,
                "Failed to record a rate-limited video-coordinate claim; an edit may re-notify",
            )
            .await;
            return Ok(());
        }
    }

    let recipient_claim = tokio::select! {
        biased;
        _ = token.cancelled() => {
            info!(event_id = %event_id, target_pubkey = %target_pubkey, "Cancelled before claiming recipient delivery.");
            return Err(crate::error::ServiceError::Cancelled);
        }
        claim_result = redis_store::try_claim_recipient_event(
            &state.redis_pool,
            &event_id,
            target_pubkey,
            state.settings.service.processed_event_ttl_secs,
        ) => claim_result?
    };
    let recipient_claim = match recipient_claim {
        redis_store::RecipientEventClaimOutcome::Claimed(claim) => claim,
        redis_store::RecipientEventClaimOutcome::AlreadyClaimed => {
            trace!(
                event_id = %event_id,
                target_pubkey = %target_pubkey,
                "Skipping recipient already claimed for this event"
            );
            return Ok(());
        }
        // The claim script refused a deleted, unre-registered recipient: no
        // claim was taken, so the coalescing ingest below never runs either,
        // and the deleted account accumulates no per-recipient state from
        // content arriving after its purge.
        redis_store::RecipientEventClaimOutcome::DeletedAccount => {
            debug!(
                event_id = %event_id,
                target_pubkey = %target_pubkey,
                "Skipping delivery state for a deleted recipient"
            );
            return Ok(());
        }
    };

    // A like or repost bound for a digest is checked before it joins one.
    // Every other push is checked after the budget pre-check below, so a push
    // the budget refuses never waits on the relay.
    let coalescing = matches!(
        delivery_type,
        NotificationType::Like | NotificationType::Repost
    ) && delivery_mode == preferences::DeliveryMode::Summarized;
    if coalescing
        && stop_for_deleted_target(
            state,
            &trigger,
            copy,
            &token,
            &recipient_claim,
            target_pubkey,
            delivery_type,
        )
        .await?
    {
        return Ok(());
    }

    // Carry the generation retained before preflight into the atomic ingest.
    // A visit during an awaited lookup must suppress the old work, rather than
    // treating it as activity in the new account generation.
    let mut collapse_key = None;
    if matches!(
        delivery_type,
        NotificationType::Like | NotificationType::Repost
    ) {
        if let Some(event) = trigger.nostr_event() {
            let target = coalesce_target(event);
            if target.is_none()
                && (!coalescing || state.settings.service.coalesce_immediate_limit == 0)
            {
                // Without a post reference there is no activity to count and
                // no post for an Instant notification to open.
                crate::notification_delivery::outcome("missing_activity_target");
                log_delivery_suppressed(
                    &event_id,
                    target_pubkey,
                    delivery_type,
                    "missing_activity_target",
                    "coalesce",
                    None,
                );
                return Ok(());
            }
            if let Some(target) = target.filter(|_| coalescing) {
                let event_id_hex = event.id.to_hex();
                let actor_hex = event.pubkey.to_hex();
                let decision = coalesce::ingest_for_generation(
                    &state.redis_pool,
                    &state.settings.service,
                    target_pubkey,
                    visit_generation,
                    &coalesce::Ingest {
                        event_id: &event_id_hex,
                        event_kind: event.kind.as_u16(),
                        actor: &actor_hex,
                        created_at: event.created_at.as_secs(),
                        notification_type: delivery_type,
                        target: &target,
                    },
                )
                .await;

                match decision {
                    Ok(coalesce::CoalesceDecision::StaleVisit) => {
                        crate::notification_delivery::outcome("stale_visit");
                        log_delivery_suppressed(
                            &event_id,
                            target_pubkey,
                            delivery_type,
                            "stale_visit",
                            "coalesce",
                            None,
                        );
                        return Ok(());
                    }
                    Ok(coalesce::CoalesceDecision::Immediate {
                        collapse_key: key, ..
                    }) => {
                        collapse_key = Some(key);
                    }
                    Ok(coalesce::CoalesceDecision::Buffered { group_id }) => {
                        debug!(
                            event_id = %event_id,
                            target_pubkey = %target_pubkey,
                            group_id = %group_id,
                            "Buffered like/repost into a coalescing group"
                        );
                        return Ok(());
                    }
                    Err(e) => {
                        // The disposition script is atomic, so an error means no
                        // decision was recorded. Release the claim so a relay
                        // redelivery can retry instead of being blocked by it.
                        if let Err(release_error) = redis_store::release_recipient_event_claim(
                            &state.redis_pool,
                            &recipient_claim,
                        )
                        .await
                        {
                            error!(
                                event_id = %event_id,
                                target_pubkey = %target_pubkey,
                                error = %release_error,
                                "Failed to release recipient claim after a coalescing ingest error"
                            );
                        }
                        return Err(e);
                    }
                }
            }
        }
    }

    info!(
        event_id = %event_id,
        target_pubkey = %target_pubkey.to_bech32().unwrap_or_else(|_| "unknown".to_string()),
        token_count = tokens.len(),
        "Found FCM tokens for recipient"
    );

    let delivery_class = if trigger.contact().is_some() {
        crate::notification_delivery::DeliveryClass::ContactMessage
    } else if notification_type == NotificationType::DirectMessage {
        crate::notification_delivery::DeliveryClass::DirectMessage
    } else {
        crate::notification_delivery::DeliveryClass::Nonurgent
    };

    // Resolving the copy can wait seconds for the sender's name, and the event
    // loop handles one event at a time. Ask the delivery policy first, so the
    // likes a busy post gets past its author's cap cannot hold up everyone
    // else's events. A coalesced like is already bounded by the recipient's
    // token bucket, which the preflight below refunds.
    if delivery_class == crate::notification_delivery::DeliveryClass::Nonurgent
        && collapse_key.is_none()
        && !copy.is_resolved()
    {
        match crate::notification_delivery::check_budget_for_class(
            &state.redis_pool,
            target_pubkey,
            &work_identity,
            &state.settings.service.delivery,
            Some(visit_generation),
            delivery_class,
        )
        .await
        {
            Ok(crate::notification_delivery::BudgetDecision::Allowed) => {}
            Ok(decision) => {
                let retry_after_secs = match decision {
                    crate::notification_delivery::BudgetDecision::Cooldown { retry_after_secs } => {
                        Some(retry_after_secs)
                    }
                    _ => None,
                };
                log_delivery_suppressed(
                    &event_id,
                    target_pubkey,
                    delivery_type,
                    decision.refusal_outcome().unwrap_or("unknown"),
                    "budget_preflight",
                    retry_after_secs,
                );
                return Ok(());
            }
            Err(error) => {
                redis_store::release_recipient_event_claim(&state.redis_pool, &recipient_claim)
                    .await?;
                return Err(error);
            }
        }
    }

    if !coalescing
        && stop_for_deleted_target(
            state,
            &trigger,
            copy,
            &token,
            &recipient_claim,
            target_pubkey,
            delivery_type,
        )
        .await?
    {
        return Ok(());
    }

    // This delivery pays for the event's copy — once, for all recipients.
    let copy = tokio::select! {
        biased;
        _ = token.cancelled() => {
            info!(event_id = %event_id, target_pubkey = %target_pubkey, "Cancelled while resolving the event copy.");
            if let Err(e) = redis_store::release_recipient_event_claim(
                &state.redis_pool,
                &recipient_claim,
            ).await {
                error!(event_id = %event_id, target_pubkey = %target_pubkey, error = %e, "Failed to release unstarted recipient claim during cancellation");
            }
            return Err(crate::error::ServiceError::Cancelled);
        }
        resolved = copy.get(state, trigger.nostr_event()) => resolved
    };

    // Create FCM payload
    let mut payload = match trigger.nostr_event() {
        Some(event) => create_fcm_payload(
            event,
            target_pubkey,
            delivery_type,
            copy,
            collapse_key.as_deref(),
        ),
        None => {
            let mut payload = create_direct_message_payload(event_id, target_pubkey);
            // Only a contact message carries a collapse identity, and only the
            // keyed pseudonym, never the registered hash.
            payload.collapse_key = trigger.contact().map(|contact| contact.pseudonym.clone());
            payload
        }
    };

    let preflight = async {
        let awake = delivery_tokens(
            state,
            target_pubkey,
            delivery_type,
            trigger
                .contact()
                .map(|contact| contact.ticket_hash.as_str()),
        )
        .await?;
        let eligible: Vec<String> = tokens
            .into_iter()
            .filter(|token| awake.contains(token))
            .collect();
        if eligible.is_empty() {
            log_delivery_suppressed(
                &event_id,
                target_pubkey,
                delivery_type,
                "no_eligible_tokens",
                "token_recheck",
                None,
            );
            return Ok(Vec::new());
        }
        if let Some(contact) = trigger.contact() {
            let limits = crate::notification_delivery::ContactLimits {
                hourly_cap: state.settings.dm.contact_hourly_cap,
                window_secs: state.settings.dm.contact_window_secs,
            };
            let decision = crate::notification_delivery::reserve_contact_message(
                &state.redis_pool,
                target_pubkey,
                &work_identity,
                &contact.pseudonym,
                Some(visit_generation),
                limits,
            )
            .await?;
            if decision != crate::notification_delivery::ContactDecision::Allowed {
                log_delivery_suppressed(
                    &event_id,
                    target_pubkey,
                    delivery_type,
                    decision.refusal_outcome().unwrap_or("unknown"),
                    "reserve_contact",
                    None,
                );
                return Ok(Vec::new());
            }
            if !crate::notification_delivery::validate_contact_reservation(
                &state.redis_pool,
                target_pubkey,
                &work_identity,
                &contact.pseudonym,
                Some(visit_generation),
                &contact.ticket_hash,
            )
            .await?
            {
                log_delivery_suppressed(
                    &event_id,
                    target_pubkey,
                    delivery_type,
                    "reservation_invalidated",
                    "validate_contact",
                    None,
                );
                return Ok(Vec::new());
            }
            return Ok(eligible);
        }
        let decision = crate::notification_delivery::reserve_budget_for_class(
            &state.redis_pool,
            target_pubkey,
            &work_identity,
            &state.settings.service.delivery,
            Some(visit_generation),
            delivery_class,
        )
        .await?;
        if decision != crate::notification_delivery::BudgetDecision::Allowed {
            let retry_after_secs = match decision {
                crate::notification_delivery::BudgetDecision::Cooldown { retry_after_secs } => {
                    Some(retry_after_secs)
                }
                _ => None,
            };
            log_delivery_suppressed(
                &event_id,
                target_pubkey,
                delivery_type,
                decision.refusal_outcome().unwrap_or("unknown"),
                "reserve_budget",
                retry_after_secs,
            );
            return Ok(Vec::new());
        }
        if !crate::notification_delivery::validate_reservation_for_class(
            &state.redis_pool,
            target_pubkey,
            &work_identity,
            &state.settings.service.delivery,
            Some(visit_generation),
            delivery_class,
        )
        .await?
        {
            log_delivery_suppressed(
                &event_id,
                target_pubkey,
                delivery_type,
                "reservation_invalidated",
                "validate_budget",
                None,
            );
            return Ok(Vec::new());
        }
        Ok::<_, crate::error::ServiceError>(eligible)
    }
    .await;
    // Ingest charged the like/repost emission window before these final
    // policy gates. A push suppressed before FCM must not occupy that window.
    if collapse_key.is_some() && matches!(&preflight, Ok(tokens) if tokens.is_empty()) {
        coalesce::refund_recipient_token(
            &state.redis_pool,
            &pubkey_hex,
            &event_id.to_hex(),
            &state.settings.service,
        )
        .await?;
    }
    let tokens = match preflight {
        Ok(tokens) if tokens.is_empty() => return Ok(()),
        Ok(tokens) => tokens,
        Err(error) => {
            redis_store::release_recipient_event_claim(&state.redis_pool, &recipient_claim).await?;
            return Err(error);
        }
    };
    crate::notification_delivery::immediate_delivery(&mut payload);

    // Send to all tokens
    info!(
        event_id = %event_id,
        target_pubkey = %target_pubkey.to_bech32().unwrap_or_else(|_| "unknown".to_string()),
        token_count = tokens.len(),
        "Sending FCM notification"
    );

    let dispatch_guard = trigger.contact().map(|contact| {
        Arc::new(ContactDispatchGuard {
            pool: state.redis_pool.clone(),
            recipient: *target_pubkey,
            identity: work_identity.clone(),
            window: contact.pseudonym.clone(),
            generation: visit_generation,
            hash: contact.ticket_hash.clone(),
            readiness: state.fcm_client.contact_readiness(),
        }) as Arc<dyn fcm_sender::FcmDispatchGuard>
    });
    let results = tokio::select! {
        biased;
        _ = token.cancelled() => {
            info!(event_id = %event_id, target_pubkey = %target_pubkey, "Cancelled during FCM send.");
            return Err(crate::error::ServiceError::Cancelled);
        }
        send_result = async {
            match dispatch_guard {
                Some(guard) => state.fcm_client.send_batch_guarded(&tokens, payload, guard).await,
                None => state.fcm_client.send_batch(&tokens, payload).await,
            }
        } => { send_result }
    };

    // Process results
    let mut tokens_to_remove = Vec::new();
    // Doubles as the success count. A delivered push is the only evidence this
    // service gets that a device still exists, so the tokens are worth keeping
    // rather than just counting.
    let mut delivered_tokens = Vec::new();
    // Counted separately from `tokens_to_remove`: a dead token is a *pruned*
    // token, not the only way a send fails. Reporting only removals meant an
    // outage where every send failed for some other reason — bad credentials,
    // FCM 5xx, a timeout — still summarised as `failed_count=0`, which reads as
    // "nothing went wrong" in exactly the logs an operator checks first.
    let mut failed_count = 0;
    // Devices the per-device check refused. Without it a refused contact push
    // summarised as zero successes and zero failures, with no reason given.
    let mut suppressed_count = 0;
    let mut retryable_failure = None;

    for (fcm_token, result) in results {
        if token.is_cancelled() {
            info!(event_id = %event_id, target_pubkey = %target_pubkey, "Cancelled while processing FCM results.");
            return Err(crate::error::ServiceError::Cancelled);
        }

        let truncated_token = fcm_sender::token_prefix(&fcm_token);

        match classify_send_outcome(&result) {
            // Refused by the per-device check after OAuth: nothing reached
            // the provider, so count it here or it leaves no trace at all.
            SendOutcome::Suppressed => {
                crate::notification_delivery::outcome("dm_dispatch_suppressed");
                suppressed_count += 1;
            }
            // The guard already logged the Redis error. Not an FCM failure,
            // so it is neither logged nor summarized as one; it is retried
            // like a retryable provider failure.
            SendOutcome::CheckFailed => {
                crate::notification_delivery::outcome("dm_dispatch_check_failed");
                retryable_failure = Some(std::time::Duration::from_secs(1));
            }
            SendOutcome::Delivered => {
                trace!(target_pubkey = %target_pubkey, token_prefix = %truncated_token, "Successfully sent notification");
                delivered_tokens.push(fcm_token);
            }
            SendOutcome::FailedAndPrune => {
                failed_count += 1;
                warn!(target_pubkey = %target_pubkey, token_prefix = %truncated_token, "Token invalid/unregistered, marking for removal.");
                tokens_to_remove.push(fcm_token);
            }
            SendOutcome::Failed => {
                failed_count += 1;
                // Display, not Debug: `?result.as_ref().err()` renders
                // `Some(Unauthorized("..."))`, wrapping the one thing an
                // operator reads this line for in two layers of noise.
                let reason = result
                    .as_ref()
                    .err()
                    .map_or_else(String::new, ToString::to_string);
                error!(
                    target_pubkey = %target_pubkey,
                    token_prefix = %truncated_token,
                    error = %reason,
                    "FCM send failed for token"
                );
                if let Err(fcm_sender::FcmError::RetryableInternal(delay)) = &result {
                    retryable_failure = Some(*delay);
                }
            }
        }
    }

    let success_count = delivered_tokens.len();

    info!(
        event_id = %event_id,
        target_pubkey = %target_pubkey.to_bech32().unwrap_or_else(|_| "unknown".to_string()),
        success_count,
        failed_count,
        suppressed_count,
        pruned_count = tokens_to_remove.len(),
        "FCM notification send summary"
    );

    // A delivered push is proof the device is still there, so it has to move the
    // token away from the staleness sweep. Without this the score is only ever
    // written at registration, and `cleanup_stale_tokens` deletes devices that
    // are actively receiving notifications but have not re-registered inside the
    // window — silently, with no error anywhere.
    //
    // Log and continue rather than `?`, for the same reason as the bookkeeping
    // below: the push has already shipped, and propagating here would report a
    // delivered notification as failed and skip the writes that follow.
    if !delivered_tokens.is_empty() {
        if let Err(e) =
            redis_store::refresh_token_activity(&state.redis_pool, &delivered_tokens).await
        {
            error!(
                event_id = %event_id,
                target_pubkey = %target_pubkey,
                error = %e,
                "Failed to refresh token activity after a delivered push; the sweep may \
                 deregister a live device"
            );
        }
    }

    // Open the rate-limit window only on a delivered push.
    //
    // This is check-then-set-on-success rather than an atomic `SET NX EX`, both
    // to mirror the video-coordinate dedup above and — more importantly — so a
    // failed FCM send does not burn the user's hour-long window. The tradeoff is
    // that two replicas handling different videos from the same creator in the
    // same instant can both pass the check and double-send. That race is rare,
    // bounded, and low-harm; silently eating an hour of notifications on an FCM
    // blip is worse. Do not "fix" this into `SET NX EX`.
    if delivery_type == NotificationType::NewPost && success_count > 0 {
        let event = trigger
            .nostr_event()
            .expect("new-post notifications always originate from a Nostr event");
        let rate_key = redis_store::build_notify_rate_key(target_pubkey, &event.pubkey);
        // Log and continue rather than `?`. Everything from here down is
        // bookkeeping about a push that has already shipped, so propagating
        // reports a delivered notification as failed and, worse, skips the
        // bookkeeping below it: the coordinate claim that stops a NIP-33 edit
        // re-notifying, and invalid-token removal.
        if let Err(e) = redis_store::set_cached_string(
            &state.redis_pool,
            &rate_key,
            "1",
            state.settings.service.new_post_rate_limit_secs,
        )
        .await
        {
            error!(
                event_id = %event_id,
                target_pubkey = %target_pubkey,
                error = %e,
                "Failed to open the new-post rate-limit window after a delivered push"
            );
        }
    }

    if success_count > 0 {
        // Same reasoning as the rate-limit write above, and it matters more
        // here: `satisfied_video_claims` can yield two records, and `?` on
        // the first left the second unwritten. That is exactly the
        // half-written state the type-scoped claim exists to prevent.
        if let Some(event) = trigger.nostr_event() {
            record_video_claims(
                state,
                event,
                target_pubkey,
                delivery_type,
                "Failed to record a video-coordinate claim after a delivered push; an edit may re-notify",
            )
            .await;
        }
    }

    // Remove invalid tokens
    if !tokens_to_remove.is_empty() {
        debug!(event_id = %event_id, target_pubkey = %target_pubkey, count = tokens_to_remove.len(), "Removing invalid tokens");
        for fcm_token_to_remove in tokens_to_remove {
            if token.is_cancelled() {
                info!(event_id = %event_id, target_pubkey = %target_pubkey, "Cancelled while removing invalid tokens.");
                return Err(crate::error::ServiceError::Cancelled);
            }
            let truncated_token = fcm_sender::token_prefix(&fcm_token_to_remove);
            match redis_store::remove_token(&state.redis_pool, target_pubkey, &fcm_token_to_remove)
                .await
            {
                Ok(removed) => {
                    record_invalid_token_pruned(removed);
                    if removed {
                        info!(target_pubkey = %target_pubkey, token_prefix = %truncated_token, "Removed invalid token");
                    } else {
                        debug!(target_pubkey = %target_pubkey, token_prefix = %truncated_token, "Invalid token was already removed");
                    }
                }
                Err(e) => {
                    error!(
                        target_pubkey = %target_pubkey, token_prefix = %truncated_token, error = %e,
                        "Failed to remove invalid token"
                    );
                }
            }
        }
    }

    // The claim is per recipient, while FCM reports per token. Once any device
    // receives the notification, retaining the recipient claim avoids resending
    // to that successful device merely to retry a sibling token. Only an
    // all-token retryable failure is safe to release and replay.
    if success_count == 0 {
        if let Some(delay) = retryable_failure {
            redis_store::release_recipient_event_claim(&state.redis_pool, &recipient_claim).await?;
            return Err(crate::error::ServiceError::RetryableDelivery(delay));
        }
    }

    Ok(())
}

fn record_invalid_token_pruned(removed: bool) {
    if removed {
        crate::metrics::tokens_pruned("invalid", 1);
    }
}

/// Create FCM payload for a notification
///
/// Takes the event-scoped copy rather than resolving it, so the relay and Redis
/// work behind `sender_name` and `formatted_content` happens once per event
/// instead of once per recipient. That leaves this function free of I/O, which
/// is also what makes it directly testable.
fn create_fcm_payload(
    event: &Event,
    target_pubkey: &PublicKey,
    notification_type: NotificationType,
    copy: &EventScopedCopy,
    collapse_key: Option<&str>,
) -> FcmPayload {
    let mut data = std::collections::HashMap::new();

    let sender_name = copy.sender_name.clone();

    // Falls back to the raw content when the parse was skipped or failed, which
    // is what the per-recipient parse did on error.
    let formatted_content = || {
        copy.formatted_content
            .clone()
            .unwrap_or_else(|| event.content.clone())
    };

    // Generate title and body based on notification type
    let (title, body) = match notification_type {
        NotificationType::Like => {
            let title = "New like".to_string();
            let body = format!("{} liked your post", sender_name);
            (title, body)
        }
        NotificationType::Comment => {
            let title = "New comment".to_string();
            let body = format!(
                "{}: {}",
                sender_name,
                truncate_string(&formatted_content(), 150)
            );
            (title, body)
        }
        NotificationType::Mention => {
            let title = "You were mentioned".to_string();
            let body = format!(
                "{}: {}",
                sender_name,
                truncate_string(&formatted_content(), 150)
            );
            (title, body)
        }
        NotificationType::Repost => {
            let title = "New repost".to_string();
            let body = format!("{} reposted your post", sender_name);
            (title, body)
        }
        NotificationType::DirectMessage => {
            return create_direct_message_payload(event.id, target_pubkey);
        }
        NotificationType::NewPost => {
            // Provisional copy. divine-mobile/brand-guidelines/TONE_OF_VOICE.md
            // governs user-facing strings; confirm before release.
            new_post_copy(&sender_name)
        }
    };

    // Build data payload
    data.insert(
        "type".to_string(),
        notification_type.display_name().to_string(),
    );
    data.insert("eventId".to_string(), event.id.to_hex());
    data.insert("title".to_string(), title.clone());
    data.insert("body".to_string(), body.clone());
    data.insert("senderPubkey".to_string(), event.pubkey.to_hex());
    data.insert("senderName".to_string(), sender_name);
    data.insert("receiverPubkey".to_string(), target_pubkey.to_hex());
    data.insert(
        "receiverNpub".to_string(),
        target_pubkey.to_bech32().unwrap_or_default(),
    );
    data.insert("eventKind".to_string(), event.kind.as_u16().to_string());
    data.insert(
        "timestamp".to_string(),
        event.created_at.as_secs().to_string(),
    );

    // Add authoritative routing/attribution target fields: the referenced event
    // id and, for addressable targets (e.g. kind 34236 videos), the signed
    // coordinate (`referencedAddress` + components) so the client never has to
    // guess the target's owner.
    insert_trigger_reference_fields(&mut data, event);

    FcmPayload {
        notification: None, // Data-only message for better client control
        data: Some(data),
        android: None,
        webpush: None,
        apns: None,
        collapse_key: collapse_key.map(str::to_string),
    }
}

/// The generic direct-message push: fixed copy, the wrap's event id and the
/// recipient, with no sender, content, ticket or hash.
pub(crate) fn create_direct_message_payload(
    event_id: EventId,
    target_pubkey: &PublicKey,
) -> FcmPayload {
    let mut data = std::collections::HashMap::new();
    data.insert(
        "type".to_string(),
        NotificationType::DirectMessage.display_name().to_string(),
    );
    data.insert("eventId".to_string(), event_id.to_hex());
    data.insert("title".to_string(), "New message".to_string());
    data.insert("body".to_string(), "You have a new message".to_string());
    data.insert("receiverPubkey".to_string(), target_pubkey.to_hex());
    data.insert(
        "receiverNpub".to_string(),
        target_pubkey.to_bech32().unwrap_or_default(),
    );
    data.insert(
        "eventKind".to_string(),
        NotificationType::DirectMessage.kind().to_string(),
    );

    FcmPayload {
        notification: None,
        data: Some(data),
        android: None,
        webpush: None,
        apns: None,
        collapse_key: None,
    }
}

/// Authoritative addressable target extracted from an event's `A`/`a` tag.
///
/// `address` is the full NIP-01 coordinate (`kind:pubkey:d-tag`); the remaining
/// fields are its components. The owner pubkey comes from the coordinate signed
/// into the actor's event, so consumers never have to infer ownership.
struct ReferencedCoordinate {
    address: String,
    kind: String,
    author_pubkey: String,
    d_tag: String,
}

/// Insert routing/attribution target fields into the FCM data map.
///
/// Adds `referencedEventId` (root-aware: prefers the NIP-22 uppercase `E` root
/// scope, else the lowercase `e` tag) and, when the event references an
/// addressable event, the authoritative `referencedAddress` coordinate split
/// into `referencedKind`, `referencedAuthorPubkey`, and `referencedDTag`.
fn insert_reference_fields(data: &mut std::collections::HashMap<String, String>, event: &Event) {
    if let Some(event_id) = referenced_event_id(event) {
        data.insert("referencedEventId".to_string(), event_id);
    }
    if let Some(coord) = referenced_coordinate(event) {
        data.insert("referencedAddress".to_string(), coord.address);
        data.insert("referencedKind".to_string(), coord.kind);
        data.insert("referencedAuthorPubkey".to_string(), coord.author_pubkey);
        data.insert("referencedDTag".to_string(), coord.d_tag);
    }
}

/// Insert routing fields for either a direct video trigger or a reference.
fn insert_trigger_reference_fields(
    data: &mut std::collections::HashMap<String, String>,
    event: &Event,
) {
    if event.kind.as_u16() == KIND_VIDEO {
        insert_video_reference_fields(data, event);
    } else {
        insert_reference_fields(data, event);
    }
}

/// Insert routing fields derived from a video trigger's own identity.
fn insert_video_reference_fields(
    data: &mut std::collections::HashMap<String, String>,
    event: &Event,
) {
    data.insert("referencedEventId".to_string(), event.id.to_hex());

    let Some(d_tag) = event.tags.identifier() else {
        return;
    };
    let kind = event.kind.as_u16().to_string();
    let author_pubkey = event.pubkey.to_hex();
    let address = format!("{kind}:{author_pubkey}:{d_tag}");

    data.insert("referencedAddress".to_string(), address);
    data.insert("referencedKind".to_string(), kind);
    data.insert("referencedAuthorPubkey".to_string(), author_pubkey);
    data.insert("referencedDTag".to_string(), d_tag.to_string());
}

/// Root-aware referenced event id.
///
/// Prefers the NIP-22 uppercase `E` root scope when present (so a comment
/// anchors to the root video, not the parent comment), otherwise the lowercase
/// `e` tag used by reactions and reposts.
fn referenced_event_id(event: &Event) -> Option<String> {
    event
        .tags
        .find(TagKind::single_letter(Alphabet::E, true))
        .or_else(|| event.tags.find(TagKind::e()))
        .and_then(|tag| tag.content())
        .map(str::to_string)
}

/// Authoritative addressable target from the event's `A` (NIP-22 root) tag,
/// falling back to the lowercase `a` (parent) tag.
///
/// Returns `None` when there is no addressable reference, or when the
/// coordinate is not a well-formed `kind:pubkey:d-tag` (numeric kind, non-empty
/// pubkey and d-tag). A d-tag may itself contain `:`, so only the first two
/// separators are split.
fn referenced_coordinate(event: &Event) -> Option<ReferencedCoordinate> {
    event
        .tags
        .find(TagKind::single_letter(Alphabet::A, true))
        .or_else(|| event.tags.find(TagKind::a()))
        .and_then(|tag| tag.content())
        .and_then(parse_coordinate)
}

/// Parse one `kind:pubkey:d-tag` coordinate string.
fn parse_coordinate(address: &str) -> Option<ReferencedCoordinate> {
    let mut parts = address.splitn(3, ':');
    let kind = parts.next()?;
    let author_pubkey = parts.next()?;
    let d_tag = parts.next()?;

    if kind.parse::<u32>().is_err() || author_pubkey.is_empty() || d_tag.is_empty() {
        return None;
    }

    Some(ReferencedCoordinate {
        address: address.to_string(),
        kind: kind.to_string(),
        author_pubkey: author_pubkey.to_string(),
        d_tag: d_tag.to_string(),
    })
}

/// The coalescing target for a like/repost trigger, when it has one.
///
/// A summary groups interactions by the post they point at, so an event with
/// neither an event reference nor an addressable coordinate cannot be
/// coalesced without mixing posts in one count.
///
/// Grouping uses the *directly acted-upon* object. For `e` references that is
/// the **last** lowercase `e` tag: NIP-25 puts the reacted event last when a
/// reaction copies the root and reply tags. Uppercase `A`/`E` root-scope
/// references are only a fallback, so a reaction carrying its target's root
/// coordinate does not group with every other reaction under that root. The
/// payload reference fields keep the root-aware values the immediate payload
/// uses, so routing is unchanged.
fn coalesce_target(event: &Event) -> Option<coalesce::CoalesceTarget> {
    let event_id = referenced_event_id(event);
    let address = referenced_coordinate(event).map(|coordinate| coalesce::TargetAddress {
        address: coordinate.address,
        kind: coordinate.kind,
        author_pubkey: coordinate.author_pubkey,
        d_tag: coordinate.d_tag,
    });

    let direct_event = event
        .tags
        .iter()
        .filter(|tag| tag.kind() == TagKind::e())
        .filter_map(|tag| tag.content())
        .last()
        .map(str::to_string);
    let direct_address = event
        .tags
        .find(TagKind::a())
        .and_then(|tag| tag.content())
        .and_then(parse_coordinate);

    let key = if let Some(direct_address) = &direct_address {
        format!("a:{}", direct_address.address)
    } else if let Some(direct_event) = &direct_event {
        format!("e:{direct_event}")
    } else if let Some(address) = &address {
        format!("a:{}", address.address)
    } else if let Some(event_id) = &event_id {
        format!("e:{event_id}")
    } else {
        return None;
    };

    Some(coalesce::CoalesceTarget {
        key,
        event_id,
        address,
    })
}

/// Format a short version of an npub for display
fn format_short_npub(pubkey: &PublicKey) -> String {
    pubkey
        .to_bech32()
        .map(|npub| {
            if npub.len() > 12 {
                format!("{}...", &npub[..12])
            } else {
                npub
            }
        })
        .unwrap_or_else(|_| "unknown".to_string())
}

/// Truncate a string to a maximum length
fn truncate_string(s: &str, max_len: usize) -> String {
    if s.chars().count() <= max_len {
        s.to_string()
    } else {
        format!("{}...", s.chars().take(max_len).collect::<String>())
    }
}

#[cfg(test)]
#[path = "mute_list_tests.rs"]
mod mute_list_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fcm_sender::{FcmClient, FcmError, MockFcmSender};
    use nostr_sdk::prelude::{Keys, SecretKey};
    use std::collections::HashMap;

    /// The lock's home is `redis_store::FANOUT_TEST_LOCK`, next to the queue
    /// it serializes: every test below that routes video events or claims
    /// fan-out pages shares the one `new_post_fanout_jobs` zset in Redis,
    /// and a page claimed by one test is invisible to the next.
    fn fanout_test_lock() -> &'static tokio::sync::Mutex<()> {
        &crate::redis_store::FANOUT_TEST_LOCK
    }

    #[test]
    fn invalid_pruning_records_confirmed_removal() {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();

        metrics::with_local_recorder(&recorder, || {
            record_invalid_token_pruned(true);
            record_invalid_token_pruned(false);
        });

        handle.run_upkeep();
        let rendered = handle.render();
        assert!(
            rendered.contains(r#"push_tokens_pruned_total{reason="invalid"} 1"#),
            "{rendered}"
        );
    }

    /// Store `mode` as the owner's delivery choice, keeping their stored
    /// kinds (and with them any DM consent) unchanged.
    async fn choose_delivery(
        pool: &redis_store::RedisPool,
        owner: &PublicKey,
        mode: preferences::DeliveryMode,
    ) {
        let defaults = crate::config::Settings::new()
            .unwrap()
            .notification
            .default_preferences;
        let mut prefs = preferences::get_user_preferences(pool, &owner.to_hex(), &defaults)
            .await
            .unwrap();
        prefs.delivery_mode = mode;
        preferences::set_user_preferences(pool, &owner.to_hex(), &prefs)
            .await
            .unwrap();
    }

    async fn test_redis_pool() -> Option<redis_store::RedisPool> {
        let redis_url =
            std::env::var("REDIS_URL").unwrap_or_else(|_| "redis://localhost:6379".to_string());
        let pool = redis_store::create_pool(&redis_url, 5).await.ok()?;
        let mut conn = pool.get().await.ok()?;
        let pong: redis::RedisResult<String> = redis::cmd("PING").query_async(&mut *conn).await;
        drop(conn);
        pong.ok().map(|_| pool)
    }

    fn test_app_state(
        mut settings: crate::config::Settings,
        redis_pool: redis_store::RedisPool,
        fcm_client: FcmClient,
    ) -> AppState {
        // These fixtures isolate event delivery from visit/cooldown policy,
        // which has its own Redis-backed integration tests.
        settings.service.delivery.min_interval_secs = 0;
        settings.service.delivery.absence_cap = 100;
        if settings.service.coalesce_immediate_limit == 0 {
            settings.service.coalesce_immediate_limit = 1;
        }
        // The vanish gate's global hourly budget is shared state in Redis;
        // tests must not race each other for it. The budget itself has its
        // own integration test.
        settings.service.account_purge_max_per_hour = 100_000;
        fcm_client.contact_readiness().complete(0);
        AppState {
            settings,
            redis_pool,
            fcm_client: Arc::new(fcm_client),
            service_keys: None,
            crypto_service: None,
            nostr_client: Arc::new(Client::default()),
            profile_client: Arc::new(Client::default()),
            mention_parser_service: None,
        }
    }

    fn awake_test_offset() -> i32 {
        let hour = (chrono::Utc::now().timestamp().rem_euclid(86400) / 3600) as i32;
        ((12 - hour + 12).rem_euclid(24) - 12) * 60
    }

    async fn add_awake_test_token(
        pool: &redis_store::RedisPool,
        recipient: &PublicKey,
        token: &str,
    ) -> Result<()> {
        let offset = awake_test_offset();
        redis_store::add_or_update_token_with_timezone(pool, recipient, token, Some(offset)).await
    }

    /// Event-scoped copy for tests that exercise delivery rather than copy.
    fn test_copy() -> LazyEventData {
        LazyEventData::resolved(EventScopedCopy {
            sender_name: "tester".to_string(),
            formatted_content: None,
        })
    }

    fn test_event_id(seed: u64) -> EventId {
        let mut bytes = [0u8; 32];
        bytes[24..].copy_from_slice(&seed.to_be_bytes());
        EventId::from_slice(&bytes).expect("32 bytes is a valid event id")
    }

    fn next_device_control_timestamp() -> Timestamp {
        static NEXT: std::sync::LazyLock<std::sync::atomic::AtomicU64> =
            std::sync::LazyLock::new(|| {
                std::sync::atomic::AtomicU64::new(Timestamp::now().as_secs() - 3600)
            });
        Timestamp::from(NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
    }

    #[tokio::test]
    async fn device_control_reports_ownership_moves_and_foreign_deregistrations() {
        use redis_store::DeviceControlOutcome::{Applied, NotOwner, Superseded};
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let (a, b) = (Keys::generate(), Keys::generate());
        let token = format!("synthetic-owner-outcome-{}", a.public_key().to_hex());
        let payload: crate::crypto::TokenPayload =
            serde_json::from_value(serde_json::json!({ "token": token })).unwrap();
        let signed = |kind: u16, user: &Keys| {
            EventBuilder::new(Kind::from(kind), "")
                .custom_created_at(next_device_control_timestamp())
                .sign_with_keys(user)
                .unwrap()
        };
        let register = |user: &Keys| {
            let event = signed(KIND_REGISTRATION, user);
            let (pool, payload) = (pool.clone(), &payload);
            async move {
                redis_store::apply_device_registration(&pool, &event, payload, None, 0)
                    .await
                    .unwrap()
            }
        };
        let deregister = |event: Event| {
            let (pool, token) = (pool.clone(), token.clone());
            async move {
                redis_store::apply_device_deregistration(&pool, &event, &token, 0)
                    .await
                    .unwrap()
            }
        };
        let (a_hex, b_hex) = (a.public_key().to_hex(), b.public_key().to_hex());

        assert_eq!(
            register(&a).await,
            Applied {
                previous_owner: None
            }
        );
        assert_eq!(
            register(&b).await,
            Applied {
                previous_owner: Some(a_hex)
            }
        );
        assert_eq!(
            deregister(signed(KIND_DEREGISTRATION, &a)).await,
            NotOwner {
                owner: Some(b_hex.clone())
            }
        );
        let removal = signed(KIND_DEREGISTRATION, &b);
        assert_eq!(
            deregister(removal.clone()).await,
            Applied {
                previous_owner: Some(b_hex)
            }
        );
        assert_eq!(deregister(removal).await, Superseded);
        assert_eq!(
            deregister(signed(KIND_DEREGISTRATION, &b)).await,
            Applied {
                previous_owner: None
            },
            "a newer deregistration with nothing left to remove"
        );
        assert_eq!(
            deregister(signed(KIND_DEREGISTRATION, &a)).await,
            Applied {
                previous_owner: None
            },
            "an ownerless token's newer deregistration advances the existing fence"
        );
    }

    fn encrypted_deregistration_event(user_keys: &Keys, service_keys: &Keys, token: &str) -> Event {
        let payload = serde_json::json!({ "token": token }).to_string();
        let encrypted = nostr_sdk::nips::nip44::encrypt(
            user_keys.secret_key(),
            &service_keys.public_key(),
            payload,
            nostr_sdk::nips::nip44::Version::V2,
        )
        .expect("test token should encrypt");

        EventBuilder::new(Kind::from(KIND_DEREGISTRATION), encrypted)
            .custom_created_at(next_device_control_timestamp())
            .tag(Tag::public_key(service_keys.public_key()))
            .sign_with_keys(user_keys)
            .expect("test deregistration should sign")
    }

    #[tokio::test]
    async fn deregistration_keeps_the_account_preferences() {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let user = Keys::generate();
        let service_keys = Keys::generate();
        let token = format!("deregistration-owner-{}", user.public_key().to_hex());
        let expected_preferences = preferences::UserPreferences {
            kinds: vec![7],
            ..Default::default()
        };
        let settings = crate::config::Settings::new().unwrap();

        add_awake_test_token(&pool, &user.public_key(), &token)
            .await
            .unwrap();
        preferences::set_user_preferences(
            &pool,
            &user.public_key().to_hex(),
            &expected_preferences,
        )
        .await
        .unwrap();

        let mut state = test_app_state(
            settings.clone(),
            pool.clone(),
            FcmClient::new_with_impl(Box::new(MockFcmSender::new())),
        );
        state.service_keys = Some(service_keys.clone());
        state.crypto_service = Some(CryptoService::new(service_keys.clone()));
        let event = encrypted_deregistration_event(&user, &service_keys, &token);

        handle_deregistration(&state, &event).await.unwrap();

        assert!(
            redis_store::get_tokens_for_pubkey(&pool, &user.public_key())
                .await
                .unwrap()
                .is_empty(),
            "deregistration should remove the owned token"
        );
        let stored_preferences = preferences::get_user_preferences(
            &pool,
            &user.public_key().to_hex(),
            &settings.notification.default_preferences,
        )
        .await
        .unwrap();
        assert_eq!(stored_preferences, expected_preferences);

        preferences::delete_user_preferences(&pool, &user.public_key().to_hex())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_rejected_deregistration_keeps_both_the_token_and_the_preferences() {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let first_user = Keys::generate();
        let current_owner = Keys::generate();
        let service_keys = Keys::generate();
        let token = format!(
            "deregistration-transfer-{}",
            first_user.public_key().to_hex()
        );
        let expected_preferences = preferences::UserPreferences {
            kinds: vec![16],
            ..Default::default()
        };
        let settings = crate::config::Settings::new().unwrap();

        add_awake_test_token(&pool, &first_user.public_key(), &token)
            .await
            .unwrap();
        preferences::set_user_preferences(
            &pool,
            &first_user.public_key().to_hex(),
            &expected_preferences,
        )
        .await
        .unwrap();
        add_awake_test_token(&pool, &current_owner.public_key(), &token)
            .await
            .unwrap();

        let mut state = test_app_state(
            settings.clone(),
            pool.clone(),
            FcmClient::new_with_impl(Box::new(MockFcmSender::new())),
        );
        state.service_keys = Some(service_keys.clone());
        state.crypto_service = Some(CryptoService::new(service_keys.clone()));
        let event = encrypted_deregistration_event(&first_user, &service_keys, &token);

        handle_deregistration(&state, &event).await.unwrap();

        let owner_tokens = redis_store::get_tokens_for_pubkey(&pool, &current_owner.public_key())
            .await
            .unwrap();
        assert_eq!(owner_tokens, vec![token.clone()]);
        let stored_preferences = preferences::get_user_preferences(
            &pool,
            &first_user.public_key().to_hex(),
            &settings.notification.default_preferences,
        )
        .await
        .unwrap();
        assert_eq!(stored_preferences, expected_preferences);

        redis_store::remove_token(&pool, &current_owner.public_key(), &token)
            .await
            .unwrap();
        preferences::delete_user_preferences(&pool, &first_user.public_key().to_hex())
            .await
            .unwrap();
    }

    fn vanish_event(user_keys: &Keys, with_relay_tag: bool) -> Event {
        vanish_event_created_at(user_keys, with_relay_tag, Timestamp::now())
    }

    fn vanish_event_created_at(
        user_keys: &Keys,
        with_relay_tag: bool,
        created_at: Timestamp,
    ) -> Event {
        let relay = if with_relay_tag {
            Some("ALL_RELAYS")
        } else {
            None
        };
        vanish_event_targeting(user_keys, relay, created_at)
    }

    /// A vanish request whose `relay` tag names `relay` — `None` builds the
    /// tag-less shape a buggy or hostile relay could send.
    fn vanish_event_targeting(
        user_keys: &Keys,
        relay: Option<&str>,
        created_at: Timestamp,
    ) -> Event {
        let builder = EventBuilder::new(Kind::from(KIND_ACCOUNT_DELETE), "deleting my account");
        let builder = if let Some(relay) = relay {
            builder.tag(Tag::parse(["relay", relay]).expect("relay tag should parse"))
        } else {
            builder
        };
        builder
            .custom_created_at(created_at)
            .sign_with_keys(user_keys)
            .expect("test vanish request should sign")
    }

    /// Deterministic event id unique to one test account and label, so parallel
    /// tests never share a `dedup:` or `coalesce:` key.
    fn unique_event_id(label: &str) -> EventId {
        EventId::from_slice(blake3::hash(label.as_bytes()).as_bytes())
            .expect("32 bytes is a valid event id")
    }

    async fn key_exists(pool: &redis_store::RedisPool, key: &str) -> bool {
        let mut conn = pool.get().await.unwrap();
        let exists: i64 = redis::cmd("EXISTS")
            .arg(key)
            .query_async(&mut *conn)
            .await
            .unwrap();
        exists == 1
    }

    /// NIP-62 scopes a vanish to the relays its `relay` tags name, so one
    /// addressed only to some other relay must not wipe this service's push
    /// data: the handler turns it away before the gate, and the account's
    /// devices, and every durable trace of a deletion, stay untouched.
    #[tokio::test]
    async fn a_vanish_addressed_to_another_relay_purges_nothing() {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let user = Keys::generate();
        let user_hex = user.public_key().to_hex();
        let token = format!("foreign-vanish-token-{user_hex}");
        let settings = crate::config::Settings::new().unwrap();

        add_awake_test_token(&pool, &user.public_key(), &token)
            .await
            .unwrap();
        let state = test_app_state(
            settings,
            pool.clone(),
            FcmClient::new_with_impl(Box::new(MockFcmSender::new())),
        );

        let vanish = vanish_event_targeting(
            &user,
            Some("wss://some-other-relay.example"),
            Timestamp::now(),
        );
        route_event(
            &state,
            &vanish,
            EventContext::Live,
            CancellationToken::new(),
        )
        .await
        .unwrap();

        assert_eq!(
            redis_store::get_tokens_for_pubkey(&pool, &user.public_key())
                .await
                .unwrap(),
            vec![token.clone()],
            "a vanish scoped to another relay must not delete this service's devices"
        );
        assert!(
            !key_exists(
                &pool,
                &redis_store::account_purge_tombstone_key(&user.public_key())
            )
            .await,
            "no deletion record may be written for an out-of-scope vanish"
        );

        let mut conn = pool.get().await.unwrap();
        let _: redis::RedisResult<redis::Value> = redis::pipe()
            .del(format!("user_tokens:{user_hex}"))
            .hdel("token_to_pubkey", &token)
            .hdel("token_timezone_offsets", &token)
            .zrem("stale_tokens", &token)
            .query_async(&mut *conn)
            .await;
    }

    /// The other half of the NIP-62 scoping: a vanish naming this service's
    /// configured relay URL — the form a client scoping its deletion to
    /// Divine sends, as opposed to the global `ALL_RELAYS` marker — purges
    /// like the global form, trailing slash and all.
    #[tokio::test]
    async fn a_vanish_tagged_with_the_configured_relay_url_is_honored() {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let _gate_lock = crate::redis_store::PURGE_GATE_TEST_LOCK.lock().await;
        let user = Keys::generate();
        let user_hex = user.public_key().to_hex();
        let token = format!("scoped-vanish-token-{user_hex}");
        let mut settings = crate::config::Settings::new().unwrap();
        settings.nostr.relay_url = "wss://relay.example".to_string();

        add_awake_test_token(&pool, &user.public_key(), &token)
            .await
            .unwrap();
        let state = test_app_state(
            settings,
            pool.clone(),
            FcmClient::new_with_impl(Box::new(MockFcmSender::new())),
        );

        // The tag carries the same URL with a trailing slash: the one
        // spelling difference a client's tag and the service's config can
        // hold for the same relay.
        let vanish = vanish_event_targeting(&user, Some("wss://relay.example/"), Timestamp::now());
        route_event(
            &state,
            &vanish,
            EventContext::Live,
            CancellationToken::new(),
        )
        .await
        .unwrap();

        assert!(
            redis_store::get_tokens_for_pubkey(&pool, &user.public_key())
                .await
                .unwrap()
                .is_empty(),
            "a vanish naming this service's relay purges the account"
        );
        assert!(
            key_exists(
                &pool,
                &redis_store::account_purge_tombstone_key(&user.public_key())
            )
            .await,
            "the purge writes the deletion record"
        );

        let mut conn = pool.get().await.unwrap();
        let _: redis::RedisResult<redis::Value> = redis::pipe()
            .hdel("token_to_pubkey", &token)
            .hdel("token_timezone_offsets", &token)
            .zrem("stale_tokens", &token)
            .del(format!("user_tokens:{user_hex}"))
            .del(redis_store::account_purge_tombstone_key(&user.public_key()))
            .del(redis_store::account_purge_vanish_at_key(&user.public_key()))
            .del(format!("dedup:{}", vanish.id.to_hex()))
            .del("account_purge:rate")
            .query_async(&mut *conn)
            .await;
    }

    #[test]
    fn the_scoped_horizon_keeps_an_aged_vanish_addressed_to_this_service() {
        // Both forms NIP-62 addresses to this service hold their place
        // against the horizon: the global ALL_RELAYS marker, and this
        // service's configured relay URL — the tag here carries the URL with
        // a trailing slash, the one spelling difference a client's tag and
        // the config can hold for the same relay.
        let user = Keys::generate();
        let aged = Timestamp::now() - 20 * 24 * 60 * 60;
        for relay in ["ALL_RELAYS", "wss://relay.example/"] {
            let vanish = vanish_event_targeting(&user, Some(relay), aged);

            assert!(is_event_too_old(&vanish), "the event really is aged out");
            assert!(
                !is_beyond_replay_horizon_scoped(&vanish, "wss://relay.example"),
                "an aged vanish addressed here is exempt from the horizon"
            );
        }
    }

    #[test]
    fn the_scoped_horizon_drops_an_aged_vanish_addressed_to_another_relay() {
        // NIP-62 scopes a vanish to the relays its tags name: one tagged
        // only for another relay is not this service's to honor, so it ages
        // out like any other event instead of being routed just to be
        // ignored.
        let user = Keys::generate();
        let aged = Timestamp::now() - 20 * 24 * 60 * 60;
        let foreign = vanish_event_targeting(&user, Some("wss://elsewhere.example"), aged);

        assert!(is_beyond_replay_horizon_scoped(
            &foreign,
            "wss://relay.example"
        ));
    }

    #[test]
    fn the_scoped_horizon_drops_an_aged_kind_62_without_a_relay_tag() {
        let user = Keys::generate();
        let aged = Timestamp::now() - 20 * 24 * 60 * 60;
        let tagless = vanish_event_targeting(&user, None, aged);

        assert!(is_beyond_replay_horizon_scoped(
            &tagless,
            "wss://relay.example"
        ));
    }

    #[test]
    fn the_unscoped_horizon_form_keeps_every_relay_tagged_vanish() {
        // The one-argument form is the base-compatible surface the overlaid
        // `tests/` files compile against, and it keeps the base semantics:
        // every `relay`-tagged kind 62 is exempt, whatever relay the tag
        // names, and the handler loop never consults it — the scoped form
        // above is what production runs. Pin that here, next to the
        // definition, so the two forms cannot silently drift apart.
        let user = Keys::generate();
        let aged = Timestamp::now() - 20 * 24 * 60 * 60;

        for relay in [
            "ALL_RELAYS",
            "wss://relay.example",
            "wss://elsewhere.example",
        ] {
            let vanish = vanish_event_targeting(&user, Some(relay), aged);
            assert!(
                !is_beyond_replay_horizon(&vanish),
                "the compat form exempts every relay-tagged vanish"
            );
        }

        let tagless = vanish_event_targeting(&user, None, aged);
        assert!(is_beyond_replay_horizon(&tagless));
    }

    #[tokio::test]
    async fn a_vanish_request_purges_every_account_scoped_key() {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        // The vanish gate's hourly budgets are shared state across the test
        // binary; the purge round-trip tests that assert on them hold the
        // same lock.
        let _gate_lock = crate::redis_store::PURGE_GATE_TEST_LOCK.lock().await;
        let user = Keys::generate();
        let creator = Keys::generate();
        let series_peer = Keys::generate();
        let user_hex = user.public_key().to_hex();
        let token = format!("vanish-token-{}", user_hex);
        let session_id = uuid::Uuid::new_v4();
        let settings = crate::config::Settings::new().unwrap();

        add_awake_test_token(&pool, &user.public_key(), &token)
            .await
            .unwrap();
        preferences::set_user_preferences_with_campaign_consent(
            &pool,
            &user_hex,
            &UserPreferences {
                kinds: vec![7],
                ..Default::default()
            },
            true,
        )
        .await
        .unwrap();
        // Reserve before recording activity: a foreground presence makes the
        // reservation script refuse instead of writing the budget keys.
        crate::notification_delivery::reserve_budget(
            &pool,
            &user.public_key(),
            "vanish-identity",
            &settings.service.delivery,
        )
        .await
        .unwrap();
        crate::notification_delivery::reserve_budget_for_class(
            &pool,
            &user.public_key(),
            "vanish-dm-identity",
            &settings.service.delivery,
            None,
            crate::notification_delivery::DeliveryClass::DirectMessage,
        )
        .await
        .unwrap();
        crate::activity::record_activity(
            &pool,
            &user.public_key(),
            &crate::activity::ActivityUpdate {
                session_id,
                sequence: 1,
                visit: 1,
                state: crate::activity::ActivityState::Foreground,
            },
        )
        .await
        .unwrap();
        // The user's bells, creator and series alike, applied through the
        // real list path rather than seeded raw.
        redis_store::replace_notify_list(
            &pool,
            &user.public_key(),
            &[creator.public_key()],
            std::slice::from_ref(&test_series(&creator, "d-story")),
            Timestamp::now().as_secs(),
            &unique_event_id(&format!("vanish-subs-{user_hex}")),
        )
        .await
        .unwrap();

        // State whose production writers need a full trigger event is seeded
        // directly; the purge only deletes, so who wrote it does not matter.
        let group_id = format!("activity:{user_hex}:1:1");
        let disposition_id = unique_event_id(&format!("vanish-disp-{user_hex}"));
        let recipient_claim = unique_event_id(&format!("vanish-claim-{user_hex}"));
        let control_claim = unique_event_id(&format!("vanish-control-{user_hex}"));
        let fence_key = format!(
            "device_registration_order:{}",
            blake3::hash(token.as_bytes()).to_hex()
        );
        let mut conn = pool.get().await.unwrap();
        redis::pipe()
            .atomic()
            .set(format!("coalesce:emitted:{user_hex}"), "1")
            .set(format!("coalesce:throttle:{user_hex}"), "1")
            .hset(format!("coalesce:g:{group_id}"), "pending", 1)
            .set(format!("coalesce:hll:{group_id}"), "unused")
            .zadd("coalesce:due", &group_id, 1)
            .set(
                format!("coalesce:disp:{}:{user_hex}", disposition_id.to_hex()),
                "b:1",
            )
            .set(
                format!("dedup:{}:{user_hex}", recipient_claim.to_hex()),
                "claimed",
            )
            .set(format!("dedup:{}", control_claim.to_hex()), "1")
            .sadd(
                format!(
                    "notify_series_watchers:30005:{}:d-story",
                    creator.public_key().to_hex()
                ),
                series_peer.public_key().to_hex(),
            )
            .sadd(
                format!("notify_series_watchers:30005:{user_hex}:d-own"),
                series_peer.public_key().to_hex(),
            )
            .query_async::<()>(&mut *conn)
            .await
            .unwrap();
        let _: () = redis::cmd("SET")
            .arg(&fence_key)
            .arg(r#"{"operation":"register","owner":"owned","at":"1","id":"aa"}"#)
            .arg("EX")
            .arg(3600)
            .query_async(&mut *conn)
            .await
            .unwrap();
        drop(conn);

        let state = test_app_state(
            settings,
            pool.clone(),
            FcmClient::new_with_impl(Box::new(MockFcmSender::new())),
        );
        // Routed like a live relay event and without a p tag: a vanish request
        // is relay-addressed, so the control-event p-tag gate must not apply.
        let event = vanish_event(&user, true);
        route_event(&state, &event, EventContext::Live, CancellationToken::new())
            .await
            .unwrap();

        assert!(
            redis_store::get_tokens_for_pubkey(&pool, &user.public_key())
                .await
                .unwrap()
                .is_empty(),
            "the purge removes every registered token"
        );
        let mut conn = pool.get().await.unwrap();
        let token_owner: Option<String> = redis::cmd("HGET")
            .arg("token_to_pubkey")
            .arg(&token)
            .query_async(&mut *conn)
            .await
            .unwrap();
        assert!(token_owner.is_none(), "shared token mapping is torn down");
        drop(conn);

        for key in [
            format!("user_preferences:{user_hex}"),
            format!("user_preference_version:{user_hex}"),
            format!("campaign_consent:{user_hex}"),
            format!("delivery_budget:{user_hex}"),
            format!("delivery_generations:{user_hex}"),
            format!("delivery_dm_budget:{user_hex}"),
            format!("delivery_dm_generations:{user_hex}"),
            format!("notification_activity:{user_hex}"),
            format!("notification_active:{user_hex}"),
            format!("notification_activity_sessions:{user_hex}"),
            format!("notification_activity_session:{user_hex}:{session_id}"),
            format!("notify_subs:{user_hex}"),
            format!("notify_subs_ts:{user_hex}"),
            format!("notify_series_subs:{user_hex}"),
            format!("notify_series_watchers:30005:{user_hex}:d-own"),
            redis_store::build_notify_rate_key(&user.public_key(), &creator.public_key()),
            format!("coalesce:emitted:{user_hex}"),
            format!("coalesce:throttle:{user_hex}"),
            format!("coalesce:g:{group_id}"),
            format!("coalesce:hll:{group_id}"),
            format!("coalesce:disp:{}:{user_hex}", disposition_id.to_hex()),
            format!("dedup:{}:{user_hex}", recipient_claim.to_hex()),
        ] {
            assert!(!key_exists(&pool, &key).await, "{key} should be purged");
        }

        let mut conn = pool.get().await.unwrap();
        let due_member: Option<String> = redis::cmd("ZSCORE")
            .arg("coalesce:due")
            .arg(&group_id)
            .query_async(&mut *conn)
            .await
            .unwrap();
        let watcher_member: i64 = redis::cmd("SISMEMBER")
            .arg(format!("notify_watchers:{}", creator.public_key().to_hex()))
            .arg(&user_hex)
            .query_async(&mut *conn)
            .await
            .unwrap();
        drop(conn);
        assert!(due_member.is_none(), "the due queue loses the purged group");
        assert_eq!(watcher_member, 0, "the reverse index loses the account");

        let mut conn = pool.get().await.unwrap();
        let (series_member, series_peer_member): (i64, i64) = redis::pipe()
            .atomic()
            .sismember(
                format!(
                    "notify_series_watchers:30005:{}:d-story",
                    creator.public_key().to_hex()
                ),
                &user_hex,
            )
            .sismember(
                format!(
                    "notify_series_watchers:30005:{}:d-story",
                    creator.public_key().to_hex()
                ),
                series_peer.public_key().to_hex(),
            )
            .query_async(&mut *conn)
            .await
            .unwrap();
        drop(conn);
        assert_eq!(
            series_member, 0,
            "the reverse index loses the account's series bell"
        );
        assert_eq!(
            series_peer_member, 1,
            "another subscriber's series bell survives the purge"
        );

        // Deliberately kept: replay suppression for the events themselves, the
        // device fence, and the vanish's own processing claim.
        assert!(
            key_exists(&pool, &format!("dedup:{}", control_claim.to_hex())).await,
            "the event-scoped processing claim survives the purge"
        );
        assert!(
            key_exists(&pool, &fence_key).await,
            "the device fence survives the purge and expires on its own"
        );
        assert!(
            key_exists(&pool, &format!("dedup:{}", event.id.to_hex())).await,
            "a completed purge keeps its claim so a replay cannot re-purge"
        );

        // The surviving series peer's membership is another account's state,
        // so take the set with us and leave nothing behind for the next run.
        let mut conn = pool.get().await.unwrap();
        let _: redis::RedisResult<i64> = redis::cmd("DEL")
            .arg(format!(
                "notify_series_watchers:30005:{}:d-story",
                creator.public_key().to_hex()
            ))
            .query_async(&mut *conn)
            .await;
        drop(conn);
    }

    /// A vanish stamped into the allowed future skew, end to end through
    /// the live routing: such a vanish is never subsumed by the deletion
    /// record (its stamp sits above the record forever), so its completion
    /// claim is sized to the deletion fetch window plus the future skew —
    /// outlasting every fetch that can still offer the event. The hourly
    /// refetch of the completed vanish is therefore a no-op: no second
    /// admission bills budget, no second purge runs, and a restore
    /// registered after the record survives it.
    #[tokio::test]
    async fn a_refetched_future_dated_vanish_is_a_noop_after_completion() {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let _gate_lock = crate::redis_store::PURGE_GATE_TEST_LOCK.lock().await;
        let user = Keys::generate();
        let user_hex = user.public_key().to_hex();
        let settings = crate::config::Settings::new().unwrap();
        let window_secs = settings.service.account_deletion_window_secs();

        // A pre-deletion device, un-fenced, so the first purge has state to
        // remove and the probe bills the real-deletion budget.
        let pre_token = format!("skew-pre-vanish-{user_hex}");
        let mut conn = pool.get().await.unwrap();
        redis::pipe()
            .atomic()
            .sadd(format!("user_tokens:{user_hex}"), &pre_token)
            .hset("token_to_pubkey", &pre_token, &user_hex)
            .query_async::<()>(&mut *conn)
            .await
            .unwrap();
        drop(conn);

        let state = test_app_state(
            settings,
            pool.clone(),
            FcmClient::new_with_impl(Box::new(MockFcmSender::new())),
        );

        // The vanish is stamped inside the allowed future skew.
        let now = Timestamp::now().as_secs();
        let vanish = vanish_event_created_at(&user, true, Timestamp::from(now + 200));
        route_event(
            &state,
            &vanish,
            EventContext::Live,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert!(
            redis_store::get_tokens_for_pubkey(&pool, &user.public_key())
                .await
                .unwrap()
                .is_empty(),
            "the first purge removes the pre-deletion device"
        );

        // The completion claim outlasts the deletion fetch window: that is
        // what keeps the hourly refetch from re-admitting the completed
        // event while it can still arrive.
        let mut conn = pool.get().await.unwrap();
        let claim_ttl: i64 = redis::cmd("TTL")
            .arg(format!("dedup:{}", vanish.id.to_hex()))
            .query_async(&mut *conn)
            .await
            .unwrap();
        let real_budget: Option<i64> = redis::cmd("GET")
            .arg("account_purge:rate")
            .query_async(&mut *conn)
            .await
            .unwrap();
        drop(conn);
        assert!(
            claim_ttl as u64 >= window_secs,
            "the vanish claim must outlast the fetch window ({window_secs}s), got {claim_ttl}s"
        );
        let real_budget = real_budget.unwrap_or(0);

        // The restore: registered inside the event's skew band, after the
        // record — the device script admits it as a live signer's write.
        // Only a re-admitted purge could delete it.
        let token = format!("skew-restore-{user_hex}");
        let registration = EventBuilder::new(Kind::from(KIND_REGISTRATION), "")
            .custom_created_at(Timestamp::from(now + 150))
            .sign_with_keys(&user)
            .unwrap();
        let payload: crate::crypto::TokenPayload =
            serde_json::from_value(serde_json::json!({ "token": token })).unwrap();
        assert_eq!(
            redis_store::apply_device_registration(&pool, &registration, &payload, None, 0)
                .await
                .unwrap(),
            redis_store::DeviceControlOutcome::Applied {
                previous_owner: None
            },
            "a registration published after the record applies"
        );

        // The hourly refetch offers the same event again, claim standing —
        // exactly what the listener does until the event ages out of the
        // fetch window.
        route_event(
            &state,
            &vanish,
            EventContext::Live,
            CancellationToken::new(),
        )
        .await
        .unwrap();

        let tokens = redis_store::get_tokens_for_pubkey(&pool, &user.public_key())
            .await
            .unwrap();
        assert_eq!(
            tokens,
            vec![token.clone()],
            "the restore survives the refetch because no second purge can run"
        );
        let mut conn = pool.get().await.unwrap();
        let budget_after: Option<i64> = redis::cmd("GET")
            .arg("account_purge:rate")
            .query_async(&mut *conn)
            .await
            .unwrap();
        drop(conn);
        assert_eq!(
            budget_after,
            Some(real_budget),
            "the suppressed refetch admits nothing and bills no budget"
        );
        assert!(
            key_exists(&pool, &format!("dedup:{}", vanish.id.to_hex())).await,
            "the completed vanish's claim still stands"
        );

        // Leave nothing behind: the shared budget counters, the recorded
        // instants, and the restore's own device state.
        let mut conn = pool.get().await.unwrap();
        let _: redis::RedisResult<redis::Value> = redis::pipe()
            .atomic()
            .hdel("token_to_pubkey", &token)
            .zrem("stale_tokens", &token)
            .del(format!("user_tokens:{user_hex}"))
            .del(format!(
                "device_registration_order:{}",
                blake3::hash(token.as_bytes()).to_hex()
            ))
            .del(redis_store::account_purge_tombstone_key(&user.public_key()))
            .del(redis_store::account_purge_vanish_at_key(&user.public_key()))
            .del("account_purge:rate")
            .query_async(&mut *conn)
            .await;
    }

    /// A deferral must be visible. A budget-denied vanish stays unclaimed
    /// — the hourly refetch, a reconnect, or a restart is what retries it —
    /// so without the warn and the `push_account_purges_deferred_total`
    /// counter a deletion deferred through every retry would leave no
    /// trace anywhere. This drives the deferral through the live routing
    /// and pins the handler's own counter call, which the store-level gate
    /// tests cannot see.
    #[tokio::test]
    async fn a_budget_denied_vanish_increments_the_deferral_counter() {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let _gate_lock = crate::redis_store::PURGE_GATE_TEST_LOCK.lock().await;
        let user = Keys::generate();

        // A zero hourly budget denies the very first vanish. A denial is
        // O(1) gate work: it consumes no budget, writes no claim, and —
        // the account here is probe-empty — no durable record either, so
        // this test moves none of the shared counters the lock serializes.
        let mut state = test_app_state(
            crate::config::Settings::new().unwrap(),
            pool.clone(),
            FcmClient::new_with_impl(Box::new(MockFcmSender::new())),
        );
        state.settings.service.account_purge_max_per_hour = 0;

        let vanish = vanish_event_created_at(&user, true, Timestamp::now());
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        {
            let _local = metrics::set_default_local_recorder(&recorder);
            route_event(
                &state,
                &vanish,
                EventContext::Live,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        }
        handle.run_upkeep();
        let rendered = handle.render();
        assert!(
            rendered.contains("push_account_purges_deferred_total 1"),
            "a denied vanish must count its deferral\n{rendered}"
        );
        assert!(
            !rendered.contains("push_account_purges_total"),
            "a denied vanish runs no purge"
        );
        assert!(
            !key_exists(&pool, &format!("dedup:{}", vanish.id.to_hex())).await,
            "a denied vanish stays unclaimed for the next fetch"
        );
    }

    /// The replay scenario end to end, through the live routing: the account's
    /// own list built its series bells, the vanish purged them, and the
    /// relay's replay — of the deleted account's own list, and of a
    /// follower's list naming the deleted account's series — rebuilds
    /// nothing.
    #[tokio::test]
    async fn a_replayed_pre_deletion_notify_list_cannot_rebuild_series_bells() {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        // The routed vanish runs the gate, so the shared budget counters move;
        // every test that touches them holds the same lock.
        let _gate_lock = crate::redis_store::PURGE_GATE_TEST_LOCK.lock().await;
        let user = Keys::generate();
        let creator = Keys::generate();
        let fan = Keys::generate();
        let user_hex = user.public_key().to_hex();
        let fan_hex = fan.public_key().to_hex();
        let creator_hex = creator.public_key().to_hex();
        let settings = crate::config::Settings::new().unwrap();
        let list_at = Timestamp::from(Timestamp::now().as_secs() - 600);
        let creator_coordinate = format!("30005:{creator_hex}:d-story");
        let user_coordinate = format!("30005:{user_hex}:d-own");

        let state = test_app_state(
            settings,
            pool.clone(),
            FcmClient::new_with_impl(Box::new(MockFcmSender::new())),
        );

        // The user belled one of the creator's series; a fan belled one of
        // the user's. Both lists go through the real handler path.
        let user_list = notify_list_event_with_series_at(
            &user,
            &[creator.public_key()],
            std::slice::from_ref(&creator_coordinate),
            list_at,
        );
        route_event(
            &state,
            &user_list,
            EventContext::Live,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let fan_list = notify_list_event_with_series_at(
            &fan,
            &[],
            std::slice::from_ref(&user_coordinate),
            list_at,
        );
        route_event(
            &state,
            &fan_list,
            EventContext::Live,
            CancellationToken::new(),
        )
        .await
        .unwrap();

        {
            let mut conn = pool.get().await.unwrap();
            let (user_forward, user_in_creators, fan_in_users): (i64, i64, i64) = redis::pipe()
                .atomic()
                .sismember(
                    format!("notify_series_subs:{user_hex}"),
                    &creator_coordinate,
                )
                .sismember(
                    format!("notify_series_watchers:{creator_coordinate}"),
                    &user_hex,
                )
                .sismember(
                    format!("notify_series_watchers:{user_coordinate}"),
                    &fan_hex,
                )
                .query_async(&mut *conn)
                .await
                .unwrap();
            drop(conn);
            assert_eq!(user_forward, 1, "the apply indexed the user's series bell");
            assert_eq!(
                user_in_creators, 1,
                "the apply indexed the reverse membership"
            );
            assert_eq!(
                fan_in_users, 1,
                "the apply indexed the fan's bell of the user's series"
            );
        }

        let vanish = vanish_event(&user, true);
        route_event(
            &state,
            &vanish,
            EventContext::Live,
            CancellationToken::new(),
        )
        .await
        .unwrap();

        for key in [
            format!("notify_series_subs:{user_hex}"),
            format!("notify_series_watchers:{creator_coordinate}"),
            format!("notify_series_watchers:{user_coordinate}"),
        ] {
            assert!(!key_exists(&pool, &key).await, "{key} should be purged");
        }

        // The relays replay both pre-deletion lists. The user's own list is
        // dropped whole by the user's deletion record; the fan's list is
        // stripped of the coordinate naming the deleted user's series, which
        // also drops it from the fan's forward set.
        route_event(
            &state,
            &user_list,
            EventContext::Live,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        route_event(
            &state,
            &fan_list,
            EventContext::Live,
            CancellationToken::new(),
        )
        .await
        .unwrap();

        for key in [
            format!("notify_series_subs:{user_hex}"),
            format!("notify_series_watchers:{creator_coordinate}"),
            format!("notify_series_watchers:{user_coordinate}"),
        ] {
            assert!(
                !key_exists(&pool, &key).await,
                "{key} must not be rebuilt by the replayed pre-deletion lists"
            );
        }
        {
            let mut conn = pool.get().await.unwrap();
            let fan_forwards_dead_series: i64 = redis::cmd("SISMEMBER")
                .arg(format!("notify_series_subs:{fan_hex}"))
                .arg(&user_coordinate)
                .query_async(&mut *conn)
                .await
                .unwrap();
            drop(conn);
            assert_eq!(
                fan_forwards_dead_series, 0,
                "the strip drops the dead creator's coordinate from the fan's forward set"
            );
        }

        // Leave Redis as we found it.
        let mut conn = pool.get().await.unwrap();
        let _: redis::RedisResult<i64> = redis::pipe()
            .atomic()
            .del(format!("notify_subs:{fan_hex}"))
            .del(format!("notify_subs_ts:{fan_hex}"))
            .del(format!("notify_series_subs:{fan_hex}"))
            .del(redis_store::account_purge_tombstone_key(&user.public_key()))
            .del(redis_store::account_purge_vanish_at_key(&user.public_key()))
            .del(format!("dedup:{}", vanish.id.to_hex()))
            .del("account_purge:rate")
            .del("account_purge:sweep_rate")
            .query_async(&mut *conn)
            .await;
        drop(conn);
    }

    #[tokio::test]
    async fn a_kind_62_event_without_a_relay_tag_is_not_a_vanish_request() {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let user = Keys::generate();
        let user_hex = user.public_key().to_hex();
        let token = format!("vanish-untagged-{}", user_hex);
        let expected_preferences = UserPreferences {
            kinds: vec![7],
            ..Default::default()
        };

        add_awake_test_token(&pool, &user.public_key(), &token)
            .await
            .unwrap();
        preferences::set_user_preferences(&pool, &user_hex, &expected_preferences)
            .await
            .unwrap();

        let state = test_app_state(
            crate::config::Settings::new().unwrap(),
            pool.clone(),
            FcmClient::new_with_impl(Box::new(MockFcmSender::new())),
        );
        let event = vanish_event(&user, false);
        route_event(&state, &event, EventContext::Live, CancellationToken::new())
            .await
            .unwrap();

        assert_eq!(
            redis_store::get_tokens_for_pubkey(&pool, &user.public_key())
                .await
                .unwrap(),
            vec![token.clone()],
            "a kind 62 without a relay tag purges nothing"
        );
        assert_eq!(
            preferences::get_user_preferences(
                &pool,
                &user_hex,
                &crate::config::DefaultPreferences { kinds: vec![1, 7] }
            )
            .await
            .unwrap(),
            expected_preferences,
            "preferences survive a malformed vanish request"
        );

        redis_store::remove_token(&pool, &user.public_key(), &token)
            .await
            .unwrap();
        preferences::delete_user_preferences(&pool, &user_hex)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_replayed_vanish_request_leaves_reregistered_data_alone() {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let _gate_lock = crate::redis_store::PURGE_GATE_TEST_LOCK.lock().await;
        let user = Keys::generate();
        let user_hex = user.public_key().to_hex();
        let token = format!("vanish-replay-{}", user_hex);
        let expected_preferences = UserPreferences {
            kinds: vec![16],
            ..Default::default()
        };

        add_awake_test_token(&pool, &user.public_key(), &token)
            .await
            .unwrap();

        let state = test_app_state(
            crate::config::Settings::new().unwrap(),
            pool.clone(),
            FcmClient::new_with_impl(Box::new(MockFcmSender::new())),
        );
        let event = vanish_event(&user, true);
        route_event(&state, &event, EventContext::Live, CancellationToken::new())
            .await
            .unwrap();
        assert!(
            redis_store::get_tokens_for_pubkey(&pool, &user.public_key())
                .await
                .unwrap()
                .is_empty(),
            "the first vanish purges the account"
        );

        // The same key signing up again is a fresh act by the owner: its data
        // must survive every replay of the older vanish within the claim's
        // lifetime.
        add_awake_test_token(&pool, &user.public_key(), &token)
            .await
            .unwrap();
        preferences::set_user_preferences(&pool, &user_hex, &expected_preferences)
            .await
            .unwrap();
        route_event(&state, &event, EventContext::Live, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(
            redis_store::get_tokens_for_pubkey(&pool, &user.public_key())
                .await
                .unwrap(),
            vec![token.clone()],
            "a claimed vanish must not purge a re-registered account"
        );
        assert_eq!(
            preferences::get_user_preferences(
                &pool,
                &user_hex,
                &crate::config::DefaultPreferences { kinds: vec![1, 7] }
            )
            .await
            .unwrap(),
            expected_preferences,
        );

        redis_store::remove_token(&pool, &user.public_key(), &token)
            .await
            .unwrap();
        preferences::delete_user_preferences(&pool, &user_hex)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_distinct_stale_vanish_leaves_reregistered_data_alone() {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let _gate_lock = crate::redis_store::PURGE_GATE_TEST_LOCK.lock().await;
        let user = Keys::generate();
        let service = Keys::generate();
        let user_hex = user.public_key().to_hex();
        let token = format!("vanish-stale-{}", user_hex);
        let expected_preferences = UserPreferences {
            kinds: vec![16],
            ..Default::default()
        };

        add_awake_test_token(&pool, &user.public_key(), &token)
            .await
            .unwrap();

        let mut state = test_app_state(
            crate::config::Settings::new().unwrap(),
            pool.clone(),
            FcmClient::new_with_impl(Box::new(MockFcmSender::new())),
        );
        state.crypto_service = Some(CryptoService::new(service.clone()));
        let now = Timestamp::now().as_secs();
        let first = vanish_event_created_at(&user, true, Timestamp::from(now - 200));
        route_event(&state, &first, EventContext::Live, CancellationToken::new())
            .await
            .unwrap();
        assert!(
            redis_store::get_tokens_for_pubkey(&pool, &user.public_key())
                .await
                .unwrap()
                .is_empty(),
            "the first vanish purges the account"
        );

        // The same key signing up again — through the real registration
        // path, so the test fails if a restore ever retires the deletion
        // record — then a *different* vanish event published before the
        // re-registration but fetched only now: no dedup claim names it, so
        // only the never-cleared deletion record can tell it apart from a
        // real second deletion.
        let restored_at = Timestamp::now().as_secs() + 5;
        let re_registration = encrypted_registration_event_at(
            &user,
            &service,
            serde_json::json!({
                "token": token,
                "timezoneOffsetMinutes": awake_test_offset(),
            }),
            Timestamp::from(restored_at),
        );
        route_event(
            &state,
            &re_registration,
            EventContext::Live,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(
            redis_store::get_tokens_for_pubkey(&pool, &user.public_key())
                .await
                .unwrap(),
            vec![token.clone()],
            "a registration published after the deletion restores the account"
        );
        preferences::set_user_preferences(&pool, &user_hex, &expected_preferences)
            .await
            .unwrap();
        let stale = vanish_event_created_at(&user, true, Timestamp::from(now - 100));
        assert_ne!(
            stale.id, first.id,
            "the regression needs a distinct event id"
        );
        route_event(&state, &stale, EventContext::Live, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(
            redis_store::get_tokens_for_pubkey(&pool, &user.public_key())
                .await
                .unwrap(),
            vec![token.clone()],
            "a vanish older than the recorded deletion must not purge a re-registered account"
        );
        assert_eq!(
            preferences::get_user_preferences(
                &pool,
                &user_hex,
                &crate::config::DefaultPreferences { kinds: vec![1, 7] }
            )
            .await
            .unwrap(),
            expected_preferences,
        );

        // A genuinely newer vanish is a real second deletion and must purge.
        let second = vanish_event_created_at(&user, true, Timestamp::from(now + 100));
        route_event(
            &state,
            &second,
            EventContext::Live,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert!(
            redis_store::get_tokens_for_pubkey(&pool, &user.public_key())
                .await
                .unwrap()
                .is_empty(),
            "a vanish newer than the recorded deletion purges the re-registered account"
        );
        assert!(
            !key_exists(&pool, &format!("user_preferences:{user_hex}")).await,
            "the second purge removes the re-registered preferences"
        );

        redis_store::remove_token(&pool, &user.public_key(), &token)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn replayed_bell_lists_cannot_rebuild_a_deleted_account() {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let user = Keys::generate();
        let user_hex = user.public_key().to_hex();
        let creator = Keys::generate();
        let other = Keys::generate();
        let now = Timestamp::now().as_secs();

        // The durable deletion record a completed purge leaves behind.
        let mut conn = pool.get().await.unwrap();
        let _: String = redis::cmd("SET")
            .arg(redis_store::account_purge_tombstone_key(&user.public_key()))
            .arg(now)
            .query_async(&mut *conn)
            .await
            .unwrap();
        drop(conn);

        let state = test_app_state(
            crate::config::Settings::new().unwrap(),
            pool.clone(),
            FcmClient::new_with_impl(Box::new(MockFcmSender::new())),
        );

        // The deleted account's own pre-deletion list: exactly what the
        // startup replay refetches from relay history.
        let own_list =
            notify_list_event_at(&user, &[creator.public_key()], Timestamp::from(now - 100));
        route_event(
            &state,
            &own_list,
            EventContext::Live,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert!(
            !key_exists(&pool, &format!("notify_subs:{user_hex}")).await,
            "a list published before the deletion must not rebuild the deleted account's bells"
        );

        // Another user's list naming the deleted account as a creator: the
        // creator filter keeps the account out of every watchers set.
        let naming_list =
            notify_list_event_at(&other, &[user.public_key()], Timestamp::from(now - 50));
        route_event(
            &state,
            &naming_list,
            EventContext::Live,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert!(
            !key_exists(&pool, &format!("notify_watchers:{user_hex}")).await,
            "no replay may recreate the deleted account's own watcher set"
        );
        let mut conn = pool.get().await.unwrap();
        let names_deleted_creator: i64 = redis::cmd("SISMEMBER")
            .arg(format!("notify_subs:{}", other.public_key().to_hex()))
            .arg(&user_hex)
            .query_async(&mut *conn)
            .await
            .unwrap();
        drop(conn);
        assert_eq!(
            names_deleted_creator, 0,
            "a deleted creator is dropped from the forward set, so a later list re-adds it as a normal addition once it returns"
        );

        // A list published after the recorded deletion can only come from the
        // signer being alive again: it applies, and the deletion record
        // deliberately stays so the account's replayed history stays dropped.
        let restored_list =
            notify_list_event_at(&user, &[creator.public_key()], Timestamp::from(now + 100));
        route_event(
            &state,
            &restored_list,
            EventContext::Live,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert!(
            key_exists(&pool, &format!("notify_subs:{user_hex}")).await,
            "a post-deletion list restores the account's bells"
        );
        assert!(
            key_exists(
                &pool,
                &redis_store::account_purge_tombstone_key(&user.public_key())
            )
            .await,
            "the deletion record stays after a restore, guarding the account's replayed history"
        );

        redis_store::remove_notify_subscriptions(&pool, &user.public_key(), u64::MAX)
            .await
            .unwrap();
        redis_store::remove_notify_subscriptions(&pool, &other.public_key(), u64::MAX)
            .await
            .unwrap();
    }

    /// A delayed or replayed control event published *before* the deletion but
    /// processed *after* the purge must not rebuild the account: the purge
    /// removed the state, and the completed vanish's claim suppresses the
    /// only purge replay, so an ungated write would survive. The write gate
    /// drops everything published at or before the recorded completion time;
    /// a write published after it is a live signer's and restores.
    #[tokio::test]
    async fn delayed_control_events_cannot_rebuild_a_purged_account() {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let _gate_lock = crate::redis_store::PURGE_GATE_TEST_LOCK.lock().await;
        let user = Keys::generate();
        let service = Keys::generate();
        let user_hex = user.public_key().to_hex();
        let token = format!("delayed-control-{}", user_hex);
        let now = Timestamp::now().as_secs();

        let mut state = test_app_state(
            crate::config::Settings::new().unwrap(),
            pool.clone(),
            FcmClient::new_with_impl(Box::new(MockFcmSender::new())),
        );
        state.crypto_service = Some(CryptoService::new(service.clone()));

        // The account registers a device, then deletes the account.
        let registration = encrypted_registration_event_at(
            &user,
            &service,
            serde_json::json!({
                "token": token,
                "timezoneOffsetMinutes": awake_test_offset(),
            }),
            Timestamp::from(now - 400),
        );
        route_event(
            &state,
            &registration,
            EventContext::Live,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(
            redis_store::get_tokens_for_pubkey(&pool, &user.public_key())
                .await
                .unwrap(),
            vec![token.clone()]
        );

        let vanish = vanish_event_created_at(&user, true, Timestamp::from(now - 300));
        route_event(
            &state,
            &vanish,
            EventContext::Live,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert!(
            redis_store::get_tokens_for_pubkey(&pool, &user.public_key())
                .await
                .unwrap()
                .is_empty(),
            "the vanish purges the account"
        );

        // A registration published before the deletion, delivered late.
        let delayed_registration = encrypted_registration_event_at(
            &user,
            &service,
            serde_json::json!({
                "token": token,
                "timezoneOffsetMinutes": awake_test_offset(),
            }),
            Timestamp::from(now - 200),
        );
        route_event(
            &state,
            &delayed_registration,
            EventContext::Live,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert!(
            redis_store::get_tokens_for_pubkey(&pool, &user.public_key())
                .await
                .unwrap()
                .is_empty(),
            "a registration published before the deletion must not recreate the token"
        );

        // A preference snapshot published before the deletion, delivered
        // late.
        let delayed_preferences =
            preference_event_at(&user, &service, vec![7, 16], Timestamp::from(now - 200));
        route_event(
            &state,
            &delayed_preferences,
            EventContext::Live,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert!(
            !key_exists(&pool, &format!("user_preferences:{user_hex}")).await,
            "a preference update published before the deletion must not recreate preferences"
        );
        assert!(
            !key_exists(&pool, &format!("campaign_consent:{user_hex}")).await,
            "a delayed preference update must not recreate campaign consent"
        );

        // A registration published after the deletion can only be signed by
        // a live signer: it applies, restoring the account — and the
        // deletion record deliberately stays, so the account's replayed
        // pre-deletion history keeps being dropped.
        let re_registration = encrypted_registration_event_at(
            &user,
            &service,
            serde_json::json!({
                "token": token,
                "timezoneOffsetMinutes": awake_test_offset(),
            }),
            Timestamp::from(now + 50),
        );
        route_event(
            &state,
            &re_registration,
            EventContext::Live,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(
            redis_store::get_tokens_for_pubkey(&pool, &user.public_key())
                .await
                .unwrap(),
            vec![token.clone()],
            "a registration published after the deletion restores the account"
        );
        assert!(
            key_exists(
                &pool,
                &redis_store::account_purge_tombstone_key(&user.public_key())
            )
            .await,
            "the deletion record stays after a restore, guarding the account's replayed history"
        );

        redis_store::remove_token(&pool, &user.public_key(), &token)
            .await
            .unwrap();
    }

    /// A re-registration that carries no device token — a preference update,
    /// a Live Activity card, a bell list — still leaves the account with
    /// state worth purging, so a genuinely newer vanish must not be skipped
    /// as an empty repeat: the pre-admission probe may only short-circuit an
    /// account whose probed families are all empty.
    #[tokio::test]
    async fn a_second_deletion_after_a_non_token_restore_still_purges() {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let _gate_lock = crate::redis_store::PURGE_GATE_TEST_LOCK.lock().await;
        let user = Keys::generate();
        let service = Keys::generate();
        let user_hex = user.public_key().to_hex();

        let mut state = test_app_state(
            crate::config::Settings::new().unwrap(),
            pool.clone(),
            FcmClient::new_with_impl(Box::new(MockFcmSender::new())),
        );
        state.crypto_service = Some(CryptoService::new(service.clone()));
        let now = Timestamp::now().as_secs();

        let first = vanish_event_created_at(&user, true, Timestamp::from(now - 200));
        route_event(&state, &first, EventContext::Live, CancellationToken::new())
            .await
            .unwrap();

        // The account comes back without a device token: a post-deletion
        // preference snapshot applies and restores it.
        let restore = preference_event_at(&user, &service, vec![7, 16], Timestamp::from(now + 10));
        route_event(
            &state,
            &restore,
            EventContext::Live,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert!(
            key_exists(&pool, &format!("user_preferences:{user_hex}")).await,
            "a post-deletion preference update restores the account"
        );
        assert!(
            redis_store::get_tokens_for_pubkey(&pool, &user.public_key())
                .await
                .unwrap()
                .is_empty(),
            "the restored account holds no device tokens"
        );

        // A genuinely newer vanish must purge the restored state; the
        // empty-account probe alone may not treat the account as empty.
        let second = vanish_event_created_at(&user, true, Timestamp::from(now + 100));
        route_event(
            &state,
            &second,
            EventContext::Live,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert!(
            !key_exists(&pool, &format!("user_preferences:{user_hex}")).await,
            "a second deletion after a non-token restore must purge the restored state"
        );
        assert!(
            !key_exists(&pool, &format!("campaign_consent:{user_hex}")).await,
            "the second purge removes the restored consent state"
        );
    }

    /// A kind-62 dated into the allowed future skew must not leave the
    /// deletion record in the future: post-deletion writes published *now*
    /// are a live signer's restores and must apply, and a genuinely newer
    /// vanish published inside that window must not be subsumed. The record
    /// clamps the vanish's instant to the current Redis time.
    #[tokio::test]
    async fn a_future_dated_vanish_cannot_leave_the_deletion_record_in_the_future() {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let _gate_lock = crate::redis_store::PURGE_GATE_TEST_LOCK.lock().await;
        let user = Keys::generate();
        let token = format!("future-dated-{}", user.public_key().to_hex());

        add_awake_test_token(&pool, &user.public_key(), &token)
            .await
            .unwrap();

        let mut state = test_app_state(
            crate::config::Settings::new().unwrap(),
            pool.clone(),
            FcmClient::new_with_impl(Box::new(MockFcmSender::new())),
        );
        let service = Keys::generate();
        state.crypto_service = Some(CryptoService::new(service.clone()));
        let now = Timestamp::now().as_secs();

        // The vanish is dated two hundred seconds into the future — inside
        // the five-minute skew the handler allows. Taking the gate clamps
        // the record to the current Redis time instead of trusting the
        // stamp.
        let vanish = vanish_event_created_at(&user, true, Timestamp::from(now + 200));
        route_event(
            &state,
            &vanish,
            EventContext::Live,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert!(
            redis_store::get_tokens_for_pubkey(&pool, &user.public_key())
                .await
                .unwrap()
                .is_empty(),
            "the future-dated vanish purges"
        );

        let record_key = redis_store::account_purge_tombstone_key(&user.public_key());
        let mut conn = pool.get().await.expect("redis connection");
        let recorded: Option<u64> = redis::cmd("GET")
            .arg(&record_key)
            .query_async(&mut *conn)
            .await
            .expect("read the deletion record");
        drop(conn);
        let recorded = recorded.expect("the purge recorded the deletion");
        assert!(
            recorded <= now + 5,
            "the record must be clamped near the real time, not the vanish's future stamp: {recorded}"
        );

        // A live signer's restore published now postdates the clamped record
        // and must apply; an unclamped record would drop it until the clock
        // caught up with the vanished event's stamp.
        let re_registration = encrypted_registration_event_at(
            &user,
            &service,
            serde_json::json!({
                "token": token,
                "timezoneOffsetMinutes": awake_test_offset(),
            }),
            Timestamp::from(now + 10),
        );
        route_event(
            &state,
            &re_registration,
            EventContext::Live,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(
            redis_store::get_tokens_for_pubkey(&pool, &user.public_key())
                .await
                .unwrap(),
            vec![token.clone()],
            "a post-deletion registration published inside the vanished event's future window must apply"
        );

        // A genuinely newer vanish in that window — published after the
        // vanished event's real instant but before its future stamp — must
        // not be subsumed by the record.
        let second = vanish_event_created_at(&user, true, Timestamp::from(now + 50));
        route_event(
            &state,
            &second,
            EventContext::Live,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert!(
            redis_store::get_tokens_for_pubkey(&pool, &user.public_key())
                .await
                .unwrap()
                .is_empty(),
            "a newer vanish inside the first event's future window must still purge"
        );

        redis_store::remove_token(&pool, &user.public_key(), &token)
            .await
            .unwrap();
        let mut conn = pool.get().await.expect("redis connection");
        let _: redis::RedisResult<i64> = redis::cmd("DEL")
            .arg(record_key)
            .query_async(&mut *conn)
            .await;
    }

    /// A vanish fetched from history after the account re-registered purges
    /// only what predates the deletion: the purge compares each family's
    /// stored instant — the registration fence for tokens, the preference
    /// version, the bell list's stamp — with the vanish's publication
    /// instant, so the deletion being honored late cannot delete the newer
    /// restore.
    #[tokio::test]
    async fn a_historical_vanish_cannot_delete_a_newer_restore() {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let _gate_lock = crate::redis_store::PURGE_GATE_TEST_LOCK.lock().await;
        let user = Keys::generate();
        let user_hex = user.public_key().to_hex();
        let token = format!("late-vanish-{user_hex}");
        let service = Keys::generate();

        let mut state = test_app_state(
            crate::config::Settings::new().unwrap(),
            pool.clone(),
            FcmClient::new_with_impl(Box::new(MockFcmSender::new())),
        );
        state.crypto_service = Some(CryptoService::new(service.clone()));
        let now = Timestamp::now().as_secs();

        // The account re-registers while the deletion sits unfetched on a
        // relay — the vanish below was published before this registration,
        // but the service never saw it.
        let restore = encrypted_registration_event_at(
            &user,
            &service,
            serde_json::json!({
                "token": token,
                "timezoneOffsetMinutes": awake_test_offset(),
            }),
            Timestamp::from(now - 10),
        );
        route_event(
            &state,
            &restore,
            EventContext::Live,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(
            redis_store::get_tokens_for_pubkey(&pool, &user.public_key())
                .await
                .unwrap(),
            vec![token.clone()],
            "the restore registration applies before the deletion is ever seen"
        );

        // The vanish was published forty seconds before the restore but only
        // now arrives through the historical fetch. Its gate sees no record
        // and runs the purge — with the vanish's publication instant, so the
        // registration fence postdating it keeps the restore alive.
        let historical = vanish_event_created_at(&user, true, Timestamp::from(now - 50));
        route_event(
            &state,
            &historical,
            EventContext::Historical,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(
            redis_store::get_tokens_for_pubkey(&pool, &user.public_key())
                .await
                .unwrap(),
            vec![token.clone()],
            "a historical vanish must not delete a registration newer than the deletion"
        );

        // The record now stands for the historical deletion: its own replays
        // are subsumed, and pre-deletion writes arriving after it are
        // dropped by the write scripts.
        route_event(
            &state,
            &historical,
            EventContext::Historical,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(
            redis_store::get_tokens_for_pubkey(&pool, &user.public_key())
                .await
                .unwrap(),
            vec![token.clone()],
            "the historical vanish's replay stays suppressed"
        );
        let stale = encrypted_registration_event_at(
            &user,
            &service,
            serde_json::json!({
                "token": format!("stale-{user_hex}"),
                "timezoneOffsetMinutes": awake_test_offset(),
            }),
            Timestamp::from(now - 60),
        );
        route_event(&state, &stale, EventContext::Live, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(
            redis_store::get_tokens_for_pubkey(&pool, &user.public_key())
                .await
                .unwrap(),
            vec![token.clone()],
            "a pre-deletion registration arriving after the historical vanish is dropped"
        );

        // A genuine second deletion — newer than everything — still purges.
        let second = vanish_event_created_at(&user, true, Timestamp::from(now + 100));
        route_event(
            &state,
            &second,
            EventContext::Live,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert!(
            redis_store::get_tokens_for_pubkey(&pool, &user.public_key())
                .await
                .unwrap()
                .is_empty(),
            "a genuinely newer vanish still purges the restore"
        );

        let mut conn = pool.get().await.expect("redis connection");
        let _: redis::RedisResult<i64> = redis::pipe()
            .atomic()
            .del(redis_store::account_purge_tombstone_key(&user.public_key()))
            .del(format!("dedup:{}", historical.id.to_hex()))
            .del(format!("dedup:{}", second.id.to_hex()))
            .query_async(&mut *conn)
            .await;
    }

    /// When an account vanishes at `t1`, re-registers a token at `t2 > t1` and
    /// receives pushes (populating `dedup:*:{recipient}` and coalescing state),
    /// and the 30-day backfill later processes the `t1` vanish, the post-vanish
    /// token, `dedup:*:{recipient}` claims, and coalescing state must survive so
    /// replaying the content events sends 0 duplicate pushes.
    #[tokio::test]
    async fn a_late_vanish_backfill_preserves_dedup_and_coalescing_for_restored_account() {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let _gate_lock = crate::redis_store::PURGE_GATE_TEST_LOCK.lock().await;
        // The replayed video events below enqueue real fan-out pages into the
        // queue this lock serializes.
        let _fanout_guard = fanout_test_lock().lock().await;
        let user = Keys::generate();
        let author = Keys::generate();
        let service = Keys::generate();
        let user_hex = user.public_key().to_hex();
        let author_hex = author.public_key().to_hex();
        let token = format!("restore-dedup-{user_hex}");

        let mock_sender = MockFcmSender::new();
        let mut settings = crate::config::Settings::new().unwrap();
        settings.service.delivery.min_interval_secs = 0;
        settings.service.delivery.absence_cap = 100;
        settings.service.coalesce_immediate_limit = 0;

        let mut state = test_app_state(
            settings,
            pool.clone(),
            FcmClient::new_with_impl(Box::new(mock_sender.clone())),
        );
        state.crypto_service = Some(CryptoService::new(service.clone()));
        let now = Timestamp::now().as_secs();
        let t1_vanish = now - 120;
        let t2_restore = now - 60;
        let t3_content = now - 30;

        // 1. Account re-registers at t2 > t1 (before the service has seen the t1 vanish).
        let restore = encrypted_registration_event_at(
            &user,
            &service,
            serde_json::json!({
                "token": token,
                "timezoneOffsetMinutes": awake_test_offset(),
            }),
            Timestamp::from(t2_restore),
        );
        route_event(
            &state,
            &restore,
            EventContext::Live,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        choose_delivery(
            &pool,
            &user.public_key(),
            preferences::DeliveryMode::Summarized,
        )
        .await;

        // 2. Account receives a kind-34236 video mention (sent via FCM, writing
        //    per-recipient event and video-coordinate dedup claims) and a kind-7
        //    like (writing per-recipient dedup + coalescing disposition/group).
        let video_d_tag = format!("restore-vid-{user_hex}");
        let video = EventBuilder::new(Kind::from(KIND_VIDEO), "check this out")
            .tag(Tag::parse(["d", video_d_tag.as_str()]).unwrap())
            .tag(Tag::public_key(user.public_key()))
            .custom_created_at(Timestamp::from(t3_content))
            .sign_with_keys(&author)
            .unwrap();
        route_event(&state, &video, EventContext::Live, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(
            mock_sender.get_sent_messages().len(),
            1,
            "initial video mention push must be delivered"
        );

        let like = EventBuilder::new(Kind::Reaction, "+")
            .tag(Tag::parse(["e", &"e".repeat(64)]).unwrap())
            .tag(Tag::parse(["a", &format!("34236:{user_hex}:liked-vid")]).unwrap())
            .tag(Tag::public_key(user.public_key()))
            .tag(Tag::parse(["k", "34236"]).unwrap())
            .custom_created_at(Timestamp::from(t3_content))
            .sign_with_keys(&author)
            .unwrap();
        route_event(&state, &like, EventContext::Live, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(
            mock_sender.get_sent_messages().len(),
            2,
            "initial video mention and immediate like pushes must be delivered"
        );

        let video_event_claim = format!("dedup:{}:{user_hex}", video.id.to_hex());
        let video_coord_claim =
            format!("dedup:34236:mention:{author_hex}:{video_d_tag}:{user_hex}");
        let like_event_claim = format!("dedup:{}:{user_hex}", like.id.to_hex());
        let like_disp_key = format!("coalesce:disp:{}:{user_hex}", like.id.to_hex());
        assert!(key_exists(&pool, &video_event_claim).await);
        assert!(key_exists(&pool, &video_coord_claim).await);
        assert!(key_exists(&pool, &like_event_claim).await);
        assert!(key_exists(&pool, &like_disp_key).await);

        // 3. The 30-day backfill processes the historical t1 vanish.
        let historical_vanish = vanish_event_created_at(&user, true, Timestamp::from(t1_vanish));
        route_event(
            &state,
            &historical_vanish,
            EventContext::Historical,
            CancellationToken::new(),
        )
        .await
        .unwrap();

        // Post-vanish token, dedup claims, and coalescing state must all survive.
        assert_eq!(
            redis_store::get_tokens_for_pubkey(&pool, &user.public_key())
                .await
                .unwrap(),
            vec![token.clone()],
            "post-vanish token must survive historical vanish"
        );
        assert!(
            key_exists(&pool, &video_event_claim).await,
            "per-event recipient dedup claim must survive"
        );
        assert!(
            key_exists(&pool, &video_coord_claim).await,
            "video-coordinate dedup claim must survive"
        );
        assert!(
            key_exists(&pool, &like_event_claim).await,
            "like per-event recipient dedup claim must survive"
        );
        assert!(
            key_exists(&pool, &like_disp_key).await,
            "coalescing disposition must survive"
        );

        // 4. Replaying the video mention, a NIP-33 edit of the same d-tag, and
        //    the like must send 0 duplicate pushes.
        route_event(&state, &video, EventContext::Live, CancellationToken::new())
            .await
            .unwrap();
        let video_edit = EventBuilder::new(Kind::from(KIND_VIDEO), "edited caption")
            .tag(Tag::parse(["d", video_d_tag.as_str()]).unwrap())
            .tag(Tag::public_key(user.public_key()))
            .custom_created_at(Timestamp::from(now + 10))
            .sign_with_keys(&author)
            .unwrap();
        route_event(
            &state,
            &video_edit,
            EventContext::Live,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        route_event(&state, &like, EventContext::Live, CancellationToken::new())
            .await
            .unwrap();

        assert_eq!(
            mock_sender.get_sent_messages().len(),
            2,
            "replaying content or editing the same video d-tag must send 0 duplicate pushes"
        );

        // Cleanup.
        let _ = crate::account_purge::purge_account(&pool, &user.public_key(), u64::MAX).await;
        let _ = crate::account_purge::purge_account(&pool, &author.public_key(), u64::MAX).await;
        let mut conn = pool.get().await.expect("redis connection");
        let _: redis::RedisResult<i64> = redis::pipe()
            .atomic()
            .del(redis_store::account_purge_tombstone_key(&user.public_key()))
            .del(format!("dedup:{}", historical_vanish.id.to_hex()))
            .del(format!("dedup:{}", restore.id.to_hex()))
            .del(format!("fanout:enqueued:{}", video.id.to_hex()))
            .del(format!("fanout:enqueued:{}", video_edit.id.to_hex()))
            .del("new_post_fanout_jobs")
            .query_async(&mut *conn)
            .await;
    }

    /// After an author vanishes and their `dedup:34236:...:{author}:*` claims
    /// are deleted, replaying a pre-deletion video (or pre-deletion edit, or
    /// processing a queued fanout page for a pre-deletion video) must be dropped
    /// against `account_purge:tombstone:{blake3(author)}` and send 0 pushes.
    #[tokio::test]
    async fn pre_deletion_video_replay_is_dropped_after_author_vanishes() {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let _gate_lock = crate::redis_store::PURGE_GATE_TEST_LOCK.lock().await;
        // A replay that reaches the enqueue step leaves real pages in the
        // queue this lock serializes.
        let _fanout_guard = fanout_test_lock().lock().await;
        let author = Keys::generate();
        let watcher = Keys::generate();
        let service = Keys::generate();
        let author_hex = author.public_key().to_hex();
        let watcher_hex = watcher.public_key().to_hex();
        let watcher_token = format!("watcher-tok-{watcher_hex}");

        let mock_sender = MockFcmSender::new();
        let mut settings = crate::config::Settings::new().unwrap();
        settings.service.delivery.min_interval_secs = 0;
        settings.service.delivery.absence_cap = 100;

        let mut state = test_app_state(
            settings,
            pool.clone(),
            FcmClient::new_with_impl(Box::new(mock_sender.clone())),
        );
        state.crypto_service = Some(CryptoService::new(service.clone()));
        let now = Timestamp::now().as_secs();

        // Register watcher token.
        let watcher_reg = encrypted_registration_event_at(
            &watcher,
            &service,
            serde_json::json!({
                "token": watcher_token,
                "timezoneOffsetMinutes": awake_test_offset(),
            }),
            Timestamp::from(now - 100),
        );
        route_event(
            &state,
            &watcher_reg,
            EventContext::Live,
            CancellationToken::new(),
        )
        .await
        .unwrap();

        // Author publishes a video mentioning the watcher before vanishing.
        let d_tag = format!("vanished-vid-{author_hex}");
        let video = EventBuilder::new(Kind::from(KIND_VIDEO), "hello")
            .tag(Tag::parse(["d", d_tag.as_str()]).unwrap())
            .tag(Tag::public_key(watcher.public_key()))
            .custom_created_at(Timestamp::from(now - 50))
            .sign_with_keys(&author)
            .unwrap();
        route_event(&state, &video, EventContext::Live, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(mock_sender.get_sent_messages().len(), 1);

        let coord_claim = format!("dedup:34236:mention:{author_hex}:{d_tag}:{watcher_hex}");
        assert!(key_exists(&pool, &coord_claim).await);
        assert!(
            key_exists(
                &pool,
                &redis_store::build_author_video_claims_key(&author.public_key())
            )
            .await
        );

        // Author vanishes: purge removes the author's video claims and writes tombstone.
        let vanish = vanish_event_created_at(&author, true, Timestamp::from(now - 10));
        route_event(
            &state,
            &vanish,
            EventContext::Live,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert!(
            !key_exists(&pool, &coord_claim).await,
            "author vanish must remove author video-coordinate claims"
        );
        assert!(
            !key_exists(
                &pool,
                &redis_store::build_author_video_claims_key(&author.public_key())
            )
            .await,
            "author vanish must remove author_video_claims index"
        );

        // Replaying the pre-deletion video or a pre-deletion edit must be dropped
        // by the author tombstone gate, sending 0 pushes even though the dedup
        // claims were removed.
        let pre_del_edit = EventBuilder::new(Kind::from(KIND_VIDEO), "pre-del edit")
            .tag(Tag::parse(["d", d_tag.as_str()]).unwrap())
            .tag(Tag::public_key(watcher.public_key()))
            .custom_created_at(Timestamp::from(now - 20))
            .sign_with_keys(&author)
            .unwrap();
        route_event(
            &state,
            &pre_del_edit,
            EventContext::Live,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(
            mock_sender.get_sent_messages().len(),
            1,
            "pre-deletion video edit from vanished author must send 0 pushes"
        );

        // Cleanup.
        let _ = crate::account_purge::purge_account(&pool, &watcher.public_key(), u64::MAX).await;
        let _ = crate::account_purge::purge_account(&pool, &author.public_key(), u64::MAX).await;
        let mut conn = pool.get().await.expect("redis connection");
        let _: redis::RedisResult<i64> = redis::pipe()
            .atomic()
            .del(redis_store::account_purge_tombstone_key(
                &author.public_key(),
            ))
            .del(format!("dedup:{}", vanish.id.to_hex()))
            .del(format!("dedup:{}", watcher_reg.id.to_hex()))
            .del(format!("fanout:enqueued:{}", video.id.to_hex()))
            .del("new_post_fanout_jobs")
            .query_async(&mut *conn)
            .await;
    }

    /// When an author vanishes at `t1`, restores at `t2 > t1`, and publishes a
    /// video at `t3 > t2`, a late-fetched `t1` vanish must preserve the author's
    /// video-coordinate claims so a post-tombstone edit of that `d-tag` cannot
    /// re-spam recipients.
    #[tokio::test]
    async fn restored_author_preserves_video_claims_across_late_vanish() {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let _gate_lock = crate::redis_store::PURGE_GATE_TEST_LOCK.lock().await;
        // The routed video replays below enqueue real fan-out pages into the
        // queue this lock serializes.
        let _fanout_guard = fanout_test_lock().lock().await;
        let author = Keys::generate();
        let watcher = Keys::generate();
        let service = Keys::generate();
        let author_hex = author.public_key().to_hex();
        let watcher_hex = watcher.public_key().to_hex();

        let mock_sender = MockFcmSender::new();
        let mut settings = crate::config::Settings::new().unwrap();
        settings.service.delivery.min_interval_secs = 0;
        settings.service.delivery.absence_cap = 100;

        let mut state = test_app_state(
            settings,
            pool.clone(),
            FcmClient::new_with_impl(Box::new(mock_sender.clone())),
        );
        state.crypto_service = Some(CryptoService::new(service.clone()));
        let now = Timestamp::now().as_secs();

        // Register watcher and restored author (at t2 > t1).
        for (keys, tok) in [
            (&watcher, format!("w-tok-{watcher_hex}")),
            (&author, format!("a-tok-{author_hex}")),
        ] {
            let reg = encrypted_registration_event_at(
                keys,
                &service,
                serde_json::json!({
                    "token": tok,
                    "timezoneOffsetMinutes": awake_test_offset(),
                }),
                Timestamp::from(now - 60),
            );
            route_event(&state, &reg, EventContext::Live, CancellationToken::new())
                .await
                .unwrap();
        }

        // Restored author publishes a video at t3 > t2 mentioning watcher.
        let d_tag = format!("restored-author-vid-{author_hex}");
        let video = EventBuilder::new(Kind::from(KIND_VIDEO), "v1")
            .tag(Tag::parse(["d", d_tag.as_str()]).unwrap())
            .tag(Tag::public_key(watcher.public_key()))
            .custom_created_at(Timestamp::from(now - 30))
            .sign_with_keys(&author)
            .unwrap();
        route_event(&state, &video, EventContext::Live, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(mock_sender.get_sent_messages().len(), 1);

        // Late-fetched t1 vanish arrives.
        let late_vanish = vanish_event_created_at(&author, true, Timestamp::from(now - 120));
        route_event(
            &state,
            &late_vanish,
            EventContext::Historical,
            CancellationToken::new(),
        )
        .await
        .unwrap();

        let coord_claim = format!("dedup:34236:mention:{author_hex}:{d_tag}:{watcher_hex}");
        assert!(
            key_exists(&pool, &coord_claim).await,
            "restored author's video-coordinate claim must survive late vanish"
        );

        // Author publishes a post-tombstone edit of the same d-tag: must send 0 duplicates.
        let post_edit = EventBuilder::new(Kind::from(KIND_VIDEO), "v2 edit")
            .tag(Tag::parse(["d", d_tag.as_str()]).unwrap())
            .tag(Tag::public_key(watcher.public_key()))
            .custom_created_at(Timestamp::from(now + 20))
            .sign_with_keys(&author)
            .unwrap();
        route_event(
            &state,
            &post_edit,
            EventContext::Live,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(
            mock_sender.get_sent_messages().len(),
            1,
            "editing an existing d-tag after a late vanish must send 0 duplicate pushes"
        );

        // Cleanup.
        let _ = crate::account_purge::purge_account(&pool, &watcher.public_key(), u64::MAX).await;
        let _ = crate::account_purge::purge_account(&pool, &author.public_key(), u64::MAX).await;
        let mut conn = pool.get().await.expect("redis connection");
        let _: redis::RedisResult<i64> = redis::pipe()
            .atomic()
            .del(redis_store::account_purge_tombstone_key(
                &author.public_key(),
            ))
            .del(redis_store::account_purge_vanish_at_key(
                &author.public_key(),
            ))
            .del(format!("dedup:{}", late_vanish.id.to_hex()))
            .del(format!("fanout:enqueued:{}", video.id.to_hex()))
            .del(format!("fanout:enqueued:{}", post_edit.id.to_hex()))
            .del("new_post_fanout_jobs")
            .query_async(&mut *conn)
            .await;
    }

    /// Durable new-post fan-out pages (`process_fanout_job`) drop pre-deletion
    /// videos once the author vanishes, but MUST continue delivering post-restore
    /// videos (`t3 > t1`) even if a historical `t1` vanish completes at `now > t3`.
    #[tokio::test]
    async fn fanout_job_drops_pre_deletion_video_but_delivers_post_restore_video_after_late_vanish()
    {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let _gate_lock = crate::redis_store::PURGE_GATE_TEST_LOCK.lock().await;
        let author = Keys::generate();
        let watcher = Keys::generate();
        let service = Keys::generate();
        let author_hex = author.public_key().to_hex();
        let watcher_hex = watcher.public_key().to_hex();

        let mock_sender = MockFcmSender::new();
        let mut settings = crate::config::Settings::new().unwrap();
        settings.service.delivery.min_interval_secs = 0;
        settings.service.delivery.absence_cap = 100;

        let mut state = test_app_state(
            settings,
            pool.clone(),
            FcmClient::new_with_impl(Box::new(mock_sender.clone())),
        );
        state.crypto_service = Some(CryptoService::new(service.clone()));
        let now = Timestamp::now().as_secs();
        let t1_vanish = now - 300;
        let t2_restore = now - 120;
        let t3_post_video = now - 30;

        // Register watcher token and have watcher bell the restored author at t2 > t1.
        let watcher_reg = encrypted_registration_event_at(
            &watcher,
            &service,
            serde_json::json!({
                "token": format!("fanout-w-{watcher_hex}"),
                "timezoneOffsetMinutes": awake_test_offset(),
            }),
            Timestamp::from(t2_restore),
        );
        route_event(
            &state,
            &watcher_reg,
            EventContext::Live,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert!(redis_store::replace_notify_subscriptions(
            &pool,
            &watcher.public_key(),
            &[author.public_key()],
            t2_restore,
            &EventId::all_zeros(),
        )
        .await
        .unwrap());

        // Historical t1 vanish completes at `now` (tombstone = now, vanish_at = t1).
        let late_vanish = vanish_event_created_at(&author, true, Timestamp::from(t1_vanish));
        route_event(
            &state,
            &late_vanish,
            EventContext::Historical,
            CancellationToken::new(),
        )
        .await
        .unwrap();

        // 1. A queued fan-out page for a PRE-deletion video (created_at <= t1)
        //    must be discarded by `process_fanout_job` with 0 pushes sent.
        let pre_video = EventBuilder::new(Kind::from(KIND_VIDEO), "pre-vanish")
            .tag(Tag::parse(["d", &format!("pre-{author_hex}")]).unwrap())
            .custom_created_at(Timestamp::from(t1_vanish - 10))
            .sign_with_keys(&author)
            .unwrap();
        let pre_job = serde_json::to_string(&NewPostFanoutJob {
            event_json: serde_json::to_string(&pre_video).unwrap(),
            cursor: 0,
            sender_name: Some("Author".to_string()),
            attempt: 0,
            expires_at: now + 3600,
            series: None,
        })
        .unwrap();
        process_fanout_job(&state, &pre_job, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(
            mock_sender.get_sent_messages().len(),
            0,
            "pre-deletion fan-out page must be dropped"
        );

        // 2. A queued fan-out page for a POST-restore video (t1 < t3 <= now)
        //    must NOT be dropped just because the historical vanish finished at `now`.
        let post_video = EventBuilder::new(Kind::from(KIND_VIDEO), "post-restore")
            .tag(Tag::parse(["d", &format!("post-{author_hex}")]).unwrap())
            .custom_created_at(Timestamp::from(t3_post_video))
            .sign_with_keys(&author)
            .unwrap();
        let post_job = serde_json::to_string(&NewPostFanoutJob {
            event_json: serde_json::to_string(&post_video).unwrap(),
            cursor: 0,
            sender_name: Some("Author".to_string()),
            attempt: 0,
            expires_at: now + 3600,
            series: None,
        })
        .unwrap();
        process_fanout_job(&state, &post_job, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(
            mock_sender.get_sent_messages().len(),
            1,
            "post-restore fan-out page published before backfill completion must still deliver"
        );

        // Cleanup.
        let _ = crate::account_purge::purge_account(&pool, &watcher.public_key(), u64::MAX).await;
        let _ = crate::account_purge::purge_account(&pool, &author.public_key(), u64::MAX).await;
        let mut conn = pool.get().await.expect("redis connection");
        let _: redis::RedisResult<i64> = redis::pipe()
            .atomic()
            .del(redis_store::account_purge_tombstone_key(
                &author.public_key(),
            ))
            .del(redis_store::account_purge_vanish_at_key(
                &author.public_key(),
            ))
            .del(format!("dedup:{}", late_vanish.id.to_hex()))
            .del(format!("dedup:{}", watcher_reg.id.to_hex()))
            .query_async(&mut *conn)
            .await;
    }

    /// A like arriving after the purge accumulates no delivery state for the
    /// deleted account: the recipient claim script refuses a recipient with
    /// a deletion record and no device tokens — inside the same atomic
    /// script that would take the claim — so neither the per-recipient claim
    /// nor the coalescing ingest behind it can name the deleted pubkey.
    #[tokio::test]
    async fn content_after_the_purge_writes_no_delivery_state_for_the_deleted_account() {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let _gate_lock = crate::redis_store::PURGE_GATE_TEST_LOCK.lock().await;
        let user = Keys::generate();
        let user_hex = user.public_key().to_hex();
        let token = format!("post-purge-like-{user_hex}");
        let actor = Keys::generate();

        let state = test_app_state(
            crate::config::Settings::new().unwrap(),
            pool.clone(),
            FcmClient::new_with_impl(Box::new(MockFcmSender::new())),
        );
        let now = Timestamp::now().as_secs();

        add_awake_test_token(&pool, &user.public_key(), &token)
            .await
            .unwrap();
        let vanish = vanish_event_created_at(&user, true, Timestamp::from(now - 10));
        route_event(
            &state,
            &vanish,
            EventContext::Live,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert!(
            redis_store::get_tokens_for_pubkey(&pool, &user.public_key())
                .await
                .unwrap()
                .is_empty(),
            "the vanish purged the account"
        );

        // Someone likes the deleted account's video. The handler would claim
        // `dedup:{like}:{user}` and ingest a coalescing group before ever
        // consulting the tokens; the claim script must refuse first.
        let video_event_id = "d".repeat(64);
        let address = format!("34236:{user_hex}:their-vine");
        let like = EventBuilder::new(Kind::Reaction, "+")
            .tag(Tag::parse(["e", video_event_id.as_str()]).unwrap())
            .tag(Tag::parse(["a", address.as_str()]).unwrap())
            .tag(Tag::public_key(user.public_key()))
            .tag(Tag::parse(["k", "34236"]).unwrap())
            .custom_created_at(Timestamp::from(now))
            .sign_with_keys(&actor)
            .unwrap();
        route_event(&state, &like, EventContext::Live, CancellationToken::new())
            .await
            .unwrap();

        assert!(
            !key_exists(&pool, &format!("dedup:{}:{user_hex}", like.id.to_hex())).await,
            "no per-recipient claim may be written for a deleted account"
        );
        assert!(
            !key_exists(
                &pool,
                &format!("coalesce:disp:{}:{user_hex}", like.id.to_hex())
            )
            .await,
            "no coalescing disposition may be written for a deleted account"
        );
        let mut conn = pool.get().await.expect("redis connection");
        let groups: Vec<String> = redis::cmd("KEYS")
            .arg(format!("coalesce:g:*:{user_hex}*"))
            .query_async(&mut *conn)
            .await
            .expect("coalesce group scan");
        drop(conn);
        assert!(
            groups.is_empty(),
            "no coalescing group may be created for a deleted account"
        );

        // The handler drops a tokenless recipient before the claim, so the
        // routed asserts above cannot tell whether the claim script's own
        // guard fired; probe the script directly — it is the atomic gate that
        // closes the mid-delivery race, where the token check above has
        // already passed and the deletion lands between it and the claim.
        let outcome =
            redis_store::try_claim_recipient_event(&pool, &like.id, &user.public_key(), 3600)
                .await
                .unwrap();
        assert_eq!(
            outcome,
            redis_store::RecipientEventClaimOutcome::DeletedAccount,
            "the claim script itself must refuse a deleted, unre-registered recipient"
        );

        // The refusal keys off the tokens, not the record alone: once the
        // account re-registers, claims work again.
        let restore = EventBuilder::new(Kind::from(3079), "restore")
            .custom_created_at(Timestamp::from(now + 10))
            .sign_with_keys(&user)
            .unwrap();
        let payload = crate::crypto::TokenPayload {
            timezone: None,
            token: token.clone(),
            direct_message_routing: None,
            timezone_offset_minutes: Some(awake_test_offset()),
            campaign_target_types: None,
            platform: None,
            install_channel: None,
            app_version: None,
        };
        let outcome = redis_store::apply_device_registration(&pool, &restore, &payload, None, 0)
            .await
            .unwrap();
        assert!(
            matches!(outcome, redis_store::DeviceControlOutcome::Applied { .. }),
            "the re-registration restores the account"
        );
        choose_delivery(
            &pool,
            &user.public_key(),
            preferences::DeliveryMode::Summarized,
        )
        .await;
        // The re-registered account claims again through the same script.
        let outcome =
            redis_store::try_claim_recipient_event(&pool, &like.id, &user.public_key(), 3600)
                .await
                .unwrap();
        assert!(
            matches!(outcome, redis_store::RecipientEventClaimOutcome::Claimed(_)),
            "a re-registered account claims deliveries again"
        );
        if let redis_store::RecipientEventClaimOutcome::Claimed(claim) = outcome {
            redis_store::release_recipient_event_claim(&pool, &claim)
                .await
                .unwrap();
        }
        let second_like = EventBuilder::new(Kind::Reaction, "+")
            .tag(Tag::parse(["e", video_event_id.as_str()]).unwrap())
            .tag(Tag::parse(["a", address.as_str()]).unwrap())
            .tag(Tag::public_key(user.public_key()))
            .tag(Tag::parse(["k", "34236"]).unwrap())
            .custom_created_at(Timestamp::from(now + 20))
            .sign_with_keys(&actor)
            .unwrap();
        route_event(
            &state,
            &second_like,
            EventContext::Live,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        // The claim is taken and released again once the like is buffered
        // into its coalescing group — the enduring proof is the ingest
        // disposition, which for the deleted account above was never
        // written.
        assert!(
            key_exists(
                &pool,
                &format!("coalesce:disp:{}:{user_hex}", second_like.id.to_hex())
            )
            .await,
            "a re-registered account accumulates delivery state again"
        );

        redis_store::remove_token(&pool, &user.public_key(), &token)
            .await
            .unwrap();
        let mut conn = pool.get().await.expect("redis connection");
        let group_keys: Vec<String> = redis::cmd("KEYS")
            .arg(format!("coalesce:*:*:{user_hex}*"))
            .query_async(&mut *conn)
            .await
            .expect("coalesce key scan");
        let mut cleanup = redis::pipe();
        cleanup.atomic();
        cleanup
            .del(redis_store::account_purge_tombstone_key(&user.public_key()))
            .del(format!("dedup:{}:{user_hex}", second_like.id.to_hex()))
            .del(format!(
                "coalesce:disp:{}:{user_hex}",
                second_like.id.to_hex()
            ));
        for key in group_keys {
            cleanup.del(key);
        }
        let _: redis::RedisResult<i64> = cleanup.query_async(&mut *conn).await;
    }

    /// The Live Activity route of the same gate: a pre-deletion card
    /// registration delivered after the purge must not start a new card,
    /// because the card carries the device's FCM token independently of
    /// `user_tokens`.
    #[tokio::test]
    async fn a_pre_deletion_live_activity_registration_cannot_rebuild_a_purged_card() {
        let f = LaFixture::new(true).await;
        // The routed vanish runs the gate, so the shared budget counters
        // move; every test that touches them holds the same lock.
        let _gate_lock = crate::redis_store::PURGE_GATE_TEST_LOCK.lock().await;
        let now = Timestamp::now().as_secs();
        let first_card = random_hex64();
        let second_card = random_hex64();

        let register = f.la_event(&first_card, "active", now - 400);
        handle_registration(&f.state, &register).await.unwrap();
        assert_eq!(
            f.activity(&first_card)
                .await
                .get("state")
                .map(String::as_str),
            Some("active"),
            "the pre-deletion registration starts the card"
        );

        let vanish = vanish_event_created_at(&f.user, true, Timestamp::from(now - 300));
        route_event(
            &f.state,
            &vanish,
            EventContext::Live,
            CancellationToken::new(),
        )
        .await
        .unwrap();

        // A different post coordinate, so the per-card tombstone cannot be
        // the guard here; only the write gate fences it.
        let delayed = f.la_event(&second_card, "active", now - 200);
        handle_registration(&f.state, &delayed).await.unwrap();
        assert!(
            f.activity(&second_card).await.is_empty(),
            "a card registration published before the deletion must not start a new card"
        );

        // The same registration published after the deletion restores the
        // signer's ability to use Live Activities.
        let re_registration = f.la_event(&second_card, "active", now + 50);
        handle_registration(&f.state, &re_registration)
            .await
            .unwrap();
        assert_eq!(
            f.activity(&second_card)
                .await
                .get("state")
                .map(String::as_str),
            Some("active"),
            "a card registration published after the deletion applies"
        );
        f.assert_device_not_registered().await;
    }

    /// The write scripts carry the deletion-record check themselves: a write
    /// whose early gate passed before the purge started — the cross-replica
    /// race the reviewer's window describes — must still be dropped inside
    /// the same atomic script that would apply it, or it would land between
    /// the purge's walk and its completion and survive with no TTL. The
    /// store entry points are called directly, exactly as the handler calls
    /// them, with the record seeded to simulate the purge starting mid-write.
    #[tokio::test]
    async fn the_device_script_drops_a_registration_that_raced_the_purge() {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let user = Keys::generate();
        let user_hex = user.public_key().to_hex();
        let token = format!("raced-{user_hex}");
        let now = Timestamp::now().as_secs();

        // The deletion record appears between the handler's early gate and
        // the write script: only the script's own check remains.
        let record_key = redis_store::account_purge_tombstone_key(&user.public_key());
        let mut conn = pool.get().await.expect("redis connection");
        let _: redis::RedisResult<()> = redis::cmd("SET")
            .arg(&record_key)
            .arg(now)
            .query_async(&mut *conn)
            .await;
        drop(conn);

        let raced = EventBuilder::new(Kind::from(3079), "raced")
            .custom_created_at(Timestamp::from(now - 30))
            .sign_with_keys(&user)
            .unwrap();
        let payload = crate::crypto::TokenPayload {
            timezone: None,
            token: token.clone(),
            direct_message_routing: None,
            timezone_offset_minutes: Some(0),
            campaign_target_types: None,
            platform: None,
            install_channel: None,
            app_version: None,
        };
        let outcome = redis_store::apply_device_registration(&pool, &raced, &payload, None, 0)
            .await
            .unwrap();
        assert!(
            matches!(outcome, redis_store::DeviceControlOutcome::DeletedAccount),
            "the registration script must refuse a write its early gate missed"
        );
        assert!(
            redis_store::get_tokens_for_pubkey(&pool, &user.public_key())
                .await
                .unwrap()
                .is_empty(),
            "the raced registration must leave no device state"
        );

        // The same signer publishing after the recorded instant is alive
        // again: the script applies it — the restore path.
        let restored = EventBuilder::new(Kind::from(3079), "restored")
            .custom_created_at(Timestamp::from(now + 50))
            .sign_with_keys(&user)
            .unwrap();
        let outcome = redis_store::apply_device_registration(&pool, &restored, &payload, None, 0)
            .await
            .unwrap();
        assert!(
            matches!(outcome, redis_store::DeviceControlOutcome::Applied { .. }),
            "a registration published after the record applies"
        );
        assert_eq!(
            redis_store::get_tokens_for_pubkey(&pool, &user.public_key())
                .await
                .unwrap(),
            vec![token.clone()],
            "the post-record registration restores the device"
        );

        redis_store::remove_token(&pool, &user.public_key(), &token)
            .await
            .unwrap();
        let mut conn = pool.get().await.expect("redis connection");
        let _: redis::RedisResult<i64> = redis::cmd("DEL")
            .arg(record_key)
            .query_async(&mut *conn)
            .await;
    }

    /// The preference replacement script carries the same check: a snapshot
    /// that raced the purge is dropped atomically with the write that would
    /// apply it, while a post-record snapshot restores the account.
    #[tokio::test]
    async fn the_preference_script_drops_a_snapshot_that_raced_the_purge() {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let user = Keys::generate();
        let user_hex = user.public_key().to_hex();
        let now = Timestamp::now().as_secs();

        let record_key = redis_store::account_purge_tombstone_key(&user.public_key());
        let mut conn = pool.get().await.expect("redis connection");
        let _: redis::RedisResult<()> = redis::cmd("SET")
            .arg(&record_key)
            .arg(now)
            .query_async(&mut *conn)
            .await;
        drop(conn);

        let raced = EventBuilder::new(Kind::from(3083), "raced")
            .custom_created_at(Timestamp::from(now - 30))
            .sign_with_keys(&user)
            .unwrap();
        let prefs = crate::preferences::UserPreferences {
            kinds: vec![7],
            ..Default::default()
        };
        assert!(
            !crate::preferences::apply_preference_event(
                &pool,
                &raced,
                Some(&prefs),
                false,
                None,
                None
            )
            .await
            .unwrap()
            .any(),
            "the preference script must refuse a write its early gate missed"
        );
        assert!(
            !key_exists(&pool, &format!("user_preferences:{user_hex}")).await,
            "the raced snapshot must leave no preference state"
        );

        let restored = EventBuilder::new(Kind::from(3083), "restored")
            .custom_created_at(Timestamp::from(now + 50))
            .sign_with_keys(&user)
            .unwrap();
        assert!(
            crate::preferences::apply_preference_event(
                &pool,
                &restored,
                Some(&prefs),
                false,
                None,
                None
            )
            .await
            .unwrap()
            .any(),
            "a snapshot published after the record applies"
        );
        assert!(
            key_exists(&pool, &format!("user_preferences:{user_hex}")).await,
            "the post-record snapshot restores the preference state"
        );

        let mut conn = pool.get().await.expect("redis connection");
        let _: redis::RedisResult<i64> = redis::pipe()
            .atomic()
            .del(format!("user_preferences:{user_hex}"))
            .del(format!("user_preference_version:{user_hex}"))
            .del(format!("campaign_consent:{user_hex}"))
            .del(record_key)
            .query_async(&mut *conn)
            .await;
    }

    /// The Live Activity upsert script carries the same check: a card whose
    /// early gate passed before the purge started must not start a card
    /// state the purge already walked past, while a post-record card applies.
    #[tokio::test]
    async fn the_live_activity_script_drops_a_card_that_raced_the_purge() {
        let f = LaFixture::new(true).await;
        let now = Timestamp::now().as_secs();
        let card = random_hex64();

        let record_key = redis_store::account_purge_tombstone_key(&f.user.public_key());
        let mut conn = f.pool.get().await.expect("redis connection");
        let _: redis::RedisResult<()> = redis::cmd("SET")
            .arg(&record_key)
            .arg(now)
            .query_async(&mut *conn)
            .await;
        drop(conn);

        let raced = f.la_event(&card, "active", now - 30);
        let activity = la_object(&f.owner(), &card, "active", now);
        crate::live_activity::registration::handle(
            &f.state,
            &raced,
            &f.fcm,
            Some(&serde_json::to_value(&activity).unwrap()),
        )
        .await
        .unwrap();
        assert!(
            f.activity(&card).await.is_empty(),
            "a card that raced the purge must not start card state"
        );

        let restored = f.la_event(&card, "active", now + 50);
        crate::live_activity::registration::handle(
            &f.state,
            &restored,
            &f.fcm,
            Some(&serde_json::to_value(&activity).unwrap()),
        )
        .await
        .unwrap();
        assert_eq!(
            f.activity(&card).await.get("state").map(String::as_str),
            Some("active"),
            "a card published after the record applies"
        );
        f.assert_device_not_registered().await;

        let mut conn = f.pool.get().await.expect("redis connection");
        let _: redis::RedisResult<i64> = redis::cmd("DEL")
            .arg(record_key)
            .query_async(&mut *conn)
            .await;
    }

    #[tokio::test]
    async fn the_event_loop_routes_a_vanish_request_to_the_purge() {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let _gate_lock = crate::redis_store::PURGE_GATE_TEST_LOCK.lock().await;
        let user = Keys::generate();
        let token = format!("vanish-loop-{}", user.public_key().to_hex());
        add_awake_test_token(&pool, &user.public_key(), &token)
            .await
            .unwrap();

        let state = test_app_state(
            crate::config::Settings::new().unwrap(),
            pool.clone(),
            FcmClient::new_with_impl(Box::new(MockFcmSender::new())),
        );
        let event = vanish_event(&user, true);
        let event_id = event.id;
        let (tx, rx) = tokio::sync::mpsc::channel(2);
        tx.send((Box::new(event), EventContext::Live))
            .await
            .expect("send vanish event");
        drop(tx);

        run(Arc::new(state), rx, CancellationToken::new())
            .await
            .unwrap();

        assert!(
            redis_store::get_tokens_for_pubkey(&pool, &user.public_key())
                .await
                .unwrap()
                .is_empty(),
            "the loop must not claim a vanish before the handler does, or the purge would never run"
        );
        assert!(
            key_exists(&pool, &format!("dedup:{}", event_id.to_hex())).await,
            "the completed purge is claimed"
        );
    }

    fn encrypted_registration_event(
        user_keys: &Keys,
        service_keys: &Keys,
        payload: serde_json::Value,
    ) -> Event {
        encrypted_registration_event_at(
            user_keys,
            service_keys,
            payload,
            next_device_control_timestamp(),
        )
    }

    /// A registration event with an explicit `created_at`, for tests that
    /// need a write published before or after a given instant.
    fn encrypted_registration_event_at(
        user_keys: &Keys,
        service_keys: &Keys,
        payload: serde_json::Value,
        created_at: Timestamp,
    ) -> Event {
        let payload = payload.to_string();
        let encrypted = nostr_sdk::nips::nip44::encrypt(
            user_keys.secret_key(),
            &service_keys.public_key(),
            payload,
            nostr_sdk::nips::nip44::Version::V2,
        )
        .expect("test token should encrypt");

        EventBuilder::new(Kind::from(KIND_REGISTRATION), encrypted)
            .custom_created_at(created_at)
            .tag(Tag::public_key(service_keys.public_key()))
            .sign_with_keys(user_keys)
            .expect("test registration should sign")
    }

    /// A signed, NIP-44-encrypted kind-3083 preference snapshot with an
    /// explicit `created_at`.
    fn preference_event_at(
        user_keys: &Keys,
        service_keys: &Keys,
        kinds: Vec<u16>,
        created_at: Timestamp,
    ) -> Event {
        let payload = serde_json::json!({ "kinds": kinds, "campaignsEnabled": false });
        let ciphertext = nostr_sdk::nips::nip44::encrypt(
            user_keys.secret_key(),
            &service_keys.public_key(),
            payload.to_string(),
            nostr_sdk::nips::nip44::Version::V2,
        )
        .expect("test preferences should encrypt");

        EventBuilder::new(Kind::from(KIND_PREFERENCES_UPDATE), ciphertext)
            .custom_created_at(created_at)
            .tag(Tag::public_key(service_keys.public_key()))
            .sign_with_keys(user_keys)
            .expect("test preference update should sign")
    }

    #[tokio::test]
    async fn registration_replaces_campaign_capabilities_and_removes_them_on_deregistration() {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let user = Keys::generate();
        let service = Keys::generate();
        let token = format!("registration-capabilities-{}", user.public_key().to_hex());
        let mut state = test_app_state(
            crate::config::Settings::new().unwrap(),
            pool.clone(),
            FcmClient::new_with_impl(Box::new(MockFcmSender::new())),
        );
        state.crypto_service = Some(CryptoService::new(service.clone()));
        let event = encrypted_registration_event(
            &user,
            &service,
            serde_json::json!({
                "token": token,
                "campaignTargetTypes": ["app_route", "video_address", "creator_profile", "year_in_review", "unknown"]
            }),
        );
        handle_registration(&state, &event).await.unwrap();
        let mut conn = pool.get().await.unwrap();
        let stored: Option<String> = redis::cmd("HGET")
            .arg("token_campaign_target_types")
            .arg(&token)
            .query_async(&mut *conn)
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Vec<String>>(&stored.expect("capabilities must be stored"))
                .unwrap(),
            vec![
                "app_route",
                "video_address",
                "creator_profile",
                "year_in_review"
            ]
        );
        drop(conn);

        let event =
            encrypted_registration_event(&user, &service, serde_json::json!({"token": token}));
        handle_registration(&state, &event).await.unwrap();
        let mut conn = pool.get().await.unwrap();
        let stored: Option<String> = redis::cmd("HGET")
            .arg("token_campaign_target_types")
            .arg(&token)
            .query_async(&mut *conn)
            .await
            .unwrap();
        assert_eq!(
            stored, None,
            "a legacy registration must clear stale capabilities"
        );
        drop(conn);
        handle_registration(
            &state,
            &encrypted_registration_event(
                &user,
                &service,
                serde_json::json!({
                    "token": token, "campaignTargetTypes": ["creator_profile"]
                }),
            ),
        )
        .await
        .unwrap();
        handle_deregistration(
            &state,
            &encrypted_deregistration_event(&user, &service, &token),
        )
        .await
        .unwrap();
        let mut conn = pool.get().await.unwrap();
        let stored: Option<String> = redis::cmd("HGET")
            .arg("token_campaign_target_types")
            .arg(&token)
            .query_async(&mut *conn)
            .await
            .unwrap();
        assert_eq!(stored, None);
    }

    fn signed_device_control(
        user: &Keys,
        service: &Keys,
        token: &str,
        kind: u16,
        at: u64,
    ) -> Event {
        let encrypted = nostr_sdk::nips::nip44::encrypt(
            user.secret_key(),
            &service.public_key(),
            serde_json::json!({"token": token}).to_string(),
            nostr_sdk::nips::nip44::Version::V2,
        )
        .unwrap();
        EventBuilder::new(Kind::from(kind), encrypted)
            .custom_created_at(Timestamp::from(at))
            .sign_with_keys(user)
            .unwrap()
    }

    async fn control_fixture() -> (redis_store::RedisPool, AppState, Keys, Keys, Keys, String) {
        let pool = test_redis_pool().await.expect("Redis required");
        let a = Keys::generate();
        let b = Keys::generate();
        let service = Keys::generate();
        let token = format!("synthetic-control-safety-{}", a.public_key().to_hex());
        let mut state = test_app_state(
            crate::config::Settings::new().unwrap(),
            pool.clone(),
            FcmClient::new_with_impl(Box::new(MockFcmSender::new())),
        );
        state.crypto_service = Some(CryptoService::new(service.clone()));
        (pool, state, a, b, service, token)
    }

    fn order_key(token: &str) -> String {
        format!(
            "device_registration_order:{}",
            blake3::hash(token.as_bytes()).to_hex()
        )
    }

    #[tokio::test]
    async fn control_safety_cross_account_same_second_switch_keeps_new_registration() {
        let (pool, state, a, b, service, token) = control_fixture().await;
        let now = Timestamp::now().as_secs();
        handle_registration(
            &state,
            &signed_device_control(&a, &service, &token, KIND_REGISTRATION, now - 1),
        )
        .await
        .unwrap();
        let (deregister, register) = (0..256)
            .find_map(|_| {
                let deregister =
                    signed_device_control(&a, &service, &token, KIND_DEREGISTRATION, now);
                let register = signed_device_control(&b, &service, &token, KIND_REGISTRATION, now);
                (register.id > deregister.id).then_some((deregister, register))
            })
            .expect("synthetic signed pair with reg ID above dereg ID");
        assert!(deregister.verify().is_ok() && register.verify().is_ok());
        handle_deregistration(&state, &deregister).await.unwrap();
        handle_registration(&state, &register).await.unwrap();
        assert_eq!(
            redis_store::get_tokens_for_pubkey(&pool, &b.public_key())
                .await
                .unwrap(),
            vec![token]
        );
    }

    #[tokio::test]
    async fn control_safety_same_author_signout_wins_same_second_and_next_second_signin_succeeds() {
        let (pool, state, a, _, service, token) = control_fixture().await;
        let now = Timestamp::now().as_secs();
        let (register, deregister) = (0..256)
            .find_map(|_| {
                let register = signed_device_control(&a, &service, &token, KIND_REGISTRATION, now);
                let deregister =
                    signed_device_control(&a, &service, &token, KIND_DEREGISTRATION, now);
                (deregister.id > register.id).then_some((register, deregister))
            })
            .expect("synthetic signed pair with dereg ID above reg ID");
        handle_registration(&state, &register).await.unwrap();
        handle_deregistration(&state, &deregister).await.unwrap();
        handle_registration(&state, &register).await.unwrap();
        assert!(
            redis_store::get_tokens_for_pubkey(&pool, &a.public_key())
                .await
                .unwrap()
                .is_empty(),
            "same-second sign-out wins and cannot be restored by delayed registration"
        );
        handle_registration(
            &state,
            &signed_device_control(&a, &service, &token, KIND_REGISTRATION, now + 1),
        )
        .await
        .unwrap();
        assert_eq!(
            redis_store::get_tokens_for_pubkey(&pool, &a.public_key())
                .await
                .unwrap(),
            vec![token]
        );
    }

    #[tokio::test]
    async fn control_safety_legacy_ownerless_fence_is_conservatively_treated_as_signout() {
        let (pool, state, a, _, service, token) = control_fixture().await;
        let now = Timestamp::now().as_secs();
        let (register, delayed) = (0..256)
            .find_map(|_| {
                let register = signed_device_control(&a, &service, &token, KIND_REGISTRATION, now);
                let delayed = signed_device_control(&a, &service, &token, KIND_REGISTRATION, now);
                (delayed.id < register.id).then_some((register, delayed))
            })
            .expect("synthetic same-second registration with a lower ID");
        handle_registration(&state, &register).await.unwrap();
        redis_store::remove_token(&pool, &a.public_key(), &token)
            .await
            .unwrap();
        let mut conn = pool.get().await.unwrap();
        let raw: String = redis::cmd("GET")
            .arg(order_key(&token))
            .query_async(&mut *conn)
            .await
            .unwrap();
        let mut legacy: serde_json::Value = serde_json::from_str(&raw).unwrap();
        legacy.as_object_mut().unwrap().remove("operation");
        let _: () = redis::cmd("SET")
            .arg(order_key(&token))
            .arg(legacy.to_string())
            .arg("KEEPTTL")
            .query_async(&mut *conn)
            .await
            .unwrap();
        drop(conn);
        handle_registration(&state, &delayed).await.unwrap();
        assert!(redis_store::get_tokens_for_pubkey(&pool, &a.public_key())
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn control_safety_accepts_skew_boundary_and_rejects_expired_control_without_state() {
        let (pool, state, a, _, service, token) = control_fixture().await;
        let now = Timestamp::now().as_secs();
        handle_registration(
            &state,
            &signed_device_control(&a, &service, &token, KIND_REGISTRATION, now - 7 * 86400 - 1),
        )
        .await
        .unwrap();
        assert!(redis_store::get_tokens_for_pubkey(&pool, &a.public_key())
            .await
            .unwrap()
            .is_empty());
        handle_registration(
            &state,
            &signed_device_control(&a, &service, &token, KIND_REGISTRATION, now + 300),
        )
        .await
        .unwrap();
        assert_eq!(
            redis_store::get_tokens_for_pubkey(&pool, &a.public_key())
                .await
                .unwrap(),
            vec![token]
        );
    }

    #[tokio::test]
    async fn control_safety_future_signed_controls_cannot_poison_current_state() {
        let (pool, state, a, _, service, token) = control_fixture().await;
        let now = Timestamp::now().as_secs();
        let current = signed_device_control(&a, &service, &token, KIND_REGISTRATION, now - 1);
        handle_registration(&state, &current).await.unwrap();
        for kind in [KIND_REGISTRATION, KIND_DEREGISTRATION] {
            let event = signed_device_control(&a, &service, &token, kind, now + 3600);
            assert!(event.verify().is_ok());
            if kind == KIND_REGISTRATION {
                handle_registration(&state, &event).await.unwrap();
            } else {
                handle_deregistration(&state, &event).await.unwrap();
            }
            let mut conn = pool.get().await.unwrap();
            let stored: String = redis::cmd("GET")
                .arg(order_key(&token))
                .query_async(&mut *conn)
                .await
                .unwrap();
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&stored).unwrap()["id"],
                current.id.to_hex(),
                "future signed control must not replace the ordering fence"
            );
            assert_eq!(
                redis_store::get_tokens_for_pubkey(&pool, &a.public_key())
                    .await
                    .unwrap(),
                vec![token.clone()]
            );
        }
    }

    #[tokio::test]
    async fn control_safety_fences_expire_from_event_time_and_unowned_noop_keeps_no_key() {
        let (pool, state, a, _, service, token) = control_fixture().await;
        let now = Timestamp::now().as_secs();
        handle_deregistration(
            &state,
            &signed_device_control(&a, &service, &token, KIND_DEREGISTRATION, now),
        )
        .await
        .unwrap();
        let mut conn = pool.get().await.unwrap();
        let exists: bool = redis::cmd("EXISTS")
            .arg(order_key(&token))
            .query_async(&mut *conn)
            .await
            .unwrap();
        assert!(
            !exists,
            "unknown deregistration must not retain an identity-bearing key"
        );
        drop(conn);
        handle_registration(
            &state,
            &signed_device_control(&a, &service, &token, KIND_REGISTRATION, now - 60),
        )
        .await
        .unwrap();
        let mut conn = pool.get().await.unwrap();
        let expiry: i64 = redis::cmd("EXPIRETIME")
            .arg(order_key(&token))
            .query_async(&mut *conn)
            .await
            .unwrap();
        // The fence must outlive the deletion fetch window — a vanish is
        // fetched over that much longer window and exempt from the replay
        // horizon — not just the horizon itself.
        let window_secs = state.settings.service.account_deletion_window_secs();
        let skew = crate::event_handler::CONTROL_EVENT_FUTURE_SKEW_SECS;
        assert_eq!(expiry, (now - 60 + window_secs + skew) as i64);
    }

    #[tokio::test]
    async fn control_safety_ownerless_fence_accepts_new_deregistration_but_active_other_owner_is_protected(
    ) {
        let (pool, state, a, b, service, token) = control_fixture().await;
        let now = Timestamp::now().as_secs();
        handle_registration(
            &state,
            &signed_device_control(&b, &service, &token, KIND_REGISTRATION, now - 100),
        )
        .await
        .unwrap();
        let deregister = signed_device_control(&a, &service, &token, KIND_DEREGISTRATION, now);
        handle_deregistration(&state, &deregister).await.unwrap();
        assert_eq!(
            redis_store::get_tokens_for_pubkey(&pool, &b.public_key())
                .await
                .unwrap(),
            vec![token.clone()]
        );
        redis_store::remove_token(&pool, &b.public_key(), &token)
            .await
            .unwrap();
        handle_deregistration(&state, &deregister).await.unwrap();
        handle_registration(
            &state,
            &signed_device_control(&a, &service, &token, KIND_REGISTRATION, now - 1),
        )
        .await
        .unwrap();
        assert!(
            redis_store::get_tokens_for_pubkey(&pool, &a.public_key())
                .await
                .unwrap()
                .is_empty(),
            "ownerless deregistration must fence its author's delayed older registration"
        );
    }

    #[tokio::test]
    async fn delayed_signed_registration_cannot_restore_release_or_destination_authority() {
        let pool = test_redis_pool().await.expect("Redis required");
        let user = Keys::generate();
        let service = Keys::generate();
        let token = format!("synthetic-ordered-{}", user.public_key().to_hex());
        let mut state = test_app_state(
            crate::config::Settings::new().unwrap(),
            pool.clone(),
            FcmClient::new_with_impl(Box::new(MockFcmSender::new())),
        );
        state.crypto_service = Some(CryptoService::new(service.clone()));
        let base = Timestamp::now().as_secs() - 1000;
        let signed = |version: &str, targets: Vec<&str>, at: u64| {
            let payload =
                serde_json::json!({"token":token,"platform":"ios","installChannel":"app_store",
                "appVersion":version,"campaignTargetTypes":targets})
                .to_string();
            let encrypted = nostr_sdk::nips::nip44::encrypt(
                user.secret_key(),
                &service.public_key(),
                payload,
                nostr_sdk::nips::nip44::Version::V2,
            )
            .unwrap();
            EventBuilder::new(Kind::from(KIND_REGISTRATION), encrypted)
                .custom_created_at(Timestamp::from(base + at))
                .sign_with_keys(&user)
                .unwrap()
        };
        let old = signed("1.0.0", vec!["announcement"], 100);
        let current = signed("2.0.0", vec![], 200);
        assert!(old.verify().is_ok() && current.verify().is_ok());
        handle_registration(&state, &current).await.unwrap();
        handle_registration(&state, &old).await.unwrap();
        let tokens = redis_store::get_tokens_with_timezone_offsets(&pool, &user.public_key())
            .await
            .unwrap();
        let release = serde_json::from_value(
            serde_json::json!({"platform":"ios","channel":"app_store","version":"2.0.0"}),
        )
        .unwrap();
        let (eligible, unknown) =
            redis_store::release_eligible_tokens(&pool, tokens.clone(), &release)
                .await
                .unwrap();
        assert!(
            eligible.is_empty(),
            "already updated device must suppress release delivery"
        );
        assert!(!unknown);
        assert!(
            redis_store::campaign_capable_tokens(&pool, tokens, "announcement")
                .await
                .unwrap()
                .is_empty(),
            "older registration must not restore cleared destination capabilities"
        );
        // A newer real downgrade remains authoritative; this is event ordering, not max version.
        handle_registration(&state, &signed("1.0.0", vec!["announcement"], 300))
            .await
            .unwrap();
        let tokens = redis_store::get_tokens_with_timezone_offsets(&pool, &user.public_key())
            .await
            .unwrap();
        assert_eq!(
            redis_store::release_eligible_tokens(&pool, tokens, &release)
                .await
                .unwrap()
                .0
                .len(),
            1
        );
        // Ties converge on the lowest event ID regardless of arrival order or replicas.
        let first = signed("1.0.0", vec!["announcement"], 400);
        let second = signed("2.0.0", vec![], 400);
        let (winner, loser) = if first.id < second.id {
            (&first, &second)
        } else {
            (&second, &first)
        };
        handle_registration(&state, loser).await.unwrap();
        let (a, b) = tokio::join!(
            handle_registration(&state, winner),
            handle_registration(&state, loser)
        );
        a.unwrap();
        b.unwrap();
        handle_registration(&state, loser).await.unwrap();
        let expected = state
            .crypto_service
            .as_ref()
            .unwrap()
            .decrypt_token_payload(&winner.content, &user.public_key())
            .unwrap();
        let mut conn = pool.get().await.unwrap();
        let stored: String = redis::cmd("HGET")
            .arg("token_release_metadata")
            .arg(&token)
            .query_async(&mut *conn)
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&stored).unwrap()["appVersion"],
            expected.app_version.unwrap()
        );
        drop(conn);
        let encrypted = nostr_sdk::nips::nip44::encrypt(
            user.secret_key(),
            &service.public_key(),
            serde_json::json!({"token":token}).to_string(),
            nostr_sdk::nips::nip44::Version::V2,
        )
        .unwrap();
        let deregister = EventBuilder::new(Kind::from(KIND_DEREGISTRATION), encrypted)
            .custom_created_at(Timestamp::from(base + 500))
            .sign_with_keys(&user)
            .unwrap();
        handle_deregistration(&state, &deregister).await.unwrap();
        handle_registration(&state, winner).await.unwrap();
        assert!(
            redis_store::get_tokens_for_pubkey(&pool, &user.public_key())
                .await
                .unwrap()
                .is_empty(),
            "deregistration tombstone must fence delayed registration"
        );
        let reregister = signed("1.0.0", vec![], 600);
        handle_registration(&state, &reregister).await.unwrap();
        handle_deregistration(&state, &deregister).await.unwrap();
        assert_eq!(
            redis_store::get_tokens_for_pubkey(&pool, &user.public_key())
                .await
                .unwrap()
                .len(),
            1,
            "delayed deregistration must not remove a newer registration"
        );
        let mut conn = pool.get().await.unwrap();
        let _: () = redis::cmd("ZADD")
            .arg("stale_tokens")
            .arg(0)
            .arg(&token)
            .query_async(&mut *conn)
            .await
            .unwrap();
        drop(conn);
        redis_store::cleanup_stale_tokens(&pool, 90 * 86400)
            .await
            .unwrap();
        handle_registration(&state, &reregister).await.unwrap();
        assert!(
            redis_store::get_tokens_for_pubkey(&pool, &user.public_key())
                .await
                .unwrap()
                .is_empty(),
            "cleanup must retain the ordering fence against old signed registrations"
        );
        let encrypted = nostr_sdk::nips::nip44::encrypt(user.secret_key(), &service.public_key(),
            serde_json::json!({"token":token,"platform":"android","installChannel":"zapstore","appVersion":"0.1.0"}).to_string(),
            nostr_sdk::nips::nip44::Version::V2).unwrap();
        let channel_change = EventBuilder::new(Kind::from(KIND_REGISTRATION), encrypted)
            .custom_created_at(Timestamp::from(base + 700))
            .sign_with_keys(&user)
            .unwrap();
        handle_registration(&state, &channel_change).await.unwrap();
        let release = serde_json::from_value(
            serde_json::json!({"platform":"android","channel":"zapstore","version":"2.0.0"}),
        )
        .unwrap();
        let tokens = redis_store::get_tokens_with_timezone_offsets(&pool, &user.public_key())
            .await
            .unwrap();
        assert_eq!(
            redis_store::release_eligible_tokens(&pool, tokens, &release)
                .await
                .unwrap()
                .0
                .len(),
            1,
            "newer channel changes remain authoritative even with a lower version"
        );
    }

    #[tokio::test]
    async fn registration_replaces_release_metadata_and_legacy_registration_clears_it() {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let user = Keys::generate();
        let service = Keys::generate();
        let token = format!(
            "synthetic-registration-release-{}",
            user.public_key().to_hex()
        );
        let mut state = test_app_state(
            crate::config::Settings::new().unwrap(),
            pool.clone(),
            FcmClient::new_with_impl(Box::new(MockFcmSender::new())),
        );
        state.crypto_service = Some(CryptoService::new(service.clone()));
        let full = serde_json::json!({"token":token,"platform":"android","installChannel":"zapstore","appVersion":"1.2.3",
            "campaignTargetTypes":["announcement","featured_feed"]});
        for replacement in [
            serde_json::json!({"token":token}),
            serde_json::json!({"token":token,"platform":"android","installChannel":"google_play"}),
            serde_json::json!({"token":token,"platform":"ios","installChannel":"zapstore","appVersion":"1.2.3"}),
            serde_json::json!({"token":token,"platform":"android","installChannel":"zapstore","appVersion":"1.2.3+4"}),
            serde_json::json!({"token":token,"platform":42,"installChannel":"zapstore","appVersion":"1.2.3"}),
        ] {
            handle_registration(
                &state,
                &encrypted_registration_event(&user, &service, full.clone()),
            )
            .await
            .unwrap();
            let mut conn = pool.get().await.unwrap();
            let stored: Option<String> = redis::cmd("HGET")
                .arg("token_release_metadata")
                .arg(&token)
                .query_async(&mut *conn)
                .await
                .unwrap();
            assert_eq!(
                stored.map(|v| serde_json::from_str::<serde_json::Value>(&v).unwrap()),
                Some(
                    serde_json::json!({"platform":"android","installChannel":"zapstore","appVersion":"1.2.3"})
                )
            );
            let capabilities: String = redis::cmd("HGET")
                .arg("token_campaign_target_types")
                .arg(&token)
                .query_async(&mut *conn)
                .await
                .unwrap();
            assert_eq!(
                serde_json::from_str::<Vec<String>>(&capabilities).unwrap(),
                vec!["announcement", "featured_feed"]
            );
            drop(conn);
            handle_registration(
                &state,
                &encrypted_registration_event(&user, &service, replacement),
            )
            .await
            .unwrap();
            let mut conn = pool.get().await.unwrap();
            let stored: Option<String> = redis::cmd("HGET")
                .arg("token_release_metadata")
                .arg(&token)
                .query_async(&mut *conn)
                .await
                .unwrap();
            assert_eq!(
                stored, None,
                "incomplete registration must clear unverifiable stale metadata"
            );
            drop(conn);
            assert!(
                redis_store::get_tokens_for_pubkey(&pool, &user.public_key())
                    .await
                    .unwrap()
                    .contains(&token)
            );
        }
        handle_registration(
            &state,
            &encrypted_registration_event(&user, &service, full.clone()),
        )
        .await
        .unwrap();
        handle_deregistration(
            &state,
            &encrypted_deregistration_event(&user, &service, &token),
        )
        .await
        .unwrap();
        let mut conn = pool.get().await.unwrap();
        let stored: Option<String> = redis::cmd("HGET")
            .arg("token_release_metadata")
            .arg(&token)
            .query_async(&mut *conn)
            .await
            .unwrap();
        assert_eq!(stored, None);
        drop(conn);
        handle_registration(&state, &encrypted_registration_event(&user, &service, full))
            .await
            .unwrap();
        let mut conn = pool.get().await.unwrap();
        let _: () = redis::cmd("ZADD")
            .arg("stale_tokens")
            .arg(0)
            .arg(&token)
            .query_async(&mut *conn)
            .await
            .unwrap();
        drop(conn);
        redis_store::cleanup_stale_tokens(&pool, 90 * 86400)
            .await
            .unwrap();
        let mut conn = pool.get().await.unwrap();
        let stored: Option<String> = redis::cmd("HGET")
            .arg("token_release_metadata")
            .arg(&token)
            .query_async(&mut *conn)
            .await
            .unwrap();
        assert_eq!(stored, None);
    }

    /// The offset is optional and only campaigns read it, so a malformed value
    /// must not cost the device its social notifications.
    #[tokio::test]
    async fn an_out_of_range_timezone_does_not_drop_the_registration() {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let user = Keys::generate();
        let service_keys = Keys::generate();
        let token = format!("registration-offset-{}", user.public_key().to_hex());
        let settings = crate::config::Settings::new().unwrap();

        let mut state = test_app_state(
            settings,
            pool.clone(),
            FcmClient::new_with_impl(Box::new(MockFcmSender::new())),
        );
        state.service_keys = Some(service_keys.clone());
        state.crypto_service = Some(CryptoService::new(service_keys.clone()));
        let event = encrypted_registration_event(
            &user,
            &service_keys,
            serde_json::json!({ "token": token, "timezoneOffsetMinutes": 900 }),
        );

        handle_registration(&state, &event).await.unwrap();

        assert_eq!(
            redis_store::get_tokens_for_pubkey(&pool, &user.public_key())
                .await
                .unwrap(),
            vec![token.clone()],
            "an invalid optional offset must not drop the registration"
        );
        assert_eq!(
            redis_store::get_tokens_with_timezone_offsets(&pool, &user.public_key())
                .await
                .unwrap(),
            vec![(token.clone(), None)],
            "an invalid offset is stored as absent so campaign delivery stays suppressed"
        );

        redis_store::remove_token(&pool, &user.public_key(), &token)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_valid_timezone_is_stored_with_the_registration() {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let user = Keys::generate();
        let service_keys = Keys::generate();
        let token = format!("registration-timezone-{}", user.public_key().to_hex());
        let settings = crate::config::Settings::new().unwrap();

        let mut state = test_app_state(
            settings,
            pool.clone(),
            FcmClient::new_with_impl(Box::new(MockFcmSender::new())),
        );
        state.service_keys = Some(service_keys.clone());
        state.crypto_service = Some(CryptoService::new(service_keys.clone()));
        let event = encrypted_registration_event(
            &user,
            &service_keys,
            serde_json::json!({ "token": token, "timezoneOffsetMinutes": 120 }),
        );

        handle_registration(&state, &event).await.unwrap();

        assert_eq!(
            redis_store::get_tokens_with_timezone_offsets(&pool, &user.public_key())
                .await
                .unwrap(),
            vec![(token.clone(), Some(120))]
        );

        redis_store::remove_token(&pool, &user.public_key(), &token)
            .await
            .unwrap();
    }

    /// A Live Activity test world: its own signer, service key and FCM token.
    struct LaFixture {
        pool: redis_store::RedisPool,
        state: AppState,
        user: Keys,
        service: Keys,
        fcm: String,
    }

    impl LaFixture {
        async fn new(enabled: bool) -> Self {
            let pool = test_redis_pool().await.expect("Redis required");
            let user = Keys::generate();
            let service = Keys::generate();
            let mut settings = crate::config::Settings::new().unwrap();
            settings.live_activity.enabled = enabled;
            let mut state = test_app_state(
                settings,
                pool.clone(),
                FcmClient::new_with_impl(Box::new(MockFcmSender::new())),
            );
            state.crypto_service = Some(CryptoService::new(service.clone()));
            let fcm = format!("synthetic-la-fcm-{}", user.public_key().to_hex());
            Self {
                pool,
                state,
                user,
                service,
                fcm,
            }
        }

        fn owner(&self) -> String {
            self.user.public_key().to_hex()
        }

        /// A signed, NIP-44-encrypted 3079 created at `at`.
        fn event(&self, payload: serde_json::Value, at: u64) -> Event {
            let encrypted = nostr_sdk::nips::nip44::encrypt(
                self.user.secret_key(),
                &self.service.public_key(),
                payload.to_string(),
                nostr_sdk::nips::nip44::Version::V2,
            )
            .unwrap();
            EventBuilder::new(Kind::from(KIND_REGISTRATION), encrypted)
                .custom_created_at(Timestamp::from(at))
                .tag(Tag::public_key(self.service.public_key()))
                .sign_with_keys(&self.user)
                .unwrap()
        }

        /// A 3079 carrying a valid `liveActivity` for this signer's post.
        fn la_event(&self, activity_token: &str, la_state: &str, at: u64) -> Event {
            let now = Timestamp::now().as_secs();
            self.event(
                serde_json::json!({
                    "token": self.fcm,
                    "notificationsAuthorized": true,
                    "liveActivity": la_object(&self.owner(), activity_token, la_state, now),
                }),
                at,
            )
        }

        async fn activity(&self, activity_token: &str) -> HashMap<String, String> {
            la_hash(&self.pool, &self.owner(), activity_token).await
        }

        async fn assert_device_not_registered(&self) {
            assert!(
                redis_store::get_tokens_for_pubkey(&self.pool, &self.user.public_key())
                    .await
                    .unwrap()
                    .is_empty(),
                "a Live Activity registration must never reach user_tokens"
            );
            let mut conn = self.pool.get().await.unwrap();
            let owner: Option<String> = redis::cmd("HGET")
                .arg("token_to_pubkey")
                .arg(&self.fcm)
                .query_async(&mut *conn)
                .await
                .unwrap();
            assert_eq!(owner, None, "token_to_pubkey must stay untouched");
            let order: bool = redis::cmd("EXISTS")
                .arg(order_key(&self.fcm))
                .query_async(&mut *conn)
                .await
                .unwrap();
            assert!(!order, "no device registration order stamp may be written");
        }
    }

    fn random_hex64() -> String {
        Keys::generate().public_key().to_hex()
    }

    fn la_object(
        owner_hex: &str,
        activity_token: &str,
        la_state: &str,
        now: u64,
    ) -> serde_json::Value {
        serde_json::json!({
            "activityPushToken": activity_token,
            "postCoordinate": format!("34236:{owner_hex}:post-{}", &activity_token[..8]),
            "postEventIds": [random_hex64()],
            "postedAt": now - 60,
            "windowEndsAt": now - 60 + 3600,
            "showFirstRunNote": false,
            "state": la_state,
        })
    }

    async fn la_hash(
        pool: &redis_store::RedisPool,
        owner: &str,
        activity_token: &str,
    ) -> HashMap<String, String> {
        let id = crate::live_activity::store::activity_id(owner, activity_token);
        let mut conn = pool.get().await.unwrap();
        redis::cmd("HGETALL")
            .arg(format!("live_activity:{id}"))
            .query_async(&mut *conn)
            .await
            .unwrap()
    }

    async fn la_job_score(pool: &redis_store::RedisPool, owner: &str, token: &str) -> Option<u64> {
        let id = crate::live_activity::store::activity_id(owner, token);
        let mut conn = pool.get().await.unwrap();
        redis::cmd("ZSCORE")
            .arg("live_activity_jobs")
            .arg(id)
            .query_async(&mut *conn)
            .await
            .unwrap()
    }

    fn now_ms() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
    }

    #[tokio::test]
    async fn live_activity_payload_never_registers_token_when_disabled() {
        for authorized in [false, true] {
            let f = LaFixture::new(false).await;
            let token = random_hex64();
            let now = Timestamp::now().as_secs();
            let event = f.event(
                serde_json::json!({
                    "token": f.fcm,
                    "notificationsAuthorized": authorized,
                    "liveActivity": la_object(&f.owner(), &token, "active", now),
                }),
                now,
            );
            handle_registration(&f.state, &event).await.unwrap();
            f.assert_device_not_registered().await;
            assert!(
                f.activity(&token).await.is_empty(),
                "flag off stores no active activity (authorized={authorized})"
            );
            assert_eq!(la_job_score(&f.pool, &f.owner(), &token).await, None);
        }
    }

    #[tokio::test]
    async fn live_activity_payload_never_registers_token_when_enabled() {
        for authorized in [false, true] {
            let f = LaFixture::new(true).await;
            let token = random_hex64();
            let now = Timestamp::now().as_secs();
            let event = f.event(
                serde_json::json!({
                    "token": f.fcm,
                    "notificationsAuthorized": authorized,
                    "liveActivity": la_object(&f.owner(), &token, "active", now),
                }),
                now,
            );
            handle_registration(&f.state, &event).await.unwrap();
            f.assert_device_not_registered().await;
        }
    }

    #[tokio::test]
    async fn active_registration_stores_and_schedules() {
        let f = LaFixture::new(true).await;
        let token = random_hex64();
        let now = Timestamp::now().as_secs();
        let cadence_ms = f.state.settings.live_activity.cadence_secs * 1000;
        let before = now_ms();
        handle_registration(&f.state, &f.la_event(&token, "active", now))
            .await
            .unwrap();
        let after = now_ms();

        let stored = f.activity(&token).await;
        assert_eq!(stored.get("state").map(String::as_str), Some("active"));
        assert_eq!(stored.get("owner"), Some(&f.owner()));
        assert_eq!(stored.get("fcm_token"), Some(&f.fcm));
        assert_eq!(stored.get("activity_token"), Some(&token));
        let due = la_job_score(&f.pool, &f.owner(), &token)
            .await
            .expect("an active activity is scheduled");
        assert!(
            (before + cadence_ms..=after + cadence_ms).contains(&due),
            "first update is due one cadence after registration: {due} not in [{}, {}]",
            before + cadence_ms,
            after + cadence_ms
        );
        f.assert_device_not_registered().await;
    }

    /// An activity first seen less than a cadence before its window ends is first
    /// due at the window's end, so its summary is not sent a cadence late.
    #[tokio::test]
    async fn late_first_registration_is_first_due_at_window_end() {
        let f = LaFixture::new(true).await;
        let token = random_hex64();
        let now = Timestamp::now().as_secs();
        let mut object = la_object(&f.owner(), &token, "active", now);
        let window_ends_at = now + 30;
        object["postedAt"] = serde_json::json!(window_ends_at - 3600);
        object["windowEndsAt"] = serde_json::json!(window_ends_at);
        let event = f.event(
            serde_json::json!({
                "token": f.fcm,
                "notificationsAuthorized": true,
                "liveActivity": object,
            }),
            now,
        );
        handle_registration(&f.state, &event).await.unwrap();

        assert_eq!(
            la_job_score(&f.pool, &f.owner(), &token).await,
            Some(window_ends_at * 1000)
        );
        f.assert_device_not_registered().await;
    }

    #[tokio::test]
    async fn ended_registration_from_other_pubkey_is_ignored() {
        let victim = LaFixture::new(true).await;
        let token = random_hex64();
        let now = Timestamp::now().as_secs();
        handle_registration(&victim.state, &victim.la_event(&token, "active", now - 10))
            .await
            .unwrap();

        // The attacker knows the activity token and signs an `ended` for its own post.
        let attacker = Keys::generate();
        let attacker_event = {
            let payload = serde_json::json!({
                "token": victim.fcm,
                "notificationsAuthorized": true,
                "liveActivity": la_object(&attacker.public_key().to_hex(), &token, "ended", now),
            });
            let encrypted = nostr_sdk::nips::nip44::encrypt(
                attacker.secret_key(),
                &victim.service.public_key(),
                payload.to_string(),
                nostr_sdk::nips::nip44::Version::V2,
            )
            .unwrap();
            EventBuilder::new(Kind::from(KIND_REGISTRATION), encrypted)
                .custom_created_at(Timestamp::from(now))
                .sign_with_keys(&attacker)
                .unwrap()
        };
        handle_registration(&victim.state, &attacker_event)
            .await
            .unwrap();

        let stored = victim.activity(&token).await;
        assert_eq!(stored.get("state").map(String::as_str), Some("active"));
        assert!(la_job_score(&victim.pool, &victim.owner(), &token)
            .await
            .is_some());
        assert!(
            redis_store::get_tokens_for_pubkey(&victim.pool, &attacker.public_key())
                .await
                .unwrap()
                .is_empty(),
            "the attacker's ended message must not register the token either"
        );
    }

    #[tokio::test]
    async fn active_from_other_pubkey_for_a_live_token_is_refused() {
        let victim = LaFixture::new(true).await;
        let token = random_hex64();
        let now = Timestamp::now().as_secs();
        handle_registration(&victim.state, &victim.la_event(&token, "active", now - 10))
            .await
            .unwrap();

        // The attacker learned the activity token and signs an `active` for its own post.
        let attacker = Keys::generate();
        let attacker_hex = attacker.public_key().to_hex();
        let attacker_event = {
            let payload = serde_json::json!({
                "token": format!("synthetic-la-fcm-{attacker_hex}"),
                "notificationsAuthorized": true,
                "liveActivity": la_object(&attacker_hex, &token, "active", now),
            });
            let encrypted = nostr_sdk::nips::nip44::encrypt(
                attacker.secret_key(),
                &victim.service.public_key(),
                payload.to_string(),
                nostr_sdk::nips::nip44::Version::V2,
            )
            .unwrap();
            EventBuilder::new(Kind::from(KIND_REGISTRATION), encrypted)
                .custom_created_at(Timestamp::from(now))
                .sign_with_keys(&attacker)
                .unwrap()
        };
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        {
            let _local = metrics::set_default_local_recorder(&recorder);
            handle_registration(&victim.state, &attacker_event)
                .await
                .unwrap();
        }
        handle.run_upkeep();
        let rendered = handle.render();
        assert!(
            rendered.contains(
                r#"push_live_activity_registrations_total{outcome="token_owned_elsewhere"} 1"#
            ),
            "{rendered}"
        );

        assert!(la_hash(&victim.pool, &attacker_hex, &token)
            .await
            .is_empty());
        assert_eq!(
            la_job_score(&victim.pool, &attacker_hex, &token).await,
            None
        );
        let stored = victim.activity(&token).await;
        assert_eq!(stored.get("state").map(String::as_str), Some("active"));
        assert_eq!(stored.get("fcm_token"), Some(&victim.fcm));
        assert!(la_job_score(&victim.pool, &victim.owner(), &token)
            .await
            .is_some());
    }

    #[tokio::test]
    async fn invalid_live_activity_is_dropped_not_registered() {
        let f = LaFixture::new(true).await;
        let token = random_hex64();
        let now = Timestamp::now().as_secs();
        let mut obj = la_object(&f.owner(), &token, "active", now);
        obj["postEventIds"] = serde_json::json!([]);
        let event = f.event(
            serde_json::json!({"token": f.fcm, "notificationsAuthorized": true, "liveActivity": obj}),
            now,
        );
        handle_registration(&f.state, &event).await.unwrap();
        f.assert_device_not_registered().await;
        assert!(f.activity(&token).await.is_empty());

        // A notificationsAuthorized flag without any liveActivity object is dropped too.
        let event = f.event(
            serde_json::json!({"token": f.fcm, "notificationsAuthorized": false}),
            now,
        );
        handle_registration(&f.state, &event).await.unwrap();
        f.assert_device_not_registered().await;
    }

    #[tokio::test]
    async fn replayed_active_after_ended_is_ignored() {
        let f = LaFixture::new(true).await;
        let token = random_hex64();
        let now = Timestamp::now().as_secs();
        let active = f.la_event(&token, "active", now - 20);
        handle_registration(&f.state, &active).await.unwrap();
        handle_registration(&f.state, &f.la_event(&token, "ended", now - 10))
            .await
            .unwrap();
        assert_eq!(
            f.activity(&token).await.get("state").map(String::as_str),
            Some("ended")
        );

        // Startup replay delivers the original active again.
        handle_registration(&f.state, &active).await.unwrap();
        let stored = f.activity(&token).await;
        assert_eq!(stored.get("state").map(String::as_str), Some("ended"));
        assert_eq!(stored.get("fcm_token"), None, "a tombstone holds no token");
        assert_eq!(la_job_score(&f.pool, &f.owner(), &token).await, None);
        f.assert_device_not_registered().await;
    }

    #[tokio::test]
    async fn expired_window_is_ignored() {
        let f = LaFixture::new(true).await;
        let token = random_hex64();
        let now = Timestamp::now().as_secs();
        let mut obj = la_object(&f.owner(), &token, "active", now);
        obj["postedAt"] = serde_json::json!(now - 4000);
        obj["windowEndsAt"] = serde_json::json!(now - 400);
        let event = f.event(
            serde_json::json!({"token": f.fcm, "notificationsAuthorized": true, "liveActivity": obj}),
            now,
        );
        handle_registration(&f.state, &event).await.unwrap();
        assert!(f.activity(&token).await.is_empty());
        assert_eq!(la_job_score(&f.pool, &f.owner(), &token).await, None);
        f.assert_device_not_registered().await;
    }

    #[tokio::test]
    async fn out_of_window_event_is_ignored() {
        let f = LaFixture::new(true).await;
        let now = Timestamp::now().as_secs();
        for at in [
            now - REPLAY_HORIZON_SECS - 10,
            now + CONTROL_EVENT_FUTURE_SKEW_SECS + 10,
        ] {
            let token = random_hex64();
            handle_registration(&f.state, &f.la_event(&token, "ended", at))
                .await
                .unwrap();
            assert!(
                f.activity(&token).await.is_empty(),
                "an event at {at} is outside the accepted window"
            );
        }
        f.assert_device_not_registered().await;
    }

    #[tokio::test]
    async fn plain_registration_unchanged() {
        for enabled in [false, true] {
            let f = LaFixture::new(enabled).await;
            let now = Timestamp::now().as_secs();
            handle_registration(&f.state, &f.event(serde_json::json!({"token": f.fcm}), now))
                .await
                .unwrap();
            assert_eq!(
                redis_store::get_tokens_for_pubkey(&f.pool, &f.user.public_key())
                    .await
                    .unwrap(),
                vec![f.fcm.clone()]
            );
            redis_store::remove_token(&f.pool, &f.user.public_key(), &f.fcm)
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn null_live_activity_never_registers_token() {
        for enabled in [false, true] {
            let f = LaFixture::new(enabled).await;
            let now = Timestamp::now().as_secs();
            let event = f.event(
                serde_json::json!({"token": f.fcm, "liveActivity": null}),
                now,
            );
            handle_registration(&f.state, &event).await.unwrap();
            f.assert_device_not_registered().await;
        }
    }

    #[tokio::test]
    async fn ended_is_processed_while_disabled() {
        let mut f = LaFixture::new(false).await;
        let token = random_hex64();
        let now = Timestamp::now().as_secs();
        handle_registration(&f.state, &f.la_event(&token, "ended", now - 10))
            .await
            .unwrap();
        let stored = f.activity(&token).await;
        assert_eq!(
            stored.get("state").map(String::as_str),
            Some("ended"),
            "an ended registration is tombstoned even with the flag off"
        );

        // Re-enabling never resumes the activity the person ended.
        f.state.settings.live_activity.enabled = true;
        handle_registration(&f.state, &f.la_event(&token, "active", now - 5))
            .await
            .unwrap();
        assert_eq!(
            f.activity(&token).await.get("state").map(String::as_str),
            Some("ended")
        );
        assert_eq!(la_job_score(&f.pool, &f.owner(), &token).await, None);
        f.assert_device_not_registered().await;
    }

    #[tokio::test]
    async fn coordinate_of_another_author_is_dropped() {
        let f = LaFixture::new(true).await;
        let token = random_hex64();
        let other = random_hex64();
        let now = Timestamp::now().as_secs();
        let event = f.event(
            serde_json::json!({
                "token": f.fcm,
                "notificationsAuthorized": true,
                "liveActivity": la_object(&other, &token, "active", now),
            }),
            now,
        );
        handle_registration(&f.state, &event).await.unwrap();
        assert!(f.activity(&token).await.is_empty());
        assert!(la_hash(&f.pool, &other, &token).await.is_empty());
        f.assert_device_not_registered().await;
    }

    #[tokio::test]
    async fn ended_before_active_from_relay_never_starts() {
        let f = LaFixture::new(true).await;
        let token = random_hex64();
        let now = Timestamp::now().as_secs();
        let active = f.la_event(&token, "active", now - 20);
        let ended = f.la_event(&token, "ended", now - 10);
        handle_registration(&f.state, &ended).await.unwrap();
        handle_registration(&f.state, &active).await.unwrap();
        let stored = f.activity(&token).await;
        assert_eq!(stored.get("state").map(String::as_str), Some("ended"));
        assert_eq!(la_job_score(&f.pool, &f.owner(), &token).await, None);
        f.assert_device_not_registered().await;
    }

    #[test]
    fn test_is_event_too_old() {
        // Create a recent event
        let keys = Keys::generate();
        let recent_event = EventBuilder::text_note("test")
            .sign_with_keys(&keys)
            .unwrap();
        assert!(!is_event_too_old(&recent_event));

        // Create an old event (would need to mock timestamp)
        // This is a basic smoke test
    }

    #[test]
    fn test_format_short_npub() {
        let sk =
            SecretKey::from_hex("0000000000000000000000000000000000000000000000000000000000000001")
                .unwrap();
        let keys = Keys::new(sk);
        let short = format_short_npub(&keys.public_key());
        assert!(short.starts_with("npub"));
        assert!(short.ends_with("..."));
        assert!(short.len() <= 15); // "npub" + 8 chars + "..."
    }

    #[test]
    fn test_truncate_string() {
        assert_eq!(truncate_string("hello", 10), "hello");
        assert_eq!(truncate_string("hello world!", 5), "hello...");
        assert_eq!(truncate_string("", 5), "");
    }

    // =========================================================================
    // Recipient Finding Tests
    // =========================================================================

    #[test]
    fn test_find_reaction_recipients_with_p_tag() {
        let sender = Keys::generate();
        let target = Keys::generate();

        // Create a reaction event with p-tag pointing to target
        let event = EventBuilder::new(Kind::Reaction, "+")
            .tag(Tag::public_key(target.public_key()))
            .tag(Tag::event(EventId::all_zeros()))
            .sign_with_keys(&sender)
            .unwrap();

        let recipients = find_reaction_recipients(&event);
        assert_eq!(recipients.len(), 1);
        assert_eq!(recipients[0], target.public_key());
    }

    #[test]
    fn test_find_reaction_recipients_no_p_tag() {
        let sender = Keys::generate();

        // Create a reaction without p-tag (malformed)
        let event = EventBuilder::new(Kind::Reaction, "+")
            .tag(Tag::event(EventId::all_zeros()))
            .sign_with_keys(&sender)
            .unwrap();

        let recipients = find_reaction_recipients(&event);
        assert!(recipients.is_empty());
    }

    #[test]
    fn test_find_repost_recipients() {
        let sender = Keys::generate();
        let original_author = Keys::generate();

        // Kind 16 repost with p-tag to original author
        let event = EventBuilder::new(Kind::from(16), "")
            .tag(Tag::public_key(original_author.public_key()))
            .tag(Tag::event(EventId::all_zeros()))
            .sign_with_keys(&sender)
            .unwrap();

        let recipients = find_repost_recipients(&event);
        assert_eq!(recipients.len(), 1);
        assert_eq!(recipients[0], original_author.public_key());
    }

    #[test]
    fn test_find_mentioned_pubkeys_multiple() {
        let sender = Keys::generate();
        let user1 = Keys::generate();
        let user2 = Keys::generate();
        let user3 = Keys::generate();

        let event = EventBuilder::text_note("Mentioning several people")
            .tag(Tag::public_key(user1.public_key()))
            .tag(Tag::public_key(user2.public_key()))
            .tag(Tag::public_key(user3.public_key()))
            .sign_with_keys(&sender)
            .unwrap();

        let pubkeys = find_mentioned_pubkeys(&event);
        assert_eq!(pubkeys.len(), 3);
    }

    #[test]
    fn test_video_notification_resolves_mentions_with_mention_type() {
        let sender = Keys::generate();
        let mentioned1 = Keys::generate();
        let mentioned2 = Keys::generate();

        let event = EventBuilder::new(Kind::from(34236), "inspired video")
            .tag(Tag::identifier("video-id"))
            .tag(Tag::public_key(mentioned1.public_key()))
            .tag(Tag::public_key(mentioned2.public_key()))
            .sign_with_keys(&sender)
            .unwrap();

        let targets = video_mention_targets(&event);

        assert_eq!(targets.len(), 2);
        assert!(targets
            .iter()
            .all(|t| t.notification_type == NotificationType::Mention));
        assert_eq!(NotificationType::Mention.display_name(), "mention");
        let recipients: Vec<PublicKey> = targets.iter().map(|t| t.recipient).collect();
        assert!(recipients.contains(&mentioned1.public_key()));
        assert!(recipients.contains(&mentioned2.public_key()));
    }

    #[test]
    fn test_video_notification_skips_self_reference() {
        let sender = Keys::generate();
        let event = EventBuilder::new(Kind::from(34236), "self-tagged video")
            .tag(Tag::identifier("video-id"))
            .tag(Tag::public_key(sender.public_key()))
            .sign_with_keys(&sender)
            .unwrap();

        assert!(video_mention_targets(&event).is_empty());
    }

    /// Build a `d=notify` list event tagging `creators`.
    fn notify_list_event(author: &Keys, creators: &[PublicKey]) -> Event {
        notify_list_event_at(author, creators, Timestamp::now())
    }

    /// Build a `d=notify` list event with an explicit `created_at`, for
    /// tests that need a list published before or after a given instant.
    fn notify_list_event_at(author: &Keys, creators: &[PublicKey], created_at: Timestamp) -> Event {
        let mut builder =
            EventBuilder::new(Kind::from(30000), "").tag(Tag::identifier(NOTIFY_LIST_D_TAG));
        for creator in creators {
            builder = builder.tag(Tag::public_key(*creator));
        }
        builder
            .custom_created_at(created_at)
            .sign_with_keys(author)
            .unwrap()
    }

    #[test]
    fn test_collect_notify_creators_reads_p_tags_in_order() {
        let author = Keys::generate();
        let first = Keys::generate().public_key();
        let second = Keys::generate().public_key();

        let event = notify_list_event(&author, &[first, second]);

        assert_eq!(collect_notify_creators(&event, 1000), vec![first, second]);
    }

    #[test]
    fn test_collect_notify_creators_deduplicates() {
        let author = Keys::generate();
        let creator = Keys::generate().public_key();

        let event = notify_list_event(&author, &[creator, creator, creator]);

        assert_eq!(collect_notify_creators(&event, 1000), vec![creator]);
    }

    #[test]
    fn test_collect_notify_creators_drops_self_reference() {
        let author = Keys::generate();
        let other = Keys::generate().public_key();

        let event = notify_list_event(&author, &[author.public_key(), other]);

        assert_eq!(
            collect_notify_creators(&event, 1000),
            vec![other],
            "belling yourself is meaningless"
        );
    }

    #[test]
    fn test_collect_notify_creators_handles_empty_list() {
        let author = Keys::generate();

        let event = notify_list_event(&author, &[]);

        assert!(
            collect_notify_creators(&event, 1000).is_empty(),
            "an empty list is legitimate, not malformed"
        );
    }

    #[test]
    fn test_collect_notify_creators_truncates_at_the_cap() {
        let author = Keys::generate();
        let creators: Vec<PublicKey> = (0..5).map(|_| Keys::generate().public_key()).collect();

        let event = notify_list_event(&author, &creators);
        let collected = collect_notify_creators(&event, 3);

        // Redis is single-threaded and the diff runs in one Lua script, so an
        // unbounded list would let one user stall the instance.
        assert_eq!(collected.len(), 3);
        assert_eq!(collected, creators[..3].to_vec(), "tag order is preserved");
    }

    #[test]
    fn test_collect_notify_creators_counts_unique_against_the_cap() {
        let author = Keys::generate();
        let a = Keys::generate().public_key();
        let b = Keys::generate().public_key();

        // Duplicates must not consume cap budget, or a list padded with repeats
        // would starve the real entries behind it.
        let event = notify_list_event(&author, &[a, a, a, b]);

        assert_eq!(collect_notify_creators(&event, 2), vec![a, b]);
    }

    /// Build a `d=notify` list event tagging `creators` and `series`, with an
    /// explicit `created_at`, for tests that need both halves of the list.
    fn notify_list_event_with_series_at(
        author: &Keys,
        creators: &[PublicKey],
        series: &[String],
        created_at: Timestamp,
    ) -> Event {
        let mut builder =
            EventBuilder::new(Kind::from(30000), "").tag(Tag::identifier(NOTIFY_LIST_D_TAG));
        for creator in creators {
            builder = builder.tag(Tag::public_key(*creator));
        }
        for coordinate in series {
            builder = builder.tag(Tag::custom(TagKind::a(), [coordinate]));
        }
        builder
            .custom_created_at(created_at)
            .sign_with_keys(author)
            .unwrap()
    }

    #[test]
    fn test_new_post_copy_has_required_non_empty_body() {
        let (title, body) = new_post_copy("Alice");

        assert_eq!(title, "New vine");
        assert_eq!(body, "Alice posted a new vine");
        assert!(
            !body.trim().is_empty(),
            "mobile silently drops foreground pushes without a body"
        );
    }

    #[test]
    fn test_deliverable_targets_drops_the_author() {
        let author = Keys::generate().public_key();
        let other = Keys::generate().public_key();

        // A self-reaction p-tags its own sender, so the author arrives as a
        // recipient. Dropping them here rather than mid-loop keeps a self-only
        // event from resolving an event-scoped copy it cannot use.
        let targets = deliverable_targets(
            vec![
                NotificationTarget {
                    recipient: author,
                    notification_type: NotificationType::Like,
                },
                NotificationTarget {
                    recipient: other,
                    notification_type: NotificationType::Like,
                },
            ],
            &author,
        );

        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].recipient, other);
    }

    #[test]
    fn test_deliverable_targets_empties_a_self_only_event() {
        let author = Keys::generate().public_key();

        let targets = deliverable_targets(
            vec![NotificationTarget {
                recipient: author,
                notification_type: NotificationType::Repost,
            }],
            &author,
        );

        assert!(
            targets.is_empty(),
            "a self-only event must resolve to nothing deliverable"
        );
    }

    #[test]
    fn test_only_body_rendering_types_need_the_event_content() {
        // The content parse is skipped when no target renders the body, so this
        // has to stay in step with the arms of `create_fcm_payload` that call
        // `formatted_content()`. A type added to one and not the other silently
        // downgrades that push to raw, unparsed content.
        assert!(renders_event_content(NotificationType::Comment));
        assert!(renders_event_content(NotificationType::Mention));

        assert!(!renders_event_content(NotificationType::Like));
        assert!(!renders_event_content(NotificationType::Repost));
        assert!(!renders_event_content(NotificationType::DirectMessage));
        assert!(!renders_event_content(NotificationType::NewPost));
    }

    #[test]
    fn test_needs_content_is_decided_over_the_whole_target_list() {
        // The copy resolves on whichever recipient clears the gates first, which
        // need not be one that renders the body. Deciding `needs_content` from
        // the full list keeps that ordering from silently downgrading a mention
        // to raw, unparsed content.
        let bell_first = LazyEventData::for_targets(&[
            NotificationTarget {
                recipient: Keys::generate().public_key(),
                notification_type: NotificationType::NewPost,
            },
            NotificationTarget {
                recipient: Keys::generate().public_key(),
                notification_type: NotificationType::Mention,
            },
        ]);
        assert!(bell_first.needs_content);

        let bells_only = LazyEventData::for_targets(&[NotificationTarget {
            recipient: Keys::generate().public_key(),
            notification_type: NotificationType::NewPost,
        }]);
        assert!(!bells_only.needs_content);
    }

    /// The summary must report a failure as a failure. Counting only pruned
    /// tokens meant a total outage — bad credentials, FCM 5xx, timeouts —
    /// logged `failed_count=0`, which reads as "nothing went wrong" in the
    /// first logs an operator checks. Reproduced live against a local relay.
    #[test]
    fn every_send_error_counts_as_a_failure_not_just_prunable_ones() {
        use crate::fcm_sender::FcmError;
        use std::time::Duration;

        assert_eq!(classify_send_outcome(&Ok(())), SendOutcome::Delivered);

        // A dead token is BOTH a failure and a prune.
        assert_eq!(
            classify_send_outcome(&Err(FcmError::TokenNotRegistered)),
            SendOutcome::FailedAndPrune
        );

        // Everything else is a failure and must not prune the token.
        for error in [
            FcmError::Unauthorized("bad credentials".into()),
            FcmError::InternalError,
            FcmError::RetryableInternal(Duration::from_secs(30)),
            FcmError::InvalidRequest("quota exceeded".into()),
            FcmError::InternalRequest("timed out".into()),
            FcmError::Unknown {
                code: 418,
                hint: None,
            },
        ] {
            assert_eq!(
                classify_send_outcome(&Err(error.clone())),
                SendOutcome::Failed,
                "{error:?} must count as failed and must not prune"
            );
        }
    }

    #[tokio::test]
    async fn test_a_recipient_without_tokens_never_resolves_the_event_copy() {
        // The regression this guards is a throughput one, but the observable
        // fact is binary: did the event pay for its copy at all? With no mention
        // parser configured the resolve is free, so this asserts *whether* it
        // happened, not what it cost. In production it costs a Redis GET and,
        // on a cache miss, a relay round trip that is never negatively cached.
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let author = Keys::generate();
        let recipient = Keys::generate().public_key();
        let state = test_app_state(
            crate::config::Settings::new().unwrap(),
            pool.clone(),
            FcmClient::new_with_impl(Box::new(MockFcmSender::new())),
        );
        let event = EventBuilder::text_note("hello")
            .tag(Tag::public_key(recipient))
            .sign_with_keys(&author)
            .unwrap();

        let copy = LazyEventData::for_targets(&[NotificationTarget {
            recipient,
            notification_type: NotificationType::Mention,
        }]);
        send_notification_to_user(
            &state,
            &event,
            &recipient,
            NotificationType::Mention,
            &copy,
            CancellationToken::new(),
        )
        .await
        .unwrap();

        assert!(
            copy.cell.get().is_none(),
            "an event with no deliverable recipient must not resolve its copy"
        );
    }

    #[tokio::test]
    async fn test_a_delivered_push_resolves_the_event_copy() {
        // The other half of the pair: deferring must not skip the resolve for a
        // recipient that does get a push.
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let author = Keys::generate();
        let recipient = Keys::generate();
        let fcm_token = format!("lazy-copy-{}", recipient.public_key().to_hex());
        add_awake_test_token(&pool, &recipient.public_key(), &fcm_token)
            .await
            .unwrap();

        let mock_sender = MockFcmSender::new();
        let state = test_app_state(
            crate::config::Settings::new().unwrap(),
            pool.clone(),
            FcmClient::new_with_impl(Box::new(mock_sender.clone())),
        );
        let event = EventBuilder::text_note("hello")
            .tag(Tag::public_key(recipient.public_key()))
            .sign_with_keys(&author)
            .unwrap();

        let copy = LazyEventData::for_targets(&[NotificationTarget {
            recipient: recipient.public_key(),
            notification_type: NotificationType::Mention,
        }]);
        send_notification_to_user(
            &state,
            &event,
            &recipient.public_key(),
            NotificationType::Mention,
            &copy,
            CancellationToken::new(),
        )
        .await
        .unwrap();

        assert_eq!(mock_sender.get_sent_messages().len(), 1);
        assert_eq!(
            copy.cell.get().map(|c| c.sender_name.as_str()),
            Some(format_short_npub(&author.public_key()).as_str()),
            "a delivered push resolves the copy the payload is built from"
        );

        redis_store::remove_token(&pool, &recipient.public_key(), &fcm_token)
            .await
            .unwrap();
    }

    /// The sweep in `cleanup_stale_tokens` reads this score and nothing else.
    /// Documented in AGENTS.md; the constant is private to `redis_store`.
    async fn staleness_score(pool: &redis_store::RedisPool, token: &str) -> Option<u64> {
        let mut conn = pool.get().await.unwrap();
        let score: Option<f64> = redis::cmd("ZSCORE")
            .arg("stale_tokens")
            .arg(token)
            .query_async(&mut *conn)
            .await
            .unwrap();
        score.map(|s| s as u64)
    }

    async fn backdate_staleness_score(pool: &redis_store::RedisPool, token: &str, score: u64) {
        let mut conn = pool.get().await.unwrap();
        redis::cmd("ZADD")
            .arg("stale_tokens")
            .arg(score)
            .arg(token)
            .query_async::<i64>(&mut *conn)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn test_a_delivered_push_refreshes_the_tokens_staleness_score() {
        // A device that keeps receiving pushes is by definition not stale, so
        // the sweep must not delete it 90 days after its last *registration*.
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let author = Keys::generate();
        let recipient = Keys::generate();
        let fcm_token = format!("staleness-live-{}", recipient.public_key().to_hex());
        add_awake_test_token(&pool, &recipient.public_key(), &fcm_token)
            .await
            .unwrap();

        let registered_at = Timestamp::now().as_secs() - 80 * 24 * 60 * 60;
        backdate_staleness_score(&pool, &fcm_token, registered_at).await;

        let mock_sender = MockFcmSender::new();
        let state = test_app_state(
            crate::config::Settings::new().unwrap(),
            pool.clone(),
            FcmClient::new_with_impl(Box::new(mock_sender.clone())),
        );
        let event = EventBuilder::text_note("hello")
            .tag(Tag::public_key(recipient.public_key()))
            .sign_with_keys(&author)
            .unwrap();

        send_notification_to_user(
            &state,
            &event,
            &recipient.public_key(),
            NotificationType::Mention,
            &test_copy(),
            CancellationToken::new(),
        )
        .await
        .unwrap();

        assert_eq!(mock_sender.get_sent_messages().len(), 1);
        let score = staleness_score(&pool, &fcm_token)
            .await
            .expect("a delivered token stays tracked");
        assert!(
            score > registered_at,
            "a delivered push left the token at its registration score ({score}), \
             so the sweep still measures age rather than inactivity"
        );

        redis_store::remove_token(&pool, &recipient.public_key(), &fcm_token)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn test_a_failed_send_leaves_the_staleness_score_alone() {
        // Only a delivered push is evidence the device is alive. An auth
        // failure or an FCM outage says nothing about the token, and treating
        // it as activity would keep dead tokens alive forever.
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let author = Keys::generate();
        let recipient = Keys::generate();
        let fcm_token = format!("staleness-failed-{}", recipient.public_key().to_hex());
        add_awake_test_token(&pool, &recipient.public_key(), &fcm_token)
            .await
            .unwrap();

        let registered_at = Timestamp::now().as_secs() - 80 * 24 * 60 * 60;
        backdate_staleness_score(&pool, &fcm_token, registered_at).await;

        let mock_sender = MockFcmSender::new();
        mock_sender.set_error_for_token(
            &fcm_token,
            FcmError::Unauthorized("credentials rejected".to_string()),
        );
        let state = test_app_state(
            crate::config::Settings::new().unwrap(),
            pool.clone(),
            FcmClient::new_with_impl(Box::new(mock_sender.clone())),
        );
        let event = EventBuilder::text_note("hello")
            .tag(Tag::public_key(recipient.public_key()))
            .sign_with_keys(&author)
            .unwrap();

        send_notification_to_user(
            &state,
            &event,
            &recipient.public_key(),
            NotificationType::Mention,
            &test_copy(),
            CancellationToken::new(),
        )
        .await
        .unwrap();

        assert_eq!(
            staleness_score(&pool, &fcm_token).await,
            Some(registered_at),
            "a failed send must not count as proof the device is alive"
        );

        redis_store::remove_token(&pool, &recipient.public_key(), &fcm_token)
            .await
            .unwrap();
    }

    #[test]
    fn test_payload_uses_the_event_scoped_sender_name() {
        let author = Keys::generate();
        let recipient = Keys::generate().public_key();
        let event = EventBuilder::new(Kind::from(KIND_VIDEO), "a new vine")
            .tag(Tag::identifier("hoisted-sender"))
            .sign_with_keys(&author)
            .unwrap();
        let copy = EventScopedCopy {
            sender_name: "Alice".to_string(),
            formatted_content: None,
        };

        let payload =
            create_fcm_payload(&event, &recipient, NotificationType::NewPost, &copy, None);
        let data = payload.data.expect("data-only payload");

        // The name resolved once for the event reaches the per-recipient push.
        assert_eq!(data.get("senderName"), Some(&"Alice".to_string()));
        assert_eq!(data.get("title"), Some(&"New vine".to_string()));
        assert_eq!(
            data.get("body"),
            Some(&"Alice posted a new vine".to_string())
        );
    }

    #[test]
    fn test_direct_message_payload_is_contentless_and_senderless() {
        let wrapper = Keys::generate();
        let recipient = Keys::generate().public_key();
        let encrypted_content = "private-ciphertext-must-not-leak";
        let event = EventBuilder::new(Kind::from(1059), encrypted_content)
            .tag(Tag::public_key(recipient))
            .sign_with_keys(&wrapper)
            .unwrap();
        let copy = EventScopedCopy {
            sender_name: "ephemeral wrapper author".to_string(),
            formatted_content: Some(encrypted_content.to_string()),
        };

        let payload = create_fcm_payload(
            &event,
            &recipient,
            NotificationType::DirectMessage,
            &copy,
            None,
        );
        let data = payload.data.expect("data-only payload");

        assert_eq!(data.get("type"), Some(&"directMessage".to_string()));
        assert_eq!(data.get("title"), Some(&"New message".to_string()));
        assert_eq!(
            data.get("body"),
            Some(&"You have a new message".to_string())
        );
        assert!(!data.contains_key("senderPubkey"));
        assert!(!data.contains_key("senderName"));
        assert!(!data.contains_key("timestamp"));
        assert!(!data.values().any(|value| value.contains(encrypted_content)));
        assert!(!data
            .values()
            .any(|value| value.contains(&event.pubkey.to_hex())));
    }

    #[test]
    fn test_internal_direct_message_payload_matches_the_documented_contract() {
        let recipient = Keys::generate().public_key();
        let event_id =
            EventId::from_hex("1111111111111111111111111111111111111111111111111111111111111111")
                .unwrap();

        let payload = create_direct_message_payload(event_id, &recipient);
        let data = payload.data.expect("data-only payload");

        assert_eq!(data.get("type"), Some(&"directMessage".to_string()));
        assert_eq!(data.get("eventId"), Some(&event_id.to_hex()));
        assert_eq!(data.get("eventKind"), Some(&"1059".to_string()));
        assert_eq!(data.get("receiverPubkey"), Some(&recipient.to_hex()));
        for omitted in [
            "senderPubkey",
            "senderName",
            "timestamp",
            "referencedEventId",
            "referencedAddress",
            "referencedKind",
            "referencedAuthorPubkey",
            "referencedDTag",
        ] {
            assert!(!data.contains_key(omitted), "{omitted} must stay omitted");
        }
    }

    struct PreferenceIngress {
        state: Arc<AppState>,
        owner: Keys,
        service: Keys,
    }

    impl PreferenceIngress {
        async fn new() -> Self {
            let service = Keys::generate();
            let mut state = test_app_state(
                crate::config::Settings::new().unwrap(),
                test_redis_pool().await.expect("Redis required"),
                FcmClient::new_with_impl(Box::new(MockFcmSender::new())),
            );
            state.service_keys = Some(service.clone());
            state.crypto_service = Some(CryptoService::new(service.clone()));
            Self {
                state: Arc::new(state),
                owner: Keys::generate(),
                service,
            }
        }

        fn preference(&self, at: u64, enabled: bool) -> Event {
            let payload = serde_json::json!({
                "kinds": if enabled { vec![7, 1059] } else { vec![7] },
                "campaignsEnabled": enabled,
            });
            let ciphertext = nostr_sdk::nips::nip44::encrypt(
                self.owner.secret_key(),
                &self.service.public_key(),
                payload.to_string(),
                nostr_sdk::nips::nip44::Version::V2,
            )
            .unwrap();
            EventBuilder::new(Kind::from(KIND_PREFERENCES_UPDATE), ciphertext)
                .custom_created_at(Timestamp::from_secs(at))
                .tag(Tag::public_key(self.service.public_key()))
                .sign_with_keys(&self.owner)
                .unwrap()
        }

        async fn ingest(&self, events: Vec<(Event, EventContext)>) {
            let (tx, rx) = tokio::sync::mpsc::channel(events.len());
            for (event, context) in events {
                tx.send((Box::new(event), context)).await.unwrap();
            }
            drop(tx);
            run(self.state.clone(), rx, CancellationToken::new())
                .await
                .unwrap();
        }

        async fn assert_choice(&self, enabled: bool) {
            let owner = self.owner.public_key().to_hex();
            let mut conn = self.state.redis_pool.get().await.unwrap();
            let raw: Option<String> = redis::cmd("GET")
                .arg(preferences::build_preferences_key(&owner))
                .query_async(&mut *conn)
                .await
                .unwrap();
            assert_eq!(preferences::explicit_dm_consent(raw.as_deref()), enabled);
            assert_eq!(
                preferences::campaign_consent_enabled(&self.state.redis_pool, &owner)
                    .await
                    .unwrap(),
                enabled
            );
        }
    }

    #[tokio::test]
    async fn preference_ingress_preserves_the_newest_opt_out_and_breaks_timestamp_ties() {
        use EventContext::{Historical, Live};
        let fixture = PreferenceIngress::new().await;
        let now = Timestamp::now().as_secs();
        fixture
            .ingest(vec![(
                fixture.preference(now + CONTROL_EVENT_FUTURE_SKEW_SECS + 3_600, true),
                Live,
            )])
            .await;
        fixture.assert_choice(false).await;
        fixture
            .ingest(vec![
                (fixture.preference(now - 1, false), Live),
                (fixture.preference(now - 2, true), Historical),
            ])
            .await;
        fixture.assert_choice(false).await;

        let allow = fixture.preference(now, true);
        let deny = fixture.preference(now, false);
        let allow_wins = allow.id < deny.id;
        let (winner, loser) = if allow_wins {
            (allow, deny)
        } else {
            (deny, allow)
        };
        fixture
            .ingest(vec![(loser.clone(), Live), (winner.clone(), Historical)])
            .await;
        fixture.assert_choice(allow_wins).await;
        fixture
            .ingest(vec![(winner, Historical), (loser, Historical)])
            .await;
        fixture.assert_choice(allow_wins).await;
    }

    #[tokio::test]
    async fn preference_ingress_retries_the_same_id_after_a_storage_failure() {
        use EventContext::{Historical, Live};
        let fixture = PreferenceIngress::new().await;
        let pool = &fixture.state.redis_pool;
        let owner = fixture.owner.public_key().to_hex();
        let preference = fixture.preference(Timestamp::now().as_secs(), true);
        let version = format!("user_preference_version:{owner}");
        let mut conn = pool.get().await.unwrap();
        // Wrong-type version state makes the atomic Redis write fail before it can commit.
        let _: () = redis::cmd("LPUSH")
            .arg(&version)
            .arg("invalid")
            .query_async(&mut *conn)
            .await
            .unwrap();
        fixture.ingest(vec![(preference.clone(), Live)]).await;
        fixture.assert_choice(false).await;
        let _: () = redis::cmd("DEL")
            .arg(version)
            .query_async(&mut *conn)
            .await
            .unwrap();
        // Previous releases could have left this marker before their preference write failed.
        let _: () = redis::cmd("SET")
            .arg(format!("dedup:{}", preference.id.to_hex()))
            .arg("1")
            .query_async(&mut *conn)
            .await
            .unwrap();
        fixture.ingest(vec![(preference, Historical)]).await;
        fixture.assert_choice(true).await;
    }

    #[tokio::test]
    async fn a_failed_preference_write_during_replay_keeps_contact_alerts_closed() {
        let fixture = PreferenceIngress::new().await;
        let readiness = fixture.state.fcm_client.contact_readiness();
        let owner = fixture.owner.public_key().to_hex();
        let preference = fixture.preference(Timestamp::now().as_secs(), true);
        let version = format!("user_preference_version:{owner}");
        let mut conn = fixture.state.redis_pool.get().await.unwrap();
        // Wrong-type version state makes the atomic Redis write fail.
        let _: () = redis::cmd("LPUSH")
            .arg(&version)
            .arg("invalid")
            .query_async(&mut *conn)
            .await
            .unwrap();
        let cancel = CancellationToken::new();
        let wait = |generation| {
            let readiness = readiness.clone();
            let cancel = cancel.clone();
            async move {
                tokio::time::timeout(
                    Duration::from_secs(5),
                    readiness.wait_batch(generation, &cancel),
                )
                .await
                .expect("the replayed event is acknowledged")
            }
        };

        let generation = readiness.invalidate();
        assert!(readiness.begin_batch(generation, 1));
        fixture
            .ingest(vec![(
                preference.clone(),
                EventContext::PreferenceReplay(generation),
            )])
            .await;
        assert!(
            !wait(generation).await,
            "the failed write is acknowledged as failed"
        );
        assert!(!readiness.complete(generation));
        assert!(!readiness.is_ready());

        // Once storage recovers, the same event applies and readiness opens.
        let _: () = redis::cmd("DEL")
            .arg(&version)
            .query_async(&mut *conn)
            .await
            .unwrap();
        assert!(readiness.begin_batch(generation, 1));
        fixture
            .ingest(vec![(
                preference,
                EventContext::PreferenceReplay(generation),
            )])
            .await;
        assert!(wait(generation).await);
        assert!(readiness.complete(generation));
    }

    #[tokio::test]
    async fn direct_message_requires_current_account_consent_and_capable_registration() {
        let pool = test_redis_pool().await.expect("Redis required");
        let user = Keys::generate();
        let other = Keys::generate();
        let service = Keys::generate();
        let owner = user.public_key();
        let first = format!("dm-one-{}", owner.to_hex());
        let second = format!("dm-two-{}", owner.to_hex());
        let mock = MockFcmSender::new();
        let mut state = test_app_state(
            crate::config::Settings::new().unwrap(),
            pool.clone(),
            FcmClient::new_with_impl(Box::new(mock.clone())),
        );
        state.crypto_service = Some(CryptoService::new(service.clone()));
        let offset = awake_test_offset();
        let register = async |keys: &Keys, device: &str, advertised: serde_json::Value| {
            let mut payload = serde_json::json!({"token": device, "timezoneOffsetMinutes": offset});
            if !advertised.is_null() {
                payload["directMessageRouting"] = advertised;
            }
            let event = encrypted_registration_event(keys, &service, payload);
            handle_registration(&state, &event).await.unwrap();
            event
        };
        let send = async |id: u64, recipient: &PublicKey| {
            send_direct_message_notification(
                &state,
                test_event_id(id),
                recipient,
                DirectMessageKind::ModerationNotice,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        };
        let choose = async |recipient: &PublicKey, kinds: Vec<u16>| {
            preferences::set_user_preferences(
                &pool,
                &recipient.to_hex(),
                &UserPreferences {
                    kinds,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        };

        let initial = register(&user, &first, true.into()).await;
        register(&user, &second, serde_json::Value::Null).await;
        let event = 10451;
        send(event, &owner).await;
        assert!(
            mock.get_sent_messages().is_empty(),
            "server defaults cannot opt an account in"
        );

        let mut override_settings = crate::config::Settings::new().unwrap();
        override_settings.notification.default_preferences.kinds = vec![1059];
        let override_state = test_app_state(
            override_settings,
            pool.clone(),
            FcmClient::new_with_impl(Box::new(mock.clone())),
        );
        send_direct_message_notification(
            &override_state,
            test_event_id(event),
            &owner,
            DirectMessageKind::ModerationNotice,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert!(
            mock.get_sent_messages().is_empty(),
            "configured defaults cannot grant consent"
        );

        let mut conn = pool.get().await.unwrap();
        let _: () = redis::cmd("SET")
            .arg(preferences::build_preferences_key(&owner.to_hex()))
            .arg("malformed")
            .query_async(&mut *conn)
            .await
            .unwrap();
        send(event, &owner).await;
        assert!(
            mock.get_sent_messages().is_empty(),
            "corrupt preferences cannot grant consent"
        );

        choose(&owner, vec![1059]).await;
        let stale = register(&user, &first, false.into()).await;
        send(event, &owner).await;
        assert!(
            mock.get_sent_messages().is_empty(),
            "no current capable device"
        );
        handle_registration(&state, &initial).await.unwrap();
        send(event, &owner).await;
        assert!(
            mock.get_sent_messages().is_empty(),
            "stale registration cannot regain capability"
        );
        let claim: bool = redis::cmd("EXISTS")
            .arg(format!("dedup:{}:{}", test_event_id(event), owner.to_hex()))
            .query_async(&mut *conn)
            .await
            .unwrap();
        assert!(
            !claim,
            "ineligible attempts must not consume the delivery claim"
        );

        let reservations: u64 = redis::cmd("ZCARD")
            .arg(format!("delivery_dm_budget:{}", owner.to_hex()))
            .query_async(&mut *conn)
            .await
            .unwrap();
        assert_eq!(
            reservations, 0,
            "ineligible attempts must not spend the DM budget"
        );

        register(&user, &first, true.into()).await;
        handle_registration(&state, &stale).await.unwrap();
        send(event, &owner).await;
        let messages = mock.get_sent_messages();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].0, first, "the older device must stay silent");
        mock.clear();

        choose(&owner, vec![7]).await;
        send(event + 1, &owner).await;
        assert!(
            mock.get_sent_messages().is_empty(),
            "a legacy preference overwrite revokes consent"
        );

        register(&other, &first, serde_json::Value::String("true".into())).await;
        choose(&other.public_key(), vec![1059]).await;
        send(event + 2, &other.public_key()).await;
        choose(&owner, vec![1059]).await;
        send(event + 3, &owner).await;
        assert!(
            mock.get_sent_messages().is_empty(),
            "a new owner cannot inherit capability"
        );
    }

    async fn register_dm_test_device(
        pool: &redis_store::RedisPool,
        user: &Keys,
        token: &str,
        timezone_offset_minutes: Option<i32>,
    ) -> Result<()> {
        let registration = EventBuilder::new(Kind::from(KIND_REGISTRATION), "")
            .custom_created_at(next_device_control_timestamp())
            .sign_with_keys(user)
            .unwrap();
        let payload = serde_json::from_value(serde_json::json!({
            "token": token, "timezoneOffsetMinutes": timezone_offset_minutes, "directMessageRouting": true
        })).unwrap();
        redis_store::apply_device_registration(pool, &registration, &payload, None, 0).await?;
        preferences::set_user_preferences(
            pool,
            &user.public_key().to_hex(),
            &UserPreferences {
                kinds: vec![1059],
                ..Default::default()
            },
        )
        .await
    }

    #[tokio::test]
    async fn dm_preflight_rechecks_consent_after_the_claim_before_charging_budget() {
        let pool = test_redis_pool().await.expect("Redis required");
        let user = Keys::generate();
        let owner = user.public_key();
        let device = format!("synthetic-dm-gate-{}", owner.to_hex());
        register_dm_test_device(&pool, &user, &device, Some(awake_test_offset()))
            .await
            .unwrap();
        let mock = MockFcmSender::new();
        let state = test_app_state(
            crate::config::Settings::new().unwrap(),
            pool.clone(),
            FcmClient::new_with_impl(Box::new(mock.clone())),
        );
        let event = test_event_id(10594);
        let copy = LazyEventData::for_targets(&[]);
        // Hold payload resolution at the await between acquiring the claim and
        // rechecking budget eligibility. No timing-based gap is needed.
        let (resume, wait) = tokio::sync::oneshot::channel();
        let preparing = copy.cell.get_or_init(|| async {
            wait.await.unwrap();
            EventScopedCopy {
                sender_name: String::new(),
                formatted_content: None,
            }
        });
        tokio::pin!(preparing);
        assert!(futures::poll!(preparing.as_mut()).is_pending());
        let deliver = send_notification_trigger_to_user(
            &state,
            DeliveryTrigger::DirectMessage(event),
            &owner,
            NotificationType::DirectMessage,
            &copy,
            CancellationToken::new(),
        );
        let revoke = async {
            let mut conn = pool.get().await.unwrap();
            let claim = format!("dedup:{event}:{}", owner.to_hex());
            tokio::time::timeout(Duration::from_secs(5), async {
                while !redis::cmd("EXISTS")
                    .arg(&claim)
                    .query_async::<bool>(&mut *conn)
                    .await
                    .unwrap()
                {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("delivery reached its claim");
            preferences::set_user_preferences(
                &pool,
                &owner.to_hex(),
                &UserPreferences {
                    kinds: vec![7],
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            resume.send(()).unwrap();
        };
        let (delivered, (), _) = tokio::join!(deliver, revoke, preparing);
        delivered.unwrap();
        assert!(mock.get_sent_messages().is_empty());
        let mut conn = pool.get().await.unwrap();
        let reservations: u64 = redis::cmd("ZCARD")
            .arg(format!("delivery_dm_budget:{}", owner.to_hex()))
            .query_async(&mut *conn)
            .await
            .unwrap();
        assert_eq!(reservations, 0);
    }

    #[tokio::test]
    async fn legacy_reregistration_and_removal_clear_capability_even_for_a_stale_device_list() {
        let pool = test_redis_pool().await.expect("Redis required");
        let user = Keys::generate();
        let owner = user.public_key();
        let token = format!("synthetic-dm-cleanup-{}", owner.to_hex());
        for remove in [false, true] {
            register_dm_test_device(&pool, &user, &token, Some(awake_test_offset()))
                .await
                .unwrap();
            let selected =
                redis_store::direct_message_tokens(&pool, &owner, vec![token.clone()], None)
                    .await
                    .unwrap();
            assert_eq!(selected.as_slice(), std::slice::from_ref(&token));
            if remove {
                assert!(redis_store::remove_token(&pool, &owner, &token)
                    .await
                    .unwrap());
            } else {
                add_awake_test_token(&pool, &owner, &token).await.unwrap();
            }
            assert!(
                redis_store::direct_message_tokens(&pool, &owner, selected, None)
                    .await
                    .unwrap()
                    .is_empty()
            );
        }
    }

    #[tokio::test]
    async fn direct_message_delivery_uses_preferences_and_recipient_dedup() {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let user = Keys::generate();
        let recipient = user.public_key();
        let event_id = test_event_id(10_591);
        let fcm_token = format!("direct-message-{}", recipient.to_hex());
        register_dm_test_device(&pool, &user, &fcm_token, Some(awake_test_offset()))
            .await
            .unwrap();

        let mock_sender = MockFcmSender::new();
        let state = test_app_state(
            crate::config::Settings::new().unwrap(),
            pool.clone(),
            FcmClient::new_with_impl(Box::new(mock_sender.clone())),
        );

        send_direct_message_notification(
            &state,
            event_id,
            &recipient,
            DirectMessageKind::ModerationNotice,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        send_direct_message_notification(
            &state,
            event_id,
            &recipient,
            DirectMessageKind::ModerationNotice,
            CancellationToken::new(),
        )
        .await
        .unwrap();

        let messages = mock_sender.get_sent_messages();
        assert_eq!(messages.len(), 1, "a replay must not send twice");
        let data = messages[0].1.data.as_ref().expect("data-only payload");
        assert_eq!(data.get("type"), Some(&"directMessage".to_string()));
        assert!(!data.contains_key("senderPubkey"));
        assert!(!data.contains_key("senderName"));

        let mut conn = pool.get().await.unwrap();
        let work_ttl: i64 = redis::cmd("TTL")
            .arg(format!(
                "notification_work_generation:{}:{}",
                recipient.to_hex(),
                blake3::hash(format!("event:{}", event_id.to_hex()).as_bytes()).to_hex()
            ))
            .query_async(&mut *conn)
            .await
            .unwrap();
        assert!((604_799..=604_800).contains(&work_ttl));
        redis::cmd("DEL")
            .arg(format!(
                "dedup:{}:{}",
                event_id.to_hex(),
                recipient.to_hex()
            ))
            .query_async::<()>(&mut *conn)
            .await
            .unwrap();
        redis_store::remove_token(&pool, &recipient, &fcm_token)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn direct_messages_bypass_a_spent_absence_allowance_and_recent_nonurgent_send() {
        let pool = test_redis_pool().await.expect("Redis required");
        let user = Keys::generate();
        let recipient = user.public_key();
        register_dm_test_device(
            &pool,
            &user,
            &format!("synthetic-dm-exempt-{}", recipient.to_hex()),
            Some(awake_test_offset()),
        )
        .await
        .unwrap();
        choose_delivery(&pool, &recipient, preferences::DeliveryMode::Summarized).await;
        let session_id = uuid::Uuid::new_v4();
        for (sequence, state) in [
            (1, crate::activity::ActivityState::Foreground),
            (2, crate::activity::ActivityState::Background),
        ] {
            crate::activity::record_activity(
                &pool,
                &recipient,
                &crate::activity::ActivityUpdate {
                    session_id,
                    sequence,
                    visit: 1,
                    state,
                },
            )
            .await
            .unwrap();
        }
        let generation = crate::activity::current_generation(&pool, &recipient)
            .await
            .unwrap();
        let relaxed = crate::notification_delivery::DeliverySettings {
            min_interval_secs: 0,
            ..Default::default()
        };
        for identity in ["nonurgent:first", "nonurgent:second"] {
            assert!(crate::notification_delivery::reserve_budget(
                &pool, &recipient, identity, &relaxed
            )
            .await
            .unwrap());
        }
        let mock = MockFcmSender::new();
        let mut state = test_app_state(
            crate::config::Settings::new().unwrap(),
            pool.clone(),
            FcmClient::new_with_impl(Box::new(mock.clone())),
        );
        state.settings.service.delivery = Default::default();
        for id in [10595, 10596, 10597, 10595] {
            send_direct_message_notification(
                &state,
                test_event_id(id),
                &recipient,
                DirectMessageKind::ModerationNotice,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        }
        assert_eq!(
            mock.get_sent_messages().len(),
            3,
            "distinct DMs bypass quota and gap, while a replay stays deduplicated"
        );
        let mut conn = pool.get().await.unwrap();
        let used: u64 = redis::cmd("HGET")
            .arg(format!("notification_activity:{}", recipient.to_hex()))
            .arg("absence_used")
            .query_async(&mut *conn)
            .await
            .unwrap();
        assert_eq!(used, 2, "DMs must not spend nonurgent allowance");
        assert_eq!(
            crate::activity::current_generation(&pool, &recipient)
                .await
                .unwrap(),
            generation
        );
    }

    #[tokio::test]
    async fn direct_messages_do_not_delay_or_spend_the_next_nonurgent_push() {
        let pool = test_redis_pool().await.expect("Redis required");
        let user = Keys::generate();
        let recipient = user.public_key();
        register_dm_test_device(
            &pool,
            &user,
            &format!("synthetic-dm-gap-{}", recipient.to_hex()),
            Some(awake_test_offset()),
        )
        .await
        .unwrap();
        let mock = MockFcmSender::new();
        let mut state = test_app_state(
            crate::config::Settings::new().unwrap(),
            pool.clone(),
            FcmClient::new_with_impl(Box::new(mock.clone())),
        );
        state.settings.service.delivery = Default::default();
        for id in [10598, 10599, 10600] {
            send_direct_message_notification(
                &state,
                test_event_id(id),
                &recipient,
                DirectMessageKind::ModerationNotice,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        }
        assert_eq!(mock.get_sent_messages().len(), 3);
        let generation = crate::activity::current_generation(&pool, &recipient)
            .await
            .unwrap();
        assert_eq!(
            crate::notification_delivery::reserve_budget_for_generation(
                &pool,
                &recipient,
                "social:after-dm",
                &state.settings.service.delivery,
                Some(generation)
            )
            .await
            .unwrap(),
            crate::notification_delivery::BudgetDecision::Allowed
        );
    }

    #[tokio::test]
    async fn direct_messages_still_respect_active_quiet_and_unknown_timezone_devices() {
        let pool = test_redis_pool().await.expect("Redis required");
        for reason in ["active", "quiet", "unknown"] {
            let user = Keys::generate();
            let recipient = user.public_key();
            let token = format!("synthetic-dm-{reason}-{}", recipient.to_hex());
            let session_id = uuid::Uuid::new_v4();
            match reason {
                "unknown" => register_dm_test_device(&pool, &user, &token, None)
                    .await
                    .unwrap(),
                "quiet" => {
                    let hour = (chrono::Utc::now().timestamp().rem_euclid(86400) / 3600) as i32;
                    let offset = ((23 - hour + 12).rem_euclid(24) - 12) * 60;
                    register_dm_test_device(&pool, &user, &token, Some(offset))
                        .await
                        .unwrap();
                }
                _ => {
                    register_dm_test_device(&pool, &user, &token, Some(awake_test_offset()))
                        .await
                        .unwrap();
                    crate::activity::record_activity(
                        &pool,
                        &recipient,
                        &crate::activity::ActivityUpdate {
                            session_id,
                            sequence: 1,
                            visit: 1,
                            state: crate::activity::ActivityState::Foreground,
                        },
                    )
                    .await
                    .unwrap();
                }
            }
            choose_delivery(&pool, &recipient, preferences::DeliveryMode::Summarized).await;
            let mock = MockFcmSender::new();
            let mut state = test_app_state(
                crate::config::Settings::new().unwrap(),
                pool.clone(),
                FcmClient::new_with_impl(Box::new(mock.clone())),
            );
            state.settings.service.delivery = Default::default();
            send_direct_message_notification(
                &state,
                test_event_id(10601),
                &recipient,
                DirectMessageKind::ModerationNotice,
                CancellationToken::new(),
            )
            .await
            .unwrap();
            assert!(
                mock.get_sent_messages().is_empty(),
                "DM must respect {reason}"
            );
            if reason == "active" {
                crate::activity::record_activity(
                    &pool,
                    &recipient,
                    &crate::activity::ActivityUpdate {
                        session_id,
                        sequence: 2,
                        visit: 1,
                        state: crate::activity::ActivityState::Background,
                    },
                )
                .await
                .unwrap();
            } else {
                register_dm_test_device(&pool, &user, &token, Some(awake_test_offset()))
                    .await
                    .unwrap();
            }
            send_direct_message_notification(
                &state,
                test_event_id(10602),
                &recipient,
                DirectMessageKind::ModerationNotice,
                CancellationToken::new(),
            )
            .await
            .unwrap();
            assert_eq!(
                mock.get_sent_messages().len(),
                1,
                "eligible DM must resume after {reason}"
            );
        }
    }

    #[tokio::test]
    async fn instant_direct_messages_reach_quiet_and_timezone_less_devices() {
        let pool = test_redis_pool().await.expect("Redis required");
        for reason in ["quiet", "unknown"] {
            let user = Keys::generate();
            let recipient = user.public_key();
            let token = format!("synthetic-dm-instant-{reason}-{}", recipient.to_hex());
            let offset = (reason == "quiet").then(|| {
                let hour = (chrono::Utc::now().timestamp().rem_euclid(86400) / 3600) as i32;
                ((23 - hour + 12).rem_euclid(24) - 12) * 60
            });
            register_dm_test_device(&pool, &user, &token, offset)
                .await
                .unwrap();
            choose_delivery(&pool, &recipient, preferences::DeliveryMode::Instant).await;
            let mock = MockFcmSender::new();
            let mut state = test_app_state(
                crate::config::Settings::new().unwrap(),
                pool.clone(),
                FcmClient::new_with_impl(Box::new(mock.clone())),
            );
            state.settings.service.delivery = Default::default();
            send_direct_message_notification(
                &state,
                test_event_id(10603),
                &recipient,
                DirectMessageKind::ModerationNotice,
                CancellationToken::new(),
            )
            .await
            .unwrap();
            assert_eq!(
                mock.get_sent_messages().len(),
                1,
                "an Instant DM to a {reason} device must go out at once"
            );
        }
    }

    #[tokio::test]
    async fn instant_likes_and_reposts_are_each_pushed_without_coalescing() {
        let _guard = crate::coalesce::test_lock().lock().await;
        let pool = test_redis_pool().await.expect("Redis required");
        let settings = crate::config::Settings::new().unwrap();
        let coalesce_immediate_limit = settings.service.coalesce_immediate_limit;
        let delivery = settings.service.delivery.clone();
        let author = Keys::generate();
        let owner = author.public_key();
        let token = format!("instant-likes-{}", owner.to_hex());
        add_awake_test_token(&pool, &owner, &token).await.unwrap();
        let mock = MockFcmSender::new();
        let mut state = test_app_state(
            settings,
            pool.clone(),
            FcmClient::new_with_impl(Box::new(mock.clone())),
        );
        state.settings.service.coalesce_immediate_limit = coalesce_immediate_limit;
        state.settings.service.delivery = delivery;
        let post = EventBuilder::new(Kind::TextNote, "a post")
            .sign_with_keys(&author)
            .unwrap();
        let mut sent_ids = Vec::new();
        for kind in [Kind::Reaction, Kind::Reaction, Kind::GenericRepost] {
            let event = EventBuilder::new(kind, "+")
                .tag(Tag::event(post.id))
                .tag(Tag::public_key(owner))
                .sign_with_keys(&Keys::generate())
                .unwrap();
            sent_ids.push(event.id.to_hex());
            handle_content_event(&state, &event, CancellationToken::new())
                .await
                .unwrap();
        }
        let sent = mock.get_sent_messages();
        assert_eq!(sent.len(), 3, "each interaction is pushed as it happens");
        let types: Vec<_> = sent
            .iter()
            .map(|(_, payload)| payload.data.as_ref().unwrap()["type"].as_str())
            .collect();
        assert_eq!(types, ["like", "like", "repost"]);
        assert!(
            sent.iter()
                .all(|(_, payload)| payload.collapse_key.is_none()),
            "instant pushes are not coalesced"
        );
        let mut conn = pool.get().await.unwrap();
        for id in &sent_ids {
            let disposition: bool = redis::cmd("EXISTS")
                .arg(format!("coalesce:disp:{id}:{}", owner.to_hex()))
                .query_async(&mut *conn)
                .await
                .unwrap();
            assert!(!disposition, "no coalescing state for an instant push");
        }
        drop(conn);
        redis_store::remove_token(&pool, &owner, &token)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn an_instant_like_without_a_post_is_never_pushed() {
        let pool = test_redis_pool().await.expect("Redis required");
        let owner = Keys::generate().public_key();
        let token = format!("instant-like-no-post-{}", owner.to_hex());
        add_awake_test_token(&pool, &owner, &token).await.unwrap();
        let mock = MockFcmSender::new();
        let mut state = test_app_state(
            crate::config::Settings::new().unwrap(),
            pool.clone(),
            FcmClient::new_with_impl(Box::new(mock.clone())),
        );
        // Zero, the default, drops these likes in either mode.
        state.settings.service.coalesce_immediate_limit = 2;
        let event = EventBuilder::new(Kind::Reaction, "+")
            .tag(Tag::public_key(owner))
            .sign_with_keys(&Keys::generate())
            .unwrap();
        send_notification_to_user(
            &state,
            &event,
            &owner,
            NotificationType::Like,
            &LazyEventData::for_targets(&[]),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert!(mock.get_sent_messages().is_empty());
    }

    #[tokio::test]
    async fn a_refused_push_never_looks_up_the_sender() {
        let pool = test_redis_pool().await.expect("Redis required");
        for refusal in ["hourly cap", "app in the foreground"] {
            let owner = Keys::generate().public_key();
            let token = format!("refused-lookup-{}", owner.to_hex());
            add_awake_test_token(&pool, &owner, &token).await.unwrap();
            let mock = MockFcmSender::new();
            let state = test_app_state(
                crate::config::Settings::new().unwrap(),
                pool.clone(),
                FcmClient::new_with_impl(Box::new(mock.clone())),
            );
            // Whether handling one new like looked up the person who sent it.
            let like = || async {
                let event = EventBuilder::new(Kind::Reaction, "+")
                    .tag(Tag::event(test_event_id(10_604)))
                    .tag(Tag::public_key(owner))
                    .sign_with_keys(&Keys::generate())
                    .unwrap();
                let copy = LazyEventData::for_targets(&[]);
                send_notification_to_user(
                    &state,
                    &event,
                    &owner,
                    NotificationType::Like,
                    &copy,
                    CancellationToken::new(),
                )
                .await
                .unwrap();
                copy.is_resolved()
            };
            let mut allowed = 0;
            if refusal == "hourly cap" {
                allowed = state.settings.service.delivery.hourly_cap;
                for _ in 0..allowed {
                    assert!(like().await, "a push that goes out names its sender");
                }
            } else {
                crate::activity::record_activity(
                    &pool,
                    &owner,
                    &crate::activity::ActivityUpdate {
                        session_id: uuid::Uuid::new_v4(),
                        sequence: 1,
                        visit: 1,
                        state: crate::activity::ActivityState::Foreground,
                    },
                )
                .await
                .unwrap();
            }

            assert!(!like().await, "{refusal}");
            assert_eq!(mock.get_sent_messages().len() as u64, allowed, "{refusal}");
        }
    }

    #[tokio::test]
    async fn disabled_direct_messages_are_skipped() {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let user = Keys::generate();
        let recipient = user.public_key();
        let event_id = test_event_id(10_592);
        let fcm_token = format!("direct-message-disabled-{}", recipient.to_hex());
        register_dm_test_device(&pool, &user, &fcm_token, Some(awake_test_offset()))
            .await
            .unwrap();
        preferences::set_user_preferences(
            &pool,
            &recipient.to_hex(),
            &UserPreferences {
                kinds: vec![7],
                ..Default::default()
            },
        )
        .await
        .unwrap();

        let mock_sender = MockFcmSender::new();
        let state = test_app_state(
            crate::config::Settings::new().unwrap(),
            pool.clone(),
            FcmClient::new_with_impl(Box::new(mock_sender.clone())),
        );
        send_direct_message_notification(
            &state,
            event_id,
            &recipient,
            DirectMessageKind::ModerationNotice,
            CancellationToken::new(),
        )
        .await
        .unwrap();

        assert!(mock_sender.get_sent_messages().is_empty());
        preferences::delete_user_preferences(&pool, &recipient.to_hex())
            .await
            .unwrap();
        redis_store::remove_token(&pool, &recipient, &fcm_token)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn direct_message_without_registered_tokens_is_a_successful_no_op() {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let user = Keys::generate();
        let recipient = user.public_key();
        preferences::set_user_preferences(
            &pool,
            &recipient.to_hex(),
            &UserPreferences {
                kinds: vec![1059],
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let mock_sender = MockFcmSender::new();
        let state = test_app_state(
            crate::config::Settings::new().unwrap(),
            pool,
            FcmClient::new_with_impl(Box::new(mock_sender.clone())),
        );

        send_direct_message_notification(
            &state,
            test_event_id(10_594),
            &recipient,
            DirectMessageKind::ModerationNotice,
            CancellationToken::new(),
        )
        .await
        .unwrap();

        assert!(mock_sender.get_sent_messages().is_empty());
    }

    #[tokio::test]
    async fn retryable_direct_message_failure_releases_the_claim() {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let user = Keys::generate();
        let recipient = user.public_key();
        let event_id = test_event_id(10_593);
        let fcm_token = format!("direct-message-retry-{}", recipient.to_hex());
        register_dm_test_device(&pool, &user, &fcm_token, Some(awake_test_offset()))
            .await
            .unwrap();

        let mock_sender = MockFcmSender::new();
        mock_sender.set_error_for_token(
            &fcm_token,
            FcmError::RetryableInternal(Duration::from_secs(1)),
        );
        let state = test_app_state(
            crate::config::Settings::new().unwrap(),
            pool.clone(),
            FcmClient::new_with_impl(Box::new(mock_sender.clone())),
        );

        let first = send_direct_message_notification(
            &state,
            event_id,
            &recipient,
            DirectMessageKind::ModerationNotice,
            CancellationToken::new(),
        )
        .await;
        assert!(matches!(
            first,
            Err(crate::error::ServiceError::RetryableDelivery(_))
        ));

        mock_sender.clear();
        send_direct_message_notification(
            &state,
            event_id,
            &recipient,
            DirectMessageKind::ModerationNotice,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(
            mock_sender.get_sent_messages().len(),
            1,
            "the released claim must allow the caller to retry"
        );

        let mut conn = pool.get().await.unwrap();
        redis::cmd("DEL")
            .arg(format!(
                "dedup:{}:{}",
                event_id.to_hex(),
                recipient.to_hex()
            ))
            .query_async::<()>(&mut *conn)
            .await
            .unwrap();
        redis_store::remove_token(&pool, &recipient, &fcm_token)
            .await
            .unwrap();
    }

    #[test]
    fn test_mention_body_prefers_the_resolved_content() {
        let author = Keys::generate();
        let recipient = Keys::generate().public_key();
        let event = EventBuilder::text_note("hey nostr:npub1raw")
            .sign_with_keys(&author)
            .unwrap();
        let copy = EventScopedCopy {
            sender_name: "Alice".to_string(),
            formatted_content: Some("hey @bob".to_string()),
        };

        let payload =
            create_fcm_payload(&event, &recipient, NotificationType::Mention, &copy, None);
        let data = payload.data.expect("data-only payload");

        assert_eq!(data.get("body"), Some(&"Alice: hey @bob".to_string()));
    }

    #[test]
    fn test_mention_body_falls_back_to_raw_content() {
        let author = Keys::generate();
        let recipient = Keys::generate().public_key();
        let event = EventBuilder::text_note("hey nostr:npub1raw")
            .sign_with_keys(&author)
            .unwrap();
        // `None` is what a skipped or failed parse leaves behind. Before the
        // hoist the per-recipient parse fell back to the raw content on error;
        // that behaviour has to survive the move.
        let copy = EventScopedCopy {
            sender_name: "Alice".to_string(),
            formatted_content: None,
        };

        let payload =
            create_fcm_payload(&event, &recipient, NotificationType::Mention, &copy, None);
        let data = payload.data.expect("data-only payload");

        assert_eq!(
            data.get("body"),
            Some(&"Alice: hey nostr:npub1raw".to_string())
        );
    }

    #[tokio::test]
    async fn test_a_real_watcher_page_failure_still_delivers_mentions() {
        // This drives a genuine watcher-page failure through the real video
        // delivery path by leaving a string where the watcher set belongs, so
        // SSCAN fails with WRONGTYPE. Mentions came from the event's own tags
        // and must still be delivered.
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let _fanout_guard = fanout_test_lock().lock().await;
        let author = Keys::generate();
        let mentioned = Keys::generate().public_key();
        let fcm_token = format!("mention_token_{}", EventId::all_zeros().to_hex());
        add_awake_test_token(&pool, &mentioned, &fcm_token)
            .await
            .expect("register token");
        let event = EventBuilder::new(Kind::from(KIND_VIDEO), "video")
            .tag(Tag::identifier("wrongtype-vid"))
            .tag(Tag::public_key(mentioned))
            .sign_with_keys(&author)
            .unwrap();

        let watchers_key = format!("notify_watchers:{}", author.public_key().to_hex());
        let mut conn = pool.get().await.unwrap();
        let _: () = redis::cmd("SET")
            .arg(&watchers_key)
            .arg("not-a-set")
            .query_async(&mut *conn)
            .await
            .unwrap();

        // Without this the test could pass vacuously, by the lookup succeeding
        // and simply finding no watchers.
        let lookup_failed =
            redis_store::get_notify_watchers_page(&pool, &author.public_key(), 0, 1000)
                .await
                .is_err();

        let mock_sender = MockFcmSender::new();
        let state = test_app_state(
            crate::config::Settings::new().unwrap(),
            pool.clone(),
            FcmClient::new_with_impl(Box::new(mock_sender.clone())),
        );
        handle_video_content_event(&state, &event, CancellationToken::new())
            .await
            .expect("video handling degrades to mentions");

        let _: () = redis::cmd("DEL")
            .arg(&watchers_key)
            .arg("new_post_fanout_jobs")
            .arg(format!("fanout:enqueued:{}", event.id.to_hex()))
            .query_async(&mut *conn)
            .await
            .unwrap();
        redis_store::remove_token(&pool, &mentioned, &fcm_token)
            .await
            .expect("cleanup token");

        assert!(lookup_failed, "the seeded key must make the lookup fail");
        assert_eq!(
            mock_sender.get_sent_messages().len(),
            1,
            "the mention survives the failed watcher page lookup"
        );
    }

    #[tokio::test]
    async fn test_a_cancelled_bell_page_reports_cancellation() {
        // Deleting the `Cancelled` arm from `send_notifications_bounded` left
        // the suite green, so shutdown on the bell path was propagating by
        // nobody's assertion. The page must report cancellation upward rather
        // than returning Ok and letting the walk advance to the next cursor.
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let author = Keys::generate();
        let event = EventBuilder::new(Kind::from(KIND_VIDEO), "video")
            .tag(Tag::identifier("cancelled-page-vid"))
            .sign_with_keys(&author)
            .unwrap();
        let targets: Vec<NotificationTarget> = (0..3)
            .map(|_| NotificationTarget {
                recipient: Keys::generate().public_key(),
                notification_type: NotificationType::NewPost,
            })
            .collect();

        let mock_sender = MockFcmSender::new();
        let state = test_app_state(
            crate::config::Settings::new().unwrap(),
            pool.clone(),
            FcmClient::new_with_impl(Box::new(mock_sender.clone())),
        );
        let token = CancellationToken::new();
        token.cancel();

        let result = send_notifications_bounded(
            &state,
            &event,
            targets,
            &LazyEventData::for_targets(&[]),
            token,
            4,
        )
        .await;

        assert!(
            matches!(result, Err(crate::error::ServiceError::Cancelled)),
            "a cancelled page must not report success"
        );
        assert!(
            mock_sender.get_sent_messages().is_empty(),
            "nothing ships after cancellation"
        );
    }

    #[test]
    fn test_a_watcher_page_types_every_watcher_as_new_post() {
        let author = Keys::generate().public_key();
        let watcher = Keys::generate().public_key();

        let targets = watcher_page_targets(vec![watcher], &author, &HashSet::new());

        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].recipient, watcher);
        assert_eq!(targets[0].notification_type, NotificationType::NewPost);
    }

    #[test]
    fn test_a_watcher_page_drops_an_author_watching_themselves() {
        let author = Keys::generate().public_key();

        let targets = watcher_page_targets(vec![author], &author, &HashSet::new());

        assert!(targets.is_empty());
    }

    #[test]
    fn test_a_mentioned_watcher_is_not_also_belled() {
        // Mention wins on overlap, which is what README and the developer guide
        // promise. The rule moved onto the page path with the fan-out rewrite
        // and arrived there without a test: without one,
        // deleting the `mentioned` filter leaves the whole suite green while
        // every mentioned watcher gets two pushes for one video.
        let author = Keys::generate().public_key();
        let both = Keys::generate().public_key();
        let mentioned = HashSet::from([both]);

        let targets = watcher_page_targets(vec![both], &author, &mentioned);

        assert!(
            targets.is_empty(),
            "the mention already covers this recipient, so no bell is owed"
        );
    }

    #[tokio::test]
    async fn visit_race_durable_fanout_retry_keeps_generation_after_failed_preflight() {
        let pool = test_redis_pool()
            .await
            .expect("Redis is required for generation race tests");
        let _guard = fanout_test_lock().lock().await;
        let creator = Keys::generate();
        let owner = Keys::generate().public_key();
        let device = format!("synthetic-preflight-retry-{}", owner.to_hex());
        add_awake_test_token(&pool, &owner, &device).await.unwrap();
        let token_key = format!("user_tokens:{}", owner.to_hex());
        let watcher_key = format!("notify_watchers:{}", creator.public_key().to_hex());
        let mock = MockFcmSender::new();
        let state = test_app_state(
            crate::config::Settings::new().unwrap(),
            pool.clone(),
            FcmClient::new_with_impl(Box::new(mock.clone())),
        );
        let event = EventBuilder::new(Kind::Custom(KIND_VIDEO), "synthetic visit race")
            .tag(Tag::identifier("synthetic-visit-race"))
            .sign_with_keys(&creator)
            .unwrap();
        let job = NewPostFanoutJob {
            event_json: serde_json::to_string(&event).unwrap(),
            cursor: 0,
            sender_name: Some("tester".to_string()),
            attempt: 0,
            expires_at: Timestamp::now().as_secs() + 3600,
            series: None,
        };
        let job_json = serde_json::to_string(&job).unwrap();
        let mut conn = pool.get().await.unwrap();
        redis::pipe()
            .atomic()
            .cmd("SADD")
            .arg(&watcher_key)
            .arg(owner.to_hex())
            .ignore()
            .cmd("DEL")
            .arg(&token_key)
            .ignore()
            .cmd("SET")
            .arg(&token_key)
            .arg("synthetic-wrong-type")
            .ignore()
            .cmd("ZADD")
            .arg("new_post_fanout_jobs")
            .arg(0)
            .arg(&job_json)
            .ignore()
            .query_async::<()>(&mut *conn)
            .await
            .unwrap();
        drop(conn);
        process_fanout_job(&state, &job_json, CancellationToken::new())
            .await
            .unwrap();
        assert!(
            mock.get_sent_messages().is_empty(),
            "the failed token lookup must happen before provider submission"
        );
        let mut conn = pool.get().await.unwrap();
        let jobs: Vec<String> = redis::cmd("ZRANGE")
            .arg("new_post_fanout_jobs")
            .arg(0)
            .arg(-1)
            .query_async(&mut *conn)
            .await
            .unwrap();
        let retry_json = jobs
            .into_iter()
            .find(|json| {
                serde_json::from_str::<NewPostFanoutJob>(json)
                    .is_ok_and(|retry| retry.event_json == job.event_json)
            })
            .expect("preflight failure must durably reschedule the page");
        assert_eq!(
            serde_json::from_str::<NewPostFanoutJob>(&retry_json)
                .unwrap()
                .attempt,
            1
        );
        redis::cmd("DEL")
            .arg(&token_key)
            .query_async::<()>(&mut *conn)
            .await
            .unwrap();
        drop(conn);
        add_awake_test_token(&pool, &owner, &device).await.unwrap();
        let session_id = uuid::Uuid::new_v4();
        for (sequence, state) in [
            (1, crate::activity::ActivityState::Foreground),
            (2, crate::activity::ActivityState::Background),
        ] {
            crate::activity::record_activity(
                &pool,
                &owner,
                &crate::activity::ActivityUpdate {
                    session_id,
                    sequence,
                    visit: 1,
                    state,
                },
            )
            .await
            .unwrap();
        }
        process_fanout_job(&state, &retry_json, CancellationToken::new())
            .await
            .unwrap();
        let messages = mock.get_sent_messages();
        let mut conn = pool.get().await.unwrap();
        redis::cmd("DEL")
            .arg(&watcher_key)
            .query_async::<()>(&mut *conn)
            .await
            .unwrap();
        redis::cmd("ZREM")
            .arg("new_post_fanout_jobs")
            .arg(&retry_json)
            .query_async::<()>(&mut *conn)
            .await
            .unwrap();
        drop(conn);
        redis_store::remove_token(&pool, &owner, &device)
            .await
            .unwrap();
        assert!(
            messages.is_empty(),
            "a rescheduled page must not relabel its already-started recipient work after a visit"
        );
    }

    #[tokio::test]
    async fn test_the_fan_out_reaches_watchers_past_the_first_page() {
        // The paging loop is the point of the fan-out bound, and nothing failed
        // when it was broken: stopping after page one, or never advancing the
        // cursor, left the suite green. It needs a creator whose watcher set is
        // big enough for Redis to page at all. Below Redis's
        // `set-max-listpack-entries` (128 by default) a set is listpack-encoded
        // and SSCAN returns every member in one reply whatever COUNT says, so a
        // handful of watchers cannot exercise a second page.
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let _fanout_guard = fanout_test_lock().lock().await;
        const WATCHERS: usize = 150;
        const PAGE_SIZE: usize = 10;

        let author = Keys::generate();
        let creator = author.public_key();
        let watchers: Vec<Keys> = (0..WATCHERS).map(|_| Keys::generate()).collect();

        for (idx, watcher) in watchers.iter().enumerate() {
            add_awake_test_token(
                &pool,
                &watcher.public_key(),
                &format!("fanout_token_{}", idx),
            )
            .await
            .expect("register token");
            redis_store::replace_notify_subscriptions(
                &pool,
                &watcher.public_key(),
                &[creator],
                1_000 + idx as u64,
                &EventId::all_zeros(),
            )
            .await
            .expect("bell the creator");
        }

        // Without this the assertion below could be met by one oversized page.
        let first_page = redis_store::get_notify_watchers_page(&pool, &creator, 0, PAGE_SIZE)
            .await
            .expect("first watcher page");
        assert_ne!(
            first_page.next_cursor, 0,
            "the seeded set must be large enough for Redis to page"
        );

        let mut settings = crate::config::Settings::new().unwrap();
        settings.service.new_post_fanout_page_size = PAGE_SIZE;
        settings.service.new_post_delivery_concurrency = 4;
        let mock_sender = MockFcmSender::new();
        let state = test_app_state(
            settings,
            pool.clone(),
            FcmClient::new_with_impl(Box::new(mock_sender.clone())),
        );

        let event = EventBuilder::new(Kind::from(KIND_VIDEO), "video")
            .tag(Tag::identifier("paged-fanout-vid"))
            .sign_with_keys(&author)
            .unwrap();

        let result = handle_video_content_event(&state, &event, CancellationToken::new()).await;
        result.expect("the handler queues fan-out");
        assert!(
            mock_sender.get_sent_messages().is_empty(),
            "watcher delivery must not run on the event-handler loop"
        );

        for _ in 0..100 {
            let Some(job_json) = redis_store::claim_fanout_job(
                &pool,
                state.settings.service.new_post_fanout_lease_secs,
            )
            .await
            .expect("claim durable page") else {
                break;
            };
            process_fanout_job(&state, &job_json, CancellationToken::new())
                .await
                .expect("process durable page");
            if mock_sender.get_sent_messages().len() == WATCHERS {
                break;
            }
        }

        for (idx, watcher) in watchers.iter().enumerate() {
            let _ = redis_store::remove_token(
                &pool,
                &watcher.public_key(),
                &format!("fanout_token_{}", idx),
            )
            .await;
            // The coordinate claim carries a one-year TTL, so it has to go with
            // the rest or every run leaves 150 keys behind for a year.
            let claim_key =
                video_recipient_claim_key(&event, &watcher.public_key(), NotificationType::NewPost)
                    .expect("the test event has a d-tag");
            let mut conn = pool.get().await.unwrap();
            let _: () = redis::cmd("DEL")
                .arg(format!("notify_subs:{}", watcher.public_key().to_hex()))
                .arg(format!("notify_subs_ts:{}", watcher.public_key().to_hex()))
                .arg(redis_store::build_notify_rate_key(
                    &watcher.public_key(),
                    &creator,
                ))
                .arg(format!("dedup:{claim_key}"))
                .arg(format!(
                    "dedup:{}:{}",
                    event.id.to_hex(),
                    watcher.public_key().to_hex()
                ))
                .query_async(&mut *conn)
                .await
                .unwrap();
        }
        let mut conn = pool.get().await.unwrap();
        let _: () = redis::cmd("DEL")
            .arg(format!("notify_watchers:{}", creator.to_hex()))
            .arg("new_post_fanout_jobs")
            .arg(format!("fanout:enqueued:{}", event.id.to_hex()))
            .query_async(&mut *conn)
            .await
            .unwrap();

        assert_eq!(
            mock_sender.get_sent_messages().len(),
            WATCHERS,
            "every watcher is notified, not just the ones on the first page"
        );
    }

    #[tokio::test]
    async fn recipient_claims_recover_partial_delivery_without_resending_successes() {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let author = Keys::generate();
        let first = Keys::generate().public_key();
        let second = Keys::generate().public_key();
        let first_token = format!("partial-first-{}", first.to_hex());
        let second_token = format!("partial-second-{}", second.to_hex());
        add_awake_test_token(&pool, &first, &first_token)
            .await
            .unwrap();
        add_awake_test_token(&pool, &second, &second_token)
            .await
            .unwrap();

        let mock_sender = MockFcmSender::new();
        let state = test_app_state(
            crate::config::Settings::new().unwrap(),
            pool.clone(),
            FcmClient::new_with_impl(Box::new(mock_sender.clone())),
        );
        let event = EventBuilder::text_note("partial delivery")
            .tag(Tag::public_key(first))
            .tag(Tag::public_key(second))
            .sign_with_keys(&author)
            .unwrap();

        send_notification_to_user(
            &state,
            &event,
            &first,
            NotificationType::Mention,
            &test_copy(),
            CancellationToken::new(),
        )
        .await
        .unwrap();

        let targets = targets_of(NotificationType::Mention, vec![first, second]);
        send_notifications_sequential(
            &state,
            &event,
            targets,
            &test_copy(),
            CancellationToken::new(),
        )
        .await
        .unwrap();

        assert_eq!(
            mock_sender.get_sent_messages().len(),
            2,
            "replay reaches the untouched recipient without duplicating the completed one"
        );

        let mut conn = pool.get().await.unwrap();
        redis::cmd("DEL")
            .arg(format!("dedup:{}:{}", event.id.to_hex(), first.to_hex()))
            .arg(format!("dedup:{}:{}", event.id.to_hex(), second.to_hex()))
            .query_async::<()>(&mut *conn)
            .await
            .unwrap();
        redis_store::remove_token(&pool, &first, &first_token)
            .await
            .unwrap();
        redis_store::remove_token(&pool, &second, &second_token)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn retryable_recipient_failure_releases_only_that_recipient_claim() {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let author = Keys::generate();
        let first = Keys::generate().public_key();
        let second = Keys::generate().public_key();
        let first_token = format!("retry-first-{}", first.to_hex());
        let second_token = format!("retry-second-{}", second.to_hex());
        add_awake_test_token(&pool, &first, &first_token)
            .await
            .unwrap();
        add_awake_test_token(&pool, &second, &second_token)
            .await
            .unwrap();

        let mock_sender = MockFcmSender::new();
        mock_sender.set_error_for_token(
            &second_token,
            FcmError::RetryableInternal(Duration::from_secs(1)),
        );
        let state = test_app_state(
            crate::config::Settings::new().unwrap(),
            pool.clone(),
            FcmClient::new_with_impl(Box::new(mock_sender.clone())),
        );
        let event = EventBuilder::text_note("retryable partial delivery")
            .tag(Tag::public_key(first))
            .tag(Tag::public_key(second))
            .sign_with_keys(&author)
            .unwrap();
        let targets = targets_of(NotificationType::Mention, vec![first, second]);

        let first_pass = send_notifications_sequential(
            &state,
            &event,
            targets.clone(),
            &test_copy(),
            CancellationToken::new(),
        )
        .await;
        assert!(matches!(
            first_pass,
            Err(crate::error::ServiceError::RetryableDelivery(_))
        ));
        assert_eq!(mock_sender.get_sent_messages().len(), 1);

        mock_sender.clear();
        send_notifications_sequential(
            &state,
            &event,
            targets.clone(),
            &test_copy(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(
            mock_sender.get_sent_messages().len(),
            1,
            "only the failed recipient retries"
        );

        send_notifications_sequential(
            &state,
            &event,
            targets,
            &test_copy(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(
            mock_sender.get_sent_messages().len(),
            1,
            "successful retry is retained and cannot deliver twice"
        );

        let mut conn = pool.get().await.unwrap();
        redis::cmd("DEL")
            .arg(format!("dedup:{}:{}", event.id.to_hex(), first.to_hex()))
            .arg(format!("dedup:{}:{}", event.id.to_hex(), second.to_hex()))
            .query_async::<()>(&mut *conn)
            .await
            .unwrap();
        redis_store::remove_token(&pool, &first, &first_token)
            .await
            .unwrap();
        redis_store::remove_token(&pool, &second, &second_token)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn one_success_retains_the_recipient_claim_when_a_sibling_token_is_retryable() {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let author = Keys::generate();
        let recipient = Keys::generate().public_key();
        let live_token = format!("mixed-live-{}", recipient.to_hex());
        let retryable_token = format!("mixed-retryable-{}", recipient.to_hex());
        add_awake_test_token(&pool, &recipient, &live_token)
            .await
            .unwrap();
        add_awake_test_token(&pool, &recipient, &retryable_token)
            .await
            .unwrap();

        let mock_sender = MockFcmSender::new();
        mock_sender.set_error_for_token(
            &retryable_token,
            FcmError::RetryableInternal(Duration::from_secs(1)),
        );
        let state = test_app_state(
            crate::config::Settings::new().unwrap(),
            pool.clone(),
            FcmClient::new_with_impl(Box::new(mock_sender.clone())),
        );
        let event = EventBuilder::text_note("mixed token delivery")
            .tag(Tag::public_key(recipient))
            .sign_with_keys(&author)
            .unwrap();
        let targets = targets_of(NotificationType::Mention, vec![recipient]);

        send_notifications_sequential(
            &state,
            &event,
            targets.clone(),
            &test_copy(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(mock_sender.get_sent_messages().len(), 1);

        mock_sender.clear();
        send_notifications_sequential(
            &state,
            &event,
            targets,
            &test_copy(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert!(
            mock_sender.get_sent_messages().is_empty(),
            "recipient replay must not duplicate the token that already succeeded"
        );

        let mut conn = pool.get().await.unwrap();
        redis::cmd("DEL")
            .arg(format!(
                "dedup:{}:{}",
                event.id.to_hex(),
                recipient.to_hex()
            ))
            .query_async::<()>(&mut *conn)
            .await
            .unwrap();
        redis_store::remove_token(&pool, &recipient, &live_token)
            .await
            .unwrap();
        redis_store::remove_token(&pool, &recipient, &retryable_token)
            .await
            .unwrap();
    }

    #[test]
    fn test_a_watcher_page_keeps_the_watchers_who_were_not_mentioned() {
        // Partial overlap: the mention pass already covers `mentioned`, so the
        // page owes a bell to `watcher` and nothing to them.
        let author = Keys::generate().public_key();
        let mentioned = Keys::generate().public_key();
        let watcher = Keys::generate().public_key();

        let targets = watcher_page_targets(
            vec![mentioned, watcher],
            &author,
            &HashSet::from([mentioned]),
        );

        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].recipient, watcher);
        assert_eq!(targets[0].notification_type, NotificationType::NewPost);
    }

    #[test]
    fn durable_fanout_retry_backoff_is_bounded() {
        assert_eq!(fanout_retry_delay(5, 1, 0), 5);
        assert_eq!(fanout_retry_delay(5, 2, 0), 10);
        assert_eq!(fanout_retry_delay(5, 7, 0), 300);
        assert_eq!(fanout_retry_delay(5, u16::MAX, 0), 300);
        assert_eq!(fanout_retry_delay(5, 1, 120), 120);
        assert_eq!(fanout_retry_delay(5, 1, 3_600), 3_600);
    }

    #[test]
    fn durable_fanout_retry_persists_each_attempt() {
        let initial = NewPostFanoutJob {
            event_json: "{}".to_string(),
            cursor: 17,
            sender_name: Some("Alice".to_string()),
            attempt: 0,
            expires_at: 1_000,
            series: None,
        };

        let (first, first_delay) = next_fanout_retry(&initial, 5, 0, 0).unwrap();
        let persisted = serde_json::to_string(&first).unwrap();
        let restored: NewPostFanoutJob = serde_json::from_str(&persisted).unwrap();
        let (second, second_delay) = next_fanout_retry(&restored, 5, 0, 0).unwrap();

        assert_eq!(first.attempt, 1);
        assert_eq!(first_delay, 5);
        assert_eq!(second.attempt, 2);
        assert_eq!(second_delay, 10);
        assert_eq!(second.cursor, initial.cursor);
        assert_eq!(second.expires_at, initial.expires_at);
    }

    #[test]
    fn durable_fanout_retry_stops_after_twelve_delivery_attempts() {
        let mut job = NewPostFanoutJob {
            event_json: "{}".to_string(),
            cursor: 17,
            sender_name: None,
            attempt: 0,
            expires_at: 1_000,
            series: None,
        };

        for expected_attempt in 1..MAX_FANOUT_ATTEMPTS {
            let (retry, _) = next_fanout_retry(&job, 5, 0, 0).unwrap();
            assert_eq!(retry.attempt, expected_attempt);
            job = retry;
        }

        assert!(next_fanout_retry(&job, 5, 0, 0).is_none());
    }

    #[test]
    fn durable_fanout_retry_preserves_provider_floor_within_job_lifetime() {
        let job = NewPostFanoutJob {
            event_json: "{}".to_string(),
            cursor: 17,
            sender_name: None,
            attempt: 0,
            expires_at: 10_000,
            series: None,
        };

        let (_, provider_delay) = next_fanout_retry(&job, 5, 3_600, 100).unwrap();
        let (_, lifetime_clamped_delay) = next_fanout_retry(&job, 5, u64::MAX, 100).unwrap();

        assert_eq!(provider_delay, 3_600);
        assert_eq!(lifetime_clamped_delay, 9_900);
    }

    #[tokio::test]
    async fn exhausted_fanout_page_preserves_its_known_successor() {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let _guard = fanout_test_lock().lock().await;
        let state = test_app_state(
            crate::config::Settings::new().unwrap(),
            pool.clone(),
            FcmClient::new_with_impl(Box::new(MockFcmSender::new())),
        );
        let current = NewPostFanoutJob {
            event_json: "{}".to_string(),
            cursor: 17,
            sender_name: None,
            attempt: MAX_FANOUT_ATTEMPTS - 1,
            expires_at: Timestamp::now().as_secs().saturating_add(3_600),
            series: None,
        };
        let successor = NewPostFanoutJob {
            cursor: 23,
            attempt: 0,
            ..current.clone()
        };
        let current_json = serde_json::to_string(&current).unwrap();
        let successor_json = serde_json::to_string(&successor).unwrap();
        let mut conn = pool.get().await.unwrap();
        redis::cmd("ZADD")
            .arg("new_post_fanout_jobs")
            .arg(0)
            .arg(&current_json)
            .query_async::<()>(&mut *conn)
            .await
            .unwrap();
        drop(conn);

        schedule_fanout_retry(
            &state,
            &current_json,
            &current,
            &test_event_id(17),
            0,
            "delivery",
            Some(&successor_json),
        )
        .await
        .unwrap();

        let mut conn = pool.get().await.unwrap();
        let current_score: Option<f64> = redis::cmd("ZSCORE")
            .arg("new_post_fanout_jobs")
            .arg(&current_json)
            .query_async(&mut *conn)
            .await
            .unwrap();
        let successor_score: Option<f64> = redis::cmd("ZSCORE")
            .arg("new_post_fanout_jobs")
            .arg(&successor_json)
            .query_async(&mut *conn)
            .await
            .unwrap();
        assert!(current_score.is_none());
        assert!(
            successor_score
                .is_some_and(|score| score > chrono::Utc::now().timestamp_millis() as f64),
            "the successor should inherit backoff instead of becoming immediately claimable"
        );
        redis::cmd("ZREM")
            .arg("new_post_fanout_jobs")
            .arg(&successor_json)
            .query_async::<()>(&mut *conn)
            .await
            .unwrap();
    }

    #[test]
    fn durable_fanout_job_expires_at_its_deadline() {
        let job = NewPostFanoutJob {
            event_json: "{}".to_string(),
            cursor: 0,
            sender_name: None,
            attempt: 9,
            expires_at: 100,
            series: None,
        };

        assert!(!fanout_job_expired(&job, 99));
        assert!(fanout_job_expired(&job, 100));
        assert!(fanout_job_expired(&job, 101));
    }

    #[test]
    fn test_video_recipient_claim_key_is_stable_across_edits() {
        let owner = Keys::generate();
        let recipient = Keys::generate();
        let added_recipient = Keys::generate();
        let first_event = EventBuilder::new(Kind::from(KIND_VIDEO), "first version")
            .tag(Tag::identifier("video:d-tag"))
            .tag(Tag::public_key(recipient.public_key()))
            .sign_with_keys(&owner)
            .unwrap();
        let edited_event = EventBuilder::new(Kind::from(KIND_VIDEO), "edited version")
            .tag(Tag::identifier("video:d-tag"))
            .tag(Tag::public_key(recipient.public_key()))
            .sign_with_keys(&owner)
            .unwrap();

        assert_ne!(first_event.id, edited_event.id);
        assert_eq!(
            video_recipient_claim_key(
                &first_event,
                &recipient.public_key(),
                NotificationType::Mention
            ),
            video_recipient_claim_key(
                &edited_event,
                &recipient.public_key(),
                NotificationType::Mention
            )
        );
        assert_eq!(
            video_recipient_claim_key(
                &first_event,
                &recipient.public_key(),
                NotificationType::Mention
            ),
            Some(format!(
                "34236:mention:{}:video:d-tag:{}",
                owner.public_key().to_hex(),
                recipient.public_key().to_hex()
            ))
        );
        assert_ne!(
            video_recipient_claim_key(
                &edited_event,
                &recipient.public_key(),
                NotificationType::Mention
            ),
            video_recipient_claim_key(
                &edited_event,
                &added_recipient.public_key(),
                NotificationType::Mention
            ),
            "a newly added recipient must have an independent delivery record"
        );
    }

    #[test]
    fn test_video_recipient_claim_key_separates_notification_types() {
        let owner = Keys::generate();
        let recipient = Keys::generate();
        let event = EventBuilder::new(Kind::from(KIND_VIDEO), "a new vine")
            .tag(Tag::identifier("video:d-tag"))
            .tag(Tag::public_key(recipient.public_key()))
            .sign_with_keys(&owner)
            .unwrap();

        // A bell and a mention for the same coordinate are different pushes
        // carrying different information, so one must not consume the other's
        // record for the coordinate TTL — a year by default.
        assert_ne!(
            video_recipient_claim_key(&event, &recipient.public_key(), NotificationType::NewPost),
            video_recipient_claim_key(&event, &recipient.public_key(), NotificationType::Mention),
            "a bell must not suppress a later mention on the same video"
        );
    }

    #[tokio::test]
    async fn test_video_coordinate_is_recorded_only_after_successful_delivery() {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let owner = Keys::generate();
        let recipient = Keys::generate();
        let fcm_token = format!("video-dedup-token-{}", recipient.public_key().to_hex());
        add_awake_test_token(&pool, &recipient.public_key(), &fcm_token)
            .await
            .unwrap();

        let mock_sender = MockFcmSender::new();
        mock_sender.set_error_for_token(&fcm_token, FcmError::InternalError);
        let state = test_app_state(
            crate::config::Settings::new().unwrap(),
            pool.clone(),
            FcmClient::new_with_impl(Box::new(mock_sender.clone())),
        );
        let first_event = EventBuilder::new(Kind::from(KIND_VIDEO), "first version")
            .tag(Tag::identifier("post-success-dedup"))
            .tag(Tag::public_key(recipient.public_key()))
            .sign_with_keys(&owner)
            .unwrap();
        let claim_key = video_recipient_claim_key(
            &first_event,
            &recipient.public_key(),
            NotificationType::Mention,
        )
        .unwrap();
        let redis_key = format!("dedup:{claim_key}");

        send_notification_to_user(
            &state,
            &first_event,
            &recipient.public_key(),
            NotificationType::Mention,
            &test_copy(),
            CancellationToken::new(),
        )
        .await
        .unwrap();

        assert_eq!(
            redis_store::get_cached_string(&pool, &redis_key)
                .await
                .unwrap(),
            None,
            "a failed FCM send must not mark the video recipient as notified"
        );

        mock_sender.clear();
        let successful_edit = EventBuilder::new(Kind::from(KIND_VIDEO), "successful edit")
            .tag(Tag::identifier("post-success-dedup"))
            .tag(Tag::public_key(recipient.public_key()))
            .sign_with_keys(&owner)
            .unwrap();
        send_notification_to_user(
            &state,
            &successful_edit,
            &recipient.public_key(),
            NotificationType::Mention,
            &test_copy(),
            CancellationToken::new(),
        )
        .await
        .unwrap();

        assert_eq!(mock_sender.get_sent_messages().len(), 1);
        assert_eq!(
            redis_store::get_cached_string(&pool, &redis_key)
                .await
                .unwrap(),
            Some("1".to_string()),
            "a successful FCM send must mark the video recipient as notified"
        );

        let later_edit = EventBuilder::new(Kind::from(KIND_VIDEO), "later edit")
            .tag(Tag::identifier("post-success-dedup"))
            .tag(Tag::public_key(recipient.public_key()))
            .sign_with_keys(&owner)
            .unwrap();
        send_notification_to_user(
            &state,
            &later_edit,
            &recipient.public_key(),
            NotificationType::Mention,
            &test_copy(),
            CancellationToken::new(),
        )
        .await
        .unwrap();

        assert_eq!(
            mock_sender.get_sent_messages().len(),
            1,
            "a recorded coordinate must suppress later edits for the same recipient"
        );

        redis_store::remove_token(&pool, &recipient.public_key(), &fcm_token)
            .await
            .unwrap();
        let mut conn = pool.get().await.unwrap();
        redis::cmd("DEL")
            .arg(redis_key)
            .query_async::<()>(&mut *conn)
            .await
            .unwrap();
    }

    #[test]
    fn test_a_mention_satisfies_the_bell_record_but_not_the_reverse() {
        // The asymmetry is the whole point: a mention names the video, so it
        // covers the bell, but a bell says nothing about being mentioned.
        assert_eq!(
            satisfied_video_claims(NotificationType::Mention),
            vec![NotificationType::Mention, NotificationType::NewPost]
        );
        assert_eq!(
            satisfied_video_claims(NotificationType::NewPost),
            vec![NotificationType::NewPost]
        );
        assert_eq!(
            satisfied_video_claims(NotificationType::Comment),
            vec![NotificationType::Comment]
        );
    }

    #[tokio::test]
    async fn test_a_mention_suppresses_a_later_bell_on_the_same_video() {
        // The other direction of the same rule. `watcher_page_targets` already
        // says mention wins over bell on overlap; that has to hold across edits
        // too. A watcher who was `p`-tagged in the original and dropped from the
        // edit resolves to a bare NewPost target on the edit, and without the
        // mention's record standing in for it they are told "posted a new vine"
        // about a video they were already pushed about.
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let owner = Keys::generate();
        let watcher = Keys::generate();
        let fcm_token = format!("mention-then-bell-{}", watcher.public_key().to_hex());
        add_awake_test_token(&pool, &watcher.public_key(), &fcm_token)
            .await
            .unwrap();

        let mock_sender = MockFcmSender::new();
        let state = test_app_state(
            crate::config::Settings::new().unwrap(),
            pool.clone(),
            FcmClient::new_with_impl(Box::new(mock_sender.clone())),
        );

        // The watcher is `p`-tagged on the original, so mention wins and the
        // bell is never delivered for this coordinate.
        let published = EventBuilder::new(Kind::from(KIND_VIDEO), "first version")
            .tag(Tag::identifier("mention-then-bell"))
            .tag(Tag::public_key(watcher.public_key()))
            .sign_with_keys(&owner)
            .unwrap();
        send_notification_to_user(
            &state,
            &published,
            &watcher.public_key(),
            NotificationType::Mention,
            &test_copy(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(
            mock_sender.get_sent_messages().len(),
            1,
            "the mention delivers"
        );

        // The creator edits the video and drops the `p` tag. The watcher is now
        // only a bell target for the same coordinate.
        let edit_dropping_mention = EventBuilder::new(Kind::from(KIND_VIDEO), "edited version")
            .tag(Tag::identifier("mention-then-bell"))
            .sign_with_keys(&owner)
            .unwrap();
        send_notification_to_user(
            &state,
            &edit_dropping_mention,
            &watcher.public_key(),
            NotificationType::NewPost,
            &test_copy(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(
            mock_sender.get_sent_messages().len(),
            1,
            "an edit must not re-announce an already-pushed video as a new post"
        );

        redis_store::remove_token(&pool, &watcher.public_key(), &fcm_token)
            .await
            .unwrap();
        let bell_key =
            video_recipient_claim_key(&published, &watcher.public_key(), NotificationType::NewPost)
                .unwrap();
        let mention_key =
            video_recipient_claim_key(&published, &watcher.public_key(), NotificationType::Mention)
                .unwrap();
        let mut conn = pool.get().await.unwrap();
        redis::cmd("DEL")
            .arg(format!("dedup:{bell_key}"))
            .arg(format!("dedup:{mention_key}"))
            .arg(redis_store::build_notify_rate_key(
                &watcher.public_key(),
                &owner.public_key(),
            ))
            .query_async::<()>(&mut *conn)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn test_a_legacy_video_claim_suppresses_type_scoped_delivery() {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let owner = Keys::generate();
        let watcher = Keys::generate();
        let fcm_token = format!("legacy-claim-{}", watcher.public_key().to_hex());
        add_awake_test_token(&pool, &watcher.public_key(), &fcm_token)
            .await
            .unwrap();

        let mock_sender = MockFcmSender::new();
        let state = test_app_state(
            crate::config::Settings::new().unwrap(),
            pool.clone(),
            FcmClient::new_with_impl(Box::new(mock_sender.clone())),
        );

        let event = EventBuilder::new(Kind::from(KIND_VIDEO), "edited version")
            .tag(Tag::identifier("legacy-claim"))
            .tag(Tag::public_key(watcher.public_key()))
            .sign_with_keys(&owner)
            .unwrap();
        let legacy_key = legacy_video_recipient_claim_key(&event, &watcher.public_key()).unwrap();
        redis_store::set_cached_string(&pool, &format!("dedup:{legacy_key}"), "1", 3600)
            .await
            .unwrap();

        send_notification_to_user(
            &state,
            &event,
            &watcher.public_key(),
            NotificationType::Mention,
            &test_copy(),
            CancellationToken::new(),
        )
        .await
        .unwrap();

        assert!(
            mock_sender.get_sent_messages().is_empty(),
            "a one-year legacy coordinate record must survive the key-format rollout"
        );

        redis_store::remove_token(&pool, &watcher.public_key(), &fcm_token)
            .await
            .unwrap();
        let mut conn = pool.get().await.unwrap();
        redis::cmd("DEL")
            .arg(format!("dedup:{legacy_key}"))
            .query_async::<()>(&mut *conn)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn test_muted_video_mention_falls_back_to_enabled_bell_for_watcher() {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let owner = Keys::generate();
        let watcher = Keys::generate();
        let fcm_token = format!("mention-fallback-{}", watcher.public_key().to_hex());
        add_awake_test_token(&pool, &watcher.public_key(), &fcm_token)
            .await
            .unwrap();
        preferences::set_user_preferences(
            &pool,
            &watcher.public_key().to_hex(),
            &UserPreferences {
                kinds: vec![34236],
                ..Default::default()
            },
        )
        .await
        .unwrap();
        redis_store::replace_notify_subscriptions(
            &pool,
            &watcher.public_key(),
            &[owner.public_key()],
            1000,
            &test_event_id(1000),
        )
        .await
        .unwrap();

        let mock_sender = MockFcmSender::new();
        let state = test_app_state(
            crate::config::Settings::new().unwrap(),
            pool.clone(),
            FcmClient::new_with_impl(Box::new(mock_sender.clone())),
        );
        let event = EventBuilder::new(Kind::from(KIND_VIDEO), "mentioned watcher")
            .tag(Tag::identifier("mention-fallback"))
            .tag(Tag::public_key(watcher.public_key()))
            .sign_with_keys(&owner)
            .unwrap();

        send_notification_to_user(
            &state,
            &event,
            &watcher.public_key(),
            NotificationType::Mention,
            &test_copy(),
            CancellationToken::new(),
        )
        .await
        .unwrap();

        let sent = mock_sender.get_sent_messages();
        assert_eq!(sent.len(), 1);
        let payload_type = sent[0].1.data.as_ref().and_then(|data| data.get("type"));
        assert_eq!(
            payload_type,
            Some(&"newPost".to_string()),
            "the muted mention should deliver the bell the watcher enabled"
        );

        redis_store::remove_token(&pool, &watcher.public_key(), &fcm_token)
            .await
            .unwrap();
        preferences::delete_user_preferences(&pool, &watcher.public_key().to_hex())
            .await
            .unwrap();
        let mut conn = pool.get().await.unwrap();
        let bell_key =
            video_recipient_claim_key(&event, &watcher.public_key(), NotificationType::NewPost)
                .unwrap();
        redis::cmd("DEL")
            .arg(format!("dedup:{bell_key}"))
            .arg(redis_store::build_notify_rate_key(
                &watcher.public_key(),
                &owner.public_key(),
            ))
            .arg(format!("notify_subs:{}", watcher.public_key().to_hex()))
            .arg(format!("notify_subs_ts:{}", watcher.public_key().to_hex()))
            .arg(format!("notify_watchers:{}", owner.public_key().to_hex()))
            .query_async::<()>(&mut *conn)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn test_a_rate_limited_bell_records_the_video_coordinate() {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let owner = Keys::generate();
        let watcher = Keys::generate();
        let fcm_token = format!("rate-limited-claim-{}", watcher.public_key().to_hex());
        add_awake_test_token(&pool, &watcher.public_key(), &fcm_token)
            .await
            .unwrap();

        let rate_key =
            redis_store::build_notify_rate_key(&watcher.public_key(), &owner.public_key());
        redis_store::set_cached_string(&pool, &rate_key, "1", 3600)
            .await
            .unwrap();
        let mock_sender = MockFcmSender::new();
        let state = test_app_state(
            crate::config::Settings::new().unwrap(),
            pool.clone(),
            FcmClient::new_with_impl(Box::new(mock_sender.clone())),
        );

        let event = EventBuilder::new(Kind::from(KIND_VIDEO), "inside the window")
            .tag(Tag::identifier("rate-limited-claim"))
            .sign_with_keys(&owner)
            .unwrap();
        send_notification_to_user(
            &state,
            &event,
            &watcher.public_key(),
            NotificationType::NewPost,
            &test_copy(),
            CancellationToken::new(),
        )
        .await
        .unwrap();

        let claim_key =
            video_recipient_claim_key(&event, &watcher.public_key(), NotificationType::NewPost)
                .unwrap();
        let record = redis_store::get_cached_string(&pool, &format!("dedup:{claim_key}"))
            .await
            .unwrap();
        assert!(
            mock_sender.get_sent_messages().is_empty(),
            "the rate-limited video itself is suppressed"
        );
        assert!(
            record.is_some(),
            "a suppressed new-post push must still mark the coordinate"
        );

        let edit = EventBuilder::new(Kind::from(KIND_VIDEO), "later edit")
            .tag(Tag::identifier("rate-limited-claim"))
            .sign_with_keys(&owner)
            .unwrap();
        let mut conn = pool.get().await.unwrap();
        redis::cmd("DEL")
            .arg(&rate_key)
            .query_async::<()>(&mut *conn)
            .await
            .unwrap();
        send_notification_to_user(
            &state,
            &edit,
            &watcher.public_key(),
            NotificationType::NewPost,
            &test_copy(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert!(
            mock_sender.get_sent_messages().is_empty(),
            "a later edit of the suppressed video must stay quiet"
        );

        redis_store::remove_token(&pool, &watcher.public_key(), &fcm_token)
            .await
            .unwrap();
        redis::cmd("DEL")
            .arg(format!("dedup:{claim_key}"))
            .query_async::<()>(&mut *conn)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn test_a_bookkeeping_failure_does_not_skip_the_video_claim() {
        // The post-send writes are bookkeeping: the push has already shipped, so
        // one of them failing must not take the others down with it. The
        // coordinate record is what stops a NIP-33 edit re-notifying, so losing
        // it because an unrelated write errored costs the user a duplicate push.
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let owner = Keys::generate();
        let watcher = Keys::generate();
        let fcm_token = format!("bookkeeping-{}", watcher.public_key().to_hex());
        add_awake_test_token(&pool, &watcher.public_key(), &fcm_token)
            .await
            .unwrap();

        let mock_sender = MockFcmSender::new();
        // `SETEX key 0 v` is a Redis error, so the rate-limit write fails while
        // the send itself succeeds. Reachable in production via
        // `NOSTR_PUSH__SERVICE__NEW_POST_RATE_LIMIT_SECS=0`, which nothing
        // validates at load.
        let mut settings = crate::config::Settings::new().unwrap();
        settings.service.new_post_rate_limit_secs = 0;
        let state = test_app_state(
            settings,
            pool.clone(),
            FcmClient::new_with_impl(Box::new(mock_sender.clone())),
        );

        let published = EventBuilder::new(Kind::from(KIND_VIDEO), "a new vine")
            .tag(Tag::identifier("bookkeeping-vid"))
            .sign_with_keys(&owner)
            .unwrap();
        let result = send_notification_to_user(
            &state,
            &published,
            &watcher.public_key(),
            NotificationType::NewPost,
            &test_copy(),
            CancellationToken::new(),
        )
        .await;

        let claim_key =
            video_recipient_claim_key(&published, &watcher.public_key(), NotificationType::NewPost)
                .unwrap();
        let record = redis_store::get_cached_string(&pool, &format!("dedup:{claim_key}"))
            .await
            .unwrap();

        let mut conn = pool.get().await.unwrap();
        let _: () = redis::cmd("DEL")
            .arg(format!("dedup:{claim_key}"))
            .query_async(&mut *conn)
            .await
            .unwrap();
        redis_store::remove_token(&pool, &watcher.public_key(), &fcm_token)
            .await
            .unwrap();

        assert_eq!(
            mock_sender.get_sent_messages().len(),
            1,
            "the push was delivered"
        );
        assert!(
            record.is_some(),
            "a delivered video push must record its coordinate, or the next edit re-notifies"
        );
        assert!(result.is_ok(), "a delivered push must not report failure");
    }

    #[tokio::test]
    async fn test_a_failed_claim_write_is_not_reported_as_a_delivery_failure() {
        // Same class as the test above, one write further down: the claim loop.
        // A delivered push that returns `Err` is not just cosmetic. The caller
        // logs it as a failed notification, and the remaining post-send work,
        // including invalid-token removal, is skipped.
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let owner = Keys::generate();
        let watcher = Keys::generate();
        let fcm_token = format!("claim-write-{}", watcher.public_key().to_hex());
        add_awake_test_token(&pool, &watcher.public_key(), &fcm_token)
            .await
            .unwrap();

        let mock_sender = MockFcmSender::new();
        let mut settings = crate::config::Settings::new().unwrap();
        // Makes the coordinate `SETEX` error while the send still succeeds.
        settings.service.video_coordinate_dedup_ttl_secs = 0;
        let state = test_app_state(
            settings,
            pool.clone(),
            FcmClient::new_with_impl(Box::new(mock_sender.clone())),
        );

        let published = EventBuilder::new(Kind::from(KIND_VIDEO), "a new vine")
            .tag(Tag::identifier("claim-write-vid"))
            .tag(Tag::public_key(watcher.public_key()))
            .sign_with_keys(&owner)
            .unwrap();
        let result = send_notification_to_user(
            &state,
            &published,
            &watcher.public_key(),
            NotificationType::Mention,
            &test_copy(),
            CancellationToken::new(),
        )
        .await;

        // Without this the test could pass vacuously, by the claim write
        // quietly succeeding and there being nothing to survive.
        let claim_key =
            video_recipient_claim_key(&published, &watcher.public_key(), NotificationType::Mention)
                .unwrap();
        let record = redis_store::get_cached_string(&pool, &format!("dedup:{claim_key}"))
            .await
            .unwrap();

        redis_store::remove_token(&pool, &watcher.public_key(), &fcm_token)
            .await
            .unwrap();

        assert_eq!(
            mock_sender.get_sent_messages().len(),
            1,
            "the push was delivered"
        );
        assert!(
            record.is_none(),
            "the claim write must actually have failed, or this test proves nothing"
        );
        assert!(
            result.is_ok(),
            "a bookkeeping write failing is not a delivery failure"
        );
    }

    #[tokio::test]
    async fn test_a_failed_claim_write_still_removes_the_invalid_token() {
        // The consequence the test above only implies. Invalid-token removal
        // runs after the claim writes, so a `?` on them strands a token FCM has
        // already rejected: every later push to this user pays for a delivery
        // that cannot land, and nothing retries the removal.
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let owner = Keys::generate();
        let watcher = Keys::generate();
        // Two tokens: one has to succeed, or `success_count` stays 0 and the
        // claim write this test needs to fail never runs at all.
        let live_token = format!("live-{}", watcher.public_key().to_hex());
        let stale_token = format!("stale-{}", watcher.public_key().to_hex());
        add_awake_test_token(&pool, &watcher.public_key(), &live_token)
            .await
            .unwrap();
        add_awake_test_token(&pool, &watcher.public_key(), &stale_token)
            .await
            .unwrap();

        let mock_sender = MockFcmSender::new();
        mock_sender.set_error_for_token(&stale_token, FcmError::TokenNotRegistered);
        let mut settings = crate::config::Settings::new().unwrap();
        // Makes both coordinate `SETEX` calls error while the send succeeds.
        settings.service.video_coordinate_dedup_ttl_secs = 0;
        let state = test_app_state(
            settings,
            pool.clone(),
            FcmClient::new_with_impl(Box::new(mock_sender.clone())),
        );

        let published = EventBuilder::new(Kind::from(KIND_VIDEO), "a new vine")
            .tag(Tag::identifier("stale-token-vid"))
            .tag(Tag::public_key(watcher.public_key()))
            .sign_with_keys(&owner)
            .unwrap();
        let result = send_notification_to_user(
            &state,
            &published,
            &watcher.public_key(),
            NotificationType::Mention,
            &test_copy(),
            CancellationToken::new(),
        )
        .await;

        let claim_key =
            video_recipient_claim_key(&published, &watcher.public_key(), NotificationType::Mention)
                .unwrap();
        let record = redis_store::get_cached_string(&pool, &format!("dedup:{claim_key}"))
            .await
            .unwrap();
        let remaining = redis_store::get_tokens_for_pubkey(&pool, &watcher.public_key())
            .await
            .unwrap();

        redis_store::remove_token(&pool, &watcher.public_key(), &live_token)
            .await
            .unwrap();
        redis_store::remove_token(&pool, &watcher.public_key(), &stale_token)
            .await
            .unwrap();

        assert!(
            record.is_none(),
            "the claim write must actually have failed, or this test proves nothing"
        );
        assert!(
            result.is_ok(),
            "a bookkeeping failure is not a send failure"
        );
        assert!(
            !remaining.contains(&stale_token),
            "a token FCM reported as unregistered must be removed even when the claim write failed"
        );
        assert!(
            remaining.contains(&live_token),
            "the token that delivered must survive"
        );
    }

    #[tokio::test]
    async fn test_a_bell_does_not_suppress_a_later_mention_on_the_same_video() {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let owner = Keys::generate();
        let watcher = Keys::generate();
        let fcm_token = format!("bell-then-mention-{}", watcher.public_key().to_hex());
        add_awake_test_token(&pool, &watcher.public_key(), &fcm_token)
            .await
            .unwrap();

        let mock_sender = MockFcmSender::new();
        let state = test_app_state(
            crate::config::Settings::new().unwrap(),
            pool.clone(),
            FcmClient::new_with_impl(Box::new(mock_sender.clone())),
        );

        // The bell fires first: the watcher is not `p`-tagged on the original.
        let published = EventBuilder::new(Kind::from(KIND_VIDEO), "first version")
            .tag(Tag::identifier("bell-then-mention"))
            .sign_with_keys(&owner)
            .unwrap();
        send_notification_to_user(
            &state,
            &published,
            &watcher.public_key(),
            NotificationType::NewPost,
            &test_copy(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(
            mock_sender.get_sent_messages().len(),
            1,
            "the bell delivers"
        );

        // The creator then edits the video and `p`-tags the watcher. That is a
        // different notification carrying different information, so it must not
        // be eaten by the bell's record for the same coordinate.
        let edit_adding_mention = EventBuilder::new(Kind::from(KIND_VIDEO), "edited version")
            .tag(Tag::identifier("bell-then-mention"))
            .tag(Tag::public_key(watcher.public_key()))
            .sign_with_keys(&owner)
            .unwrap();
        send_notification_to_user(
            &state,
            &edit_adding_mention,
            &watcher.public_key(),
            NotificationType::Mention,
            &test_copy(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(
            mock_sender.get_sent_messages().len(),
            2,
            "a delivered bell must not suppress a later mention on the same video"
        );

        // The per-type record still works within its own type: a second edit
        // does not re-notify the mention.
        let further_edit = EventBuilder::new(Kind::from(KIND_VIDEO), "second edit")
            .tag(Tag::identifier("bell-then-mention"))
            .tag(Tag::public_key(watcher.public_key()))
            .sign_with_keys(&owner)
            .unwrap();
        send_notification_to_user(
            &state,
            &further_edit,
            &watcher.public_key(),
            NotificationType::Mention,
            &test_copy(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(
            mock_sender.get_sent_messages().len(),
            2,
            "the mention's own record still suppresses a repeat edit"
        );

        redis_store::remove_token(&pool, &watcher.public_key(), &fcm_token)
            .await
            .unwrap();
        let bell_key =
            video_recipient_claim_key(&published, &watcher.public_key(), NotificationType::NewPost)
                .unwrap();
        let mention_key =
            video_recipient_claim_key(&published, &watcher.public_key(), NotificationType::Mention)
                .unwrap();
        let mut conn = pool.get().await.unwrap();
        redis::cmd("DEL")
            .arg(format!("dedup:{bell_key}"))
            .arg(format!("dedup:{mention_key}"))
            .arg(redis_store::build_notify_rate_key(
                &watcher.public_key(),
                &owner.public_key(),
            ))
            .query_async::<()>(&mut *conn)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn test_a_failed_send_does_not_burn_the_rate_limit_window() {
        // Check-then-set-on-success is a deliberate choice over `SET NX EX`, and
        // this is the behaviour it was chosen for: an FCM blip must not cost the
        // watcher an hour of bells. The comment above the write says so and asks
        // that it not be "fixed" later, which is precisely why it needs a test
        // rather than a comment.
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let owner = Keys::generate();
        let watcher = Keys::generate();
        let fcm_token = format!("failed-send-{}", watcher.public_key().to_hex());
        add_awake_test_token(&pool, &watcher.public_key(), &fcm_token)
            .await
            .unwrap();

        let mock_sender = MockFcmSender::new();
        // Transient, not `TokenNotRegistered`: the token stays registered so the
        // next attempt can still succeed, which is the case the window protects.
        mock_sender.set_error_for_token(&fcm_token, FcmError::InternalError);
        let state = test_app_state(
            crate::config::Settings::new().unwrap(),
            pool.clone(),
            FcmClient::new_with_impl(Box::new(mock_sender.clone())),
        );

        let published = EventBuilder::new(Kind::from(KIND_VIDEO), "a new vine")
            .tag(Tag::identifier("failed-send"))
            .sign_with_keys(&owner)
            .unwrap();
        send_notification_to_user(
            &state,
            &published,
            &watcher.public_key(),
            NotificationType::NewPost,
            &test_copy(),
            CancellationToken::new(),
        )
        .await
        .unwrap();

        let rate_key =
            redis_store::build_notify_rate_key(&watcher.public_key(), &owner.public_key());
        let marker = redis_store::get_cached_string(&pool, &rate_key)
            .await
            .unwrap();

        // Cleanup before the assertions, so a failure does not leave a
        // registered token behind in the developer's Redis.
        redis_store::remove_token(&pool, &watcher.public_key(), &fcm_token)
            .await
            .unwrap();

        assert!(
            mock_sender.get_sent_messages().is_empty(),
            "the send was supposed to fail"
        );
        assert!(
            marker.is_none(),
            "a bell nobody received must not consume the watcher's hour"
        );
    }

    #[test]
    fn test_find_comment_recipients_reply_notifies_root_and_parent_authors() {
        let actor = Keys::generate();
        let video_owner = Keys::generate();
        let parent_comment_author = Keys::generate();

        // A NIP-22 reply to a comment on a video: the uppercase `P` is the root
        // author (the video owner) and the lowercase `p` is the parent comment's
        // author. Both must be notified, and they are distinct pubkeys here.
        let event = EventBuilder::new(Kind::from(1111), "replying")
            .tag(Tag::parse(["P", video_owner.public_key().to_hex().as_str()]).unwrap())
            .tag(Tag::public_key(parent_comment_author.public_key()))
            .sign_with_keys(&actor)
            .unwrap();

        let recipients = find_comment_recipients(&event);
        assert_eq!(recipients.len(), 2);
        assert!(recipients.contains(&video_owner.public_key()));
        assert!(recipients.contains(&parent_comment_author.public_key()));
    }

    #[test]
    fn test_find_comment_recipients_top_level_dedups_root_and_parent() {
        let actor = Keys::generate();
        let video_owner = Keys::generate();

        // A top-level comment on a video: the parent scope equals the root scope,
        // so uppercase `P` and lowercase `p` both point at the video owner. The
        // owner must be notified exactly once.
        let event = EventBuilder::new(Kind::from(1111), "nice video")
            .tag(Tag::parse(["P", video_owner.public_key().to_hex().as_str()]).unwrap())
            .tag(Tag::public_key(video_owner.public_key()))
            .sign_with_keys(&actor)
            .unwrap();

        let recipients = find_comment_recipients(&event);
        assert_eq!(recipients, vec![video_owner.public_key()]);
    }

    #[test]
    fn test_find_comment_recipients_none_without_author_tags() {
        let actor = Keys::generate();

        // A NIP-22 comment scoped to an external identity (`I`/`i`, e.g. a URL)
        // carries no `P`/`p` author tags, so there is nobody to notify.
        let event = EventBuilder::new(Kind::from(1111), "nice article")
            .tag(Tag::parse(["I", "https://example.com/article"]).unwrap())
            .tag(Tag::parse(["K", "web"]).unwrap())
            .sign_with_keys(&actor)
            .unwrap();

        let recipients = find_comment_recipients(&event);
        assert!(recipients.is_empty());
    }

    #[test]
    fn kind_one_is_ignored_while_supported_content_remains_enabled() {
        let sender = Keys::generate();
        let target = Keys::generate();
        let defaults = UserPreferences::from(&crate::config::DefaultPreferences::default());
        let text_note = EventBuilder::text_note("A text-note reply")
            .tag(Tag::event(EventId::all_zeros()))
            .tag(Tag::public_key(target.public_key()))
            .sign_with_keys(&sender)
            .unwrap();
        let comment = EventBuilder::new(Kind::from(1111), "A video comment")
            .tag(Tag::public_key(target.public_key()))
            .sign_with_keys(&sender)
            .unwrap();
        let mention = EventBuilder::new(Kind::from(30023), "A long-form mention")
            .tag(Tag::public_key(target.public_key()))
            .sign_with_keys(&sender)
            .unwrap();

        assert!(content_notification_targets(&text_note).is_none());

        for (event, expected_type) in [
            (comment, NotificationType::Comment),
            (mention, NotificationType::Mention),
        ] {
            let targets = content_notification_targets(&event).unwrap();
            assert_eq!(targets.len(), 1);
            assert_eq!(targets[0].notification_type, expected_type);
            assert!(targets[0].notification_type.is_enabled(&defaults));
        }
    }

    // =========================================================================
    // Service Targeting Tests
    // =========================================================================

    #[test]
    fn test_is_event_for_service_targeted() {
        let sender = Keys::generate();
        let service = Keys::generate();

        let event = EventBuilder::new(Kind::from(KIND_REGISTRATION), "encrypted_content")
            .tag(Tag::public_key(service.public_key()))
            .sign_with_keys(&sender)
            .unwrap();

        assert!(is_event_for_service(&event, &service.public_key()));
    }

    #[test]
    fn test_is_event_for_service_not_targeted() {
        let sender = Keys::generate();
        let service = Keys::generate();
        let other_service = Keys::generate();

        // Event targeted to a different service
        let event = EventBuilder::new(Kind::from(KIND_REGISTRATION), "encrypted_content")
            .tag(Tag::public_key(other_service.public_key()))
            .sign_with_keys(&sender)
            .unwrap();

        assert!(!is_event_for_service(&event, &service.public_key()));
    }

    #[test]
    fn test_is_event_for_service_no_p_tag() {
        let sender = Keys::generate();
        let service = Keys::generate();

        // Event without p-tag
        let event = EventBuilder::new(Kind::from(KIND_REGISTRATION), "encrypted_content")
            .sign_with_keys(&sender)
            .unwrap();

        assert!(!is_event_for_service(&event, &service.public_key()));
    }

    #[test]
    fn test_is_event_for_service_multiple_p_tags() {
        let sender = Keys::generate();
        let service = Keys::generate();
        let other = Keys::generate();

        // Event with multiple p-tags, one of which is our service
        let event = EventBuilder::new(Kind::from(KIND_REGISTRATION), "encrypted_content")
            .tag(Tag::public_key(other.public_key()))
            .tag(Tag::public_key(service.public_key()))
            .sign_with_keys(&sender)
            .unwrap();

        assert!(is_event_for_service(&event, &service.public_key()));
    }

    // =========================================================================
    // Authoritative Target Field Tests (referenced event id + addressable coord)
    // =========================================================================

    #[test]
    fn test_insert_reference_fields_like_with_addressable_coordinate() {
        let actor = Keys::generate();
        let owner = Keys::generate();
        let video_event_id = "c".repeat(64);
        let address = format!("34236:{}:my-vine-id", owner.public_key().to_hex());

        // A like (kind 7) on a video carries a lowercase `a` coordinate plus the
        // video event id in `e` and the owner in `p`.
        let event = EventBuilder::new(Kind::Reaction, "+")
            .tag(Tag::parse(["e", video_event_id.as_str()]).unwrap())
            .tag(Tag::parse(["a", address.as_str()]).unwrap())
            .tag(Tag::public_key(owner.public_key()))
            .tag(Tag::parse(["k", "34236"]).unwrap())
            .sign_with_keys(&actor)
            .unwrap();

        let mut data: std::collections::HashMap<String, String> = std::collections::HashMap::new();
        insert_reference_fields(&mut data, &event);

        assert_eq!(data.get("referencedEventId"), Some(&video_event_id));
        assert_eq!(data.get("referencedAddress"), Some(&address));
        assert_eq!(data.get("referencedKind"), Some(&"34236".to_string()));
        assert_eq!(
            data.get("referencedAuthorPubkey"),
            Some(&owner.public_key().to_hex())
        );
        assert_eq!(data.get("referencedDTag"), Some(&"my-vine-id".to_string()));
    }

    #[test]
    fn test_insert_video_reference_fields_uses_trigger_identity() {
        let owner = Keys::generate();
        let event = EventBuilder::new(Kind::from(34236), "inspired video")
            .tag(Tag::identifier("video:d-tag"))
            .sign_with_keys(&owner)
            .unwrap();
        let address = format!("34236:{}:video:d-tag", owner.public_key().to_hex());

        let mut data = std::collections::HashMap::new();
        insert_trigger_reference_fields(&mut data, &event);

        assert_eq!(data.get("referencedEventId"), Some(&event.id.to_hex()));
        assert_eq!(data.get("referencedAddress"), Some(&address));
        assert_eq!(data.get("referencedKind"), Some(&"34236".to_string()));
        assert_eq!(
            data.get("referencedAuthorPubkey"),
            Some(&owner.public_key().to_hex())
        );
        assert_eq!(data.get("referencedDTag"), Some(&"video:d-tag".to_string()));
    }

    #[test]
    fn test_insert_reference_fields_prefers_nip22_root_scope() {
        let actor = Keys::generate();
        let owner = Keys::generate();
        let root_video_id = "a".repeat(64);
        let parent_comment_id = "b".repeat(64);
        let address = format!("34236:{}:root-vine", owner.public_key().to_hex());

        // A NIP-22 comment (kind 1111): the uppercase root scope (`A`/`E`) is the
        // video; the lowercase parent (`a`/`e`) is the comment being replied to.
        // The authoritative target must be the root video, not the parent comment.
        let event = EventBuilder::new(Kind::from(1111), "nice!")
            .tag(Tag::parse(["E", root_video_id.as_str()]).unwrap())
            .tag(Tag::parse(["A", address.as_str()]).unwrap())
            .tag(Tag::parse(["K", "34236"]).unwrap())
            .tag(Tag::parse(["e", parent_comment_id.as_str()]).unwrap())
            .tag(Tag::parse(["k", "1111"]).unwrap())
            .sign_with_keys(&actor)
            .unwrap();

        let mut data: std::collections::HashMap<String, String> = std::collections::HashMap::new();
        insert_reference_fields(&mut data, &event);

        // Anchors to the root video, NOT the parent comment.
        assert_eq!(data.get("referencedEventId"), Some(&root_video_id));
        assert_eq!(data.get("referencedAddress"), Some(&address));
        assert_eq!(
            data.get("referencedAuthorPubkey"),
            Some(&owner.public_key().to_hex())
        );
        assert_eq!(data.get("referencedDTag"), Some(&"root-vine".to_string()));
    }

    #[test]
    fn test_insert_reference_fields_event_id_only_when_no_coordinate() {
        let actor = Keys::generate();
        let comment_id = "d".repeat(64);

        // A like on a comment (kind 1111 target) has an `e` tag but no `a` tag.
        let event = EventBuilder::new(Kind::Reaction, "+")
            .tag(Tag::parse(["e", comment_id.as_str()]).unwrap())
            .tag(Tag::parse(["k", "1111"]).unwrap())
            .sign_with_keys(&actor)
            .unwrap();

        let mut data: std::collections::HashMap<String, String> = std::collections::HashMap::new();
        insert_reference_fields(&mut data, &event);

        assert_eq!(data.get("referencedEventId"), Some(&comment_id));
        assert!(!data.contains_key("referencedAddress"));
        assert!(!data.contains_key("referencedDTag"));
        assert!(!data.contains_key("referencedAuthorPubkey"));
        assert!(!data.contains_key("referencedKind"));
    }

    #[test]
    fn test_insert_reference_fields_none_when_no_reference_tags() {
        let actor = Keys::generate();
        let target = Keys::generate();

        // A mention carries only a `p` tag: no addressable target, no event ref.
        let event = EventBuilder::text_note("hey @you")
            .tag(Tag::public_key(target.public_key()))
            .sign_with_keys(&actor)
            .unwrap();

        let mut data: std::collections::HashMap<String, String> = std::collections::HashMap::new();
        insert_reference_fields(&mut data, &event);

        assert!(data.is_empty());
    }

    #[test]
    fn test_insert_reference_fields_preserves_colons_in_dtag() {
        let actor = Keys::generate();
        let owner = Keys::generate();
        // A d-tag may itself contain ':'; the split must keep it intact.
        let address = format!("34236:{}:weird:d:tag", owner.public_key().to_hex());

        let event = EventBuilder::new(Kind::Reaction, "+")
            .tag(Tag::parse(["a", address.as_str()]).unwrap())
            .sign_with_keys(&actor)
            .unwrap();

        let mut data: std::collections::HashMap<String, String> = std::collections::HashMap::new();
        insert_reference_fields(&mut data, &event);

        assert_eq!(data.get("referencedAddress"), Some(&address));
        assert_eq!(data.get("referencedDTag"), Some(&"weird:d:tag".to_string()));
    }

    #[test]
    fn coalesce_target_groups_by_the_direct_reference() {
        let actor = Keys::generate();
        let comment_id = "c".repeat(64);
        let comment_coordinate = format!("1111:{}:comment-1", "a".repeat(64));
        let root_coordinate = format!("34236:{}:video-1", "b".repeat(64));

        // A reaction that carries both the direct references and a NIP-22 root
        // `A` tag: grouping must follow the comment, not the root video.
        let event = EventBuilder::new(Kind::Reaction, "+")
            .tag(Tag::parse(["e", comment_id.as_str()]).unwrap())
            .tag(Tag::parse(["a", comment_coordinate.as_str()]).unwrap())
            .tag(Tag::parse(["A", root_coordinate.as_str()]).unwrap())
            .sign_with_keys(&actor)
            .unwrap();

        let target = coalesce_target(&event).expect("direct references exist");
        assert_eq!(target.key, format!("a:{comment_coordinate}"));
        assert_eq!(target.event_id.as_deref(), Some(comment_id.as_str()));
        assert_eq!(
            target.address.as_ref().map(|a| a.address.as_str()),
            Some(root_coordinate.as_str()),
            "the payload keeps the root-aware coordinate the immediate push uses"
        );
    }

    #[test]
    fn coalesce_target_uses_the_last_direct_event_reference() {
        let actor = Keys::generate();
        let root_id = "d".repeat(64);
        let reacted_id = "e".repeat(64);

        // NIP-25: when a reaction carries both the root and the reacted event,
        // the reacted event is the last `e` tag. Grouping must follow it; the
        // payload's routing field keeps its pre-existing first-`e` value.
        let event = EventBuilder::new(Kind::Reaction, "+")
            .tag(Tag::parse(["e", root_id.as_str()]).unwrap())
            .tag(Tag::parse(["e", reacted_id.as_str()]).unwrap())
            .sign_with_keys(&actor)
            .unwrap();

        let target = coalesce_target(&event).expect("references exist");
        assert_eq!(target.key, format!("e:{reacted_id}"));
        assert_eq!(
            target.event_id.as_deref(),
            Some(root_id.as_str()),
            "payload routing keeps the pre-existing first-e behavior"
        );
    }

    #[test]
    fn coalesce_target_falls_back_to_the_root_and_accepts_none() {
        let actor = Keys::generate();
        let root_coordinate = format!("34236:{}:video-1", "b".repeat(64));

        let root_only = EventBuilder::new(Kind::Reaction, "+")
            .tag(Tag::parse(["A", root_coordinate.as_str()]).unwrap())
            .sign_with_keys(&actor)
            .unwrap();
        let target = coalesce_target(&root_only).expect("a root reference is still a target");
        assert_eq!(target.key, format!("a:{root_coordinate}"));

        let bare = EventBuilder::new(Kind::Reaction, "+")
            .sign_with_keys(&actor)
            .unwrap();
        assert!(coalesce_target(&bare).is_none());
    }

    /// End to end for the coalescing contract: two immediate pushes, then a
    /// summary sharing their collapse key. iOS replaces the earlier banner from
    /// that key; Android banner replacement depends on the client (see the
    /// plan's accepted losses), so this asserts the wire contract only.
    #[tokio::test]
    async fn frequency_capped_like_refunds_its_coalescing_charge() {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let mut settings = crate::config::Settings::new().unwrap();
        settings.service.allowed_pubkeys.clear();
        settings.service.delivery.hourly_cap = 1;
        settings.service.recipient_throttle_capacity = 100;
        let owner = Keys::generate().public_key();
        let device = format!("capped-like-{}", owner.to_hex());
        add_awake_test_token(&pool, &owner, &device).await.unwrap();
        choose_delivery(&pool, &owner, preferences::DeliveryMode::Summarized).await;
        assert!(crate::notification_delivery::reserve_budget(
            &pool,
            &owner,
            "event:earlier-comment",
            &settings.service.delivery,
        )
        .await
        .unwrap());
        let mock = MockFcmSender::new();
        let state = test_app_state(
            settings,
            pool.clone(),
            FcmClient::new_with_impl(Box::new(mock.clone())),
        );
        let like = EventBuilder::new(Kind::Reaction, "+")
            .tag(Tag::event(test_event_id(987)))
            .tag(Tag::public_key(owner))
            .sign_with_keys(&Keys::generate())
            .unwrap();
        send_notification_to_user(
            &state,
            &like,
            &owner,
            NotificationType::Like,
            &test_copy(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert!(mock.get_sent_messages().is_empty());
        let mut conn = pool.get().await.unwrap();
        let emitted: u64 = redis::cmd("ZCARD")
            .arg(format!("{}{}", coalesce::EMITTED_PREFIX, owner.to_hex()))
            .query_async(&mut *conn)
            .await
            .unwrap();
        assert_eq!(emitted, 0, "a capped like emitted no notification");
        let remaining: f64 = redis::cmd("HGET")
            .arg(format!("{}{}", coalesce::THROTTLE_PREFIX, owner.to_hex()))
            .arg("tokens")
            .query_async(&mut *conn)
            .await
            .unwrap();
        assert_eq!(remaining, 100.0);
        drop(conn);
        redis_store::remove_token(&pool, &owner, &device)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn targetless_like_is_ignored_in_both_delivery_modes() {
        let pool = test_redis_pool().await.expect("Redis required");
        let owner = Keys::generate().public_key();
        let device = format!("synthetic-targetless-{}", owner.to_hex());
        add_awake_test_token(&pool, &owner, &device).await.unwrap();
        let mock = MockFcmSender::new();
        let mut state = test_app_state(
            crate::config::Settings::new().unwrap(),
            pool.clone(),
            FcmClient::new_with_impl(Box::new(mock.clone())),
        );
        state.settings.service.coalesce_immediate_limit = 0;
        for mode in [
            preferences::DeliveryMode::Instant,
            preferences::DeliveryMode::Summarized,
        ] {
            choose_delivery(&pool, &owner, mode).await;
            let like = EventBuilder::new(Kind::Reaction, "+")
                .tag(Tag::public_key(owner))
                .sign_with_keys(&Keys::generate())
                .unwrap();
            handle_content_event(&state, &like, CancellationToken::new())
                .await
                .unwrap();
            assert!(mock.get_sent_messages().is_empty(), "{mode:?}");
        }
        redis_store::remove_token(&pool, &owner, &device)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn ineligible_public_activity_does_not_persist_work_markers() {
        let pool = test_redis_pool().await.expect("Redis is required");
        for (registered, expired, blocked) in [
            (false, false, false),
            (true, true, false),
            (true, false, true),
        ] {
            let owner = Keys::generate().public_key();
            let device = format!("synthetic-static-gate-{}", owner.to_hex());
            if registered {
                add_awake_test_token(&pool, &owner, &device).await.unwrap();
            }
            let mut settings = crate::config::Settings::new().unwrap();
            settings.service.allowed_pubkeys = if blocked {
                vec![Keys::generate().public_key().to_hex()]
            } else {
                vec![]
            };
            let state = test_app_state(
                settings,
                pool.clone(),
                FcmClient::new_with_impl(Box::new(MockFcmSender::new())),
            );
            let event = EventBuilder::new(Kind::Reaction, "+")
                .tag(Tag::public_key(owner))
                .tag(Tag::event(EventId::all_zeros()))
                .custom_created_at(Timestamp::from(
                    Timestamp::now().as_secs() - if expired { 7200 } else { 0 },
                ))
                .sign_with_keys(&Keys::generate())
                .unwrap();
            send_notification_to_user(
                &state,
                &event,
                &owner,
                NotificationType::Like,
                &test_copy(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
            let mut conn = pool.get().await.unwrap();
            let markers: Vec<String> = redis::cmd("KEYS")
                .arg(format!("notification_work_generation:{}:*", owner.to_hex()))
                .query_async(&mut *conn)
                .await
                .unwrap();
            assert!(markers.is_empty(), "registered={registered}, expired={expired}, blocked={blocked} must not persist delivery work");
            drop(conn);
            if registered {
                redis_store::remove_token(&pool, &owner, &device)
                    .await
                    .unwrap();
            }
        }
    }

    #[tokio::test]
    async fn like_bursts_coalesce_after_the_immediate_limit() {
        let _guard = crate::coalesce::test_lock().lock().await;
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        {
            let mut conn = pool.get().await.unwrap();
            redis::cmd("DEL")
                .arg(crate::coalesce::DUE_KEY)
                .arg(crate::coalesce::LEASES_KEY)
                .query_async::<i64>(&mut *conn)
                .await
                .unwrap();
        }

        let mut settings = crate::config::Settings::new().unwrap();
        settings.service.coalesce_immediate_limit = 2;
        settings.service.recipient_throttle_capacity = 100;

        let author = Keys::generate();
        let owner = author.public_key();
        let token = format!("coalesce-e2e-{}", owner.to_hex());
        add_awake_test_token(&pool, &owner, &token).await.unwrap();
        choose_delivery(&pool, &owner, preferences::DeliveryMode::Summarized).await;

        let mock = MockFcmSender::new();
        let state = test_app_state(
            settings,
            pool.clone(),
            FcmClient::new_with_impl(Box::new(mock.clone())),
        );

        let post = EventBuilder::new(Kind::TextNote, "a post")
            .sign_with_keys(&author)
            .unwrap();

        let mut like_event_ids = Vec::new();
        for _ in 0..4 {
            let liker = Keys::generate();
            let like = EventBuilder::new(Kind::Reaction, "+")
                .tag(Tag::event(post.id))
                .tag(Tag::public_key(owner))
                .sign_with_keys(&liker)
                .unwrap();
            like_event_ids.push(like.id.to_hex());

            send_notification_to_user(
                &state,
                &like,
                &owner,
                NotificationType::Like,
                &test_copy(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        }

        let sent = mock.get_sent_messages();
        assert_eq!(
            sent.len(),
            2,
            "only the first two likes may send immediately"
        );
        let immediate_collapse_keys: Vec<_> = sent
            .iter()
            .filter_map(|(_, payload)| payload.collapse_key.clone())
            .collect();
        assert_eq!(
            immediate_collapse_keys.len(),
            2,
            "immediate like pushes carry a collapse key"
        );
        assert_eq!(
            immediate_collapse_keys[0], immediate_collapse_keys[1],
            "immediate pushes in one bucket share the group's key"
        );

        // The two later likes buffered into one group.
        let buffered_event_id = &like_event_ids[3];
        let disp_key = format!("coalesce:disp:{buffered_event_id}:{}", owner.to_hex());
        let stored = redis_store::get_cached_string(&pool, &disp_key)
            .await
            .unwrap()
            .expect("the buffered event recorded a disposition");
        let group_id = stored
            .strip_prefix("b:")
            .expect("the fourth like must buffer")
            .to_string();

        // Put the bucket deadline in the past, which is the state the flush
        // worker finds after a bucket closes.
        let now = Timestamp::now().as_secs();
        {
            let mut conn = pool.get().await.unwrap();
            redis::cmd("HSET")
                .arg(format!("coalesce:g:{group_id}"))
                .arg("due")
                .arg(now)
                .query_async::<i64>(&mut *conn)
                .await
                .unwrap();
            redis::cmd("ZADD")
                .arg(crate::coalesce::DUE_KEY)
                .arg(now)
                .arg(&group_id)
                .query_async::<i64>(&mut *conn)
                .await
                .unwrap();
        }

        let claim = crate::coalesce::claim_due_group(&pool, 30)
            .await
            .unwrap()
            .expect("the closed bucket is claimable");
        assert_eq!(claim.group_id, group_id);
        let outcome = crate::coalesce::flush_group(&state, &claim, &CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(
            outcome,
            crate::coalesce::FlushOutcome::Sent {
                delivered: 1,
                failed: 0,
                actor_count: 2,
            }
        );

        let sent = mock.get_sent_messages();
        assert_eq!(sent.len(), 3, "the summary is the third push");
        let (_, summary) = &sent[2];
        assert_eq!(
            summary.collapse_key.as_deref(),
            Some(immediate_collapse_keys[0].as_str()),
            "the summary replaces the immediate banners for the same group"
        );
        let data = summary.data.as_ref().expect("data-only summary");
        assert_eq!(data.get("type"), Some(&"like".to_string()));
        assert!(
            data.get("body")
                .is_some_and(|body| body.contains("and 1 other liked your post")),
            "summary body must carry the bucket's actor count: {data:?}"
        );
        assert_eq!(
            data.get("referencedEventId"),
            Some(&post.id.to_hex()),
            "the summary routes to the acted-upon post"
        );

        // Cleanup so a rerun starts from a clean index.
        {
            let mut conn = pool.get().await.unwrap();
            redis::cmd("DEL")
                .arg(format!("coalesce:g:{group_id}"))
                .arg(format!("coalesce:hll:{group_id}"))
                .arg(&disp_key)
                .query_async::<i64>(&mut *conn)
                .await
                .unwrap();
        }
        redis_store::remove_token(&pool, &owner, &token)
            .await
            .unwrap();
    }

    // =========================================================================
    // Series (episode) subscriptions
    // =========================================================================

    fn test_series(creator: &Keys, d_tag: &str) -> SeriesCoordinate {
        SeriesCoordinate::parse(&format!(
            "30005:{}:{}",
            creator.public_key().to_hex(),
            d_tag
        ))
        .expect("canonical series coordinate")
    }

    /// A kind 34236 video that names `series` as the series it belongs to.
    fn episode_event(author: &Keys, d_tag: &str, series: &str, content: &str) -> Event {
        EventBuilder::new(Kind::from(KIND_VIDEO), content)
            .tag(Tag::identifier(d_tag))
            .tag(Tag::parse(["a", series, "", series::SERIES_TAG_MARKER]).unwrap())
            .sign_with_keys(author)
            .unwrap()
    }

    /// Runs every queued fan-out page to completion. Callers hold
    /// `fanout_test_lock`, so the queue holds only their own pages.
    async fn drain_fanout_jobs(state: &AppState) {
        for _ in 0..100 {
            let Some(job_json) = redis_store::claim_fanout_job(
                &state.redis_pool,
                state.settings.service.new_post_fanout_lease_secs,
            )
            .await
            .expect("claim durable page") else {
                return;
            };
            process_fanout_job(state, &job_json, CancellationToken::new())
                .await
                .expect("process durable page");
        }
        panic!("fan-out did not drain within 100 pages");
    }

    /// Removes everything a series fan-out test can leave in Redis.
    async fn cleanup_series_fanout(
        pool: &redis_store::RedisPool,
        creator: &PublicKey,
        series: &SeriesCoordinate,
        subscribers: &[(PublicKey, String)],
        events: &[&Event],
    ) {
        for (subscriber, token) in subscribers {
            let _ = redis_store::remove_token(pool, subscriber, token).await;
            let _ = preferences::delete_user_preferences(pool, &subscriber.to_hex()).await;
        }
        let mut conn = pool.get().await.unwrap();
        let mut del = redis::cmd("DEL");
        del.arg(format!("notify_watchers:{}", creator.to_hex()))
            .arg(format!("notify_series_watchers:{}", series.as_str()))
            .arg("new_post_fanout_jobs");
        for (subscriber, _) in subscribers {
            del.arg(format!("notify_subs:{}", subscriber.to_hex()))
                .arg(format!("notify_subs_ts:{}", subscriber.to_hex()))
                .arg(format!("notify_series_subs:{}", subscriber.to_hex()))
                .arg(redis_store::build_notify_rate_key(subscriber, creator));
            for event in events {
                del.arg(format!(
                    "dedup:{}:{}",
                    event.id.to_hex(),
                    subscriber.to_hex()
                ));
                if let Some(claim) =
                    video_recipient_claim_key(event, subscriber, NotificationType::NewPost)
                {
                    del.arg(format!("dedup:{claim}"));
                }
            }
        }
        for event in events {
            del.arg(format!("fanout:enqueued:{}", event.id.to_hex()));
        }
        del.query_async::<()>(&mut *conn).await.unwrap();
    }

    /// A subscriber with an awake device and the given bells.
    async fn series_test_subscriber(
        pool: &redis_store::RedisPool,
        creators: &[PublicKey],
        series: &[SeriesCoordinate],
    ) -> (PublicKey, String) {
        let subscriber = Keys::generate().public_key();
        let token = format!("series-token-{}", subscriber.to_hex());
        add_awake_test_token(pool, &subscriber, &token)
            .await
            .expect("register token");
        redis_store::replace_notify_list(
            pool,
            &subscriber,
            creators,
            series,
            1_000,
            &test_event_id(1_000),
        )
        .await
        .expect("apply notify list");
        (subscriber, token)
    }

    fn sent_tokens(mock: &MockFcmSender) -> Vec<String> {
        let mut tokens: Vec<String> = mock
            .get_sent_messages()
            .into_iter()
            .map(|(token, _)| token)
            .collect();
        tokens.sort();
        tokens
    }

    fn series_test_state(pool: &redis_store::RedisPool, mock: &MockFcmSender) -> AppState {
        test_app_state(
            crate::config::Settings::new().unwrap(),
            pool.clone(),
            FcmClient::new_with_impl(Box::new(mock.clone())),
        )
    }

    #[tokio::test]
    async fn test_a_series_subscriber_is_notified_of_a_new_episode() {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let _fanout_guard = fanout_test_lock().lock().await;
        let creator = Keys::generate();
        let series = test_series(&creator, "episode-push");
        let subscriber = series_test_subscriber(&pool, &[], std::slice::from_ref(&series)).await;
        let mock = MockFcmSender::new();
        let state = series_test_state(&pool, &mock);

        let episode = episode_event(&creator, "episode-push-1", series.as_str(), "episode one");
        handle_video_content_event(&state, &episode, CancellationToken::new())
            .await
            .expect("queue fan-out");
        drain_fanout_jobs(&state).await;

        let sent = mock.get_sent_messages();
        cleanup_series_fanout(
            &pool,
            &creator.public_key(),
            &series,
            std::slice::from_ref(&subscriber),
            &[&episode],
        )
        .await;

        assert_eq!(sent.len(), 1, "the series subscriber gets the episode");
        assert_eq!(sent[0].0, subscriber.1);
        assert_eq!(
            sent[0].1.data.as_ref().and_then(|data| data.get("type")),
            Some(&"newPost".to_string()),
            "episodes reuse the new-post payload the app already routes to the video"
        );
    }

    #[tokio::test]
    async fn test_an_episode_claiming_another_creators_series_notifies_no_one() {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let _fanout_guard = fanout_test_lock().lock().await;
        let creator = Keys::generate();
        let impostor = Keys::generate();
        let series = test_series(&creator, "hijacked");
        let subscriber = series_test_subscriber(&pool, &[], std::slice::from_ref(&series)).await;
        let mock = MockFcmSender::new();
        let state = series_test_state(&pool, &mock);

        // Anyone can tag their own video with any coordinate.
        let video = episode_event(&impostor, "not-an-episode", series.as_str(), "spam");
        handle_video_content_event(&state, &video, CancellationToken::new())
            .await
            .expect("queue fan-out");
        drain_fanout_jobs(&state).await;

        let sent = mock.get_sent_messages();
        cleanup_series_fanout(
            &pool,
            &creator.public_key(),
            &series,
            std::slice::from_ref(&subscriber),
            &[&video],
        )
        .await;
        let mut conn = pool.get().await.unwrap();
        redis::cmd("DEL")
            .arg(format!(
                "notify_watchers:{}",
                impostor.public_key().to_hex()
            ))
            .query_async::<()>(&mut *conn)
            .await
            .unwrap();

        assert!(
            sent.is_empty(),
            "a video by someone else must not reach the series' subscribers"
        );
    }

    #[tokio::test]
    async fn test_a_series_subscriber_with_new_posts_disabled_is_not_notified() {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let _fanout_guard = fanout_test_lock().lock().await;
        let creator = Keys::generate();
        let series = test_series(&creator, "muted-series");
        let subscriber = series_test_subscriber(&pool, &[], std::slice::from_ref(&series)).await;
        preferences::set_user_preferences(
            &pool,
            &subscriber.0.to_hex(),
            &UserPreferences {
                kinds: vec![7],
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let mock = MockFcmSender::new();
        let state = series_test_state(&pool, &mock);

        let episode = episode_event(&creator, "muted-series-1", series.as_str(), "episode");
        handle_video_content_event(&state, &episode, CancellationToken::new())
            .await
            .expect("queue fan-out");
        drain_fanout_jobs(&state).await;

        let sent = mock.get_sent_messages();
        cleanup_series_fanout(
            &pool,
            &creator.public_key(),
            &series,
            std::slice::from_ref(&subscriber),
            &[&episode],
        )
        .await;

        assert!(
            sent.is_empty(),
            "kind 34236 missing from the subscriber's preferences turns episode pushes off too"
        );
    }

    #[tokio::test]
    async fn test_a_subscriber_belling_creator_and_series_gets_one_push() {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let _fanout_guard = fanout_test_lock().lock().await;
        let creator = Keys::generate();
        let series = test_series(&creator, "both-bells");
        let both = series_test_subscriber(
            &pool,
            &[creator.public_key()],
            std::slice::from_ref(&series),
        )
        .await;
        let creator_only = series_test_subscriber(&pool, &[creator.public_key()], &[]).await;
        let series_only = series_test_subscriber(&pool, &[], std::slice::from_ref(&series)).await;
        let mock = MockFcmSender::new();
        let state = series_test_state(&pool, &mock);

        let episode = episode_event(&creator, "both-bells-1", series.as_str(), "episode");
        handle_video_content_event(&state, &episode, CancellationToken::new())
            .await
            .expect("queue fan-out");
        // Close each rate window as soon as it opens, so only the delivery
        // claims (per event and recipient, and per video coordinate) can stop
        // the series walk from pushing `both` a second time.
        for _ in 0..100 {
            let Some(job_json) = redis_store::claim_fanout_job(
                &pool,
                state.settings.service.new_post_fanout_lease_secs,
            )
            .await
            .expect("claim durable page") else {
                break;
            };
            process_fanout_job(&state, &job_json, CancellationToken::new())
                .await
                .expect("process durable page");
            let mut conn = pool.get().await.unwrap();
            let mut del = redis::cmd("DEL");
            for (subscriber, _) in [&both, &creator_only, &series_only] {
                del.arg(redis_store::build_notify_rate_key(
                    subscriber,
                    &creator.public_key(),
                ));
            }
            del.query_async::<()>(&mut *conn).await.unwrap();
        }

        let tokens = sent_tokens(&mock);
        let subscribers = [both.clone(), creator_only.clone(), series_only.clone()];
        cleanup_series_fanout(
            &pool,
            &creator.public_key(),
            &series,
            &subscribers,
            &[&episode],
        )
        .await;

        let mut expected = vec![both.1, creator_only.1, series_only.1];
        expected.sort();
        assert_eq!(
            tokens, expected,
            "each subscriber is pushed exactly once, however many bells reach them"
        );
    }

    #[tokio::test]
    async fn test_the_event_claim_stops_the_series_walk_when_the_creator_walk_sent_nothing() {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let _fanout_guard = fanout_test_lock().lock().await;
        let creator = Keys::generate();
        let series = test_series(&creator, "claim-only");
        let both = series_test_subscriber(
            &pool,
            &[creator.public_key()],
            std::slice::from_ref(&series),
        )
        .await;
        // Pushed only by the series walk, which proves that walk ran.
        let series_only = series_test_subscriber(&pool, &[], std::slice::from_ref(&series)).await;
        let mock = MockFcmSender::new();
        // A permanent FCM failure delivers nothing, so the creator walk writes
        // no video-coordinate record and opens no rate window. Only its
        // per-event recipient claim is left to stop the series walk.
        mock.set_error_for_token(
            &both.1,
            fcm_sender::FcmError::InvalidRequest("rejected".to_string()),
        );
        let state = series_test_state(&pool, &mock);

        let episode = episode_event(&creator, "claim-only-1", series.as_str(), "episode");
        handle_video_content_event(&state, &episode, CancellationToken::new())
            .await
            .expect("queue fan-out");
        let creator_page =
            redis_store::claim_fanout_job(&pool, state.settings.service.new_post_fanout_lease_secs)
                .await
                .expect("claim durable page")
                .expect("the creator page is queued first");
        // The queue is shared across the suite; every producer holds the
        // same lock, so the first claimed page is this event's creator
        // page. Say so explicitly: a leftover foreign page would otherwise
        // surface as a confusing token-set mismatch below.
        let claimed: NewPostFanoutJob =
            serde_json::from_str(&creator_page).expect("claimed page parses");
        let claimed_event: Event =
            serde_json::from_str(&claimed.event_json).expect("claimed event parses");
        assert_eq!(
            claimed_event.id, episode.id,
            "the first claimed page is this episode's creator page"
        );
        assert!(
            claimed.series.is_none(),
            "the creator page is queued before the series page"
        );
        process_fanout_job(&state, &creator_page, CancellationToken::new())
            .await
            .expect("process the creator page");
        // FCM accepts the token again before the series page runs.
        mock.clear();
        drain_fanout_jobs(&state).await;

        let tokens = sent_tokens(&mock);
        cleanup_series_fanout(
            &pool,
            &creator.public_key(),
            &series,
            &[both.clone(), series_only.clone()],
            &[&episode],
        )
        .await;

        assert_eq!(
            tokens,
            vec![series_only.1],
            "the series walk ran and pushed only the subscriber the creator walk had not claimed"
        );
    }

    #[tokio::test]
    async fn test_an_episode_edit_does_not_renotify_series_subscribers() {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let _fanout_guard = fanout_test_lock().lock().await;
        let creator = Keys::generate();
        let series = test_series(&creator, "edited-episode");
        let subscriber = series_test_subscriber(&pool, &[], std::slice::from_ref(&series)).await;
        let mock = MockFcmSender::new();
        let state = series_test_state(&pool, &mock);

        let published = episode_event(&creator, "edited-episode-1", series.as_str(), "first cut");
        handle_video_content_event(&state, &published, CancellationToken::new())
            .await
            .expect("queue fan-out");
        drain_fanout_jobs(&state).await;
        let after_publish = sent_tokens(&mock);

        // Only the coordinate claim should stop the edit.
        let rate_key = redis_store::build_notify_rate_key(&subscriber.0, &creator.public_key());
        let mut conn = pool.get().await.unwrap();
        redis::cmd("DEL")
            .arg(&rate_key)
            .query_async::<()>(&mut *conn)
            .await
            .unwrap();
        drop(conn);

        let edited = episode_event(&creator, "edited-episode-1", series.as_str(), "final cut");
        assert_ne!(published.id, edited.id);
        handle_video_content_event(&state, &edited, CancellationToken::new())
            .await
            .expect("queue fan-out");
        drain_fanout_jobs(&state).await;

        let after_edit = sent_tokens(&mock);
        cleanup_series_fanout(
            &pool,
            &creator.public_key(),
            &series,
            std::slice::from_ref(&subscriber),
            &[&published, &edited],
        )
        .await;

        assert_eq!(after_publish, vec![subscriber.1]);
        assert_eq!(after_edit, after_publish, "the edit does not push again");
    }

    #[tokio::test]
    async fn test_series_pushes_share_the_creators_rate_limit() {
        assert_second_series_episode_inside_the_creator_window(
            preferences::DeliveryMode::Summarized,
        )
        .await;
    }

    #[tokio::test]
    async fn instant_delivery_pushes_every_belled_series_episode() {
        assert_second_series_episode_inside_the_creator_window(preferences::DeliveryMode::Instant)
            .await;
    }

    async fn assert_second_series_episode_inside_the_creator_window(
        mode: preferences::DeliveryMode,
    ) {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let _fanout_guard = fanout_test_lock().lock().await;
        let creator = Keys::generate();
        let series = test_series(&creator, "rate-limited-series");
        let other_series = test_series(&creator, "rate-limited-other-series");
        let subscriber =
            series_test_subscriber(&pool, &[], &[series.clone(), other_series.clone()]).await;
        choose_delivery(&pool, &subscriber.0, mode).await;
        let mock = MockFcmSender::new();
        let state = series_test_state(&pool, &mock);

        let first = episode_event(&creator, "rate-limited-1", series.as_str(), "episode one");
        handle_video_content_event(&state, &first, CancellationToken::new())
            .await
            .expect("queue fan-out");
        drain_fanout_jobs(&state).await;
        let after_first = sent_tokens(&mock);

        // An episode of the creator's other series inside the window: a
        // different video in a different series, so no claim stops it, only
        // the per-(subscriber, creator) rate limit.
        let second = episode_event(
            &creator,
            "rate-limited-2",
            other_series.as_str(),
            "other series, episode one",
        );
        handle_video_content_event(&state, &second, CancellationToken::new())
            .await
            .expect("queue fan-out");
        drain_fanout_jobs(&state).await;

        let after_second = sent_tokens(&mock);
        cleanup_series_fanout(
            &pool,
            &creator.public_key(),
            &series,
            std::slice::from_ref(&subscriber),
            &[&first, &second],
        )
        .await;
        let mut conn = pool.get().await.unwrap();
        redis::cmd("DEL")
            .arg(format!("notify_series_watchers:{}", other_series.as_str()))
            .arg(preferences::build_preferences_key(&subscriber.0.to_hex()))
            .query_async::<()>(&mut *conn)
            .await
            .unwrap();

        assert_eq!(after_first, vec![subscriber.1.clone()]);
        if mode == preferences::DeliveryMode::Summarized {
            assert_eq!(
                after_second, after_first,
                "the window is per creator, so another series of theirs is held back too"
            );
        } else {
            assert_eq!(
                after_second,
                vec![subscriber.1.clone(), subscriber.1],
                "an Instant subscriber gets every episode of a belled series"
            );
        }
    }

    #[tokio::test]
    async fn test_muted_video_mention_falls_back_to_a_series_bell() {
        assert_muted_mention_falls_back_to_series_bell(false).await;
    }

    #[tokio::test]
    async fn test_muted_video_mention_uses_series_bell_when_creator_index_is_unreadable() {
        assert_muted_mention_falls_back_to_series_bell(true).await;
    }

    async fn assert_muted_mention_falls_back_to_series_bell(creator_index_unreadable: bool) {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        // `cleanup_series_fanout` clears the shared fan-out queue.
        let _fanout_guard = fanout_test_lock().lock().await;
        let creator = Keys::generate();
        let series = test_series(&creator, "mention-fallback-series");
        let subscriber = series_test_subscriber(&pool, &[], std::slice::from_ref(&series)).await;
        if creator_index_unreadable {
            let mut conn = pool.get().await.unwrap();
            redis::cmd("SET")
                .arg(format!("notify_watchers:{}", creator.public_key().to_hex()))
                .arg("not-a-set")
                .query_async::<()>(&mut *conn)
                .await
                .unwrap();
        }
        preferences::set_user_preferences(
            &pool,
            &subscriber.0.to_hex(),
            &UserPreferences {
                kinds: vec![34236],
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let mock = MockFcmSender::new();
        let state = series_test_state(&pool, &mock);

        let mut episode_tags = vec![Tag::public_key(subscriber.0)];
        episode_tags
            .push(Tag::parse(["a", series.as_str(), "", series::SERIES_TAG_MARKER]).unwrap());
        let episode = EventBuilder::new(Kind::from(KIND_VIDEO), "mentions the subscriber")
            .tag(Tag::identifier("mention-fallback-series-1"))
            .tags(episode_tags)
            .sign_with_keys(&creator)
            .unwrap();

        send_notification_to_user(
            &state,
            &episode,
            &subscriber.0,
            NotificationType::Mention,
            &test_copy(),
            CancellationToken::new(),
        )
        .await
        .unwrap();

        let sent = mock.get_sent_messages();
        cleanup_series_fanout(
            &pool,
            &creator.public_key(),
            &series,
            std::slice::from_ref(&subscriber),
            &[&episode],
        )
        .await;

        assert_eq!(sent.len(), 1);
        assert_eq!(
            sent[0].1.data.as_ref().and_then(|data| data.get("type")),
            Some(&"newPost".to_string()),
            "a muted mention still delivers the series bell the subscriber enabled"
        );
    }

    /// Formatted log output from this thread while a `capture` guard lives.
    /// Tokio tests run on a single thread, so it holds only the test's own
    /// events.
    #[derive(Clone, Default)]
    struct CapturedLogs(Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for CapturedLogs {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Keeps a `CapturedLogs` subscriber as this thread's default.
    ///
    /// It also keeps a second dispatcher registered. While only one is
    /// registered, tracing caches a callsite's interest from the default of
    /// whichever thread reaches the callsite first, so a parallel test with no
    /// subscriber could switch off the very line being captured. With two or
    /// more registered, the interest comes from all of them.
    struct LogCapture {
        _default: tracing::subscriber::DefaultGuard,
        _second_dispatcher: tracing::Dispatch,
    }

    impl CapturedLogs {
        fn capture(&self) -> LogCapture {
            let writer = self.clone();
            LogCapture {
                _second_dispatcher: tracing::Dispatch::new(
                    tracing::subscriber::NoSubscriber::default(),
                ),
                _default: tracing::subscriber::set_default(
                    tracing_subscriber::fmt()
                        .with_writer(move || writer.clone())
                        .with_ansi(false)
                        .finish(),
                ),
            }
        }

        fn lines_with(&self, message: &str) -> Vec<String> {
            String::from_utf8_lossy(&self.0.lock().unwrap())
                .lines()
                .filter(|line| line.contains(message))
                .map(str::to_string)
                .collect()
        }
    }

    const BELL_FALLBACK_FAILURE: &str = "Failed to check bell fallback for muted video mention";

    #[tokio::test]
    async fn test_a_failed_series_bell_lookup_is_logged_against_the_series() {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let creator = Keys::generate();
        let series = test_series(&creator, "unreadable-series-index");
        let subscriber = Keys::generate().public_key();
        let series_key = format!("notify_series_watchers:{}", series.as_str());
        let mut conn = pool.get().await.unwrap();
        redis::cmd("SET")
            .arg(&series_key)
            .arg("not-a-set")
            .query_async::<()>(&mut *conn)
            .await
            .unwrap();
        drop(conn);
        let state = series_test_state(&pool, &MockFcmSender::new());
        let episode = episode_event(
            &creator,
            "unreadable-series-index-1",
            series.as_str(),
            "episode",
        );

        let logs = CapturedLogs::default();
        let is_watcher = {
            let _capture = logs.capture();
            is_video_watcher(&state, &episode, &subscriber).await
        };
        let mut conn = pool.get().await.unwrap();
        redis::cmd("DEL")
            .arg(&series_key)
            .query_async::<()>(&mut *conn)
            .await
            .unwrap();

        assert!(!is_watcher, "an unreadable series index confirms no bell");
        let failures = logs.lines_with(BELL_FALLBACK_FAILURE);
        assert_eq!(failures.len(), 1, "{failures:?}");
        assert!(
            failures[0].contains(&format!("series={:?}", series.as_str())),
            "the log names the series index that failed: {failures:?}"
        );
        assert!(
            !failures[0].contains("creator="),
            "the creator index was read without error: {failures:?}"
        );
    }

    #[tokio::test]
    async fn test_a_failed_creator_bell_lookup_is_logged_when_a_series_bell_matches() {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        // `cleanup_series_fanout` clears the shared fan-out queue.
        let _fanout_guard = fanout_test_lock().lock().await;
        let creator = Keys::generate();
        let series = test_series(&creator, "unreadable-creator-index");
        let subscriber = series_test_subscriber(&pool, &[], std::slice::from_ref(&series)).await;
        let mut conn = pool.get().await.unwrap();
        redis::cmd("SET")
            .arg(format!("notify_watchers:{}", creator.public_key().to_hex()))
            .arg("not-a-set")
            .query_async::<()>(&mut *conn)
            .await
            .unwrap();
        drop(conn);
        let state = series_test_state(&pool, &MockFcmSender::new());
        let episode = episode_event(
            &creator,
            "unreadable-creator-index-1",
            series.as_str(),
            "episode",
        );

        let logs = CapturedLogs::default();
        let is_watcher = {
            let _capture = logs.capture();
            is_video_watcher(&state, &episode, &subscriber.0).await
        };
        cleanup_series_fanout(
            &pool,
            &creator.public_key(),
            &series,
            std::slice::from_ref(&subscriber),
            &[&episode],
        )
        .await;

        assert!(is_watcher, "the series bell still counts");
        let failures = logs.lines_with(BELL_FALLBACK_FAILURE);
        assert_eq!(failures.len(), 1, "{failures:?}");
        assert!(
            failures[0].contains(&format!("creator={}", creator.public_key().to_hex())),
            "the creator index failure is logged even though the series bell matched: {failures:?}"
        );
    }

    #[tokio::test]
    async fn test_fan_out_page_logs_name_the_series_stage() {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        // `cleanup_series_fanout` clears the shared fan-out queue.
        let _fanout_guard = fanout_test_lock().lock().await;
        let creator = Keys::generate();
        let series = test_series(&creator, "logged-stage");
        let unclaimed = test_series(&creator, "logged-stage-other");
        let episode = episode_event(&creator, "logged-stage-1", series.as_str(), "episode");
        // Unreadable sets make each stage's first page log a read failure.
        let mut conn = pool.get().await.unwrap();
        for key in [
            format!("notify_watchers:{}", creator.public_key().to_hex()),
            format!("notify_series_watchers:{}", series.as_str()),
        ] {
            redis::cmd("SET")
                .arg(key)
                .arg("not-a-set")
                .query_async::<()>(&mut *conn)
                .await
                .unwrap();
        }
        drop(conn);
        let state = series_test_state(&pool, &MockFcmSender::new());
        let live = Timestamp::now().as_secs() + 3_600;
        let page = |series: Option<&SeriesCoordinate>, attempt: u16, expires_at: u64| {
            serde_json::to_string(&NewPostFanoutJob {
                event_json: serde_json::to_string(&episode).unwrap(),
                cursor: 0,
                sender_name: Some("tester".to_string()),
                attempt,
                expires_at,
                series: series.map(|series| series.as_str().to_string()),
            })
            .unwrap()
        };

        let logs = CapturedLogs::default();
        {
            let _capture = logs.capture();
            for job_json in [
                page(None, 0, live),
                page(Some(&series), 0, live),
                // On its last attempt, the read failure uses up the retry budget.
                page(Some(&series), MAX_FANOUT_ATTEMPTS - 1, live),
                // Past its lifetime, the page is discarded before any read.
                page(Some(&series), 0, 1),
                // A series the video does not name is discarded unread.
                page(Some(&unclaimed), 0, live),
            ] {
                process_fanout_job(&state, &job_json, CancellationToken::new())
                    .await
                    .expect("each page is retried or discarded");
            }
        }
        cleanup_series_fanout(&pool, &creator.public_key(), &series, &[], &[&episode]).await;

        let series_field = format!("series={:?}", series.as_str());
        let failures = logs.lines_with("Failed to read durable watcher page");
        assert_eq!(failures.len(), 3, "{failures:?}");
        assert!(
            !failures[0].contains("series="),
            "a creator page logs no series: {failures:?}"
        );
        assert!(
            failures[1..]
                .iter()
                .all(|line| line.contains(&series_field)),
            "a series page names its series: {failures:?}"
        );
        let exhausted = logs.lines_with("retry budget was exhausted");
        assert_eq!(exhausted.len(), 1, "{exhausted:?}");
        assert!(
            exhausted[0].contains(&format!("event_id={}", episode.id))
                && exhausted[0].contains(&series_field),
            "the exhausted page names its event and series: {exhausted:?}"
        );
        let expired = logs.lines_with("Discarding expired durable fan-out page");
        assert_eq!(expired.len(), 1, "{expired:?}");
        assert!(
            expired[0].contains(&series_field),
            "the expired page names its series: {expired:?}"
        );
        let unclaimed_lines = logs.lines_with("the video does not claim");
        assert_eq!(unclaimed_lines.len(), 1, "{unclaimed_lines:?}");
        assert!(
            unclaimed_lines[0].contains(&format!("series={:?}", unclaimed.as_str())),
            "the discarded page names the series it was for: {unclaimed_lines:?}"
        );
    }

    #[tokio::test]
    async fn test_fan_out_logs_escape_a_line_break_in_the_series_coordinate() {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        // `cleanup_series_fanout` clears the shared fan-out queue.
        let _fanout_guard = fanout_test_lock().lock().await;
        let creator = Keys::generate();
        // The d-tag comes from the event, and the coordinate grammar accepts
        // any character in it.
        let series = test_series(&creator, "line\nbreak");
        let subscriber = series_test_subscriber(&pool, &[], std::slice::from_ref(&series)).await;
        // A member that is not a pubkey, as only a foreign write could leave,
        // is skipped with a log naming its set.
        let series_key = format!("notify_series_watchers:{}", series.as_str());
        let mut conn = pool.get().await.unwrap();
        redis::cmd("SADD")
            .arg(&series_key)
            .arg("not\na pubkey")
            .query_async::<()>(&mut *conn)
            .await
            .unwrap();
        drop(conn);
        let mock = MockFcmSender::new();
        // A retryable failure makes the page log both its processing line and
        // its retry.
        mock.set_error_for_token(
            &subscriber.1,
            fcm_sender::FcmError::RetryableInternal(Duration::from_secs(1)),
        );
        let state = series_test_state(&pool, &mock);
        let episode = episode_event(&creator, "line-break-1", series.as_str(), "episode");
        let job_json = serde_json::to_string(&NewPostFanoutJob {
            event_json: serde_json::to_string(&episode).unwrap(),
            cursor: 0,
            sender_name: Some("tester".to_string()),
            attempt: 0,
            expires_at: Timestamp::now().as_secs() + 3_600,
            series: Some(series.as_str().to_string()),
        })
        .unwrap();

        let logs = CapturedLogs::default();
        {
            let _capture = logs.capture();
            process_fanout_job(&state, &job_json, CancellationToken::new())
                .await
                .expect("an incomplete page schedules a retry");
        }
        cleanup_series_fanout(
            &pool,
            &creator.public_key(),
            &series,
            std::slice::from_ref(&subscriber),
            &[&episode],
        )
        .await;

        let escaped = format!("series={:?}", series.as_str());
        for message in [
            "Processing durable new-post notification page",
            "Durable watcher page was incomplete",
        ] {
            let lines = logs.lines_with(message);
            assert_eq!(lines.len(), 1, "{message}: {lines:?}");
            assert!(
                lines[0].contains(&escaped),
                "the coordinate is quoted, with its line break escaped: {lines:?}"
            );
        }
        let skipped = logs.lines_with("Skipping unparseable notify watcher");
        assert_eq!(skipped.len(), 1, "{skipped:?}");
        assert!(
            skipped[0].contains(&format!("key={series_key:?}"))
                && skipped[0].contains(&format!("member={:?}", "not\na pubkey")),
            "the set key and member are quoted, with line breaks escaped: {skipped:?}"
        );
    }

    #[tokio::test]
    async fn test_notify_list_events_index_and_clear_series() {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        // `cleanup_series_fanout` clears the shared fan-out queue.
        let _fanout_guard = fanout_test_lock().lock().await;
        let subscriber = Keys::generate();
        let creator = Keys::generate();
        let series = test_series(&creator, "indexed-series");
        let mock = MockFcmSender::new();
        let state = series_test_state(&pool, &mock);

        let list_at = |created_at: u64, tags: Vec<Tag>| {
            EventBuilder::new(Kind::from(KIND_NOTIFY_LIST), "")
                .tag(Tag::identifier(NOTIFY_LIST_D_TAG))
                .tags(tags)
                .custom_created_at(Timestamp::from(created_at))
                .sign_with_keys(&subscriber)
                .unwrap()
        };
        let series_tag = Tag::parse(["a", series.as_str()]).unwrap();
        let creator_tag = Tag::public_key(creator.public_key());

        handle_notify_list_update(&state, &list_at(1_000, vec![series_tag.clone()]))
            .await
            .unwrap();
        let indexed = redis_store::is_series_watcher(&pool, &series, &subscriber.public_key())
            .await
            .unwrap();

        // A newer revision that keeps the creator bell but drops the series.
        handle_notify_list_update(&state, &list_at(2_000, vec![creator_tag]))
            .await
            .unwrap();
        let cleared = redis_store::is_series_watcher(&pool, &series, &subscriber.public_key())
            .await
            .unwrap();

        // The older revision arriving late must not bring the series back.
        handle_notify_list_update(&state, &list_at(1_500, vec![series_tag]))
            .await
            .unwrap();
        let after_stale = redis_store::is_series_watcher(&pool, &series, &subscriber.public_key())
            .await
            .unwrap();
        let creator_kept =
            redis_store::is_notify_watcher(&pool, &creator.public_key(), &subscriber.public_key())
                .await
                .unwrap();

        cleanup_series_fanout(
            &pool,
            &creator.public_key(),
            &series,
            &[(subscriber.public_key(), String::new())],
            &[],
        )
        .await;

        assert!(
            indexed,
            "an a tag in the notify list subscribes to the series"
        );
        assert!(!cleared, "a revision without the a tag unsubscribes");
        assert!(!after_stale, "an out-of-order older revision is ignored");
        assert!(creator_kept, "the newest revision's creator bell stands");
    }

    fn successor(
        job: &NewPostFanoutJob,
        next_cursor: u64,
        episode: Option<&SeriesCoordinate>,
    ) -> Option<NewPostFanoutJob> {
        fanout_successor_job(job, next_cursor, episode, &test_copy())
            .unwrap()
            .map(|json| serde_json::from_str(&json).unwrap())
    }

    fn creator_stage_job(cursor: u64) -> NewPostFanoutJob {
        NewPostFanoutJob {
            event_json: "{}".to_string(),
            cursor,
            sender_name: None,
            attempt: 3,
            expires_at: 10_000,
            series: None,
        }
    }

    #[test]
    fn test_fan_out_moves_from_creator_watchers_to_the_episode_series() {
        let series = test_series(&Keys::generate(), "chain");

        let next = successor(&creator_stage_job(42), 0, Some(&series))
            .expect("an episode continues into its series' watchers");
        assert_eq!(next.series.as_deref(), Some(series.as_str()));
        assert_eq!(next.cursor, 0, "the series set starts from its first page");
        assert_eq!(next.attempt, 0);
        assert_eq!(next.expires_at, 10_000);

        let within = successor(&next, 17, Some(&series)).expect("more series pages");
        assert_eq!(within.series.as_deref(), Some(series.as_str()));
        assert_eq!(within.cursor, 17);

        assert!(
            successor(&within, 0, Some(&series)).is_none(),
            "the last series page ends the chain"
        );
    }

    #[test]
    fn test_fan_out_of_a_non_episode_ends_with_the_creator_watchers() {
        let still_paging = successor(&creator_stage_job(0), 9, None).expect("more creator pages");
        assert_eq!(still_paging.series, None);
        assert_eq!(still_paging.cursor, 9);

        assert!(successor(&creator_stage_job(9), 0, None).is_none());
    }

    #[test]
    fn test_creator_fan_out_pages_keep_their_existing_wire_shape() {
        let json = serde_json::to_string(&creator_stage_job(5)).unwrap();
        assert!(
            !json.contains("series"),
            "creator pages serialize as before, so a replica still on the previous build reads them unchanged"
        );

        let legacy =
            r#"{"event_json":"{}","cursor":5,"sender_name":null,"attempt":0,"expires_at":1}"#;
        let parsed: NewPostFanoutJob = serde_json::from_str(legacy).unwrap();
        assert_eq!(
            parsed.series, None,
            "a queued page from before is a creator page"
        );
    }
    /// Contact direct messages gated by the recipient's push tickets.
    mod contact_dm {
        use super::*;

        const SECRET: &str = "synthetic-collapse-secret-0123456789";

        fn ticket(seed: u64) -> String {
            let mut bytes = [0u8; 32];
            bytes[..8].copy_from_slice(&seed.to_be_bytes());
            bytes[31] = 0x5a;
            hex::encode(bytes)
        }

        fn hash_of(ticket: &str) -> String {
            crate::dm_ticket::PushTicket::parse(ticket)
                .unwrap()
                .hash()
                .encoded()
        }

        /// Runs `work` with a local metrics recorder and returns the rendering.
        async fn rendered_metrics<F: std::future::Future<Output = ()>>(work: F) -> String {
            let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
            let handle = recorder.handle();
            {
                let _local = metrics::set_default_local_recorder(&recorder);
                work.await;
            }
            handle.run_upkeep();
            handle.render()
        }

        fn contact(ticket: &str) -> DirectMessageKind {
            DirectMessageKind::Contact(crate::dm_ticket::PushTicket::parse(ticket).unwrap())
        }

        struct Fixture {
            state: Arc<AppState>,
            mock: MockFcmSender,
            user: Keys,
            service: Keys,
            device: String,
        }

        impl Fixture {
            async fn new() -> Self {
                Self::with(|_| {}).await
            }

            async fn with(configure: impl FnOnce(&mut crate::config::DmSettings)) -> Self {
                let pool = test_redis_pool().await.expect("Redis required");
                let user = Keys::generate();
                let service = Keys::generate();
                let device = format!("synthetic-contact-{}", user.public_key().to_hex());
                register_dm_test_device(&pool, &user, &device, Some(awake_test_offset()))
                    .await
                    .unwrap();
                let mock = MockFcmSender::new();
                let mut settings = crate::config::Settings::new().unwrap();
                settings.dm = crate::config::DmSettings {
                    contact_enabled: true,
                    collapse_secret: Some(SECRET.to_string()),
                    ..Default::default()
                };
                settings.server.internal_api_token = Some("internal-token".to_string());
                configure(&mut settings.dm);
                let mut state = test_app_state(
                    settings,
                    pool,
                    FcmClient::new_with_impl(Box::new(mock.clone())),
                );
                state.service_keys = Some(service.clone());
                state.crypto_service = Some(CryptoService::new(service.clone()));
                Self {
                    state: Arc::new(state),
                    mock,
                    user,
                    service,
                    device,
                }
            }

            fn owner(&self) -> PublicKey {
                self.user.public_key()
            }

            fn preference_event(&self, payload: serde_json::Value) -> Event {
                self.preference_event_at(payload, next_device_control_timestamp())
            }

            fn preference_event_at(&self, payload: serde_json::Value, at: Timestamp) -> Event {
                let ciphertext = nostr_sdk::nips::nip44::encrypt(
                    self.user.secret_key(),
                    &self.service.public_key(),
                    payload.to_string(),
                    nostr_sdk::nips::nip44::Version::V2,
                )
                .unwrap();
                EventBuilder::new(Kind::from(KIND_PREFERENCES_UPDATE), ciphertext)
                    .custom_created_at(at)
                    .tag(Tag::public_key(self.service.public_key()))
                    .sign_with_keys(&self.user)
                    .unwrap()
            }

            async fn publish(&self, kinds: Vec<u16>, hashes: Vec<String>, revoked: Vec<String>) {
                let event = self.preference_event(serde_json::json!({
                    "kinds": kinds,
                    "dmTicketHashes": hashes,
                    "dmTicketRevokedHashes": revoked,
                }));
                handle_preferences_update(&self.state, &event)
                    .await
                    .unwrap();
            }

            /// Apply a raw preference payload as a newer snapshot.
            async fn apply(&self, payload: serde_json::Value) {
                let event = self.preference_event(payload);
                handle_preferences_update(&self.state, &event)
                    .await
                    .unwrap();
            }

            async fn apply_event(&self, event: &Event) {
                handle_preferences_update(&self.state, event).await.unwrap();
            }

            fn window_key(&self, ticket: &str) -> String {
                let pseudonym = crate::dm_ticket::collapse_id(
                    SECRET.as_bytes(),
                    &self.owner(),
                    &crate::dm_ticket::PushTicket::parse(ticket).unwrap().hash(),
                );
                format!(
                    "delivery_contact_window:{}:{pseudonym}",
                    self.owner().to_hex()
                )
            }

            /// Feed events through the real handler loop, as relays deliver them.
            async fn ingest(&self, events: Vec<(Event, EventContext)>) {
                let (tx, rx) = tokio::sync::mpsc::channel(events.len());
                for (event, context) in events {
                    tx.send((Box::new(event), context)).await.unwrap();
                }
                drop(tx);
                run(self.state.clone(), rx, CancellationToken::new())
                    .await
                    .unwrap();
            }

            /// Every Redis key naming the owner, sorted.
            async fn owner_keys(&self) -> Vec<String> {
                let mut conn = self.state.redis_pool.get().await.unwrap();
                let mut keys: Vec<String> = redis::cmd("KEYS")
                    .arg(format!("*{}*", self.owner().to_hex()))
                    .query_async(&mut *conn)
                    .await
                    .unwrap();
                keys.sort();
                keys
            }

            async fn work_generation_keys(&self) -> usize {
                let mut conn = self.state.redis_pool.get().await.unwrap();
                let keys: Vec<String> = redis::cmd("KEYS")
                    .arg(format!(
                        "notification_work_generation:{}:*",
                        self.owner().to_hex()
                    ))
                    .query_async(&mut *conn)
                    .await
                    .unwrap();
                keys.len()
            }

            async fn stored_kinds(&self) -> Vec<u16> {
                let mut conn = self.state.redis_pool.get().await.unwrap();
                let stored: String = redis::cmd("GET")
                    .arg(preferences::build_preferences_key(&self.owner().to_hex()))
                    .query_async(&mut *conn)
                    .await
                    .unwrap();
                serde_json::from_str::<UserPreferences>(&stored)
                    .unwrap()
                    .kinds
            }

            async fn preference_version(&self) -> Option<String> {
                let mut conn = self.state.redis_pool.get().await.unwrap();
                redis::cmd("GET")
                    .arg(format!("user_preference_version:{}", self.owner().to_hex()))
                    .query_async(&mut *conn)
                    .await
                    .unwrap()
            }

            async fn register(&self, tickets: &[&str]) {
                self.publish(
                    vec![1059],
                    tickets.iter().map(|ticket| hash_of(ticket)).collect(),
                    Vec::new(),
                )
                .await;
            }

            async fn send(&self, seed: u64, kind: DirectMessageKind) -> Result<()> {
                send_direct_message_notification(
                    &self.state,
                    test_event_id(seed),
                    &self.owner(),
                    kind,
                    CancellationToken::new(),
                )
                .await
            }

            async fn redis_count(&self, command: &str, key: String) -> u64 {
                let mut conn = self.state.redis_pool.get().await.unwrap();
                redis::cmd(command)
                    .arg(key)
                    .query_async(&mut *conn)
                    .await
                    .unwrap()
            }

            /// Fill the recipient's contact budget with `count` other wraps.
            async fn seed_contact_budget(&self, count: u64) {
                let mut conn = self.state.redis_pool.get().await.unwrap();
                let (now, _): (u64, u64) =
                    redis::cmd("TIME").query_async(&mut *conn).await.unwrap();
                for seed in 0..count {
                    redis::cmd("ZADD")
                        .arg(format!("delivery_contact_budget:{}", self.owner().to_hex()))
                        .arg(now)
                        .arg(format!("event:seeded-{seed}"))
                        .query_async::<()>(&mut *conn)
                        .await
                        .unwrap();
                }
            }

            /// Move a wrap's contact reservation `secs` into the past, and
            /// return the reservation's age afterwards.
            async fn age_contact_reservation(&self, seed: u64, secs: u64) -> u64 {
                let key = format!("delivery_contact_budget:{}", self.owner().to_hex());
                let member = format!("event:{}", test_event_id(seed));
                let mut conn = self.state.redis_pool.get().await.unwrap();
                let (now, _): (u64, u64) =
                    redis::cmd("TIME").query_async(&mut *conn).await.unwrap();
                if secs > 0 {
                    let _: () = redis::cmd("ZADD")
                        .arg(&key)
                        .arg("XX")
                        .arg(now - secs)
                        .arg(&member)
                        .query_async(&mut *conn)
                        .await
                        .unwrap();
                }
                let score: f64 = redis::cmd("ZSCORE")
                    .arg(&key)
                    .arg(&member)
                    .query_async(&mut *conn)
                    .await
                    .unwrap();
                now.saturating_sub(score as u64)
            }

            async fn contact_budget(&self) -> u64 {
                self.redis_count(
                    "ZCARD",
                    format!("delivery_contact_budget:{}", self.owner().to_hex()),
                )
                .await
            }

            async fn claimed(&self, seed: u64) -> bool {
                self.redis_count(
                    "EXISTS",
                    format!("dedup:{}:{}", test_event_id(seed), self.owner().to_hex()),
                )
                .await
                    == 1
            }
        }

        #[tokio::test]
        async fn registered_ticket_delivers_one_push() {
            let fixture = Fixture::new().await;
            let first = ticket(1);
            fixture.register(&[&first]).await;

            fixture.send(20_001, contact(&first)).await.unwrap();
            fixture.send(20_001, contact(&first)).await.unwrap();

            let messages = fixture.mock.get_sent_messages();
            assert_eq!(
                messages.len(),
                1,
                "a replay of the same wrap must not resend"
            );
            assert_eq!(messages[0].0, fixture.device);
            let payload = &messages[0].1;
            let data = payload.data.as_ref().unwrap();
            assert_eq!(data["type"], "directMessage");
            assert_eq!(data["title"], "New message");
            assert_eq!(data["body"], "You have a new message");
            let pseudonym = crate::dm_ticket::collapse_id(
                SECRET.as_bytes(),
                &fixture.owner(),
                &crate::dm_ticket::PushTicket::parse(&first).unwrap().hash(),
            );
            assert_eq!(payload.collapse_key.as_deref(), Some(pseudonym.as_str()));
            assert_ne!(
                payload.collapse_key.as_deref(),
                Some(hash_of(&first).as_str())
            );
            assert_eq!(fixture.contact_budget().await, 1);
            assert_eq!(
                fixture
                    .redis_count(
                        "ZCARD",
                        format!("delivery_dm_budget:{}", fixture.owner().to_hex())
                    )
                    .await,
                0,
                "contact pushes must not spend the moderation budget"
            );
        }

        #[tokio::test]
        async fn unknown_ticket_delivers_nothing() {
            let fixture = Fixture::new().await;
            fixture.register(&[&ticket(1)]).await;

            let rendered = rendered_metrics(async {
                fixture.send(20_011, contact(&ticket(2))).await.unwrap();
            })
            .await;
            assert!(
                rendered.contains(r#"push_delivery_policy_total{outcome="dm_ticket_rejected"} 1"#),
                "{rendered}"
            );

            assert!(fixture.mock.get_sent_messages().is_empty());
            assert!(
                !fixture.claimed(20_011).await,
                "no claim for a refused ticket"
            );
            assert_eq!(
                fixture.contact_budget().await,
                0,
                "no budget for a refused ticket"
            );
        }

        #[tokio::test]
        async fn a_revoked_ticket_never_delivers_even_when_still_listed_as_active() {
            let fixture = Fixture::new().await;
            let first = ticket(1);
            fixture
                .publish(vec![1059], vec![hash_of(&first)], vec![hash_of(&first)])
                .await;

            fixture.send(20_021, contact(&first)).await.unwrap();

            assert!(fixture.mock.get_sent_messages().is_empty());
            assert_eq!(
                fixture
                    .redis_count(
                        "SCARD",
                        preferences::build_dm_ticket_hashes_key(&fixture.owner().to_hex())
                    )
                    .await,
                0
            );
        }

        #[tokio::test]
        async fn a_newer_snapshot_without_a_ticket_revokes_it_and_an_older_replay_cannot_restore_it(
        ) {
            let fixture = Fixture::new().await;
            let first = ticket(1);
            let older = fixture.preference_event(serde_json::json!({
                "kinds": [1059],
                "dmTicketHashes": [hash_of(&first)],
            }));
            handle_preferences_update(&fixture.state, &older)
                .await
                .unwrap();
            fixture.publish(vec![1059], Vec::new(), Vec::new()).await;
            handle_preferences_update(&fixture.state, &older)
                .await
                .unwrap();

            fixture.send(20_031, contact(&first)).await.unwrap();

            assert!(fixture.mock.get_sent_messages().is_empty());
        }

        #[tokio::test]
        async fn a_far_future_snapshot_still_revokes_but_changes_nothing_else() {
            let fixture = Fixture::new().await;
            let (first, second) = (ticket(1), ticket(2));
            fixture.register(&[&first]).await;
            let revoked_stamp = || async {
                let mut conn = fixture.state.redis_pool.get().await.unwrap();
                redis::cmd("GET")
                    .arg(format!(
                        "dm_ticket_revoked_hashes_version:{}",
                        fixture.owner().to_hex()
                    ))
                    .query_async::<Option<String>>(&mut *conn)
                    .await
                    .unwrap()
            };
            let stamp_before = revoked_stamp().await;
            assert!(
                stamp_before.is_some(),
                "registration carries a revoked list"
            );
            // A device clock running an hour fast.
            let ahead = Timestamp::from(Timestamp::now().as_secs() + 3_600);
            let event = fixture.preference_event_at(
                serde_json::json!({
                    "kinds": [7],
                    "dmTicketHashes": [hash_of(&second)],
                    "dmTicketRevokedHashes": [hash_of(&first)],
                }),
                ahead,
            );
            fixture.apply_event(&event).await;
            assert_eq!(
                revoked_stamp().await,
                stamp_before,
                "the far-future stamp does not advance the revoked-list metadata"
            );

            let allowed = |ticket: &str| {
                let hash = hash_of(ticket);
                let pool = fixture.state.redis_pool.clone();
                let owner = fixture.owner();
                async move {
                    redis_store::contact_ticket_allowed(&pool, &owner, &hash)
                        .await
                        .unwrap()
                }
            };
            assert!(!allowed(&first).await, "the revocation applies");
            assert!(!allowed(&second).await, "the active list is ignored");
            assert_eq!(
                fixture.stored_kinds().await,
                vec![1059],
                "the kind list is ignored"
            );
        }

        #[tokio::test]
        async fn ticket_only_update_preserves_choices_and_their_version() {
            for campaigns_enabled in [false, true] {
                let fixture = Fixture::new().await;
                let first = ticket(1);
                fixture
                    .apply(serde_json::json!({
                        "kinds": [7],
                        "campaignsEnabled": campaigns_enabled,
                    }))
                    .await;
                let before = fixture.preference_version().await.unwrap();

                fixture
                    .apply(serde_json::json!({
                        "dmTicketHashes": [hash_of(&first)],
                        "dmTicketRevokedHashes": [],
                        "campaignsEnabled": !campaigns_enabled,
                    }))
                    .await;

                assert!(redis_store::contact_ticket_allowed(
                    &fixture.state.redis_pool,
                    &fixture.owner(),
                    &hash_of(&first),
                )
                .await
                .unwrap());
                assert_eq!(fixture.stored_kinds().await, vec![7]);
                assert_eq!(
                    preferences::campaign_consent_enabled(
                        &fixture.state.redis_pool,
                        &fixture.owner().to_hex(),
                    )
                    .await
                    .unwrap(),
                    campaigns_enabled,
                );
                assert_eq!(
                    fixture.preference_version().await.as_deref(),
                    Some(before.as_str())
                );
                fixture.send(20_160, contact(&first)).await.unwrap();
                assert!(fixture.mock.get_sent_messages().is_empty());
            }
        }

        #[tokio::test]
        async fn ticket_only_update_does_not_create_preferences_or_consent() {
            let fixture = Fixture::new().await;
            let owner = fixture.owner().to_hex();
            preferences::delete_user_preferences(&fixture.state.redis_pool, &owner)
                .await
                .unwrap();
            assert_eq!(
                fixture
                    .redis_count("EXISTS", preferences::build_preferences_key(&owner))
                    .await,
                0,
            );
            let first = ticket(1);
            fixture
                .apply(serde_json::json!({
                    "dmTicketHashes": [hash_of(&first)],
                    "campaignsEnabled": true,
                }))
                .await;

            assert!(redis_store::contact_ticket_allowed(
                &fixture.state.redis_pool,
                &fixture.owner(),
                &hash_of(&first),
            )
            .await
            .unwrap());
            assert_eq!(fixture.preference_version().await, None);
            for key in [
                preferences::build_preferences_key(&fixture.owner().to_hex()),
                format!("campaign_consent:{}", fixture.owner().to_hex()),
            ] {
                assert_eq!(fixture.redis_count("EXISTS", key).await, 0);
            }
            fixture.send(20_161, contact(&first)).await.unwrap();
            assert!(fixture.mock.get_sent_messages().is_empty());
        }

        #[tokio::test]
        async fn ticket_only_update_does_not_fence_a_delayed_opt_out() {
            let fixture = Fixture::new().await;
            let first = ticket(1);
            let now = Timestamp::now().as_secs();
            let initial = fixture.preference_event_at(
                serde_json::json!({ "kinds": [1059], "campaignsEnabled": true }),
                Timestamp::from(now - 2),
            );
            fixture.apply_event(&initial).await;
            let opt_out = fixture
                .preference_event_at(serde_json::json!({ "kinds": [] }), Timestamp::from(now - 1));
            let registration = fixture.preference_event_at(
                serde_json::json!({ "dmTicketHashes": [hash_of(&first)] }),
                Timestamp::from(now + 100),
            );
            fixture.apply_event(&registration).await;
            assert!(redis_store::contact_ticket_allowed(
                &fixture.state.redis_pool,
                &fixture.owner(),
                &hash_of(&first),
            )
            .await
            .unwrap());

            fixture.apply_event(&opt_out).await;

            assert!(fixture.stored_kinds().await.is_empty());
            assert!(!preferences::campaign_consent_enabled(
                &fixture.state.redis_pool,
                &fixture.owner().to_hex(),
            )
            .await
            .unwrap());
            fixture.send(20_162, contact(&first)).await.unwrap();
            assert!(fixture.mock.get_sent_messages().is_empty());
        }

        #[tokio::test]
        async fn ticket_only_revocation_keeps_the_other_registered_ticket() {
            let fixture = Fixture::new().await;
            let (kept, revoked) = (ticket(1), ticket(2));
            fixture.register(&[&kept, &revoked]).await;
            fixture
                .apply(serde_json::json!({
                    "dmTicketRevokedHashes": [hash_of(&revoked)],
                }))
                .await;

            fixture.send(20_163, contact(&revoked)).await.unwrap();
            assert!(fixture.mock.get_sent_messages().is_empty());
            fixture.send(20_164, contact(&kept)).await.unwrap();
            assert_eq!(fixture.mock.get_sent_messages().len(), 1);
        }

        #[tokio::test]
        async fn ticket_only_clear_fences_an_older_registration_and_keeps_consent() {
            let fixture = Fixture::new().await;
            let first = ticket(1);
            fixture
                .apply(serde_json::json!({
                    "kinds": [1059],
                    "campaignsEnabled": true,
                    "dmTicketHashes": [hash_of(&first)],
                }))
                .await;
            let before = fixture.preference_version().await.unwrap();
            let older = fixture.preference_event(serde_json::json!({
                "dmTicketHashes": [hash_of(&first)],
            }));
            fixture
                .apply(serde_json::json!({ "dmTicketHashes": [] }))
                .await;
            fixture.apply_event(&older).await;

            assert!(!redis_store::contact_ticket_allowed(
                &fixture.state.redis_pool,
                &fixture.owner(),
                &hash_of(&first),
            )
            .await
            .unwrap());
            assert_eq!(fixture.stored_kinds().await, vec![1059]);
            assert!(preferences::campaign_consent_enabled(
                &fixture.state.redis_pool,
                &fixture.owner().to_hex(),
            )
            .await
            .unwrap());
            assert_eq!(
                fixture.preference_version().await.as_deref(),
                Some(before.as_str())
            );
        }

        #[tokio::test]
        async fn full_kind_update_still_defaults_omitted_campaign_consent_to_false() {
            let fixture = Fixture::new().await;
            fixture
                .apply(serde_json::json!({
                    "kinds": [1059],
                    "campaignsEnabled": true,
                }))
                .await;
            fixture.apply(serde_json::json!({ "kinds": [] })).await;

            assert!(fixture.stored_kinds().await.is_empty());
            assert!(!preferences::campaign_consent_enabled(
                &fixture.state.redis_pool,
                &fixture.owner().to_hex(),
            )
            .await
            .unwrap());
        }

        #[tokio::test]
        async fn the_delivery_mode_travels_with_the_kind_list() {
            let fixture = Fixture::new().await;
            let owner = fixture.owner().to_hex();
            let mode = || preferences::get_delivery_mode(&fixture.state.redis_pool, &owner);

            // No choice stored yet: Instant.
            assert_eq!(mode().await.unwrap(), preferences::DeliveryMode::Instant);

            fixture
                .apply(serde_json::json!({
                    "kinds": [7],
                    "deliveryMode": "summarized",
                }))
                .await;
            assert_eq!(mode().await.unwrap(), preferences::DeliveryMode::Summarized);

            // A snapshot without the kind list leaves the choice alone.
            fixture
                .apply(serde_json::json!({ "dmTicketHashes": [] }))
                .await;
            assert_eq!(mode().await.unwrap(), preferences::DeliveryMode::Summarized);

            // A kind list without a mode, or with an unknown or non-string
            // one, is Instant, and the rest of the snapshot still applies.
            for unknown in [
                serde_json::json!({ "kinds": [7, 16] }),
                serde_json::json!({ "kinds": [7, 16], "deliveryMode": "hourly" }),
                serde_json::json!({ "kinds": [7, 16], "deliveryMode": 3 }),
            ] {
                fixture
                    .apply(serde_json::json!({
                        "kinds": [7],
                        "deliveryMode": "summarized",
                    }))
                    .await;
                fixture.apply(unknown.clone()).await;
                assert_eq!(
                    mode().await.unwrap(),
                    preferences::DeliveryMode::Instant,
                    "{unknown}"
                );
                assert_eq!(fixture.stored_kinds().await, vec![7, 16], "{unknown}");
            }
        }

        #[tokio::test]
        async fn the_same_event_again_fills_in_a_mode_an_older_version_dropped() {
            let fixture = Fixture::new().await;
            let pool = &fixture.state.redis_pool;
            let owner = fixture.owner().to_hex();
            let mode = || preferences::get_delivery_mode(pool, &owner);
            let choice = fixture.preference_event(
                serde_json::json!({ "kinds": [7], "deliveryMode": "summarized" }),
            );
            fixture.apply_event(&choice).await;
            // During a deploy, an older version stores the same live event and
            // stamp without the mode.
            let mut conn = pool.get().await.unwrap();
            redis::cmd("SET")
                .arg(preferences::build_preferences_key(&owner))
                .arg(r#"{"kinds":[7]}"#)
                .query_async::<()>(&mut *conn)
                .await
                .unwrap();
            assert_eq!(mode().await.unwrap(), preferences::DeliveryMode::Instant);

            fixture.apply_event(&choice).await;
            assert_eq!(mode().await.unwrap(), preferences::DeliveryMode::Summarized);

            // A later choice still wins over this event arriving again.
            fixture.apply(serde_json::json!({ "kinds": [7] })).await;
            fixture.apply_event(&choice).await;
            assert_eq!(mode().await.unwrap(), preferences::DeliveryMode::Instant);
        }

        #[tokio::test]
        async fn the_same_event_again_writes_nothing_when_nothing_is_missing() {
            let fixture = Fixture::new().await;
            let pool = &fixture.state.redis_pool;
            let choice = fixture.preference_event(
                serde_json::json!({ "kinds": [7], "deliveryMode": "summarized" }),
            );
            let prefs = preferences::UserPreferences {
                kinds: vec![7],
                delivery_mode: preferences::DeliveryMode::Summarized,
            };
            let apply = || {
                preferences::apply_preference_event(pool, &choice, Some(&prefs), false, None, None)
            };
            assert!(apply().await.unwrap().preferences);
            // Every start replays the last week of choices: one already stored
            // whole is not written or reported again.
            assert!(!apply().await.unwrap().preferences);
        }

        fn revocations(range: std::ops::Range<u64>) -> Vec<String> {
            range.map(|seed| hash_of(&ticket(seed))).collect()
        }

        #[tokio::test]
        async fn late_revocations_are_merged_without_replacing_newer_active_or_preference_state() {
            for newest_first in [false, true] {
                let fixture = Fixture::new().await;
                let (kept, revoked) = (ticket(1), ticket(2));
                fixture.register(&[&kept, &revoked]).await;
                let older = fixture.preference_event(serde_json::json!({
                    "kinds": [], "dmTicketHashes": [],
                    "dmTicketRevokedHashes": [hash_of(&revoked)],
                }));
                let newer = fixture.preference_event(serde_json::json!({
                    "kinds": [7, 1059],
                    "dmTicketHashes": [hash_of(&kept), hash_of(&revoked)],
                    "dmTicketRevokedHashes": [],
                }));
                let events = if newest_first {
                    [&newer, &older]
                } else {
                    [&older, &newer]
                };
                for event in events {
                    fixture.apply_event(event).await;
                }
                assert_eq!(fixture.stored_kinds().await, vec![7, 1059]);
                assert_eq!(
                    fixture
                        .redis_count(
                            "SCARD",
                            format!("dm_ticket_hashes:{}", fixture.owner().to_hex())
                        )
                        .await,
                    1
                );
                fixture.send(30_001, contact(&revoked)).await.unwrap();
                assert!(fixture.mock.get_sent_messages().is_empty());
                fixture.send(30_002, contact(&kept)).await.unwrap();
                assert_eq!(fixture.mock.get_sent_messages().len(), 1);
            }
        }

        #[tokio::test]
        async fn concurrent_revocations_keep_every_hash_and_remove_stored_active_members() {
            let fixture = Fixture::new().await;
            let tickets: Vec<String> = (0..32).map(ticket).collect();
            fixture
                .register(&tickets.iter().map(String::as_str).collect::<Vec<_>>())
                .await;
            let events: Vec<Event> = tickets
                .iter()
                .map(|value| {
                    fixture.preference_event(serde_json::json!({
                        "dmTicketRevokedHashes": [hash_of(value)],
                    }))
                })
                .collect();
            futures::future::join_all(events.iter().map(|event| fixture.apply_event(event))).await;
            let owner = fixture.owner().to_hex();
            assert_eq!(
                fixture
                    .redis_count("SCARD", format!("dm_ticket_revoked_hashes:{owner}"))
                    .await,
                32
            );
            assert_eq!(
                fixture
                    .redis_count("SCARD", format!("dm_ticket_hashes:{owner}"))
                    .await,
                0
            );
            fixture.send(30_003, contact(&tickets[0])).await.unwrap();
            assert!(fixture.mock.get_sent_messages().is_empty());
        }

        #[tokio::test]
        async fn malformed_or_empty_lists_keep_prior_revocations_and_merge_valid_entries() {
            let fixture = Fixture::new().await;
            let (kept, first, second) = (ticket(1), ticket(2), ticket(3));
            fixture.register(&[&kept, &first, &second]).await;
            fixture
                .apply(serde_json::json!({ "dmTicketRevokedHashes": [hash_of(&first)] }))
                .await;
            fixture.apply(serde_json::json!({ "dmTicketRevokedHashes": ["invalid", 42, hash_of(&second)] })).await;
            fixture
                .apply(serde_json::json!({ "dmTicketRevokedHashes": [] }))
                .await;
            fixture.send(30_004, contact(&first)).await.unwrap();
            fixture.send(30_005, contact(&second)).await.unwrap();
            assert!(fixture.mock.get_sent_messages().is_empty());
            fixture.send(30_006, contact(&kept)).await.unwrap();
            assert_eq!(fixture.mock.get_sent_messages().len(), 1);
        }

        #[tokio::test]
        async fn retained_revocations_are_filtered_before_the_active_registration_cap() {
            let fixture = Fixture::new().await;
            let kept = ticket(999_999);
            let revoked = revocations(1_000..3_399);
            fixture
                .apply(serde_json::json!({ "dmTicketRevokedHashes": revoked }))
                .await;
            let mut active = revocations(1_000..3_399);
            active.push(hash_of(&kept));
            fixture
                .apply(serde_json::json!({ "dmTicketHashes": active }))
                .await;
            assert_eq!(
                fixture
                    .redis_count(
                        "SCARD",
                        format!("dm_ticket_hashes:{}", fixture.owner().to_hex())
                    )
                    .await,
                1
            );
            fixture.send(30_007, contact(&kept)).await.unwrap();
            assert_eq!(fixture.mock.get_sent_messages().len(), 1);
        }

        #[tokio::test]
        async fn mobile_wire_projection_preserves_revocations_and_exact_saturation() {
            // Compact canonical mobile contract: 2000 issued tickets, then
            // revocation-first projection into a combined 2400-entry publish cap.
            let mut generated = serde_json::Map::new();
            for count in [401u64, 2399, 2400, 2401] {
                let revoked = count.min(2400);
                let active = if revoked >= 2400 {
                    0
                } else {
                    2000.min(2400 - revoked)
                };
                generated.insert(count.to_string(), serde_json::json!({
                    "dmTicketHashes": (0..active).map(|seed| hash_of(&ticket(seed))).collect::<Vec<_>>(),
                    "dmTicketRevokedHashes": (2000..2000 + revoked).map(|seed| hash_of(&ticket(seed))).collect::<Vec<_>>(),
                }));
            }
            let generated = serde_json::Value::Object(generated);
            // Local cross-language verification can consume the actual Dart
            // projection without committing a large redundant fixture to CI.
            let wire = match std::env::var("DM_TICKET_MOBILE_WIRE_FIXTURE") {
                Ok(path) => {
                    let wire: serde_json::Value =
                        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
                    assert_eq!(wire, generated);
                    wire
                }
                Err(_) => generated,
            };
            for count in [401u64, 2399, 2400, 2401] {
                let fixture = Fixture::new().await;
                let (kept, revoked) = (ticket(0), ticket(2400));
                fixture.register(&[&kept, &revoked]).await;
                fixture.apply(wire[count.to_string()].clone()).await;
                // Newer stale device snapshots cannot restore the formerly
                // omitted 401st revocation or reset a saturated account.
                fixture
                    .apply(serde_json::json!({
                        "dmTicketHashes": [hash_of(&revoked), hash_of(&kept)],
                        "dmTicketRevokedHashes": [],
                    }))
                    .await;
                fixture
                    .send(40_000 + count, contact(&revoked))
                    .await
                    .unwrap();
                assert!(fixture.mock.get_sent_messages().is_empty(), "{count}");
                fixture.send(50_000 + count, contact(&kept)).await.unwrap();
                assert_eq!(
                    fixture.mock.get_sent_messages().len(),
                    usize::from(count < 2400),
                    "{count}"
                );
                let owner = fixture.owner().to_hex();
                assert_eq!(
                    fixture
                        .redis_count("SCARD", format!("dm_ticket_revoked_hashes:{owner}"))
                        .await,
                    count.min(2400)
                );
                assert_eq!(
                    fixture
                        .redis_count("EXISTS", format!("dm_ticket_limit_reached:{owner}"))
                        .await,
                    u64::from(count >= 2400)
                );
                assert_eq!(fixture.stored_kinds().await, vec![1059]);
            }
        }

        #[tokio::test]
        async fn exactly_2400_unique_revocations_stop_only_contact_alerts_without_expiry_or_reset()
        {
            let fixture = Fixture::new().await;
            let kept = ticket(999_999);
            fixture.register(&[&kept]).await;
            fixture
                .apply(serde_json::json!({ "dmTicketRevokedHashes": revocations(1_000..3_399) }))
                .await;
            let owner = fixture.owner().to_hex();
            assert_eq!(
                fixture
                    .redis_count("SCARD", format!("dm_ticket_revoked_hashes:{owner}"))
                    .await,
                2399
            );
            assert_eq!(
                fixture
                    .redis_count("EXISTS", format!("dm_ticket_limit_reached:{owner}"))
                    .await,
                0
            );
            assert!(redis_store::contact_ticket_allowed(
                &fixture.state.redis_pool,
                &fixture.owner(),
                &hash_of(&kept)
            )
            .await
            .unwrap());
            fixture.apply(serde_json::json!({ "dmTicketRevokedHashes": [hash_of(&ticket(1_000)), "invalid", null] })).await;
            assert_eq!(
                fixture
                    .redis_count("SCARD", format!("dm_ticket_revoked_hashes:{owner}"))
                    .await,
                2399
            );
            fixture
                .apply(serde_json::json!({ "dmTicketRevokedHashes": [hash_of(&ticket(3_399))] }))
                .await;
            assert_eq!(
                fixture
                    .redis_count("SCARD", format!("dm_ticket_revoked_hashes:{owner}"))
                    .await,
                2400
            );
            assert_eq!(
                fixture
                    .redis_count("EXISTS", format!("dm_ticket_limit_reached:{owner}"))
                    .await,
                1
            );
            let mut conn = fixture.state.redis_pool.get().await.unwrap();
            let ttls: (i64, i64) = redis::pipe()
                .cmd("TTL")
                .arg(format!("dm_ticket_revoked_hashes:{owner}"))
                .cmd("TTL")
                .arg(format!("dm_ticket_limit_reached:{owner}"))
                .query_async(&mut *conn)
                .await
                .unwrap();
            assert_eq!(ttls, (-1, -1));
            drop(conn);
            fixture
                .apply(serde_json::json!({
                    "kinds": [7, 1059], "campaignsEnabled": true,
                    "dmTicketHashes": [hash_of(&kept)], "dmTicketRevokedHashes": [],
                }))
                .await;
            assert_eq!(fixture.stored_kinds().await, vec![7, 1059]);
            assert!(
                preferences::campaign_consent_enabled(&fixture.state.redis_pool, &owner)
                    .await
                    .unwrap()
            );
            assert_eq!(
                fixture
                    .redis_count("SCARD", format!("dm_ticket_revoked_hashes:{owner}"))
                    .await,
                2400
            );
            assert_eq!(
                fixture
                    .redis_count("EXISTS", format!("dm_ticket_limit_reached:{owner}"))
                    .await,
                1
            );
            fixture.send(30_008, contact(&kept)).await.unwrap();
            assert!(fixture.mock.get_sent_messages().is_empty());
            assert_eq!(fixture.contact_budget().await, 0);
            fixture
                .send(30_009, DirectMessageKind::ModerationNotice)
                .await
                .unwrap();
            assert_eq!(fixture.mock.get_sent_messages().len(), 1);
        }

        #[tokio::test]
        async fn concurrent_threshold_updates_never_store_more_than_2400_revocations() {
            let fixture = Fixture::new().await;
            let kept = ticket(999_999);
            fixture.register(&[&kept]).await;
            let events: Vec<Event> = (0..9)
                .map(|batch| {
                    fixture.preference_event(serde_json::json!({
                        "dmTicketRevokedHashes": revocations(batch * 300..(batch + 1) * 300),
                    }))
                })
                .collect();
            futures::future::join_all(events.iter().map(|event| fixture.apply_event(event))).await;
            let owner = fixture.owner().to_hex();
            assert_eq!(
                fixture
                    .redis_count("SCARD", format!("dm_ticket_revoked_hashes:{owner}"))
                    .await,
                2400
            );
            assert_eq!(
                fixture
                    .redis_count("EXISTS", format!("dm_ticket_limit_reached:{owner}"))
                    .await,
                1
            );
            fixture
                .apply(serde_json::json!({ "dmTicketRevokedHashes": revocations(10_000..12_400) }))
                .await;
            assert_eq!(
                fixture
                    .redis_count("SCARD", format!("dm_ticket_revoked_hashes:{owner}"))
                    .await,
                2400
            );
            fixture.send(30_010, contact(&kept)).await.unwrap();
            assert!(fixture.mock.get_sent_messages().is_empty());
        }

        #[tokio::test]
        async fn legacy_full_revocation_sets_are_denied_before_a_new_preference_write() {
            let fixture = Fixture::new().await;
            let kept = ticket(999_999);
            fixture.register(&[&kept]).await;
            let owner = fixture.owner().to_hex();
            let mut conn = fixture.state.redis_pool.get().await.unwrap();
            redis::cmd("SADD")
                .arg(format!("dm_ticket_revoked_hashes:{owner}"))
                .arg(revocations(0..2_400))
                .query_async::<()>(&mut *conn)
                .await
                .unwrap();
            drop(conn);
            assert!(!redis_store::contact_ticket_allowed(
                &fixture.state.redis_pool,
                &fixture.owner(),
                &hash_of(&kept)
            )
            .await
            .unwrap());
            assert_eq!(
                fixture
                    .redis_count("EXISTS", format!("dm_ticket_limit_reached:{owner}"))
                    .await,
                1,
            );
            fixture.send(30_011, contact(&kept)).await.unwrap();
            assert!(fixture.mock.get_sent_messages().is_empty());
        }

        #[tokio::test]
        async fn persistent_contact_limit_is_checked_at_every_contact_decision_boundary() {
            use crate::notification_delivery::{
                reserve_contact_message, validate_contact_reservation, ContactDecision,
                ContactLimits,
            };
            let fixture = Fixture::new().await;
            let kept = ticket(999_999);
            fixture.register(&[&kept]).await;
            let owner = fixture.owner();
            let pool = &fixture.state.redis_pool;
            let limits = ContactLimits {
                hourly_cap: 60,
                window_secs: 30,
            };
            let pseudonym = crate::dm_ticket::collapse_id(
                SECRET.as_bytes(),
                &owner,
                &crate::dm_ticket::PushTicket::parse(&kept).unwrap().hash(),
            );
            let identity = format!("event:{}", test_event_id(30_012));
            assert_eq!(
                reserve_contact_message(pool, &owner, &identity, &pseudonym, None, limits)
                    .await
                    .unwrap(),
                ContactDecision::Allowed
            );
            assert!(validate_contact_reservation(
                pool,
                &owner,
                &identity,
                &pseudonym,
                None,
                &hash_of(&kept)
            )
            .await
            .unwrap());
            let mut conn = pool.get().await.unwrap();
            redis::cmd("SET")
                .arg(format!("dm_ticket_limit_reached:{}", owner.to_hex()))
                .arg(1)
                .query_async::<()>(&mut *conn)
                .await
                .unwrap();
            drop(conn);
            assert!(
                !redis_store::contact_ticket_allowed(pool, &owner, &hash_of(&kept))
                    .await
                    .unwrap()
            );
            assert!(redis_store::direct_message_tokens(
                pool,
                &owner,
                vec![fixture.device.clone()],
                Some(&hash_of(&kept))
            )
            .await
            .unwrap()
            .is_empty());
            assert_eq!(
                redis_store::direct_message_tokens(
                    pool,
                    &owner,
                    vec![fixture.device.clone()],
                    None
                )
                .await
                .unwrap(),
                vec![fixture.device.clone()]
            );
            assert!(!validate_contact_reservation(
                pool,
                &owner,
                &identity,
                &pseudonym,
                None,
                &hash_of(&kept)
            )
            .await
            .unwrap());
            assert_ne!(
                reserve_contact_message(
                    pool,
                    &owner,
                    "event:another",
                    "another-window",
                    None,
                    limits
                )
                .await
                .unwrap(),
                ContactDecision::Allowed
            );
            assert_eq!(fixture.contact_budget().await, 1);
        }

        #[tokio::test]
        async fn a_new_service_instance_keeps_the_contact_limit() {
            let mut fixture = Fixture::new().await;
            let kept = ticket(999_999);
            fixture.register(&[&kept]).await;
            fixture
                .apply(serde_json::json!({ "dmTicketRevokedHashes": revocations(0..2_400) }))
                .await;
            let mock = MockFcmSender::new();
            let mut state = test_app_state(
                fixture.state.settings.clone(),
                test_redis_pool().await.expect("Redis required"),
                FcmClient::new_with_impl(Box::new(mock.clone())),
            );
            state.service_keys = Some(fixture.service.clone());
            state.crypto_service = Some(CryptoService::new(fixture.service.clone()));
            fixture.state = Arc::new(state);
            fixture.mock = mock;
            fixture.apply(serde_json::json!({ "dmTicketHashes": [hash_of(&kept)], "dmTicketRevokedHashes": [] })).await;
            fixture.send(30_013, contact(&kept)).await.unwrap();
            assert!(fixture.mock.get_sent_messages().is_empty());
            fixture
                .send(30_014, DirectMessageKind::ModerationNotice)
                .await
                .unwrap();
            assert_eq!(fixture.mock.get_sent_messages().len(), 1);
        }

        #[tokio::test]
        async fn old_preference_revocations_are_applied_through_real_ingress() {
            let fixture = Fixture::new().await;
            let (kept, revoked) = (ticket(1), ticket(2));
            fixture.register(&[&kept, &revoked]).await;
            fixture
                .apply(serde_json::json!({ "kinds": [7, 1059] }))
                .await;
            let old = fixture.preference_event_at(
                serde_json::json!({ "kinds": [], "dmTicketRevokedHashes": [hash_of(&revoked)] }),
                Timestamp::from(Timestamp::now().as_secs() - 30 * 86400),
            );
            fixture.ingest(vec![(old, EventContext::Historical)]).await;
            assert_eq!(fixture.stored_kinds().await, vec![7, 1059]);
            fixture.send(30_015, contact(&revoked)).await.unwrap();
            assert!(fixture.mock.get_sent_messages().is_empty());
            fixture.send(30_016, contact(&kept)).await.unwrap();
            assert_eq!(fixture.mock.get_sent_messages().len(), 1);
        }

        #[tokio::test]
        async fn a_likes_toggle_without_ticket_keys_keeps_a_registered_ticket_deliverable() {
            let fixture = Fixture::new().await;
            let first = ticket(1);
            fixture.register(&[&first]).await;

            fixture
                .apply(serde_json::json!({ "kinds": [1059, 7] }))
                .await;
            assert_eq!(
                fixture.stored_kinds().await,
                vec![1059, 7],
                "the newer snapshot must have been applied"
            );

            fixture.send(20_032, contact(&first)).await.unwrap();
            assert_eq!(fixture.mock.get_sent_messages().len(), 1);
        }

        #[tokio::test]
        async fn an_explicit_empty_hash_list_clears_the_registration() {
            let fixture = Fixture::new().await;
            let first = ticket(1);
            fixture.register(&[&first]).await;

            fixture
                .apply(serde_json::json!({ "kinds": [1059], "dmTicketHashes": [] }))
                .await;

            let rendered = rendered_metrics(async {
                fixture.send(20_033, contact(&first)).await.unwrap();
            })
            .await;
            assert!(
                rendered.contains(r#"push_delivery_policy_total{outcome="dm_ticket_rejected"} 1"#),
                "{rendered}"
            );
            assert!(fixture.mock.get_sent_messages().is_empty());
        }

        #[tokio::test]
        async fn a_newer_device_snapshot_preserves_registered_revocations() {
            let fixture = Fixture::new().await;
            let (kept, revoked) = (ticket(1), ticket(2));
            fixture.register(&[&kept, &revoked]).await;
            fixture
                .publish(vec![1059], vec![hash_of(&kept)], vec![hash_of(&revoked)])
                .await;

            fixture
                .publish(
                    vec![1059, 7],
                    vec![hash_of(&kept), hash_of(&revoked)],
                    Vec::new(),
                )
                .await;

            assert_eq!(fixture.stored_kinds().await, vec![1059, 7]);
            fixture.send(20_150, contact(&revoked)).await.unwrap();
            assert!(
                fixture.mock.get_sent_messages().is_empty(),
                "a newer device snapshot must preserve registered revocations"
            );
            assert!(!fixture.claimed(20_150).await);
            assert_eq!(fixture.contact_budget().await, 0);
            fixture.send(20_151, contact(&kept)).await.unwrap();
            assert_eq!(fixture.mock.get_sent_messages().len(), 1);
        }

        #[tokio::test]
        async fn an_omitted_revoked_key_keeps_prior_tombstones() {
            let fixture = Fixture::new().await;
            let (kept, revoked) = (ticket(1), ticket(2));
            fixture
                .publish(vec![1059], vec![hash_of(&kept)], vec![hash_of(&revoked)])
                .await;

            fixture
                .apply(serde_json::json!({
                    "kinds": [1059, 7],
                    "dmTicketHashes": [hash_of(&kept), hash_of(&revoked)],
                }))
                .await;
            assert_eq!(fixture.stored_kinds().await, vec![1059, 7]);

            fixture.send(20_034, contact(&revoked)).await.unwrap();
            assert!(
                fixture.mock.get_sent_messages().is_empty(),
                "a stored tombstone must veto a re-listed hash"
            );
            fixture.send(20_035, contact(&kept)).await.unwrap();
            assert_eq!(fixture.mock.get_sent_messages().len(), 1);
        }

        #[tokio::test]
        async fn a_revocation_without_a_hash_list_vetoes_the_stored_registration() {
            let fixture = Fixture::new().await;
            let first = ticket(1);
            fixture.register(&[&first]).await;

            fixture
                .apply(serde_json::json!({
                    "kinds": [1059],
                    "dmTicketRevokedHashes": [hash_of(&first)],
                }))
                .await;

            fixture.send(20_036, contact(&first)).await.unwrap();
            assert!(fixture.mock.get_sent_messages().is_empty());
        }

        #[tokio::test]
        async fn a_newer_keyless_snapshot_cannot_swallow_an_older_tombstone() {
            let fixture = Fixture::new().await;
            let first = ticket(1);
            fixture.register(&[&first]).await;
            let (at, later) = (
                next_device_control_timestamp(),
                next_device_control_timestamp(),
            );
            let tombstone = fixture.preference_event_at(
                serde_json::json!({ "kinds": [1059], "dmTicketRevokedHashes": [hash_of(&first)] }),
                at,
            );
            let keyless =
                fixture.preference_event_at(serde_json::json!({ "kinds": [1059, 7] }), later);

            fixture.apply_event(&keyless).await;
            fixture.apply_event(&tombstone).await;

            assert_eq!(
                fixture.stored_kinds().await,
                vec![1059, 7],
                "the older snapshot must lose on the kind list"
            );
            fixture.send(20_037, contact(&first)).await.unwrap();
            assert!(fixture.mock.get_sent_messages().is_empty());
        }

        #[tokio::test]
        async fn ingress_keeps_an_older_tombstone_behind_a_newer_keyless_snapshot() {
            use EventContext::{Historical, Live};
            let fixture = Fixture::new().await;
            let first = ticket(1);
            fixture.register(&[&first]).await;
            let (at, later) = (
                next_device_control_timestamp(),
                next_device_control_timestamp(),
            );
            let tombstone = fixture.preference_event_at(
                serde_json::json!({ "kinds": [1059], "dmTicketRevokedHashes": [hash_of(&first)] }),
                at,
            );
            let keyless =
                fixture.preference_event_at(serde_json::json!({ "kinds": [1059, 7] }), later);

            fixture
                .ingest(vec![(keyless, Live), (tombstone, Historical)])
                .await;

            assert_eq!(fixture.stored_kinds().await, vec![1059, 7]);
            fixture.send(20_048, contact(&first)).await.unwrap();
            assert!(fixture.mock.get_sent_messages().is_empty());
        }

        #[tokio::test]
        async fn a_same_second_keyless_snapshot_with_a_lower_id_cannot_swallow_a_tombstone() {
            let fixture = Fixture::new().await;
            let first = ticket(1);
            fixture.register(&[&first]).await;
            let at = next_device_control_timestamp();
            // NIP-44 nonces make every event id random; retry until the keyless
            // snapshot wins the same-second tie on the kind list.
            let (keyless, tombstone) = loop {
                let keyless =
                    fixture.preference_event_at(serde_json::json!({ "kinds": [1059, 7] }), at);
                let tombstone = fixture.preference_event_at(
                    serde_json::json!({
                        "kinds": [1059],
                        "dmTicketRevokedHashes": [hash_of(&first)],
                    }),
                    at,
                );
                if keyless.id.to_hex() < tombstone.id.to_hex() {
                    break (keyless, tombstone);
                }
            };

            fixture.apply_event(&keyless).await;
            fixture.apply_event(&tombstone).await;

            assert_eq!(fixture.stored_kinds().await, vec![1059, 7]);
            fixture.send(20_038, contact(&first)).await.unwrap();
            assert!(fixture.mock.get_sent_messages().is_empty());
        }

        #[tokio::test]
        async fn a_tombstone_followed_by_a_keyless_snapshot_still_vetoes() {
            let fixture = Fixture::new().await;
            let first = ticket(1);
            fixture.register(&[&first]).await;

            fixture
                .apply(serde_json::json!({
                    "kinds": [1059],
                    "dmTicketRevokedHashes": [hash_of(&first)],
                }))
                .await;
            fixture
                .apply(serde_json::json!({ "kinds": [1059, 7] }))
                .await;

            assert_eq!(fixture.stored_kinds().await, vec![1059, 7]);
            fixture.send(20_039, contact(&first)).await.unwrap();
            assert!(fixture.mock.get_sent_messages().is_empty());
        }

        #[tokio::test]
        async fn an_older_keyed_replay_cannot_restore_a_revoked_ticket() {
            let fixture = Fixture::new().await;
            let first = ticket(1);
            let older = fixture.preference_event(serde_json::json!({
                "kinds": [1059],
                "dmTicketHashes": [hash_of(&first)],
                "dmTicketRevokedHashes": [],
            }));
            fixture.apply_event(&older).await;
            fixture
                .apply(serde_json::json!({
                    "kinds": [1059],
                    "dmTicketHashes": [],
                    "dmTicketRevokedHashes": [hash_of(&first)],
                }))
                .await;

            fixture.apply_event(&older).await;

            let owner = fixture.owner().to_hex();
            assert_eq!(
                fixture
                    .redis_count("SCARD", preferences::build_dm_ticket_hashes_key(&owner))
                    .await,
                0,
                "the cleared list stays cleared"
            );
            assert_eq!(
                fixture
                    .redis_count(
                        "SCARD",
                        preferences::build_dm_ticket_revoked_hashes_key(&owner)
                    )
                    .await,
                1,
                "the tombstone stays"
            );
            fixture.send(20_040, contact(&first)).await.unwrap();
            assert!(fixture.mock.get_sent_messages().is_empty());
        }

        #[tokio::test]
        async fn a_keyed_list_older_than_a_keyless_snapshot_still_applies() {
            let fixture = Fixture::new().await;
            let first = ticket(1);
            let (at, later) = (
                next_device_control_timestamp(),
                next_device_control_timestamp(),
            );
            let keyed = fixture.preference_event_at(
                serde_json::json!({ "kinds": [1059], "dmTicketHashes": [hash_of(&first)] }),
                at,
            );
            let keyless =
                fixture.preference_event_at(serde_json::json!({ "kinds": [1059, 7] }), later);

            fixture.apply_event(&keyless).await;
            fixture.apply_event(&keyed).await;

            assert_eq!(fixture.stored_kinds().await, vec![1059, 7]);
            fixture.send(20_043, contact(&first)).await.unwrap();
            assert_eq!(fixture.mock.get_sent_messages().len(), 1);
        }

        #[tokio::test]
        async fn a_made_up_ticket_leaves_no_work_generation() {
            let fixture = Fixture::new().await;
            let first = ticket(1);
            fixture.register(&[&first]).await;

            let before = fixture.owner_keys().await;
            fixture.send(20_044, contact(&ticket(2))).await.unwrap();
            assert_eq!(fixture.owner_keys().await, before, "no key was written");
            assert_eq!(fixture.work_generation_keys().await, 0);

            fixture.send(20_045, contact(&first)).await.unwrap();
            assert_eq!(
                fixture.work_generation_keys().await,
                1,
                "a registered ticket does record its work generation"
            );
        }

        #[tokio::test]
        async fn a_replay_of_a_delivered_wrap_does_not_reopen_the_window() {
            let fixture = Fixture::new().await;
            let first = ticket(1);
            fixture.register(&[&first]).await;
            fixture.send(20_049, contact(&first)).await.unwrap();
            assert_eq!(fixture.mock.get_sent_messages().len(), 1);
            let mut conn = fixture.state.redis_pool.get().await.unwrap();
            let removed: u64 = redis::cmd("DEL")
                .arg(fixture.window_key(&first))
                .query_async(&mut *conn)
                .await
                .unwrap();
            assert_eq!(removed, 1);

            fixture.send(20_049, contact(&first)).await.unwrap();
            assert_eq!(
                fixture.mock.get_sent_messages().len(),
                1,
                "the replay is stopped by its claim"
            );
            fixture.send(20_050, contact(&first)).await.unwrap();
            assert_eq!(
                fixture.mock.get_sent_messages().len(),
                2,
                "a new wrap after the window lapsed still delivers"
            );
        }

        #[tokio::test]
        async fn the_owners_retry_after_its_window_expired_holds_the_window() {
            let fixture = Fixture::new().await;
            let first = ticket(1);
            fixture.register(&[&first]).await;
            fixture.mock.set_error_for_token(
                &fixture.device,
                FcmError::RetryableInternal(Duration::from_secs(1)),
            );
            assert!(fixture.send(20_046, contact(&first)).await.is_err());
            // The owner's window lapses before it retries.
            let mut conn = fixture.state.redis_pool.get().await.unwrap();
            let removed: u64 = redis::cmd("DEL")
                .arg(fixture.window_key(&first))
                .query_async(&mut *conn)
                .await
                .unwrap();
            assert_eq!(removed, 1, "the failed attempt opened the window");
            fixture.mock.clear();

            fixture.send(20_046, contact(&first)).await.unwrap();
            fixture.send(20_047, contact(&first)).await.unwrap();

            assert_eq!(
                fixture.mock.get_sent_messages().len(),
                1,
                "another wrap must not push again within 30 s of the retry"
            );
        }

        #[tokio::test]
        async fn the_owners_retry_inside_its_window_restarts_the_window() {
            let fixture = Fixture::new().await;
            let first = ticket(1);
            fixture.register(&[&first]).await;
            fixture.mock.set_error_for_token(
                &fixture.device,
                FcmError::RetryableInternal(Duration::from_secs(1)),
            );
            assert!(fixture.send(20_201, contact(&first)).await.is_err());
            // The retry arrives near the end of the failed attempt's window.
            let mut conn = fixture.state.redis_pool.get().await.unwrap();
            let _: () = redis::cmd("EXPIRE")
                .arg(fixture.window_key(&first))
                .arg(2)
                .query_async(&mut *conn)
                .await
                .unwrap();
            fixture.mock.clear();

            fixture.send(20_201, contact(&first)).await.unwrap();
            assert_eq!(fixture.mock.get_sent_messages().len(), 1);
            let ttl: i64 = redis::cmd("TTL")
                .arg(fixture.window_key(&first))
                .query_async(&mut *conn)
                .await
                .unwrap();
            assert!(
                ttl > 2,
                "the retry's push restarts the 30 s window, ttl {ttl}"
            );
        }

        #[tokio::test]
        async fn two_messages_within_30_s_from_one_ticket_deliver_one_push() {
            let fixture = Fixture::new().await;
            let first = ticket(1);
            fixture.register(&[&first]).await;

            fixture.send(20_041, contact(&first)).await.unwrap();
            fixture.send(20_042, contact(&first)).await.unwrap();

            assert_eq!(fixture.mock.get_sent_messages().len(), 1);
            assert_eq!(
                fixture.contact_budget().await,
                1,
                "the coalesced wrap is not charged"
            );
        }

        #[tokio::test]
        async fn the_owning_wrap_retries_after_a_confirmed_transient_failure_without_a_second_budget_slot(
        ) {
            let fixture = Fixture::new().await;
            let first = ticket(1);
            fixture.register(&[&first]).await;
            // The failing wrap takes the last slot of the hour, so a retry that
            // were charged again would be capped.
            fixture.seed_contact_budget(59).await;
            fixture.mock.set_error_for_token(
                &fixture.device,
                FcmError::RetryableInternal(Duration::from_secs(1)),
            );

            let failed = fixture.send(20_051, contact(&first)).await;
            assert!(matches!(
                failed,
                Err(crate::error::ServiceError::RetryableDelivery(_))
            ));
            assert!(
                !fixture.claimed(20_051).await,
                "a confirmed failure releases the claim"
            );
            assert_eq!(fixture.contact_budget().await, 60);

            fixture.mock.clear();
            fixture.send(20_052, contact(&first)).await.unwrap();
            assert!(
                fixture.mock.get_sent_messages().is_empty(),
                "another wrap on the same ticket is coalesced"
            );

            fixture.send(20_051, contact(&first)).await.unwrap();
            assert_eq!(fixture.mock.get_sent_messages().len(), 1);
            assert_eq!(
                fixture.contact_budget().await,
                60,
                "the retry resumes the decision without recharging"
            );
        }

        #[tokio::test]
        async fn a_retry_moved_into_a_full_hour_is_capped() {
            let fixture = Fixture::new().await;
            let first = ticket(1);
            fixture.register(&[&first]).await;
            fixture.mock.set_error_for_token(
                &fixture.device,
                FcmError::RetryableInternal(Duration::from_secs(1)),
            );
            assert!(fixture.send(20_211, contact(&first)).await.is_err());
            // The failed reservation is 90 minutes old, and the current hour
            // already holds the cap.
            fixture.age_contact_reservation(20_211, 5_400).await;
            fixture.seed_contact_budget(60).await;
            fixture.mock.clear();

            fixture.send(20_211, contact(&first)).await.unwrap();
            assert!(
                fixture.mock.get_sent_messages().is_empty(),
                "the retry would be the 61st contact push this hour"
            );
        }

        #[tokio::test]
        async fn a_retry_counts_in_the_hour_it_is_sent() {
            let fixture = Fixture::new().await;
            let first = ticket(1);
            fixture.register(&[&first]).await;
            fixture.mock.set_error_for_token(
                &fixture.device,
                FcmError::RetryableInternal(Duration::from_secs(1)),
            );
            assert!(fixture.send(20_212, contact(&first)).await.is_err());
            fixture.age_contact_reservation(20_212, 3_000).await;
            fixture.mock.clear();

            fixture.send(20_212, contact(&first)).await.unwrap();
            assert_eq!(fixture.mock.get_sent_messages().len(), 1);
            let age = fixture.age_contact_reservation(20_212, 0).await;
            assert!(age < 60, "the retried push is counted from now, age {age}");
            assert_eq!(
                fixture.contact_budget().await,
                1,
                "and is not charged twice"
            );
        }

        #[tokio::test]
        async fn a_ticket_change_after_the_reservation_stops_the_push() {
            use crate::notification_delivery::{
                reserve_contact_message, validate_contact_reservation, ContactDecision,
                ContactLimits,
            };
            let fixture = Fixture::new().await;
            let (first, second) = (ticket(1), ticket(2));
            fixture.register(&[&first, &second]).await;
            let pool = &fixture.state.redis_pool;
            let owner = fixture.owner();
            let limits = ContactLimits {
                hourly_cap: 60,
                window_secs: 30,
            };
            let reserve = |seed: u64, ticket: &str| {
                let pseudonym = crate::dm_ticket::collapse_id(
                    SECRET.as_bytes(),
                    &owner,
                    &crate::dm_ticket::PushTicket::parse(ticket).unwrap().hash(),
                );
                let identity = format!("event:{}", test_event_id(seed));
                async move {
                    let decision =
                        reserve_contact_message(pool, &owner, &identity, &pseudonym, None, limits)
                            .await
                            .unwrap();
                    assert_eq!(decision, ContactDecision::Allowed);
                    (identity, pseudonym)
                }
            };
            let validate = |(identity, pseudonym): &(String, String), ticket: &str| {
                let hash = hash_of(ticket);
                let (identity, pseudonym) = (identity.clone(), pseudonym.clone());
                async move {
                    validate_contact_reservation(pool, &owner, &identity, &pseudonym, None, &hash)
                        .await
                        .unwrap()
                }
            };

            let first_reservation = reserve(20_221, &first).await;
            let second_reservation = reserve(20_222, &second).await;
            assert!(validate(&first_reservation, &first).await);
            assert!(validate(&second_reservation, &second).await);

            // A tombstone vetoes the still-registered first ticket, and a new
            // list drops the second ticket's registration.
            fixture
                .apply(serde_json::json!({
                    "kinds": [1059],
                    "dmTicketRevokedHashes": [hash_of(&first)],
                }))
                .await;
            assert!(!validate(&first_reservation, &first).await);
            fixture
                .apply(serde_json::json!({
                    "kinds": [1059],
                    "dmTicketHashes": [hash_of(&first)],
                }))
                .await;
            assert!(!validate(&second_reservation, &second).await);
        }

        #[tokio::test]
        async fn two_tickets_within_30_s_deliver_two_pushes() {
            let fixture = Fixture::new().await;
            let (first, second) = (ticket(1), ticket(2));
            fixture.register(&[&first, &second]).await;

            fixture.send(20_061, contact(&first)).await.unwrap();
            fixture.send(20_062, contact(&second)).await.unwrap();

            let messages = fixture.mock.get_sent_messages();
            assert_eq!(messages.len(), 2);
            assert_ne!(messages[0].1.collapse_key, messages[1].1.collapse_key);
        }

        #[tokio::test]
        async fn sixty_first_contact_push_in_an_hour_is_capped() {
            let fixture = Fixture::new().await;
            let (sixtieth, sixty_first) = (ticket(1), ticket(2));
            fixture.register(&[&sixtieth, &sixty_first]).await;
            fixture.seed_contact_budget(59).await;

            fixture.send(20_071, contact(&sixtieth)).await.unwrap();
            assert_eq!(
                fixture.mock.get_sent_messages().len(),
                1,
                "the 60th delivers"
            );
            fixture.send(20_072, contact(&sixty_first)).await.unwrap();
            assert_eq!(
                fixture.mock.get_sent_messages().len(),
                1,
                "the 61st is capped"
            );
            assert_eq!(fixture.contact_budget().await, 60);

            fixture
                .send(20_073, DirectMessageKind::ModerationNotice)
                .await
                .unwrap();
            assert_eq!(
                fixture.mock.get_sent_messages().len(),
                2,
                "a moderation notice keeps its own guardrail"
            );
        }

        #[tokio::test]
        async fn switch_off_delivers_nothing() {
            let fixture = Fixture::with(|dm| dm.contact_enabled = false).await;
            let first = ticket(1);
            fixture.register(&[&first]).await;

            let rendered = rendered_metrics(async {
                fixture.send(20_081, contact(&first)).await.unwrap();
            })
            .await;
            assert!(
                rendered.contains(r#"push_delivery_policy_total{outcome="dm_contact_disabled"} 1"#),
                "{rendered}"
            );

            assert!(fixture.mock.get_sent_messages().is_empty());
            assert!(!fixture.claimed(20_081).await);
            fixture
                .send(20_082, DirectMessageKind::ModerationNotice)
                .await
                .unwrap();
            assert_eq!(
                fixture.mock.get_sent_messages().len(),
                1,
                "the switch leaves moderation notices alone"
            );
        }

        #[tokio::test]
        async fn an_unset_collapse_secret_delivers_nothing() {
            let fixture = Fixture::with(|dm| dm.collapse_secret = None).await;
            let first = ticket(1);
            fixture.register(&[&first]).await;

            let rendered = rendered_metrics(async {
                fixture.send(20_091, contact(&first)).await.unwrap();
            })
            .await;
            assert!(
                rendered
                    .contains(r#"push_delivery_policy_total{outcome="dm_contact_unconfigured"} 1"#),
                "{rendered}"
            );

            assert!(fixture.mock.get_sent_messages().is_empty());
            assert!(!fixture.claimed(20_091).await);
        }

        #[tokio::test]
        async fn recipient_with_1059_disabled_receives_nothing() {
            let fixture = Fixture::new().await;
            let first = ticket(1);
            fixture
                .publish(vec![7], vec![hash_of(&first)], Vec::new())
                .await;

            fixture.send(20_101, contact(&first)).await.unwrap();

            assert!(fixture.mock.get_sent_messages().is_empty());
            assert_eq!(fixture.contact_budget().await, 0);
        }

        #[tokio::test]
        async fn hashes_2001_keep_2000_in_the_registered_set() {
            let fixture = Fixture::new().await;
            let tickets: Vec<String> = (0..2001).map(ticket).collect();
            let rendered = rendered_metrics(async {
                fixture
                    .publish(
                        vec![1059],
                        tickets
                            .iter()
                            .map(|ticket| hash_of(ticket))
                            .chain(["malformed".to_string()])
                            .collect(),
                        Vec::new(),
                    )
                    .await;
            })
            .await;
            assert!(
                rendered.contains(r#"push_dm_ticket_hashes_dropped_total{reason="overflow"} 1"#),
                "{rendered}"
            );
            assert!(
                rendered.contains(r#"push_dm_ticket_hashes_dropped_total{reason="invalid"} 1"#),
                "{rendered}"
            );
            assert_eq!(
                fixture
                    .redis_count(
                        "SCARD",
                        preferences::build_dm_ticket_hashes_key(&fixture.owner().to_hex())
                    )
                    .await,
                2000
            );

            fixture.send(20_111, contact(&tickets[2000])).await.unwrap();
            assert!(
                fixture.mock.get_sent_messages().is_empty(),
                "the overflow entry is dropped"
            );
            fixture.send(20_112, contact(&tickets[1999])).await.unwrap();
            assert_eq!(fixture.mock.get_sent_messages().len(), 1);
        }

        #[derive(Clone, Default)]
        struct CapturedLogs(Arc<std::sync::Mutex<Vec<u8>>>);

        impl std::io::Write for CapturedLogs {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        #[tokio::test]
        async fn no_ticket_or_hash_in_captured_logs() {
            use tower::ServiceExt;

            // With exactly one registered dispatcher, tracing-core computes a
            // new callsite's interest from whichever thread hits it first. A
            // parallel test thread has no subscriber, so the callsite would be
            // cached as disabled here too. A second live dispatcher makes
            // tracing combine the interest of every registered dispatcher.
            let _second_dispatcher =
                tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
            let logs = CapturedLogs::default();
            let writer = logs.clone();
            let subscriber = tracing_subscriber::fmt()
                .with_max_level(tracing::Level::TRACE)
                .with_ansi(false)
                .with_writer(move || writer.clone())
                .finish();
            let _guard = tracing::subscriber::set_default(subscriber);

            let fixture = Fixture::new().await;
            let (registered, unknown, revoked) = (ticket(1), ticket(2), ticket(3));
            fixture
                .publish(
                    vec![1059],
                    vec![hash_of(&registered), hash_of(&revoked), "malformed".into()],
                    vec![hash_of(&revoked)],
                )
                .await;
            // A malformed hash list must not be quoted by the parse-error log.
            handle_preferences_update(
                &fixture.state,
                &fixture.preference_event(serde_json::json!({
                    "kinds": "not-a-list",
                    "dmTicketHashes": hash_of(&unknown),
                })),
            )
            .await
            .unwrap();

            for payload in [
                serde_json::json!({ "kinds": registered }),
                serde_json::json!({ "kinds": [1059], "campaignsEnabled": hash_of(&unknown) }),
            ] {
                fixture.apply(payload).await;
            }

            let router = crate::server::router(crate::server::ServerState::new(
                fixture.state.clone(),
                Arc::new(crate::health::TaskHealth::new()),
                metrics_exporter_prometheus::PrometheusBuilder::new()
                    .build_recorder()
                    .handle(),
                CancellationToken::new(),
            ));
            let mut statuses = Vec::new();
            for (seed, message_type, ticket) in [
                (20_121, "direct_message", Some(registered.clone())),
                (20_122, "direct_message", Some(registered.clone())),
                (20_123, "direct_message", Some(unknown.clone())),
                (20_124, "direct_message", Some(revoked.clone())),
                (20_125, "direct_message", Some(registered.to_uppercase())),
                (20_126, "moderation_notice", Some(registered.clone())),
            ] {
                let mut body = serde_json::json!({
                    "eventId": test_event_id(seed).to_hex(),
                    "recipientPubkey": fixture.owner().to_hex(),
                    "messageType": message_type,
                });
                if let Some(ticket) = ticket {
                    body["ticket"] = ticket.into();
                }
                let response = router
                    .clone()
                    .oneshot(
                        axum::http::Request::builder()
                            .method("POST")
                            .uri("/internal/v1/direct-message")
                            .header(axum::http::header::CONTENT_TYPE, "application/json")
                            .header(axum::http::header::AUTHORIZATION, "Bearer internal-token")
                            .body(axum::body::Body::from(body.to_string()))
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                let status = response.status().as_u16();
                let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                    .await
                    .unwrap();
                let body = String::from_utf8(body.to_vec()).unwrap();
                assert!(!body.to_lowercase().contains(&registered), "{body}");
                statuses.push(status);
            }
            assert_eq!(statuses, [204, 204, 204, 204, 400, 400]);
            assert_eq!(fixture.mock.get_sent_messages().len(), 1);

            let captured = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
            assert!(
                captured.contains("Processing trusted direct-message push request"),
                "the capture must see the delivery path"
            );
            let pseudonym = crate::dm_ticket::collapse_id(
                SECRET.as_bytes(),
                &fixture.owner(),
                &crate::dm_ticket::PushTicket::parse(&registered)
                    .unwrap()
                    .hash(),
            );
            let lowered = captured.to_lowercase();
            for ticket in [&registered, &unknown, &revoked] {
                assert!(
                    !lowered.contains(&ticket[..16]),
                    "a ticket reached the logs"
                );
                let hash = hash_of(ticket);
                assert!(
                    !captured.contains(&hash[..12]),
                    "a ticket hash reached the logs"
                );
            }
            assert!(
                !captured.contains(&pseudonym[..12]),
                "the pseudonym reached the logs"
            );
        }
    }

    /// Counts the queries a test relay receives, to see which deliveries ask
    /// it whether content was deleted.
    #[derive(Debug)]
    struct CountQueries(Arc<std::sync::atomic::AtomicUsize>);

    impl nostr_relay_builder::prelude::QueryPolicy for CountQueries {
        fn admit_query<'a>(
            &'a self,
            _: &'a Filter,
            _: &'a std::net::SocketAddr,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = nostr_relay_builder::prelude::PolicyResult>
                    + Send
                    + 'a,
            >,
        > {
            Box::pin(async move {
                self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                nostr_relay_builder::prelude::PolicyResult::Accept
            })
        }
    }

    /// A comment on a video its owner deleted must not tell the owner about
    /// it (divine-mobile#6210), while the same comment on a live video does.
    #[tokio::test]
    async fn comments_on_a_video_its_owner_deleted_are_not_pushed() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use nostr_relay_builder::prelude::{
            LocalRelay, MemoryDatabase, MemoryDatabaseOptions, RelayBuilder,
        };

        let pool = test_redis_pool().await.expect("Redis required");
        let owner_keys = Keys::generate();
        let owner = owner_keys.public_key();
        let token = format!("deleted-target-{}", owner.to_hex());

        let video = |d: &str| {
            EventBuilder::new(Kind::Custom(34236), "")
                .tag(Tag::identifier(d))
                .sign_with_keys(&owner_keys)
                .unwrap()
        };
        let deleted_video = video("deleted");
        let live_video = video("live");
        let deletion = EventBuilder::new(Kind::EventDeletion, "")
            .tag(Tag::event(deleted_video.id))
            .tag(Tag::parse(["k", "34236"]).unwrap())
            .sign_with_keys(&owner_keys)
            .unwrap();

        let database = MemoryDatabase::with_opts(MemoryDatabaseOptions {
            events: true,
            max_events: None,
        });
        for event in [&deleted_video, &live_video, &deletion] {
            database.save_event(event).await.expect("seed relay event");
        }
        let queries = Arc::new(AtomicUsize::new(0));
        let relay = LocalRelay::new(
            RelayBuilder::default()
                .database(database)
                .query_policy(CountQueries(queries.clone())),
        );
        relay.run().await.expect("mock relay starts");
        let client = Client::default();
        client
            .add_relay(relay.url().await)
            .await
            .expect("add mock relay");
        client.connect().await;
        client
            .wait_for_connection(std::time::Duration::from_secs(10))
            .await;

        let mock = MockFcmSender::new();
        let mut state = test_app_state(
            crate::config::Settings::new().unwrap(),
            pool.clone(),
            FcmClient::new_with_impl(Box::new(mock.clone())),
        );
        // The lookup must use the query client and the configured main relay,
        // never the subscription client, which stays without a relay here.
        state.profile_client = Arc::new(client);
        state.settings.nostr.relay_url = relay.url().await.to_string();

        let commenter = Keys::generate();
        let comment_on = |target: &Event| {
            let id = target.id.to_hex();
            let owner_hex = owner.to_hex();
            EventBuilder::new(Kind::Custom(1111), "nice")
                .tag(Tag::parse(["E", id.as_str(), "", owner_hex.as_str()]).unwrap())
                .tag(Tag::parse(["K", "34236"]).unwrap())
                .tag(Tag::parse(["P", owner_hex.as_str()]).unwrap())
                .tag(Tag::parse(["e", id.as_str(), "", owner_hex.as_str()]).unwrap())
                .tag(Tag::parse(["k", "34236"]).unwrap())
                .tag(Tag::parse(["p", owner_hex.as_str()]).unwrap())
                .sign_with_keys(&commenter)
                .unwrap()
        };

        let parent = comment_on(&deleted_video);
        handle_content_event(&state, &parent, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(
            queries.load(Ordering::Relaxed),
            0,
            "unregistered recipients must not cause a relay lookup"
        );

        add_awake_test_token(&pool, &owner, &token).await.unwrap();
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let metrics = recorder.handle();
        {
            let _local = metrics::set_default_local_recorder(&recorder);
            handle_content_event(&state, &parent, CancellationToken::new())
                .await
                .unwrap();
        }
        metrics.run_upkeep();
        let rendered = metrics.render();
        assert!(
            rendered.contains(r#"push_delivery_policy_total{outcome="deleted_target"} 1"#),
            "the skip is counted: {rendered}"
        );
        assert_eq!(
            mock.get_sent_messages().len(),
            0,
            "a comment on a deleted video is not pushed to its owner"
        );
        assert_eq!(queries.load(Ordering::Relaxed), 1);

        // A replay, or the same event on another replica, stops at the claim.
        handle_content_event(&state, &parent, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(
            queries.load(Ordering::Relaxed),
            1,
            "a claimed recipient must not repeat the relay lookup"
        );

        let commenter_pubkey = commenter.public_key();
        let commenter_token = format!("deleted-target-{}", commenter_pubkey.to_hex());
        add_awake_test_token(&pool, &commenter_pubkey, &commenter_token)
            .await
            .unwrap();
        let reply = EventBuilder::new(Kind::Custom(1111), "reply")
            .tag(Tag::parse(["E", &deleted_video.id.to_hex()]).unwrap())
            .tag(Tag::parse(["K", "34236"]).unwrap())
            .tag(Tag::parse(["P", &owner.to_hex()]).unwrap())
            .tag(Tag::event(parent.id))
            .tag(Tag::parse(["k", "1111"]).unwrap())
            .tag(Tag::public_key(commenter_pubkey))
            .sign_with_keys(&Keys::generate())
            .unwrap();
        handle_content_event(&state, &reply, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(
            queries.load(Ordering::Relaxed),
            2,
            "a reply with two eligible recipients needs only one lookup"
        );
        assert!(mock.get_sent_messages().is_empty());

        handle_content_event(&state, &comment_on(&live_video), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(
            mock.get_sent_messages().len(),
            1,
            "a comment on a live video is still pushed"
        );
        assert_eq!(queries.load(Ordering::Relaxed), 3);

        redis_store::remove_token(&pool, &owner, &token)
            .await
            .unwrap();
        redis_store::remove_token(&pool, &commenter_pubkey, &commenter_token)
            .await
            .unwrap();
    }

    /// The deletion lookup runs after the recipient's delivery claim. A
    /// shutdown in the middle of it must hand the claim back, or a replay
    /// would skip that recipient for the whole claim TTL.
    #[tokio::test]
    async fn cancelling_the_deletion_lookup_releases_the_recipient_claim() {
        use nostr_relay_builder::prelude::{LocalRelay, PolicyResult, QueryPolicy, RelayBuilder};

        /// Announces each query, then never answers it in time.
        #[derive(Debug)]
        struct StallQueries(Arc<tokio::sync::Notify>);

        impl QueryPolicy for StallQueries {
            fn admit_query<'a>(
                &'a self,
                _: &'a Filter,
                _: &'a std::net::SocketAddr,
            ) -> std::pin::Pin<Box<dyn std::future::Future<Output = PolicyResult> + Send + 'a>>
            {
                Box::pin(async move {
                    self.0.notify_one();
                    tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                    PolicyResult::Accept
                })
            }
        }

        let pool = test_redis_pool().await.expect("Redis required");
        let owner_keys = Keys::generate();
        let owner = owner_keys.public_key();
        let token = format!("deleted-target-cancel-{}", owner.to_hex());
        add_awake_test_token(&pool, &owner, &token).await.unwrap();

        let queried = Arc::new(tokio::sync::Notify::new());
        let relay =
            LocalRelay::new(RelayBuilder::default().query_policy(StallQueries(queried.clone())));
        relay.run().await.expect("mock relay starts");
        let client = Client::default();
        client
            .add_relay(relay.url().await)
            .await
            .expect("add mock relay");
        client.connect().await;
        client
            .wait_for_connection(std::time::Duration::from_secs(10))
            .await;

        let mock = MockFcmSender::new();
        let mut state = test_app_state(
            crate::config::Settings::new().unwrap(),
            pool.clone(),
            FcmClient::new_with_impl(Box::new(mock.clone())),
        );
        // The lookup must use the query client and the configured main relay,
        // never the subscription client, which stays without a relay here.
        state.profile_client = Arc::new(client);
        state.settings.nostr.relay_url = relay.url().await.to_string();

        let video = EventBuilder::new(Kind::Custom(34236), "")
            .tag(Tag::identifier("clip"))
            .sign_with_keys(&owner_keys)
            .unwrap();
        let like = EventBuilder::new(Kind::Reaction, "+")
            .tag(Tag::event(video.id))
            .tag(Tag::public_key(owner))
            .tag(Tag::parse(["k", "34236"]).unwrap())
            .sign_with_keys(&Keys::generate())
            .unwrap();
        let copy = LazyEventData::for_targets(&[NotificationTarget {
            recipient: owner,
            notification_type: NotificationType::Like,
        }]);

        let cancel = CancellationToken::new();
        let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::join!(
                send_notification_to_user(
                    &state,
                    &like,
                    &owner,
                    NotificationType::Like,
                    &copy,
                    cancel.clone(),
                ),
                async {
                    queried.notified().await;
                    cancel.cancel();
                }
            )
        })
        .await
        .expect("the delivery reaches the deletion lookup");

        assert!(matches!(result, Err(crate::error::ServiceError::Cancelled)));
        assert!(mock.get_sent_messages().is_empty());
        assert!(
            matches!(
                redis_store::try_claim_recipient_event(&pool, &like.id, &owner, 3600)
                    .await
                    .unwrap(),
                redis_store::RecipientEventClaimOutcome::Claimed(_)
            ),
            "the cancelled delivery must release its claim"
        );

        redis_store::remove_token(&pool, &owner, &token)
            .await
            .unwrap();
    }

    /// A Summarized recipient's likes are coalesced into digests. A like on a
    /// video its owner deleted must be dropped before it joins one, while a
    /// like on a live video still records its coalescing decision.
    #[tokio::test]
    async fn likes_on_a_video_its_owner_deleted_never_reach_a_digest() {
        use nostr_relay_builder::prelude::{
            LocalRelay, MemoryDatabase, MemoryDatabaseOptions, RelayBuilder,
        };

        let _guard = crate::coalesce::test_lock().lock().await;
        let pool = test_redis_pool().await.expect("Redis required");
        let owner_keys = Keys::generate();
        let owner = owner_keys.public_key();
        let token = format!("deleted-target-digest-{}", owner.to_hex());
        add_awake_test_token(&pool, &owner, &token).await.unwrap();
        choose_delivery(&pool, &owner, preferences::DeliveryMode::Summarized).await;

        let video = |d: &str| {
            EventBuilder::new(Kind::Custom(34236), "")
                .tag(Tag::identifier(d))
                .sign_with_keys(&owner_keys)
                .unwrap()
        };
        let address = |d: &str| format!("34236:{}:{d}", owner.to_hex());
        let (deleted_video, live_video) = (video("deleted"), video("live"));
        let deletion = EventBuilder::new(Kind::EventDeletion, "")
            .tag(Tag::event(deleted_video.id))
            .tag(Tag::parse(["a", &address("deleted")]).unwrap())
            .tag(Tag::parse(["k", "34236"]).unwrap())
            .sign_with_keys(&owner_keys)
            .unwrap();
        let database = MemoryDatabase::with_opts(MemoryDatabaseOptions {
            events: true,
            max_events: None,
        });
        for event in [&deleted_video, &live_video, &deletion] {
            assert!(database.save_event(event).await.unwrap().is_success());
        }
        let relay = LocalRelay::new(RelayBuilder::default().database(database));
        relay.run().await.expect("mock relay starts");
        let client = Client::default();
        client
            .add_relay(relay.url().await)
            .await
            .expect("add mock relay");
        client.connect().await;
        client
            .wait_for_connection(std::time::Duration::from_secs(10))
            .await;

        let mock = MockFcmSender::new();
        let mut state = test_app_state(
            crate::config::Settings::new().unwrap(),
            pool.clone(),
            FcmClient::new_with_impl(Box::new(mock.clone())),
        );
        state.profile_client = Arc::new(client);
        state.settings.nostr.relay_url = relay.url().await.to_string();

        let like_on = |target: &Event, d: &str| {
            EventBuilder::new(Kind::Reaction, "+")
                .tag(Tag::event(target.id))
                .tag(Tag::parse(["a", &address(d)]).unwrap())
                .tag(Tag::public_key(owner))
                .tag(Tag::parse(["k", "34236"]).unwrap())
                .sign_with_keys(&Keys::generate())
                .unwrap()
        };
        let disposition = |like: &Event| {
            format!(
                "{}{}:{}",
                crate::coalesce::DISP_PREFIX,
                like.id.to_hex(),
                owner.to_hex()
            )
        };
        let exists = |key: String| {
            let pool = pool.clone();
            async move {
                let mut conn = pool.get().await.unwrap();
                redis::cmd("EXISTS")
                    .arg(key)
                    .query_async::<i64>(&mut *conn)
                    .await
                    .unwrap()
                    == 1
            }
        };

        let on_deleted = like_on(&deleted_video, "deleted");
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let metrics = recorder.handle();
        {
            let _local = metrics::set_default_local_recorder(&recorder);
            handle_content_event(&state, &on_deleted, CancellationToken::new())
                .await
                .unwrap();
        }
        metrics.run_upkeep();
        let rendered = metrics.render();
        assert!(
            rendered.contains(r#"push_delivery_policy_total{outcome="deleted_target"} 1"#),
            "the skip is counted: {rendered}"
        );
        assert!(
            !exists(disposition(&on_deleted)).await,
            "a like on a deleted video records no coalescing decision"
        );
        assert!(mock.get_sent_messages().is_empty());

        let on_live = like_on(&live_video, "live");
        handle_content_event(&state, &on_live, CancellationToken::new())
            .await
            .unwrap();
        assert!(
            exists(disposition(&on_live)).await,
            "a like on a live video is still coalesced"
        );

        redis_store::remove_token(&pool, &owner, &token)
            .await
            .unwrap();
    }

    /// The budget pre-check is there so likes the budget will refuse do no
    /// slow work on the sequential handler. The deletion lookup is slow work:
    /// a push refused because the recipient has the app open makes no read.
    #[tokio::test]
    async fn a_push_the_budget_refuses_makes_no_deletion_lookup() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use nostr_relay_builder::prelude::{LocalRelay, RelayBuilder};

        let pool = test_redis_pool().await.expect("Redis required");
        let owner_keys = Keys::generate();
        let owner = owner_keys.public_key();
        let token = format!("deleted-target-active-{}", owner.to_hex());
        add_awake_test_token(&pool, &owner, &token).await.unwrap();
        crate::activity::record_activity(
            &pool,
            &owner,
            &crate::activity::ActivityUpdate {
                session_id: uuid::Uuid::new_v4(),
                sequence: 1,
                visit: 1,
                state: crate::activity::ActivityState::Foreground,
            },
        )
        .await
        .unwrap();

        let queries = Arc::new(AtomicUsize::new(0));
        let relay =
            LocalRelay::new(RelayBuilder::default().query_policy(CountQueries(queries.clone())));
        relay.run().await.expect("mock relay starts");
        let client = Client::default();
        client
            .add_relay(relay.url().await)
            .await
            .expect("add mock relay");
        client.connect().await;
        client
            .wait_for_connection(std::time::Duration::from_secs(10))
            .await;

        let mock = MockFcmSender::new();
        let mut state = test_app_state(
            crate::config::Settings::new().unwrap(),
            pool.clone(),
            FcmClient::new_with_impl(Box::new(mock.clone())),
        );
        state.profile_client = Arc::new(client);
        state.settings.nostr.relay_url = relay.url().await.to_string();

        let video = EventBuilder::new(Kind::Custom(34236), "")
            .tag(Tag::identifier("clip"))
            .sign_with_keys(&owner_keys)
            .unwrap();
        let like = EventBuilder::new(Kind::Reaction, "+")
            .tag(Tag::event(video.id))
            .tag(Tag::parse(["a", &format!("34236:{}:clip", owner.to_hex())]).unwrap())
            .tag(Tag::public_key(owner))
            .tag(Tag::parse(["k", "34236"]).unwrap())
            .sign_with_keys(&Keys::generate())
            .unwrap();

        handle_content_event(&state, &like, CancellationToken::new())
            .await
            .unwrap();

        assert!(
            mock.get_sent_messages().is_empty(),
            "the open app refuses the push"
        );
        assert_eq!(
            queries.load(Ordering::Relaxed),
            0,
            "a refused push must not wait on the relay"
        );

        redis_store::remove_token(&pool, &owner, &token)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn budget_preflight_suppression_logs_exact_outcome_and_context() {
        let pool = test_redis_pool().await.expect("Redis required");

        // Active foreground presence refusal in check_budget_for_class preflight.
        let active_owner = Keys::generate().public_key();
        let active_token = format!("suppress-log-active-{}", active_owner.to_hex());
        add_awake_test_token(&pool, &active_owner, &active_token)
            .await
            .unwrap();
        crate::activity::record_activity(
            &pool,
            &active_owner,
            &crate::activity::ActivityUpdate {
                session_id: uuid::Uuid::new_v4(),
                sequence: 1,
                visit: 1,
                state: crate::activity::ActivityState::Foreground,
            },
        )
        .await
        .unwrap();
        let mock = MockFcmSender::new();
        let state = test_app_state(
            crate::config::Settings::new().unwrap(),
            pool.clone(),
            FcmClient::new_with_impl(Box::new(mock.clone())),
        );
        let active_event = EventBuilder::new(Kind::Reaction, "+")
            .tag(Tag::event(test_event_id(21_001)))
            .tag(Tag::public_key(active_owner))
            .sign_with_keys(&Keys::generate())
            .unwrap();

        let logs = CapturedLogs::default();
        let _guard = logs.capture();
        send_notification_to_user(
            &state,
            &active_event,
            &active_owner,
            NotificationType::Like,
            &LazyEventData::for_targets(&[]),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let active_lines = logs.lines_with("Suppressing push notification");
        assert_eq!(
            active_lines.len(),
            1,
            "expected one suppression log: {active_lines:?}"
        );
        let line = &active_lines[0];
        assert!(line.contains("outcome=\"active\""), "{line}");
        assert!(line.contains("stage=\"budget_preflight\""), "{line}");
        assert!(line.contains(&active_event.id.to_hex()), "{line}");
        assert!(line.contains(&active_owner.to_bech32().unwrap()), "{line}");
        assert!(line.contains("notification_type=Like"), "{line}");
        assert!(mock.get_sent_messages().is_empty());

        // Frequency-capped refusal in check_budget_for_class preflight.
        let capped_owner = Keys::generate().public_key();
        let capped_token = format!("suppress-log-capped-{}", capped_owner.to_hex());
        add_awake_test_token(&pool, &capped_owner, &capped_token)
            .await
            .unwrap();
        let mut capped_settings = crate::config::Settings::new().unwrap();
        capped_settings.service.delivery.hourly_cap = 1;
        let capped_mock = MockFcmSender::new();
        let capped_state = test_app_state(
            capped_settings,
            pool.clone(),
            FcmClient::new_with_impl(Box::new(capped_mock.clone())),
        );
        let first_like = EventBuilder::new(Kind::Reaction, "+")
            .tag(Tag::event(test_event_id(21_002)))
            .tag(Tag::public_key(capped_owner))
            .sign_with_keys(&Keys::generate())
            .unwrap();
        send_notification_to_user(
            &capped_state,
            &first_like,
            &capped_owner,
            NotificationType::Like,
            &LazyEventData::for_targets(&[]),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let second_like = EventBuilder::new(Kind::Reaction, "+")
            .tag(Tag::event(test_event_id(21_003)))
            .tag(Tag::public_key(capped_owner))
            .sign_with_keys(&Keys::generate())
            .unwrap();
        send_notification_to_user(
            &capped_state,
            &second_like,
            &capped_owner,
            NotificationType::Like,
            &LazyEventData::for_targets(&[]),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let cap_lines: Vec<String> = logs
            .lines_with("Suppressing push notification")
            .into_iter()
            .filter(|l| l.contains(&second_like.id.to_hex()))
            .collect();
        assert_eq!(cap_lines.len(), 1, "{cap_lines:?}");
        assert!(
            cap_lines[0].contains("outcome=\"frequency_capped\""),
            "{}",
            cap_lines[0]
        );
        assert!(
            cap_lines[0].contains("stage=\"budget_preflight\""),
            "{}",
            cap_lines[0]
        );
        assert!(
            cap_lines[0].contains(&capped_owner.to_bech32().unwrap()),
            "{}",
            cap_lines[0]
        );
        assert!(
            cap_lines[0].contains("notification_type=Like"),
            "{}",
            cap_lines[0]
        );

        // Cooldown and allowance_exhausted refusals in Summarized mode.
        let sum_owner = Keys::generate().public_key();
        let sum_token = format!("suppress-log-summarized-{}", sum_owner.to_hex());
        add_awake_test_token(&pool, &sum_owner, &sum_token)
            .await
            .unwrap();
        preferences::set_user_preferences(
            &pool,
            &sum_owner.to_hex(),
            &UserPreferences {
                delivery_mode: preferences::DeliveryMode::Summarized,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let sum_mock = MockFcmSender::new();
        let mut sum_state = test_app_state(
            crate::config::Settings::new().unwrap(),
            pool.clone(),
            FcmClient::new_with_impl(Box::new(sum_mock.clone())),
        );
        // `test_app_state` zeroes cooldown and raises absence_cap for unrelated tests.
        sum_state.settings.service.delivery.min_interval_secs = 21_600;
        sum_state.settings.service.delivery.absence_cap = 2;
        let first_comment = EventBuilder::new(Kind::Custom(1111), "first")
            .tag(Tag::event(test_event_id(21_004)))
            .tag(Tag::public_key(sum_owner))
            .sign_with_keys(&Keys::generate())
            .unwrap();
        send_notification_to_user(
            &sum_state,
            &first_comment,
            &sum_owner,
            NotificationType::Comment,
            &LazyEventData::for_targets(&[]),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let second_comment = EventBuilder::new(Kind::Custom(1111), "second")
            .tag(Tag::event(test_event_id(21_005)))
            .tag(Tag::public_key(sum_owner))
            .sign_with_keys(&Keys::generate())
            .unwrap();
        send_notification_to_user(
            &sum_state,
            &second_comment,
            &sum_owner,
            NotificationType::Comment,
            &LazyEventData::for_targets(&[]),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let cooldown_lines: Vec<String> = logs
            .lines_with("Suppressing push notification")
            .into_iter()
            .filter(|l| l.contains(&second_comment.id.to_hex()))
            .collect();
        assert_eq!(cooldown_lines.len(), 1, "{cooldown_lines:?}");
        assert!(
            cooldown_lines[0].contains("outcome=\"cooldown\""),
            "{}",
            cooldown_lines[0]
        );
        assert!(
            cooldown_lines[0].contains("retry_after_secs="),
            "{}",
            cooldown_lines[0]
        );
        assert!(
            cooldown_lines[0].contains("notification_type=Comment"),
            "{}",
            cooldown_lines[0]
        );

        // Exhaust absence allowance (with min_interval_secs = 0) and verify allowance_exhausted.
        let mut allowance_state = test_app_state(
            crate::config::Settings::new().unwrap(),
            pool.clone(),
            FcmClient::new_with_impl(Box::new(MockFcmSender::new())),
        );
        allowance_state.settings.service.delivery.min_interval_secs = 0;
        allowance_state.settings.service.delivery.absence_cap = 1;
        let third_comment = EventBuilder::new(Kind::Custom(1111), "third")
            .tag(Tag::event(test_event_id(21_006)))
            .tag(Tag::public_key(sum_owner))
            .sign_with_keys(&Keys::generate())
            .unwrap();
        send_notification_to_user(
            &allowance_state,
            &third_comment,
            &sum_owner,
            NotificationType::Comment,
            &LazyEventData::for_targets(&[]),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let allowance_lines: Vec<String> = logs
            .lines_with("Suppressing push notification")
            .into_iter()
            .filter(|l| l.contains(&third_comment.id.to_hex()))
            .collect();
        assert_eq!(allowance_lines.len(), 1, "{allowance_lines:?}");
        assert!(
            allowance_lines[0].contains("outcome=\"allowance_exhausted\""),
            "{}",
            allowance_lines[0]
        );
        assert!(
            allowance_lines[0].contains("stage=\"budget_preflight\""),
            "{}",
            allowance_lines[0]
        );

        redis_store::remove_token(&pool, &active_owner, &active_token)
            .await
            .unwrap();
        redis_store::remove_token(&pool, &capped_owner, &capped_token)
            .await
            .unwrap();
        redis_store::remove_token(&pool, &sum_owner, &sum_token)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn final_budget_reserve_and_contact_reserve_log_suppression_outcomes() {
        let pool = test_redis_pool().await.expect("Redis required");

        // Final `reserve_budget_for_class` path (when copy is already resolved,
        // bypassing `check_budget_for_class` preflight).
        let owner = Keys::generate().public_key();
        let token = format!("suppress-log-reserve-{}", owner.to_hex());
        add_awake_test_token(&pool, &owner, &token).await.unwrap();
        crate::activity::record_activity(
            &pool,
            &owner,
            &crate::activity::ActivityUpdate {
                session_id: uuid::Uuid::new_v4(),
                sequence: 1,
                visit: 1,
                state: crate::activity::ActivityState::Foreground,
            },
        )
        .await
        .unwrap();
        let mock = MockFcmSender::new();
        let state = test_app_state(
            crate::config::Settings::new().unwrap(),
            pool.clone(),
            FcmClient::new_with_impl(Box::new(mock.clone())),
        );
        let resolved_copy = LazyEventData::resolved(EventScopedCopy {
            sender_name: "Alice".to_string(),
            formatted_content: None,
        });
        let event = EventBuilder::new(Kind::Reaction, "+")
            .tag(Tag::event(test_event_id(21_010)))
            .tag(Tag::public_key(owner))
            .sign_with_keys(&Keys::generate())
            .unwrap();

        let logs = CapturedLogs::default();
        let _guard = logs.capture();
        send_notification_to_user(
            &state,
            &event,
            &owner,
            NotificationType::Like,
            &resolved_copy,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let reserve_lines: Vec<String> = logs
            .lines_with("Suppressing push notification")
            .into_iter()
            .filter(|l| l.contains(&event.id.to_hex()))
            .collect();
        assert_eq!(reserve_lines.len(), 1, "{reserve_lines:?}");
        assert!(
            reserve_lines[0].contains("outcome=\"active\""),
            "{}",
            reserve_lines[0]
        );
        assert!(
            reserve_lines[0].contains("stage=\"reserve_budget\""),
            "{}",
            reserve_lines[0]
        );
        assert!(
            reserve_lines[0].contains(&owner.to_bech32().unwrap()),
            "{}",
            reserve_lines[0]
        );
        assert!(
            reserve_lines[0].contains("notification_type=Like"),
            "{}",
            reserve_lines[0]
        );
        assert!(mock.get_sent_messages().is_empty());

        // Final `reserve_contact_message` path: active foreground refusal must
        // log outcome="active", stage="reserve_contact", notification_type=DirectMessage,
        // and never expose the ticket or hash.
        let dm_event_id = test_event_id(21_011);
        let dm_token = format!("suppress-log-dm-{}", owner.to_hex());
        let dm_owner = Keys::generate();
        let dm_pubkey = dm_owner.public_key();
        let raw_ticket = "cd".repeat(32);
        let parsed_ticket = crate::dm_ticket::PushTicket::parse(&raw_ticket).unwrap();
        let ticket_hash = parsed_ticket.hash().encoded();
        let mut dm_settings = crate::config::Settings::new().unwrap();
        dm_settings.dm.contact_enabled = true;
        dm_settings.dm.collapse_secret =
            Some("synthetic-collapse-secret-for-logging-test-0123".to_string());
        let dm_mock = MockFcmSender::new();
        let dm_fcm = FcmClient::new_with_impl(Box::new(dm_mock.clone()));
        let dm_state = test_app_state(dm_settings, pool.clone(), dm_fcm);
        register_dm_test_device(&pool, &dm_owner, &dm_token, Some(awake_test_offset()))
            .await
            .unwrap();
        let mut conn = pool.get().await.unwrap();
        redis::cmd("SADD")
            .arg(preferences::build_dm_ticket_hashes_key(&dm_pubkey.to_hex()))
            .arg(&ticket_hash)
            .query_async::<()>(&mut *conn)
            .await
            .unwrap();
        drop(conn);
        preferences::set_user_preferences(
            &pool,
            &dm_pubkey.to_hex(),
            &UserPreferences {
                kinds: vec![1059],
                ..Default::default()
            },
        )
        .await
        .unwrap();
        crate::activity::record_activity(
            &pool,
            &dm_pubkey,
            &crate::activity::ActivityUpdate {
                session_id: uuid::Uuid::new_v4(),
                sequence: 1,
                visit: 1,
                state: crate::activity::ActivityState::Foreground,
            },
        )
        .await
        .unwrap();

        send_direct_message_notification(
            &dm_state,
            dm_event_id,
            &dm_pubkey,
            DirectMessageKind::Contact(parsed_ticket),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let dm_lines: Vec<String> = logs
            .lines_with("Suppressing push notification")
            .into_iter()
            .filter(|l| l.contains(&dm_event_id.to_hex()))
            .collect();
        assert_eq!(dm_lines.len(), 1, "{dm_lines:?}");
        assert!(
            dm_lines[0].contains("outcome=\"active\""),
            "{}",
            dm_lines[0]
        );
        assert!(
            dm_lines[0].contains("stage=\"reserve_contact\""),
            "{}",
            dm_lines[0]
        );
        assert!(
            dm_lines[0].contains("notification_type=DirectMessage"),
            "{}",
            dm_lines[0]
        );
        assert!(
            dm_lines[0].contains(&dm_pubkey.to_bech32().unwrap()),
            "{}",
            dm_lines[0]
        );
        assert!(!dm_lines[0].contains(&raw_ticket[..16]), "{}", dm_lines[0]);
        assert!(!dm_lines[0].contains(&ticket_hash[..12]), "{}", dm_lines[0]);
        assert!(dm_mock.get_sent_messages().is_empty());

        redis_store::remove_token(&pool, &owner, &token)
            .await
            .unwrap();
        redis_store::remove_token(&pool, &dm_pubkey, &dm_token)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn deleted_target_suppression_logs_exact_outcome_and_context() {
        use nostr_relay_builder::prelude::{
            LocalRelay, MemoryDatabase, MemoryDatabaseOptions, RelayBuilder,
        };

        let pool = test_redis_pool().await.expect("Redis required");
        let owner_keys = Keys::generate();
        let owner = owner_keys.public_key();
        let token = format!("suppress-log-deleted-{}", owner.to_hex());
        add_awake_test_token(&pool, &owner, &token).await.unwrap();

        let video = EventBuilder::new(Kind::Custom(34236), "")
            .tag(Tag::identifier("clip"))
            .sign_with_keys(&owner_keys)
            .unwrap();
        let deletion = EventBuilder::new(Kind::EventDeletion, "")
            .tag(Tag::event(video.id))
            .sign_with_keys(&owner_keys)
            .unwrap();
        let db = MemoryDatabase::with_opts(MemoryDatabaseOptions {
            events: true,
            ..Default::default()
        });
        db.save_event(&deletion).await.unwrap();
        let relay = LocalRelay::new(RelayBuilder::default().database(db));
        relay.run().await.expect("mock relay starts");
        let client = Client::default();
        client
            .add_relay(relay.url().await)
            .await
            .expect("add mock relay");
        client.connect().await;
        client
            .wait_for_connection(std::time::Duration::from_secs(10))
            .await;

        let mock = MockFcmSender::new();
        let mut state = test_app_state(
            crate::config::Settings::new().unwrap(),
            pool.clone(),
            FcmClient::new_with_impl(Box::new(mock.clone())),
        );
        state.profile_client = Arc::new(client);
        state.settings.nostr.relay_url = relay.url().await.to_string();

        let like = EventBuilder::new(Kind::Reaction, "+")
            .tag(Tag::event(video.id))
            .tag(Tag::public_key(owner))
            .tag(Tag::parse(["k", "34236"]).unwrap())
            .sign_with_keys(&Keys::generate())
            .unwrap();

        let logs = CapturedLogs::default();
        let _guard = logs.capture();
        send_notification_to_user(
            &state,
            &like,
            &owner,
            NotificationType::Like,
            &LazyEventData::for_targets(&[NotificationTarget {
                recipient: owner,
                notification_type: NotificationType::Like,
            }]),
            CancellationToken::new(),
        )
        .await
        .unwrap();

        let deleted_lines: Vec<String> = logs
            .lines_with("Suppressing push notification")
            .into_iter()
            .filter(|l| l.contains(&like.id.to_hex()))
            .collect();
        assert_eq!(deleted_lines.len(), 1, "{deleted_lines:?}");
        assert!(
            deleted_lines[0].contains("outcome=\"deleted_target\""),
            "{}",
            deleted_lines[0]
        );
        assert!(
            deleted_lines[0].contains("stage=\"deleted_target\""),
            "{}",
            deleted_lines[0]
        );
        assert!(
            deleted_lines[0].contains(&owner.to_bech32().unwrap()),
            "{}",
            deleted_lines[0]
        );
        assert!(
            deleted_lines[0].contains("notification_type=Like"),
            "{}",
            deleted_lines[0]
        );
        assert!(mock.get_sent_messages().is_empty());

        redis_store::remove_token(&pool, &owner, &token)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn dispatch_refusals_are_counted_in_the_send_summary() {
        let pool = test_redis_pool().await.expect("Redis required");
        let owner = Keys::generate().public_key();
        let token = format!("suppress-log-dispatch-{}", owner.to_hex());
        add_awake_test_token(&pool, &owner, &token).await.unwrap();
        let mock = MockFcmSender::new();
        mock.set_error_for_token(&token, crate::fcm_sender::FcmError::Suppressed);
        let state = test_app_state(
            crate::config::Settings::new().unwrap(),
            pool.clone(),
            FcmClient::new_with_impl(Box::new(mock.clone())),
        );
        let like = EventBuilder::new(Kind::Reaction, "+")
            .tag(Tag::event(test_event_id(21_020)))
            .tag(Tag::public_key(owner))
            .sign_with_keys(&Keys::generate())
            .unwrap();

        let logs = CapturedLogs::default();
        let _guard = logs.capture();
        send_notification_to_user(
            &state,
            &like,
            &owner,
            NotificationType::Like,
            &LazyEventData::resolved(EventScopedCopy {
                sender_name: "Alice".to_string(),
                formatted_content: None,
            }),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let summaries = logs.lines_with("FCM notification send summary");
        assert_eq!(summaries.len(), 1, "{summaries:?}");
        for field in ["success_count=0", "failed_count=0", "suppressed_count=1"] {
            assert!(summaries[0].contains(field), "{}", summaries[0]);
        }

        redis_store::remove_token(&pool, &owner, &token)
            .await
            .unwrap();
    }
}
