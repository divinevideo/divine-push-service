# Developer Guide

## Architecture Overview

divine-push-service is a single-app Nostr push notification service. It connects to Nostr relays, watches for events that should trigger notifications, and delivers them via Firebase Cloud Messaging (FCM).

```mermaid
sequenceDiagram
    participant App as Mobile App
    participant Relay as Nostr Relay
    participant Push as Push Service
    participant Redis
    participant FCM as Firebase FCM
    participant Device

    Note over App,Device: Token Registration
    App->>App: Get FCM token
    App->>App: NIP-44 encrypt token
    App->>Relay: Publish Kind 3079 (encrypted token, p-tag to push service)
    Relay->>Push: Event received via subscription
    Push->>Push: Decrypt NIP-44 content
    Push->>Redis: Store token for pubkey

    Note over App,Device: Notification Delivery
    Relay->>Push: New event (like, comment, mention, etc.)
    Push->>Redis: Check recipient has registered token
    Push->>Redis: Check user preferences
    Push->>Redis: Claim (event, recipient) (SET NX EX)
    Push->>FCM: Send data-only message
    FCM->>Device: Push notification
```

## Event Kinds

| Kind | Direction | Purpose |
|------|-----------|---------|
| 3079 | Client → Relay → Service | Register FCM push token (NIP-44 encrypted) |
| 3080 | Client → Relay → Service | Deregister push token (NIP-44 encrypted) |
| 3083 | Client → Relay → Service | Update notification preferences (optional) |
| 62 | Client → Relay → Service | NIP-62 request to vanish: the account was deleted and the service purges every account-scoped record it holds for the signer — see [Account deletion](#account-deletion) |
| 30000 | Client → Relay → Service | NIP-51 people list; `d=notify` carries new-post ("bell") subscriptions: creators as `p` tags and series as `a` tags (a Divine extension). Public and unencrypted, and addressed to the world rather than `p`-tagged to the service |
| 10000 | Client → Relay → Service | NIP-51 mute list: the public `p` tags name people whose actions must not push the list's owner — see [Muted and blocked people](#muted-and-blocked-people) |
| 5 | Client → Relay, read by Service on demand | NIP-09 deletion request. Not subscribed to: the service asks the relay for the owner's deletion before a like, repost or comment push — see [Deleted content](#deleted-content) |

See [NIP-XX Push Notifications](nip-xx-push-notifications.md) for the full protocol specification.

## Notification Types

The service supports these notification types. Direct messages enter through an
authenticated internal hook; all other rows are watched in production config.

| Type | Event Kind | Trigger |
|------|-----------|---------|
| Like | 7 | Reaction to user's note (p-tag) |
| Comment | 1111 | NIP-22 comment on a user's video or article (notifies root author `P` and parent author `p`) |
| Mention | 30023 | Long-form content mentioning user (p-tag) |
| Mention | 34236 | Addressable video tagging user (p-tag) |
| Repost | 16 | Repost of user's note (p-tag) |
| DirectMessage | 1059 | Triggered only by the authenticated internal hook. The relay listener deliberately does not ingest gift wraps because a raw wrap does not reveal whether it is chat, a sender self-copy, a reaction, or a file message |
| NewPost | 34236 | A creator the user belled published a video, or a series the user belled got a new episode. The only type whose recipients do not come from a `p` tag on the trigger event — see [New-post subscriptions](#new-post-subscriptions-bells) |
| activityDigest | 7, 16 | One push summarizing buffered likes and reposts across posts; replaces per-event Like and Repost pushes for a recipient in Summarized delivery mode — see [Like and Repost coalescing](#like-and-repost-coalescing) |

> **Note:** Divine video comments are NIP-22 `kind:1111`, not `kind:1`. They notify both the **root author** (uppercase `P` — the video owner, so they hear about comments on their video) and the **direct parent author** (lowercase `p` — for a reply, the parent comment's author). The two coincide for a top-level comment and are deduplicated. Every such push carries the authoritative root-video coordinate (see [Routing & attribution contract](#routing--attribution-contract)), so a reply to someone else's comment still routes to the correct video instead of a guessed one. The service does not subscribe to kind-1 text notes because Divine does not surface them in the notification Inbox.

## FCM Payload Format

The FCM message carries **no top-level `notification` field**. The `data` map
below is always present and every value is a string. Direct-message payloads are
the privacy-preserving exception to the social-notification shape: they omit
`senderPubkey`, `senderName`, `timestamp`, and all `referenced*` fields because a
gift wrap reveals no real sender or inner event. Per-platform delivery then
diverges so that **one incoming push produces exactly one visible banner**:

- **Android** — data-only (top-level `notification` unset) with `android.priority` set to `high`. Android does not auto-display data messages, so the app renders the single banner itself from the `data` fields; high priority lets FCM wake an idle device promptly for this user-visible notification.
- **iOS** — the service attaches an APNS override: `aps.alert` (title/body) + `mutable-content: 1`, push-type `alert`, priority 10. The OS presents the single banner; a Notification Service Extension (if shipped) uses `mutable-content` to *enrich* that same banner, never to create a second one. `content-available` is deliberately omitted — see [Avoiding duplicate banners](#avoiding-duplicate-banners).

```json
{
  "data": {
    "type": "like",
    "eventId": "abc123...",
    "title": "New like",
    "body": "Alice liked your post",
    "senderPubkey": "def456...",
    "senderName": "Alice",
    "receiverPubkey": "789abc...",
    "receiverNpub": "npub1...",
    "eventKind": "7",
    "timestamp": "1712345678",
    "referencedEventId": "fedcba...",
    "referencedAddress": "34236:9b2f...:my-vine-id",
    "referencedKind": "34236",
    "referencedAuthorPubkey": "9b2f...",
    "referencedDTag": "my-vine-id"
  }
}
```

### Routing & attribution contract

Each field is either **authoritative** — the client may route to and attribute the notification from it directly — or **presentation-only** — safe to display, but never used to decide *which* target to open.

For a like, comment, or repost on a video the authoritative target is the addressable coordinate in `referencedAddress` (`kind:pubkey:d-tag`), taken verbatim from the triggering event's `a`/`A` tag. The owner pubkey is therefore the one the actor signed into the event, not the notification recipient.

For a kind 34236 video mention, the triggering event is itself the addressable target. Its `referencedEventId` is the video's event id, while `referencedAddress` and its component fields come from the video's own kind, author pubkey, and `d` tag.

> **Clients MUST NOT** synthesize a video coordinate by pairing `referencedDTag` (or any d-tag) with the *recipient's* pubkey. The recipient is not necessarily the video owner — e.g. a reply to another user's comment, or a mention — and doing so attributes the notification to the wrong (or a nonexistent) video. Use `referencedAuthorPubkey` / `referencedAddress` for ownership; fall back to `referencedEventId` when no coordinate is present.

When the triggering event is not addressable and carries no addressable reference (a mention in a plain note or a like on a comment), the `referenced*` video fields are omitted and the client falls back to `referencedEventId`, then to the actor's profile.

#### Authoritative (routing / attribution)

| Field | Type | Description |
|-------|------|-------------|
| `type` | string | `like`, `comment`, `mention`, `repost`, `directMessage`, `newPost`, or `activityDigest`. Match the exact camelCase strings. An `activityDigest` has no sender, `eventKind`, or referenced-target fields, its `eventId` is the first buffered trigger, and a tap should open the notification inbox |
| `eventId` | hex | The Nostr event that triggered the notification (the like/comment/mention/repost/video event itself); stable id for dedup and a routing fallback |
| `senderPubkey` | hex | (omitted for `directMessage`) Pubkey of the actor who triggered the event; routes otherwise-unresolved taps |
| `receiverPubkey` | hex | Pubkey of the notification recipient |
| `referencedEventId` | hex | (optional) Target event. For a direct kind 34236 trigger this is the video event's own id. Otherwise it is root-aware: the NIP-22 uppercase `E` root scope when present, else the lowercase `e` tag — so comments anchor to the root video, not the parent comment |
| `referencedAddress` | string | (optional) Authoritative addressable target coordinate `kind:pubkey:d-tag`. Built from a direct kind 34236 trigger's own identity, or taken from the event's `A` (NIP-22 root) or `a` tag for an indirect reference |
| `referencedKind` | string | (optional) Kind component of `referencedAddress` (e.g. `34236`) |
| `referencedAuthorPubkey` | hex | (optional) Owner-pubkey component of `referencedAddress` — the authoritative video owner |
| `referencedDTag` | string | (optional) `d`-tag component of `referencedAddress`. Combine only with `referencedAuthorPubkey` (never the recipient) to rebuild the coordinate |

#### Presentation-only (display)

| Field | Type | Description |
|-------|------|-------------|
| `title` | string | Human-readable title (e.g. "New like") |
| `body` | string | Human-readable body (e.g. "Alice liked your post") |
| `senderName` | string | (omitted for `directMessage`) Display name or truncated npub of the sender |
| `receiverNpub` | bech32 | Bech32-encoded npub of the recipient |
| `eventKind` | string | Triggering Nostr event kind as a string (e.g. "7") |
| `timestamp` | string | (omitted for `directMessage`) Unix timestamp of the triggering event as a string |

### Internal direct-message hook

DM pushes bypass the nonurgent two-push allowance and six-hour gap. They retain
preferences, presence, replay deduplication and visit fencing, and the
timezone/quiet-hour checks for a recipient in Summarized delivery mode. Moderation notices, report outcomes, and creator recaps have their
own five-per-hour/twenty-per-day guardrails, separate from the ones social pushes
share, so a busy hour of likes in Instant mode cannot block them; contact
messages (`direct_message`, below) have their own guardrail too.

Trusted senders request a generic direct-message push with
`POST /internal/v1/direct-message` and a bearer token. Two tokens are accepted:

| Token | Accepted for | Typical caller |
|---|---|---|
| `NOSTR_PUSH__SERVER__INTERNAL_API_TOKEN` | Every `messageType`, and `/internal/v1/activity` | Moderation and support tooling |
| `NOSTR_PUSH__SERVER__RELAY_NOTIFY_TOKEN` (optional) | `direct_message` only | The Divine relay's contact-DM alerts |

- A request bearing the relay token whose body parses with any other
  `messageType` gets the same `401 {"error":"Unauthorized"}` as a wrong token,
  before its fields are validated or anything is delivered. A body that does
  not parse is rejected by the JSON extractor first, as with the internal
  token.
- If the relay token is unset, nothing changes: the internal token is still
  accepted for `direct_message`, so single-token setups keep working. Giving
  the relay its own token limits what a leaked relay credential can send.
- The relay token must differ from the internal token (startup fails
  otherwise), since a shared value would authenticate with full scope. It must
  also have no surrounding whitespace: trailing whitespace never arrives in a
  header, so such a token would get `401` on every request, and leading
  whitespace is refused as the same kind of mistake.
- Both tokens are compared in constant time and never logged; `Debug` output of
  the server settings redacts them.
- The endpoint is unavailable (`503`) only when neither token is set.

```json
{
  "eventId": "<gift-wrap event id>",
  "recipientPubkey": "<recipient hex pubkey>",
  "messageType": "moderation_notice"
}
```

`messageType` accepts `moderation_notice`, `report_outcome`, `creator_recap`,
and `direct_message`. This explicit classification is the reason the hook can
trigger a message push while the raw kind-1059 relay stream cannot. The event id
supplies replay deduplication; none of the request fields add sender or content
metadata to the FCM payload.

For `creator_recap`, wait for an inbox relay to acknowledge the recipient’s
gift wrap, then pass that wrap’s ID as `eventId`. A tap opens Messages, where
the app uses the ID to find the recap after it verifies and imports the wrap.

`direct_message` requires a `ticket`, and the other types reject one. A missing,
unexpected or malformed ticket is a `400` whose body never echoes the value.

```json
{
  "eventId": "<gift-wrap event id>",
  "recipientPubkey": "<recipient hex pubkey>",
  "messageType": "direct_message",
  "ticket": "<64 lowercase hex characters>"
}
```

#### Contact messages and push tickets

A person is alerted to a DM only from a contact holding a push ticket they
issued. The recipient's app registers hashes of its issued tickets in the
encrypted kind-3083 preferences (see [User Preferences](#user-preferences)). A
`direct_message` delivers only when all of these hold:

- the rollout switch `NOSTR_PUSH__DM__CONTACT_ENABLED` is on (default `false`);
- `NOSTR_PUSH__DM__COLLAPSE_SECRET` is set, at least 32 bytes (the raw ticket
  hash is never used in its place; a shorter secret fails startup);
- durable preference replay is ready (see below);
- the explicit 1059 consent and `directMessageRouting` device gates below pass;
- the account has not reached its permanent 2400-revocation contact-alert stop;
- the ticket's hash is in the recipient's registered set and not in their
  revoked set. This is checked before any per-ticket delivery state is written
  and again in the same Redis snapshot as consent. An unregistered ticket never
  creates per-ticket state; an already full revoked set may persist the account
  stop when checked.

The ticket hash is the unpadded base64url encoding of the first 16 bytes of
SHA-256 over the 32 decoded ticket bytes (not over the hex string). The mobile
client pins the same vectors: ticket `"0"*64` hashes to
`Zmh6rfhivXdsj8GLjp-OIA`, and `"ab"*32` to `mi2y4j8VBM0FZgZVOsBJxQ`.

Any other outcome returns the hook's normal `204`, the same status as a
delivered push, so the status alone does not reveal the recipient's tickets.
Timing still can: only a registered ticket goes on to delivery, which takes
longer and can return `5xx` during a provider failure. The caller must not
pass this hook's status or latency back to the sender. The refusal is counted on
`push_delivery_policy_total` as `dm_contact_disabled` (switch off),
`dm_contact_not_ready` (preference replay incomplete), `dm_contact_unconfigured`
(secret unset) or `dm_ticket_rejected` (unknown or revoked ticket, or an account
at the 2400-revocation stop). The ticket is checked in the same Redis snapshot
as consent and device capability, both before the delivery claim and again
before the budget is reserved, and once more with the reservation just before
sending starts. The final check runs for each device after OAuth and after its turn in
the device queue. It validates ordinary consent, ticket eligibility, reservation,
visit fencing, routing capability, and current token ownership together. A
revocation applied before that check stops the push for that device, counted
as `dm_dispatch_suppressed`; the wrap keeps its claim, budget charge and
window, so it is not retried unless another device's send failed retryably. A
provider request that has
already started cannot be recalled. Every readiness close increments a dispatch
revision: a positive Redis result that spans a pause and reopening is rejected,
even when readiness is true again.

The delivery claim on event id and recipient is taken after the registration
check but before the per-ticket window and cap decision, and a coalesced or
capped wrap keeps it. The caller must therefore forward a `direct_message` only
after checking that the requester created that wrap.

Contact messages are their own delivery class:

- **Guardrail:** 60 per rolling hour per recipient
  (`NOSTR_PUSH__DM__CONTACT_HOURLY_CAP`), outside the five/twenty
  budgets. The 61st is dropped and counted as `dm_contact_capped`.
- **Decision window:** one decision per recipient and ticket every 30 seconds
  (`NOSTR_PUSH__DM__CONTACT_WINDOW_SECS`, at most 86400; a longer window
  fails startup). The first wrap owns the window; a
  different wrap on the same ticket inside it is coalesced (`dm_coalesced`).
  Separate tickets for one contact occupy separate windows.
- **Retries:** when no device received the push and at least one failed
  retryably, through an FCM 5xx or 429 or a Redis failure in the per-device
  dispatch check (counted as `dm_dispatch_check_failed`), the claim is released
  and the hook returns `5xx`. A retry of the owning wrap resumes its
  decision without charging the budget again, and counts in the hour it is
  sent: a retry of a reservation more than an hour old must still fit the
  hourly guardrail. The retry re-opens its window,
  or restarts it if it is still open, so a different wrap still cannot push
  within 30 seconds of the retry's push.
  Ambiguous sends keep the claim, as for every other push.
- **Collapse:** the push carries a transport collapse identity, mapped to
  `android.collapse_key` and `apns-collapse-id`: the unpadded base64url
  HMAC-SHA256 of the 32 recipient bytes followed by the 16 hash bytes, keyed by
  the collapse secret. The provider sees a stable pseudonym only while the
  secret is unchanged. Collapse is best-effort: FCM keeps up to four pending
  collapse keys per token, so server-side coalescing is the guarantee.
- **Payload:** identical to the moderation payload (`type: directMessage`,
  generic "New message" / "You have a new message"), with no sender, ticket or
  hash.

No ticket, hash or collapse pseudonym is written to logs, traces or metric
labels. `push_internal_dm_requests_total` carries a bounded `message_type`
label (`moderation_notice`, `report_outcome`, `creator_recap`, `direct_message`,
or `unknown` when the request was refused before its body was read).

The contract covers automated moderation notices, report outcomes, creator
recaps, and contact messages authorized by a push ticket. Manual moderator
replies and automated community warnings remain outside the classified hook
until their message classes are added to both services.

Every message type requires explicit account opt-in and a capable device.
The recipient's stored kind-3083 preference list must include kind `1059`. Each receiving
device must advertise the boolean `"directMessageRouting": true` in its
encrypted kind-3079 registration alongside `token`. The service checks both
before claiming delivery and again before reserving a notification slot.
Absent or unreadable preferences suppress delivery, including when the server
defaults contain 1059. A device that omits the capability stays silent even when
another device for the same account can receive the alert.

Deploy the service gate before releasing the mobile DM setting. A capable
mobile upgrade must register again even when its FCM token is unchanged.
Publish 1059 only after explicit opt-in. If a legacy client later publishes a
kind list without 1059, alerts stop on every device until an opted-in client
restores the preference. Signing out removes the device registration; a new
owner must register their own capability and have their own consent. Replaying
older preferences from a relay preserves the account’s latest signed choice.
Equal timestamps prefer the lower event ID.

A `204` means the request was processed, not that FCM reached a device. Missing
tokens, disabled preferences, an existing delivery claim, and terminal FCM
failures are successful no-op outcomes under the existing delivery contract.
An all-token retryable FCM failure releases the claim and returns `5xx`, but the
moderation caller is deliberately best-effort and does not retry; push failure
must never delay or fail the moderation action. The endpoint waits for delivery
before responding, and one FCM operation can take up to 45 seconds (plus Redis
work). The moderation service must therefore dispatch this request outside the
moderation action's critical path or enforce a short caller-side timeout; it
must not await the endpoint without an independent bound.

The `referenced*` coordinate fields are emitted when the triggering event is a kind 34236 addressable video, or when it references an addressable event via `a`/`A` — currently videos referenced by likes, reposts, and NIP-22 comments (kind 1111). Likes/reposts/comments on non-addressable targets and long-form mentions omit them.

### iOS APNS shape

For a like, the APNS override the service emits is:

```json
{
  "aps": {
    "alert": { "title": "New like", "body": "Alice liked your post" },
    "mutable-content": 1
  },
  "type": "like",
  "eventId": "abc123...",
  "...": "remaining data fields (title/body live in aps.alert, not duplicated here)"
}
```

Headers: `apns-push-type: alert`, `apns-priority: 10`.

A *silent/background* push — a data message with neither `title` nor `body` — instead uses `aps.content-available: 1`, push-type `background`, priority 5. The current notification types always carry `title`/`body`, so this background shape is not emitted today.

### iOS Live Activity shape

Live Activity updates are not notifications. They go to Firebase as a message with
no `notification` and no `data`, addressed to the activity rather than the app
(`live_activity_body` in `src/fcm_sender.rs`):

```json
{
  "token": "<fcm-token>",
  "apns": {
    "live_activity_token": "<activityPushToken>",
    "headers": {
      "apns-priority": "5",
      "apns-expiration": "<stale-date>"
    },
    "payload": {
      "aps": {
        "timestamp": 1800000180,
        "event": "update",
        "content-state": {
          "phase": "live",
          "views": 12,
          "likes": 3,
          "comments": null,
          "updatedAt": 1800000180,
          "showFirstRunNote": false,
          "postCoordinate": "34236:<author-pubkey-hex>:<d-tag>",
          "postEventId": "<64 hex event id>"
        },
        "stale-date": 1800000780
      }
    }
  }
}
```

- `event` is `update` (`apns-priority` `5`) or `end` (`apns-priority` `10`). An `end`
  also carries `aps.dismissal-date`. A summary or "can't find" end uses the send
  time + 1800 s; an end sent after stats stayed unreachable past the window uses a
  time just before the send, so the frozen numbers leave the Lock Screen at once.
- `stale-date` is the send time + 600 s, and an update's `apns-expiration` carries
  the same value as a string, so APNs drops a late update rather than delivering it
  stale. An `end` has no `apns-expiration`: the activity is finished once Firebase
  accepts it, so APNs must keep it until a phone that was offline reconnects.
- `content-state` keys are a contract with the app: `phase` (`posting`, `live`,
  `notFound` or `summary`), `views`, `likes`, `comments` (integer or `null` when
  unknown), `updatedAt`, `showFirstRunNote`, `postCoordinate`, and `postEventId`
  (the first of the registered `postEventIds`). `updatedAt` is Unix seconds as an
  integer, and the widget decodes it that way. Every content state echoes
  `postCoordinate`, `postEventId` and `showFirstRunNote`.
- Counts come from `POST /api/videos/stats/bulk` on `live_activity.funnelcake_base_url`
  (`views` to `views`, `reactions` to `likes`, `comments` to `comments`), taking each
  counter's maximum across an edited post's ids. When at least one of the post's ids
  is present and every present id reports `views: null`, the worker falls back to
  `GET /api/videos/{id}/views` for the first id, within the per-replica
  `views_lookups_per_minute` budget; when the budget is spent it reuses the last
  sent views. A rate-limited fallback also reuses them, and no further fallback is
  made until its `Retry-After` (60 s when absent, at most a cadence) has passed. A
  fallback that the tick's deadline cuts short or keeps from starting reuses them
  too, though one cut short still counts as `failed` in the lookup metric. Any
  other failed request or fallback skips the cycle.
- Before the settle point (`max(postedAt, first_seen_at)` + 600 s) a 0 count is sent
  as `null`; from then on a 0 is a confirmed 0. From the settle point, a post none of
  whose ids is found in two consecutive successful checks ends with phase `notFound`.
  A miss counts once the update showing it has been sent, so the two checks are at
  least a cadence apart even when a send fails and is retried sooner.
  At `windowEndsAt` the activity ends with phase `summary`. If stats stay unreachable
  until `windowEndsAt` + 600 s, it ends on the last content sent.
- The worker never prunes `user_tokens:*` or `token_to_pubkey`, even when Firebase
  reports the token unregistered; it only finishes the activity, and only on the
  second dead-token answer in a row for the same Firebase token. The first answer
  records the token's hash (`dead_fcm_hash`) and retries a cadence later (never
  past the outage grace), so a 3079 with a refreshed token that arrives just after
  the answer keeps the card updating. A delivered update for that token, or a 3079
  with another token, clears the marker, so the next dead-token answer counts as a
  first answer again.
  Logs carry full event ids and pubkeys and an 8-character `token_prefix` for FCM
  and activity tokens, never a whole token.

### Live Activity metrics

All use the shared `push_` prefix and are separate from the `fcm_send_*` metrics.

| Metric | Labels | Meaning |
|--------|--------|---------|
| `push_live_activity_registrations_total` | `outcome`: `created`, `updated`, `superseded`, `stale`, `tombstoned`, `over_owner_cap`, `over_total_cap`, `token_owned_elsewhere`, `ended`, `tombstoned_unseen`, `disabled`, `expired`, `invalid`, `out_of_window` | Handling of each Live Activity 3079 |
| `push_live_activity_sends_total` | `event` (`update`, `end`), `result` (`ok`, or the Firebase failure reason such as `token_not_registered`, `retryable_internal`) | Firebase sends |
| `push_live_activity_stats_failures_total` | `reason`: `request`, `status`, `rate_limited`, `decode` | Failed Funnelcake stats or views requests |
| `push_live_activity_skipped_total` | `reason`: `stats_failed`, `views_failed`, `store_failed`, `tick_failed`, `tick_panicked`, `panicked` | Cycles that sent nothing |
| `push_live_activity_views_lookups_total` | `result`: `ok`, `failed`, `budget_spent` | `/views` fallback lookups |
| `push_live_activity_active` | none (gauge) | Active activities, read from `ZCARD live_activity_jobs`, so identical on every replica |
| `push_live_activity_oldest_due_age_seconds` | none (gauge) | Age of the oldest overdue activity (compare `push_coalesce_oldest_due_age_seconds`). Written by the worker, so it freezes rather than rises when the worker stalls |
| `push_live_activity_last_tick_unix` | none (gauge) | Unix seconds of this replica's last finished worker pass, whatever its outcome. The stall signal: alert when it stops advancing while `live_activity.enabled` is on |

### Avoiding duplicate banners

`content-available: 1` is intentionally **absent** from alert pushes. It is iOS's background-update flag: it wakes the app's background isolate, which would build a **second, local** banner on top of the OS-presented `aps.alert` — the duplicate-banner bug ([divine-push-service#20](https://github.com/divinevideo/divine-push-service/issues/20)). An `aps.alert` push is delivered reliably to **terminated** iOS apps *without* `content-available` (that flag matters only for *silent* pushes, which iOS throttles when the app is terminated), so omitting it costs no delivery reliability.

The contract is mirrored on the client ([divine-mobile#4760](https://github.com/divinevideo/divine-mobile/pull/4760)): the app renders a local banner **only** when the message has no OS-presented notification (`message.notification == null`, i.e. the Android data-only case). When iOS surfaces the `aps.alert` as `RemoteMessage.notification`, the client suppresses its local render. Result: **one push → one banner** across foreground, background, and terminated states.

### Client Handling

- **Android**: data-only — the app creates and displays the notification via `onMessageReceived` / background handler.
- **iOS**: the OS presents the `aps.alert`; an optional Notification Service Extension enriches it via `mutable-content`. The app must **not** create a separate local notification for these.
- **Foreground**: iOS does not OS-present in the foreground, so the app is the sole renderer; Android likewise renders once.
- **Taps**: tapping the OS-presented banner routes via the platform notification-open callbacks (e.g. `onMessageOpenedApp` / `getInitialMessage`) using the `data` fields; routing does not depend on `content-available`.

## Service Discovery

The push service exposes its public key via the `/health` endpoint:

```
GET /health
```

```json
{
  "status": "ok",
  "pubkey": "abc123...",
  "tasks": { "nostr_listener": true, "event_handler": true, "new_post_fanout": true, "coalesce_flush": true }
}
```

Clients use this pubkey to:
- Set the `p` tag on Kind 3079/3080/3083 events
- Encrypt the NIP-44 content to the service's key

The same endpoint is both Kubernetes probes. It returns `503` with
`"status": "degraded"` when the Nostr listener, event handler, durable
new-post fan-out worker, or coalescing flush worker has died,
so a pod that can no longer deliver is restarted instead of staying in service.
The `pubkey` field is present either way.

## Like and Repost coalescing

Coalescing applies only to a recipient who chose Summarized delivery (kind
3083 `deliveryMode`). In Instant mode, the default, eligible likes and
reposts are sent individually within the shared hourly and daily caps.

One popular post must not buzz its author once per like. With the default
`coalesce_immediate_limit` of `0`, kinds 7 (Like) and 16 (Repost) buffer from
the first interaction into one account digest per recipient, visit generation,
and `coalesce_window_secs` bucket (two hours by default), across all posts and
both types. The flush sends one data-only `activityDigest` push ("You received
3 likes and 2 reposts.") with no actor or target; a tap opens the notification
inbox. One actor's repeated like or repost of the same target counts once, and
each category stops counting exactly at 1024 ("at least 1024 likes"). The
digest is subject to the shared visit policy in
[`notification-delivery.md`](notification-delivery.md) instead of the
per-recipient token bucket and emission window below. A like or repost without
an event reference or addressable coordinate is not pushed at all.

A positive `coalesce_immediate_limit` restores the legacy per-post behavior,
coalescing per `(recipient, type, target)` inside the same buckets:

- The first `coalesce_immediate_limit` interactions in a bucket send
  immediately, with today's copy.
- The rest collect in a bucket group and flush at the bucket deadline as one
  summary: "alice and 12 others liked your post". The count is the distinct
  actor count from a HyperLogLog; the named actor is the first buffered one,
  resolved at flush time.
- A per-recipient token bucket (capacity `recipient_throttle_capacity`,
  refilling one token per `recipient_throttle_refill_secs`) demotes a
  would-be-immediate push into the bucket instead of dropping it.
- A rolling emission window holds each recipient to `recipient_daily_cap`
  emitted like/repost notifications (immediates and summaries) per
  `recipient_daily_window_secs`. At the cap, immediate pushes buffer and
  summary flushes defer until the oldest emission ages out.
- Immediate and summary pushes for one group share an FCM collapse key derived
  from the group id: `android.collapse_key` for Android (which stays data-only)
  and the `apns-collapse-id` header for iOS. On iOS the summary replaces the
  earlier banner. On Android, FCM's collapse key only coalesces messages queued
  while the device is offline; the app renders the banners itself and does not
  key them on the collapse key yet, so a burst still shows the immediate
  banners plus the summary until the client uses it.

Comments, mentions, and new-post ("bell") notifications are deliberately not
coalesced: they have no reliably retrievable durable inbox row, so collapsing
one can lose it permanently. In legacy mode, events with neither an event
reference nor an addressable coordinate are not coalesced either, because a
summary must not mix posts in one count.

Ingest runs as one atomic Lua script that records a per-event disposition
(`i:{group}` or `b:{group}`), so a replay reproduces the original decision and
collapse id without double-counting. Bucket ids and deadlines come from the
Redis server clock. A leased outbox worker in every replica flushes claimed
groups, revalidating the allowlist, tokens, and preferences first. The full
design and its accepted losses live in
[`docs/plans/like-repost-coalescing.md`](plans/like-repost-coalescing.md).

## Deduplication

The service uses atomic Redis `SET NX EX` keys per `(event_id, recipient)` to
prevent duplicate notifications across replicas. The claim is taken only after
token, preference, coordinate, and rate-limit gates pass. A confirmed retryable
FCM failure releases that recipient's claim; any successful token retains it for
the configured processed-event TTL. This lets a replay resume recipients after
a partial failure without resending recipients that already succeeded.

Control events keep a coarse per-event claim because each mutates one
event-scoped record. Notify lists (kind 30000, `d=notify`) are idempotent through
their atomic replacement script and take no claim. Vanish requests (kind 62)
run under a different scheme, built for a purge that must survive crashes: a
short per-account in-progress lock covers the purge itself, and the
`dedup:{event_id}` claim is written only once the purge succeeds. Any purge
that did not complete — crashed, errored, or whose completion record failed to
land — therefore stays replayable, while a completed one stays suppressed: the
same event by its claim, a distinct event older than the recorded deletion,
and any repeat whose account still holds nothing in the families the gate
probes — the probe runs before every admission, so a vanish minted from a
fresh key never reaches the keyspace walks at all. A global hourly budget
(`account_purge:rate`) defers vanish events that exceed it, unclaimed, so a
flood of fresh keys cannot force unbounded keyspace walks (see
[Account deletion](#account-deletion)).

## User Preferences

Users can optionally send a Kind 3083 event to control which notification types they receive. The decrypted content is:

```json
{
  "kinds": [1, 7, 16, 1059],
  "campaignsEnabled": false,
  "deliveryMode": "instant",
  "dmTicketHashes": ["Zmh6rfhivXdsj8GLjp-OIA"],
  "dmTicketRevokedHashes": []
}
```

`deliveryMode` is `"instant"` (the default, also used when it is omitted or
unrecognized) or `"summarized"`, and is stored with `kinds`. See
[`notification-delivery.md`](notification-delivery.md) for what each mode
applies.

A service version from before `deliveryMode` stores the kinds without it. Every
version that knows the field writes it, so each start looks for stored
preferences without one. Their version stamp names the event they came from.
The service fetches those events from the relay by id and author, in batches of
100, and writes each one's mode only while the record and its stamp are
unchanged. It never creates preferences, and a newer choice wins. A batch
counts as answered only when the relay ends it with end-of-stored-events; a
refusal, a timeout or a dropped connection fails the pass. A pass that leaves
records whose event the relay did not return runs again after 30 seconds, then
after a wait that doubles, six answered passes in all, fetching only the records
still missing their mode. What is left, whether the relay lost those events or
withheld them, is logged as a warning, reads as Instant, and is looked up again
at the next start. A failed pass doesn't count toward the six: it is retried on
the same backoff, capped at an hour, until the relay answers. The keyspace is
read with `SCAN`, so Redis is not held.

When two versions run at once during a deploy, both apply the same live event.
The stored event applies again when it arrives a second time, so the newer
version fills in the mode even after the older one stored it first.

Ticket registration updates can omit ordinary preferences:

```json
{
  "dmTicketHashes": ["Zmh6rfhivXdsj8GLjp-OIA"],
  "dmTicketRevokedHashes": []
}
```

When `kinds` is omitted, the service changes only the ticket groups that are
present. Stored notification kinds, campaign consent and their version stamp
are untouched. `campaignsEnabled` and `deliveryMode` have no effect without
`kinds`. Registration maintenance must omit the ordinary preference fields. An explicit `kinds: []`
is still an ordinary opt-out, and a payload carrying `kinds` still defaults
omitted `campaignsEnabled` to false.

Deploy this service support before clients begin publishing ticket-only
updates. Older service versions ignore payloads without `kinds`.

`dmTicketHashes` lists the hashes of the push tickets the account has issued
(see [Contact messages and push tickets](#contact-messages-and-push-tickets)).
An omitted active list leaves its stored set unchanged; an explicit `[]`
clears it. A present list replaces the active registrations only when its
`created_at` is newer, with the lower event id winning a same-second tie.

`dmTicketRevokedHashes` contributes revocation evidence. Every valid hash in a
semantically valid, signed and service-targeted preference update is added to
the retained set, including evidence in older or concurrently received events. Omitting that list, sending `[]`, or sending malformed entries
never removes retained revocations. A revoked hash is removed from the active
set even when the event omits its active list. An update dated more than 300
seconds in the future, such as one from a device with a fast clock, still
contributes its revocations without advancing any version stamp. Its kind list
and active list are ignored while it is that far ahead. The readiness replay
does not fetch it until its time is within 300 seconds either, so after a loss
of Redis state its revocations are restored only from then. Active candidates are filtered
against all retained revocations before the 2000-registration cap is applied,
in the client's order. Overflow is counted as
`push_dm_ticket_hashes_dropped_total{reason="overflow"}`.

The server retains at most **2400 distinct revoked hashes**. At exactly that
limit it permanently stops **contact DM alerts for that account** and stores
`dm_ticket_limit_reached:{pubkey}`. Preference writes clear active registrations
once that stop is set. Further
ticket updates and ordinary preference changes cannot undo that stop. The
revocations and stop marker have no TTL; they must be preserved by Redis
persistence and backups. There is no automatic or preference-based recovery:
a future explicit ticket-rotation protocol is required. Classified DM notices,
ordinary message delivery and other push classes are unaffected.

Contact-alert readiness starts closed on every service process restart. While
`NOSTR_PUSH__DM__CONTACT_ENABLED` is off the replay below does not run and
readiness stays closed; turning the switch on takes a restart, which replays.
While the switch is on, a separate service-targeted kind-3083 subscription has
no age cutoff and requests zero stored events, so newly arriving old-timestamp
controls still apply. Before opening contact delivery, the service replays all
available targeted preference history dated no more than 300 seconds ahead,
including controls older than the ordinary event replay horizon. Both
history pages and live controls observed during replay require successful event
handler acknowledgments. Ordinary preference and active-list version fences
still apply; old revocations contribute independently of those fences.

Replay uses explicit matching relay EOSE messages, rather than the SDK's
potentially partial event-fetch result. Pages begin at 128 events and grow to at
most 512, never above the configured trusted relay's advertised NIP-11
`limitation.max_limit`. A byte-limited partial page shrinks the next request at the same inclusive
cursor, down to one event if needed; it cannot establish completeness. Each
stored page and pending live batch is limited to 8 MiB;
relay metadata is limited to 64 KiB. This relies on the configured relay honoring
its advertised query cap, complete EOSE, and durable retention of these
nonreplaceable controls. It also relies on the relay applying its filters
before its limit: a page shorter than the requested limit is read as the end of
history, so a relay that drops events from a page after applying the limit can
end replay early and open readiness without them. The cursor retains the inclusive timestamp boundary and
never skips an unresolved same-second bucket. A full tied bucket at the page
bound, missing EOSE, disconnect, lost notifications, or failed application keeps
contact alerts closed and retries after 30 seconds. A known disconnect or
subscription recovery closes readiness; an obsolete replay generation cannot
reopen it. These are recoverable service readiness failures, separate from the
permanent account stop at 2400 revocations.

Operators can inspect the payload-free `push_contact_replay_ready` gauge and
static replay-reason diagnostics. A history or relay outage can pause contact DM
alerts until a complete replay succeeds. After readiness opens, each live
service-targeted kind-3083 update, from any account, also pauses contact alerts
for every account until the handler has applied it. A contact alert that meets
a pause is refused, as `dm_contact_not_ready` at the hook or
`dm_dispatch_suppressed` at the final check, and is not retried unless another
device's send failed retryably. Neither kind of pause affects ordinary message
delivery, classified notices, or other push classes. Preserve relay history and
Redis persistence together; this protocol has no expiry or revocation reset.
Ordinary kind-3083 history and live ingestion remain independent of replay
readiness and relay metadata availability, including while contact delivery is
disabled. Only the two ordinary subscription IDs can mark the ordinary live
watchdog healthy; replay and unrelated queries cannot do so. Kind-3083 ordinary
copies use raw relay messages with canonical event-ID and Schnorr-signature
verification, so SDK seen-ID suppression on another subscription cannot discard
an ordinary preference update. Their first-seen Pool Event duplicates are ignored;
other event kinds retain their existing ingestion path.

Malformed preference diagnostics report only parser category and position,
without including payload values. Wrong JSON types for ordinary `kinds` or
`campaignsEnabled` reject the entire update, including its ticket fields; a valid
signature alone does not make a malformed preferences object valid.

The ordinary preference group and active list keep independent ordering stamps,
advanced only when their fields are present. The revoked-list stamp records the
newest contributing snapshot for metadata only; it never gates older revocation
evidence. The union, active filtering, cap and permanent stop are applied in one
atomic Redis operation. Existing full revoked sets also persist the stop marker
when checked for contact delivery.

Only canonical 22-character hashes contribute to the limits. Duplicates do not
consume capacity. Malformed entries are counted as `reason="invalid"` or
`reason="revoked_invalid"` without failing ordinary preference changes or valid
revocations in the same event. Input beyond the revoked-list bound is counted as
`reason="revoked_overflow"`; reaching the bound already stops all contact alerts.
A missing key, `null`, or any value other than an array leaves that ticket group
unchanged.

These values are notification preference categories, not necessarily trigger event kinds. Category `1` controls comments and mentions triggered by supported kinds such as 1111, 30023, and 34236; it does not enable kind-1 text-note pushes. If no preferences are set, the service uses `[1, 7, 16, 30023, 34236]`. Kind 3 contact lists are not notification triggers in this service.

`campaignsEnabled` is separate from the event-kind categories and defaults
false when absent. Campaign delivery also requires the device UTC offset sent
in its encrypted kind-3079 registration and defers during 21:00–06:59 local
time.

## Account deletion

Deleting a Divine account publishes a NIP-62 request to vanish (kind 62). The
event is signed by the account's own key, and that signature is the
authorization: `handle_account_deletion` purges, through `src/account_purge.rs`,
every account-scoped key the service holds for the signer:

- every registered device token and its entries in the shared per-device hashes
- every Live Activity the signer owns: each is ended through the store's finish
  script, dropping its stored FCM token, its device entry and owner-set
  membership and unscheduling it from the worker, and its activity-token
  binding is deleted
- notification preferences, the preference version stamp, campaign consent,
  and the DM push-ticket state — active registrations, monotonic revocations,
  the permanent contact stop, and both halves' ordering stamps, each half
  kept or dropped by its own stamp when a snapshot postdates the vanish
- delivery budgets and visit generations for every delivery class — the
  contact class's reservations and open per-ticket decision windows included
- visit state, presence, per-session records and work-generation markers
- bell subscriptions, including the account's membership in every
  `notify_watchers:{creator}` set and its own set as a creator
  (`notify_watchers:{deleted-pubkey}`), and its series bells with them: the
  series forward set, its membership in every series watcher set, and the
  watcher sets of series the account authored — swept member-by-member, so
  subscribers whose bell lists postdate the vanish survive and mark a
  restored series creator whose author claims are preserved
- the account's own mute list, unless it postdates the vanish; other
  people's lists that name the account are theirs and stay
- like/repost coalescing state: emission window, throttle, pending groups and
  per-event dispositions
- per-recipient delivery claims (`dedup:{event-id}:{recipient}` and the
  video-coordinate variants that name the account as recipient)
- delivery claims that name the account as the *author* of a video — the
  `dedup:{kind}:{type}:{owner}:{d-tag}:{recipient}` keys, which otherwise
  survive for the coordinate's one-year TTL and keep naming the deleted
  pubkey. Video-coordinate claims are indexed in the `author_video_claims:{owner}`
  ZSET as `"{event_created_at}:{claim_key}"` scored by `expires_at` (with
  bounded expired-entry pruning on write) so the purge removes pre-vanish
  claims (`<= vanish_created_at`) directly in bounded batches without scanning
  `dedup:*` while preserving post-vanish claims (`> vanish_created_at`) even
  when a restored author holds no push tokens or watchers; a legacy
  `SCAN dedup:*` fallback runs only for un-restored accounts that held direct
  state in Redis, never for sweep-only fresh keys. The fallback streams its
  pages — filter and delete per `SCAN` page, never a collected vector of the
  keyspace's matches — and carries two accepted residuals, both pinned by
  tests: it never runs for probe-empty accounts, so unindexed claims naming
  them survive until the coordinate TTL; and because an unindexed key carries
  no `created_at`, the walk cannot date what it finds and takes the matching
  unindexed claims wholesale — an unindexed post-vanish straggler from an
  older replica included, with one duplicate new-post push per affected video
  as the bounded re-spam surface. Content-event notification
  fanout (including durable new-post fanout pages) checks the author's
  `account_purge:vanish_at:{blake3(pubkey)}` horizon (falling back to
  `account_purge:tombstone:{blake3(pubkey)}` when absent) and drops events with
  `created_at <= vanish_at` as pre-deletion history without retroactively
  dropping post-restore content or queued fan-out pages published before a
  historical vanish backfill finishes
- orphaned per-device entries: fields in the shared hashes
  (`token_to_pubkey`, timezone, campaign targeting, release metadata, DM
  routing) and `stale_tokens` members that name the deleted account with no
  `user_tokens` membership pointing at them — from crashed registrations, a
  lost set, or state predating the purge itself. The purge walks
  `token_to_pubkey` once — it is a field-per-token hash, so the orphan fields
  cannot be named directly — collects the fields whose value is the account,
  and re-checks current set membership and ownership inside the same atomic
  script as the removal, so a restore the token walk kept is not mistaken
  for an orphan, leaving every other owner's entries untouched
- the mention-parser's cached copy of the account's public kind-0 profile
  (`profile_cache:{pubkey}`)

Deliberately kept, with the reason:

- the bare `dedup:{event-id}` processing claims (event-scoped replay
  suppression that names no account, expiring with the replay horizon — a
  vanish's own completion claim lasts the deletion fetch window instead, so
  a completed vanish cannot be re-admitted while the listener can still
  fetch it) and the `device_registration_order:*` fences (replay ordering for
  the removed tokens, expiring with the deletion fetch window — at minimum
  the replay horizon — so a vanish fetched late still finds the fence that
  says whether a device registered before or after the deletion);
- the timestamp-less recipient bookkeeping of an account the purge itself
  judged **restored** — a post-vanish device token or Live Activity
  survived, so the account re-registered from a deletion that was fetched
  late: its delivery budgets and generations, coalescing groups, and
  per-recipient claims are kept as one unit, because wiping dedup claims,
  coalescing state, or delivery budgets while live endpoints remain would
  cause replayed lookback and NIP-33 video edits to re-send pushes the
  account already received. The visit state is deliberately not part of
  that keep: the owner decided (option (a)) that
  `notification_activity:{pubkey}` — with presence, the session records
  and the work-generation markers — is deleted on every purge, restored
  account or not, so a restore is treated like a fresh account and its
  pre-deletion visit history never survives a deletion;
- the Live Activity **tombstones**: ending an activity keeps `state = ended`,
  with the owner pubkey but no tokens, until `windowEndsAt` + 30 minutes, so a
  replayed `active` registration cannot restart a card for the deleted account;
- the deletion tombstone itself, `account_purge:tombstone:{blake3(pubkey)}`:
  relay history replays forever, so the record that keeps replays and late
  pre-deletion writes from rebuilding the account's state can never expire.
  It is keyed on a preimage-resistant hash and holds only a timestamp — the
  vanish's publication instant clamped to the then-current Redis time when
  the purge starts, the finish time when it completes. The hash is
  enumeration resistance, not anonymity: anyone holding the pubkey can hash
  it and confirm the record is theirs, which is fine because the record
  reveals nothing the vanish does not — the NIP-62 request is a public
  event signed by the account's own key and already names the account. What
  the hash keeps is a never-expiring key that cannot serve as a directory
  of deleted accounts; the record's indefinite retention is a deliberate
  design point for the owner to sign off on;
- the `live_activity_token_owner` bindings of activities that ended *before*
  the purge: ending erases the id from the owner set and the token from the
  hash, so the purge's walk over the account's records cannot name their key,
  and deleting a binding at end time would free a still-secret activity token
  for another signer before its horizon. They hold only the owner's pubkey and
  expire at their activity's horizon, a few hours after the vanished account's
  last post at most.

The purge itself runs under the per-account in-progress lock taken by
`redis_store::gate_account_purge`, and the `dedup:{event-id}`
completion claim is written only after the purge succeeds — last, inside the
completion script, so a partial failure can never claim the event without the
protection the rest of the record provides. A vanish's claim lasts the
deletion fetch window plus the future skew, outliving every window that can
still fetch the event: a vanish stamped into the skew is never subsumed by
the deletion record (its stamp sits above the record forever), so the claim
is the only thing standing between a completed purge and the hourly refetch.
A crash mid-purge, a purge error,
or a failure while recording the completion all leave the event unclaimed, so
the next replay retries the idempotent purge; only a purge that finished ever
suppresses the event. Passing the gate's stale check writes the durable
deletion record (`account_purge:tombstone:{blake3(pubkey)}`) before the
budget decision whenever the family probe finds direct account state —
stamped with the vanish's publication instant clamped to the current Redis
time — so an event dated into the allowed future skew cannot leave the record
in the future and stall a live signer's restores — minus one second, so the
event's own replay after a failed purge is not subsumed by its own record;
and never lowered when a record already stands, so a start write cannot
reopen the window a previous completion closed. Completing the
purge raises the record to the Redis-time finish. The record is never cleared,
and it is what keeps every deletion guarantee honest at once: a vanish event
whose `created_at` is not newer than the record asks for a deletion that
already happened, so it is claimed and skipped — even after the account
re-registered, so an old event fetched late cannot purge the re-registered
data — while a genuinely newer vanish (a real second deletion) purges again.

The same gate keeps the purge's cost out of an attacker's hands, and bounds
the deletion record's growth by *when* it is written: an account the probe
found holding direct state gets the record before the budget check — so a
rate-denied deferral still fences that account's replayed pre-deletion
history, which a delayed or replayed registration, preference snapshot, or
bell list would otherwise rebuild while the deferral's narrow retry window
suppresses the only purge replay — while a probe-empty account gets the
record only at admission. A flood of vanish events minted from fresh keys
that is rate-denied therefore writes no durable key at all, and the sweep
budget already bounds the records admitted probe-empty purges create. That
split leaves one documented, deliberate gap: a probe-empty deferral is
unfenced, so a replayed pre-deletion write could rebuild direct state while
the event waits for budget — but the account held no direct state for such a
write to rebuild, whatever accumulates in the scan-reachable families is
swept by the eventual admitted purge (the event stays unclaimed and is
refetched hourly), and the write gates take over from admission. The purge
runs several full-keyspace scans, and the scan-swept families — delivery
claims, coalescing groups — are reachable only through those scans, so the
probe decides *which budget* a purge bills, not whether it runs: a vanish for
an account whose directly probeable families are all empty still runs the full purge, and
it bills the sweep budget instead of the real-deletion budget. Every family
with a single account-scoped key is probed — tokens, preferences, campaign consent, the
DM push-ticket sets with their permanent contact stop, the bell list with its
ordering stamp (an applied empty list writes the stamp too) and its reverse
index, the series bell set, Live Activities, the visit and activity keys, the
delivery budgets and generations of every delivery class, and
`author_video_claims:{pubkey}`. The shapes deliberately outside the probe are
the ones with no O(1) account key: the per-session activity records,
work-generation markers, and per-ticket contact decision windows are
pattern-keyed; the account's memberships in other creators' watcher sets —
and the watcher sets of series the account authored — are keyed by the far
side of the relationship; and the mention parser's `profile_cache:{pubkey}`
is written for any pubkey a mention names, so it is not evidence the account
holds push state. An account holding only those is classified probe-empty —
the sweep budget, the documented probe-empty tradeoff, and an admitted purge
whose scans still remove them — so an account that re-registered
without a device token — a Live Activity card, a preference snapshot, a bell
list, a recent visit — or an author with indexed video claims still bills the real-deletion budget, while a flood of
vanish events minted from fresh keys is capped at the sweep window and can
never consume the budget a real deletion needs or trigger full-keyspace
`SCAN dedup:*` walks for author claims. Two global fixed-window
counters (`account_purge:rate` and `account_purge:sweep_rate`, both
`service.account_purge_max_per_hour`) count only admitted purges, so a
sustained flood of denials cannot saturate either window. A rate-denied event
stays unclaimed — its record already stands when the probe found state — and
is retried by the live loop's hourly vanish refetch, by the next relay
reconnect, and by every restart. Every deferral warns and increments the
`push_account_purges_deferred_total` counter, so a deletion that stays
deferred through every retry is visible instead of silent; vanishes that age
out of the fetch window entirely are not per-event detectable — the listener
stops offering them without naming one — so the counter covers what the
handler can see. The lock expires on its own if a replica
dies mid-purge.

The deletion record also fences the *writes* a deleted account's history still
carries. The check lives inside the same atomic Redis scripts that apply the
writes — the device-control script, the preference replacement, and the Live
Activity upsert — not only in the early read-only gate the handler consults
first: a kind-3079 or kind-3083 event whose early gate passed *before* a purge
wrote the record would otherwise execute its write after `purge_account` had
already walked the tokens or preferences, and the completion claim would
suppress the only purge replay. Because the record and the write are checked
and applied inside one script, the race is closed by Redis's own
single-threaded script ordering: a write that ran before the record write is
swept by the walk that follows it, and a write that runs after is dropped by
the record it can now see. A write published after the recorded instant can
only be signed by a live signer: it applies, because it postdates the deletion
— that is the restore — and the record deliberately stays, so the account's
replayed pre-deletion history keeps being dropped and a stale distinct vanish
keeps being subsumed. (For Live Activities the atomic finalize loop in
`live_activity::store::purge_owner` additionally keeps a late-arriving card's
set membership from being deleted out from under it.)

The purge itself honors the same ordering when the deletion is *fetched
late*: a vanish that sat unfetched on a relay through an outage — or on a
fresh Redis — can arrive after the account has already re-registered, and the
gate's stale check sees no record because the vanish was never processed
before. `purge_account` therefore receives the vanish's publication instant
and compares it with the instant each stateful family last applied: a device
token whose registration fence, a preference snapshot whose version, a bell
list whose ordering stamp, or a Live Activity whose `last_at` postdates the
vanish is *newer* state, and the purge keeps it — the deletion cannot delete
a restore. The same rule covers the account's audience: a follower whose own
list was published after the vanish and names the deleted account as a
creator keeps its `notify_watchers` membership, while followers whose lists
predate the vanish are removed. The comparisons live inside the same atomic scripts as the
removals, so a write racing the purge is kept or removed as a unit. The
TTL'd recipient bookkeeping families — delivery budgets, coalescing groups,
and per-recipient delivery claims — have no per-write instant and are
removed only when zero live post-vanish tokens or Live Activities survive:
wiping them while live endpoints remain would cause reconnect lookback and
NIP-33 video edits to re-send duplicate pushes. The visit state is the
owner-decided exception: `notification_activity:{pubkey}` and its family
are deleted on every purge, restored account or not, so a restored account
starts its visit history fresh. Author-side video claims are likewise
preserved when post-vanish endpoints or watchers survive so editing an
existing `d-tag` video cannot re-spam followers. A genuinely newer vanish — a
real second deletion — still purges everything, including the restore.

Delivery state for a deleted account stops accumulating at the claim itself:
`redis_store::try_claim_recipient_event` refuses a recipient whose deletion
record stands and who holds no device tokens, inside the same atomic script
that would take the claim, because the claim and the coalescing ingest behind
it exist to suppress duplicate pushes and a recipient with no tokens can
never receive one. A like, comment, or mention arriving after the purge
therefore leaves no per-recipient claim and no coalescing group naming the
deleted pubkey. The refusal keys off the tokens rather than the record alone,
because the record never expires: a re-registered account holds tokens and
claims again normally.

The record never expires, because relay history replays forever and a
bounded record would let a replay rebuild the deleted account's bells after
expiry; it is keyed on `blake3(pubkey)` rather than the raw pubkey, the same
convention the device ordering fences use, so the one record the account
asked to have forgotten holds no identifier that anyone without the pubkey
can use. Its indefinite retention is a deliberate design point for the owner
to sign off on.

The record is also what keeps the deletion from being undone by replay:
notify lists are re-derived from relay history on every startup and refetched
live on reconnects, so the notify-list replacement consults it and drops any
list published at or before the recorded deletion instant, and skips any
creator whose recorded deletion predates the list — removing a stale
`notify_watchers:{deleted-pubkey}` membership rather than merely declining to
re-add it — so no replay can rebuild or keep that set. A belled series gets
the identical treatment through its creator: the list's `a` tags hold
canonical `30005:<creator>:<d-tag>` coordinates, the apply indexes them into
`notify_series_subs:{subscriber}` and
`notify_series_watchers:{coordinate}` beside the p-tag sets, and a series
whose creator's record stands and predates the list is skipped and stripped
reverse-index first — so a replayed pre-deletion list cannot rebuild the
series bells of a deleted creator any more than it can rebuild
`notify_watchers` for one. A list published
after the recorded instant can only be signed by a live signer, so it applies
and the account's bells work again: a same-key account that re-registers
after deleting is restored, through its own new list, without its pre-deletion
history coming back with it. The creator filter compares the list's
publication instant with the creator's recorded deletion for the same reason:
a list published *after* a creator's recorded deletion is a live lister naming
a creator it wants bells from — a restored creator included — so it applies,
and only the replayed pre-deletion lists are filtered. At
startup the notify-list replay runs *before* the vanish fetch, so on a fresh
Redis — where the record cannot pre-exist, because the wipe took it too —
the replayed lists land first and the purge removes them last. The purge's
notify leg also sweeps stray `notify_rate:{subscriber}:*` markers by
pattern, since a marker for a creator unbelled before the deletion is not
reachable through the bell list, and removes the mention-parser's cached
`profile_cache:{pubkey}` copy of the account's public profile; the cache
write compares the kind-0's publication instant with the record, so a
deleted account's replayed pre-deletion metadata is never re-cached while a
restored account's newer kind-0 is.

Fetching honors the deletion guarantee across outages: kind 62 is fetched over
its own, longer window (`service.account_deletion_window_days`, 30 days by
default) rather than the control kinds' seven days, the same fetch runs again
after every relay reconnect, and the handler exempts vanish requests from the
seven-day replay horizon — but only the ones NIP-62 addresses to this
service: a vanish is honored when a `relay` tag carries `ALL_RELAYS` or this
service's configured relay URL, and one tagged only with another relay's URL
is neither exempted from the horizon nor purged, because it deletes that
other relay's copies and not this service's push data. The live loop also
re-fetches the window on an
hourly timer while the connection is healthy, so a rate-denied vanish —
deliberately left unclaimed so the retry is cheap — cannot wait out the
window on an otherwise stable connection; the refetch runs as its own task,
because a flood of kind-62 events inside it must not stall the delivery of
live notifications. The fetch pages backward through the window with a bounded
page size (`service.account_deletion_history_limit`) and an `until` cursor,
because a relay may answer a REQ with only its newest stored events, or with
fewer than the page size while still holding older ones — one unbounded query
could silently omit every older vanish, and a short page is therefore not an
exit. NIP-01's `until` is inclusive, so a page boundary re-offers the previous
page's oldest event: a page that goes no further back than the boundary second
steps the cursor below it and warns — the one lossy case is a second holding
more events than the page size, which only a larger page reaches — and a
cursor that cannot advance at all, because the relay ignores `until`, ends the
walk instead of spinning. A complete walk also warns at its last step, so the
warning alone does not mean that anything was missed. The walk is also bounded
by a page cap, so a flood of kind-62 events cannot keep one fetch paging and
enqueueing indefinitely. A deletion published during a relay
outage longer than the one-hour live lookback is therefore recovered at the
next reconnect, and one published while the service was down is recovered at
the next restart for as long as the configured window reaches. Beyond that
window a vanish is unreachable by any fetch; such an account's tokens then
age out through the inactivity sweep and its activity state expires after
the 90-day window.

## New-post subscriptions ("bells")

Every other notification type is triggered by someone acting on the recipient's
content, so recipients are read off the trigger event's `p` tags. New-post
notifications invert that: the recipient subscribed to a creator's output, or to
one series of it, and the trigger event says nothing about who wants it.

### Source of truth

The subscription list is a public NIP-51 people list published by the client,
identified by a reserved `d` tag:

```json
{
  "kind": 30000,
  "tags": [
    ["d", "notify"],
    ["title", "Notify"],
    ["p", "<creator-pubkey-hex>"],
    ["a", "30005:<creator-pubkey-hex>:<series-d-tag>"]
  ]
}
```

`p` tags bell a creator: every video they publish. `a` tags bell a series, a
kind 30005 list owned by its creator: only videos that name it as their series
with `["a", "30005:<creator>:<d-tag>", "", "series"]`. The `a` tags are a Divine
extension; NIP-51 defines kind 30000 with `p` tags only, and other clients
ignore them. Only canonical kind 30005 coordinates (64 lowercase hex, non-empty
`d` tag) are read; other `a` tags are ignored. The protocol contract is in
[the protocol doc](nip-xx-push-notifications.md#series-subscriptions-divine-extension).

It is replaceable and unencrypted — the service has to be able to read it, so
there is no decryption step, unlike the kind 3079/3080/3083 control events. Any
kind 30000 arriving without exactly `d=notify` is ignored.

### Ingestion

`handle_notify_list_update` is routed **before** the control-event block and
deliberately outside its `p`-tag gate: these events are addressed to the world,
not to this service.

Two properties are load-bearing:

- **Notify lists are exempt from the replay horizon.** A list published three
  months ago and never touched since is still the user's current subscription
  set, so `is_notify_list` carves it out of the `is_event_too_old` check. The
  historical query is likewise unbounded by `since` and pages backward with
  `until`, using `notify_list_history_limit` as the per-page size valve.
  Because NIP-01's `until` is inclusive, a page boundary re-offers the
  previous page's oldest event; a page that goes no further back than that
  second steps the cursor below it, warns, and keeps paging rather than
  stopping, so neither a relay that answers with only its newest events nor
  a busy second can strand the older lists.
  Without historical replay, a restart against a fresh Redis silently drops
  every bell until each user republishes.
- **Notify lists are idempotent without an event claim.**
  `replace_notify_list` already rejects stale list state and reapplies
  an exact replay as repair. Content events use per-recipient delivery claims,
  while registration, deregistration, and preference events retain coarse
  per-event claims.
- **An empty `p` list is legitimate**, not malformed. It means the user unbelled
  everyone, and it must clear the forward set and remove them from every reverse
  index. The same goes for `a` tags: a list without them clears every series
  bell.
- **Series ride on the same event.** A list published before this service read
  `a` tags was already stamped as applied, so its series were never indexed. The
  startup replay re-applies the exact event when the stored stamp includes its
  ID, indexing its series without a republish. An older timestamp-only stamp
  still requires a newer revision because the service cannot confirm an exact
  replay.

`replace_notify_list` applies the diff in a single Lua script keyed on the
subscriber, because `notify_subs` and `notify_watchers` are two views of one
relation and must move together, and so are `notify_series_subs` and
`notify_series_watchers`. Both relations come from one replaceable event, so the
one script replaces both under one `notify_subs_ts` guard: a stale revision is
rejected for creators and series alike. The ordering and recovery notes below
apply to each relation in the same way. The script re-checks the stored `created_at`
internally — a relay can deliver an older replacement after a newer one, and an
advisory check in the caller would still race.

The write order inside the script is deliberate. Redis runs a script without
interleaving anything else, but it does not roll one back, so a script that dies
partway keeps what it already wrote. Removals therefore clear the reverse index
before the forward one and additions write the forward index first, which keeps
`notify_subs` a *superset* of the true relation at every intermediate step. That
matters because `notify_subs` is the only record of which `notify_watchers:*`
keys name a subscriber, and removals are computed from it: a superset is
reconciled by the next list, while a forward index that is missing entries the
reverse index still holds cannot be repaired by anything the user can publish.
Do not "simplify" the diff back into a `DEL` and rebuild.

This covers the script failing on its own. It does not cover the index being
lost some other way, and the startup replay covers that in one direction only.
A *total* loss rebuilds: `notify_subs_ts` goes with everything else, so every
replayed list passes the guard and re-applies. A lost *reverse* index rebuilds
as well, even with `notify_subs_ts` intact, because an exact-id replay is
applied rather than rejected (see the tie-break note below) and re-asserts every
`notify_watchers:*` entry the list implies.

The mirror case is the one the replay cannot repair: if `notify_subs` is lost
while the reverse index survives, the removal loop has nothing to diff against,
so watcher entries for creators the subscriber has since unbelled stay behind
and keep delivering. Republishing does not clear them — a new list only adds —
which is the same asymmetry the write ordering above exists to avoid creating.
Removing those `notify_watchers:*` entries directly is the only lever.

Ties on `created_at` resolve by NIP-01's rule, retaining the lowest event id.
The protocol requires clients to publish the complete list on every change, so
belling two creators in quick succession produces two full-list publishes that
can share a second; resolving those by arrival order would leave this service
holding a different list than the relay does, permanently. Watch the direction
when reading the script: an equal-timestamp event is applied when its id sorts
*below* the stored one, which reads backwards from "newer wins". An exact replay
is also applied as an idempotent repair path, so startup replay can reassert
`notify_watchers:*` entries if Redis lost the reverse index while the timestamp
guard survived.

Because the script runs as one blocking unit and Redis is single-threaded, the
creator list is bounded by `notify_list_max_creators`, and the series list by
`notify_list_max_series`, before it reaches Redis —
otherwise one user with an absurd number of bells stalls the instance for
everyone. Excess creators and series are dropped with a warning rather than
the whole list being rejected, so the user keeps the bells that fit instead
of losing all of
them.

Atomicity here is not theoretical: production runs more than one replica, and the
event-level claim (`try_claim_event`) only stops two replicas processing *the same*
event — it does nothing about two different list events from the same subscriber
landing concurrently. Within a single replica the handler loop is sequential, so
this is purely a cross-replica concern.

One more guard lives in the same script: the account-deletion record. A
purge writes `account_purge:tombstone:{blake3(pubkey)}` — when it starts, and
again with its completion time when it finishes — and the apply drops any
list published at or before the recorded instant — the purge removed the
subscriber's bells, and replayed history
would otherwise rebuild them on every startup — plus it filters any creator
whose recorded deletion predates the list, removing any stale
`notify_watchers:{deleted}` membership rather than merely declining to write
a new one, so no replay can rebuild or keep that set. A list published after
the recorded instant applies — that is how a same-key account that
re-registered after deleting works again — and the creator comparison uses
the same instant rule: a list published after a creator's recorded deletion
is a live lister naming a creator it wants bells from, a restored creator
included, so it applies. The record deliberately stays,
so the account's replayed pre-deletion lists keep being dropped. The startup
ordering that keeps this
true on a fresh Redis, and the reason the record must be durable, are in
[Account deletion](#account-deletion).

The script writes `notify_watchers:*` keys that are not declared in `KEYS`, so it
is **not Redis Cluster safe**. This deployment uses single-instance Redis; moving
to Cluster requires resharding into one call per creator slot or a hash-tagged
key layout.

### Delivery

On each incoming kind 34236, the handler sends the video's mention targets first,
then walks `notify_watchers:{author}` with paged `SSCAN` reads and bounded
delivery for each page. When the video is an episode — it carries a marked
series `a` tag whose coordinate belongs to the video's author — the same job
chain then walks `notify_series_watchers:{coordinate}` from cursor 0. A marked
tag naming someone else's series is ignored: anyone can put any coordinate on
their own video.

A replica built before series support reads a series page as a creator page
and never queues the series stage. While old and new replicas share the queue,
during a rolling deploy or a rollback, episodes can miss their series
subscribers; nobody is pushed twice, and creator bells are unaffected.

**One push per subscriber and video.** A subscriber who bells both the creator
and the series is reached on both walks and receives at most one push. What
stops the second walk is the per-event recipient claim,
`dedup:{event_id}:{recipient}`, which the first walk takes before it sends. The
claim stays even when that walk sends nothing, for example because the delivery
budget refused the push or FCM rejected every token outright; it is released
only by a failure that sent nothing and leaves the page to be retried. A
delivered push also writes the per-recipient video-coordinate record and opens
the rate window shared by that subscriber and creator, and a push the window
holds back writes the record. Those stop the second walk sooner when they
exist, but they are what hold across NIP-33 edits and across videos. Episode
pushes use the `newPost` type and copy, and the same kind 34236 preference.

**Mention wins on overlap.** A user who both watches the creator and is mentioned
in the video gets one push, typed `mention`, because that is the more specific
signal.

The rule also holds across edits, which takes an extra step because the
per-recipient coordinate record is scoped by notification type. A delivered
mention writes the `newPost` record as well as its own: naming the video already
tells the recipient it exists, which is the whole content of a bell. A delivered
bell writes only its own, since "X posted a vine" says nothing about being
mentioned. Without the one-directional carry, a watcher who was `p`-tagged in
the original and dropped from an edit would be told "posted a new vine" about a
video they were already pushed about.

Delivery is capped at one push per (subscriber, creator) per
`new_post_rate_limit_secs`. The exception is an episode of a series the person
belled, when they use Instant delivery: the window does not stop it, but the
hourly and daily caps still can. The window is opened only on a *delivered* push
(check-then-set-on-success, mirroring the video-coordinate dedup) so a failed FCM
send does not burn the user's hour. The cost is that two replicas handling
different videos from the same creator in the same instant can both pass the
check and double-send — rare, bounded, and preferable to silently eating an hour
of notifications on an FCM blip.

When the rate limit suppresses a new-post push, the video-coordinate record is
still written. That video has been intentionally dropped for that watcher, and a
later NIP-33 edit should not re-announce it as a fresh post.

New-post fan-out is durable and runs outside the event-handler loop. After inline
mention delivery, the handler atomically queues an initial Redis job containing
the video and cursor 0. A supervised worker leases one job, reads one `SSCAN`
page sized by `new_post_fanout_page_size`, and delivers with at most
`new_post_delivery_concurrency` concurrent recipient sends. Completing the page
atomically removes it and queues the next cursor. A crashed worker's page is
eligible again after `new_post_fanout_lease_secs`; recoverable failures use
exponential backoff from `new_post_fanout_retry_secs` up to five minutes, while
an FCM `Retry-After` remains a floor even when it is longer, bounded by the job's
remaining lifetime. A page is discarded after 12 total delivery attempts, which
includes about 30 minutes of scheduled default backoff. When delivery already
resolved a successor cursor, exhaustion queues that successor so one poison page
does not drop every later watcher page. The successor inherits the exhausted
page's delay so a provider-wide outage cannot immediately march through the
remaining chain;
`push_new_post_fanout_retries_total{reason,outcome}` exposes scheduled and
exhausted retries, plus ownerless preservation after a Redis operation error.
That preservation path keeps the known queue member rather than trusting a
possibly completed attempt swap, so it does not advance the durable attempt
counter. Jobs also expire after the processed-event TTL. Graceful
shutdown releases the active page immediately; a crash relies on lease expiry.
Successful per-recipient claims make these at-least-once page retries safe. The
page size is not a recipient cap; jobs continue until Redis returns cursor 0.
Operators tuning page size or delivery concurrency should retain a lease of at
least `ceil(page_size / concurrency) * 45 seconds`, plus headroom for Redis and
profile work. The shipped defaults use 900 seconds for the FCM ceiling and five
minutes of headroom.

The rate limit is push-only. The in-app feed shows every post from belled
creators, so a user who receives one push for a six-post burst opens the app and
sees all six. That is intended.

### Subscription retention on deregistration

Nothing removes a subscriber. `notify_subs:*`, `notify_subs_ts:*`,
`notify_watchers:*` and their series counterparts carry no TTL, `handle_deregistration` does not touch them,
and the cleanup service does not sweep them. A user who deregisters their push
token leaves their bell subscriptions in place indefinitely.

This is accepted for now, not overlooked:

- It is not a data-exposure question. The bell list is a kind 30000 `d=notify`
  event and deliberately unencrypted, so it is already public on relays; the
  reverse index holds nothing the relay does not.
- It sends nothing. A deregistered user has no tokens, so
  `send_notification_to_user` returns before any push.
- The real cost is wasted fan-out iteration: those pubkeys stay in
  `notify_watchers:{creator}` and are read, paged and gated on every video from
  a creator they will never hear from.

The obvious fix has a trap, which is why it is not a one-line addition to
`handle_deregistration`. Deleting the subscriptions on deregistration means they
do not come back when the same user re-registers, because the historical
notify-list replay that would rebuild them runs only at startup. Deregistration
cleanup therefore belongs with rebuild-on-registration, and both are tracked in
the fan-out follow-up rather than done by halves here.

Account deletion is different, but not because it is exempt from the trap —
because it resolves it on the other side. A NIP-62 vanish request removes the
subscriptions outright, and replayed lists stay harmless: the notify-list
replacement consults the deletion tombstone a completed purge records, so no
replayed list can rebuild what the purge removed, and the startup replay runs
before the vanish fetch so even a fresh Redis ends with the bells purged. The
same rule does mean a same-key account that re-registers after deleting does
not get its old bells back from history; its first *new* list applies (it
postdates the tombstone) and restores the account (see
[Account deletion](#account-deletion)).

## Muted and blocked people

Divine's apps publish a mute and a block the same way: a public `p` tag on the
account's NIP-51 mute list (kind 10000). Nothing a listed person does sends the
list's owner a push: not a comment, reply, mention, like, repost, or a new post
from a bell the owner set on them or on one of their series. `src/mute_list.rs`
holds the whole feature.

**What is not affected.** Moderation notices, report outcomes and campaigns come
from Divine rather than from a person, so no list can stop them. Contact direct
messages carry no sender identity; the apps revoke that person's push ticket
instead. Muted hashtags, words and threads, and entries encrypted in `content`,
are not read.

**Where it is checked.** Once per push in `send_notification_trigger_to_user`,
for recipients with an eligible device, before the event is claimed, counted or
charged to a budget. Queued new-post pages and retries go through the same
function, so they see a mute made while they waited. A like/repost digest is
checked again when it goes out: each counted action keeps a hash of who acted,
and the ones from people muted since are subtracted. A per-post summary
(`coalesce_immediate_limit` above 0) keeps only its first actor, so it is dropped
whole when that person has been muted since.

**Ingestion** follows notify lists: exempt from the replay horizon, no event
claim, loaded from history at startup before the live subscription opens, and
ordered by `created_at` then lowest id. The startup load differs in one way: it
stores each list directly as it arrives, in smaller pages, instead of queueing
it. A list that cannot be stored is logged by event id and skipped, so
it takes effect at the next restart or when a newer one is published. Lists are
stored for everyone, registered or not, so a person who registers a device later
is already covered. Only the newest 2000 people are kept, which is the most tags
the relay accepts on one event.

**If the list cannot be read**, the push is not sent, the same as when the
preferences cannot be read. Nothing has been claimed by then, so queued new posts
and digests are retried; the push for a comment, reply or mention being sent
directly is lost.

**Privacy.** The service does not log that a push was skipped over a mute or who
is on a list, and no metric label names either person. Skips are counted as
`push_delivery_policy_total{outcome="muted"}` and, for a digest left with nothing
to report, `push_coalesce_skipped_total` with reason `muted_people`. The lists
themselves are public events: with debug logging on, the relay client prints each
one it receives, as it does every other event.

## Deleted content

A video stays reachable after its owner deletes it with NIP-09: someone may
still have it on screen, and a relay that never received the deletion keeps
serving it. A like, repost or comment on it would then tell the owner about a
video they deleted. Before sending one, the service asks the relay whether the
owner deleted the content the interaction is about, and sends nothing if they
did. `src/deleted_target.rs` holds the whole feature.

**What the interaction is about.** For a like (kind 7) or repost (kind 16), the
last `e`, `a` and `p` tags. NIP-25 asks a reaction's target to be its last `e`
and `p`; the last `a`, and reposts, are read the same way. For a comment (kind
1111), its NIP-22 root: `E` or `A`, with `P` as the owner, so a reply anywhere
under a deleted video is covered too. When a top-level comment's root names an
address but no event id, the revision's id comes from its parent `e`, provided
its parent `a` names the same address. An address counts only when the pubkey
inside it is the owner's.

**What counts as a deletion.** A kind 5 event signed by the owner that names the
content's event id in an `e` tag or its address in an `a` tag. A deletion signed
by anyone else is ignored. The service checks each returned deletion's id and
signature itself, because the relay client skips verification for an event id
it has already verified. A deletion that names only the address covers only the
revisions published up to its `created_at`, as NIP-09 says. The apps derive a
video's `d` tag from its file, so posting the same file again after deleting it
reuses the address; that later video is live, and its likes, reposts and
comments still notify the owner. The revision compared with the deletion is the
one the interaction names, when it names one, so a late like on the deleted
revision is still skipped after a re-post; only an interaction that names no
revision is compared with the newest one at the address.

**Where it is checked.** In `send_notification_trigger_to_user`, for each
recipient that has passed the token, mute and preference gates and claimed its
delivery. A like or repost bound for a digest (Summarized mode) is checked
before it joins one. Every other push is checked after the read-only budget
pre-check allows it and before its copy is resolved, so a push the budget
refuses, for instance because the app is open, never waits on the relay;
nothing has been reserved by then. The first recipient to reach the check asks
the relay, and the event's other recipients reuse its answer, so an event
nobody can be pushed for makes no relay read. Because the claim comes first, a
replayed event, or the same event on another replica, stops at the claim
without asking the relay again. A skipped push keeps the claim, so a replay
does not ask again either; that includes a push skipped wrongly in the
re-posted video case under known gaps, which is therefore not retried. A
shutdown during the lookup releases the claim, so the replay retries. Mentions,
new posts and direct messages are not checked.

**Cost and failure.** Two queries go to the main relay together, each asking
for one result with a three-second timeout (`DELETION_LOOKUP_TIMEOUT`): `#e`
when the content's event id is known, and `#a` when the interaction names an
address. Only when the `#a` read finds the owner's deletion and the `#e` read
has not settled it does a third read ask for the revision: the one the
interaction names, by id, or the newest at the address when it names none.
Divine's relay answers one connection's requests in order, so the
reads' times add up rather than overlap; a lookup on a slow relay takes up to
three seconds, or six when that third read is needed. The queries go through
`profile_client`, never `nostr_client`: the relay client announces an event id
only the first time it sees it, so a video revision fetched on the client that
carries the live subscription would never reach the listener, and its own
new-post and mention pushes would be lost. `profile_client` also carries the
mention parser's profile reads, including those from the new-post fan-out and
digest flush workers, on the same connection to the main relay, so a slow
profile read can hold the lookup's reads past their timeout. Events are handled
one at a time, so a slow relay delays the events behind it by as long. When no
query confirms a deletion, including when they fail or time out, the push is
sent; a deletion one query found still counts if another fails. The relay
client reports a relay that fails or does not answer in time as an empty
result, logging the failure itself, so the service cannot tell an unanswered
query from one that found nothing. So a deletion found by address stands unless
the revision read shows that revision was published after it; a revision read
that comes back empty or fails shows none. The service logs
`Deletion lookup failed` at `warn` only when `profile_client` never added the
main relay; a relay it added but cannot reach comes back empty like any other.
Each recipient skipped is counted as
`push_delivery_policy_total{outcome="deleted_target"}` and logged at `info` as
`Suppressing push notification`; the event itself is also logged once at
`debug`.

**Known gaps.**

- Until the relay has stored a deletion, the lookup cannot see it. Divine's
  relay answers these reads from ClickHouse, which holds an event only once its
  write batch is flushed: every 180 s as deployed (`BATCH_INTERVAL_MS`), or
  later if a flush is retried, and the relay's short read cache or replica lag
  can add more. Likes, reposts and comments in that window still push. The
  relay serves unstored events from memory only for replaceable revisions, and
  only when it runs with `RELAY_SERVE_QUEUED_REVISIONS` (off by default); it
  records deletions there only to hide the revisions they cover, and never
  serves one.
- A video posted again at a deleted address is invisible to the revision read
  for the same window after it is posted, unless the relay serves unstored
  revisions as above. Until then the old deletion stands, and likes, reposts
  and comments on the new video send no push.
- On a relay that drops a revision once a newer one replaces it, an
  interaction naming a revision posted after an address deletion and later
  replaced (a re-post that was then edited) reads nothing by id, so the
  deletion stands and the push is skipped. Divine's relay keeps every revision
  readable by id, so this does not happen there.
- A like or repost already buffered for a digest before the deletion can still
  be counted in that digest.
- An interaction that names its target only by address (a reply with an
  address-only root, or a like or repost without an `e` tag) cannot match a
  deletion that names only the event id.
- A reply to a comment its author deleted still notifies that author while the
  video it sits under is live: a comment's target is its root, not its parent.

## Redis Keys

The canonical registration and removal rules live in the push specification's
[Token lifecycle](nip-xx-push-notifications.md#token-lifecycle) section.

| Key Pattern | Type | Description |
|-------------|------|-------------|
| `user_tokens:{pubkey}` | Set | FCM tokens registered for a pubkey |
| `token_to_pubkey` | Hash | Reverse mapping from token to owner pubkey |
| `stale_tokens` | Sorted Set | Last time each token was known good, for cleanup. Scored at registration and refreshed on every delivered push, so the sweep deletes devices that have gone quiet rather than devices that merely registered a long time ago. The refresh is `ZADD XX GT`: `XX` never re-creates a token deregistered between the send and the refresh, `GT` never lowers a score |
| `dedup:{event_id}` | String | Per-event processing claim with TTL for registration, deregistration, and preference control events. Not taken for notify lists, which are idempotent by `created_at` and would be lost for the TTL if a failed handler left a claim standing. For vanish requests the claim is written only after the purge completes, under the gate below, and lasts the deletion fetch window plus the future skew so a completed vanish — including one whose future stamp keeps it above the deletion record forever — cannot be re-admitted while the listener can still fetch it |
| `dedup:{event_id}:{recipient}` | String | Per-recipient content-delivery claim with TTL. Acquired before FCM, retained after any successful or ambiguous delivery, and released after confirmed retryable failure |
| `dedup:34236:{type}:{owner}:{d-tag}:{recipient}` | String | Per-recipient video delivery decision, retained for the configured coordinate TTL (one year by default). `{type}` is the notification type (`newPost`, `mention`), so a bell and a mention for the same video coordinate keep independent records. A delivered mention writes both records, since naming the video already tells the recipient it exists; a delivered or rate-limited bell writes its own |
| `account_purge:inprogress:{pubkey}` | String | Short-lived lock held while one replica purges a vanished account; the value is the vanish event id. Expires on its own if the replica dies mid-purge, so a replay retries. Serializes concurrent purges of one account |
| `account_purge:tombstone:{blake3(pubkey)}` | String | Durable deletion record, keyed on a preimage-resistant hash so the never-expiring key holds no raw identifier, and never cleared: written before the budget check when the family probe finds direct account state — so a rate-denied deferral of a real account's purge still fences its history — and at admission for a probe-empty account, so a flood of vanish events from fresh keys that is rate-denied writes no durable key at all; stamped with the vanish's publication instant clamped to the current Redis time, minus a second so the event's own retry after a failed purge is not subsumed, never lowered when a record already stands, and raised to the Redis-time completion when the purge finishes. The vanish gate claims and skips vanish events older than the record (a distinct stale event can never purge re-registered data, even after a restore); the family probe decides only which hourly budget the purge bills, with every family that has a single account-scoped key probed — tokens, preferences, consent, the DM push-ticket sets and their permanent contact stop, the bell list and its stamp, the reverse index, the series bell set, Live Activities, visit and activity state, delivery budgets and generations of every delivery class — while the families with no O(1) account key are deliberately not probed: per-session activity records, work-generation markers, and per-ticket contact decision windows are pattern-keyed, the account's memberships in other creators' watcher sets and the coordinate-keyed watcher sets of series the account authored are keyed by the far side of the relationship, and the mention parser's `profile_cache` is written for any mentioned pubkey so it is not evidence of push state; an account holding only those is classified probe-empty, bills the sweep budget, and relies on the admitted purge's scans. The notify-list replacement drops lists published before it and filters creators — and series coordinates naming them — whose recorded deletion predates the list, the device-control, preference, and Live Activity write scripts drop writes published before it inside the same atomic script as the write, and the recipient delivery claim refuses a recipient with no tokens; a write published after it applies because it postdates the deletion — that is the restore |
| `account_purge:rate` | String | Global fixed-window counter of purges admitted this hour for accounts with direct state, TTL one hour; the limit is `service.account_purge_max_per_hour`. Only admitted purges consume budget, so a flood of denials cannot saturate the window, and denied vanish events stay unclaimed and retry on the next fetch |
| `account_purge:sweep_rate` | String | The same window and limit for purges of accounts the family probe found empty of direct state: a probe-empty account still runs the full purge — the scan-swept families (delivery claims, coalescing groups) are reachable only through its keyspace scans — but bills this counter, so a flood of vanish events from fresh keys cannot consume the budget real deletions need |
| `fanout:enqueued:{event_id}` | String | Initial new-post fan-out enqueue marker with the processed-event TTL |
| `new_post_fanout_jobs` | Sorted Set | Durable new-post page jobs. The score is the next availability time or active lease deadline |
| `user_preferences:{pubkey}` | String | JSON notification preferences |
| `profile_cache:{pubkey}` | String | Mention-parser's cached copy of the account's public kind-0 profile (JSON), TTL from settings. Written on mention-parse cache misses unless the kind-0's publication instant is at or before the recorded deletion instant; removed by the account purge |
| `user_preference_version:{pubkey}` | String | Version of the kind-3083 snapshot whose kind list and campaign consent are stored: its `created_at` zero-padded to 20 digits, followed directly by its event id (no separator) |
| `dm_ticket_hashes:{pubkey}` | Set | Registered DM ticket hashes, replaced by a newer kind-3083 snapshot that carries `dmTicketHashes` (in the same atomic write as the preferences). Revocations from any snapshot, older ones included, also remove hashes from it, and it is deleted once the 2400-revocation stop is set |
| `dm_ticket_hashes_version:{pubkey}` | String | Version of the snapshot that last replaced `dm_ticket_hashes:{pubkey}`, in the same 20-digit `created_at` plus event id form |
| `dm_ticket_revoked_hashes:{pubkey}` | Set | Monotonic union of canonical revoked hashes from every signed snapshot, capped at 2400 with no TTL. Reaching the limit stops contact DM alerts |
| `dm_ticket_revoked_hashes_version:{pubkey}` | String | Newest observed revoked-list snapshot stamp, in the same 20-digit `created_at` plus event id form; a snapshot dated more than 300 s ahead does not advance it. Metadata only; older revocations still contribute |
| `dm_ticket_limit_reached:{pubkey}` | String | Permanent stop for account contact DM alerts at 2400 retained revocations. No TTL or preference reset; other delivery classes are unaffected. The account purge removes it with the revoked set behind it |
| `delivery_contact_budget:{pubkey}`, `delivery_contact_generations:{pubkey}` | Sorted Set, Hash | Contact-message reservations (one member per wrap) for the 60-per-hour guardrail, and the visit generation each was reserved under. Removed by the account purge with the other delivery classes' state |
| `delivery_contact_window:{pubkey}:{pseudonym}` | String | The wrap that owns a ticket's 30-second decision window. Keyed by the HMAC pseudonym, never the ticket hash. Swept by the account purge through a pattern scan |
| `notify_subs:{subscriber}` | Set | Creators this user has belled. Diffed against each incoming replacement list. |
| `notify_subs_ts:{subscriber}` | String | `created_at:event_id` of the last applied notify list. Guards against out-of-order relay delivery of a replaceable event, and carries the id so a `created_at` tie resolves by NIP-01's lowest-id rule. Exact-id replays apply idempotently for repair. A bare integer written by an earlier build is read as a timestamp with no known id, which only makes the guard more conservative. |
| `notify_watchers:{creator}` | Set | Subscribers watching this creator. The hot read path walks this set with paged `SSCAN` reads. |
| `notify_series_subs:{subscriber}` | Set | Canonical `30005:<creator>:<d-tag>` series coordinates this user has belled, from the notify list's `a` tags. Diffed against each incoming replacement list in the same script as `notify_subs`, bounded by `notify_list_max_series`, and removed with the bell list by the account purge under the same ordering-stamp restore guard. |
| `notify_series_watchers:{coordinate}` | Set | Subscribers watching one series. Walked with paged `SSCAN` reads after `notify_watchers:{author}` when a video is an episode of the series. The apply indexes it with the same deletion-record checks as the creator sets — a series whose creator's record stands and predates the list is skip-and-strip — and the account purge removes the deleted account's memberships and sweeps the watcher sets of series it authored, keeping subscribers whose bell lists postdate the vanish. |
| `notify_rate:{subscriber}:{creator}` | String | New-post rate-limit window marker, TTL `new_post_rate_limit_secs` (one hour by default). |
| `mute_list:{pubkey}` | Set | Hashes of the people this account has muted or blocked, from the public `p` tags of its current kind-10000 list. The newest 2000 are kept. No TTL; removed by the account purge |
| `mute_list_ts:{pubkey}` | String | `created_at:event_id` of the last applied mute list, ordered like `notify_subs_ts`. Kept when a list is emptied, so an older list cannot come back |
| `coalesce:g:{type}:{owner}:{target}:{bucket}` | Hash | One bucket's like/repost group: deadline, pending and immediate counts, first buffered actor/event, latest timestamp, routing reference fields, and the current flush lease token. TTL `coalesce_window_secs + coalesce_logical_expiry_grace_secs` |
| `coalesce:g:activity:{owner}:{generation}:{bucket}` | Hash | One account digest: deadline, `generation`, `likes`/`reposts` counts and their `_lower_bound` flags, up to 1024 hashed action identities per category, each with a hash of who acted, first event, latest timestamp, and the flush lease token. Its dispositions live as long as the group, because a cooldown can hold it past its bucket |
| `coalesce:hll:{type}:{owner}:{target}:{bucket}` | HyperLogLog | Distinct buffered actors for the group. Same TTL as the group |
| `coalesce:disp:{event_id}:{recipient}` | String | Per-event ingest disposition, `i:{group}` (immediate) or `b:{group}` (buffered), so a replay reproduces the original decision and collapse id. Same TTL as the group |
| `coalesce:due` | Sorted Set | Bucket groups due for flush, scored by deadline. `{target}` is `e:{event-id}` or `a:{kind:pubkey:d-tag}` |
| `coalesce:leases` | Sorted Set | Groups owned by an in-flight flush, scored by lease expiry. Reconciliation returns expired leases with pending work to `coalesce:due`, never re-adding a group with nothing pending |
| `coalesce:throttle:{owner}` | Hash | Per-recipient immediate-push token bucket (`tokens`, `ts`) |
| `coalesce:emitted:{owner}` | Sorted Set | Per-recipient rolling emission window: one member per emitted like/repost notification scored by send time, pruned to `recipient_daily_window_secs` and counted against `recipient_daily_cap` before the bucket is spent |
| `delivery_budget:{pubkey}`, `delivery_generations:{pubkey}`, `notification_activity:{pubkey}`, `notification_active:{pubkey}`, `notification_activity_session:{pubkey}:{session}`, `notification_work_generation:{pubkey}:{hash}` | Mixed | Shared interruption policy and visit state; see [notification-delivery.md](notification-delivery.md) |
| `campaign_delivery:{idempotencyKey}` | String | Campaign delivery claim. Taken for the in-flight window (`CLAIM_TTL_SECS`, 600s) while a send is running, extended to `campaign_delivery.dedup_ttl_secs` (7 days by default) once FCM accepts a push, and dropped on the outcomes that send nothing. The key being present does not by itself mean the push was delivered; a TTL beyond the in-flight window does |
| `live_activity:{blake3(owner:activityToken)}` | Hash | One iOS Live Activity, scoped by owner so one signer can never block or hijack another's activity: owner, FCM and activity tokens, post coordinate and ids, window, order stamp (`last_at` 20-digit `created_at`, `last_id`; among updates the lower id wins a same-second tie, but an `ended` wins a same-second tie against an `active`), `state`, `absent_checks`, `last_content`, `last_sent_at`, `first_seen_at`, and `dead_fcm_hash` (hash of the Firebase token after its first dead-token answer; a second answer in a row for that token finishes the activity, and a delivered update for it or a new token clears it). Expires at the first registration's `windowEndsAt` + 2100 s: updates and token rotations keep the first `postedAt`/`windowEndsAt`, so the hash and token binding can never be renewed. Ending, finishing or superseding leaves a tombstone (`state = ended`, both tokens dropped) until `windowEndsAt` + 1800 s, so a replayed `active` never restarts it. Kept apart from device registration: never touches `user_tokens:*` or `token_to_pubkey` |
| `live_activity_owner:{owner}` | Set | An owner's live activity ids, for `max_active_per_owner`. TTL extended with each member; expired or ended members are pruned when the cap is checked |
| `live_activity_device:{owner}:{blake3(fcmToken)}` | String | The device's current activity id. One active activity per owner and device; a newer one supersedes it, carrying its schedule and send state when it is the same post (an Apple token rotation) |
| `live_activity_jobs` | Sorted Set | Active activity ids scored by due time (Unix ms). A claim leases by rescoring to now + lease and drops members whose hash is gone or tombstoned. `ZCARD` is the active gauge and the `max_active_total` cap |
| `live_activity_token_owner:{blake3(activityToken)}` | String | Owner pubkey an activity token is bound to. Set by the first owner to store an activity for the token and refreshed with that activity's hash, expiring at `windowEndsAt` + 2100 s so it outlives a tombstone. Another owner's `active` for the token is refused and counted as `token_owned_elsewhere`; ends need no binding because they only ever touch the signer's own records |
