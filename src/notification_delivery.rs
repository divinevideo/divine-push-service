//! Shared delivery limits for social pushes, summaries, and campaigns.
//!
//! Suppression affects pushes only; it does not create durable inbox entries.
//! Each person's delivery mode (kind 3083 `deliveryMode`) decides how much of
//! this applies. Instant, the default, skips quiet hours, the timezone
//! requirement, the minimum gap and the absence allowance; Summarized applies
//! all of them. Both keep foreground suppression and the hourly and daily caps.
//! Campaigns always follow the Summarized rules.
//! Opening the application resets the absence allowance without erasing
//! cooldown or send identities.

use crate::{
    error::{Result, ServiceError},
    models::FcmPayload,
    redis_store::{self, RedisPool},
};
use nostr_sdk::PublicKey;
use serde::Deserialize;

/// Recipient-local quiet hours and recipient-wide rolling send budgets.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct DeliverySettings {
    pub quiet_start_hour: u32,
    pub quiet_end_hour: u32,
    pub hourly_cap: u64,
    pub daily_cap: u64,
    pub max_event_age_secs: u64,
    pub min_interval_secs: u64,
    pub absence_cap: u64,
    /// Foreground presence lease duration in seconds.
    ///
    /// Coupled to the mobile client's foreground heartbeat interval
    /// (`heartbeatInterval = 90s` in `divine-mobile`, with retry backoff
    /// `5s / 15s / 30s / 60s` and up to 15s silent Keycast signing). Keep at
    /// least `105-120s` while 90s-heartbeat clients are deployed so active
    /// sessions do not lose foreground suppression between normal heartbeats.
    /// Lower below 120s only after clients ship a shorter heartbeat interval.
    pub presence_ttl_secs: u64,
}

impl Default for DeliverySettings {
    fn default() -> Self {
        Self {
            quiet_start_hour: 21,
            quiet_end_hour: 7,
            hourly_cap: 5,
            daily_cap: 20,
            max_event_age_secs: 3600,
            min_interval_secs: 21600,
            absence_cap: 2,
            presence_ttl_secs: crate::activity::PRESENCE_TTL_SECS,
        }
    }
}

/// Whether the current device-local hour falls within quiet hours.
pub fn in_quiet_hours(offset_minutes: i32, now: i64, settings: &DeliverySettings) -> bool {
    let hour = ((now + i64::from(offset_minutes) * 60).rem_euclid(86_400) / 3600) as u32;
    if settings.quiet_start_hour > settings.quiet_end_hour {
        hour >= settings.quiet_start_hour || hour < settings.quiet_end_hour
    } else {
        hour >= settings.quiet_start_hour && hour < settings.quiet_end_hour
    }
}

/// The devices a social, summary or direct-message push goes to now.
///
/// For a recipient in Instant mode that is every registered device. In
/// Summarized mode an unknown timezone suppresses the push, and quiet work is
/// suppressed rather than replayed as a morning burst.
pub async fn social_tokens(
    pool: &RedisPool,
    recipient: &PublicKey,
    settings: &DeliverySettings,
) -> Result<Vec<String>> {
    if crate::preferences::get_delivery_mode(pool, &recipient.to_hex()).await?
        == crate::preferences::DeliveryMode::Instant
    {
        return redis_store::get_tokens_for_pubkey(pool, recipient).await;
    }
    let now = chrono::Utc::now().timestamp();
    let devices = redis_store::get_tokens_with_timezone_offsets(pool, recipient).await?;
    let mut tokens = Vec::new();
    for (token, offset) in devices {
        if offset.is_none() {
            outcome("timezone_unknown");
        } else if offset.is_some_and(|offset| in_quiet_hours(offset, now, settings)) {
            outcome("quiet_hours");
        } else {
            tokens.push(token);
        }
    }
    Ok(tokens)
}

/// Atomically reserve one recipient-wide delivery slot across replicas and all
/// notification categories (Live Activity updates are deliberately outside it;
/// see `src/live_activity/`). Retries with the same identity consume no
/// additional slot. Failed or ambiguous provider attempts conservatively retain
/// their reservation.
pub async fn reserve_budget(
    pool: &RedisPool,
    recipient: &PublicKey,
    identity: &str,
    settings: &DeliverySettings,
) -> Result<bool> {
    Ok(
        reserve_budget_for_generation(pool, recipient, identity, settings, None).await?
            == BudgetDecision::Allowed,
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BudgetDecision {
    Allowed,
    Active,
    StaleVisit,
    AllowanceExhausted,
    Cooldown { retry_after_secs: u64 },
    Capped,
}

impl BudgetDecision {
    /// Policy outcome label for a refusal. Each cause keeps its own label so an
    /// exhausted absence allowance is not reported as an hourly/daily cap.
    pub fn refusal_outcome(self) -> Option<&'static str> {
        match self {
            Self::Allowed => None,
            Self::Active => Some("active"),
            Self::StaleVisit => Some("stale_visit"),
            Self::AllowanceExhausted => Some("allowance_exhausted"),
            Self::Cooldown { .. } => Some("cooldown"),
            Self::Capped => Some("frequency_capped"),
        }
    }
}

/// Direct messages always bypass the nonurgent allowance and cooldown;
/// nonurgent pushes bypass them for a recipient in Instant mode.
///
/// Each class counts the hourly and daily caps against its own reservations
/// only. Instant delivery lets social pushes reach those caps within an hour,
/// so a moderation notice sharing them could be refused and never sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryClass {
    /// Social pushes and like/repost summaries. Subject to the allowance and
    /// cooldown only for a recipient who chose Summarized delivery.
    Nonurgent,
    /// Campaigns. Share the nonurgent budget and are always subject to its
    /// allowance and cooldown, whatever the recipient's delivery mode.
    Campaign,
    /// Moderation notices and report outcomes. Has its own hourly and daily
    /// guardrails: the same caps as nonurgent pushes, counted separately, so
    /// social pushes can neither use them up nor be limited by them.
    DirectMessage,
    /// A contact's `direct_message`, authorized by the recipient's push
    /// ticket. Has its own hourly guardrail and per-ticket decision window,
    /// reserved through [`reserve_contact_message`].
    ContactMessage,
}

/// Per-class key prefixes: `(budget, generations)`. Campaigns share the
/// nonurgent pair, so they spend and are bounded by the same reservations.
impl DeliveryClass {
    /// Budget keys for the classes reserved through
    /// [`reserve_budget_for_class`].
    fn budget_prefixes(self) -> Option<(&'static str, &'static str)> {
        match self {
            Self::Nonurgent | Self::Campaign => Some((BUDGET_PREFIX, GENERATIONS_PREFIX)),
            Self::DirectMessage => Some((DM_BUDGET_PREFIX, DM_GENERATIONS_PREFIX)),
            Self::ContactMessage => None,
        }
    }

    /// How the reservation scripts treat the allowance and cooldown:
    /// `0` reads the recipient's delivery mode, `1` always bypasses them
    /// (direct messages), `2` always applies them (campaigns).
    fn policy_code(self) -> u8 {
        match self {
            Self::DirectMessage => 1,
            Self::Campaign => 2,
            Self::Nonurgent | Self::ContactMessage => 0,
        }
    }
}

/// Lua that sets `bypass` for the reservation scripts: whether this push skips
/// the nonurgent allowance and cooldown. `policy` is
/// [`DeliveryClass::policy_code`] and `prefs_key` the recipient's stored
/// preferences, whose `deliveryMode` is Instant unless it is `summarized`.
const BYPASS_LUA: &str = r#"
        local bypass = policy == '1'
        if policy == '0' then
          bypass = true
          local raw = redis.call('GET', prefs_key)
          if raw then
            local ok, prefs = pcall(cjson.decode, raw)
            if ok and type(prefs) == 'table' and prefs['deliveryMode'] == 'summarized' then
              bypass = false
            end
          end
        end
"#;

const BUDGET_PREFIX: &str = "delivery_budget";
const GENERATIONS_PREFIX: &str = "delivery_generations";
const DM_BUDGET_PREFIX: &str = "delivery_dm_budget";
const DM_GENERATIONS_PREFIX: &str = "delivery_dm_generations";

fn class_budget_prefixes(class: DeliveryClass) -> Result<(&'static str, &'static str)> {
    class.budget_prefixes().ok_or_else(|| {
        ServiceError::Internal("contact messages reserve through reserve_contact_message".into())
    })
}

pub(crate) const CONTACT_BUDGET_PREFIX: &str = "delivery_contact_budget";
/// Also read by the account-purge gate's family probe, so an account whose
/// only direct state is contact-delivery generations bills the
/// real-deletion budget rather than the sweep budget.
pub(crate) const CONTACT_GENERATIONS_PREFIX: &str = "delivery_contact_generations";
const CONTACT_WINDOW_PREFIX: &str = "delivery_contact_window";

/// Bounds for contact direct messages.
#[derive(Debug, Clone, Copy)]
pub struct ContactLimits {
    pub hourly_cap: u64,
    pub window_secs: u64,
}

/// The result of reserving one contact direct-message push.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContactDecision {
    Allowed,
    /// Another wrap owns this ticket's decision window.
    Coalesced,
    Active,
    StaleVisit,
    Capped,
    /// The account's retained-revocation limit stops contact DM alerts.
    Disabled,
}

impl ContactDecision {
    /// Policy outcome label for a refusal, matching `push_delivery_policy_total`.
    pub fn refusal_outcome(self) -> Option<&'static str> {
        match self {
            Self::Allowed => None,
            Self::Coalesced => Some("dm_coalesced"),
            Self::Active => Some("active"),
            Self::StaleVisit => Some("stale_visit"),
            Self::Capped => Some("dm_contact_capped"),
            Self::Disabled => Some("dm_ticket_rejected"),
        }
    }
}

/// Reserve one contact push for `identity` under the ticket pseudonym
/// `window`.
///
/// The first wrap for a recipient and ticket charges the recipient's contact
/// budget and owns the ticket's decision window. A different wrap inside that
/// window is coalesced. The owning wrap's retry resumes its decision: it is not
/// charged again, and it re-opens its window, or restarts it if it is still
/// open, so the window runs from the retry's push. A retry of a reservation
/// older than an hour must still fit the hourly cap, and every retry counts in
/// the hour it is sent.
/// Presence and visit fencing match the other classes.
pub async fn reserve_contact_message(
    pool: &RedisPool,
    recipient: &PublicKey,
    identity: &str,
    window: &str,
    generation: Option<u64>,
    limits: ContactLimits,
) -> Result<ContactDecision> {
    static RESERVE: std::sync::LazyLock<redis::Script> = std::sync::LazyLock::new(|| {
        redis::Script::new(
            r#"
            if redis.call('EXISTS', KEYS[6]) == 1 then return 5 end
            if redis.call('SCARD', KEYS[7]) >= tonumber(ARGV[5]) then
                redis.call('SET', KEYS[6], 1)
                return 5
            end
            local now = tonumber(redis.call('TIME')[1])
            local expired = redis.call('ZRANGEBYSCORE', KEYS[1], '-inf', now - 86400)
            for _, id in ipairs(expired) do redis.call('HDEL', KEYS[4], id) end
            redis.call('ZREMRANGEBYSCORE', KEYS[1], '-inf', now - 86400)
            redis.call('ZREMRANGEBYSCORE', KEYS[3], '-inf', now)
            local generation = tonumber(redis.call('HGET', KEYS[2], 'generation') or '0')
            if ARGV[3] ~= '' and tonumber(ARGV[3]) ~= generation then return 2 end
            if redis.call('ZCARD', KEYS[3]) > 0 then return 1 end
            local owner = redis.call('GET', KEYS[5])
            if owner and owner ~= ARGV[1] then return 3 end
            local hour_count = redis.call('ZCOUNT', KEYS[1], '(' .. (now - 3600), '+inf')
            local previous_score = redis.call('ZSCORE', KEYS[1], ARGV[1])
            if previous_score then
              local reserved = tonumber(redis.call('HGET', KEYS[4], ARGV[1]) or '0')
              if reserved ~= generation then return 2 end
              -- Reusing a current-hour reservation is free. Moving an older
              -- one into this hour must still fit the hourly cap, and the
              -- retry then counts in the hour it is sent.
              if tonumber(previous_score) <= now - 3600 and hour_count >= tonumber(ARGV[2]) then
                return 4
              end
              redis.call('ZADD', KEYS[1], now, ARGV[1])
              redis.call('EXPIRE', KEYS[1], 86400)
              redis.call('EXPIRE', KEYS[4], 86400)
              -- The retry re-opens its window, or restarts it if it is still
              -- open, so another wrap cannot push within the window of this
              -- push. The owner check above leaves the key absent or ours.
              redis.call('SET', KEYS[5], ARGV[1], 'EX', ARGV[4])
              return 0
            end
            if hour_count >= tonumber(ARGV[2]) then
              return 4
            end
            redis.call('ZADD', KEYS[1], now, ARGV[1])
            redis.call('EXPIRE', KEYS[1], 86400)
            redis.call('HSET', KEYS[4], ARGV[1], string.format('%.0f', generation))
            redis.call('EXPIRE', KEYS[4], 86400)
            redis.call('SET', KEYS[5], ARGV[1], 'EX', ARGV[4])
            return 0
        "#,
        )
    });
    let owner = recipient.to_hex();
    let mut conn = pool
        .get()
        .await
        .map_err(|error| ServiceError::Internal(error.to_string()))?;
    let code: u8 = RESERVE
        .key(format!("{CONTACT_BUDGET_PREFIX}:{owner}"))
        .key(format!("{}{owner}", crate::activity::STATE_PREFIX))
        .key(format!("{}{owner}", crate::activity::ACTIVE_PREFIX))
        .key(format!("{CONTACT_GENERATIONS_PREFIX}:{owner}"))
        .key(format!("{CONTACT_WINDOW_PREFIX}:{owner}:{window}"))
        .key(crate::preferences::build_dm_ticket_limit_reached_key(
            &owner,
        ))
        .key(crate::preferences::build_dm_ticket_revoked_hashes_key(
            &owner,
        ))
        .arg(identity)
        .arg(limits.hourly_cap)
        .arg(generation.map(|g| g.to_string()).unwrap_or_default())
        .arg(limits.window_secs)
        .arg(crate::dm_ticket::MAX_REVOKED_TICKET_HASHES)
        .invoke_async(&mut *conn)
        .await
        .map_err(ServiceError::Redis)?;
    let decision = match code {
        0 => ContactDecision::Allowed,
        1 => ContactDecision::Active,
        2 => ContactDecision::StaleVisit,
        3 => ContactDecision::Coalesced,
        4 => ContactDecision::Capped,
        _ => ContactDecision::Disabled,
    };
    if let Some(reason) = decision.refusal_outcome() {
        outcome(reason);
    }
    Ok(decision)
}

/// Recheck a contact reservation, and that `ticket_hash` is still registered
/// and not revoked, just before sending starts. The per-device
/// [`validate_contact_dispatch`] after OAuth is the final check. Never charges
/// the budget or opens a window.
pub async fn validate_contact_reservation(
    pool: &RedisPool,
    recipient: &PublicKey,
    identity: &str,
    window: &str,
    generation: Option<u64>,
    ticket_hash: &str,
) -> Result<bool> {
    validate_contact_check(
        pool,
        recipient,
        identity,
        window,
        generation,
        ticket_hash,
        None,
    )
    .await
}

/// Validate current per-device consent and ownership at the provider boundary.
pub async fn validate_contact_dispatch(
    pool: &RedisPool,
    recipient: &PublicKey,
    identity: &str,
    window: &str,
    generation: Option<u64>,
    ticket_hash: &str,
    device: &str,
) -> Result<bool> {
    validate_contact_check(
        pool,
        recipient,
        identity,
        window,
        generation,
        ticket_hash,
        Some(device),
    )
    .await
}

async fn validate_contact_check(
    pool: &RedisPool,
    recipient: &PublicKey,
    identity: &str,
    window: &str,
    generation: Option<u64>,
    ticket_hash: &str,
    device: Option<&str>,
) -> Result<bool> {
    static VALIDATE: std::sync::LazyLock<redis::Script> = std::sync::LazyLock::new(|| {
        redis::Script::new(
            r#"
            local prefs = false
            if redis.call('EXISTS', KEYS[8]) == 1 then return {0, false} end
            if redis.call('SCARD', KEYS[7]) >= tonumber(ARGV[4]) then
                redis.call('SET', KEYS[8], 1)
                return {0, false}
            end
            local now = tonumber(redis.call('TIME')[1])
            -- A revocation applied since the preflight ticket check stops
            -- the push.
            if redis.call('SISMEMBER', KEYS[6], ARGV[3]) == 0 then return {0, false} end
            if redis.call('SISMEMBER', KEYS[7], ARGV[3]) == 1 then return {0, false} end
            if ARGV[7] == '1' then
                if redis.call('HGET', KEYS[10], ARGV[5]) ~= ARGV[6] then return {0, false} end
                if redis.call('HGET', KEYS[11], ARGV[5]) ~= ARGV[6] then return {0, false} end
                prefs = redis.call('GET', KEYS[9]) or false
            end
            redis.call('ZREMRANGEBYSCORE', KEYS[3], '-inf', now)
            if redis.call('ZCARD', KEYS[3]) > 0 then return {0, false} end
            local generation = tonumber(redis.call('HGET', KEYS[2], 'generation') or '0')
            if ARGV[2] ~= '' and tonumber(ARGV[2]) ~= generation then return {0, false} end
            local owner = redis.call('GET', KEYS[5])
            if owner and owner ~= ARGV[1] then return {0, false} end
            local score = redis.call('ZSCORE', KEYS[1], ARGV[1])
            if not score or tonumber(score) <= now - 86400 then return {0, false} end
            local reserved = tonumber(redis.call('HGET', KEYS[4], ARGV[1]) or '0')
            if reserved ~= generation then return {0, false} end
            return {1, prefs}
        "#,
        )
    });
    let owner = recipient.to_hex();
    let mut conn = pool
        .get()
        .await
        .map_err(|error| ServiceError::Internal(error.to_string()))?;
    let (allowed, prefs): (bool, Option<String>) = VALIDATE
        .key(format!("{CONTACT_BUDGET_PREFIX}:{owner}"))
        .key(format!("{}{owner}", crate::activity::STATE_PREFIX))
        .key(format!("{}{owner}", crate::activity::ACTIVE_PREFIX))
        .key(format!("{CONTACT_GENERATIONS_PREFIX}:{owner}"))
        .key(format!("{CONTACT_WINDOW_PREFIX}:{owner}:{window}"))
        .key(crate::preferences::build_dm_ticket_hashes_key(&owner))
        .key(crate::preferences::build_dm_ticket_revoked_hashes_key(
            &owner,
        ))
        .key(crate::preferences::build_dm_ticket_limit_reached_key(
            &owner,
        ))
        .key(crate::preferences::build_preferences_key(&owner))
        .key(crate::redis_store::TOKEN_DM_ROUTING_OWNERS_HASH)
        .key(crate::redis_store::TOKEN_TO_PUBKEY_HASH)
        .arg(identity)
        .arg(generation.map(|g| g.to_string()).unwrap_or_default())
        .arg(ticket_hash)
        .arg(crate::dm_ticket::MAX_REVOKED_TICKET_HASHES)
        .arg(device.unwrap_or_default())
        .arg(&owner)
        .arg(u8::from(device.is_some()))
        .invoke_async(&mut *conn)
        .await
        .map_err(ServiceError::Redis)?;
    Ok(allowed && (device.is_none() || crate::preferences::explicit_dm_consent(prefs.as_deref())))
}

/// Deletes an account's reserved delivery identities and visit generations for
/// every delivery class, ending its interruption-policy history.
///
/// Part of the account-deletion purge. Returns the number of keys removed.
/// The contact class's guardrails are separate from the shared ones, but its
/// reservations still name the account as the recipient, so they go with the
/// rest: the budget and generations pair through their O(1) keys, and the
/// per-ticket decision windows through a pattern sweep — they are keyed by
/// each ticket's HMAC pseudonym, so no single key names them, and the
/// fixed-length hex owner segment keeps the pattern from reaching another
/// account's windows.
pub async fn delete_delivery_state(pool: &RedisPool, recipient: &PublicKey) -> Result<u64> {
    let owner = recipient.to_hex();
    let mut keys: Vec<String> = [
        BUDGET_PREFIX,
        GENERATIONS_PREFIX,
        DM_BUDGET_PREFIX,
        DM_GENERATIONS_PREFIX,
        CONTACT_BUDGET_PREFIX,
        CONTACT_GENERATIONS_PREFIX,
    ]
    .into_iter()
    .map(|prefix| format!("{prefix}:{owner}"))
    .collect();
    keys.extend(
        crate::redis_store::scan_keys_matching(pool, &format!("{CONTACT_WINDOW_PREFIX}:{owner}:*"))
            .await?,
    );

    let mut conn = pool
        .get()
        .await
        .map_err(|e| ServiceError::Internal(e.to_string()))?;

    // One `DEL` over every key is already atomic, so this is a plain command
    // rather than a pipeline: redis answers an atomic pipeline with the
    // `EXEC` array even for a single command, which does not convert to a
    // numeric count.
    let deleted: i64 = redis::cmd("DEL")
        .arg(&keys)
        .query_async(&mut *conn)
        .await
        .map_err(ServiceError::Redis)?;

    Ok(deleted.max(0) as u64)
}

/// Atomically authorize one account interruption. Generation-aware queued work
/// is fenced by a foreground transition, including a transition after leasing.
pub async fn reserve_budget_for_generation(
    pool: &RedisPool,
    recipient: &PublicKey,
    identity: &str,
    settings: &DeliverySettings,
    generation: Option<u64>,
) -> Result<BudgetDecision> {
    reserve_budget_for_class(
        pool,
        recipient,
        identity,
        settings,
        generation,
        DeliveryClass::Nonurgent,
    )
    .await
}

/// Reserve a class-specific identity within that class's hourly and daily
/// bounds. Direct messages never spend nonurgent allowance or advance its
/// cooldown.
pub async fn reserve_budget_for_class(
    pool: &RedisPool,
    recipient: &PublicKey,
    identity: &str,
    settings: &DeliverySettings,
    generation: Option<u64>,
    class: DeliveryClass,
) -> Result<BudgetDecision> {
    decide_budget(pool, recipient, identity, settings, generation, class, true).await
}

/// The answer [`reserve_budget_for_class`] would give now, without taking a
/// slot. It lets a caller drop a refused push before doing slow work for it;
/// only the reservation lets a push go out.
pub async fn check_budget_for_class(
    pool: &RedisPool,
    recipient: &PublicKey,
    identity: &str,
    settings: &DeliverySettings,
    generation: Option<u64>,
    class: DeliveryClass,
) -> Result<BudgetDecision> {
    decide_budget(
        pool, recipient, identity, settings, generation, class, false,
    )
    .await
}

async fn decide_budget(
    pool: &RedisPool,
    recipient: &PublicKey,
    identity: &str,
    settings: &DeliverySettings,
    generation: Option<u64>,
    class: DeliveryClass,
    reserve: bool,
) -> Result<BudgetDecision> {
    let (budget, generations) = class_budget_prefixes(class)?;
    let mut conn = pool
        .get()
        .await
        .map_err(|e| ServiceError::Internal(e.to_string()))?;
    let script = r#"
        local now = tonumber(redis.call('TIME')[1])
        local policy = ARGV[8]
        local prefs_key = KEYS[5]
        local reserve = ARGV[9] == '1'
        -- @bypass
        local expired = redis.call('ZRANGEBYSCORE', KEYS[1], '-inf', now - 86400)
        for _, id in ipairs(expired) do redis.call('HDEL', KEYS[4], id) end
        redis.call('ZREMRANGEBYSCORE', KEYS[1], '-inf', now - 86400)
        redis.call('ZREMRANGEBYSCORE', KEYS[3], '-inf', now)
        local generation = tonumber(redis.call('HGET', KEYS[2], 'generation') or '0')
        if ARGV[6] ~= '' and tonumber(ARGV[6]) ~= generation then return {2, 0} end
        if redis.call('ZCARD', KEYS[3]) > 0 then return {1, 0} end
        local hour_count = redis.call('ZCOUNT', KEYS[1], '(' .. (now - 3600), '+inf')
        local previous_score = redis.call('ZSCORE', KEYS[1], ARGV[1])
        if previous_score then
          local reserved_generation = tonumber(redis.call('HGET', KEYS[4], ARGV[1]) or '0')
          if reserved_generation ~= generation then return {2, 0} end
          -- Reusing a current-hour identity is free. Moving an older one
          -- into this hour must still fit the class's hourly bound.
          if tonumber(previous_score) <= now - 3600 and hour_count >= tonumber(ARGV[2]) then return {5, 0} end
          -- Nonurgent retries cannot jump a newer nonurgent notification.
          -- Refresh their attempt time so subsequent sends wait a full gap.
          if not bypass then
            local latest = redis.call('ZREVRANGE', KEYS[1], 0, 1, 'WITHSCORES')
            for i = 1, #latest, 2 do
              if latest[i] ~= ARGV[1] then
                local remaining = tonumber(latest[i + 1]) + tonumber(ARGV[4]) - now
                if remaining > 0 then return {4, remaining} end
              end
            end
          end
          if not reserve then return {0, 0} end
          redis.call('ZADD', KEYS[1], now, ARGV[1])
          redis.call('EXPIRE', KEYS[1], 86400)
          redis.call('EXPIRE', KEYS[4], 86400)
          return {0, 0}
        end
        local reported = redis.call('HEXISTS', KEYS[2], 'activity_reported') == 1
        local used = redis.call('ZCARD', KEYS[1])
        if reported then used = tonumber(redis.call('HGET', KEYS[2], 'absence_used') or '0') end
        if not bypass then
          if used >= tonumber(ARGV[5]) then return {3, 0} end
          local latest = redis.call('ZREVRANGE', KEYS[1], 0, 0, 'WITHSCORES')
          if #latest > 0 then
            local remaining = tonumber(latest[2]) + tonumber(ARGV[4]) - now
            if remaining > 0 then return {4, remaining} end
          end
        end
        if redis.call('ZCARD', KEYS[1]) >= tonumber(ARGV[3]) then return {5, 0} end
        if hour_count >= tonumber(ARGV[2]) then return {5, 0} end
        if not reserve then return {0, 0} end
        redis.call('ZADD', KEYS[1], now, ARGV[1])
        redis.call('EXPIRE', KEYS[1], 86400)
        redis.call('HSET', KEYS[4], ARGV[1], string.format('%.0f', generation))
        redis.call('EXPIRE', KEYS[4], 86400)
        if not bypass and reported then
          redis.call('HSET', KEYS[2], 'absence_used', used + 1)
          redis.call('EXPIRE', KEYS[2], ARGV[7], 'NX')
        end
        return {0, 0}
    "#
    .replace("        -- @bypass\n", BYPASS_LUA);
    let decision: (u64, u64) = redis::Script::new(&script)
        .key(format!("{budget}:{}", recipient.to_hex()))
        .key(format!(
            "{}{}",
            crate::activity::STATE_PREFIX,
            recipient.to_hex()
        ))
        .key(format!(
            "{}{}",
            crate::activity::ACTIVE_PREFIX,
            recipient.to_hex()
        ))
        .key(format!("{generations}:{}", recipient.to_hex()))
        .arg(identity)
        .arg(settings.hourly_cap)
        .arg(settings.daily_cap)
        .arg(settings.min_interval_secs)
        .arg(settings.absence_cap)
        .arg(
            generation
                .map(|generation| generation.to_string())
                .unwrap_or_default(),
        )
        .arg(crate::activity::STATE_TTL_SECS)
        .arg(class.policy_code())
        .arg(u8::from(reserve))
        .key(crate::preferences::build_preferences_key(
            &recipient.to_hex(),
        ))
        .invoke_async(&mut *conn)
        .await
        .map_err(ServiceError::Redis)?;
    let decision = match decision {
        (0, _) => BudgetDecision::Allowed,
        (1, _) => BudgetDecision::Active,
        (2, _) => BudgetDecision::StaleVisit,
        (3, _) => BudgetDecision::AllowanceExhausted,
        (4, retry_after_secs) => BudgetDecision::Cooldown { retry_after_secs },
        _ => BudgetDecision::Capped,
    };
    if let Some(reason) = decision.refusal_outcome() {
        outcome(reason);
    }
    Ok(decision)
}

/// Revalidate an existing reservation immediately before a provider request.
/// This check never spends another slot or relaxes historical idempotency.
pub async fn validate_reservation(
    pool: &RedisPool,
    recipient: &PublicKey,
    identity: &str,
    settings: &DeliverySettings,
    generation: Option<u64>,
) -> Result<bool> {
    validate_reservation_for_class(
        pool,
        recipient,
        identity,
        settings,
        generation,
        DeliveryClass::Nonurgent,
    )
    .await
}

/// Recheck presence and visit fencing for any budgeted class. Campaigns, and
/// nonurgent work for a recipient in Summarized mode, also recheck the
/// nonurgent cooldown.
pub async fn validate_reservation_for_class(
    pool: &RedisPool,
    recipient: &PublicKey,
    identity: &str,
    settings: &DeliverySettings,
    generation: Option<u64>,
    class: DeliveryClass,
) -> Result<bool> {
    let (budget, generations) = class_budget_prefixes(class)?;
    let mut conn = pool
        .get()
        .await
        .map_err(|error| ServiceError::Internal(error.to_string()))?;
    let script = r#"
        local policy = ARGV[4]
        local prefs_key = KEYS[5]
        -- @bypass
        local now = tonumber(redis.call('TIME')[1])
        redis.call('ZREMRANGEBYSCORE', KEYS[3], '-inf', now)
        if redis.call('ZCARD', KEYS[3]) > 0 then return 0 end
        local generation = tonumber(redis.call('HGET', KEYS[2], 'generation') or '0')
        if ARGV[2] ~= '' and tonumber(ARGV[2]) ~= generation then return 0 end
        local score = redis.call('ZSCORE', KEYS[1], ARGV[1])
        if not score or tonumber(score) <= now - 86400 then return 0 end
        if tonumber(score) <= now - 3600 then
          local hour_count = redis.call('ZCOUNT', KEYS[1], '(' .. (now - 3600), '+inf')
          if hour_count >= tonumber(ARGV[5]) then return 0 end
        end
        local reserved_generation = tonumber(redis.call('HGET', KEYS[4], ARGV[1]) or '0')
        if generation ~= reserved_generation then return 0 end
        if not bypass then
          local latest = redis.call('ZREVRANGE', KEYS[1], 0, 1, 'WITHSCORES')
          for i = 1, #latest, 2 do
            if latest[i] ~= ARGV[1] and tonumber(latest[i + 1]) + tonumber(ARGV[3]) > now then
              return 0
            end
          end
        end
        redis.call('ZADD', KEYS[1], now, ARGV[1])
        redis.call('EXPIRE', KEYS[1], 86400)
        redis.call('EXPIRE', KEYS[4], 86400)
        return 1
    "#
    .replace("        -- @bypass\n", BYPASS_LUA);
    redis::Script::new(&script)
        .key(format!("{budget}:{}", recipient.to_hex()))
        .key(format!(
            "{}{}",
            crate::activity::STATE_PREFIX,
            recipient.to_hex()
        ))
        .key(format!(
            "{}{}",
            crate::activity::ACTIVE_PREFIX,
            recipient.to_hex()
        ))
        .key(format!("{generations}:{}", recipient.to_hex()))
        .arg(identity)
        .arg(
            generation
                .map(|generation| generation.to_string())
                .unwrap_or_default(),
        )
        .arg(settings.min_interval_secs)
        .arg(class.policy_code())
        .arg(settings.hourly_cap)
        .key(crate::preferences::build_preferences_key(
            &recipient.to_hex(),
        ))
        .invoke_async(&mut *conn)
        .await
        .map_err(ServiceError::Redis)
}

/// Keep provider storage short so offline devices do not replay old activity.
/// Zero TTL asks both providers to deliver immediately or discard the push;
/// this does not create a durable inbox entry. This also prevents a push accepted
/// just before quiet hours from waiting at the provider overnight.
pub fn immediate_delivery(payload: &mut FcmPayload) {
    if payload
        .data
        .as_ref()
        .and_then(|data| data.get("type"))
        .is_some_and(|kind| {
            matches!(
                kind.as_str(),
                "like" | "comment" | "mention" | "repost" | "newPost"
            )
        })
    {
        payload
            .data
            .as_mut()
            .expect("data exists")
            .insert("prefetchContent".into(), "true".into());
    }
    payload
        .data
        .get_or_insert_with(Default::default)
        .insert("deliveryTtlSeconds".into(), "0".into());
}

pub(crate) fn outcome(reason: &'static str) {
    metrics::counter!("push_delivery_policy_total", "outcome" => reason).increment(1);
}

#[cfg(test)]
mod tests {
    use super::{BudgetDecision, ContactDecision};

    #[test]
    fn each_budget_refusal_reports_its_own_policy_outcome() {
        assert_eq!(BudgetDecision::Allowed.refusal_outcome(), None);
        let refusals = [
            (BudgetDecision::Active, "active"),
            (BudgetDecision::StaleVisit, "stale_visit"),
            (BudgetDecision::AllowanceExhausted, "allowance_exhausted"),
            (
                BudgetDecision::Cooldown {
                    retry_after_secs: 60,
                },
                "cooldown",
            ),
            (BudgetDecision::Capped, "frequency_capped"),
        ];
        for (decision, label) in refusals {
            assert_eq!(decision.refusal_outcome(), Some(label), "{decision:?}");
        }
    }

    #[test]
    fn each_contact_refusal_reports_its_own_policy_outcome() {
        assert_eq!(ContactDecision::Allowed.refusal_outcome(), None);
        let refusals = [
            (ContactDecision::Coalesced, "dm_coalesced"),
            (ContactDecision::Active, "active"),
            (ContactDecision::StaleVisit, "stale_visit"),
            (ContactDecision::Capped, "dm_contact_capped"),
            (ContactDecision::Disabled, "dm_ticket_rejected"),
        ];
        for (decision, label) in refusals {
            assert_eq!(decision.refusal_outcome(), Some(label), "{decision:?}");
        }
    }
}
