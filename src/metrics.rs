//! Prometheus metrics for relay ingestion and push delivery.

use chrono::Utc;
use metrics_exporter_prometheus::{PrometheusBuilder, PrometheusHandle};

pub const EVENTS_RECEIVED_TOTAL: &str = "push_events_received_total";
pub const EVENTS_PROCESSED_TOTAL: &str = "push_events_processed_total";
pub const FCM_SENDS_ATTEMPTED_TOTAL: &str = "push_fcm_sends_attempted_total";
pub const FCM_SENDS_SUCCEEDED_TOTAL: &str = "push_fcm_sends_succeeded_total";
pub const FCM_SENDS_FAILED_TOTAL: &str = "push_fcm_sends_failed_total";
pub const NEW_POST_FANOUT_RETRIES_TOTAL: &str = "push_new_post_fanout_retries_total";
pub const INTERNAL_DM_REQUESTS_TOTAL: &str = "push_internal_dm_requests_total";
pub const DM_TICKET_HASHES_DROPPED_TOTAL: &str = "push_dm_ticket_hashes_dropped_total";
pub const TOKENS_PRUNED_TOTAL: &str = "push_tokens_pruned_total";
pub const ACCOUNT_PURGES_TOTAL: &str = "push_account_purges_total";
pub const ACCOUNT_PURGES_DEFERRED_TOTAL: &str = "push_account_purges_deferred_total";
pub const COALESCED_SENDS_TOTAL: &str = "push_coalesced_sends_total";
pub const COALESCE_OLDEST_DUE_AGE_SECONDS: &str = "push_coalesce_oldest_due_age_seconds";
pub const THROTTLED_RECIPIENTS_TOTAL: &str = "push_throttled_recipients_total";
pub const COALESCE_SKIPPED_TOTAL: &str = "push_coalesce_skipped_total";
pub const COALESCE_DEFERRED_TOTAL: &str = "push_coalesce_deferred_total";
pub const COALESCE_FLUSH_FAILURES_TOTAL: &str = "push_coalesce_flush_failures_total";
pub const LIVE_ACTIVITY_REGISTRATIONS_TOTAL: &str = "push_live_activity_registrations_total";
pub const LIVE_ACTIVITY_SENDS_TOTAL: &str = "push_live_activity_sends_total";
pub const LIVE_ACTIVITY_STATS_FAILURES_TOTAL: &str = "push_live_activity_stats_failures_total";
pub const LIVE_ACTIVITY_SKIPPED_TOTAL: &str = "push_live_activity_skipped_total";
pub const LIVE_ACTIVITY_VIEWS_LOOKUPS_TOTAL: &str = "push_live_activity_views_lookups_total";
pub const LIVE_ACTIVITY_ACTIVE: &str = "push_live_activity_active";
pub const LIVE_ACTIVITY_OLDEST_DUE_AGE_SECONDS: &str = "push_live_activity_oldest_due_age_seconds";
pub const LIVE_ACTIVITY_LAST_TICK_UNIX: &str = "push_live_activity_last_tick_unix";
pub const LAST_EVENT_PROCESSED_TIMESTAMP_SECONDS: &str =
    "push_last_event_processed_timestamp_seconds";

/// Installs the process-wide Prometheus recorder and initializes its metrics.
pub fn init() -> PrometheusHandle {
    let handle = PrometheusBuilder::new()
        .install_recorder()
        .expect("failed to install Prometheus recorder");

    metrics::describe_counter!(
        EVENTS_RECEIVED_TOTAL,
        "Nostr events received from the relay"
    );
    metrics::describe_counter!(
        EVENTS_PROCESSED_TOTAL,
        "Nostr events whose handler routing attempt completed"
    );
    metrics::describe_counter!(
        FCM_SENDS_ATTEMPTED_TOTAL,
        "FCM delivery attempts, counted per device token"
    );
    metrics::describe_counter!(
        FCM_SENDS_SUCCEEDED_TOTAL,
        "Successful FCM deliveries, counted per device token"
    );
    metrics::describe_counter!(
        FCM_SENDS_FAILED_TOTAL,
        "Failed FCM deliveries, counted per device token and reason"
    );
    metrics::describe_counter!(
        NEW_POST_FANOUT_RETRIES_TOTAL,
        "Durable new-post fan-out retries and terminal expiry, counted by bounded reason and outcome"
    );
    metrics::describe_counter!(
        INTERNAL_DM_REQUESTS_TOTAL,
        "Internal direct-message requests, counted by bounded outcome and message type"
    );
    metrics::describe_counter!(
        DM_TICKET_HASHES_DROPPED_TOTAL,
        "DM ticket hashes dropped from a preferences snapshot, counted by bounded reason (overflow|invalid for registered hashes, revoked_overflow|revoked_invalid for revoked hashes)"
    );
    metrics::describe_counter!(
        TOKENS_PRUNED_TOTAL,
        "FCM tokens removed by the service, counted by reason"
    );
    metrics::describe_counter!(
        ACCOUNT_PURGES_TOTAL,
        "Accounts whose stored push data was purged after a NIP-62 vanish request"
    );
    metrics::describe_counter!(
        ACCOUNT_PURGES_DEFERRED_TOTAL,
        "NIP-62 vanish requests deferred because the hourly purge budget was exhausted, awaiting the next fetch"
    );
    metrics::describe_counter!(
        COALESCED_SENDS_TOTAL,
        "Coalesced like/repost summary pushes sent, counted by notification type"
    );
    metrics::describe_gauge!(
        COALESCE_OLDEST_DUE_AGE_SECONDS,
        "Age in seconds of the oldest coalescing group that is due now, measured against the Redis server clock and sampled on every worker pass"
    );
    metrics::describe_counter!(
        THROTTLED_RECIPIENTS_TOTAL,
        "Would-be immediate like/repost pushes demoted into the coalescing bucket by the per-recipient throttle"
    );
    metrics::describe_counter!(
        COALESCE_SKIPPED_TOTAL,
        "Coalescing work that reached a non-delivery terminal outcome, counted by bounded reason (including logical expiry and dangling due members)"
    );
    metrics::describe_counter!(
        COALESCE_DEFERRED_TOTAL,
        "Coalescing flushes deferred without consuming an attempt, counted by bounded reason"
    );
    metrics::describe_counter!(
        COALESCE_FLUSH_FAILURES_TOTAL,
        "Coalescing flushes that failed before a terminal outcome, counted by bounded reason"
    );
    metrics::describe_counter!(
        LIVE_ACTIVITY_REGISTRATIONS_TOTAL,
        "Live Activity registrations (kind 3079), counted by bounded outcome"
    );
    metrics::describe_counter!(
        LIVE_ACTIVITY_SENDS_TOTAL,
        "Live Activity pushes, counted by event (update|end) and result"
    );
    metrics::describe_counter!(
        LIVE_ACTIVITY_STATS_FAILURES_TOTAL,
        "Failed Funnelcake stats requests made for Live Activities, counted by bounded reason"
    );
    metrics::describe_counter!(
        LIVE_ACTIVITY_SKIPPED_TOTAL,
        "Live Activity updates skipped, counted by bounded reason"
    );
    metrics::describe_counter!(
        LIVE_ACTIVITY_VIEWS_LOOKUPS_TOTAL,
        "Funnelcake /views fallback lookups for Live Activities, counted by result"
    );
    metrics::describe_gauge!(
        LIVE_ACTIVITY_ACTIVE,
        "Active Live Activities, read from the Redis live_activity_jobs ZCARD"
    );
    metrics::describe_gauge!(
        LIVE_ACTIVITY_OLDEST_DUE_AGE_SECONDS,
        "Age in seconds of the oldest due Live Activity job, sampled on every worker pass"
    );
    metrics::describe_gauge!(
        LIVE_ACTIVITY_LAST_TICK_UNIX,
        "Unix timestamp of the last finished Live Activity worker pass on this replica"
    );
    metrics::describe_gauge!(
        LAST_EVENT_PROCESSED_TIMESTAMP_SECONDS,
        "Unix timestamp of the last completed event routing attempt"
    );

    // Give a newly started instance one deadman window to receive an event.
    set_last_event_processed_timestamp(Utc::now().timestamp() as f64);
    handle
}

pub fn event_received() {
    metrics::counter!(EVENTS_RECEIVED_TOTAL).increment(1);
}

pub fn event_processed() {
    metrics::counter!(EVENTS_PROCESSED_TOTAL).increment(1);
    set_last_event_processed_timestamp(Utc::now().timestamp() as f64);
}

pub fn fcm_send_attempted() {
    metrics::counter!(FCM_SENDS_ATTEMPTED_TOTAL).increment(1);
}

pub fn fcm_send_succeeded() {
    metrics::counter!(FCM_SENDS_SUCCEEDED_TOTAL).increment(1);
}

pub fn fcm_send_failed(reason: &'static str) {
    metrics::counter!(FCM_SENDS_FAILED_TOTAL, "reason" => reason).increment(1);
}

pub fn new_post_fanout_retry(reason: &'static str, outcome: &'static str) {
    metrics::counter!(
        NEW_POST_FANOUT_RETRIES_TOTAL,
        "reason" => reason,
        "outcome" => outcome
    )
    .increment(1);
}

/// `message_type` is the request's classification, or `unknown` when the
/// request was refused before its body was read.
pub fn internal_dm_request(outcome: &'static str, message_type: &'static str) {
    metrics::counter!(
        INTERNAL_DM_REQUESTS_TOTAL,
        "outcome" => outcome,
        "message_type" => message_type
    )
    .increment(1);
}

/// Counts DM ticket hashes dropped from a kind-3083 snapshot. `reason` is
/// `overflow`, `invalid`, `revoked_overflow` or `revoked_invalid`.
pub fn dm_ticket_hashes_dropped(reason: &'static str, count: u64) {
    metrics::counter!(DM_TICKET_HASHES_DROPPED_TOTAL, "reason" => reason).increment(count);
}

pub fn tokens_pruned(reason: &'static str, count: u64) {
    metrics::counter!(TOKENS_PRUNED_TOTAL, "reason" => reason).increment(count);
}

pub fn account_purged() {
    metrics::counter!(ACCOUNT_PURGES_TOTAL).increment(1);
}

pub fn account_purge_deferred() {
    metrics::counter!(ACCOUNT_PURGES_DEFERRED_TOTAL).increment(1);
}

pub fn coalesced_send(notification_type: &'static str) {
    metrics::counter!(COALESCED_SENDS_TOTAL, "type" => notification_type).increment(1);
}

pub fn coalesce_oldest_due_age(age_seconds: f64) {
    metrics::gauge!(COALESCE_OLDEST_DUE_AGE_SECONDS).set(age_seconds);
}

pub fn throttled_recipient(notification_type: &'static str) {
    metrics::counter!(THROTTLED_RECIPIENTS_TOTAL, "type" => notification_type).increment(1);
}

pub fn coalesce_skipped(reason: &'static str, count: u64) {
    metrics::counter!(COALESCE_SKIPPED_TOTAL, "reason" => reason).increment(count);
}

pub fn coalesce_deferred(reason: &'static str, count: u64) {
    metrics::counter!(COALESCE_DEFERRED_TOTAL, "reason" => reason).increment(count);
}

pub fn coalesce_flush_failure(reason: &'static str, count: u64) {
    metrics::counter!(COALESCE_FLUSH_FAILURES_TOTAL, "reason" => reason).increment(count);
}

pub fn live_activity_registration(outcome: &'static str) {
    metrics::counter!(LIVE_ACTIVITY_REGISTRATIONS_TOTAL, "outcome" => outcome).increment(1);
}

pub fn live_activity_send(event: &'static str, result: &'static str) {
    metrics::counter!(LIVE_ACTIVITY_SENDS_TOTAL, "event" => event, "result" => result).increment(1);
}

pub fn live_activity_stats_failure(reason: &'static str) {
    metrics::counter!(LIVE_ACTIVITY_STATS_FAILURES_TOTAL, "reason" => reason).increment(1);
}

pub fn live_activity_skipped(reason: &'static str) {
    metrics::counter!(LIVE_ACTIVITY_SKIPPED_TOTAL, "reason" => reason).increment(1);
}

pub fn live_activity_views_lookup(result: &'static str) {
    metrics::counter!(LIVE_ACTIVITY_VIEWS_LOOKUPS_TOTAL, "result" => result).increment(1);
}

pub fn live_activity_active(count: f64) {
    metrics::gauge!(LIVE_ACTIVITY_ACTIVE).set(count);
}

pub fn live_activity_oldest_due_age(age_seconds: f64) {
    metrics::gauge!(LIVE_ACTIVITY_OLDEST_DUE_AGE_SECONDS).set(age_seconds);
}

pub fn live_activity_last_tick(unix_secs: f64) {
    metrics::gauge!(LIVE_ACTIVITY_LAST_TICK_UNIX).set(unix_secs);
}

fn set_last_event_processed_timestamp(timestamp: f64) {
    metrics::gauge!(LAST_EVENT_PROCESSED_TIMESTAMP_SECONDS).set(timestamp);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delivery_metrics_render_with_bounded_labels() {
        let recorder = PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();

        metrics::with_local_recorder(&recorder, || {
            event_received();
            event_processed();
            fcm_send_attempted();
            fcm_send_succeeded();
            fcm_send_failed("unauthorized");
            new_post_fanout_retry("delivery", "scheduled");
            internal_dm_request("unauthorized", "unknown");
            dm_ticket_hashes_dropped("overflow", 1);
            tokens_pruned("invalid", 1);
            account_purged();
            account_purge_deferred();
            coalesced_send("like");
            coalesce_oldest_due_age(12.0);
            throttled_recipient("repost");
            coalesce_skipped("expired", 1);
            coalesce_skipped("expired_throttled", 1);
            coalesce_skipped("send_failed", 1);
            coalesce_skipped("dangling_due", 2);
            coalesce_deferred("recipient_throttled", 1);
            coalesce_deferred("recipient_daily_capped", 1);
            coalesce_flush_failure("timeout", 1);
        });

        handle.run_upkeep();
        let rendered = handle.render();
        assert!(
            rendered.contains("push_events_received_total 1"),
            "{rendered}"
        );
        assert!(
            rendered.contains("push_events_processed_total 1"),
            "{rendered}"
        );
        assert!(
            rendered.contains("push_fcm_sends_attempted_total 1"),
            "{rendered}"
        );
        assert!(
            rendered.contains("push_fcm_sends_succeeded_total 1"),
            "{rendered}"
        );
        assert!(
            rendered.contains(r#"push_fcm_sends_failed_total{reason="unauthorized"} 1"#),
            "{rendered}"
        );
        assert!(
            rendered.contains(
                r#"push_new_post_fanout_retries_total{reason="delivery",outcome="scheduled"} 1"#
            ),
            "{rendered}"
        );
        assert!(
            rendered.contains(
                r#"push_internal_dm_requests_total{outcome="unauthorized",message_type="unknown"} 1"#
            ),
            "{rendered}"
        );
        assert!(
            rendered.contains(r#"push_dm_ticket_hashes_dropped_total{reason="overflow"} 1"#),
            "{rendered}"
        );
        assert!(
            rendered.contains(r#"push_tokens_pruned_total{reason="invalid"} 1"#),
            "{rendered}"
        );
        assert!(
            rendered.contains("push_account_purges_total 1"),
            "{rendered}"
        );
        assert!(
            rendered.contains("push_account_purges_deferred_total 1"),
            "{rendered}"
        );
        assert!(
            rendered.contains(r#"push_coalesced_sends_total{type="like"} 1"#),
            "{rendered}"
        );
        assert!(
            rendered.contains("push_coalesce_oldest_due_age_seconds 12"),
            "{rendered}"
        );
        assert!(
            rendered.contains(r#"push_throttled_recipients_total{type="repost"} 1"#),
            "{rendered}"
        );
        assert!(
            rendered.contains(r#"push_coalesce_skipped_total{reason="expired"} 1"#),
            "{rendered}"
        );
        assert!(
            rendered.contains(r#"push_coalesce_skipped_total{reason="expired_throttled"} 1"#),
            "{rendered}"
        );
        assert!(
            rendered.contains(r#"push_coalesce_skipped_total{reason="send_failed"} 1"#),
            "{rendered}"
        );
        assert!(
            rendered.contains(r#"push_coalesce_skipped_total{reason="dangling_due"} 2"#),
            "{rendered}"
        );
        assert!(
            rendered.contains(r#"push_coalesce_deferred_total{reason="recipient_throttled"} 1"#),
            "{rendered}"
        );
        assert!(
            rendered.contains(r#"push_coalesce_deferred_total{reason="recipient_daily_capped"} 1"#),
            "{rendered}"
        );
        assert!(
            rendered.contains(r#"push_coalesce_flush_failures_total{reason="timeout"} 1"#),
            "{rendered}"
        );
        assert!(
            rendered.contains("push_last_event_processed_timestamp_seconds"),
            "{rendered}"
        );
    }

    #[test]
    fn live_activity_metrics_render() {
        let recorder = PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        metrics::with_local_recorder(&recorder, || {
            live_activity_registration("created");
            live_activity_send("update", "ok");
            live_activity_stats_failure("request");
            live_activity_skipped("stats_failed");
            live_activity_views_lookup("budget_spent");
            live_activity_active(3.0);
            live_activity_oldest_due_age(7.0);
            live_activity_last_tick(1_800_000_000.0);
        });
        handle.run_upkeep();
        let rendered = handle.render();
        for expected in [
            r#"push_live_activity_registrations_total{outcome="created"} 1"#,
            r#"push_live_activity_sends_total{event="update",result="ok"} 1"#,
            r#"push_live_activity_stats_failures_total{reason="request"} 1"#,
            r#"push_live_activity_skipped_total{reason="stats_failed"} 1"#,
            r#"push_live_activity_views_lookups_total{result="budget_spent"} 1"#,
            "push_live_activity_active 3",
            "push_live_activity_oldest_due_age_seconds 7",
            "push_live_activity_last_tick_unix 1800000000",
        ] {
            assert!(rendered.contains(expected), "{expected}\n{rendered}");
        }
    }
}
