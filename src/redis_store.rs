//! Redis storage for diVine Push Service
//!
//! Simplified Redis storage without multi-app namespacing.
//! Stores:
//! - User device tokens
//! - Processed event tracking
//! - Profile cache
//! - User preferences (handled by preferences module)

use crate::error::{Result, ServiceError};
use crate::redis_connection::PrimaryConnectionManager;
use crate::series::SeriesCoordinate;
use bb8_redis::bb8::Pool;
use nostr_sdk::{EventId, PublicKey, Timestamp};
use redis::{RedisResult, Script, Value};
use std::collections::HashSet;
use std::sync::LazyLock;
use std::time::Duration;
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;

// Type alias for the connection pool
pub type RedisPool = Pool<PrimaryConnectionManager>;

// Redis key constants
const STALE_TOKENS_ZSET: &str = "stale_tokens";
pub(crate) const TOKEN_TO_PUBKEY_HASH: &str = "token_to_pubkey";
const TOKEN_TIMEZONE_NAMES_HASH: &str = "token_timezone_names";
const TOKEN_TIMEZONE_OFFSETS_HASH: &str = "token_timezone_offsets";
const TOKEN_CAMPAIGN_TARGET_TYPES_HASH: &str = "token_campaign_target_types";
// Store the capable registration's owner as the capability value so a
// device moving accounts during preflight cannot be selected for its old owner.
pub(crate) const TOKEN_DM_ROUTING_OWNERS_HASH: &str = "token_dm_routing_owners";
const TOKEN_RELEASE_METADATA_HASH: &str = "token_release_metadata";
const NEW_POST_FANOUT_JOBS_ZSET: &str = "new_post_fanout_jobs";
const USER_TOKENS_PREFIX: &str = "user_tokens:";

/// Keys Redis returns per `SCAN` call. A per-call work bound, not a total cap:
/// the cursor loop still reaches every key.
const USER_TOKENS_SCAN_COUNT: usize = 1000;

/// Keys Redis returns per `SCAN` page in the account-purge walks below. Same
/// shape as `USER_TOKENS_SCAN_COUNT`: a per-call work bound, not a total cap.
const PURGE_SCAN_COUNT: usize = 1000;

/// Build key for user tokens set
fn build_user_tokens_key(pubkey: &PublicKey) -> String {
    format!("{}{}", USER_TOKENS_PREFIX, pubkey.to_hex())
}

/// Creates a new Redis connection pool.
pub async fn create_pool(redis_url: &str, pool_size: u32) -> Result<RedisPool> {
    let manager = PrimaryConnectionManager::new(redis_url).map_err(ServiceError::Redis)?;
    Pool::builder()
        .max_size(pool_size)
        .connection_timeout(Duration::from_secs(15))
        .build(manager)
        .await
        .map_err(|e| ServiceError::Internal(format!("Failed to build Redis pool: {}", e)))
}

// =============================================================================
// Token Management
// =============================================================================

/// Retrieves device tokens associated with a public key
pub async fn get_tokens_for_pubkey(pool: &RedisPool, pubkey: &PublicKey) -> Result<Vec<String>> {
    let mut conn = pool
        .get()
        .await
        .map_err(|e| ServiceError::Internal(format!("Failed to get Redis connection: {}", e)))?;

    let user_tokens_key = build_user_tokens_key(pubkey);

    let tokens: Vec<String> = redis::cmd("SMEMBERS")
        .arg(&user_tokens_key)
        .query_async(&mut *conn)
        .await
        .map_err(ServiceError::Redis)?;

    Ok(tokens)
}

/// Retrieves each device token with the UTC offset captured at registration.
pub async fn get_tokens_with_timezone_offsets(
    pool: &RedisPool,
    pubkey: &PublicKey,
) -> Result<Vec<(String, Option<i32>)>> {
    let tokens = get_tokens_for_pubkey(pool, pubkey).await?;
    if tokens.is_empty() {
        return Ok(Vec::new());
    }

    let mut conn = pool
        .get()
        .await
        .map_err(|e| ServiceError::Internal(format!("Failed to get Redis connection: {}", e)))?;
    let offsets: Vec<Option<i32>> = redis::cmd("HMGET")
        .arg(TOKEN_TIMEZONE_OFFSETS_HASH)
        .arg(&tokens)
        .query_async(&mut *conn)
        .await
        .map_err(ServiceError::Redis)?;

    let names: Vec<Option<String>> = redis::cmd("HMGET")
        .arg(TOKEN_TIMEZONE_NAMES_HASH)
        .arg(&tokens)
        .query_async(&mut *conn)
        .await
        .map_err(ServiceError::Redis)?;
    let now = chrono::Utc::now();
    Ok(tokens
        .into_iter()
        .zip(offsets)
        .zip(names)
        .map(|((token, offset), name)| {
            let effective = name
                .and_then(|name| timezone_offset_at(&name, now.timestamp()))
                .or(offset);
            (token, effective)
        })
        .collect())
}

/// Every pubkey that has at least one registered device token.
///
/// Bounded `SCAN` over the `user_tokens:*` keyspace, never `KEYS`: a single call
/// must not stall Redis for every other user while the roster publisher walks
/// the whole database on a timer. Unparseable keys are skipped with a warning
/// rather than failing the collection, so one corrupt entry cannot hide the
/// whole roster.
pub async fn all_registered_pubkeys(pool: &RedisPool) -> Result<Vec<String>> {
    let mut conn = pool
        .get()
        .await
        .map_err(|e| ServiceError::Internal(format!("Failed to get Redis connection: {}", e)))?;

    let mut cursor: u64 = 0;
    let mut pubkeys = HashSet::new();
    loop {
        let (next_cursor, keys): (u64, Vec<String>) = redis::cmd("SCAN")
            .arg(cursor)
            .arg("MATCH")
            .arg(format!("{}*", USER_TOKENS_PREFIX))
            .arg("COUNT")
            .arg(USER_TOKENS_SCAN_COUNT)
            .query_async(&mut *conn)
            .await
            .map_err(ServiceError::Redis)?;

        for key in keys {
            let Some(pubkey_hex) = key.strip_prefix(USER_TOKENS_PREFIX) else {
                continue;
            };
            match PublicKey::from_hex(pubkey_hex) {
                Ok(pubkey) => {
                    pubkeys.insert(pubkey.to_hex());
                }
                Err(e) => tracing::warn!(
                    key = %key,
                    error = %e,
                    "Skipping unparseable user_tokens key"
                ),
            }
        }

        if next_cursor == 0 {
            break;
        }
        cursor = next_cursor;
    }

    Ok(pubkeys.into_iter().collect())
}

// KEYS are active hashes, retained revocations and the permanent stop marker.
// Only a full retained set can create state here; unknown tickets cannot.
const CONTACT_TICKET_ALLOWED_SCRIPT: &str = r#"
    if redis.call('EXISTS', KEYS[3]) == 1 then return 0 end
    if redis.call('SCARD', KEYS[2]) >= tonumber(ARGV[2]) then
        redis.call('SET', KEYS[3], 1)
        return 0
    end
    if redis.call('SISMEMBER', KEYS[1], ARGV[1]) == 0 then return 0 end
    if redis.call('SISMEMBER', KEYS[2], ARGV[1]) == 1 then return 0 end
    return 1
"#;

/// True when `recipient` has registered `ticket_hash`, has not revoked it,
/// and has not reached the retained-revocation limit.
///
/// A preexisting full set persists the permanent stop when checked. Unknown
/// tickets otherwise leave no state behind. Delivery checks again in
/// [`direct_message_tokens`], with the reservation in
/// [`crate::notification_delivery::validate_contact_reservation`] just before
/// sending starts, and per device after OAuth in
/// [`crate::notification_delivery::validate_contact_dispatch`].
pub(crate) async fn contact_ticket_allowed(
    pool: &RedisPool,
    recipient: &PublicKey,
    ticket_hash: &str,
) -> Result<bool> {
    static ALLOWED: std::sync::LazyLock<redis::Script> =
        std::sync::LazyLock::new(|| redis::Script::new(CONTACT_TICKET_ALLOWED_SCRIPT));
    let owner = recipient.to_hex();
    let mut conn = pool
        .get()
        .await
        .map_err(|e| ServiceError::Internal(format!("Failed to get Redis connection: {e}")))?;
    ALLOWED
        .key(crate::preferences::build_dm_ticket_hashes_key(&owner))
        .key(crate::preferences::build_dm_ticket_revoked_hashes_key(
            &owner,
        ))
        .key(crate::preferences::build_dm_ticket_limit_reached_key(
            &owner,
        ))
        .arg(ticket_hash)
        .arg(crate::dm_ticket::MAX_REVOKED_TICKET_HASHES)
        .invoke_async(&mut *conn)
        .await
        .map_err(ServiceError::Redis)
}

/// Filter awake devices against the current account choice and the owner
/// of each device's routing capability in the same Redis snapshot.
pub(crate) async fn direct_message_tokens(
    pool: &RedisPool,
    recipient: &PublicKey,
    awake: Vec<String>,
    ticket_hash: Option<&str>,
) -> Result<Vec<String>> {
    if awake.is_empty() {
        return Ok(awake);
    }
    let owner = recipient.to_hex();
    let mut conn = pool
        .get()
        .await
        .map_err(|e| ServiceError::Internal(format!("Failed to get Redis connection: {e}")))?;
    // Consent, device capability and ticket membership are read in one atomic
    // snapshot, so a preference update cannot split them.
    let mut pipe = redis::pipe();
    pipe.atomic()
        .get(crate::preferences::build_preferences_key(&owner))
        .cmd("HMGET")
        .arg(TOKEN_DM_ROUTING_OWNERS_HASH)
        .arg(&awake);
    let ((prefs, routing_owners), registered): ((Option<String>, Vec<Option<String>>), bool) =
        match ticket_hash {
            Some(hash) => {
                // Execute the same admission guard inside this atomic snapshot.
                pipe.cmd("EVAL")
                    .arg(CONTACT_TICKET_ALLOWED_SCRIPT)
                    .arg(3)
                    .arg(crate::preferences::build_dm_ticket_hashes_key(&owner))
                    .arg(crate::preferences::build_dm_ticket_revoked_hashes_key(
                        &owner,
                    ))
                    .arg(crate::preferences::build_dm_ticket_limit_reached_key(
                        &owner,
                    ))
                    .arg(hash)
                    .arg(crate::dm_ticket::MAX_REVOKED_TICKET_HASHES);
                let (prefs, routing_owners, allowed): (_, _, bool) = pipe
                    .query_async(&mut *conn)
                    .await
                    .map_err(ServiceError::Redis)?;
                ((prefs, routing_owners), allowed)
            }
            None => (
                pipe.query_async(&mut *conn)
                    .await
                    .map_err(ServiceError::Redis)?,
                true,
            ),
        };
    if !crate::preferences::explicit_dm_consent(prefs.as_deref()) {
        return Ok(Vec::new());
    }
    if !registered {
        crate::notification_delivery::outcome("dm_ticket_rejected");
        return Ok(Vec::new());
    }
    Ok(awake
        .into_iter()
        .zip(routing_owners)
        .filter_map(|(token, bound)| (bound.as_ref() == Some(&owner)).then_some(token))
        .collect())
}

/// Following campaigns are supported by legacy devices. Other destinations
/// require an explicit per-device capability. Corrupt metadata grants nothing.
pub async fn campaign_capable_tokens(
    pool: &RedisPool,
    tokens: Vec<(String, Option<i32>)>,
    target_type: &str,
) -> Result<Vec<(String, Option<i32>)>> {
    if target_type == "app_route" || tokens.is_empty() {
        return Ok(tokens);
    }
    let mut conn = pool
        .get()
        .await
        .map_err(|e| ServiceError::Internal(format!("Failed to get Redis connection: {e}")))?;
    let values: Vec<Option<String>> = redis::cmd("HMGET")
        .arg(TOKEN_CAMPAIGN_TARGET_TYPES_HASH)
        .arg(tokens.iter().map(|(token, _)| token).collect::<Vec<_>>())
        .query_async(&mut *conn)
        .await
        .map_err(ServiceError::Redis)?;
    Ok(tokens
        .into_iter()
        .zip(values)
        .filter_map(|(token, value)| {
            let supported = value
                .and_then(|value| serde_json::from_str::<Vec<String>>(&value).ok())
                .is_some_and(|targets| targets.iter().any(|target| target == target_type));
            supported.then_some(token)
        })
        .collect())
}

/// Keeps eligible devices and records whether any rejected device lacks usable metadata.
/// This gate is independent of the internal-test consent bypass.
pub(crate) async fn release_eligible_tokens(
    pool: &RedisPool,
    tokens: Vec<(String, Option<i32>)>,
    release: &crate::release_eligibility::ReleaseEligibility,
) -> Result<(Vec<(String, Option<i32>)>, bool)> {
    if tokens.is_empty() {
        return Ok((tokens, false));
    }
    let mut conn = pool
        .get()
        .await
        .map_err(|e| ServiceError::Internal(format!("Failed to get Redis connection: {e}")))?;
    let values: Vec<Option<String>> = redis::cmd("HMGET")
        .arg(TOKEN_RELEASE_METADATA_HASH)
        .arg(tokens.iter().map(|(token, _)| token).collect::<Vec<_>>())
        .query_async(&mut *conn)
        .await
        .map_err(ServiceError::Redis)?;
    let mut eligible = Vec::new();
    let mut unknown = false;
    for (token, value) in tokens.into_iter().zip(values) {
        match value.and_then(|raw| {
            serde_json::from_str::<crate::release_eligibility::DeviceReleaseMetadata>(&raw).ok()
        }) {
            Some(metadata) if metadata.is_eligible_for(release) => eligible.push(token),
            Some(_) => {}
            None => unknown = true,
        }
    }
    Ok((eligible, unknown))
}

/// Adds or updates a single device token for a pubkey.
pub async fn add_or_update_token(pool: &RedisPool, pubkey: &PublicKey, token: &str) -> Result<()> {
    add_or_update_token_with_timezone(pool, pubkey, token, None).await
}

/// Adds or updates a device token and its current UTC offset.
pub async fn add_or_update_token_with_timezone(
    pool: &RedisPool,
    pubkey: &PublicKey,
    token: &str,
    timezone_offset_minutes: Option<i32>,
) -> Result<()> {
    add_or_update_token_with_timezone_name(pool, pubkey, token, timezone_offset_minutes, None).await
}

/// Store device timezone and offset together with the registration.
///
/// Clears campaign capabilities and release metadata: only signed kind-3079
/// registrations carry them, through `apply_device_registration`, which is
/// also the only writer that honours the device ordering fence.
pub async fn add_or_update_token_with_timezone_name(
    pool: &RedisPool,
    pubkey: &PublicKey,
    token: &str,
    timezone_offset_minutes: Option<i32>,
    timezone: Option<&str>,
) -> Result<()> {
    let now_timestamp = Timestamp::now().as_secs();
    let pubkey_hex = pubkey.to_hex();
    let user_tokens_key = build_user_tokens_key(pubkey);

    let mut conn = pool
        .get()
        .await
        .map_err(|e| ServiceError::Internal(format!("Failed to get Redis connection: {}", e)))?;

    // Check if this token is already associated with a different pubkey
    let existing_pubkey: Option<String> = redis::cmd("HGET")
        .arg(TOKEN_TO_PUBKEY_HASH)
        .arg(token)
        .query_async(&mut *conn)
        .await
        .map_err(ServiceError::Redis)?;

    // Use a pipeline to ensure atomicity
    let mut pipe = redis::pipe();
    pipe.atomic();

    // If token was previously registered to a different pubkey, clean up old association
    if let Some(existing) = existing_pubkey {
        if existing != pubkey_hex {
            tracing::warn!(
                "Token re-registration: Token moving from pubkey {} to {}",
                existing,
                pubkey_hex
            );
            // Parse the existing pubkey and remove token from old user's set
            if let Ok(old_pubkey) = PublicKey::from_hex(&existing) {
                let old_user_tokens_key = build_user_tokens_key(&old_pubkey);
                pipe.srem(&old_user_tokens_key, token);
            }
        }
    }

    // Add/update token for new pubkey
    pipe.sadd(&user_tokens_key, token) // Add token to user's set
        .zadd(STALE_TOKENS_ZSET, token, now_timestamp) // Track for cleanup
        .hset(TOKEN_TO_PUBKEY_HASH, token, &pubkey_hex); // Map token back to pubkey
    match timezone.filter(|name| name.parse::<chrono_tz::Tz>().is_ok()) {
        Some(name) => {
            pipe.hset(TOKEN_TIMEZONE_NAMES_HASH, token, name);
        }
        None => {
            pipe.hdel(TOKEN_TIMEZONE_NAMES_HASH, token);
        }
    }
    match timezone_offset_minutes {
        Some(offset) => {
            pipe.hset(TOKEN_TIMEZONE_OFFSETS_HASH, token, offset);
        }
        None => {
            pipe.hdel(TOKEN_TIMEZONE_OFFSETS_HASH, token);
        }
    }

    pipe.hdel(TOKEN_DM_ROUTING_OWNERS_HASH, token)
        .hdel(TOKEN_CAMPAIGN_TARGET_TYPES_HASH, token)
        .hdel(TOKEN_RELEASE_METADATA_HASH, token);

    let _result = pipe
        .query_async::<Value>(&mut *conn)
        .await
        .map_err(ServiceError::Redis)?;

    Ok(())
}

/// Applies signed registration state in event order, atomically across replicas.
/// Within one author, equal timestamps prefer deregistration, then the lowest
/// event ID within one operation. Cross-author ties retain registration arrival order.
/// Ordering tombstones survive removal and cleanup within their retention window
/// — the deletion fetch window, at least the replay horizon; their keys hash the
/// token so deregistration does not retain the token itself or device metadata.
///
/// `deletion_fetch_window_secs` sizes that retention; see
/// [`apply_ordered_device_control`] for why it must cover the vanish fetch
/// window.
pub(crate) async fn apply_device_registration(
    pool: &RedisPool,
    event: &nostr_sdk::Event,
    payload: &crate::crypto::TokenPayload,
    release: Option<&crate::release_eligibility::DeviceReleaseMetadata>,
    deletion_fetch_window_secs: u64,
) -> Result<DeviceControlOutcome> {
    let metadata = serde_json::json!({
        "dm_routing_owner": (payload.direct_message_routing == Some(true)).then(|| event.pubkey.to_hex()),
        "offset": payload.timezone_offset_minutes.filter(|offset| (-720..=840).contains(offset)),
        "timezone": payload.timezone.as_deref().filter(|name| name.parse::<chrono_tz::Tz>().is_ok()),
        "targets": payload.campaign_target_types.as_ref().map(serde_json::to_string).transpose()
            .map_err(|e| ServiceError::Internal(format!("Campaign capabilities: {e}")))?,
        "release": release.map(serde_json::to_string).transpose()
            .map_err(|e| ServiceError::Internal(format!("Device metadata: {e}")))?,
    });
    apply_ordered_device_control(
        pool,
        event,
        payload.token.trim(),
        Some(metadata),
        deletion_fetch_window_secs,
    )
    .await
}

/// Removes only the current owner's device, fencing delayed registrations.
///
/// `deletion_fetch_window_secs` sizes the registration fence's retention;
/// see [`apply_ordered_device_control`] for why it must cover the vanish
/// fetch window.
pub(crate) async fn apply_device_deregistration(
    pool: &RedisPool,
    event: &nostr_sdk::Event,
    token: &str,
    deletion_fetch_window_secs: u64,
) -> Result<DeviceControlOutcome> {
    apply_ordered_device_control(pool, event, token, None, deletion_fetch_window_secs).await
}

/// What a signed device control event did, so callers can log ownership changes.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum DeviceControlOutcome {
    /// Applied. `previous_owner` held the token beforehand, if anyone did.
    Applied { previous_owner: Option<String> },
    /// A newer event, or one that wins a same-second tie, was already applied.
    Superseded,
    /// Outside the accepted replay window or more than five minutes ahead.
    InvalidTimestamp,
    /// A deregistration from a pubkey that does not own the token. `owner` is the
    /// current owner, or `None` when there is no device state or fence to remove.
    NotOwner { owner: Option<String> },
    /// A registration published at or before the recorded deletion instant.
    /// Dropped atomically inside the control script, so a registration that
    /// passed the handler's early gate before a purge started cannot land
    /// between the purge's walk and its completion.
    DeletedAccount,
}

// This deployment uses one Redis instance, as do the notify-list scripts.
// All ownership, ordering and metadata changes execute in one atomic script.
static DEVICE_CONTROL: LazyLock<Script> = LazyLock::new(|| {
    Script::new(
        r#"
        local incoming = cjson.decode(ARGV[1])
        local token = ARGV[2]
        local owner = redis.call('HGET', KEYS[2], token)
        local stored = redis.call('GET', KEYS[1])
        local operation = incoming.metadata == cjson.null and 'deregister' or 'register'
        if operation == 'deregister' then
            if owner and owner ~= incoming.owner then return {2, owner} end
            if not owner and not stored then return {2, ''} end
        end
        -- The deletion record, read inside the same script as the write: a
        -- registration that passed the handler's early gate before the purge
        -- started must still be dropped here, or it would land between the
        -- purge's walk and its completion and survive with no TTL. A
        -- deregistration is removal-only and stays ungated. The record is
        -- never cleared, and a registration published after the recorded
        -- instant is a live signer's restore, so it applies.
        if operation == 'register' then
            local recorded = redis.call('GET', ARGV[4])
            if recorded and tonumber(incoming.at) <= tonumber(recorded) then
                return {3, ''}
            end
        end
        if stored then
            stored = cjson.decode(stored)
            if incoming.at < stored.at then return {0, ''} end
            if incoming.at == stored.at and incoming.owner == stored.owner then
                -- Legacy fences predate operation storage: absent active state
                -- conservatively represents a sign-out, preserving its privacy fence.
                local previous_operation = stored.operation or (owner and 'register' or 'deregister')
                if operation ~= previous_operation then
                    if operation == 'register' then return {0, ''} end
                elseif incoming.id >= stored.id then
                    return {0, ''}
                end
            end
        end
        if owner then
            redis.call('SREM', ARGV[3] .. owner, token)
        end
        redis.call('HDEL', KEYS[2], token)
        redis.call('ZREM', KEYS[3], token)
        for i = 4, #KEYS do redis.call('HDEL', KEYS[i], token) end
        if incoming.metadata ~= cjson.null then
            local metadata = incoming.metadata
            redis.call('SADD', ARGV[3] .. incoming.owner, token)
            redis.call('HSET', KEYS[2], token, incoming.owner)
            redis.call('ZADD', KEYS[3], incoming.now, token)
            local fields = {'offset', 'timezone', 'targets', 'release', 'dm_routing_owner'}
            for i, field in ipairs(fields) do
                if metadata[field] ~= cjson.null then
                    redis.call('HSET', KEYS[i + 3], token, metadata[field])
                end
            end
        end
        redis.call('SET', KEYS[1], cjson.encode({at=incoming.at, id=incoming.id, owner=incoming.owner, operation=operation}), 'EXAT', incoming.expires_at)
        return {1, owner or ''}
    "#,
    )
});

async fn apply_ordered_device_control(
    pool: &RedisPool,
    event: &nostr_sdk::Event,
    token: &str,
    metadata: Option<serde_json::Value>,
    deletion_fetch_window_secs: u64,
) -> Result<DeviceControlOutcome> {
    let now = Timestamp::now().as_secs();
    let at = event.created_at.as_secs();
    let horizon = crate::event_handler::REPLAY_HORIZON_SECS;
    let skew = crate::event_handler::CONTROL_EVENT_FUTURE_SKEW_SECS;
    if at > now.saturating_add(skew) || at < now.saturating_sub(horizon) {
        return Ok(DeviceControlOutcome::InvalidTimestamp);
    }
    // The fence outlives the replay horizon on purpose. A kind-62 vanish is
    // exempt from that horizon and is fetched over the much longer deletion
    // window, so a purge honoring it can arrive long after a registration:
    // the fence is the only per-device record of whether that registration
    // predates the vanish (residue to remove) or postdates it (a restore to
    // keep). Retention therefore spans the fetch window — any registration
    // the purge could still question has its fence alive — with the replay
    // horizon as the floor so device-event ordering keeps its guarantees
    // when the deletion window is configured shorter or off.
    let fence_retention_secs = deletion_fetch_window_secs.max(horizon) + skew;
    let incoming = serde_json::json!({
        // Fixed-width decimal preserves the full u64 order in Lua without f64 rounding.
        "at": format!("{:020}", event.created_at.as_secs()),
        "id": event.id.to_hex(), "owner": event.pubkey.to_hex(),
        "now": now, "metadata": metadata, "expires_at": at + fence_retention_secs,
    });
    let mut conn = pool
        .get()
        .await
        .map_err(|e| ServiceError::Internal(format!("Failed to get Redis connection: {e}")))?;
    let (code, other_owner): (i64, String) = DEVICE_CONTROL
        .key(format!(
            "device_registration_order:{}",
            blake3::hash(token.as_bytes()).to_hex()
        ))
        .key(TOKEN_TO_PUBKEY_HASH)
        .key(STALE_TOKENS_ZSET)
        .key(TOKEN_TIMEZONE_OFFSETS_HASH)
        .key(TOKEN_TIMEZONE_NAMES_HASH)
        .key(TOKEN_CAMPAIGN_TARGET_TYPES_HASH)
        .key(TOKEN_RELEASE_METADATA_HASH)
        .key(TOKEN_DM_ROUTING_OWNERS_HASH)
        .arg(incoming.to_string())
        .arg(token)
        .arg(USER_TOKENS_PREFIX)
        .arg(account_purge_tombstone_key(&event.pubkey))
        .invoke_async(&mut *conn)
        .await
        .map_err(ServiceError::Redis)?;
    let other_owner = (!other_owner.is_empty()).then_some(other_owner);
    Ok(match code {
        1 => DeviceControlOutcome::Applied {
            previous_owner: other_owner,
        },
        2 => DeviceControlOutcome::NotOwner { owner: other_owner },
        3 => DeviceControlOutcome::DeletedAccount,
        _ => DeviceControlOutcome::Superseded,
    })
}

/// Removes a single device token for a pubkey.
/// Returns true if the token was found and removed.
/// Only allows removal if the token is registered to the requesting pubkey.
pub async fn remove_token(pool: &RedisPool, pubkey: &PublicKey, token: &str) -> Result<bool> {
    let mut conn = pool
        .get()
        .await
        .map_err(|e| ServiceError::Internal(format!("Failed to get Redis connection: {}", e)))?;

    // First check if this token belongs to the requesting pubkey
    let token_owner: Option<String> = redis::cmd("HGET")
        .arg(TOKEN_TO_PUBKEY_HASH)
        .arg(token)
        .query_async(&mut *conn)
        .await
        .map_err(ServiceError::Redis)?;

    let pubkey_hex = pubkey.to_hex();

    match token_owner {
        Some(owner) if owner == pubkey_hex => {
            // Token belongs to this pubkey, proceed with removal
            let user_tokens_key = build_user_tokens_key(pubkey);

            let mut pipe = redis::pipe();
            pipe.atomic()
                .srem(&user_tokens_key, token) // Remove from user's set
                .zrem(STALE_TOKENS_ZSET, token) // Remove from stale tracking
                .hdel(TOKEN_TO_PUBKEY_HASH, token) // Remove from token->pubkey map
                .hdel(TOKEN_TIMEZONE_OFFSETS_HASH, token)
                .hdel(TOKEN_TIMEZONE_NAMES_HASH, token)
                .hdel(TOKEN_CAMPAIGN_TARGET_TYPES_HASH, token)
                .hdel(TOKEN_RELEASE_METADATA_HASH, token)
                .hdel(TOKEN_DM_ROUTING_OWNERS_HASH, token);

            let _result: RedisResult<Value> = pipe.query_async(&mut *conn).await;
            _result.map(|_| ()).map_err(ServiceError::Redis)?;
            Ok(true)
        }
        Some(owner) => {
            tracing::warn!(
                "Deregistration rejected! Token owned by {} but deregistration attempted by {}",
                owner,
                pubkey_hex
            );
            Ok(false) // Return false to indicate token wasn't removed
        }
        None => {
            // Token doesn't exist
            Ok(false)
        }
    }
}

/// Removes the account's device tokens that predate the vanish.
///
/// Part of the account-deletion purge (`account_purge`), not a device event:
/// unlike a kind 3080 deregistration this does not touch the
/// `device_registration_order:*` fences. Those fences keep a delayed or
/// replayed device event fenced after the purge, and they expire on their
/// own; their retention spans the deletion fetch window — a vanish is
/// fetched over that much longer window and is exempt from the replay
/// horizon — so a purge honoring a late vanish still finds the fence that
/// says whether a device registered before or after the deletion.
///
/// A token whose registration fence postdates the vanish is kept: a
/// historical vanish fetched after the account re-registered must not delete
/// the restore, and a registration landing while the purge runs is either
/// dropped by the device script's deletion-record check or is exactly such a
/// restore. The fence key is the blake3 of the token, which Lua cannot
/// compute, so the key is minted in Rust — but the keep-or-remove decision is
/// made inside the removal script, from the same fence the removal reads:
/// a post-vanish re-registration landing on another replica between an
/// outside fence read and the removal would otherwise be deleted even though
/// the device-control script admitted it as a restore, and a registration
/// landing after the removal script re-adds its own state, so either order is
/// safe. Each shared entry is guarded by ownership, so a token whose
/// `token_to_pubkey` names a different owner keeps that owner's mapping and
/// metadata even if corrupt state left it in this set.
///
/// Orphaned shared entries — a `token_to_pubkey` field for this account with
/// no matching set membership — are removed by
/// [`remove_orphan_device_state`] instead, which walks the shared hashes.
///
/// The removal runs one script per bounded batch of tokens — the same 64 the
/// orphan walk uses — rather than one script for the whole account: no
/// registration path caps an account's device count, the script blocks
/// single-threaded Redis for its whole run, and the global hourly purge
/// budget bounds how many purges run, not how long one runs. The read is
/// bounded the same way, one `SSCAN` page of [`TOKEN_REMOVAL_BATCH`]
/// members at a time: a whole-set `SMEMBERS` would hand one blocking
/// reply as many tokens as a heavy or malicious account ever registered,
/// so the read's cost would be uncapped memory and server time even with
/// the removal batched behind it. A token's
/// keep-or-remove decision and its removal stay inside the same atomic
/// script call, which is the atomicity the re-registration races above need;
/// the batch boundary is safe because the purge is idempotent and the
/// per-account in-progress lock keeps a second purge out while batches run.
/// A registration landing between batches re-adds its own state after its
/// batch has passed (a post-vanish fence keeps it) or is dropped by the
/// device script's deletion-record check (a pre-vanish one), so no batch can
/// delete a token that should survive. Those two outcomes also cover what
/// `SSCAN`'s weak iteration guarantees can skip: a member that vanished
/// mid-walk was removed by a concurrent deregistration, and one the cursor
/// never reaches was added after the purge's record stood, so it is either
/// dropped by the record check or is a post-vanish restore the sweep is
/// meant to keep.
///
/// Tokens per `SSCAN` page of the device-token set and per removal script
/// call, batching the account purge the same way
/// [`remove_orphan_device_state`] batches its walks.
const TOKEN_REMOVAL_BATCH: usize = 64;

pub async fn remove_account_tokens(
    pool: &RedisPool,
    pubkey: &PublicKey,
    vanish_created_at: u64,
) -> Result<usize> {
    static REMOVE_ACCOUNT_TOKENS_SCRIPT: LazyLock<Script> = LazyLock::new(|| {
        Script::new(
            r#"
            -- Tokens arrive with the key of their registration fence. The
            -- fence key is the blake3 of the token, which Lua cannot compute,
            -- so the key is minted by the caller — but the keep-or-remove
            -- decision is made here, inside the same atomic script that
            -- removes: a re-registration landing between an outside fence
            -- read and this script must not be deleted by a decision the race
            -- made stale. A fence stamped after the vanish marks newer state
            -- — a restore a historical vanish fetched late must not delete —
            -- and a missing or unparseable fence means the last device event
            -- predates the fence retention, which spans the deletion fetch
            -- window: every vanish whose purge could still reach this token
            -- was published after that event, so the token is pre-deletion
            -- residue either way. Each shared
            -- entry is still guarded by ownership, and a token removed from
            -- the set by a concurrent deregistration is a no-op here.
            local removed = 0
            local kept = 0
            local vanish_at = tonumber(ARGV[2])
            for i = 3, #ARGV, 2 do
              local token = ARGV[i]
              local fence = redis.call('GET', ARGV[i + 1])
              local keep = false
              if fence then
                local ok, decoded = pcall(cjson.decode, fence)
                if ok and type(decoded) == 'table' then
                  local at_raw = decoded.at
                  if at_raw and at_raw ~= cjson.null then
                    local at = tonumber(at_raw)
                    if at and at > vanish_at then keep = true end
                  end
                end
              end
              if keep then
                kept = kept + 1
              elseif redis.call('SREM', KEYS[1], token) == 1 then
                removed = removed + 1
                if redis.call('HGET', KEYS[2], token) == ARGV[1] then
                  redis.call('HDEL', KEYS[2], token)
                  redis.call('ZREM', KEYS[3], token)
                  for j = 4, #KEYS do redis.call('HDEL', KEYS[j], token) end
                end
              end
            end
            return {removed, kept}
            "#,
        )
    });

    // The fence's retention spans the deletion fetch window — a vanish is
    // fetched over that window and exempt from the replay horizon — so a
    // registration published after the vanish still has one however late
    // the purge honoring that vanish runs; a missing fence means the last
    // device event predates the window, and with it every vanish whose
    // purge could still arrive, so the token is pre-deletion residue.
    let user_tokens_key = build_user_tokens_key(pubkey);
    let mut removed_total: usize = 0;
    let mut kept_total: usize = 0;
    let mut cursor: u64 = 0;
    loop {
        let (next_cursor, page) =
            scan_members_page(pool, &user_tokens_key, cursor, TOKEN_REMOVAL_BATCH).await?;
        for batch in page.chunks(TOKEN_REMOVAL_BATCH) {
            let mut conn = pool.get().await.map_err(|e| {
                ServiceError::Internal(format!("Failed to get Redis connection: {}", e))
            })?;

            let mut invocation = REMOVE_ACCOUNT_TOKENS_SCRIPT.prepare_invoke();
            invocation
                .key(&user_tokens_key)
                .key(TOKEN_TO_PUBKEY_HASH)
                .key(STALE_TOKENS_ZSET)
                .key(TOKEN_TIMEZONE_OFFSETS_HASH)
                .key(TOKEN_TIMEZONE_NAMES_HASH)
                .key(TOKEN_CAMPAIGN_TARGET_TYPES_HASH)
                .key(TOKEN_RELEASE_METADATA_HASH)
                .key(TOKEN_DM_ROUTING_OWNERS_HASH)
                .arg(pubkey.to_hex())
                .arg(vanish_created_at);
            for token in batch {
                invocation.arg(token).arg(format!(
                    "device_registration_order:{}",
                    blake3::hash(token.as_bytes()).to_hex()
                ));
            }

            let (removed, kept): (i64, i64) = invocation
                .invoke_async(&mut *conn)
                .await
                .map_err(ServiceError::Redis)?;
            drop(conn);
            removed_total += removed.max(0) as usize;
            kept_total += kept.max(0) as usize;
        }

        if next_cursor == 0 {
            break;
        }
        cursor = next_cursor;
    }

    if kept_total > 0 {
        tracing::debug!(
            kept = kept_total,
            "Keeping devices registered after the vanish; they are newer state"
        );
    }

    Ok(removed_total)
}

/// Records that a push reached these tokens, so the sweep below measures
/// inactivity rather than time since registration.
///
/// The score was previously written only by `add_or_update_token`, which made
/// the sweep delete devices that were still receiving notifications but had not
/// re-registered inside the window.
///
/// Two flags carry the correctness here, and neither is decoration:
/// - `XX` never creates a member. A token deregistered or swept between the
///   send and this call must stay gone; re-adding it would leave a tracked
///   token with no `token_to_pubkey` owner and no user-set membership, which
///   nothing clears until it ages out a second full max-age window.
/// - `GT` never lowers a score. Replicas stamp this from their own clocks, so
///   without it a peer running behind could pull a live token toward the sweep
///   — the exact outcome recording activity exists to prevent.
///
/// Returns the number of tokens whose score actually moved.
pub async fn refresh_token_activity(pool: &RedisPool, tokens: &[String]) -> Result<usize> {
    if tokens.is_empty() {
        return Ok(0);
    }

    let mut conn = pool
        .get()
        .await
        .map_err(|e| ServiceError::Internal(format!("Failed to get Redis connection: {}", e)))?;

    let now_timestamp = Timestamp::now().as_secs();

    // One command for the whole batch: a delivery fans out over every token a
    // recipient registered, and this runs on the delivery path.
    let mut cmd = redis::cmd("ZADD");
    cmd.arg(STALE_TOKENS_ZSET).arg("XX").arg("GT").arg("CH");
    for token in tokens {
        cmd.arg(now_timestamp).arg(token);
    }

    let changed: usize = cmd
        .query_async(&mut *conn)
        .await
        .map_err(ServiceError::Redis)?;

    Ok(changed)
}

/// Deletes a campaign claim, but only while this attempt still owns it.
///
/// `DEL` is unconditional, and a send can outlive its own claim, so by the time
/// a slow attempt releases, the key may already be the successor's.
static RELEASE_CAMPAIGN_CLAIM: LazyLock<Script> = LazyLock::new(|| {
    Script::new(
        r"if redis.call('GET', KEYS[1]) == ARGV[1] then
  return redis.call('DEL', KEYS[1])
end
return 0",
    )
});

/// Extends a campaign claim, but only while this attempt still owns it.
///
/// `EXPIRE` is unconditional in the same way, and extending a successor's
/// in-flight claim to the dedup window records a push that never landed.
static PROMOTE_CAMPAIGN_CLAIM: LazyLock<Script> = LazyLock::new(|| {
    Script::new(
        r"if redis.call('GET', KEYS[1]) == ARGV[1] then
  return redis.call('EXPIRE', KEYS[1], ARGV[2])
end
return 0",
    )
});

/// Mints the owner token one delivery attempt holds its claim under.
///
/// The claim outlives the attempt that took it whenever a send is slow or the
/// process dies, so "is this key set" is not the same question as "is this key
/// mine". Every write after the claim compares against this.
pub fn new_claim_owner() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// Claims a campaign delivery, returning false if it was already claimed.
///
/// `SET NX EX`, the same primitive `try_claim_event` uses, storing the
/// attempt's owner token rather than a placeholder so that the release and the
/// promotion below can tell their own claim from a successor's. Final
/// idempotency belongs here rather than in `divine-engagement`: a lease there
/// can expire after this service accepted a message but before the result was
/// reported, so the same key is legitimately re-offered and must not become a
/// second push.
pub async fn claim_campaign_delivery(
    pool: &RedisPool,
    key: &str,
    owner: &str,
    ttl_secs: u64,
) -> Result<bool> {
    let mut conn = pool
        .get()
        .await
        .map_err(|e| ServiceError::Internal(format!("Failed to get Redis connection: {}", e)))?;

    let claimed: Option<String> = redis::cmd("SET")
        .arg(key)
        .arg(owner)
        .arg("NX")
        .arg("EX")
        .arg(ttl_secs)
        .query_async(&mut *conn)
        .await
        .map_err(ServiceError::Redis)?;

    Ok(claimed.is_some())
}

/// Releases a campaign delivery claim so a retry can actually run.
///
/// The claim is taken before the send, so a claim still standing after a
/// failure would turn the retry this service just asked for into
/// `already_delivered` and lose the push. Every path that took the claim and
/// ends without a delivery releases it; a path that never took it must not.
///
/// Compare-and-delete rather than `DEL`, because nothing bounds a send: by the
/// time a slow attempt gets here, its own claim may have expired and the
/// re-offer it produced may be holding the key legitimately.
///
/// Returns false when the key was gone or belonged to someone else, which is
/// the only place a lost claim becomes visible.
pub async fn release_campaign_delivery(pool: &RedisPool, key: &str, owner: &str) -> Result<bool> {
    let mut conn = pool
        .get()
        .await
        .map_err(|e| ServiceError::Internal(format!("Failed to get Redis connection: {}", e)))?;

    let released: i64 = RELEASE_CAMPAIGN_CLAIM
        .key(key)
        .arg(owner)
        .invoke_async(&mut *conn)
        .await
        .map_err(ServiceError::Redis)?;

    Ok(released == 1)
}

/// Promotes a campaign delivery claim to the full deduplication window.
///
/// The claim is taken with a TTL that only has to outlive the lease, so that
/// an ungraceful death mid-batch expires rather than suppressing the retry.
/// It becomes the long-lived record of a delivered push only once FCM has
/// accepted one.
///
/// Compare-and-expire for the same reason the release compares: extending a
/// key this attempt no longer owns would hand a successor's in-flight claim the
/// seven-day window and record a push that never landed.
///
/// Returns false if the claim was no longer this attempt's to promote, which
/// means the send outlived it and a re-offer can produce a second push.
pub async fn promote_campaign_delivery(
    pool: &RedisPool,
    key: &str,
    owner: &str,
    ttl_secs: u64,
) -> Result<bool> {
    let mut conn = pool
        .get()
        .await
        .map_err(|e| ServiceError::Internal(format!("Failed to get Redis connection: {}", e)))?;

    let promoted: i64 = PROMOTE_CAMPAIGN_CLAIM
        .key(key)
        .arg(owner)
        .arg(ttl_secs)
        .invoke_async(&mut *conn)
        .await
        .map_err(ServiceError::Redis)?;

    Ok(promoted == 1)
}

/// Cleans up stale tokens based on their last_seen timestamp.
pub async fn cleanup_stale_tokens(pool: &RedisPool, max_age_seconds: i64) -> Result<usize> {
    let mut conn = pool
        .get()
        .await
        .map_err(|e| ServiceError::Internal(format!("Failed to get Redis connection: {}", e)))?;

    let now_timestamp = Timestamp::now().as_secs();
    let cutoff_timestamp = now_timestamp.saturating_sub(max_age_seconds as u64);

    // 1. Find tokens with score <= cutoff_timestamp
    let stale_tokens: Vec<String> = redis::cmd("ZRANGEBYSCORE")
        .arg(STALE_TOKENS_ZSET)
        .arg("-inf")
        .arg(cutoff_timestamp)
        .query_async(&mut *conn)
        .await
        .map_err(ServiceError::Redis)?;

    if stale_tokens.is_empty() {
        tracing::debug!("No stale tokens found to clean up.");
        return Ok(0);
    }

    let count = stale_tokens.len();
    tracing::info!("Found {} stale tokens to clean up.", count);

    // 2. Get the associated pubkeys for the stale tokens
    let pubkeys_hex: Vec<Option<String>> = redis::cmd("HMGET")
        .arg(TOKEN_TO_PUBKEY_HASH)
        .arg(&stale_tokens)
        .query_async(&mut *conn)
        .await
        .map_err(ServiceError::Redis)?;

    // 3. Start a pipeline for atomic removal
    let mut pipe = redis::pipe();
    pipe.atomic();

    // 3a. Remove tokens from the ZSET
    let mut zrem_cmd = redis::cmd("ZREMRANGEBYSCORE");
    zrem_cmd
        .arg(STALE_TOKENS_ZSET)
        .arg("-inf")
        .arg(cutoff_timestamp);
    pipe.add_command(zrem_cmd);

    // 3b. Remove tokens from the HASH
    pipe.hdel(TOKEN_TO_PUBKEY_HASH, &stale_tokens);
    pipe.hdel(TOKEN_TIMEZONE_OFFSETS_HASH, &stale_tokens);
    pipe.hdel(TOKEN_TIMEZONE_NAMES_HASH, &stale_tokens);
    pipe.hdel(TOKEN_CAMPAIGN_TARGET_TYPES_HASH, &stale_tokens);
    pipe.hdel(TOKEN_RELEASE_METADATA_HASH, &stale_tokens);
    pipe.hdel(TOKEN_DM_ROUTING_OWNERS_HASH, &stale_tokens);

    // 3c. Remove tokens from individual user sets
    let mut actual_removed_count = 0;
    for (token, pubkey_hex_opt) in stale_tokens.iter().zip(pubkeys_hex.iter()) {
        if let Some(pubkey_hex) = pubkey_hex_opt {
            let user_tokens_key = format!("user_tokens:{}", pubkey_hex);
            pipe.srem(user_tokens_key, token);
            actual_removed_count += 1;
        } else {
            tracing::warn!(
                "Pubkey not found in hash for stale token: {}. Skipping user set removal.",
                token
            );
        }
    }

    // 4. Execute the pipeline
    let _result: RedisResult<Value> = pipe.query_async(&mut *conn).await;

    match _result {
        Ok(_) => {
            tracing::info!(
                "Successfully cleaned up {} stale tokens (attempted removal from {} user sets).",
                count,
                actual_removed_count
            );
            Ok(count)
        }
        Err(e) => {
            tracing::error!("Error during stale token cleanup pipeline: {}", e);
            Err(ServiceError::Redis(e))
        }
    }
}

// =============================================================================
// Event Processing
// =============================================================================

/// Atomically claims an event for processing using SET NX EX.
/// Returns true if the event was newly claimed (not yet processed).
/// Returns false if the event was already claimed by another replica.
pub async fn try_claim_event(
    pool: &RedisPool,
    event_id: &EventId,
    ttl_seconds: u64,
) -> Result<bool> {
    let mut conn = pool
        .get()
        .await
        .map_err(|e| ServiceError::Internal(format!("Failed to get Redis connection: {}", e)))?;

    let key = format!("dedup:{}", event_id.to_hex());

    let result: Option<String> = redis::cmd("SET")
        .arg(&key)
        .arg("1")
        .arg("NX")
        .arg("EX")
        .arg(ttl_seconds)
        .query_async(&mut *conn)
        .await
        .map_err(ServiceError::Redis)?;

    // SET NX returns "OK" if the key was set, None if it already existed
    Ok(result.is_some())
}

/// Prefix of the short per-account purge lock. The value is the event id of
/// the vanish request currently purging the account.
const ACCOUNT_PURGE_INPROGRESS_PREFIX: &str = "account_purge:inprogress:";
/// Prefix of the durable account-deletion record. The key is
/// `account_purge:tombstone:{blake3(pubkey)}` — see
/// [`account_purge_tombstone_key`] — and the value is the deletion instant:
/// the vanish's publication time (minus a second) once a purge starts, the
/// Redis server time once it completes. The record never expires and is
/// never cleared: relay history replays forever, so the guard that keeps
/// replays and late pre-deletion writes from rebuilding a deleted account's
/// state can never lapse. It is what the notify-list replacement consults
/// to drop replayed lists, what the vanish gate consults to reject events
/// older than a recorded deletion, and what the registration, preference,
/// and Live Activity paths consult to drop writes published before the
/// deletion. A write published after the record applies because it
/// postdates the deletion — that is the restore path — and the record stays
/// so the account's pre-deletion history stays dropped.
const ACCOUNT_PURGE_TOMBSTONE_PREFIX: &str = "account_purge:tombstone:";
/// Global fixed-window counter bounding how many purges may start per hour
/// across every replica. The window is one hour; the limit is
/// `service.account_purge_max_per_hour`.
const ACCOUNT_PURGE_RATE_KEY: &str = "account_purge:rate";
/// Global fixed-window counter of admitted purges for accounts the gate's
/// probe found empty of direct state — the budget a flood of vanish events
/// from fresh keys bills, so it cannot consume the budget real deletions
/// need. Same window, same limit setting, separate counter.
const ACCOUNT_PURGE_SWEEP_RATE_KEY: &str = "account_purge:sweep_rate";
/// Durable deletion publication-instant record, keyed on
/// `account_purge:vanish_at:{blake3(pubkey)}`. Holds the maximum clamped
/// `vanish.created_at` seen for the account (never raised to the purge's
/// wall-clock completion time), so content-event gating drops pre-deletion
/// history (`<= vanish_created_at`) without retroactively dropping post-restore
/// content or queued fan-out pages published between a historical vanish and
/// its later backfill completion.
const ACCOUNT_PURGE_VANISH_AT_PREFIX: &str = "account_purge:vanish_at:";
/// Per-author ZSET index of `dedup:` video-coordinate claim keys written
/// alongside `record_video_claims`. Members are `"{event_created_at}:{claim_key}"`
/// scored by `expires_at` (Unix seconds), so expired entries are pruned on
/// write and account purges delete only claims with `event_created_at <=
/// vanish_created_at` in O(author_claims) without scanning the global `dedup:*`
/// keyspace on sweep-only fresh keys.
const AUTHOR_VIDEO_CLAIMS_PREFIX: &str = "author_video_claims:";

/// Redis key for the per-author index of video-coordinate delivery claims.
pub fn build_author_video_claims_key(author: &PublicKey) -> String {
    format!("{}{}", AUTHOR_VIDEO_CLAIMS_PREFIX, author.to_hex())
}

/// Record one video-coordinate delivery claim and index it under its author.
///
/// Stores `"{event_created_at}:{claim_redis_key}"` in the `author_video_claims`
/// ZSET scored by `now + ttl_seconds`, pruning up to 64 expired members on
/// write so active creators do not accumulate unbounded stale index entries.
pub async fn record_video_coordinate_claim(
    pool: &RedisPool,
    author: &PublicKey,
    claim_redis_key: &str,
    event_created_at: u64,
    ttl_seconds: u64,
) -> Result<()> {
    const RECORD_SCRIPT: &str = r#"
        local now = tonumber(redis.call('TIME')[1])
        local ttl = tonumber(ARGV[2])
        redis.call('SET', KEYS[1], '1', 'EX', ttl)
        local expired = redis.call('ZRANGEBYSCORE', KEYS[2], '-inf', now, 'LIMIT', 0, 64)
        if #expired > 0 then
          redis.call('ZREM', KEYS[2], unpack(expired))
        end
        redis.call('ZADD', KEYS[2], now + ttl, ARGV[1])
        redis.call('EXPIRE', KEYS[2], ttl)
    "#;
    let mut conn = pool
        .get()
        .await
        .map_err(|e| ServiceError::Internal(format!("Failed to get Redis connection: {}", e)))?;
    let index_key = build_author_video_claims_key(author);
    let member = format!("{event_created_at}:{claim_redis_key}");
    let clamped_ttl = i64::try_from(ttl_seconds).unwrap_or(i64::MAX);
    redis::Script::new(RECORD_SCRIPT)
        .key(claim_redis_key)
        .key(&index_key)
        .arg(&member)
        .arg(clamped_ttl)
        .invoke_async::<()>(&mut *conn)
        .await
        .map_err(ServiceError::Redis)?;
    Ok(())
}

/// Key for the author's clamped `vanish_created_at` content horizon.
pub fn account_purge_vanish_at_key(pubkey: &PublicKey) -> String {
    account_purge_vanish_at_key_hex(&pubkey.to_hex())
}

/// [`account_purge_vanish_at_key`] for a hex pubkey.
pub fn account_purge_vanish_at_key_hex(pubkey_hex: &str) -> String {
    format!(
        "{}{}",
        ACCOUNT_PURGE_VANISH_AT_PREFIX,
        blake3::hash(pubkey_hex.as_bytes()).to_hex()
    )
}

/// Gate an author's content event against their deletion publication instant.
///
/// Consults `account_purge:vanish_at:{blake3(pubkey)}` (the clamped
/// `vanish.created_at`, never bumped to backfill completion time) so a
/// historical vanish processed after a restore cannot retroactively drop
/// post-restore content or queued fan-out pages published before the backfill
/// finished. Falls back to `account_purge:tombstone:{blake3(pubkey)}` if only
/// the tombstone exists.
pub async fn gate_author_content(
    pool: &RedisPool,
    pubkey: &PublicKey,
    created_at: u64,
) -> Result<AccountWriteGate> {
    const AUTHOR_CONTENT_GATE_SCRIPT: &str = r#"
        local vanish_at = redis.call('GET', KEYS[1])
        if vanish_at then
          if tonumber(ARGV[1]) <= tonumber(vanish_at) then
            return 1
          end
          return 0
        end
        local tombstone = redis.call('GET', KEYS[2])
        if tombstone and tonumber(ARGV[1]) <= tonumber(tombstone) then
          return 1
        end
        return 0
    "#;
    let mut conn = pool
        .get()
        .await
        .map_err(|e| ServiceError::Internal(format!("Failed to get Redis connection: {}", e)))?;
    let decision: i64 = redis::Script::new(AUTHOR_CONTENT_GATE_SCRIPT)
        .key(account_purge_vanish_at_key(pubkey))
        .key(account_purge_tombstone_key(pubkey))
        .arg(created_at)
        .invoke_async(&mut *conn)
        .await
        .map_err(ServiceError::Redis)?;
    match decision {
        0 => Ok(AccountWriteGate::Apply),
        1 => Ok(AccountWriteGate::DeletedAccount),
        other => Err(ServiceError::Internal(format!(
            "author content gate returned unknown code {other}"
        ))),
    }
}

/// Whether the account currently holds any live device token or Live Activity.
///
/// Checked inside `account_purge::purge_account` right after the token and
/// Live Activity purge legs: if any post-vanish endpoint survived (or arrived
/// concurrently), the account has already restored after the vanish being
/// processed, so the timestamp-less dedup families — delivery budgets,
/// coalescing, and per-recipient claims — must be preserved to avoid
/// duplicate pushes. The visit state is deliberately not among them: the
/// owner decided the purge deletes it on a restore too.
pub async fn has_live_account_endpoints(pool: &RedisPool, pubkey: &PublicKey) -> Result<bool> {
    let mut conn = pool
        .get()
        .await
        .map_err(|e| ServiceError::Internal(format!("Failed to get Redis connection: {}", e)))?;
    let hex = pubkey.to_hex();
    let (token_count, activity_count): (i64, i64) = redis::pipe()
        .scard(build_user_tokens_key(pubkey))
        .scard(format!(
            "{}{}",
            crate::live_activity::store::OWNER_PREFIX,
            hex
        ))
        .query_async(&mut *conn)
        .await
        .map_err(ServiceError::Redis)?;
    Ok(token_count > 0 || activity_count > 0)
}

/// Whether any follower currently watches `pubkey` in `notify_watchers:{pubkey}`.
///
/// Checked after `remove_notify_subscriptions`: surviving members are followers
/// whose bell lists postdate the vanish being processed (a restored creator).
pub async fn has_notify_watchers(pool: &RedisPool, pubkey: &PublicKey) -> Result<bool> {
    let mut conn = pool
        .get()
        .await
        .map_err(|e| ServiceError::Internal(format!("Failed to get Redis connection: {}", e)))?;
    let count: i64 = redis::cmd("SCARD")
        .arg(format!("{}{}", NOTIFY_WATCHERS_PREFIX, pubkey.to_hex()))
        .query_async(&mut *conn)
        .await
        .map_err(ServiceError::Redis)?;
    Ok(count > 0)
}

/// The account-deletion record key for a pubkey.
///
/// Keyed on `blake3(pubkey)`, not the raw pubkey: the record is the one
/// deletion artifact that must never expire — relay history replays forever,
/// so a bounded record would let a replay rebuild the deleted account's
/// subscriptions after expiry — and a key the account asked to forget must
/// not retain the raw identifier indefinitely. The preimage-resistant hash
/// keeps the never-expiring record from working as a directory of deleted
/// accounts, which is enumeration resistance, not anonymity: anyone who
/// already has the pubkey can hash it and confirm the record is theirs. That
/// is fine, because the record reveals nothing the vanish does not — the
/// NIP-62 request is a public event signed by the account's own key and
/// already names it. The same convention the device ordering fences use.
pub fn account_purge_tombstone_key(pubkey: &PublicKey) -> String {
    account_purge_tombstone_key_hex(&pubkey.to_hex())
}

/// [`account_purge_tombstone_key`] for a hex pubkey, for callers that hold
/// the string form.
pub fn account_purge_tombstone_key_hex(pubkey_hex: &str) -> String {
    format!(
        "{}{}",
        ACCOUNT_PURGE_TOMBSTONE_PREFIX,
        blake3::hash(pubkey_hex.as_bytes()).to_hex()
    )
}

/// The recorded deletion instant for the given hex pubkey, if one stands.
///
/// The record is written when a purge starts and never cleared, so
/// public-data caches compare their content's publication instant against
/// the returned value: anything published at or before it predates the
/// deletion and must not be cached again while the account's relay history
/// keeps replaying, while anything published *after* it can only come from
/// a live signer — a restored account — and is cached like anyone else's.
pub async fn deletion_record_for(pool: &RedisPool, pubkey_hex: &str) -> Result<Option<u64>> {
    let mut conn = pool
        .get()
        .await
        .map_err(|e| ServiceError::Internal(format!("Failed to get Redis connection: {}", e)))?;

    let recorded: Option<String> = redis::cmd("GET")
        .arg(account_purge_tombstone_key_hex(pubkey_hex))
        .query_async(&mut *conn)
        .await
        .map_err(ServiceError::Redis)?;

    Ok(recorded.and_then(|value| value.parse().ok()))
}

/// Write the mention-parser's profile cache for `pubkey_hex` unless the
/// account's deletion record covers the profile's publication instant.
///
/// The record check and the cache write are one atomic script, not a
/// check followed by a `SETEX`: the purge that removes
/// `profile_cache:{pubkey}` can run on one replica while a parse runs on
/// another, and between a plain read of the record and the write the
/// purge's `DEL` can land — after which the write recreates the deleted
/// account's cache with nothing left to remove it. The record is written
/// before the purge's walk starts and never cleared, so inside one script
/// either ordering is safe: a `DEL` that preceded the script means the
/// script reads the record and skips, and a `DEL` that follows it removes
/// what the script wrote. The same atomicity the device-control,
/// preference, and Live Activity write scripts give their writes.
///
/// `published_at` is the kind-0's publication instant. A profile published
/// at or before the record predates the deletion — it is the deleted
/// account's replayed history — and is not cached, while one published
/// after it can only come from a live signer and is cached like anyone
/// else's. An unparseable record reads as absent, matching
/// [`deletion_record_for`]. Returns whether the cache was written.
pub async fn cache_profile_unless_deleted(
    pool: &RedisPool,
    pubkey_hex: &str,
    ttl_secs: u64,
    published_at: u64,
    json: &str,
) -> Result<bool> {
    static CACHE_PROFILE_SCRIPT: LazyLock<Script> = LazyLock::new(|| {
        Script::new(
            r#"
            -- The deletion record is written before a purge removes the
            -- profile cache and never cleared, so reading it here, inside
            -- the same atomic script as the write, closes the cross-replica
            -- race a plain check-then-write leaves between the two.
            local recorded = redis.call('GET', KEYS[2])
            if recorded then
              recorded = tonumber(recorded)
              if recorded and tonumber(ARGV[2]) <= recorded then
                return 0
              end
            end
            redis.call('SETEX', KEYS[1], tonumber(ARGV[1]), ARGV[3])
            return 1
            "#,
        )
    });

    let mut conn = pool
        .get()
        .await
        .map_err(|e| ServiceError::Internal(format!("Failed to get Redis connection: {}", e)))?;

    let cached: i64 = CACHE_PROFILE_SCRIPT
        .prepare_invoke()
        .key(format!("profile_cache:{pubkey_hex}"))
        .key(account_purge_tombstone_key_hex(pubkey_hex))
        .arg(ttl_secs)
        .arg(published_at)
        .arg(json)
        .invoke_async(&mut *conn)
        .await
        .map_err(ServiceError::Redis)?;
    Ok(cached == 1)
}

/// What [`gate_account_write`] decided about an incoming account-scoped
/// write — a device registration, a preference update, a Live Activity
/// registration, anything that could rebuild a deleted account's state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountWriteGate {
    /// Apply the write. Either no deletion covers this account, or the write
    /// postdates the recorded deletion — a signer publishing after their
    /// recorded deletion can only be alive again, so the write is the
    /// account's restore. The record deliberately stays: the account's
    /// replayed pre-deletion history stays dropped, and stale vanish events
    /// stay subsumed.
    Apply,
    /// Drop the write: it was published at or before the recorded deletion
    /// instant, so it is pre-deletion state arriving late — a delayed
    /// delivery, a relay replay, or a write racing a purge already running —
    /// and applying it would rebuild exactly what the purge removed. Its own
    /// replay is dropped the same way.
    DeletedAccount,
}

/// Gate one account-scoped write against the account-deletion record.
///
/// The purge removes the account's tokens, preferences, and subscriptions,
/// but relay replays and late deliveries can still carry events *published
/// before the deletion*: a kind-3079 registration or kind-3083 preference
/// update processed after the purge would otherwise recreate that state,
/// and the completed vanish's claim suppresses the only purge replay, so
/// the recreation would survive. The event's own signature dates it, so the
/// comparison is `created_at` against the recorded deletion instant — an
/// event at or before it is pre-deletion state and is dropped whole. The
/// record exists from the moment a purge starts
/// (see [`gate_account_purge`]), so this also fences the cross-replica
/// race: a pre-deletion write processed while the purge runs is dropped
/// instead of landing between the purge's walk and its completion.
///
/// A write published *after* the recorded instant applies, because it can
/// only be signed by a live signer — that is the restore path — and the
/// record is deliberately never cleared on restore.
///
/// This gate only reads; it never writes, so it cannot itself retire the
/// protection before the caller's write is validated or applied. It is the
/// *early* check — it spares the caller decrypting and preparing a write
/// that will only be dropped — and it is not the atomic one: the
/// device-control, preference, and Live Activity scripts carry the same
/// record check inside the same atomic script as the write, so a write that
/// raced the record between this read and its script still cannot land. The
/// notify-list replacement consults the record inside its own script the
/// same way.
pub async fn gate_account_write(
    pool: &RedisPool,
    pubkey: &PublicKey,
    created_at: u64,
) -> Result<AccountWriteGate> {
    const WRITE_GATE_SCRIPT: &str = r#"
        local recorded = redis.call('GET', KEYS[1])
        if recorded and tonumber(ARGV[1]) <= tonumber(recorded) then
          return 1
        end
        return 0
    "#;
    let mut conn = pool
        .get()
        .await
        .map_err(|e| ServiceError::Internal(format!("Failed to get Redis connection: {}", e)))?;

    let decision: i64 = redis::Script::new(WRITE_GATE_SCRIPT)
        .key(account_purge_tombstone_key(pubkey))
        .arg(created_at)
        .invoke_async(&mut *conn)
        .await
        .map_err(ServiceError::Redis)?;

    match decision {
        0 => Ok(AccountWriteGate::Apply),
        1 => Ok(AccountWriteGate::DeletedAccount),
        other => Err(ServiceError::Internal(format!(
            "account write gate returned unknown code {other}"
        ))),
    }
}

/// Serializes the tests that consume or reset the global purge-rate
/// counters (`account_purge:rate`, `account_purge:sweep_rate`): they are
/// shared state in Redis across every test in the lib test binary that
/// routes a real kind-62 event — the purge round-trip tests assert on the
/// budgets, while the event-handler loop tests merely spend them — and
/// neither may race the other.
#[cfg(test)]
pub(crate) static PURGE_GATE_TEST_LOCK: std::sync::LazyLock<tokio::sync::Mutex<()>> =
    std::sync::LazyLock::new(|| tokio::sync::Mutex::new(()));

/// What [`gate_account_purge`] decided a vanish request should do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountPurgeGate {
    /// No completion claim, no purge in progress, no completed deletion
    /// covering the event, and rate budget left: this call took the
    /// per-account in-progress lock, and the caller should run the purge.
    Run,
    /// This event already completed its purge; nothing to do.
    AlreadyCompleted,
    /// A purge for this account is in progress on some replica. Its outcome
    /// covers this event too, and this event stays unclaimed so a replay can
    /// retry if that purge fails.
    InProgress,
    /// A completed purge's tombstone is newer than this event: the deletion
    /// it asks for has already been done, so the event is claimed and
    /// skipped. This is what keeps a *distinct* stale vanish — one fetched
    /// after the account re-registered — from purging the re-registered
    /// data.
    SubsumedVanish,
    /// A global hourly purge budget is exhausted. The event is left
    /// unclaimed so the next fetch retries it when budget frees up.
    RateLimited,
}

fn account_purge_gate_outcome(code: i64) -> Result<AccountPurgeGate> {
    match code {
        0 => Ok(AccountPurgeGate::Run),
        1 => Ok(AccountPurgeGate::AlreadyCompleted),
        2 => Ok(AccountPurgeGate::InProgress),
        3 => Ok(AccountPurgeGate::SubsumedVanish),
        5 => Ok(AccountPurgeGate::RateLimited),
        other => Err(ServiceError::Internal(format!(
            "account purge gate returned unknown code {other}"
        ))),
    }
}

/// One atomic gate for a NIP-62 vanish, combining crash safety with a
/// per-account throttle, a stale-event guard, and a global rate limit.
///
/// - The `dedup:{event_id}` completion claim is written only after the purge
///   succeeds, by [`complete_account_purge`]. A claim taken *before* the
///   purge and released only on a clean failure could survive a crash
///   mid-purge or a failed release, and once it outlived the event's fetch
///   windows the partial purge was never retried. Here a crash leaves the
///   event unclaimed, so the next replay retries the idempotent purge. The
///   caller sizes a vanish's claim to outlast the deletion fetch window
///   plus the future skew: the listener keeps re-fetching that window, and
///   a vanish stamped into the skew is never subsumed by the deletion
///   record — its stamp sits above the record forever — so the claim is
///   what keeps a completed purge from being re-admitted while the event
///   can still arrive.
/// - `account_purge:inprogress:{pubkey}` is the short-lived lock this call
///   takes. It keeps concurrent purges of one account from piling up — they
///   are idempotent, so a duplicate is only wasted keyspace work — and its
///   crash story is expiry: a lock left by a crashed replica releases
///   itself, and a replay retries once it has.
/// - `account_purge:tombstone:{blake3(pubkey)}` is the deletion record, and
///   it is never cleared. It is written when the probe finds the account
///   holding direct state — before the budget check, so a rate-denied
///   deferral fences that account's replayed pre-deletion history while the
///   purge waits for budget — and at admission for a probe-empty account,
///   still before the purge's walk. The two-tier write is what bounds the
///   record's growth: a flood of vanish events from fresh keys that is
///   rate-denied writes no durable key at all, while the sweep budget
///   already bounds the records admitted probe-empty purges create. A
///   probe-empty deferral is unfenced on purpose and is the documented
///   tradeoff: such an account holds no direct state for a replayed
///   pre-deletion write to rebuild, whatever the rebuild accumulates in the
///   scan-reachable families is swept by the eventual admitted purge, and
///   the write gates take over from admission. The record is stamped with
///   the vanish's `created_at` clamped to the current Redis time, so an
///   event dated into the allowed future skew cannot leave the record in
///   the future and stall a live signer's restores, minus one second so the
///   event's own replay after a failed purge is not subsumed by its own
///   record. A record that already stands is never lowered — completion
///   stamps it with the Redis server time, and a start write that moved it
///   backwards would reopen the window the completion closed. It is bumped
///   to the Redis server time when the purge completes. Never clearing it
///   is what keeps every guard honest at once: a vanish event whose
///   `created_at` is not newer than the record asks for a deletion that
///   already happened and is claimed and skipped — even after the account
///   re-registered, so an old event fetched late cannot purge the
///   re-registered data — while a write published *after* the record applies
///   because it postdates the deletion: that is the restore path, and it
///   leaves the record in place so the account's replayed pre-deletion
///   history stays dropped forever. The start-time record is also what
///   fences the cross-replica race: a pre-deletion write processed while the
///   purge runs sees the record and is dropped, instead of landing between
///   the purge's walk and its completion and surviving with no TTL.
/// - The deletion record is written before the budget decision whenever the
///   probe finds direct state, and at admission otherwise — see the
///   tombstone bullet above for the retention tradeoff that split makes.
///   For an account with state, *every* outcome below fences the account's
///   history: without the record, a delayed or replayed pre-deletion
///   registration, preference snapshot, or bell list would pass the write
///   gates and rebuild the state the vanish asked to remove, while the
///   event's unclaimed retry window would suppress the only purge replay.
///   The value is the vanish's instant clamped to the current Redis time —
///   so an event dated into the allowed future skew cannot leave the record
///   in the future — minus one second so the event's own replay after a
///   failed purge is not subsumed by its own record.
/// - "Nothing to purge" is probed before every admission, and the probe
///   decides *which* budget the purge bills, not whether it runs: the
///   purge's keyspace scans are the only way to reach the scan-swept
///   families — recipient and author delivery claims, coalescing groups,
///   and state an out-of-band loss can leave behind — so a vanish for a
///   probe-empty account still runs the full purge and still removes them.
///   The probe instead keeps a flood of vanish events from *fresh* keys on
///   the real-deletion budget: an account empty of every direct family
///   bills the sweep budget, so a fresh-key flood cannot starve real
///   deletions, while an account that re-registered without a device
///   token — through a Live Activity registration, a preference update,
///   or a notify list — still has state and bills the purge budget. The
///   probe list is every family with a single account-scoped key, TTL'd
///   ones included — tokens, preferences, campaign consent, the DM
///   push-ticket sets and their permanent contact stop, the bell list and
///   its ordering stamp, the reverse watcher index, the series bell set,
///   Live Activities, the visit/activity keys, and the delivery budgets
///   and generations of all three delivery classes. The shapes the gate
///   cannot see are the ones with no O(1) account key: the per-session
///   activity records, work-generation markers, and per-ticket contact
///   decision windows are pattern-keyed per session, work hash, or
///   ticket; the account's memberships in other creators' watcher sets —
///   and the watcher sets of series the account *authored* — are keyed by
///   the far side of the relationship; and the mention parser's
///   `profile_cache:{pubkey}` is written for any pubkey a mention names,
///   so it is not evidence the account holds push state. An account
///   holding only those is classified probe-empty, bills the sweep
///   budget, and leans on the documented probe-empty tradeoff: the
///   admitted purge's scans still reach and remove them, and any state a
///   replayed pre-deletion write rebuilds during a rate-denied deferral
///   goes with the same sweep.
/// - `account_purge:rate` and `account_purge:sweep_rate` are two global
///   fixed-window counters, one budget for purges of accounts with direct
///   state and one for the probe-empty purges, because the per-account
///   rules do not bound a signer with unlimited fresh pubkeys: without
///   them, one attacker can force unbounded keyspace walks and stall the
///   single-threaded handler. Only admitted purges are counted — the check
///   precedes the increment — so a sustained flood of denials cannot
///   saturate either window; a denied event is one O(1) gate script and is
///   left unclaimed, so the next fetch — the listener's hourly refetch, a
///   relay reconnect, or a restart — retries it; the thirty-day fetch
///   window gives it ample retries.
pub async fn gate_account_purge(
    pool: &RedisPool,
    event_id: &EventId,
    pubkey: &PublicKey,
    created_at: u64,
    lock_secs: u64,
    claim_secs: u64,
    rate_limit_per_hour: u64,
) -> Result<AccountPurgeGate> {
    const GATE_SCRIPT: &str = r#"
        if redis.call('EXISTS', KEYS[1]) == 1 then return 1 end
        if redis.call('EXISTS', KEYS[2]) == 1 then return 2 end
        local recorded = redis.call('GET', KEYS[4])
        if recorded then recorded = tonumber(recorded) end
        if recorded and tonumber(ARGV[4]) <= recorded then
          redis.call('SET', KEYS[1], '1', 'EX', ARGV[2])
          return 3
        end
        -- The deletion record is written before the budget decision for an
        -- account the probe found holding direct state: a rate-denied
        -- deferral must fence the account's replayed pre-deletion history
        -- while the purge waits for budget. The instant is clamped to the
        -- current Redis time so a future-dated event cannot leave the record
        -- ahead of the clock, and minus one second so the event's own retry
        -- is not subsumed. A record that already stands is never lowered:
        -- completion stamps it with the server time, and a start write that
        -- moved it backwards would reopen the window the completion closed.
        local function write_record()
          local now = redis.call('TIME')
          local clamped = tonumber(ARGV[4])
          if clamped > tonumber(now[1]) then clamped = tonumber(now[1]) end
          local started_at = clamped
          if started_at > 0 then started_at = started_at - 1 end
          if (not recorded) or started_at > recorded then
            redis.call('SET', KEYS[4], started_at)
          end
          local prev_vanish = redis.call('GET', KEYS[21])
          if prev_vanish then prev_vanish = tonumber(prev_vanish) end
          if (not prev_vanish) or clamped > prev_vanish then
            redis.call('SET', KEYS[21], clamped)
          end
        end
        -- The probe decides which budget the purge bills, not whether it
        -- runs: the scan-swept families are reachable only through the
        -- purge's keyspace scans, so even a probe-empty account must purge.
        -- Every family with a single account-scoped key is probed, TTL'd
        -- ones included, so an account holding only visit or delivery
        -- state still bills the real-deletion budget. The pattern-keyed
        -- families — per-session activity records, work generations, and
        -- per-ticket contact decision windows — plus the mention parser's
        -- profile cache and memberships in other accounts' watcher sets
        -- have no O(1) account key to probe here; the purge's scans still
        -- remove them, and an account holding only those bills the sweep
        -- budget.
        local empty = redis.call('EXISTS', KEYS[3]) == 0
          and redis.call('EXISTS', KEYS[6]) == 0
          and redis.call('EXISTS', KEYS[7]) == 0
          and redis.call('EXISTS', KEYS[8]) == 0
          and redis.call('EXISTS', KEYS[9]) == 0
          and redis.call('EXISTS', KEYS[10]) == 0
          and redis.call('EXISTS', KEYS[11]) == 0
          and redis.call('EXISTS', KEYS[12]) == 0
          and redis.call('EXISTS', KEYS[13]) == 0
          and redis.call('EXISTS', KEYS[14]) == 0
          and redis.call('EXISTS', KEYS[15]) == 0
          and redis.call('EXISTS', KEYS[16]) == 0
          and redis.call('EXISTS', KEYS[17]) == 0
          and redis.call('EXISTS', KEYS[18]) == 0
          and redis.call('EXISTS', KEYS[19]) == 0
          and redis.call('EXISTS', KEYS[22]) == 0
          and redis.call('EXISTS', KEYS[23]) == 0
          and redis.call('EXISTS', KEYS[24]) == 0
          and redis.call('EXISTS', KEYS[25]) == 0
          and redis.call('EXISTS', KEYS[26]) == 0
          and redis.call('EXISTS', KEYS[27]) == 0
          and redis.call('EXISTS', KEYS[28]) == 0
        if not empty then
          write_record()
        end
        local budget = KEYS[20]
        if not empty then budget = KEYS[5] end
        -- Count only admitted purges: a denial is O(1) work, and counting
        -- it would let a flood of fake vanishes saturate the window.
        local admitted = tonumber(redis.call('GET', budget) or '0')
        if admitted >= tonumber(ARGV[6]) then return 5 end
        -- A probe-empty account gets the record only at admission, still
        -- before the purge's walk: a fresh-key flood that is rate-denied
        -- writes no durable key at all — the sweep budget already bounds
        -- the records admitted purges create — and an account with no
        -- direct state has nothing a replayed pre-deletion write could
        -- rebuild while the deferral waits; the eventual admitted purge
        -- sweeps whatever the scan-reachable families do accumulate.
        if empty then
          write_record()
        end
        redis.call('INCR', budget)
        if admitted == 0 then redis.call('EXPIRE', budget, ARGV[5]) end
        redis.call('SET', KEYS[2], ARGV[3], 'EX', ARGV[1])
        return 0
    "#;
    let mut conn = pool
        .get()
        .await
        .map_err(|e| ServiceError::Internal(format!("Failed to get Redis connection: {}", e)))?;

    let hex = pubkey.to_hex();
    let code: i64 = redis::Script::new(GATE_SCRIPT)
        .key(format!("dedup:{}", event_id.to_hex()))
        .key(format!("{}{}", ACCOUNT_PURGE_INPROGRESS_PREFIX, hex))
        .key(build_user_tokens_key(pubkey))
        .key(account_purge_tombstone_key(pubkey))
        .key(ACCOUNT_PURGE_RATE_KEY)
        .key(format!("user_preferences:{}", hex))
        .key(format!("campaign_consent:{}", hex))
        .key(build_notify_subs_key(pubkey))
        .key(format!("{}{}", NOTIFY_WATCHERS_PREFIX, hex))
        .key(format!(
            "{}{}",
            crate::live_activity::store::OWNER_PREFIX,
            hex
        ))
        .key(build_notify_subs_ts_key(pubkey))
        .key(format!("{}{}", crate::activity::STATE_PREFIX, hex))
        .key(format!("{}{}", crate::activity::ACTIVE_PREFIX, hex))
        .key(format!("{}{}", crate::activity::SESSIONS_INDEX_PREFIX, hex))
        .key(format!("delivery_budget:{}", hex))
        .key(format!("delivery_dm_budget:{}", hex))
        .key(format!("delivery_generations:{}", hex))
        .key(format!("delivery_dm_generations:{}", hex))
        .key(build_author_video_claims_key(pubkey))
        .key(ACCOUNT_PURGE_SWEEP_RATE_KEY)
        .key(account_purge_vanish_at_key(pubkey))
        .key(build_notify_series_subs_key(pubkey))
        .key(crate::preferences::build_dm_ticket_hashes_key(&hex))
        .key(crate::preferences::build_dm_ticket_revoked_hashes_key(&hex))
        .key(crate::preferences::build_dm_ticket_limit_reached_key(&hex))
        .key(format!(
            "{}:{}",
            crate::notification_delivery::CONTACT_BUDGET_PREFIX,
            hex
        ))
        .key(format!(
            "{}:{}",
            crate::notification_delivery::CONTACT_GENERATIONS_PREFIX,
            hex
        ))
        .key(crate::mute_list::stamp_key(pubkey))
        .arg(lock_secs)
        .arg(claim_secs)
        .arg(event_id.to_hex())
        .arg(created_at)
        .arg(3600u64)
        .arg(rate_limit_per_hour)
        .invoke_async(&mut *conn)
        .await
        .map_err(ServiceError::Redis)?;

    account_purge_gate_outcome(code)
}

/// Records a completed purge: the deletion record raised to the Redis
/// server time the purge finished, the in-progress lock release, and —
/// last — the event's `dedup` completion claim, all in one script.
///
/// The record was already written when the purge started
/// (see [`gate_account_purge`], stamped with the vanish's publication
/// instant clamped to the then-current Redis time); completion raises it
/// to the finish time, keeping the higher value — the same max-write rule
/// the gate's own start write follows — so neither step can lower a
/// record a previous completion stamped.
/// It is never cleared: a write published after it applies because it
/// postdates the deletion — that is the restore path — while the account's
/// replayed pre-deletion history stays dropped.
///
/// The claim is written last so a failure partway through the script can
/// never claim the event without the protection the rest of the record
/// provides; a failure here still leaves the event unclaimed, so the next
/// replay re-runs the idempotent purge and re-records the completion.
pub async fn complete_account_purge(
    pool: &RedisPool,
    event_id: &EventId,
    pubkey: &PublicKey,
    claim_secs: u64,
) -> Result<()> {
    const COMPLETE_SCRIPT: &str = r#"
        local finished = redis.call('TIME')
        local recorded = redis.call('GET', KEYS[3])
        if (not recorded) or tonumber(recorded) < tonumber(finished[1]) then
          redis.call('SET', KEYS[3], finished[1])
        end
        if redis.call('GET', KEYS[2]) == ARGV[2] then
          redis.call('DEL', KEYS[2])
        end
        redis.call('SET', KEYS[1], '1', 'EX', ARGV[1])
    "#;
    let mut conn = pool
        .get()
        .await
        .map_err(|e| ServiceError::Internal(format!("Failed to get Redis connection: {}", e)))?;

    redis::Script::new(COMPLETE_SCRIPT)
        .key(format!("dedup:{}", event_id.to_hex()))
        .key(format!(
            "{}{}",
            ACCOUNT_PURGE_INPROGRESS_PREFIX,
            pubkey.to_hex()
        ))
        .key(account_purge_tombstone_key(pubkey))
        .arg(claim_secs)
        .arg(event_id.to_hex())
        .invoke_async::<()>(&mut *conn)
        .await
        .map_err(ServiceError::Redis)?;
    Ok(())
}

/// Abandons a failed purge: clears this replica's in-progress lock and leaves
/// the event unclaimed, so the next replay retries.
///
/// The lock is removed only while it still names this event, so a lock whose
/// TTL has already expired into a newer purge attempt is left alone. If the
/// release itself fails the lock still expires on its own.
pub async fn abandon_account_purge(
    pool: &RedisPool,
    event_id: &EventId,
    pubkey: &PublicKey,
) -> Result<()> {
    const ABANDON_SCRIPT: &str = r#"
        if redis.call('GET', KEYS[1]) == ARGV[1] then
          redis.call('DEL', KEYS[1])
        end
    "#;
    let mut conn = pool
        .get()
        .await
        .map_err(|e| ServiceError::Internal(format!("Failed to get Redis connection: {}", e)))?;

    redis::Script::new(ABANDON_SCRIPT)
        .key(format!(
            "{}{}",
            ACCOUNT_PURGE_INPROGRESS_PREFIX,
            pubkey.to_hex()
        ))
        .arg(event_id.to_hex())
        .invoke_async::<()>(&mut *conn)
        .await
        .map_err(ServiceError::Redis)?;
    Ok(())
}

/// Ownership token for a per-recipient event claim.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecipientEventClaim {
    key: String,
    value: String,
}

/// The outcome of claiming one `(event_id, recipient)` delivery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecipientEventClaimOutcome {
    /// The claim was taken; the caller owns it.
    Claimed(RecipientEventClaim),
    /// Another delivery already holds the claim.
    AlreadyClaimed,
    /// The recipient's account is deleted and has not re-registered. Nothing
    /// was written.
    DeletedAccount,
}

/// Claims one `(event_id, recipient)` delivery before it reaches FCM.
///
/// The claim and the coalescing writes behind it exist to suppress duplicate
/// pushes, and a recipient with no device tokens can never receive one — so
/// for a recipient whose deletion record stands and who holds no tokens, the
/// claim is refused inside the same atomic script that would take it. This is
/// what keeps a like, comment, or mention arriving after a purge from
/// recreating a per-recipient claim and a coalescing group that name the
/// deleted pubkey, state the purge has already walked past and — once the
/// vanish's own claim is complete — no later purge would remove. The refusal
/// is checked against the tokens, not the record alone, because the record
/// never expires: a re-registered account holds tokens and claims again
/// normally, so a restored account keeps receiving and deduplicating pushes.
pub async fn try_claim_recipient_event(
    pool: &RedisPool,
    event_id: &EventId,
    recipient: &PublicKey,
    ttl_seconds: u64,
) -> Result<RecipientEventClaimOutcome> {
    const CLAIM_SCRIPT: &str = r#"
        -- Deleted and not re-registered: no delivery state accumulates.
        if redis.call('EXISTS', KEYS[2]) == 0
           and redis.call('GET', KEYS[3])
        then
          return 2
        end
        if redis.call('SET', KEYS[1], ARGV[1], 'NX', 'EX', ARGV[2]) then
          return 1
        end
        return 0
    "#;
    let mut conn = pool
        .get()
        .await
        .map_err(|e| ServiceError::Internal(format!("Failed to get Redis connection: {}", e)))?;
    let claim = RecipientEventClaim {
        key: format!("dedup:{}:{}", event_id.to_hex(), recipient.to_hex()),
        value: Uuid::new_v4().to_string(),
    };
    let code: i64 = redis::Script::new(CLAIM_SCRIPT)
        .key(&claim.key)
        .key(build_user_tokens_key(recipient))
        .key(account_purge_tombstone_key(recipient))
        .arg(&claim.value)
        .arg(ttl_seconds)
        .invoke_async(&mut *conn)
        .await
        .map_err(ServiceError::Redis)?;

    Ok(match code {
        1 => RecipientEventClaimOutcome::Claimed(claim),
        2 => RecipientEventClaimOutcome::DeletedAccount,
        _ => RecipientEventClaimOutcome::AlreadyClaimed,
    })
}

/// Releases a claim only if it is still owned by this delivery attempt.
pub async fn release_recipient_event_claim(
    pool: &RedisPool,
    claim: &RecipientEventClaim,
) -> Result<bool> {
    const RELEASE_SCRIPT: &str = r#"
        if redis.call('GET', KEYS[1]) == ARGV[1] then
          return redis.call('DEL', KEYS[1])
        end
        return 0
    "#;
    let mut conn = pool
        .get()
        .await
        .map_err(|e| ServiceError::Internal(format!("Failed to get Redis connection: {}", e)))?;
    let released: i64 = redis::Script::new(RELEASE_SCRIPT)
        .key(&claim.key)
        .arg(&claim.value)
        .invoke_async(&mut *conn)
        .await
        .map_err(ServiceError::Redis)?;
    Ok(released == 1)
}

/// Deletes the per-recipient delivery claims that name `recipient`.
///
/// Part of the account-deletion purge. Claim keys carry the recipient as their
/// final colon-separated segment: `dedup:{event-id}:{recipient}`, plus the
/// video-coordinate shapes `dedup:{kind}:{type}:{owner}:{d-tag}:{recipient}`
/// and its legacy `{kind}:{owner}:{d-tag}:{recipient}` predecessor. The bare
/// `dedup:{event-id}` processing claims have no recipient segment and are
/// left alone — they are replay suppression for the events themselves and
/// name no account. The glob's `:` separator before the recipient is what
/// excludes them, so no key parsing is needed here.
pub async fn delete_recipient_delivery_claims(
    pool: &RedisPool,
    recipient: &PublicKey,
) -> Result<u64> {
    delete_keys_matching(pool, &format!("dedup:*:{}", recipient.to_hex())).await
}

/// Deletes the delivery claims where the deleted account is the *author*.
///
/// Part of the account-deletion purge. A video-coordinate claim names the
/// author as its `owner` segment and can live as long as the coordinate's
/// one-year TTL, so it is a per-pubkey identifier the account asked to have
/// forgotten.
///
/// Every claim written through [`record_video_coordinate_claim`] is indexed in
/// the `author_video_claims:{author}` ZSET as `"{event_created_at}:{claim_key}"`
/// scored by `expires_at`. This function scans that ZSET incrementally in
/// batches: expired entries are pruned, claims with
/// `event_created_at <= vanish_created_at` are deleted and `ZREM`'d, and
/// post-vanish claims (`event_created_at > vanish_created_at`) are preserved
/// even when the restored author holds no push tokens or watchers.
///
/// When `scan_legacy` is true (an un-restored account that held direct state in
/// Redis), a fallback scan over `dedup:*` also removes any pre-index claims in
/// both `dedup:{kind}:{type}:{owner}:{d-tag}:{recipient}` and legacy
/// `dedup:{kind}:{owner}:{d-tag}:{recipient}` shapes. Sweep-only fresh keys
/// with zero direct state pass `scan_legacy = false`, eliminating full-keyspace
/// `SCAN dedup:*` amplification from `account_purge:sweep_rate`.
///
/// The fallback carries two accepted residuals, both tested:
///
/// - A probe-empty account never runs it, so unindexed claims naming it as
///   author survive the purge and ride out the coordinate TTL. The skip is
///   what keeps a flood of vanish events from fresh keys off the keyspace
///   walk, and unindexed claims are pre-index-deployment data by
///   construction — the index is new, so a fresh key cannot have any.
/// - An unindexed claim key carries no created_at — the index member is
///   what carries the stamp — so the walk cannot date what it finds and
///   deletes the matching unindexed claims wholesale. An unindexed
///   post-vanish claim (an older replica writing a claim without the index
///   after the account restored) goes with them; the re-spam surface is one
///   new-post push per affected video, bounded by the claim TTL.
pub async fn delete_author_delivery_claims(
    pool: &RedisPool,
    author: &PublicKey,
    vanish_created_at: u64,
    scan_legacy: bool,
) -> Result<u64> {
    const DELETE_BATCH_SIZE: usize = 500;
    let hex = author.to_hex();
    let index_key = build_author_video_claims_key(author);
    let mut total_deleted = 0u64;

    let mut conn = pool
        .get()
        .await
        .map_err(|e| ServiceError::Internal(format!("Failed to get Redis connection: {}", e)))?;

    let (now_secs, _): (u64, u64) = redis::cmd("TIME")
        .query_async(&mut *conn)
        .await
        .map_err(ServiceError::Redis)?;

    // Walk the per-author ZSET incrementally via ZSCAN so large claim histories
    // are processed in bounded memory and concurrent post-vanish writes are
    // never clobbered by a whole-key DEL.
    let mut cursor: u64 = 0;
    loop {
        let (next_cursor, batch): (u64, Vec<(String, f64)>) = redis::cmd("ZSCAN")
            .arg(&index_key)
            .arg(cursor)
            .arg("COUNT")
            .arg(DELETE_BATCH_SIZE)
            .query_async(&mut *conn)
            .await
            .map_err(ServiceError::Redis)?;

        let mut claim_keys_to_delete: Vec<String> = Vec::new();
        let mut members_to_remove: Vec<String> = Vec::new();

        for (member, expires_at) in batch {
            if expires_at <= now_secs as f64 {
                members_to_remove.push(member);
                continue;
            }
            if let Some((created_str, claim_key)) = member.split_once(':') {
                let claim_created_at = created_str.parse::<u64>().unwrap_or(0);
                if claim_created_at <= vanish_created_at && is_author_video_claim(claim_key, &hex) {
                    claim_keys_to_delete.push(claim_key.to_string());
                    members_to_remove.push(member);
                }
            } else if is_author_video_claim(&member, &hex) {
                // Legacy un-timestamped member shape: remove only if it predates or has no timestamp.
                claim_keys_to_delete.push(member.clone());
                members_to_remove.push(member);
            }
        }

        for chunk in claim_keys_to_delete.chunks(DELETE_BATCH_SIZE) {
            let deleted: i64 = redis::cmd("DEL")
                .arg(chunk)
                .query_async(&mut *conn)
                .await
                .map_err(ServiceError::Redis)?;
            total_deleted += deleted.max(0) as u64;
        }
        for chunk in members_to_remove.chunks(DELETE_BATCH_SIZE) {
            let _: i64 = redis::cmd("ZREM")
                .arg(&index_key)
                .arg(chunk)
                .query_async(&mut *conn)
                .await
                .map_err(ServiceError::Redis)?;
        }

        cursor = next_cursor;
        if cursor == 0 {
            break;
        }
    }

    if !scan_legacy {
        return Ok(total_deleted);
    }

    // The legacy fallback is the only keyspace-wide `dedup:*` walk, and it
    // streams: each SCAN page is filtered to this author and deleted before
    // the next page is fetched, so a large keyspace never accumulates in
    // memory. An unindexed claim carries no created_at in its key — the
    // index member is what carries the stamp — so the sweep cannot date
    // what it finds and takes the unindexed claims wholesale; the residual
    // that leaves is spelled out in the function doc.
    drop(conn);
    total_deleted +=
        delete_keys_matching_if(pool, "dedup:*", |key| is_author_video_claim(key, &hex)).await?;
    Ok(total_deleted)
}

/// Whether a `dedup:` key is a video-coordinate claim naming `author_hex`
/// as the video's owner, in either the current or the legacy key shape.
///
/// Both coordinate shapes lead with the video's event kind, a short decimal
/// that a 64-hex event id never parses as — which is what separates them
/// from the `dedup:{event-id}` claim shapes. From there:
///
/// - Legacy `dedup:{kind}:{owner}:{d-tag}:{recipient}`: the owner is the
///   second segment.
/// - Current `dedup:{kind}:{type}:{owner}:{d-tag}:{recipient}`: the owner is
///   the third segment, and the second segment is the notification-type
///   word, never a 64-hex pubkey — the discriminator that keeps a legacy
///   key whose colon-bearing d-tag puts a pubkey-shaped piece in the third
///   position out of the current-shape branch.
fn is_author_video_claim(key: &str, author_hex: &str) -> bool {
    let Some(rest) = key.strip_prefix("dedup:") else {
        return false;
    };
    let mut segments = rest.split(':');
    let kind = match segments.next() {
        Some(kind) => kind,
        None => return false,
    };
    // A coordinate's first segment is the event kind; the other `dedup:`
    // shapes lead with a 64-hex event id, which never parses as u16.
    if kind.parse::<u16>().is_err() {
        return false;
    }
    let segments: Vec<&str> = segments.collect();
    if segments.first() == Some(&author_hex) {
        return true;
    }
    if segments.len() < 4 {
        return false;
    }
    if looks_like_pubkey_hex(segments[0]) {
        return false;
    }
    segments[1] == author_hex
}

/// A 64-character hex string — the shape of a pubkey segment, which no
/// notification-type word ever has.
fn looks_like_pubkey_hex(segment: &str) -> bool {
    segment.len() == 64 && segment.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Removes the account's orphaned device state: entries in the shared
/// per-token hashes that survived the purge's set walk because no
/// `user_tokens` membership pointed at them — a crashed registration, a
/// lost set, or state from before the purge existed.
///
/// Part of the account-deletion purge. `token_to_pubkey` is a field-per-token
/// hash shared by every account, so the orphan fields cannot be named
/// directly: the hash is walked once with `HSCAN`, the fields whose value is
/// this owner are collected, and each is removed from `token_to_pubkey` and
/// from every sibling per-token hash, plus the `stale_tokens` sweep. The
/// walk pages through the hash instead of loading it with one `HGETALL`, so
/// a shared hash grown by every account bounds the memory of any one step,
/// and the number of walks is bounded by the gate's hourly budgets.
///
/// A collected field is an orphan only if the owner's set no longer holds
/// the token and the mapping still names this owner, and both are re-checked
/// inside the same atomic script as the removal: the token walk above keeps
/// a token whose registration fence postdates the vanish — a restore — and
/// deleting such a token's shared mappings would strand a half-registered
/// device that no deregistration and no inactivity sweep can find (the set
/// membership would survive while the ownership mapping went). A token
/// re-registered to another owner between the walk and this script keeps
/// that owner's mapping and metadata the same way.
///
/// The walk keys off `token_to_pubkey` because that mapping is the only
/// attribution a token has: the registration fence names the raw token only
/// through its key, which is the blake3 of the token, so it cannot address
/// the sibling hashes' fields. No writer can produce a metadata-only orphan
/// — the mapping and the siblings are written by one atomic script — so such
/// an orphan exists only when the mapping alone was lost, and losing the
/// mapping loses the attribution with it; that residual is documented in the
/// account-deletion kept list.
pub async fn remove_orphan_device_state(pool: &RedisPool, owner: &PublicKey) -> Result<u64> {
    static REMOVE_ORPHAN_STATE_SCRIPT: LazyLock<Script> = LazyLock::new(|| {
        Script::new(
            r#"
            -- A token still in the owner's set is not an orphan: it is a
            -- restore the token walk kept, or a registration racing this
            -- cleanup, and deleting its shared mappings would strand a
            -- half-registered token that no deregistration or sweep can
            -- find. Both the set membership and the ownership are rechecked
            -- here, inside the same atomic script as the removal, because
            -- the walk above is not atomic with this step.
            local removed = 0
            for i = 2, #ARGV do
              local token = ARGV[i]
              if redis.call('SISMEMBER', KEYS[1], token) == 0
                 and redis.call('HGET', KEYS[2], token) == ARGV[1] then
                removed = removed + redis.call('HDEL', KEYS[2], token)
                removed = removed + redis.call('HDEL', KEYS[3], token)
                removed = removed + redis.call('HDEL', KEYS[4], token)
                removed = removed + redis.call('HDEL', KEYS[5], token)
                removed = removed + redis.call('HDEL', KEYS[6], token)
                removed = removed + redis.call('HDEL', KEYS[7], token)
                removed = removed + redis.call('ZREM', KEYS[8], token)
              end
            end
            return removed
            "#,
        )
    });

    let owner_hex = owner.to_hex();

    // `HSCAN` pages bound the memory of each roundtrip; the full walk still
    // covers the hash, the same O(total devices) cost class as the purge's
    // other keyspace scans, and the gate's budgets bound how often it runs.
    let mut orphans: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut cursor: u64 = 0;
    loop {
        let mut conn = pool.get().await.map_err(|e| {
            ServiceError::Internal(format!("Failed to get Redis connection: {}", e))
        })?;
        let (next, fields): (u64, Vec<String>) = redis::cmd("HSCAN")
            .arg(TOKEN_TO_PUBKEY_HASH)
            .arg(cursor)
            .arg("COUNT")
            .arg(512)
            .query_async(&mut *conn)
            .await
            .map_err(ServiceError::Redis)?;
        drop(conn);
        for pair in fields.chunks(2) {
            if pair.len() == 2 && pair[1] == owner_hex {
                orphans.insert(pair[0].clone());
            }
        }
        if next == 0 {
            break;
        }
        cursor = next;
    }
    if orphans.is_empty() {
        return Ok(0);
    }

    // One script per bounded chunk of tokens, so a shared hash grown by every
    // account never runs one unbounded blocking script.
    let tokens: Vec<String> = orphans.into_iter().collect();
    let mut removed = 0u64;
    for chunk in tokens.chunks(64) {
        let mut conn = pool.get().await.map_err(|e| {
            ServiceError::Internal(format!("Failed to get Redis connection: {}", e))
        })?;
        let mut invocation = REMOVE_ORPHAN_STATE_SCRIPT.prepare_invoke();
        invocation
            .key(build_user_tokens_key(owner))
            .key(TOKEN_TO_PUBKEY_HASH)
            .key(TOKEN_TIMEZONE_OFFSETS_HASH)
            .key(TOKEN_TIMEZONE_NAMES_HASH)
            .key(TOKEN_CAMPAIGN_TARGET_TYPES_HASH)
            .key(TOKEN_RELEASE_METADATA_HASH)
            .key(TOKEN_DM_ROUTING_OWNERS_HASH)
            .key(STALE_TOKENS_ZSET)
            .arg(&owner_hex);
        for token in chunk {
            invocation.arg(token);
        }
        let removed_in_chunk: i64 = invocation
            .invoke_async(&mut *conn)
            .await
            .map_err(ServiceError::Redis)?;
        drop(conn);
        removed += removed_in_chunk.max(0) as u64;
    }
    Ok(removed)
}

fn unix_time_millis() -> Result<u64> {
    let duration = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| ServiceError::Internal(format!("System clock is before Unix epoch: {}", e)))?;
    u64::try_from(duration.as_millis())
        .map_err(|_| ServiceError::Internal("Unix timestamp does not fit in u64".to_string()))
}

/// Serializes the tests that touch the shared durable fan-out queue
/// (`new_post_fanout_jobs`): every test that routes a real video event —
/// which enqueues a page — or that claims queue pages holds this lock,
/// because a page claimed by one test is a page another test's assertions
/// will never see, and a foreign page claimed in place of a test's own
/// moves that test's ordering — and its mock state — out from under it.
/// (The queue-mechanics tests in this module isolate themselves on a
/// separate Redis database instead and do not take the lock.)
#[cfg(test)]
pub(crate) static FANOUT_TEST_LOCK: std::sync::LazyLock<tokio::sync::Mutex<()>> =
    std::sync::LazyLock::new(|| tokio::sync::Mutex::new(()));

/// Atomically records an event's initial durable fan-out job once.
pub async fn enqueue_initial_fanout_job(
    pool: &RedisPool,
    event_id: &EventId,
    job: &str,
    marker_ttl_secs: u64,
) -> Result<bool> {
    const ENQUEUE_SCRIPT: &str = r#"
        if redis.call('EXISTS', KEYS[1]) == 1 then
          return 0
        end
        redis.call('ZADD', KEYS[2], ARGV[2], ARGV[3])
        redis.call('SET', KEYS[1], '1', 'EX', ARGV[1])
        return 1
    "#;
    let mut conn = pool
        .get()
        .await
        .map_err(|e| ServiceError::Internal(format!("Failed to get Redis connection: {}", e)))?;
    let enqueued: i64 = redis::Script::new(ENQUEUE_SCRIPT)
        .key(format!("fanout:enqueued:{}", event_id.to_hex()))
        .key(NEW_POST_FANOUT_JOBS_ZSET)
        .arg(marker_ttl_secs)
        .arg(unix_time_millis()?)
        .arg(job)
        .invoke_async(&mut *conn)
        .await
        .map_err(ServiceError::Redis)?;
    Ok(enqueued == 1)
}

/// Claims the oldest available fan-out job until its lease expires.
pub async fn claim_fanout_job(pool: &RedisPool, lease_secs: u64) -> Result<Option<String>> {
    const CLAIM_SCRIPT: &str = r#"
        local jobs = redis.call('ZRANGEBYSCORE', KEYS[1], '-inf', ARGV[1], 'LIMIT', 0, 1)
        if #jobs == 0 then
          return nil
        end
        redis.call('ZADD', KEYS[1], ARGV[2], jobs[1])
        return jobs[1]
    "#;
    let now = unix_time_millis()?;
    let lease_millis = lease_secs.saturating_mul(1000);
    let mut conn = pool
        .get()
        .await
        .map_err(|e| ServiceError::Internal(format!("Failed to get Redis connection: {}", e)))?;
    redis::Script::new(CLAIM_SCRIPT)
        .key(NEW_POST_FANOUT_JOBS_ZSET)
        .arg(now)
        .arg(now.saturating_add(lease_millis))
        .invoke_async(&mut *conn)
        .await
        .map_err(ServiceError::Redis)
}

/// Completes one page and atomically schedules its successor, if any.
///
/// Leases intentionally have no owner token. If a slow worker finishes after
/// its lease expired and another worker reclaimed the page, both may deliver
/// the page. The successor is inserted before the current member is removed, so
/// that race can duplicate work but cannot remove the only copy of the next page.
/// A stale worker can also reinsert a successor that another worker already
/// completed, resurrecting an earlier chain segment; that is still duplicate
/// work rather than page loss.
/// Recipient claims make the duplicate delivery harmless in the common case.
pub async fn complete_fanout_job(
    pool: &RedisPool,
    current_job: &str,
    next_job: Option<&str>,
) -> Result<()> {
    const COMPLETE_SCRIPT: &str = r#"
        if ARGV[2] ~= '' then
          redis.call('ZADD', KEYS[1], 'NX', ARGV[3], ARGV[2])
        end
        redis.call('ZREM', KEYS[1], ARGV[1])
        return 1
    "#;
    let mut conn = pool
        .get()
        .await
        .map_err(|e| ServiceError::Internal(format!("Failed to get Redis connection: {}", e)))?;
    redis::Script::new(COMPLETE_SCRIPT)
        .key(NEW_POST_FANOUT_JOBS_ZSET)
        .arg(current_job)
        .arg(next_job.unwrap_or_default())
        .arg(unix_time_millis()?)
        .invoke_async::<i64>(&mut *conn)
        .await
        .map_err(ServiceError::Redis)?;
    Ok(())
}

/// Makes the same leased fan-out job available again after a bounded delay.
pub async fn rescore_fanout_job(pool: &RedisPool, job: &str, delay_secs: u64) -> Result<()> {
    let available_at = unix_time_millis()?.saturating_add(delay_secs.saturating_mul(1000));
    let mut conn = pool
        .get()
        .await
        .map_err(|e| ServiceError::Internal(format!("Failed to get Redis connection: {}", e)))?;
    redis::cmd("ZADD")
        .arg(NEW_POST_FANOUT_JOBS_ZSET)
        .arg("XX")
        .arg(available_at)
        .arg(job)
        .query_async::<()>(&mut *conn)
        .await
        .map_err(ServiceError::Redis)
}

/// Atomically replaces a failed page with its next retry attempt.
pub async fn retry_fanout_job(
    pool: &RedisPool,
    current_job: &str,
    retry_job: &str,
    delay_secs: u64,
) -> Result<()> {
    const RETRY_SCRIPT: &str = r#"
        redis.call('ZADD', KEYS[1], ARGV[3], ARGV[2])
        redis.call('ZREM', KEYS[1], ARGV[1])
        return 1
    "#;
    let available_at = unix_time_millis()?.saturating_add(delay_secs.saturating_mul(1000));
    let mut conn = pool
        .get()
        .await
        .map_err(|e| ServiceError::Internal(format!("Failed to get Redis connection: {}", e)))?;
    redis::Script::new(RETRY_SCRIPT)
        .key(NEW_POST_FANOUT_JOBS_ZSET)
        .arg(current_job)
        .arg(retry_job)
        .arg(available_at)
        .invoke_async::<i64>(&mut *conn)
        .await
        .map_err(ServiceError::Redis)?;
    Ok(())
}

// =============================================================================
// Key-space walks (account purge support)
// =============================================================================

/// Deletes every key matching `pattern`, walking the keyspace with bounded
/// `SCAN` pages instead of `KEYS`.
///
/// `SCAN` covers every key that exists for the whole walk, but it is not
/// atomic: a matching key created mid-walk can be missed. The account-deletion
/// purge uses this after it has already torn down the account's registered
/// tokens, so the delivery paths that could still create such a key have
/// nothing left to deliver to and any straggler expires on its own TTL.
///
/// One pooled connection serves the whole walk, and each page is deleted
/// before the next cursor is requested, so a long keyspace never accumulates
/// in memory.
pub async fn delete_keys_matching(pool: &RedisPool, pattern: &str) -> Result<u64> {
    let mut conn = pool
        .get()
        .await
        .map_err(|e| ServiceError::Internal(format!("Failed to get Redis connection: {}", e)))?;

    let mut cursor: u64 = 0;
    let mut deleted: u64 = 0;
    loop {
        let (next_cursor, keys): (u64, Vec<String>) = redis::cmd("SCAN")
            .arg(cursor)
            .arg("MATCH")
            .arg(pattern)
            .arg("COUNT")
            .arg(PURGE_SCAN_COUNT)
            .query_async(&mut *conn)
            .await
            .map_err(ServiceError::Redis)?;

        if !keys.is_empty() {
            let removed: i64 = redis::cmd("DEL")
                .arg(&keys)
                .query_async(&mut *conn)
                .await
                .map_err(ServiceError::Redis)?;
            deleted += removed as u64;
        }

        if next_cursor == 0 {
            break;
        }
        cursor = next_cursor;
    }

    Ok(deleted)
}

/// Deletes the keys matching `pattern` that `doomed` accepts, streaming
/// `SCAN` pages like [`delete_keys_matching`].
///
/// The legacy author-claim fallback walks every `dedup:*` key but may only
/// delete the ones naming one author, so the filter rides inside the walk.
/// Collecting the matches first — as [`scan_keys_matching`] would — would
/// hold an unbounded slice of a large keyspace in memory before anything is
/// deleted, and any account whose purge reaches the walk can trigger it;
/// here each page is filtered and deleted before the next cursor is
/// requested, so no more than one `SCAN` page of keys is ever held.
pub async fn delete_keys_matching_if(
    pool: &RedisPool,
    pattern: &str,
    doomed: impl Fn(&str) -> bool,
) -> Result<u64> {
    let mut conn = pool
        .get()
        .await
        .map_err(|e| ServiceError::Internal(format!("Failed to get Redis connection: {}", e)))?;

    let mut cursor: u64 = 0;
    let mut deleted: u64 = 0;
    loop {
        let (next_cursor, keys): (u64, Vec<String>) = redis::cmd("SCAN")
            .arg(cursor)
            .arg("MATCH")
            .arg(pattern)
            .arg("COUNT")
            .arg(PURGE_SCAN_COUNT)
            .query_async(&mut *conn)
            .await
            .map_err(ServiceError::Redis)?;

        let matches: Vec<&String> = keys.iter().filter(|key| doomed(key)).collect();
        if !matches.is_empty() {
            let removed: i64 = redis::cmd("DEL")
                .arg(&matches)
                .query_async(&mut *conn)
                .await
                .map_err(ServiceError::Redis)?;
            deleted += removed.max(0) as u64;
        }

        if next_cursor == 0 {
            break;
        }
        cursor = next_cursor;
    }

    Ok(deleted)
}

/// Collects every key matching `pattern` without deleting anything.
///
/// Used where the caller needs the matched keys themselves — the coalescing
/// purge derives each group's `coalesce:due`/`coalesce:leases` member and HLL
/// key from the group key. The match is one account's key shape, so the
/// returned set stays small even though the walk covers the database.
pub async fn scan_keys_matching(pool: &RedisPool, pattern: &str) -> Result<Vec<String>> {
    let mut conn = pool
        .get()
        .await
        .map_err(|e| ServiceError::Internal(format!("Failed to get Redis connection: {}", e)))?;

    let mut cursor: u64 = 0;
    let mut matched: Vec<String> = Vec::new();
    loop {
        let (next_cursor, keys): (u64, Vec<String>) = redis::cmd("SCAN")
            .arg(cursor)
            .arg("MATCH")
            .arg(pattern)
            .arg("COUNT")
            .arg(PURGE_SCAN_COUNT)
            .query_async(&mut *conn)
            .await
            .map_err(ServiceError::Redis)?;

        matched.extend(keys);

        if next_cursor == 0 {
            break;
        }
        cursor = next_cursor;
    }

    Ok(matched)
}

// =============================================================================
// Notify Subscriptions ("bells")
// =============================================================================

/// Forward index: creators this subscriber has belled.
fn build_notify_subs_key(subscriber: &PublicKey) -> String {
    format!("notify_subs:{}", subscriber.to_hex())
}

/// `created_at:event_id` of the last applied notify-list event for this
/// subscriber. The id is carried so a `created_at` tie can resolve the way
/// NIP-01 resolves it, by lowest event id.
fn build_notify_subs_ts_key(subscriber: &PublicKey) -> String {
    format!("notify_subs_ts:{}", subscriber.to_hex())
}

/// Prefix of the reverse index. Kept as a prefix (not a built key) because the
/// Lua script below composes watcher keys from it.
const NOTIFY_WATCHERS_PREFIX: &str = "notify_watchers:";

/// Reverse index: subscribers watching this creator. The hot read path.
fn build_notify_watchers_key(creator: &PublicKey) -> String {
    format!("{}{}", NOTIFY_WATCHERS_PREFIX, creator.to_hex())
}

/// Forward index for series bells: the canonical `30005:<creator>:<d-tag>`
/// coordinates this subscriber has belled, the `a`-tag counterpart of
/// [`build_notify_subs_key`]'s `p`-tag set. One replaceable kind 30000
/// `d=notify` list carries both tag kinds, so both sets are applied at once
/// and the account purge removes them together under the same
/// ordering-stamp restore guard.
fn build_notify_series_subs_key(subscriber: &PublicKey) -> String {
    format!("notify_series_subs:{}", subscriber.to_hex())
}

/// Prefix of the series reverse index: one subscriber set per belled series,
/// keyed by the canonical `30005:<creator>:<d-tag>` coordinate the forward
/// set holds as a member. Kept as a prefix (not a built key) because the
/// Lua scripts below compose watcher keys from it; the episode fan-out's
/// paged reads go through [`build_notify_series_watchers_key`].
const NOTIFY_SERIES_WATCHERS_PREFIX: &str = "notify_series_watchers:";

/// Reverse index: subscribers watching this series. Read when an episode of it
/// is published.
fn build_notify_series_watchers_key(series: &SeriesCoordinate) -> String {
    format!("{}{}", NOTIFY_SERIES_WATCHERS_PREFIX, series.as_str())
}

/// Every series watcher set for a series `pubkey_hex` authored — the
/// account as a series *creator*, the series analogue of
/// `notify_watchers:{pubkey}`. No forward set of the account names these
/// keys, so the account-deletion purge reaches them by pattern: a hex
/// pubkey is fixed-length and carries no `:`, so the pattern cannot reach
/// another creator's series.
fn authored_series_watchers_pattern(pubkey_hex: &str) -> String {
    format!("{NOTIFY_SERIES_WATCHERS_PREFIX}30005:{pubkey_hex}:*")
}

/// Rate-limit window marker for one (subscriber, creator) pair.
pub fn build_notify_rate_key(subscriber: &PublicKey, creator: &PublicKey) -> String {
    format!("notify_rate:{}:{}", subscriber.to_hex(), creator.to_hex())
}

/// Diff-and-apply a replacement notify list that bells creators only.
///
/// Shorthand for [`replace_notify_list`] with no series: a list carrying only
/// `p` tags. Like any replacement, it clears series bells the subscriber held.
pub async fn replace_notify_subscriptions(
    pool: &RedisPool,
    subscriber: &PublicKey,
    creators: &[PublicKey],
    created_at: u64,
    event_id: &EventId,
) -> Result<bool> {
    replace_notify_list(pool, subscriber, creators, &[], created_at, event_id).await
}

/// Diff-and-apply a replacement notify list atomically.
///
/// The list holds two relations: creators (`p` tags, `notify_subs` and
/// `notify_watchers`) and series (`a` tags, `notify_series_subs` and
/// `notify_series_watchers`). Each pair is a forward and a reverse view of the
/// same relation and must move together, and both relations come from one
/// replaceable event, so one Lua script applies both diffs without interleaving
/// another revision. One `notify_subs_ts` stamp guards both and advances only
/// after both diffs finish.
///
/// The script re-checks the stored `created_at` internally: a relay can deliver
/// an older replacement after a newer one, and an advisory check in the caller
/// would still race. Returns `false` when the incoming event was rejected as
/// stale or duplicate, `true` when it was applied.
///
/// Ties on `created_at` resolve the way NIP-01 resolves them: "in case of
/// replaceable events with the same timestamp, the event with the lowest id
/// (first in lexical order) should be retained". Resolving by arrival order
/// instead would let this service and the relay hold permanently different
/// lists — a rebuild from relay history would then disagree with what we served
/// live. Note the direction: an incoming event with an *equal* timestamp wins
/// only when its id sorts *below* the stored one, which reads backwards from
/// "newer wins". An exact replay (same timestamp, same id) is allowed through
/// as an idempotent repair path for startup rebuilds.
///
/// `notify_subs_ts` therefore stores `created_at:event_id`. A bare integer left
/// by an earlier build is read as a timestamp with no known id, which can only
/// make the guard more conservative: ties against it are rejected, exactly as
/// they were before.
///
/// The script also consults the account-deletion record
/// (`account_purge:tombstone:{blake3(pubkey)}`, written when a vanish purge
/// starts and stamped with its completion; see `gate_account_purge`):
///
/// - A list published at or before the recorded deletion instant is dropped.
///   Notify lists are replayed from relay history on every startup and
///   refetched live on every reconnect, so without this the replay would
///   simply rebuild what the purge removed — the deleted account's own list
///   restoring `notify_subs` and its `notify_watchers` memberships, with
///   the purged `notify_subs_ts` no longer there to order against. The
///   record is the durable ordering guard a purge cannot leave behind in an
///   index it is deleting.
/// - A list published after the recorded instant can only be signed by a
///   live signer, so it applies: that is how a same-key account that
///   re-registered after deleting gets working bells again. The record is
///   deliberately not cleared — the account's replayed pre-deletion lists
///   stay dropped, and stale vanish events stay subsumed, so an old
///   deletion can never be re-run against the re-created state.
/// - A creator named on anyone's list is skipped while a record stands for
///   it *and predates the list* — and any reverse-index membership that a
///   pre-record list created is removed rather than merely left unwritten,
///   so a cross-replica race or a stale entry cannot leave
///   `notify_watchers:{deleted-pubkey}` surviving — and the creator is
///   dropped from the forward set, so a resurrection re-adds it as an
///   ordinary addition. A list published *after* the creator's recorded
///   deletion can only come from a live lister, so it applies: a restored
///   creator can be belled again by anyone, the same way it can restore its
///   own bells. This costs one `GET` per creator per apply inside the
///   script, the same order the unconditional re-assertion already costs;
///   the record keys arrive precomputed from the caller because Lua cannot
///   hash and the key never carries the raw pubkey. A belled series gets
///   the identical treatment through its creator: the coordinate names
///   `30005:<creator>:<d-tag>`, so the record checked is the series
///   creator's, and a replayed pre-deletion list cannot rebuild the series
///   bells of a deleted creator any more than it can rebuild
///   `notify_watchers` for one.
///
/// The atomicity is load-bearing because production runs more than one replica.
/// `try_claim_event` only prevents two replicas handling the *same* event; two
/// different list events from one subscriber can still land concurrently, and a
/// read-then-write would let the older one win. A single replica needs none of
/// this — its handler loop is sequential.
///
/// Atomic is not transactional, though: Redis runs the script without
/// interleaving anything else, but a script that dies partway through keeps the
/// writes it already made. So the write order holds one invariant at every
/// intermediate step — every `notify_watchers:{creator}` naming this subscriber
/// has `creator` in `notify_subs:{subscriber}`, and every
/// `notify_series_watchers:{coordinate}` naming this subscriber has
/// `coordinate` in `notify_series_subs:{subscriber}`. Removals clear the reverse
/// index before the forward one and additions write the forward index first,
/// which leaves a half-applied script with `notify_subs` a *superset* of the
/// true relation. The next list reconciles that, because removals are computed
/// from it.
///
/// The opposite skew does not recover, which is why the forward set is diffed
/// rather than `DEL`d and rebuilt. `notify_subs` is the only record of which
/// `notify_watchers:*` keys hold this subscriber, so once it is short, the
/// missing creators are unreachable: `previous` comes back without them, their
/// `SREM` is never issued, and the subscriber keeps getting pushes for a
/// creator they unbelled. Republishing the list they actually hold does not
/// help — only re-belling that exact creator and unbelling again would, which
/// is not something a user would think to do.
///
/// The series relation follows the same write order and the same recovery
/// argument, with `notify_series_subs` as its forward set.
///
/// `creators` and `series` must already be bounded by the caller
/// (`notify_list_max_creators`, `notify_list_max_series`): the script runs as
/// one blocking unit and Redis is single-threaded, so an unbounded list stalls
/// the instance for every user.
///
/// Not Redis Cluster safe: the script writes `notify_watchers:*` and
/// `notify_series_watchers:*` keys that are not declared in `KEYS`, because the
/// set of creators and series is only known from the event body. This
/// deployment uses single-instance Redis (see `docker-compose.yml`); moving to
/// Cluster requires resharding this into one call per slot or a hash-tagged
/// key layout.
pub async fn replace_notify_list(
    pool: &RedisPool,
    subscriber: &PublicKey,
    creators: &[PublicKey],
    series: &[SeriesCoordinate],
    created_at: u64,
    event_id: &EventId,
) -> Result<bool> {
    const REPLACE_SCRIPT: &str = r#"
        local incoming_at = tonumber(ARGV[1])
        local incoming_id = ARGV[4]

        -- The deletion record: the durable note that this signer's account
        -- was deleted, present from the moment a purge starts. A list
        -- published at or before the recorded instant must not rebuild what
        -- the purge removed, however often the relays replay it; a list
        -- published after it can only come from the signer being alive
        -- again, so it applies. The record deliberately stays either way:
        -- it keeps guarding the account's replayed pre-deletion history
        -- and keeps subsuming stale vanish events, so a deletion that
        -- already happened can never be re-run against state the signer
        -- re-created afterwards.
        local deleted_at = redis.call('GET', KEYS[3])
        if deleted_at then
          deleted_at = tonumber(deleted_at)
          if deleted_at and incoming_at <= deleted_at then
            return 0
          end
        end

        local stored = redis.call('GET', KEYS[2])
        if stored then
          -- `created_at:event_id`, or a bare integer written by an earlier
          -- build. An unparseable value is treated as absent rather than
          -- wedging the subscriber's list forever.
          local stored_at, stored_id = string.match(stored, '^(%d+):(%x+)$')
          if stored_at then
            stored_at = tonumber(stored_at)
          else
            stored_at = tonumber(stored)
            stored_id = nil
          end

          if stored_at then
            if stored_at > incoming_at then
              return 0
            end
            if stored_at == incoming_at then
              -- NIP-01 retains the lowest id on a tie, so the incoming event
              -- has to sort below the stored one, or be the exact same event
              -- replayed during a rebuild. With no stored id there is nothing
              -- to compare, so the tie stays rejected.
              if not stored_id or incoming_id > stored_id then
                return 0
              end
            end
          end
        end

        local subscriber = ARGV[3]
        local first_creator = 7
        local first_series = first_creator + 2 * tonumber(ARGV[6])

        -- Replace one relation: the forward set `forward_key` and the reverse
        -- sets `prefix .. member`, from the members in ARGV[from..to]. Each
        -- member arrives interleaved with the preimage of the deletion-record
        -- key of its author — the creator for a `p` tag, the series' creator
        -- for an `a` tag — because Lua cannot hash and the record key never
        -- carries the raw pubkey.
        local function apply(forward_key, prefix, from, to)
          local incoming = {}
          for i = from, to, 2 do
            incoming[ARGV[i]] = true
          end

          -- Drop the subscriber from members no longer on the list, reverse
          -- index first. Applying the difference rather than replacing the
          -- forward set wholesale is what keeps a half-applied script
          -- recoverable; see the ordering note in the function doc. An empty
          -- incoming list is legitimate (the user unbelled everything) and
          -- Redis drops the key once its last member is removed.
          local previous = redis.call('SMEMBERS', forward_key)
          for _, member in ipairs(previous) do
            if not incoming[member] then
              redis.call('SREM', prefix .. member, subscriber)
              redis.call('SREM', forward_key, member)
            end
          end

          -- Add the new ones, forward index first, for the same reason. Both
          -- writes are unconditional, and the second one is why: re-asserting
          -- the reverse entry for a member already on the forward set is
          -- exactly what lets an exact replay repair a reverse set that Redis
          -- lost while the forward set survived. Skipping either write when
          -- the member "is already applied" would take that repair away, and
          -- the forward `SADD` it would save is a no-op on a member anyway.
          --
          -- One exception: a member whose author's account was deleted
          -- *before this list was published*. Re-asserting would rebuild
          -- `notify_watchers:{deleted}` — or, one tag kind deeper,
          -- `notify_series_watchers` for a deleted creator's series — from
          -- any replay, so the member is kept out of the reverse index and
          -- dropped from the forward set while the record stands and predates
          -- the list. A list published *after* the recorded deletion can only
          -- come from a live lister naming someone they want bells from — a
          -- restored creator included, since the record is never cleared and a
          -- fresh list postdates it — so it applies as an ordinary addition.
          -- The reverse entry is removed on the drop, not just left
          -- unwritten: a membership that predates the record — a
          -- cross-replica purge racing this apply, or a Redis partial loss —
          -- must not survive either, or the deleted account's watcher sets
          -- would persist while every replay claims no list can rebuild them.
          for i = from, to, 2 do
            local member = ARGV[i]
            local author_recorded = redis.call('GET', ARGV[i+1])
            if author_recorded and incoming_at <= tonumber(author_recorded) then
              redis.call('SREM', prefix .. member, subscriber)
              redis.call('SREM', forward_key, member)
            else
              redis.call('SADD', forward_key, member)
              redis.call('SADD', prefix .. member, subscriber)
            end
          end
        end

        apply(KEYS[1], ARGV[2], first_creator, first_series - 1)
        apply(KEYS[4], ARGV[5], first_series, #ARGV)

        -- ARGV[1] verbatim rather than `incoming_at`, so the stored timestamp
        -- is the caller's decimal string and never Lua's float formatting.
        redis.call('SET', KEYS[2], ARGV[1] .. ':' .. incoming_id)
        return 1
    "#;

    let mut conn = pool
        .get()
        .await
        .map_err(|e| ServiceError::Internal(format!("Failed to get Redis connection: {}", e)))?;

    let script = redis::Script::new(REPLACE_SCRIPT);
    let mut invocation = script.prepare_invoke();
    invocation
        .key(build_notify_subs_key(subscriber))
        .key(build_notify_subs_ts_key(subscriber))
        .key(account_purge_tombstone_key(subscriber))
        .key(build_notify_series_subs_key(subscriber))
        .arg(created_at)
        .arg(NOTIFY_WATCHERS_PREFIX)
        .arg(subscriber.to_hex())
        .arg(event_id.to_hex())
        .arg(NOTIFY_SERIES_WATCHERS_PREFIX)
        .arg(creators.len());
    for creator in creators {
        invocation
            .arg(creator.to_hex())
            .arg(account_purge_tombstone_key(creator));
    }
    for coordinate in series {
        invocation
            .arg(coordinate.as_str())
            .arg(account_purge_tombstone_key(coordinate.creator()));
    }

    let applied: i64 = invocation
        .invoke_async(&mut *conn)
        .await
        .map_err(ServiceError::Redis)?;

    Ok(applied == 1)
}

/// What [`remove_notify_subscriptions`] removed, and what survived.
#[derive(Debug)]
pub struct NotifySubscriptionRemoval {
    /// Keys and reverse-index memberships actually removed, creator bells
    /// and series bells together.
    pub removed: u64,
    /// Whether any series watcher set the account authored still holds
    /// members after the sweep. Survivors are subscribers whose bell lists
    /// postdate the vanish, so the account is a restored series creator
    /// with a live audience — the series counterpart of what
    /// [`has_notify_watchers`] reports for creator bells, which the purge
    /// reads to preserve a restored author's delivery claims.
    pub authored_series_watchers_remain: bool,
}

/// Removes an account's bell subscriptions, every reverse-index entry, and
/// the account's own watcher set — for creators and for series alike.
///
/// Part of the account-deletion purge. `notify_subs:{subscriber}` is the only
/// record of which `notify_watchers:{creator}` sets hold this subscriber (see
/// `replace_notify_subscriptions`), so it is read before anything is deleted;
/// deleting it first would strand the memberships and the account would keep
/// receiving pushes for creators it no longer follows — or, once its tokens
/// are gone, leave those memberships behind for nothing.
///
/// The series bells are the same relation one tag kind deeper:
/// `notify_series_subs:{subscriber}` holds the canonical
/// `30005:<creator>:<d-tag>` coordinates the account belled, and each
/// coordinate names a `notify_series_watchers:{coordinate}` set holding this
/// subscriber. Both come from the same replaceable list as the `p` tags, so
/// both are removed under the same ordering-stamp restore guard, reverse
/// index first.
///
/// `notify_watchers:{subscriber}` — the deleted account as a *creator* — is
/// emptied of its pre-deletion audience: no new-post delivery can read the
/// account's own posts any more, and the members are other accounts' bell
/// choices rather than this account's data. The set is not undated, though:
/// each member's `notify_subs_ts` stamp dates that follower's current list,
/// and a list published after the vanish that names this creator — the
/// normal case being a follower re-belling a restored account — is newer
/// state a historical vanish fetched late must not delete. So the walk keeps
/// every follower whose list postdates the vanish and removes only those
/// whose list predates it (a follower with no stamp predates the stamp's
/// introduction and goes); Redis drops the set itself once the last member
/// leaves.
///
/// The watcher sets of series the account *authored* are swept with the same
/// member rule: each is keyed by its series coordinate rather than by the
/// account, so no forward set of the account names them and the caller's
/// pattern scan (`notify_series_watchers:30005:{pubkey}:*`) finds them. A
/// survivor there — a subscriber whose current list postdates the vanish —
/// marks a restored series creator with a live audience, and is reported back
/// so the purge can preserve the account's author-side delivery claims
/// exactly as surviving `notify_watchers` members do.
///
/// The account's own bell list is guarded the same way: a list whose
/// ordering stamp postdates the vanish is a restore, and its forward set,
/// its reverse-index memberships, its series bells and its stamp all stay.
///
/// The own-list half — forward sets, reverse-index memberships, rate
/// markers and the stamp — is one Lua script, and that atomicity is
/// load-bearing: a kind-30000 replacement landing between a plain
/// `SMEMBERS` and a pipeline could add creators after the read whose
/// `notify_watchers` memberships then survive the `DEL notify_subs` with no
/// forward index left to name them. Both forward sets are capped by
/// `notify_list_max_creators` and `notify_list_max_series`, so that
/// script's work is bounded by the list config.
///
/// The watcher-set sweeps cannot stay one script the same way: a creator's
/// audience is other accounts' bell choices, as large as the follower base
/// with no list-config cap, so one script over the whole set — an
/// `SMEMBERS` plus a `notify_subs_ts` read per member — would block the
/// single-threaded instance for as long as the audience is large, stalling
/// delivery and pushing the purge past Redis's busy-script threshold. The
/// account's own watcher set and each authored series watcher set are
/// swept page by page instead, `SSCAN` pages of
/// [`NOTIFY_PURGE_SWEEP_BATCH`] members and one script per page, the way
/// the new-post fan-out pages its reads (`get_notify_watchers_page`).
/// Each member's keep-or-remove decision and its removal stay inside that
/// per-page script, so a list apply naming the watched account — which
/// rewrites the member's stamp and re-adds the membership — either fully
/// precedes the page, and the fresh post-vanish stamp keeps the member, or
/// fully follows it, and the apply restores whatever the page removed.
/// A membership the pages never return is one a post-vanish apply created
/// mid-sweep — newer state the sweep must keep anyway — and pre-vanish
/// applies are dropped whole by the deletion record while the purge runs,
/// the same argument that covers the batch boundaries in
/// [`remove_account_tokens`]. The series watcher sets the account authored
/// arrive from the caller's scan, so one a concurrent list apply creates
/// is missed by this run — but the deletion record keeps pre-vanish lists
/// from re-adding members while the purge runs, and the next purge's scan
/// reaches whatever a post-record apply legitimately kept.
///
/// New-post rate markers are swept by pattern afterwards: the own-list
/// script can only name creators still on the forward set, and a marker
/// left from a creator the subscriber unbelled before the purge would
/// otherwise ride out its own TTL as one more per-pubkey key the purge
/// missed. A series bell rate-limits through the same per-(subscriber,
/// creator) marker — the coordinate's creator — so the same sweep covers
/// it.
///
/// As with `replace_notify_subscriptions`, the scripts write
/// `notify_watchers:*`, `notify_series_watchers:*` and `notify_subs_ts:*`
/// keys that are not declared in `KEYS`, so they are not Redis Cluster
/// safe; this deployment uses a single Redis instance.
///
/// Returns what the removal deleted, and whether any authored series
/// watcher set survived the sweep.
pub async fn remove_notify_subscriptions(
    pool: &RedisPool,
    subscriber: &PublicKey,
    vanish_created_at: u64,
) -> Result<NotifySubscriptionRemoval> {
    // The subscriber's own bells: forward sets, reverse-index memberships,
    // rate markers and the ordering stamp, kept or removed whole by the
    // list's stamp against the vanish. One script, because the forward
    // index is the only record of the reverse memberships (see the function
    // doc) and both sets are capped by the list config.
    static REMOVE_OWN_NOTIFY_LIST_SCRIPT: LazyLock<Script> = LazyLock::new(|| {
        Script::new(
            r#"
            -- A bell list's ordering stamp is `created_at:event_id`, with a
            -- bare timestamp left by an earlier build; only the timestamp
            -- matters here, as the instant of the last list apply.
            local function applied_at(stamp)
              if not stamp then return nil end
              local sep = string.find(stamp, ':')
              if sep then
                return tonumber(stamp:sub(1, sep - 1))
              end
              return tonumber(stamp)
            end

            -- The subscriber's own bell list is dated by its ordering
            -- stamp, and a list applied after the vanish is newer state: a
            -- historical vanish fetched after the account re-registered
            -- must not delete the restore. The check runs inside the same
            -- script as the removal, so a list racing the purge cannot be
            -- deleted out from under its own restore either way. A stamp
            -- from an earlier build is a bare timestamp with no event id,
            -- and a missing stamp predates the stamp's introduction; both
            -- are older state and safe to remove.
            local own_stamp = redis.call('GET', KEYS[2])
            local own_list_is_newer = false
            local own_applied_at = applied_at(own_stamp)
            if own_applied_at and own_applied_at > tonumber(ARGV[4]) then
              own_list_is_newer = true
            end
            local removed = 0
            if not own_list_is_newer then
              local creators = redis.call('SMEMBERS', KEYS[1])
              for _, creator in ipairs(creators) do
                removed = removed + redis.call('SREM', ARGV[2] .. creator, ARGV[1])
                redis.call('DEL', ARGV[3] .. ARGV[1] .. ':' .. creator)
              end
              -- The series bells ride the same replaceable list, so the
              -- same restore guard covers them: the forward set names the
              -- belled series coordinates, each of which keys a watcher
              -- set holding this subscriber. Reverse index first, then
              -- both forward sets and the stamp together, for the same
              -- half-applied-script reasons as the creator walk above.
              local series = redis.call('SMEMBERS', KEYS[3])
              for _, coordinate in ipairs(series) do
                removed = removed + redis.call('SREM', ARGV[6] .. coordinate, ARGV[1])
              end
              removed = removed + redis.call('DEL', KEYS[1], KEYS[2], KEYS[3])
            end
            return removed
            "#,
        )
    });

    let subscriber_hex = subscriber.to_hex();
    let mut removed_total: u64 = 0;

    {
        let mut conn = pool.get().await.map_err(|e| {
            ServiceError::Internal(format!("Failed to get Redis connection: {}", e))
        })?;
        let own_removed: i64 = REMOVE_OWN_NOTIFY_LIST_SCRIPT
            .prepare_invoke()
            .key(build_notify_subs_key(subscriber))
            .key(build_notify_subs_ts_key(subscriber))
            .key(build_notify_series_subs_key(subscriber))
            .arg(&subscriber_hex)
            .arg(NOTIFY_WATCHERS_PREFIX)
            .arg("notify_rate:")
            .arg(vanish_created_at)
            .arg("notify_subs_ts:")
            .arg(NOTIFY_SERIES_WATCHERS_PREFIX)
            .invoke_async(&mut *conn)
            .await
            .map_err(ServiceError::Redis)?;
        drop(conn);
        removed_total += own_removed.max(0) as u64;
    }

    // The account's own watcher set — the account as a creator — holds other
    // accounts' bell choices with no cap, so it is swept page by page rather
    // than loaded into one script.
    let watchers_key = format!("{}{}", NOTIFY_WATCHERS_PREFIX, subscriber_hex);
    let (watchers_removed, _) = sweep_watchers_set(pool, &watchers_key, vanish_created_at).await?;
    removed_total += watchers_removed;

    // The watcher sets of series the account authored have no forward set
    // naming their keys — each key holds the series coordinate, not the
    // account — so one bounded pattern scan finds them, and each is swept
    // with the same paged member rule. A surviving member is a subscriber
    // whose bell list postdates the vanish, so the set marks a restored
    // series creator with a live audience.
    let authored_series_keys =
        scan_keys_matching(pool, &authored_series_watchers_pattern(&subscriber_hex)).await?;
    let mut series_watchers_remain = false;
    for series_key in &authored_series_keys {
        let (swept, remaining) = sweep_watchers_set(pool, series_key, vanish_created_at).await?;
        removed_total += swept;
        if remaining > 0 {
            series_watchers_remain = true;
        }
    }

    // Strays from creators unbelled before the purge, on top of the
    // in-script removals above.
    let stray_rate_markers =
        scan_keys_matching(pool, &format!("notify_rate:{}:*", subscriber_hex)).await?;
    let mut swept = 0u64;
    if !stray_rate_markers.is_empty() {
        let mut conn = pool.get().await.map_err(|e| {
            ServiceError::Internal(format!("Failed to get Redis connection: {}", e))
        })?;
        let deleted: i64 = redis::cmd("DEL")
            .arg(stray_rate_markers)
            .query_async(&mut *conn)
            .await
            .map_err(ServiceError::Redis)?;
        swept = deleted.max(0) as u64;
    }

    Ok(NotifySubscriptionRemoval {
        removed: removed_total + swept,
        authored_series_watchers_remain: series_watchers_remain,
    })
}

/// Members per `SSCAN` page of the account purge's watcher-set sweeps.
///
/// A watcher set is other accounts' bell choices and has no cap a list
/// config could impose — a popular creator's audience is as large as its
/// follower base — so one whole-set Lua read would block the
/// single-threaded instance for the whole sweep and could push a big
/// audience past Redis's busy-script threshold, stalling every other
/// client with it. The sweep pages the set instead, the way the new-post
/// fan-out pages its reads; the page size matches the fan-out's configured
/// default so a sweep page never costs the instance more than what the hot
/// path already accepts per page.
const NOTIFY_PURGE_SWEEP_BATCH: usize = 1000;

/// Sweep one watcher set of the account purge page by page: keep every
/// member whose own bell list postdates the vanish — it re-belled a
/// restored account, which is newer state a historical vanish fetched late
/// must not delete — and remove the pre-deletion audience, a member with
/// no stamp included, since it predates the stamp's introduction.
///
/// Returns what the sweep removed, and how many members the set holds as
/// of the final page's script — for the account's own watcher set the
/// caller only wants the count of removals, and for a series the account
/// authored a nonzero remainder marks a restored series creator with a
/// live audience.
async fn sweep_watchers_set(
    pool: &RedisPool,
    key: &str,
    vanish_created_at: u64,
) -> Result<(u64, i64)> {
    // One page of a watcher-set sweep. Each member's keep-or-remove
    // decision and its removal stay in one atomic script: a list apply
    // naming the watched account rewrites the member's stamp and re-adds
    // the membership, so it either fully precedes this page — and the
    // fresh post-vanish stamp keeps the member — or fully follows it — and
    // the apply restores whatever this page removed. Paging the sweep
    // changes neither ordering.
    static SWEEP_WATCHERS_PAGE_SCRIPT: LazyLock<Script> = LazyLock::new(|| {
        Script::new(
            r#"
            -- A bell list's ordering stamp is `created_at:event_id`, with a
            -- bare timestamp left by an earlier build; only the timestamp
            -- matters here, as the instant of the last list apply.
            local function applied_at(stamp)
              if not stamp then return nil end
              local sep = string.find(stamp, ':')
              if sep then
                return tonumber(stamp:sub(1, sep - 1))
              end
              return tonumber(stamp)
            end

            local removed = 0
            for i = 3, #ARGV do
              local watcher = ARGV[i]
              local at = applied_at(redis.call('GET', ARGV[2] .. watcher))
              if not (at and at > tonumber(ARGV[1])) then
                removed = removed + redis.call('SREM', KEYS[1], watcher)
              end
            end
            -- The cardinality the caller reads as the sweep's remainder is
            -- taken in the same atomic script as the final page's removals,
            -- so it never counts a member the sweep already removed.
            return {removed, redis.call('SCARD', KEYS[1])}
            "#,
        )
    });

    let mut removed: u64 = 0;
    let mut remaining: i64 = 0;
    let mut cursor: u64 = 0;
    loop {
        let (next_cursor, members) =
            scan_members_page(pool, key, cursor, NOTIFY_PURGE_SWEEP_BATCH).await?;
        if !members.is_empty() {
            let mut conn = pool.get().await.map_err(|e| {
                ServiceError::Internal(format!("Failed to get Redis connection: {}", e))
            })?;
            let (page_removed, card): (i64, i64) = SWEEP_WATCHERS_PAGE_SCRIPT
                .prepare_invoke()
                .key(key)
                .arg(vanish_created_at)
                .arg("notify_subs_ts:")
                .arg(&members)
                .invoke_async(&mut *conn)
                .await
                .map_err(ServiceError::Redis)?;
            drop(conn);
            removed += page_removed.max(0) as u64;
            remaining = card.max(0);
        }

        if next_cursor == 0 {
            break;
        }
        cursor = next_cursor;
    }

    Ok((removed, remaining))
}

/// Read every subscriber watching `creator` in one `SMEMBERS`.
///
/// **Not the fan-out read.** Delivery pages with `get_notify_watchers_page`,
/// and the bell fallback asks `is_notify_watcher`; this is the unbounded read
/// both of those exist to keep off the hot path, and it has no caller in `src/`.
/// It survives as the whole-set assertion helper the notify-list tests are
/// written against. Do not reintroduce it into delivery.
///
/// Unparseable members are skipped with a warning rather than failing the whole
/// lookup, so one corrupt entry cannot block delivery to everyone else.
pub async fn get_notify_watchers(pool: &RedisPool, creator: &PublicKey) -> Result<Vec<PublicKey>> {
    let mut conn = pool
        .get()
        .await
        .map_err(|e| ServiceError::Internal(format!("Failed to get Redis connection: {}", e)))?;

    let members: Vec<String> = redis::cmd("SMEMBERS")
        .arg(build_notify_watchers_key(creator))
        .query_async(&mut *conn)
        .await
        .map_err(ServiceError::Redis)?;

    let mut watchers = Vec::with_capacity(members.len());
    for member in members {
        match PublicKey::from_hex(&member) {
            Ok(pubkey) => watchers.push(pubkey),
            Err(e) => tracing::warn!(
                creator = %creator.to_hex(),
                member = %member,
                error = %e,
                "Skipping unparseable notify watcher"
            ),
        }
    }

    Ok(watchers)
}

/// One page of subscribers watching a creator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotifyWatcherPage {
    pub watchers: Vec<PublicKey>,
    pub next_cursor: u64,
}

/// Read one SSCAN page of subscribers watching `creator`.
///
/// The video fan-out path loops over pages so each Redis read and delivery
/// batch stays bounded without dropping subscribers beyond a permanent cap.
/// Unparseable members are skipped with a warning rather than failing the page.
pub async fn get_notify_watchers_page(
    pool: &RedisPool,
    creator: &PublicKey,
    cursor: u64,
    count: usize,
) -> Result<NotifyWatcherPage> {
    scan_watchers_page(pool, build_notify_watchers_key(creator), cursor, count).await
}

/// Read one SSCAN page of subscribers watching `series`.
///
/// The episode stage of the same fan-out; see `get_notify_watchers_page`.
pub async fn get_series_watchers_page(
    pool: &RedisPool,
    series: &SeriesCoordinate,
    cursor: u64,
    count: usize,
) -> Result<NotifyWatcherPage> {
    scan_watchers_page(
        pool,
        build_notify_series_watchers_key(series),
        cursor,
        count,
    )
    .await
}

/// Read one raw `SSCAN` page of a set's members, unparsed.
///
/// The account purge sweeps the watcher sets and the device-token set with
/// this rather than a whole-set `SMEMBERS`: both are uncapped — a popular
/// creator's audience, an account's unbounded device fleet — and a
/// whole-set read hands one blocking reply as many members as the set
/// holds. The members stay raw strings because the purge's sweeps decide
/// per member with the member as written, so a corrupt entry the parsed
/// page read would skip is still swept instead of left behind. `count` is
/// the `SSCAN` hint, not a ceiling: Redis may return somewhat more per
/// page, and the caller bounds work per script call, not per reply.
async fn scan_members_page(
    pool: &RedisPool,
    key: &str,
    cursor: u64,
    count: usize,
) -> Result<(u64, Vec<String>)> {
    let mut conn = pool
        .get()
        .await
        .map_err(|e| ServiceError::Internal(format!("Failed to get Redis connection: {}", e)))?;

    redis::cmd("SSCAN")
        .arg(key)
        .arg(cursor)
        .arg("COUNT")
        .arg(count)
        .query_async(&mut *conn)
        .await
        .map_err(ServiceError::Redis)
}

async fn scan_watchers_page(
    pool: &RedisPool,
    key: String,
    cursor: u64,
    count: usize,
) -> Result<NotifyWatcherPage> {
    let (next_cursor, members) = scan_members_page(pool, &key, cursor, count).await?;

    let mut seen = HashSet::with_capacity(members.len());
    let mut watchers = Vec::with_capacity(members.len());
    for member in members {
        match PublicKey::from_hex(&member) {
            Ok(pubkey) => {
                if seen.insert(pubkey) {
                    watchers.push(pubkey);
                }
            }
            Err(e) => tracing::warn!(
                key = key.as_str(),
                member = member.as_str(),
                error = %e,
                "Skipping unparseable notify watcher"
            ),
        }
    }

    Ok(NotifyWatcherPage {
        watchers,
        next_cursor,
    })
}

/// Test whether `subscriber` watches `creator`.
///
/// The bell fallback checks membership per muted-mention recipient.
/// `SISMEMBER` avoids transferring the creator's entire watcher set.
/// Fan-out reads use `get_notify_watchers_page`.
pub async fn is_notify_watcher(
    pool: &RedisPool,
    creator: &PublicKey,
    subscriber: &PublicKey,
) -> Result<bool> {
    watcher_set_contains(pool, build_notify_watchers_key(creator), subscriber).await
}

/// Test whether `subscriber` watches `series`.
///
/// The series counterpart of `is_notify_watcher`, for the same bell fallback.
pub async fn is_series_watcher(
    pool: &RedisPool,
    series: &SeriesCoordinate,
    subscriber: &PublicKey,
) -> Result<bool> {
    watcher_set_contains(pool, build_notify_series_watchers_key(series), subscriber).await
}

async fn watcher_set_contains(
    pool: &RedisPool,
    key: String,
    subscriber: &PublicKey,
) -> Result<bool> {
    let mut conn = pool
        .get()
        .await
        .map_err(|e| ServiceError::Internal(format!("Failed to get Redis connection: {}", e)))?;

    redis::cmd("SISMEMBER")
        .arg(key)
        .arg(subscriber.to_hex())
        .query_async(&mut *conn)
        .await
        .map_err(ServiceError::Redis)
}

// =============================================================================
// Caching
// =============================================================================

/// Get a cached string value from Redis
pub async fn get_cached_string(pool: &RedisPool, key: &str) -> Result<Option<String>> {
    let mut conn = pool
        .get()
        .await
        .map_err(|e| ServiceError::Internal(format!("Failed to get Redis connection: {}", e)))?;

    let value: Option<String> = redis::cmd("GET")
        .arg(key)
        .query_async(&mut *conn)
        .await
        .map_err(ServiceError::Redis)?;

    Ok(value)
}

/// Set a cached string value in Redis with TTL
pub async fn set_cached_string(
    pool: &RedisPool,
    key: &str,
    value: &str,
    ttl_secs: u64,
) -> Result<()> {
    let mut conn = pool
        .get()
        .await
        .map_err(|e| ServiceError::Internal(format!("Failed to get Redis connection: {}", e)))?;

    redis::cmd("SETEX")
        .arg(key)
        .arg(ttl_secs)
        .arg(value)
        .query_async::<()>(&mut *conn)
        .await
        .map_err(ServiceError::Redis)?;

    Ok(())
}

/// Resolve an IANA zone at the delivery instant, including DST transitions.
pub fn timezone_offset_at(name: &str, now: i64) -> Option<i32> {
    use chrono::Offset;
    let timezone: chrono_tz::Tz = name.parse().ok()?;
    let instant = chrono::DateTime::from_timestamp(now, 0)?;
    Some(
        instant
            .with_timezone(&timezone)
            .offset()
            .fix()
            .local_minus_utc()
            / 60,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_build_user_tokens_key() {
        let pubkey =
            PublicKey::from_hex("0000000000000000000000000000000000000000000000000000000000000001")
                .unwrap();
        let key = build_user_tokens_key(&pubkey);
        assert!(key.starts_with("user_tokens:"));
        assert!(key.contains(&pubkey.to_hex()));
    }

    /// Segment-parsing regression for the author-claim walk: a glob like
    /// `dedup:*:*:{hex}:*` spans colons and would match a coordinate whose
    /// *d-tag* equals the pubkey, deleting another author's record.
    #[test]
    fn author_video_claims_match_only_the_owner_segment() {
        let author = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let other = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let recipient = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
        // The two shapes the walk must delete, owner in both positions.
        assert!(is_author_video_claim(
            &format!("dedup:34236:newPost:{author}:d-1:{recipient}"),
            author
        ));
        assert!(is_author_video_claim(
            &format!("dedup:34236:{author}:d-legacy:{recipient}"),
            author
        ));
        // A d-tag containing colons must not shift the owner position.
        assert!(is_author_video_claim(
            &format!("dedup:34236:newPost:{author}:d:with:colons:{recipient}"),
            author
        ));
        assert!(is_author_video_claim(
            &format!("dedup:34236:{author}:d:with:colons:{recipient}"),
            author
        ));
        // Another author's claim, either shape, stays.
        assert!(!is_author_video_claim(
            &format!("dedup:34236:newPost:{other}:d-1:{recipient}"),
            author
        ));
        assert!(!is_author_video_claim(
            &format!("dedup:34236:{other}:d-legacy:{recipient}"),
            author
        ));
        // The glob over-match this parser exists to close: a d-tag (or a
        // colon-split d-tag piece) equal to the deleted pubkey, on another
        // author's video.
        assert!(!is_author_video_claim(
            &format!("dedup:34236:newPost:{other}:{author}:{recipient}"),
            author
        ));
        assert!(!is_author_video_claim(
            &format!("dedup:34236:{other}:{author}:piece:{recipient}"),
            author
        ));
        // Claims that are not video coordinates at all: the deleted account
        // as recipient (the recipient walk owns those), and bare per-event
        // claims.
        assert!(!is_author_video_claim(
            &format!("dedup:34236:newPost:{other}:d-1:{author}"),
            author
        ));
        assert!(!is_author_video_claim(
            &format!("dedup:{recipient}:{author}"),
            author
        ));
        assert!(!is_author_video_claim(&format!("dedup:{author}"), author));
        assert!(!is_author_video_claim(
            &format!("dedup:34236:{other}:{author}"),
            author
        ));
        // Non-dedup keys never match.
        assert!(!is_author_video_claim(
            &format!("coalesce:disp:{author}:{recipient}"),
            author
        ));
    }

    #[test]
    fn pubkey_segment_shape_separates_type_words_from_pubkeys() {
        let hex64 = "a".repeat(64);
        assert!(looks_like_pubkey_hex(&hex64));
        assert!(looks_like_pubkey_hex(&"0".repeat(64)));
        for word in ["newPost", "mention", "like", "comment", "repost"] {
            assert!(
                !looks_like_pubkey_hex(word),
                "{word} must not parse as a pubkey"
            );
        }
        assert!(!looks_like_pubkey_hex(&hex64[..63]));
        assert!(!looks_like_pubkey_hex("zzzz"));
    }

    #[tokio::test]
    async fn durable_fanout_job_is_reclaimed_and_advances_atomically() {
        let base_url =
            std::env::var("REDIS_URL").unwrap_or_else(|_| "redis://localhost:6379".to_string());
        let Ok(mut redis_url) = url::Url::parse(&base_url) else {
            return;
        };
        // Keep the global production queue out of this lease-expiry test.
        redis_url.set_path("/14");
        let Ok(pool) = create_pool(redis_url.as_str(), 2).await else {
            return;
        };
        let Ok(mut conn) = pool.get().await else {
            return;
        };
        if redis::cmd("PING")
            .query_async::<String>(&mut *conn)
            .await
            .is_err()
        {
            return;
        }
        let event_id = EventId::all_zeros();
        redis::cmd("DEL")
            .arg(format!("fanout:enqueued:{}", event_id.to_hex()))
            .arg(NEW_POST_FANOUT_JOBS_ZSET)
            .query_async::<()>(&mut *conn)
            .await
            .unwrap();
        redis::cmd("SET")
            .arg(NEW_POST_FANOUT_JOBS_ZSET)
            .arg("wrong-type")
            .query_async::<()>(&mut *conn)
            .await
            .unwrap();
        drop(conn);

        let first_job = r#"{"event":"first","cursor":0}"#;
        let next_job = r#"{"event":"first","cursor":9}"#;
        assert!(
            enqueue_initial_fanout_job(&pool, &event_id, first_job, 60)
                .await
                .is_err(),
            "a broken queue must reject the enqueue"
        );
        let marker = get_cached_string(&pool, &format!("fanout:enqueued:{}", event_id.to_hex()))
            .await
            .unwrap();
        assert!(
            marker.is_none(),
            "a failed queue write must not consume the event's enqueue marker"
        );
        let mut conn = pool.get().await.unwrap();
        redis::cmd("DEL")
            .arg(NEW_POST_FANOUT_JOBS_ZSET)
            .query_async::<()>(&mut *conn)
            .await
            .unwrap();
        drop(conn);

        assert!(enqueue_initial_fanout_job(&pool, &event_id, first_job, 60)
            .await
            .unwrap());
        assert!(
            !enqueue_initial_fanout_job(&pool, &event_id, first_job, 60)
                .await
                .unwrap(),
            "an event replay must not enqueue a second initial page"
        );

        assert_eq!(
            claim_fanout_job(&pool, 1).await.unwrap().as_deref(),
            Some(first_job)
        );
        assert!(
            claim_fanout_job(&pool, 1).await.unwrap().is_none(),
            "a live lease prevents concurrent processing"
        );
        // The lease is the job's own score, compared against the clock at
        // claim time. Rescoring it to the present is exactly the state a
        // waited-out lease reaches, without sleeping through the second.
        rescore_fanout_job(&pool, first_job, 0).await.unwrap();
        assert_eq!(
            claim_fanout_job(&pool, 30).await.unwrap().as_deref(),
            Some(first_job),
            "a crashed worker's page becomes available after its lease"
        );
        rescore_fanout_job(&pool, first_job, 0).await.unwrap();
        assert_eq!(
            claim_fanout_job(&pool, 30).await.unwrap().as_deref(),
            Some(first_job),
            "graceful shutdown can release a page without waiting for lease expiry"
        );

        let retry_job = r#"{"event":"first","cursor":0,"attempt":1}"#;
        retry_fanout_job(&pool, first_job, retry_job, 0)
            .await
            .unwrap();
        let mut conn = pool.get().await.unwrap();
        let queued: usize = redis::cmd("ZCARD")
            .arg(NEW_POST_FANOUT_JOBS_ZSET)
            .query_async(&mut *conn)
            .await
            .unwrap();
        drop(conn);
        assert_eq!(queued, 1, "retry must remove the previous leased member");
        assert_eq!(
            claim_fanout_job(&pool, 30).await.unwrap().as_deref(),
            Some(retry_job),
            "retry atomically replaces the leased member with its persisted attempt"
        );

        complete_fanout_job(&pool, retry_job, Some(next_job))
            .await
            .unwrap();
        assert_eq!(
            claim_fanout_job(&pool, 30).await.unwrap().as_deref(),
            Some(next_job),
            "completion removes the current page and exposes its successor"
        );
        complete_fanout_job(&pool, next_job, None).await.unwrap();
        assert!(claim_fanout_job(&pool, 30).await.unwrap().is_none());

        let mut conn = pool.get().await.unwrap();
        redis::cmd("DEL")
            .arg(format!("fanout:enqueued:{}", event_id.to_hex()))
            .arg(NEW_POST_FANOUT_JOBS_ZSET)
            .query_async::<()>(&mut *conn)
            .await
            .unwrap();
    }
}
