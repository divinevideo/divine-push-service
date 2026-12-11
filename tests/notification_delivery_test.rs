use divine_push_service::{
    notification_delivery::{in_quiet_hours, reserve_budget, DeliverySettings},
    preferences::{self, DeliveryMode, UserPreferences},
    redis_store,
};

async fn choose(
    pool: &redis_store::RedisPool,
    recipient: &nostr_sdk::PublicKey,
    mode: DeliveryMode,
) {
    preferences::set_user_preferences(
        pool,
        &recipient.to_hex(),
        &UserPreferences {
            delivery_mode: mode,
            ..Default::default()
        },
    )
    .await
    .unwrap();
}
use nostr_sdk::Keys;

#[test]
fn quiet_hours_follow_device_offset_and_midnight_boundaries() {
    let settings = DeliverySettings::default();
    // 21:00 UTC, 20:59 UTC, 07:00 UTC, 06:59 UTC.
    assert!(in_quiet_hours(0, 75_600, &settings));
    assert!(!in_quiet_hours(0, 75_599, &settings));
    assert!(!in_quiet_hours(0, 25_200, &settings));
    assert!(in_quiet_hours(0, 25_199, &settings));
    assert!(in_quiet_hours(330, 55_800, &settings));
    assert!(!in_quiet_hours(-480, 55_800, &settings));
}

#[tokio::test]
async fn recipient_budget_is_atomic_shared_and_retry_idempotent() {
    let url = std::env::var("REDIS_URL").unwrap_or_else(|_| "redis://localhost:6379".into());
    let pool = redis_store::create_pool(&url, 5)
        .await
        .expect("test Redis is required");
    let recipient = Keys::generate().public_key();
    let settings = DeliverySettings {
        hourly_cap: 2,
        daily_cap: 3,
        min_interval_secs: 0,
        absence_cap: 100,
        ..Default::default()
    };
    let (a, b, c) = tokio::join!(
        reserve_budget(&pool, &recipient, "social:a", &settings),
        reserve_budget(&pool, &recipient, "summary:b", &settings),
        reserve_budget(&pool, &recipient, "campaign:c", &settings),
    );
    assert_eq!(
        [a.unwrap(), b.unwrap(), c.unwrap()]
            .iter()
            .filter(|allowed| **allowed)
            .count(),
        2
    );
    let mut conn = pool.get().await.unwrap();
    let key = format!("delivery_budget:{}", recipient.to_hex());
    let ids: Vec<String> = redis::cmd("ZRANGE")
        .arg(&key)
        .arg(0)
        .arg(-1)
        .query_async(&mut *conn)
        .await
        .unwrap();
    assert!(reserve_budget(&pool, &recipient, &ids[0], &settings)
        .await
        .unwrap());
    // Age both reservations outside the hour, but inside the day.
    let now: (u64, u64) = redis::cmd("TIME").query_async(&mut *conn).await.unwrap();
    for id in ids {
        redis::cmd("ZADD")
            .arg(&key)
            .arg(now.0 - 3601)
            .arg(id)
            .query_async::<()>(&mut *conn)
            .await
            .unwrap();
    }
    assert!(reserve_budget(&pool, &recipient, "new-hour", &settings)
        .await
        .unwrap());
    assert!(
        !reserve_budget(&pool, &recipient, "daily-overflow", &settings)
            .await
            .unwrap()
    );
    redis::cmd("DEL")
        .arg(key)
        .query_async::<()>(&mut *conn)
        .await
        .unwrap();
}

#[test]
fn named_timezone_follows_dst_without_a_new_registration() {
    use divine_push_service::redis_store::timezone_offset_at;
    let instant = |text: &str| {
        chrono::DateTime::parse_from_rfc3339(text)
            .unwrap()
            .timestamp()
    };
    assert_eq!(
        timezone_offset_at("America/New_York", instant("2026-03-08T06:59:59Z")),
        Some(-300)
    );
    assert_eq!(
        timezone_offset_at("America/New_York", instant("2026-03-08T07:00:00Z")),
        Some(-240)
    );
    assert_eq!(
        timezone_offset_at("America/New_York", instant("2026-11-01T05:59:59Z")),
        Some(-240)
    );
    assert_eq!(
        timezone_offset_at("America/New_York", instant("2026-11-01T06:00:00Z")),
        Some(-300)
    );
    assert_eq!(timezone_offset_at("not-a-zone", 0), None);
}

#[tokio::test]
async fn quiet_and_unknown_devices_do_not_silence_an_awake_device() {
    use divine_push_service::notification_delivery::social_tokens;
    let url = std::env::var("REDIS_URL").unwrap_or_else(|_| "redis://localhost:6379".into());
    let pool = redis_store::create_pool(&url, 5).await.unwrap();
    let recipient = Keys::generate().public_key();
    let hour = (chrono::Utc::now().timestamp().rem_euclid(86400) / 3600) as i32;
    let offset = |target: i32| ((target - hour + 12).rem_euclid(24) - 12) * 60;
    redis_store::add_or_update_token_with_timezone(
        &pool,
        &recipient,
        "synthetic-quiet-device",
        Some(offset(23)),
    )
    .await
    .unwrap();
    redis_store::add_or_update_token_with_timezone(
        &pool,
        &recipient,
        "synthetic-awake-device",
        Some(offset(12)),
    )
    .await
    .unwrap();
    redis_store::add_or_update_token(&pool, &recipient, "synthetic-legacy-device")
        .await
        .unwrap();
    choose(&pool, &recipient, DeliveryMode::Summarized).await;
    let mut tokens = social_tokens(&pool, &recipient, &DeliverySettings::default())
        .await
        .unwrap();
    tokens.sort();
    assert_eq!(tokens, ["synthetic-awake-device"]);

    // Instant delivery reaches every registered device, at any local hour and
    // with or without timezone data.
    choose(&pool, &recipient, DeliveryMode::Instant).await;
    let mut tokens = social_tokens(&pool, &recipient, &DeliverySettings::default())
        .await
        .unwrap();
    tokens.sort();
    assert_eq!(
        tokens,
        [
            "synthetic-awake-device",
            "synthetic-legacy-device",
            "synthetic-quiet-device"
        ]
    );
    preferences::delete_user_preferences(&pool, &recipient.to_hex())
        .await
        .unwrap();
    for token in [
        "synthetic-quiet-device",
        "synthetic-awake-device",
        "synthetic-legacy-device",
    ] {
        redis_store::remove_token(&pool, &recipient, token)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn named_registration_overrides_offset_and_is_removed_with_token() {
    use divine_push_service::redis_store::{
        add_or_update_token_with_timezone_name, get_tokens_with_timezone_offsets,
        timezone_offset_at,
    };
    let url = std::env::var("REDIS_URL").unwrap_or_else(|_| "redis://localhost:6379".into());
    let pool = redis_store::create_pool(&url, 5).await.unwrap();
    let recipient = Keys::generate().public_key();
    let token = format!("synthetic-zone-{}", recipient.to_hex());
    add_or_update_token_with_timezone_name(
        &pool,
        &recipient,
        &token,
        Some(0),
        Some("Pacific/Auckland"),
    )
    .await
    .unwrap();
    let devices = get_tokens_with_timezone_offsets(&pool, &recipient)
        .await
        .unwrap();
    assert_eq!(
        devices[0].1,
        timezone_offset_at("Pacific/Auckland", chrono::Utc::now().timestamp())
    );
    add_or_update_token_with_timezone_name(
        &pool,
        &recipient,
        &token,
        Some(120),
        Some("invalid-zone"),
    )
    .await
    .unwrap();
    assert_eq!(
        get_tokens_with_timezone_offsets(&pool, &recipient)
            .await
            .unwrap()[0]
            .1,
        Some(120)
    );
    redis_store::remove_token(&pool, &recipient, &token)
        .await
        .unwrap();
    let mut conn = pool.get().await.unwrap();
    let name: Option<String> = redis::cmd("HGET")
        .arg("token_timezone_names")
        .arg(token)
        .query_async(&mut *conn)
        .await
        .unwrap();
    assert!(name.is_none());
}

#[tokio::test]
async fn instant_recipients_skip_the_gap_and_allowance_but_keep_the_hourly_cap() {
    use divine_push_service::notification_delivery::{reserve_budget_for_class, DeliveryClass};
    let url = std::env::var("REDIS_URL").unwrap_or_else(|_| "redis://localhost:6379".into());
    let pool = redis_store::create_pool(&url, 5).await.unwrap();
    let settings = DeliverySettings::default();

    // No stored preferences reads as Instant: back-to-back pushes go out
    // without waiting for a six-hour gap or a two-push allowance.
    let instant = Keys::generate().public_key();
    for i in 0..settings.hourly_cap {
        assert!(
            reserve_budget(&pool, &instant, &format!("instant:{i}"), &settings)
                .await
                .unwrap(),
            "instant push {i} must go out at once"
        );
    }
    assert!(
        !reserve_budget(&pool, &instant, "instant:over-cap", &settings)
            .await
            .unwrap(),
        "the hourly cap still bounds instant pushes"
    );

    // Summarized keeps the six-hour gap.
    let summarized = Keys::generate().public_key();
    choose(&pool, &summarized, DeliveryMode::Summarized).await;
    assert!(
        reserve_budget(&pool, &summarized, "summarized:0", &settings)
            .await
            .unwrap()
    );
    assert!(
        !reserve_budget(&pool, &summarized, "summarized:1", &settings)
            .await
            .unwrap()
    );

    // Campaigns keep the gap even for an Instant recipient.
    let campaign_target = Keys::generate().public_key();
    for (i, expected) in [(0, true), (1, false)] {
        let decision = reserve_budget_for_class(
            &pool,
            &campaign_target,
            &format!("campaign:{i}"),
            &settings,
            None,
            DeliveryClass::Campaign,
        )
        .await
        .unwrap();
        assert_eq!(
            decision == divine_push_service::notification_delivery::BudgetDecision::Allowed,
            expected,
            "campaign {i}"
        );
    }

    let mut conn = pool.get().await.unwrap();
    for owner in [instant, summarized, campaign_target] {
        redis::cmd("DEL")
            .arg(format!("delivery_budget:{}", owner.to_hex()))
            .arg(format!("delivery_generations:{}", owner.to_hex()))
            .arg(format!("user_preferences:{}", owner.to_hex()))
            .query_async::<()>(&mut *conn)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn checking_the_budget_gives_the_answer_without_taking_a_slot() {
    use divine_push_service::notification_delivery::{
        check_budget_for_class, reserve_budget_for_class, BudgetDecision, DeliveryClass,
    };
    let url = std::env::var("REDIS_URL").unwrap_or_else(|_| "redis://localhost:6379".into());
    let pool = redis_store::create_pool(&url, 5).await.unwrap();
    let recipient = Keys::generate().public_key();
    let settings = DeliverySettings {
        hourly_cap: 1,
        ..Default::default()
    };
    let class = DeliveryClass::Nonurgent;
    let check =
        |identity| check_budget_for_class(&pool, &recipient, identity, &settings, None, class);
    let key = format!("delivery_budget:{}", recipient.to_hex());
    let mut conn = pool.get().await.unwrap();

    assert_eq!(check("first").await.unwrap(), BudgetDecision::Allowed);
    let taken: u64 = redis::cmd("ZCARD")
        .arg(&key)
        .query_async(&mut *conn)
        .await
        .unwrap();
    assert_eq!(taken, 0, "a check reserves nothing");

    reserve_budget_for_class(&pool, &recipient, "first", &settings, None, class)
        .await
        .unwrap();
    assert_eq!(check("second").await.unwrap(), BudgetDecision::Capped);

    // A retry may use its own slot again, and only asking must not renew it.
    let (now, _): (i64, i64) = redis::cmd("TIME").query_async(&mut *conn).await.unwrap();
    redis::cmd("ZADD")
        .arg(&key)
        .arg(now - 600)
        .arg("first")
        .query_async::<()>(&mut *conn)
        .await
        .unwrap();
    assert_eq!(check("first").await.unwrap(), BudgetDecision::Allowed);
    let reserved_at: i64 = redis::cmd("ZSCORE")
        .arg(&key)
        .arg("first")
        .query_async(&mut *conn)
        .await
        .unwrap();
    assert_eq!(reserved_at, now - 600);

    redis::cmd("DEL")
        .arg(&key)
        .arg(format!("delivery_generations:{}", recipient.to_hex()))
        .query_async::<()>(&mut *conn)
        .await
        .unwrap();
}

#[tokio::test]
async fn checking_the_budget_spends_no_absence_allowance() {
    use divine_push_service::notification_delivery::{
        check_budget_for_class, reserve_budget_for_class, BudgetDecision, DeliveryClass,
    };
    let url = std::env::var("REDIS_URL").unwrap_or_else(|_| "redis://localhost:6379".into());
    let pool = redis_store::create_pool(&url, 5).await.unwrap();
    let recipient = Keys::generate().public_key();
    let settings = DeliverySettings::default();
    let class = DeliveryClass::Nonurgent;
    // Summarized applies the allowance; a reported visit makes it count.
    preferences::set_user_preferences(
        &pool,
        &recipient.to_hex(),
        &UserPreferences {
            delivery_mode: DeliveryMode::Summarized,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let state = format!("notification_activity:{}", recipient.to_hex());
    let mut conn = pool.get().await.unwrap();
    redis::cmd("HSET")
        .arg(&state)
        .arg("activity_reported")
        .arg(1)
        .arg("absence_used")
        .arg(0)
        .query_async::<()>(&mut *conn)
        .await
        .unwrap();
    let used = || async {
        let mut conn = pool.get().await.unwrap();
        redis::cmd("HGET")
            .arg(&state)
            .arg("absence_used")
            .query_async::<u64>(&mut *conn)
            .await
            .unwrap()
    };

    assert_eq!(
        check_budget_for_class(&pool, &recipient, "first", &settings, None, class)
            .await
            .unwrap(),
        BudgetDecision::Allowed
    );
    assert_eq!(used().await, 0, "a check spends no allowance");
    reserve_budget_for_class(&pool, &recipient, "first", &settings, None, class)
        .await
        .unwrap();
    assert_eq!(used().await, 1);

    redis::cmd("DEL")
        .arg(&state)
        .arg(format!("delivery_budget:{}", recipient.to_hex()))
        .arg(format!("delivery_generations:{}", recipient.to_hex()))
        .arg(preferences::build_preferences_key(&recipient.to_hex()))
        .query_async::<()>(&mut *conn)
        .await
        .unwrap();
}
