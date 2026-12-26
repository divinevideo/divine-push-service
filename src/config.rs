use serde::{Deserialize, Deserializer};

// Re-export config crate error if needed, or use custom error
pub use config::ConfigError;

fn deserialize_comma_separated<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum StringOrVec {
        String(String),
        Vec(Vec<String>),
    }

    match StringOrVec::deserialize(deserializer)? {
        StringOrVec::Vec(v) => Ok(v),
        StringOrVec::String(s) if s.is_empty() => Ok(Vec::new()),
        StringOrVec::String(s) => Ok(s.split(',').map(|p| p.trim().to_string()).collect()),
    }
}

#[derive(Debug, Deserialize, Clone)]
pub struct Settings {
    pub nostr: NostrSettings,
    pub service: ServiceSettings,
    pub redis: RedisSettings,
    pub app: AppConfig, // Single app instead of Vec<AppConfig>
    pub cleanup: CleanupSettings,
    #[serde(default = "default_server_settings")]
    pub server: ServerSettings,
    #[serde(default)]
    pub notification: NotificationSettings,
    #[serde(default)]
    pub campaign_delivery: CampaignDeliverySettings,
    #[serde(default)]
    pub live_activity: LiveActivitySettings,
    #[serde(default)]
    pub dm: DmSettings,
}

/// Contact direct-message pushes gated by the recipient's push tickets.
///
/// Env override: `NOSTR_PUSH__DM__<FIELD>`, e.g.
/// `NOSTR_PUSH__DM__CONTACT_ENABLED=true`.
#[derive(Deserialize, Clone)]
pub struct DmSettings {
    /// Rollout switch for `direct_message` requests. Off by default: every
    /// contact request is acknowledged and delivers nothing.
    #[serde(default)]
    pub contact_enabled: bool,
    /// HMAC key for the per-ticket collapse pseudonym. Contact pushes are
    /// refused while it is unset; the raw ticket hash is never used instead.
    #[serde(default)]
    pub collapse_secret: Option<String>,
    /// Contact pushes one recipient may receive per rolling hour.
    #[serde(default = "default_contact_hourly_cap")]
    pub contact_hourly_cap: u64,
    /// One decision per recipient and ticket within this many seconds.
    #[serde(default = "default_contact_window_secs")]
    pub contact_window_secs: u64,
}

/// Shortest accepted collapse secret: a full 256-bit HMAC key.
const MIN_COLLAPSE_SECRET_BYTES: usize = 32;

/// Longest accepted decision window: the one-day lifetime of the contact
/// reservation that owns it. Redis also rejects a far larger expiry at send
/// time, after the reservation was already charged.
const MAX_CONTACT_WINDOW_SECS: u64 = 86_400;

fn default_contact_hourly_cap() -> u64 {
    60
}

fn default_contact_window_secs() -> u64 {
    30
}

impl Default for DmSettings {
    fn default() -> Self {
        Self {
            contact_enabled: false,
            collapse_secret: None,
            contact_hourly_cap: default_contact_hourly_cap(),
            contact_window_secs: default_contact_window_secs(),
        }
    }
}

impl std::fmt::Debug for DmSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DmSettings")
            .field("contact_enabled", &self.contact_enabled)
            .field(
                "collapse_secret",
                &self.collapse_secret.as_ref().map(|_| "<redacted>"),
            )
            .field("contact_hourly_cap", &self.contact_hourly_cap)
            .field("contact_window_secs", &self.contact_window_secs)
            .finish()
    }
}

impl DmSettings {
    /// Rejects values that would silently disable or unbound contact pushes.
    pub fn validate(&self) -> Result<(), String> {
        if self
            .collapse_secret
            .as_deref()
            .is_some_and(|secret| secret.len() < MIN_COLLAPSE_SECRET_BYTES)
        {
            return Err(format!(
                "dm.collapse_secret must be at least {MIN_COLLAPSE_SECRET_BYTES} bytes when configured"
            ));
        }
        if self.contact_hourly_cap == 0 {
            return Err("dm.contact_hourly_cap must be greater than 0".to_string());
        }
        if self.contact_window_secs == 0 {
            return Err("dm.contact_window_secs must be greater than 0".to_string());
        }
        if self.contact_window_secs > MAX_CONTACT_WINDOW_SECS {
            return Err(format!(
                "dm.contact_window_secs must be at most {MAX_CONTACT_WINDOW_SECS}"
            ));
        }
        Ok(())
    }
}

/// iOS Live Activity updates for a just-published post.
///
/// Env override: `NOSTR_PUSH__LIVE_ACTIVITY__<FIELD>`.
#[derive(Debug, Deserialize, Clone)]
pub struct LiveActivitySettings {
    /// Off by default. Disabled: no worker is spawned and no active activity is
    /// stored or sent; an `ended` registration is still tombstoned.
    #[serde(default)]
    pub enabled: bool,
    /// Origin of the Funnelcake API (scheme, host, optional port; no path).
    #[serde(default)]
    pub funnelcake_base_url: String,
    /// Seconds between updates for one activity.
    #[serde(default = "default_la_cadence_secs")]
    pub cadence_secs: u64,
    /// Milliseconds between worker polls of the due set.
    #[serde(default = "default_la_poll_millis")]
    pub poll_millis: u64,
    /// Timeout for one Funnelcake request.
    #[serde(default = "default_la_request_timeout_secs")]
    pub request_timeout_secs: u64,
    /// Lease taken on a due activity while it is being processed.
    #[serde(default = "default_la_lease_secs")]
    pub lease_secs: u64,
    /// Deadline for one worker tick.
    #[serde(default = "default_la_tick_deadline_secs")]
    pub tick_deadline_secs: u64,
    /// Concurrent sends per tick. Capped at 8 to stay under the 10-connection
    /// Redis pool.
    #[serde(default = "default_la_max_concurrency")]
    pub max_concurrency: usize,
    /// Active activities one owner may hold. A new activity past this is refused
    /// (nothing stored); superseding one on the same device does not count as new.
    #[serde(default = "default_la_max_active_per_owner")]
    pub max_active_per_owner: usize,
    /// Active activities across all owners that this service will track.
    #[serde(default = "default_la_max_active_total")]
    pub max_active_total: usize,
    /// Per-replica budget of `/views` fallback lookups per minute (under
    /// Funnelcake's 300/min general limit).
    #[serde(default = "default_la_views_lookups_per_minute")]
    pub views_lookups_per_minute: u32,
}

impl Default for LiveActivitySettings {
    fn default() -> Self {
        Self {
            enabled: false,
            funnelcake_base_url: String::new(),
            cadence_secs: default_la_cadence_secs(),
            poll_millis: default_la_poll_millis(),
            request_timeout_secs: default_la_request_timeout_secs(),
            lease_secs: default_la_lease_secs(),
            tick_deadline_secs: default_la_tick_deadline_secs(),
            max_concurrency: default_la_max_concurrency(),
            max_active_per_owner: default_la_max_active_per_owner(),
            max_active_total: default_la_max_active_total(),
            views_lookups_per_minute: default_la_views_lookups_per_minute(),
        }
    }
}

impl LiveActivitySettings {
    /// Checks timing and concurrency invariants, and the Funnelcake URL when enabled.
    pub fn validate(&self) -> Result<(), String> {
        if !(1..=8).contains(&self.max_concurrency) {
            return Err("live_activity.max_concurrency must be between 1 and 8".to_string());
        }
        // A zero timeout fails every Funnelcake request at once, and a zero tick
        // deadline releases every claimed batch unprocessed: both stop all
        // updates while the service looks healthy.
        for (name, zero) in [
            ("cadence_secs", self.cadence_secs == 0),
            ("poll_millis", self.poll_millis == 0),
            ("request_timeout_secs", self.request_timeout_secs == 0),
            ("tick_deadline_secs", self.tick_deadline_secs == 0),
            ("max_active_per_owner", self.max_active_per_owner == 0),
            ("max_active_total", self.max_active_total == 0),
            (
                "views_lookups_per_minute",
                self.views_lookups_per_minute == 0,
            ),
        ] {
            if zero {
                return Err(format!("live_activity.{name} must be greater than 0"));
            }
        }
        let worst_tick = self
            .tick_deadline_secs
            .saturating_add(self.request_timeout_secs.max(10));
        if worst_tick >= self.lease_secs {
            return Err(format!(
                "live_activity.tick_deadline_secs + max(10, request_timeout_secs) ({worst_tick}) must be below lease_secs ({})",
                self.lease_secs
            ));
        }
        if self.enabled {
            validate_funnelcake_base_url(&self.funnelcake_base_url)
                .map_err(|e| format!("live_activity.funnelcake_base_url: {e}"))?;
        }
        Ok(())
    }
}

/// Accepts an origin-only Funnelcake URL: `https`, or `http` only for in-cluster
/// and loopback hosts. Rejects userinfo, a path, a query and a fragment.
pub fn validate_funnelcake_base_url(url: &str) -> Result<(), String> {
    let parsed = reqwest::Url::parse(url).map_err(|e| format!("not a valid URL: {e}"))?;
    let host = parsed.host_str().ok_or("missing host")?;
    match parsed.scheme() {
        "https" => {}
        "http" => {
            let host = host.trim_start_matches('[').trim_end_matches(']');
            let local = host.ends_with(".svc.cluster.local")
                || host.ends_with(".svc")
                || matches!(host, "localhost" | "127.0.0.1" | "::1");
            if !local {
                return Err("http is only allowed for in-cluster and loopback hosts".to_string());
            }
        }
        other => return Err(format!("unsupported scheme {other}")),
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("must not contain userinfo".to_string());
    }
    if !(parsed.path().is_empty() || parsed.path() == "/") {
        return Err("must not contain a path".to_string());
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err("must not contain a query or fragment".to_string());
    }
    Ok(())
}

fn default_la_cadence_secs() -> u64 {
    180
}
fn default_la_poll_millis() -> u64 {
    1000
}
fn default_la_request_timeout_secs() -> u64 {
    10
}
fn default_la_lease_secs() -> u64 {
    120
}
fn default_la_tick_deadline_secs() -> u64 {
    90
}
fn default_la_max_concurrency() -> usize {
    8
}
fn default_la_max_active_per_owner() -> usize {
    5
}
fn default_la_max_active_total() -> usize {
    5000
}
fn default_la_views_lookups_per_minute() -> u32 {
    100
}

/// Collecting campaign notifications from `divine-engagement`.
///
/// This service pulls; `divine-engagement` has no inbound path to the cluster.
/// Authentication is a Cloudflare Access service token scoped to that tool's
/// internal delivery API. See divine-engagement/docs/push-service-contract.md.
#[derive(Debug, Deserialize, Clone)]
pub struct CampaignDeliverySettings {
    /// Off by default. Merging this must not start polling anything.
    ///
    /// Turning it on also requires a `divine-engagement` that serves `leaseId`
    /// on every pending delivery. Every result echoes that field, and an
    /// upstream that does not send it fails the decode of the whole batch, so
    /// against an older one nothing is collected at all. Campaign delivery
    /// publishes no metrics, so that state shows up only as a poll error every
    /// `poll_interval_secs`. Deploy this service's support for the field first,
    /// then that one, then flip this.
    #[serde(default)]
    pub enabled: bool,
    /// Base URL of divine-engagement, e.g. https://engagement.admin.divine.video
    #[serde(default)]
    pub api_base_url: String,
    #[serde(default)]
    pub access_client_id: String,
    #[serde(default)]
    pub access_client_secret: String,
    #[serde(default = "default_campaign_poll_interval")]
    pub poll_interval_secs: u64,
    #[serde(default = "default_campaign_batch_size")]
    pub batch_size: u32,
    /// How long a delivered idempotency key is remembered, so a re-offered
    /// lease cannot produce a second push.
    #[serde(default = "default_campaign_dedup_ttl")]
    pub dedup_ttl_secs: u64,
    /// Staff-only bridge that bypasses in-band campaign consent and timezone
    /// checks. Keep false for normal delivery; divine-engagement independently
    /// restricts this bridge to its internal-test segment.
    #[serde(default)]
    pub allow_unverified_consent: bool,
    /// Seconds between opt-in roster uploads to divine-engagement.
    ///
    /// Zero disables the publisher. Deliberately separate from `enabled`: the
    /// delivery poller and the roster uploader turn on independently.
    #[serde(default = "default_roster_publish_interval")]
    pub roster_publish_interval_secs: u64,
}

impl Default for CampaignDeliverySettings {
    fn default() -> Self {
        Self {
            enabled: false,
            api_base_url: String::new(),
            access_client_id: String::new(),
            access_client_secret: String::new(),
            poll_interval_secs: default_campaign_poll_interval(),
            batch_size: default_campaign_batch_size(),
            dedup_ttl_secs: default_campaign_dedup_ttl(),
            allow_unverified_consent: false,
            roster_publish_interval_secs: default_roster_publish_interval(),
        }
    }
}

fn default_roster_publish_interval() -> u64 {
    0
}

fn default_campaign_poll_interval() -> u64 {
    30
}

fn default_campaign_batch_size() -> u32 {
    100
}

fn default_campaign_dedup_ttl() -> u64 {
    60 * 60 * 24 * 7
}

#[derive(Debug, Deserialize, Clone)]
pub struct NostrSettings {
    pub relay_url: String,
    /// Maximum silence before the listener resubscribes, and the recovery
    /// window before continued silence makes the listener unhealthy.
    #[serde(default = "default_event_silence_timeout")]
    pub event_silence_timeout_secs: u64,
    #[serde(default)]
    pub profile_relays: Vec<String>,
    #[serde(default = "default_profile_cache_ttl")]
    pub profile_cache_ttl_secs: u64,
    /// Currently inert: no code reads this. The profile fetch that an operator
    /// would reach for it to bound is hard-coded to five seconds in
    /// `MentionParser::fetch_from_relays`. Left in place rather than removed
    /// because deleting it would break existing config files, but do not expect
    /// changing it to affect anything.
    #[serde(default = "default_query_timeout")]
    pub query_timeout_secs: u64,
}

fn default_event_silence_timeout() -> u64 {
    300
}

fn default_profile_cache_ttl() -> u64 {
    300 // 5 minutes
}

fn default_query_timeout() -> u64 {
    3
}

#[derive(Debug, Deserialize, Clone)]
pub struct ServiceSettings {
    /// Shared limits applied to social, summary, and campaign sends.
    #[serde(default)]
    pub delivery: crate::notification_delivery::DeliverySettings,
    pub private_key_hex: Option<String>,
    #[serde(default = "default_process_window_days")]
    pub process_window_days: i64,
    /// How far back the startup and reconnect fetches look for NIP-62 vanish
    /// requests, in days.
    ///
    /// Longer than the control-event window on purpose: a vanish is a one-shot
    /// deletion signal that never goes stale, the purge is idempotent, and an
    /// outage that outlasts the window is the only way a deletion can be
    /// permanently missed. The handler exempts kind 62 from the replay
    /// horizon to match, so fetched events are honored whatever their age.
    #[serde(default = "default_account_deletion_window_days")]
    pub account_deletion_window_days: i64,
    /// How many account purges may start per hour, across every replica.
    ///
    /// Each purge walks the keyspace several times on the single-threaded
    /// handler loop. The per-account gate bounds repeated vanishes from one
    /// signer, but not a flood of vanish events from unlimited fresh keys;
    /// this global fixed-window limit does. Only admitted purges are
    /// counted, so a flood of denials cannot saturate the window and starve
    /// real deletions. A denied event is left unclaimed, and the listener's
    /// hourly vanish refetch, every relay reconnect, and every restart
    /// re-fetch the same vanish window, so a legitimate event retried under
    /// a flood still completes once budget frees up. Raise it for a planned
    /// mass-deletion run.
    #[serde(default = "default_account_purge_max_per_hour")]
    pub account_purge_max_per_hour: u64,
    /// Page size for vanish requests pulled during the deletion-window fetch.
    ///
    /// The fetch pages backward through the window with `until` and this
    /// page size, mirroring the notify-list replay: a relay may cap a REQ
    /// to its newest N events, so one unbounded query over a 30-day window
    /// can silently omit every older vanish, and the hourly refetch would
    /// keep repeating the same newest page forever. This is also the safety
    /// valve on memory and queue depth against a flood of kind-62 events.
    #[serde(default = "default_account_deletion_history_limit")]
    pub account_deletion_history_limit: usize,
    #[serde(default = "default_processed_event_ttl")]
    pub processed_event_ttl_secs: u64,
    /// Retention for successful per-recipient video-coordinate deliveries.
    #[serde(default = "default_video_coordinate_dedup_ttl")]
    pub video_coordinate_dedup_ttl_secs: u64,
    /// Minimum gap between new-post pushes for one (subscriber, creator) pair.
    #[serde(default = "default_new_post_rate_limit")]
    pub new_post_rate_limit_secs: u64,
    /// Cap on creators honored from a single notify list.
    ///
    /// `replace_notify_list` applies the whole diff in one Lua script
    /// and Redis is single-threaded, so an unbounded list would let one user
    /// stall the instance for everyone.
    #[serde(default = "default_notify_list_max_creators")]
    pub notify_list_max_creators: usize,
    /// Cap on series honored from a single notify list.
    ///
    /// Same reason as `notify_list_max_creators`: the series diff runs in the
    /// same Lua script.
    #[serde(default = "default_notify_list_max_series")]
    pub notify_list_max_series: usize,
    /// Page size for notify lists pulled during historical replay.
    ///
    /// The historical notify-list query is deliberately unbounded in time, so
    /// this is the safety valve on result size instead.
    #[serde(default = "default_notify_list_history_limit")]
    pub notify_list_history_limit: usize,
    /// Watcher page size for one video event.
    ///
    /// New-post recipients are follower-count-shaped, not p-tag-shaped. Paging
    /// keeps Redis reads and delivery batches bounded without dropping bell
    /// subscribers past an arbitrary cap.
    #[serde(default = "default_new_post_fanout_page_size")]
    pub new_post_fanout_page_size: usize,
    /// Maximum concurrent new-post deliveries for one watcher page.
    #[serde(default = "default_new_post_delivery_concurrency")]
    pub new_post_delivery_concurrency: usize,
    /// Lease held while one worker processes a durable new-post page.
    #[serde(default = "default_new_post_fanout_lease")]
    pub new_post_fanout_lease_secs: u64,
    /// Delay before retrying a durable new-post page after a recoverable failure.
    #[serde(default = "default_new_post_fanout_retry")]
    pub new_post_fanout_retry_secs: u64,
    /// Idle poll interval for the durable new-post worker.
    #[serde(default = "default_new_post_fanout_poll")]
    pub new_post_fanout_poll_millis: u64,
    /// When set, only send notifications to these pubkeys (hex). Empty means no restriction.
    /// Accepts a comma-separated string (from env vars) or a YAML list.
    #[serde(default, deserialize_with = "deserialize_comma_separated")]
    pub allowed_pubkeys: Vec<String>,
    /// Length of the like/repost coalescing bucket, in seconds.
    ///
    /// Bucket identifiers and deadlines are derived from the Redis server clock
    /// inside the ingest script, so every replica agrees on where a bucket
    /// starts and ends.
    #[serde(default = "default_coalesce_window")]
    pub coalesce_window_secs: u64,
    /// How many like/repost pushes per bucket reach a recipient immediately.
    /// The rest are summarized at the bucket deadline.
    #[serde(default = "default_coalesce_immediate_limit")]
    pub coalesce_immediate_limit: u64,
    /// Lease held while one worker flushes a coalesced group.
    #[serde(default = "default_coalesce_lease")]
    pub coalesce_lease_secs: u64,
    /// Delay before retrying a coalesced group after an all-token retryable
    /// FCM failure.
    #[serde(default = "default_coalesce_retry")]
    pub coalesce_retry_secs: u64,
    /// Idle poll interval for the coalescing flush worker.
    #[serde(default = "default_coalesce_poll")]
    pub coalesce_poll_millis: u64,
    /// Absolute logical lifetime of a coalesced group, in seconds, measured
    /// from its creation.
    ///
    /// Buffered work is durable until this point. The flush and retry paths
    /// delete and count a group that crosses it while the hash is still
    /// readable, so a backlog cannot expire into a silent dangling index
    /// member.
    #[serde(default = "default_coalesce_group_ttl")]
    pub coalesce_group_ttl_secs: u64,
    /// Hard bound on one coalescing flush, in seconds.
    ///
    /// One flush resolves a display name and sends an FCM batch; both can
    /// stall. The bound keeps the drain from pinning all due work behind one
    /// group. A timed-out flush leaves its lease for expiry to recover.
    #[serde(default = "default_coalesce_flush_timeout")]
    pub coalesce_flush_timeout_secs: u64,
    /// Cleanup grace added to the logical group lifetime for the physical
    /// Redis TTL, and added to the bucket window for disposition-key TTLs.
    ///
    /// The physical TTL must outlive the logical expiry so the dropping path
    /// can still read the group's recipient, type, and target when it counts
    /// the loss.
    #[serde(default = "default_coalesce_grace")]
    pub coalesce_logical_expiry_grace_secs: u64,
    /// Per-recipient token-bucket capacity for like/repost immediate pushes.
    #[serde(default = "default_recipient_throttle_capacity")]
    pub recipient_throttle_capacity: u64,
    /// Seconds of sustained like/repost pushes one refilled token buys.
    #[serde(default = "default_recipient_throttle_refill")]
    pub recipient_throttle_refill_secs: u64,
    /// Rolling window over which `recipient_daily_cap` bounds emitted
    /// like/repost notifications for one recipient.
    #[serde(default = "default_recipient_daily_window")]
    pub recipient_daily_window_secs: u64,
    /// Maximum like/repost notifications one recipient may receive per rolling
    /// window, counting immediate pushes and summaries.
    #[serde(default = "default_recipient_daily_cap")]
    pub recipient_daily_cap: u64,
}

fn default_process_window_days() -> i64 {
    7
}

fn default_account_deletion_window_days() -> i64 {
    30
}

impl ServiceSettings {
    /// The account-deletion fetch window in seconds: how long a published
    /// vanish stays fetchable by the listener's windowed backfills.
    ///
    /// The registration-fence retention and the vanish completion claim
    /// are sized from this, so a vanish fetched at any point inside the
    /// window still meets the state it needs to purge correctly.
    pub fn account_deletion_window_secs(&self) -> u64 {
        self.account_deletion_window_days.max(0) as u64 * 24 * 60 * 60
    }
}

fn default_account_purge_max_per_hour() -> u64 {
    60
}

fn default_account_deletion_history_limit() -> usize {
    500
}

fn default_processed_event_ttl() -> u64 {
    604800 // 7 days
}

fn default_notify_list_max_creators() -> usize {
    // The bell is follow-gated on the client, so this is well above any
    // legitimate list while still bounding the Lua script's work.
    1000
}

fn default_notify_list_max_series() -> usize {
    // Matches the creator cap: subscribing to a series is gated on the client
    // the same way, and the two sets share one Lua script.
    1000
}

fn default_notify_list_history_limit() -> usize {
    5000
}

fn default_new_post_fanout_page_size() -> usize {
    1000
}

fn default_new_post_delivery_concurrency() -> usize {
    50
}

fn default_new_post_fanout_lease() -> u64 {
    // A 1,000-recipient page at concurrency 50 is 20 waves. Each FCM operation
    // is bounded at 45 seconds, so 20 minutes covers the 15-minute send ceiling
    // plus Redis/profile overhead while recovering a dead worker promptly.
    1200
}

fn default_new_post_fanout_retry() -> u64 {
    5
}

fn default_new_post_fanout_poll() -> u64 {
    250
}

fn default_new_post_rate_limit() -> u64 {
    // Vines are cheap to make. An unthrottled prolific creator trains users to
    // disable notifications entirely, so cap new-post pushes at one per hour
    // per creator. The in-app feed is deliberately not throttled.
    3600
}

fn default_video_coordinate_dedup_ttl() -> u64 {
    // Video coordinates remain stable across edits. One year prevents routine edits from
    // re-notifying recipients while bounding Redis retention for inactive coordinates.
    31_536_000
}

fn default_coalesce_window() -> u64 {
    // Two hours: long enough that a burst is summarized once instead of
    // buzzing per event, short enough that a like is still timely.
    7200
}

fn default_coalesce_immediate_limit() -> u64 {
    // Every interaction belongs to the account summary, including the first.
    0
}

fn default_coalesce_lease() -> u64 {
    // One summary push is a single FCM batch, whose operations are bounded at
    // 45 seconds each; 5 minutes recovers a dead worker promptly.
    300
}

fn default_coalesce_retry() -> u64 {
    5
}

fn default_coalesce_poll() -> u64 {
    250
}

fn default_coalesce_group_ttl() -> u64 {
    // One day of durable deferral. After that a group is dropped loudly and
    // counted rather than expiring into an unreadable dangling index member.
    86_400
}

fn default_coalesce_flush_timeout() -> u64 {
    // A flush includes a profile lookup bounded at five seconds and an FCM
    // batch bounded at 45 seconds per token; two minutes covers a slow pass
    // while leaving the five-minute lease above twice this bound.
    120
}

fn default_coalesce_grace() -> u64 {
    // The physical TTL must outlive the logical lifetime so the dropping path
    // can still name the recipient, type, and target it counted. One extra
    // hour also covers a worker restarting before it drains the due queue.
    3600
}

fn default_recipient_throttle_capacity() -> u64 {
    // A recipient can absorb a 20-push burst instantly — the same size as the
    // rolling daily cap, so the burst cannot exceed the daily budget — then one
    // push per minute refills; beyond that the bucket defers to the summary.
    20
}

fn default_recipient_throttle_refill() -> u64 {
    60
}

fn default_recipient_daily_window() -> u64 {
    // 24 hours, the window the emission cap is defined over.
    86_400
}

fn default_recipient_daily_cap() -> u64 {
    // 20 emitted like/repost notifications in the rolling window, counting
    // immediate pushes and summaries; at the cap a recipient defers until the
    // oldest emission slides out.
    20
}

#[derive(Debug, Deserialize, Clone)]
pub struct RedisSettings {
    pub url: String,
    #[serde(default = "default_pool_size")]
    pub connection_pool_size: u32,
}

fn default_pool_size() -> u32 {
    10
}

#[derive(Debug, Deserialize, Clone)]
pub struct FirebaseConfig {
    pub project_id: String,
    /// Path to Firebase service account JSON. If omitted, uses Application Default Credentials
    /// (e.g. GKE Workload Identity).
    #[serde(default)]
    pub credentials_path: Option<String>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct AppConfig {
    pub name: String,
    pub package: String, // App package name (e.g., co.openvine.app)
    pub firebase: FirebaseConfig,
}

#[derive(Debug, Deserialize, Clone)]
pub struct CleanupSettings {
    #[serde(default = "default_cleanup_enabled")]
    pub enabled: bool,
    #[serde(default = "default_cleanup_interval")]
    pub interval_secs: u64,
    #[serde(default = "default_token_max_age")]
    pub token_max_age_days: i64,
}

fn default_cleanup_enabled() -> bool {
    true
}

fn default_cleanup_interval() -> u64 {
    86400 // 1 day
}

fn default_token_max_age() -> i64 {
    90
}

#[derive(Deserialize, Clone)]
pub struct ServerSettings {
    #[serde(default = "default_listen_addr")]
    pub listen_addr: String,
    /// Bearer token for trusted internal requests: every direct-message type,
    /// and the only token `/internal/v1/activity` accepts.
    ///
    /// The direct-message hook is unavailable when neither this nor
    /// `relay_notify_token` is set; the activity endpoint is unavailable
    /// whenever this one is unset.
    #[serde(default)]
    pub internal_api_token: Option<String>,
    /// Bearer token scoped to the relay's contact-DM alerts: accepted on the
    /// direct-message hook only for `messageType: direct_message`.
    ///
    /// Env override: `NOSTR_PUSH__SERVER__RELAY_NOTIFY_TOKEN`.
    #[serde(default)]
    pub relay_notify_token: Option<String>,
}

impl std::fmt::Debug for ServerSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let redacted = |token: &Option<String>| token.as_ref().map(|_| "<redacted>");
        f.debug_struct("ServerSettings")
            .field("listen_addr", &self.listen_addr)
            .field("internal_api_token", &redacted(&self.internal_api_token))
            .field("relay_notify_token", &redacted(&self.relay_notify_token))
            .finish()
    }
}

fn default_server_settings() -> ServerSettings {
    ServerSettings {
        listen_addr: default_listen_addr(),
        internal_api_token: None,
        relay_notify_token: None,
    }
}

fn default_listen_addr() -> String {
    "0.0.0.0:8000".to_string()
}

/// Notification configuration for diVine
#[derive(Debug, Deserialize, Clone, Default)]
pub struct NotificationSettings {
    /// Event kinds to subscribe to for notifications
    #[serde(default = "default_event_kinds")]
    pub event_kinds: Vec<u64>,
    /// Default notification preferences for new users
    #[serde(default)]
    pub default_preferences: DefaultPreferences,
}

fn default_event_kinds() -> Vec<u64> {
    vec![
        7,     // Reactions/likes (NIP-25)
        16,    // Generic reposts (NIP-18)
        1111,  // NIP-22 comments
        30023, // Long-form content (mentions)
        34236, // Video content (mentions)
    ]
}

/// Default notification preferences - kinds the user wants notifications for
#[derive(Debug, Deserialize, Clone)]
pub struct DefaultPreferences {
    /// Event kinds enabled by default for new users
    #[serde(default = "default_preference_kinds")]
    pub kinds: Vec<u16>,
}

fn default_preference_kinds() -> Vec<u16> {
    vec![
        1,     // Comment/mention category (triggered by kinds 1111, 30023, or 34236)
        7,     // Reactions/likes
        16,    // Reposts
        1059,  // Direct messages from classified internal hooks
        30023, // Long-form content
        34236, // Videos from subscribed creators (new-post "bells")
    ]
}

impl Default for DefaultPreferences {
    fn default() -> Self {
        Self {
            kinds: default_preference_kinds(),
        }
    }
}

impl Settings {
    pub fn new() -> Result<Self, ConfigError> {
        let config_dir = std::env::current_dir().expect("Failed to get current dir");

        // Default to development environment for safety
        let env = std::env::var("APP_ENV").unwrap_or_else(|_| "development".to_string());

        // Select config file based on environment
        let config_filename = match env.as_str() {
            "production" => "settings.yaml",
            "development" => "settings.development.yaml",
            other => {
                // For any other environment, try settings.{env}.yaml
                &format!("settings.{}.yaml", other)
            }
        };

        let config_path = config_dir.join("config").join(config_filename);

        let s = config::Config::builder()
            .add_source(config::File::from(config_path).required(true))
            // Eg.. `NOSTR_PUSH__REDIS__URL=redis://...` would override `redis.url`
            .add_source(
                config::Environment::with_prefix("NOSTR_PUSH")
                    .separator("__")
                    .list_separator(","),
            )
            .build()?;

        let settings: Settings = s.try_deserialize()?;
        settings.validate()?;
        Ok(settings)
    }

    /// Reject values that deserialize cleanly but cannot work at runtime.
    ///
    /// Every field here is a bound the service writes to Redis, counts against,
    /// or uses to size bounded fan-out work, and every one of them fails
    /// *quietly* at zero. Redis rejects an expiry of 0, but nothing downstream
    /// treats that rejection as fatal, so the throttle simply never engages,
    /// the cache never caches, the claim never lands. The caps and page sizes
    /// are worse still: they are read as "nothing allowed" and take a
    /// subscriber's bells with them. A startup error is the only place an
    /// operator would find out.
    ///
    /// This is reachable without editing `settings.yaml`. The config crate
    /// layers `NOSTR_PUSH__*` over the file, and production already sets
    /// `NOSTR_PUSH__SERVICE__ALLOWED_PUBKEYS` that way, so the same mechanism
    /// reaches every field below.
    fn validate(&self) -> Result<(), ConfigError> {
        let delivery = &self.service.delivery;
        if delivery.quiet_start_hour > 23
            || delivery.quiet_end_hour > 23
            || delivery.quiet_start_hour <= delivery.quiet_end_hour
            || delivery.hourly_cap == 0
            || delivery.daily_cap == 0
            || delivery.max_event_age_secs == 0
            || delivery.min_interval_secs < 21600
            || delivery.absence_cap == 0
            || delivery.absence_cap > 2
            || delivery.quiet_start_hour > 21
            || delivery.quiet_end_hour < 7
        {
            return Err(ConfigError::Message(
                "service.delivery requires quiet hours covering 21:00-07:00, a six-hour minimum gap, and an absence cap of 1 or 2".into(),
            ));
        }
        let must_be_positive: [(&str, u64, &str); 28] = [
            (
                "service.delivery.presence_ttl_secs",
                self.service.delivery.presence_ttl_secs,
                "foreground presence expires immediately and never suppresses pushes while the app is open",
            ),
            (
                "nostr.event_silence_timeout_secs",
                self.nostr.event_silence_timeout_secs,
                "the event-flow watchdog would continuously resubscribe and fail health",
            ),
            (
                "nostr.profile_cache_ttl_secs",
                self.nostr.profile_cache_ttl_secs,
                "cache writes fail silently, so every event refetches profiles from the relays",
            ),
            (
                "service.processed_event_ttl_secs",
                self.service.processed_event_ttl_secs,
                "the event claim errors, so no claimed event is ever processed",
            ),
            (
                "service.account_deletion_window_days",
                self.service.account_deletion_window_days.max(0) as u64,
                "the vanish replay fetches nothing, so deletions published while the service was down are never honored",
            ),
            (
                "service.account_purge_max_per_hour",
                self.service.account_purge_max_per_hour,
                "no vanish could ever be purged, even the legitimate ones",
            ),
            (
                "service.account_deletion_history_limit",
                self.service.account_deletion_history_limit as u64,
                "each vanish fetch asks for a page of zero events",
            ),
            (
                "service.video_coordinate_dedup_ttl_secs",
                self.service.video_coordinate_dedup_ttl_secs,
                "no delivery is recorded, so every video edit re-notifies",
            ),
            (
                "service.new_post_rate_limit_secs",
                self.service.new_post_rate_limit_secs,
                "the window never opens, so new-post pushes are never throttled",
            ),
            (
                "service.notify_list_max_creators",
                self.service.notify_list_max_creators as u64,
                "every notify list reads as empty, clearing that subscriber's bells",
            ),
            (
                "service.notify_list_max_series",
                self.service.notify_list_max_series as u64,
                "every notify list reads as series-free, clearing that subscriber's series bells",
            ),
            (
                "service.notify_list_history_limit",
                self.service.notify_list_history_limit as u64,
                "the startup replay fetches nothing",
            ),
            (
                "service.new_post_fanout_page_size",
                self.service.new_post_fanout_page_size as u64,
                "new-post fan-out never reads bell subscribers",
            ),
            (
                "service.new_post_delivery_concurrency",
                self.service.new_post_delivery_concurrency as u64,
                "new-post fan-out cannot start delivery work",
            ),
            (
                "service.new_post_fanout_lease_secs",
                self.service.new_post_fanout_lease_secs,
                "durable fan-out jobs can be claimed concurrently",
            ),
            (
                "service.new_post_fanout_retry_secs",
                self.service.new_post_fanout_retry_secs,
                "recoverable fan-out failures retry in a tight loop",
            ),
            (
                "service.new_post_fanout_poll_millis",
                self.service.new_post_fanout_poll_millis,
                "an idle worker spins continuously against Redis",
            ),
            (
                "service.coalesce_window_secs",
                self.service.coalesce_window_secs,
                "bucket identifiers divide by zero and no like or repost can be buffered",
            ),
            (
                "service.coalesce_lease_secs",
                self.service.coalesce_lease_secs,
                "a claimed group's lease expires in the same instant and is reclaimed forever",
            ),
            (
                "service.coalesce_retry_secs",
                self.service.coalesce_retry_secs,
                "a failed summary retries in a tight loop",
            ),
            (
                "service.coalesce_poll_millis",
                self.service.coalesce_poll_millis,
                "an idle coalescing worker spins continuously against Redis",
            ),
            (
                "service.coalesce_group_ttl_secs",
                self.service.coalesce_group_ttl_secs,
                "buffered work crosses its logical expiry in the same instant it is created",
            ),
            (
                "service.coalesce_flush_timeout_secs",
                self.service.coalesce_flush_timeout_secs,
                "every coalescing flush times out before it can send",
            ),
            (
                "service.coalesce_logical_expiry_grace_secs",
                self.service.coalesce_logical_expiry_grace_secs,
                "group keys are physically removed at their logical expiry, before the dropping path can count the loss",
            ),
            (
                "service.recipient_throttle_capacity",
                self.service.recipient_throttle_capacity,
                "the recipient bucket starts empty and every immediate push is demoted",
            ),
            (
                "service.recipient_throttle_refill_secs",
                self.service.recipient_throttle_refill_secs,
                "token refill divides by zero",
            ),
            (
                "service.recipient_daily_window_secs",
                self.service.recipient_daily_window_secs,
                "no emission can age out of the rolling cap window",
            ),
            (
                "service.recipient_daily_cap",
                self.service.recipient_daily_cap,
                "no like/repost notification can leave and every event buffers",
            ),
        ];

        for (name, value, consequence) in must_be_positive {
            if value == 0 {
                return Err(ConfigError::Message(format!(
                    "{name} must be greater than zero: at 0, {consequence}"
                )));
            }
        }

        let max_presence_ttl_secs = crate::activity::MAX_PRESENCE_TTL_SECS;
        if delivery.presence_ttl_secs > max_presence_ttl_secs {
            return Err(ConfigError::Message(format!(
                "service.delivery.presence_ttl_secs must be at most {max_presence_ttl_secs} seconds"
            )));
        }
        if delivery.presence_ttl_secs < 105 {
            tracing::warn!(
                presence_ttl_secs = delivery.presence_ttl_secs,
                "service.delivery.presence_ttl_secs is below 105s; deployed mobile clients heartbeat every 90s and may lose foreground suppression between heartbeats"
            );
        }

        // Checked arithmetic: these values are environment-overridable, so a
        // near-u64 value must saturate rather than wrap into a passing check.
        if self.service.coalesce_group_ttl_secs
            <= self
                .service
                .coalesce_window_secs
                .saturating_add(self.service.coalesce_lease_secs)
        {
            return Err(ConfigError::Message(
                "service.coalesce_group_ttl_secs must exceed coalesce_window_secs + coalesce_lease_secs: a group must stay durable past its bucket deadline and any live lease"
                    .to_string(),
            ));
        }

        if self.service.coalesce_lease_secs
            <= self.service.coalesce_flush_timeout_secs.saturating_mul(2)
        {
            return Err(ConfigError::Message(
                "service.coalesce_lease_secs must exceed twice coalesce_flush_timeout_secs: an expired lease must not be reclaimed while its flush can still be running"
                    .to_string(),
            ));
        }

        if self
            .server
            .internal_api_token
            .as_deref()
            .is_some_and(str::is_empty)
        {
            return Err(ConfigError::Message(
                "server.internal_api_token must not be empty when configured".to_string(),
            ));
        }

        if let Some(relay) = self.server.relay_notify_token.as_deref() {
            if relay.is_empty() {
                return Err(ConfigError::Message(
                    "server.relay_notify_token must not be empty when configured".to_string(),
                ));
            }
            // Trailing whitespace never arrives in a header, so such a token
            // would get 401 on every request; a secret written from a file
            // with a trailing newline is the usual cause. Leading whitespace
            // is refused as the same kind of mistake.
            if relay.trim() != relay {
                return Err(ConfigError::Message(
                    "server.relay_notify_token must not have surrounding whitespace".to_string(),
                ));
            }
            // A shared value would authenticate as the internal token and
            // silently lift the relay's direct_message-only scope.
            if self.server.internal_api_token.as_deref() == Some(relay) {
                return Err(ConfigError::Message(
                    "server.relay_notify_token must differ from server.internal_api_token"
                        .to_string(),
                ));
            }
        }

        // The bypass skips the kind 3083 consent and quiet-hours checks for
        // every recipient, so it is only safe narrowed to known staff. An
        // empty allowlist means "no restriction", which would let a campaign
        // reach every registered device whatever its owner chose.
        if self.campaign_delivery.allow_unverified_consent
            && self.service.allowed_pubkeys.is_empty()
        {
            return Err(ConfigError::Message(
                "campaign_delivery.allow_unverified_consent requires a non-empty service.allowed_pubkeys: without it the bypass would ignore campaign consent and quiet hours for every registered device"
                    .to_string(),
            ));
        }

        self.live_activity
            .validate()
            .map_err(ConfigError::Message)?;

        self.dm.validate().map_err(ConfigError::Message)?;
        if self.dm.contact_enabled && self.dm.collapse_secret.is_none() {
            tracing::warn!(
                "dm.contact_enabled is set without dm.collapse_secret; contact DM pushes will be refused"
            );
        }

        Ok(())
    }

    /// Get service keys for relay auth and NIP-44 encryption
    pub fn get_service_keys(&self) -> Option<nostr_sdk::Keys> {
        let key_hex = self.service.private_key_hex.as_deref()?;
        let secret_key = nostr_sdk::SecretKey::from_hex(key_hex).ok()?;
        Some(nostr_sdk::Keys::new(secret_key))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct EnvVarGuard(&'static str);

    impl Drop for EnvVarGuard {
        fn drop(&mut self) {
            std::env::remove_var(self.0);
        }
    }

    fn load_runtime_settings(filename: &str) -> Settings {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("config")
            .join(filename);
        config::Config::builder()
            .add_source(config::File::from(path).required(true))
            .build()
            .unwrap()
            .try_deserialize()
            .unwrap()
    }

    #[test]
    fn test_default_preferences() {
        let prefs = DefaultPreferences::default();
        assert!(prefs.kinds.contains(&1)); // Comment/mention category
        assert!(!prefs.kinds.contains(&3)); // Contact lists are not notification triggers
        assert!(prefs.kinds.contains(&7)); // Likes
        assert!(prefs.kinds.contains(&16)); // Reposts
        assert!(prefs.kinds.contains(&1059)); // Classified direct messages
        assert!(prefs.kinds.contains(&30023)); // Long-form
    }

    #[test]
    fn internal_api_token_accepts_the_documented_environment_override() {
        const NAME: &str = "NOSTR_PUSH__SERVER__INTERNAL_API_TOKEN";
        let _guard = EnvVarGuard(NAME);
        std::env::set_var(NAME, "environment-token");

        let settings = Settings::new().unwrap();

        assert_eq!(
            settings.server.internal_api_token.as_deref(),
            Some("environment-token")
        );
    }

    #[test]
    fn test_default_event_kinds() {
        let kinds = default_event_kinds();
        assert!(!kinds.contains(&1)); // Text notes have no durable Inbox record
        assert!(!kinds.contains(&3)); // Contact lists are not notification triggers
        assert!(kinds.contains(&7)); // Reactions
        assert!(kinds.contains(&16)); // Reposts
        assert!(kinds.contains(&1111)); // NIP-22 comments
        assert!(kinds.contains(&30023)); // Long-form
        assert!(kinds.contains(&34236)); // Video mentions
    }

    #[test]
    fn test_runtime_config_kinds_match_defaults() {
        let expected_event_kinds = default_event_kinds();
        let expected_preference_kinds = default_preference_kinds();

        for filename in ["settings.yaml", "settings.development.yaml"] {
            let settings = load_runtime_settings(filename);
            assert_eq!(
                settings.notification.event_kinds, expected_event_kinds,
                "{filename} must stay in sync with default_event_kinds()"
            );
            assert_eq!(
                settings.notification.default_preferences.kinds, expected_preference_kinds,
                "{filename} must stay in sync with default_preference_kinds()"
            );
        }
    }

    #[test]
    fn test_shipped_config_passes_validation() {
        // `load_runtime_settings` deserializes without validating, so this is
        // the only thing asserting the files we actually ship would boot.
        for filename in ["settings.yaml", "settings.development.yaml"] {
            assert!(
                load_runtime_settings(filename).validate().is_ok(),
                "{filename} must load"
            );
        }
    }

    #[test]
    fn delivery_settings_must_cover_the_overnight_quiet_period() {
        let mut settings = load_runtime_settings("settings.yaml");
        for (start, end) in [(10, 20), (7, 21), (0, 7), (21, 6), (22, 7), (7, 7)] {
            settings.service.delivery.quiet_start_hour = start;
            settings.service.delivery.quiet_end_hour = end;
            assert!(
                settings.validate().is_err(),
                "{start} to {end} must not weaken overnight quiet hours"
            );
        }
        for (start, end) in [(21, 7), (20, 8), (12, 11)] {
            settings.service.delivery.quiet_start_hour = start;
            settings.service.delivery.quiet_end_hour = end;
            assert!(
                settings.validate().is_ok(),
                "{start} to {end} covers overnight quiet hours"
            );
        }
    }

    #[test]
    fn test_every_degenerate_zero_is_rejected_at_load() {
        /// A field name and the setter that zeroes it.
        type ZeroCase = (&'static str, fn(&mut Settings));

        // One case per field, because a loop over the same setter would pass
        // just as well against a `validate` that only checks the first.
        let cases: [ZeroCase; 28] = [
            ("service.delivery.presence_ttl_secs", |s| {
                s.service.delivery.presence_ttl_secs = 0
            }),
            ("nostr.event_silence_timeout_secs", |s| {
                s.nostr.event_silence_timeout_secs = 0
            }),
            ("nostr.profile_cache_ttl_secs", |s| {
                s.nostr.profile_cache_ttl_secs = 0
            }),
            ("service.processed_event_ttl_secs", |s| {
                s.service.processed_event_ttl_secs = 0
            }),
            ("service.account_deletion_window_days", |s| {
                s.service.account_deletion_window_days = 0
            }),
            ("service.account_purge_max_per_hour", |s| {
                s.service.account_purge_max_per_hour = 0
            }),
            ("service.account_deletion_history_limit", |s| {
                s.service.account_deletion_history_limit = 0
            }),
            ("service.video_coordinate_dedup_ttl_secs", |s| {
                s.service.video_coordinate_dedup_ttl_secs = 0
            }),
            ("service.new_post_rate_limit_secs", |s| {
                s.service.new_post_rate_limit_secs = 0
            }),
            ("service.notify_list_max_creators", |s| {
                s.service.notify_list_max_creators = 0
            }),
            ("service.notify_list_max_series", |s| {
                s.service.notify_list_max_series = 0
            }),
            ("service.notify_list_history_limit", |s| {
                s.service.notify_list_history_limit = 0
            }),
            ("service.new_post_fanout_page_size", |s| {
                s.service.new_post_fanout_page_size = 0
            }),
            ("service.new_post_delivery_concurrency", |s| {
                s.service.new_post_delivery_concurrency = 0
            }),
            ("service.new_post_fanout_lease_secs", |s| {
                s.service.new_post_fanout_lease_secs = 0
            }),
            ("service.new_post_fanout_retry_secs", |s| {
                s.service.new_post_fanout_retry_secs = 0
            }),
            ("service.new_post_fanout_poll_millis", |s| {
                s.service.new_post_fanout_poll_millis = 0
            }),
            ("service.coalesce_window_secs", |s| {
                s.service.coalesce_window_secs = 0
            }),
            ("service.coalesce_lease_secs", |s| {
                s.service.coalesce_lease_secs = 0
            }),
            ("service.coalesce_retry_secs", |s| {
                s.service.coalesce_retry_secs = 0
            }),
            ("service.coalesce_poll_millis", |s| {
                s.service.coalesce_poll_millis = 0
            }),
            ("service.coalesce_group_ttl_secs", |s| {
                s.service.coalesce_group_ttl_secs = 0
            }),
            ("service.coalesce_flush_timeout_secs", |s| {
                s.service.coalesce_flush_timeout_secs = 0
            }),
            ("service.coalesce_logical_expiry_grace_secs", |s| {
                s.service.coalesce_logical_expiry_grace_secs = 0
            }),
            ("service.recipient_throttle_capacity", |s| {
                s.service.recipient_throttle_capacity = 0
            }),
            ("service.recipient_throttle_refill_secs", |s| {
                s.service.recipient_throttle_refill_secs = 0
            }),
            ("service.recipient_daily_window_secs", |s| {
                s.service.recipient_daily_window_secs = 0
            }),
            ("service.recipient_daily_cap", |s| {
                s.service.recipient_daily_cap = 0
            }),
        ];

        for (field, zero_it) in cases {
            let mut settings = load_runtime_settings("settings.yaml");
            zero_it(&mut settings);
            let error = settings
                .validate()
                .expect_err(&format!("{field} at zero must be rejected"));
            assert!(
                error.to_string().contains(field),
                "the error must name the field an operator has to fix, got: {error}"
            );
        }
    }

    #[test]
    fn test_video_coordinate_dedup_ttl_is_long_lived() {
        for filename in ["settings.yaml", "settings.development.yaml"] {
            let settings = load_runtime_settings(filename);
            assert_eq!(
                settings.service.video_coordinate_dedup_ttl_secs, 31_536_000,
                "{filename} should retain successful video delivery records for one year"
            );
            assert!(
                settings.service.video_coordinate_dedup_ttl_secs
                    > settings.service.processed_event_ttl_secs,
                "video-coordinate delivery records must outlive event-id claims"
            );
        }
    }

    #[test]
    fn relay_notify_token_accepts_the_documented_environment_override() {
        const NAME: &str = "NOSTR_PUSH__SERVER__RELAY_NOTIFY_TOKEN";
        let _guard = EnvVarGuard(NAME);
        std::env::set_var(NAME, "relay-environment-token");

        let settings = Settings::new().unwrap();

        assert_eq!(
            settings.server.relay_notify_token.as_deref(),
            Some("relay-environment-token")
        );
    }

    #[test]
    fn relay_notify_token_must_be_non_empty_and_distinct() {
        let mut settings = load_runtime_settings("settings.yaml");
        assert!(settings.server.relay_notify_token.is_none());
        settings.server.relay_notify_token = Some(String::new());
        assert!(settings
            .validate()
            .unwrap_err()
            .to_string()
            .contains("server.relay_notify_token"));
        for padded in ["synthetic-relay\n", " synthetic-relay"] {
            settings.server.relay_notify_token = Some(padded.into());
            assert!(
                settings
                    .validate()
                    .unwrap_err()
                    .to_string()
                    .contains("surrounding whitespace"),
                "{padded:?}"
            );
        }
        settings.server.internal_api_token = Some("synthetic-internal".into());
        settings.server.relay_notify_token = Some("synthetic-internal".into());
        assert!(settings
            .validate()
            .unwrap_err()
            .to_string()
            .contains("must differ"));
        settings.server.relay_notify_token = Some("synthetic-relay".into());
        assert!(settings.validate().is_ok());
        let rendered = format!("{:?}", settings.server);
        assert!(
            !rendered.contains("synthetic-internal") && !rendered.contains("synthetic-relay"),
            "{rendered}"
        );
    }

    #[test]
    fn test_empty_internal_api_token_is_rejected() {
        let mut settings = load_runtime_settings("settings.yaml");
        settings.server.internal_api_token = Some(String::new());

        let error = settings
            .validate()
            .expect_err("empty token must be rejected");
        assert!(error.to_string().contains("server.internal_api_token"));
    }

    #[test]
    fn contact_dm_switch_defaults_off_and_accepts_the_documented_override() {
        for filename in ["settings.yaml", "settings.development.yaml"] {
            let settings = load_runtime_settings(filename);
            assert!(!settings.dm.contact_enabled, "{filename}");
            assert!(settings.dm.collapse_secret.is_none(), "{filename}");
            assert_eq!(settings.dm.contact_hourly_cap, 60);
            assert_eq!(settings.dm.contact_window_secs, 30);
        }
        const NAME: &str = "NOSTR_PUSH__DM__CONTACT_ENABLED";
        let _guard = EnvVarGuard(NAME);
        std::env::set_var(NAME, "true");
        assert!(Settings::new().unwrap().dm.contact_enabled);
    }

    #[test]
    fn contact_dm_settings_reject_a_short_secret_and_out_of_range_bounds() {
        let mut settings = load_runtime_settings("settings.yaml");
        settings.dm.collapse_secret = Some(String::new());
        assert!(settings
            .validate()
            .unwrap_err()
            .to_string()
            .contains("dm.collapse_secret"));
        settings.dm.collapse_secret = Some("s".repeat(31));
        assert!(settings
            .validate()
            .unwrap_err()
            .to_string()
            .contains("at least 32 bytes"));
        settings.dm.collapse_secret = Some("s".repeat(32));
        assert!(settings.validate().is_ok(), "32 bytes is enough");
        settings.dm.collapse_secret = Some("synthetic-secret-0123456789abcdef".into());
        settings.dm.contact_hourly_cap = 0;
        assert!(settings.validate().is_err());
        settings.dm.contact_hourly_cap = 60;
        settings.dm.contact_window_secs = 0;
        assert!(settings.validate().is_err());
        settings.dm.contact_window_secs = u64::MAX;
        assert!(settings
            .validate()
            .unwrap_err()
            .to_string()
            .contains("dm.contact_window_secs must be at most 86400"));
        settings.dm.contact_window_secs = 86_400;
        assert!(settings.validate().is_ok(), "one day is the longest window");
        settings.dm.contact_window_secs = 30;
        assert!(settings.validate().is_ok());
        assert!(!format!("{:?}", settings.dm).contains("synthetic-secret"));
    }

    #[test]
    fn test_new_post_fanout_limits_are_bounded() {
        for filename in ["settings.yaml", "settings.development.yaml"] {
            let settings = load_runtime_settings(filename);
            assert!(settings.service.new_post_fanout_page_size > 0);
            assert!(settings.service.new_post_delivery_concurrency > 0);
            assert_eq!(
                settings.service.new_post_fanout_lease_secs,
                default_new_post_fanout_lease()
            );
            assert!(settings.service.new_post_fanout_retry_secs > 0);
            assert!(settings.service.new_post_fanout_poll_millis > 0);
            assert!(
                settings.service.new_post_delivery_concurrency
                    <= settings.service.new_post_fanout_page_size
            );
        }
    }

    #[test]
    fn test_coalescing_shipped_values_are_present_and_bounded() {
        // Every coalescing setting has a serde default, so a misspelled key in
        // a shipped file would parse as the default and stay green. Assert the
        // key text first, then the parsed value.
        let keys = [
            "coalesce_window_secs",
            "coalesce_immediate_limit",
            "coalesce_lease_secs",
            "coalesce_retry_secs",
            "coalesce_poll_millis",
            "coalesce_group_ttl_secs",
            "coalesce_flush_timeout_secs",
            "coalesce_logical_expiry_grace_secs",
            "recipient_throttle_capacity",
            "recipient_throttle_refill_secs",
            "recipient_daily_window_secs",
            "recipient_daily_cap",
        ];

        for filename in ["settings.yaml", "settings.development.yaml"] {
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("config")
                .join(filename);
            let raw = std::fs::read_to_string(&path).expect("shipped config is readable");
            for key in keys {
                assert!(
                    raw.contains(&format!("{key}:")),
                    "{filename} must carry {key}"
                );
            }

            let settings = load_runtime_settings(filename);
            assert_eq!(settings.service.coalesce_window_secs, 7200);
            assert_eq!(settings.service.coalesce_immediate_limit, 0);
            assert_eq!(settings.service.coalesce_lease_secs, 300);
            assert_eq!(settings.service.coalesce_retry_secs, 5);
            assert_eq!(settings.service.coalesce_poll_millis, 250);
            assert_eq!(settings.service.coalesce_group_ttl_secs, 86_400);
            assert_eq!(settings.service.coalesce_flush_timeout_secs, 120);
            assert_eq!(settings.service.coalesce_logical_expiry_grace_secs, 3600);
            assert_eq!(settings.service.recipient_throttle_capacity, 20);
            assert_eq!(settings.service.recipient_throttle_refill_secs, 60);
            assert_eq!(settings.service.recipient_daily_window_secs, 86_400);
            assert_eq!(settings.service.recipient_daily_cap, 20);
        }
    }

    #[test]
    fn test_coalescing_lifetime_bounds_are_relational() {
        let mut settings = load_runtime_settings("settings.yaml");
        settings.service.coalesce_group_ttl_secs = settings.service.coalesce_window_secs;
        assert!(
            settings.validate().is_err(),
            "a group lifetime inside the window must be rejected"
        );

        settings.service.coalesce_group_ttl_secs = default_coalesce_group_ttl();
        settings.service.coalesce_flush_timeout_secs = settings.service.coalesce_lease_secs;
        assert!(
            settings.validate().is_err(),
            "a lease at or below twice the flush timeout must be rejected"
        );

        settings.service.coalesce_flush_timeout_secs = default_coalesce_flush_timeout();
        assert!(settings.validate().is_ok());
    }
    #[test]
    fn test_unverified_campaign_consent_requires_a_recipient_allowlist() {
        let mut settings = load_runtime_settings("settings.yaml");
        settings.campaign_delivery.allow_unverified_consent = true;
        settings.service.allowed_pubkeys = Vec::new();
        assert!(
            settings.validate().is_err(),
            "the consent bypass with no allowlist would reach every registered device"
        );

        settings.service.allowed_pubkeys = vec!["a".repeat(64)];
        assert!(
            settings.validate().is_ok(),
            "the bypass narrowed to an allowlist is the supported staff bridge"
        );

        settings.campaign_delivery.allow_unverified_consent = false;
        settings.service.allowed_pubkeys = Vec::new();
        assert!(
            settings.validate().is_ok(),
            "normal delivery needs no allowlist"
        );
    }

    #[test]
    fn live_activity_defaults_off() {
        let settings = load_runtime_settings("settings.development.yaml");
        assert!(!settings.live_activity.enabled);
        let prod = load_runtime_settings("settings.yaml");
        assert!(!prod.live_activity.enabled);
        assert!(prod.validate().is_ok());
    }

    #[test]
    fn funnelcake_url_validation() {
        for ok in [
            "http://funnelcake-api.funnelcake.svc.cluster.local:8080",
            "http://127.0.0.1:4000",
            "http://localhost:4000",
            "http://[::1]:4000",
            "https://relay.divine.video",
        ] {
            assert!(validate_funnelcake_base_url(ok).is_ok(), "{ok}");
        }
        for bad in [
            "",
            "ftp://x",
            "https://user:pw@x",
            "http://relay.divine.video",
            "https://relay.divine.video/api",
            "https://relay.divine.video?x=1",
        ] {
            assert!(validate_funnelcake_base_url(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn enabled_requires_url() {
        let mut settings = load_runtime_settings("settings.yaml");
        settings.live_activity.enabled = true;
        settings.live_activity.funnelcake_base_url = String::new();
        assert!(settings.validate().is_err());
        settings.live_activity.funnelcake_base_url = "https://relay.divine.video".to_string();
        assert!(settings.validate().is_ok());
    }

    #[test]
    fn live_activity_timing_and_concurrency_bounds() {
        let mut la = LiveActivitySettings::default();
        assert!(la.validate().is_ok());
        la.max_concurrency = 9;
        assert!(la.validate().is_err());
        la.max_concurrency = 0;
        assert!(la.validate().is_err());
        la.max_concurrency = 8;
        la.tick_deadline_secs = 110; // 110 + 10 >= 120
        assert!(la.validate().is_err());
    }

    #[test]
    fn live_activity_zero_values_are_rejected() {
        type Break = fn(&mut LiveActivitySettings);
        let breakers: [(&str, Break); 7] = [
            ("cadence_secs", |l| l.cadence_secs = 0),
            ("poll_millis", |l| l.poll_millis = 0),
            ("request_timeout_secs", |l| l.request_timeout_secs = 0),
            ("tick_deadline_secs", |l| l.tick_deadline_secs = 0),
            ("max_active_per_owner", |l| l.max_active_per_owner = 0),
            ("max_active_total", |l| l.max_active_total = 0),
            ("views_lookups_per_minute", |l| {
                l.views_lookups_per_minute = 0
            }),
        ];
        for (name, brk) in breakers {
            let mut la = LiveActivitySettings::default();
            brk(&mut la);
            let err = la.validate().expect_err(name);
            assert!(err.contains(name), "{name}: {err}");
        }
    }

    #[test]
    fn live_activity_overflowing_timings_are_rejected_not_wrapped() {
        let la = LiveActivitySettings {
            request_timeout_secs: u64::MAX,
            ..Default::default()
        };
        assert!(la.validate().is_err());
    }

    #[test]
    fn presence_ttl_is_shipped_with_safe_default_and_env_override() {
        assert_eq!(
            crate::notification_delivery::DeliverySettings::default().presence_ttl_secs,
            150
        );
        for filename in ["settings.yaml", "settings.development.yaml"] {
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("config")
                .join(filename);
            let raw = std::fs::read_to_string(&path).expect("shipped config is readable");
            assert!(
                raw.contains("presence_ttl_secs:"),
                "{filename} must carry presence_ttl_secs"
            );
            let settings = load_runtime_settings(filename);
            assert_eq!(
                settings.service.delivery.presence_ttl_secs,
                crate::activity::PRESENCE_TTL_SECS
            );
        }

        const NAME: &str = "NOSTR_PUSH__SERVICE__DELIVERY__PRESENCE_TTL_SECS";
        let _guard = EnvVarGuard(NAME);
        std::env::set_var(NAME, "135");
        let settings = Settings::new().unwrap();
        assert_eq!(settings.service.delivery.presence_ttl_secs, 135);
    }

    #[test]
    fn default_presence_lease_leaves_mobile_heartbeat_retry_headroom() {
        let ttl = crate::notification_delivery::DeliverySettings::default().presence_ttl_secs;
        let heartbeat = 90;
        let signing = 15;
        let post_timeout = 15;
        let retry_backoff = [5, 15, 30];
        let retry_headroom = 10;

        // The first attempt and the retry both sign. Leave time for the retry POST.
        let retry_signed_at = heartbeat + signing + post_timeout + retry_backoff[0] + signing;
        assert!(
            ttl >= retry_signed_at + retry_headroom,
            "presence must leave {retry_headroom}s for the retry POST after signing at {retry_signed_at}s"
        );

        // After three immediate failures the remaining time includes both signing and the POST.
        let retry_starts_at = heartbeat + retry_backoff.iter().sum::<u64>();
        assert!(
            ttl >= retry_starts_at + retry_headroom,
            "presence must leave {retry_headroom}s to sign and send the retry starting at {retry_starts_at}s"
        );
    }

    #[test]
    fn presence_ttl_rejects_values_above_the_previous_fixed_lease() {
        let mut settings = load_runtime_settings("settings.yaml");
        settings.service.delivery.presence_ttl_secs = 180;
        assert!(settings.validate().is_ok());

        for ttl in [181, u64::MAX] {
            settings.service.delivery.presence_ttl_secs = ttl;
            let error = settings.validate().unwrap_err().to_string();
            assert!(error.contains("service.delivery.presence_ttl_secs must be at most 180"));
        }
    }
}
