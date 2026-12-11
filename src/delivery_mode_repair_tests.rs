use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Mutex,
};

use nostr_relay_builder::prelude::{LocalRelay, PolicyResult, QueryPolicy, RelayBuilder};
use tokio::sync::{Notify, Semaphore};

use super::*;
use crate::redis_store::RedisPool;

/// Every test owns the dedicated database for its whole body: the repair scans
/// all stored preferences, so another test's records would count as its own.
static DATABASE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Records the ids each query asks for, refuses the first `refuse` queries,
/// and admits only as many queries as it has permits for.
#[derive(Debug)]
struct Watch {
    asked: Arc<Mutex<Vec<EventId>>>,
    entered: Arc<Notify>,
    permits: Arc<Semaphore>,
    refuse: Arc<AtomicUsize>,
}

impl QueryPolicy for Watch {
    fn admit_query<'a>(
        &'a self,
        query: &'a Filter,
        _addr: &'a std::net::SocketAddr,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = PolicyResult> + Send + 'a>> {
        Box::pin(async move {
            if let Some(ids) = &query.ids {
                self.asked.lock().unwrap().extend(ids.iter().copied());
            }
            self.entered.notify_one();
            // A compare-exchange loop rather than `fetch_update`, which newer
            // toolchains deprecate under `-D warnings`, so this builds on both.
            let mut left = self.refuse.load(Ordering::SeqCst);
            let refused = loop {
                if left == 0 {
                    break false;
                }
                match self.refuse.compare_exchange(
                    left,
                    left - 1,
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                ) {
                    Ok(_) => break true,
                    Err(current) => left = current,
                }
            };
            if refused {
                return PolicyResult::Reject("rate-limited: slow down".into());
            }
            self.permits.acquire().await.unwrap().forget();
            PolicyResult::Accept
        })
    }
}

struct Rig {
    relay: LocalRelay,
    publisher: Client,
    service: Keys,
    state: Arc<AppState>,
    asked: Arc<Mutex<Vec<EventId>>>,
    entered: Arc<Notify>,
    permits: Arc<Semaphore>,
    refuse: Arc<AtomicUsize>,
}

impl Rig {
    async fn new(permits: usize) -> Self {
        let asked = Arc::new(Mutex::new(Vec::new()));
        let entered = Arc::new(Notify::new());
        let permits = Arc::new(Semaphore::new(permits));
        let refuse = Arc::new(AtomicUsize::new(0));
        let relay = LocalRelay::new(
            RelayBuilder::default()
                .rate_limit(nostr_relay_builder::prelude::RateLimit {
                    max_reqs: 500,
                    notes_per_minute: 10_000,
                })
                .query_policy(Watch {
                    asked: asked.clone(),
                    entered: entered.clone(),
                    permits: permits.clone(),
                    refuse: refuse.clone(),
                }),
        );
        relay.run().await.unwrap();
        let url = relay.url().await.to_string();
        let connect = || async {
            let client = Client::default();
            client.add_relay(url.as_str()).await.unwrap();
            client.connect().await;
            client.wait_for_connection(Duration::from_secs(5)).await;
            client
        };
        let publisher = connect().await;
        let service = Keys::generate();
        let mut redis_url = url::Url::parse(
            &std::env::var("REDIS_URL").unwrap_or_else(|_| "redis://localhost:6379".into()),
        )
        .unwrap();
        // No other test uses this database, so emptying it touches only these.
        redis_url.set_path("/13");
        let pool = crate::redis_store::create_pool(redis_url.as_str(), 5)
            .await
            .unwrap();
        let mut settings = crate::config::Settings::new().unwrap();
        settings.nostr.relay_url = url.clone();
        let state = Arc::new(AppState {
            settings,
            redis_pool: pool,
            fcm_client: Arc::new(crate::fcm_sender::FcmClient::new_with_impl(Box::new(
                crate::fcm_sender::MockFcmSender::new(),
            ))),
            service_keys: Some(service.clone()),
            crypto_service: Some(crate::crypto::CryptoService::new(service.clone())),
            nostr_client: Arc::new(connect().await),
            profile_client: Arc::new(Client::default()),
            mention_parser_service: None,
        });
        let rig = Self {
            relay,
            publisher,
            service,
            state,
            asked,
            entered,
            permits,
            refuse,
        };
        rig.redis::<()>(&["FLUSHDB"]).await;
        rig
    }

    fn pool(&self) -> &RedisPool {
        &self.state.redis_pool
    }

    async fn redis<T: redis::FromRedisValue>(&self, command: &[&str]) -> T {
        let mut conn = self.pool().get().await.unwrap();
        let mut cmd = redis::cmd(command[0]);
        for arg in &command[1..] {
            cmd.arg(*arg);
        }
        cmd.query_async(&mut *conn).await.unwrap()
    }

    /// A signed kind-3083 choice, published to the relay.
    async fn publish(&self, owner: &Keys, mode: &str, at: u64) -> Event {
        let content = nip44::encrypt(
            owner.secret_key(),
            &self.service.public_key(),
            serde_json::json!({"kinds": [7], "deliveryMode": mode}).to_string(),
            nip44::Version::V2,
        )
        .unwrap();
        let event = EventBuilder::new(Kind::from(3083), content)
            .tag(Tag::public_key(self.service.public_key()))
            .custom_created_at(Timestamp::from(at))
            .sign_with_keys(owner)
            .unwrap();
        let sent = self.publisher.send_event(&event).await.unwrap();
        assert!(!sent.success.is_empty(), "the relay stores the event");
        event
    }

    /// What a version from before `deliveryMode` stores for `event`.
    async fn store_as_an_older_version(&self, event: &Event) {
        let owner = event.pubkey.to_hex();
        self.redis::<()>(&[
            "MSET",
            &crate::preferences::build_preferences_key(&owner),
            r#"{"kinds":[7]}"#,
            &format!("user_preference_version:{owner}"),
            &format!("{:020}{}", event.created_at.as_secs(), event.id.to_hex()),
        ])
        .await;
    }

    async fn stored(&self, owner: &Keys) -> Option<String> {
        self.redis(&[
            "GET",
            &crate::preferences::build_preferences_key(&owner.public_key().to_hex()),
        ])
        .await
    }

    fn asked(&self) -> Vec<EventId> {
        self.asked.lock().unwrap().clone()
    }

    async fn repair(&self, batch: usize) -> Repair {
        repair(&self.state, batch, &CancellationToken::new())
            .await
            .unwrap()
    }
}

fn days_ago(days: u64) -> u64 {
    Timestamp::now().as_secs() - days * 86_400
}

#[tokio::test]
async fn an_older_versions_records_get_the_mode_their_event_chose() {
    let _db = DATABASE.lock().await;
    let rig = Rig::new(usize::MAX >> 4).await;
    let (old, instant, current) = (Keys::generate(), Keys::generate(), Keys::generate());
    let old_event = rig.publish(&old, "summarized", days_ago(400)).await;
    rig.store_as_an_older_version(&old_event).await;
    let instant_event = rig.publish(&instant, "instant", days_ago(20)).await;
    rig.store_as_an_older_version(&instant_event).await;
    // A record a current version wrote already says its mode.
    let current_event = rig.publish(&current, "summarized", days_ago(3)).await;
    crate::preferences::set_user_preferences(
        rig.pool(),
        &current.public_key().to_hex(),
        &UserPreferences {
            kinds: vec![7],
            delivery_mode: DeliveryMode::Summarized,
        },
    )
    .await
    .unwrap();

    let outcome = rig.repair(BATCH).await;

    assert_eq!(
        rig.stored(&old).await.as_deref(),
        Some(r#"{"kinds":[7],"deliveryMode":"summarized"}"#)
    );
    // Written either way, so a later pass has nothing left to fetch.
    assert_eq!(
        rig.stored(&instant).await.as_deref(),
        Some(r#"{"kinds":[7],"deliveryMode":"instant"}"#)
    );
    assert!(!rig.asked().contains(&current_event.id));
    assert_eq!(outcome.repaired, 2);
    rig.asked.lock().unwrap().clear();
    assert_eq!(rig.repair(BATCH).await, Repair::default());
    assert!(rig.asked().is_empty(), "nothing is fetched twice");
    rig.relay.shutdown();
}

#[tokio::test]
async fn other_peoples_events_change_nothing() {
    let _db = DATABASE.lock().await;
    let rig = Rig::new(usize::MAX >> 4).await;
    let owner = Keys::generate();
    let at = days_ago(9);
    for _ in 0..600 {
        rig.publish(&Keys::generate(), "instant", at).await;
    }
    let choice = rig.publish(&owner, "summarized", at).await;
    rig.store_as_an_older_version(&choice).await;

    let outcome = rig.repair(BATCH).await;

    assert_eq!(outcome.repaired, 1);
    assert_eq!(rig.asked(), vec![choice.id]);
    assert_eq!(
        crate::preferences::get_delivery_mode(rig.pool(), &owner.public_key().to_hex())
            .await
            .unwrap(),
        DeliveryMode::Summarized
    );
    rig.relay.shutdown();
}

#[tokio::test]
async fn an_account_with_no_stored_record_gets_none() {
    let _db = DATABASE.lock().await;
    let rig = Rig::new(usize::MAX >> 4).await;
    // Deleted long ago: the relay still has its choice, and the service has
    // neither its preferences nor a deletion record.
    let gone = Keys::generate();
    rig.publish(&gone, "summarized", days_ago(60)).await;
    let kept = Keys::generate();
    let choice = rig.publish(&kept, "summarized", days_ago(60)).await;
    rig.store_as_an_older_version(&choice).await;

    rig.repair(BATCH).await;

    assert_eq!(rig.stored(&gone).await, None);
    let keys: Vec<String> = rig.redis(&["KEYS", "*"]).await;
    assert_eq!(keys.len(), 2, "{keys:?}");
    rig.relay.shutdown();
}

#[tokio::test]
async fn a_newer_choice_made_during_the_repair_stands() {
    let _db = DATABASE.lock().await;
    let rig = Rig::new(0).await;
    let owner = Keys::generate();
    let old = rig.publish(&owner, "summarized", days_ago(30)).await;
    rig.store_as_an_older_version(&old).await;

    let cancel = CancellationToken::new();
    let repairing = repair(&rig.state, BATCH, &cancel);
    tokio::pin!(repairing);
    tokio::select! {
        _ = &mut repairing => panic!("the repair finished before its query was held"),
        _ = rig.entered.notified() => {}
    }
    // The person chooses again while the fetch is in flight.
    let newer = EventBuilder::new(Kind::from(3083), "x")
        .custom_created_at(Timestamp::now())
        .sign_with_keys(&owner)
        .unwrap();
    crate::preferences::apply_preference_event(
        rig.pool(),
        &newer,
        Some(&UserPreferences {
            kinds: vec![1],
            delivery_mode: DeliveryMode::Instant,
        }),
        false,
        None,
        None,
    )
    .await
    .unwrap();
    rig.permits.add_permits(usize::MAX >> 4);
    let outcome = repairing.await.unwrap();

    assert_eq!(outcome.superseded, 1);
    assert_eq!(
        rig.stored(&owner).await.as_deref(),
        Some(r#"{"kinds":[1],"deliveryMode":"instant"}"#)
    );
    rig.relay.shutdown();
}

#[tokio::test]
async fn an_event_the_relay_lost_is_skipped_and_the_rest_continue() {
    let _db = DATABASE.lock().await;
    let rig = Rig::new(usize::MAX >> 4).await;
    let (lost, found) = (Keys::generate(), Keys::generate());
    let never_published = EventBuilder::new(Kind::from(3083), "x")
        .custom_created_at(Timestamp::from(days_ago(90)))
        .sign_with_keys(&lost)
        .unwrap();
    rig.store_as_an_older_version(&never_published).await;
    let choice = rig.publish(&found, "summarized", days_ago(90)).await;
    rig.store_as_an_older_version(&choice).await;

    let outcome = rig.repair(BATCH).await;

    assert_eq!(outcome.missing, 1);
    assert_eq!(outcome.repaired, 1);
    assert_eq!(rig.stored(&lost).await.as_deref(), Some(r#"{"kinds":[7]}"#));
    assert_eq!(
        rig.stored(&found).await.as_deref(),
        Some(r#"{"kinds":[7],"deliveryMode":"summarized"}"#)
    );
    rig.relay.shutdown();
}

#[tokio::test]
async fn a_stopped_repair_resumes_without_redoing_finished_accounts() {
    let _db = DATABASE.lock().await;
    let rig = Rig::new(1).await;
    let owners: Vec<Keys> = (0..5).map(|_| Keys::generate()).collect();
    for (days, owner) in owners.iter().enumerate() {
        let choice = rig
            .publish(owner, "summarized", days_ago(10 + days as u64))
            .await;
        rig.store_as_an_older_version(&choice).await;
    }

    // The first batch goes through, then the service stops during the second.
    let cancel = CancellationToken::new();
    let stopped = {
        let repairing = repair(&rig.state, 2, &cancel);
        tokio::pin!(repairing);
        for _ in 0..2 {
            tokio::select! {
                result = &mut repairing => panic!("finished early: {result:?}"),
                _ = rig.entered.notified() => {}
            }
        }
        cancel.cancel();
        repairing.await
    };
    assert_eq!(stopped, Err("cancelled"));
    let first_pass: usize = {
        let mut repaired = 0;
        for owner in &owners {
            if rig
                .stored(owner)
                .await
                .is_some_and(|raw| raw.contains("deliveryMode"))
            {
                repaired += 1;
            }
        }
        repaired
    };
    assert_eq!(first_pass, 2);

    rig.asked.lock().unwrap().clear();
    rig.permits.add_permits(usize::MAX >> 4);
    let outcome = rig.repair(2).await;

    assert_eq!(outcome.repaired, 3);
    assert_eq!(
        rig.asked().len(),
        3,
        "finished accounts are not fetched again"
    );
    for owner in &owners {
        assert_eq!(
            crate::preferences::get_delivery_mode(rig.pool(), &owner.public_key().to_hex())
                .await
                .unwrap(),
            DeliveryMode::Summarized
        );
    }
    rig.relay.shutdown();
}

#[tokio::test]
async fn an_account_deleted_during_the_repair_stays_deleted() {
    let _db = DATABASE.lock().await;
    let rig = Rig::new(0).await;
    let owner = Keys::generate();
    let choice = rig.publish(&owner, "summarized", days_ago(45)).await;
    rig.store_as_an_older_version(&choice).await;

    let cancel = CancellationToken::new();
    let repairing = repair(&rig.state, BATCH, &cancel);
    tokio::pin!(repairing);
    tokio::select! {
        _ = &mut repairing => panic!("the repair finished before its query was held"),
        _ = rig.entered.notified() => {}
    }
    crate::account_purge::purge_account(rig.pool(), &owner.public_key(), u64::MAX)
        .await
        .unwrap();
    rig.permits.add_permits(usize::MAX >> 4);
    let outcome = repairing.await.unwrap();

    assert_eq!(outcome.superseded, 1);
    assert_eq!(rig.stored(&owner).await, None);
    rig.relay.shutdown();
}

#[tokio::test]
async fn a_newer_choice_an_older_version_stores_during_the_repair_stands() {
    let _db = DATABASE.lock().await;
    let rig = Rig::new(0).await;
    let owner = Keys::generate();
    let old = rig.publish(&owner, "summarized", days_ago(30)).await;
    rig.store_as_an_older_version(&old).await;

    let cancel = CancellationToken::new();
    let repairing = repair(&rig.state, BATCH, &cancel);
    tokio::pin!(repairing);
    tokio::select! {
        _ = &mut repairing => panic!("the repair finished before its query was held"),
        _ = rig.entered.notified() => {}
    }
    // During a rolling deploy an older version stores the person's newer
    // Instant choice: same kinds, so the record reads the same, but the stamp
    // moves to the newer event.
    let newer = rig.publish(&owner, "instant", days_ago(1)).await;
    rig.store_as_an_older_version(&newer).await;
    rig.permits.add_permits(usize::MAX >> 4);
    let outcome = repairing.await.unwrap();

    assert_eq!(outcome.superseded, 1);
    assert_eq!(
        crate::preferences::get_delivery_mode(rig.pool(), &owner.public_key().to_hex())
            .await
            .unwrap(),
        DeliveryMode::Instant
    );
    rig.relay.shutdown();
}

#[tokio::test]
async fn a_relay_that_refuses_the_query_is_a_failure_not_a_loss() {
    let _db = DATABASE.lock().await;
    let rig = Rig::new(usize::MAX >> 4).await;
    let owner = Keys::generate();
    let choice = rig.publish(&owner, "summarized", days_ago(30)).await;
    rig.store_as_an_older_version(&choice).await;
    rig.refuse.store(1, Ordering::SeqCst);

    let outcome = repair(&rig.state, BATCH, &CancellationToken::new()).await;

    assert!(outcome.is_err(), "{outcome:?}");
    assert_eq!(
        rig.stored(&owner).await.as_deref(),
        Some(r#"{"kinds":[7]}"#)
    );
    rig.relay.shutdown();
}

#[tokio::test]
async fn a_relay_that_never_finishes_its_answer_is_a_failure_not_a_loss() {
    let _db = DATABASE.lock().await;
    let rig = Rig::new(0).await;
    let owner = Keys::generate();
    let choice = rig.publish(&owner, "summarized", days_ago(30)).await;
    rig.store_as_an_older_version(&choice).await;

    let cancel = CancellationToken::new();
    let repairing = tokio::spawn({
        let state = rig.state.clone();
        let cancel = cancel.clone();
        async move { repair(&state, BATCH, &cancel).await }
    });
    rig.entered.notified().await;
    tokio::time::pause();
    tokio::time::advance(FETCH_DEADLINE + Duration::from_secs(1)).await;
    let outcome = repairing.await.unwrap();
    tokio::time::resume();

    assert!(outcome.is_err(), "{outcome:?}");
    rig.permits.add_permits(usize::MAX >> 4);
    rig.relay.shutdown();
}

#[tokio::test]
async fn refused_records_are_retried_on_the_backoff() {
    let _db = DATABASE.lock().await;
    let rig = Rig::new(usize::MAX >> 4).await;
    let owner = Keys::generate();
    let choice = rig.publish(&owner, "summarized", days_ago(30)).await;
    rig.store_as_an_older_version(&choice).await;
    rig.refuse.store(2, Ordering::SeqCst);

    let outcome = run_with(
        rig.state.clone(),
        CancellationToken::new(),
        Duration::from_millis(10),
    )
    .await;

    assert_eq!(outcome.unwrap().repaired, 1);
    assert_eq!(rig.asked().len(), 3);
    assert_eq!(
        rig.stored(&owner).await.as_deref(),
        Some(r#"{"kinds":[7],"deliveryMode":"summarized"}"#)
    );
    rig.relay.shutdown();
}

#[tokio::test]
async fn records_the_relay_lacks_are_retried_a_few_times_then_left() {
    let _db = DATABASE.lock().await;
    let rig = Rig::new(usize::MAX >> 4).await;
    let lost = EventBuilder::new(Kind::from(3083), "x")
        .custom_created_at(Timestamp::from(days_ago(90)))
        .sign_with_keys(&Keys::generate())
        .unwrap();
    rig.store_as_an_older_version(&lost).await;

    let outcome = tokio::time::timeout(
        Duration::from_secs(20),
        run_with(
            rig.state.clone(),
            CancellationToken::new(),
            Duration::from_millis(10),
        ),
    )
    .await
    .expect("the retries end");

    assert_eq!(outcome.unwrap().missing, 1);
    assert_eq!(rig.asked().len(), ATTEMPTS, "bounded, not forever");
    rig.relay.shutdown();
}

#[tokio::test]
async fn a_relay_outage_longer_than_the_retries_still_ends_repaired() {
    let _db = DATABASE.lock().await;
    let rig = Rig::new(usize::MAX >> 4).await;
    let owner = Keys::generate();
    let choice = rig.publish(&owner, "summarized", days_ago(30)).await;
    rig.store_as_an_older_version(&choice).await;
    // Refused for more passes than records the relay lacks get.
    rig.refuse.store(ATTEMPTS + 2, Ordering::SeqCst);

    let outcome = run_with(
        rig.state.clone(),
        CancellationToken::new(),
        Duration::from_millis(1),
    )
    .await;

    assert_eq!(outcome.unwrap().repaired, 1);
    assert_eq!(
        rig.stored(&owner).await.as_deref(),
        Some(r#"{"kinds":[7],"deliveryMode":"summarized"}"#)
    );
    rig.relay.shutdown();
}
