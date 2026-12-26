# Notification delivery policy

Each person chooses how their pushes are delivered, in the app's notification
settings, carried as `deliveryMode` in kind 3083:

- **Instant**, the default for every account that has not chosen otherwise
  (including every account whose preferences predate the choice): a push as
  soon as its event happens. It skips the absence allowance, the six-hour gap,
  quiet hours, the timezone requirement and like/repost coalescing, and an
  episode of a series the person belled is pushed even inside the per-creator
  new-post window. It keeps foreground suppression, the hourly and daily caps,
  the one-hour event-age cutoff, preferences, visit fencing and deduplication.
- **Summarized**: applies the visit-based interruption policy below.

Campaigns always follow the Summarized rules, whatever the recipient chose.

Nonurgent social pushes, like/repost digests, and campaigns share one
per-account interruption policy, reserved atomically in Redis across replicas
and device tokens. For a recipient in Instant mode only the shared hourly and
daily bounds and foreground suppression apply to their social pushes:

- At most two nonurgent pushes between visits (`absence_cap`) after an account
  reports authenticated activity through `POST /internal/v1/activity`. A visit
  resets that count. Until the first activity report, use a rolling allowance
  of two nonurgent pushes per 24 hours, so older and external-signer clients keep
  receiving pushes. The fallback also resumes if the 90-day activity state
  expires; a retained work generation alone does not indicate a visit report.
- At least six hours between nonurgent pushes (`min_interval_secs`). A visit
  does not reset this gap.
- Direct messages bypass both the absence/rolling two-push allowance and the
  six-hour gap. They neither spend nonurgent allowance nor advance its cooldown.
- No push while any of the account's devices is in the foreground. Presence
  lapses `presence_ttl_secs` (150 seconds by default) after a session's last
  foreground report. This lets pushes resume up to 30 seconds sooner when iOS
  suspends the app before its background report reaches the service. Deployed
  mobile clients heartbeat every 90 seconds and retry after 5, 15, 30, then 60
  seconds. Silent Keycast signing can take up to 15 seconds before each POST,
  which has its own 15-second timeout. A timed-out POST, first retry delay, and
  two 15-second signatures leave 10 seconds for the retry POST to arrive. Three
  immediate failures use 50 seconds of backoff, leaving 10 seconds for the
  next attempt to sign and send. A slower retry can arrive after the lease
  expires, when an eligible push can reach an app that is still in the foreground.
- Social pushes, digests and campaigns share rolling bounds of five per hour
  and twenty per day. Moderation notices and report outcomes have their own
  five-per-hour, twenty-per-day bounds, counted separately: in Instant mode
  social pushes can reach their caps within an hour, and a moderation notice
  refused by a full shared cap would never be sent. DM preferences, replay
  deduplication, visit fencing, and final provider preflight apply in both
  modes. Summarized also checks device timezone and quiet hours.
- Contact direct messages (`direct_message`, authorized by the recipient's push
  ticket) are the exception: they have their own bound of 60 per rolling hour
  and one decision per recipient and ticket every 30 seconds, and neither spend
  nor are limited by the five/twenty bounds. Presence and visit fencing apply
  in both modes. Summarized also checks device timezone and quiet hours. See
  the developer guide's contact-messages section.

Retries reuse their identity and keep their allowance and visit generation;
failed or ambiguous provider attempts conservatively keep their slot. Work
captured before a visit is dropped rather than sent after it. A comment,
mention, new-post, or direct-message push refused by this policy is dropped,
not queued. In Summarized mode, likes and reposts buffer from the first interaction into one
`activityDigest` push per account, visit, and two-hour bucket; a digest refused
only by the six-hour gap is requeued for the remaining gap, and one refused for
any other reason is dropped. Counts describe the selected two-hour bucket;
buckets waiting on cooldown are not merged, and later buckets can be suppressed
when the allowance is exhausted.

`service.delivery` accepts `quiet_start_hour` (21), `quiet_end_hour` (7),
`hourly_cap` (5), `daily_cap` (20), `max_event_age_secs` (3600),
`min_interval_secs` (21600), `absence_cap` (2), and `presence_ttl_secs` (150,
overridable via `NOSTR_PUSH__SERVICE__DELIVERY__PRESENCE_TTL_SECS`). Startup
rejects settings that weaken the visit policy: quiet hours must wrap midnight
and cover 21:00–06:59, the gap must be at least six hours, the absence cap must
be 1 or 2, and `presence_ttl_secs` must be between 1 and 180 seconds. Values
below 105 seconds log a startup warning. Values below the default leave less
time for a failed heartbeat to recover.

Quiet hours use each device's local time. For a recipient in Summarized mode,
social notifications and summaries suppressed at night are not queued for
morning; a recipient in Instant mode gets them at once on every device. These gates only discard pushes;
they do not create inbox entries. The client inbox depends on separate backend
notification rows, and not every category (notably bell new-post fan-out) has a
guaranteed durable row. A suppressed or expired push can therefore be the only
notification of that activity. The same one-hour age cutoff applies to later
pages and resumed jobs in a large new-post fan-out.
Campaigns retain consent checks and their existing deferred-delivery contract,
then share the same frequency budget. The explicit staff-only campaign bridge
continues to bypass consent/timezone checks, but not the frequency budget.
Campaign quiet hours use the shared 21:00–07:00 default. Any refusal by the
shared policy is terminal suppression (`recipient_frequency_capped`, or
`recipient_returned` when the final pre-send check finds an active device, a
visit, or a newer push), not a quiet-hours deferral; a campaign is not retried just to wait out
the gap or the cap.

Encrypted kind 3079 registration accepts optional `timezone` (IANA name) and
`timezoneOffsetMinutes`. Named zones take precedence at send time and handle DST
without re-registration. Offsets remain supported for existing apps. Invalid
names fall back to an offset; absent/invalid optional timezone data does not
reject a token registration. Tokens without usable timezone data receive no
campaign pushes, except through the staff-only campaign bridge described above,
and, for a recipient in Summarized mode, no social or direct-message pushes.
The mobile app refreshes registration on resume after the zone or offset changes.
Travel while an app stays closed cannot be detected by the server.

Social events older than one hour are not newly pushed. Already buffered digests
retain their configured lifetime and can still flush after a switch to Instant.
All sends request immediate provider
delivery (`android.ttl=0s`, `apns-expiration=0`) rather than storing alerts for an
offline device and replaying them later. This intentionally trades offline push
catch-up for timely alerts; it does not remove existing inbox rows. Provider transport
and OS scheduling remain best-effort.

Public content pushes request iOS background warming with `content-available`
while retaining `aps.alert`; the OS owns that banner. Mobile must retain its
`RemoteMessage.notification` duplicate-render guard. Background work warms public
thumbnails in the same disk cache used by the app. Foreground receipt warms target
metadata through the existing video repository, profiles through the profile
repository, and thumbnails. Both paths are bounded, tolerate failure, skip private
messages and campaigns, and do not delay navigation or fetch video files.

## Live Activity updates

iOS Live Activity updates for a just-published post are deliberately **not** a
delivery class. They are not notifications: they update a card on the Lock Screen
that the person started by publishing, and they use their own worker and store
(`src/live_activity/`) outside everything above. The hourly and daily caps, the
six-hour gap, the visit allowance, the app-active refusal, quiet hours, the
timezone requirement and kind 3083 preferences do not apply, and a Live Activity
send neither spends nor advances any of that budget.

They are bounded by other limits instead:

- the registered window (`windowEndsAt`, at most one hour after `postedAt`), after
  which the activity ends;
- the update cadence, `live_activity.cadence_secs` (180 s by default), per activity;
- the per-owner ceiling (`max_active_per_owner`, 5) and the service-wide ceiling
  (`max_active_total`, 5000) on active activities, past which a new one is refused;
- retries after a failed send, which wait at least 30 s and at most one cadence,
  and never later than the point where the activity must end. The exception is a
  dead-token answer for a token a re-registration has since replaced: that is
  retried at once, for the new token.

A dead-token answer from Firebase ends the activity only when it is the second
one for the same token. The phone may be about to send a 3079 with a refreshed
Firebase token, and that 3079 can arrive just after the answer, so the first
answer marks the token and retries one cadence later (never past the point where
the activity must end). If a 3079 has replaced the token by then, the next send
uses the new token, and a dead-token answer for it counts as a first answer
again. Strikes count only in a row: an update Firebase accepts for the marked
token clears the mark. A second answer in a row while the marked token is still
the stored one finishes the activity. A person's end is never delayed by this.

Each replica runs its own worker, so its Funnelcake load is per replica too. A
tick makes one bulk stats request per 100 post ids. An edited post carries up to
10 ids, so a full batch of 100 activities can take up to 10 requests, up to
`max_concurrency` of them at once. The worker waits `poll_millis` after any tick
that did not claim a full batch, so outside a backlog of full batches a replica
runs at most one tick's bulk requests per `poll_millis`. The `/views` fallback
budget, `views_lookups_per_minute`, is **per replica**: replicas × that budget,
plus every replica's bulk requests, must stay under Funnelcake's rate limits.

A Live Activity 3079 never registers or refreshes a device for notifications, and
a kind 3080 never ends an activity (ending is a 3079 with `state: "ended"`). The
feature is off by default (`live_activity.enabled`). The registration shape is in
[nip-xx-push-notifications.md](nip-xx-push-notifications.md), the Firebase message
and metrics in the [developer guide](developer-guide.md#ios-live-activity-shape).

## Rollout and validation

The mobile change adds a native timezone plugin and needs a normal native app
release. Existing clients can continue using offset-only registration; no token
migration is required. Deployments are separate from these code changes.

Before rollout, verify on physical iOS and Android devices: a single alert with
background warming, receipt-to-open thumbnail reuse, foreground/background/
terminated delivery, offline delivery, and changed timezone on resume. OS-denied
background execution must leave the normal notification tap path usable.
Monitor `push_delivery_policy_total` outcomes (`quiet_hours`,
`timezone_unknown`, `expired`, `muted`, `deleted_target`, `missing_activity_target`, `active`,
`stale_visit`, `allowance_exhausted`, `cooldown`, `frequency_capped`) and
`push_activity_total` outcomes (`visit`, `renewed_or_stale`, `session_limit`) alongside existing
FCM and coalescing counters. These metric labels contain no recipient
identifiers. The quiet-hours and timezone counters count device evaluations,
including the final send-time recheck, and `cooldown` counts each re-evaluation
of a requeued digest, rather than distinct notifications. For a social push
sent on its own rather than in a digest (not a direct message), each recipient
reached before the event's sender lookup has run has the budget checked first.
That check's `active`, `stale_visit`, `allowance_exhausted`, `cooldown` and
`frequency_capped` refusals are counted after the initial device check but
before the final quiet-hours and device recheck, so those outcomes can include
recipients who would have been held for quiet hours or had no eligible device at
send time. Once the sender lookup has run, and for coalesced likes, the order is
unchanged.

Search `info` logs for `Suppressing push notification` when presence, the
delivery budget, a stale visit, a missing activity target, or a deleted target
stops an individual push. Contact reservation refusals also use this message.
Each line carries `event_id`, `target_pubkey`, `notification_type`, `outcome`,
`stage`, and, for a cooldown, `retry_after_secs`. The final checks use
`no_eligible_tokens` when no device is still eligible and
`reservation_invalidated` when the reservation has become invalid, such as when
the app comes to the foreground. Contact devices refused at dispatch are
counted as `suppressed_count` in `FCM notification send summary`.

Earlier checks have other signals. When the initial device check rules out all
devices, including for quiet hours or an unknown timezone, look for
`No eligible FCM tokens for recipient` and the `quiet_hours` or
`timezone_unknown` counters. Disabled preferences and the per-creator new-post
window have their own log messages. The early contact gate records a counter
when contact delivery is disabled, unready, or unconfigured, or when it rejects
a ticket. Expired events and mute skips also only increment counters. A digest
refused by the delivery budget is logged at `debug`.

The additional Redis state is:

- `delivery_budget:{pubkey}`: nonurgent reserved identities, scored by their
  latest attempt and expiring after a day without a reservation. This set owns
  the nonurgent cooldown and the rolling allowance for non-reporting accounts.
- `delivery_generations:{pubkey}`: the visit generation each of those
  identities was reserved under, with the same lifetime.
- `delivery_dm_budget:{pubkey}` / `delivery_dm_generations:{pubkey}`: DM
  reservations and their visit generations, with the same day-long lifetime.
  They have their own hourly and daily caps and are not counted against the
  nonurgent ones; their timestamps do not affect the nonurgent cooldown.
- `delivery_contact_budget:{pubkey}` / `delivery_contact_generations:{pubkey}`:
  contact-message reservations and their visit generations, with the same
  day-long lifetime, counted only against the contact hourly bound.
- `delivery_contact_window:{pubkey}:{pseudonym}`: the wrap owning a ticket's
  30-second decision window, keyed by the HMAC pseudonym of recipient and
  ticket hash.
- `notification_activity:{pubkey}`: the account's visit `generation`,
  `absence_used`, and `activity_reported`. Accepted activity renews its 90-day
  expiry; duplicate or stale reports do not. Accounts without registered devices
  create no activity, session, or presence state.
- `notification_visit_sequence`: one persistent sequence with no account
  identifiers. Each real visit and a registered account's first work after
  missing or expired activity state allocates a new generation. This prevents
  longer-lived campaign work from matching a recycled generation. On first use
  it is seeded from Redis server microseconds to avoid reusing legacy per-account
  visit counts.
- `notification_active:{pubkey}`: foreground sessions scored by presence
  expiry.
- `notification_activity_session:{pubkey}:{session}`: the last applied
  `sequence`, `state`, and `visit` of one app session, kept for a week.
- `notification_activity_sessions:{pubkey}`: admission index of at most 128
  retained sessions, scored by expiry. A new session beyond this bound gets
  HTTP 429 without changing presence, generation, or allowance. Existing
  admitted sessions can still heartbeat; expired slots are reclaimed atomically.
  The week-long ordering state is not shortened to the presence horizon:
  forgetting a session after a brief offline interval could count its heartbeat
  as a new visit. Pre-existing session hashes from before the cap retain their
  TTL and expire naturally; no scan or bulk deletion is performed.
- `notification_work_generation:{pubkey}:{hash}`: the visit generation a
  notification was first attempted under, so a retry cannot adopt a later
  visit. Written only for registered accounts before fallible eligibility
  lookups, so a failed lookup cannot rebind work after a visit. Public-event
  retention covers the maximum of event age, group lifetime plus grace, and
  24 hours (25 hours with defaults), rather than a blanket seven days.
  Internal direct-message hooks retain their prior seven-day floor because
  they have no public-event age fence. Campaigns retain their supplied lifetime.
- `token_timezone_names`: device IANA names, removed with device tokens.
