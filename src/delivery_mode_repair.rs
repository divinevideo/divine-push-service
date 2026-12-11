//! Fills in the delivery mode that a service version from before
//! `deliveryMode` left out of stored preferences.
//!
//! Every version that knows the field writes it, so a stored record without it
//! came from an older version. Its version stamp names the event it was stored
//! from. The repair fetches that event by id and author, reads its mode, and
//! writes it only while the record and its stamp are still the ones it read.
//! It never creates a record.
//!
//! It runs at every start rather than stopping itself after a clean pass: a
//! rollback to an older version would store records without the field again,
//! and a "done" marker would hide them.
//!
//! TODO(#NNN): remove this module and its start in `nostr_listener.rs` once
//! production has run it, its last start logged no unfilled records (or the
//! rest are accepted), and no version from before `deliveryMode` can be
//! deployed again.

use std::{collections::HashMap, sync::Arc, time::Duration};

use nostr_sdk::prelude::*;
use tokio_util::sync::CancellationToken;

use crate::{
    preferences::{DeliveryMode, UserPreferences},
    state::AppState,
};

#[cfg(test)]
#[path = "delivery_mode_repair_tests.rs"]
mod tests;

/// Repairs fetched per relay query.
const BATCH: usize = 100;
/// Keys per SCAN step, so Redis is never held for the whole keyspace.
const SCAN_COUNT: usize = 500;
/// How long one batch's relay query may take.
const FETCH_DEADLINE: Duration = Duration::from_secs(30);
/// Passes per start: the first and its retries.
const ATTEMPTS: usize = 6;

/// What one pass did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Repair {
    pub repaired: usize,
    /// The relay answered without the event, or it could not be read. The
    /// record stays as it is and is looked up again on a retry or next start.
    pub missing: usize,
    /// The record changed before the write, so the newer state stands.
    pub superseded: usize,
}

/// Run [`repair`] at start. A pass that fails, or that leaves records whose
/// event the relay did not return, runs again after 30 seconds, then after a
/// wait that doubles, for [`ATTEMPTS`] passes in all. Only records still
/// missing their mode are fetched again.
pub(crate) async fn run(state: Arc<AppState>, cancel: CancellationToken) {
    let _ = run_with(state, cancel, Duration::from_secs(30)).await;
}

async fn run_with(
    state: Arc<AppState>,
    cancel: CancellationToken,
    first_retry: Duration,
) -> Result<Repair, &'static str> {
    // Without the service key no stored choice can be read, so there is
    // nothing to repair.
    if state.crypto_service.is_none() {
        return Ok(Repair::default());
    }
    let mut retry = first_retry;
    let mut repaired = 0;
    for attempt in 1..=ATTEMPTS {
        let last = attempt == ATTEMPTS;
        match repair(&state, BATCH, &cancel).await {
            Ok(mut outcome) => {
                repaired += outcome.repaired;
                outcome.repaired = repaired;
                if outcome.missing == 0 {
                    if outcome != Repair::default() {
                        tracing::info!(
                            repaired = outcome.repaired,
                            superseded = outcome.superseded,
                            "Filled in stored delivery modes"
                        );
                    }
                    return Ok(outcome);
                }
                if last {
                    tracing::warn!(
                        repaired = outcome.repaired,
                        missing = outcome.missing,
                        "Stored delivery modes left unfilled: the relay did not return their events"
                    );
                    return Ok(outcome);
                }
            }
            Err(reason) if cancel.is_cancelled() => return Err(reason),
            Err(reason) if last => {
                tracing::warn!(
                    reason,
                    repaired,
                    "Delivery mode repair stopped until the next start"
                );
                return Err(reason);
            }
            Err(reason) => tracing::warn!(reason, "Delivery mode repair incomplete; retrying"),
        }
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err("cancelled"),
            _ = tokio::time::sleep(retry) => {}
        }
        retry = (retry * 2).min(Duration::from_secs(3600));
    }
    unreachable!("the last attempt returns")
}

/// A record without a mode, as read, and the event its stamp names.
struct Candidate {
    owner: PublicKey,
    preferences: String,
    stamp: String,
    event: EventId,
}

/// One pass over the stored preferences. Records already repaired are not
/// candidates, so a pass that stops part way resumes where it left off.
pub(crate) async fn repair(
    state: &AppState,
    batch: usize,
    cancel: &CancellationToken,
) -> Result<Repair, &'static str> {
    let prefix = crate::preferences::build_preferences_key("");
    let mut outcome = Repair::default();
    let mut pending = Vec::new();
    let mut cursor = 0u64;
    loop {
        if cancel.is_cancelled() {
            return Err("cancelled");
        }
        let mut conn = state
            .redis_pool
            .get()
            .await
            .map_err(|_| "redis_unavailable")?;
        let (next, keys): (u64, Vec<String>) = redis::cmd("SCAN")
            .arg(cursor)
            .arg("MATCH")
            .arg(format!("{prefix}*"))
            .arg("COUNT")
            .arg(SCAN_COUNT)
            .query_async(&mut *conn)
            .await
            .map_err(|_| "redis_unavailable")?;
        if !keys.is_empty() {
            let owners: Vec<&str> = keys.iter().map(|key| &key[prefix.len()..]).collect();
            let versions: Vec<String> = owners
                .iter()
                .map(|owner| format!("user_preference_version:{owner}"))
                .collect();
            let (records, stamps): (Vec<Option<String>>, Vec<Option<String>>) = redis::pipe()
                .cmd("MGET")
                .arg(&keys)
                .cmd("MGET")
                .arg(&versions)
                .query_async(&mut *conn)
                .await
                .map_err(|_| "redis_unavailable")?;
            for ((owner, preferences), stamp) in owners.into_iter().zip(records).zip(stamps) {
                if let Some(candidate) = candidate(owner, preferences, stamp) {
                    pending.push(candidate);
                }
            }
        }
        drop(conn);
        while pending.len() >= batch.max(1) {
            let rest = pending.split_off(batch.max(1));
            repair_batch(
                state,
                std::mem::replace(&mut pending, rest),
                &mut outcome,
                cancel,
            )
            .await?;
        }
        if next == 0 {
            break;
        }
        cursor = next;
    }
    if !pending.is_empty() {
        repair_batch(state, pending, &mut outcome, cancel).await?;
    }
    Ok(outcome)
}

fn candidate(owner: &str, preferences: Option<String>, stamp: Option<String>) -> Option<Candidate> {
    let preferences = preferences?;
    let stored: serde_json::Value = serde_json::from_str(&preferences).ok()?;
    if stored.get("deliveryMode").is_some() {
        return None;
    }
    let stamp = stamp?;
    let event = EventId::from_hex(stamp.get(20..)?).ok()?;
    Some(Candidate {
        owner: PublicKey::from_hex(owner).ok()?,
        preferences,
        stamp,
        event,
    })
}

async fn repair_batch(
    state: &AppState,
    batch: Vec<Candidate>,
    outcome: &mut Repair,
    cancel: &CancellationToken,
) -> Result<(), &'static str> {
    let crypto = state.crypto_service.as_ref().ok_or("crypto_unavailable")?;
    let filter = Filter::new()
        .kind(Kind::from(3083))
        .ids(batch.iter().map(|candidate| candidate.event))
        .authors(batch.iter().map(|candidate| candidate.owner))
        .limit(batch.len());
    let relay = state
        .nostr_client
        .relay(state.settings.nostr.relay_url.as_str())
        .await
        .map_err(|_| "relay_unavailable")?;
    let events: HashMap<EventId, Event> = fetch(&relay, filter, batch.len(), cancel)
        .await?
        .into_iter()
        .filter(|event| event.verify().is_ok())
        .map(|event| (event.id, event))
        .collect();
    for candidate in batch {
        let Some(event) = events
            .get(&candidate.event)
            .filter(|event| event.pubkey == candidate.owner && event.kind == Kind::from(3083))
        else {
            outcome.missing += 1;
            continue;
        };
        let Some(mode) = crypto
            .decrypt_nip44(&event.content, &event.pubkey)
            .ok()
            .and_then(|plain| serde_json::from_str::<serde_json::Value>(&plain).ok())
            .map(|payload| {
                DeliveryMode::from_wire(payload.get("deliveryMode").and_then(|mode| mode.as_str()))
            })
        else {
            outcome.missing += 1;
            continue;
        };
        let Ok(mut preferences) = serde_json::from_str::<UserPreferences>(&candidate.preferences)
        else {
            continue;
        };
        preferences.delivery_mode = mode;
        let repaired = serde_json::to_string(&preferences).map_err(|_| "serialize_failed")?;
        if fill_in(state, &candidate, &repaired).await? {
            outcome.repaired += 1;
        } else {
            outcome.superseded += 1;
        }
    }
    Ok(())
}

/// The events `filter` matches, once the relay says it has sent them all.
/// Without that end-of-stored-events, a short answer can't tell events the
/// relay lacks from a relay that refused, stalled or dropped the query, so
/// those are failures, not losses.
async fn fetch(
    relay: &Relay,
    filter: Filter,
    limit: usize,
    cancel: &CancellationToken,
) -> Result<Vec<Event>, &'static str> {
    let id = SubscriptionId::generate();
    let mut notifications = relay.notifications();
    let opts = SubscribeOptions::default().close_on(Some(
        SubscribeAutoCloseOptions::default().timeout(Some(FETCH_DEADLINE)),
    ));
    if !matches!(
        tokio::time::timeout(
            FETCH_DEADLINE,
            relay.subscribe_with_id(id.clone(), filter, opts)
        )
        .await,
        Ok(Ok(()))
    ) {
        return Err("relay_unavailable");
    }
    let deadline = tokio::time::Instant::now() + FETCH_DEADLINE;
    let mut events = Vec::new();
    let result = loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => break Err("cancelled"),
            _ = tokio::time::sleep_until(deadline) => break Err("relay_timeout"),
            notification = notifications.recv() => match notification {
                Ok(RelayNotification::Message { message: RelayMessage::Event { subscription_id, event } })
                    if subscription_id.as_ref() == &id =>
                {
                    if events.len() == limit {
                        break Err("relay_answer_too_long");
                    }
                    events.push(event.into_owned());
                }
                Ok(RelayNotification::Message { message: RelayMessage::EndOfStoredEvents(subscription_id) })
                    if subscription_id.as_ref() == &id =>
                {
                    break Ok(events);
                }
                Ok(RelayNotification::Message { message: RelayMessage::Closed { subscription_id, .. } })
                    if subscription_id.as_ref() == &id =>
                {
                    break Err("relay_refused");
                }
                Ok(RelayNotification::RelayStatus { status }) if status != RelayStatus::Connected => {
                    break Err("relay_unavailable");
                }
                Ok(RelayNotification::AuthenticationFailed | RelayNotification::Shutdown) | Err(_) => {
                    break Err("relay_unavailable");
                }
                _ => {}
            }
        }
    };
    let _ = tokio::time::timeout(Duration::from_secs(5), relay.unsubscribe(&id)).await;
    result
}

/// Write `repaired` only while the record and its stamp are still the ones
/// the repair read. A newer choice or a purge since then wins.
async fn fill_in(
    state: &AppState,
    candidate: &Candidate,
    repaired: &str,
) -> Result<bool, &'static str> {
    static FILL_IN: std::sync::LazyLock<redis::Script> = std::sync::LazyLock::new(|| {
        redis::Script::new(
            r#"
            if redis.call('GET', KEYS[1]) == ARGV[1] and redis.call('GET', KEYS[2]) == ARGV[2] then
                redis.call('SET', KEYS[2], ARGV[3])
                return 1
            end
            return 0
        "#,
        )
    });
    let owner = candidate.owner.to_hex();
    let mut conn = state
        .redis_pool
        .get()
        .await
        .map_err(|_| "redis_unavailable")?;
    let written: i64 = FILL_IN
        .key(format!("user_preference_version:{owner}"))
        .key(crate::preferences::build_preferences_key(&owner))
        .arg(&candidate.stamp)
        .arg(&candidate.preferences)
        .arg(repaired)
        .invoke_async(&mut *conn)
        .await
        .map_err(|_| "redis_unavailable")?;
    Ok(written == 1)
}
