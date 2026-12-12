//! Nostr relay listener for diVine Push Service
//!
//! Subscribes to fixed event kinds and forwards events to the handler.
//! No dynamic subscription management - uses predefined notification kinds.

use crate::{
    error::{Result, ServiceError},
    event_handler::EventContext,
    mute_list::{self, KIND_MUTE_LIST},
    state::AppState,
};
use async_trait::async_trait;
use futures_util::FutureExt;
use nostr_sdk::prelude::*;
use std::collections::{HashSet, VecDeque};
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast::{self, error::RecvError};
use tokio::sync::mpsc::Sender;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

/// Control event kinds for push notification management
const KIND_REGISTRATION: u16 = 3079;
const KIND_DEREGISTRATION: u16 = 3080;
const KIND_PREFERENCES_UPDATE: u16 = 3083;
/// NIP-62 request to vanish: the account-deletion signal the handler purges on.
const KIND_ACCOUNT_DELETE: u16 = 62;

/// NIP-51 people list carrying new-post ("bell") subscriptions.
const KIND_NOTIFY_LIST: u16 = 30000;

const NOTIFICATION_SUBSCRIPTION_ID: &str = "divine-notifications";
const NOTIFY_LIST_SUBSCRIPTION_ID: &str = "divine-notify-lists";
/// Replays events that may have arrived while the subscription was stalled.
/// Successful event IDs remain claimed for seven days in the runtime config,
/// so this one-hour overlap recovers gaps without redelivering pushes.
const LIVE_EVENT_LOOKBACK: Duration = Duration::from_secs(60 * 60);
/// How often the live loop re-fetches the account-deletion window while the
/// relay connection stays healthy.
///
/// A rate-denied vanish is deliberately left unclaimed so a retry is cheap,
/// and the startup and reconnect refetches only cover a restarting or
/// flapping connection: a stable one would otherwise leave the deletion
/// waiting until the fetch window itself has passed. The refetch is the same
/// bounded fetch as [`NostrListener::fetch_account_deletions`] — one filter
/// over the `account_deletion_window_days` window.
const ACCOUNT_DELETION_REFETCH_INTERVAL: Duration = Duration::from_secs(60 * 60);
/// Bound on pages per vanish fetch. The page walk must end even against a
/// relay that keeps answering with new events: a flood of kind-62 events
/// must not keep the fetch — or the hourly refetch, which runs it — paging
/// and enqueueing long enough to crowd out live delivery. With the default
/// page size this bounds one fetch at thirty-odd thousand events, far above
/// any legitimate deletion volume; hitting it warns loudly.
const ACCOUNT_DELETION_MAX_PAGES: usize = 64;
/// Bound on pages per notify-list replay. The rebuild pages backward with
/// `until` and has no `since` floor — a list published months ago is still
/// current — so the walk must end even against a relay that keeps answering
/// with new older-timestamped lists, exactly the reason
/// [`ACCOUNT_DELETION_MAX_PAGES`] bounds the vanish fetch. With the default
/// page size this bounds one rebuild at thirty-odd thousand lists, far above
/// any legitimate bell volume; hitting it warns loudly.
const NOTIFY_LIST_MAX_PAGES: usize = 64;
/// Most mute lists fetched in one page. Each list is stored as it arrives, in
/// smaller pages than the bell lists.
const MUTE_LIST_PAGE_SIZE: usize = 100;
/// Bound on pages per mute-list replay, for the same reason as
/// [`NOTIFY_LIST_MAX_PAGES`] and, at the default settings, reaching the same
/// number of lists whatever the page size.
const MUTE_LIST_MAX_PAGES: usize = 320_000 / MUTE_LIST_PAGE_SIZE;
/// Give a relay time to clear a rate-limit window before replaying an hour of
/// traffic. An immediate retry is likely to receive the same rejection.
const RATE_LIMIT_RECOVERY_BACKOFF: Duration = Duration::from_secs(5);
/// Both owned subscriptions can be closed by one relay-side action. Keep the
/// first recovery open briefly so the queued closure for its sibling is not
/// mistaken for a rejection of the replacement subscription.
const CLOSED_RECOVERY_GRACE: Duration = Duration::from_secs(5);
/// Limit relay-driven recovery churn within one silence-watchdog window. A
/// relay that repeatedly closes subscriptions while still trickling events can
/// otherwise keep the listener healthy and replay the lookback indefinitely.
///
/// The window is the configured event-silence timeout, not a separate knob, so
/// raising `event_silence_timeout_secs` also widens the span these recoveries
/// are counted over and makes the budget easier to trip. Keep that in mind when
/// tuning the silence timeout.
const MAX_CLOSED_RECOVERIES_PER_WINDOW: usize = 3;

/// The next `until` cursor for one historical pagination step, or `None`
/// when the walk must stop. Shared by the vanish fetch and the notify-list and
/// mute-list replays, because all page backward with NIP-01's inclusive
/// `until`.
///
/// - A page that reaches an older second: its oldest event is the next
///   boundary, so same-second peers surface on the next page instead of
///   being skipped.
/// - A page that does not, because [`finishes_second`]: step below that
///   second and keep going. Asking for it again would only return the same
///   events, so any the relay left out are skipped and the caller warns.
/// - A boundary that does not move the cursor down means the relay is
///   ignoring `until`, and without this floor the paging would spin forever.
///
/// The caller passes `since` for the bounded walks (`None` for the list
/// replays, which deliberately have no `since`).
fn next_page_cursor(
    previous_until: Option<Timestamp>,
    oldest: Timestamp,
    new_count: usize,
    since: Option<Timestamp>,
) -> Option<Timestamp> {
    let boundary = if finishes_second(previous_until, oldest, new_count) {
        Timestamp::from(oldest.as_secs().saturating_sub(1))
    } else {
        oldest
    };
    if previous_until.is_some_and(|previous| boundary >= previous) {
        return None;
    }
    if since.is_some_and(|floor| boundary < floor) {
        return None;
    }
    Some(boundary)
}

/// Whether a page is the last one that can be read from its oldest event's
/// second: it held nothing new, or nothing older than the cursor it was asked
/// for. The second may hold events the relay did not return, so every walk
/// warns when this is true. It is also true on the last page of a complete
/// walk, so the warning alone does not mean that anything was missed.
fn finishes_second(previous_until: Option<Timestamp>, oldest: Timestamp, new_count: usize) -> bool {
    new_count == 0 || previous_until == Some(oldest)
}

/// How long to wait for the initial relay connection before treating startup as
/// failed. A listener exit now stops the process, so this must be long enough to
/// absorb a slow handshake and short enough that a genuinely unreachable relay
/// surfaces as a restart rather than a hang.
const RELAY_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// Build the notify-list filter for the historical rebuild.
///
/// This must be a *separate* filter from the main kinds filter: an identifier
/// constraint there would wrongly apply to every kind in the list. Subscribing
/// to all of kind 30000 without the `#d` narrowing would pull every people list
/// on the relay.
///
/// Deliberately unbounded by `since`. A notify list is replaceable, so one
/// published months ago and never touched since is still current. Historical
/// rebuild pages backward with `until` instead of trusting one relay-limited
/// fetch to contain every current list.
fn notify_list_history_filter(limit: usize, until: Option<Timestamp>) -> Filter {
    let filter = Filter::new()
        .kind(Kind::from(KIND_NOTIFY_LIST))
        .identifier(crate::event_handler::NOTIFY_LIST_D_TAG)
        .limit(limit);
    match until {
        Some(until) => filter.until(until),
        None => filter,
    }
}

/// The mute-list counterpart of [`notify_list_history_filter`], unbounded by
/// `since` for the same reason.
fn mute_list_history_filter(limit: usize, until: Option<Timestamp>) -> Filter {
    let filter = Filter::new().kind(Kind::from(KIND_MUTE_LIST)).limit(limit);
    match until {
        Some(until) => filter.until(until),
        None => filter,
    }
}

/// Build the notify-list filter for the live subscription.
///
/// Unlike the historical query this is bounded in time and carries no `limit`.
/// Per NIP-01 a filter's `limit` applies to the initial stored-event query, so
/// reusing the history filter here makes every subscribe — including the
/// automatic resubscribe after a relay reconnect — replay up to `limit` stored
/// lists that the historical pass already applied. The `since` window mirrors
/// the main live filter and covers the gap between the historical fetch and the
/// subscription taking effect.
fn notify_list_live_filter(since: Timestamp) -> Filter {
    Filter::new()
        .kind(Kind::from(KIND_NOTIFY_LIST))
        .identifier(crate::event_handler::NOTIFY_LIST_D_TAG)
        .since(since)
}

fn live_subscription_since() -> Timestamp {
    Timestamp::now() - LIVE_EVENT_LOOKBACK
}

fn is_owned_subscription(subscription_id: &SubscriptionId) -> bool {
    matches!(
        subscription_id.as_str(),
        NOTIFICATION_SUBSCRIPTION_ID | NOTIFY_LIST_SUBSCRIPTION_ID
    )
}

fn notification_event_kinds(configured_kinds: &[u64]) -> Vec<Kind> {
    let mut kinds = vec![
        Kind::from(KIND_REGISTRATION),
        Kind::from(KIND_DEREGISTRATION),
        Kind::from(KIND_PREFERENCES_UPDATE),
        // A vanish is a relay-addressed control event, not a notification
        // trigger; the handler routes it by kind alone.
        Kind::from(KIND_ACCOUNT_DELETE),
        Kind::from(KIND_MUTE_LIST),
    ];

    for configured_kind in configured_kinds {
        match u16::try_from(*configured_kind) {
            Ok(kind) => {
                let kind = Kind::from(kind);
                if !kinds.contains(&kind) {
                    kinds.push(kind);
                }
            }
            Err(_) => {
                warn!(
                    kind = configured_kind,
                    "Skipping notification event kind outside Nostr u16 range"
                );
            }
        }
    }

    kinds
}

pub struct NostrListener {
    state: Arc<AppState>,
}

impl NostrListener {
    pub fn new(state: Arc<AppState>) -> Self {
        Self { state }
    }

    pub async fn run(
        &self,
        event_tx: Sender<(Box<Event>, EventContext)>,
        token: CancellationToken,
    ) -> Result<()> {
        self.state.fcm_client.contact_readiness().invalidate();
        info!("Starting diVine Nostr listener...");

        let service_keys = self.state.service_keys.clone().ok_or_else(|| {
            ServiceError::Internal("Nostr service keys not configured".to_string())
        })?;
        let service_pubkey = service_keys.public_key();

        // Ensure the client is connected
        if !self.is_connected().await {
            self.ensure_connected().await?;
        }

        // Process historical control events first
        self.process_historical_events(&event_tx, &service_pubkey, &token)
            .await?;

        // The relay can start answering the first REQ before the second
        // subscription is queued. Receive from the pool before either REQ
        // so the initial batch, including mute-list updates, is not lost.
        let notifications = self.state.nostr_client.notifications();
        if !self
            .subscribe_to_live_events(&token, live_subscription_since())
            .await?
        {
            return Ok(());
        }

        // Main event loop
        self.process_live_events(notifications, event_tx, service_pubkey, token)
            .await?;

        info!("Nostr listener shutting down.");
        Ok(())
    }

    async fn is_connected(&self) -> bool {
        self.state
            .nostr_client
            .relay(self.state.settings.nostr.relay_url.as_str())
            .await
            .is_ok_and(|relay| relay.is_connected())
    }

    async fn ensure_connected(&self) -> Result<()> {
        warn!("Nostr client not connected. Attempting to connect...");
        let relay_url = &self.state.settings.nostr.relay_url;

        if relay_url.is_empty() {
            return Err(ServiceError::Internal(
                "Nostr relay URL missing in settings".to_string(),
            ));
        }

        self.state
            .nostr_client
            .add_relay(relay_url.as_str())
            .await?;

        // `connect` only spawns a background connection task per relay; it does
        // not wait for the handshake. Checking `is_connected` straight after
        // races the connection and reports failure on a perfectly healthy relay
        // — which, now that a listener exit takes the process down, would be a
        // startup crash loop. Wait for the connection before judging it.
        //
        // Deliberately not `try_connect`: that skips the background task, so a
        // relay that drops later would never reconnect. The production logs are
        // full of routine reconnects, so that task must exist.
        self.state.nostr_client.connect().await;
        self.state
            .nostr_client
            .wait_for_connection(RELAY_CONNECT_TIMEOUT)
            .await;

        if !self.is_connected().await {
            return Err(ServiceError::Internal(format!(
                "Failed to connect to Nostr relay within {:?}",
                RELAY_CONNECT_TIMEOUT
            )));
        }

        info!("Successfully connected to Nostr relay");
        Ok(())
    }

    async fn process_historical_events(
        &self,
        event_tx: &Sender<(Box<Event>, EventContext)>,
        service_pubkey: &PublicKey,
        token: &CancellationToken,
    ) -> Result<()> {
        let process_window_duration = Duration::from_secs(
            self.state.settings.service.process_window_days as u64 * 24 * 60 * 60,
        );
        let since_timestamp = Timestamp::now() - process_window_duration;

        // Ordinary preference ingestion stays independent of contact readiness.
        // The additional acknowledged all-time replay closes long control gaps.
        let control_kinds = vec![
            Kind::from(KIND_REGISTRATION),
            Kind::from(KIND_DEREGISTRATION),
            Kind::from(KIND_PREFERENCES_UPDATE),
        ];

        let filter = Filter::new().kinds(control_kinds).since(since_timestamp);

        info!(since = %since_timestamp, "Querying historical control events...");

        tokio::select! {
            biased;
            _ = token.cancelled() => {
                info!("Cancelled before historical event query");
                return Ok(());
            }
            fetch_result = self.state.nostr_client.fetch_events(filter, Duration::from_secs(60)) => {
                match fetch_result {
                    Ok(historical_events) => {
                        info!(count = historical_events.len(), "Processing historical control events...");

                        for event in historical_events {
                            crate::metrics::event_received();

                            if event.pubkey == *service_pubkey {
                                continue;
                            }

                            tokio::select! {
                                biased;
                                _ = token.cancelled() => {
                                    info!("Cancelled during historical processing");
                                    return Ok(());
                                }
                                send_res = event_tx.send((Box::new(event), EventContext::Historical)) => {
                                    if let Err(e) = send_res {
                                        error!("Failed to send historical event: {}", e);
                                        return Err(ServiceError::Internal(
                                            "Event handler channel closed".to_string()
                                        ));
                                    }
                                }
                            }
                        }

                        info!("Finished processing historical control events");
                    }
                    Err(e) => {
                        error!("Failed to query historical control events: {}", e);
                        warn!("Proceeding without historical events");
                    }
                }
            }
        }

        // Mute lists replay before the vanish fetch for the reason given below
        // for notify lists, and before the live subscription so that no live
        // event is judged against a list that has not loaded yet.
        self.replay_lists(KIND_MUTE_LIST, event_tx, service_pubkey, token)
            .await?;

        // Notify lists replay before the vanish fetch. The vanish purge
        // removes bell state, and the notify-list replay re-derives it from
        // relay history — so the replay must land first and the purge last,
        // or a fresh-Redis startup would end with a deleted account's bells
        // rebuilt (the tombstone the notify-list script consults cannot
        // pre-exist a wiped Redis). Live delivery is unaffected either way:
        // it only reads the finished state.
        self.replay_lists(KIND_NOTIFY_LIST, event_tx, service_pubkey, token)
            .await?;

        self.fetch_account_deletions(event_tx, service_pubkey, token)
            .await
    }

    /// Fetch NIP-62 vanish requests over the account-deletion window and
    /// forward them as historical events.
    ///
    /// A vanish gets its own, longer window (`account_deletion_window_days`)
    /// than the other control kinds because it does not go stale: the account
    /// is gone whatever the event's age, the purge is idempotent, and an
    /// outage that outlasts the window is the only way a deletion can be
    /// permanently missed. The same fetch runs again after every
    /// live-subscription recovery (see [`SubscriptionRecovery`]), because a
    /// vanish published while the subscription was down — during a relay
    /// outage longer than [`LIVE_EVENT_LOOKBACK`] — would otherwise never be
    /// seen at all, and on the live loop's [`ACCOUNT_DELETION_REFETCH_INTERVAL`]
    /// timer, so a rate-denied vanish — left unclaimed by the gate — cannot
    /// outwait the window on an otherwise healthy connection.
    ///
    /// The fetch pages backward through the window with a bounded limit and
    /// an `until` cursor, mirroring [`NostrListener::replay_lists`]:
    /// a relay may answer a REQ with only its newest stored events, so one
    /// unbounded query could silently omit every older vanish — and the
    /// hourly refetch would keep repeating the same newest page, never
    /// reaching the deletion. The page size is also the memory and queue
    /// bound against a flood of kind-62 events.
    ///
    /// At startup this runs *after* the notify-list replay, so the purge lands
    /// after any bell state the replay rebuilds; see
    /// [`NostrListener::process_historical_events`].
    ///
    /// A failed fetch is logged and survived, matching the startup control
    /// replay: the next reconnect or restart fetches the same window again.
    async fn fetch_account_deletions(
        &self,
        event_tx: &Sender<(Box<Event>, EventContext)>,
        service_pubkey: &PublicKey,
        token: &CancellationToken,
    ) -> Result<()> {
        let deletion_window_duration = Duration::from_secs(
            self.state
                .settings
                .service
                .account_deletion_window_days
                .max(0) as u64
                * 24
                * 60
                * 60,
        );
        let since_timestamp = Timestamp::now() - deletion_window_duration;
        let limit = self.state.settings.service.account_deletion_history_limit;

        let mut until = None;
        let mut seen = HashSet::new();
        let mut total = 0usize;

        info!(since = %since_timestamp, limit, "Querying historical vanish requests...");

        for page in 0..ACCOUNT_DELETION_MAX_PAGES {
            let filter = Filter::new()
                .kind(Kind::from(KIND_ACCOUNT_DELETE))
                .since(since_timestamp)
                .limit(limit);
            let filter = match until {
                Some(until) => filter.until(until),
                None => filter,
            };

            let vanish_events = tokio::select! {
                biased;
                _ = token.cancelled() => {
                    info!("Cancelled before the historical vanish query");
                    return Ok(());
                }
                fetch_result = self.state.nostr_client.fetch_events(filter, Duration::from_secs(60)) => {
                    match fetch_result {
                        Ok(events) => events,
                        Err(e) => {
                            error!("Failed to query historical vanish requests: {}", e);
                            warn!("Proceeding without historical vanish requests");
                            return Ok(());
                        }
                    }
                }
            };

            let count = vanish_events.len();
            if count == 0 {
                break;
            }

            let mut oldest = None;
            let mut new_count = 0usize;
            for event in vanish_events {
                crate::metrics::event_received();

                oldest = match oldest {
                    Some(current) if current <= event.created_at => Some(current),
                    _ => Some(event.created_at),
                };

                if !seen.insert(event.id) {
                    continue;
                }
                new_count += 1;
                total += 1;

                if event.pubkey == *service_pubkey {
                    continue;
                }

                tokio::select! {
                    biased;
                    _ = token.cancelled() => {
                        info!("Cancelled during the historical vanish replay");
                        return Ok(());
                    }
                    send_res = event_tx.send((Box::new(event), EventContext::Historical)) => {
                        if let Err(e) = send_res {
                            error!("Failed to send historical vanish request: {}", e);
                            return Err(ServiceError::Internal(
                                "Event handler channel closed".to_string(),
                            ));
                        }
                    }
                }
            }

            // NIP-01's `until` is inclusive, so the cursor advances by
            // stepping below the boundary second when a page goes no further
            // back than that second — a relay that answers a REQ with fewer
            // events than the page size may still hold older vanishes, so a
            // short page is not an exit, and neither is a full page from one
            // second. The one case where the step loses events is a second
            // holding more events than the relay returned for it, so the walk
            // warns at every step, and the page size is the knob that reaches
            // them. A cursor that cannot move down at all — a relay ignoring
            // `until` — ends the walk: without that floor the paging would
            // spin forever.
            let previous_until = until;
            let oldest = oldest.expect("a non-empty page always has an oldest event");
            if finishes_second(previous_until, oldest, new_count) {
                warn!(
                    count,
                    limit,
                    second = oldest.as_secs(),
                    "Stepping the historical vanish cursor below this second; any event in it that the relay did not return is skipped"
                );
            }
            match next_page_cursor(previous_until, oldest, new_count, Some(since_timestamp)) {
                None if new_count == 0 && previous_until.is_some() => {
                    warn!(
                        count,
                        limit,
                        until = ?previous_until,
                        "Historical vanish pagination cannot advance; a relay may be ignoring the until cursor"
                    );
                    break;
                }
                None => break,
                Some(next) => until = Some(next),
            }

            if page + 1 == ACCOUNT_DELETION_MAX_PAGES {
                warn!(
                    pages = ACCOUNT_DELETION_MAX_PAGES,
                    count = total,
                    limit,
                    "Historical vanish fetch hit its page bound; the window may hold more"
                );
            }
        }

        info!(
            count = total,
            "Finished processing historical vanish requests"
        );

        Ok(())
    }

    /// Replay one kind of replaceable list, [`KIND_NOTIFY_LIST`] or
    /// [`KIND_MUTE_LIST`], from history.
    ///
    /// Mandatory, not an optimization: the lists live only in Redis, so
    /// without this a restart against a fresh Redis silently drops every bell
    /// and every mute until each user happens to republish their list.
    ///
    /// The walk pages backward with `until` and no `since` floor, so it is
    /// bounded by `max_pages` rather than by time: a relay that keeps
    /// answering with new older-timestamped lists must not keep the
    /// startup replay — or the `seen` set it grows — paging without end.
    ///
    /// Notify lists go through the event queue. Mute lists are stored here as
    /// they arrive.
    async fn replay_lists(
        &self,
        kind: u16,
        event_tx: &Sender<(Box<Event>, EventContext)>,
        service_pubkey: &PublicKey,
        token: &CancellationToken,
    ) -> Result<()> {
        let configured = self.state.settings.service.notify_list_history_limit;
        let (list, limit, max_pages) = if kind == KIND_MUTE_LIST {
            let limit = configured.min(MUTE_LIST_PAGE_SIZE);
            ("mute", limit, MUTE_LIST_MAX_PAGES)
        } else {
            ("notify", configured, NOTIFY_LIST_MAX_PAGES)
        };
        let mut until = None;
        let mut seen = HashSet::new();
        let mut total = 0usize;

        info!(list, limit, "Querying historical lists...");

        for page in 0..max_pages {
            let filter = if kind == KIND_MUTE_LIST {
                mute_list_history_filter(limit, until)
            } else {
                notify_list_history_filter(limit, until)
            };

            let lists = tokio::select! {
                biased;
                _ = token.cancelled() => {
                    info!(list, "Cancelled before a historical list query");
                    return Ok(());
                }
                fetch_result = self.state.nostr_client.fetch_events(filter, Duration::from_secs(60)) => {
                    match fetch_result {
                        Ok(lists) => lists,
                        Err(e) => {
                            error!(list, "Failed to query historical lists: {}", e);
                            warn!(list, "Proceeding with a partial historical list replay - existing bells or mutes may not apply until republished");
                            break;
                        }
                    }
                }
            };

            let count = lists.len();
            if count == 0 {
                break;
            }
            info!(list, count, total, until = ?until, "Processing historical list page...");

            let mut oldest = None;
            let mut new_count = 0usize;
            for event in lists {
                crate::metrics::event_received();

                oldest = match oldest {
                    Some(current) if current <= event.created_at => Some(current),
                    _ => Some(event.created_at),
                };

                if !seen.insert(event.id) {
                    continue;
                }
                new_count += 1;
                total += 1;

                if event.pubkey == *service_pubkey {
                    continue;
                }

                // Judged by the event itself, like the queue's handler does:
                // the kind asked for says nothing about what a relay sent.
                if event.kind.as_u16() == KIND_MUTE_LIST {
                    let stored = tokio::select! {
                        biased;
                        _ = token.cancelled() => {
                            info!(list, "Cancelled during historical list processing");
                            return Ok(());
                        }
                        stored = mute_list::apply(&self.state.redis_pool, &event) => stored,
                    };
                    // One list that cannot be stored must not cost everyone
                    // else theirs.
                    if let Err(e) = stored {
                        error!(event_id = %event.id, error = %e, "Failed to store a historical mute list");
                    }
                    crate::metrics::event_processed();
                    continue;
                }

                tokio::select! {
                    biased;
                    _ = token.cancelled() => {
                        info!(list, "Cancelled during historical list processing");
                        return Ok(());
                    }
                    send_res = event_tx.send((Box::new(event), EventContext::Historical)) => {
                        if let Err(e) = send_res {
                            error!(list, "Failed to send historical list: {}", e);
                            return Err(ServiceError::Internal(
                                "Event handler channel closed".to_string()
                            ));
                        }
                    }
                }
            }

            // NIP-01's `until` is inclusive, so the cursor advances by
            // stepping below the boundary second when a page goes no further
            // back than that second — a relay that answers a REQ with fewer
            // events than the page size may still hold older lists, so a
            // short page is not an exit, and neither is a full page from one
            // second. The one case where the step loses events is a second
            // holding more events than the relay returned for it, so the walk
            // warns at every step; a cursor that cannot move down at all — a
            // relay ignoring `until` — ends the walk: without that floor the
            // paging would spin forever. The page bound above is the outer
            // backstop for the case the floor itself misses: a relay that
            // keeps answering a moving cursor with fresh older-timestamped
            // lists.
            let previous_until = until;
            let oldest = oldest.expect("a non-empty page always has an oldest event");
            if finishes_second(previous_until, oldest, new_count) {
                warn!(
                    list,
                    count,
                    limit,
                    second = oldest.as_secs(),
                    "Stepping the historical list cursor below this second; any list in it that the relay did not return is skipped"
                );
            }
            match next_page_cursor(previous_until, oldest, new_count, None) {
                None if new_count == 0 && previous_until.is_some() => {
                    warn!(
                        list,
                        count,
                        limit,
                        until = ?previous_until,
                        "Historical list pagination cannot advance; a relay may be ignoring the until cursor"
                    );
                    break;
                }
                None => break,
                Some(next) => until = Some(next),
            }

            if page + 1 == max_pages {
                warn!(
                    list,
                    pages = max_pages,
                    count = total,
                    limit,
                    "Historical list replay hit its page bound; older lists wait for the next restart"
                );
            }
        }

        info!(list, count = total, "Finished processing historical lists");

        Ok(())
    }

    async fn subscribe_to_live_events(
        &self,
        token: &CancellationToken,
        since: Timestamp,
    ) -> Result<bool> {
        let all_kinds = notification_event_kinds(&self.state.settings.notification.event_kinds);
        let main_relay_url = RelayUrl::parse(&self.state.settings.nostr.relay_url)?;

        let filter = Filter::new().kinds(all_kinds.clone()).since(since);

        info!(
            "Subscribing to event kinds: {:?}",
            all_kinds.iter().map(|k| k.as_u16()).collect::<Vec<_>>()
        );

        tokio::select! {
            biased;
            _ = token.cancelled() => {
                info!("Cancelled before live subscription");
                return Ok(false);
            }
            sub_result = self.state.nostr_client.subscribe_with_id(
                SubscriptionId::new(NOTIFICATION_SUBSCRIPTION_ID),
                filter,
                None,
            ) => {
                match sub_result {
                    Ok(output) if output.success.contains(&main_relay_url) => {
                        info!("Queued notification subscription for the main relay");
                    }
                    Ok(output) => {
                        error!(failed = ?output.failed, "Failed to enqueue notification subscription for the main relay");
                        return Err(ServiceError::Internal(
                            "Notification subscription was not queued for the main relay".to_string(),
                        ));
                    }
                    Err(e) => {
                        error!("Failed to subscribe to notification kinds: {}", e);
                        return Err(e.into());
                    }
                }
            }
        }

        // Notify lists need their own subscription: `subscribe` takes one filter
        // per call, and the `#d` narrowing cannot be merged into the kinds
        // filter above without wrongly constraining every other kind.
        let notify_filter = notify_list_live_filter(since);

        info!(
            "Subscribing to notify lists (kind {KIND_NOTIFY_LIST}, d={})",
            crate::event_handler::NOTIFY_LIST_D_TAG
        );

        tokio::select! {
            biased;
            _ = token.cancelled() => {
                info!("Cancelled before notify-list subscription");
                return Ok(false);
            }
            sub_result = self.state.nostr_client.subscribe_with_id(
                SubscriptionId::new(NOTIFY_LIST_SUBSCRIPTION_ID),
                notify_filter,
                None,
            ) => {
                match sub_result {
                    Ok(output) if output.success.contains(&main_relay_url) => {
                        info!("Queued notify-list subscription for the main relay");
                    }
                    Ok(output) => {
                        error!(failed = ?output.failed, "Failed to enqueue notify-list subscription for the main relay");
                        return Err(ServiceError::Internal(
                            "Notify-list subscription was not queued for the main relay".to_string(),
                        ));
                    }
                    Err(e) => {
                        error!("Failed to subscribe to notify lists: {}", e);
                        return Err(e.into());
                    }
                }
            }
        }

        Ok(true)
    }

    async fn process_live_events(
        &self,
        notifications: broadcast::Receiver<RelayPoolNotification>,
        event_tx: Sender<(Box<Event>, EventContext)>,
        service_pubkey: PublicKey,
        token: CancellationToken,
    ) -> Result<()> {
        info!("Processing live events...");

        let replay_cancel = token.child_token();
        let replay_token = replay_cancel.clone();
        let state = self.state.clone();
        let replay_tx = event_tx.clone();
        // The replay only opens contact delivery, and the switch is fixed for
        // the life of the process, so it would be load without purpose while
        // contact alerts are off. Readiness then simply stays closed.
        let replay_enabled = self.state.settings.dm.contact_enabled;
        let replay = replay_enabled.then(|| {
            tokio::spawn(async move {
                loop {
                    let outcome = AssertUnwindSafe(crate::preference_replay::run(
                        state.clone(),
                        replay_tx.clone(),
                        replay_token.clone(),
                    ))
                    .catch_unwind()
                    .await;
                    state.fcm_client.contact_readiness().invalidate();
                    if replay_token.is_cancelled() {
                        return;
                    }
                    error!(
                        panicked = outcome.is_err(),
                        "Contact preference replay worker ended; retrying"
                    );
                    tokio::select! {
                        biased;
                        _ = replay_token.cancelled() => return,
                        _ = tokio::time::sleep(Duration::from_secs(30)) => {}
                    }
                }
            })
        });
        // Started with live delivery, so a choice arriving meanwhile is applied
        // through the usual path, and the repair's guarded write leaves it.
        let repair = tokio::spawn(crate::delivery_mode_repair::run(
            self.state.clone(),
            replay_cancel.clone(),
        ));
        let result = run_live_loop(
            notifications,
            event_tx,
            service_pubkey,
            token,
            Duration::from_secs(self.state.settings.nostr.event_silence_timeout_secs),
            self,
        )
        .await;
        replay_cancel.cancel();
        let _ = repair.await;
        if let Some(replay) = replay {
            let _ = replay.await;
        }
        result
    }
}

#[async_trait]
trait SubscriptionRecovery: Send + Sync {
    #[allow(
        clippy::double_must_use,
        reason = "async_trait adds must_use to the generated future-returning method"
    )]
    async fn resubscribe(&self, since: Timestamp, token: &CancellationToken) -> Result<bool>;

    /// Re-fetch the vanish window after a recovery.
    ///
    /// A reconnect is the only replay a vanish published during a relay
    /// outage will ever get: the live lookback is one hour, and an outage
    /// that outlasts it swallows the deletion signal unless the longer
    /// account-deletion window is fetched again here. The default keeps a
    /// test double a one-liner; the listener's implementation is
    /// [`NostrListener::fetch_account_deletions`], run off the caller's
    /// loop so a flood of kind-62 events inside the fetch cannot stall the
    /// delivery of live notifications — the production implementation
    /// spawns and returns immediately.
    async fn refetch_account_deletions(
        &self,
        _event_tx: &Sender<(Box<Event>, EventContext)>,
        _token: &CancellationToken,
    ) -> Result<()> {
        Ok(())
    }
}

#[async_trait]
impl SubscriptionRecovery for NostrListener {
    async fn resubscribe(&self, since: Timestamp, token: &CancellationToken) -> Result<bool> {
        self.state.fcm_client.contact_readiness().invalidate();
        self.subscribe_to_live_events(token, since).await
    }

    async fn refetch_account_deletions(
        &self,
        event_tx: &Sender<(Box<Event>, EventContext)>,
        token: &CancellationToken,
    ) -> Result<()> {
        // The listener cannot run without service keys; if they are somehow
        // missing here there is nothing to filter against and the next
        // restart's startup fetch covers the window.
        let Some(service_keys) = self.state.service_keys.clone() else {
            return Ok(());
        };
        // The hourly refetch must not page and enqueue in-line on the live
        // loop, or a flood of kind-62 events inside the fetch stalls live
        // notification delivery for as long as it takes to drain the
        // window. The fetch runs in its own task on cloned, `Send`-safe
        // state — everything `fetch_account_deletions` reads lives behind
        // the shared `Arc<AppState>` — and this method returns immediately.
        // The task is bounded by the fetch's page cap, and the gate makes
        // repeated deliveries idempotent, so a task that outlives the next
        // timer tick only duplicates work the gate collapses.
        let state = self.state.clone();
        let event_tx = event_tx.clone();
        let token = token.clone();
        tokio::spawn(async move {
            let listener = NostrListener::new(state);
            if let Err(e) = listener
                .fetch_account_deletions(&event_tx, &service_keys.public_key(), &token)
                .await
            {
                error!("Hourly account-deletion refetch failed: {}", e);
            }
        });
        Ok(())
    }
}

#[derive(Debug)]
struct ClosedRecovery {
    trigger_id: SubscriptionId,
    started_at: Instant,
    sibling_closed: bool,
    flow_resumed: bool,
}

impl ClosedRecovery {
    fn healthy_grace_elapsed(&self) -> bool {
        self.flow_resumed && self.started_at.elapsed() >= CLOSED_RECOVERY_GRACE
    }
}

/// Preferences must survive SDK seen-ID suppression when an event first arrives
/// on a replay subscription. Use only verified raw copies from ordinary owned
/// subscriptions, and consume their Pool Event duplicates exactly once.
fn ordinary_notification(notification: RelayPoolNotification) -> Option<RelayPoolNotification> {
    match notification {
        RelayPoolNotification::Event { ref event, .. }
            if event.kind.as_u16() == KIND_PREFERENCES_UPDATE =>
        {
            None
        }
        RelayPoolNotification::Message {
            relay_url,
            message:
                RelayMessage::Event {
                    subscription_id,
                    event,
                },
        } if event.kind.as_u16() == KIND_PREFERENCES_UPDATE => {
            if !is_owned_subscription(subscription_id.as_ref()) || event.verify().is_err() {
                return None;
            }
            Some(RelayPoolNotification::Event {
                relay_url,
                subscription_id: subscription_id.into_owned(),
                event: Box::new(event.into_owned()),
            })
        }
        notification => Some(notification),
    }
}

/// Forward live relay notifications to the event handler until cancelled or
/// until no further notification can arrive.
///
/// Split out of [`NostrListener::process_live_events`] so the loop can be
/// driven directly in tests. Everything below depends only on the broadcast
/// receiver, not on a connected relay pool, so a plain `broadcast::channel`
/// exercises the same code the service runs.
async fn run_live_loop(
    mut notifications: broadcast::Receiver<RelayPoolNotification>,
    event_tx: Sender<(Box<Event>, EventContext)>,
    service_pubkey: PublicKey,
    token: CancellationToken,
    silence_timeout: Duration,
    recovery: &dyn SubscriptionRecovery,
) -> Result<()> {
    let mut recovery_attempted = false;
    let mut closed_recovery: Option<ClosedRecovery> = None;
    let mut closed_recovery_attempts = VecDeque::new();
    let mut silence_deadline = Instant::now() + silence_timeout;
    // A stable connection is the case the reconnect refetch does not cover:
    // the deadline keeps a rate-denied vanish — left unclaimed by design —
    // from waiting out the fetch window.
    let mut vanish_refetch_deadline = Instant::now() + ACCOUNT_DELETION_REFETCH_INTERVAL;

    loop {
        tokio::select! {
            biased;
            _ = token.cancelled() => {
                info!("Cancellation received, shutting down");
                break;
            }

            _ = tokio::time::sleep_until(silence_deadline) => {
                if recovery_attempted {
                    return Err(ServiceError::Internal(format!(
                        "Nostr event flow did not resume within {:?} after resubscribing",
                        silence_timeout
                    )));
                }

                warn!(?silence_timeout, "Nostr event flow is silent; resubscribing to the main relay");
                if !recovery
                    .resubscribe(live_subscription_since(), &token)
                    .await?
                {
                    break;
                }
                recovery
                    .refetch_account_deletions(&event_tx, &token)
                    .await?;
                recovery_attempted = true;
                silence_deadline = Instant::now() + silence_timeout;
                vanish_refetch_deadline = Instant::now() + ACCOUNT_DELETION_REFETCH_INTERVAL;
            }

            _ = tokio::time::sleep_until(vanish_refetch_deadline) => {
                // While the connection is healthy this is the only replay a
                // rate-denied or mid-flight-missed vanish ever gets. The
                // refetch must not page and enqueue in-line on the live
                // loop — a flood of kind-62 events inside the fetch would
                // stall live notification delivery — so the production
                // implementation spawns it and returns immediately.
                info!("Re-fetching the account-deletion window on the hourly timer");
                recovery
                    .refetch_account_deletions(&event_tx, &token)
                    .await?;
                vanish_refetch_deadline = Instant::now() + ACCOUNT_DELETION_REFETCH_INTERVAL;
            }

            res = notifications.recv() => {
                match res {
                    Ok(notification) => {
                        let Some(notification) = ordinary_notification(notification) else { continue; };
                        match notification {
                            RelayPoolNotification::Event { subscription_id, event, .. } => {
                                // History and durable-contact subscriptions share
                                // this pool but cannot prove ordinary live health.
                                if !is_owned_subscription(&subscription_id) { continue; }
                                crate::metrics::event_received();

                                if event.pubkey == service_pubkey {
                                    debug!("Skipping event from service account");
                                    continue;
                                }

                                let event_id = event.id;
                                let event_kind = event.kind;

                                debug!(event_id = %event_id, kind = %event_kind, "Received live event");

                                tokio::select! {
                                    biased;
                                    _ = token.cancelled() => {
                                        info!("Cancelled while sending event");
                                        break;
                                    }
                                    send_res = event_tx.send((event, EventContext::Live)) => {
                                        if let Err(e) = send_res {
                                            error!("Failed to send live event: {}", e);
                                            break;
                                        }

                                        recovery_attempted = false;
                                        silence_deadline = Instant::now() + silence_timeout;
                                        if let Some(state) = closed_recovery.as_mut() {
                                            state.flow_resumed = true;
                                        }
                                    }
                                }
                            }
                            RelayPoolNotification::Message { relay_url, message } => {
                                if let RelayMessage::Closed { subscription_id, message: reason } = &message {
                                    if is_owned_subscription(subscription_id.as_ref()) {
                                        if closed_recovery
                                            .as_ref()
                                            .is_some_and(ClosedRecovery::healthy_grace_elapsed)
                                        {
                                            closed_recovery = None;
                                        }

                                        if let Some(state) = closed_recovery.as_mut() {
                                            let is_stale_sibling = state.started_at.elapsed()
                                                < CLOSED_RECOVERY_GRACE
                                                && subscription_id.as_ref() != &state.trigger_id
                                                && !state.sibling_closed;
                                            if is_stale_sibling {
                                                state.sibling_closed = true;
                                                info!(%relay_url, subscription_id = %subscription_id, "Ignoring sibling closure queued before subscription recovery");
                                                continue;
                                            }

                                            return Err(ServiceError::Internal(format!(
                                                "Relay closed recovered subscription {subscription_id}"
                                            )));
                                        }

                                        if recovery_attempted {
                                            return Err(ServiceError::Internal(format!(
                                                "Relay closed subscription {subscription_id} during event-flow recovery"
                                            )));
                                        }

                                        let now = Instant::now();
                                        closed_recovery_attempts.retain(|started_at| {
                                            now.duration_since(*started_at) < silence_timeout
                                        });
                                        if closed_recovery_attempts.len()
                                            >= MAX_CLOSED_RECOVERIES_PER_WINDOW
                                        {
                                            return Err(ServiceError::Internal(format!(
                                                "Relay repeatedly closed live subscriptions: {} recoveries within {:?}",
                                                closed_recovery_attempts.len(),
                                                silence_timeout
                                            )));
                                        }

                                        warn!(%relay_url, subscription_id = %subscription_id, ?message, "Relay closed a live subscription; resubscribing");
                                        if MachineReadablePrefix::parse(reason)
                                            == Some(MachineReadablePrefix::RateLimited)
                                        {
                                            warn!(?RATE_LIMIT_RECOVERY_BACKOFF, "Relay rate-limited a live subscription; backing off before recovery");
                                            tokio::select! {
                                                biased;
                                                _ = token.cancelled() => break,
                                                _ = tokio::time::sleep(RATE_LIMIT_RECOVERY_BACKOFF) => {}
                                            }
                                        }

                                        if !recovery
                                            .resubscribe(live_subscription_since(), &token)
                                            .await?
                                        {
                                            break;
                                        }
                                        recovery
                                            .refetch_account_deletions(&event_tx, &token)
                                            .await?;
                                        closed_recovery_attempts.push_back(now);
                                        recovery_attempted = true;
                                        closed_recovery = Some(ClosedRecovery {
                                            trigger_id: subscription_id.as_ref().clone(),
                                            started_at: Instant::now(),
                                            sibling_closed: false,
                                            flow_resumed: false,
                                        });
                                        silence_deadline = Instant::now() + silence_timeout;
                                        vanish_refetch_deadline =
                                            Instant::now() + ACCOUNT_DELETION_REFETCH_INTERVAL;
                                        continue;
                                    }
                                }

                                match message {
                                    RelayMessage::Closed { .. } | RelayMessage::Notice(_) => {
                                        info!(%relay_url, ?message, "Received relay message");
                                    }
                                    // Never print who is on a mute list.
                                    RelayMessage::Event { event, .. }
                                        if event.kind.as_u16() == KIND_MUTE_LIST => {}
                                    _ => {
                                        debug!(%relay_url, ?message, "Received relay message");
                                    }
                                }
                            }
                            RelayPoolNotification::Shutdown => {
                                info!("Received shutdown notification");
                                break;
                            }
                        }
                    }
                    // `Lagged` means this subscriber fell behind a bounded
                    // broadcast channel and some notifications were dropped;
                    // the next `recv()` returns the oldest message still
                    // retained, so the listener must keep going. Treating it
                    // as fatal is what turned a moment of back-pressure into a
                    // permanent, silent outage: the loop ended, nothing
                    // restarted it, and `/health` stayed green.
                    Err(RecvError::Lagged(dropped)) => {
                        warn!(
                            dropped,
                            "Relay notification receiver lagged - dropped events, continuing"
                        );
                        continue;
                    }
                    // Every sender is gone; no further notification can arrive.
                    Err(RecvError::Closed) => {
                        error!("Relay notification channel closed - stopping live listener");
                        break;
                    }
                }
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::health::{CriticalTask, OnReturn, TaskHealth, TaskTracker};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;
    use tokio::sync::mpsc;
    use tokio::time::{advance, timeout};

    /// A test's patience for the loop making progress. Generous enough not to
    /// flake on a loaded CI box, short enough to fail instead of hanging.
    const PATIENCE: Duration = Duration::from_secs(5);

    #[derive(Default)]
    struct MockRecovery {
        calls: AtomicUsize,
        since: Mutex<Vec<Timestamp>>,
        refetches: AtomicUsize,
    }

    #[async_trait]
    impl SubscriptionRecovery for MockRecovery {
        async fn resubscribe(&self, since: Timestamp, _token: &CancellationToken) -> Result<bool> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.since.lock().expect("since lock").push(since);
            Ok(true)
        }

        async fn refetch_account_deletions(
            &self,
            _event_tx: &Sender<(Box<Event>, EventContext)>,
            _token: &CancellationToken,
        ) -> Result<()> {
            self.refetches.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    fn live_event(keys: &Keys, content: &str) -> RelayPoolNotification {
        RelayPoolNotification::Event {
            relay_url: RelayUrl::parse("wss://relay.example").expect("valid relay url"),
            subscription_id: SubscriptionId::new(NOTIFICATION_SUBSCRIPTION_ID),
            event: Box::new(
                EventBuilder::new(Kind::TextNote, content)
                    .sign_with_keys(keys)
                    .expect("sign test event"),
            ),
        }
    }

    fn relay_message(message: RelayMessage<'static>) -> RelayPoolNotification {
        RelayPoolNotification::Message {
            relay_url: RelayUrl::parse("wss://relay.example").expect("valid relay url"),
            message,
        }
    }

    /// Regression: a lagged receive must not end the live loop.
    ///
    /// Overflows the notification channel so the loop's very first `recv()`
    /// returns `Lagged`, then asserts the notifications still retained behind
    /// it are forwarded anyway. Before the fix the loop broke on that first
    /// error and nothing restarted it, so every later push was lost while
    /// `/health` kept returning 200.
    #[tokio::test]
    async fn a_lagged_receive_does_not_end_the_live_loop() {
        let (notify_tx, notify_rx) = broadcast::channel(2);
        let (event_tx, mut event_rx) = mpsc::channel(8);
        let keys = Keys::generate();

        // Four notifications into a two-slot channel with nobody reading yet:
        // the two oldest are evicted, so the receiver is now lagged by two.
        for content in ["dropped-1", "dropped-2", "retained-1", "retained-2"] {
            notify_tx.send(live_event(&keys, content)).expect("send");
        }

        let loop_handle = tokio::spawn(async move {
            let recovery = MockRecovery::default();
            run_live_loop(
                notify_rx,
                event_tx,
                Keys::generate().public_key(),
                CancellationToken::new(),
                Duration::from_secs(60),
                &recovery,
            )
            .await
        });

        let first = timeout(PATIENCE, event_rx.recv())
            .await
            .expect("loop stalled after the lag")
            .expect("loop stopped on the lag instead of continuing");
        let second = timeout(PATIENCE, event_rx.recv())
            .await
            .expect("loop stalled after the first event")
            .expect("loop stopped after one event");

        assert_eq!(first.0.content, "retained-1");
        assert_eq!(second.0.content, "retained-2");

        // Dropping the last sender closes the channel, which *is* fatal - the
        // loop must then finish rather than spin on the error forever.
        drop(notify_tx);
        timeout(PATIENCE, loop_handle)
            .await
            .expect("loop did not stop once the channel closed")
            .expect("live loop panicked")
            .expect("closed channel should stop cleanly");
    }

    /// The other half of the same decision: `Closed` really is terminal, so
    /// "keep going on any error" is not a valid way to fix the lag bug.
    #[tokio::test]
    async fn a_closed_channel_ends_the_live_loop() {
        let (notify_tx, notify_rx) = broadcast::channel::<RelayPoolNotification>(2);
        let (event_tx, _event_rx) = mpsc::channel(8);

        drop(notify_tx);

        timeout(
            PATIENCE,
            run_live_loop(
                notify_rx,
                event_tx,
                Keys::generate().public_key(),
                CancellationToken::new(),
                Duration::from_secs(60),
                &MockRecovery::default(),
            ),
        )
        .await
        .expect("loop spun on a closed channel instead of stopping")
        .expect("closed channel should stop cleanly");
    }

    /// Cancellation still wins over a pending receive.
    #[tokio::test]
    async fn cancellation_ends_the_live_loop() {
        let (_notify_tx, notify_rx) = broadcast::channel::<RelayPoolNotification>(2);
        let (event_tx, _event_rx) = mpsc::channel(8);
        let token = CancellationToken::new();
        token.cancel();

        timeout(
            PATIENCE,
            run_live_loop(
                notify_rx,
                event_tx,
                Keys::generate().public_key(),
                token,
                Duration::from_secs(60),
                &MockRecovery::default(),
            ),
        )
        .await
        .expect("loop ignored cancellation")
        .expect("cancellation should stop cleanly");
    }

    #[tokio::test(start_paused = true)]
    async fn silent_subscription_resubscribes_then_fails_listener_health() {
        let (_notify_tx, notify_rx) = broadcast::channel::<RelayPoolNotification>(2);
        let (event_tx, _event_rx) = mpsc::channel(8);
        let silence_timeout = Duration::from_secs(30);
        let recovery = Arc::new(MockRecovery::default());
        let health = Arc::new(TaskHealth::new());
        let token = CancellationToken::new();
        let mut tracker = TaskTracker::new(Arc::clone(&health), token.clone());

        let recovery_for_task = Arc::clone(&recovery);
        tracker.spawn(
            "nostr_listener",
            Some(CriticalTask::NostrListener),
            OnReturn::Fatal,
            async move {
                let _ = run_live_loop(
                    notify_rx,
                    event_tx,
                    Keys::generate().public_key(),
                    token,
                    silence_timeout,
                    recovery_for_task.as_ref(),
                )
                .await;
            },
        );

        tokio::task::yield_now().await;
        advance(silence_timeout).await;
        tokio::task::yield_now().await;

        assert_eq!(recovery.calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            recovery.refetches.load(Ordering::SeqCst),
            1,
            "a silence recovery must also re-fetch the vanish window: a deletion published during the outage has no other replay"
        );
        let since = recovery.since.lock().expect("since lock")[0];
        let lookback = Timestamp::now().as_secs() - since.as_secs();
        assert!(
            (LIVE_EVENT_LOOKBACK.as_secs() - 1..=LIVE_EVENT_LOOKBACK.as_secs() + 1)
                .contains(&lookback),
            "recovery must replay the one-hour window, got {lookback} seconds"
        );
        assert!(health.is_alive(CriticalTask::NostrListener));

        advance(silence_timeout).await;
        tracker.wait().await;

        assert!(!health.is_alive(CriticalTask::NostrListener));
        assert!(health.had_unexpected_exit());
    }

    /// Resumed event flow must rearm the watchdog after a silence recovery.
    ///
    /// This is what keeps an ordinary quiet spell from compounding into a
    /// restart. The first silent window resubscribes and arms
    /// `recovery_attempted`; once events reach the handler again that flag has
    /// to clear, so the *next* silent window resubscribes as well instead of
    /// taking the failure branch. The test above only covers the opposite
    /// direction, where flow never resumes and the listener is meant to die.
    #[tokio::test]
    async fn cached_preference_raw_copy_applies_during_history_and_failed_generation() {
        let (owner, service) = (Keys::generate(), Keys::generate());
        let url = std::env::var("REDIS_URL").unwrap_or_else(|_| "redis://localhost:6379".into());
        let pool = crate::redis_store::create_pool(&url, 5).await.unwrap();
        let mut settings = crate::config::Settings::new().unwrap();
        settings.dm.contact_enabled = false;
        let state = Arc::new(AppState {
            settings,
            redis_pool: pool.clone(),
            fcm_client: Arc::new(crate::fcm_sender::FcmClient::new_with_impl(Box::new(
                crate::fcm_sender::MockFcmSender::new(),
            ))),
            service_keys: Some(service.clone()),
            crypto_service: Some(crate::crypto::CryptoService::new(service.clone())),
            nostr_client: Arc::new(Client::default()),
            profile_client: Arc::new(Client::default()),
            mention_parser_service: None,
        });
        let (notify_tx, notify_rx) = broadcast::channel(16);
        let (event_tx, event_rx) = mpsc::channel(16);
        let cancel = CancellationToken::new();
        let handler = tokio::spawn(crate::event_handler::run(
            state.clone(),
            event_rx,
            cancel.clone(),
        ));
        let loop_cancel = cancel.clone();
        let listener = tokio::spawn(async move {
            run_live_loop(
                notify_rx,
                event_tx,
                service.public_key(),
                loop_cancel,
                Duration::from_secs(60),
                &MockRecovery::default(),
            )
            .await
        });
        let readiness = state.fcm_client.contact_readiness();
        let now = Timestamp::now().as_secs();
        for (offset, held_history) in [(0, true), (1, false)] {
            let epoch = readiness.invalidate();
            if held_history {
                assert!(readiness.begin_batch(epoch, 1));
            }
            // A failed generation enters retry/backoff with readiness closed;
            // neither state can make ordinary consent depend on its replay.
            crate::preferences::set_user_preferences(
                &pool,
                &owner.public_key().to_hex(),
                &crate::preferences::UserPreferences {
                    kinds: vec![1059],
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            let content = nostr_sdk::nips::nip44::encrypt(
                owner.secret_key(),
                &state.service_keys.as_ref().unwrap().public_key(),
                r#"{"kinds":[]}"#,
                nostr_sdk::nips::nip44::Version::V2,
            )
            .unwrap();
            let event = EventBuilder::new(Kind::from(KIND_PREFERENCES_UPDATE), content)
                .tag(Tag::public_key(
                    state.service_keys.as_ref().unwrap().public_key(),
                ))
                .custom_created_at(Timestamp::from(now + offset))
                .sign_with_keys(&owner)
                .unwrap();
            // The SDK emits its single first-seen Pool Event on the durable ID,
            // then only a raw Message for the same ID on the ordinary stream.
            notify_tx
                .send(RelayPoolNotification::Event {
                    relay_url: RelayUrl::parse("wss://relay.example").unwrap(),
                    subscription_id: SubscriptionId::new("divine-durable-preferences"),
                    event: Box::new(event.clone()),
                })
                .unwrap();
            notify_tx
                .send(relay_message(RelayMessage::Event {
                    subscription_id: std::borrow::Cow::Owned(SubscriptionId::new(
                        NOTIFICATION_SUBSCRIPTION_ID,
                    )),
                    event: std::borrow::Cow::Owned(event),
                }))
                .unwrap();
            timeout(PATIENCE, async {
                loop {
                    let preferences = crate::preferences::get_user_preferences(
                        &pool,
                        &owner.public_key().to_hex(),
                        &state.settings.notification.default_preferences,
                    )
                    .await
                    .unwrap();
                    if preferences.kinds.is_empty() {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("cached ordinary raw preference never reached the real handler");
            assert!(!readiness.is_ready());
            if held_history {
                assert!(
                    !readiness.complete(epoch),
                    "ordinary ingest must not acknowledge the held replay batch"
                );
            }
        }
        cancel.cancel();
        listener.await.unwrap().unwrap();
        handler.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn raw_preferences_verify_id_and_signature_without_pool_duplicates() {
        let (notify_tx, notify_rx) = broadcast::channel(16);
        let (event_tx, mut event_rx) = mpsc::channel(16);
        let worker = tokio::spawn(async move {
            run_live_loop(
                notify_rx,
                event_tx,
                Keys::generate().public_key(),
                CancellationToken::new(),
                Duration::from_secs(60),
                &MockRecovery::default(),
            )
            .await
        });
        let signed = EventBuilder::new(Kind::from(KIND_PREFERENCES_UPDATE), "synthetic")
            .sign_with_keys(&Keys::generate())
            .unwrap();
        let mut bad_id = signed.clone();
        bad_id.content.push('x');
        let mut bad_signature = signed.clone();
        bad_signature.sig =
            EventBuilder::new(Kind::from(KIND_PREFERENCES_UPDATE), "other synthetic")
                .sign_with_keys(&Keys::generate())
                .unwrap()
                .sig;
        for event in [bad_id, bad_signature] {
            notify_tx
                .send(relay_message(RelayMessage::Event {
                    subscription_id: std::borrow::Cow::Owned(SubscriptionId::new(
                        NOTIFICATION_SUBSCRIPTION_ID,
                    )),
                    event: std::borrow::Cow::Owned(event),
                }))
                .unwrap();
        }
        notify_tx
            .send(RelayPoolNotification::Event {
                relay_url: RelayUrl::parse("wss://relay.example").unwrap(),
                subscription_id: SubscriptionId::new(NOTIFICATION_SUBSCRIPTION_ID),
                event: Box::new(signed.clone()),
            })
            .unwrap();
        notify_tx
            .send(relay_message(RelayMessage::Event {
                subscription_id: std::borrow::Cow::Owned(SubscriptionId::new(
                    NOTIFICATION_SUBSCRIPTION_ID,
                )),
                event: std::borrow::Cow::Owned(signed),
            }))
            .unwrap();
        let barrier = live_event(&Keys::generate(), "ordinary barrier after invalid frames");
        notify_tx.send(barrier).unwrap();
        assert_eq!(event_rx.recv().await.unwrap().0.content, "synthetic");
        assert_eq!(
            event_rx.recv().await.unwrap().0.content,
            "ordinary barrier after invalid frames"
        );
        drop(notify_tx);
        worker.await.unwrap().unwrap();
        assert!(event_rx.try_recv().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn replay_subscription_events_never_rearm_ordinary_watchdog_or_route() {
        let (notify_tx, notify_rx) = broadcast::channel(8);
        let (event_tx, mut event_rx) = mpsc::channel(8);
        let recovery = Arc::new(MockRecovery::default());
        let run_recovery = recovery.clone();
        let window = Duration::from_secs(30);
        let worker = tokio::spawn(async move {
            run_live_loop(
                notify_rx,
                event_tx,
                Keys::generate().public_key(),
                CancellationToken::new(),
                window,
                run_recovery.as_ref(),
            )
            .await
        });
        tokio::task::yield_now().await;
        advance(window).await;
        tokio::task::yield_now().await;
        assert_eq!(recovery.calls.load(Ordering::SeqCst), 1);
        for id in ["divine-durable-preferences", "synthetic-history-page"] {
            let mut notice =
                live_event(&Keys::generate(), "replay must not count as ordinary flow");
            if let RelayPoolNotification::Event {
                subscription_id, ..
            } = &mut notice
            {
                *subscription_id = SubscriptionId::new(id);
            }
            notify_tx.send(notice).unwrap();
            let event = EventBuilder::new(Kind::from(KIND_PREFERENCES_UPDATE), "synthetic replay")
                .sign_with_keys(&Keys::generate())
                .unwrap();
            notify_tx
                .send(relay_message(RelayMessage::Event {
                    subscription_id: std::borrow::Cow::Owned(SubscriptionId::new(id)),
                    event: std::borrow::Cow::Owned(event),
                }))
                .unwrap();
        }
        tokio::task::yield_now().await;
        advance(window).await;
        tokio::task::yield_now().await;
        let result = timeout(PATIENCE, worker)
            .await
            .expect("ordinary watchdog was kept healthy by replay")
            .unwrap();
        assert!(result.is_err());
        assert_eq!(recovery.calls.load(Ordering::SeqCst), 1);
        assert!(event_rx.try_recv().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn resumed_flow_rearms_the_watchdog_after_a_silence_recovery() {
        let (notify_tx, notify_rx) = broadcast::channel(8);
        let (event_tx, mut event_rx) = mpsc::channel(8);
        let recovery = Arc::new(MockRecovery::default());
        let token = CancellationToken::new();
        let silence_timeout = Duration::from_secs(30);

        let recovery_for_task = Arc::clone(&recovery);
        let token_for_task = token.clone();
        let loop_handle = tokio::spawn(async move {
            run_live_loop(
                notify_rx,
                event_tx,
                Keys::generate().public_key(),
                token_for_task,
                silence_timeout,
                recovery_for_task.as_ref(),
            )
            .await
        });

        tokio::task::yield_now().await;
        advance(silence_timeout).await;
        tokio::task::yield_now().await;
        assert_eq!(
            recovery.calls.load(Ordering::SeqCst),
            1,
            "the first silent window must resubscribe"
        );

        notify_tx
            .send(live_event(&Keys::generate(), "flow resumed"))
            .expect("send live event");
        event_rx.recv().await.expect("forward the resumed event");

        advance(silence_timeout).await;
        tokio::task::yield_now().await;
        assert!(
            !loop_handle.is_finished(),
            "resumed flow must clear the recovery flag, not leave the listener one quiet window from exit"
        );
        assert_eq!(
            recovery.calls.load(Ordering::SeqCst),
            2,
            "a later silent window must resubscribe again rather than fail the listener"
        );

        token.cancel();
        loop_handle
            .await
            .expect("live loop panicked")
            .expect("cancellation should stop cleanly");
    }

    #[tokio::test(start_paused = true)]
    async fn our_closed_subscription_resubscribes_immediately() {
        let (notify_tx, notify_rx) = broadcast::channel(2);
        let (event_tx, _event_rx) = mpsc::channel(8);
        let recovery = Arc::new(MockRecovery::default());
        let token = CancellationToken::new();

        notify_tx
            .send(relay_message(RelayMessage::closed(
                SubscriptionId::new(NOTIFICATION_SUBSCRIPTION_ID),
                "error: closed by relay",
            )))
            .expect("send CLOSED");

        let recovery_for_task = Arc::clone(&recovery);
        let token_for_task = token.clone();
        let loop_handle = tokio::spawn(async move {
            run_live_loop(
                notify_rx,
                event_tx,
                Keys::generate().public_key(),
                token_for_task,
                Duration::from_secs(30),
                recovery_for_task.as_ref(),
            )
            .await
        });

        tokio::task::yield_now().await;
        assert_eq!(recovery.calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            recovery.refetches.load(Ordering::SeqCst),
            1,
            "a closed-subscription recovery must also re-fetch the vanish window"
        );

        token.cancel();
        loop_handle
            .await
            .expect("live loop panicked")
            .expect("cancellation should stop cleanly");
    }

    #[tokio::test(start_paused = true)]
    async fn unrelated_closed_subscription_does_not_resubscribe() {
        let (notify_tx, notify_rx) = broadcast::channel(2);
        let (event_tx, _event_rx) = mpsc::channel(8);
        let recovery = Arc::new(MockRecovery::default());
        let token = CancellationToken::new();

        notify_tx
            .send(relay_message(RelayMessage::closed(
                SubscriptionId::new("another-component"),
                "error: closed by relay",
            )))
            .expect("send CLOSED");

        let recovery_for_task = Arc::clone(&recovery);
        let token_for_task = token.clone();
        let loop_handle = tokio::spawn(async move {
            run_live_loop(
                notify_rx,
                event_tx,
                Keys::generate().public_key(),
                token_for_task,
                Duration::from_secs(30),
                recovery_for_task.as_ref(),
            )
            .await
        });

        tokio::task::yield_now().await;
        assert_eq!(recovery.calls.load(Ordering::SeqCst), 0);

        token.cancel();
        loop_handle
            .await
            .expect("live loop panicked")
            .expect("cancellation should stop cleanly");
    }

    /// A second closure of an already-recovered subscription must fail the
    /// listener rather than replay again.
    ///
    /// The closure reason deliberately carries no `rate-limited:` prefix. That
    /// prefix would add a real five-second `RATE_LIMIT_RECOVERY_BACKOFF` sleep
    /// to a test bounded by an equally long `PATIENCE`, leaving the assertion
    /// to race its own timeout. The backoff has its own test below.
    #[tokio::test]
    async fn a_second_owned_closed_message_fails_instead_of_replaying_again() {
        let (notify_tx, notify_rx) = broadcast::channel(4);
        let (event_tx, _event_rx) = mpsc::channel(8);
        let recovery = MockRecovery::default();

        notify_tx
            .send(relay_message(RelayMessage::closed(
                SubscriptionId::new(NOTIFICATION_SUBSCRIPTION_ID),
                "error: closed by relay",
            )))
            .expect("send first CLOSED");
        notify_tx
            .send(live_event(&Keys::generate(), "traffic between closures"))
            .expect("send event");
        notify_tx
            .send(relay_message(RelayMessage::closed(
                SubscriptionId::new(NOTIFICATION_SUBSCRIPTION_ID),
                "error: closed by relay",
            )))
            .expect("send second CLOSED");

        let error = timeout(
            PATIENCE,
            run_live_loop(
                notify_rx,
                event_tx,
                Keys::generate().public_key(),
                CancellationToken::new(),
                Duration::from_secs(60),
                &recovery,
            ),
        )
        .await
        .expect("live loop did not react to repeated CLOSED")
        .expect_err("a repeated owned CLOSED must fail the listener");

        assert!(error.to_string().contains(NOTIFICATION_SUBSCRIPTION_ID));
        assert_eq!(recovery.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn sibling_closures_trigger_one_recovery() {
        let (notify_tx, notify_rx) = broadcast::channel(4);
        let (event_tx, _event_rx) = mpsc::channel(8);
        let recovery = Arc::new(MockRecovery::default());
        let token = CancellationToken::new();

        for subscription_id in [NOTIFICATION_SUBSCRIPTION_ID, NOTIFY_LIST_SUBSCRIPTION_ID] {
            notify_tx
                .send(relay_message(RelayMessage::closed(
                    SubscriptionId::new(subscription_id),
                    "error: relay restart",
                )))
                .expect("send CLOSED");
        }

        let recovery_for_task = Arc::clone(&recovery);
        let token_for_task = token.clone();
        let loop_handle = tokio::spawn(async move {
            run_live_loop(
                notify_rx,
                event_tx,
                Keys::generate().public_key(),
                token_for_task,
                Duration::from_secs(60),
                recovery_for_task.as_ref(),
            )
            .await
        });

        tokio::task::yield_now().await;
        assert_eq!(recovery.calls.load(Ordering::SeqCst), 1);

        token.cancel();
        loop_handle
            .await
            .expect("live loop panicked")
            .expect("stale sibling closure must not fail recovery");
    }

    #[tokio::test(start_paused = true)]
    async fn healthy_flow_allows_a_later_closed_recovery() {
        let (notify_tx, notify_rx) = broadcast::channel(8);
        let (event_tx, mut event_rx) = mpsc::channel(8);
        let recovery = Arc::new(MockRecovery::default());
        let token = CancellationToken::new();

        let recovery_for_task = Arc::clone(&recovery);
        let token_for_task = token.clone();
        let loop_handle = tokio::spawn(async move {
            run_live_loop(
                notify_rx,
                event_tx,
                Keys::generate().public_key(),
                token_for_task,
                Duration::from_secs(60),
                recovery_for_task.as_ref(),
            )
            .await
        });

        notify_tx
            .send(relay_message(RelayMessage::closed(
                SubscriptionId::new(NOTIFICATION_SUBSCRIPTION_ID),
                "error: first closure",
            )))
            .expect("send first CLOSED");
        notify_tx
            .send(live_event(&Keys::generate(), "healthy traffic"))
            .expect("send live event");
        event_rx.recv().await.expect("forward healthy event");
        advance(CLOSED_RECOVERY_GRACE).await;
        notify_tx
            .send(relay_message(RelayMessage::closed(
                SubscriptionId::new(NOTIFICATION_SUBSCRIPTION_ID),
                "error: later closure",
            )))
            .expect("send later CLOSED");
        tokio::task::yield_now().await;

        assert_eq!(recovery.calls.load(Ordering::SeqCst), 2);

        token.cancel();
        loop_handle
            .await
            .expect("live loop panicked")
            .expect("healthy flow must reset closed recovery");
    }

    #[tokio::test(start_paused = true)]
    async fn repeated_closed_recoveries_fail_listener_health() {
        let (notify_tx, notify_rx) = broadcast::channel(16);
        let (event_tx, mut event_rx) = mpsc::channel(16);
        let recovery = Arc::new(MockRecovery::default());
        let silence_timeout = Duration::from_secs(60);

        let recovery_for_task = Arc::clone(&recovery);
        let loop_handle = tokio::spawn(async move {
            run_live_loop(
                notify_rx,
                event_tx,
                Keys::generate().public_key(),
                CancellationToken::new(),
                silence_timeout,
                recovery_for_task.as_ref(),
            )
            .await
        });

        for attempt in 0..MAX_CLOSED_RECOVERIES_PER_WINDOW {
            notify_tx
                .send(relay_message(RelayMessage::closed(
                    SubscriptionId::new(NOTIFICATION_SUBSCRIPTION_ID),
                    "rate-limited: slow down",
                )))
                .expect("send CLOSED");
            tokio::task::yield_now().await;
            advance(RATE_LIMIT_RECOVERY_BACKOFF).await;
            tokio::task::yield_now().await;
            assert_eq!(recovery.calls.load(Ordering::SeqCst), attempt + 1);

            notify_tx
                .send(live_event(&Keys::generate(), "trickle traffic"))
                .expect("send trickle event");
            event_rx.recv().await.expect("forward trickle event");
            advance(CLOSED_RECOVERY_GRACE).await;
        }

        notify_tx
            .send(relay_message(RelayMessage::closed(
                SubscriptionId::new(NOTIFICATION_SUBSCRIPTION_ID),
                "rate-limited: slow down",
            )))
            .expect("send one closure beyond the recovery budget");

        let error = loop_handle
            .await
            .expect("live loop panicked")
            .expect_err("repeated CLOSED recovery must fail listener health");
        assert!(error.to_string().contains("3 recoveries within 60s"));
        assert_eq!(
            recovery.calls.load(Ordering::SeqCst),
            MAX_CLOSED_RECOVERIES_PER_WINDOW,
            "the over-budget closure must fail before another replay"
        );
    }

    /// The budget only trips on closures bunched inside one window. Recoveries
    /// spaced further apart than the window are the ordinary "isolated relay
    /// restart" case and must keep recovering: each earlier attempt ages out of
    /// the window before the next closure arrives, so the count never builds up.
    #[tokio::test(start_paused = true)]
    async fn recoveries_spaced_beyond_the_window_do_not_fail_listener_health() {
        let (notify_tx, notify_rx) = broadcast::channel(64);
        let (event_tx, mut event_rx) = mpsc::channel(64);
        let recovery = Arc::new(MockRecovery::default());
        let silence_timeout = Duration::from_secs(60);
        let token = CancellationToken::new();

        let recovery_for_task = Arc::clone(&recovery);
        let token_for_task = token.clone();
        let loop_handle = tokio::spawn(async move {
            run_live_loop(
                notify_rx,
                event_tx,
                Keys::generate().public_key(),
                token_for_task,
                silence_timeout,
                recovery_for_task.as_ref(),
            )
            .await
        });

        // More closures than the per-window budget, but each separated by more
        // than one window. If aging were broken these would accumulate and the
        // listener would fail health on the fourth; it must not.
        let rounds = MAX_CLOSED_RECOVERIES_PER_WINDOW + 2;
        for round in 0..rounds {
            notify_tx
                .send(relay_message(RelayMessage::closed(
                    SubscriptionId::new(NOTIFICATION_SUBSCRIPTION_ID),
                    "rate-limited: slow down",
                )))
                .expect("send CLOSED");
            tokio::task::yield_now().await;
            advance(RATE_LIMIT_RECOVERY_BACKOFF).await;
            tokio::task::yield_now().await;
            assert_eq!(
                recovery.calls.load(Ordering::SeqCst),
                round + 1,
                "each aged-out closure must still recover"
            );

            // Healthy traffic resumes so the recovery grace clears and the next
            // closure is treated as fresh rather than a repeat rejection.
            notify_tx
                .send(live_event(&Keys::generate(), "healthy traffic"))
                .expect("send healthy event");
            event_rx.recv().await.expect("forward healthy event");
            advance(CLOSED_RECOVERY_GRACE).await;

            // Let a full counting window elapse before the next closure, while
            // steady events keep the silence watchdog satisfied so only the
            // window ages out. Each advance stays under silence_timeout so the
            // silence path never fires between the events.
            let step = silence_timeout * 2 / 3;
            for _ in 0..2 {
                notify_tx
                    .send(live_event(&Keys::generate(), "steady traffic"))
                    .expect("send steady event");
                event_rx.recv().await.expect("forward steady event");
                advance(step).await;
            }
        }

        assert_eq!(
            recovery.calls.load(Ordering::SeqCst),
            rounds,
            "recoveries spaced beyond the window must not trip the budget"
        );

        token.cancel();
        loop_handle
            .await
            .expect("live loop panicked")
            .expect("aged-out recoveries must keep the listener healthy");
    }

    #[tokio::test(start_paused = true)]
    async fn rate_limited_closure_backs_off_before_recovery() {
        let (notify_tx, notify_rx) = broadcast::channel(2);
        let (event_tx, _event_rx) = mpsc::channel(8);
        let recovery = Arc::new(MockRecovery::default());
        let token = CancellationToken::new();

        notify_tx
            .send(relay_message(RelayMessage::closed(
                SubscriptionId::new(NOTIFICATION_SUBSCRIPTION_ID),
                "rate-limited: slow down",
            )))
            .expect("send CLOSED");

        let recovery_for_task = Arc::clone(&recovery);
        let token_for_task = token.clone();
        let loop_handle = tokio::spawn(async move {
            run_live_loop(
                notify_rx,
                event_tx,
                Keys::generate().public_key(),
                token_for_task,
                Duration::from_secs(60),
                recovery_for_task.as_ref(),
            )
            .await
        });

        tokio::task::yield_now().await;
        assert_eq!(recovery.calls.load(Ordering::SeqCst), 0);
        advance(RATE_LIMIT_RECOVERY_BACKOFF - Duration::from_secs(1)).await;
        assert_eq!(recovery.calls.load(Ordering::SeqCst), 0);
        advance(Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        assert_eq!(recovery.calls.load(Ordering::SeqCst), 1);

        token.cancel();
        loop_handle
            .await
            .expect("live loop panicked")
            .expect("cancellation should stop cleanly");
    }

    #[tokio::test(start_paused = true)]
    async fn downstream_backpressure_does_not_trigger_recovery() {
        let (notify_tx, notify_rx) = broadcast::channel(2);
        let (event_tx, mut event_rx) = mpsc::channel(1);
        let recovery = Arc::new(MockRecovery::default());
        let token = CancellationToken::new();
        let keys = Keys::generate();
        let queued = live_event(&keys, "already queued");
        let RelayPoolNotification::Event { event, .. } = queued else {
            unreachable!("live_event always constructs an event")
        };
        event_tx
            .send((event, EventContext::Live))
            .await
            .expect("pre-fill event channel");

        notify_tx
            .send(live_event(&keys, "blocked by downstream"))
            .expect("send live event");

        let recovery_for_task = Arc::clone(&recovery);
        let token_for_task = token.clone();
        let loop_handle = tokio::spawn(async move {
            run_live_loop(
                notify_rx,
                event_tx,
                Keys::generate().public_key(),
                token_for_task,
                Duration::from_secs(30),
                recovery_for_task.as_ref(),
            )
            .await
        });

        tokio::task::yield_now().await;
        advance(Duration::from_secs(30)).await;
        assert_eq!(recovery.calls.load(Ordering::SeqCst), 0);

        event_rx.recv().await.expect("drain pre-filled event");
        event_rx.recv().await.expect("forward blocked event");
        advance(Duration::from_secs(29)).await;
        assert_eq!(recovery.calls.load(Ordering::SeqCst), 0);

        token.cancel();
        loop_handle
            .await
            .expect("live loop panicked")
            .expect("cancellation should stop cleanly");
    }

    #[test]
    fn only_service_owned_subscription_ids_trigger_recovery() {
        assert!(is_owned_subscription(&SubscriptionId::new(
            NOTIFICATION_SUBSCRIPTION_ID
        )));
        assert!(is_owned_subscription(&SubscriptionId::new(
            NOTIFY_LIST_SUBSCRIPTION_ID
        )));
        assert!(!is_owned_subscription(&SubscriptionId::new(
            "another-component"
        )));
    }

    /// Redis for [`startup_replay_runs_notify_lists_before_vanish_requests`]:
    /// the listener's state carries a pool, and nothing this test does needs
    /// the connection beyond keeping the state constructible.
    async fn test_redis_pool() -> Option<crate::redis_store::RedisPool> {
        let url =
            std::env::var("REDIS_URL").unwrap_or_else(|_| "redis://localhost:6379".to_string());
        let pool = crate::redis_store::create_pool(&url, 5).await.ok()?;
        let mut conn = pool.get().await.ok()?;
        let pong: std::result::Result<String, _> = redis::cmd("PING").query_async(&mut *conn).await;
        drop(conn);
        pong.ok().map(|_| pool)
    }

    /// A notify list is replaceable, so the startup replay re-derives every
    /// user's bells from relay history; a vanish purge removes exactly that
    /// state. The vanish fetch must therefore run after the notify-list
    /// replay, or a fresh-Redis startup — where the deletion tombstone the
    /// notify-list script consults cannot pre-exist, because Redis was wiped
    /// with everything else — would end with a deleted account's bells
    /// rebuilt from its own replayed list and from other users' lists naming
    /// it as a creator.
    ///
    /// Runs against a local mock relay seeded with both sides of that
    /// scenario and asserts the fetch order directly from the event channel.
    #[test]
    fn the_pagination_cursor_advances_on_progress() {
        // A page with new events moves the boundary to its oldest event, so
        // same-second peers surface on the next page instead of being
        // skipped by a step below the second.
        let previous = Timestamp::from(500);
        let oldest = Timestamp::from(400);
        assert_eq!(
            next_page_cursor(Some(previous), oldest, 3, Some(Timestamp::from(100))),
            Some(oldest)
        );
        // The first page has nothing to compare against and always moves.
        assert_eq!(
            next_page_cursor(None, oldest, 3, Some(Timestamp::from(100))),
            Some(oldest)
        );
    }

    #[test]
    fn the_pagination_cursor_steps_below_a_duplicate_boundary() {
        // NIP-01's `until` is inclusive, so the boundary event of the last
        // page comes back; the cursor steps below its second and keeps
        // walking — even when the page was short, because a relay capping a
        // REQ below the page size may still hold older events.
        let oldest = Timestamp::from(400);
        assert_eq!(
            next_page_cursor(
                Some(Timestamp::from(500)),
                oldest,
                0,
                Some(Timestamp::from(100))
            ),
            Some(Timestamp::from(399))
        );
        assert_eq!(
            next_page_cursor(None, oldest, 0, Some(Timestamp::from(100))),
            Some(Timestamp::from(399))
        );
    }

    #[test]
    fn the_pagination_cursor_steps_below_a_second_it_cannot_leave() {
        // A page asked for up to a second and returning only that second goes
        // no further back, even when some of its events are new. Asking again
        // would return the same page, so the walk continues below it.
        let second = Timestamp::from(400);
        assert_eq!(
            next_page_cursor(Some(second), second, 2, None),
            Some(Timestamp::from(399))
        );
        assert_eq!(
            next_page_cursor(Some(second), second, 2, Some(second)),
            None,
            "the window floor still ends the walk"
        );
        assert_eq!(
            next_page_cursor(Some(Timestamp::from(399)), second, 2, None),
            None,
            "a relay that answers with that second again stops the walk"
        );
    }

    #[test]
    fn the_pagination_cursor_stops_when_it_cannot_advance() {
        // A boundary that does not move below the previous cursor means the
        // relay is answering every query identically — `until` is being
        // ignored — and the walk must stop or it would spin forever. The
        // first no-progress page still steps (500 -> 499); the spin shows up
        // on the next page, when a relay that ignores the new cursor
        // re-serves the same events and the step lands on the cursor it
        // already had. A progress page whose oldest event sits at or above
        // the previous boundary — a nondeterministic relay re-serving the
        // same window — stops the same way.
        assert_eq!(
            next_page_cursor(
                Some(Timestamp::from(500)),
                Timestamp::from(500),
                0,
                Some(Timestamp::from(100))
            ),
            Some(Timestamp::from(499)),
            "the first no-progress page steps below the boundary"
        );
        assert_eq!(
            next_page_cursor(
                Some(Timestamp::from(499)),
                Timestamp::from(500),
                0,
                Some(Timestamp::from(100))
            ),
            None,
            "a relay re-serving the same events for a stepped cursor stops the walk"
        );
        assert_eq!(
            next_page_cursor(
                Some(Timestamp::from(400)),
                Timestamp::from(500),
                2,
                Some(Timestamp::from(100))
            ),
            None,
            "a page whose events sit above the previous cursor stops the walk"
        );
        // The same floor holds for the since-less notify-list walk.
        assert_eq!(
            next_page_cursor(Some(Timestamp::from(499)), Timestamp::from(500), 0, None),
            None
        );
    }

    #[test]
    fn the_pagination_cursor_stops_at_the_window_floor() {
        // A bounded walk ends when the boundary would cross below `since` —
        // the floor second itself is still fetchable — and the notify-list
        // rebuild passes no floor, walking to the relay's last matching
        // page instead.
        assert_eq!(
            next_page_cursor(
                Some(Timestamp::from(500)),
                Timestamp::from(400),
                0,
                Some(Timestamp::from(400))
            ),
            None,
            "stepping below the window floor ends the walk"
        );
        assert_eq!(
            next_page_cursor(
                Some(Timestamp::from(500)),
                Timestamp::from(400),
                1,
                Some(Timestamp::from(400))
            ),
            Some(Timestamp::from(400)),
            "a progress page ending exactly at the window floor still advances to it"
        );
        assert_eq!(
            next_page_cursor(Some(Timestamp::from(500)), Timestamp::from(400), 0, None),
            Some(Timestamp::from(399))
        );
    }

    /// A relay that answers a REQ with fewer events than the page size may
    /// still hold older events, so a short page is not an exit: the walk
    /// pages backward with an inclusive `until` cursor and reaches every
    /// vanish in the window, across page boundaries.
    #[tokio::test]
    async fn startup_replay_runs_notify_lists_before_vanish_requests() {
        use nostr_relay_builder::prelude::{LocalRelay, MemoryDatabase, RelayBuilder};

        let Some(pool) = test_redis_pool().await else {
            println!("Skipping test: Redis not available");
            return;
        };

        let user = Keys::generate();
        let creator = Keys::generate();
        let bell = |subscriber: &Keys, creator: &PublicKey, created_at: Timestamp| {
            EventBuilder::new(Kind::from(KIND_NOTIFY_LIST), "")
                .tag(Tag::identifier(crate::event_handler::NOTIFY_LIST_D_TAG))
                .tag(Tag::public_key(*creator))
                .custom_created_at(created_at)
                .sign_with_keys(subscriber)
                .unwrap()
        };

        // The deleted account's own bell list, another user's list naming the
        // deleted account as a creator, and three vanish requests published
        // at different instants: with a page size of two, the walk needs a
        // boundary page and a duplicate-boundary step to reach the oldest
        // one, so a relay that answers a REQ with fewer events than the
        // page size — or its newest events only — cannot hide the older
        // deletions.
        let own_list = bell(&user, &creator.public_key(), Timestamp::now() - 120);
        let other = Keys::generate();
        let naming_list = bell(&other, &user.public_key(), Timestamp::now() - 90);
        let vanish = |at: Timestamp| {
            EventBuilder::new(Kind::from(KIND_ACCOUNT_DELETE), "deleting my account")
                .tag(Tag::parse(["relay", "ALL_RELAYS"]).unwrap())
                .custom_created_at(at)
                .sign_with_keys(&user)
                .unwrap()
        };
        let oldest_vanish = vanish(Timestamp::now() - 90);
        let older_vanish = vanish(Timestamp::now() - 60);
        let newer_vanish = vanish(Timestamp::now());

        // `MemoryDatabase::default()` is only an id tracker; the relay needs a
        // full store for REQ to see the seeded events.
        let database = MemoryDatabase::with_opts(MemoryDatabaseOptions {
            events: true,
            max_events: None,
        });
        for event in [
            &own_list,
            &naming_list,
            &oldest_vanish,
            &older_vanish,
            &newer_vanish,
        ] {
            database.save_event(event).await.expect("seed relay event");
        }

        let relay = LocalRelay::new(RelayBuilder::default().database(database.clone()));
        relay.run().await.expect("mock relay starts");
        let relay_url = relay.url().await;

        let nostr_client = Client::default();
        nostr_client
            .add_relay(relay_url.clone())
            .await
            .expect("add mock relay");
        nostr_client.connect().await;
        nostr_client
            .wait_for_connection(Duration::from_secs(10))
            .await;

        let mut settings = crate::config::Settings::new().expect("default settings");
        settings.nostr.relay_url = relay_url.to_string();
        // A page size of two against three seeded vanish requests forces the
        // walk to page: the second page re-offers the first page's oldest
        // event across the inclusive `until` boundary, and only the step
        // below it reaches the oldest deletion.
        settings.service.account_deletion_history_limit = 2;
        // The vanish gate's global hourly budget is shared Redis state; this
        // test routes real vanish events and must not race the rest of the
        // suite for it.
        settings.service.account_purge_max_per_hour = 100_000;
        let state = Arc::new(crate::state::AppState {
            settings,
            redis_pool: pool,
            fcm_client: Arc::new(crate::fcm_sender::FcmClient::new_with_impl(Box::new(
                crate::fcm_sender::MockFcmSender::new(),
            ))),
            service_keys: Some(Keys::generate()),
            crypto_service: None,
            nostr_client: Arc::new(nostr_client),
            profile_client: Arc::new(Client::default()),
            mention_parser_service: None,
        });
        let listener = NostrListener::new(state);
        let service_pubkey = Keys::generate().public_key();

        let (event_tx, mut event_rx) = mpsc::channel(64);
        let token = CancellationToken::new();
        listener
            .process_historical_events(&event_tx, &service_pubkey, &token)
            .await
            .expect("historical replay");
        drop(event_tx);
        relay.shutdown();

        let mut saw_list = false;
        let mut vanish_count = 0usize;
        let mut saw_older_vanish = false;
        let mut saw_oldest_vanish = false;
        while let Some((event, _context)) = event_rx.recv().await {
            match event.kind.as_u16() {
                KIND_NOTIFY_LIST => {
                    saw_list = true;
                    assert!(
                        vanish_count == 0,
                        "a notify list was replayed after the vanish fetch"
                    );
                }
                KIND_ACCOUNT_DELETE => {
                    vanish_count += 1;
                    if event.created_at == older_vanish.created_at {
                        saw_older_vanish = true;
                    }
                    if event.created_at == oldest_vanish.created_at {
                        saw_oldest_vanish = true;
                    }
                }
                _ => {}
            }
        }
        assert!(saw_list, "the notify-list replay must have run");
        assert_eq!(
            vanish_count, 3,
            "the vanish fetch must have run and reached every page"
        );
        assert!(
            saw_older_vanish,
            "the vanish fetch must page past the relay's newest events; a relay that caps a REQ to its newest N would otherwise hide the older deletion"
        );
        assert!(
            saw_oldest_vanish,
            "the vanish fetch must step below a duplicate page boundary; the inclusive `until` cursor would otherwise strand the oldest deletion"
        );
    }
}
