//! Bounded, acknowledged replay of the service's durable kind-3083 history.

use std::{collections::HashSet, sync::Arc, time::Duration};

use nostr_sdk::prelude::*;
use tokio::sync::mpsc::Sender;
use tokio_util::sync::CancellationToken;

use crate::{event_handler::EventContext, state::AppState};

const PREFERENCES: u16 = 3083;
const PAGE_START: usize = 128;
const PAGE_MAX: usize = 512;
const PAGE_BYTES: usize = 8 * 1024 * 1024;
const DEADLINE: Duration = Duration::from_secs(60);
const RETRY: Duration = Duration::from_secs(30);
const SUBSCRIPTION: &str = "divine-durable-preferences";

type Application<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), &'static str>> + Send + 'a>>;

pub(crate) fn live_filter(service: PublicKey) -> Filter {
    // NIP-01 limits the stored response, not subsequent live events. No since
    // cutoff: newly arriving, old-timestamp revocations must still be received.
    Filter::new()
        .kind(Kind::from(PREFERENCES))
        .pubkey(service)
        .limit(0)
}

fn history_filter(service: PublicKey, until: Timestamp, limit: usize) -> Filter {
    Filter::new()
        .kind(Kind::from(PREFERENCES))
        .pubkey(service)
        .until(until)
        .limit(limit)
}

struct Page {
    events: Vec<Event>,
    complete: bool,
    reason: &'static str,
}

struct Cursor {
    until: Timestamp,
    limit: usize,
    maximum: usize,
    byte_maximum: usize,
}

impl Cursor {
    fn new(maximum: usize) -> Self {
        Self {
            until: Timestamp::from(
                Timestamp::now()
                    .as_secs()
                    .saturating_add(crate::event_handler::CONTROL_EVENT_FUTURE_SKEW_SECS),
            ),
            limit: PAGE_START.min(maximum),
            maximum,
            byte_maximum: maximum,
        }
    }

    /// True only when an explicit EOSE completed the remaining history.
    fn advance(&mut self, page: &Page) -> Result<bool, &'static str> {
        if !page.complete {
            if page.reason == "page_byte_bound_exceeded" {
                // Retry this exact inclusive timestamp boundary. A partial page
                // never proves completeness or advances past unseen controls.
                if self.limit == 1 || page.events.is_empty() {
                    return Err("single_event_byte_bound_exceeded");
                }
                self.byte_maximum = self.byte_maximum.min(page.events.len());
                self.limit = (self.limit / 2).max(1).min(self.byte_maximum);
                return Ok(false);
            }
            return Err(page.reason);
        }
        if page.events.len() < self.limit {
            return Ok(true);
        }
        let oldest = page
            .events
            .iter()
            .map(|event| event.created_at)
            .min()
            .ok_or("empty_page")?;
        if oldest >= self.until {
            if self.limit == self.byte_maximum {
                return Err("tied_bucket_incomplete");
            }
            self.limit = self.limit.saturating_mul(2).min(self.byte_maximum);
        } else {
            // Inclusive boundary replay is idempotent. Never subtract a second
            // and skip a tied bucket; only a demonstrably older page progresses.
            self.until = oldest;
            self.byte_maximum = self.maximum;
            self.limit = PAGE_START.min(self.maximum);
        }
        Ok(false)
    }
}

async fn advertised_limit(relay_url: &str) -> Result<usize, &'static str> {
    let mut url = reqwest::Url::parse(relay_url).map_err(|_| "invalid_relay_url")?;
    let scheme = match url.scheme() {
        "wss" => "https",
        "ws" => "http",
        _ => return Err("invalid_relay_scheme"),
    };
    url.set_scheme(scheme).map_err(|_| "invalid_relay_scheme")?;
    let mut response = reqwest::Client::builder()
        .timeout(DEADLINE)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| "relay_metadata_client")?
        .get(url)
        .header("Accept", "application/nostr+json")
        .send()
        .await
        .map_err(|_| "relay_metadata_unavailable")?;
    if !response.status().is_success() {
        return Err("relay_metadata_unavailable");
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| "relay_metadata_invalid")?
    {
        if body.len().saturating_add(chunk.len()) > 64 * 1024 {
            return Err("relay_metadata_bound_exceeded");
        }
        body.extend_from_slice(&chunk);
    }
    let metadata: serde_json::Value =
        serde_json::from_slice(&body).map_err(|_| "relay_metadata_invalid")?;
    let limit = metadata
        .get("limitation")
        .and_then(|v| v.get("max_limit"))
        .and_then(serde_json::Value::as_u64)
        .filter(|limit| *limit > 0)
        .ok_or("relay_limit_unverified")?;
    Ok(usize::try_from(limit).unwrap_or(PAGE_MAX).min(PAGE_MAX))
}

async fn read_page(
    relay: &Relay,
    service: PublicKey,
    until: Timestamp,
    limit: usize,
    cancel: &CancellationToken,
) -> Page {
    let id = SubscriptionId::generate();
    let mut rx = relay.notifications();
    let filter = history_filter(service, until, limit);
    let opts = SubscribeOptions::default().close_on(Some(
        SubscribeAutoCloseOptions::default().timeout(Some(DEADLINE)),
    ));
    let mut page = Page {
        events: Vec::new(),
        complete: false,
        reason: "page_request_failed",
    };
    if !matches!(
        tokio::time::timeout(DEADLINE, relay.subscribe_with_id(id.clone(), filter, opts)).await,
        Ok(Ok(()))
    ) {
        return page;
    }
    let deadline = tokio::time::Instant::now() + DEADLINE;
    let mut seen = HashSet::new();
    let mut bytes = 0usize;
    let service_hex = service.to_hex();
    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => { page.reason = "replay_invalidated"; break; }
            _ = tokio::time::sleep_until(deadline) => { page.reason = "page_eose_timeout"; break; }
            notification = rx.recv() => match notification {
                Ok(RelayNotification::Message { message: RelayMessage::Event { subscription_id, event } }) if subscription_id.as_ref() == &id => {
                    let event = event.into_owned();
                    if event.kind.as_u16() != PREFERENCES || event.created_at > until
                        || !event.tags.iter().any(|tag| tag.kind() == TagKind::p() && tag.content() == Some(service_hex.as_str()))
                        || event.verify().is_err() {
                        page.reason = "invalid_history_event"; break;
                    }
                    if !seen.insert(event.id) { page.reason = "duplicate_history_event"; break; }
                    if page.events.len() == limit { page.reason = "page_count_bound_exceeded"; break; }
                    bytes = bytes.saturating_add(event.as_json().len());
                    if bytes > PAGE_BYTES { page.reason = "page_byte_bound_exceeded"; break; }
                    page.events.push(event);
                }
                Ok(RelayNotification::Message { message: RelayMessage::EndOfStoredEvents(subscription_id) }) if subscription_id.as_ref() == &id => {
                    page.complete = true; page.reason = "complete"; break;
                }
                Ok(RelayNotification::Message { message: RelayMessage::Closed { subscription_id, .. } }) if subscription_id.as_ref() == &id => {
                    page.reason = "history_closed"; break;
                }
                Ok(RelayNotification::RelayStatus { status }) if status != RelayStatus::Connected => {
                    page.reason = "disconnected"; break;
                }
                Ok(RelayNotification::AuthenticationFailed | RelayNotification::Shutdown) => {
                    page.reason = "relay_unavailable"; break;
                }
                Err(_) => { page.reason = "history_notifications_lost"; break; }
                _ => {}
            }
        }
    }
    let _ = tokio::time::timeout(Duration::from_secs(5), relay.unsubscribe(&id)).await;
    page
}

async fn apply_page(
    state: &AppState,
    tx: &Sender<(Box<Event>, EventContext)>,
    generation: u64,
    events: Vec<Event>,
    cancel: &CancellationToken,
) -> Result<(), &'static str> {
    let readiness = state.fcm_client.contact_readiness();
    let tracked = readiness.begin_batch(generation, events.len());
    for event in events {
        let context = if tracked {
            EventContext::PreferenceReplay(generation)
        } else {
            EventContext::Historical
        };
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err("cancelled"),
            result = tx.send((Box::new(event), context)) => result.map_err(|_| "handler_unavailable")?,
        }
    }
    if !tracked {
        return Err("replay_invalidated");
    }
    match tokio::time::timeout(DEADLINE, readiness.wait_batch(generation, cancel)).await {
        Ok(true) => Ok(()),
        _ => Err("preference_application_incomplete"),
    }
}

async fn replay_history(
    state: &AppState,
    relay: &Relay,
    tx: &Sender<(Box<Event>, EventContext)>,
    generation: u64,
    maximum: usize,
    cancel: &CancellationToken,
) -> Result<(), &'static str> {
    let service = state
        .service_keys
        .as_ref()
        .ok_or("service_keys_unavailable")?
        .public_key();
    let mut cursor = Cursor::new(maximum);
    loop {
        let page = read_page(relay, service, cursor.until, cursor.limit, cancel).await;
        let progress = cursor.advance(&page);
        // Even incomplete pages contribute their valid received evidence.
        apply_page(state, tx, generation, page.events, cancel).await?;
        if progress? {
            return Ok(());
        }
        tokio::task::yield_now().await;
    }
}

fn invalidates(notification: &RelayNotification) -> bool {
    match notification {
        RelayNotification::RelayStatus { status } => *status != RelayStatus::Connected,
        RelayNotification::AuthenticationFailed | RelayNotification::Shutdown => true,
        RelayNotification::Message {
            message: RelayMessage::Closed {
                subscription_id, ..
            },
        } => subscription_id.as_ref().as_str() == SUBSCRIPTION,
        _ => false,
    }
}

/// Failure is recoverable readiness, never the permanent account limit marker.
pub(crate) async fn run(
    state: Arc<AppState>,
    tx: Sender<(Box<Event>, EventContext)>,
    cancel: CancellationToken,
) {
    let readiness = state.fcm_client.contact_readiness();
    loop {
        let generation = readiness.invalidate();
        let maximum = tokio::select! {
            biased;
            _ = cancel.cancelled() => return,
            maximum = advertised_limit(&state.settings.nostr.relay_url) => maximum,
        };
        let result = match maximum {
            Ok(maximum) => run_generation(&state, &tx, generation, maximum, &cancel).await,
            Err(reason) => Err(reason),
        };
        readiness.invalidate();
        if cancel.is_cancelled() {
            return;
        }
        tracing::warn!(
            reason = result.err().unwrap_or("replay_ended"),
            "Contact preference replay not ready; retrying"
        );
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return,
            _ = tokio::time::sleep(RETRY) => {}
        }
    }
}

async fn run_generation(
    state: &AppState,
    tx: &Sender<(Box<Event>, EventContext)>,
    generation: u64,
    maximum: usize,
    cancel: &CancellationToken,
) -> Result<(), &'static str> {
    let result = run_generation_inner(state, tx, generation, maximum, cancel).await;
    state.fcm_client.contact_readiness().invalidate();
    result
}

async fn run_generation_inner(
    state: &AppState,
    tx: &Sender<(Box<Event>, EventContext)>,
    generation: u64,
    maximum: usize,
    cancel: &CancellationToken,
) -> Result<(), &'static str> {
    let readiness = state.fcm_client.contact_readiness();
    let service = state
        .service_keys
        .as_ref()
        .ok_or("service_keys_unavailable")?
        .public_key();
    let relay = state
        .nostr_client
        .relay(state.settings.nostr.relay_url.as_str())
        .await
        .map_err(|_| "relay_unavailable")?;
    if !relay.is_connected() {
        return Err("disconnected");
    }
    let mut notices = relay.notifications();
    relay
        .subscribe_with_id(
            SubscriptionId::new(SUBSCRIPTION),
            live_filter(service),
            SubscribeOptions::default(),
        )
        .await
        .map_err(|_| "preference_subscription_failed")?;
    let mut application: Option<Application<'_>> = Some(Box::pin(replay_history(
        state, &relay, tx, generation, maximum, cancel,
    )));
    let mut pending = Vec::new();
    let mut pending_bytes = 0usize;
    let mut live_confirmed = false;
    loop {
        // Poll application fairly even when unrelated relay traffic is busy.
        tokio::select! {
            _ = cancel.cancelled() => { readiness.invalidate(); return Err("cancelled"); }
            _ = readiness.wait_invalidated(generation) => return Err("replay_invalidated"),
            notice = notices.recv() => {
                let notice = notice.map_err(|_| "replay_notifications_lost")?;
                observe_live(&notice, service, &mut live_confirmed, &mut pending, &mut pending_bytes)?;
                if !pending.is_empty() && !readiness.pause(generation) { return Err("replay_invalidated"); }
            },
            result = async { application.as_mut().unwrap().await }, if application.is_some() => {
                result?;
                application = None;
            }
        }
        if application.is_none() {
            // Drain the already received live-control boundary before opening.
            // Those controls require handler acknowledgments just like history.
            let count = notices.len();
            if count > 4096 {
                return Err("replay_notifications_backlogged");
            }
            for _ in 0..count {
                let notice = notices
                    .try_recv()
                    .map_err(|_| "replay_notifications_lost")?;
                observe_live(
                    &notice,
                    service,
                    &mut live_confirmed,
                    &mut pending,
                    &mut pending_bytes,
                )?;
            }
            if !pending.is_empty() {
                if !readiness.pause(generation) {
                    return Err("replay_invalidated");
                }
                let events = std::mem::take(&mut pending);
                pending_bytes = 0;
                application = Some(Box::pin(apply_page(state, tx, generation, events, cancel)));
            } else {
                if cancel.is_cancelled() || !relay.is_connected() {
                    readiness.invalidate();
                    return Err("disconnected");
                }
                if !live_confirmed {
                    return Err("preference_subscription_unconfirmed");
                }
                if !readiness.complete(generation) {
                    return Err("replay_invalidated");
                }
            }
        }
    }
}

fn observe_live(
    notice: &RelayNotification,
    service: PublicKey,
    confirmed: &mut bool,
    pending: &mut Vec<Event>,
    bytes: &mut usize,
) -> Result<(), &'static str> {
    if invalidates(notice) {
        return Err("relay_disconnected_or_closed");
    }
    match notice {
        RelayNotification::Message {
            message: RelayMessage::EndOfStoredEvents(id),
        } if id.as_ref().as_str() == SUBSCRIPTION => *confirmed = true,
        RelayNotification::Message {
            message:
                RelayMessage::Event {
                    subscription_id,
                    event,
                },
        } if subscription_id.as_ref().as_str() == SUBSCRIPTION => {
            if event.kind.as_u16() != PREFERENCES
                || event.verify().is_err()
                || !event.tags.iter().any(|tag| {
                    tag.kind() == TagKind::p() && tag.content() == Some(service.to_hex().as_str())
                })
            {
                return Err("invalid_live_preference");
            }
            *bytes = bytes.saturating_add(event.as_json().len());
            if pending.len() == PAGE_MAX || *bytes > PAGE_BYTES {
                return Err("live_preference_bound_exceeded");
            }
            pending.push(event.as_ref().clone());
        }
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(at: u64) -> Event {
        EventBuilder::new(Kind::from(PREFERENCES), "synthetic")
            .custom_created_at(Timestamp::from(at))
            .sign_with_keys(&Keys::generate())
            .unwrap()
    }

    #[test]
    fn partial_or_tied_history_never_becomes_complete() {
        let mut cursor = Cursor {
            until: Timestamp::from(10),
            limit: 2,
            maximum: 4,
            byte_maximum: 4,
        };
        let partial = Page {
            events: vec![event(9)],
            complete: false,
            reason: "timeout",
        };
        assert_eq!(cursor.advance(&partial), Err("timeout"));
        let tied = Page {
            events: vec![event(10), event(10)],
            complete: true,
            reason: "complete",
        };
        assert_eq!(cursor.advance(&tied), Ok(false));
        assert_eq!(cursor.limit, 4);
        let too_many = Page {
            events: (0..4).map(|_| event(10)).collect(),
            complete: true,
            reason: "complete",
        };
        assert_eq!(cursor.advance(&too_many), Err("tied_bucket_incomplete"));
        assert_eq!(cursor.until, Timestamp::from(10));
    }

    #[test]
    fn byte_overflow_shrinks_at_the_same_cursor_without_claiming_completeness() {
        let mut cursor = Cursor::new(512);
        let until = cursor.until;
        let page = Page {
            events: (0..95).map(|i| event(until.as_secs() - i)).collect(),
            complete: false,
            reason: "page_byte_bound_exceeded",
        };
        assert_eq!(cursor.advance(&page), Ok(false));
        assert_eq!(cursor.until, until);
        assert_eq!(cursor.limit, 64);
    }

    #[test]
    fn a_larger_bounded_page_can_complete_an_exact_tie() {
        let mut cursor = Cursor {
            until: Timestamp::from(10),
            limit: 2,
            maximum: 4,
            byte_maximum: 4,
        };
        let page = Page {
            events: vec![event(10), event(10)],
            complete: true,
            reason: "complete",
        };
        assert_eq!(cursor.advance(&page), Ok(false));
        assert_eq!(cursor.advance(&page), Ok(true));
    }

    #[test]
    fn durable_live_filter_has_no_age_cutoff_and_no_stored_replay() {
        let filter = live_filter(Keys::generate().public_key());
        assert_eq!(filter.limit, Some(0));
        assert_eq!(filter.since, None);
        assert_eq!(filter.until, None);
        assert!(filter.kinds.unwrap().contains(&Kind::from(PREFERENCES)));
    }
    async fn connect(local: &nostr_relay_builder::prelude::LocalRelay) -> Client {
        let client = Client::default();
        let url = local.url().await;
        client.add_relay(url.as_str()).await.unwrap();
        client.connect().await;
        client.wait_for_connection(Duration::from_secs(5)).await;
        assert!(client.relay(url.as_str()).await.unwrap().is_connected());
        client
    }

    fn targeted(service: PublicKey, at: u64) -> Event {
        EventBuilder::new(Kind::from(PREFERENCES), "synthetic")
            .tag(Tag::public_key(service))
            .custom_created_at(Timestamp::from(at))
            .sign_with_keys(&Keys::generate())
            .unwrap()
    }

    #[tokio::test]
    async fn limit_zero_omits_stored_events_but_receives_new_old_timestamp_events() {
        let local = nostr_relay_builder::prelude::MockRelay::run()
            .await
            .unwrap();
        let client = connect(&local).await;
        let service = Keys::generate().public_key();
        let stored = targeted(service, Timestamp::now().as_secs() - 30 * 86400);
        client.send_event(&stored).await.unwrap();
        let relay = client.relay(local.url().await.as_str()).await.unwrap();
        let mut notices = relay.notifications();
        let id = SubscriptionId::new("preference-live-fixture");
        relay
            .subscribe_with_id(
                id.clone(),
                live_filter(service),
                SubscribeOptions::default(),
            )
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match notices.recv().await.unwrap() {
                    RelayNotification::Message {
                        message:
                            RelayMessage::Event {
                                subscription_id, ..
                            },
                    } if subscription_id.as_ref() == &id => {
                        panic!("limit zero replayed stored data")
                    }
                    RelayNotification::Message {
                        message: RelayMessage::EndOfStoredEvents(subscription_id),
                    } if subscription_id.as_ref() == &id => break,
                    _ => {}
                }
            }
        })
        .await
        .unwrap();
        let arriving = targeted(service, Timestamp::now().as_secs() - 45 * 86400);
        client.send_event(&arriving).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let RelayNotification::Message {
                    message:
                        RelayMessage::Event {
                            subscription_id,
                            event,
                        },
                } = notices.recv().await.unwrap()
                {
                    if subscription_id.as_ref() == &id {
                        assert_eq!(event.id, arriving.id);
                        break;
                    }
                }
            }
        })
        .await
        .unwrap();
        let page = read_page(
            &relay,
            service,
            Timestamp::now(),
            128,
            &CancellationToken::new(),
        )
        .await;
        assert!(page.complete, "{}", page.reason);
        assert_eq!(page.events.len(), 2);
        relay.unsubscribe(&id).await.unwrap();
        local.shutdown();
    }

    #[derive(Debug)]
    struct HoldQuery {
        entered: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Semaphore>,
    }

    impl nostr_relay_builder::prelude::QueryPolicy for HoldQuery {
        fn admit_query<'a>(
            &'a self,
            _query: &'a Filter,
            _addr: &'a std::net::SocketAddr,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = nostr_relay_builder::prelude::PolicyResult>
                    + Send
                    + 'a,
            >,
        > {
            Box::pin(async move {
                self.entered.notify_one();
                self.release.acquire().await.unwrap().forget();
                nostr_relay_builder::prelude::PolicyResult::Accept
            })
        }
    }

    #[tokio::test]
    async fn timeout_without_eose_is_not_a_successful_empty_history() {
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Semaphore::new(0));
        let local = nostr_relay_builder::prelude::LocalRelay::new(
            nostr_relay_builder::prelude::RelayBuilder::default().query_policy(HoldQuery {
                entered: entered.clone(),
                release: release.clone(),
            }),
        );
        local.run().await.unwrap();
        let client = connect(&local).await;
        let relay = client.relay(local.url().await.as_str()).await.unwrap();
        let page = tokio::spawn(async move {
            read_page(
                &relay,
                Keys::generate().public_key(),
                Timestamp::now(),
                128,
                &CancellationToken::new(),
            )
            .await
        });
        entered.notified().await;
        tokio::time::pause();
        tokio::time::advance(DEADLINE).await;
        let page = page.await.unwrap();
        tokio::time::resume();
        assert!(!page.complete);
        assert_eq!(page.reason, "page_eose_timeout");
        release.add_permits(1);
        local.shutdown();
    }

    async fn wait_ready(readiness: &crate::contact_readiness::ContactReadiness) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !readiness.is_ready() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn startup_and_reconnection_wait_for_old_controls_to_be_applied() {
        let local = nostr_relay_builder::prelude::MockRelay::run()
            .await
            .unwrap();
        let client = connect(&local).await;
        let service = Keys::generate();
        let owner = Keys::generate();
        let ticket = crate::dm_ticket::PushTicket::parse(&"ab".repeat(32)).unwrap();
        let hash = ticket.hash().encoded();
        let offline_hash = crate::dm_ticket::PushTicket::parse(&"cd".repeat(32))
            .unwrap()
            .hash()
            .encoded();
        let preference = |payload: serde_json::Value, at: u64| {
            let encrypted = nostr_sdk::nips::nip44::encrypt(
                owner.secret_key(),
                &service.public_key(),
                payload.to_string(),
                nostr_sdk::nips::nip44::Version::V2,
            )
            .unwrap();
            EventBuilder::new(Kind::from(PREFERENCES), encrypted)
                .tag(Tag::public_key(service.public_key()))
                .custom_created_at(Timestamp::from(at))
                .sign_with_keys(&owner)
                .unwrap()
        };
        let now = Timestamp::now().as_secs();
        client
            .send_event(&preference(
                serde_json::json!({"dmTicketRevokedHashes":[hash]}),
                now - 30 * 86400,
            ))
            .await
            .unwrap();
        client.send_event(&preference(serde_json::json!({"kinds":[1059],"dmTicketHashes":[hash,offline_hash],"dmTicketRevokedHashes":[]}), now - 1)).await.unwrap();
        let url = std::env::var("REDIS_URL").unwrap_or_else(|_| "redis://localhost:6379".into());
        let pool = crate::redis_store::create_pool(&url, 5).await.unwrap();
        let mut settings = crate::config::Settings::new().unwrap();
        settings.nostr.relay_url = local.url().await.to_string();
        let state = Arc::new(AppState {
            settings,
            redis_pool: pool.clone(),
            fcm_client: Arc::new(crate::fcm_sender::FcmClient::new_with_impl(Box::new(
                crate::fcm_sender::MockFcmSender::new(),
            ))),
            service_keys: Some(service.clone()),
            crypto_service: Some(crate::crypto::CryptoService::new(service.clone())),
            nostr_client: Arc::new(client),
            profile_client: Arc::new(Client::default()),
            mention_parser_service: None,
        });
        let readiness = state.fcm_client.contact_readiness();
        assert!(!readiness.is_ready());
        let cancel = CancellationToken::new();
        let (tx, rx) = tokio::sync::mpsc::channel(128);
        let handler = tokio::spawn(crate::event_handler::run(state.clone(), rx, cancel.clone()));
        let generation = readiness.invalidate();
        let run_state = state.clone();
        let run_tx = tx.clone();
        let run_cancel = cancel.clone();
        let first = tokio::spawn(async move {
            run_generation(&run_state, &run_tx, generation, 128, &run_cancel).await
        });
        wait_ready(&readiness).await;
        assert!(
            !crate::redis_store::contact_ticket_allowed(&pool, &owner.public_key(), &hash)
                .await
                .unwrap()
        );
        let prefs = crate::preferences::get_user_preferences(
            &pool,
            &owner.public_key().to_hex(),
            &state.settings.notification.default_preferences,
        )
        .await
        .unwrap();
        assert_eq!(prefs.kinds, vec![1059]);
        assert!(crate::redis_store::contact_ticket_allowed(
            &pool,
            &owner.public_key(),
            &offline_hash
        )
        .await
        .unwrap());
        state.nostr_client.disconnect().await;
        assert!(tokio::time::timeout(Duration::from_secs(5), first)
            .await
            .unwrap()
            .unwrap()
            .is_err());
        assert!(!readiness.is_ready());
        // A control first stored during the gap is older than both the seven-day
        // handler horizon and the ordinary one-hour live recovery lookback.
        let publisher = connect(&local).await;
        publisher
            .send_event(&preference(
                serde_json::json!({"dmTicketRevokedHashes":[offline_hash]}),
                now - 60 * 86400,
            ))
            .await
            .unwrap();
        publisher.disconnect().await;
        state.nostr_client.connect().await;
        state
            .nostr_client
            .wait_for_connection(Duration::from_secs(5))
            .await;
        let generation = readiness.invalidate();
        let run_state = state.clone();
        let run_tx = tx.clone();
        let run_cancel = cancel.clone();
        let second = tokio::spawn(async move {
            run_generation(&run_state, &run_tx, generation, 128, &run_cancel).await
        });
        wait_ready(&readiness).await;
        assert!(!crate::redis_store::contact_ticket_allowed(
            &pool,
            &owner.public_key(),
            &offline_hash
        )
        .await
        .unwrap());
        cancel.cancel();
        assert!(second.await.unwrap().is_err());
        handler.await.unwrap().unwrap();
        assert!(!readiness.is_ready());
        local.shutdown();
    }
    #[tokio::test]
    async fn live_control_closes_readiness_until_its_handler_acknowledgment() {
        let local = nostr_relay_builder::prelude::MockRelay::run()
            .await
            .unwrap();
        let client = connect(&local).await;
        let service = Keys::generate();
        let mut settings = crate::config::Settings::new().unwrap();
        settings.nostr.relay_url = local.url().await.to_string();
        let url = std::env::var("REDIS_URL").unwrap_or_else(|_| "redis://localhost:6379".into());
        let state = Arc::new(AppState {
            settings,
            redis_pool: crate::redis_store::create_pool(&url, 2).await.unwrap(),
            fcm_client: Arc::new(crate::fcm_sender::FcmClient::new_with_impl(Box::new(
                crate::fcm_sender::MockFcmSender::new(),
            ))),
            service_keys: Some(service.clone()),
            crypto_service: None,
            nostr_client: Arc::new(client),
            profile_client: Arc::new(Client::default()),
            mention_parser_service: None,
        });
        let readiness = state.fcm_client.contact_readiness();
        let generation = readiness.invalidate();
        let cancel = CancellationToken::new();
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let run_state = state.clone();
        let run_cancel = cancel.clone();
        let worker = tokio::spawn(async move {
            run_generation(&run_state, &tx, generation, 128, &run_cancel).await
        });
        wait_ready(&readiness).await;
        let old = targeted(
            service.public_key(),
            Timestamp::now().as_secs() - 40 * 86400,
        );
        state.nostr_client.send_event(&old).await.unwrap();
        let (event, context) = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(event.id, old.id);
        assert!(!readiness.is_ready());
        assert!(matches!(context, EventContext::PreferenceReplay(epoch) if epoch == generation));
        readiness.applied(generation, true);
        wait_ready(&readiness).await;
        cancel.cancel();
        assert!(worker.await.unwrap().is_err());
        assert!(!readiness.is_ready());
        local.shutdown();
    }
    async fn fixture_state(client: Client, relay_url: String, service: Keys) -> Arc<AppState> {
        let mut settings = crate::config::Settings::new().unwrap();
        settings.nostr.relay_url = relay_url;
        settings.dm.contact_enabled = false;
        let url = std::env::var("REDIS_URL").unwrap_or_else(|_| "redis://localhost:6379".into());
        let pool = crate::redis_store::create_pool(&url, 5).await.unwrap();
        Arc::new(AppState {
            settings,
            redis_pool: pool,
            fcm_client: Arc::new(crate::fcm_sender::FcmClient::new_with_impl(Box::new(
                crate::fcm_sender::MockFcmSender::new(),
            ))),
            service_keys: Some(service.clone()),
            crypto_service: Some(crate::crypto::CryptoService::new(service)),
            nostr_client: Arc::new(client),
            profile_client: Arc::new(Client::default()),
            mention_parser_service: None,
        })
    }

    fn encrypted_preference(
        owner: &Keys,
        service: &Keys,
        payload: &serde_json::Value,
        at: u64,
    ) -> Event {
        let content = nostr_sdk::nips::nip44::encrypt(
            owner.secret_key(),
            &service.public_key(),
            payload.to_string(),
            nostr_sdk::nips::nip44::Version::V2,
        )
        .unwrap();
        EventBuilder::new(Kind::from(PREFERENCES), content)
            .tag(Tag::public_key(service.public_key()))
            .custom_created_at(Timestamp::from(at))
            .sign_with_keys(owner)
            .unwrap()
    }

    async fn wait_kinds(state: &AppState, owner: PublicKey, kinds: &[u16]) {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let prefs = crate::preferences::get_user_preferences(
                    &state.redis_pool,
                    &owner.to_hex(),
                    &state.settings.notification.default_preferences,
                )
                .await
                .unwrap();
                if prefs.kinds == kinds {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("ordinary preferences did not apply independently of metadata");
    }

    #[tokio::test]
    async fn failed_metadata_does_not_block_ordinary_preference_history_or_live_optout() {
        let local = nostr_relay_builder::prelude::MockRelay::run()
            .await
            .unwrap();
        let client = connect(&local).await;
        let publisher = connect(&local).await;
        assert!(advertised_limit(local.url().await.as_str()).await.is_err());
        let (owner, service) = (Keys::generate(), Keys::generate());
        let now = Timestamp::now().as_secs();
        publisher
            .send_event(&encrypted_preference(
                &owner,
                &service,
                &serde_json::json!({"kinds":[]}),
                now - 1,
            ))
            .await
            .unwrap();
        let state = fixture_state(client, local.url().await.to_string(), service.clone()).await;
        crate::preferences::set_user_preferences(
            &state.redis_pool,
            &owner.public_key().to_hex(),
            &crate::preferences::UserPreferences {
                kinds: vec![1059],
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let cancel = CancellationToken::new();
        let (tx, rx) = tokio::sync::mpsc::channel(128);
        let handler = tokio::spawn(crate::event_handler::run(state.clone(), rx, cancel.clone()));
        let listener_state = state.clone();
        let listener_cancel = cancel.clone();
        let listener = tokio::spawn(async move {
            crate::nostr_listener::NostrListener::new(listener_state)
                .run(tx, listener_cancel)
                .await
        });
        wait_kinds(&state, owner.public_key(), &[]).await;
        assert!(!state.fcm_client.contact_readiness().is_ready());
        publisher
            .send_event(&encrypted_preference(
                &owner,
                &service,
                &serde_json::json!({"kinds":[1059]}),
                now,
            ))
            .await
            .unwrap();
        wait_kinds(&state, owner.public_key(), &[1059]).await;
        publisher
            .send_event(&encrypted_preference(
                &owner,
                &service,
                &serde_json::json!({"kinds":[]}),
                now + 1,
            ))
            .await
            .unwrap();
        wait_kinds(&state, owner.public_key(), &[]).await;
        assert!(!state.fcm_client.contact_readiness().is_ready());
        cancel.cancel();
        listener.await.unwrap().unwrap();
        handler.await.unwrap().unwrap();
        publisher.disconnect().await;
        local.shutdown();
    }

    #[tokio::test]
    async fn large_valid_pages_shrink_and_replay_every_distinct_timestamp() {
        let local = nostr_relay_builder::prelude::LocalRelay::new(
            nostr_relay_builder::prelude::RelayBuilder::default().rate_limit(
                nostr_relay_builder::prelude::RateLimit {
                    max_reqs: 500,
                    notes_per_minute: 1000,
                },
            ),
        );
        local.run().await.unwrap();
        let client = connect(&local).await;
        let (owner, service) = (Keys::generate(), Keys::generate());
        let hashes: Vec<String> = (2000u64..4400)
            .map(|seed| {
                let mut bytes = [0u8; 32];
                bytes[..8].copy_from_slice(&seed.to_be_bytes());
                bytes[31] = 0x5a;
                crate::dm_ticket::PushTicket::parse(&hex::encode(bytes))
                    .unwrap()
                    .hash()
                    .encoded()
            })
            .collect();
        let payload = serde_json::json!({"dmTicketHashes":[],"dmTicketRevokedHashes":hashes});
        let now = Timestamp::now().as_secs();
        let mut expected = HashSet::new();
        let mut total_bytes = 0usize;
        for offset in 1..=128 {
            let event = encrypted_preference(&owner, &service, &payload, now - offset);
            total_bytes += event.as_json().len();
            expected.insert(event.id);
            let published = client.send_event(&event).await.unwrap();
            assert!(
                !published.success.is_empty(),
                "fixture event was not stored by relay"
            );
        }
        assert!(total_bytes > PAGE_BYTES);
        let state = fixture_state(client, local.url().await.to_string(), service).await;
        let relay = state
            .nostr_client
            .relay(local.url().await.as_str())
            .await
            .unwrap();
        let first_page = read_page(
            &relay,
            state.service_keys.as_ref().unwrap().public_key(),
            Timestamp::now(),
            128,
            &CancellationToken::new(),
        )
        .await;
        assert!(!first_page.complete);
        assert_eq!(first_page.reason, "page_byte_bound_exceeded");
        assert!(!first_page.events.is_empty());
        assert!(
            first_page
                .events
                .iter()
                .map(|event| event.as_json().len())
                .sum::<usize>()
                <= PAGE_BYTES
        );
        let readiness = state.fcm_client.contact_readiness();
        let generation = readiness.invalidate();
        let (tx, mut rx) = tokio::sync::mpsc::channel::<(Box<Event>, EventContext)>(128);
        let ack_readiness = readiness.clone();
        let ack_state = state.clone();
        let handler = tokio::spawn(async move {
            let mut applied = HashSet::new();
            while let Some((event, context)) = rx.recv().await {
                let plaintext = ack_state
                    .crypto_service
                    .as_ref()
                    .unwrap()
                    .decrypt_nip44(&event.content, &event.pubkey)
                    .unwrap();
                let value: serde_json::Value = serde_json::from_str(&plaintext).unwrap();
                assert_eq!(
                    value["dmTicketRevokedHashes"].as_array().unwrap().len(),
                    2400
                );
                applied.insert(event.id);
                if let EventContext::PreferenceReplay(epoch) = context {
                    ack_readiness.applied(epoch, true);
                }
            }
            applied
        });
        tokio::time::timeout(
            Duration::from_secs(30),
            replay_history(
                &state,
                &relay,
                &tx,
                generation,
                512,
                &CancellationToken::new(),
            ),
        )
        .await
        .unwrap()
        .unwrap();
        drop(tx);
        assert_eq!(handler.await.unwrap(), expected);
        assert!(readiness.complete(generation));
        local.shutdown();
    }
}
