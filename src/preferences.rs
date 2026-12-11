//! User notification preferences management for diVine
//!
//! Preferences are stored as a list of event kinds the user wants notifications for.
//! This is more flexible than boolean fields and aligns with Nostr's kind-centric model.

use serde::{Deserialize, Serialize};

use crate::config::DefaultPreferences;
use crate::error::{Result, ServiceError};
use crate::redis_store::RedisPool;

/// How a person wants their pushes delivered, chosen in the app's
/// notification settings and carried in kind 3083 as `deliveryMode`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DeliveryMode {
    /// A push as soon as its event happens: no gap between pushes, no
    /// per-absence allowance, no quiet hours, and no like/repost coalescing.
    /// The default for every account that has not chosen otherwise.
    #[default]
    Instant,
    /// The visit-based interruption policy in `docs/notification-delivery.md`.
    Summarized,
}

impl DeliveryMode {
    /// Reads a mode from a 3083 payload leniently: anything but
    /// `"summarized"` is Instant, so an unknown value from a newer client
    /// cannot discard the rest of the snapshot.
    pub fn from_wire(value: Option<&str>) -> Self {
        match value {
            Some("summarized") => Self::Summarized,
            _ => Self::Instant,
        }
    }
}

/// User notification preferences - list of kinds to receive notifications for
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct UserPreferences {
    /// Event kinds the user wants to receive notifications for
    pub kinds: Vec<u16>,
    /// The person's delivery choice. Preferences stored before the choice
    /// existed have none and read as [`DeliveryMode::Instant`].
    #[serde(default, rename = "deliveryMode")]
    pub delivery_mode: DeliveryMode,
}

impl Default for UserPreferences {
    fn default() -> Self {
        Self {
            kinds: vec![
                1,     // Comment/mention category
                7,     // Reactions/likes
                16,    // Reposts
                1059,  // Direct messages from classified internal hooks
                30023, // Long-form content
                34236, // Videos from subscribed creators (new-post "bells")
            ],
            delivery_mode: DeliveryMode::Instant,
        }
    }
}

impl From<&DefaultPreferences> for UserPreferences {
    fn from(defaults: &DefaultPreferences) -> Self {
        Self {
            kinds: defaults.kinds.clone(),
            delivery_mode: DeliveryMode::Instant,
        }
    }
}

impl UserPreferences {
    /// Check if a specific kind is enabled
    pub fn is_kind_enabled(&self, kind: u16) -> bool {
        self.kinds.contains(&kind)
    }
}

/// Notification type enum for display purposes and kind mapping
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NotificationType {
    Like,
    Comment,
    Mention,
    Repost,
    /// A NIP-17 gift wrap addressed to the recipient.
    ///
    /// The wrapper reveals neither the real sender nor the message, so its push
    /// copy must remain generic.
    // Routed only from authenticated, classified internal delivery requests.
    DirectMessage,
    /// A creator the recipient subscribed to published a new video.
    ///
    /// Unlike every other variant this is not triggered by someone acting on the
    /// recipient's content, so its recipients come from the notify-list reverse
    /// index rather than the trigger event's `p` tags.
    NewPost,
}

impl NotificationType {
    /// Get the event kind this notification type corresponds to
    pub fn kind(&self) -> u16 {
        match self {
            NotificationType::Like => 7,
            // Kind 1 is the shared preference category for comments and mentions,
            // including notifications triggered by kinds 1111, 30023, and 34236.
            NotificationType::Comment | NotificationType::Mention => 1,
            NotificationType::Repost => 16,
            NotificationType::DirectMessage => 1059,
            // Distinct from Mention's kind 1 even though video mentions also
            // arrive on kind 34236 events, so the two toggle independently.
            NotificationType::NewPost => 34236,
        }
    }

    /// Check if this notification type is enabled for the user
    pub fn is_enabled(&self, prefs: &UserPreferences) -> bool {
        prefs.is_kind_enabled(self.kind())
    }

    /// Get a display name for the notification type
    pub fn display_name(&self) -> &'static str {
        match self {
            NotificationType::Like => "like",
            NotificationType::Comment => "comment",
            NotificationType::Mention => "mention",
            NotificationType::Repost => "repost",
            NotificationType::DirectMessage => "directMessage",
            NotificationType::NewPost => "newPost",
        }
    }

    /// The inverse of [`Self::display_name`], for durable state that stores the
    /// wire string rather than the enum.
    pub fn from_display_name(name: &str) -> Option<Self> {
        match name {
            "like" => Some(NotificationType::Like),
            "comment" => Some(NotificationType::Comment),
            "mention" => Some(NotificationType::Mention),
            "repost" => Some(NotificationType::Repost),
            "directMessage" => Some(NotificationType::DirectMessage),
            "newPost" => Some(NotificationType::NewPost),
            _ => None,
        }
    }
}

/// Redis key prefix for user preferences
const PREFERENCES_KEY_PREFIX: &str = "user_preferences:";
const CAMPAIGN_CONSENT_KEY_PREFIX: &str = "campaign_consent:";
/// Version stamp that orders a pubkey's preference events; written and read
/// atomically with the list it orders.
const PREFERENCE_VERSION_KEY_PREFIX: &str = "user_preference_version:";
const DM_TICKET_HASHES_KEY_PREFIX: &str = "dm_ticket_hashes:";
const DM_TICKET_REVOKED_HASHES_KEY_PREFIX: &str = "dm_ticket_revoked_hashes:";
const DM_TICKET_LIMIT_REACHED_KEY_PREFIX: &str = "dm_ticket_limit_reached:";
const DM_TICKET_HASHES_VERSION_KEY_PREFIX: &str = "dm_ticket_hashes_version:";
const DM_TICKET_REVOKED_HASHES_VERSION_KEY_PREFIX: &str = "dm_ticket_revoked_hashes_version:";

/// Build the Redis key for a user's preferences
pub fn build_preferences_key(pubkey: &str) -> String {
    format!("{}{}", PREFERENCES_KEY_PREFIX, pubkey)
}

fn build_preference_version_key(pubkey: &str) -> String {
    format!("{}{}", PREFERENCE_VERSION_KEY_PREFIX, pubkey)
}

fn build_campaign_consent_key(pubkey: &str) -> String {
    format!("{}{}", CAMPAIGN_CONSENT_KEY_PREFIX, pubkey)
}

/// Redis set of the account's registered DM ticket hashes.
///
/// Written only by [`apply_preference_event`], in the same script as the kind
/// list that carries DM consent, behind its own version stamp.
pub(crate) fn build_dm_ticket_hashes_key(pubkey: &str) -> String {
    format!("{DM_TICKET_HASHES_KEY_PREFIX}{pubkey}")
}

/// Redis set of the account's revoked DM ticket hashes (tombstones).
///
/// A hash in this set is never delivered, even while it is also registered.
/// Written only by [`apply_preference_event`], like the registered set.
pub(crate) fn build_dm_ticket_revoked_hashes_key(pubkey: &str) -> String {
    format!("{DM_TICKET_REVOKED_HASHES_KEY_PREFIX}{pubkey}")
}

/// Persistent account stop for contact DM alerts once the retained limit is reached.
pub(crate) fn build_dm_ticket_limit_reached_key(pubkey: &str) -> String {
    format!("{DM_TICKET_LIMIT_REACHED_KEY_PREFIX}{pubkey}")
}

/// Only an account's stored kind list can grant consent for a DM alert.
pub(crate) fn explicit_dm_consent(stored: Option<&str>) -> bool {
    stored
        .and_then(|value| serde_json::from_str::<UserPreferences>(value).ok())
        .is_some_and(|prefs| NotificationType::DirectMessage.is_enabled(&prefs))
}

/// Returns true only for an explicit campaign opt-in.
pub async fn campaign_consent_enabled(pool: &RedisPool, pubkey: &str) -> Result<bool> {
    use redis::AsyncCommands;

    let mut conn = pool
        .get()
        .await
        .map_err(|e| ServiceError::Internal(format!("Failed to get Redis connection: {}", e)))?;
    let value: Option<bool> = conn
        .get(build_campaign_consent_key(pubkey))
        .await
        .map_err(ServiceError::Redis)?;
    Ok(value.unwrap_or(false))
}

/// Which parts of a preference snapshot were applied.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct PreferenceWrite {
    /// The kind list and campaign consent.
    pub preferences: bool,
    /// The registered DM ticket hashes.
    pub dm_ticket_hashes: bool,
    /// The revoked DM ticket hashes.
    pub dm_ticket_revoked_hashes: bool,
    /// Registered hashes retained after applying this event.
    pub dm_ticket_hashes_count: u64,
    /// Monotonic revocations retained after applying this event.
    pub dm_ticket_revoked_hashes_count: u64,
    /// Eligible active hashes omitted by the registered-set cap.
    pub dm_ticket_hashes_overflow: u64,
}

impl PreferenceWrite {
    /// Whether any part of the snapshot was applied.
    pub(crate) fn any(self) -> bool {
        self.preferences || self.dm_ticket_hashes || self.dm_ticket_revoked_hashes
    }
}

/// Apply one signed preference snapshot in one atomic write, across both live
/// and bootstrap consumers.
///
/// Ordinary preferences and active registrations have independent ordering
/// stamps: a 20-digit `created_at` followed by the event id, with the lower id
/// winning a timestamp tie. Omitted groups do not advance their stamps.
///
/// Canonical revoked hashes accumulate regardless of event ordering. Their
/// newest observed stamp is metadata only, and an event dated beyond the
/// future-skew bound does not advance it. At the retained limit the account
/// permanently stops contact DM alerts; neither revocations nor that stop expire.
/// Active registrations are filtered against the retained union before their cap.
///
/// Omitted `kinds` preserves ordinary preferences, campaign consent and their
/// version. Campaign consent belongs to that group. The stored event applies
/// again when it arrives a second time, so when an older and a newer version
/// both apply it during a deploy, the newer one fills in a field the older one
/// dropped. [`crate::delivery_mode_repair`] fills it in for records stored
/// before the deploy. TODO(#110): drop the same-event reapply with that
/// module, once no version from before `deliveryMode` can run beside this one.
/// An explicit empty active list clears registrations; an empty revoked list
/// never removes evidence.
///
/// A snapshot published at or before the account's recorded deletion instant
/// is dropped whole — every group, the DM-ticket halves included — so relay
/// replays cannot rebuild what the account-deletion purge removed; a snapshot
/// published after it is a live signer's restore and applies. See
/// [`crate::account_purge`] and the deletion-record notes in
/// [`crate::redis_store`] for the record's lifecycle.
pub(crate) async fn apply_preference_event(
    pool: &RedisPool,
    event: &nostr_sdk::Event,
    prefs: Option<&UserPreferences>,
    campaigns_enabled: bool,
    dm_ticket_hashes: Option<&[String]>,
    dm_ticket_revoked_hashes: Option<&[String]>,
) -> Result<PreferenceWrite> {
    // A recorded deletion outranks a preference snapshot published before
    // it: a delayed delivery or relay replay landing after the purge would
    // otherwise rebuild the preference state the purge removed, and the
    // completed vanish's claim suppresses the only purge replay. The record
    // exists from the moment a purge starts, so a snapshot racing a running
    // purge is fenced too. A snapshot published *after* the recorded instant
    // can only come from the signer being alive again — it applies, and it
    // is the account's restore; the record deliberately stays, so the
    // account's replayed pre-deletion history stays dropped. The DM-ticket
    // halves ride the same fence: a replayed pre-deletion snapshot
    // re-registers no tickets and revokes nothing for an account that asked
    // to be forgotten.
    if crate::redis_store::gate_account_write(pool, &event.pubkey, event.created_at.as_secs())
        .await?
        == crate::redis_store::AccountWriteGate::DeletedAccount
    {
        tracing::debug!(
            event_id = %event.id, pubkey = %event.pubkey, created_at = %event.created_at,
            "Dropping preference update published before the account's recorded deletion"
        );
        return Ok(PreferenceWrite::default());
    }

    // A version's first 20 characters sort as an unsigned timestamp without
    // Lua's f64 rounding. Among events at the same second the lower event id
    // wins. ARGV[5] and ARGV[6] are the list lengths, -1 for an omitted list;
    // ARGV[7:8] hold the caps; ARGV[9] is 1 for an event dated beyond the
    // future-skew bound, whose stamp must not advance the revoked-list
    // metadata; active hashes follow, then revoked hashes.
    // The result carries an applied-group bitmask (1 preferences, 2 active,
    // 4 revoked), both retained counts and active overflow.
    static APPLY: std::sync::LazyLock<redis::Script> = std::sync::LazyLock::new(|| {
        redis::Script::new(
            r#"
            -- The deletion record, read inside the same script as the write:
            -- a snapshot that passed the handler's early gate before the
            -- purge started must still be dropped here, or it would land
            -- between the purge's walk and its completion and survive with
            -- no TTL. The record is never cleared, and a snapshot published
            -- after the recorded instant is a live signer's restore, so it
            -- applies. ARGV[1] is the zero-padded publication instant, so the
            -- record pads the same way to compare.
            local recorded = redis.call('GET', KEYS[9])
            if recorded then
                local padded = string.format('%020d', tonumber(recorded))
                if ARGV[1] <= padded then
                    return {0, 0, 0, 0}
                end
            end
            local stamp = ARGV[1] .. ARGV[2]
            local function newer(version)
                local old = redis.call('GET', version)
                if not old then return true end
                local old_at = old:sub(1, 20)
                return not (old_at > ARGV[1] or (old_at == ARGV[1] and old:sub(21) <= ARGV[2]))
            end
            local applied = 0
            -- The stored event applies again: during a deploy, an older version
            -- that did not know a field may have stored it first, without it.
            -- Stored whole already, it is neither written nor reported again.
            local again = redis.call('GET', KEYS[1]) == stamp
                and (redis.call('GET', KEYS[2]) ~= ARGV[3] or redis.call('GET', KEYS[3]) ~= ARGV[4])
            if ARGV[3] ~= '' and (newer(KEYS[1]) or again) then
                redis.call('MSET', KEYS[1], stamp, KEYS[2], ARGV[3], KEYS[3], ARGV[4])
                applied = 1
            end
            local active_count = tonumber(ARGV[5])
            local revoked_count = tonumber(ARGV[6])
            local active_cap = tonumber(ARGV[7])
            local revoked_cap = tonumber(ARGV[8])
            local active_start = 10
            local revoked_start = active_start + math.max(active_count, 0)
            local retained = redis.call('SCARD', KEYS[5])
            local limited = redis.call('EXISTS', KEYS[8]) == 1
            if retained >= revoked_cap then
                redis.call('SET', KEYS[8], 1)
                limited = true
            end
            if revoked_count >= 0 then
                local changed = false
                -- The newest stamp is metadata only; every valid revocation
                -- contributes regardless of this event's ordering.
                if ARGV[9] ~= '1' and newer(KEYS[7]) then
                    redis.call('SET', KEYS[7], stamp)
                    changed = true
                end
                if not limited then
                    for i = revoked_start, revoked_start + revoked_count - 1 do
                        local added = redis.call('SADD', KEYS[5], ARGV[i])
                        retained = retained + added
                        if added == 1 then changed = true end
                        if retained >= revoked_cap then
                            redis.call('SET', KEYS[8], 1)
                            limited = true
                            break
                        end
                    end
                end
                if changed then applied = applied + 4 end
            end
            redis.call('PERSIST', KEYS[5])
            if limited then redis.call('PERSIST', KEYS[8]) end
            local active_overflow = 0
            if active_count >= 0 and newer(KEYS[6]) then
                redis.call('SET', KEYS[6], stamp)
                redis.call('DEL', KEYS[4])
                local kept = 0
                if not limited then
                    for i = active_start, active_start + active_count - 1 do
                        if redis.call('SISMEMBER', KEYS[5], ARGV[i]) == 0 then
                            if kept < active_cap then
                                kept = kept + redis.call('SADD', KEYS[4], ARGV[i])
                            else
                                active_overflow = active_overflow + 1
                            end
                        end
                    end
                end
                applied = applied + 2
            end
            if limited then
                redis.call('DEL', KEYS[4])
            else
                -- Revocations also remove previously stored registrations
                -- when this event omits its active list or arrives late.
                redis.call('SDIFFSTORE', KEYS[4], KEYS[4], KEYS[5])
            end
            return {applied, redis.call('SCARD', KEYS[4]), retained, active_overflow}
        "#,
        )
    });
    let owner = event.pubkey.to_hex();
    // An empty argument marks an omitted ordinary-preference group. A real
    // serialized UserPreferences is always nonempty, including `kinds: []`.
    let json = prefs
        .map(serde_json::to_string)
        .transpose()
        .map_err(|e| ServiceError::Internal(format!("Failed to serialize preferences: {e}")))?
        .unwrap_or_default();
    let mut conn = pool
        .get()
        .await
        .map_err(|e| ServiceError::Internal(format!("Failed to get Redis connection: {e}")))?;
    let count = |list: Option<&[String]>| list.map_or(-1, |list| list.len() as i64);
    // A far-future event still contributes revocations, but its stamp would
    // otherwise sit above every correctly dated snapshot's.
    let far_future = event.created_at.as_secs()
        > nostr_sdk::Timestamp::now()
            .as_secs()
            .saturating_add(crate::event_handler::CONTROL_EVENT_FUTURE_SKEW_SECS);
    let mut invocation = APPLY.prepare_invoke();
    invocation
        .key(format!("user_preference_version:{owner}"))
        .key(build_preferences_key(&owner))
        .key(build_campaign_consent_key(&owner))
        .key(build_dm_ticket_hashes_key(&owner))
        .key(build_dm_ticket_revoked_hashes_key(&owner))
        .key(format!("{DM_TICKET_HASHES_VERSION_KEY_PREFIX}{owner}"))
        .key(format!(
            "{DM_TICKET_REVOKED_HASHES_VERSION_KEY_PREFIX}{owner}"
        ))
        .key(build_dm_ticket_limit_reached_key(&owner))
        .key(crate::redis_store::account_purge_tombstone_key(
            &event.pubkey,
        ))
        .arg(format!("{:020}", event.created_at.as_secs()))
        .arg(event.id.to_hex())
        .arg(json)
        .arg(campaigns_enabled)
        .arg(count(dm_ticket_hashes))
        .arg(count(dm_ticket_revoked_hashes))
        .arg(crate::dm_ticket::MAX_TICKET_HASHES)
        .arg(crate::dm_ticket::MAX_REVOKED_TICKET_HASHES)
        .arg(u8::from(far_future));
    for hash in dm_ticket_hashes
        .into_iter()
        .chain(dm_ticket_revoked_hashes)
        .flatten()
    {
        invocation.arg(hash);
    }
    let (applied, registered_count, revoked_count, active_overflow): (u8, u64, u64, u64) =
        invocation
            .invoke_async(&mut *conn)
            .await
            .map_err(ServiceError::Redis)?;
    Ok(PreferenceWrite {
        preferences: applied & 1 != 0,
        dm_ticket_hashes: applied & 2 != 0,
        dm_ticket_revoked_hashes: applied & 4 != 0,
        dm_ticket_hashes_count: registered_count,
        dm_ticket_revoked_hashes_count: revoked_count,
        dm_ticket_hashes_overflow: active_overflow,
    })
}

/// Stores notification kinds and campaign consent as one atomic preference update.
pub async fn set_user_preferences_with_campaign_consent(
    pool: &RedisPool,
    pubkey: &str,
    prefs: &UserPreferences,
    campaigns_enabled: bool,
) -> Result<()> {
    let mut conn = pool
        .get()
        .await
        .map_err(|e| ServiceError::Internal(format!("Failed to get Redis connection: {}", e)))?;
    let json = serde_json::to_string(prefs)
        .map_err(|e| ServiceError::Internal(format!("Failed to serialize preferences: {}", e)))?;

    redis::pipe()
        .atomic()
        .set(build_preferences_key(pubkey), json)
        .set(build_campaign_consent_key(pubkey), campaigns_enabled)
        .query_async::<()>(&mut *conn)
        .await
        .map_err(ServiceError::Redis)
}

/// Get user preferences from Redis, returning defaults if not set
pub async fn get_user_preferences(
    pool: &RedisPool,
    pubkey: &str,
    defaults: &DefaultPreferences,
) -> Result<UserPreferences> {
    use redis::AsyncCommands;

    let mut conn = pool
        .get()
        .await
        .map_err(|e| ServiceError::Internal(format!("Failed to get Redis connection: {}", e)))?;
    let key = build_preferences_key(pubkey);

    // Get JSON string from Redis
    let result: Option<String> = conn.get(&key).await.map_err(ServiceError::Redis)?;

    match result {
        Some(json_str) => {
            // Parse JSON into UserPreferences
            match serde_json::from_str(&json_str) {
                Ok(prefs) => Ok(prefs),
                Err(e) => {
                    tracing::warn!(
                        pubkey = pubkey,
                        error = %e,
                        "Failed to parse stored preferences, returning defaults"
                    );
                    Ok(UserPreferences::from(defaults))
                }
            }
        }
        None => Ok(UserPreferences::from(defaults)),
    }
}

/// The account's delivery choice, read from its stored preferences.
///
/// Instant when nothing is stored, when the stored preferences predate the
/// choice, and when they cannot be parsed, matching how
/// [`get_user_preferences`] falls back to defaults.
pub async fn get_delivery_mode(pool: &RedisPool, pubkey: &str) -> Result<DeliveryMode> {
    use redis::AsyncCommands;

    #[derive(Deserialize)]
    struct Stored {
        #[serde(default, rename = "deliveryMode")]
        delivery_mode: Option<String>,
    }

    let mut conn = pool
        .get()
        .await
        .map_err(|e| ServiceError::Internal(format!("Failed to get Redis connection: {}", e)))?;
    let stored: Option<String> = conn
        .get(build_preferences_key(pubkey))
        .await
        .map_err(ServiceError::Redis)?;
    Ok(DeliveryMode::from_wire(
        stored
            .and_then(|json| serde_json::from_str::<Stored>(&json).ok())
            .and_then(|stored| stored.delivery_mode)
            .as_deref(),
    ))
}

/// Set user preferences in Redis
pub async fn set_user_preferences(
    pool: &RedisPool,
    pubkey: &str,
    prefs: &UserPreferences,
) -> Result<()> {
    use redis::AsyncCommands;

    let mut conn = pool
        .get()
        .await
        .map_err(|e| ServiceError::Internal(format!("Failed to get Redis connection: {}", e)))?;
    let key = build_preferences_key(pubkey);

    // Serialize to JSON
    let json_str = serde_json::to_string(prefs)
        .map_err(|e| ServiceError::Internal(format!("Failed to serialize preferences: {}", e)))?;

    // Store in Redis (no expiration - preferences persist until deleted)
    let _: () = conn
        .set(&key, &json_str)
        .await
        .map_err(ServiceError::Redis)?;

    Ok(())
}

/// Deletes an account's stored preference state: the kind list, the version
/// stamp that orders its preference events, and the campaign consent flag.
///
/// Unconditional, whatever instant the version stamp carries: the callers —
/// tests cleaning up between cases, and any tooling with no publication
/// instant to honor — want the state gone. The account-deletion purge
/// instead keeps a snapshot published after the vanish, through
/// [`delete_user_preferences_before`].
pub async fn delete_user_preferences(pool: &RedisPool, pubkey: &str) -> Result<()> {
    let mut conn = pool
        .get()
        .await
        .map_err(|e| ServiceError::Internal(format!("Failed to get Redis connection: {}", e)))?;

    let _: i64 = redis::cmd("DEL")
        .arg(build_preference_version_key(pubkey))
        .arg(build_preferences_key(pubkey))
        .arg(build_campaign_consent_key(pubkey))
        .query_async(&mut *conn)
        .await
        .map_err(ServiceError::Redis)?;

    Ok(())
}

/// Deletes an account's stored preference state for the account-deletion
/// purge: the kind list, the version stamp that orders its preference
/// events, the campaign consent flag, and the DM push-ticket state — the
/// active registrations, the monotonic revocations with their permanent
/// contact stop, and both halves' ordering stamps.
///
/// Part of the account-deletion purge. Returns the number of keys removed.
/// Each family keeps its own restore guard, dated by the first twenty
/// characters of its ordering stamp: a snapshot published after the vanish
/// is newer state, and a historical vanish fetched after the account
/// re-registered must not delete the restore. The revoked set and the
/// limit flag follow the revoked stamp as one family — the permanent stop
/// never expires on its own, so it goes with the evidence behind it, and a
/// re-registered account's fresh revocations set it again at the cap.
pub async fn delete_user_preferences_before(
    pool: &RedisPool,
    pubkey: &str,
    vanish_created_at: u64,
) -> Result<u64> {
    static DELETE_SCRIPT: std::sync::LazyLock<redis::Script> = std::sync::LazyLock::new(|| {
        redis::Script::new(
            r#"
            -- Every family here is dated by the first twenty characters of
            -- its ordering stamp, the zero-padded publication instant of the
            -- snapshot that last applied it. A stamp that postdates the
            -- vanish marks newer state — a historical vanish fetched after
            -- the account re-registered must not delete the restore — and a
            -- missing stamp predates the stamp's introduction and goes.
            local function predates(stamp_key)
              local stamp = redis.call('GET', stamp_key)
              if not stamp then return true end
              local applied_at = tonumber(stamp:sub(1, 20))
              return not (applied_at and applied_at > tonumber(ARGV[1]))
            end
            local deleted = 0
            if predates(KEYS[1]) then
              -- The kind list, the campaign consent and their stamp are one
              -- family: the version key is removed with the state it orders.
              deleted = deleted + redis.call('DEL', KEYS[1], KEYS[2], KEYS[3])
            end
            if predates(KEYS[5]) then
              -- Active ticket registrations and their stamp.
              deleted = deleted + redis.call('DEL', KEYS[4], KEYS[5])
            end
            if predates(KEYS[7]) then
              -- Monotonic revocations, their stamp, and the permanent
              -- contact stop the retained revocations set.
              deleted = deleted + redis.call('DEL', KEYS[6], KEYS[7], KEYS[8])
            end
            return deleted
            "#,
        )
    });

    let mut conn = pool
        .get()
        .await
        .map_err(|e| ServiceError::Internal(format!("Failed to get Redis connection: {}", e)))?;

    let deleted: i64 = DELETE_SCRIPT
        .key(build_preference_version_key(pubkey))
        .key(build_preferences_key(pubkey))
        .key(build_campaign_consent_key(pubkey))
        .key(build_dm_ticket_hashes_key(pubkey))
        .key(format!("{DM_TICKET_HASHES_VERSION_KEY_PREFIX}{pubkey}"))
        .key(build_dm_ticket_revoked_hashes_key(pubkey))
        .key(format!(
            "{DM_TICKET_REVOKED_HASHES_VERSION_KEY_PREFIX}{pubkey}"
        ))
        .key(build_dm_ticket_limit_reached_key(pubkey))
        .arg(vanish_created_at)
        .invoke_async(&mut *conn)
        .await
        .map_err(ServiceError::Redis)?;

    Ok(deleted.max(0) as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_preferences() {
        let prefs = UserPreferences::default();
        assert!(prefs.kinds.contains(&1));
        assert!(!prefs.kinds.contains(&3));
        assert!(prefs.kinds.contains(&7));
        assert!(prefs.kinds.contains(&16));
        assert!(prefs.kinds.contains(&1059));
        assert!(prefs.kinds.contains(&30023));
    }

    #[test]
    fn test_notification_type_kind_mapping() {
        assert_eq!(NotificationType::Like.kind(), 7);
        assert_eq!(NotificationType::Comment.kind(), 1);
        assert_eq!(NotificationType::Mention.kind(), 1);
        assert_eq!(NotificationType::Repost.kind(), 16);
        assert_eq!(NotificationType::DirectMessage.kind(), 1059);
    }

    #[test]
    fn test_notification_type_enabled() {
        // All kinds enabled
        let prefs = UserPreferences::default();
        assert!(NotificationType::Like.is_enabled(&prefs));
        assert!(NotificationType::Comment.is_enabled(&prefs));
        assert!(NotificationType::Mention.is_enabled(&prefs));
        assert!(NotificationType::DirectMessage.is_enabled(&prefs));

        // Only kind 7 enabled
        let prefs = UserPreferences {
            kinds: vec![7],
            ..Default::default()
        };
        assert!(NotificationType::Like.is_enabled(&prefs));
        assert!(!NotificationType::Comment.is_enabled(&prefs));
        assert!(!NotificationType::Mention.is_enabled(&prefs));
        assert!(!NotificationType::DirectMessage.is_enabled(&prefs));
    }

    #[test]
    fn test_comment_and_mention_share_kind() {
        // Both Comment and Mention are kind 1, so enabling/disabling kind 1 affects both
        let prefs_with_1 = UserPreferences {
            kinds: vec![1, 7],
            ..Default::default()
        };
        assert!(NotificationType::Comment.is_enabled(&prefs_with_1));
        assert!(NotificationType::Mention.is_enabled(&prefs_with_1));

        let prefs_without_1 = UserPreferences {
            kinds: vec![7, 16],
            ..Default::default()
        };
        assert!(!NotificationType::Comment.is_enabled(&prefs_without_1));
        assert!(!NotificationType::Mention.is_enabled(&prefs_without_1));
    }

    #[test]
    fn test_new_post_kind_is_video_kind() {
        assert_eq!(NotificationType::NewPost.kind(), 34236);
    }

    #[test]
    fn test_direct_message_preference_uses_gift_wrap_kind() {
        let enabled = UserPreferences {
            kinds: vec![1059],
            ..Default::default()
        };
        let disabled = UserPreferences {
            kinds: vec![1, 7, 16],
            ..Default::default()
        };

        assert!(NotificationType::DirectMessage.is_enabled(&enabled));
        assert!(!NotificationType::DirectMessage.is_enabled(&disabled));
        assert_eq!(
            NotificationType::DirectMessage.display_name(),
            "directMessage"
        );
    }

    #[test]
    fn test_new_post_display_name_is_wire_contract() {
        // divine-mobile matches this exact string in notificationKindFromPushType.
        assert_eq!(NotificationType::NewPost.display_name(), "newPost");
    }

    #[test]
    fn test_new_post_disabled_when_prefs_omit_video_kind() {
        let prefs = UserPreferences {
            kinds: vec![1, 7, 16, 30023],
            ..Default::default()
        };
        assert!(!NotificationType::NewPost.is_enabled(&prefs));
    }

    #[test]
    fn test_new_post_enabled_under_shipped_defaults() {
        let prefs = UserPreferences::default();
        assert!(NotificationType::NewPost.is_enabled(&prefs));
    }

    #[test]
    fn test_new_post_and_mention_toggle_independently() {
        // Mention is kind 1, NewPost is 34236, so a user can mute new-post
        // pushes without muting video mentions.
        let only_mentions = UserPreferences {
            kinds: vec![1],
            ..Default::default()
        };
        assert!(NotificationType::Mention.is_enabled(&only_mentions));
        assert!(!NotificationType::NewPost.is_enabled(&only_mentions));

        let only_new_posts = UserPreferences {
            kinds: vec![34236],
            ..Default::default()
        };
        assert!(!NotificationType::Mention.is_enabled(&only_new_posts));
        assert!(NotificationType::NewPost.is_enabled(&only_new_posts));
    }

    #[test]
    fn test_build_preferences_key() {
        let key = build_preferences_key("abc123");
        assert_eq!(key, "user_preferences:abc123");
    }

    #[test]
    fn test_is_kind_enabled() {
        let prefs = UserPreferences {
            kinds: vec![1, 7, 30023],
            ..Default::default()
        };
        assert!(prefs.is_kind_enabled(1));
        assert!(prefs.is_kind_enabled(7));
        assert!(prefs.is_kind_enabled(30023));
        assert!(!prefs.is_kind_enabled(3));
        assert!(!prefs.is_kind_enabled(16));
    }

    #[test]
    fn test_serialization_roundtrip() {
        let prefs = UserPreferences {
            kinds: vec![1, 7, 16],
            ..Default::default()
        };
        let json = serde_json::to_string(&prefs).unwrap();
        let parsed: UserPreferences = serde_json::from_str(&json).unwrap();
        assert_eq!(prefs, parsed);
    }
}
