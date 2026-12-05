//! Redis store for Live Activities and their due schedule.
//!
//! Kept entirely apart from device registration: nothing here reads or writes
//! `user_tokens:*`, `token_to_pubkey` or any other registration key, so ending,
//! finishing or failing an activity can never deregister a device.
//!
//! Keys (id = blake3 hex of `{owner}:{activity_token}`, so each signer's records
//! live in its own namespace and no signer can block or hijack another's activity):
//! - `live_activity:{id}`: hash of one activity. Live until `window_ends_at` + 2100 s.
//!   A tombstone (`state = ended`, both tokens dropped) lives until `window_ends_at` + 1800 s.
//! - `live_activity_owner:{owner}`: set of the owner's activity ids, for the per-owner cap.
//! - `live_activity_device:{owner}:{blake3(fcm_token)}`: the device's current activity id.
//! - `live_activity_jobs`: sorted set of active ids scored by due time in Unix ms.
//! - `live_activity_token_owner:{blake3(activity_token)}`: the owner pubkey the
//!   token is bound to. The first owner to store an activity for a token holds it
//!   until the activity hash's horizon, so nobody who learns the token can attach
//!   their own counts to it. Ends do not need it: they stay in the signer's namespace.
//!
//! Every write is one Lua script, so concurrent replicas cannot interleave. The
//! deployment uses a single Redis primary, so scripts may touch keys they derive.

use crate::error::{Result, ServiceError};
use crate::live_activity::payload::{ActivityState, LiveActivityRegistration};
use crate::redis_store::RedisPool;
use redis::Script;
use std::collections::HashMap;
use std::sync::LazyLock;
use std::time::{SystemTime, UNIX_EPOCH};

const ACTIVITY_PREFIX: &str = "live_activity:";
/// Key prefix for the set of an owner's live activity ids; also read by the
/// account-purge gate to tell an account that re-registered through a Live
/// Activity (no device tokens) from one with nothing left to purge.
pub const OWNER_PREFIX: &str = "live_activity_owner:";
const DEVICE_PREFIX: &str = "live_activity_device:";
const JOBS_ZSET: &str = "live_activity_jobs";
const TOKEN_OWNER_PREFIX: &str = "live_activity_token_owner:";

/// Seconds a tombstone outlives the window: matches the end event's dismissal date.
const TOMBSTONE_GRACE_SECS: u64 = 1800;
/// Extra seconds a live hash outlives its tombstone horizon, so a worker can still end it.
const LIVE_EXTRA_SECS: u64 = 300;

/// An active activity claimed from the schedule.
#[derive(Debug, Clone, PartialEq)]
pub struct StoredActivity {
    /// blake3 hex of `{owner}:{activity_token}`.
    pub id: String,
    /// Hex pubkey that registered the activity.
    pub owner: String,
    /// Firebase registration token of the device. Never log it whole.
    pub fcm_token: String,
    /// The stored registration; `state` is always `Active` for a claimed activity.
    pub registration: LiveActivityRegistration,
    /// Server time (Unix secs) the activity was first stored; carried over on token rotation.
    pub first_seen_at: u64,
    /// Consecutive successful stats checks that found none of the post's ids,
    /// each counted once the update showing it was sent.
    pub absent_checks: u32,
    /// Content state of the last successful send, if any.
    pub last_content: Option<serde_json::Value>,
}

/// Result of storing an `active` registration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpsertOutcome {
    /// A new activity was stored and scheduled.
    Created,
    /// The same activity token was updated; its schedule is unchanged.
    Updated,
    /// The device's previous activity was finished. When the new token is for the
    /// same post (an Apple token rotation), its schedule and send state were carried over.
    Superseded { previous_id: String },
    /// An event that is not newer than the stored one (or than the device's current
    /// activity), by (`created_at`, lower id); or a window past its dismissal horizon.
    Stale,
    /// The activity was ended or finished; it never starts again.
    Tombstoned,
    /// The owner already holds `max_per_owner` active activities. Nothing stored.
    OverOwnerCap,
    /// The service already tracks `max_total` active activities. Nothing stored.
    OverTotalCap,
    /// The activity token is bound to another owner's live or recent activity.
    /// Nothing stored.
    TokenOwnedElsewhere,
    /// The registration was published at or before the recorded deletion
    /// instant. Dropped atomically inside the store script, so a card that
    /// passed the handler's early gate before a purge started cannot land
    /// between the purge's walk and its completion.
    DeletedAccount,
}

/// Result of an `ended` registration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EndOutcome {
    /// A live activity was ended and unscheduled.
    Ended,
    /// The activity was never seen; a tombstone now prevents it from starting.
    TombstonedUnseen,
    /// The activity was already ended, or the event is older than its last update.
    Stale,
}

/// Result of a dead-token answer from Firebase for an activity's send.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeadTokenOutcome {
    /// The first dead-token answer for the stored token: the token is marked and
    /// the activity rescheduled at the retry due time, still live, so the phone
    /// can register a refreshed token meanwhile.
    FirstStrike,
    /// The second dead-token answer in a row for the same stored token: the
    /// activity was finished (tombstoned and unscheduled).
    Finished,
    /// A re-registration replaced the failed token since the claim: the activity
    /// is due now, for its new token, and nothing counts against that token.
    TokenReplaced,
    /// The activity was already ended or finished; it was only unscheduled.
    NotLive,
}

/// Lua shared by every script. `tombstone` keeps owner, order stamp and window,
/// drops both tokens (and the dead-token marker), unschedules the id and clears
/// its owner and device entries.
const PRELUDE: &str = r#"
local PREFIX = 'live_activity:'
local OWNER_PREFIX = 'live_activity_owner:'
local DEVICE_PREFIX = 'live_activity_device:'
local JOBS = 'live_activity_jobs'

local function is_live(id)
  return redis.call('HGET', PREFIX .. id, 'state') == 'active'
end

-- Order stamps are a 20-digit created_at plus event id; the lower id wins a tie.
local function newer(at, eid, last_at, last_id)
  if not last_at then return true end
  if at ~= last_at then return at > last_at end
  return eid < (last_id or '')
end

local function tombstone(id, at, eid)
  local key = PREFIX .. id
  local f = redis.call('HMGET', key, 'owner', 'fcm_hash', 'window_ends_at')
  redis.call('ZREM', JOBS, id)
  if f[1] then
    redis.call('SREM', OWNER_PREFIX .. f[1], id)
    if f[2] then
      local dkey = DEVICE_PREFIX .. f[1] .. ':' .. f[2]
      if redis.call('GET', dkey) == id then redis.call('DEL', dkey) end
    end
  end
  redis.call('HDEL', key, 'fcm_token', 'activity_token', 'fcm_hash', 'dead_fcm_hash')
  redis.call('HSET', key, 'state', 'ended')
  if at then redis.call('HSET', key, 'last_at', at, 'last_id', eid) end
  if f[3] then redis.call('EXPIREAT', key, tonumber(f[3]) + 1800) end
end
"#;

static UPSERT: LazyLock<Script> = LazyLock::new(|| {
    Script::new(&format!(
        "{PRELUDE}{}",
        r#"
local key, okey, dkey, tkey = KEYS[1], KEYS[2], KEYS[3], KEYS[5]
local id, owner, fcm, fcm_hash = ARGV[1], ARGV[2], ARGV[3], ARGV[4]
local reg = cjson.decode(ARGV[5])
local at, eid, due = ARGV[6], ARGV[7], ARGV[8]
local max_owner, max_total = tonumber(ARGV[9]), tonumber(ARGV[10])
local now, exat = tonumber(ARGV[11]), tonumber(ARGV[12])

-- The deletion record, read inside the same script as the write: a card that
-- passed the handler's early gate before the purge started must still be
-- dropped here, or it would land between the purge's walk and its completion
-- and keep receiving updates until its window ended. The record is never
-- cleared, and a card published after the recorded instant is a live
-- signer's restore, so it applies.
local recorded = redis.call('GET', KEYS[6])
if recorded and tonumber(ARGV[13]) <= tonumber(recorded) then
  return {9, ''}
end

-- Union keeping order (stored first), capped at 10.
local function merge(stored_json, incoming)
  local out, seen = {}, {}
  local stored = {}
  if stored_json then stored = cjson.decode(stored_json) end
  for _, list in ipairs({stored, incoming}) do
    for _, v in ipairs(list) do
      if not seen[v] and #out < 10 then
        seen[v] = true
        out[#out + 1] = v
      end
    end
  end
  return cjson.encode(out)
end

-- First owner wins the token until the activity's horizon; refreshed like the hash.
local bound = redis.call('GET', tkey)
if bound and bound ~= owner then return {8, ''} end

local function attach()
  redis.call('SET', tkey, owner, 'EXAT', exat)
  redis.call('SET', dkey, id, 'EXAT', exat)
  redis.call('SADD', okey, id)
  local ttl = redis.call('TTL', okey)
  if ttl < 0 or now + ttl < exat then redis.call('EXPIREAT', okey, exat) end
end

-- The device's current activity, when live and not this one, must be older to be replaced.
local function displaced_or_stale()
  local cur = redis.call('GET', dkey)
  if not cur or cur == id or not is_live(cur) then return false, false end
  local c = redis.call('HMGET', PREFIX .. cur, 'last_at', 'last_id')
  if not newer(at, eid, c[1], c[2]) then return false, true end
  return cur, false
end

if redis.call('EXISTS', key) == 1 then
  local s = redis.call('HMGET', key, 'state', 'last_at', 'last_id', 'post_event_ids', 'fcm_hash', 'window_ends_at')
  if s[1] ~= 'active' then return {4, ''} end
  if not newer(at, eid, s[2], s[3]) then return {3, ''} end
  -- The first registration's window is final: an update cannot renew the hash or binding.
  if s[6] then exat = tonumber(s[6]) + 2100 end
  if exat - 300 <= now then return {3, ''} end
  local displaced, stale = displaced_or_stale()
  if stale then return {3, ''} end
  if displaced then tombstone(displaced) end
  if s[5] and s[5] ~= fcm_hash then
    local old = DEVICE_PREFIX .. owner .. ':' .. s[5]
    if redis.call('GET', old) == id then redis.call('DEL', old) end
    -- A strike belongs to the token it was recorded against.
    redis.call('HDEL', key, 'dead_fcm_hash')
  end
  redis.call('HSET', key,
    'fcm_token', fcm, 'fcm_hash', fcm_hash,
    'post_coordinate', reg.post_coordinate,
    'post_event_ids', merge(s[4], reg.post_event_ids),
    'show_first_run_note', reg.show_first_run_note,
    'last_at', at, 'last_id', eid)
  redis.call('EXPIREAT', key, exat)
  attach()
  if displaced then return {2, displaced} end
  return {1, ''}
end

local prev, stale = displaced_or_stale()
if stale then return {3, ''} end

-- Count live activities, pruning ids whose hash expired or ended. The activity
-- being superseded does not count, so a replacement never trips a cap.
local owned = 0
for _, m in ipairs(redis.call('SMEMBERS', okey)) do
  if not is_live(m) then
    redis.call('SREM', okey, m)
  elseif m ~= prev then
    owned = owned + 1
  end
end
if owned >= max_owner then return {5, ''} end
local total = redis.call('ZCARD', JOBS)
if prev and redis.call('ZSCORE', JOBS, prev) then total = total - 1 end
if total >= max_total then return {6, ''} end

local extra = {}
local ids, score = merge(false, reg.post_event_ids), due
local first_seen, absent = ARGV[11], '0'
local posted, window = reg.posted_at, reg.window_ends_at

if prev then
  local p = redis.call('HMGET', PREFIX .. prev, 'post_coordinate', 'first_seen_at',
    'absent_checks', 'last_content', 'last_sent_at', 'post_event_ids',
    'posted_at', 'window_ends_at')
  if p[1] == reg.post_coordinate then
    -- Apple token rotation: the same post continues under the new token, keeping
    -- its schedule, send state and original window (so its horizon cannot move).
    if p[8] then
      if tonumber(p[8]) + 1800 <= now then return {3, ''} end
      posted, window = p[7] or posted, p[8]
      exat = tonumber(p[8]) + 2100
    end
    first_seen = p[2] or first_seen
    absent = p[3] or absent
    if p[4] then extra[#extra + 1] = 'last_content'; extra[#extra + 1] = p[4] end
    if p[5] then extra[#extra + 1] = 'last_sent_at'; extra[#extra + 1] = p[5] end
    ids = merge(p[6], reg.post_event_ids)
    score = redis.call('ZSCORE', JOBS, prev) or due
  end
  tombstone(prev)
end

local fields = {
  'owner', owner, 'fcm_token', fcm, 'fcm_hash', fcm_hash,
  'activity_token', reg.activity_token, 'post_coordinate', reg.post_coordinate,
  'posted_at', posted, 'window_ends_at', window,
  'show_first_run_note', reg.show_first_run_note,
  'last_at', at, 'last_id', eid, 'state', 'active',
  'post_event_ids', ids, 'first_seen_at', first_seen, 'absent_checks', absent,
}
for _, v in ipairs(extra) do fields[#fields + 1] = v end
redis.call('HSET', key, unpack(fields))
redis.call('EXPIREAT', key, exat)
redis.call('ZADD', JOBS, score, id)
attach()
if prev then return {2, prev} end
return {0, ''}
"#
    ))
});

static END: LazyLock<Script> = LazyLock::new(|| {
    Script::new(&format!(
        "{PRELUDE}{}",
        r#"
local key = KEYS[1]
local id, owner, at, eid = ARGV[1], ARGV[2], ARGV[3], ARGV[4]
if redis.call('EXISTS', key) == 1 then
  local s = redis.call('HMGET', key, 'state', 'last_at')
  if s[1] ~= 'active' then return 2 end
  -- Only a strictly older end is stale: like a deregistration, an end wins a
  -- same-second tie, so the person's end is never lost to an id comparison.
  if s[2] and at < s[2] then return 2 end
  tombstone(id, at, eid)
  return 0
end
redis.call('HSET', key, 'owner', owner, 'last_at', at, 'last_id', eid,
  'state', 'ended', 'window_ends_at', ARGV[5])
redis.call('EXPIREAT', key, tonumber(ARGV[5]) + 1800)
return 1
"#
    ))
});

static CLAIM: LazyLock<Script> = LazyLock::new(|| {
    Script::new(&format!(
        "{PRELUDE}{}",
        r#"
local out = {}
for _, id in ipairs(redis.call('ZRANGEBYSCORE', JOBS, '-inf', ARGV[1], 'LIMIT', 0, ARGV[3])) do
  if is_live(id) then
    redis.call('ZADD', JOBS, ARGV[2], id)
    out[#out + 1] = {id, redis.call('HGETALL', PREFIX .. id)}
  else
    redis.call('ZREM', JOBS, id)
  end
end
return out
"#
    ))
});

static RESCHEDULE: LazyLock<Script> = LazyLock::new(|| {
    Script::new(&format!(
        "{PRELUDE}{}",
        r#"
if is_live(ARGV[1]) then
  redis.call('ZADD', JOBS, ARGV[2], ARGV[1])
  return 1
end
redis.call('ZREM', JOBS, ARGV[1])
return 0
"#
    ))
});

static SET_IF_LIVE: LazyLock<Script> = LazyLock::new(|| {
    Script::new(&format!(
        "{PRELUDE}{}",
        r#"
if not is_live(ARGV[1]) then return 0 end
local fields = {}
for i = 2, #ARGV do fields[#fields + 1] = ARGV[i] end
redis.call('HSET', PREFIX .. ARGV[1], unpack(fields))
return 1
"#
    ))
});

static RECORD_SENT: LazyLock<Script> = LazyLock::new(|| {
    Script::new(&format!(
        "{PRELUDE}{}",
        r#"
local id, sent_hash = ARGV[1], ARGV[2]
if not is_live(id) then return 0 end
local key = PREFIX .. id
redis.call('HSET', key, 'last_content', ARGV[3], 'last_sent_at', ARGV[4])
-- Firebase accepted the token, so its strikes no longer come in a row. Only
-- the token that was sent: a slow worker must not clear a newer token's strike.
if redis.call('HGET', key, 'dead_fcm_hash') == sent_hash then
  redis.call('HDEL', key, 'dead_fcm_hash')
end
return 1
"#
    ))
});

static FINISH: LazyLock<Script> = LazyLock::new(|| {
    Script::new(&format!(
        "{PRELUDE}{}",
        r#"
-- ARGV[2], when present, is the vanish instant of the purge calling this:
-- an activity whose stored `last_at` postdates it is a live signer's
-- restore arriving as a historical vanish is honored late, or racing the
-- purge — and the guard runs inside the same atomic script as the finish,
-- so the read cannot be raced by an update either way.
if ARGV[2] then
  local last = redis.call('HGET', PREFIX .. ARGV[1], 'last_at')
  if last and tonumber(last) > tonumber(ARGV[2]) then
    return -1
  end
end
if is_live(ARGV[1]) then
  tombstone(ARGV[1])
else
  redis.call('ZREM', JOBS, ARGV[1])
end
return 1
"#
    ))
});

static DEAD_TOKEN: LazyLock<Script> = LazyLock::new(|| {
    Script::new(&format!(
        "{PRELUDE}{}",
        r#"
local id, failed, now_ms, retry_ms = ARGV[1], ARGV[2], ARGV[3], ARGV[4]
if not is_live(id) then
  redis.call('ZREM', JOBS, id)
  return 1
end
local s = redis.call('HMGET', PREFIX .. id, 'fcm_hash', 'dead_fcm_hash')
-- A re-registration replaced the failed token: due now, for the new one.
if s[1] ~= failed then
  redis.call('ZADD', JOBS, now_ms, id)
  return 2
end
-- The same token already failed once: it is dead for good.
if s[2] == failed then
  tombstone(id)
  return 0
end
redis.call('HSET', PREFIX .. id, 'dead_fcm_hash', failed)
redis.call('ZADD', JOBS, retry_ms, id)
return 3
"#
    ))
});

fn now_secs() -> Result<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .map_err(|e| ServiceError::Internal(format!("system clock before Unix epoch: {e}")))
}

fn blake3_hex(s: &str) -> String {
    blake3::hash(s.as_bytes()).to_hex().to_string()
}

/// Activity id: blake3 hex of `{owner}:{activity_token}`. Scoping by owner means a
/// signer can only ever address its own records, and the key never holds the token.
pub fn activity_id(owner: &str, activity_token: &str) -> String {
    blake3_hex(&format!("{owner}:{activity_token}"))
}

/// Fixed-width decimal so Lua compares the full u64 order as strings.
fn order_stamp(created_at: u64) -> String {
    format!("{created_at:020}")
}

async fn conn(
    pool: &RedisPool,
) -> Result<bb8_redis::bb8::PooledConnection<'_, crate::redis_connection::PrimaryConnectionManager>>
{
    pool.get()
        .await
        .map_err(|e| ServiceError::Internal(format!("Failed to get Redis connection: {e}")))
}

/// Store or update an `active` registration and schedule it.
///
/// `first_due_ms` is used only when a new schedule is created. An update, or a
/// token rotation for the same post, keeps the first registration's `posted_at`
/// and `window_ends_at`, so the hash's and binding's expiry can never be renewed.
/// A registration whose `window_ends_at` + 1800 s has passed is `Stale`. Caps count live
/// activities: per owner from `live_activity_owner:{owner}`, in total from
/// `ZCARD live_activity_jobs`. A superseded activity (same owner and device)
/// frees its slot for its replacement.
#[allow(clippy::too_many_arguments)]
pub async fn upsert_active(
    pool: &RedisPool,
    owner: &str,
    fcm_token: &str,
    reg: &LiveActivityRegistration,
    event_at: u64,
    event_id: &str,
    first_due_ms: u64,
    max_per_owner: usize,
    max_total: usize,
) -> Result<UpsertOutcome> {
    let id = activity_id(owner, &reg.activity_token);
    let fcm_hash = blake3_hex(fcm_token);
    // Numbers travel as strings so Lua never rounds them through a double.
    let reg_json = serde_json::json!({
        "activity_token": reg.activity_token,
        "post_coordinate": reg.post_coordinate,
        "post_event_ids": reg.post_event_ids,
        "posted_at": reg.posted_at.to_string(),
        "window_ends_at": reg.window_ends_at.to_string(),
        "show_first_run_note": if reg.show_first_run_note { "1" } else { "0" },
    });
    let now = now_secs()?;
    // Past its dismissal horizon the activity is over, and any tombstone for it has
    // expired: storing it would write keys with a past EXAT (deleting the owner set).
    if reg.window_ends_at.saturating_add(TOMBSTONE_GRACE_SECS) <= now {
        return Ok(UpsertOutcome::Stale);
    }
    let exat = reg
        .window_ends_at
        .saturating_add(TOMBSTONE_GRACE_SECS + LIVE_EXTRA_SECS);
    let mut conn = conn(pool).await?;
    let (code, other): (i64, String) = UPSERT
        .key(format!("{ACTIVITY_PREFIX}{id}"))
        .key(format!("{OWNER_PREFIX}{owner}"))
        .key(format!("{DEVICE_PREFIX}{owner}:{fcm_hash}"))
        .key(JOBS_ZSET)
        .key(format!(
            "{TOKEN_OWNER_PREFIX}{}",
            blake3_hex(&reg.activity_token)
        ))
        .key(crate::redis_store::account_purge_tombstone_key_hex(owner))
        .arg(&id)
        .arg(owner)
        .arg(fcm_token)
        .arg(&fcm_hash)
        .arg(reg_json.to_string())
        .arg(order_stamp(event_at))
        .arg(event_id)
        .arg(first_due_ms.to_string())
        .arg(max_per_owner)
        .arg(max_total)
        .arg(now)
        .arg(exat)
        .arg(event_at)
        .invoke_async(&mut *conn)
        .await
        .map_err(ServiceError::Redis)?;
    Ok(match code {
        0 => UpsertOutcome::Created,
        1 => UpsertOutcome::Updated,
        2 => UpsertOutcome::Superseded { previous_id: other },
        3 => UpsertOutcome::Stale,
        4 => UpsertOutcome::Tombstoned,
        5 => UpsertOutcome::OverOwnerCap,
        6 => UpsertOutcome::OverTotalCap,
        8 => UpsertOutcome::TokenOwnedElsewhere,
        9 => UpsertOutcome::DeletedAccount,
        other => {
            return Err(ServiceError::Internal(format!(
                "live activity upsert returned unknown code {other}"
            )))
        }
    })
}

/// Apply an `ended` registration, matched by activity token and owner.
///
/// For an activity never seen, writes a tombstone (owner and order stamp, no
/// tokens) expiring at `reg.window_ends_at` + 1800 s, so a later or replayed
/// `active` never starts it.
pub async fn end_by_token(
    pool: &RedisPool,
    owner: &str,
    reg: &LiveActivityRegistration,
    event_at: u64,
    event_id: &str,
) -> Result<EndOutcome> {
    let id = activity_id(owner, &reg.activity_token);
    let mut conn = conn(pool).await?;
    let code: i64 = END
        .key(format!("{ACTIVITY_PREFIX}{id}"))
        .arg(&id)
        .arg(owner)
        .arg(order_stamp(event_at))
        .arg(event_id)
        .arg(reg.window_ends_at)
        .invoke_async(&mut *conn)
        .await
        .map_err(ServiceError::Redis)?;
    end_outcome(code)
}

/// Maps the END script's return code. An unknown code is an error, as in
/// `upsert_active`, rather than being read as `Stale`.
fn end_outcome(code: i64) -> Result<EndOutcome> {
    match code {
        0 => Ok(EndOutcome::Ended),
        1 => Ok(EndOutcome::TombstonedUnseen),
        2 => Ok(EndOutcome::Stale),
        other => Err(ServiceError::Internal(format!(
            "live activity end returned unknown code {other}"
        ))),
    }
}

fn field<'a>(h: &'a HashMap<String, String>, name: &str, id: &str) -> Result<&'a str> {
    h.get(name).map(String::as_str).ok_or_else(|| {
        ServiceError::Internal(format!("live activity {id} is missing field {name}"))
    })
}

fn number<T: std::str::FromStr>(h: &HashMap<String, String>, name: &str, id: &str) -> Result<T> {
    field(h, name, id)?
        .parse()
        .map_err(|_| ServiceError::Internal(format!("live activity {id} has a bad {name}")))
}

fn parse_stored(id: String, h: HashMap<String, String>) -> Result<StoredActivity> {
    let post_event_ids: Vec<String> = serde_json::from_str(field(&h, "post_event_ids", &id)?)
        .map_err(|_| {
            ServiceError::Internal(format!("live activity {id} has bad post_event_ids"))
        })?;
    let registration = LiveActivityRegistration {
        activity_token: field(&h, "activity_token", &id)?.to_string(),
        post_coordinate: field(&h, "post_coordinate", &id)?.to_string(),
        post_event_ids,
        posted_at: number(&h, "posted_at", &id)?,
        window_ends_at: number(&h, "window_ends_at", &id)?,
        show_first_run_note: field(&h, "show_first_run_note", &id)? == "1",
        state: ActivityState::Active,
    };
    Ok(StoredActivity {
        owner: field(&h, "owner", &id)?.to_string(),
        fcm_token: field(&h, "fcm_token", &id)?.to_string(),
        registration,
        first_seen_at: number(&h, "first_seen_at", &id)?,
        absent_checks: number(&h, "absent_checks", &id)?,
        last_content: h
            .get("last_content")
            .and_then(|s| serde_json::from_str(s).ok()),
        id,
    })
}

/// Claim up to `limit` due activities, leasing each by rescoring it to `now_ms + lease_ms`.
///
/// Members whose hash is gone or tombstoned are dropped from the schedule. A hash
/// that cannot be parsed is left out of the batch and finished, so it is not claimed
/// again every lease; a failure to finish it is logged and the batch still returns.
pub async fn claim_due(
    pool: &RedisPool,
    now_ms: u64,
    lease_ms: u64,
    limit: usize,
) -> Result<Vec<StoredActivity>> {
    let rows: Vec<(String, HashMap<String, String>)> = {
        let mut conn = conn(pool).await?;
        CLAIM
            .key(JOBS_ZSET)
            .arg(now_ms.to_string())
            .arg(now_ms.saturating_add(lease_ms).to_string())
            .arg(limit)
            .invoke_async(&mut *conn)
            .await
            .map_err(ServiceError::Redis)?
    };
    let mut claimed = Vec::with_capacity(rows.len());
    for (id, hash) in rows {
        match parse_stored(id.clone(), hash) {
            Ok(stored) => claimed.push(stored),
            Err(e) => {
                tracing::warn!(activity_id = %id, error = %e, "finishing unreadable live activity");
                // The rest of the batch is already leased: never drop it for this row.
                if let Err(e) = finish(pool, &id).await {
                    tracing::warn!(activity_id = %id, error = %e, "could not finish unreadable live activity");
                }
            }
        }
    }
    Ok(claimed)
}

/// Schedule a live activity's next run. Returns false, and leaves it unscheduled,
/// when the hash is gone or tombstoned, so a slow worker cannot revive a finished job.
pub async fn reschedule(pool: &RedisPool, id: &str, due_ms: u64) -> Result<bool> {
    let mut conn = conn(pool).await?;
    let revived: i64 = RESCHEDULE
        .key(JOBS_ZSET)
        .key(format!("{ACTIVITY_PREFIX}{id}"))
        .arg(id)
        .arg(due_ms.to_string())
        .invoke_async(&mut *conn)
        .await
        .map_err(ServiceError::Redis)?;
    Ok(revived == 1)
}

async fn set_if_live(pool: &RedisPool, id: &str, fields: &[(&str, String)]) -> Result<()> {
    let mut conn = conn(pool).await?;
    let mut invocation = SET_IF_LIVE.key(format!("{ACTIVITY_PREFIX}{id}"));
    invocation.arg(id);
    for (name, value) in fields {
        invocation.arg(*name).arg(value);
    }
    let _: i64 = invocation
        .invoke_async(&mut *conn)
        .await
        .map_err(ServiceError::Redis)?;
    Ok(())
}

/// Record the content state of a successful send to `fcm_token`. No-op unless
/// the activity is live.
///
/// Also clears the dead-token strike when it was recorded against `fcm_token`,
/// so only dead-token answers that come in a row finish the activity. A strike
/// against another (newer) token is kept.
pub async fn record_sent(
    pool: &RedisPool,
    id: &str,
    fcm_token: &str,
    content_json: &str,
    sent_at: u64,
) -> Result<()> {
    let mut conn = conn(pool).await?;
    let _: i64 = RECORD_SENT
        .key(format!("{ACTIVITY_PREFIX}{id}"))
        .arg(id)
        .arg(blake3_hex(fcm_token))
        .arg(content_json)
        .arg(sent_at.to_string())
        .invoke_async(&mut *conn)
        .await
        .map_err(ServiceError::Redis)?;
    Ok(())
}

/// Store the consecutive-absence count. No-op unless the activity is live.
pub async fn set_absent_checks(pool: &RedisPool, id: &str, count: u32) -> Result<()> {
    set_if_live(pool, id, &[("absent_checks", count.to_string())]).await
}

/// True when the activity exists and is not tombstoned. Check right before any end send.
pub async fn is_live(pool: &RedisPool, id: &str) -> Result<bool> {
    let mut conn = conn(pool).await?;
    let state: Option<String> = redis::cmd("HGET")
        .arg(format!("{ACTIVITY_PREFIX}{id}"))
        .arg("state")
        .query_async(&mut *conn)
        .await
        .map_err(ServiceError::Redis)?;
    Ok(state.as_deref() == Some("active"))
}

/// Finish an activity: tombstone it (both tokens dropped) and unschedule it.
/// Harmless for an unknown or already finished id.
pub async fn finish(pool: &RedisPool, id: &str) -> Result<()> {
    let mut conn = conn(pool).await?;
    let _: i64 = FINISH
        .key(format!("{ACTIVITY_PREFIX}{id}"))
        .key(JOBS_ZSET)
        .arg(id)
        .invoke_async(&mut *conn)
        .await
        .map_err(ServiceError::Redis)?;
    Ok(())
}

/// Finish an activity unless its stored `last_at` postdates the vanish
/// instant — the account-deletion purge's instant guard. Returns `false`
/// when the activity is newer state and was kept: a historical vanish
/// fetched after the account re-registered must not end the restore, and a
/// card landing while the purge runs is kept the same way, atomically with
/// the guard inside the finish script itself.
pub async fn finish_before(pool: &RedisPool, id: &str, vanish_created_at: u64) -> Result<bool> {
    let mut conn = conn(pool).await?;
    let code: i64 = FINISH
        .key(format!("{ACTIVITY_PREFIX}{id}"))
        .key(JOBS_ZSET)
        .arg(id)
        .arg(vanish_created_at)
        .invoke_async(&mut *conn)
        .await
        .map_err(ServiceError::Redis)?;
    Ok(code >= 0)
}

/// Deletes a token binding, but only while it still names this owner.
///
/// The binding is first-owner-wins, so in every reachable state it maps
/// either to this owner or to nothing; the guard keeps a racing re-registration
/// from another owner safe anyway.
static DELETE_BINDING_IF_OWNER: LazyLock<Script> = LazyLock::new(|| {
    Script::new(
        r#"
        if redis.call('GET', KEYS[1]) == ARGV[1] then
          return redis.call('DEL', KEYS[1])
        end
        return 0
    "#,
    )
});

/// Remove every Live Activity an account owns: the account-deletion purge's
/// Live Activity leg.
///
/// `vanish_created_at` is the publication instant of the vanish being
/// honored. An activity whose stored `last_at` postdates it is newer state —
/// a card re-registered after the deletion, which a historical vanish
/// fetched late must not end — and it is kept, membership and token binding
/// included, with the guard inside the atomic finish script so the read
/// cannot be raced.
///
/// The worker sends with the FCM token stored in each activity hash,
/// independent of `user_tokens`, so without this a deleted account's device
/// would keep receiving updates until its window's horizon and the token and
/// owner data would survive just as long. Each activity named by
/// `live_activity_owner:{owner}` is ended through [`finish`], which drops
/// both tokens, clears the owner and device entries and unschedules the id,
/// while the tombstone hash deliberately survives until
/// `window_ends_at` + [`TOMBSTONE_GRACE_SECS`] so a replayed `active` cannot
/// restart a card for the deleted account. The binding of each activity
/// ended here — it holds nothing but the owner's pubkey — is deleted too,
/// and the owner set key is removed last. The binding key embeds
/// `blake3(activity_token)`, which the tombstone erases, so each token is
/// read before its activity is finished.
///
/// One residual is unreachable and deliberately kept: the token binding of
/// an activity that ended *before* the purge. Ending erases the id from the
/// owner set and the token from the hash, so no walk over the account's
/// records can name the binding key, and deleting a binding at end time
/// instead would free a still-secret activity token for another signer
/// before its horizon — the anti-hijack binding deliberately outlives the
/// tombstone (see the `tombstone` script). Such a binding holds only the
/// owner's pubkey and expires at its activity's horizon, a few hours after
/// the vanished account's last post at most.
///
/// The walk is bounded by the per-owner cap, and it finishes and removes the
/// owner's ids in batches through an atomic finalize script that deletes the
/// owner set only once it is empty, because the registration path is not
/// atomic with the purge: the account-write gate drops any registration
/// published before the deletion record from the moment the purge starts —
/// delayed deliveries and relay replays included — but one landing *while*
/// the purge runs for a signer who re-registered postdates that record and
/// can still race; a membership deleted out from under such an id would
/// orphan its hash, its stored FCM token, and its job entry. A registration
/// that survives all of that still lives no longer than its activity's own
/// window.
///
/// Returns how many activities the owner set named plus the token bindings
/// and owner keys removed.
pub async fn purge_owner(pool: &RedisPool, owner: &str, vanish_created_at: u64) -> Result<u64> {
    // Finish every activity in `ids` whose stored `last_at` does not
    // postdate the vanish, and read each binding key before finishing (the
    // tombstone drops `activity_token`, and the key cannot be derived from
    // the id); finish the activities, then delete the bindings — the first
    // owner of a token holds it, so the guard keeps a foreign binding
    // intact. Each binding key is paired with its id, because an activity
    // kept as newer state keeps its binding too: a historical vanish
    // fetched after a restore must not weaken the restored card's
    // anti-hijack binding. Activities kept as newer state keep their set
    // membership too, so the finalize script below must remove exactly the
    // finished ids.
    async fn finish_batch(
        pool: &RedisPool,
        ids: &[String],
        owner: &str,
        vanish_created_at: u64,
    ) -> Result<(u64, Vec<String>)> {
        let mut binding_keys = Vec::with_capacity(ids.len());
        {
            let mut conn = conn(pool).await?;
            for id in ids {
                let token: Option<String> = redis::cmd("HGET")
                    .arg(format!("{ACTIVITY_PREFIX}{id}"))
                    .arg("activity_token")
                    .query_async(&mut *conn)
                    .await
                    .map_err(ServiceError::Redis)?;
                binding_keys.push(token.map(|token| {
                    format!("{TOKEN_OWNER_PREFIX}{}", blake3_hex(&token))
                }));
            }
        }

        let mut finished = Vec::with_capacity(ids.len());
        let mut finished_bindings = Vec::new();
        for (id, binding_key) in ids.iter().zip(binding_keys) {
            if finish_before(pool, id, vanish_created_at).await? {
                finished.push(id.clone());
                if let Some(key) = binding_key {
                    finished_bindings.push(key);
                }
            } else {
                tracing::debug!(
                    activity_prefix = %id.chars().take(8).collect::<String>(),
                    "Keeping Live Activity updated after the vanish; it is newer state"
                );
            }
        }

        let mut removed = finished.len() as u64;
        if !finished_bindings.is_empty() {
            let mut conn = conn(pool).await?;
            for key in &finished_bindings {
                let deleted: i64 = DELETE_BINDING_IF_OWNER
                    .key(key)
                    .arg(owner)
                    .invoke_async(&mut *conn)
                    .await
                    .map_err(ServiceError::Redis)?;
                removed += deleted.max(0) as u64;
            }
        }
        Ok((removed, finished))
    }

    let ids: Vec<String> = {
        let mut conn = conn(pool).await?;
        redis::cmd("SMEMBERS")
            .arg(format!("{OWNER_PREFIX}{owner}"))
            .query_async(&mut *conn)
            .await
            .map_err(ServiceError::Redis)?
    };

    // Finish every batch and remove it from the owner set atomically, then
    // re-check: an upsert racing the purge can add an id after a read, and an
    // unconditional `DEL` of the owner set would erase that membership,
    // orphaning the card's hash, its stored FCM token, and its job entry —
    // with nothing left for a retry purge to find. The finalize script
    // removes exactly the finished ids, deletes the set only when it is
    // empty, and returns what is left; the loop finishes any late arrival
    // and finalizes again. The account-write gate blocks the account's
    // registrations from the moment the purge starts, so late arrivals are
    // post-deletion writes — a live signer's — and a genuinely new card
    // simply re-creates the set with its own SADD afterwards.
    static FINALIZE_OWNER_SCRIPT: LazyLock<Script> = LazyLock::new(|| {
        Script::new(
            r#"
            for i = 2, #ARGV do
              redis.call('SREM', KEYS[1], ARGV[i])
            end
            local left = redis.call('SMEMBERS', KEYS[1])
            if #left == 0 then
              redis.call('DEL', KEYS[1])
            end
            return left
            "#,
        )
    });

    let mut pending = ids;
    // Ids kept as newer state by `finish_batch`. A kept activity's
    // `last_at` only ever moves forward, so it can never become finishable
    // within one purge: re-reading a kept id is pure waste, and would only
    // re-trip the four-pass race warning below. Kept ids stay members until
    // the account's next genuine vanish or their own horizon.
    let mut kept: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut removed = 0u64;
    const PURGE_PASSES: usize = 4;
    for pass in 0..PURGE_PASSES {
        let attempt: Vec<String> = pending
            .drain(..)
            .filter(|id| !kept.contains(id))
            .collect();
        if attempt.is_empty() {
            break;
        }
        let (batch_removed, finished) =
            finish_batch(pool, &attempt, owner, vanish_created_at).await?;
        removed += batch_removed;
        for id in &attempt {
            if !finished.contains(id) {
                kept.insert(id.clone());
            }
        }
        let mut conn = conn(pool).await?;
        let mut invocation = FINALIZE_OWNER_SCRIPT.prepare_invoke();
        invocation.key(format!("{OWNER_PREFIX}{owner}"));
        for id in &finished {
            invocation.arg(id);
        }
        let left: Vec<String> = invocation
            .invoke_async(&mut *conn)
            .await
            .map_err(ServiceError::Redis)?;
        drop(conn);
        pending = left;
        if pass + 1 == PURGE_PASSES {
            // Only ids that are neither finished nor kept count as stuck —
            // a kept id is a restore this purge must leave alone, not a
            // race it failed to win.
            let stuck: Vec<&String> = pending
                .iter()
                .filter(|id| !kept.contains(*id))
                .collect();
            if !stuck.is_empty() {
                tracing::warn!(
                    owner,
                    remaining = stuck.len(),
                    "Live Activity purge left ids it could not remove; a live signer is racing the purge"
                );
            }
        }
    }

    Ok(removed)
}

/// Apply Firebase's dead-token answer for a send to `fcm_token`, atomically.
///
/// A dead-token answer can race the phone's 3079 carrying its refreshed Firebase
/// token, so one answer never ends the card. Strikes count only in a row: a
/// successful send ([`record_sent`]) or a new token clears the marker.
/// - the first answer for the stored token marks it (`dead_fcm_hash`) and
///   reschedules the activity at `retry_due_ms`, giving the phone time to
///   register a new token;
/// - a second answer while the stored token is still the marked one finishes
///   the activity, like [`finish`];
/// - when a re-registration has replaced `fcm_token` since the claim, the
///   activity is due at `now_ms` for its new token, and no strike is recorded.
///
/// A person's end is unaffected: an ended activity is never revived here.
pub async fn record_dead_token(
    pool: &RedisPool,
    id: &str,
    fcm_token: &str,
    now_ms: u64,
    retry_due_ms: u64,
) -> Result<DeadTokenOutcome> {
    let mut conn = conn(pool).await?;
    let code: i64 = DEAD_TOKEN
        .key(format!("{ACTIVITY_PREFIX}{id}"))
        .key(JOBS_ZSET)
        .arg(id)
        .arg(blake3_hex(fcm_token))
        .arg(now_ms.to_string())
        .arg(retry_due_ms.to_string())
        .invoke_async(&mut *conn)
        .await
        .map_err(ServiceError::Redis)?;
    dead_token_outcome(code)
}

/// Maps the DEAD_TOKEN script's return code. An unknown code is an error, as in
/// `upsert_active` and `end_by_token`.
fn dead_token_outcome(code: i64) -> Result<DeadTokenOutcome> {
    match code {
        0 => Ok(DeadTokenOutcome::Finished),
        1 => Ok(DeadTokenOutcome::NotLive),
        2 => Ok(DeadTokenOutcome::TokenReplaced),
        3 => Ok(DeadTokenOutcome::FirstStrike),
        other => Err(ServiceError::Internal(format!(
            "live activity dead-token answer returned unknown code {other}"
        ))),
    }
}

/// Age in seconds of the oldest due activity, or `None` when nothing is due.
pub async fn oldest_due_age_secs(pool: &RedisPool, now_ms: u64) -> Result<Option<u64>> {
    let mut conn = conn(pool).await?;
    let head: Vec<(String, u64)> = redis::cmd("ZRANGEBYSCORE")
        .arg(JOBS_ZSET)
        .arg("-inf")
        .arg(now_ms)
        .arg("LIMIT")
        .arg(0)
        .arg(1)
        .arg("WITHSCORES")
        .query_async(&mut *conn)
        .await
        .map_err(ServiceError::Redis)?;
    Ok(head
        .first()
        .map(|(_, due)| now_ms.saturating_sub(*due) / 1000))
}

/// Number of scheduled (active) activities, the same on every replica.
pub async fn active_count(pool: &RedisPool) -> Result<u64> {
    let mut conn = conn(pool).await?;
    redis::cmd("ZCARD")
        .arg(JOBS_ZSET)
        .query_async(&mut *conn)
        .await
        .map_err(ServiceError::Redis)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn end_outcome_maps_known_codes() {
        assert!(matches!(end_outcome(0), Ok(EndOutcome::Ended)));
        assert!(matches!(end_outcome(1), Ok(EndOutcome::TombstonedUnseen)));
        assert!(matches!(end_outcome(2), Ok(EndOutcome::Stale)));
    }

    #[test]
    fn dead_token_outcome_maps_known_codes() {
        assert!(matches!(
            dead_token_outcome(0),
            Ok(DeadTokenOutcome::Finished)
        ));
        assert!(matches!(
            dead_token_outcome(1),
            Ok(DeadTokenOutcome::NotLive)
        ));
        assert!(matches!(
            dead_token_outcome(2),
            Ok(DeadTokenOutcome::TokenReplaced)
        ));
        assert!(matches!(
            dead_token_outcome(3),
            Ok(DeadTokenOutcome::FirstStrike)
        ));
    }

    #[test]
    fn dead_token_outcome_rejects_unknown_codes() {
        for code in [-1, 4, 99] {
            let e = dead_token_outcome(code).unwrap_err();
            assert!(
                e.to_string().contains(&format!("unknown code {code}")),
                "{e}"
            );
        }
    }

    #[test]
    fn end_outcome_rejects_unknown_codes() {
        for code in [-1, 3, 99] {
            let e = end_outcome(code).unwrap_err();
            assert!(
                e.to_string().contains(&format!("unknown code {code}")),
                "{e}"
            );
        }
    }
}
