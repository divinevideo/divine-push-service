//! End-to-end reproduction for the account-deletion fix, driven through the
//! real event handler loop (`event_handler::run`) over a live Redis.
//!
//! Deliberately written against only the APIs the base commit exposes, so
//! the parent verification can demonstrate the gap *behaviorally*: on a
//! build without kind-62 handling, the account's registered device token
//! survives the NIP-62 vanish request, which is exactly the behavior the
//! issue reports. The dedicated purge tests cannot serve as that evidence
//! because they import the new purge APIs, which do not compile on the
//! parent.

use divine_push_service::{
    config::Settings,
    crypto::CryptoService,
    event_handler::{self, EventContext},
    fcm_sender::{FcmClient, MockFcmSender},
    redis_store, state::AppState,
};
use nostr_sdk::prelude::*;
use std::{sync::Arc, time::Duration};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

async fn redis_pool() -> Option<redis_store::RedisPool> {
    let url = std::env::var("REDIS_URL").unwrap_or_else(|_| "redis://localhost:6379".to_string());
    let pool = redis_store::create_pool(&url, 5).await.ok()?;
    let mut conn = pool.get().await.ok()?;
    let pong: std::result::Result<String, _> =
        redis::cmd("PING").query_async(&mut *conn).await;
    drop(conn);
    pong.ok().map(|_| pool)
}

/// A NIP-62 vanish request is honored end to end: the account's registered
/// device token — and the token's shared mappings — are removed once the
/// request reaches the running handler.
#[tokio::test]
async fn a_vanish_request_removes_the_accounts_push_state() {
    let Some(pool) = redis_pool().await else {
        println!("Skipping test: Redis not available");
        return;
    };

    let user = Keys::generate();
    let service = Keys::generate();
    let user_hex = user.public_key().to_hex();
    let device_token = format!("account-deletion-{user_hex}");

    let mut settings = Settings::new().expect("default settings");
    // Isolate the flow from visit and interruption policy; the assertion only
    // reads registration state.
    settings.service.delivery.min_interval_secs = 0;
    settings.service.delivery.absence_cap = 100;

    // The vanish gate's global hourly budget lives in one shared Redis key, so
    // repeated runs of the suite — and other test binaries routing real
    // vanishes — could otherwise leave the window saturated and make this
    // test's vanish rate-limited. Reset it around the run; on a build without
    // the purge gate these deletes are no-ops.
    reset_shared_gate_keys(&pool).await;

    let state = Arc::new(AppState {
        settings,
        redis_pool: pool.clone(),
        fcm_client: Arc::new(FcmClient::new_with_impl(Box::new(MockFcmSender::new()))),
        service_keys: Some(service.clone()),
        crypto_service: Some(CryptoService::new(service.clone())),
        nostr_client: Arc::new(nostr_sdk::Client::default()),
        profile_client: Arc::new(nostr_sdk::Client::default()),
        mention_parser_service: None,
    });

    let (event_tx, event_rx) = mpsc::channel::<(Box<Event>, EventContext)>(16);
    let cancellation = CancellationToken::new();
    let handler = tokio::spawn(event_handler::run(
        state.clone(),
        event_rx,
        cancellation.clone(),
    ));

    // A device registration, delivered live.
    let payload = serde_json::json!({
        "token": device_token,
        "timezoneOffsetMinutes": 0,
    });
    let ciphertext = nostr_sdk::nips::nip44::encrypt(
        user.secret_key(),
        &service.public_key(),
        payload.to_string(),
        nostr_sdk::nips::nip44::Version::V2,
    )
    .expect("test registration encrypts");
    let registration = EventBuilder::new(Kind::from(3079), ciphertext)
        .tag(Tag::public_key(service.public_key()))
        .sign_with_keys(&user)
        .expect("test registration signs");
    let registration_id = registration.id;

    event_tx
        .send((Box::new(registration), EventContext::Live))
        .await
        .expect("registration delivered");

    // Poll until the token is registered before delivering the deletion, so
    // the vanish orders after it in the handler's FIFO.
    let mut registered = false;
    for _ in 0..400 {
        let tokens = redis_store::get_tokens_for_pubkey(&pool, &user.public_key())
            .await
            .expect("token lookup");
        if tokens == vec![device_token.clone()] {
            registered = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        registered,
        "the device registration must land before the vanish is delivered"
    );

    // The NIP-62 request to vanish, with the relay tag NIP-62 requires.
    let vanish = EventBuilder::new(Kind::from(62), "deleting my account")
        .tag(Tag::parse(["relay", "ALL_RELAYS"]).expect("relay tag parses"))
        .sign_with_keys(&user)
        .expect("test vanish signs");
    let vanish_id = vanish.id;

    event_tx
        .send((Box::new(vanish), EventContext::Live))
        .await
        .expect("vanish delivered");

    let mut purged = false;
    for _ in 0..400 {
        let tokens = redis_store::get_tokens_for_pubkey(&pool, &user.public_key())
            .await
            .expect("token lookup");
        if tokens.is_empty() {
            purged = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        purged,
        "a NIP-62 vanish request must remove the account's registered device tokens"
    );

    cancellation.cancel();
    handler
        .await
        .expect("handler join")
        .expect("handler run");

    // Leave nothing behind: the gate's shared budget key, the account's
    // per-key records, and the events' claims. On a build without the
    // purge gate every key deleted here simply never existed.
    cleanup_gate_records(&pool, &user, &registration_id, &vanish_id).await;
}

/// Reset the vanish gate's shared, persistent bookkeeping so repeated suite
/// runs cannot exhaust the hourly budget and rate-limit this test's vanish.
async fn reset_shared_gate_keys(pool: &redis_store::RedisPool) {
    let mut conn = pool.get().await.expect("redis connection");
    let _: redis::RedisResult<i64> = redis::cmd("DEL")
        .arg("account_purge:rate")
        .query_async(&mut *conn)
        .await;
}

/// Remove the per-account purge records this test's run produced (or, on a
/// build without the purge, the no-op keys).
async fn cleanup_gate_records(
    pool: &redis_store::RedisPool,
    user: &Keys,
    registration_id: &EventId,
    vanish_id: &EventId,
) {
    let user_hex = user.public_key().to_hex();
    let tombstone_key = format!(
        "account_purge:tombstone:{}",
        blake3::hash(user_hex.as_bytes()).to_hex()
    );
    let mut conn = pool.get().await.expect("redis connection");
    let _: redis::RedisResult<i64> = redis::cmd("DEL")
        .arg("account_purge:rate")
        .arg(format!("account_purge:done:{user_hex}"))
        .arg(tombstone_key)
        .arg(format!("dedup:{}", vanish_id.to_hex()))
        .arg(format!("dedup:{}", registration_id.to_hex()))
        .query_async(&mut *conn)
        .await;
}
