//! Contact direct-message push tickets.
//!
//! A recipient's app issues each contact a private 32-byte ticket and registers
//! only a short hash of it in the encrypted kind-3083 preferences. A sender's
//! app presents the ticket on the internal DM hook, and the service delivers a
//! push only when the ticket's hash is still registered.
//!
//! The hash contract is shared with the mobile client byte for byte: the
//! unpadded base64url encoding of the first 16 bytes of SHA-256 over the 32
//! decoded ticket bytes (never over the hex string).
//!
//! Neither a ticket nor its hash may reach a log, a metric label or a trace, so
//! both types redact their `Debug` output and expose their encodings only
//! through explicit methods.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use hmac::{Hmac, Mac};
use nostr_sdk::PublicKey;
use serde::{Deserialize, Deserializer};
use sha2::{Digest, Sha256};

/// Length of a registered ticket hash: 16 bytes in unpadded base64url.
pub const TICKET_HASH_LEN: usize = 22;

/// Most ticket hashes one account may register. About 50 KB of plaintext,
/// under NIP-44's 65,535-byte limit.
pub const MAX_TICKET_HASHES: usize = 2000;

/// Most distinct revoked hashes retained per account. Reaching this limit
/// permanently stops contact DM alerts; retained revocations never expire.
pub const MAX_REVOKED_TICKET_HASHES: usize = 2400;

/// A contact's push ticket: 32 bytes presented as 64 lowercase hex characters.
pub struct PushTicket([u8; 32]);

impl PushTicket {
    /// Parses exactly 64 lowercase hexadecimal characters.
    pub fn parse(value: &str) -> Option<Self> {
        if value.len() != 64
            || !value
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return None;
        }
        let mut bytes = [0u8; 32];
        hex::decode_to_slice(value, &mut bytes).ok()?;
        Some(Self(bytes))
    }

    /// The registered form of this ticket.
    pub fn hash(&self) -> TicketHash {
        let digest = Sha256::digest(self.0);
        let mut bytes = [0u8; 16];
        bytes.copy_from_slice(&digest[..16]);
        TicketHash(bytes)
    }
}

impl std::fmt::Debug for PushTicket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PushTicket(<redacted>)")
    }
}

/// The first 16 bytes of SHA-256 over a ticket's 32 bytes.
#[derive(Clone, PartialEq, Eq)]
pub struct TicketHash([u8; 16]);

impl TicketHash {
    /// Parses the canonical 22-character unpadded base64url encoding.
    pub fn parse(value: &str) -> Option<Self> {
        if value.len() != TICKET_HASH_LEN {
            return None;
        }
        // The engine rejects non-zero trailing bits, so each hash has exactly
        // one accepted spelling and string equality is byte equality.
        let decoded = URL_SAFE_NO_PAD.decode(value).ok()?;
        let bytes: [u8; 16] = decoded.try_into().ok()?;
        Some(Self(bytes))
    }

    /// The unpadded base64url form registered in preferences.
    pub fn encoded(&self) -> String {
        URL_SAFE_NO_PAD.encode(self.0)
    }
}

impl std::fmt::Debug for TicketHash {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TicketHash(<redacted>)")
    }
}

/// Stable pseudonym for one recipient's ticket: unpadded base64url of
/// HMAC-SHA256 over the 32 recipient bytes followed by the 16 hash bytes.
///
/// It names the transport collapse identity and the server-side decision
/// window. The provider sees a stable pseudonym only while the secret stays
/// unchanged, and never the registered hash itself.
pub fn collapse_id(secret: &[u8], recipient: &PublicKey, hash: &TicketHash) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret).expect("HMAC accepts a key of any length");
    mac.update(&recipient.to_bytes());
    mac.update(&hash.0);
    URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
}

/// The registered set derived from one preferences snapshot.
///
/// `Debug` shows only counts: the hashes must never reach a log.
#[derive(Default, PartialEq, Eq)]
pub struct RegisteredHashes {
    /// Canonical, deduplicated hashes in the client's order, at most `max`.
    /// For an active list these are candidates: the preference script applies
    /// the stored cap after subtracting retained revocations.
    pub hashes: Vec<String>,
    /// Valid, unrevoked hashes dropped because the cap was reached.
    pub overflow: usize,
    /// Entries that were not a canonical hash.
    pub invalid: usize,
}

impl std::fmt::Debug for RegisteredHashes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RegisteredHashes")
            .field("hashes", &format_args!("<{} redacted>", self.hashes.len()))
            .field("overflow", &self.overflow)
            .field("invalid", &self.invalid)
            .finish()
    }
}

/// Active hashes minus revoked ones, deduplicated and capped.
///
/// Revocation is applied before truncation, so a revoked hash can never be
/// kept by the cap. Malformed entries are dropped rather than failing the
/// snapshot, so a bad ticket field cannot swallow a consent change.
pub fn registered_hashes(active: &[String], revoked: &[String], max: usize) -> RegisteredHashes {
    let revoked: std::collections::HashSet<&str> = revoked
        .iter()
        .map(String::as_str)
        .filter(|value| TicketHash::parse(value).is_some())
        .collect();
    let mut seen = std::collections::HashSet::new();
    let mut result = RegisteredHashes::default();
    for value in active {
        if TicketHash::parse(value).is_none() {
            result.invalid += 1;
            continue;
        }
        if revoked.contains(value.as_str()) || !seen.insert(value.as_str()) {
            continue;
        }
        if result.hashes.len() == max {
            result.overflow += 1;
        } else {
            result.hashes.push(value.clone());
        }
    }
    result
}

/// Reads an optional list of hash strings without echoing a malformed value.
///
/// Only a JSON array counts as present. A missing key, `null` or any other
/// value reads as `None`, which the preferences handler treats as "unchanged",
/// so a revoked value that is not a list can never wipe stored tombstones. An
/// array is a list even when its entries are malformed.
///
/// A typed `Vec<String>` would make serde quote an offending entry in its
/// error, and the preferences handler logs that error. A non-string entry
/// becomes an invalid (empty) entry. Use with `#[serde(default)]`.
pub fn lenient_optional_hash_list<'de, D>(deserializer: D) -> Result<Option<Vec<String>>, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(match serde_json::Value::deserialize(deserializer)? {
        serde_json::Value::Array(values) => Some(
            values
                .into_iter()
                .map(|value| match value {
                    serde_json::Value::String(value) => value,
                    _ => String::new(),
                })
                .collect(),
        ),
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_matches_the_mobile_contract_vectors() {
        let zero = PushTicket::parse(&"0".repeat(64)).unwrap();
        assert_eq!(zero.hash().encoded(), "Zmh6rfhivXdsj8GLjp-OIA");
        let ab = PushTicket::parse(&"ab".repeat(32)).unwrap();
        assert_eq!(ab.hash().encoded(), "mi2y4j8VBM0FZgZVOsBJxQ");
    }

    #[test]
    fn ticket_must_be_64_lowercase_hex() {
        assert!(PushTicket::parse(&"AB".repeat(32)).is_none());
        assert!(PushTicket::parse(&"a".repeat(63)).is_none());
        assert!(PushTicket::parse(&"a".repeat(65)).is_none());
        assert!(PushTicket::parse(&"g".repeat(64)).is_none());
        assert!(PushTicket::parse("").is_none());
    }

    #[test]
    fn debug_output_redacts_ticket_and_hash() {
        let ticket = PushTicket::parse(&"ab".repeat(32)).unwrap();
        let hash = ticket.hash();
        let rendered = format!("{ticket:?} {hash:?}");
        assert!(!rendered.contains("abab"));
        assert!(!rendered.contains(&hash.encoded()));
    }

    #[test]
    fn hash_parsing_accepts_only_canonical_encodings() {
        assert!(TicketHash::parse("Zmh6rfhivXdsj8GLjp-OIA").is_some());
        // Same bytes with non-zero trailing bits.
        assert!(TicketHash::parse("Zmh6rfhivXdsj8GLjp-OIB").is_none());
        assert!(TicketHash::parse("Zmh6rfhivXdsj8GLjp+OIA").is_none());
        assert!(TicketHash::parse("Zmh6rfhivXdsj8GLjp-OIA=").is_none());
        assert!(TicketHash::parse("Zmh6rfhivXdsj8GLjp-OI").is_none());
    }

    #[test]
    fn collapse_id_is_a_keyed_pseudonym_not_the_hash() {
        let recipient = nostr_sdk::Keys::generate().public_key();
        let hash = PushTicket::parse(&"ab".repeat(32)).unwrap().hash();
        let id = collapse_id(b"secret-one", &recipient, &hash);
        assert_eq!(id.len(), 43, "fits Apple's 64-byte apns-collapse-id");
        assert_eq!(id, collapse_id(b"secret-one", &recipient, &hash));
        assert_ne!(id, collapse_id(b"secret-two", &recipient, &hash));
        let other = nostr_sdk::Keys::generate().public_key();
        assert_ne!(id, collapse_id(b"secret-one", &other, &hash));
        assert!(!id.contains(&hash.encoded()));
    }

    #[test]
    fn registered_hashes_debug_shows_counts_not_hashes() {
        let a = PushTicket::parse(&"0".repeat(64)).unwrap().hash().encoded();
        let result = registered_hashes(&[a.clone(), "nope".into()], &[], MAX_TICKET_HASHES);
        let rendered = format!("{result:?}");
        assert!(!rendered.contains(&a), "{rendered}");
        assert!(rendered.contains("<1 redacted>"), "{rendered}");
        assert!(rendered.contains("invalid: 1"), "{rendered}");
    }

    #[test]
    fn revoked_hashes_are_removed_before_the_cap() {
        let a = PushTicket::parse(&"0".repeat(64)).unwrap().hash().encoded();
        let b = PushTicket::parse(&"ab".repeat(32))
            .unwrap()
            .hash()
            .encoded();
        let result = registered_hashes(&[a.clone(), b.clone()], std::slice::from_ref(&a), 1);
        assert_eq!(result.hashes, vec![b]);
        assert_eq!(result.overflow, 0);
    }

    #[test]
    fn two_thousand_and_one_hashes_keep_two_thousand_and_count_the_overflow() {
        let active: Vec<String> = (0u32..2001)
            .map(|seed| {
                let mut bytes = [0u8; 32];
                bytes[..4].copy_from_slice(&seed.to_be_bytes());
                PushTicket::parse(&hex::encode(bytes))
                    .unwrap()
                    .hash()
                    .encoded()
            })
            .collect();
        let result = registered_hashes(&active, &[], MAX_TICKET_HASHES);
        assert_eq!(result.hashes.len(), 2000);
        assert_eq!(result.hashes[..], active[..2000]);
        assert_eq!(result.overflow, 1);
        assert_eq!(result.invalid, 0);
    }

    #[test]
    fn malformed_and_duplicate_entries_are_dropped() {
        let a = PushTicket::parse(&"0".repeat(64)).unwrap().hash().encoded();
        let result = registered_hashes(
            &[a.clone(), a.clone(), "nope".into(), String::new()],
            &[],
            MAX_TICKET_HASHES,
        );
        assert_eq!(result.hashes, vec![a]);
        assert_eq!(result.invalid, 2);
    }

    #[test]
    fn lenient_list_never_echoes_a_malformed_value() {
        #[derive(Deserialize)]
        struct Payload {
            #[serde(default, deserialize_with = "lenient_optional_hash_list")]
            hashes: Option<Vec<String>>,
        }
        let parsed: Payload =
            serde_json::from_str(r#"{"hashes":["Zmh6rfhivXdsj8GLjp-OIA",7]}"#).unwrap();
        assert_eq!(parsed.hashes.unwrap(), vec!["Zmh6rfhivXdsj8GLjp-OIA", ""]);
    }

    #[test]
    fn only_an_array_counts_as_a_present_list() {
        #[derive(Deserialize)]
        struct Payload {
            #[serde(default, deserialize_with = "lenient_optional_hash_list")]
            hashes: Option<Vec<String>>,
        }
        let read = |json: &str| serde_json::from_str::<Payload>(json).unwrap().hashes;
        assert_eq!(read(r#"{}"#), None);
        assert_eq!(read(r#"{"hashes":null}"#), None);
        assert_eq!(read(r#"{"hashes":"Zmh6rfhivXdsj8GLjp-OIA"}"#), None);
        assert_eq!(read(r#"{"hashes":{}}"#), None);
        assert_eq!(read(r#"{"hashes":[]}"#), Some(Vec::new()));
    }
}
