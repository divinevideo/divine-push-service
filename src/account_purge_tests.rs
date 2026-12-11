//! Redis round-trip tests for the NIP-62 account-deletion purge.
//!
//! Covers the whole purge (`account_purge::purge_account`), the Live
//! Activity leg, the vanish claim gate in `redis_store`, and the boundaries
//! the purge deliberately keeps. Every test uses freshly generated pubkeys
//! and tokens, so tests can run in parallel against one Redis, and global
//! structures (`stale_tokens`, `coalesce:due`, `live_activity_jobs`) are
//! only ever touched through per-test-unique members.
//!
//! These tests import the purge APIs this change introduces, so they live
//! in-crate under `#[cfg(test)]` rather than in `tests/`: the parent
//! verification that demonstrates the fix behaviorally overlays only
//! `tests/`, and every overlaid file must compile against the base commit,
//! so the base-compatible behavioral tests there can run and fail on the
//! missing behavior instead of failing to build.

use crate::account_purge;
use crate::live_activity::payload::{ActivityState, LiveActivityRegistration};
use crate::live_activity::store as live_store;
use crate::redis_store::{self, AccountPurgeGate, RedisPool, PURGE_GATE_TEST_LOCK};
use crate::series::SeriesCoordinate;
use nostr_sdk::prelude::*;
use std::time::{SystemTime, UNIX_EPOCH};

/// Parse a canonical `30005:<creator>:<d-tag>` coordinate for the
/// storage-layer tests that exercise the series bells.
fn series_coordinate(coordinate: &str) -> SeriesCoordinate {
    SeriesCoordinate::parse(coordinate).expect("canonical series coordinate")
}

/// Claim TTL long enough to observe, short enough to leave nothing behind.
const TEST_CLAIM_SECS: u64 = 60;
/// Lock TTL for gate tests; any positive value exercises the flow.
const TEST_LOCK_SECS: u64 = 30;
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

/// Seed a key with a specific value, for records whose value is read back —
/// the deletion record's recorded instant above all.
async fn set_value(pool: &RedisPool, key: &str, value: &str) {
    let mut conn = pool.get().await.expect("redis connection");
    let _: redis::RedisResult<()> = redis::cmd("SET")
        .arg(key)
        .arg(value)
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
    let _: redis::RedisResult<i64> = redis::cmd("DEL").arg(keys).query_async(&mut *conn).await;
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
        format!("notify_series_subs:{hex}"),
        format!("mute_list:{hex}"),
        format!("mute_list_ts:{hex}"),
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
        .zadd(
            format!("notification_active:{hex}"),
            "sess",
            now_secs() + 60,
        )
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
        .set(format!("notify_rate:{hex}:{}", creator.to_hex()), "1")
        .sadd(format!("notify_watchers:{hex}"), watcher.to_hex())
        // Series bells: the account belled one of the creator's series, and
        // authored a series of its own with `watcher` subscribed — the
        // three shapes `notify_series_*` stores, seeded directly because
        // their writer rides the notify-list apply.
        .sadd(
            format!("notify_series_subs:{hex}"),
            format!("30005:{}:d-series", creator.to_hex()),
        )
        .sadd(
            format!("notify_series_watchers:30005:{}:d-series", creator.to_hex()),
            &hex,
        )
        .sadd(
            format!("notify_series_watchers:30005:{}:d-series", creator.to_hex()),
            watcher.to_hex(),
        )
        .sadd(
            format!("notify_series_watchers:30005:{hex}:d-own"),
            watcher.to_hex(),
        )
        // The account's own mute list, and another account's that names it.
        .sadd(
            format!("mute_list:{hex}"),
            crate::mute_list::actor_hash(&creator.to_hex()),
        )
        .set(format!("mute_list_ts:{hex}"), "1:abc")
        .sadd(
            format!("mute_list:{}", watcher.to_hex()),
            crate::mute_list::actor_hash(&hex),
        )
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
        .set(
            format!("dedup:16:{hex}:d-legacy-2:{}", creator.to_hex()),
            "1",
        )
        // Another author's video claim whose *d-tag* equals the deleted
        // pubkey: the glob shapes this walk used to match would have
        // deleted it, taking another author's delivery record with it.
        // The purge's key parse must keep it.
        .set(
            format!(
                "dedup:34236:newPost:{}:{hex}:{}",
                creator.to_hex(),
                creator.to_hex()
            ),
            "1",
        )
        // Deliberately kept by the purge: the replay fence for the removed
        // token, and a bare per-event claim that names no account.
        .set(
            format!(
                "device_registration_order:{}",
                blake3::hash(token.as_bytes()).to_hex()
            ),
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
    keys.push(format!(
        "notify_series_watchers:30005:{}:d-series",
        creator.to_hex()
    ));
    keys.push(format!("notify_series_watchers:30005:{hex}:d-own"));
    keys.push(format!("mute_list:{}", watcher.to_hex()));
    keys.push(format!("coalesce:g:{group_id}"));
    keys.push(format!("coalesce:hll:{group_id}"));
    keys.push(format!("coalesce:disp:{event_id_hex}:{hex}"));
    keys.push(format!("dedup:{event_id_hex}:{hex}"));
    keys.push(format!("dedup:{event_id_hex}"));
    keys.push(format!(
        "dedup:34236:newPost:{}:d-1:{hex}",
        creator.to_hex()
    ));
    keys.push(format!(
        "dedup:34236:newPost:{}:{hex}:{}",
        creator.to_hex(),
        creator.to_hex()
    ));
    keys.push(format!(
        "device_registration_order:{}",
        blake3::hash(token.as_bytes()).to_hex()
    ));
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

    // The contact-alert families: registered and revoked DM push tickets
    // with their ordering stamps and the permanent contact stop, plus the
    // contact delivery class's reservations and one open per-ticket
    // decision window. All per-pubkey state, so all in scope for the purge.
    let hex = deleted.to_hex();
    let mut conn = pool.get().await.expect("redis connection");
    let _: () = redis::pipe()
        .atomic()
        .sadd(format!("dm_ticket_hashes:{hex}"), "tickethash-active")
        .set(
            format!("dm_ticket_hashes_version:{hex}"),
            format!("{:020}:aabbcc", now_secs()),
        )
        .sadd(format!("dm_ticket_revoked_hashes:{hex}"), "tickethash-gone")
        .set(
            format!("dm_ticket_revoked_hashes_version:{hex}"),
            format!("{:020}:ccddee", now_secs()),
        )
        .set(format!("dm_ticket_limit_reached:{hex}"), "1")
        .zadd(
            format!("delivery_contact_budget:{hex}"),
            "identity-1",
            now_secs(),
        )
        .hset(
            format!("delivery_contact_generations:{hex}"),
            "identity-1",
            "1",
        )
        .set_ex(
            format!("delivery_contact_window:{hex}:pseudonym-1"),
            "identity-1",
            3600,
        )
        .query_async(&mut *conn)
        .await
        .unwrap();
    drop(conn);

    let summary = account_purge::purge_account(&pool, &deleted, u64::MAX)
        .await
        .unwrap();
    assert_eq!(summary.tokens, 1, "one seeded token must be deregistered");
    assert!(
        summary.author_claims >= 4,
        "the account's author-side delivery claims must be deleted, both key shapes: {summary:?}"
    );
    assert_eq!(
        summary.profile_cache, 1,
        "the mention-parser's cached profile must be deleted"
    );
    assert_eq!(
        summary.preferences, 8,
        "the preference, consent and DM-ticket keys must be deleted: {summary:?}"
    );
    assert_eq!(
        summary.delivery_state, 7,
        "every delivery class's reservations must be deleted, the contact window included: {summary:?}"
    );
    assert!(
        summary.subscriptions >= 7,
        "the bell and series-bell keys and memberships must be removed: {summary:?}"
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
        format!("delivery_contact_budget:{hex}"),
        format!("delivery_contact_generations:{hex}"),
        format!("delivery_contact_window:{hex}:pseudonym-1"),
        format!("dm_ticket_hashes:{hex}"),
        format!("dm_ticket_hashes_version:{hex}"),
        format!("dm_ticket_revoked_hashes:{hex}"),
        format!("dm_ticket_revoked_hashes_version:{hex}"),
        format!("dm_ticket_limit_reached:{hex}"),
        format!("notify_subs:{hex}"),
        format!("notify_subs_ts:{hex}"),
        format!("notify_watchers:{hex}"),
        format!("notify_series_subs:{hex}"),
        format!("notify_series_watchers:30005:{hex}:d-own"),
        format!("notify_rate:{hex}:{}", creator.to_hex()),
        format!("mute_list:{hex}"),
        format!("mute_list_ts:{hex}"),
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
        assert!(!exists(&pool, &key).await, "the purge must remove {key}");
    }

    // Shared per-device entries and reverse index memberships.
    assert_eq!(hget(&pool, "token_to_pubkey", &token).await, None);
    assert_eq!(hget(&pool, "token_timezone_offsets", &token).await, None);
    assert_eq!(hget(&pool, "token_timezone_names", &token).await, None);
    assert_eq!(
        hget(&pool, "token_campaign_target_types", &token).await,
        None
    );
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
    // The series bells went with the bell list: the account's series
    // forward set, its membership in the creator's series watcher set, and
    // the watcher set of the series it authored. Another subscriber of the
    // same series keeps its membership.
    let series_coordinate = format!("30005:{}:d-series", creator.to_hex());
    let mut conn = pool.get().await.expect("redis connection");
    let (user_series_member, watcher_series_member): (i64, i64) = redis::pipe()
        .atomic()
        .sismember(format!("notify_series_watchers:{series_coordinate}"), &hex)
        .sismember(
            format!("notify_series_watchers:{series_coordinate}"),
            watcher.to_hex(),
        )
        .query_async(&mut *conn)
        .await
        .unwrap();
    drop(conn);
    assert_eq!(
        user_series_member, 0,
        "the deleted account's series watcher membership must be removed"
    );
    assert_eq!(
        watcher_series_member, 1,
        "another subscriber's series membership must survive the purge"
    );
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

    // Deliberately kept: the replay fence for the removed token, the
    // bare per-event claim, which names no account, and another author's
    // video claim whose d-tag merely equals the deleted pubkey — the
    // owner segment alone decides authorship.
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
    // Someone else's decision to mute the deleted account is theirs.
    assert!(
        exists(&pool, &format!("mute_list:{}", watcher.to_hex())).await,
        "another account's mute list must survive the purge"
    );
    assert!(
        exists(
            &pool,
            &format!(
                "dedup:34236:newPost:{}:{hex}:{}",
                creator.to_hex(),
                creator.to_hex()
            )
        )
        .await,
        "another author's video claim with the pubkey as d-tag must survive"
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

/// A device registered *after* the vanish is newer state — a restore a
/// historical vanish fetched late must not delete — and the whole purge has
/// to respect that: the token walk makes the keep-or-remove decision inside
/// the same atomic script that removes (a post-vanish re-registration
/// landing between a fence read and the removal would otherwise be deleted
/// even though the device-control script admitted it), and the orphan walk
/// re-checks current set membership before touching the shared per-token
/// mappings, or it would delete the kept token's `token_to_pubkey` entry and
/// strand a half-registered device that no deregistration or inactivity
/// sweep can find.
#[tokio::test]
async fn a_device_registered_after_the_vanish_survives_the_purge() {
    let Some(pool) = create_test_pool().await else {
        return;
    };
    let deleted = Keys::generate().public_key();
    let hex = deleted.to_hex();
    let old_token = unique_token("fcm");
    let kept_token = unique_token("fcm");
    let orphan = unique_token("orphan");
    let vanish_at = now_secs() - 1000;
    let registered_after = now_secs() - 50;

    let mut conn = pool.get().await.expect("redis connection");
    redis::pipe()
        .atomic()
        // A device registered before the vanish: removable state.
        .sadd(format!("user_tokens:{hex}"), &old_token)
        .zadd("stale_tokens", &old_token, now_secs())
        .hset("token_to_pubkey", &old_token, &hex)
        .hset("token_timezone_offsets", &old_token, 60)
        // A device registered after the vanish: a restore. It sits in the
        // set with its shared mappings and a registration fence stamped
        // after the vanish, exactly as the live device-control script
        // leaves it.
        .sadd(format!("user_tokens:{hex}"), &kept_token)
        .zadd("stale_tokens", &kept_token, now_secs())
        .hset("token_to_pubkey", &kept_token, &hex)
        .hset("token_timezone_offsets", &kept_token, 120)
        .hset("token_timezone_names", &kept_token, "Europe/Berlin")
        .hset("token_campaign_target_types", &kept_token, "[\"campaign\"]")
        .hset(
            "token_release_metadata",
            &kept_token,
            "{\"platform\":\"ios\"}",
        )
        .hset("token_dm_routing_owners", &kept_token, &hex)
        .set(
            format!(
                "device_registration_order:{}",
                blake3::hash(kept_token.as_bytes()).to_hex()
            ),
            serde_json::json!({
                "at": format!("{registered_after:020}"),
                "id": test_event_id(91).to_hex(),
                "owner": hex,
                "operation": "register",
            })
            .to_string(),
        )
        // A genuine orphan: shared mappings with no set membership at all.
        .hset("token_to_pubkey", &orphan, &hex)
        .hset("token_timezone_offsets", &orphan, 30)
        .zadd("stale_tokens", &orphan, now_secs())
        .query_async::<redis::Value>(&mut *conn)
        .await
        .unwrap();
    drop(conn);

    let summary = account_purge::purge_account(&pool, &deleted, vanish_at)
        .await
        .unwrap();
    assert_eq!(
        summary.tokens, 1,
        "only the pre-vanish device is deregistered: {summary:?}"
    );

    // The kept device is fully intact: set membership, ownership mapping,
    // timezone, campaign and release metadata, DM routing and sweep tracking
    // — no half-registered residue.
    let mut conn = pool.get().await.expect("redis connection");
    let kept_member: i64 = redis::cmd("SISMEMBER")
        .arg(format!("user_tokens:{hex}"))
        .arg(&kept_token)
        .query_async(&mut *conn)
        .await
        .unwrap();
    assert_eq!(
        kept_member, 1,
        "the restored device keeps its set membership"
    );
    drop(conn);
    assert_eq!(
        hget(&pool, "token_to_pubkey", &kept_token).await,
        Some(hex.clone()),
        "the restored device keeps its ownership mapping"
    );
    assert_eq!(
        hget(&pool, "token_timezone_offsets", &kept_token).await,
        Some("120".to_string()),
        "the restored device keeps its timezone offset"
    );
    assert_eq!(
        hget(&pool, "token_timezone_names", &kept_token).await,
        Some("Europe/Berlin".to_string()),
        "the restored device keeps its timezone name"
    );
    assert_eq!(
        hget(&pool, "token_campaign_target_types", &kept_token).await,
        Some("[\"campaign\"]".to_string()),
        "the restored device keeps its campaign targeting"
    );
    assert_eq!(
        hget(&pool, "token_release_metadata", &kept_token).await,
        Some("{\"platform\":\"ios\"}".to_string()),
        "the restored device keeps its release metadata"
    );
    assert_eq!(
        hget(&pool, "token_dm_routing_owners", &kept_token).await,
        Some(hex.clone()),
        "the restored device keeps its DM routing owner"
    );
    assert!(
        zscore(&pool, "stale_tokens", &kept_token).await.is_some(),
        "the restored device keeps its sweep tracking"
    );

    // The pre-vanish device and the true orphan are gone.
    assert_eq!(hget(&pool, "token_to_pubkey", &old_token).await, None);
    assert_eq!(
        hget(&pool, "token_timezone_offsets", &old_token).await,
        None
    );
    assert_eq!(hget(&pool, "token_to_pubkey", &orphan).await, None);
    assert_eq!(hget(&pool, "token_timezone_offsets", &orphan).await, None);
    assert!(
        zscore(&pool, "stale_tokens", &old_token).await.is_none(),
        "the removed device leaves the sweep"
    );
    let mut conn = pool.get().await.expect("redis connection");
    let old_member: i64 = redis::cmd("SISMEMBER")
        .arg(format!("user_tokens:{hex}"))
        .arg(&old_token)
        .query_async(&mut *conn)
        .await
        .unwrap();
    drop(conn);
    assert_eq!(
        old_member, 0,
        "the pre-vanish device is gone from the set the restore still occupies"
    );

    // Leave Redis as we found it.
    let mut conn = pool.get().await.expect("redis connection");
    let _: redis::RedisResult<redis::Value> = redis::pipe()
        .atomic()
        .zrem("stale_tokens", &kept_token)
        .hdel("token_to_pubkey", &kept_token)
        .hdel("token_timezone_offsets", &kept_token)
        .hdel("token_timezone_names", &kept_token)
        .hdel("token_campaign_target_types", &kept_token)
        .hdel("token_release_metadata", &kept_token)
        .hdel("token_dm_routing_owners", &kept_token)
        .del(format!(
            "device_registration_order:{}",
            blake3::hash(kept_token.as_bytes()).to_hex()
        ))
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
        .hset(
            "token_release_metadata",
            &stranger,
            "{\"platform\":\"android\"}",
        )
        .zadd("stale_tokens", &stranger, 1)
        .query_async::<redis::Value>(&mut *conn)
        .await
        .unwrap();
    drop(conn);

    let summary = account_purge::purge_account(&pool, &deleted, u64::MAX)
        .await
        .unwrap();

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
    let _gate_lock = PURGE_GATE_TEST_LOCK.lock().await;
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
    assert_eq!(
        gate(&pool, &account, &first, completed_at - 200).await,
        AccountPurgeGate::Run
    );
    assert!(
        exists(&pool, &format!("account_purge:inprogress:{hex}")).await,
        "the gate must hold the in-progress lock while the purge runs"
    );

    // A second vanish for the same account while the first is in flight is
    // covered by it, and stays unclaimed so a replay can retry if needed.
    assert_eq!(
        gate(&pool, &account, &second, completed_at - 200).await,
        AccountPurgeGate::InProgress
    );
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
    account_purge::purge_account(&pool, &account, u64::MAX)
        .await
        .unwrap();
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

/// A completed vanish stamped into the future skew is never subsumed by the
/// deletion record — its stamp sits above the record forever — so its
/// `dedup` completion claim is the only thing standing between the
/// completed purge and the hourly refetch that keeps offering the event.
/// The handler sizes that claim to the deletion fetch window plus the
/// future skew, so the claim outlasts every fetch that can still see the
/// event: the refetch of the completed vanish is a no-op, with no second
/// admission, no second purge, and no rewrite of the recorded instants.
#[tokio::test]
async fn a_completed_future_dated_vanish_cannot_be_re_admitted_inside_the_fetch_window() {
    let Some(pool) = create_test_pool().await else {
        return;
    };
    let _gate_lock = PURGE_GATE_TEST_LOCK.lock().await;
    let owner = Keys::generate();
    let account = owner.public_key();
    let hex = account.to_hex();
    // A seed no other test in this binary uses as a gate claim key: the
    // gate reads `dedup:{event-id}`, and a shared id let a concurrent
    // test's seeded claim turn this gate's `Run` into `AlreadyCompleted`.
    let event = test_event_id(113);
    let now = now_secs();
    // The window the listener keeps fetching vanishes over, and the claim
    // TTL the handler derives from it.
    let window = 30 * 24 * 60 * 60u64;
    let skew = crate::event_handler::CONTROL_EVENT_FUTURE_SKEW_SECS;
    let claim_ttl = window + skew;

    // A pre-deletion device, un-fenced, so the purge has state to remove
    // and the probe bills the real-deletion budget.
    let old_token = unique_token("pre-vanish");
    let mut conn = pool.get().await.expect("redis connection");
    redis::pipe()
        .atomic()
        .sadd(format!("user_tokens:{hex}"), &old_token)
        .hset("token_to_pubkey", &old_token, &hex)
        .query_async::<redis::Value>(&mut *conn)
        .await
        .expect("seed a pre-deletion device");
    drop(conn);

    // Admission, purge, and completion of the future-dated vanish.
    assert_eq!(
        redis_store::gate_account_purge(
            &pool,
            &event,
            &account,
            now + 200,
            TEST_LOCK_SECS,
            claim_ttl,
            10_000,
        )
        .await
        .unwrap(),
        AccountPurgeGate::Run,
        "a vanish inside the future skew is admitted"
    );
    account_purge::purge_account(&pool, &account, now + 200)
        .await
        .unwrap();
    redis_store::complete_account_purge(&pool, &event, &account, claim_ttl)
        .await
        .unwrap();

    // The claim outlasts the whole fetch window: nothing inside it can
    // re-admit the completed event.
    let mut conn = pool.get().await.expect("redis connection");
    let claim_ttl_left: i64 = redis::cmd("TTL")
        .arg(format!("dedup:{}", event.to_hex()))
        .query_async(&mut *conn)
        .await
        .unwrap();
    let finished_record: Option<String> = redis::cmd("GET")
        .arg(redis_store::account_purge_tombstone_key(&account))
        .query_async(&mut *conn)
        .await
        .unwrap();
    drop(conn);
    assert!(
        claim_ttl_left as u64 >= window,
        "the completion claim must outlast the fetch window ({window}s), got {claim_ttl_left}s"
    );
    let finished_record = finished_record.expect("completion raises the deletion record");

    // A restore registered after the record: the write gates admit it, and
    // only a re-admitted purge could delete it.
    let token = unique_token("post-record-restore");
    let registration = EventBuilder::new(Kind::from(3079), "")
        .custom_created_at(Timestamp::from(now + 150))
        .sign_with_keys(&owner)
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

    // The refetch offers the same event again: the claim answers before the
    // record is even read, and no durable instant moves.
    assert_eq!(
        redis_store::gate_account_purge(
            &pool,
            &event,
            &account,
            now + 200,
            TEST_LOCK_SECS,
            claim_ttl,
            10_000,
        )
        .await
        .unwrap(),
        AccountPurgeGate::AlreadyCompleted,
        "the completed vanish's claim suppresses the refetch"
    );
    let mut conn = pool.get().await.expect("redis connection");
    let untouched_record: Option<String> = redis::cmd("GET")
        .arg(redis_store::account_purge_tombstone_key(&account))
        .query_async(&mut *conn)
        .await
        .unwrap();
    drop(conn);
    assert_eq!(
        untouched_record.as_deref(),
        Some(finished_record.as_str()),
        "the suppressed refetch rewrites nothing"
    );
    let tokens = redis_store::get_tokens_for_pubkey(&pool, &account)
        .await
        .unwrap();
    assert_eq!(
        tokens,
        vec![token.clone()],
        "the restore survives the refetch because no second purge can run"
    );

    redis_store::abandon_account_purge(&pool, &event, &account)
        .await
        .unwrap();
    del(
        &pool,
        &[
            format!("dedup:{}", event.to_hex()),
            format!("user_tokens:{hex}"),
            format!("account_purge:inprogress:{hex}"),
            redis_store::account_purge_tombstone_key(&account),
            redis_store::account_purge_vanish_at_key(&account),
            format!(
                "device_registration_order:{}",
                blake3::hash(token.as_bytes()).to_hex()
            ),
            // This test admits a purge under a 10_000 budget; leave the
            // shared counter clean for whichever gate test runs next.
            "account_purge:rate".to_string(),
        ],
    )
    .await;
    let mut conn = pool.get().await.expect("redis connection");
    let _: redis::RedisResult<redis::Value> = redis::pipe()
        .hdel("token_to_pubkey", &token)
        .zrem("stale_tokens", &token)
        .query_async::<redis::Value>(&mut *conn)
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
    let _gate_lock = PURGE_GATE_TEST_LOCK.lock().await;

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
/// budget a real deletion needs. An admitted probe-empty purge writes the
/// deletion record at admission, while a rate-denied fresh-key vanish writes
/// nothing at all: the record's growth is bounded by the sweep budget, and a
/// sustained flood of denials — each one O(1) gate work — leaves no durable
/// key behind. An account with direct state keeps the deferral fence: its
/// record is written before the budget decision, so a delayed or replayed
/// pre-deletion write cannot rebuild state while the purge waits for budget.
#[tokio::test]
async fn a_fresh_key_flood_bills_the_sweep_budget_and_fences_the_account() {
    let Some(pool) = create_test_pool().await else {
        return;
    };
    let _gate_lock = PURGE_GATE_TEST_LOCK.lock().await;

    del(
        &pool,
        &[
            "account_purge:rate".to_string(),
            "account_purge:sweep_rate".to_string(),
        ],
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
        // The record exists from admission on: the purge this gate just
        // admitted will fence the account's history, and a delayed
        // pre-deletion write would otherwise rebuild state no later purge
        // would remove.
        assert!(
            exists(&pool, &redis_store::account_purge_tombstone_key(&account)).await,
            "an admitted empty-account vanish fences its history"
        );
        redis_store::abandon_account_purge(&pool, &test_event_id(seed), &account)
            .await
            .unwrap();
        fresh_keys.push(account);
    }

    // The sweep budget is exhausted; the third fresh key defers unclaimed
    // and writes no durable record — the bound on a fresh-key flood's
    // durable footprint.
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
        !exists(&pool, &redis_store::account_purge_tombstone_key(&denied)).await,
        "a rate-denied fresh-key vanish must write no durable record"
    );

    // An account with direct state keeps the deferral fence even when the
    // *real-deletion* budget denies it: the record stands while the purge
    // waits, so a replayed pre-deletion write cannot rebuild the state.
    let budget_denied = Keys::generate().public_key();
    set_exists(
        &pool,
        &format!("user_preferences:{}", budget_denied.to_hex()),
    )
    .await;
    assert_eq!(
        redis_store::gate_account_purge(
            &pool,
            &test_event_id(66),
            &budget_denied,
            now_secs(),
            TEST_LOCK_SECS,
            TEST_CLAIM_SECS,
            0,
        )
        .await
        .unwrap(),
        AccountPurgeGate::RateLimited,
        "a zero budget defers an account with state"
    );
    assert!(
        exists(
            &pool,
            &redis_store::account_purge_tombstone_key(&budget_denied)
        )
        .await,
        "a rate-deferred vanish for an account with state still fences its history"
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
        .chain(std::iter::once(&budget_denied))
        .chain(std::iter::once(&survivor))
    {
        cleanup_keys.push(redis_store::account_purge_tombstone_key(account));
    }
    cleanup_keys.push(format!("user_preferences:{}", survivor.to_hex()));
    cleanup_keys.push(format!("user_preferences:{}", budget_denied.to_hex()));
    del(&pool, &cleanup_keys).await;
}

/// The gate's start write never lowers a standing record: completion stamps
/// the record with the Redis server time, and a start write that moved it
/// backwards — reachable when a clock step leaves the clamp below a previous
/// completion — would reopen the pre-deletion window that completion closed.
#[tokio::test]
async fn a_gate_start_never_lowers_a_standing_deletion_record() {
    let Some(pool) = create_test_pool().await else {
        return;
    };
    let _gate_lock = PURGE_GATE_TEST_LOCK.lock().await;
    let account = Keys::generate().public_key();
    let hex = account.to_hex();
    del(&pool, &["account_purge:rate".to_string()]).await;

    // A record standing at a completion instant ahead of the current clock —
    // the state a clock step back leaves behind.
    let recorded = now_secs() + 3600;
    let mut conn = pool.get().await.expect("redis connection");
    redis::cmd("SET")
        .arg(redis_store::account_purge_tombstone_key(&account))
        .arg(recorded)
        .query_async::<()>(&mut *conn)
        .await
        .unwrap();
    drop(conn);

    // A vanish dated past the record passes the stale check, and its clamped
    // start instant falls below the standing one; the write must keep the
    // higher record.
    assert_eq!(
        redis_store::gate_account_purge(
            &pool,
            &test_event_id(95),
            &account,
            recorded + 3600,
            TEST_LOCK_SECS,
            TEST_CLAIM_SECS,
            10_000,
        )
        .await
        .unwrap(),
        AccountPurgeGate::Run,
        "a vanish newer than the record must still be admitted"
    );
    assert_eq!(
        redis_store::deletion_record_for(&pool, &hex).await.unwrap(),
        Some(recorded),
        "the gate must never lower a standing deletion record"
    );

    redis_store::abandon_account_purge(&pool, &test_event_id(95), &account)
        .await
        .unwrap();
    del(
        &pool,
        &[
            redis_store::account_purge_tombstone_key(&account),
            "account_purge:rate".to_string(),
        ],
    )
    .await;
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

    let ended = live_store::purge_owner(&pool, &owner_hex, u64::MAX)
        .await
        .unwrap();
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

/// The purge's Live Activity leg keeps a card updated after the vanish —
/// newer state — *whole*: its schedule, its stored FCM token, its owner-set
/// membership and, critically, its `live_activity_token_owner` binding. The
/// binding is the anti-hijack guard, and a late-fetched historical vanish
/// must not delete a restored card's binding while keeping the card, or the
/// next signer to learn the still-secret activity token could attach to it.
/// A card from before the vanish is finished and loses its binding as before.
#[tokio::test]
async fn a_live_activity_registered_after_the_vanish_keeps_its_binding() {
    let Some(pool) = create_test_pool().await else {
        return;
    };
    let owner = Keys::generate().public_key();
    let owner_hex = owner.to_hex();
    let vanish_at = now_secs() - 100;

    // A pre-vanish card and a post-vanish restore on two devices.
    let old_reg = live_activity_reg(&owner_hex, "d-old");
    let old_fcm = unique_token("fcm");
    let new_reg = live_activity_reg(&owner_hex, "d-new");
    let new_fcm = unique_token("fcm");
    live_store::upsert_active(
        &pool,
        &owner_hex,
        &old_fcm,
        &old_reg,
        now_secs() - 200,
        &test_event_id(71).to_hex(),
        now_secs() * 1000 + 60_000,
        PER_OWNER,
        TOTAL,
    )
    .await
    .unwrap();
    live_store::upsert_active(
        &pool,
        &owner_hex,
        &new_fcm,
        &new_reg,
        now_secs(),
        &test_event_id(72).to_hex(),
        now_secs() * 1000 + 60_000,
        PER_OWNER,
        TOTAL,
    )
    .await
    .unwrap();
    let old_id = live_activity_id(&old_reg);
    let new_id = live_activity_id(&new_reg);

    let ended = live_store::purge_owner(&pool, &owner_hex, vanish_at)
        .await
        .unwrap();
    assert!(ended >= 1, "the pre-vanish card must be counted: {ended}");

    // The pre-vanish card is finished: tombstoned, unscheduled, binding gone.
    assert_eq!(
        hget(&pool, &format!("live_activity:{old_id}"), "state").await,
        Some("ended".to_string()),
        "the pre-vanish card must be tombstoned"
    );
    assert_eq!(
        hget(&pool, &format!("live_activity:{old_id}"), "fcm_token").await,
        None
    );
    assert_eq!(zscore(&pool, "live_activity_jobs", &old_id).await, None);
    assert!(
        !exists(
            &pool,
            &format!(
                "live_activity_token_owner:{}",
                blake3::hash(old_reg.activity_token.as_bytes()).to_hex()
            )
        )
        .await,
        "the finished card's binding must be removed"
    );

    // The restored card is untouched: still live, still scheduled, still a
    // member of the owner set, and its binding still claims the token.
    assert_eq!(
        hget(&pool, &format!("live_activity:{new_id}"), "state").await,
        Some("active".to_string()),
        "the restored card must stay active"
    );
    assert_eq!(
        hget(&pool, &format!("live_activity:{new_id}"), "fcm_token").await,
        Some(new_fcm.clone()),
        "the restored card keeps its stored FCM token"
    );
    assert!(
        zscore(&pool, "live_activity_jobs", &new_id).await.is_some(),
        "the restored card keeps its schedule"
    );
    let mut conn = pool.get().await.expect("redis connection");
    let member: i64 = redis::cmd("SISMEMBER")
        .arg(format!("live_activity_owner:{owner_hex}"))
        .arg(&new_id)
        .query_async(&mut *conn)
        .await
        .unwrap();
    drop(conn);
    assert_eq!(
        member, 1,
        "the restored card keeps its owner-set membership"
    );
    assert!(
        exists(
            &pool,
            &format!(
                "live_activity_token_owner:{}",
                blake3::hash(new_reg.activity_token.as_bytes()).to_hex()
            )
        )
        .await,
        "the restored card's anti-hijack binding must survive the purge"
    );

    del(
        &pool,
        &[
            format!("live_activity:{old_id}"),
            format!("live_activity:{new_id}"),
            format!("live_activity_owner:{owner_hex}"),
            format!(
                "live_activity_device:{}:{}",
                owner_hex,
                blake3::hash(old_fcm.as_bytes()).to_hex()
            ),
            format!(
                "live_activity_device:{}:{}",
                owner_hex,
                blake3::hash(new_fcm.as_bytes()).to_hex()
            ),
            format!(
                "live_activity_token_owner:{}",
                blake3::hash(old_reg.activity_token.as_bytes()).to_hex()
            ),
            format!(
                "live_activity_token_owner:{}",
                blake3::hash(new_reg.activity_token.as_bytes()).to_hex()
            ),
        ],
    )
    .await;
    let mut conn = pool.get().await.expect("redis connection");
    let _: redis::RedisResult<redis::Value> = redis::pipe()
        .atomic()
        .zrem("live_activity_jobs", &old_id)
        .zrem("live_activity_jobs", &new_id)
        .query_async(&mut *conn)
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
        .set(format!("notify_rate:{hex}:{}", belled.to_hex()), "active")
        .set(format!("notify_rate:{hex}:{}", unbelled.to_hex()), "active")
        .query_async(&mut *conn)
        .await
        .unwrap();
    drop(conn);

    account_purge::purge_account(&pool, &user, u64::MAX)
        .await
        .unwrap();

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

/// A historical vanish fetched after the account re-registered must not
/// delete the followers who re-belled the restored account: their lists are
/// other accounts' post-vanish state, and the purge dates each membership in
/// the account's watcher set by the follower's own list stamp. Followers
/// whose lists predate the vanish — the account's pre-deletion audience —
/// still go.
#[tokio::test]
async fn a_late_fetched_vanish_keeps_followers_who_rebelled_the_restore() {
    let Some(pool) = create_test_pool().await else {
        return;
    };
    let creator = Keys::generate().public_key();
    let creator_hex = creator.to_hex();
    let rebel = Keys::generate().public_key();
    let stale_follower = Keys::generate().public_key();
    let vanish_at = now_secs() - 100;

    // A follower whose list naming the creator postdates the vanish — the
    // restore case — and one whose list predates it.
    assert!(
        redis_store::replace_notify_subscriptions(
            &pool,
            &rebel,
            &[creator],
            now_secs(),
            &test_event_id(81),
        )
        .await
        .unwrap(),
        "the post-vanish list must apply while no deletion record stands"
    );
    assert!(
        redis_store::replace_notify_subscriptions(
            &pool,
            &stale_follower,
            &[creator],
            now_secs() - 500,
            &test_event_id(82),
        )
        .await
        .unwrap(),
        "the pre-vanish list must apply while no deletion record stands"
    );

    let mut conn = pool.get().await.expect("redis connection");
    let (rebel_member, stale_member): (i64, i64) = redis::pipe()
        .atomic()
        .sismember(format!("notify_watchers:{creator_hex}"), rebel.to_hex())
        .sismember(
            format!("notify_watchers:{creator_hex}"),
            stale_follower.to_hex(),
        )
        .query_async(&mut *conn)
        .await
        .unwrap();
    drop(conn);
    assert_eq!(rebel_member, 1, "both followers must start in the set");
    assert_eq!(stale_member, 1, "both followers must start in the set");

    account_purge::purge_account(&pool, &creator, vanish_at)
        .await
        .unwrap();

    let mut conn = pool.get().await.expect("redis connection");
    let (rebel_member, stale_member): (i64, i64) = redis::pipe()
        .atomic()
        .sismember(format!("notify_watchers:{creator_hex}"), rebel.to_hex())
        .sismember(
            format!("notify_watchers:{creator_hex}"),
            stale_follower.to_hex(),
        )
        .query_async(&mut *conn)
        .await
        .unwrap();
    let rebel_still_watching: i64 = redis::cmd("SISMEMBER")
        .arg(format!("notify_subs:{}", rebel.to_hex()))
        .arg(&creator_hex)
        .query_async(&mut *conn)
        .await
        .unwrap();
    drop(conn);
    assert_eq!(
        rebel_member, 1,
        "a follower whose list postdates the vanish must survive the purge"
    );
    assert_eq!(
        rebel_still_watching, 1,
        "the surviving follower's own bell list is untouched"
    );
    assert_eq!(
        stale_member, 0,
        "a follower whose list predates the vanish is removed with the pre-deletion audience"
    );

    // Leave Redis as we found it.
    del(
        &pool,
        &[
            format!("notify_watchers:{creator_hex}"),
            format!("notify_subs:{}", rebel.to_hex()),
            format!("notify_subs_ts:{}", rebel.to_hex()),
            format!("notify_subs:{}", stale_follower.to_hex()),
            format!("notify_subs_ts:{}", stale_follower.to_hex()),
        ],
    )
    .await;
}

/// A series bell is three Redis shapes at once — the subscriber's series
/// forward set, its membership in each belled series' watcher set, and, for
/// an author, the watcher sets of the series the account created. The purge
/// must take all three without touching any other subscriber's bells, and
/// the per-(subscriber, creator) rate marker a series bell shares with a
/// creator bell goes with them.
#[tokio::test]
async fn the_purge_removes_series_bells_in_every_index() {
    let Some(pool) = create_test_pool().await else {
        return;
    };
    let user = Keys::generate().public_key();
    let hex = user.to_hex();
    let creator = Keys::generate().public_key();
    let other = Keys::generate().public_key();
    let coordinate_a = format!("30005:{}:d-story", creator.to_hex());
    let coordinate_b = format!("30005:{}:d-clip", creator.to_hex());

    let mut conn = pool.get().await.expect("redis connection");
    redis::pipe()
        .atomic()
        .set(format!("notify_subs_ts:{hex}"), "1:abc")
        .sadd(format!("notify_series_subs:{hex}"), &coordinate_a)
        .sadd(format!("notify_series_subs:{hex}"), &coordinate_b)
        .sadd(
            format!("notify_series_subs:{}", other.to_hex()),
            &coordinate_a,
        )
        .sadd(format!("notify_series_watchers:{coordinate_a}"), &hex)
        .sadd(
            format!("notify_series_watchers:{coordinate_a}"),
            other.to_hex(),
        )
        .sadd(format!("notify_series_watchers:{coordinate_b}"), &hex)
        .set(format!("notify_rate:{hex}:{}", creator.to_hex()), "active")
        .query_async::<redis::Value>(&mut *conn)
        .await
        .expect("seed series bells");
    drop(conn);

    account_purge::purge_account(&pool, &user, u64::MAX)
        .await
        .unwrap();

    assert!(
        !exists(&pool, &format!("notify_series_subs:{hex}")).await,
        "the purge removes the series forward set"
    );
    assert!(
        !exists(&pool, &format!("notify_series_watchers:{coordinate_b}")).await,
        "a watcher set only the deleted account held disappears with its membership"
    );
    assert!(
        !exists(&pool, &format!("notify_rate:{hex}:{}", creator.to_hex())).await,
        "the rate marker a series bell shares with the creator bell is swept"
    );

    let mut conn = pool.get().await.expect("redis connection");
    let (user_membership, other_membership, other_forward_set): (i64, i64, i64) = redis::pipe()
        .atomic()
        .sismember(format!("notify_series_watchers:{coordinate_a}"), &hex)
        .sismember(
            format!("notify_series_watchers:{coordinate_a}"),
            other.to_hex(),
        )
        .exists(format!("notify_series_subs:{}", other.to_hex()))
        .query_async(&mut *conn)
        .await
        .unwrap();
    drop(conn);
    assert_eq!(
        user_membership, 0,
        "the deleted account's membership in another creator's series watcher set must go"
    );
    assert_eq!(
        other_membership, 1,
        "another subscriber's membership in the same series must survive"
    );
    assert_eq!(
        other_forward_set, 1,
        "another subscriber's series forward set must survive"
    );

    del(
        &pool,
        &[
            format!("notify_series_watchers:{coordinate_a}"),
            format!("notify_series_subs:{}", other.to_hex()),
        ],
    )
    .await;
}

/// A historical vanish fetched after the account re-registered must not
/// delete the subscribers who re-belled a series of the restored account:
/// each membership in a series watcher set the account authored is dated by
/// the subscriber's own list stamp, exactly like `notify_watchers` members.
#[tokio::test]
async fn a_late_fetched_vanish_keeps_subscribers_who_rebelled_a_series() {
    let Some(pool) = create_test_pool().await else {
        return;
    };
    let author = Keys::generate().public_key();
    let author_hex = author.to_hex();
    let rebel = Keys::generate().public_key();
    let stale = Keys::generate().public_key();
    let vanish_at = now_secs() - 100;
    let coordinate = format!("30005:{author_hex}:d-story");

    // Real (empty) list applies put an ordering stamp on each subscriber;
    // the series watcher memberships are seeded the way the series-bell
    // apply writes them.
    assert!(
        redis_store::replace_notify_subscriptions(
            &pool,
            &rebel,
            &[],
            now_secs(),
            &test_event_id(91)
        )
        .await
        .unwrap(),
        "the post-vanish list must apply while no deletion record stands"
    );
    assert!(
        redis_store::replace_notify_subscriptions(
            &pool,
            &stale,
            &[],
            now_secs() - 500,
            &test_event_id(92),
        )
        .await
        .unwrap(),
        "the pre-vanish list must apply while no deletion record stands"
    );

    let mut conn = pool.get().await.expect("redis connection");
    redis::pipe()
        .atomic()
        .sadd(
            format!("notify_series_watchers:{coordinate}"),
            rebel.to_hex(),
        )
        .sadd(
            format!("notify_series_watchers:{coordinate}"),
            stale.to_hex(),
        )
        .query_async::<redis::Value>(&mut *conn)
        .await
        .expect("seed series watchers");
    drop(conn);

    account_purge::purge_account(&pool, &author, vanish_at)
        .await
        .unwrap();

    let mut conn = pool.get().await.expect("redis connection");
    let (rebel_member, stale_member): (i64, i64) = redis::pipe()
        .atomic()
        .sismember(
            format!("notify_series_watchers:{coordinate}"),
            rebel.to_hex(),
        )
        .sismember(
            format!("notify_series_watchers:{coordinate}"),
            stale.to_hex(),
        )
        .query_async(&mut *conn)
        .await
        .unwrap();
    drop(conn);
    assert_eq!(
        rebel_member, 1,
        "a subscriber whose list postdates the vanish keeps the series bell"
    );
    assert_eq!(
        stale_member, 0,
        "a subscriber whose list predates the vanish is removed with the pre-deletion audience"
    );

    del(
        &pool,
        &[
            format!("notify_series_watchers:{coordinate}"),
            format!("notify_subs:{}", rebel.to_hex()),
            format!("notify_subs_ts:{}", rebel.to_hex()),
            format!("notify_subs:{}", stale.to_hex()),
            format!("notify_subs_ts:{}", stale.to_hex()),
        ],
    )
    .await;
}

/// A popular creator's watcher set spans several sweep pages: the purge
/// sweeps it `SSCAN` page by page instead of loading the whole set into one
/// Lua script, so a large audience must still lose every pre-deletion
/// member across the pages, while a follower whose bell list postdates the
/// vanish survives. The audience below is past Redis's listpack set
/// encoding and several sweep batches large, so an implementation that
/// walked only the first page cannot reach the end of the set.
#[tokio::test]
async fn the_purge_sweeps_a_watchers_set_larger_than_one_page() {
    let Some(pool) = create_test_pool().await else {
        return;
    };
    let creator = Keys::generate().public_key();
    let creator_hex = creator.to_hex();
    let rebel = Keys::generate().public_key();
    let vanish_at = now_secs() - 100;

    // A follower whose list naming the creator postdates the vanish — the
    // restore case — applied through the real list path so the follower
    // carries a genuine ordering stamp.
    assert!(
        redis_store::replace_notify_subscriptions(
            &pool,
            &rebel,
            &[creator],
            now_secs(),
            &test_event_id(111)
        )
        .await
        .unwrap(),
        "the post-vanish list must apply while no deletion record stands"
    );

    // The pre-deletion audience: members with no stamp of their own
    // predate the stamp's introduction, so every one of them must go.
    let audience: Vec<PublicKey> = (0..2500).map(|_| Keys::generate().public_key()).collect();
    let mut conn = pool.get().await.expect("redis connection");
    let mut pipe = redis::pipe();
    for member in &audience {
        pipe.sadd(format!("notify_watchers:{creator_hex}"), member.to_hex());
    }
    pipe.query_async::<redis::Value>(&mut *conn)
        .await
        .expect("seed an audience spanning several sweep pages");
    drop(conn);

    let removal = redis_store::remove_notify_subscriptions(&pool, &creator, vanish_at)
        .await
        .unwrap();

    assert_eq!(
        removal.removed, 2500,
        "every unstamped member is removed across the sweep pages"
    );
    assert!(
        !removal.authored_series_watchers_remain,
        "the creator authored no series"
    );

    let mut conn = pool.get().await.expect("redis connection");
    let (rebel_member, card): (i64, i64) = redis::pipe()
        .atomic()
        .sismember(format!("notify_watchers:{creator_hex}"), rebel.to_hex())
        .scard(format!("notify_watchers:{creator_hex}"))
        .query_async(&mut *conn)
        .await
        .unwrap();
    drop(conn);
    assert_eq!(
        rebel_member, 1,
        "the follower whose list postdates the vanish survives the sweep"
    );
    assert_eq!(card, 1, "only the post-vanish follower remains");

    del(
        &pool,
        &[
            format!("notify_watchers:{creator_hex}"),
            format!("notify_subs:{}", rebel.to_hex()),
            format!("notify_subs_ts:{}", rebel.to_hex()),
        ],
    )
    .await;
}

/// The watcher set of a series the account authored is swept page by page
/// with the same member rule: a large series audience must lose every
/// pre-deletion subscriber across the pages, and a post-vanish subscriber
/// must survive and mark the author as restored.
#[tokio::test]
async fn the_purge_sweeps_an_authored_series_watchers_set_larger_than_one_page() {
    let Some(pool) = create_test_pool().await else {
        return;
    };
    let author = Keys::generate().public_key();
    let author_hex = author.to_hex();
    let rebel = Keys::generate().public_key();
    let vanish_at = now_secs() - 100;
    let coordinate = format!("30005:{author_hex}:d-story");

    // A subscriber whose bell list postdates the vanish; the series watcher
    // membership is seeded the way the series-bell apply writes it.
    assert!(
        redis_store::replace_notify_subscriptions(
            &pool,
            &rebel,
            &[],
            now_secs(),
            &test_event_id(112)
        )
        .await
        .unwrap(),
        "the post-vanish list must apply while no deletion record stands"
    );

    let subscribers: Vec<PublicKey> = (0..2500).map(|_| Keys::generate().public_key()).collect();
    let mut conn = pool.get().await.expect("redis connection");
    let mut pipe = redis::pipe();
    for member in &subscribers {
        pipe.sadd(
            format!("notify_series_watchers:{coordinate}"),
            member.to_hex(),
        );
    }
    pipe.sadd(
        format!("notify_series_watchers:{coordinate}"),
        rebel.to_hex(),
    );
    pipe.query_async::<redis::Value>(&mut *conn)
        .await
        .expect("seed a series audience spanning several sweep pages");
    drop(conn);

    let removal = redis_store::remove_notify_subscriptions(&pool, &author, vanish_at)
        .await
        .unwrap();

    assert_eq!(
        removal.removed, 2500,
        "every unstamped subscriber is removed across the sweep pages"
    );
    assert!(
        removal.authored_series_watchers_remain,
        "the surviving post-vanish subscriber marks a restored series author with a live audience"
    );

    let mut conn = pool.get().await.expect("redis connection");
    let (rebel_member, card): (i64, i64) = redis::pipe()
        .atomic()
        .sismember(
            format!("notify_series_watchers:{coordinate}"),
            rebel.to_hex(),
        )
        .scard(format!("notify_series_watchers:{coordinate}"))
        .query_async(&mut *conn)
        .await
        .unwrap();
    drop(conn);
    assert_eq!(
        rebel_member, 1,
        "the subscriber whose list postdates the vanish survives the sweep"
    );
    assert_eq!(card, 1, "only the post-vanish subscriber remains");

    del(
        &pool,
        &[
            format!("notify_series_watchers:{coordinate}"),
            format!("notify_subs:{}", rebel.to_hex()),
            format!("notify_subs_ts:{}", rebel.to_hex()),
        ],
    )
    .await;
}

/// A restored list keeps its series bells: the series forward set rides the
/// same replaceable list and the same ordering stamp as the creator bells,
/// so a historical vanish fetched late must leave both untouched.
#[tokio::test]
async fn a_restored_list_keeps_its_series_bells() {
    let Some(pool) = create_test_pool().await else {
        return;
    };
    let user = Keys::generate().public_key();
    let hex = user.to_hex();
    let creator = Keys::generate().public_key();
    let coordinate = format!("30005:{}:d-story", creator.to_hex());
    let vanish_at = now_secs() - 100;

    assert!(
        redis_store::replace_notify_subscriptions(
            &pool,
            &user,
            &[creator],
            now_secs(),
            &test_event_id(95),
        )
        .await
        .unwrap(),
        "the post-vanish list must apply while no deletion record stands"
    );
    let mut conn = pool.get().await.expect("redis connection");
    redis::pipe()
        .atomic()
        .sadd(format!("notify_series_subs:{hex}"), &coordinate)
        .sadd(format!("notify_series_watchers:{coordinate}"), &hex)
        .query_async::<redis::Value>(&mut *conn)
        .await
        .expect("seed series bells");
    drop(conn);

    account_purge::purge_account(&pool, &user, vanish_at)
        .await
        .unwrap();

    let mut conn = pool.get().await.expect("redis connection");
    let (forward_set, membership, stamp): (i64, i64, i64) = redis::pipe()
        .atomic()
        .exists(format!("notify_series_subs:{hex}"))
        .sismember(format!("notify_series_watchers:{coordinate}"), &hex)
        .exists(format!("notify_subs_ts:{hex}"))
        .query_async(&mut *conn)
        .await
        .unwrap();
    drop(conn);
    assert_eq!(
        forward_set, 1,
        "a restored list keeps its series forward set"
    );
    assert_eq!(
        membership, 1,
        "a restored list keeps its series watcher memberships"
    );
    assert_eq!(stamp, 1, "a restored list keeps its ordering stamp");

    del(
        &pool,
        &[
            format!("notify_subs:{hex}"),
            format!("notify_subs_ts:{hex}"),
            format!("notify_series_subs:{hex}"),
            format!("notify_series_watchers:{coordinate}"),
            format!("notify_watchers:{}", creator.to_hex()),
        ],
    )
    .await;
}

/// A surviving audience on the account's series — subscribers whose bell
/// lists postdate the vanish — marks a restored series creator exactly the
/// way surviving `notify_watchers` members mark a restored creator, so the
/// author-side delivery claims must be preserved: the legacy
/// `SCAN dedup:*` fallback must not run for them, while an author whose
/// series audience predates the vanish is swept in full.
#[tokio::test]
async fn surviving_series_watchers_preserve_an_authors_delivery_claims() {
    let Some(pool) = create_test_pool().await else {
        return;
    };
    let restored = Keys::generate().public_key();
    let swept = Keys::generate().public_key();
    let rebel = Keys::generate().public_key();
    let stale = Keys::generate().public_key();
    let filler = Keys::generate().public_key();
    let vanish_at = now_secs() - 100;

    // Both authors hold the same direct state: a pre-vanish bell, an indexed
    // pre-vanish author claim, and an unindexed legacy claim only the
    // `SCAN dedup:*` fallback can find.
    for (author, tag) in [(&restored, "restored"), (&swept, "swept")] {
        let author_hex = author.to_hex();
        assert!(
            redis_store::replace_notify_subscriptions(
                &pool,
                author,
                &[filler],
                now_secs() - 500,
                &test_event_id(96),
            )
            .await
            .unwrap(),
            "the pre-vanish bell list must apply while no deletion record stands"
        );
        let indexed_claim = format!(
            "dedup:34236:newPost:{author_hex}:d-{tag}:{}",
            rebel.to_hex()
        );
        redis_store::record_video_coordinate_claim(
            &pool,
            author,
            &indexed_claim,
            vanish_at - 10,
            3600,
        )
        .await
        .unwrap();
        set_exists(
            &pool,
            &format!(
                "dedup:34236:newPost:{author_hex}:d-{tag}-legacy:{}",
                rebel.to_hex()
            ),
        )
        .await;
    }

    // The restored author's series still has an audience whose bell list
    // postdates the vanish; the swept author's series does not.
    assert!(redis_store::replace_notify_subscriptions(
        &pool,
        &rebel,
        &[],
        now_secs(),
        &test_event_id(97)
    )
    .await
    .unwrap());
    assert!(redis_store::replace_notify_subscriptions(
        &pool,
        &stale,
        &[],
        now_secs() - 500,
        &test_event_id(98),
    )
    .await
    .unwrap());
    let mut conn = pool.get().await.expect("redis connection");
    redis::pipe()
        .atomic()
        .sadd(
            format!("notify_series_watchers:30005:{}:d-story", restored.to_hex()),
            rebel.to_hex(),
        )
        .sadd(
            format!("notify_series_watchers:30005:{}:d-story", swept.to_hex()),
            stale.to_hex(),
        )
        .query_async::<redis::Value>(&mut *conn)
        .await
        .expect("seed series watchers");
    drop(conn);

    let restored_summary = account_purge::purge_account(&pool, &restored, vanish_at)
        .await
        .unwrap();
    assert_eq!(
        restored_summary.author_claims, 1,
        "the indexed pre-vanish claim still goes; only the legacy scan is held back"
    );
    assert!(
        exists(
            &pool,
            &format!(
                "dedup:34236:newPost:{}:d-restored-legacy:{}",
                restored.to_hex(),
                rebel.to_hex()
            )
        )
        .await,
        "a live series audience means a restored author, so the legacy dedup scan must be skipped"
    );

    let swept_summary = account_purge::purge_account(&pool, &swept, vanish_at)
        .await
        .unwrap();
    assert_eq!(
        swept_summary.author_claims, 2,
        "without surviving series watchers the legacy scan finds the unindexed claim too"
    );
    assert!(
        !exists(
            &pool,
            &format!(
                "dedup:34236:newPost:{}:d-swept-legacy:{}",
                swept.to_hex(),
                rebel.to_hex()
            )
        )
        .await,
        "the pre-deletion series audience is swept, so the legacy scan runs"
    );

    del(
        &pool,
        &[
            format!(
                "dedup:34236:newPost:{}:d-restored-legacy:{}",
                restored.to_hex(),
                rebel.to_hex()
            ),
            format!(
                "dedup:34236:newPost:{}:d-swept-legacy:{}",
                swept.to_hex(),
                rebel.to_hex()
            ),
            format!("notify_watchers:{}", filler.to_hex()),
            format!("notify_series_watchers:30005:{}:d-story", restored.to_hex()),
            format!("notify_subs:{}", rebel.to_hex()),
            format!("notify_subs_ts:{}", rebel.to_hex()),
            format!("notify_subs:{}", stale.to_hex()),
            format!("notify_subs_ts:{}", stale.to_hex()),
            redis_store::build_author_video_claims_key(&restored),
            redis_store::build_author_video_claims_key(&swept),
        ],
    )
    .await;
}

/// An account holding nothing but series bells is not a fresh key: the
/// series forward set is direct account state, so its vanish bills the
/// real-deletion budget rather than the sweep budget, and the purge removes
/// the set.
#[tokio::test]
async fn a_series_only_account_bills_the_real_deletion_budget() {
    let Some(pool) = create_test_pool().await else {
        return;
    };
    let _gate_lock = PURGE_GATE_TEST_LOCK.lock().await;
    let account = Keys::generate().public_key();
    let hex = account.to_hex();
    del(
        &pool,
        &[
            "account_purge:rate".to_string(),
            "account_purge:sweep_rate".to_string(),
        ],
    )
    .await;

    let mut conn = pool.get().await.expect("redis connection");
    let _: redis::RedisResult<i64> = redis::cmd("SADD")
        .arg(format!("notify_series_subs:{hex}"))
        .arg(format!(
            "30005:{}:d-story",
            Keys::generate().public_key().to_hex()
        ))
        .query_async(&mut *conn)
        .await;
    drop(conn);

    let event = test_event_id(94);
    assert_eq!(
        redis_store::gate_account_purge(
            &pool,
            &event,
            &account,
            now_secs(),
            TEST_LOCK_SECS,
            TEST_CLAIM_SECS,
            10_000,
        )
        .await
        .unwrap(),
        AccountPurgeGate::Run
    );
    let mut conn = pool.get().await.expect("redis connection");
    let (real_budget, sweep_budget): (Option<i64>, Option<i64>) = redis::pipe()
        .atomic()
        .get("account_purge:rate")
        .get("account_purge:sweep_rate")
        .query_async(&mut *conn)
        .await
        .unwrap();
    drop(conn);
    assert_eq!(
        real_budget,
        Some(1),
        "an account with series bells bills the real-deletion budget"
    );
    assert_eq!(
        sweep_budget, None,
        "an account with series bells must not bill the sweep budget"
    );

    account_purge::purge_account(&pool, &account, u64::MAX)
        .await
        .unwrap();
    assert!(
        !exists(&pool, &format!("notify_series_subs:{hex}")).await,
        "the purge removes the series forward set"
    );
    redis_store::abandon_account_purge(&pool, &event, &account)
        .await
        .unwrap();

    del(
        &pool,
        &[
            redis_store::account_purge_tombstone_key(&account),
            redis_store::account_purge_vanish_at_key(&account),
            "account_purge:rate".to_string(),
            "account_purge:sweep_rate".to_string(),
        ],
    )
    .await;
}

/// A mute list is direct account state too, even an emptied one that is only
/// an ordering stamp: an account holding nothing else must bill the
/// real-deletion budget.
#[tokio::test]
async fn a_mute_list_only_account_bills_the_real_deletion_budget() {
    let Some(pool) = create_test_pool().await else {
        return;
    };
    let _gate_lock = PURGE_GATE_TEST_LOCK.lock().await;
    let account = Keys::generate().public_key();
    let budgets = [
        "account_purge:rate".to_string(),
        "account_purge:sweep_rate".to_string(),
    ];
    del(&pool, &budgets).await;
    let stamp = format!("mute_list_ts:{}", account.to_hex());
    set_value(&pool, &stamp, &format!("1:{}", test_event_id(95).to_hex())).await;
    // Counting as direct state also sends the purge after the claims on the
    // account's videos that its index does not know about.
    let claim = format!(
        "dedup:34236:newPost:{}:d-clip:{}",
        account.to_hex(),
        Keys::generate().public_key().to_hex()
    );
    set_value(&pool, &claim, "1").await;

    let event = test_event_id(96);
    assert_eq!(
        redis_store::gate_account_purge(
            &pool,
            &event,
            &account,
            now_secs(),
            TEST_LOCK_SECS,
            TEST_CLAIM_SECS,
            10_000,
        )
        .await
        .unwrap(),
        AccountPurgeGate::Run
    );
    assert!(exists(&pool, &budgets[0]).await, "a real deletion");
    assert!(!exists(&pool, &budgets[1]).await, "not a sweep");

    let summary = account_purge::purge_account(&pool, &account, u64::MAX)
        .await
        .unwrap();
    assert_eq!(summary.mute_list, 1);
    assert!(!exists(&pool, &stamp).await);
    assert!(!exists(&pool, &claim).await);

    redis_store::abandon_account_purge(&pool, &event, &account)
        .await
        .unwrap();
    del(
        &pool,
        &[
            redis_store::account_purge_tombstone_key(&account),
            redis_store::account_purge_vanish_at_key(&account),
            budgets[0].clone(),
        ],
    )
    .await;
}

/// Contact-delivery generations are direct account state too: an account
/// holding nothing else must bill the real-deletion budget, not the sweep
/// budget a fresh-key vanish flood relies on, and the purge must remove
/// them with the rest of the delivery state.
#[tokio::test]
async fn a_contact_generations_only_account_bills_the_real_deletion_budget() {
    let Some(pool) = create_test_pool().await else {
        return;
    };
    let _gate_lock = PURGE_GATE_TEST_LOCK.lock().await;
    let account = Keys::generate().public_key();
    let hex = account.to_hex();
    del(
        &pool,
        &[
            "account_purge:rate".to_string(),
            "account_purge:sweep_rate".to_string(),
        ],
    )
    .await;

    let mut conn = pool.get().await.expect("redis connection");
    let _: redis::RedisResult<()> = redis::cmd("SET")
        .arg(format!("delivery_contact_generations:{hex}"))
        .arg("1")
        .query_async(&mut *conn)
        .await;
    drop(conn);

    let event = test_event_id(103);
    assert_eq!(
        redis_store::gate_account_purge(
            &pool,
            &event,
            &account,
            now_secs(),
            TEST_LOCK_SECS,
            TEST_CLAIM_SECS,
            10_000,
        )
        .await
        .unwrap(),
        AccountPurgeGate::Run,
        "an account with contact generations is not probe-empty"
    );
    let mut conn = pool.get().await.expect("redis connection");
    let (real_budget, sweep_budget): (Option<i64>, Option<i64>) = redis::pipe()
        .atomic()
        .get("account_purge:rate")
        .get("account_purge:sweep_rate")
        .query_async(&mut *conn)
        .await
        .unwrap();
    drop(conn);
    assert_eq!(
        real_budget,
        Some(1),
        "contact delivery generations bill the real-deletion budget"
    );
    assert_eq!(
        sweep_budget, None,
        "contact delivery generations must not bill the sweep budget"
    );

    account_purge::purge_account(&pool, &account, u64::MAX)
        .await
        .unwrap();
    assert!(
        !exists(&pool, &format!("delivery_contact_generations:{hex}")).await,
        "the purge removes the contact generations"
    );

    redis_store::abandon_account_purge(&pool, &event, &account)
        .await
        .unwrap();
    del(
        &pool,
        &[
            redis_store::account_purge_tombstone_key(&account),
            redis_store::account_purge_vanish_at_key(&account),
            "account_purge:rate".to_string(),
            "account_purge:sweep_rate".to_string(),
        ],
    )
    .await;
}

/// An account holding nothing but DM push-ticket state is not a fresh key
/// either: the ticket sets are direct account state, so their vanish bills
/// the real-deletion budget, and the purge removes them with the rest of
/// the preference state.
#[tokio::test]
async fn a_dm_ticket_only_account_bills_the_real_deletion_budget() {
    let Some(pool) = create_test_pool().await else {
        return;
    };
    let _gate_lock = PURGE_GATE_TEST_LOCK.lock().await;
    let account = Keys::generate().public_key();
    let hex = account.to_hex();
    del(
        &pool,
        &[
            "account_purge:rate".to_string(),
            "account_purge:sweep_rate".to_string(),
        ],
    )
    .await;

    let mut conn = pool.get().await.expect("redis connection");
    let _: redis::RedisResult<i64> = redis::cmd("SADD")
        .arg(format!("dm_ticket_revoked_hashes:{hex}"))
        .arg("tickethash-revoked")
        .query_async(&mut *conn)
        .await;
    drop(conn);

    let event = test_event_id(95);
    assert_eq!(
        redis_store::gate_account_purge(
            &pool,
            &event,
            &account,
            now_secs(),
            TEST_LOCK_SECS,
            TEST_CLAIM_SECS,
            10_000,
        )
        .await
        .unwrap(),
        AccountPurgeGate::Run
    );
    let mut conn = pool.get().await.expect("redis connection");
    let (real_budget, sweep_budget): (Option<i64>, Option<i64>) = redis::pipe()
        .atomic()
        .get("account_purge:rate")
        .get("account_purge:sweep_rate")
        .query_async(&mut *conn)
        .await
        .unwrap();
    drop(conn);
    assert_eq!(
        real_budget,
        Some(1),
        "an account with revoked DM tickets bills the real-deletion budget"
    );
    assert_eq!(
        sweep_budget, None,
        "an account with revoked DM tickets must not bill the sweep budget"
    );

    account_purge::purge_account(&pool, &account, u64::MAX)
        .await
        .unwrap();
    assert!(
        !exists(&pool, &format!("dm_ticket_revoked_hashes:{hex}")).await,
        "the purge removes the revoked-ticket set"
    );
    redis_store::abandon_account_purge(&pool, &event, &account)
        .await
        .unwrap();

    del(
        &pool,
        &[
            redis_store::account_purge_tombstone_key(&account),
            redis_store::account_purge_vanish_at_key(&account),
            "account_purge:rate".to_string(),
            "account_purge:sweep_rate".to_string(),
        ],
    )
    .await;
}

/// The DM push-ticket halves carry their own restore guards inside the
/// preference purge: a snapshot published after the vanish is a
/// re-registered account's state and stays, while pre-vanish registrations,
/// revocations and the permanent contact stop go with the account.
#[tokio::test]
async fn dm_ticket_state_follows_the_snapshot_stamps_through_a_restore() {
    let Some(pool) = create_test_pool().await else {
        return;
    };
    let user = Keys::generate().public_key();
    let hex = user.to_hex();
    let vanish_at = now_secs() - 100;

    // Pre-vanish revocations with their stamp and the permanent contact
    // stop; a post-vanish active registration with its own stamp.
    let mut conn = pool.get().await.expect("redis connection");
    let _: () = redis::pipe()
        .atomic()
        .sadd(format!("dm_ticket_revoked_hashes:{hex}"), "tickethash-old")
        .set(
            format!("dm_ticket_revoked_hashes_version:{hex}"),
            format!("{:020}:old", vanish_at - 50),
        )
        .set(format!("dm_ticket_limit_reached:{hex}"), "1")
        .sadd(format!("dm_ticket_hashes:{hex}"), "tickethash-new")
        .set(
            format!("dm_ticket_hashes_version:{hex}"),
            format!("{:020}:new", vanish_at + 50),
        )
        .query_async(&mut *conn)
        .await
        .unwrap();
    drop(conn);

    let removed = crate::preferences::delete_user_preferences_before(&pool, &hex, vanish_at)
        .await
        .unwrap();

    assert_eq!(
        removed, 3,
        "the pre-vanish revoked set, its stamp and the stop go; the restored registrations stay"
    );
    assert!(
        exists(&pool, &format!("dm_ticket_hashes:{hex}")).await,
        "a post-vanish registration is a restore, not residue"
    );
    assert!(exists(&pool, &format!("dm_ticket_hashes_version:{hex}")).await);
    assert!(!exists(&pool, &format!("dm_ticket_revoked_hashes:{hex}")).await);
    assert!(!exists(&pool, &format!("dm_ticket_revoked_hashes_version:{hex}")).await);
    assert!(
        !exists(&pool, &format!("dm_ticket_limit_reached:{hex}")).await,
        "the permanent contact stop must not outlive the account it stopped"
    );

    del(
        &pool,
        &[
            format!("dm_ticket_hashes:{hex}"),
            format!("dm_ticket_hashes_version:{hex}"),
        ],
    )
    .await;
}

/// One notify list carries both halves of the bell relation, and the apply
/// must move the series views exactly like the creator views: index both
/// from a list, clear the dropped coordinates reverse-index first, and
/// refuse an older revision — a tie or older stamp never wins.
#[tokio::test]
async fn series_bells_ride_the_notify_list_apply() {
    let Some(pool) = create_test_pool().await else {
        return;
    };
    let subscriber = Keys::generate().public_key();
    let hex = subscriber.to_hex();
    let creator_a = Keys::generate().public_key();
    let creator_b = Keys::generate().public_key();
    let coordinate_a = format!("30005:{}:d-story", creator_a.to_hex());
    let coordinate_b = format!("30005:{}:d-clip", creator_b.to_hex());

    assert!(
        redis_store::replace_notify_list(
            &pool,
            &subscriber,
            &[],
            &[
                series_coordinate(&coordinate_a),
                series_coordinate(&coordinate_b)
            ],
            now_secs(),
            &test_event_id(101),
        )
        .await
        .unwrap(),
        "the first list must apply while nothing newer stands"
    );
    let mut conn = pool.get().await.expect("redis connection");
    let (forward, in_a, in_b): (i64, i64, i64) = redis::pipe()
        .atomic()
        .sismember(format!("notify_series_subs:{hex}"), &coordinate_a)
        .sismember(format!("notify_series_watchers:{coordinate_a}"), &hex)
        .sismember(format!("notify_series_watchers:{coordinate_b}"), &hex)
        .query_async(&mut *conn)
        .await
        .unwrap();
    drop(conn);
    assert_eq!(forward, 1, "the forward set holds the first coordinate");
    assert_eq!(in_a, 1, "the first reverse index gains the subscriber");
    assert_eq!(in_b, 1, "the second reverse index gains the subscriber");

    // A newer list that drops the second coordinate clears exactly that
    // half of the relation, reverse index first.
    assert!(redis_store::replace_notify_list(
        &pool,
        &subscriber,
        &[],
        std::slice::from_ref(&series_coordinate(&coordinate_a)),
        now_secs() + 10,
        &test_event_id(102),
    )
    .await
    .unwrap());
    let mut conn = pool.get().await.expect("redis connection");
    let (in_a, in_b, forward_has_b): (i64, i64, i64) = redis::pipe()
        .atomic()
        .sismember(format!("notify_series_watchers:{coordinate_a}"), &hex)
        .sismember(format!("notify_series_watchers:{coordinate_b}"), &hex)
        .sismember(format!("notify_series_subs:{hex}"), &coordinate_b)
        .query_async(&mut *conn)
        .await
        .unwrap();
    drop(conn);
    assert_eq!(in_a, 1, "the kept coordinate keeps its reverse entry");
    assert_eq!(in_b, 0, "the dropped coordinate loses its reverse entry");
    assert_eq!(
        forward_has_b, 0,
        "the dropped coordinate leaves the forward set"
    );

    // An older revision — or an equal stamp with a higher id — never wins.
    assert!(
        !redis_store::replace_notify_list(
            &pool,
            &subscriber,
            &[],
            std::slice::from_ref(&series_coordinate(&coordinate_b)),
            now_secs(),
            &test_event_id(103),
        )
        .await
        .unwrap(),
        "an older revision must be rejected"
    );
    let mut conn = pool.get().await.expect("redis connection");
    let (in_a, in_b): (i64, i64) = redis::pipe()
        .atomic()
        .sismember(format!("notify_series_watchers:{coordinate_a}"), &hex)
        .sismember(format!("notify_series_watchers:{coordinate_b}"), &hex)
        .query_async(&mut *conn)
        .await
        .unwrap();
    drop(conn);
    assert_eq!(in_a, 1, "the rejected revision changed nothing");
    assert_eq!(in_b, 0, "the rejected revision changed nothing");

    del(
        &pool,
        &[
            format!("notify_series_subs:{hex}"),
            format!("notify_subs_ts:{hex}"),
            format!("notify_series_watchers:{coordinate_a}"),
        ],
    )
    .await;
}

/// The reviewer's scenario, end to end at the storage layer: the account
/// vanishes, and a relay replay of its own pre-deletion notify list must not
/// rebuild any series bell — not the forward set, and not the memberships.
#[tokio::test]
async fn a_replayed_pre_deletion_notify_list_cannot_rebuild_series_bells() {
    let Some(pool) = create_test_pool().await else {
        return;
    };
    let user = Keys::generate().public_key();
    let hex = user.to_hex();
    let creator = Keys::generate().public_key();
    let coordinate = format!("30005:{}:d-story", creator.to_hex());
    let vanish_at = now_secs() - 100;
    let list_at = vanish_at - 100;

    assert!(
        redis_store::replace_notify_list(
            &pool,
            &user,
            &[],
            std::slice::from_ref(&series_coordinate(&coordinate)),
            list_at,
            &test_event_id(104),
        )
        .await
        .unwrap(),
        "the pre-deletion list must apply while no deletion record stands"
    );

    // The deletion record the vanish gate would have written, stamped past
    // the list: replays of pre-deletion lists are dropped at the apply.
    set_value(
        &pool,
        &redis_store::account_purge_tombstone_key(&user),
        &vanish_at.to_string(),
    )
    .await;

    account_purge::purge_account(&pool, &user, vanish_at)
        .await
        .unwrap();
    assert!(
        !exists(&pool, &format!("notify_series_subs:{hex}")).await,
        "the purge removes the series forward set"
    );
    assert!(
        !exists(&pool, &format!("notify_series_watchers:{coordinate}")).await,
        "the purge removes the series watcher membership"
    );

    // The relay replays the same pre-deletion list: the subscriber's record
    // drops the whole list, series entries included.
    assert!(
        !redis_store::replace_notify_list(
            &pool,
            &user,
            &[],
            std::slice::from_ref(&series_coordinate(&coordinate)),
            list_at,
            &test_event_id(104),
        )
        .await
        .unwrap(),
        "a replayed pre-deletion list must be dropped by the record"
    );
    assert!(
        !exists(&pool, &format!("notify_series_subs:{hex}")).await,
        "the replay rebuilt no forward set"
    );
    assert!(
        !exists(&pool, &format!("notify_series_watchers:{coordinate}")).await,
        "the replay rebuilt no membership"
    );

    del(&pool, &[redis_store::account_purge_tombstone_key(&user)]).await;
}

/// A series coordinate naming a *deleted creator* gets the same
/// skip-and-strip the p tags get: a pre-record list can neither create nor
/// keep the membership, while a post-record list — from a live lister
/// naming a creator they want bells from — applies as an ordinary
/// addition.
#[tokio::test]
async fn a_series_naming_a_deleted_creator_is_skipped_and_stripped() {
    let Some(pool) = create_test_pool().await else {
        return;
    };
    let subscriber = Keys::generate().public_key();
    let hex = subscriber.to_hex();
    let author = Keys::generate().public_key();
    let coordinate = format!("30005:{}:d-story", author.to_hex());
    let record_at = now_secs();
    let pre_record_at = record_at - 100;
    let post_record_at = record_at + 100;

    // The membership exists from before the author's deletion.
    assert!(redis_store::replace_notify_list(
        &pool,
        &subscriber,
        &[],
        std::slice::from_ref(&series_coordinate(&coordinate)),
        pre_record_at,
        &test_event_id(105),
    )
    .await
    .unwrap());
    // The author's deletion record, stamped after the list that belled it.
    set_value(
        &pool,
        &redis_store::account_purge_tombstone_key(&author),
        &record_at.to_string(),
    )
    .await;

    // A list replayed at the same instant — same stamp, same id, so the
    // ordering guard lets it through as the repair path — is stripped by
    // the series-creator record check.
    assert!(
        redis_store::replace_notify_list(
            &pool,
            &subscriber,
            &[],
            std::slice::from_ref(&series_coordinate(&coordinate)),
            pre_record_at,
            &test_event_id(105),
        )
        .await
        .unwrap(),
        "the exact replay applies (idempotent repair path) but strips the coordinate"
    );
    let mut conn = pool.get().await.expect("redis connection");
    let (forward, membership): (i64, i64) = redis::pipe()
        .atomic()
        .sismember(format!("notify_series_subs:{hex}"), &coordinate)
        .sismember(format!("notify_series_watchers:{coordinate}"), &hex)
        .query_async(&mut *conn)
        .await
        .unwrap();
    drop(conn);
    assert_eq!(
        forward, 0,
        "a coordinate naming a deleted creator leaves the forward set"
    );
    assert_eq!(
        membership, 0,
        "a coordinate naming a deleted creator loses its reverse membership"
    );

    // A list published after the author's recorded deletion can only come
    // from a live lister, so the same coordinate applies as an ordinary
    // addition — the restored-creator rule the p tags follow.
    assert!(redis_store::replace_notify_list(
        &pool,
        &subscriber,
        &[],
        std::slice::from_ref(&series_coordinate(&coordinate)),
        post_record_at,
        &test_event_id(106),
    )
    .await
    .unwrap());
    let mut conn = pool.get().await.expect("redis connection");
    let (forward, membership): (i64, i64) = redis::pipe()
        .atomic()
        .sismember(format!("notify_series_subs:{hex}"), &coordinate)
        .sismember(format!("notify_series_watchers:{coordinate}"), &hex)
        .query_async(&mut *conn)
        .await
        .unwrap();
    drop(conn);
    assert_eq!(
        forward, 1,
        "a post-record list names a creator the lister wants bells from"
    );
    assert_eq!(
        membership, 1,
        "a post-record list re-establishes the membership"
    );

    del(
        &pool,
        &[
            redis_store::account_purge_tombstone_key(&author),
            format!("notify_series_subs:{hex}"),
            format!("notify_subs_ts:{hex}"),
            format!("notify_series_watchers:{coordinate}"),
        ],
    )
    .await;
}

/// An author whose only direct state is the watcher sets of the series it
/// created is probe-empty by shape — those sets are keyed by series
/// coordinate, so the O(1) gate has no account key to read — and the
/// documented probe-empty tradeoff applies: the sweep budget is billed, the
/// record is still written at admission, and the admitted purge's scan
/// removes the sets.
#[tokio::test]
async fn an_author_whose_only_state_is_series_watchers_bills_the_sweep_budget() {
    let Some(pool) = create_test_pool().await else {
        return;
    };
    let _gate_lock = PURGE_GATE_TEST_LOCK.lock().await;
    let author = Keys::generate().public_key();
    let author_hex = author.to_hex();
    let fan = Keys::generate().public_key();
    let coordinate = format!("30005:{author_hex}:d-story");
    let list_at = now_secs() - 100;

    // A real series bell: the fan's list applies through the same script
    // production uses, so the watcher set below is exactly what it writes.
    assert!(redis_store::replace_notify_list(
        &pool,
        &fan,
        &[],
        std::slice::from_ref(&series_coordinate(&coordinate)),
        list_at,
        &test_event_id(107),
    )
    .await
    .unwrap());
    assert!(exists(&pool, &format!("notify_series_watchers:{coordinate}")).await);

    del(
        &pool,
        &[
            "account_purge:rate".to_string(),
            "account_purge:sweep_rate".to_string(),
        ],
    )
    .await;
    let event = test_event_id(108);
    assert_eq!(
        redis_store::gate_account_purge(
            &pool,
            &event,
            &author,
            now_secs(),
            TEST_LOCK_SECS,
            TEST_CLAIM_SECS,
            10_000,
        )
        .await
        .unwrap(),
        AccountPurgeGate::Run
    );
    let mut conn = pool.get().await.expect("redis connection");
    let (real_budget, sweep_budget, record): (Option<i64>, Option<i64>, Option<String>) =
        redis::pipe()
            .atomic()
            .get("account_purge:rate")
            .get("account_purge:sweep_rate")
            .get(redis_store::account_purge_tombstone_key(&author))
            .query_async(&mut *conn)
            .await
            .unwrap();
    drop(conn);
    assert_eq!(
        real_budget, None,
        "an author with no account-keyed state bills no real-deletion budget"
    );
    assert_eq!(
        sweep_budget,
        Some(1),
        "the authored-series watcher sets are coordinate-keyed, so the author is probe-empty"
    );
    assert!(
        record.is_some(),
        "a probe-empty admission still writes the deletion record at admission"
    );

    account_purge::purge_account(&pool, &author, now_secs())
        .await
        .unwrap();
    assert!(
        !exists(&pool, &format!("notify_series_watchers:{coordinate}")).await,
        "the admitted purge's scan still removes the authored series watcher set"
    );
    redis_store::abandon_account_purge(&pool, &event, &author)
        .await
        .unwrap();

    del(
        &pool,
        &[
            format!("notify_subs:{}", fan.to_hex()),
            format!("notify_subs_ts:{}", fan.to_hex()),
            redis_store::account_purge_tombstone_key(&author),
            redis_store::account_purge_vanish_at_key(&author),
            "account_purge:rate".to_string(),
            "account_purge:sweep_rate".to_string(),
        ],
    )
    .await;
}

/// The legacy author-claim fallback cannot date what it finds — an
/// unindexed claim key carries no created_at — so when the scan runs it
/// takes the matching unindexed keys wholesale, whatever replica wrote
/// them and whenever. That is the documented residual; this test pins it.
#[tokio::test]
async fn the_legacy_claim_scan_takes_undatable_keys_wholesale() {
    let Some(pool) = create_test_pool().await else {
        return;
    };
    let author = Keys::generate().public_key();
    let author_hex = author.to_hex();
    let reader = Keys::generate().public_key();
    let vanish_at = now_secs();

    // Direct state so the purge runs the legacy scan — a pre-vanish bell
    // list the purge's creator walk removes — plus an indexed pre-vanish
    // claim and two unindexed keys that no created_at can tell apart: one
    // "pre-vanish", one a post-restore straggler from an older replica. The
    // sweep cannot distinguish them, and takes both.
    let mut conn = pool.get().await.expect("redis connection");
    redis::pipe()
        .atomic()
        .sadd(format!("notify_subs:{author_hex}"), reader.to_hex())
        .set(format!("notify_subs_ts:{author_hex}"), "1:abc")
        .sadd(format!("notify_watchers:{}", reader.to_hex()), &author_hex)
        .query_async::<redis::Value>(&mut *conn)
        .await
        .expect("seed direct state");
    drop(conn);
    let indexed_claim = format!("dedup:34236:newPost:{author_hex}:d-old:{}", reader.to_hex());
    redis_store::record_video_coordinate_claim(
        &pool,
        &author,
        &indexed_claim,
        vanish_at - 10,
        3600,
    )
    .await
    .unwrap();
    let unindexed_pre = format!("dedup:34236:newPost:{author_hex}:d-pre:{}", reader.to_hex());
    let unindexed_post = format!(
        "dedup:34236:newPost:{author_hex}:d-post:{}",
        reader.to_hex()
    );
    set_exists(&pool, &unindexed_pre).await;
    set_exists(&pool, &unindexed_post).await;

    let summary = account_purge::purge_account(&pool, &author, vanish_at)
        .await
        .unwrap();
    assert_eq!(
        summary.author_claims, 3,
        "the indexed claim and both undatable unindexed keys are swept together"
    );
    assert!(!exists(&pool, &unindexed_pre).await);
    assert!(
        !exists(&pool, &unindexed_post).await,
        "the undatable post-vanish straggler goes with them: the accepted residual"
    );

    del(
        &pool,
        &[redis_store::build_author_video_claims_key(&author)],
    )
    .await;
}

/// The token removal batches its script calls, and the batches must lose
/// nothing: an account with more devices than one batch holds has every
/// un-fenced token removed while a token registered after the vanish
/// survives in whichever batch it lands.
#[tokio::test]
async fn the_purge_removes_every_registered_token_across_batches() {
    let Some(pool) = create_test_pool().await else {
        return;
    };
    let owner = Keys::generate().public_key();
    let owner_hex = owner.to_hex();
    let vanish_at = now_secs();
    let kept_token = unique_token("kept");

    let mut conn = pool.get().await.expect("redis connection");
    let mut pipe = redis::pipe();
    for i in 0..200 {
        let token = format!("batch-token-{owner_hex}-{i}");
        pipe.sadd(format!("user_tokens:{owner_hex}"), &token)
            .hset("token_to_pubkey", &token, &owner_hex)
            .zadd("stale_tokens", &token, vanish_at - 60);
    }
    pipe.sadd(format!("user_tokens:{owner_hex}"), &kept_token)
        .hset("token_to_pubkey", &kept_token, &owner_hex)
        .set(
            format!(
                "device_registration_order:{}",
                blake3::hash(kept_token.as_bytes()).to_hex()
            ),
            format!(
                r#"{{"operation":"register","owner":"owned","at":{},"id":"aa"}}"#,
                vanish_at + 100
            ),
        );
    pipe.query_async::<redis::Value>(&mut *conn)
        .await
        .expect("seed a fleet spanning several removal batches");
    drop(conn);

    let summary = account_purge::purge_account(&pool, &owner, vanish_at)
        .await
        .unwrap();
    assert_eq!(
        summary.tokens, 200,
        "every un-fenced token is removed across the batches"
    );
    let tokens = redis_store::get_tokens_for_pubkey(&pool, &owner)
        .await
        .unwrap();
    assert_eq!(
        tokens,
        vec![kept_token.clone()],
        "the post-vanish registration survives its batch"
    );
    let mut conn = pool.get().await.expect("redis connection");
    let kept_owner: Option<String> = redis::cmd("HGET")
        .arg("token_to_pubkey")
        .arg(&kept_token)
        .query_async(&mut *conn)
        .await
        .unwrap();
    drop(conn);
    assert_eq!(
        kept_owner,
        Some(owner_hex.clone()),
        "the kept token keeps its shared mapping"
    );

    del(
        &pool,
        &[
            format!("user_tokens:{owner_hex}"),
            format!(
                "device_registration_order:{}",
                blake3::hash(kept_token.as_bytes()).to_hex()
            ),
        ],
    )
    .await;
}

/// The registration fence must outlive the deletion fetch window: a vanish
/// fetched at the end of its window still relies on the fence to tell a
/// restored device from residue, so a registration taken out today keeps
/// its fence for the whole window, not just the replay horizon. A fence
/// that expired inside the horizon made a >7-day-old restore read as
/// pre-deletion residue to the late purge.
#[tokio::test]
async fn a_registration_fence_outlives_the_deletion_fetch_window() {
    let Some(pool) = create_test_pool().await else {
        return;
    };
    let owner = Keys::generate();
    let hex = owner.public_key().to_hex();
    let token = unique_token("fence-window");
    let window = 30 * 24 * 60 * 60u64;

    let registration = EventBuilder::new(Kind::from(3079), "")
        .custom_created_at(Timestamp::from(now_secs()))
        .sign_with_keys(&owner)
        .unwrap();
    let payload: crate::crypto::TokenPayload =
        serde_json::from_value(serde_json::json!({ "token": token })).unwrap();
    assert_eq!(
        redis_store::apply_device_registration(&pool, &registration, &payload, None, window)
            .await
            .unwrap(),
        redis_store::DeviceControlOutcome::Applied {
            previous_owner: None
        },
        "the registration applies"
    );

    let fence_key = format!(
        "device_registration_order:{}",
        blake3::hash(token.as_bytes()).to_hex()
    );
    let mut conn = pool.get().await.expect("redis connection");
    let ttl: i64 = redis::cmd("TTL")
        .arg(&fence_key)
        .query_async(&mut *conn)
        .await
        .expect("the fence exists");
    drop(conn);
    assert!(
        ttl as u64 >= window,
        "the fence must cover the deletion fetch window ({window}s), got {ttl}s"
    );

    del(&pool, &[format!("user_tokens:{hex}"), fence_key]).await;
    let mut conn = pool.get().await.expect("redis connection");
    let _: redis::RedisResult<redis::Value> = redis::pipe()
        .hdel("token_to_pubkey", &token)
        .zrem("stale_tokens", &token)
        .query_async::<redis::Value>(&mut *conn)
        .await;
}

/// The restore case the deletion fetch window exists for: the account
/// vanished weeks ago, restored more than a replay horizon ago, and the
/// vanish is honored at the end of its fetch window. The retained fence
/// says the device registered after the vanish, so the late purge keeps
/// it — and, with a live endpoint surviving, the restore's
/// timestamp-less bookkeeping too.
#[tokio::test]
async fn a_late_fetched_vanish_keeps_a_restore_registered_beyond_the_replay_horizon() {
    let Some(pool) = create_test_pool().await else {
        return;
    };
    let owner = Keys::generate();
    let account = owner.public_key();
    let hex = account.to_hex();
    let now = now_secs();
    let vanish_at = now - 25 * 24 * 60 * 60;
    let restored_at = now - 20 * 24 * 60 * 60;

    // The restore: registered twenty days ago, five days after the vanish.
    // The fence is seeded in the shape the device script writes — the
    // retention the window now guarantees is what keeps it alive at this
    // age, where the old horizon-bound fence had already expired.
    let token = unique_token("old-restore");
    let mut conn = pool.get().await.expect("redis connection");
    redis::pipe()
        .atomic()
        .sadd(format!("user_tokens:{hex}"), &token)
        .hset("token_to_pubkey", &token, &hex)
        .zadd("stale_tokens", &token, restored_at)
        .set(
            format!(
                "device_registration_order:{}",
                blake3::hash(token.as_bytes()).to_hex()
            ),
            format!(
                r#"{{"operation":"register","owner":"{hex}","at":"{:020}","id":"cc"}}"#,
                restored_at
            ),
        )
        .set(format!("delivery_budget:{hex}"), "1")
        .query_async::<redis::Value>(&mut *conn)
        .await
        .expect("seed a restore older than the replay horizon");
    drop(conn);

    let summary = account_purge::purge_account(&pool, &account, vanish_at)
        .await
        .unwrap();
    assert_eq!(
        summary.tokens, 0,
        "a restore older than the horizon must not read as pre-vanish residue"
    );
    let tokens = redis_store::get_tokens_for_pubkey(&pool, &account)
        .await
        .unwrap();
    assert_eq!(
        tokens,
        vec![token.clone()],
        "the restored device survives the late-fetched vanish"
    );
    assert!(
        exists(&pool, &format!("delivery_budget:{hex}")).await,
        "a surviving endpoint keeps the restore's timestamp-less bookkeeping"
    );

    del(
        &pool,
        &[
            format!("user_tokens:{hex}"),
            format!("delivery_budget:{hex}"),
            format!(
                "device_registration_order:{}",
                blake3::hash(token.as_bytes()).to_hex()
            ),
        ],
    )
    .await;
    let mut conn = pool.get().await.expect("redis connection");
    let _: redis::RedisResult<redis::Value> = redis::pipe()
        .hdel("token_to_pubkey", &token)
        .zrem("stale_tokens", &token)
        .query_async::<redis::Value>(&mut *conn)
        .await;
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
    let _gate_lock = PURGE_GATE_TEST_LOCK.lock().await;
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
    account_purge::purge_account(&pool, &account, u64::MAX)
        .await
        .unwrap();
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
    account_purge::purge_account(&pool, &account, u64::MAX)
        .await
        .unwrap();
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

/// When a late-fetched historical vanish runs against an account that has
/// already restored a post-vanish token, the timestamp-less recipient
/// bookkeeping that is dedup state (`delivery_state`, `coalescing`,
/// `recipient_delivery_claims`) and `author_delivery_claims` must be
/// preserved so live endpoints do not receive duplicate pushes. The visit
/// state must not: the owner chose to delete it on every purge, restored
/// account or not, so a restore is treated like a fresh account.
#[tokio::test]
async fn a_late_vanish_preserves_bookkeeping_and_claims_when_post_vanish_token_survives() {
    let Some(pool) = create_test_pool().await else {
        return;
    };
    let account = Keys::generate().public_key();
    let other = Keys::generate().public_key();
    let hex = account.to_hex();
    let other_hex = other.to_hex();
    let kept_token = unique_token("fcm-restored");
    let session = unique_token("session");
    let event_id_hex = test_event_id(101).to_hex();
    let vanish_at = now_secs() - 200;
    let restored_at = now_secs() - 50;

    let mut keys = seed_account(
        &pool,
        &account,
        &other,
        &other,
        &kept_token,
        &session,
        "b-keep",
        "t-keep",
        &event_id_hex,
    )
    .await;

    // Stamp the token's registration fence AFTER vanish_at so it survives.
    let fence_key = format!(
        "device_registration_order:{}",
        blake3::hash(kept_token.as_bytes()).to_hex()
    );
    let indexed_author_claim = format!("dedup:34236:newPost:{hex}:d-indexed:{other_hex}");
    redis_store::record_video_coordinate_claim(
        &pool,
        &account,
        &indexed_author_claim,
        restored_at,
        3600,
    )
    .await
    .unwrap();
    keys.push(indexed_author_claim.clone());
    keys.push(redis_store::build_author_video_claims_key(&account));
    keys.push(format!("dedup:34236:newPost:{hex}:d-9:{other_hex}"));
    keys.push(format!("dedup:7:like:{hex}:d-2:{other_hex}"));
    keys.push(format!("dedup:34236:{hex}:d-legacy:{other_hex}"));
    keys.push(format!("dedup:16:{hex}:d-legacy-2:{other_hex}"));

    let mut conn = pool.get().await.expect("redis connection");
    redis::cmd("SET")
        .arg(&fence_key)
        .arg(
            serde_json::json!({
                "at": format!("{restored_at:020}"),
                "id": test_event_id(102).to_hex(),
                "owner": hex,
                "operation": "register",
            })
            .to_string(),
        )
        .query_async::<()>(&mut *conn)
        .await
        .unwrap();
    drop(conn);

    let summary = account_purge::purge_account(&pool, &account, vanish_at)
        .await
        .unwrap();
    assert_eq!(summary.tokens, 0, "the post-vanish token must survive");
    assert_eq!(
        summary.delivery_state, 0,
        "delivery_state must be preserved"
    );
    assert_eq!(
        summary.activity_state, 5,
        "the visit state is deleted on every purge — restored account or not: \
         {summary:?}"
    );
    assert_eq!(summary.coalescing, 0, "coalescing state must be preserved");
    assert_eq!(
        summary.delivery_claims, 0,
        "recipient delivery claims must be preserved"
    );
    assert_eq!(
        summary.author_claims, 0,
        "author delivery claims must be preserved"
    );

    for preserved in [
        format!("user_tokens:{hex}"),
        format!("delivery_budget:{hex}"),
        format!("delivery_generations:{hex}"),
        format!("coalesce:emitted:{hex}"),
        format!("coalesce:throttle:{hex}"),
        format!("coalesce:disp:{event_id_hex}:{hex}"),
        format!("dedup:{event_id_hex}:{hex}"),
        format!("dedup:34236:newPost:{other_hex}:d-1:{hex}"),
        indexed_author_claim,
        redis_store::build_author_video_claims_key(&account),
    ] {
        assert!(
            exists(&pool, &preserved).await,
            "restored account must keep {preserved}"
        );
    }

    // The visit state is the owner-decided exception to the restore keep:
    // it goes on every purge, so the restored account starts fresh.
    for purged in [
        format!("notification_activity:{hex}"),
        format!("notification_active:{hex}"),
        format!("notification_activity_sessions:{hex}"),
        format!("notification_activity_session:{hex}:{session}"),
        format!("notification_work_generation:{hex}:workhash"),
    ] {
        assert!(
            !exists(&pool, &purged).await,
            "the visit state must not survive the purge: {purged}"
        );
    }

    del(&pool, &keys).await;
    let mut conn = pool.get().await.expect("redis connection");
    let group_id = format!("activity:{hex}:t-keep:b-keep");
    let _: redis::RedisResult<redis::Value> = redis::pipe()
        .atomic()
        .zrem("stale_tokens", &kept_token)
        .hdel("token_to_pubkey", &kept_token)
        .hdel("token_timezone_offsets", &kept_token)
        .hdel("token_timezone_names", &kept_token)
        .hdel("token_campaign_target_types", &kept_token)
        .hdel("token_release_metadata", &kept_token)
        .hdel("token_dm_routing_owners", &kept_token)
        .zrem("coalesce:due", &group_id)
        .zrem("coalesce:leases", &group_id)
        .query_async(&mut *conn)
        .await;
}

/// Author video claims are indexed in `author_video_claims:{author}` so real
/// authors bill `account_purge:rate` and delete their claims in O(k), while
/// sweep-only fresh keys with zero direct state skip the legacy `SCAN dedup:*`
/// fallback.
#[tokio::test]
async fn author_video_claims_index_avoids_legacy_scan_on_sweep_only_fresh_keys() {
    let Some(pool) = create_test_pool().await else {
        return;
    };
    let _gate_lock = PURGE_GATE_TEST_LOCK.lock().await;
    del(
        &pool,
        &[
            "account_purge:rate".to_string(),
            "account_purge:sweep_rate".to_string(),
        ],
    )
    .await;

    let real_author = Keys::generate().public_key();
    let watcher = Keys::generate().public_key();
    let indexed_claim = format!(
        "dedup:34236:newPost:{}:d-idx:{}",
        real_author.to_hex(),
        watcher.to_hex()
    );
    redis_store::record_video_coordinate_claim(
        &pool,
        &real_author,
        &indexed_claim,
        now_secs() - 60,
        3600,
    )
    .await
    .unwrap();
    assert!(exists(&pool, &indexed_claim).await);
    assert!(
        exists(
            &pool,
            &redis_store::build_author_video_claims_key(&real_author)
        )
        .await
    );

    // An author with only `author_video_claims:{author}` is recognized as
    // having direct state and bills `account_purge:rate` (not `sweep_rate`).
    let real_event = test_event_id(103);
    assert_eq!(
        redis_store::gate_account_purge(
            &pool,
            &real_event,
            &real_author,
            now_secs(),
            TEST_LOCK_SECS,
            TEST_CLAIM_SECS,
            10,
        )
        .await
        .unwrap(),
        AccountPurgeGate::Run
    );
    let mut conn = pool.get().await.expect("redis connection");
    let real_budget: i64 = redis::cmd("GET")
        .arg("account_purge:rate")
        .query_async(&mut *conn)
        .await
        .unwrap_or(0);
    let sweep_budget: i64 = redis::cmd("GET")
        .arg("account_purge:sweep_rate")
        .query_async(&mut *conn)
        .await
        .unwrap_or(0);
    drop(conn);
    assert_eq!(
        real_budget, 1,
        "indexed author must bill real-deletion budget"
    );
    assert_eq!(sweep_budget, 0, "indexed author must not bill sweep budget");

    let summary = account_purge::purge_account(&pool, &real_author, u64::MAX)
        .await
        .unwrap();
    assert_eq!(summary.author_claims, 1);
    assert!(!exists(&pool, &indexed_claim).await);
    assert!(
        !exists(
            &pool,
            &redis_store::build_author_video_claims_key(&real_author)
        )
        .await
    );
    redis_store::abandon_account_purge(&pool, &real_event, &real_author)
        .await
        .unwrap();

    // A sweep-only fresh key with zero direct state must NOT run `SCAN dedup:*`:
    // an unindexed legacy key seeded directly is untouched because no full scan ran.
    let fresh_key = Keys::generate().public_key();
    let unindexed_legacy = format!(
        "dedup:34236:newPost:{}:d-unindexed:{}",
        fresh_key.to_hex(),
        watcher.to_hex()
    );
    set_exists(&pool, &unindexed_legacy).await;
    let fresh_summary = account_purge::purge_account(&pool, &fresh_key, u64::MAX)
        .await
        .unwrap();
    assert_eq!(
        fresh_summary.author_claims, 0,
        "sweep-only fresh key must skip legacy SCAN dedup:*"
    );
    assert!(
        exists(&pool, &unindexed_legacy).await,
        "unindexed legacy key stays untouched when full SCAN dedup:* is skipped"
    );

    del(
        &pool,
        &[
            unindexed_legacy,
            redis_store::account_purge_tombstone_key(&real_author),
            redis_store::account_purge_vanish_at_key(&real_author),
            "account_purge:rate".to_string(),
            "account_purge:sweep_rate".to_string(),
        ],
    )
    .await;
}

/// Even when a restored author has no push tokens and no bell watchers (e.g. a
/// web client publishing a video mentioning someone), `delete_author_delivery_claims`
/// compares each indexed claim's `event_created_at` against `vanish_created_at`,
/// deleting pre-vanish claims (`<= vanish_created_at`) while preserving
/// post-vanish claims (`> vanish_created_at`).
#[tokio::test]
async fn author_video_claims_preserve_post_vanish_entries_without_endpoints_or_watchers() {
    let Some(pool) = create_test_pool().await else {
        return;
    };
    let author = Keys::generate().public_key();
    let mentioned = Keys::generate().public_key();
    let vanish_at = now_secs() - 100;
    let pre_claim = format!(
        "dedup:34236:mention:{}:d-pre:{}",
        author.to_hex(),
        mentioned.to_hex()
    );
    let post_claim = format!(
        "dedup:34236:mention:{}:d-post:{}",
        author.to_hex(),
        mentioned.to_hex()
    );

    redis_store::record_video_coordinate_claim(&pool, &author, &pre_claim, vanish_at - 10, 3600)
        .await
        .unwrap();
    redis_store::record_video_coordinate_claim(&pool, &author, &post_claim, vanish_at + 10, 3600)
        .await
        .unwrap();

    let summary = account_purge::purge_account(&pool, &author, vanish_at)
        .await
        .unwrap();
    assert_eq!(
        summary.author_claims, 1,
        "only the pre-vanish claim must be removed"
    );
    assert!(
        !exists(&pool, &pre_claim).await,
        "pre-vanish author claim must be deleted"
    );
    assert!(
        exists(&pool, &post_claim).await,
        "post-vanish author claim must survive even without tokens or watchers"
    );
    assert!(
        exists(&pool, &redis_store::build_author_video_claims_key(&author)).await,
        "author_video_claims index must keep the surviving post-vanish member"
    );

    del(
        &pool,
        &[
            pre_claim,
            post_claim,
            redis_store::build_author_video_claims_key(&author),
        ],
    )
    .await;
}
