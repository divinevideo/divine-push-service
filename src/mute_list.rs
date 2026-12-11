//! The people each account has muted or blocked.
//!
//! Divine's apps publish both as public `p` tags on the account's NIP-51 mute
//! list (kind 10000). The service keeps the current list per account and skips
//! every push that a listed person would cause. It reads nothing else on the
//! list: not the encrypted entries in `content`, and not muted hashtags, words
//! or threads.
//!
//! Who is on whose list stays out of this service's logs and metrics. The
//! functions here log nothing, and callers report a skip only as a count that
//! names nobody.

use crate::{
    error::{Result, ServiceError},
    redis_connection::PrimaryConnectionManager,
    redis_store::{account_purge_tombstone_key, RedisPool},
};
use nostr_sdk::{Event, PublicKey, TagKind};
use std::collections::HashSet;
use std::str::FromStr;

/// NIP-51 mute list: a replaceable event, one current list per account.
pub const KIND_MUTE_LIST: u16 = 10000;

/// Most people kept from one list. The whole list is applied in one Redis
/// script, so it needs a bound; this one matches the most tags the relay
/// accepts on an event, so a list the relay served is never cut short.
const MAX_PEOPLE: usize = 2_000;

fn list_key(owner: &PublicKey) -> String {
    format!("mute_list:{}", owner.to_hex())
}

/// Ordering stamp of the applied list, `created_at:event_id`. It outlives an
/// emptied list, so an older list cannot come back after an unmute, and is
/// therefore the one key that says whether anything is stored for an account.
pub(crate) fn stamp_key(owner: &PublicKey) -> String {
    format!("mute_list_ts:{}", owner.to_hex())
}

/// The form in which a person is stored on a list, and in which a digest keeps
/// who acted so that it can drop them if they are muted before it goes out.
/// Neither ever needs to give the person's key back.
pub(crate) fn actor_hash(pubkey_hex: &str) -> String {
    hex::encode(&blake3::hash(pubkey_hex.as_bytes()).as_bytes()[..16])
}

/// Replace the author's stored list with `event`, unless a newer one is stored.
///
/// The stored list belongs to `event.pubkey`, whose signature the relay client
/// has already checked. Ordering is NIP-01's for replaceable events: the later
/// `created_at` wins, then the lowest id. An exact replay applies again, which
/// lets a restart repair a list that Redis lost. A list published before the
/// account was deleted is dropped (see `redis_store::replace_notify_list`).
///
/// New people are added before old ones are removed, so a script that dies
/// partway leaves too many people muted rather than too few.
///
/// Returns whether the list was applied.
pub async fn apply(pool: &RedisPool, event: &Event) -> Result<bool> {
    const APPLY_SCRIPT: &str = r#"
        local incoming_at = tonumber(ARGV[1])
        local deleted_at = tonumber(redis.call('GET', KEYS[3]) or '')
        if deleted_at and incoming_at <= deleted_at then return 0 end

        local stored_at, stored_id =
          string.match(redis.call('GET', KEYS[2]) or '', '^(%d+):(%x+)$')
        if stored_at then
          stored_at = tonumber(stored_at)
          if stored_at > incoming_at then return 0 end
          if stored_at == incoming_at and ARGV[2] > stored_id then return 0 end
        end

        local listed = {}
        for i = 3, #ARGV do
          listed[ARGV[i]] = true
          redis.call('SADD', KEYS[1], ARGV[i])
        end
        for _, person in ipairs(redis.call('SMEMBERS', KEYS[1])) do
          if not listed[person] then redis.call('SREM', KEYS[1], person) end
        end
        redis.call('SET', KEYS[2], ARGV[1] .. ':' .. ARGV[2])
        return 1
    "#;

    // NIP-51 appends new entries at the end, so reading backwards keeps the
    // newest ones if a list is ever over the limit.
    let mut people = HashSet::new();
    for tag in event.tags.iter().rev().filter(|t| t.kind() == TagKind::p()) {
        if people.len() == MAX_PEOPLE {
            break;
        }
        if let Some(person) = tag.content().and_then(|c| PublicKey::from_str(c).ok()) {
            people.insert(actor_hash(&person.to_hex()));
        }
    }

    let script = redis::Script::new(APPLY_SCRIPT);
    let mut invocation = script.prepare_invoke();
    invocation
        .key(list_key(&event.pubkey))
        .key(stamp_key(&event.pubkey))
        .key(account_purge_tombstone_key(&event.pubkey))
        .arg(event.created_at.as_secs())
        .arg(event.id.to_hex());
    for person in &people {
        invocation.arg(person);
    }
    let mut conn = connection(pool).await?;
    invocation
        .invoke_async(&mut *conn)
        .await
        .map_err(ServiceError::Redis)
}

/// Whether `owner` has muted `author`.
pub async fn is_muted(pool: &RedisPool, owner: &PublicKey, author: &PublicKey) -> Result<bool> {
    let mut conn = connection(pool).await?;
    redis::cmd("SISMEMBER")
        .arg(list_key(owner))
        .arg(actor_hash(&author.to_hex()))
        .query_async(&mut *conn)
        .await
        .map_err(ServiceError::Redis)
}

/// Everyone `owner` has muted, as [`actor_hash`]es.
pub(crate) async fn muted_actor_hashes(
    pool: &RedisPool,
    owner: &PublicKey,
) -> Result<HashSet<String>> {
    let mut conn = connection(pool).await?;
    redis::cmd("SMEMBERS")
        .arg(list_key(owner))
        .query_async(&mut *conn)
        .await
        .map_err(ServiceError::Redis)
}

/// Remove `owner`'s list as part of their account deletion, unless it was
/// published after the deletion and so belongs to an account in use again.
pub(crate) async fn remove(
    pool: &RedisPool,
    owner: &PublicKey,
    vanish_created_at: u64,
) -> Result<u64> {
    const REMOVE_SCRIPT: &str = r#"
        local applied_at = string.match(redis.call('GET', KEYS[2]) or '', '^(%d+):')
        if applied_at and tonumber(applied_at) > tonumber(ARGV[1]) then return 0 end
        return redis.call('DEL', KEYS[1], KEYS[2])
    "#;
    let mut conn = connection(pool).await?;
    redis::Script::new(REMOVE_SCRIPT)
        .key(list_key(owner))
        .key(stamp_key(owner))
        .arg(vanish_created_at)
        .invoke_async(&mut *conn)
        .await
        .map_err(ServiceError::Redis)
}

async fn connection(
    pool: &RedisPool,
) -> Result<bb8_redis::bb8::PooledConnection<'_, PrimaryConnectionManager>> {
    pool.get()
        .await
        .map_err(|e| ServiceError::Internal(format!("Failed to get Redis connection: {e}")))
}
