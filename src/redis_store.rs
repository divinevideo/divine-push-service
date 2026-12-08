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
/// Ordering tombstones survive removal and cleanup within the replay window; their keys hash the token so
/// deregistration does not retain the token itself or device metadata.
pub(crate) async fn apply_device_registration(
    pool: &RedisPool,
    event: &nostr_sdk::Event,
    payload: &crate::crypto::TokenPayload,
    release: Option<&crate::release_eligibility::DeviceReleaseMetadata>,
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
    apply_ordered_device_control(pool, event, payload.token.trim(), Some(metadata)).await
}

/// Removes only the current owner's device, fencing delayed registrations.
pub(crate) async fn apply_device_deregistration(
    pool: &RedisPool,
    event: &nostr_sdk::Event,
    token: &str,
) -> Result<DeviceControlOutcome> {
    apply_ordered_device_control(pool, event, token, None).await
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
) -> Result<DeviceControlOutcome> {
    let now = Timestamp::now().as_secs();
    let at = event.created_at.as_secs();
    let horizon = crate::event_handler::REPLAY_HORIZON_SECS;
    let skew = crate::event_handler::CONTROL_EVENT_FUTURE_SKEW_SECS;
    if at > now.saturating_add(skew) || at < now.saturating_sub(horizon) {
        return Ok(DeviceControlOutcome::InvalidTimestamp);
    }
    let incoming = serde_json::json!({
        // Fixed-width decimal preserves the full u64 order in Lua without f64 rounding.
        "at": format!("{:020}", event.created_at.as_secs()),
        "id": event.id.to_hex(), "owner": event.pubkey.to_hex(),
        "now": now, "metadata": metadata, "expires_at": at + horizon + skew,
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
        .invoke_async(&mut *conn)
        .await
        .map_err(ServiceError::Redis)?;
    let other_owner = (!other_owner.is_empty()).then_some(other_owner);
    Ok(match code {
        1 => DeviceControlOutcome::Applied {
            previous_owner: other_owner,
        },
        2 => DeviceControlOutcome::NotOwner { owner: other_owner },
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

/// Ownership token for a per-recipient event claim.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecipientEventClaim {
    key: String,
    value: String,
}

/// Claims one `(event_id, recipient)` delivery before it reaches FCM.
pub async fn try_claim_recipient_event(
    pool: &RedisPool,
    event_id: &EventId,
    recipient: &PublicKey,
    ttl_seconds: u64,
) -> Result<Option<RecipientEventClaim>> {
    let mut conn = pool
        .get()
        .await
        .map_err(|e| ServiceError::Internal(format!("Failed to get Redis connection: {}", e)))?;
    let claim = RecipientEventClaim {
        key: format!("dedup:{}:{}", event_id.to_hex(), recipient.to_hex()),
        value: Uuid::new_v4().to_string(),
    };
    let result: Option<String> = redis::cmd("SET")
        .arg(&claim.key)
        .arg(&claim.value)
        .arg("NX")
        .arg("EX")
        .arg(ttl_seconds)
        .query_async(&mut *conn)
        .await
        .map_err(ServiceError::Redis)?;

    Ok(result.map(|_| claim))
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

fn unix_time_millis() -> Result<u64> {
    let duration = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| ServiceError::Internal(format!("System clock is before Unix epoch: {}", e)))?;
    u64::try_from(duration.as_millis())
        .map_err(|_| ServiceError::Internal("Unix timestamp does not fit in u64".to_string()))
}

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

/// Forward index: series this subscriber has belled, by coordinate.
fn build_notify_series_subs_key(subscriber: &PublicKey) -> String {
    format!("notify_series_subs:{}", subscriber.to_hex())
}

/// Prefix of the series reverse index, composed inside the Lua script like
/// `NOTIFY_WATCHERS_PREFIX`.
const NOTIFY_SERIES_WATCHERS_PREFIX: &str = "notify_series_watchers:";

/// Reverse index: subscribers watching this series. Read when an episode of it
/// is published.
fn build_notify_series_watchers_key(series: &SeriesCoordinate) -> String {
    format!("{}{}", NOTIFY_SERIES_WATCHERS_PREFIX, series.as_str())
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
/// has `creator` in `notify_subs:{subscriber}`. Removals clear the reverse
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
        local first_series = first_creator + tonumber(ARGV[6])

        -- Replace one relation: the forward set `forward_key` and the reverse
        -- sets `prefix .. member`, from the members in ARGV[from..to].
        local function apply(forward_key, prefix, from, to)
          local incoming = {}
          for i = from, to do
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
          for i = from, to do
            redis.call('SADD', forward_key, ARGV[i])
            redis.call('SADD', prefix .. ARGV[i], subscriber)
          end
        end

        apply(KEYS[1], ARGV[2], first_creator, first_series - 1)
        apply(KEYS[3], ARGV[5], first_series, #ARGV)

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
        .key(build_notify_series_subs_key(subscriber))
        .arg(created_at)
        .arg(NOTIFY_WATCHERS_PREFIX)
        .arg(subscriber.to_hex())
        .arg(event_id.to_hex())
        .arg(NOTIFY_SERIES_WATCHERS_PREFIX)
        .arg(creators.len());
    for creator in creators {
        invocation.arg(creator.to_hex());
    }
    for coordinate in series {
        invocation.arg(coordinate.as_str());
    }

    let applied: i64 = invocation
        .invoke_async(&mut *conn)
        .await
        .map_err(ServiceError::Redis)?;

    Ok(applied == 1)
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

async fn scan_watchers_page(
    pool: &RedisPool,
    key: String,
    cursor: u64,
    count: usize,
) -> Result<NotifyWatcherPage> {
    let mut conn = pool
        .get()
        .await
        .map_err(|e| ServiceError::Internal(format!("Failed to get Redis connection: {}", e)))?;

    let (next_cursor, members): (u64, Vec<String>) = redis::cmd("SSCAN")
        .arg(&key)
        .arg(cursor)
        .arg("COUNT")
        .arg(count)
        .query_async(&mut *conn)
        .await
        .map_err(ServiceError::Redis)?;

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
        tokio::time::sleep(Duration::from_millis(1100)).await;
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
