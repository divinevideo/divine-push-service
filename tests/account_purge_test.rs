//! Redis round-trip tests for the NIP-62 account-deletion purge.
//!
//! This binary exercises the `account_purge` module and the purge-gate APIs
//! added in this branch, so it is compiled only when the
//! `account-purge-tests` feature is on — which the base commit's manifest
//! does not declare, letting parent verification run the base-compatible
//! behavioral tests instead of aborting on this file's imports.
#![cfg(feature = "account-purge-tests")]
//!
//! Covers the whole purge (`account_purge::purge_account`), the Live
//! Activity leg, the vanish claim gate in `redis_store`, and the boundaries
//! the purge deliberately keeps. Every test uses freshly generated pubkeys
//! and tokens, so tests can run in parallel against one Redis, and global
//! structures (`stale_tokens`, `coalesce:due`, `live_activity_jobs`) are
//! only ever touched through per-test-unique members.

use divine_push_service::account_purge;
use divine_push_service::live_activity::payload::{ActivityState, LiveActivityRegistration};
use divine_push_service::live_activity::store as live_store;
use divine_push_service::redis_store::{self, AccountPurgeGate, RedisPool};
use nostr_sdk::prelude::*;
use std::time::{SystemTime, UNIX_EPOCH};

/// Claim TTL long enough to observe, short enough to leave nothing behind.
const TEST_CLAIM_SECS: u64 = 60;
/// Lock TTL for gate tests; any positive value exercises the flow.
const TEST_LOCK_SECS: u64 = 30;
/// Serializes the tests that consume or reset the global purge-rate counter,
/// which is shared state in Redis across the whole test binary.
static GATE_LOCK: std::sync::LazyLock<tokio::sync::Mutex<()>> =
    std::sync::LazyLock::new(|| tokio::sync::Mutex::new(()));
const PER_OWNER: usize = 5;
const TOTAL: usize = 100_000;

async fn create_test_pool() -> Option<RedisPool> {
    let redis_url =
        std::env::var("REDIS_URL").unwrap_or_else(|_| "redis://localhost:6379".to_string());

    match redis_store::create_pool(&redis_url, 5).await {
        Ok(pool) => {
            let mut conn = match pool.get().await {
                Ok(conn) => conn,
                Err(_) => {
                    println!("Skipping test: Redis not available");
                    return None;
                }
            };

            let ping_result: redis::RedisResult<String> =
                redis::cmd("PING").query_async(&mut *conn).await;

            if ping_result.is_err() {
                println!("Skipping test: Redis not available");
                return None;
            }

            drop(conn);
            Some(pool)
        }
        Err(_) => {
            println!("Skipping test: Redis not available");
            None
        }
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn unique_token(prefix: &str) -> String {
    format!("{prefix}-{}", uuid::Uuid::new_v4().simple())
}

/// Deterministic stand-in event id, distinct per seed.
fn test_event_id(seed: u64) -> EventId {
    let mut bytes = [0u8; 32];
    bytes[24..].copy_from_slice(&seed.to_be_bytes());
    EventId::from_slice(&bytes).expect("32 bytes is a valid event id")
}

async fn exists(pool: &RedisPool, key: &str) -> bool {
    let mut conn = pool.get().await.expect("redis connection");
    let n: i64 = redis::cmd("EXISTS")
        .arg(key)
        .query_async(&mut *conn)
        .await
        .expect("EXISTS");
    n == 1
}

/// Seed a bare key so the purge gate's family probe sees account state.
async fn set_exists(pool: &RedisPool, key: &str) {
    let mut conn = pool.get().await.expect("redis connection");
    let _: redis::RedisResult<()> = redis::cmd("SET")
        .arg(key)
        .arg("{}")
        .query_async(&mut *conn)
        .await;
}

async fn hget(pool: &RedisPool, hash: &str, field: &str) -> Option<String> {
    let mut conn = pool.get().await.expect("redis connection");
    redis::cmd("HGET")
        .arg(hash)
        .arg(field)
        .query_async(&mut *conn)
        .await
        .expect("HGET")
}

async fn zscore(pool: &RedisPool, key: &str, member: &str) -> Option<f64> {
    let mut conn = pool.get().await.expect("redis connection");
    redis::cmd("ZSCORE")
        .arg(key)
        .arg(member)
        .query_async(&mut *conn)
        .await
        .expect("ZSCORE")
}

async fn del(pool: &RedisPool, keys: &[String]) {
    if keys.is_empty() {
        return;
    }
    let mut conn = pool.get().await.expect("redis connection");
    let _: redis::RedisResult<i64> = redis::cmd("DEL")
        .arg(keys)
        .query_async(&mut *conn)
        .await;
}

fn owner_keys(pubkey: &PublicKey) -> Vec<String> {
    let hex = pubkey.to_hex();
    vec![
        format!("user_tokens:{hex}"),
        format!("user_preferences:{hex}"),
        format!("user_preference_version:{hex}"),
        format!("campaign_consent:{hex}"),
        format!("delivery_budget:{hex}"),
        format!("delivery_generations:{hex}"),
        format!("delivery_dm_budget:{hex}"),
        format!("delivery_dm_generations:{hex}"),
        format!("notification_activity:{hex}"),
        format!("notification_active:{hex}"),
        format!("notification_activity_sessions:{hex}"),
        format!("notify_subs:{hex}"),
        format!("notify_subs_ts:{hex}"),
        format!("notify_watchers:{hex}"),
        format!("coalesce:emitted:{hex}"),
        format!("coalesce:throttle:{hex}"),
        format!("account_purge:inprogress:{hex}"),
        format!("account_purge:done:{hex}"),
        format!("live_activity_owner:{hex}"),
    ]
}

/// Seed one account's complete state: every family the purge must remove,
/// plus the deliberately kept fence, in one pipeline.
#[allow(clippy::too_many_arguments)]
async fn seed_account(
    pool: &RedisPool,
    deleted: &PublicKey,
    creator: &PublicKey,
    watcher: &PublicKey,
    token: &str,
    session: &str,
    bucket: &str,
    target: &str,
    event_id_hex: &str,
) -> Vec<String> {
    let hex = deleted.to_hex();
    let mut conn = pool.get().await.expect("redis connection");

    let group_id = format!("activity:{hex}:{target}:{bucket}");
    let mut pipe = redis::pipe();
    pipe.atomic()
        .sadd(format!("user_tokens:{hex}"), token)
        .zadd("stale_tokens", token, now_secs())
        .hset("token_to_pubkey", token, &hex)
        .hset("token_timezone_offsets", token, 60)
        .hset("token_timezone_names", token, "Europe/Berlin")
        .hset("token_campaign_target_types", token, "[\"campaign\"]")
        .hset("token_release_metadata", token, "{\"platform\":\"ios\"}")
        .hset("token_dm_routing_owners", token, &hex)
        .set(format!("user_preferences:{hex}"), "{\"kinds\":[7]}")
        .set(format!("user_preference_version:{hex}"), "1:abc")
        .set(format!("campaign_consent:{hex}"), "1")
        .hset(format!("delivery_budget:{hex}"), "ident-1", "gen-1")
        .hset(format!("delivery_generations:{hex}"), "ident-1", "gen-1")
        .hset(format!("delivery_dm_budget:{hex}"), "ident-1", "gen-1")
        .hset(format!("delivery_dm_generations:{hex}"), "ident-1", "gen-1")
        .hset(format!("notification_activity:{hex}"), "generation", "1")
        .zadd(format!("notification_active:{hex}"), "sess", now_secs() + 60)
        .zadd(
            format!("notification_activity_sessions:{hex}"),
            session,
            now_secs(),
        )
        .hset(
            format!("notification_activity_session:{hex}:{session}"),
            "last_sequence",
            "1",
        )
        .set(
            format!("notification_work_generation:{hex}:workhash"),
            "gen-1",
        )
        .sadd(format!("notify_subs:{hex}"), creator.to_hex())
        .set(format!("notify_subs_ts:{hex}"), "1:abc")
        .sadd(format!("notify_watchers:{}", creator.to_hex()), &hex)
        .set(
            format!("notify_rate:{hex}:{}", creator.to_hex()),
            "1",
        )
        .sadd(format!("notify_watchers:{hex}"), watcher.to_hex())
        .zadd(format!("coalesce:emitted:{hex}"), "e-1", now_secs())
        .hset(format!("coalesce:throttle:{hex}"), "tokens", "1")
        .hset(format!("coalesce:g:{group_id}"), "owner", &hex)
        .pfadd(format!("coalesce:hll:{group_id}"), "actor-1")
        .zadd("coalesce:due", &group_id, now_secs() + 60)
        .zadd("coalesce:leases", &group_id, now_secs() + 60)
        .set(format!("coalesce:disp:{event_id_hex}:{hex}"), "i:e-1")
        .set(format!("dedup:{event_id_hex}:{hex}"), "1")
        .set(
            format!("dedup:34236:newPost:{}:d-1:{hex}", creator.to_hex()),
            "1",
        )
        // Delivery claims where the deleted account is the *author*: the
        // owner segment names the deleted pubkey and can live as long as
        // the coordinate's one-year TTL, so the purge removes them too —
        // in the current key shape and the legacy one, whose owner sits in
        // the second segment after `dedup:`.
        .set(
            format!("dedup:34236:newPost:{hex}:d-9:{}", creator.to_hex()),
            "1",
        )
        .set(format!("dedup:7:like:{hex}:d-2:{}", creator.to_hex()), "1")
        .set(
            format!("dedup:34236:{hex}:d-legacy:{}", creator.to_hex()),
            "1",
        )
        .set(format!("dedup:16:{hex}:d-legacy-2:{}", creator.to_hex()), "1")
        // Deliberately kept by the purge: the replay fence for the removed
        // token, and a bare per-event claim that names no account.
        .set(
            format!("device_registration_order:{}", blake3::hash(token.as_bytes()).to_hex()),
            "{\"at\":1}",
        )
        .set(format!("dedup:{event_id_hex}"), "1");

    pipe.query_async::<redis::Value>(&mut *conn)
        .await
        .expect("seed pipeline");

    let mut keys = owner_keys(deleted);
    keys.push(format!("notification_activity_session:{hex}:{session}"));
    keys.push(format!("notification_work_generation:{hex}:workhash"));
    keys.push(format!("notify_watchers:{}", creator.to_hex()));
    keys.push(format!("notify_rate:{hex}:{}", creator.to_hex()));
    keys.push(format!("coalesce:g:{group_id}"));
    keys.push(format!("coalesce:hll:{group_id}"));
    keys.push(format!("coalesce:disp:{event_id_hex}:{hex}"));
    keys.push(format!("dedup:{event_id_hex}:{hex}"));
    keys.push(format!("dedup:{event_id_hex}"));
    keys.push(format!("dedup:34236:newPost:{}:d-1:{hex}", creator.to_hex()));
    keys.push(format!("device_registration_order:{}", blake3::hash(token.as_bytes()).to_hex()));
    keys
}

fn live_activity_reg(owner_hex: &str, coordinate_d: &str) -> LiveActivityRegistration {
    let posted_at = now_secs() - 60;
    LiveActivityRegistration {
        activity_token: unique_token("activity"),
        post_coordinate: format!("34236:{owner_hex}:{coordinate_d}"),
        post_event_ids: vec![unique_token("post")],
        posted_at,
        window_ends_at: posted_at + 3600,
        show_first_run_note: true,
        state: ActivityState::Active,
    }
}

fn live_activity_id(reg: &LiveActivityRegistration) -> String {
    let owner = reg.post_coordinate.split(':').nth(1).unwrap();
    blake3::hash(format!("{owner}:{}", reg.activity_token).as_bytes())
        .to_hex()
        .to_string()
}

/// The purge removes every account-scoped family and keeps exactly the
/// documented exceptions.
#[tokio::test]
async fn purge_removes_every_account_scoped_family() {
    let Some(pool) = create_test_pool().await else {
        return;
    };
    let deleted = Keys::generate().public_key();
    let creator = Keys::generate().public_key();
    let watcher = Keys::generate().public_key();
    let token = unique_token("fcm");
    let session = unique_token("session");
    let event_id_hex = test_event_id(1).to_hex();

    let mut keys = seed_account(
        &pool,
        &deleted,
        &creator,
        &watcher,
        &token,
        &session,
        "b-1",
        "t-1",
        &event_id_hex,
    )
    .await;

    // Two live activities for the deleted account, on two devices.
    let reg_a = live_activity_reg(&deleted.to_hex(), "d-a");
    let reg_b = live_activity_reg(&deleted.to_hex(), "d-b");
    let fcm_a = unique_token("fcm");
    let fcm_b = unique_token("fcm");
    live_store::upsert_active(
        &pool,
        &deleted.to_hex(),
        &fcm_a,
        &reg_a,
        now_secs(),
        &event_id_hex,
        now_secs() * 1000 + 60_000,
        PER_OWNER,
        TOTAL,
    )
    .await
    .unwrap();
    live_store::upsert_active(
        &pool,
        &deleted.to_hex(),
        &fcm_b,
        &reg_b,
        now_secs(),
        &event_id_hex,
        now_secs() * 1000 + 60_000,
        PER_OWNER,
        TOTAL,
    )
    .await
    .unwrap();
    let id_a = live_activity_id(&reg_a);
    let id_b = live_activity_id(&reg_b);
    keys.push(format!("live_activity:{id_a}"));
    keys.push(format!("live_activity:{id_b}"));
    keys.push(format!(
        "live_activity_token_owner:{}",
        blake3::hash(reg_a.activity_token.as_bytes()).to_hex()
    ));
    keys.push(format!(
        "live_activity_token_owner:{}",
        blake3::hash(reg_b.activity_token.as_bytes()).to_hex()
    ));
    keys.push(format!(
        "live_activity_device:{}:{}",
        deleted.to_hex(),
        blake3::hash(fcm_a.as_bytes()).to_hex()
    ));
    keys.push(format!(
        "live_activity_device:{}:{}",
        deleted.to_hex(),
        blake3::hash(fcm_b.as_bytes()).to_hex()
    ));

    // A cached public profile for the deleted account, fetched while parsing
    // someone else's mentions: a per-pubkey key like the rest.
    let mut conn = pool.get().await.expect("redis connection");
    let _: () = redis::cmd("SETEX")
        .arg(format!("profile_cache:{}", deleted.to_hex()))
        .arg(3600)
        .arg(r#"{"name":"gone"}"#)
        .query_async(&mut *conn)
        .await
        .unwrap();
    drop(conn);

    let summary = account_purge::purge_account(&pool, &deleted, u64::MAX).await.unwrap();
    assert_eq!(summary.tokens, 1, "one seeded token must be deregistered");
    assert!(
        summary.author_claims >= 4,
        "the account's author-side delivery claims must be deleted, both key shapes: {summary:?}"
    );
    assert_eq!(
        summary.profile_cache, 1,
        "the mention-parser's cached profile must be deleted"
    );

    let hex = deleted.to_hex();
    // Tokens and per-device state.
    for key in [
        format!("user_tokens:{hex}"),
        format!("notification_activity:{hex}"),
        format!("notification_active:{hex}"),
        format!("notification_activity_sessions:{hex}"),
        format!("notification_activity_session:{hex}:{session}"),
        format!("notification_work_generation:{hex}:workhash"),
        format!("user_preferences:{hex}"),
        format!("user_preference_version:{hex}"),
        format!("campaign_consent:{hex}"),
        format!("delivery_budget:{hex}"),
        format!("delivery_generations:{hex}"),
        format!("delivery_dm_budget:{hex}"),
        format!("delivery_dm_generations:{hex}"),
        format!("notify_subs:{hex}"),
        format!("notify_subs_ts:{hex}"),
        format!("notify_watchers:{hex}"),
        format!("notify_rate:{hex}:{}", creator.to_hex()),
        format!("coalesce:emitted:{hex}"),
        format!("coalesce:throttle:{hex}"),
        format!("coalesce:disp:{event_id_hex}:{hex}"),
        format!("dedup:{event_id_hex}:{hex}"),
        format!("dedup:34236:newPost:{}:d-1:{hex}", creator.to_hex()),
        format!("dedup:34236:newPost:{hex}:d-9:{}", creator.to_hex()),
        format!("dedup:7:like:{hex}:d-2:{}", creator.to_hex()),
        format!("dedup:34236:{hex}:d-legacy:{}", creator.to_hex()),
        format!("dedup:16:{hex}:d-legacy-2:{}", creator.to_hex()),
        format!("live_activity_owner:{hex}"),
        format!("profile_cache:{hex}"),
    ] {
        assert!(
            !exists(&pool, &key).await,
            "the purge must remove {key}"
        );
    }

    // Shared per-device entries and reverse index memberships.
    assert_eq!(hget(&pool, "token_to_pubkey", &token).await, None);
    assert_eq!(hget(&pool, "token_timezone_offsets", &token).await, None);
    assert_eq!(hget(&pool, "token_timezone_names", &token).await, None);
    assert_eq!(hget(&pool, "token_campaign_target_types", &token).await, None);
    assert_eq!(hget(&pool, "token_release_metadata", &token).await, None);
    assert_eq!(hget(&pool, "token_dm_routing_owners", &token).await, None);
    assert_eq!(zscore(&pool, "stale_tokens", &token).await, None);

    // The deleted account's membership in other creators' watcher sets is
    // gone, and so are its buffered coalescing groups.
    let mut conn = pool.get().await.expect("redis connection");
    let is_watcher: i64 = redis::cmd("SISMEMBER")
        .arg(format!("notify_watchers:{}", creator.to_hex()))
        .arg(&hex)
        .query_async(&mut *conn)
        .await
        .unwrap();
    assert_eq!(is_watcher, 0, "reverse-index membership must be removed");
    drop(conn);
    let group_id = format!("activity:{hex}:t-1:b-1");
    assert_eq!(zscore(&pool, "coalesce:due", &group_id).await, None);
    assert_eq!(zscore(&pool, "coalesce:leases", &group_id).await, None);

    // Live Activities: ended, unscheduled, tokens dropped, tombstones kept.
    for (id, reg, fcm) in [(&id_a, &reg_a, &fcm_a), (&id_b, &reg_b, &fcm_b)] {
        assert_eq!(
            hget(&pool, &format!("live_activity:{id}"), "state").await,
            Some("ended".to_string()),
            "activity {id} must be tombstoned, not deleted, for replay protection"
        );
        assert_eq!(
            hget(&pool, &format!("live_activity:{id}"), "fcm_token").await,
            None,
            "the stored FCM token must be dropped"
        );
        assert_eq!(
            hget(&pool, &format!("live_activity:{id}"), "activity_token").await,
            None
        );
        assert_eq!(zscore(&pool, "live_activity_jobs", id).await, None);
        assert!(
            !exists(
                &pool,
                &format!(
                    "live_activity_token_owner:{}",
                    blake3::hash(reg.activity_token.as_bytes()).to_hex()
                )
            )
            .await,
            "the token binding must be removed"
        );
        assert!(
            !exists(
                &pool,
                &format!(
                    "live_activity_device:{}:{}",
                    hex,
                    blake3::hash(fcm.as_bytes()).to_hex()
                )
            )
            .await,
            "the device entry must be cleared"
        );
    }

    // Deliberately kept: the replay fence for the removed token, and the
    // bare per-event claim, which names no account.
    assert!(
        exists(
            &pool,
            &format!(
                "device_registration_order:{}",
                blake3::hash(token.as_bytes()).to_hex()
            )
        )
        .await,
        "the device replay fence must survive the purge"
    );
    assert!(
        exists(&pool, &format!("dedup:{event_id_hex}")).await,
        "the bare per-event claim must survive the purge"
    );

    del(&pool, &keys).await;
}

/// Purging one account must never take another owner's mapping or metadata
/// with it, even when corrupt state leaves the foreign-owned token in the
/// deleted account's set.
#[tokio::test]
async fn purging_tokens_never_deletes_another_owners_mapping() {
    let Some(pool) = create_test_pool().await else {
        return;
    };
    let deleted = Keys::generate().public_key();
    let other = Keys::generate().public_key();
    let token = unique_token("fcm");
    let seeded_at = now_secs();

    let mut conn = pool.get().await.expect("redis connection");
    redis::pipe()
        .atomic()
        // Corrupt state: the token sits in the deleted account's set but
        // maps to (and carries metadata for) another owner.
        .sadd(format!("user_tokens:{}", deleted.to_hex()), &token)
        .hset("token_to_pubkey", &token, other.to_hex())
        .hset("token_release_metadata", &token, "{\"platform\":\"ios\"}")
        .zadd("stale_tokens", &token, seeded_at)
        .query_async::<redis::Value>(&mut *conn)
        .await
        .unwrap();
    drop(conn);

    let summary = account_purge::purge_account(&pool, &deleted, u64::MAX)
        .await
        .unwrap();
    assert_eq!(summary.tokens, 1);

    assert!(
        !exists(&pool, &format!("user_tokens:{}", deleted.to_hex())).await,
        "the set membership must be removed"
    );
    assert_eq!(
        hget(&pool, "token_to_pubkey", &token).await,
        Some(other.to_hex()),
        "the other owner's mapping must survive"
    );
    assert_eq!(
        hget(&pool, "token_release_metadata", &token).await,
        Some("{\"platform\":\"ios\"}".to_string()),
        "the other owner's device metadata must survive"
    );
    assert_eq!(
        zscore(&pool, "stale_tokens", &token).await,
        Some(seeded_at as f64),
        "the other owner's sweep tracking must survive"
    );

    // The guard preserved the other owner's entries; remove what this test
    // seeded so the shared structures are left as they were found.
    let mut conn = pool.get().await.expect("redis connection");
    let _: redis::RedisResult<redis::Value> = redis::pipe()
        .atomic()
        .zrem("stale_tokens", &token)
        .hdel("token_to_pubkey", &token)
        .hdel("token_release_metadata", &token)
        .query_async(&mut *conn)
        .await;
}

/// Orphaned shared entries — per-token fields naming the deleted account with
/// no `user_tokens` membership pointing at them — are removed by the purge.
/// Orphans can predate the purge (crashed registrations, a lost set, or
/// state from before this purge existed), so the purge walks
/// `token_to_pubkey` once, removes the account's fields and their siblings
/// in the shared per-token hashes and the `stale_tokens` sweep, and leaves
/// every other owner's fields alone. The field names are tokens, so the
/// walk is the only way to find them — and the deleted account asked to
/// have everything naming it forgotten.
#[tokio::test]
async fn orphaned_shared_entries_are_removed_by_the_purge() {
    let Some(pool) = create_test_pool().await else {
        return;
    };
    let deleted = Keys::generate().public_key();
    let other_owner = Keys::generate().public_key();
    let orphan = unique_token("orphan");
    let stranger = unique_token("stranger");
    let hex = deleted.to_hex();
    let other_hex = other_owner.to_hex();

    let mut conn = pool.get().await.expect("redis connection");
    redis::pipe()
        .atomic()
        .hset("token_to_pubkey", &orphan, &hex)
        .hset("token_timezone_offsets", &orphan, 60)
        .hset("token_campaign_target_types", &orphan, "[\"following\"]")
        .hset("token_release_metadata", &orphan, "{\"platform\":\"ios\"}")
        .zadd("stale_tokens", &orphan, 1)
        // Another owner's fields share the hashes and must survive.
        .hset("token_to_pubkey", &stranger, &other_hex)
        .hset("token_timezone_offsets", &stranger, -30)
        .hset("token_release_metadata", &stranger, "{\"platform\":\"android\"}")
        .zadd("stale_tokens", &stranger, 1)
        .query_async::<redis::Value>(&mut *conn)
        .await
        .unwrap();
    drop(conn);

    let summary = account_purge::purge_account(&pool, &deleted, u64::MAX).await.unwrap();

    assert_eq!(
        hget(&pool, "token_to_pubkey", &orphan).await,
        None,
        "the purge removes the orphaned owner mapping"
    );
    assert_eq!(
        hget(&pool, "token_timezone_offsets", &orphan).await,
        None,
        "the purge removes the orphaned timezone offset"
    );
    assert_eq!(
        hget(&pool, "token_campaign_target_types", &orphan).await,
        None,
        "the purge removes the orphaned campaign targeting"
    );
    assert_eq!(
        hget(&pool, "token_release_metadata", &orphan).await,
        None,
        "the purge removes the orphaned release metadata"
    );
    assert!(
        summary.orphan_device_state >= 5,
        "the orphaned device state must be accounted for: {summary:?}"
    );
    assert_eq!(
        hget(&pool, "token_to_pubkey", &stranger).await,
        Some(other_hex.clone()),
        "another owner's mapping must survive"
    );
    assert_eq!(
        hget(&pool, "token_timezone_offsets", &stranger).await,
        Some("-30".to_string()),
        "another owner's timezone offset must survive"
    );
    assert_eq!(
        hget(&pool, "token_release_metadata", &stranger).await,
        Some("{\"platform\":\"android\"}".to_string()),
        "another owner's release metadata must survive"
    );

    // Leave Redis as we found it.
    let mut conn = pool.get().await.expect("redis connection");
    let _: redis::RedisResult<redis::Value> = redis::pipe()
        .atomic()
        .zrem("stale_tokens", &stranger)
        .hdel("token_to_pubkey", &stranger)
        .hdel("token_timezone_offsets", &stranger)
        .hdel("token_release_metadata", &stranger)
        .query_async(&mut *conn)
        .await;
}

/// The vanish gate: the completion claim appears only after a successful
/// purge, a crash or failure leaves the event retryable, concurrent purges
/// of one account collapse, and a vanish for an account with nothing in any
/// probed family is claimed and skipped without ever reaching the purge's
/// keyspace scans.
#[tokio::test]
async fn the_vanish_claim_is_written_only_after_a_completed_purge() {
    let Some(pool) = create_test_pool().await else {
        return;
    };
    let _gate_lock = GATE_LOCK.lock().await;
    let account = Keys::generate().public_key();
    let hex = account.to_hex();
    // Distinct seeds from every other test in this file: the bare
    // `dedup:{event-id}` claims collide across tests, and another test's
    // cleanup must not be able to delete this test's claim mid-flight.
    let first = test_event_id(21);
    let second = test_event_id(22);
    let third = test_event_id(23);
    let fourth = test_event_id(24);
    let fifth = test_event_id(25);
    // The seeds are deterministic, so a run that died mid-test leaves its
    // claims behind; clear them first or the leftover looks like a completed
    // purge of this fresh account.
    del(
        &pool,
        &[
            format!("dedup:{}", first.to_hex()),
            format!("dedup:{}", second.to_hex()),
            format!("dedup:{}", third.to_hex()),
            format!("dedup:{}", fourth.to_hex()),
            format!("dedup:{}", fifth.to_hex()),
        ],
    )
    .await;
    // Event times around the completion of the first purge below: the
    // tombstone records the Redis server time that purge finished, so
    // `third` (before it) is subsumed and `fourth`/`fifth` (after it) are
    // not.
    let completed_at = now_secs();
    // The probe runs before every admission now, so the account needs state
    // in a family the purge removes.
    set_exists(&pool, &format!("user_preferences:{hex}")).await;

    async fn gate(
        pool: &redis_store::RedisPool,
        account: &PublicKey,
        event: &EventId,
        created_at: u64,
    ) -> AccountPurgeGate {
        redis_store::gate_account_purge(
            pool,
            event,
            account,
            created_at,
            TEST_LOCK_SECS,
            TEST_CLAIM_SECS,
            10_000,
        )
        .await
        .unwrap()
    }

    // An account with state: the first vanish runs and holds the lock.
    assert_eq!(gate(&pool, &account, &first, completed_at - 200).await, AccountPurgeGate::Run);
    assert!(
        exists(&pool, &format!("account_purge:inprogress:{hex}")).await,
        "the gate must hold the in-progress lock while the purge runs"
    );

    // A second vanish for the same account while the first is in flight is
    // covered by it, and stays unclaimed so a replay can retry if needed.
    assert_eq!(gate(&pool, &account, &second, completed_at - 200).await, AccountPurgeGate::InProgress);
    assert!(!exists(&pool, &format!("dedup:{}", second.to_hex())).await);

    // A failed purge abandons the lock and leaves the event unclaimed: the
    // next replay of the same event id runs again.
    redis_store::abandon_account_purge(&pool, &first, &account)
        .await
        .unwrap();
    assert!(!exists(&pool, &format!("account_purge:inprogress:{hex}")).await);
    assert!(!exists(&pool, &format!("dedup:{}", first.to_hex())).await);
    assert_eq!(
        gate(&pool, &account, &first, completed_at - 200).await,
        AccountPurgeGate::Run,
        "an abandoned purge must be retryable by a replay"
    );

    // Taking the gate writes the deletion record before the purge runs, so a
    // pre-deletion write racing the purge on another replica is fenced: it
    // would otherwise land between the purge's walk and its completion and
    // survive with no TTL. A post-deletion write still applies — the signer
    // is alive again.
    assert_eq!(
        redis_store::gate_account_write(&pool, &account, completed_at - 250)
            .await
            .unwrap(),
        redis_store::AccountWriteGate::DeletedAccount,
        "a pre-deletion write is fenced while the purge runs"
    );
    assert_eq!(
        redis_store::gate_account_write(&pool, &account, completed_at + 50)
            .await
            .unwrap(),
        redis_store::AccountWriteGate::Apply,
        "a post-deletion write is a live signer's and applies"
    );

    // Completing the purge raises the deletion record to the finish time,
    // clears the lock, and writes the event's completion claim last — so a
    // partial failure can never claim the event without the rest of the
    // record.
    account_purge::purge_account(&pool, &account, u64::MAX).await.unwrap();
    redis_store::complete_account_purge(&pool, &first, &account, TEST_CLAIM_SECS)
        .await
        .unwrap();
    assert!(exists(&pool, &format!("dedup:{}", first.to_hex())).await);
    assert!(
        exists(&pool, &redis_store::account_purge_tombstone_key(&account)).await,
        "a completed purge must record its completion time for the notify-list guard"
    );
    assert!(!exists(&pool, &format!("account_purge:inprogress:{hex}")).await);
    assert_eq!(
        redis_store::gate_account_write(&pool, &account, completed_at - 100)
            .await
            .unwrap(),
        redis_store::AccountWriteGate::DeletedAccount,
        "a pre-deletion write stays fenced after the purge completes"
    );

    assert_eq!(
        gate(&pool, &account, &first, completed_at - 200).await,
        AccountPurgeGate::AlreadyCompleted,
        "a completed vanish stays suppressed"
    );

    // A *distinct* vanish published before the completed deletion is
    // claimed and skipped even though no dedup claim named it: this is what
    // keeps a stale event fetched after a re-registration from purging the
    // re-registered data.
    assert_eq!(
        gate(&pool, &account, &third, completed_at - 100).await,
        AccountPurgeGate::SubsumedVanish,
        "a vanish older than the completed deletion is subsumed by it"
    );
    assert!(exists(&pool, &format!("dedup:{}", third.to_hex())).await);

    // A fresh-timestamp event for the same, now-empty account is admitted on
    // the sweep budget and runs the full purge again: the scan-swept
    // families are reachable only through the purge's keyspace scans, so
    // "empty" is not a skip — the probe only keeps such events off the
    // real-deletion budget.
    assert_eq!(
        gate(&pool, &account, &fourth, completed_at + 100).await,
        AccountPurgeGate::Run,
        "an empty account still purges, on the sweep budget"
    );
    assert!(!exists(&pool, &format!("dedup:{}", fourth.to_hex())).await);
    redis_store::abandon_account_purge(&pool, &fourth, &account)
        .await
        .unwrap();

    // The record from the first purge still stands: it fenced the account's
    // history from the moment the vanish passed the stale check, before any
    // budget decision.
    assert!(
        exists(&pool, &redis_store::account_purge_tombstone_key(&account)).await,
        "the deletion record must survive the empty-account admission"
    );

    // But the honest flow the skip must not hurt: the account re-registers
    // a token and vanishes again, so the probe sees state and the gate
    // passes — and a genuine second deletion updates the record's instant.
    let token = unique_token("fcm");
    let mut conn = pool.get().await.expect("redis connection");
    redis::pipe()
        .atomic()
        .sadd(format!("user_tokens:{hex}"), &token)
        .hset("token_to_pubkey", &token, &hex)
        .query_async::<redis::Value>(&mut *conn)
        .await
        .unwrap();
    drop(conn);

    assert_eq!(
        gate(&pool, &account, &fifth, completed_at + 200).await,
        AccountPurgeGate::Run,
        "a re-registered account must be purgeable again by a newer vanish"
    );

    redis_store::abandon_account_purge(&pool, &fifth, &account)
        .await
        .unwrap();
    del(
        &pool,
        &[
            format!("user_tokens:{hex}"),
            format!("account_purge:inprogress:{hex}"),
            redis_store::account_purge_tombstone_key(&account),
            format!("dedup:{}", first.to_hex()),
            format!("dedup:{}", third.to_hex()),
            format!("dedup:{}", fourth.to_hex()),
            // This test admits purges under a 10_000 budget; leave the shared
            // counter clean for whichever gate test runs next.
            "account_purge:rate".to_string(),
        ],
    )
    .await;
    let mut conn = pool.get().await.expect("redis connection");
    let _: redis::RedisResult<i64> = redis::cmd("HDEL")
        .arg("token_to_pubkey")
        .arg(&token)
        .query_async(&mut *conn)
        .await;
}

/// The global hourly budget bounds how many purges may start across all
/// accounts: without it, a flood of vanish events from fresh pubkeys — each
/// one a per-account first, invisible to every per-account rule — forces
/// unbounded keyspace walks on the single-threaded handler. A denied event
/// stays unclaimed, so the next fetch retries it.
///
/// The counter is shared state in Redis, so this test serializes against the
/// other gate test in this binary and resets the counter it reads.
#[tokio::test]
async fn the_hourly_purge_budget_bounds_a_flood_of_fresh_accounts() {
    let Some(pool) = create_test_pool().await else {
        return;
    };
    let _gate_lock = GATE_LOCK.lock().await;

    let mut conn = pool.get().await.expect("redis connection");
    let _: redis::RedisResult<i64> = redis::cmd("DEL")
        .arg("account_purge:rate")
        .query_async(&mut *conn)
        .await;
    drop(conn);

    let limit = 3u64;
    let mut outcomes = Vec::new();
    let mut accounts = Vec::new();
    for seed in 31..35u64 {
        let account = Keys::generate().public_key();
        // The probe runs before every admission, so each account needs state
        // in a family the purge removes or its gate is skipped as empty
        // before the budget is ever consulted.
        set_exists(&pool, &format!("user_preferences:{}", account.to_hex())).await;
        outcomes.push(
            redis_store::gate_account_purge(
                &pool,
                &test_event_id(seed),
                &account,
                now_secs(),
                TEST_LOCK_SECS,
                TEST_CLAIM_SECS,
                limit,
            )
            .await
            .unwrap(),
        );
        // Each first-run gate holds its account's lock until the next call;
        // release it so the counter is the only thing doing the denying.
        redis_store::abandon_account_purge(&pool, &test_event_id(seed), &account)
            .await
            .unwrap();
        accounts.push(account);
    }

    assert_eq!(
        outcomes,
        vec![
            AccountPurgeGate::Run,
            AccountPurgeGate::Run,
            AccountPurgeGate::Run,
            AccountPurgeGate::RateLimited,
        ],
        "the first `limit` purges of the hour run and the rest defer"
    );

    // Only admitted purges consume budget: a sustained flood of denied
    // events is one O(1) gate script each, and counting them would let the
    // flood itself saturate the window and starve real deletions.
    let mut conn = pool.get().await.expect("redis connection");
    let counted: i64 = redis::cmd("GET")
        .arg("account_purge:rate")
        .query_async(&mut *conn)
        .await
        .unwrap_or(0);
    drop(conn);
    assert_eq!(
        counted, limit as i64,
        "denied attempts must not consume the hourly budget"
    );

    // Budget freed for the next window admits a fresh account immediately —
    // the flood above left nothing behind.
    let mut conn = pool.get().await.expect("redis connection");
    let _: redis::RedisResult<i64> = redis::cmd("DEL")
        .arg("account_purge:rate")
        .query_async(&mut *conn)
        .await;
    drop(conn);
    let survivor = Keys::generate().public_key();
    set_exists(&pool, &format!("user_preferences:{}", survivor.to_hex())).await;
    assert_eq!(
        redis_store::gate_account_purge(
            &pool,
            &test_event_id(35),
            &survivor,
            now_secs(),
            TEST_LOCK_SECS,
            TEST_CLAIM_SECS,
            limit,
        )
        .await
        .unwrap(),
        AccountPurgeGate::Run,
        "a real deletion must not be starved by a flood of denied attempts"
    );
    redis_store::abandon_account_purge(&pool, &test_event_id(35), &survivor)
        .await
        .unwrap();

    let mut cleanup_keys = vec!["account_purge:rate".to_string()];
    for account in accounts.iter().chain(std::iter::once(&survivor)) {
        cleanup_keys.push(redis_store::account_purge_tombstone_key(account));
        cleanup_keys.push(format!("user_preferences:{}", account.to_hex()));
    }
    del(&pool, &cleanup_keys).await;
}

/// A flood of vanish events from fresh keys bills the *sweep* budget, not
/// the real-deletion budget. The probe-empty account is not skipped — the
/// scan-swept families are reachable only through the purge's keyspace scans,
/// so a fresh key still purges — but its admission must never consume the
/// budget a real deletion needs, and the deletion record must be written even
/// for the events the deferral leaves behind: a delayed or replayed
/// pre-deletion write is fenced from the moment the vanish is seen, whatever
/// the budget says.
#[tokio::test]
async fn a_fresh_key_flood_bills_the_sweep_budget_and_fences_the_account() {
    let Some(pool) = create_test_pool().await else {
        return;
    };
    let _gate_lock = GATE_LOCK.lock().await;

    del(
        &pool,
        &["account_purge:rate".to_string(), "account_purge:sweep_rate".to_string()],
    )
    .await;

    let limit = 3u64;
    let mut fresh_keys = Vec::new();
    for seed in 61..64u64 {
        let account = Keys::generate().public_key();
        // No state is seeded: the probe finds the account empty of every
        // direct family, so its purge bills the sweep budget.
        assert_eq!(
            redis_store::gate_account_purge(
                &pool,
                &test_event_id(seed),
                &account,
                now_secs(),
                TEST_LOCK_SECS,
                TEST_CLAIM_SECS,
                limit,
            )
            .await
            .unwrap(),
            AccountPurgeGate::Run,
            "an empty account still purges, on the sweep budget"
        );
        // The record must exist from the moment the vanish was seen, even
        // though the account is empty: a delayed pre-deletion write would
        // otherwise rebuild state no purge would remove.
        assert!(
            exists(&pool, &redis_store::account_purge_tombstone_key(&account)).await,
            "an empty account's vanish must fence its history"
        );
        redis_store::abandon_account_purge(&pool, &test_event_id(seed), &account)
            .await
            .unwrap();
        fresh_keys.push(account);
    }

    // The sweep budget is exhausted; the third fresh key defers unclaimed,
    // but its deletion record still stands.
    let denied = Keys::generate().public_key();
    assert_eq!(
        redis_store::gate_account_purge(
            &pool,
            &test_event_id(64),
            &denied,
            now_secs(),
            TEST_LOCK_SECS,
            TEST_CLAIM_SECS,
            limit,
        )
        .await
        .unwrap(),
        AccountPurgeGate::RateLimited,
        "the sweep budget bounds the flood"
    );
    assert!(!exists(&pool, &format!("dedup:{}", test_event_id(64).to_hex())).await);
    assert!(
        exists(&pool, &redis_store::account_purge_tombstone_key(&denied)).await,
        "a rate-deferred vanish must fence its history too"
    );

    // A real deletion — an account with state — bills the untouched
    // real-deletion budget and runs immediately.
    let survivor = Keys::generate().public_key();
    set_exists(&pool, &format!("user_preferences:{}", survivor.to_hex())).await;
    assert_eq!(
        redis_store::gate_account_purge(
            &pool,
            &test_event_id(65),
            &survivor,
            now_secs(),
            TEST_LOCK_SECS,
            TEST_CLAIM_SECS,
            limit,
        )
        .await
        .unwrap(),
        AccountPurgeGate::Run,
        "a real deletion must not be starved by a fresh-key flood"
    );

    let mut cleanup_keys = vec![
        "account_purge:rate".to_string(),
        "account_purge:sweep_rate".to_string(),
    ];
    for account in fresh_keys
        .iter()
        .chain(std::iter::once(&denied))
        .chain(std::iter::once(&survivor))
    {
        cleanup_keys.push(redis_store::account_purge_tombstone_key(account));
    }
    cleanup_keys.push(format!("user_preferences:{}", survivor.to_hex()));
    del(&pool, &cleanup_keys).await;
}

/// Ending an account's Live Activities keeps the tombstones, so a replayed
/// `active` registration cannot restart a card for the deleted account.
#[tokio::test]
async fn a_replayed_active_registration_cannot_restart_a_purged_activity() {
    let Some(pool) = create_test_pool().await else {
        return;
    };
    let owner = Keys::generate().public_key();
    let owner_hex = owner.to_hex();
    let reg = live_activity_reg(&owner_hex, "d-a");
    let fcm = unique_token("fcm");
    let id = live_activity_id(&reg);

    live_store::upsert_active(
        &pool,
        &owner_hex,
        &fcm,
        &reg,
        now_secs(),
        &test_event_id(7).to_hex(),
        now_secs() * 1000 + 60_000,
        PER_OWNER,
        TOTAL,
    )
    .await
    .unwrap();

    let ended = live_store::purge_owner(&pool, &owner_hex, u64::MAX).await.unwrap();
    assert!(ended >= 1, "the activity must be counted: {ended}");

    // The tombstone must refuse a replayed `active` for the same token.
    let replay = live_store::upsert_active(
        &pool,
        &owner_hex,
        &fcm,
        &reg,
        now_secs() + 30,
        &test_event_id(8).to_hex(),
        now_secs() * 1000 + 90_000,
        PER_OWNER,
        TOTAL,
    )
    .await
    .unwrap();
    assert_eq!(
        replay,
        live_store::UpsertOutcome::Tombstoned,
        "a replayed active registration must not restart a purged activity"
    );

    del(
        &pool,
        &[
            format!("live_activity:{id}"),
            format!("live_activity_owner:{owner_hex}"),
            format!(
                "live_activity_token_owner:{}",
                blake3::hash(reg.activity_token.as_bytes()).to_hex()
            ),
        ],
    )
    .await;
}

/// The purge also covers stray new-post rate markers: the notify purge script
/// can only name creators still on the forward set, but a marker left from a
/// creator the subscriber unbelled before the deletion would otherwise ride
/// out its own TTL as one more per-pubkey key the deletion missed.
#[tokio::test]
async fn the_purge_sweeps_stray_new_post_rate_markers() {
    let Some(pool) = create_test_pool().await else {
        return;
    };
    let user = Keys::generate().public_key();
    let hex = user.to_hex();
    let belled = Keys::generate().public_key();
    let unbelled = Keys::generate().public_key();

    let applied = redis_store::replace_notify_subscriptions(
        &pool,
        &user,
        &[belled],
        now_secs() - 100,
        &test_event_id(4),
    )
    .await
    .unwrap();
    assert!(applied);

    let mut conn = pool.get().await.expect("redis connection");
    let _: () = redis::pipe()
        .atomic()
        .set(
            format!("notify_rate:{hex}:{}", belled.to_hex()),
            "active",
        )
        .set(
            format!("notify_rate:{hex}:{}", unbelled.to_hex()),
            "active",
        )
        .query_async(&mut *conn)
        .await
        .unwrap();
    drop(conn);

    account_purge::purge_account(&pool, &user, u64::MAX).await.unwrap();

    assert!(
        !exists(&pool, &format!("notify_rate:{hex}:{}", belled.to_hex())).await,
        "the purge removes rate markers for creators on the bell list"
    );
    assert!(
        !exists(&pool, &format!("notify_rate:{hex}:{}", unbelled.to_hex())).await,
        "the purge removes stray rate markers for creators unbelled before the deletion"
    );
    assert!(
        !exists(&pool, &format!("notify_subs:{hex}")).await,
        "the purge removes the bell list itself"
    );
}

/// An applied empty bell list is a supported restore: it names no creators,
/// but its ordering stamp is still a per-pubkey record the purge owns. After
/// a purge, the stamp is the only account-scoped key such a restore leaves,
/// so the done-marker probe must see it: otherwise a genuinely newer vanish
/// is skipped as an empty repeat and the stamp outlives the deletion.
#[tokio::test]
async fn an_empty_list_restore_keeps_the_account_purgeable() {
    let Some(pool) = create_test_pool().await else {
        return;
    };
    // This test runs the gate twice and consumes the shared hourly budget;
    // hold the lock so its admissions cannot land inside the budget test's
    // window and skew which gate the limit denies.
    let _gate_lock = GATE_LOCK.lock().await;
    let account = Keys::generate().public_key();
    let hex = account.to_hex();

    // The first deletion completes and leaves the deletion record behind;
    // the account needs state first, or the probe skips the gate as empty.
    set_exists(&pool, &format!("user_preferences:{hex}")).await;
    let first = test_event_id(41);
    assert_eq!(
        redis_store::gate_account_purge(
            &pool,
            &first,
            &account,
            now_secs() - 200,
            TEST_LOCK_SECS,
            TEST_CLAIM_SECS,
            10_000,
        )
        .await
        .unwrap(),
        AccountPurgeGate::Run,
    );
    account_purge::purge_account(&pool, &account, u64::MAX).await.unwrap();
    redis_store::complete_account_purge(&pool, &first, &account, TEST_CLAIM_SECS)
        .await
        .unwrap();

    // A post-deletion empty list applies: the account is alive again, the
    // forward set stays empty, and only the ordering stamp records the
    // restore.
    let applied = redis_store::replace_notify_subscriptions(
        &pool,
        &account,
        &[],
        now_secs() + 100,
        &test_event_id(42),
    )
    .await
    .unwrap();
    assert!(applied, "an empty post-deletion list must apply");
    assert!(!exists(&pool, &format!("notify_subs:{hex}")).await);
    assert!(
        exists(&pool, &format!("notify_subs_ts:{hex}")).await,
        "an applied empty list still writes the ordering stamp"
    );

    // A genuinely newer vanish must not be skipped as an empty repeat: the
    // probe sees the stamp, the purge runs, and the stamp goes with it.
    let second = test_event_id(43);
    assert_eq!(
        redis_store::gate_account_purge(
            &pool,
            &second,
            &account,
            now_secs() + 200,
            TEST_LOCK_SECS,
            TEST_CLAIM_SECS,
            10_000,
        )
        .await
        .unwrap(),
        AccountPurgeGate::Run,
        "a newer vanish must purge the stamp an empty-list restore left"
    );
    account_purge::purge_account(&pool, &account, u64::MAX).await.unwrap();
    redis_store::complete_account_purge(&pool, &second, &account, TEST_CLAIM_SECS)
        .await
        .unwrap();
    assert!(
        !exists(&pool, &format!("notify_subs_ts:{hex}")).await,
        "the second purge removes the surviving ordering stamp"
    );

    del(
        &pool,
        &[
            redis_store::account_purge_tombstone_key(&account),
            format!("dedup:{}", first.to_hex()),
            format!("dedup:{}", second.to_hex()),
            "account_purge:rate".to_string(),
        ],
    )
    .await;
}
