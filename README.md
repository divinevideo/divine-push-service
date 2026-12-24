# Divine Push Service

Push notification service for the [Divine](https://divine.video) mobile app. It is a Rust service that watches Nostr relays for events that should notify a user — likes, comments, reposts, mentions — and delivers them to registered devices through Firebase Cloud Messaging (FCM). Devices register encrypted push tokens over Nostr, so the app never needs an always-on relay connection to receive alerts.

The service implements a draft push-notification protocol; see [docs/nip-xx-push-notifications.md](docs/nip-xx-push-notifications.md) for the specification and [docs/developer-guide.md](docs/developer-guide.md) for the delivery internals.

## Features

- **Encrypted token registration** — push tokens are carried in NIP-44 encrypted Nostr events; plaintext registrations are rejected.
- **Notification delivery over FCM** — one incoming Nostr event produces exactly one visible banner, with per-platform payloads for Android (data-only) and iOS (APNS `aps.alert`).
- **User preferences** — users can opt in or out of notification kinds with a preferences event; sensible defaults apply otherwise.
- **Deduplication** — atomic Redis `SET NX EX` per-event locks ensure each event is delivered once, even across replicas.
- **Replay protection** — a configurable processing window (7 days by default) ignores stale events.
- **Token cleanup** — a daily background task prunes tokens with no registration or successful delivery for 90 days by default.
- **Prometheus metrics** — relay ingestion, event processing, FCM delivery outcomes, and token pruning are exposed for monitoring.
- **Optional allow-list** — `allowed_pubkeys` can restrict delivery to a specific set of recipients.

## Protocol

Devices talk to the service entirely through Nostr events addressed to the service's public key. Every such event carries a `p` tag with the service pubkey and NIP-44 encrypted content.

| Kind | Purpose |
|------|---------|
| 3079 | Register a push token (encrypted) |
| 3080 | Deregister a push token (encrypted) |
| 3083 | Update notification preferences (optional) |

Clients discover the service's public key from the `/health` endpoint (see [API](#api)) and use it both as the `p` tag and as the NIP-44 encryption target.

## Notification types

The service subscribes to trigger events on its relay and notifies the tagged recipient:

| Type | Event kind | Trigger |
|------|-----------|---------|
| Like | 7 | Reaction to a user's note (NIP-25) |
| Comment | 1111 | NIP-22 comment on a user's video or article |
| Mention | 30023, 34236 | Long-form content or video mentioning a user |
| Repost | 16 | Repost of a user's note (NIP-18) |
| New post | 34236 | A creator the user subscribed to ("belled") published a video, or a new episode came out in a series the user belled |

Preference category `1` controls comment and mention delivery for these supported trigger kinds. The service does not subscribe to kind-1 text notes because Divine does not surface them in the notification Inbox.

New-post notifications are the one type not anchored to a `p` tag on the trigger event. Recipients come from the subscriber's own NIP-51 list (kind 30000, `d=notify`): its `p` tags subscribe to a creator, and its `a` tags, a Divine extension, subscribe to a series and are read when a video names that series as the one it is an episode of. The service resolves both from Redis reverse indexes rather than from the video, and a subscriber reached through both gets one push. They are rate-limited to one push per (subscriber, creator) per hour, and fan-out is paged and delivered with bounded concurrency so one popular creator cannot force one unbounded Redis read or sequential delivery loop. The in-app feed is not throttled. See [the protocol doc](docs/nip-xx-push-notifications.md) for the list shape.

Nothing a muted or blocked person does sends a push to the person who muted them. The service reads the public `p` tags of each user's NIP-51 mute list (kind 10000), where Divine's apps publish both. Moderation notices, report outcomes and campaigns are not affected. See [the developer guide](docs/developer-guide.md#muted-and-blocked-people).

A like or repost of content its owner deleted (NIP-09) sends no push, and neither does a comment anywhere under a video or post its owner deleted. Before sending one, the service asks the relay for the owner's deletion, and sends the push anyway when the relay does not confirm one within three seconds. The relay can serve a deletion only once it has stored it, up to about three minutes after it is published as Divine runs it, so interactions in that window still push. See [the developer guide](docs/developer-guide.md#deleted-content).

Divine video comments are NIP-22 `kind:1111` and notify both the root video author and the direct parent author (deduplicated when they coincide). Follow notifications are not handled by this service, so it does not subscribe to kind 3 contact lists.

Each FCM message carries a stable `data` payload with routing and presentation fields. Routing to the correct video uses the authoritative addressable coordinate from the triggering event, never a coordinate synthesized from the recipient's pubkey. The full payload contract is documented in the [developer guide](docs/developer-guide.md#fcm-payload-format).

## Architecture

```
┌─────────────┐     ┌──────────────┐     ┌──────────────┐
│  Divine app │────▶│ Nostr relays │◀────│ Push service │
└─────────────┘     └──────────────┘     └──────┬───────┘
                                                │
                    ┌──────────────┐     ┌──────▼───────┐
                    │  Firebase    │◀────│    Redis     │
                    │     FCM      │     │ (tokens,     │
                    └──────┬───────┘     │  dedup)      │
                           │             └──────────────┘
                    ┌──────▼───────┐
                    │ Mobile device│
                    └──────────────┘
```

1. The Divine app fetches its FCM token, NIP-44 encrypts it, and publishes a kind 3079 event tagged to the service.
2. The push service receives the event over its relay subscription, decrypts the token, and stores it in Redis keyed by the user's pubkey.
3. The service watches the relay for trigger events (likes, comments, reposts, mentions) referencing registered users.
4. For each match it checks dedup and the recipient's preferences, then sends a data message to Firebase FCM.
5. Firebase delivers the notification to the device.

The service is a single async binary running four cooperating tasks: a Nostr listener, an event handler, the token-cleanup service, and an HTTP server for health checks and metrics, plus an optional campaign delivery collector (off by default; see below). Those tasks are supervised: if one ends unexpectedly, the others are cancelled and the process exits non-zero, so a pod whose delivery pipeline has died is restarted instead of staying in service. It is single-app — one Firebase project, one relay — built with `axum`, `tokio`, `nostr-sdk`, and `redis`.

## Getting started

### Prerequisites

- Rust 1.85+
- Redis 6.2+
- A Firebase project with FCM enabled, and a service-account credentials file

### Development

```bash
# Start Redis
docker run -d -p 6379:6379 redis:7-alpine

# Provide the service's Nostr key (used for NIP-44 decryption)
export NOSTR_PUSH__SERVICE__PRIVATE_KEY_HEX="<service_private_key_hex>"

# Place Firebase credentials where the development config expects them
cp <your-service-account>.json firebase-service-account-divine.json

# Run (APP_ENV defaults to "development", loading config/settings.development.yaml)
cargo run
```

### Docker

```bash
# Set SERVICE_PRIVATE_KEY in your environment or a .env file first
docker compose up -d
```

`docker compose` runs the service (with `APP_ENV=production`) alongside a Redis instance and mounts `firebase-service-account-divine.json` for FCM credentials.

### Tests

```bash
cargo test          # integration and unit tests (some require a running Redis)
cargo clippy --all-targets --all-features
cargo fmt --all -- --check
```

`tests/redis_failover_test.rs` demotes and re-promotes its Redis server with `REPLICAOF` and adds a temporary ACL user, so it runs only when `REDIS_FAILOVER_TEST_URL` points at a dedicated instance (for example `redis-server --port 6390` and `REDIS_FAILOVER_TEST_URL=redis://127.0.0.1:6390`).

## Configuration

Configuration is layered: a YAML file selected by `APP_ENV`, then environment variables that override any value.

### Config files

`APP_ENV` selects the file under `config/`:

- `APP_ENV=development` (the default) loads `config/settings.development.yaml`.
- `APP_ENV=production` loads `config/settings.yaml`.
- Any other value loads `config/settings.<APP_ENV>.yaml`.

These files set the relay (`wss://relay.divine.video`), profile relays, notification kinds, cleanup schedule, the Firebase project, the listen address (`0.0.0.0:8000`), and campaign delivery collection (off by default; see below).

### Campaign delivery collection

Optional. When enabled, the service polls the campaign tool's internal delivery API for approved campaign notifications and delivers them over the existing FCM path, reporting each outcome back.

It is off by default, and even when enabled it does not poll unless a safe HTTPS `api_base_url` and both Access credentials are set. Normal delivery requires an explicit `campaignsEnabled` kind-3083 preference and a valid device UTC offset from kind 3079, and enforces 21:00–06:59 recipient-local quiet hours. `allow_unverified_consent` is retained only as an explicit staff/internal-test bridge.

Encrypted kind-3079 registration may include `campaignTargetTypes`, an array of
`app_route`, `video_address`, `creator_profile`, `announcement`, `featured_feed`,
and `year_in_review`. This describes device support independently of marketing
consent. Missing or malformed capabilities mean Following-only support.
Registrations replace previous capabilities; token removal
and stale-token cleanup remove them. Only compatible devices receive an advanced
campaign destination; an account with no compatible devices reports
`campaign_target_unsupported` without spending its notification allowance.

Campaign destinations are `/following/new` (`app_route`), a full
`34236:<64-hex-pubkey>:<nonempty-d-tag>` coordinate (`video_address`), or a full
hex pubkey (`creator_profile`). Announcement and featured-feed destinations use
canonical lowercase hyphenated UUIDs (`announcement` and `featured_feed`); the
latter identifies a Funnelcake feed configuration. The `year_in_review`
destination accepts the string `2026` and opens the recipient's private recap.
Unsupported destinations are rejected before FCM.
The delivery API and final send idempotency are unchanged.

Release campaigns additionally carry optional nullable `releaseEligibility`:
`{"platform":"ios","channel":"app_store","version":"1.2.3"}`. Valid combinations
are `ios`/`app_store`, `android`/`google_play`, and `android`/`zapstore`. Versions
must be canonical `X.Y.Z` with decimal components from 0 through 999999, no leading
zeroes except `0`, and no prerelease or build suffix. An invalid release constraint,
including one with an unknown field, fails its own delivery as `permanent_failure`
(`invalid_release_eligibility`) rather than becoming an unrestricted campaign; the
rest of the batch is still delivered.

Devices advertise `platform`, `installChannel`, and `appVersion` only inside the
existing encrypted kind-3079 registration. All three must be valid together;
missing, incomplete, or malformed values clear previous release metadata without
rejecting registration. Deregistration and stale-token cleanup remove this data.
The push service alone stores it, alongside device registrations; campaigns do
not receive device metadata or tokens.

Signed device registrations and deregistrations apply atomically in publication
order (`created_at`) across replicas and replay. Within one author, deregistration
wins a same-second registration tie; the lowest event ID resolves ties within the
same operation. A subsequent same-author sign-in must use a later timestamp:
second-resolution events cannot distinguish a same-second sign-in from replay.
Between different authors, same-second registrations retain arrival-order behavior;
the signed events cannot establish cross-author chronology. An old account's
deregistration never removes an active token owned by a different account.

A newer downgrade or install-channel change replaces the previous metadata.
Signed controls older than the seven-day replay horizon or more than five minutes
in the future are rejected without changing device state. Ordering fences survive
deregistration and stale cleanup until the event's `created_at` plus seven days
plus five minutes, bounding retention while covering accepted replay and clock
skew. Their keys contain a hash of the token; values retain only the ordering
stamp, operation, and owner pubkey, without notification tokens or release metadata.
An unknown-token deregistration with no existing fence retains nothing. When a
fence exists without active ownership, a newer valid deregistration advances it
regardless of the previous author. Existing registrations gain an ordering stamp
on their first accepted signed control event.

A release campaign reaches only devices on the matching platform and install
channel whose installed version is strictly older than the advertised release.
Unknown or malformed metadata suppresses release delivery. If no compatible device
is eligible, the result is `release_eligibility_unknown` when any device has unknown
metadata, otherwise `release_not_applicable`. Destination capabilities are checked
first and retain the separate `campaign_target_unsupported` outcome. Eligibility
never bypasses consent, quiet hours, expiry, visit fencing, caps, or idempotency;
even the internal-test consent bridge cannot bypass release eligibility.

Cut over all push-service writers together: quiesce the old pods before enabling
new writers, so no legacy pod can bypass ordering or leave stale metadata during
a mixed-version rollout. This is a rollout requirement, not a deployment action
performed by this change. Roll out this backend before mobile advertises the additional destinations, then
enable those choices in the campaign dashboard. Validate with opted-in staff
devices first. Provider acceptance is not confirmation of display or opening.

### Environment variables

Any setting can be overridden with the `NOSTR_PUSH__` prefix and `__` as the nesting separator (for example `redis.url` becomes `NOSTR_PUSH__REDIS__URL`).

| Variable | Required | Description |
|----------|----------|-------------|
| `NOSTR_PUSH__SERVICE__PRIVATE_KEY_HEX` | Yes | Service's Nostr private key (hex), used for NIP-44 decryption |
| `NOSTR_PUSH__REDIS__URL` | No | Redis connection URL (overrides the config file). Must reach the current primary. After a failover the pool reconnects through this URL: a pooled connection is dropped when `ROLE` reports a replica, or after any reply on it is `READONLY` |
| `NOSTR_PUSH__NOSTR__RELAY_URL` | No | Nostr relay to subscribe to |
| `NOSTR_PUSH__NOSTR__EVENT_SILENCE_TIMEOUT_SECS` | No | Quiet period before the listener resubscribes, and the window after any resubscribe before it fails health (default `300`) |
| `NOSTR_PUSH__SERVER__INTERNAL_API_TOKEN` | No | Shared bearer token that enables authenticated internal push requests |
| `NOSTR_PUSH__SERVER__RELAY_NOTIFY_TOKEN` | No | Bearer token for the relay, accepted on the direct-message hook only for `messageType: direct_message`. Must differ from the internal token and have no surrounding whitespace, or the service refuses to start |
| `NOSTR_PUSH__CAMPAIGN_DELIVERY__ENABLED` | No | Turns campaign delivery collection on (default `false`) |
| `NOSTR_PUSH__CAMPAIGN_DELIVERY__API_BASE_URL` | No | Base URL of the campaign tool's delivery API. Must be a credential-free HTTPS origin: no path, query, userinfo, or fragment. |
| `NOSTR_PUSH__CAMPAIGN_DELIVERY__ACCESS_CLIENT_ID` | No | Cloudflare Access service token client id |
| `NOSTR_PUSH__CAMPAIGN_DELIVERY__ACCESS_CLIENT_SECRET` | No | Cloudflare Access service token secret |
| `NOSTR_PUSH__CAMPAIGN_DELIVERY__ALLOW_UNVERIFIED_CONSENT` | No | Staff/internal-test bridge that bypasses the kind-3083 consent and timezone checks (default `false`). Normal delivery requires an explicit `campaignsEnabled` opt-in and a valid device UTC offset. |
| `NOSTR_PUSH__DM__CONTACT_ENABLED` | No | Turns on DM alerts from contacts holding the recipient's push ticket (`direct_message` on the internal hook; default `false`) |
| `NOSTR_PUSH__DM__COLLAPSE_SECRET` | No | HMAC key for contact-message collapse ids. Contact alerts are refused while it is unset; when set it must be at least 32 bytes, or the service refuses to start |
| `NOSTR_PUSH__DM__CONTACT_HOURLY_CAP` | No | Contact DM alerts per recipient per rolling hour (default `60`) |
| `NOSTR_PUSH__DM__CONTACT_WINDOW_SECS` | No | One alert decision per recipient and ticket within this many seconds (default `30`, at most `86400`) |
| `APP_ENV` | No | Selects the config file (default `development`) |
| `RUST_LOG` | No | Log level (default `info`) |

### Firebase credentials

The service authenticates to FCM per the app's `firebase` config:

- Set `credentials_path` to a service-account JSON file (used in development and Docker).
- Omit `credentials_path` to fall back to Application Default Credentials — for example GKE Workload Identity in production.

## Deployment

Production images are built and published by the `Build, Test & Push` GitHub Actions workflow (`.github/workflows/publish-and-release.yml`):

- On a push to `main`, the workflow runs tests, builds a single Docker image, and pushes it to the POC, Staging, and Production Google Artifact Registry repositories using Workload Identity federation. It deploys only POC and Staging. Publishing to the Production registry makes the tag running in Staging available for a later promotion; it does not deploy Production.
- Each run builds its own image, and the short commit tag is rewritten on every publish. A version tag on a commit that `main` already published replaces that tag's image in all three registries with the release build of the same source.
- If the Production registry push fails in a run that publishes there, the run stops before the deploy dispatch. The image is already in the POC and Staging registries by then, but that run deploys it nowhere.
- Pushes to a `v*` tag additionally publish and deploy to Production as an intentional automatic promotion.
- A manual workflow dispatch publishes and deploys to POC and Staging by default. Selecting `include_production` additionally publishes and deploys to Production as an intentional automatic promotion.
- After publishing, the workflow dispatches an `image-deploy` event to `divinevideo/divine-iac-coreconfig`, which creates and automatically merges the deployment PR before checking the ArgoCD sync. Production payloads use `auto_promote: true`; they are not labeled as emergency hotfixes.

Emergency production deployments are an out-of-band platform operation that uses a direct `image-deploy` dispatch with `hotfix: true`. Use that path only when an incident requires bypassing the normal release workflow; ordinary version tags and manual production promotions must use this repository's workflow.

The container is a multi-stage build on `debian:bookworm-slim` that bundles the release binary and the `config/` directory, and exposes port 8000.

## API

| Endpoint | Description |
|----------|-------------|
| `GET /health` | Health check and service-key discovery. Clients read `pubkey` to discover the service key for registration and encryption. |
| `GET /metrics` | Prometheus metrics for relay ingestion and push delivery. Responses include `Cache-Control: no-store`. |

`/health` answers `200` while the delivery pipeline is alive:

```json
{
  "status": "ok",
  "pubkey": "<hex>",
  "tasks": { "nostr_listener": true, "event_handler": true }
}
```

If the Nostr listener or the event handler has died it answers `503` with
`"status": "degraded"` and that task set to `false`. Both the liveness and the
readiness probe point here, so a dead pipeline fails its probes rather than
serving `200` behind a healthy-looking pod.

The metrics endpoint exposes:

| Metric | Type | Description |
|--------|------|-------------|
| `push_events_received_total` | Counter | Events received from the Nostr relay. |
| `push_events_processed_total` | Counter | Events whose routing attempt completed, including attempts that ended in an error. |
| `push_fcm_sends_attempted_total` | Counter | FCM sends attempted per device token. |
| `push_fcm_sends_succeeded_total` | Counter | Successful FCM sends per device token. |
| `push_fcm_sends_failed_total{reason}` | Counter | Failed FCM sends by bounded failure reason. |
| `push_new_post_fanout_retries_total{reason,outcome}` | Counter | Durable new-post page retries by bounded failure reason and scheduled, preserved, exhausted, or expired outcome. |
| `push_tokens_pruned_total{reason}` | Counter | Tokens removed as `invalid` or `stale`. |
| `push_last_event_processed_timestamp_seconds` | Gauge | Unix timestamp of the last completed event routing attempt. Initialized at startup to give a new instance one alert window. |

The delivery deadman is based on the last-processed gauge:

```promql
absent(push_last_event_processed_timestamp_seconds)
or
time() - max by (pod) (push_last_event_processed_timestamp_seconds) > 900
```

This deadman detects an absent metric or a pod that stops completing
event-routing attempts. It does not claim that an attempt delivered a push: use
`push_fcm_sends_succeeded_total` and `push_fcm_sends_failed_total{reason}` to
alert on FCM rejecting every delivery. Use the deadman alongside task-health and
restart alerting; the startup timestamp avoids a premature deadman alert while a
new instance waits for its first event, while task-health alerting covers a
crash-looping instance that repeatedly resets that startup grace.

## License

MIT

---

Part of [Divine](https://divine.video) — your playground for human creativity · [Brand guidelines](https://github.com/divinevideo/brand-guidelines)
