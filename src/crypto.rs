use blake3;
use nostr_sdk::nips::nip44;
use nostr_sdk::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use thiserror::Error;
use tracing::{debug, error, warn};

#[derive(Error, Debug)]
pub enum CryptoError {
    #[error("NIP-44 decryption failed: {0}")]
    DecryptionFailed(String),

    #[error("Invalid JSON payload: {0}")]
    InvalidJson(#[from] serde_json::Error),

    #[error("Missing service keypair")]
    MissingKeypair,

    #[error("Invalid public key: {0}")]
    InvalidPublicKey(String),

    #[error("Content is not properly encrypted (NIP-44 required)")]
    NotEncrypted,

    #[error("Invalid token: {0}")]
    InvalidToken(String),
}

#[derive(Serialize, Deserialize)]
pub struct TokenPayload {
    #[serde(rename = "timezone", default)]
    pub timezone: Option<String>,
    pub token: String,
    /// A native install that can route a direct-message push to Messages.
    #[serde(
        rename = "directMessageRouting",
        default,
        deserialize_with = "optional_device_bool"
    )]
    pub direct_message_routing: Option<bool>,
    #[serde(rename = "timezoneOffsetMinutes", default)]
    pub timezone_offset_minutes: Option<i32>,
    /// Optional device support, independent of the account's campaign consent.
    #[serde(
        rename = "campaignTargetTypes",
        default,
        deserialize_with = "campaign_target_types"
    )]
    pub campaign_target_types: Option<Vec<String>>,
    #[serde(default, deserialize_with = "optional_device_string")]
    pub platform: Option<String>,
    #[serde(
        rename = "installChannel",
        default,
        deserialize_with = "optional_device_string"
    )]
    pub install_channel: Option<String>,
    #[serde(
        rename = "appVersion",
        default,
        deserialize_with = "optional_device_string"
    )]
    pub app_version: Option<String>,
}

/// Hand-written so the FCM token never reaches logs through `{:?}`.
impl std::fmt::Debug for TokenPayload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TokenPayload")
            .field("timezone", &self.timezone)
            .field("token", &"<redacted>")
            .field("direct_message_routing", &self.direct_message_routing)
            .field("timezone_offset_minutes", &self.timezone_offset_minutes)
            .field("campaign_target_types", &self.campaign_target_types)
            .field("platform", &self.platform)
            .field("install_channel", &self.install_channel)
            .field("app_version", &self.app_version)
            .finish()
    }
}

// Invalid optional metadata must clear stale eligibility without dropping the token.
fn optional_device_bool<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<bool>, D::Error> {
    Ok(serde_json::Value::deserialize(deserializer)?.as_bool())
}

fn optional_device_string<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<String>, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(value
        .as_str()
        .filter(|value| value.len() <= 20)
        .map(str::to_string))
}

fn campaign_target_types<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<Vec<String>>, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(value
        .as_array()
        .filter(|values| values.len() <= 16 && values.iter().all(serde_json::Value::is_string))
        .map(|values| {
            crate::campaign_delivery::CAMPAIGN_TARGET_TYPES
                .into_iter()
                .filter(|target| values.iter().any(|value| value.as_str() == Some(target)))
                .map(str::to_string)
                .collect()
        }))
}

#[cfg(test)]
mod campaign_capability_tests {
    use super::TokenPayload;

    #[test]
    fn registration_preserves_supported_campaign_capabilities() {
        let payload: TokenPayload = serde_json::from_value(serde_json::json!({
            "token": "synthetic-device", "campaignTargetTypes": ["announcement", "featured_feed", "year_in_review", "unknown"]
        })).unwrap();
        assert_eq!(
            payload.campaign_target_types.unwrap(),
            vec!["announcement", "featured_feed", "year_in_review"]
        );
    }

    #[test]
    fn malformed_campaign_capabilities_cannot_grant_advanced_delivery() {
        for value in [
            serde_json::json!(["video_address", 42]),
            serde_json::json!(["creator_profile", null]),
            serde_json::json!({"video_address": true}),
            serde_json::json!(vec!["app_route"; 17]),
        ] {
            let payload: TokenPayload = serde_json::from_value(serde_json::json!({
                "token": "synthetic-device", "campaignTargetTypes": value,
            }))
            .unwrap();
            assert_eq!(payload.campaign_target_types, None);
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct FilterUpsertPayload {
    pub filter: serde_json::Value, // The actual Nostr filter object
}

#[derive(Debug, Serialize, Deserialize)]
pub struct FilterDeletePayload {
    pub filter: serde_json::Value, // The filter to remove
}

/// Generate a deterministic hash from a Nostr filter for storage/lookup
pub fn hash_filter(filter: &serde_json::Value) -> String {
    // Normalize the filter by sorting keys recursively
    let normalized = normalize_json_value(filter);

    // Serialize to a deterministic JSON string
    let json_str = serde_json::to_string(&normalized).unwrap_or_else(|_| "{}".to_string());

    // Generate Blake3 hash (much faster than SHA-256)
    let hash = blake3::hash(json_str.as_bytes());

    // Return as hex string
    hash.to_hex().to_string()
}

/// Recursively normalize JSON values by sorting object keys
fn normalize_json_value(value: &serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(map) => {
            let mut sorted_map = BTreeMap::new();
            for (k, v) in map {
                sorted_map.insert(k.clone(), normalize_json_value(v));
            }
            serde_json::Value::Object(sorted_map.into_iter().collect())
        }
        serde_json::Value::Array(arr) => {
            serde_json::Value::Array(arr.iter().map(normalize_json_value).collect())
        }
        _ => value.clone(),
    }
}

/// Service for handling NIP-44 encryption/decryption
pub struct CryptoService {
    keypair: Keys,
}

impl CryptoService {
    pub fn new(keypair: Keys) -> Self {
        Self { keypair }
    }

    pub fn from_secret_key(secret_key: SecretKey) -> Self {
        let keypair = Keys::new(secret_key);
        Self { keypair }
    }

    pub fn public_key(&self) -> PublicKey {
        self.keypair.public_key()
    }

    /// Decrypt NIP-44 encrypted content from a user
    pub fn decrypt_nip44(
        &self,
        encrypted_content: &str,
        sender_pubkey: &PublicKey,
    ) -> Result<String, CryptoError> {
        debug!("Decrypting NIP-44 content from pubkey: {}", sender_pubkey);

        // Decrypt using NIP-44 (standard format - base64 encoded payload directly)
        match nip44::decrypt(self.keypair.secret_key(), sender_pubkey, encrypted_content) {
            Ok(decrypted) => {
                debug!("Successfully decrypted NIP-44 content");
                Ok(decrypted)
            }
            Err(e) => {
                error!("Failed to decrypt NIP-44 content: {:?}", e);
                Err(CryptoError::DecryptionFailed(e.to_string()))
            }
        }
    }

    /// Decrypt and parse token payload from NIP-44 encrypted content
    pub fn decrypt_token_payload(
        &self,
        encrypted_content: &str,
        sender_pubkey: &PublicKey,
    ) -> Result<TokenPayload, CryptoError> {
        let decrypted = self.decrypt_nip44(encrypted_content, sender_pubkey)?;
        parse_token_payload(&decrypted)
    }

    /// Decrypt a registration and read its Live Activity routing fields.
    pub(crate) fn decrypt_registration_payload(
        &self,
        encrypted_content: &str,
        sender_pubkey: &PublicKey,
    ) -> Result<
        (
            TokenPayload,
            crate::live_activity::payload::RegistrationRoute,
        ),
        CryptoError,
    > {
        let decrypted = self.decrypt_nip44(encrypted_content, sender_pubkey)?;
        parse_registration_payload(&decrypted)
    }

    /// Decrypt and parse filter upsert payload from NIP-44 encrypted content
    pub fn decrypt_filter_upsert_payload(
        &self,
        encrypted_content: &str,
        sender_pubkey: &PublicKey,
    ) -> Result<FilterUpsertPayload, CryptoError> {
        let decrypted = self.decrypt_nip44(encrypted_content, sender_pubkey)?;

        // Parse JSON payload
        let payload: FilterUpsertPayload = serde_json::from_str(&decrypted)?;

        // Validate that filter is not empty
        if payload.filter.is_null() || payload.filter.as_object().is_none_or(|obj| obj.is_empty()) {
            return Err(CryptoError::InvalidToken(
                "Filter cannot be empty".to_string(),
            ));
        }

        Ok(payload)
    }

    /// Decrypt and parse filter delete payload from NIP-44 encrypted content
    pub fn decrypt_filter_delete_payload(
        &self,
        encrypted_content: &str,
        sender_pubkey: &PublicKey,
    ) -> Result<FilterDeletePayload, CryptoError> {
        let decrypted = self.decrypt_nip44(encrypted_content, sender_pubkey)?;

        // Parse JSON payload
        let payload: FilterDeletePayload = serde_json::from_str(&decrypted)?;

        // Validate that filter is not empty
        if payload.filter.is_null() || payload.filter.as_object().is_none_or(|obj| obj.is_empty()) {
            return Err(CryptoError::InvalidToken(
                "Filter cannot be empty".to_string(),
            ));
        }

        Ok(payload)
    }

    /// Check if content appears to be encrypted with NIP-44
    pub fn is_nip44_encrypted(content: &str) -> bool {
        // NIP-44 payloads are base64 encoded with version + nonce + ciphertext + mac
        // Minimum reasonable length for a NIP-44 encrypted payload
        content.len() > 100
            && content
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '+' || c == '/' || c == '=')
    }

    /// Validate that content is properly encrypted (reject plaintext)
    pub fn validate_encrypted_content(content: &str) -> Result<(), CryptoError> {
        if !Self::is_nip44_encrypted(content) {
            warn!("Received plaintext or invalid token, rejecting");
            return Err(CryptoError::NotEncrypted);
        }
        Ok(())
    }
}

fn parse_token_payload(decrypted: &str) -> Result<TokenPayload, CryptoError> {
    let payload: TokenPayload = serde_json::from_str(decrypted)?;
    if payload.token.is_empty() {
        return Err(CryptoError::InvalidToken(
            "Token cannot be empty".to_string(),
        ));
    }
    Ok(payload)
}

fn parse_registration_payload(
    decrypted: &str,
) -> Result<
    (
        TokenPayload,
        crate::live_activity::payload::RegistrationRoute,
    ),
    CryptoError,
> {
    Ok((
        parse_token_payload(decrypted)?,
        serde_json::from_str(decrypted)?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_output_redacts_tokens() {
        let fcm = "fcmtokenfcmtokenfcmtokenfcmtoken1234567890";
        let act = "ab".repeat(32);
        let p: TokenPayload = serde_json::from_value(serde_json::json!({
            "token": fcm,
            "notificationsAuthorized": true,
            "liveActivity": {"activityPushToken": act, "state": "active"}
        }))
        .unwrap();
        let text = format!("{p:?}");
        assert!(!text.contains(fcm), "{text}");
        assert!(!text.contains(&act), "{text}");
    }

    #[test]
    fn deregistration_ignores_live_activity_metadata() {
        let p = parse_token_payload(
            r#"{"token":"synthetic","notificationsAuthorized":"unknown","liveActivity":1e400}"#,
        )
        .unwrap();
        assert_eq!(p.token, "synthetic");
    }

    #[test]
    fn registration_ignores_unknown_metadata_without_losing_route() {
        let (p, route) = parse_registration_payload(
            r#"{"token":"synthetic","futureExtension":1e400,"liveActivity":null}"#,
        )
        .unwrap();
        assert_eq!(p.token, "synthetic");
        assert!(route.is_live_activity());
    }

    #[test]
    fn test_is_nip44_encrypted() {
        // Valid base64 strings of sufficient length
        assert!(CryptoService::is_nip44_encrypted("VGhpcyBpcyBhIHZlcnkgbG9uZyBiYXNlNjQgZW5jb2RlZCBzdHJpbmcgdGhhdCByZXByZXNlbnRzIGVuY3J5cHRlZCBkYXRhIGFuZCBzaG91bGQgcGFzcyB0aGUgdmFsaWRhdGlvbg=="));
        // Too short
        assert!(!CryptoService::is_nip44_encrypted("short"));
        // Contains invalid characters for base64
        assert!(!CryptoService::is_nip44_encrypted("plaintext!@#$%^&*()"));
        assert!(!CryptoService::is_nip44_encrypted("{\"token\":\"abc\"}"));
    }

    #[test]
    fn test_validate_encrypted_content() {
        // Valid base64 string of sufficient length
        assert!(CryptoService::validate_encrypted_content("VGhpcyBpcyBhIHZlcnkgbG9uZyBiYXNlNjQgZW5jb2RlZCBzdHJpbmcgdGhhdCByZXByZXNlbnRzIGVuY3J5cHRlZCBkYXRhIGFuZCBzaG91bGQgcGFzcyB0aGUgdmFsaWRhdGlvbg==").is_ok());
        // Invalid - too short
        assert!(CryptoService::validate_encrypted_content("short").is_err());
        // Invalid - contains non-base64 characters
        assert!(CryptoService::validate_encrypted_content("plaintext!@#").is_err());
        assert!(CryptoService::validate_encrypted_content("{\"token\":\"abc\"}").is_err());
    }
}
