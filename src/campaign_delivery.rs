//! Collects campaign notifications from `divine-engagement` and delivers them.
//!
//! `divine-engagement` runs on Cloudflare and this service runs on GKE with no
//! public ingress, so the handover is a pull rather than a push: we poll its
//! internal delivery API, authenticated with a Cloudflare Access service token,
//! and report outcomes back. The contract lives in
//! `divine-engagement/docs/push-service-contract.md`.
//!
//! This service remains the final enforcement point. The campaign tool decides
//! *what* to say and *to whom*; everything about whether a given person should
//! actually be interrupted is decided here.

use crate::{
    error::Result, fcm_sender::FcmError, models::FcmPayload, preferences, redis_store,
    state::AppState,
};
use futures_util::StreamExt;
use nostr_sdk::prelude::*;
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, str::FromStr, sync::Arc, time::Duration};
use tokio::time::{interval, timeout, Instant, MissedTickBehavior};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

/// Destination types a device may advertise in `campaignTargetTypes`.
///
/// The kind-3079 parser keeps only these, and `TapTarget::is_supported`
/// accepts only these, each through its own validator arm.
pub(crate) const CAMPAIGN_TARGET_TYPES: [&str; 6] = [
    "app_route",
    "video_address",
    "creator_profile",
    "announcement",
    "featured_feed",
    "year_in_review",
];

#[derive(Debug, Deserialize)]
struct TapTarget {
    #[serde(rename = "type")]
    target_type: String,
    value: String,
}

impl TapTarget {
    fn is_supported(&self) -> bool {
        let full_pubkey = |key: &str| {
            key.len() == 64
                && key
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
                && PublicKey::from_hex(key).is_ok()
        };
        // An arm for an unlisted type stays unreachable, so devices can always
        // register every destination this accepts.
        if !CAMPAIGN_TARGET_TYPES.contains(&self.target_type.as_str()) {
            return false;
        }
        match self.target_type.as_str() {
            "app_route" => self.value == "/following/new",
            "year_in_review" => self.value == "2026",
            "creator_profile" => full_pubkey(&self.value),
            "announcement" | "featured_feed" => uuid::Uuid::parse_str(&self.value)
                .is_ok_and(|id| id.hyphenated().to_string() == self.value),
            "video_address" => {
                let mut parts = self.value.splitn(3, ':');
                parts.next() == Some("34236")
                    && parts.next().is_some_and(full_pubkey)
                    && parts.next().is_some_and(|d_tag| !d_tag.is_empty())
            }
            _ => false,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PendingDelivery {
    idempotency_key: String,
    /// The lease this row was handed out under, echoed back with the result.
    ///
    /// `idempotency_key` identifies the row; this identifies the *attempt*.
    /// `divine-engagement` re-offers a row whose lease has expired under a new
    /// `lease_id`, and records a result only while the echoed value is still
    /// the row's current lease, so a slow first attempt reporting late can no
    /// longer settle the second attempt's outcome.
    ///
    /// Required rather than optional on purpose: a result without it is
    /// rejected upstream, which would leave the row cycling through re-offers
    /// with nothing to show for them. Failing the decode stops the batch
    /// loudly instead.
    lease_id: String,
    campaign_revision_id: String,
    recipient_pubkey: String,
    category: String,
    title: String,
    body: String,
    tap_target: TapTarget,
    expires_at: Option<String>,
    /// Kept raw and validated in `deliver`, like `tap_target`: a constraint
    /// this build cannot validate fails its own row instead of the batch.
    #[serde(default)]
    release_eligibility: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PendingResponse {
    deliveries: Vec<PendingDelivery>,
    lease_seconds: u64,
}

#[derive(Debug, Serialize, PartialEq, Eq, Clone, Copy)]
#[serde(rename_all = "snake_case")]
enum DeliveryStatus {
    Delivered,
    Deferred,
    Suppressed,
    PermanentFailure,
    RetryableFailure,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct DeliveryResult {
    idempotency_key: String,
    /// Copied verbatim from the `PendingDelivery` this result settles.
    ///
    /// Never constructed from anything else: a result built with a lease the
    /// recipient was not offered under is silently dropped upstream.
    lease_id: String,
    status: DeliveryStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    retry_after: Option<String>,
}

#[derive(Debug, Serialize)]
struct ResultsRequest {
    results: Vec<DeliveryResult>,
}

/// How many results the campaign tool actually settled.
///
/// A result whose `lease_id` is no longer the row's current lease matches no
/// row upstream, and the POST still returns 200. Without reading this, a
/// discarded result is indistinguishable from an applied one and the row goes
/// round again with nothing to say why.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ResultsResponse {
    recorded: u32,
}

fn dedup_key(idempotency_key: &str) -> String {
    format!("campaign_delivery:{idempotency_key}")
}

/// Time reserved to POST a result before the engagement lease expires.
///
/// The HTTP client has a 30-second request timeout. Keeping the same amount in
/// hand means a delivery is never deliberately started when its result cannot
/// still be recorded inside the lease.
const RESULT_REPORT_RESERVE: Duration = Duration::from_secs(30);
const MAX_PENDING_RESPONSE_BYTES: usize = 2 * 1024 * 1024;

/// Cap on the results endpoint's reply, which is `{"recorded":1}`.
///
/// Separate from the pending cap and far smaller: that body carries a whole
/// batch of work, this one carries a single number, and it is now read once
/// per delivery rather than only when a report fails.
const MAX_RESULT_RESPONSE_BYTES: usize = 64 * 1024;

#[cfg(test)]
const TEST_LEASE_SECS: u64 = 300;

/// Drops a claim, so that whatever is re-offered gets a real second attempt.
///
/// Logged rather than propagated, because the caller is already returning a
/// result for this delivery and has nothing better to do with the error.
///
/// That is a genuine hole rather than a bounded one: a `retryable_failure`
/// returns the row to `pending_delivery` with its lease cleared, and
/// `divine-engagement` re-offers pending rows with no lease cutoff, so the
/// next poll can meet the claim this call failed to drop and settle the row
/// `already_delivered`. The realistic instance is the `token_lookup_failed`
/// path, where the lookup and this release share a Redis pool and fail
/// together. The claim window is tied to the remaining lease budget
/// (`claim_ttl_secs`) rather than to a fixed constant, so an abandoned claim
/// now expires close to when `divine-engagement` would re-offer the row
/// anyway instead of on a disconnected timer — narrower than before, not
/// closed.
async fn release_claim(state: &AppState, claim: &str, owner: &str, idempotency_key: &str) {
    match redis_store::release_campaign_delivery(&state.redis_pool, claim, owner).await {
        Ok(true) => {}
        // Nothing was dropped because the key was no longer this attempt's.
        // The send outlived its own claim and the key now belongs to the
        // re-offer that produced it. Worth a line: it is the only place that
        // becomes visible.
        Ok(false) => {
            warn!(key = %idempotency_key, "Campaign delivery claim was no longer ours to release")
        }
        Err(e) => {
            warn!(error = %e, key = %idempotency_key, "Failed to release campaign delivery claim")
        }
    }
}

/// Counts a device token dropped because FCM said it was gone.
///
/// Only a confirmed removal counts. `remove_token` returns false when the token
/// had already been dropped or belonged to another pubkey, and counting those
/// would inflate the metric with no-ops. Same reason label as the social path,
/// so `push_tokens_pruned_total{reason="invalid"}` stays one number across both
/// delivery paths rather than silently omitting campaigns.
fn record_invalid_token_pruned(removed: bool) {
    if removed {
        crate::metrics::tokens_pruned("invalid", 1);
    }
}

/// The error body, bounded for a log line.
///
/// `divine-engagement` distinguishes failures its status codes do not — three
/// different causes share a 403, and a 422 names the exact results row zod
/// rejected — so the body is the only artifact that says which one happened.
fn body_snippet(body: &str) -> String {
    body.chars().take(2048).collect()
}

async fn bounded_response_body(response: reqwest::Response, limit: usize) -> Result<Vec<u8>> {
    let mut body = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| {
            crate::error::ServiceError::Internal(format!("Campaign API body read failed: {e}"))
        })?;
        if body.len().saturating_add(chunk.len()) > limit {
            return Err(crate::error::ServiceError::Internal(format!(
                "Campaign API response exceeded {limit} bytes"
            )));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// Whether the campaign's own expiry has passed.
///
/// An expired campaign is dropped rather than delivered late. An unparseable
/// expiry counts as expired: a timestamp we cannot read is not permission.
fn is_expired(expires_at: Option<&str>, now: i64) -> bool {
    let Some(raw) = expires_at else {
        return false;
    };
    expiry_timestamp(raw).is_none_or(|expiry| expiry <= now)
}

fn expiry_timestamp(raw: &str) -> Option<i64> {
    let normalized;
    let candidate = if raw.len() == 17 && raw.ends_with('Z') {
        normalized = format!("{}:00Z", &raw[..raw.len() - 1]);
        normalized.as_str()
    } else {
        raw
    };
    chrono::DateTime::parse_from_rfc3339(candidate)
        .ok()
        .map(|parsed| parsed.timestamp())
}

/// Attach the Cloudflare Access service-token headers to an outbound request.
///
/// One definition so the roster publisher and the delivery pollers cannot drift
/// on which header carries which credential.
pub(crate) fn with_access_headers(
    request: reqwest::RequestBuilder,
    settings: &crate::config::CampaignDeliverySettings,
) -> reqwest::RequestBuilder {
    request
        .header("CF-Access-Client-Id", &settings.access_client_id)
        .header("CF-Access-Client-Secret", &settings.access_client_secret)
}

pub(crate) fn validate_api_base_url(raw: &str) -> Result<()> {
    let url = reqwest::Url::parse(raw).map_err(|e| {
        crate::error::ServiceError::Internal(format!("Invalid campaign API URL: {e}"))
    })?;
    let valid = url.scheme() == "https"
        && url.host_str().is_some()
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
        && matches!(url.path(), "" | "/");
    if !valid {
        return Err(crate::error::ServiceError::Internal(
            "Campaign API base URL must be a credential-free HTTPS origin".to_string(),
        ));
    }
    Ok(())
}

/// Returns the next UTC instant outside quiet hours, or `None` when delivery
/// is currently permitted for this device offset.
///
/// The result comes back with a `Z` suffix, not the `+00:00` an offset-based
/// RFC 3339 rendering would use. `divine-engagement` validates `retryAfter`
/// with zod's `z.iso.datetime()`, which accepts only the UTC designator, and
/// rejects the whole results batch when one field fails.
fn quiet_hours_retry_after(
    timezone_offset_minutes: i32,
    now: i64,
    settings: &crate::notification_delivery::DeliverySettings,
) -> Option<String> {
    let local_seconds = now + i64::from(timezone_offset_minutes) * 60;
    let seconds_today = local_seconds.rem_euclid(86_400);
    if !crate::notification_delivery::in_quiet_hours(timezone_offset_minutes, now, settings) {
        return None;
    }

    let until_end = (i64::from(settings.quiet_end_hour) * 3600 - seconds_today).rem_euclid(86400);
    chrono::DateTime::from_timestamp(now + until_end, 0)
        .map(|timestamp| timestamp.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
}

/// Builds the FCM payload for a campaign notification.
///
/// Data-only, matching the social notification path, so the client keeps
/// control of presentation. `campaignRevisionId` rather than a campaign id,
/// because the revision is what was approved and what the copy belongs to.
fn campaign_payload(delivery: &PendingDelivery, recipient: &PublicKey) -> FcmPayload {
    let mut data = HashMap::new();
    data.insert("type".to_string(), "campaign".to_string());
    data.insert("category".to_string(), delivery.category.clone());
    data.insert("title".to_string(), delivery.title.clone());
    data.insert("body".to_string(), delivery.body.clone());
    data.insert(
        "campaignRevisionId".to_string(),
        delivery.campaign_revision_id.clone(),
    );
    data.insert(
        "tapTargetType".to_string(),
        delivery.tap_target.target_type.clone(),
    );
    data.insert(
        "tapTargetValue".to_string(),
        delivery.tap_target.value.clone(),
    );
    data.insert("receiverPubkey".to_string(), recipient.to_hex());
    data.insert(
        "receiverNpub".to_string(),
        recipient.to_bech32().unwrap_or_default(),
    );

    FcmPayload {
        notification: None,
        data: Some(data),
        android: None,
        webpush: None,
        apns: None,
        collapse_key: None,
    }
}

// First likes and comments already use the instant/social delivery path.
// This additional milestone is opt-in and always respects quiet hours.
fn milestone_delivery(recipient: PublicKey, posted_at: i64) -> PendingDelivery {
    let key = recipient.to_hex();
    PendingDelivery {
        idempotency_key: format!("first-ten:{}", blake3::hash(key.as_bytes())),
        lease_id: String::new(),
        campaign_revision_id: "first-ten-v1".into(),
        recipient_pubkey: key.clone(),
        category: "engagement".into(),
        title: "Your first video hit 10 viewers".into(),
        body: "See how your video is doing.".into(),
        tap_target: TapTarget {
            target_type: "creator_profile".into(),
            value: key,
        },
        expires_at: chrono::DateTime::from_timestamp(posted_at + 86400, 0)
            .map(|at| at.to_rfc3339()),
        release_eligibility: None,
    }
}

pub(crate) async fn first_post(
    state: &AppState,
    recipient: PublicKey,
    posted_at: i64,
    now: i64,
) -> bool {
    let settings = &state.settings.campaign_delivery;
    if !settings.enabled || settings.allow_unverified_consent || settings.dedup_ttl_secs < 86400 {
        return false;
    }
    let delivery = milestone_delivery(recipient, posted_at);
    let result = deliver(state, &delivery, now, 120).await;
    matches!(
        result.status,
        DeliveryStatus::Delivered | DeliveryStatus::Suppressed | DeliveryStatus::PermanentFailure
    )
}

/// Delivers one campaign notification, or explains why it will not.
///
/// Order matters. Consent is refused before anything is looked up, so an
/// unconfigured deployment cannot leak the existence of a recipient by
/// behaving differently for one who has devices.
async fn deliver(
    state: &AppState,
    delivery: &PendingDelivery,
    now: i64,
    claim_ttl_secs: u64,
) -> DeliveryResult {
    let settings = &state.settings.campaign_delivery;

    let refuse = |status, reason: &str| DeliveryResult {
        idempotency_key: delivery.idempotency_key.clone(),
        lease_id: delivery.lease_id.clone(),
        status,
        reason: Some(reason.to_string()),
        retry_after: None,
    };

    if is_expired(delivery.expires_at.as_deref(), now) {
        return refuse(DeliveryStatus::Suppressed, "campaign_expired");
    }
    if !delivery.tap_target.is_supported() {
        return refuse(DeliveryStatus::PermanentFailure, "invalid_campaign_target");
    }
    let Ok(release) = delivery
        .release_eligibility
        .as_ref()
        .map(crate::release_eligibility::ReleaseEligibility::deserialize)
        .transpose()
    else {
        return refuse(
            DeliveryStatus::PermanentFailure,
            "invalid_release_eligibility",
        );
    };

    let Ok(recipient) = PublicKey::from_str(&delivery.recipient_pubkey) else {
        return refuse(DeliveryStatus::PermanentFailure, "invalid_recipient_pubkey");
    };
    // Bind on the first recipient attempt, before token/consent lookups can
    // fail and cause a retry. Future campaigns are not bound until offered.
    let remaining_lifetime = delivery
        .expires_at
        .as_deref()
        .and_then(expiry_timestamp)
        .map(|expiry| expiry.saturating_sub(now).max(0) as u64)
        .unwrap_or(0);
    let visit_generation = match crate::activity::generation_for_work(
        &state.redis_pool,
        &recipient,
        &format!("campaign:{}", delivery.idempotency_key),
        remaining_lifetime.saturating_add(settings.dedup_ttl_secs),
    )
    .await
    {
        Ok(generation) => generation,
        Err(_) => {
            return refuse(
                DeliveryStatus::RetryableFailure,
                "activity_authority_unavailable",
            )
        }
    };

    let recipient_hex = recipient.to_hex();
    let allowed = &state.settings.service.allowed_pubkeys;
    if !allowed.is_empty() && !allowed.iter().any(|pubkey| pubkey == &recipient_hex) {
        return refuse(DeliveryStatus::Suppressed, "recipient_not_allowed");
    }

    if !settings.allow_unverified_consent {
        match preferences::campaign_consent_enabled(&state.redis_pool, &recipient_hex).await {
            Ok(true) => {}
            Ok(false) => return refuse(DeliveryStatus::Suppressed, "campaign_consent_disabled"),
            Err(e) => {
                error!(error = %e, key = %delivery.idempotency_key, "Failed to load campaign consent");
                return refuse(DeliveryStatus::RetryableFailure, "consent_lookup_failed");
            }
        }
    }

    // Final idempotency lives here, not in the campaign tool. A lease can
    // expire after we accepted a message but before the result was reported,
    // so the same key will legitimately be offered again.
    //
    // The claim survives only a delivery. It is taken for the remaining API
    // lease and promoted to the full dedup window once FCM has accepted a
    // push; every path that returns from inside this function after taking
    // the claim drops it unless it promoted first. Holding the full window
    // across a failure would suppress the very retry this function asks for,
    // and the row would settle `already_delivered` for a push that never
    // landed. The one exception is external cancellation: `poll_once` wraps
    // this whole call in a timeout, and a claim can still be outstanding when
    // that timeout drops the future before any of the returns below run.
    //
    // Both writes are scoped to `owner`, so a cancelled or unexpectedly late
    // attempt cannot release or promote a successor's claim.
    let claim = dedup_key(&delivery.idempotency_key);
    let owner = redis_store::new_claim_owner();
    match redis_store::claim_campaign_delivery(
        &state.redis_pool,
        &claim,
        &owner,
        claim_ttl_secs.max(1),
    )
    .await
    {
        Ok(true) => {}
        Ok(false) => return refuse(DeliveryStatus::Suppressed, "already_delivered"),
        Err(e) => {
            error!(error = %e, key = %delivery.idempotency_key, "Failed to claim campaign delivery");
            return refuse(DeliveryStatus::RetryableFailure, "dedup_unavailable");
        }
    }

    let registered_tokens =
        match redis_store::get_tokens_with_timezone_offsets(&state.redis_pool, &recipient).await {
            Ok(tokens) => tokens,
            Err(e) => {
                error!(error = %e, key = %delivery.idempotency_key, "Failed to load device tokens");
                release_claim(state, &claim, &owner, &delivery.idempotency_key).await;
                return refuse(DeliveryStatus::RetryableFailure, "token_lookup_failed");
            }
        };

    if registered_tokens.is_empty() {
        release_claim(state, &claim, &owner, &delivery.idempotency_key).await;
        return refuse(DeliveryStatus::PermanentFailure, "no_device");
    }

    let registered_tokens = match redis_store::campaign_capable_tokens(
        &state.redis_pool,
        registered_tokens,
        &delivery.tap_target.target_type,
    )
    .await
    {
        Ok(tokens) if !tokens.is_empty() => tokens,
        Ok(_) => {
            release_claim(state, &claim, &owner, &delivery.idempotency_key).await;
            return refuse(DeliveryStatus::Suppressed, "campaign_target_unsupported");
        }
        Err(_) => {
            release_claim(state, &claim, &owner, &delivery.idempotency_key).await;
            return refuse(DeliveryStatus::RetryableFailure, "capability_lookup_failed");
        }
    };

    let registered_tokens = if let Some(release) = &release {
        match redis_store::release_eligible_tokens(&state.redis_pool, registered_tokens, release)
            .await
        {
            Ok((tokens, _)) if !tokens.is_empty() => tokens,
            Ok((_, unknown)) => {
                release_claim(state, &claim, &owner, &delivery.idempotency_key).await;
                return refuse(
                    DeliveryStatus::Suppressed,
                    if unknown {
                        "release_eligibility_unknown"
                    } else {
                        "release_not_applicable"
                    },
                );
            }
            Err(_) => {
                release_claim(state, &claim, &owner, &delivery.idempotency_key).await;
                return refuse(
                    DeliveryStatus::RetryableFailure,
                    "release_eligibility_lookup_failed",
                );
            }
        }
    } else {
        registered_tokens
    };

    let mut tokens = Vec::new();
    let mut earliest_retry_after: Option<String> = None;
    let mut timezone_unknown = false;
    for (token, offset) in registered_tokens {
        if settings.allow_unverified_consent {
            tokens.push(token);
            continue;
        }
        let Some(offset) = offset else {
            timezone_unknown = true;
            continue;
        };
        if let Some(retry_after) =
            quiet_hours_retry_after(offset, now, &state.settings.service.delivery)
        {
            if earliest_retry_after
                .as_ref()
                .is_none_or(|current| retry_after < *current)
            {
                earliest_retry_after = Some(retry_after);
            }
        } else {
            tokens.push(token);
        }
    }

    if tokens.is_empty() {
        release_claim(state, &claim, &owner, &delivery.idempotency_key).await;
        if let Some(retry_after) = earliest_retry_after {
            return DeliveryResult {
                idempotency_key: delivery.idempotency_key.clone(),
                lease_id: delivery.lease_id.clone(),
                status: DeliveryStatus::Deferred,
                reason: Some("recipient_quiet_hours".to_string()),
                retry_after: Some(retry_after),
            };
        }
        return refuse(
            DeliveryStatus::Suppressed,
            if timezone_unknown {
                "recipient_timezone_unknown"
            } else {
                "no_device"
            },
        );
    }

    match crate::notification_delivery::reserve_budget_for_class(
        &state.redis_pool,
        &recipient,
        &format!("campaign:{}", delivery.idempotency_key),
        &state.settings.service.delivery,
        Some(visit_generation),
        crate::notification_delivery::DeliveryClass::Campaign,
    )
    .await
    {
        Ok(crate::notification_delivery::BudgetDecision::Allowed) => {}
        Ok(_) => {
            release_claim(state, &claim, &owner, &delivery.idempotency_key).await;
            return refuse(DeliveryStatus::Suppressed, "recipient_frequency_capped");
        }
        Err(_) => {
            release_claim(state, &claim, &owner, &delivery.idempotency_key).await;
            return refuse(
                DeliveryStatus::RetryableFailure,
                "frequency_budget_unavailable",
            );
        }
    }
    let mut payload = campaign_payload(delivery, &recipient);
    crate::notification_delivery::immediate_delivery(&mut payload);
    match crate::notification_delivery::validate_reservation_for_class(
        &state.redis_pool,
        &recipient,
        &format!("campaign:{}", delivery.idempotency_key),
        &state.settings.service.delivery,
        Some(visit_generation),
        crate::notification_delivery::DeliveryClass::Campaign,
    )
    .await
    {
        Ok(true) => {}
        Ok(false) => {
            release_claim(state, &claim, &owner, &delivery.idempotency_key).await;
            return refuse(DeliveryStatus::Suppressed, "recipient_returned");
        }
        Err(_) => {
            release_claim(state, &claim, &owner, &delivery.idempotency_key).await;
            return refuse(
                DeliveryStatus::RetryableFailure,
                "activity_authority_unavailable",
            );
        }
    }
    let outcomes = state.fcm_client.send_batch(&tokens, payload).await;

    let mut delivered_tokens = Vec::new();
    let mut retryable = false;
    for (token, outcome) in outcomes {
        match outcome {
            Ok(()) => delivered_tokens.push(token),
            Err(FcmError::TokenNotRegistered) => {
                // The device is gone. Drop the token so the next campaign does
                // not pay for it again.
                match redis_store::remove_token(&state.redis_pool, &recipient, &token).await {
                    Ok(removed) => record_invalid_token_pruned(removed),
                    Err(e) => {
                        warn!(error = %e, key = %delivery.idempotency_key, "Failed to remove unregistered token")
                    }
                }
            }
            Err(e) => {
                warn!(error = %e, key = %delivery.idempotency_key, "Campaign push failed for one token");
                retryable = true;
            }
        }
    }

    // A delivered campaign push is the same proof of life a delivered social
    // one is, so it has to move the token away from the staleness sweep.
    // `cleanup_stale_tokens` deletes on that score alone and nothing else
    // writes it after registration, so without this a device whose only traffic
    // is campaigns gets deregistered while it is actively receiving them —
    // silently, which is the failure `refresh_token_activity` was added for.
    //
    // Logged rather than propagated, matching the social path: the push has
    // already shipped, and failing here would report a delivered notification
    // as failed and skip the claim promotion below.
    if !delivered_tokens.is_empty() {
        if let Err(e) =
            redis_store::refresh_token_activity(&state.redis_pool, &delivered_tokens).await
        {
            error!(
                error = %e,
                key = %delivery.idempotency_key,
                "Failed to refresh token activity after a delivered campaign push; the sweep may \
                 deregister a live device"
            );
        }
    }

    let accepted = !delivered_tokens.is_empty();
    if accepted {
        // A push landed, so the claim becomes the durable record of it and has
        // to outlive any re-offer.
        // Never below the in-flight window. EXPIRE sets rather than extends,
        // and dedup_ttl_secs is operator-settable with nothing tying it to
        // the returned lease, so a shorter value would leave a delivered push
        // holding a shorter claim than an in-flight one. Clamped here rather
        // than with EXPIRE's GT flag, which needs Redis 7 and this repo does
        // not pin the deployed version.
        match redis_store::promote_campaign_delivery(
            &state.redis_pool,
            &claim,
            &owner,
            settings.dedup_ttl_secs.max(claim_ttl_secs),
        )
        .await
        {
            Ok(true) => {}
            // The send outlived the claim, so a re-offer of this key can push a
            // second time. Both halves of that are the lease budget going
            // unread; the claim window is only standing in for it. Now also
            // covers the claim having been taken over rather than merely
            // expiring — either way it is not ours to extend.
            Ok(false) => {
                warn!(key = %delivery.idempotency_key, "Campaign delivery claim expired or was taken over mid-send")
            }
            Err(e) => {
                warn!(error = %e, key = %delivery.idempotency_key, "Failed to extend campaign delivery claim")
            }
        }
        DeliveryResult {
            idempotency_key: delivery.idempotency_key.clone(),
            lease_id: delivery.lease_id.clone(),
            status: DeliveryStatus::Delivered,
            reason: None,
            retry_after: None,
        }
    } else if retryable {
        release_claim(state, &claim, &owner, &delivery.idempotency_key).await;
        refuse(DeliveryStatus::RetryableFailure, "provider_error")
    } else {
        release_claim(state, &claim, &owner, &delivery.idempotency_key).await;
        refuse(DeliveryStatus::PermanentFailure, "no_device")
    }
}

async fn report_result(
    settings: &crate::config::CampaignDeliverySettings,
    http: &reqwest::Client,
    result: DeliveryResult,
) {
    let results_url = format!(
        "{}/api/internal/deliveries/results",
        settings.api_base_url.trim_end_matches('/')
    );
    // Taken before `result` moves into the request body below.
    let idempotency_key = result.idempotency_key.clone();
    let lease_id = result.lease_id.clone();
    let reported = with_access_headers(http.post(&results_url), settings)
        .json(&ResultsRequest {
            results: vec![result],
        })
        .send()
        .await;

    match reported {
        Ok(response) if response.status().is_success() => {
            // Bounded like the pending poll, and for the same reason: the body
            // is whatever the upstream chooses to send. `text()` would buffer
            // all of it, on the path every delivery now takes.
            let body = match bounded_response_body(response, MAX_RESULT_RESPONSE_BYTES).await {
                Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
                Err(e) => {
                    warn!(
                        error = %e,
                        key = %idempotency_key,
                        lease = %lease_id,
                        "Could not read the campaign delivery results response"
                    );
                    return;
                }
            };
            match serde_json::from_str::<ResultsResponse>(&body) {
                Ok(recorded) if recorded.recorded == 0 => warn!(
                    key = %idempotency_key,
                    lease = %lease_id,
                    "Campaign delivery result was not recorded; its lease is no longer current"
                ),
                Ok(_) => {}
                Err(e) => warn!(
                    error = %e,
                    key = %idempotency_key,
                    lease = %lease_id,
                    body = %body_snippet(&body),
                    "Could not read how many delivery results were recorded"
                ),
            }
        }
        Ok(response) => {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            warn!(
                status = %status,
                key = %idempotency_key,
                lease = %lease_id,
                body = %body_snippet(&body),
                "Reporting delivery result failed"
            );
        }
        Err(e) => warn!(
            error = %e,
            key = %idempotency_key,
            lease = %lease_id,
            "Reporting delivery result failed"
        ),
    }
}

/// The point in time by which a campaign batch's upstream lease expires.
///
/// `Instant::checked_add` rather than `+`: a malformed or absurd
/// `lease_seconds` from `divine-engagement` should surface as a poll error
/// like the zero-second case above it, not panic the process the way
/// `Instant`'s `Add<Duration>` does on overflow.
fn compute_lease_deadline(started_at: Instant, lease_seconds: u64) -> Result<Instant> {
    started_at
        .checked_add(Duration::from_secs(lease_seconds))
        .ok_or_else(|| {
            crate::error::ServiceError::Internal(format!(
                "Pending delivery response returned an unrepresentable lease: \
                 {lease_seconds} seconds"
            ))
        })
}

async fn poll_once(state: &AppState, http: &reqwest::Client) -> Result<usize> {
    let settings = &state.settings.campaign_delivery;
    let pending_url = format!(
        "{}/api/internal/deliveries/pending?limit={}",
        settings.api_base_url.trim_end_matches('/'),
        settings.batch_size
    );

    // Captured before the request goes out, not after the response decodes:
    // divine-engagement's lease clock is already running by the time it
    // sends the response, so anchoring any later makes every deadline below
    // more optimistic than the server's, by however long the GET and the
    // JSON decode took.
    let poll_started_at = Instant::now();
    let response = with_access_headers(http.get(&pending_url), settings)
        .send()
        .await
        .map_err(|e| {
            crate::error::ServiceError::Internal(format!("Pending delivery poll failed: {e}"))
        })?;

    if !response.status().is_success() {
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        return Err(crate::error::ServiceError::Internal(format!(
            "Pending delivery poll returned {status}: {}",
            body_snippet(&body)
        )));
    }

    let response_body = bounded_response_body(response, MAX_PENDING_RESPONSE_BYTES).await?;
    let pending: PendingResponse = serde_json::from_slice(&response_body).map_err(|e| {
        crate::error::ServiceError::Internal(format!("Pending delivery decode failed: {e}"))
    })?;

    if pending.deliveries.is_empty() {
        return Ok(0);
    }

    if pending.lease_seconds == 0 {
        return Err(crate::error::ServiceError::Internal(
            "Pending delivery response returned a zero-second lease".to_string(),
        ));
    }

    let lease_deadline = compute_lease_deadline(poll_started_at, pending.lease_seconds)?;
    let mut count = 0;
    for delivery in &pending.deliveries {
        let remaining = lease_deadline.saturating_duration_since(Instant::now());
        if remaining <= RESULT_REPORT_RESERVE {
            warn!(
                processed = count,
                total = pending.deliveries.len(),
                "Stopping campaign batch before its delivery lease expires"
            );
            break;
        }

        let claim_ttl_secs = remaining
            .as_secs()
            .saturating_add(u64::from(remaining.subsec_nanos() > 0))
            .max(1);
        let delivery_budget = remaining - RESULT_REPORT_RESERVE;
        let result = match timeout(
            delivery_budget,
            deliver(
                state,
                delivery,
                chrono::Utc::now().timestamp(),
                claim_ttl_secs,
            ),
        )
        .await
        {
            Ok(result) => result,
            Err(_) => {
                warn!(
                    key = %delivery.idempotency_key,
                    "Campaign delivery exhausted the remaining lease budget"
                );
                break;
            }
        };
        report_result(settings, http, result).await;
        count += 1;
    }

    Ok(count)
}

pub async fn run_campaign_delivery_service(
    state: Arc<AppState>,
    token: CancellationToken,
) -> Result<()> {
    let settings = state.settings.campaign_delivery.clone();

    if !settings.enabled {
        info!("Campaign delivery collection is disabled.");
        return Ok(());
    }
    if settings.api_base_url.is_empty()
        || settings.access_client_id.is_empty()
        || settings.access_client_secret.is_empty()
    {
        error!("Campaign delivery is enabled but not configured. Not polling.");
        return Ok(());
    }
    if let Err(e) = validate_api_base_url(&settings.api_base_url) {
        error!(error = %e, "Campaign delivery API URL is unsafe. Not polling.");
        return Ok(());
    }
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| crate::error::ServiceError::Internal(format!("HTTP client: {e}")))?;

    let mut ticker = interval(Duration::from_secs(settings.poll_interval_secs.max(1)));
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    info!(
        interval_secs = settings.poll_interval_secs,
        batch_size = settings.batch_size,
        "Starting campaign delivery collection."
    );

    loop {
        tokio::select! {
            biased;
            _ = token.cancelled() => {
                info!("Campaign delivery collection cancelled. Shutting down...");
                break;
            }
            _ = ticker.tick() => {
                match poll_once(&state, &http).await {
                    // `Ok(0)` also covers a non-empty batch that stopped before
                    // processing anything (budget exhausted or the first item
                    // timed out) - poll_once already warns for that case, so
                    // this line must not claim the batch was empty.
                    Ok(0) => debug!("No campaign deliveries processed."),
                    Ok(count) => info!(count, "Processed campaign deliveries."),
                    Err(e) => error!(error = %e, "Campaign delivery poll failed."),
                }
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fcm_sender::{FcmClient, FcmError, MockFcmSender};

    /// A Redis pool, or `None` when no Redis is reachable and none was asked for.
    ///
    /// Skipping is silent, and these tests assert the claim lifecycle, so a
    /// skipped run reports green having checked nothing. Refuse to skip wherever
    /// a Redis was asked for: `REDIS_URL` means an operator named one, and `CI`
    /// means the workflow stood one up as a service container.
    ///
    /// `CI` is the half that covers the workflow. It supplies Redis through
    /// `REDIS_HOST`/`REDIS_PORT`, which nothing in this codebase reads — the
    /// coverage exists only because the hardcoded fallback below happens to
    /// match the published port. Keying on `REDIS_URL` alone would leave
    /// exactly the drift this guard exists to catch unguarded.
    async fn test_redis_pool() -> Option<redis_store::RedisPool> {
        let explicit = std::env::var("REDIS_URL").ok();
        let demanded = explicit.is_some() || std::env::var("CI").is_ok();
        let redis_url = explicit
            .clone()
            .unwrap_or_else(|| "redis://localhost:6379".to_string());
        let reached = async {
            let pool = redis_store::create_pool(&redis_url, 5).await.ok()?;
            let mut conn = pool.get().await.ok()?;
            let pong: redis::RedisResult<String> = redis::cmd("PING").query_async(&mut *conn).await;
            drop(conn);
            pong.ok().map(|_| pool)
        }
        .await;

        if reached.is_none() && demanded {
            // Named, not echoed. A Redis URL carries `[:password@]`, and this
            // is a test panic, so it lands in whatever collects the run's
            // output. `state.rs` logs the source of this variable and never its
            // value, for the same reason.
            panic!(
                "no Redis at {} and one was demanded (REDIS_URL or CI set); refusing to skip",
                if explicit.is_some() {
                    "REDIS_URL"
                } else {
                    "the default localhost:6379"
                }
            );
        }
        reached
    }

    /// `state_with_sender` for the common `MockFcmSender` case.
    fn sending_state(pool: redis_store::RedisPool, sender: MockFcmSender) -> AppState {
        state_with_sender(pool, Box::new(sender))
    }

    /// Redis `TTL`: -2 when the key is gone, -1 when it has no expiry.
    async fn claim_ttl(pool: &redis_store::RedisPool, key: &str) -> i64 {
        let mut conn = pool.get().await.unwrap();
        redis::cmd("TTL")
            .arg(key)
            .query_async(&mut *conn)
            .await
            .unwrap()
    }

    /// The value a claim key is holding, or `None` when it is gone.
    async fn claim_value(pool: &redis_store::RedisPool, key: &str) -> Option<String> {
        let mut conn = pool.get().await.unwrap();
        redis::cmd("GET")
            .arg(key)
            .query_async(&mut *conn)
            .await
            .unwrap()
    }

    /// Deletes a claim key outright.
    ///
    /// Tests cannot go through `release_campaign_delivery`: the owner token is
    /// minted inside `deliver` and never leaves it, so a compare-and-delete
    /// from out here would be a silent no-op.
    async fn delete_claim(pool: &redis_store::RedisPool, key: &str) {
        let mut conn = pool.get().await.unwrap();
        let _: i64 = redis::cmd("DEL")
            .arg(key)
            .query_async(&mut *conn)
            .await
            .unwrap();
    }

    /// An FCM stub that records the claim's TTL at the moment of the send.
    ///
    /// The claim is short-lived only while it is in flight, and no path leaves
    /// it observable in that state afterwards, so it has to be read from here.
    struct ClaimProbe {
        pool: redis_store::RedisPool,
        claim: String,
        ttl_at_send: Arc<std::sync::Mutex<Option<i64>>>,
    }

    #[async_trait::async_trait]
    impl crate::fcm_sender::FcmSend for ClaimProbe {
        async fn send_single(
            &self,
            _token: &str,
            _payload: FcmPayload,
        ) -> std::result::Result<(), FcmError> {
            *self.ttl_at_send.lock().unwrap() = Some(claim_ttl(&self.pool, &self.claim).await);
            Ok(())
        }
    }

    /// An FCM stub that drops the claim mid-send.
    ///
    /// Reaches the branch where the send outlived the claim, which the code
    /// itself flags as producing a second push on the next re-offer.
    struct ClaimDestroyer {
        pool: redis_store::RedisPool,
        claim: String,
    }

    #[async_trait::async_trait]
    impl crate::fcm_sender::FcmSend for ClaimDestroyer {
        async fn send_single(
            &self,
            _token: &str,
            _payload: FcmPayload,
        ) -> std::result::Result<(), FcmError> {
            // A raw delete: this stands in for the claim expiring, and the
            // stub does not own it, so the compare-and-delete release would be
            // a no-op here.
            delete_claim(&self.pool, &self.claim).await;
            Ok(())
        }
    }

    /// An FCM stub that hands this attempt's claim to a successor mid-send.
    ///
    /// Exactly what a re-offer does behind a slow send: the claim lapses, the
    /// row is leased again, and the second attempt claims the same key for
    /// itself. Whatever the first attempt does next must not touch it.
    struct ClaimUsurper {
        pool: redis_store::RedisPool,
        claim: String,
        outcome: std::result::Result<(), FcmError>,
    }

    #[async_trait::async_trait]
    impl crate::fcm_sender::FcmSend for ClaimUsurper {
        async fn send_single(
            &self,
            _token: &str,
            _payload: FcmPayload,
        ) -> std::result::Result<(), FcmError> {
            delete_claim(&self.pool, &self.claim).await;
            let mut conn = self.pool.get().await.unwrap();
            let taken: Option<String> = redis::cmd("SET")
                .arg(&self.claim)
                .arg(SUCCESSOR_OWNER)
                .arg("NX")
                .arg("EX")
                .arg(TEST_LEASE_SECS)
                .query_async(&mut *conn)
                .await
                .unwrap();
            assert!(taken.is_some(), "the successor must get the claim");
            self.outcome.clone()
        }
    }

    /// The owner token `ClaimUsurper` plants, standing in for a second attempt.
    const SUCCESSOR_OWNER: &str = "successor-attempt";

    /// State whose consent gate is open, built around any `FcmSend` stub.
    ///
    /// The one place the whole `AppState` is spelled out, so a new field is one
    /// edit rather than one per test.
    fn state_with_sender(
        pool: redis_store::RedisPool,
        sender: Box<dyn crate::fcm_sender::FcmSend>,
    ) -> AppState {
        let mut settings = crate::config::Settings::new().unwrap();
        settings.campaign_delivery.allow_unverified_consent = true;
        AppState {
            settings,
            redis_pool: pool,
            fcm_client: Arc::new(FcmClient::new_with_impl(sender)),
            service_keys: None,
            crypto_service: None,
            nostr_client: Arc::new(Client::default()),
            profile_client: Arc::new(Client::default()),
            mention_parser_service: None,
        }
    }

    /// A delivery addressed to a real, registered recipient.
    async fn registered_delivery(
        pool: &redis_store::RedisPool,
        label: &str,
    ) -> (PendingDelivery, String) {
        let recipient = Keys::generate();
        let token = format!("campaign-{label}-{}", recipient.public_key().to_hex());
        redis_store::add_or_update_token(pool, &recipient.public_key(), &token)
            .await
            .unwrap();

        let mut pending = delivery(None);
        pending.idempotency_key = format!("rev-{label}:{}", recipient.public_key().to_hex());
        pending.lease_id = format!("lease-{label}");
        pending.recipient_pubkey = recipient.public_key().to_hex();
        (pending, token)
    }

    fn delivery(expires_at: Option<&str>) -> PendingDelivery {
        PendingDelivery {
            idempotency_key: "rev-1:abc".to_string(),
            lease_id: "2026-09-17T12:00:00.000Z".to_string(),
            campaign_revision_id: "rev-1".to_string(),
            recipient_pubkey: "a".repeat(64),
            category: "engagement".to_string(),
            title: "Three creators you follow posted".to_string(),
            body: "See what they made this week.".to_string(),
            tap_target: TapTarget {
                target_type: "app_route".to_string(),
                value: "/following/new".to_string(),
            },
            expires_at: expires_at.map(str::to_string),
            release_eligibility: None,
        }
    }

    #[tokio::test]
    async fn campaign_with_an_unsupported_target_is_never_sent() {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let (mut pending, _) = registered_delivery(&pool, "invalid-target").await;
        pending.tap_target.value = "/not-a-campaign-route".into();
        let sender = MockFcmSender::new();
        let state = sending_state(pool, sender.clone());
        let result = deliver(
            &state,
            &pending,
            Timestamp::now().as_secs() as i64,
            TEST_LEASE_SECS,
        )
        .await;
        assert_eq!(result.reason.as_deref(), Some("invalid_campaign_target"));
        assert!(sender.get_sent_messages().is_empty());
    }

    #[tokio::test]
    async fn campaign_video_does_not_interrupt_a_legacy_device() {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let (mut pending, _) = registered_delivery(&pool, "legacy-video").await;
        pending.tap_target = TapTarget {
            target_type: "video_address".into(),
            value: format!("34236:{}:clip", pending.recipient_pubkey),
        };
        let sender = MockFcmSender::new();
        let state = sending_state(pool.clone(), sender.clone());
        let result = deliver(
            &state,
            &pending,
            Timestamp::now().as_secs() as i64,
            TEST_LEASE_SECS,
        )
        .await;
        assert_eq!(result.status, DeliveryStatus::Suppressed);
        assert_eq!(
            result.reason.as_deref(),
            Some("campaign_target_unsupported")
        );
        assert!(sender.get_sent_messages().is_empty());
        assert_eq!(
            claim_ttl(&pool, &dedup_key(&pending.idempotency_key)).await,
            -2
        );
        pending.idempotency_key.push_str("-following");
        pending.tap_target = TapTarget {
            target_type: "app_route".into(),
            value: "/following/new".into(),
        };
        assert_eq!(
            deliver(
                &state,
                &pending,
                Timestamp::now().as_secs() as i64,
                TEST_LEASE_SECS
            )
            .await
            .status,
            DeliveryStatus::Delivered,
            "unsupported destinations must not spend the interruption allowance"
        );
    }

    #[tokio::test]
    async fn campaign_profile_reaches_only_capable_devices_and_dedupes_reoffers() {
        assert_campaign_reaches_only_capable_devices(
            "creator_profile",
            Keys::generate().public_key().to_hex(),
        )
        .await;
    }

    #[tokio::test]
    async fn recap_campaign_reaches_only_capable_devices_and_dedupes_reoffers() {
        assert_campaign_reaches_only_capable_devices("year_in_review", "2026".into()).await;
    }

    async fn assert_campaign_reaches_only_capable_devices(target_type: &str, value: String) {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let (mut pending, _) = registered_delivery(&pool, target_type).await;
        let recipient = PublicKey::from_str(&pending.recipient_pubkey).unwrap();
        let capable_token = format!("capable-{}", pending.recipient_pubkey);
        redis_store::add_or_update_token(&pool, &recipient, &capable_token)
            .await
            .unwrap();
        let mut conn = pool.get().await.unwrap();
        let _: () = redis::cmd("HSET")
            .arg("token_campaign_target_types")
            .arg(&capable_token)
            .arg(serde_json::json!(["app_route", "video_address", target_type]).to_string())
            .query_async(&mut *conn)
            .await
            .unwrap();
        drop(conn);
        pending.tap_target = TapTarget {
            target_type: target_type.into(),
            value,
        };
        let sender = MockFcmSender::new();
        let state = sending_state(pool, sender.clone());
        let now = Timestamp::now().as_secs() as i64;
        assert_eq!(
            deliver(&state, &pending, now, TEST_LEASE_SECS).await.status,
            DeliveryStatus::Delivered
        );
        assert_eq!(
            deliver(&state, &pending, now, TEST_LEASE_SECS)
                .await
                .reason
                .as_deref(),
            Some("already_delivered")
        );
        let sent = sender.get_sent_messages();
        assert_eq!(sent.len(), 1);
        let (token, payload) = &sent[0];
        assert_eq!(token, &capable_token);
        let data = payload.data.as_ref().expect("campaign data");
        assert_eq!(data["tapTargetType"], target_type);
        assert_eq!(data["tapTargetValue"], pending.tap_target.value);
    }

    #[test]
    fn announcement_and_featured_feed_targets_require_canonical_uuids() {
        for target_type in ["announcement", "featured_feed"] {
            for (value, valid) in [
                ("5e5503da-455a-4d93-8588-620c4cb2121f", true),
                ("5E5503DA-455A-4D93-8588-620C4CB2121F", false),
                ("5e5503da455a4d938588620c4cb2121f", false),
                ("not-a-uuid", false),
                ("", false),
            ] {
                assert_eq!(
                    TapTarget {
                        target_type: target_type.into(),
                        value: value.into()
                    }
                    .is_supported(),
                    valid
                );
            }
        }
    }

    #[test]
    fn year_in_review_target_accepts_only_2026() {
        for (value, valid) in [("2026", true), ("2025", false), ("/year-in-review", false)] {
            assert_eq!(
                TapTarget {
                    target_type: "year_in_review".into(),
                    value: value.into(),
                }
                .is_supported(),
                valid
            );
        }
    }

    #[test]
    fn every_registrable_campaign_target_type_has_a_destination_validator() {
        let pubkey = Keys::generate().public_key().to_hex();
        for target_type in CAMPAIGN_TARGET_TYPES {
            let value = match target_type {
                "app_route" => "/following/new".to_string(),
                "year_in_review" => "2026".to_string(),
                "video_address" => format!("34236:{pubkey}:clip"),
                "creator_profile" => pubkey.clone(),
                "announcement" | "featured_feed" => {
                    "5e5503da-455a-4d93-8588-620c4cb2121f".to_string()
                }
                other => panic!("add a sample destination for `{other}`"),
            };
            assert!(
                TapTarget {
                    target_type: target_type.into(),
                    value
                }
                .is_supported(),
                "`{target_type}` is registrable but no destination of that type is accepted"
            );
        }
    }

    fn pending_with_release(spec: serde_json::Value) -> serde_json::Result<PendingDelivery> {
        serde_json::from_value(delivery_json("release-fixture", Some(spec)))
    }

    fn release_spec(
        spec: serde_json::Value,
    ) -> serde_json::Result<crate::release_eligibility::ReleaseEligibility> {
        serde_json::from_value(spec)
    }

    #[test]
    fn release_contract_rejects_invalid_platform_channels_and_versions() {
        for (platform, channel, version) in [
            ("ios", "app_store", "1.2.3"),
            ("android", "google_play", "999999.999999.999999"),
            ("android", "zapstore", "0.0.0"),
        ] {
            assert!(release_spec(
                serde_json::json!({"platform":platform,"channel":channel,"version":version})
            )
            .is_ok());
        }
        assert!(pending_with_release(serde_json::Value::Null)
            .unwrap()
            .release_eligibility
            .is_none());
        for (platform, channel, version) in [
            ("ios", "google_play", "1.2.3"),
            ("ios", "zapstore", "1.2.3"),
            ("android", "app_store", "1.2.3"),
            ("web", "app_store", "1.2.3"),
            ("ios", "app_store", "01.2.3"),
            ("ios", "app_store", "1.2"),
            ("ios", "app_store", "1.2.3+4"),
            ("ios", "app_store", "1.2.3-beta"),
            ("ios", "app_store", "1000000.2.3"),
            ("ios", "app_store", " 1.2.3"),
        ] {
            let spec = serde_json::json!({"platform":platform,"channel":channel,"version":version});
            assert!(
                release_spec(spec.clone()).is_err(),
                "accepted {platform}/{channel}/{version}"
            );
            assert!(
                pending_with_release(spec).is_ok(),
                "{platform}/{channel}/{version} must fail its own row, not the batch decode"
            );
        }
    }

    #[test]
    fn one_unvalidatable_release_constraint_does_not_fail_the_batch_decode() {
        let mut rows = vec![delivery_json(
            "valid",
            Some(serde_json::json!({"platform":"ios","channel":"app_store","version":"1.2.3"})),
        )];
        for spec in [
            serde_json::json!({"platform":"android","channel":"new_store","version":"1.2.3"}),
            serde_json::json!({"platform":"ios","channel":"app_store","version":"1.2.3-beta"}),
            serde_json::json!({"platform":"ios","channel":"app_store","version":"1.2.3","minVersion":"1.0.0"}),
            serde_json::json!("ios"),
        ] {
            rows.push(delivery_json("invalid", Some(spec)));
        }
        let parsed: PendingResponse = serde_json::from_value(serde_json::json!({
            "deliveries": rows, "leaseSeconds": 300,
        }))
        .expect("an invalid release constraint must not fail the batch");
        assert_eq!(parsed.deliveries.len(), 5);
    }

    fn delivery_json(key: &str, release: Option<serde_json::Value>) -> serde_json::Value {
        serde_json::json!({
            "idempotencyKey": key, "leaseId": "lease-fixture",
            "campaignRevisionId": "revision-fixture", "recipientPubkey": "a".repeat(64),
            "category": "engagement", "title": "An update is available", "body": "See the changes.",
            "tapTarget": { "type": "app_route", "value": "/following/new" },
            "releaseEligibility": release,
        })
    }

    #[tokio::test]
    async fn invalid_release_constraint_fails_only_its_row_without_sending() {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let (base, _) = registered_delivery(&pool, "release-invalid").await;
        let mut pending = pending_with_release(
            serde_json::json!({"platform":"android","channel":"new_store","version":"1.2.3"}),
        )
        .unwrap();
        pending.idempotency_key = base.idempotency_key;
        pending.recipient_pubkey = base.recipient_pubkey;
        let sender = MockFcmSender::new();
        let state = sending_state(pool.clone(), sender.clone());
        let result = deliver(
            &state,
            &pending,
            Timestamp::now().as_secs() as i64,
            TEST_LEASE_SECS,
        )
        .await;
        assert_eq!(result.status, DeliveryStatus::PermanentFailure);
        assert_eq!(
            result.reason.as_deref(),
            Some("invalid_release_eligibility")
        );
        assert!(sender.get_sent_messages().is_empty());
        assert_eq!(
            claim_ttl(&pool, &dedup_key(&pending.idempotency_key)).await,
            -2
        );
    }

    #[tokio::test]
    async fn release_campaign_suppresses_inapplicable_or_unknown_devices_even_with_test_bypass() {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        for (platform, channel, version, reason) in [
            ("ios", "app_store", "1.2.3", "release_not_applicable"),
            ("ios", "app_store", "1.3.0", "release_not_applicable"),
            ("android", "google_play", "1.0.0", "release_not_applicable"),
            ("android", "zapstore", "1.0.0", "release_not_applicable"),
            ("ios", "app_store", "1.0.bad", "release_eligibility_unknown"),
            ("ios", "app_store", "", "release_eligibility_unknown"),
            ("ios", "zapstore", "1.0.0", "release_eligibility_unknown"),
            ("", "", "", "release_eligibility_unknown"),
        ] {
            let (base, token) = registered_delivery(&pool, "release-suppressed").await;
            let mut pending = pending_with_release(
                serde_json::json!({"platform":"ios","channel":"app_store","version":"1.2.3"}),
            )
            .unwrap();
            pending.idempotency_key = base.idempotency_key;
            pending.recipient_pubkey = base.recipient_pubkey;
            let mut conn = pool.get().await.unwrap();
            let _: () = redis::cmd("HSET").arg("token_release_metadata").arg(&token)
                .arg(serde_json::json!({"platform":platform,"installChannel":channel,"appVersion":version}).to_string())
                .query_async(&mut *conn).await.unwrap();
            drop(conn);
            let sender = MockFcmSender::new();
            let state = sending_state(pool.clone(), sender.clone());
            let result = deliver(
                &state,
                &pending,
                Timestamp::now().as_secs() as i64,
                TEST_LEASE_SECS,
            )
            .await;
            assert_eq!(
                result.status,
                DeliveryStatus::Suppressed,
                "{platform}/{channel}/{version}"
            );
            assert_eq!(result.reason.as_deref(), Some(reason));
            assert!(sender.get_sent_messages().is_empty());
            assert_eq!(
                claim_ttl(&pool, &dedup_key(&pending.idempotency_key)).await,
                -2
            );
        }
    }

    #[tokio::test]
    async fn delayed_signed_registration_cannot_send_release_to_updated_device() {
        let pool = test_redis_pool().await.expect("Redis required");
        let user = Keys::generate();
        let service = Keys::generate();
        let token = format!("synthetic-campaign-order-{}", user.public_key().to_hex());
        let sender = MockFcmSender::new();
        let mut state = sending_state(pool.clone(), sender.clone());
        state.service_keys = Some(service.clone());
        state.crypto_service = Some(crate::crypto::CryptoService::new(service.clone()));
        let (tx, rx) = tokio::sync::mpsc::channel(2);
        let now = Timestamp::now().as_secs();
        for (version, at) in [("2.0.0", now), ("1.0.0", now - 1)] {
            let encrypted = nostr_sdk::nips::nip44::encrypt(user.secret_key(), &service.public_key(),
                serde_json::json!({"token":token,"platform":"ios","installChannel":"app_store","appVersion":version}).to_string(),
                nostr_sdk::nips::nip44::Version::V2).unwrap();
            let event = EventBuilder::new(Kind::from(3079), encrypted)
                .tag(Tag::public_key(service.public_key()))
                .custom_created_at(Timestamp::from(at))
                .sign_with_keys(&user)
                .unwrap();
            assert!(event.verify().is_ok());
            tx.send((
                Box::new(event),
                crate::event_handler::EventContext::Historical,
            ))
            .await
            .unwrap();
        }
        drop(tx);
        let state = Arc::new(state);
        crate::event_handler::run(
            state.clone(),
            rx,
            tokio_util::sync::CancellationToken::new(),
        )
        .await
        .unwrap();
        let mut pending = pending_with_release(
            serde_json::json!({"platform":"ios","channel":"app_store","version":"2.0.0"}),
        )
        .unwrap();
        pending.idempotency_key = format!("synthetic-order-{}", user.public_key().to_hex());
        pending.recipient_pubkey = user.public_key().to_hex();
        let outcome = deliver(&state, &pending, now as i64, TEST_LEASE_SECS).await;
        assert_eq!(outcome.status, DeliveryStatus::Suppressed);
        assert_eq!(outcome.reason.as_deref(), Some("release_not_applicable"));
        assert!(sender.get_sent_messages().is_empty());
    }

    #[tokio::test]
    async fn release_campaign_sends_only_older_matching_devices() {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        for (platform, channel) in [
            ("ios", "app_store"),
            ("android", "google_play"),
            ("android", "zapstore"),
        ] {
            let (base, legacy) = registered_delivery(&pool, "release-mixed").await;
            let recipient = PublicKey::from_str(&base.recipient_pubkey).unwrap();
            let mut pending = pending_with_release(
                serde_json::json!({"platform":platform,"channel":channel,"version":"1.10.0"}),
            )
            .unwrap();
            pending.idempotency_key = base.idempotency_key;
            pending.recipient_pubkey = base.recipient_pubkey;
            let mut expected = Vec::new();
            for (index, version) in ["1.9.99", "0.999999.999999", "1.10.0", "2.0.0", "bad"]
                .iter()
                .enumerate()
            {
                let token = format!("synthetic-release-{index}-{}", pending.recipient_pubkey);
                redis_store::add_or_update_token(&pool, &recipient, &token)
                    .await
                    .unwrap();
                let mut conn = pool.get().await.unwrap();
                let _: () = redis::cmd("HSET").arg("token_release_metadata").arg(&token)
                    .arg(serde_json::json!({"platform":platform,"installChannel":channel,"appVersion":version}).to_string())
                    .query_async(&mut *conn).await.unwrap();
                if index < 2 {
                    expected.push(token);
                }
            }
            let sender = MockFcmSender::new();
            let state = sending_state(pool.clone(), sender.clone());
            let now = Timestamp::now().as_secs() as i64;
            assert_eq!(
                deliver(&state, &pending, now, TEST_LEASE_SECS).await.status,
                DeliveryStatus::Delivered
            );
            assert_eq!(
                deliver(&state, &pending, now, TEST_LEASE_SECS)
                    .await
                    .reason
                    .as_deref(),
                Some("already_delivered")
            );
            let mut sent: Vec<String> = sender
                .get_sent_messages()
                .into_iter()
                .map(|(token, _)| token)
                .collect();
            sent.sort();
            expected.sort();
            assert_eq!(sent, expected);
            assert!(!sent.contains(&legacy));
        }
    }

    #[tokio::test]
    async fn release_campaign_does_not_cross_android_install_channels() {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        for (device_channel, release_channel) in
            [("zapstore", "google_play"), ("google_play", "zapstore")]
        {
            let (base, token) = registered_delivery(&pool, "release-channel").await;
            let mut pending = pending_with_release(serde_json::json!({"platform":"android","channel":release_channel,"version":"2.0.0"})).unwrap();
            pending.idempotency_key = base.idempotency_key;
            pending.recipient_pubkey = base.recipient_pubkey;
            let mut conn = pool.get().await.unwrap();
            let _: () = redis::cmd("HSET").arg("token_release_metadata").arg(&token)
                .arg(serde_json::json!({"platform":"android","installChannel":device_channel,"appVersion":"1.0.0"}).to_string())
                .query_async(&mut *conn).await.unwrap();
            drop(conn);
            let sender = MockFcmSender::new();
            let state = sending_state(pool.clone(), sender.clone());
            let result = deliver(
                &state,
                &pending,
                Timestamp::now().as_secs() as i64,
                TEST_LEASE_SECS,
            )
            .await;
            assert_eq!(result.status, DeliveryStatus::Suppressed);
            assert_eq!(result.reason.as_deref(), Some("release_not_applicable"));
            assert!(sender.get_sent_messages().is_empty());
        }
    }

    #[tokio::test]
    async fn release_campaign_keeps_consent_quiet_hours_caps_and_expiry_enforced() {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let noon = chrono::DateTime::parse_from_rfc3339("2026-01-01T12:00:00Z")
            .unwrap()
            .timestamp();
        for (consent, offset, cap, expiry, status, reason) in [
            (true, Some(0), 20, None, DeliveryStatus::Delivered, ""),
            (
                false,
                Some(0),
                20,
                None,
                DeliveryStatus::Suppressed,
                "campaign_consent_disabled",
            ),
            (
                true,
                Some(720),
                20,
                None,
                DeliveryStatus::Deferred,
                "recipient_quiet_hours",
            ),
            (
                true,
                None,
                20,
                None,
                DeliveryStatus::Suppressed,
                "recipient_timezone_unknown",
            ),
            (
                true,
                Some(0),
                0,
                None,
                DeliveryStatus::Suppressed,
                "recipient_frequency_capped",
            ),
            (
                true,
                Some(0),
                20,
                Some("2020-01-01T00:00:00Z"),
                DeliveryStatus::Suppressed,
                "campaign_expired",
            ),
        ] {
            let (base, token) = registered_delivery(&pool, "release-guards").await;
            let recipient = PublicKey::from_str(&base.recipient_pubkey).unwrap();
            redis_store::add_or_update_token_with_timezone(&pool, &recipient, &token, offset)
                .await
                .unwrap();
            let mut conn = pool.get().await.unwrap();
            let _: () = redis::cmd("HSET")
                .arg("token_release_metadata")
                .arg(&token)
                .arg(r#"{"platform":"ios","installChannel":"app_store","appVersion":"1.0.0"}"#)
                .query_async(&mut *conn)
                .await
                .unwrap();
            drop(conn);
            preferences::set_user_preferences_with_campaign_consent(
                &pool,
                &base.recipient_pubkey,
                &preferences::UserPreferences {
                    kinds: vec![],
                    ..Default::default()
                },
                consent,
            )
            .await
            .unwrap();
            let mut pending = pending_with_release(
                serde_json::json!({"platform":"ios","channel":"app_store","version":"2.0.0"}),
            )
            .unwrap();
            pending.idempotency_key = base.idempotency_key;
            pending.recipient_pubkey = base.recipient_pubkey;
            pending.expires_at = expiry.map(str::to_owned);
            let sender = MockFcmSender::new();
            let mut state = sending_state(pool.clone(), sender.clone());
            state.settings.campaign_delivery.allow_unverified_consent = false;
            state.settings.service.delivery.daily_cap = cap;
            let result = deliver(&state, &pending, noon, TEST_LEASE_SECS).await;
            assert_eq!(result.status, status);
            assert_eq!(
                result.reason.as_deref(),
                (!reason.is_empty()).then_some(reason)
            );
            assert_eq!(
                sender.get_sent_messages().len(),
                usize::from(status == DeliveryStatus::Delivered)
            );
        }
    }

    #[test]
    fn campaign_targets_require_lowercase_full_pubkeys() {
        for target in [
            TapTarget {
                target_type: "creator_profile".into(),
                value: "AB".repeat(32),
            },
            TapTarget {
                target_type: "video_address".into(),
                value: format!("34236:{}:clip", "AB".repeat(32)),
            },
        ] {
            assert!(!target.is_supported());
        }
    }

    #[test]
    fn milestone_deduplicates_across_post_edits_and_expires() {
        let owner = nostr_sdk::Keys::generate().public_key();
        let first = milestone_delivery(owner, 1000);
        assert_eq!(
            first.idempotency_key,
            milestone_delivery(owner, 2000).idempotency_key
        );
        assert!(!first.idempotency_key.contains(&owner.to_hex()));
        assert!(first.tap_target.is_supported());
        assert!(is_expired(first.expires_at.as_deref(), 87400));
    }

    #[test]
    fn test_no_expiry_is_not_expired() {
        assert!(!is_expired(None, 1_800_000_000));
    }

    #[test]
    fn test_future_expiry_is_live() {
        assert!(!is_expired(Some("2030-01-01T00:00:00Z"), 1_800_000_000));
    }

    #[test]
    fn test_past_expiry_is_expired() {
        assert!(is_expired(Some("2020-01-01T00:00:00Z"), 1_800_000_000));
    }

    #[test]
    fn test_unparseable_expiry_counts_as_expired() {
        // A timestamp we cannot read is not permission to send.
        assert!(is_expired(Some("whenever"), 1_800_000_000));
    }

    #[test]
    fn test_minute_precision_expiry_matches_engagement_schema() {
        let expiry = chrono::DateTime::parse_from_rfc3339("2026-01-01T12:30:00Z")
            .unwrap()
            .timestamp();
        assert!(is_expired(Some("2026-01-01T12:30Z"), expiry));
        assert!(!is_expired(Some("2026-01-01T12:30Z"), expiry - 1));
    }

    #[test]
    fn test_campaign_api_requires_a_plain_https_origin() {
        assert!(validate_api_base_url("https://engagement.admin.divine.video").is_ok());
        for unsafe_url in [
            "http://engagement.admin.divine.video",
            "https://user:secret@engagement.admin.divine.video",
            "https://engagement.admin.divine.video/path",
            "https://engagement.admin.divine.video?redirect=elsewhere",
        ] {
            assert!(
                validate_api_base_url(unsafe_url).is_err(),
                "{unsafe_url} must be rejected"
            );
        }
    }

    #[test]
    fn test_quiet_hours_use_recipient_local_offset() {
        let noon_utc = chrono::DateTime::parse_from_rfc3339("2026-01-01T12:00:00Z")
            .unwrap()
            .timestamp();
        assert_eq!(
            quiet_hours_retry_after(
                0,
                noon_utc,
                &crate::notification_delivery::DeliverySettings::default()
            ),
            None
        );

        // `Z`, not `+00:00`: divine-engagement parses retryAfter with zod's
        // `z.iso.datetime()`, which rejects an offset-form UTC timestamp and
        // then rejects the entire results batch.
        let retry = quiet_hours_retry_after(
            600,
            noon_utc,
            &crate::notification_delivery::DeliverySettings::default(),
        )
        .expect("22:00 local is quiet");
        assert_eq!(retry, "2026-01-01T21:00:00Z");

        let retry = quiet_hours_retry_after(
            -480,
            noon_utc,
            &crate::notification_delivery::DeliverySettings::default(),
        )
        .expect("04:00 local is quiet");
        assert_eq!(retry, "2026-01-01T15:00:00Z");
    }

    #[test]
    fn test_quiet_hours_boundaries_are_fail_closed() {
        let at_seven = chrono::DateTime::parse_from_rfc3339("2026-01-01T07:00:00Z")
            .unwrap()
            .timestamp();
        let at_twenty_one = chrono::DateTime::parse_from_rfc3339("2026-01-01T21:00:00Z")
            .unwrap()
            .timestamp();
        assert_eq!(
            quiet_hours_retry_after(
                0,
                at_seven,
                &crate::notification_delivery::DeliverySettings::default()
            ),
            None
        );
        assert_eq!(
            quiet_hours_retry_after(
                0,
                at_twenty_one,
                &crate::notification_delivery::DeliverySettings::default()
            ),
            Some("2026-01-02T07:00:00Z".into())
        );
    }

    #[test]
    fn test_compute_lease_deadline_rejects_an_unrepresentable_lease() {
        // u64::MAX seconds cannot be added to any Instant without overflowing
        // the platform's monotonic-clock representation; this must be
        // reported, not panic the process the way `Instant`'s `Add<Duration>`
        // does on overflow.
        assert!(compute_lease_deadline(Instant::now(), u64::MAX).is_err());
    }

    #[test]
    fn test_compute_lease_deadline_holds_the_full_lease_for_an_ordinary_value() {
        let started = Instant::now();
        let deadline = compute_lease_deadline(started, TEST_LEASE_SECS)
            .expect("an ordinary lease must compute");
        assert_eq!(deadline, started + Duration::from_secs(TEST_LEASE_SECS));
    }

    #[test]
    fn test_payload_is_data_only_and_carries_every_delivery_value() {
        // Whole-map equality, not spot checks, and not a search of the encoded
        // form for the substring "token" — real FCM registration tokens do not
        // contain that word, so a substring check cannot detect one. `HashMap`
        // equality is length plus per-key value equality, so this pins the key
        // set and which delivery field feeds each key at once: an extra key, a
        // missing one, and a wrong-source insert (the tap type where the tap
        // value goes, title and body swapped) all fail here.
        let recipient = Keys::generate().public_key();
        let payload = campaign_payload(&delivery(None), &recipient);

        assert!(payload.notification.is_none(), "must stay data-only");
        assert!(
            payload.collapse_key.is_none(),
            "campaigns are not like/repost coalescing groups"
        );
        let data = payload.data.expect("data");

        let expected: HashMap<String, String> = [
            ("type", "campaign".to_string()),
            ("category", "engagement".to_string()),
            ("title", "Three creators you follow posted".to_string()),
            ("body", "See what they made this week.".to_string()),
            ("campaignRevisionId", "rev-1".to_string()),
            ("tapTargetType", "app_route".to_string()),
            ("tapTargetValue", "/following/new".to_string()),
            ("receiverPubkey", recipient.to_hex()),
            ("receiverNpub", recipient.to_bech32().expect("npub")),
        ]
        .into_iter()
        .map(|(key, value)| (key.to_string(), value))
        .collect();

        assert_eq!(
            data, expected,
            "campaign payload changed; confirm no device token or other \
             sensitive field was introduced before updating this map"
        );
    }

    #[test]
    fn test_pending_delivery_decodes_the_contract_shape() {
        let json = r#"{
            "idempotencyKey": "rev-1:abc",
            "leaseId": "2026-08-05T11:55:00.000Z",
            "campaignRevisionId": "rev-1",
            "recipientPubkey": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "category": "engagement",
            "title": "t",
            "body": "b",
            "tapTarget": { "type": "app_route", "value": "/x" },
            "expiresAt": null
        }"#;
        let parsed: PendingDelivery = serde_json::from_str(json).expect("decodes");
        assert_eq!(parsed.idempotency_key, "rev-1:abc");
        assert_eq!(parsed.lease_id, "2026-08-05T11:55:00.000Z");
        assert_eq!(parsed.tap_target.target_type, "app_route");
        assert!(PublicKey::from_str(&parsed.recipient_pubkey).is_ok());
        assert!(parsed.expires_at.is_none());
    }

    #[test]
    fn test_pending_delivery_requires_a_lease_id() {
        let json = r#"{
            "idempotencyKey": "rev-1:abc",
            "campaignRevisionId": "rev-1",
            "recipientPubkey": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "category": "engagement",
            "title": "t",
            "body": "b",
            "tapTarget": { "type": "app_route", "value": "/x" },
            "expiresAt": null
        }"#;

        assert!(serde_json::from_str::<PendingDelivery>(json).is_err());
    }

    #[test]
    fn test_pending_envelope_decodes_what_engagement_serves() {
        // The wire body is the envelope, not a bare delivery: engagement
        // unconditionally returns {"deliveries": [...], "leaseSeconds": 300}.
        // Pin both fields because the lease is part of the correctness
        // contract, not ignorable envelope metadata.
        let json = r#"{
            "deliveries": [{
                "idempotencyKey": "rev-1:abc",
                "leaseId": "2026-08-05T11:55:00.000Z",
                "campaignRevisionId": "rev-1",
                "recipientPubkey": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "category": "engagement",
                "title": "t",
                "body": "b",
                "tapTarget": { "type": "app_route", "value": "/x" },
                "expiresAt": "2026-08-05T12:00:00Z"
            }],
            "leaseSeconds": 300
        }"#;
        let parsed: PendingResponse = serde_json::from_str(json).expect("decodes");
        assert_eq!(parsed.deliveries.len(), 1);
        assert_eq!(parsed.lease_seconds, 300);
        assert_eq!(parsed.deliveries[0].idempotency_key, "rev-1:abc");
        assert_eq!(parsed.deliveries[0].lease_id, "2026-08-05T11:55:00.000Z");
        assert_eq!(
            parsed.deliveries[0].expires_at.as_deref(),
            Some("2026-08-05T12:00:00Z")
        );
    }

    #[test]
    fn test_decoded_expiry_survives_serde() {
        // The expiry tests above feed `is_expired` hand-written literals and the
        // decode test only ever sees `null`, so nothing carried a real
        // `expiresAt` across serde into `is_expired`. This does not reach the
        // gate in `deliver()`, which is still uncovered. Without this, dropping the
        // field from deserialization makes every campaign never-expiring and
        // the whole suite stays green.
        let json = r#"{
            "idempotencyKey": "rev-1:abc",
            "leaseId": "2026-08-05T11:55:00.000Z",
            "campaignRevisionId": "rev-1",
            "recipientPubkey": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "category": "engagement",
            "title": "t",
            "body": "b",
            "tapTarget": { "type": "app_route", "value": "/x" },
            "expiresAt": "2026-08-05T12:00:00Z"
        }"#;
        let parsed: PendingDelivery = serde_json::from_str(json).expect("decodes");
        assert_eq!(parsed.expires_at.as_deref(), Some("2026-08-05T12:00:00Z"));

        // 2026-08-05T12:00:00Z is 1785931200.
        assert!(!is_expired(parsed.expires_at.as_deref(), 1_785_931_199));
        // The campaign expires on the instant, not after it.
        assert!(is_expired(parsed.expires_at.as_deref(), 1_785_931_200));
        assert!(is_expired(parsed.expires_at.as_deref(), 1_785_931_201));
    }

    #[test]
    fn test_result_serialises_to_the_contract_statuses() {
        // divine-engagement parses `status` as a closed enum over the whole
        // results array, so one off-contract string rejects the entire batch.
        // Every variant needs pinning, not just the one this test used to cover.
        for (status, wire) in [
            (DeliveryStatus::Delivered, "delivered"),
            (DeliveryStatus::Deferred, "deferred"),
            (DeliveryStatus::Suppressed, "suppressed"),
            (DeliveryStatus::PermanentFailure, "permanent_failure"),
            (DeliveryStatus::RetryableFailure, "retryable_failure"),
        ] {
            let encoded = serde_json::to_string(&DeliveryResult {
                idempotency_key: "k".to_string(),
                lease_id: "2026-09-17T12:00:00.000Z".to_string(),
                status,
                reason: None,
                retry_after: None,
            })
            .unwrap();
            assert!(
                encoded.contains(&format!("\"status\":\"{wire}\"")),
                "{status:?} must serialise as {wire}, got {encoded}"
            );
            assert!(encoded.contains("\"idempotencyKey\":\"k\""));
            // camelCase, and never omitted: engagement drops a result it
            // cannot match to the lease it handed out.
            assert!(
                encoded.contains("\"leaseId\":\"2026-09-17T12:00:00.000Z\""),
                "{status:?} must carry leaseId, got {encoded}"
            );
            // `reason: None` must be omitted, not emitted as null.
            assert!(!encoded.contains("reason"));
        }
    }

    #[test]
    fn test_results_response_reports_how_many_rows_settled() {
        // 200 with `recorded: 0` is how the campaign tool says it discarded
        // the result, so the count has to decode rather than be skipped.
        // Only the name on this side is pinned here: a rename upstream is
        // invisible from this repo, and the stub-endpoint tests below are as
        // close as it gets to reading a real reply.
        let none: ResultsResponse = serde_json::from_str(r#"{"recorded":0}"#).expect("decodes");
        assert_eq!(none.recorded, 0);
        let one: ResultsResponse = serde_json::from_str(r#"{"recorded":1}"#).expect("decodes");
        assert_eq!(one.recorded, 1);
    }

    #[test]
    fn test_results_request_is_the_envelope_the_contract_expects() {
        // This is the struct poll_once actually puts on the wire.
        let encoded = serde_json::to_string(&ResultsRequest {
            results: vec![DeliveryResult {
                idempotency_key: "rev-1:abc".to_string(),
                lease_id: "2026-09-17T12:00:00.000Z".to_string(),
                status: DeliveryStatus::RetryableFailure,
                reason: Some("provider_error".to_string()),
                retry_after: None,
            }],
        })
        .unwrap();
        assert_eq!(
            encoded,
            r#"{"results":[{"idempotencyKey":"rev-1:abc","leaseId":"2026-09-17T12:00:00.000Z","status":"retryable_failure","reason":"provider_error"}]}"#
        );
    }

    #[tokio::test]
    async fn preflight_failure_cannot_rebind_a_campaign_after_a_visit() {
        let pool = test_redis_pool().await.expect("Redis is required");
        let (pending, token) = registered_delivery(&pool, "visit-preflight").await;
        let recipient = PublicKey::from_str(&pending.recipient_pubkey).unwrap();
        let token_key = format!("user_tokens:{}", recipient.to_hex());
        let mut conn = pool.get().await.unwrap();
        redis::cmd("SET")
            .arg(&token_key)
            .arg("synthetic-wrong-type")
            .query_async::<()>(&mut *conn)
            .await
            .unwrap();
        drop(conn);
        let sender = MockFcmSender::new();
        let state = sending_state(pool.clone(), sender.clone());
        let first = deliver(&state, &pending, 1_800_000_000, TEST_LEASE_SECS).await;
        assert_eq!(first.status, DeliveryStatus::RetryableFailure);
        assert_eq!(first.reason.as_deref(), Some("token_lookup_failed"));
        let session = uuid::Uuid::new_v4();
        for (sequence, activity_state) in [
            (1, crate::activity::ActivityState::Foreground),
            (2, crate::activity::ActivityState::Background),
        ] {
            crate::activity::record_activity(
                &pool,
                &recipient,
                &crate::activity::ActivityUpdate {
                    session_id: session,
                    sequence,
                    visit: 1,
                    state: activity_state,
                },
            )
            .await
            .unwrap();
        }
        let mut conn = pool.get().await.unwrap();
        redis::cmd("DEL")
            .arg(&token_key)
            .query_async::<()>(&mut *conn)
            .await
            .unwrap();
        drop(conn);
        redis_store::add_or_update_token(&pool, &recipient, &token)
            .await
            .unwrap();
        let retry = deliver(&state, &pending, 1_800_000_000, TEST_LEASE_SECS).await;
        assert_eq!(retry.status, DeliveryStatus::Suppressed);
        assert!(sender.get_sent_messages().is_empty());
    }

    #[tokio::test]
    async fn test_a_failed_send_releases_the_claim_so_the_re_offer_delivers() {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let (pending, token) = registered_delivery(&pool, "retry").await;
        let claim = dedup_key(&pending.idempotency_key);

        // Attempt one: FCM refuses, so this reports retryable_failure and
        // divine-engagement re-offers the row once the lease expires.
        let failing = MockFcmSender::new();
        failing.set_error_for_token(&token, FcmError::InternalError);
        let first = deliver(
            &sending_state(pool.clone(), failing),
            &pending,
            1_800_000_000,
            TEST_LEASE_SECS,
        )
        .await;
        assert_eq!(first.status, DeliveryStatus::RetryableFailure);
        assert_eq!(first.reason.as_deref(), Some("provider_error"));
        assert_eq!(
            claim_ttl(&pool, &claim).await,
            -2,
            "a retryable failure must leave no claim behind"
        );

        // Attempt two, the re-offer: it has to actually send. Holding the claim
        // here is what silently loses the push and records it as delivered.
        let working = MockFcmSender::new();
        let second = deliver(
            &sending_state(pool.clone(), working.clone()),
            &pending,
            1_800_000_000,
            TEST_LEASE_SECS,
        )
        .await;
        assert_eq!(
            second.status,
            DeliveryStatus::Delivered,
            "the re-offered delivery must send, not settle already_delivered"
        );
        assert_eq!(
            working.get_sent_messages().len(),
            1,
            "the retry must reach FCM"
        );

        delete_claim(&pool, &claim).await;
    }

    #[tokio::test]
    async fn test_a_delivered_claim_outlives_the_lease_window() {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let (pending, _token) = registered_delivery(&pool, "promote").await;
        let claim = dedup_key(&pending.idempotency_key);

        let state = sending_state(pool.clone(), MockFcmSender::new());
        let result = deliver(&state, &pending, 1_800_000_000, TEST_LEASE_SECS).await;
        assert_eq!(result.status, DeliveryStatus::Delivered);

        // Claimed for the lease window, promoted to the dedup window on send.
        // Left at the lease window, a re-offer after 600s would push twice.
        // Pinned to the configured window, not merely "longer than the claim".
        // Promoting to the lease plus one is three orders of magnitude short of
        // the dedup window and would otherwise pass.
        let dedup_ttl = state.settings.campaign_delivery.dedup_ttl_secs as i64;
        let ttl = claim_ttl(&pool, &claim).await;
        assert!(
            (ttl - dedup_ttl).abs() <= 5,
            "a delivered push must hold its claim for the {dedup_ttl}s dedup window; TTL was {ttl}"
        );

        delete_claim(&pool, &claim).await;
    }

    #[tokio::test]
    async fn test_a_send_that_outlives_its_claim_still_reports_delivered() {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let (pending, _token) = registered_delivery(&pool, "outlived").await;
        let claim = dedup_key(&pending.idempotency_key);

        let destroyer = ClaimDestroyer {
            pool: pool.clone(),
            claim: claim.clone(),
        };
        let mut state = sending_state(pool.clone(), MockFcmSender::new());
        state.fcm_client = Arc::new(FcmClient::new_with_impl(Box::new(destroyer)));

        // A push landed, so the outcome is Delivered whatever the claim did.
        let result = deliver(&state, &pending, 1_800_000_000, TEST_LEASE_SECS).await;
        assert_eq!(result.status, DeliveryStatus::Delivered);
        assert_eq!(result.reason, None);

        // Nothing was left to promote, so the key does not come back: a
        // re-offer of this row would push a second time. That is the lease
        // budget going unread, and this pins the behaviour rather than
        // endorsing it.
        assert_eq!(
            claim_ttl(&pool, &claim).await,
            -2,
            "a claim destroyed mid-send must not be resurrected by the promote"
        );
    }

    #[tokio::test]
    async fn test_a_failed_send_does_not_release_a_successors_claim() {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let (pending, _token) = registered_delivery(&pool, "usurp-release").await;
        let claim = dedup_key(&pending.idempotency_key);

        // The claim lapses mid-send and the re-offer it produces claims the key
        // for itself. This attempt then fails and releases.
        let state = state_with_sender(
            pool.clone(),
            Box::new(ClaimUsurper {
                pool: pool.clone(),
                claim: claim.clone(),
                outcome: Err(FcmError::InternalError),
            }),
        );
        let result = deliver(&state, &pending, 1_800_000_000, TEST_LEASE_SECS).await;
        assert_eq!(result.status, DeliveryStatus::RetryableFailure);

        // An unguarded DEL here deletes the successor's live claim, after which
        // a third attempt claims and pushes to someone the successor is already
        // pushing to.
        assert_eq!(
            claim_value(&pool, &claim).await.as_deref(),
            Some(SUCCESSOR_OWNER),
            "a stale release must not delete a claim this attempt no longer owns"
        );

        delete_claim(&pool, &claim).await;
    }

    #[tokio::test]
    async fn test_a_late_send_does_not_promote_a_successors_claim() {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let (pending, _token) = registered_delivery(&pool, "usurp-promote").await;
        let claim = dedup_key(&pending.idempotency_key);

        // Same handover, but this attempt's send succeeds, so it promotes.
        let state = state_with_sender(
            pool.clone(),
            Box::new(ClaimUsurper {
                pool: pool.clone(),
                claim: claim.clone(),
                outcome: Ok(()),
            }),
        );
        let result = deliver(&state, &pending, 1_800_000_000, TEST_LEASE_SECS).await;
        assert_eq!(result.status, DeliveryStatus::Delivered);

        // An unguarded EXPIRE here gives the successor's *in-flight* claim the
        // seven-day dedup window, so a push that has not landed yet is recorded
        // as delivered and the successor's own retry is suppressed.
        assert_eq!(
            claim_value(&pool, &claim).await.as_deref(),
            Some(SUCCESSOR_OWNER),
            "the successor's claim must survive untouched"
        );
        let ttl = claim_ttl(&pool, &claim).await;
        assert!(
            ttl <= TEST_LEASE_SECS as i64,
            "a stale promote must not extend a claim this attempt no longer owns; TTL was {ttl}"
        );

        delete_claim(&pool, &claim).await;
    }

    #[tokio::test]
    async fn test_promotion_never_shortens_the_in_flight_claim() {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let (pending, _token) = registered_delivery(&pool, "shortdedup").await;
        let claim = dedup_key(&pending.idempotency_key);

        // An operator setting dedup_ttl_secs below the returned lease must not end
        // up with a delivered push held for less time than an in-flight one.
        let mut state = sending_state(pool.clone(), MockFcmSender::new());
        state.settings.campaign_delivery.dedup_ttl_secs = 60;

        let result = deliver(&state, &pending, 1_800_000_000, TEST_LEASE_SECS).await;
        assert_eq!(result.status, DeliveryStatus::Delivered);

        // Same few seconds of slack the sibling assertion allows for the round
        // trip: Redis rounds TTL to the nearest second, so a bare `>=` tolerates
        // about half a second between the promote and this read.
        let ttl = claim_ttl(&pool, &claim).await;
        assert!(
            ttl >= TEST_LEASE_SECS as i64 - 5,
            "a delivered claim must never be shorter than the in-flight window; TTL was {ttl}"
        );

        delete_claim(&pool, &claim).await;
    }

    #[tokio::test]
    async fn test_an_in_flight_claim_only_outlives_the_lease() {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let (pending, _token) = registered_delivery(&pool, "inflight").await;
        let claim = dedup_key(&pending.idempotency_key);

        let ttl_at_send = Arc::new(std::sync::Mutex::new(None));
        let probe = ClaimProbe {
            pool: pool.clone(),
            claim: claim.clone(),
            ttl_at_send: ttl_at_send.clone(),
        };
        let state = state_with_sender(pool.clone(), Box::new(probe));
        let dedup_ttl = state.settings.campaign_delivery.dedup_ttl_secs as i64;

        deliver(&state, &pending, 1_800_000_000, TEST_LEASE_SECS).await;

        // Claimed for the lease window, not the dedup window. A process killed
        // between claim and report — the deploy-time norm here — has to expire
        // and let the re-offer through, not suppress it for seven days.
        let observed = ttl_at_send.lock().unwrap().expect("the probe must be hit");
        // Both bounds matter. Upper: not the dedup window, or a killed
        // process suppresses the re-offer for seven days. Lower: the claim has
        // to outlive divine-engagement's 300s lease, or it expires mid-send and
        // every delivery becomes double-pushable.
        assert!(
            observed <= TEST_LEASE_SECS as i64 && observed < dedup_ttl,
            "an in-flight claim must be held for the lease window, not the dedup window; TTL was {observed}"
        );
        assert!(
            observed >= TEST_LEASE_SECS as i64 - 1,
            "an in-flight claim must use the returned {TEST_LEASE_SECS}s lease; TTL was {observed}"
        );

        delete_claim(&pool, &claim).await;
    }

    #[tokio::test]
    async fn test_a_delivered_key_offered_again_is_suppressed() {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let (pending, _token) = registered_delivery(&pool, "dedup").await;
        let claim = dedup_key(&pending.idempotency_key);

        let first = deliver(
            &sending_state(pool.clone(), MockFcmSender::new()),
            &pending,
            1_800_000_000,
            TEST_LEASE_SECS,
        )
        .await;
        assert_eq!(first.status, DeliveryStatus::Delivered);

        // The point of claiming at all: a lease re-offered after a successful
        // push must not become a second one.
        let repeat = MockFcmSender::new();
        let second = deliver(
            &sending_state(pool.clone(), repeat.clone()),
            &pending,
            1_800_000_000,
            TEST_LEASE_SECS,
        )
        .await;
        assert_eq!(second.status, DeliveryStatus::Suppressed);
        assert_eq!(second.reason.as_deref(), Some("already_delivered"));
        assert!(
            repeat.get_sent_messages().is_empty(),
            "a re-offered delivered key must not reach FCM again"
        );

        delete_claim(&pool, &claim).await;
    }

    #[test]
    fn test_a_pruned_campaign_token_is_counted_once_and_only_when_removed() {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();

        metrics::with_local_recorder(&recorder, || {
            record_invalid_token_pruned(true);
            record_invalid_token_pruned(false);
        });

        handle.run_upkeep();
        let rendered = handle.render();
        // The same series the social path writes. A campaign prune that landed
        // on its own label, or on none, would leave the sweep's own accounting
        // reading low with nothing to say so.
        assert!(
            rendered.contains(r#"push_tokens_pruned_total{reason="invalid"} 1"#),
            "{rendered}"
        );
    }

    /// The `stale_tokens` score for a token, or `None` when it is not tracked.
    async fn stale_score(pool: &redis_store::RedisPool, token: &str) -> Option<f64> {
        let mut conn = pool.get().await.unwrap();
        redis::cmd("ZSCORE")
            .arg("stale_tokens")
            .arg(token)
            .query_async(&mut *conn)
            .await
            .unwrap()
    }

    /// Backdates a token's staleness score so a refresh has something to move.
    ///
    /// `XX` without `GT`, so this can move the score down where
    /// `refresh_token_activity` deliberately cannot.
    async fn backdate_stale_score(pool: &redis_store::RedisPool, token: &str, score: i64) {
        let mut conn = pool.get().await.unwrap();
        let _: i64 = redis::cmd("ZADD")
            .arg("stale_tokens")
            .arg("XX")
            .arg("CH")
            .arg(score)
            .arg(token)
            .query_async(&mut *conn)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn test_a_delivered_campaign_push_keeps_the_device_off_the_sweep() {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let (pending, token) = registered_delivery(&pool, "activity").await;
        let claim = dedup_key(&pending.idempotency_key);

        // Registration wrote today's score. Age it past any plausible sweep
        // window so that a refresh is the only thing that can bring it back.
        backdate_stale_score(&pool, &token, 1_000).await;
        assert_eq!(stale_score(&pool, &token).await, Some(1_000.0));

        let result = deliver(
            &sending_state(pool.clone(), MockFcmSender::new()),
            &pending,
            1_800_000_000,
            TEST_LEASE_SECS,
        )
        .await;
        assert_eq!(result.status, DeliveryStatus::Delivered);

        // Without the refresh the score stays where it was backdated to, and
        // cleanup_stale_tokens deregisters a device that just took a push.
        let score = stale_score(&pool, &token)
            .await
            .expect("a delivered token must stay tracked");
        assert!(
            score > 1_000.0,
            "a delivered campaign push must move its token off the staleness \
             sweep; score was still {score}"
        );

        delete_claim(&pool, &claim).await;
    }

    /// Consent precedes every lookup, so a user who never opted in is
    /// suppressed without a token read or an FCM send, and only an explicit
    /// `campaignsEnabled` write flips it.
    #[tokio::test]
    async fn test_campaign_delivery_requires_an_explicit_consent_opt_in() {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let (pending, token) = registered_delivery(&pool, "consent").await;
        let recipient = PublicKey::from_str(&pending.recipient_pubkey).unwrap();
        redis_store::add_or_update_token_with_timezone(&pool, &recipient, &token, Some(0))
            .await
            .unwrap();

        let noon = chrono::DateTime::parse_from_rfc3339("2026-01-01T12:00:00Z")
            .unwrap()
            .timestamp();
        let mut state = sending_state(pool.clone(), MockFcmSender::new());
        state.settings.campaign_delivery.allow_unverified_consent = false;

        // No consent key at all reads as false, not as an unknown to retry.
        let without_consent = deliver(&state, &pending, noon, TEST_LEASE_SECS).await;
        assert_eq!(without_consent.status, DeliveryStatus::Suppressed);
        assert_eq!(
            without_consent.reason.as_deref(),
            Some("campaign_consent_disabled")
        );

        preferences::set_user_preferences_with_campaign_consent(
            &pool,
            &pending.recipient_pubkey,
            &preferences::UserPreferences {
                kinds: vec![7],
                ..Default::default()
            },
            true,
        )
        .await
        .unwrap();

        let working = MockFcmSender::new();
        let mut state = sending_state(pool.clone(), working.clone());
        state.settings.campaign_delivery.allow_unverified_consent = false;
        let with_consent = deliver(&state, &pending, noon, TEST_LEASE_SECS).await;
        assert_eq!(with_consent.status, DeliveryStatus::Delivered);
        assert_eq!(working.get_sent_messages().len(), 1);
    }

    /// A campaign comes from Divine, not from a person, so a mute list never
    /// stops one: the campaign opt-in above is the control for that.
    #[tokio::test]
    async fn test_campaign_delivery_ignores_the_recipients_mute_list() {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let (pending, token) = registered_delivery(&pool, "mute-list").await;
        let recipient = PublicKey::from_str(&pending.recipient_pubkey).unwrap();
        redis_store::add_or_update_token_with_timezone(&pool, &recipient, &token, Some(0))
            .await
            .unwrap();
        let mut conn = pool.get().await.unwrap();
        let _: () = redis::cmd("SADD")
            .arg(format!("mute_list:{}", pending.recipient_pubkey))
            .arg(crate::mute_list::actor_hash(&pending.recipient_pubkey))
            .query_async(&mut *conn)
            .await
            .unwrap();
        drop(conn);
        let noon = chrono::DateTime::parse_from_rfc3339("2026-01-01T12:00:00Z")
            .unwrap()
            .timestamp();
        let fcm = MockFcmSender::new();
        let state = sending_state(pool.clone(), fcm.clone());

        let result = deliver(&state, &pending, noon, TEST_LEASE_SECS).await;

        assert_eq!(result.status, DeliveryStatus::Delivered);
        assert_eq!(fcm.get_sent_messages().len(), 1);
    }

    /// A deferral is not a delivery: it has to come back with the instant the
    /// retry becomes allowed, in the only format the engagement API parses,
    /// and it must free the claim so that retry can actually send.
    #[tokio::test]
    async fn test_quiet_hours_defer_carries_a_z_suffixed_retry_after() {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let (pending, token) = registered_delivery(&pool, "quiet").await;
        let recipient = PublicKey::from_str(&pending.recipient_pubkey).unwrap();
        redis_store::add_or_update_token_with_timezone(&pool, &recipient, &token, Some(600))
            .await
            .unwrap();
        preferences::set_user_preferences_with_campaign_consent(
            &pool,
            &pending.recipient_pubkey,
            &preferences::UserPreferences {
                kinds: vec![7],
                ..Default::default()
            },
            true,
        )
        .await
        .unwrap();

        // UTC+10 at 12:00Z is 22:00 local, so the next allowed instant is
        // 07:00 local = 21:00Z.
        let noon = chrono::DateTime::parse_from_rfc3339("2026-01-01T12:00:00Z")
            .unwrap()
            .timestamp();
        let mut state = sending_state(pool.clone(), MockFcmSender::new());
        state.settings.campaign_delivery.allow_unverified_consent = false;

        let result = deliver(&state, &pending, noon, TEST_LEASE_SECS).await;
        assert_eq!(result.status, DeliveryStatus::Deferred);
        assert_eq!(result.reason.as_deref(), Some("recipient_quiet_hours"));
        assert_eq!(result.retry_after.as_deref(), Some("2026-01-01T21:00:00Z"));
        assert_eq!(
            claim_ttl(&pool, &dedup_key(&pending.idempotency_key)).await,
            -2,
            "a deferral must release its claim so the scheduled retry can send"
        );
    }

    /// A registration without a timezone is still a device registration; it is
    /// only ineligible for campaigns, and it must not be reported as a missing
    /// device to the campaign tool.
    #[tokio::test]
    async fn test_a_registration_without_a_timezone_is_ineligible_for_campaigns() {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let (pending, _token) = registered_delivery(&pool, "no-tz").await;
        preferences::set_user_preferences_with_campaign_consent(
            &pool,
            &pending.recipient_pubkey,
            &preferences::UserPreferences {
                kinds: vec![7],
                ..Default::default()
            },
            true,
        )
        .await
        .unwrap();

        let noon = chrono::DateTime::parse_from_rfc3339("2026-01-01T12:00:00Z")
            .unwrap()
            .timestamp();
        let mut state = sending_state(pool.clone(), MockFcmSender::new());
        state.settings.campaign_delivery.allow_unverified_consent = false;

        let result = deliver(&state, &pending, noon, TEST_LEASE_SECS).await;
        assert_eq!(result.status, DeliveryStatus::Suppressed);
        assert_eq!(result.reason.as_deref(), Some("recipient_timezone_unknown"));
        assert_eq!(result.retry_after, None);
    }

    /// Every way `deliver` can end has to report the lease it was handed.
    ///
    /// `divine-engagement` drops a result whose lease is no longer the row's
    /// current one, so an outcome path that loses the value — or invents one —
    /// does not fail loudly. The row simply never settles: it stays in flight
    /// until the lease lapses, is offered again, and the same thing happens.
    /// A distinct lease per case is deliberate, so a hardcoded constant or a
    /// value carried over from an earlier delivery fails here.
    #[tokio::test]
    async fn test_every_outcome_echoes_the_lease_it_was_offered_under() {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let now = chrono::DateTime::parse_from_rfc3339("2026-01-01T12:00:00Z")
            .unwrap()
            .timestamp();

        // Suppressed: the campaign expired before we got to it.
        let (mut expired, _token) = registered_delivery(&pool, "lease-suppressed").await;
        expired.lease_id = "2026-01-01T11:55:01.000Z".to_string();
        expired.expires_at = Some("2026-01-01T11:00:00Z".to_string());
        let result = deliver(
            &sending_state(pool.clone(), MockFcmSender::new()),
            &expired,
            now,
            TEST_LEASE_SECS,
        )
        .await;
        assert_eq!(result.status, DeliveryStatus::Suppressed);
        assert_eq!(result.reason.as_deref(), Some("campaign_expired"));
        assert_eq!(result.lease_id, expired.lease_id);

        // Permanent failure: the row names something that is not a pubkey.
        let (mut malformed, _token) = registered_delivery(&pool, "lease-permanent").await;
        malformed.lease_id = "2026-01-01T11:55:02.000Z".to_string();
        malformed.recipient_pubkey = "not-a-pubkey".to_string();
        let result = deliver(
            &sending_state(pool.clone(), MockFcmSender::new()),
            &malformed,
            now,
            TEST_LEASE_SECS,
        )
        .await;
        assert_eq!(result.status, DeliveryStatus::PermanentFailure);
        assert_eq!(result.reason.as_deref(), Some("invalid_recipient_pubkey"));
        assert_eq!(result.lease_id, malformed.lease_id);

        // Retryable failure: the provider refused, so the row goes back to
        // pending and is offered again under a *different* lease.
        let (mut flaky, flaky_token) = registered_delivery(&pool, "lease-retryable").await;
        flaky.lease_id = "2026-01-01T11:55:03.000Z".to_string();
        let failing = MockFcmSender::new();
        failing.set_error_for_token(&flaky_token, FcmError::InternalError);
        let result = deliver(
            &sending_state(pool.clone(), failing),
            &flaky,
            now,
            TEST_LEASE_SECS,
        )
        .await;
        assert_eq!(result.status, DeliveryStatus::RetryableFailure);
        assert_eq!(result.reason.as_deref(), Some("provider_error"));
        assert_eq!(result.lease_id, flaky.lease_id);

        // Deferred: quiet hours where the recipient is, reported against the
        // lease that offered the row rather than the one the retry will use.
        let (mut quiet, quiet_token) = registered_delivery(&pool, "lease-deferred").await;
        quiet.lease_id = "2026-01-01T11:55:04.000Z".to_string();
        let quiet_recipient = PublicKey::from_str(&quiet.recipient_pubkey).unwrap();
        redis_store::add_or_update_token_with_timezone(
            &pool,
            &quiet_recipient,
            &quiet_token,
            Some(600),
        )
        .await
        .unwrap();
        preferences::set_user_preferences_with_campaign_consent(
            &pool,
            &quiet.recipient_pubkey,
            &preferences::UserPreferences {
                kinds: vec![7],
                ..Default::default()
            },
            true,
        )
        .await
        .unwrap();
        let mut state = sending_state(pool.clone(), MockFcmSender::new());
        state.settings.campaign_delivery.allow_unverified_consent = false;
        let result = deliver(&state, &quiet, now, TEST_LEASE_SECS).await;
        assert_eq!(result.status, DeliveryStatus::Deferred);
        assert_eq!(result.reason.as_deref(), Some("recipient_quiet_hours"));
        assert_eq!(result.lease_id, quiet.lease_id);

        // Delivered: the one outcome that is terminal on the first try.
        let (mut sent, _token) = registered_delivery(&pool, "lease-delivered").await;
        sent.lease_id = "2026-01-01T11:55:05.000Z".to_string();
        let working = MockFcmSender::new();
        let result = deliver(
            &sending_state(pool.clone(), working.clone()),
            &sent,
            now,
            TEST_LEASE_SECS,
        )
        .await;
        assert_eq!(result.status, DeliveryStatus::Delivered);
        assert_eq!(working.get_sent_messages().len(), 1);
        assert_eq!(result.lease_id, sent.lease_id);
    }

    /// The lease travels as far as the wire, not just as far as the struct.
    ///
    /// The outcome test above reads `DeliveryResult` fields directly, so a
    /// result could carry the right lease and still be serialised without it.
    /// This serialises the envelope `report_result` sends, from a result that
    /// came out of a real `deliver` call rather than a literal. It does not
    /// call `report_result`; the stub-endpoint tests below do that.
    #[tokio::test]
    async fn test_a_reported_result_puts_its_source_lease_on_the_wire() {
        let Some(pool) = test_redis_pool().await else {
            return;
        };
        let (mut pending, _token) = registered_delivery(&pool, "lease-wire").await;
        pending.lease_id = "2026-01-01T11:55:06.000Z".to_string();

        let result = deliver(
            &sending_state(pool.clone(), MockFcmSender::new()),
            &pending,
            chrono::DateTime::parse_from_rfc3339("2026-01-01T12:00:00Z")
                .unwrap()
                .timestamp(),
            TEST_LEASE_SECS,
        )
        .await;
        assert_eq!(result.status, DeliveryStatus::Delivered);

        let encoded = serde_json::to_string(&ResultsRequest {
            results: vec![result],
        })
        .unwrap();
        assert!(
            encoded.contains(&format!("\"leaseId\":\"{}\"", pending.lease_id)),
            "the reported body must echo the offered lease, got {encoded}"
        );
    }
    /// One request the stand-in results endpoint received.
    #[derive(Clone)]
    struct CapturedReport {
        body: serde_json::Value,
        client_id: Option<String>,
        client_secret: Option<String>,
    }

    type CapturedReports = Arc<std::sync::Mutex<Vec<CapturedReport>>>;

    #[derive(Clone)]
    struct ResultsStub {
        status: axum::http::StatusCode,
        body: String,
        captured: CapturedReports,
    }

    async fn results_handler(
        axum::extract::State(stub): axum::extract::State<ResultsStub>,
        headers: axum::http::HeaderMap,
        body: String,
    ) -> (axum::http::StatusCode, String) {
        let header = |name: &str| {
            headers
                .get(name)
                .and_then(|value| value.to_str().ok())
                .map(str::to_string)
        };
        stub.captured.lock().unwrap().push(CapturedReport {
            body: serde_json::from_str(&body).unwrap_or(serde_json::Value::Null),
            client_id: header("CF-Access-Client-Id"),
            client_secret: header("CF-Access-Client-Secret"),
        });
        (stub.status, stub.body.clone())
    }

    /// Stands in for the campaign tool's results endpoint on an ephemeral port.
    ///
    /// There is no HTTP mock crate here, and none is needed: `fcm_sender`'s
    /// tests already stub an upstream with an axum router this way, so the
    /// reporting path can be driven end to end with what the repo has.
    async fn results_stub(
        status: u16,
        body: &str,
    ) -> (
        crate::config::CampaignDeliverySettings,
        reqwest::Client,
        CapturedReports,
    ) {
        let captured: CapturedReports = Arc::new(std::sync::Mutex::new(Vec::new()));
        let app = axum::Router::new()
            .route(
                "/api/internal/deliveries/results",
                axum::routing::post(results_handler),
            )
            .with_state(ResultsStub {
                status: axum::http::StatusCode::from_u16(status).unwrap(),
                body: body.to_string(),
                captured: Arc::clone(&captured),
            });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let settings = crate::config::CampaignDeliverySettings {
            api_base_url: format!("http://{addr}"),
            access_client_id: "stub-client-id".to_string(),
            access_client_secret: "stub-client-secret".to_string(),
            ..Default::default()
        };
        (settings, reqwest::Client::new(), captured)
    }

    fn reported(status: DeliveryStatus, lease_id: &str) -> DeliveryResult {
        DeliveryResult {
            idempotency_key: "rev-1:abc".to_string(),
            lease_id: lease_id.to_string(),
            status,
            reason: Some("recipient_quiet_hours".to_string()),
            retry_after: Some("2026-01-01T19:00:00Z".to_string()),
        }
    }

    /// What actually reaches the campaign tool, from the function that sends it.
    ///
    /// The serialisation tests above build `ResultsRequest` by hand, so they
    /// would still pass if this function posted something else entirely — a
    /// bare result instead of the envelope, or one built without the lease.
    /// This drives `report_result` itself and reads what arrived, including the
    /// Access credentials, which nothing else covers.
    #[tokio::test]
    async fn test_report_result_posts_the_offered_lease_with_its_credentials() {
        let (settings, http, captured) = results_stub(200, r#"{"recorded":1}"#).await;

        report_result(
            &settings,
            &http,
            reported(DeliveryStatus::Deferred, "2026-01-01T11:55:07.000Z"),
        )
        .await;

        let requests = captured.lock().unwrap().clone();
        assert_eq!(
            requests.len(),
            1,
            "one result per report, one report per row"
        );
        let received = &requests[0];
        let result = &received.body["results"][0];
        assert_eq!(received.body["results"].as_array().map(Vec::len), Some(1));
        assert_eq!(result["idempotencyKey"], "rev-1:abc");
        assert_eq!(result["leaseId"], "2026-01-01T11:55:07.000Z");
        assert_eq!(result["status"], "deferred");
        assert_eq!(result["reason"], "recipient_quiet_hours");
        assert_eq!(result["retryAfter"], "2026-01-01T19:00:00Z");
        assert_eq!(received.client_id.as_deref(), Some("stub-client-id"));
        assert_eq!(
            received.client_secret.as_deref(),
            Some("stub-client-secret")
        );
    }

    /// Reporting has to survive every answer the endpoint can give.
    ///
    /// `report_result` returns nothing and `poll_once` counts the row as
    /// processed either way, so an answer it cannot read must still leave the
    /// batch moving. `recorded: 0` is the case this change reads for: the POST
    /// succeeded and the campaign tool discarded the result anyway. The
    /// oversized body is the bounded read: without a cap the whole thing is
    /// buffered, and the body arrives from outside this service.
    #[tokio::test]
    async fn test_a_result_is_posted_whatever_the_endpoint_answers() {
        let oversized = "x".repeat(MAX_RESULT_RESPONSE_BYTES + 1);
        let cases: Vec<(u16, String, &str)> = vec![
            (200, r#"{"recorded":1}"#.to_string(), "recorded"),
            (200, r#"{"recorded":0}"#.to_string(), "discarded upstream"),
            (200, "{\"ok\":true}".to_string(), "no recorded count"),
            (200, "not json at all".to_string(), "unreadable body"),
            (200, String::new(), "empty body"),
            (200, oversized, "body over the cap"),
            (500, "boom".to_string(), "server error"),
        ];

        for (status, body, case) in cases {
            let (settings, http, captured) = results_stub(status, &body).await;

            report_result(
                &settings,
                &http,
                reported(DeliveryStatus::Delivered, "2026-01-01T11:55:08.000Z"),
            )
            .await;

            let requests = captured.lock().unwrap().clone();
            assert_eq!(requests.len(), 1, "{case}: the result must still be posted");
            assert_eq!(
                requests[0].body["results"][0]["leaseId"], "2026-01-01T11:55:08.000Z",
                "{case}: the lease must reach the endpoint"
            );
        }
    }
}
