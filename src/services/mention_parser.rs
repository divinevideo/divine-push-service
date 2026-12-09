//! Nostr mention parsing and profile resolution for push notifications.
//!
//! This module extracts `nostr:npub...` mentions from message content,
//! fetches user profiles from Nostr relays, and replaces mentions with
//! readable names for push notification display.

use crate::error::{Result, ServiceError};
use crate::redis_store::RedisPool;
use nostr_sdk::prelude::*;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use tracing::{debug, warn};

/// Profile metadata from kind 0 events.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProfileMetadata {
    pub pubkey: String,
    pub name: Option<String>,
    pub display_name: Option<String>,
}

/// Extract `nostr:npub...` mentions from text.
///
/// Returns lowercase-normalized npub identifiers.
///
/// # Examples
///
/// ```no_run
/// # use divine_push_service::services::mention_parser::extract_npub_mentions;
/// let content = "Hey nostr:npub1abc...!";
/// let mentions = extract_npub_mentions(content);
/// assert_eq!(mentions.len(), 1);
/// ```
pub fn extract_npub_mentions(content: impl AsRef<str>) -> Vec<String> {
    let content = content.as_ref();
    let re = Regex::new(r"(?i)nostr:(npub[a-z0-9]{58,60})").unwrap();

    re.captures_iter(content)
        .filter_map(|cap| cap.get(1).map(|m| m.as_str().to_lowercase()))
        .collect()
}

/// Decode NIP-19 npub to hex pubkey.
///
/// # Errors
///
/// Returns `ServiceError` if npub format is invalid.
pub fn npub_to_pubkey(npub: &str) -> Result<String> {
    PublicKey::from_bech32(npub)
        .map(|pk| pk.to_hex())
        .map_err(|e| ServiceError::InvalidInput(format!("Invalid npub: {}", e)))
}

/// Service for profile fetching with Redis caching.
pub struct MentionParserService {
    redis_pool: RedisPool,
    nostr_client: Arc<Client>,
    cache_ttl_secs: u64,
}

impl MentionParserService {
    /// Create service with Nostr client and cache TTL.
    pub fn new(redis_pool: RedisPool, nostr_client: Arc<Client>, cache_ttl_secs: u64) -> Self {
        Self {
            redis_pool,
            nostr_client,
            cache_ttl_secs,
        }
    }

    /// Get the display name for a pubkey (hex format).
    ///
    /// Returns the display_name or name from profile, or None if not found.
    ///
    /// # Errors
    ///
    /// Returns error if Redis connection fails.
    pub async fn get_display_name(&self, pubkey_hex: &str) -> Result<Option<String>> {
        let profiles = self.fetch_profiles_batch(&[pubkey_hex.to_string()]).await?;

        if let Some(profile) = profiles.get(pubkey_hex) {
            Ok(profile
                .display_name
                .clone()
                .or_else(|| profile.name.clone()))
        } else {
            Ok(None)
        }
    }

    /// Format content by replacing npub mentions with friendly names.
    ///
    /// Extracts mentions, fetches profiles (with caching), and replaces
    /// `nostr:npub...` with `@name` or `@display_name`. Falls back to
    /// truncated npub if profile not found.
    ///
    /// # Errors
    ///
    /// Returns error if Redis or relay connection fails critically.
    /// Individual profile fetch failures are handled gracefully.
    pub async fn format_content_for_push(&self, content: impl AsRef<str>) -> Result<String> {
        let content = content.as_ref();

        if content.is_empty() {
            return Ok(String::new());
        }

        let npub_mentions = extract_npub_mentions(content);
        if npub_mentions.is_empty() {
            return Ok(content.to_string());
        }

        // Convert npubs to pubkeys
        let mut npub_to_pubkey_map: HashMap<String, String> = HashMap::new();
        for npub in &npub_mentions {
            if let Ok(pubkey) = npub_to_pubkey(npub) {
                npub_to_pubkey_map.insert(npub.clone(), pubkey);
            }
        }

        // Fetch profiles in batch
        let pubkeys: Vec<String> = npub_to_pubkey_map.values().cloned().collect();
        let profiles = self.fetch_profiles_batch(&pubkeys).await?;

        // Build replacement map
        let mut replacements: HashMap<String, String> = HashMap::new();
        for (npub, pubkey) in &npub_to_pubkey_map {
            let friendly_name = if let Some(profile) = profiles.get(pubkey) {
                profile
                    .display_name
                    .clone()
                    .or_else(|| profile.name.clone())
                    .unwrap_or_else(|| truncate_npub(npub))
            } else {
                truncate_npub(npub)
            };

            replacements.insert(npub.clone(), format!("@{}", friendly_name));
        }

        // Replace mentions case-insensitively
        let re = Regex::new(r"(?i)nostr:(npub[a-z0-9]{58,60})").unwrap();
        let mut result = content.to_string();

        let matches: Vec<(String, usize, usize)> = re
            .captures_iter(&result)
            .map(|cap| {
                let full_match = cap.get(0).unwrap();
                let npub = cap.get(1).unwrap().as_str().to_lowercase();
                (npub, full_match.start(), full_match.end())
            })
            .collect();

        // Replace from end to start to maintain correct indices
        for (npub, start, end) in matches.iter().rev() {
            if let Some(replacement) = replacements.get(npub) {
                result.replace_range(start..end, replacement);
            }
        }

        Ok(result)
    }

    /// Fetch profiles in batch with Redis caching.
    ///
    /// # Errors
    ///
    /// Returns error only for critical failures. Individual profile
    /// fetch failures are logged and skipped.
    async fn fetch_profiles_batch(
        &self,
        pubkeys: &[String],
    ) -> Result<HashMap<String, ProfileMetadata>> {
        if pubkeys.is_empty() {
            return Ok(HashMap::new());
        }

        let mut profiles = HashMap::new();
        let mut missing_pubkeys = Vec::new();

        // Check cache first
        let mut conn = self.redis_pool.get().await.map_err(|e| {
            ServiceError::Internal(format!("Failed to get Redis connection: {}", e))
        })?;

        for pubkey in pubkeys {
            let cache_key = format!("profile_cache:{}", pubkey);
            let cached_json: Option<String> = redis::cmd("GET")
                .arg(&cache_key)
                .query_async(&mut *conn)
                .await
                .unwrap_or(None);

            match cached_json {
                Some(json) => {
                    if let Ok(profile) = serde_json::from_str::<ProfileMetadata>(&json) {
                        debug!(pubkey = %pubkey, "Profile cache hit");
                        profiles.insert(pubkey.clone(), profile);
                    } else {
                        missing_pubkeys.push(pubkey.clone());
                    }
                }
                None => {
                    missing_pubkeys.push(pubkey.clone());
                }
            }
        }
        // The relay fetch and the cache writes below take their own
        // connections, so this one goes back to the pool for the fetch's
        // full timeout instead of idling through it.
        drop(conn);

        // Fetch missing profiles from relays
        if !missing_pubkeys.is_empty() {
            match self.fetch_from_relays(&missing_pubkeys).await {
                Ok(fetched) => {
                    // Cache fetched profiles, but not a deleted account's
                    // pre-deletion metadata: the profile itself is public
                    // relay data and is still returned for this parse, yet
                    // the cache is a per-pubkey key the purge removes, and
                    // re-caching what the account's replayed history offers
                    // would let the next fetch recreate it. A kind-0
                    // published *after* the recorded deletion can only come
                    // from a live signer — a restored account — so it is
                    // cached like anyone else's. The record check and the
                    // write are one atomic script
                    // (`redis_store::cache_profile_unless_deleted`), so a
                    // purge racing the write on another replica cannot land
                    // its `DEL` between the two and leave the deleted
                    // account's cache recreated behind it. The write fails
                    // closed: a Redis error skips the cache entry rather
                    // than writing without knowing the record.
                    for (pubkey, (profile, published_at)) in &fetched {
                        if let Ok(json) = serde_json::to_string(profile) {
                            match crate::redis_store::cache_profile_unless_deleted(
                                &self.redis_pool,
                                pubkey,
                                self.cache_ttl_secs,
                                *published_at,
                                &json,
                            )
                            .await
                            {
                                Ok(true) => {}
                                Ok(false) => {
                                    debug!(
                                        pubkey = %pubkey,
                                        "Skipping profile cache for pre-deletion metadata of a deleted account"
                                    );
                                }
                                Err(e) => {
                                    warn!(
                                        pubkey = %pubkey,
                                        error = %e,
                                        "Deletion record unreadable; skipping the profile cache write"
                                    );
                                }
                            }
                        }
                        profiles.insert(pubkey.clone(), profile.clone());
                    }
                }
                Err(e) => {
                    warn!(error = %e, "Failed to fetch profiles from relays");
                }
            }
        }

        Ok(profiles)
    }

    /// Fetch profiles from Nostr relays using the shared client.
    async fn fetch_from_relays(
        &self,
        pubkeys: &[String],
    ) -> Result<HashMap<String, (ProfileMetadata, u64)>> {
        // Parse pubkeys
        let public_keys: Vec<PublicKey> = pubkeys
            .iter()
            .filter_map(|pk| PublicKey::from_hex(pk).ok())
            .collect();

        if public_keys.is_empty() {
            return Ok(HashMap::new());
        }

        // Query kind 0 events using the shared client
        let filter = Filter::new()
            .kind(Kind::Metadata)
            .authors(public_keys)
            .limit(pubkeys.len());

        let timeout = std::time::Duration::from_secs(5);
        let events = self
            .nostr_client
            .fetch_events(filter, timeout)
            .await
            .map_err(|e| ServiceError::RelayError(format!("Failed to fetch events: {}", e)))?;

        // Parse profiles, keeping each author's newest metadata by
        // publication instant — the instant travels with the profile so the
        // cache write can compare it against a deletion record.
        let mut profiles = HashMap::new();
        for event in events {
            if let Ok(metadata) = serde_json::from_str::<Metadata>(&event.content) {
                let pubkey = event.pubkey.to_hex();
                let published_at = event.created_at.as_secs();
                let newer = profiles
                    .get(&pubkey)
                    .is_none_or(|(_, recorded_at)| *recorded_at <= published_at);
                if newer {
                    profiles.insert(
                        pubkey,
                        (
                            ProfileMetadata {
                                pubkey: event.pubkey.to_hex(),
                                name: metadata.name,
                                display_name: metadata.display_name,
                            },
                            published_at,
                        ),
                    );
                }
            }
        }

        Ok(profiles)
    }
}

/// Truncate npub to readable format.
///
/// Returns `npub1xxxx...xxxxxx` (first 10 + last 6 chars).
fn truncate_npub(npub: &str) -> String {
    if npub.len() >= 16 {
        format!("{}...{}", &npub[..10], &npub[npub.len() - 6..])
    } else {
        npub.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_npub_mentions() {
        let content =
            "Hello nostr:npub180cvv07tjdrrgpa0j7j7tmnyl2yr6yr7l8j4s3evf6u64th6gkwsyjh6w6!";
        let mentions = extract_npub_mentions(content);
        assert_eq!(mentions.len(), 1);
        assert_eq!(
            mentions[0],
            "npub180cvv07tjdrrgpa0j7j7tmnyl2yr6yr7l8j4s3evf6u64th6gkwsyjh6w6"
        );
    }

    #[test]
    fn test_extract_multiple_mentions() {
        let content = "Hey nostr:npub180cvv07tjdrrgpa0j7j7tmnyl2yr6yr7l8j4s3evf6u64th6gkwsyjh6w6 and nostr:npub1l2vyh47mk2p0qlsku7hg0vn29faehy9hy34ygaclpn66ukqp3afqutajft check this!";
        let mentions = extract_npub_mentions(content);
        assert_eq!(mentions.len(), 2);
    }

    #[test]
    fn test_extract_case_insensitive() {
        let content = "NOSTR:NPUB180cvv07tjdrrgpa0j7j7tmnyl2yr6yr7l8j4s3evf6u64th6gkwsyjh6w6";
        let mentions = extract_npub_mentions(content);
        assert_eq!(mentions.len(), 1);
    }

    #[test]
    fn test_npub_to_pubkey_valid() {
        let npub = "npub180cvv07tjdrrgpa0j7j7tmnyl2yr6yr7l8j4s3evf6u64th6gkwsyjh6w6";
        let result = npub_to_pubkey(npub);
        assert!(result.is_ok());
        let pubkey = result.unwrap();
        assert_eq!(pubkey.len(), 64);
    }

    #[test]
    fn test_npub_to_pubkey_invalid() {
        let result = npub_to_pubkey("invalid_npub");
        assert!(result.is_err());
    }

    #[test]
    fn test_truncate_npub() {
        let npub = "npub180cvv07tjdrrgpa0j7j7tmnyl2yr6yr7l8j4s3evf6u64th6gkwsyjh6w6";
        let truncated = truncate_npub(npub);
        assert!(truncated.starts_with("npub180cvv"));
        assert!(truncated.ends_with("jh6w6"));
        assert!(truncated.contains("..."));
    }

    async fn test_redis_pool() -> Option<crate::redis_store::RedisPool> {
        let url =
            std::env::var("REDIS_URL").unwrap_or_else(|_| "redis://127.0.0.1:6379".to_string());
        crate::redis_store::create_pool(&url, 5).await.ok()
    }

    /// The profile cache skips a deleted account's *pre-deletion* metadata
    /// but caches what a live signer publishes after the recorded deletion:
    /// the skip compares the kind-0's publication instant against the record,
    /// so a restored account's new kind-0 is cached like anyone else's.
    #[tokio::test]
    async fn a_kind0_published_after_the_deletion_is_cached_again() {
        use nostr_relay_builder::prelude::{
            LocalRelay, MemoryDatabase, MemoryDatabaseOptions, RelayBuilder,
        };

        let Some(pool) = test_redis_pool().await else {
            println!("Skipping test: Redis not available");
            return;
        };

        let user = Keys::generate();
        let other = Keys::generate();
        let user_hex = user.public_key().to_hex();
        let other_hex = other.public_key().to_hex();
        let recorded: u64 = 1500;

        // Two deletion records: both accounts are deleted at 1500. The first
        // republished a newer kind-0 at 2000 — a live signer's restore —
        // while the second has only its pre-deletion metadata at 1000.
        let mut conn = pool.get().await.expect("redis connection");
        let _: redis::RedisResult<()> = redis::cmd("SET")
            .arg(crate::redis_store::account_purge_tombstone_key_hex(
                &user_hex,
            ))
            .arg(recorded)
            .query_async(&mut *conn)
            .await;
        let _: redis::RedisResult<()> = redis::cmd("SET")
            .arg(crate::redis_store::account_purge_tombstone_key_hex(
                &other_hex,
            ))
            .arg(recorded)
            .query_async(&mut *conn)
            .await;
        drop(conn);

        let kind0 = |author: &Keys, name: &str, at: u64| {
            EventBuilder::new(
                Kind::Metadata,
                serde_json::json!({ "name": name }).to_string(),
            )
            .custom_created_at(Timestamp::from(at))
            .sign_with_keys(author)
            .unwrap()
        };
        let database = MemoryDatabase::with_opts(MemoryDatabaseOptions {
            events: true,
            max_events: None,
        });
        for event in [
            kind0(&user, "old-name", 1000),
            kind0(&user, "restored-name", 2000),
            kind0(&other, "still-gone", 1000),
        ] {
            database.save_event(&event).await.expect("seed relay event");
        }

        let relay = LocalRelay::new(RelayBuilder::default().database(database.clone()));
        relay.run().await.expect("mock relay starts");
        let relay_url = relay.url().await;

        let nostr_client = Client::default();
        nostr_client
            .add_relay(relay_url.clone())
            .await
            .expect("add mock relay");
        nostr_client.connect().await;
        nostr_client
            .wait_for_connection(std::time::Duration::from_secs(10))
            .await;

        let service =
            MentionParserService::new(pool.clone(), std::sync::Arc::new(nostr_client), 3600);

        let content = format!(
            "Hello nostr:{} and nostr:{}!",
            user.public_key().to_bech32().unwrap(),
            other.public_key().to_bech32().unwrap(),
        );
        let formatted = service
            .format_content_for_push(content)
            .await
            .expect("format");
        assert!(
            formatted.contains("restored-name"),
            "the newest kind-0 renders for this parse: {formatted}"
        );
        assert!(
            formatted.contains("still-gone"),
            "the deleted account's metadata still renders for this parse: {formatted}"
        );

        let mut conn = pool.get().await.expect("redis connection");
        let cached_user: Option<String> = redis::cmd("GET")
            .arg(format!("profile_cache:{user_hex}"))
            .query_async(&mut *conn)
            .await
            .expect("cache read");
        let cached_other: Option<String> = redis::cmd("GET")
            .arg(format!("profile_cache:{other_hex}"))
            .query_async(&mut *conn)
            .await
            .expect("cache read");
        drop(conn);
        assert!(
            cached_user.is_some(),
            "a kind-0 published after the recorded deletion is cached again"
        );
        assert!(
            cached_other.is_none(),
            "only the pre-deletion metadata of a deleted account is never re-cached"
        );

        relay.shutdown();
        let mut conn = pool.get().await.expect("redis connection");
        let _: redis::RedisResult<i64> = redis::pipe()
            .atomic()
            .del(format!("profile_cache:{user_hex}"))
            .del(crate::redis_store::account_purge_tombstone_key_hex(
                &user_hex,
            ))
            .del(crate::redis_store::account_purge_tombstone_key_hex(
                &other_hex,
            ))
            .query_async(&mut *conn)
            .await;
    }
}
