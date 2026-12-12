// ABOUTME: Redis round-trip tests for the notify-list reverse index.
// ABOUTME: Skips cleanly when Redis is unavailable, per the dedup_test convention.

use divine_push_service::redis_store;
use divine_push_service::series::SeriesCoordinate;
use nostr_sdk::prelude::*;
use std::collections::HashSet;

async fn create_test_pool() -> Option<redis_store::RedisPool> {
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

/// Remove every key this test family touches for the given pubkeys.
async fn cleanup(pool: &redis_store::RedisPool, keys: &[String]) {
    let mut conn = pool.get().await.expect("redis connection");
    for key in keys {
        let _: redis::RedisResult<i64> = redis::cmd("DEL").arg(key).query_async(&mut *conn).await;
    }
}

/// Deterministic stand-in event id. Only its ordering matters to the guard, so
/// tests that care about a tie build ids explicitly instead of using this.
fn test_event_id(seed: u64) -> EventId {
    let mut bytes = [0u8; 32];
    bytes[24..].copy_from_slice(&seed.to_be_bytes());
    EventId::from_slice(&bytes).expect("32 bytes is a valid event id")
}

fn keys_for(subscriber: &PublicKey, creators: &[PublicKey]) -> Vec<String> {
    let mut keys = vec![
        format!("notify_subs:{}", subscriber.to_hex()),
        format!("notify_subs_ts:{}", subscriber.to_hex()),
    ];
    for creator in creators {
        keys.push(format!("notify_watchers:{}", creator.to_hex()));
    }
    keys
}

#[tokio::test]
async fn test_publishing_a_list_populates_the_reverse_index() {
    let Some(pool) = create_test_pool().await else {
        return;
    };

    let subscriber = Keys::generate().public_key();
    let creator_a = Keys::generate().public_key();
    let creator_b = Keys::generate().public_key();
    let all = [creator_a, creator_b];
    cleanup(&pool, &keys_for(&subscriber, &all)).await;

    let applied = redis_store::replace_notify_subscriptions(
        &pool,
        &subscriber,
        &[creator_a, creator_b],
        1000,
        &test_event_id(1),
    )
    .await
    .expect("replace should succeed");
    assert!(applied, "a first list must be applied");

    let watchers_a = redis_store::get_notify_watchers(&pool, &creator_a)
        .await
        .expect("watchers lookup");
    let watchers_b = redis_store::get_notify_watchers(&pool, &creator_b)
        .await
        .expect("watchers lookup");

    assert_eq!(watchers_a, vec![subscriber]);
    assert_eq!(watchers_b, vec![subscriber]);

    cleanup(&pool, &keys_for(&subscriber, &all)).await;
}

#[tokio::test]
async fn test_membership_agrees_with_the_full_watcher_read() {
    // `is_notify_watcher` is the bell fallback's read, and it has to answer
    // exactly what `get_notify_watchers(..).contains(..)` answered before it,
    // including for a creator whose watcher key does not exist at all.
    let Some(pool) = create_test_pool().await else {
        return;
    };

    let subscriber = Keys::generate().public_key();
    let stranger = Keys::generate().public_key();
    let creator = Keys::generate().public_key();
    let unwatched = Keys::generate().public_key();
    let all = [creator, unwatched];
    cleanup(&pool, &keys_for(&subscriber, &all)).await;

    redis_store::replace_notify_subscriptions(
        &pool,
        &subscriber,
        &[creator],
        1000,
        &test_event_id(1),
    )
    .await
    .expect("replace should succeed");

    for (creator_under_test, candidate) in [
        (creator, subscriber),
        (creator, stranger),
        (unwatched, subscriber),
    ] {
        let full = redis_store::get_notify_watchers(&pool, &creator_under_test)
            .await
            .expect("watchers lookup")
            .contains(&candidate);
        let member = redis_store::is_notify_watcher(&pool, &creator_under_test, &candidate)
            .await
            .expect("membership lookup");
        assert_eq!(
            member, full,
            "SISMEMBER must agree with SMEMBERS for creator {creator_under_test} and candidate {candidate}"
        );
    }

    assert!(
        redis_store::is_notify_watcher(&pool, &creator, &subscriber)
            .await
            .expect("membership lookup"),
        "the subscriber watches the creator they belled"
    );
    assert!(
        !redis_store::is_notify_watcher(&pool, &unwatched, &subscriber)
            .await
            .expect("membership lookup"),
        "a missing watcher key is not a membership"
    );

    cleanup(&pool, &keys_for(&subscriber, &all)).await;
}

#[tokio::test]
async fn test_shrinking_a_list_removes_only_the_dropped_creator() {
    let Some(pool) = create_test_pool().await else {
        return;
    };

    let subscriber = Keys::generate().public_key();
    let kept = Keys::generate().public_key();
    let dropped = Keys::generate().public_key();
    let all = [kept, dropped];
    cleanup(&pool, &keys_for(&subscriber, &all)).await;

    redis_store::replace_notify_subscriptions(
        &pool,
        &subscriber,
        &[kept, dropped],
        1000,
        &test_event_id(1000),
    )
    .await
    .expect("initial replace");

    // Republished list without `dropped` — an unbell.
    let applied = redis_store::replace_notify_subscriptions(
        &pool,
        &subscriber,
        &[kept],
        2000,
        &test_event_id(2000),
    )
    .await
    .expect("second replace");
    assert!(applied);

    assert_eq!(
        redis_store::get_notify_watchers(&pool, &kept)
            .await
            .expect("watchers lookup"),
        vec![subscriber],
        "a creator still on the list keeps the watcher"
    );
    assert!(
        redis_store::get_notify_watchers(&pool, &dropped)
            .await
            .expect("watchers lookup")
            .is_empty(),
        "an unbelled creator loses the watcher"
    );

    cleanup(&pool, &keys_for(&subscriber, &all)).await;
}

#[tokio::test]
async fn test_empty_list_clears_every_subscription() {
    let Some(pool) = create_test_pool().await else {
        return;
    };

    let subscriber = Keys::generate().public_key();
    let creator = Keys::generate().public_key();
    let all = [creator];
    cleanup(&pool, &keys_for(&subscriber, &all)).await;

    redis_store::replace_notify_subscriptions(
        &pool,
        &subscriber,
        &[creator],
        1000,
        &test_event_id(1000),
    )
    .await
    .expect("initial replace");

    // A user who unbelled everyone publishes a list with no p tags. This is
    // legitimate, not malformed, and must clear the index.
    let applied = redis_store::replace_notify_subscriptions(
        &pool,
        &subscriber,
        &[],
        2000,
        &test_event_id(2000),
    )
    .await
    .expect("empty replace");
    assert!(applied);

    assert!(
        redis_store::get_notify_watchers(&pool, &creator)
            .await
            .expect("watchers lookup")
            .is_empty(),
        "an empty list clears the reverse index"
    );

    cleanup(&pool, &keys_for(&subscriber, &all)).await;
}

#[tokio::test]
async fn test_older_replacement_is_ignored() {
    let Some(pool) = create_test_pool().await else {
        return;
    };

    let subscriber = Keys::generate().public_key();
    let creator = Keys::generate().public_key();
    let all = [creator];
    cleanup(&pool, &keys_for(&subscriber, &all)).await;

    redis_store::replace_notify_subscriptions(
        &pool,
        &subscriber,
        &[creator],
        2000,
        &test_event_id(2000),
    )
    .await
    .expect("initial replace");

    // A relay delivering a stale replacement after a newer one must not
    // resurrect an unbell.
    let applied = redis_store::replace_notify_subscriptions(
        &pool,
        &subscriber,
        &[],
        1000,
        &test_event_id(1000),
    )
    .await
    .expect("stale replace");
    assert!(!applied, "an older created_at must be rejected");

    assert_eq!(
        redis_store::get_notify_watchers(&pool, &creator)
            .await
            .expect("watchers lookup"),
        vec![subscriber],
        "the newer list survives a stale replacement"
    );

    cleanup(&pool, &keys_for(&subscriber, &all)).await;
}

#[tokio::test]
async fn test_replaying_the_same_event_repairs_the_reverse_index() {
    let Some(pool) = create_test_pool().await else {
        return;
    };

    let subscriber = Keys::generate().public_key();
    let creator = Keys::generate().public_key();
    let all = [creator];
    cleanup(&pool, &keys_for(&subscriber, &all)).await;

    redis_store::replace_notify_subscriptions(
        &pool,
        &subscriber,
        &[creator],
        2000,
        &test_event_id(2000),
    )
    .await
    .expect("initial replace");

    let watchers_key = format!("notify_watchers:{}", creator.to_hex());
    let mut conn = pool.get().await.expect("redis connection");
    let _: () = redis::cmd("DEL")
        .arg(&watchers_key)
        .query_async(&mut *conn)
        .await
        .expect("simulate lost reverse index");

    let applied = redis_store::replace_notify_subscriptions(
        &pool,
        &subscriber,
        &[creator],
        2000,
        &test_event_id(2000),
    )
    .await
    .expect("exact replay");
    assert!(
        applied,
        "the same event delivered twice is an idempotent repair path"
    );
    assert_eq!(
        redis_store::get_notify_watchers(&pool, &creator)
            .await
            .expect("watchers lookup"),
        vec![subscriber],
        "an exact replay re-asserts the reverse index"
    );

    cleanup(&pool, &keys_for(&subscriber, &all)).await;
}

#[tokio::test]
async fn test_a_created_at_tie_is_resolved_by_the_lower_event_id() {
    // NIP-01: "in case of replaceable events with the same timestamp, the event
    // with the lowest id (first in lexical order) should be retained". Resolving
    // by arrival order instead lets this service and the relay hold permanently
    // different lists, so a rebuild from relay history disagrees with what was
    // served live.
    let Some(pool) = create_test_pool().await else {
        return;
    };

    let subscriber = Keys::generate().public_key();
    let creator = Keys::generate().public_key();
    let all = [creator];
    cleanup(&pool, &keys_for(&subscriber, &all)).await;

    // The higher id arrives first, so it is what we are holding.
    redis_store::replace_notify_subscriptions(
        &pool,
        &subscriber,
        &[creator],
        2000,
        &test_event_id(9),
    )
    .await
    .expect("initial replace");

    // Same second, lower id: the relay retains this one, so we must too, even
    // though it arrived second.
    let applied =
        redis_store::replace_notify_subscriptions(&pool, &subscriber, &[], 2000, &test_event_id(4))
            .await
            .expect("lower-id replace");
    assert!(
        applied,
        "a same-second event with a lower id is the one NIP-01 retains"
    );
    assert!(
        redis_store::get_notify_watchers(&pool, &creator)
            .await
            .expect("watchers lookup")
            .is_empty(),
        "the retained list is the one that was applied"
    );

    cleanup(&pool, &keys_for(&subscriber, &all)).await;
}

#[tokio::test]
async fn test_a_created_at_tie_rejects_a_higher_event_id() {
    // The other side of the tie-break, and the one that reads backwards from
    // "newer wins": arriving second is not enough, the id has to sort lower.
    let Some(pool) = create_test_pool().await else {
        return;
    };

    let subscriber = Keys::generate().public_key();
    let creator = Keys::generate().public_key();
    let all = [creator];
    cleanup(&pool, &keys_for(&subscriber, &all)).await;

    redis_store::replace_notify_subscriptions(
        &pool,
        &subscriber,
        &[creator],
        2000,
        &test_event_id(4),
    )
    .await
    .expect("initial replace");

    let applied =
        redis_store::replace_notify_subscriptions(&pool, &subscriber, &[], 2000, &test_event_id(9))
            .await
            .expect("higher-id replace");
    assert!(
        !applied,
        "a same-second event with a higher id is the one NIP-01 discards"
    );
    assert_eq!(
        redis_store::get_notify_watchers(&pool, &creator)
            .await
            .expect("watchers lookup"),
        vec![subscriber],
        "the lower-id list survives"
    );

    cleanup(&pool, &keys_for(&subscriber, &all)).await;
}

#[tokio::test]
async fn test_a_legacy_bare_timestamp_still_guards_and_is_upgraded() {
    // `notify_subs_ts` used to hold a bare integer. Deployed instances have
    // those, so the read path has to keep working: a tie against a value with no
    // id stays rejected (nothing to compare), a newer list still applies, and
    // applying it writes the new format so the tie-break works from then on.
    let Some(pool) = create_test_pool().await else {
        return;
    };

    let subscriber = Keys::generate().public_key();
    let creator = Keys::generate().public_key();
    let all = [creator];
    cleanup(&pool, &keys_for(&subscriber, &all)).await;

    let ts_key = format!("notify_subs_ts:{}", subscriber.to_hex());
    let mut conn = pool.get().await.expect("redis connection");
    let _: () = redis::cmd("SET")
        .arg(&ts_key)
        .arg(2000)
        .query_async(&mut *conn)
        .await
        .expect("seed the legacy format");

    let applied = redis_store::replace_notify_subscriptions(
        &pool,
        &subscriber,
        &[creator],
        2000,
        &test_event_id(1),
    )
    .await
    .expect("tie against legacy");
    assert!(
        !applied,
        "a tie against a stored value with no id has nothing to break on"
    );

    let applied = redis_store::replace_notify_subscriptions(
        &pool,
        &subscriber,
        &[creator],
        2001,
        &test_event_id(9),
    )
    .await
    .expect("newer than legacy");
    assert!(applied, "a strictly newer list still applies");

    let stored: String = redis::cmd("GET")
        .arg(&ts_key)
        .query_async(&mut *conn)
        .await
        .expect("read back");
    assert_eq!(
        stored,
        format!("2001:{}", test_event_id(9).to_hex()),
        "applying upgrades the key to the tie-breakable format"
    );

    // And the tie-break now works against the upgraded value.
    let applied =
        redis_store::replace_notify_subscriptions(&pool, &subscriber, &[], 2001, &test_event_id(2))
            .await
            .expect("tie against upgraded");
    assert!(applied, "a lower id wins once the stored id is known");

    cleanup(&pool, &keys_for(&subscriber, &all)).await;
}

#[test]
fn test_rate_limit_key_carries_full_pubkeys() {
    let subscriber = Keys::generate().public_key();
    let creator = Keys::generate().public_key();

    let key = redis_store::build_notify_rate_key(&subscriber, &creator);

    // Nostr identifiers are never truncated, in keys or anywhere else.
    assert!(key.contains(&subscriber.to_hex()));
    assert!(key.contains(&creator.to_hex()));
    assert_eq!(
        key,
        format!("notify_rate:{}:{}", subscriber.to_hex(), creator.to_hex())
    );
}

#[tokio::test]
async fn test_rate_limit_window_is_scoped_per_creator() {
    let Some(pool) = create_test_pool().await else {
        return;
    };

    let subscriber = Keys::generate().public_key();
    let throttled = Keys::generate().public_key();
    let other = Keys::generate().public_key();

    let throttled_key = redis_store::build_notify_rate_key(&subscriber, &throttled);
    let other_key = redis_store::build_notify_rate_key(&subscriber, &other);
    cleanup(&pool, &[throttled_key.clone(), other_key.clone()]).await;

    // Simulate a delivered push opening the window for one creator.
    redis_store::set_cached_string(&pool, &throttled_key, "1", 3600)
        .await
        .expect("open window");

    assert!(
        redis_store::get_cached_string(&pool, &throttled_key)
            .await
            .expect("lookup")
            .is_some(),
        "a second video from the same creator is inside the window"
    );
    assert!(
        redis_store::get_cached_string(&pool, &other_key)
            .await
            .expect("lookup")
            .is_none(),
        "a video from a different creator is unaffected"
    );

    cleanup(&pool, &[throttled_key, other_key]).await;
}

#[tokio::test]
async fn test_two_subscribers_watching_one_creator() {
    let Some(pool) = create_test_pool().await else {
        return;
    };

    let subscriber_a = Keys::generate().public_key();
    let subscriber_b = Keys::generate().public_key();
    let creator = Keys::generate().public_key();
    cleanup(&pool, &keys_for(&subscriber_a, &[creator])).await;
    cleanup(&pool, &keys_for(&subscriber_b, &[creator])).await;

    redis_store::replace_notify_subscriptions(
        &pool,
        &subscriber_a,
        &[creator],
        1000,
        &test_event_id(1000),
    )
    .await
    .expect("replace a");
    redis_store::replace_notify_subscriptions(
        &pool,
        &subscriber_b,
        &[creator],
        1000,
        &test_event_id(1000),
    )
    .await
    .expect("replace b");

    let mut watchers = redis_store::get_notify_watchers(&pool, &creator)
        .await
        .expect("watchers lookup");
    watchers.sort_by_key(|pk| pk.to_hex());
    let mut expected = vec![subscriber_a, subscriber_b];
    expected.sort_by_key(|pk| pk.to_hex());
    assert_eq!(watchers, expected);

    // One unbelling must not disturb the other.
    redis_store::replace_notify_subscriptions(
        &pool,
        &subscriber_a,
        &[],
        2000,
        &test_event_id(2000),
    )
    .await
    .expect("unbell a");
    assert_eq!(
        redis_store::get_notify_watchers(&pool, &creator)
            .await
            .expect("watchers lookup"),
        vec![subscriber_b]
    );

    cleanup(&pool, &keys_for(&subscriber_a, &[creator])).await;
    cleanup(&pool, &keys_for(&subscriber_b, &[creator])).await;
}

/// A Lua script is atomic but not transactional: Redis will not interleave
/// anything else, but a script that dies partway keeps the writes it already
/// made. A write rejected under `maxmemory` is the reachable way in; here the
/// abort is injected by parking a string on one `notify_watchers:*` key, so
/// `SADD` raises `WRONGTYPE` at a chosen point in the add loop.
///
/// What has to survive it is the forward index. It is the only record of which
/// watcher sets name this subscriber, so if it comes back *short*, the creators
/// it lost can never be unbelled: `previous` omits them, their `SREM` is never
/// issued, and the pushes continue. A superset is recoverable; a subset is not.
#[tokio::test]
async fn test_a_half_applied_list_still_converges_on_the_next_one() {
    let Some(pool) = create_test_pool().await else {
        return;
    };

    let subscriber = Keys::generate().public_key();
    let kept = Keys::generate().public_key();
    let dropped = Keys::generate().public_key();
    let poisoned = Keys::generate().public_key();
    let all = [kept, dropped, poisoned];
    cleanup(&pool, &keys_for(&subscriber, &all)).await;

    redis_store::replace_notify_subscriptions(
        &pool,
        &subscriber,
        &[kept, dropped],
        1000,
        &test_event_id(1000),
    )
    .await
    .expect("initial list");

    // Park a string where a watcher set belongs.
    let poisoned_key = format!("notify_watchers:{}", poisoned.to_hex());
    {
        let mut conn = pool.get().await.expect("redis connection");
        let _: () = redis::cmd("SET")
            .arg(&poisoned_key)
            .arg("not a set")
            .query_async(&mut *conn)
            .await
            .expect("poison the watcher key");
    }

    // `poisoned` is listed first, so the script dies before it re-adds `kept`.
    let interrupted = redis_store::replace_notify_subscriptions(
        &pool,
        &subscriber,
        &[poisoned, kept],
        2000,
        &test_event_id(2000),
    )
    .await;
    assert!(
        interrupted.is_err(),
        "the injection must actually abort the script, or this test proves nothing"
    );

    // The invariant, stated where it is broken: the forward index still names
    // every creator whose watcher set names this subscriber.
    let forward: Vec<String> = {
        let mut conn = pool.get().await.expect("redis connection");
        redis::cmd("SMEMBERS")
            .arg(format!("notify_subs:{}", subscriber.to_hex()))
            .query_async(&mut *conn)
            .await
            .expect("read the forward index")
    };
    assert!(
        forward.contains(&kept.to_hex()),
        "a half-applied list must leave the forward index a superset, not a subset"
    );

    // Clear the injection so the next list runs to completion.
    cleanup(&pool, &[poisoned_key]).await;

    // The subscriber unbells everyone. Republishing is the only corrective
    // action a user has, so it has to be enough.
    redis_store::replace_notify_subscriptions(&pool, &subscriber, &[], 3000, &test_event_id(3000))
        .await
        .expect("unbell everyone");

    assert!(
        redis_store::get_notify_watchers(&pool, &kept)
            .await
            .expect("watchers lookup")
            .is_empty(),
        "a creator stranded by the interrupted list must still be removable"
    );

    cleanup(&pool, &keys_for(&subscriber, &all)).await;
}

#[tokio::test]
async fn test_watcher_pages_walk_to_full_coverage() {
    let Some(pool) = create_test_pool().await else {
        return;
    };

    // 150, not a handful. Below Redis's `set-max-listpack-entries` (128 by
    // default) a set is listpack-encoded and SSCAN returns every member in one
    // reply whatever COUNT asks for, so a three-member set walks exactly one
    // page and the test passes against a `get_notify_watchers_page` that
    // ignores its cursor entirely.
    let subscribers: Vec<PublicKey> = (0..150).map(|_| Keys::generate().public_key()).collect();
    let creator = Keys::generate().public_key();
    for subscriber in &subscribers {
        cleanup(&pool, &keys_for(subscriber, &[creator])).await;
    }

    for (idx, subscriber) in subscribers.iter().enumerate() {
        redis_store::replace_notify_subscriptions(
            &pool,
            subscriber,
            &[creator],
            1000 + idx as u64,
            &test_event_id(1000 + idx as u64),
        )
        .await
        .expect("replace");
    }

    let mut cursor = 0;
    let mut pages = 0;
    let mut watchers = HashSet::new();
    loop {
        let page = redis_store::get_notify_watchers_page(&pool, &creator, cursor, 10)
            .await
            .expect("watcher page lookup");
        pages += 1;
        watchers.extend(page.watchers);
        if page.next_cursor == 0 {
            break;
        }
        cursor = page.next_cursor;
    }

    assert!(
        pages > 1,
        "the walk must cross a page boundary to test anything, got {pages}"
    );
    let expected: HashSet<PublicKey> = subscribers.iter().copied().collect();
    assert_eq!(watchers, expected);

    for subscriber in &subscribers {
        cleanup(&pool, &keys_for(subscriber, &[creator])).await;
    }
}

// =============================================================================
// Series bells (`a` tags on the same list)
// =============================================================================

fn series_of(creator: &PublicKey, d_tag: &str) -> SeriesCoordinate {
    SeriesCoordinate::parse(&format!("30005:{}:{}", creator.to_hex(), d_tag))
        .expect("canonical series coordinate")
}

fn series_keys_for(subscriber: &PublicKey, series: &[SeriesCoordinate]) -> Vec<String> {
    let mut keys = vec![format!("notify_series_subs:{}", subscriber.to_hex())];
    for coordinate in series {
        keys.push(format!("notify_series_watchers:{}", coordinate.as_str()));
    }
    keys
}

/// Every subscriber watching `series`, walked page by page.
async fn series_watchers(
    pool: &redis_store::RedisPool,
    series: &SeriesCoordinate,
) -> HashSet<PublicKey> {
    let mut cursor = 0;
    let mut watchers = HashSet::new();
    loop {
        let page = redis_store::get_series_watchers_page(pool, series, cursor, 10)
            .await
            .expect("series watcher page");
        watchers.extend(page.watchers);
        if page.next_cursor == 0 {
            return watchers;
        }
        cursor = page.next_cursor;
    }
}

#[tokio::test]
async fn test_a_list_indexes_creators_and_series_together() {
    let Some(pool) = create_test_pool().await else {
        return;
    };

    let subscriber = Keys::generate().public_key();
    let creator = Keys::generate().public_key();
    let series = series_of(&Keys::generate().public_key(), "show");
    let mut keys = keys_for(&subscriber, &[creator]);
    keys.extend(series_keys_for(&subscriber, std::slice::from_ref(&series)));
    cleanup(&pool, &keys).await;

    let applied = redis_store::replace_notify_list(
        &pool,
        &subscriber,
        &[creator],
        std::slice::from_ref(&series),
        1000,
        &test_event_id(1000),
    )
    .await
    .expect("replace");
    assert!(applied);

    assert_eq!(
        redis_store::get_notify_watchers(&pool, &creator)
            .await
            .expect("watchers lookup"),
        vec![subscriber]
    );
    assert_eq!(
        series_watchers(&pool, &series).await,
        HashSet::from([subscriber])
    );
    assert!(redis_store::is_series_watcher(&pool, &series, &subscriber)
        .await
        .expect("membership"));

    cleanup(&pool, &keys).await;
}

#[tokio::test]
async fn test_a_revision_replaces_the_series_set_and_an_empty_one_clears_it() {
    let Some(pool) = create_test_pool().await else {
        return;
    };

    let subscriber = Keys::generate().public_key();
    let kept = series_of(&Keys::generate().public_key(), "kept");
    let dropped = series_of(&Keys::generate().public_key(), "dropped");
    let keys = series_keys_for(&subscriber, &[kept.clone(), dropped.clone()]);
    let mut all_keys = keys_for(&subscriber, &[]);
    all_keys.extend(keys);
    cleanup(&pool, &all_keys).await;

    redis_store::replace_notify_list(
        &pool,
        &subscriber,
        &[],
        &[kept.clone(), dropped.clone()],
        1000,
        &test_event_id(1000),
    )
    .await
    .expect("initial replace");

    redis_store::replace_notify_list(
        &pool,
        &subscriber,
        &[],
        std::slice::from_ref(&kept),
        2000,
        &test_event_id(2000),
    )
    .await
    .expect("shrink");
    assert_eq!(
        series_watchers(&pool, &kept).await,
        HashSet::from([subscriber])
    );
    assert!(
        series_watchers(&pool, &dropped).await.is_empty(),
        "a series missing from the newer revision is unsubscribed"
    );

    // A creator-only revision is a list with no `a` tags: it clears them.
    redis_store::replace_notify_subscriptions(&pool, &subscriber, &[], 3000, &test_event_id(3000))
        .await
        .expect("clear");
    assert!(series_watchers(&pool, &kept).await.is_empty());

    let mut conn = pool.get().await.expect("redis connection");
    let forward_exists: bool = redis::cmd("EXISTS")
        .arg(format!("notify_series_subs:{}", subscriber.to_hex()))
        .query_async(&mut *conn)
        .await
        .expect("exists");
    assert!(
        !forward_exists,
        "the forward set empties with the reverse one"
    );

    cleanup(&pool, &all_keys).await;
}

#[tokio::test]
async fn test_an_older_revision_does_not_resurrect_a_series() {
    let Some(pool) = create_test_pool().await else {
        return;
    };

    let subscriber = Keys::generate().public_key();
    let series = series_of(&Keys::generate().public_key(), "unsubscribed");
    let mut keys = keys_for(&subscriber, &[]);
    keys.extend(series_keys_for(&subscriber, std::slice::from_ref(&series)));
    cleanup(&pool, &keys).await;

    redis_store::replace_notify_list(&pool, &subscriber, &[], &[], 2000, &test_event_id(2000))
        .await
        .expect("newer, empty list");

    let applied = redis_store::replace_notify_list(
        &pool,
        &subscriber,
        &[],
        std::slice::from_ref(&series),
        1000,
        &test_event_id(1000),
    )
    .await
    .expect("stale replace");
    assert!(!applied, "an older created_at must be rejected");
    assert!(series_watchers(&pool, &series).await.is_empty());

    // A tie resolves by the lower id for series as it does for creators.
    let applied = redis_store::replace_notify_list(
        &pool,
        &subscriber,
        &[],
        std::slice::from_ref(&series),
        2000,
        &test_event_id(2001),
    )
    .await
    .expect("tie with a higher id");
    assert!(!applied, "a tie with a higher id loses");
    assert!(series_watchers(&pool, &series).await.is_empty());

    cleanup(&pool, &keys).await;
}

#[tokio::test]
async fn test_a_list_published_before_series_support_is_indexed_on_replay() {
    // The app has been writing `a` tags since before this service read them. A
    // build that ignored them stamped the list as applied; the startup replay of
    // the same event must still index its series.
    let Some(pool) = create_test_pool().await else {
        return;
    };

    let subscriber = Keys::generate().public_key();
    let creator = Keys::generate().public_key();
    let series = series_of(&creator, "early");
    let mut keys = keys_for(&subscriber, &[creator]);
    keys.extend(series_keys_for(&subscriber, std::slice::from_ref(&series)));
    cleanup(&pool, &keys).await;

    redis_store::replace_notify_subscriptions(
        &pool,
        &subscriber,
        &[creator],
        1000,
        &test_event_id(1000),
    )
    .await
    .expect("applied by an earlier build");

    let applied = redis_store::replace_notify_list(
        &pool,
        &subscriber,
        &[creator],
        std::slice::from_ref(&series),
        1000,
        &test_event_id(1000),
    )
    .await
    .expect("exact replay");
    assert!(applied);
    assert_eq!(
        series_watchers(&pool, &series).await,
        HashSet::from([subscriber])
    );

    cleanup(&pool, &keys).await;
}

#[tokio::test]
async fn test_series_watcher_pages_walk_to_full_coverage() {
    let Some(pool) = create_test_pool().await else {
        return;
    };

    // Above `set-max-listpack-entries` so SSCAN actually pages.
    let subscribers: Vec<PublicKey> = (0..150).map(|_| Keys::generate().public_key()).collect();
    let series = series_of(&Keys::generate().public_key(), "popular");

    for (idx, subscriber) in subscribers.iter().enumerate() {
        redis_store::replace_notify_list(
            &pool,
            subscriber,
            &[],
            std::slice::from_ref(&series),
            1000 + idx as u64,
            &test_event_id(1000 + idx as u64),
        )
        .await
        .expect("replace");
    }

    let first = redis_store::get_series_watchers_page(&pool, &series, 0, 10)
        .await
        .expect("first page");
    assert_ne!(first.next_cursor, 0, "the set must be large enough to page");
    let expected: HashSet<PublicKey> = subscribers.iter().copied().collect();
    assert_eq!(series_watchers(&pool, &series).await, expected);

    for subscriber in &subscribers {
        let mut keys = keys_for(subscriber, &[]);
        keys.extend(series_keys_for(subscriber, std::slice::from_ref(&series)));
        cleanup(&pool, &keys).await;
    }
}

// =============================================================================
// Deletion-record guards (the account purge's replay protection)
// =============================================================================

/// The account-deletion record key, computed inline rather than through
/// `redis_store::account_purge_tombstone_key` so the key's shape is asserted
/// independently of the builder. The format is `blake3(pubkey-hex)` hashed,
/// the same convention the device ordering fences use.
fn deletion_record_key(pubkey: &PublicKey) -> String {
    format!(
        "account_purge:tombstone:{}",
        blake3::hash(pubkey.to_hex().as_bytes()).to_hex()
    )
}

/// Seed the durable account-deletion record the purge leaves behind,
/// stamped with the deletion instant.
async fn seed_tombstone(pool: &redis_store::RedisPool, pubkey: &PublicKey, deleted_at: u64) {
    let mut conn = pool.get().await.expect("redis connection");
    let _: String = redis::cmd("SET")
        .arg(deletion_record_key(pubkey))
        .arg(deleted_at)
        .query_async(&mut *conn)
        .await
        .expect("seed tombstone");
}

async fn tombstone_exists(pool: &redis_store::RedisPool, pubkey: &PublicKey) -> bool {
    key_exists(pool, &deletion_record_key(pubkey)).await
}

async fn key_exists(pool: &redis_store::RedisPool, key: &str) -> bool {
    let mut conn = pool.get().await.expect("redis connection");
    let exists: i64 = redis::cmd("EXISTS")
        .arg(key)
        .query_async(&mut *conn)
        .await
        .expect("key existence");
    exists == 1
}

/// A list published before the account's purge-completion time must never rebuild
/// the deleted account's bells, however often the relays replay it — the
/// startup replay refetches exactly this shape from relay history.
///
/// Regression test for the startup-replay-undoes-the-purge bug: the notify
/// list apply consults the deletion tombstone and drops the pre-deletion
/// list whole.
#[tokio::test]
async fn a_replayed_pre_deletion_list_cannot_rebuild_a_deleted_accounts_bells() {
    let Some(pool) = create_test_pool().await else {
        return;
    };

    let subscriber = Keys::generate().public_key();
    let creator = Keys::generate().public_key();
    cleanup(&pool, &keys_for(&subscriber, &[creator])).await;

    // The purge for this account completed; its tombstone says the account
    // was deleted at 1000.
    seed_tombstone(&pool, &subscriber, 1000).await;

    let applied = redis_store::replace_notify_subscriptions(
        &pool,
        &subscriber,
        &[creator],
        900,
        &test_event_id(1),
    )
    .await
    .expect("replace should succeed");
    assert!(
        !applied,
        "a list published before the purge-completion time must be dropped"
    );

    assert!(
        !key_exists(&pool, &format!("notify_subs:{}", subscriber.to_hex())).await,
        "the deleted account's bell list must not be rebuilt"
    );
    assert!(
        redis_store::get_notify_watchers(&pool, &creator)
            .await
            .expect("watchers lookup")
            .is_empty(),
        "the deleted account must not re-enter any creator's watchers set"
    );
    assert!(
        tombstone_exists(&pool, &subscriber).await,
        "an ignored replay leaves the deletion record in place"
    );

    cleanup(&pool, &keys_for(&subscriber, &[creator])).await;
    let mut conn = pool.get().await.expect("redis connection");
    let _: redis::RedisResult<i64> = redis::cmd("DEL")
        .arg(deletion_record_key(&subscriber))
        .query_async(&mut *conn)
        .await;
}

/// A list published after the recorded deletion can only be signed by a live
/// signer: it applies, and the account's bells work again — the same-key
/// re-registration healing path. The deletion record deliberately stays, so
/// the account's replayed pre-deletion lists keep being dropped and a stale
/// distinct vanish stays subsumed instead of purging the re-created state.
#[tokio::test]
async fn a_post_deletion_list_restores_the_account_without_its_history() {
    let Some(pool) = create_test_pool().await else {
        return;
    };

    let subscriber = Keys::generate().public_key();
    let creator = Keys::generate().public_key();
    cleanup(&pool, &keys_for(&subscriber, &[creator])).await;

    seed_tombstone(&pool, &subscriber, 1000).await;

    let applied = redis_store::replace_notify_subscriptions(
        &pool,
        &subscriber,
        &[creator],
        1100,
        &test_event_id(1),
    )
    .await
    .expect("replace should succeed");
    assert!(applied, "a post-deletion list must apply");

    assert_eq!(
        redis_store::get_notify_watchers(&pool, &creator)
            .await
            .expect("watchers lookup"),
        vec![subscriber],
        "the restored account's bells must reach the reverse index"
    );
    assert!(
        tombstone_exists(&pool, &subscriber).await,
        "the deletion record stays after a restore, guarding the account's replayed history"
    );

    // A replayed pre-deletion list still lands after the restore: it must
    // stay dropped, or relay history would rebuild whatever it named.
    let replayed =
        redis_store::replace_notify_subscriptions(&pool, &subscriber, &[], 900, &test_event_id(2))
            .await
            .expect("replace should succeed");
    assert!(
        !replayed,
        "a pre-deletion list stays dropped even after the account is restored"
    );
    assert_eq!(
        redis_store::get_notify_watchers(&pool, &creator)
            .await
            .expect("watchers lookup"),
        vec![subscriber],
        "a dropped replay must not undo the restored bells"
    );

    cleanup(&pool, &keys_for(&subscriber, &[creator])).await;
}

/// No list may recreate the watchers set of a deleted account *by replay*:
/// while the creator's deletion record predates the list, the creator
/// filter keeps the deleted pubkey out of the reverse index and out of the
/// forward set, so a replayed list cannot rebuild what the purge removed.
/// A list published *after* the creator's recorded deletion can only come
/// from a live lister, so it applies — a restored creator can be belled by
/// anyone again, the same way it can restore its own bells.
#[tokio::test]
async fn a_list_cannot_recreate_a_deleted_creators_watcher_set() {
    let Some(pool) = create_test_pool().await else {
        return;
    };

    let subscriber = Keys::generate().public_key();
    let deleted_creator = Keys::generate().public_key();
    let live_creator = Keys::generate().public_key();
    cleanup(
        &pool,
        &keys_for(&subscriber, &[deleted_creator, live_creator]),
    )
    .await;

    seed_tombstone(&pool, &deleted_creator, 1000).await;

    // A stale reverse-index membership that predates the record — the
    // cross-replica purge/apply race, or a Redis partial loss. The apply must
    // clear it, not merely decline to re-add it.
    let mut conn = pool.get().await.expect("redis connection");
    let _: () = redis::cmd("SADD")
        .arg(format!("notify_watchers:{}", deleted_creator.to_hex()))
        .arg(subscriber.to_hex())
        .query_async(&mut *conn)
        .await
        .expect("seed stale reverse membership");
    drop(conn);

    // A list published before the creator's recorded deletion: this is the
    // replayed history the filter exists for.
    let applied = redis_store::replace_notify_subscriptions(
        &pool,
        &subscriber,
        &[deleted_creator, live_creator],
        900,
        &test_event_id(1),
    )
    .await
    .expect("replace should succeed");
    assert!(applied, "the list itself still applies");

    assert!(
        !key_exists(
            &pool,
            &format!("notify_watchers:{}", deleted_creator.to_hex())
        )
        .await,
        "no replay may keep a deleted account's watcher set, stale membership included"
    );
    assert_eq!(
        redis_store::get_notify_watchers(&pool, &live_creator)
            .await
            .expect("watchers lookup"),
        vec![subscriber],
        "live creators on the same list are unaffected"
    );
    let mut conn = pool.get().await.expect("redis connection");
    let names_deleted_creator: i64 = redis::cmd("SISMEMBER")
        .arg(format!("notify_subs:{}", subscriber.to_hex()))
        .arg(deleted_creator.to_hex())
        .query_async(&mut *conn)
        .await
        .expect("forward membership");
    drop(conn);
    assert_eq!(
        names_deleted_creator, 0,
        "a list predating the creator's deletion drops it from the forward set"
    );

    // The same lister, a real signer, publishes again after the creator's
    // recorded deletion: it names the creator it wants bells from, and the
    // creator filter must not strand the deleted creator's bells forever.
    let applied = redis_store::replace_notify_subscriptions(
        &pool,
        &subscriber,
        &[deleted_creator, live_creator],
        1500,
        &test_event_id(2),
    )
    .await
    .expect("replace should succeed");
    assert!(applied, "the post-deletion list applies");
    assert_eq!(
        redis_store::get_notify_watchers(&pool, &deleted_creator)
            .await
            .expect("watchers lookup"),
        vec![subscriber],
        "a list published after the creator's recorded deletion re-adds the creator"
    );
    let mut conn = pool.get().await.expect("redis connection");
    let names_deleted_creator: i64 = redis::cmd("SISMEMBER")
        .arg(format!("notify_subs:{}", subscriber.to_hex()))
        .arg(deleted_creator.to_hex())
        .query_async(&mut *conn)
        .await
        .expect("forward membership");
    drop(conn);
    assert_eq!(
        names_deleted_creator, 1,
        "a list published after the creator's recorded deletion keeps the creator belled"
    );

    cleanup(
        &pool,
        &keys_for(&subscriber, &[deleted_creator, live_creator]),
    )
    .await;
    let mut conn = pool.get().await.expect("redis connection");
    let _: redis::RedisResult<i64> = redis::cmd("DEL")
        .arg(deletion_record_key(&deleted_creator))
        .query_async(&mut *conn)
        .await;
}
