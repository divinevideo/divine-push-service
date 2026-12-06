//! User notification preferences management for diVine
//!
//! Preferences are stored as a list of event kinds the user wants notifications for.
//! This is more flexible than boolean fields and aligns with Nostr's kind-centric model.

use serde::{Deserialize, Serialize};

use crate::config::DefaultPreferences;
use crate::error::{Result, ServiceError};
use crate::redis_store::RedisPool;

/// User notification preferences - list of kinds to receive notifications for
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct UserPreferences {
    /// Event kinds the user wants to receive notifications for
    pub kinds: Vec<u16>,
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
        }
    }
}

impl From<&DefaultPreferences> for UserPreferences {
    fn from(defaults: &DefaultPreferences) -> Self {
        Self {
            kinds: defaults.kinds.clone(),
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
const DM_TICKET_HASHES_KEY_PREFIX: &str = "dm_ticket_hashes:";
const DM_TICKET_REVOKED_HASHES_KEY_PREFIX: &str = "dm_ticket_revoked_hashes:";

/// Build the Redis key for a user's preferences
pub fn build_preferences_key(pubkey: &str) -> String {
    format!("{}{}", PREFERENCES_KEY_PREFIX, pubkey)
}

fn build_campaign_consent_key(pubkey: &str) -> String {
    format!("{}{}", CAMPAIGN_CONSENT_KEY_PREFIX, pubkey)
}

/// Redis set of the account's registered DM ticket hashes.
///
/// Written only by [`apply_preference_event`], in the same script and behind
/// the same version guard as the kind list that carries DM consent.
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

/// Apply one signed preference snapshot. The event order, both kinds of
/// consent and the DM ticket sets advance in one write, across both live and
/// bootstrap consumers.
///
/// Each ticket list replaces its stored set only when the snapshot carries it.
/// `None` (the key was omitted) keeps the stored set, so an ordinary
/// preference change does not drop a registration or a tombstone. An empty
/// list clears the set.
pub(crate) async fn apply_preference_event(
    pool: &RedisPool,
    event: &nostr_sdk::Event,
    prefs: &UserPreferences,
    campaigns_enabled: bool,
    dm_ticket_hashes: Option<&[String]>,
    dm_ticket_revoked_hashes: Option<&[String]>,
) -> Result<bool> {
    // The first 20 characters sort as an unsigned timestamp without Lua's
    // f64 rounding. Among events at the same second the lower event id wins.
    // ARGV[5] and ARGV[6] are the list lengths, -1 for an omitted list; the
    // registered hashes follow, then the revoked ones.
    static REPLACE: std::sync::LazyLock<redis::Script> = std::sync::LazyLock::new(|| {
        redis::Script::new(
            r#"
            local old = redis.call('GET', KEYS[1])
            if old then
                local old_at = old:sub(1, 20)
                if old_at > ARGV[1] or (old_at == ARGV[1] and old:sub(21) <= ARGV[2]) then
                    return 0
                end
            end
            redis.call('MSET', KEYS[1], ARGV[1] .. ARGV[2], KEYS[2], ARGV[3], KEYS[3], ARGV[4])
            local cursor = 7
            local function replace(key, count)
                if count < 0 then
                    return
                end
                redis.call('DEL', key)
                if count > 0 then
                    redis.call('SADD', key, unpack(ARGV, cursor, cursor + count - 1))
                end
                cursor = cursor + count
            end
            replace(KEYS[4], tonumber(ARGV[5]))
            replace(KEYS[5], tonumber(ARGV[6]))
            return 1
        "#,
        )
    });
    let owner = event.pubkey.to_hex();
    let json = serde_json::to_string(prefs)
        .map_err(|e| ServiceError::Internal(format!("Failed to serialize preferences: {e}")))?;
    let mut conn = pool
        .get()
        .await
        .map_err(|e| ServiceError::Internal(format!("Failed to get Redis connection: {e}")))?;
    let count = |list: Option<&[String]>| list.map_or(-1, |list| list.len() as i64);
    let mut invocation = REPLACE.prepare_invoke();
    invocation
        .key(format!("user_preference_version:{owner}"))
        .key(build_preferences_key(&owner))
        .key(build_campaign_consent_key(&owner))
        .key(build_dm_ticket_hashes_key(&owner))
        .key(build_dm_ticket_revoked_hashes_key(&owner))
        .arg(format!("{:020}", event.created_at.as_secs()))
        .arg(event.id.to_hex())
        .arg(json)
        .arg(campaigns_enabled)
        .arg(count(dm_ticket_hashes))
        .arg(count(dm_ticket_revoked_hashes));
    for hash in dm_ticket_hashes
        .into_iter()
        .chain(dm_ticket_revoked_hashes)
        .flatten()
    {
        invocation.arg(hash);
    }
    invocation
        .invoke_async(&mut *conn)
        .await
        .map_err(ServiceError::Redis)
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

/// Delete user preferences from Redis for explicit cleanup operations.
pub async fn delete_user_preferences(pool: &RedisPool, pubkey: &str) -> Result<()> {
    use redis::AsyncCommands;

    let mut conn = pool
        .get()
        .await
        .map_err(|e| ServiceError::Internal(format!("Failed to get Redis connection: {}", e)))?;
    let key = build_preferences_key(pubkey);

    let _: () = conn.del(&key).await.map_err(ServiceError::Redis)?;

    Ok(())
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
        let prefs = UserPreferences { kinds: vec![7] };
        assert!(NotificationType::Like.is_enabled(&prefs));
        assert!(!NotificationType::Comment.is_enabled(&prefs));
        assert!(!NotificationType::Mention.is_enabled(&prefs));
        assert!(!NotificationType::DirectMessage.is_enabled(&prefs));
    }

    #[test]
    fn test_comment_and_mention_share_kind() {
        // Both Comment and Mention are kind 1, so enabling/disabling kind 1 affects both
        let prefs_with_1 = UserPreferences { kinds: vec![1, 7] };
        assert!(NotificationType::Comment.is_enabled(&prefs_with_1));
        assert!(NotificationType::Mention.is_enabled(&prefs_with_1));

        let prefs_without_1 = UserPreferences { kinds: vec![7, 16] };
        assert!(!NotificationType::Comment.is_enabled(&prefs_without_1));
        assert!(!NotificationType::Mention.is_enabled(&prefs_without_1));
    }

    #[test]
    fn test_new_post_kind_is_video_kind() {
        assert_eq!(NotificationType::NewPost.kind(), 34236);
    }

    #[test]
    fn test_direct_message_preference_uses_gift_wrap_kind() {
        let enabled = UserPreferences { kinds: vec![1059] };
        let disabled = UserPreferences {
            kinds: vec![1, 7, 16],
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
        let only_mentions = UserPreferences { kinds: vec![1] };
        assert!(NotificationType::Mention.is_enabled(&only_mentions));
        assert!(!NotificationType::NewPost.is_enabled(&only_mentions));

        let only_new_posts = UserPreferences { kinds: vec![34236] };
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
        };
        let json = serde_json::to_string(&prefs).unwrap();
        let parsed: UserPreferences = serde_json::from_str(&json).unwrap();
        assert_eq!(prefs, parsed);
    }
}
