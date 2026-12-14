NIP-XX
======

Push Notifications
------------------

`draft` `optional`

Define a standard for registering push tokens and receiving notifications when clients aren't connected to relays.

## Abstract

Clients register encrypted push tokens with a push service. Services watch relays and deliver notifications to registered devices.

## Motivation

Avoid always-on connections (battery), deliver timely alerts, and enable secure token management through encryption.

## Specification

### Event Kinds

- `3079`: Push token registration
- `3080`: Push token deregistration
- `3083`: Notification preferences (optional)
- `62`: NIP-62 request to vanish (account deletion); see
  [Account deletion](#account-deletion-nip-62-request-to-vanish)

All event content fields MUST contain NIP-44 ciphertext strings. The decrypted payload structure is defined below.

A service MAY additionally read a public NIP-51 list to support per-author
subscriptions; see [Author subscriptions](#author-subscriptions-kind-30000).
The same list MAY carry series subscriptions; see
[Series subscriptions](#series-subscriptions-divine-extension).
That list is deliberately **not** encrypted, because the service must be able to
read it. It is not one of the control kinds above and carries no ciphertext.

### Registration (kind 3079)

The `expiration` tag in this example is optional. Clients may include it for
NIP-40 relay interoperability, but this service does not interpret it.

```json
{
  "kind": 3079,
  "pubkey": "<client-pubkey>",
  "tags": [
    ["p", "<push-service-pubkey>"],
    ["app", "<app-id>"],
    ["expiration", "<unix-seconds>"]
  ],
  "content": nip44_encrypt({"token": "<platform-token>", "timezoneOffsetMinutes": -300}),
  "sig": "<signature>"
}
```

The content field contains the NIP-44 encrypted token payload. Example plaintext structure:
```json
{ "token": "<platform-token>", "timezoneOffsetMinutes": -300 }
```

Optional campaign device fields inside the encrypted payload:

```json
{
  "token": "<platform-token>",
  "timezoneOffsetMinutes": -300,
  "campaignTargetTypes": ["app_route", "video_address", "creator_profile", "announcement", "featured_feed", "year_in_review"],
  "platform": "android",
  "installChannel": "zapstore",
  "appVersion": "1.2.3"
}
```

`campaignTargetTypes` describes device navigation support independently of campaign
consent. Missing or malformed capabilities grant Following-only delivery. Devices
that can open the private recap for `2026` can advertise `year_in_review`. A valid
release metadata tuple is `ios`/`app_store`, `android`/`google_play`, or
`android`/`zapstore`, with a canonical `X.Y.Z` app version (components 0–999999,
no leading zeroes except `0`, no suffixes). These optional fields replace previous
metadata on each registration; incomplete or invalid metadata clears it and
suppresses release campaigns while preserving ordinary registration. Metadata
stays in the push service and is removed with the device registration.

**Note:** The exact payload structure is implementation-specific. Services define their own required fields.

**Rules:**
- `p` and `app` MUST be present. `expiration` MAY be present.
- `content` MUST be NIP-44 ciphertext; services MUST reject plaintext.
- This service does not use `expiration` to accept, reject, or remove a token.
- Timezone data is optional for registration. This service sends no campaign
  push to a device that provided no valid `timezone` (IANA name) or
  `timezoneOffsetMinutes`, and no social or direct-message push either when the
  account chose Summarized delivery (kind 3083 `deliveryMode`). Such a token
  stays registered and receives those pushes once the client registers again
  with timezone data.

#### Live Activity registration (iOS, optional)

An iOS app MAY also send a 3079 that starts, refreshes or ends an iOS Live
Activity for a post the person just published. The encrypted payload carries a
top-level `notificationsAuthorized` boolean and a `liveActivity` object beside
`token`:

```json
{
  "token": "<fcm-token>",
  "notificationsAuthorized": false,
  "liveActivity": {
    "activityPushToken": "<lowercase hex ActivityKit push token>",
    "postCoordinate": "34236:<author-pubkey-hex>:<d-tag>",
    "postEventIds": ["<64 hex event id>"],
    "postedAt": 1800000000,
    "windowEndsAt": 1800003600,
    "showFirstRunNote": false,
    "state": "active"
  }
}
```

Fields (all `liveActivity` fields are required):

| Field | Type | Meaning |
|-------|------|---------|
| `activityPushToken` | string | APNs Live Activity push token, 32 to 512 lowercase hex characters |
| `postCoordinate` | string | `<kind>:<author pubkey hex>:<d-tag>` of the post; kind is decimal digits, the pubkey is 64 lowercase hex, the `d` tag is non-empty |
| `postEventIds` | string array | 1 to 10 event ids (64 lowercase hex each); an edited post carries several |
| `postedAt` | integer | Unix seconds the post was published |
| `windowEndsAt` | integer | Unix seconds the updates stop |
| `showFirstRunNote` | boolean | Echoed back in every content state |
| `state` | string | `"active"` or `"ended"` |
| `notificationsAuthorized` (top level) | boolean | Whether the phone allows notifications |

**Rules:**
- A payload that carries either `liveActivity` (even as `null`) or
  `notificationsAuthorized` is a Live Activity registration. It never registers
  or refreshes the device for notifications, so a phone that declined
  notifications is never stored as a notification token.
- The author in `postCoordinate` MUST equal the event signer. An invalid object
  is dropped without a response.
- A Live Activity registration whose `created_at` is outside the service's
  accepted time window (more than 300 seconds in the future, or older than the
  seven-day replay horizon) is dropped without a response, counted as
  `out_of_window`.
- `windowEndsAt` MUST be after `postedAt` by at most 3600 seconds, and no more
  than an hour plus 300 seconds of allowed clock skew after the service's
  current time (the app computes it from the phone's clock).
- Ending is a 3079 with `state: "ended"`, matched by `activityPushToken` and the
  signer's pubkey. It is never a 3080: a kind 3080 deregistration does not end
  an activity. An `ended` registration for an activity the service has never
  seen is remembered until `windowEndsAt` + 1800 seconds, so a later or replayed
  `active` for it never starts. Among events with the same `created_at`, an `ended`
  wins over an `active`.
- One active activity per signer and Firebase token: a newer one supersedes the
  previous one, which stops being updated. A signer holds a bounded number of
  active activities.
- The first signer to store an activity for an `activityPushToken` holds that
  token until the activity expires; another signer's `active` for it is refused.
- When Firebase reports the device's token unregistered, the service does not
  end the activity at once: it retries once more after one update interval, and
  ends the activity only if that answer is the same dead-token answer for the
  same token. A 3079 carrying the refreshed `token` (and the same
  `activityPushToken`) in the meantime keeps the card updating, and a delivered
  update in between starts the count over.
- When the feature is off, an `active` registration is ignored; an `ended` one is
  still processed.
- The service pushes to the activity outside the notification caps, gap, quiet
  hours, presence checks and kind 3083 preferences; see
  [notification-delivery.md](notification-delivery.md#live-activity-updates).

### Deregistration (kind 3080)

Uses the same encrypted token payload and required `p` and `app` tags as 3079.
It MAY also carry an `expiration` tag under the same optional policy.

```json
{
  "kind": 3080,
  "pubkey": "<client-pubkey>",
  "tags": [
    ["p", "<push-service-pubkey>"],
    ["app", "<app-id>"]
  ],
  "content": nip44_encrypt({"token": "<platform-token>"}),
  "sig": "<signature>"
}
```

### Token lifecycle

The service removes a stored registration under any of these conditions:

- the client publishes an explicit kind 3080 deregistration;
- the push provider reports that the token is no longer registered or valid; or
- the token has had neither an accepted registration nor a successful delivery
  during the configured `token_max_age_days` inactivity window. Each accepted
  registration sets its activity time, and every delivered push refreshes it.

The control event's `expiration` timestamp does not determine how long the
stored token remains valid. The inactivity policy can therefore remove a token
that has received no registrations or pushes during the configured window,
even when the provider has not reported it invalid.

### Notification Preferences (kind 3083) — optional

Clients MAY send a preferences event to control which notification types they receive. Without this, the service sends all notification types it supports.

Preferences are keyed by the user's pubkey and persist when individual device tokens are deregistered.

```json
{
  "kind": 3083,
  "pubkey": "<client-pubkey>",
  "tags": [
    ["p", "<push-service-pubkey>"],
    ["app", "<app-id>"]
  ],
  "content": nip44_encrypt({"kinds": [1, 3, 7, 16], "campaignsEnabled": false}),
  "sig": "<signature>"
}
```

The decrypted content is a JSON object with a `kinds` array listing service-defined notification categories. Category values do not have to match trigger event kinds. In this service, category `1` controls Comment and Mention notifications triggered by supported kinds such as 1111, 30023, and 34236; the service does not subscribe to kind-1 text notes.
```json
{ "kinds": [1, 3, 7, 16], "campaignsEnabled": false }
```

An empty `kinds` array disables all notifications. Services SHOULD define sensible defaults for users who have not sent a preferences event.

`campaignsEnabled` is an independent, explicit opt-in for engagement campaign
pushes. Missing values read as `false`; the event-kind list never implies
campaign consent.

`deliveryMode` is the person's delivery choice: `"instant"` or
`"summarized"`. It belongs to the same group as `kinds`: it applies only when
`kinds` is present, and a payload carrying `kinds` without it, or with any
other value, reads as `"instant"`. In this service Instant pushes each
notification when it happens; Summarized applies the visit-based interruption
limits described in `notification-delivery.md`.

```json
{ "kinds": [1, 7, 16], "campaignsEnabled": false, "deliveryMode": "summarized" }
```

A service MAY gate direct-message alerts on per-contact push tickets. In this
service the content then also carries two lists of ticket hashes, each the
unpadded base64url encoding of the first 16 bytes of SHA-256 over a 32-byte
ticket:

```json
{
  "kinds": [1059],
  "dmTicketHashes": ["Zmh6rfhivXdsj8GLjp-OIA"],
  "dmTicketRevokedHashes": []
}
```

A ticket-only update omits `kinds` and `campaignsEnabled`, carrying only the
ticket lists it changes. In that case the service preserves the ordinary
notification preferences, campaign consent and their ordering stamp.
`campaignsEnabled` cannot change consent without `kinds`. Full preference
payloads keep their existing semantics: `kinds: []` is an opt-out, and omitted
`campaignsEnabled` defaults to false when `kinds` is present. Deploy service
support first; older versions ignore ticket-only payloads.

- `dmTicketHashes` lists the tickets the account has issued; a DM alert is sent
  only for a ticket in it.
- `dmTicketRevokedHashes` lists revoked tickets. A revoked hash never alerts,
  even while it is still listed in `dmTicketHashes`.

An omitted list (or `null`) leaves that group unchanged. A present active list
replaces its stored registrations by `created_at`, with the lower event id
winning a tie; `dmTicketHashes: []` clears registrations. Revoked hashes are
retained monotonically: every semantically valid, signed and targeted preference update contributes, regardless of
ordering, and `dmTicketRevokedHashes: []` does not clear them. Revocations are
removed from active registrations before applying their cap.

At 2400 retained distinct revoked hashes, the service permanently stops contact
DM alerts for the account. Revocations and the stop marker have no TTL, and
ordinary preference or ticket updates cannot reset the stop. There is no
automatic recovery; it requires a future explicit ticket-rotation protocol.
Ordinary messages, classified notices and other push classes are unaffected.
While contact alerts are enabled, the service applies old revocation evidence
through all-time targeted control history and a live subscription without an
age cutoff. Contact alerts remain
closed until bounded replay receives explicit complete EOSE and the handler
acknowledges application. Incomplete history or relay recovery pauses contact
alerts and retries; it never resets permanent account saturation. This relies on
the configured trusted relay retaining controls and honoring its advertised
query limit and EOSE completeness. Ordinary delivery is unaffected.

Malformed entries are dropped without failing valid revocations or ordinary
preference changes. See the service's developer guide for limits and delivery
rules.

### Author subscriptions (kind 30000)

Every trigger described so far is *someone acted on your content*, resolved from
`p` tags on the trigger event. A service MAY also support the inverse — notify a
user when an author they subscribed to publishes — by reading a NIP-51 people
list with a reserved `d` identifier:

```json
{
  "kind": 30000,
  "tags": [
    ["d", "notify"],
    ["title", "Notify"],
    ["p", "<author-pubkey-hex>"],
    ["p", "<author-pubkey-hex>"],
    ["a", "30005:<author-pubkey-hex>:<series-d-tag>"]
  ],
  "content": ""
}
```

Requirements:

- The list is a parameterised replaceable event: the tuple (pubkey, `30000`,
  `notify`) identifies it, and each publish REPLACES the previous set. Clients
  MUST publish the complete list on every change, never a delta.
- `content` MUST be empty. Encrypting it would make the list unreadable to the
  service and defeat the mechanism.
- `p` tags MUST carry full-length hex pubkeys.
- The list MAY also carry `a` tags holding canonical
  `30005:<author-pubkey-hex>:<d-tag>` series addresses. Services MAY index them
  as series subscriptions beside the `p`-tag author subscriptions; anything
  that is not a canonical series address MUST be ignored rather than indexed,
  and services SHOULD bound the number of tags honored from one list the way
  they bound the `p` tags.
- An empty `p` set is **valid** and clears the subscriber's author subscriptions.
  Services MUST apply the update even when there are no `p` tags. Series
  subscriptions are read independently from the same list's `a` tags.
- Services MUST ignore kind 30000 events whose `d` tag is not exactly `notify`.
- Services MUST NOT age these events out on a replay horizon. A list published
  long ago and never edited is still current.
- Services SHOULD guard against out-of-order delivery by tracking the last
  applied list and rejecting anything older; relays may deliver a stale
  replacement after a newer one.
- Services MUST resolve a `created_at` tie the way NIP-01 resolves it, by
  retaining the event with the lowest id. Resolving by arrival order instead
  makes the service's state diverge permanently from the relay's, so a rebuild
  from relay history answers differently than what was served live. Tracking the
  last applied `created_at` alone is not enough for this; the id has to be kept
  alongside it.
- A service that also honors account deletion MUST consult the deletion record
  when applying lists, or the replay undoes the purge: history holds every list
  ever published, so a deleted subscriber's list would rebuild its
  subscriptions on every replay and a deleted author's entry would rebuild the
  reverse index — and a series address naming a deleted author would rebuild
  the series' subscriber index, so the record check applies to both tag kinds
  with the address standing in for the author it names. See
  [Account deletion](#account-deletion-nip-62-request-to-vanish).

Because the list is public, **who a user subscribes to is public**. Clients
SHOULD surface that rather than implying the subscription is private.

Notifications generated this way SHOULD be rate-limited per (subscriber, author);
a prolific author otherwise trains users into disabling notifications entirely.

### Series subscriptions (Divine extension)

**This is a Divine extension to NIP-51, not part of it.** NIP-51 defines kind
30000 follow sets with `p` tags only. Clients that do not know this extension
ignore the extra tags, so publishing them does not break the list for anyone
else, and a service that does not support it keeps working from the `p` tags.

A series is a NIP-51 kind 30005 list owned by its creator. A video (kind 34236)
that is an episode of a series names it with a marked `a` tag:

```json
["a", "30005:<creator-pubkey-hex>:<series-d-tag>", "", "series"]
```

To be told about new episodes, a user adds one `a` tag per series to the same
`d=notify` list that holds their author subscriptions:

```json
{
  "kind": 30000,
  "tags": [
    ["d", "notify"],
    ["title", "Notify"],
    ["p", "<author-pubkey-hex>"],
    ["a", "30005:<creator-pubkey-hex>:<series-d-tag>"]
  ],
  "content": ""
}
```

A list may hold only `p` tags, only `a` tags, both, or neither.

Requirements:

- Every requirement of [Author subscriptions](#author-subscriptions-kind-30000)
  applies to the list as a whole. In particular, each publish replaces the `p`
  set and the `a` set together, so a list with no `a` tags clears every series
  subscription, and the out-of-order and tie rules cover both sets with one
  guard.
- An `a` tag subscribes to a series only when its value is a canonical kind
  30005 coordinate: `30005:`, the creator's pubkey as 64 lowercase hex
  characters, `:`, and a non-empty `d` tag. Services MUST ignore other `a` tags,
  including coordinates of other kinds. The coordinate is compared as an exact
  string, so clients MUST write it in that form.
- On a video, only an `a` tag whose fourth element is `series` names the
  series. Services MUST honour it only when the coordinate's pubkey equals the
  video's author: anyone can tag their own video with any coordinate, and
  honouring a foreign one would let a stranger push their videos to another
  creator's subscribers. When several marked tags qualify, the first one wins.
- A series subscription qualifies only for episodes of that series. When both
  an author subscription and a series subscription qualify for the same
  notification, services MUST deduplicate delivery per recipient and video.
- Series notifications are author notifications: the same per-(subscriber,
  author) rate limit, the same preference category, and the same per-recipient
  deduplication across NIP-33 edits apply, keyed by the video's author. In this
  service that rate limit does not stop an episode of a subscribed series for an
  account in Instant delivery (kind 3083 `deliveryMode`).

Series subscriptions are as public as author subscriptions. Clients SHOULD say
so rather than implying a series bell is private.
### Account deletion (NIP-62 request to vanish)

When a user deletes their account, the client publishes a
[NIP-62](https://github.com/nostr-protocol/nips/blob/master/62.md) request to vanish:

```json
{
  "kind": 62,
  "pubkey": "<deleted-account-pubkey>",
  "tags": [
    ["relay", "ALL_RELAYS"]
  ],
  "content": "<optional reason>"
}
```

The event is signed by the account being deleted, so that signature is the only
authorization a push service needs. NIP-62 scopes a vanish to the relays its
`relay` tags name, so the service honors a request only when a tag carries
`ALL_RELAYS` or the service's own configured relay URL; one addressed only to
other relays deletes those relays' copies and must not touch push state. On a
conforming request the service removes
every account-scoped record it holds for that pubkey:

- registered device tokens and their per-device metadata, including fields
  left behind in the shared per-token hashes by crashed registrations or a
  lost set — anything that names the deleted account as a token's owner;
- Live Activities: each one is ended, dropping its stored device token, its
  device and owner entries and its activity-token binding, while the
  ended-state tombstone survives briefly so a replayed `active` registration
  cannot restart a card for the deleted account;
- notification preferences, the preference version stamp, campaign consent,
  and the DM push-ticket state — active registrations, monotonic revocations,
  the permanent contact stop, and both halves' ordering stamps;
- delivery budgets, visit generations and interruption-policy state, for every
  delivery class — the contact class's reservations and open per-ticket
  decision windows included;
- bell subscriptions, both the account's own list and its entries in every
  author's subscriber index, plus the subscriber index of the deleted account
  itself — and, where the list also carries series subscriptions, the same
  three shapes for them: the account's series entries, its memberships in
  every series index, and the indexes of series it authored, with each
  surviving member dated by that subscriber's own list so a post-deletion
  re-bell of a restored account survives;
- pending like/repost summaries and the per-event delivery claims that name
  the account as a recipient, plus the video-coordinate claims that name it
  as the author of a video;
- the service's cached copy of the account's public profile, where the cache
  is keyed per account and repopulated from relay data.

Kept on purpose: the per-event processing claims (`dedup:<event id>`, which
name no account and expire within the replay horizon — a vanish's own
completion claim lasts the deletion fetch window instead, so a completed
vanish cannot be re-admitted while the listener can still fetch it), the
per-token ordering fences (they keep a replayed device event fenced after the
purge; their retention spans the deletion fetch window, so a vanish fetched
late still finds the fence that says whether a device registered before or
after the deletion), the Live Activity tombstones (replay protection, expiring with
the activity's window), the activity-token bindings of activities that ended
before the purge (the purge cannot name them, and deleting a binding at end
time would free a still-secret token for another signer; they expire with the
activity's window), and the deletion record itself — hashed, timestamp-only,
never expiring, because relay history replays forever and a bounded record
would let a replay rebuild the deleted account's subscriptions after expiry.
The record's hash is enumeration resistance, not anonymity: anyone holding
the pubkey can confirm the record is theirs, and that reveals nothing the
public vanish event does not.
The shared per-token hashes are walked once per purge so that even orphaned
fields naming the account — state from before the purge existed — are
removed.

**Rules:**

- The tag list MUST include at least one `relay` value, per NIP-62. A kind 62
  without one is ignored.
- The request is honored only when a `relay` tag names `ALL_RELAYS` (the
  NIP's global form) or the service's own relay URL: NIP-62 scopes a
  deletion to the relays its tags name, so one addressed only to other relays
  is not this service's to honor, whatever relay subscription delivered the
  event.
- Unlike the other control kinds, a vanish request addressed to this service
  is not subject to the seven-day replay horizon, and it SHOULD be fetched
  over a longer retention window than ordinary control events — the deletion
  does not go stale, and the purge is idempotent, so an outage is the only
  way a deletion can be permanently missed. The same window SHOULD be fetched
  again when the relay
  subscription recovers, so a vanish published during a relay outage longer
  than the live lookback is still honored, and it SHOULD be re-fetched
  periodically while the subscription is healthy, so a vanish deferred by a
  rate limit (or missed while the connection was quiet) cannot outwait the
  fetch window; that periodic refetch SHOULD run off the delivery loop, so a
  flood of kind-62 events inside it cannot stall live notification delivery.
  That fetch SHOULD be paged backward through the window with a bounded
  limit and an `until` cursor: a relay may answer a REQ with only its newest
  stored events, or with fewer events than the page size while still holding
  older ones, so one unbounded query can silently omit every older vanish —
  and a short page is not an exit. Because NIP-01's `until` is inclusive, a
  page boundary re-offers the previous page's oldest event: a page that goes
  no further back than the boundary second SHOULD step the cursor below it
  and keep going — the one lossy case is a second holding more events than
  the page size, which only a larger page reaches and SHOULD be warned
  about — and a cursor that cannot advance at all, because the relay ignores
  `until`, MUST end the walk instead of spinning. The page count SHOULD also
  be bounded, so a flood of kind-62 events cannot keep one fetch paging and
  enqueueing indefinitely.
- The purge runs under a short per-account lock, and a completion claim for the
  event id is written only once the purge succeeds: a replay retries any purge
  that did not complete, while a completed purge stays suppressed. For a
  vanish the claim lasts the deletion fetch window plus the future skew — a
  vanish stamped into the skew is never subsumed by the deletion record (its
  stamp sits above the record forever), so the claim is what keeps a
  completed purge from being re-admitted while the event can still arrive.
  Passing the
  stale check SHOULD record the deletion durably before the purge's walk, so a
  delayed or replayed pre-deletion write cannot rebuild state while the
  event's own claim or retry window suppresses the only purge replay. The
  write is tiered by what the family probe found: an account with direct
  state is recorded before the budget decision — so a rate-deferred real
  deletion is fenced while it waits — while an account the probe found empty
  is recorded at admission, so a flood of vanish events from fresh keys that
  is rate-denied writes no durable record at all. The instant is the
  vanish's publication instant, clamped to the current server time so an
  event dated into the allowed future skew cannot leave the record in the
  future, and *minus one second*, so a failed purge does not subsume its own
  event's retry: the recorded instant must not swallow the event's own
  `created_at`. A record that already stands is never lowered — completion
  stamps it with the server time, and a start write that moved it backwards
  would reopen the window the completion closed. The record is never
  cleared, and completion raises it to the finish time: a *distinct* vanish
  event older than the record asks for a deletion that already happened and is
  claimed and skipped, so a stale event fetched after a re-registration — or
  after a restore — cannot purge the re-registered data. Only a genuinely
  newer vanish — a real second deletion — purges again.
- The deletion record MUST also gate the account's other write paths — device
  token registrations, preference updates, Live Activity registrations — or
  the deletion is undone by history from the other side: a registration or
  preference event *published before the deletion but processed after the
  purge* would otherwise recreate the account's token or preference state,
  and the completed vanish's claim suppresses the only purge replay. That
  check MUST live inside the same atomic operation as the write itself, not
  only in a separate read performed before it: a write whose early check
  passed before the purge started would otherwise execute its write after the
  purge has already walked the state it removes. A write
  published at or before the recorded instant is pre-deletion state arriving
  late and MUST be dropped; a write published after it can only be signed by a
  live signer, so it applies and restores the account's ability to write —
  while the record deliberately stays, so the account's replayed pre-deletion
  history keeps being dropped and a stale distinct vanish keeps being
  subsumed.
- The record is also what keeps the deletion from being undone by replay:
  notify lists are re-derived from relay history on every startup and
  refetched live on reconnects, so the notify-list apply MUST refuse a list
  published at or before the recorded deletion instant and MUST NOT
  keep a deleted account in any subscriber index — stale memberships that
  predate the record included — or the replay simply rebuilds what the
  purge removed. The creator filter uses the same instant rule: a list
  published *after* a creator's recorded deletion is a live lister naming a
  creator it wants bells from, a restored creator included, so it applies, and
  only lists published before the creator's deletion are filtered — a filter
  on the record's mere existence would strand a restored creator's bells
  forever. A list published after the recorded instant
  can only be signed by a live signer: it applies, and a same-key account that
  re-registered after deleting works again through its own new list, without
  its pre-deletion history coming back with it. Where a
  service replays notify lists from history at startup, that replay SHOULD
  run before the vanish fetch.
- Services SHOULD also bound the purge's cost, and the bound MUST NOT make
  the deletion incomplete. A purge that walks the keyspace — and the claims,
  budgets, and coalescing state it sweeps can be reached *only* through those
  walks — SHOULD probe the account-scoped families before every admission and
  use the result to decide which budget the purge bills, not whether it
  runs: a vanish for an account with nothing in the direct families still
  purges, on a budget kept separate from the real-deletion budget, so a
  flood of vanish events from fresh keys is capped without being able to
  starve legitimate deletions — and an account holding only TTL'd state —
  visit keys, delivery budgets, claims — is a real deletion on the
  real-deletion budget, not an "empty" one. The probe MUST cover every
  direct account-scoped family, including the ones a partial restore leaves
  behind (an applied empty bell list writes its ordering stamp even though it
  names no creators). A rate-denied vanish is left unclaimed for the next
  fetch to retry, and a service that defers one SHOULD make the deferral
  visible — a warn log and a deferral counter — so a deletion that stays
  deferred through every retry is not silent; vanishes that age out of the
  fetch window are not per-event detectable, so that counter covers only
  what the handler sees. Its deletion record SHOULD be written before the budget
  decision when the probe finds direct state — so a rate-denied deferral
  still fences that account's replayed pre-deletion history — and at
  admission otherwise, so a flood of vanish events from fresh keys that is
  rate-denied writes no durable record at all.
- A deletion fetched late — the service was down, the relay withheld the
  event, or Redis lost the record — can arrive after the account has
  re-registered, and no record exists yet to subsume it. The purge MUST
  therefore compare the vanish's publication instant with the instant each
  stateful family last applied — the registration fence, the preference
  version, the bell list's stamp, the Live Activity's last update — and keep
  the family when its instant postdates the vanish: the deletion cannot
  delete a restore. The TTL'd bookkeeping families carry no per-write
  instant and expire on their own, so they are removed unconditionally. A
  genuinely newer vanish still purges everything.
- Delivery state MUST also stop accumulating for a deleted account: the
  per-recipient claim — and any coalescing group behind it — exists to
  suppress duplicate pushes, and a recipient with no device tokens can never
  receive one. The claim operation SHOULD refuse a recipient whose deletion
  record stands and who holds no tokens, inside the same atomic operation
  that would take the claim, so content arriving after a purge leaves no
  claim or group naming the deleted pubkey. The refusal SHOULD key off the
  tokens rather than the record alone, because the record never expires: a
  re-registered account holds tokens and claims again normally.

## Notification Triggers

Services define which events trigger notifications. A typical single-app service watches for specific event kinds (reactions, replies, follows, mentions, reposts) and notifies users who are tagged or referenced.

Services MAY support additional trigger logic beyond kind matching, including
recipient sets that come from subscriber-published state rather than from tags
on the trigger event (see [Author subscriptions](#author-subscriptions-kind-30000)).

Services SHOULD NOT notify a recipient about an event whose author is named in a
public `p` tag on the recipient's current NIP-51 mute list (kind 10000).

## Implementation Requirements

### Push Service

1. **Encryption**: Reject plaintext for all event kinds. Content must be valid NIP-44 ciphertext.
2. **App isolation**: Partition by app tag; ignore events with unknown app.
3. **Control-event age**: Ignore control events whose `created_at` is beyond the seven-day replay horizon. Account-deletion requests (kind 62) are the exception: they are exempt from the horizon and fetched over a longer retention window, because a deletion signal never goes stale.
4. **Multiple devices**: Support multiple tokens per (pubkey, app).
5. **Idempotency**: At most one notification per (recipient_pubkey, app, event_id).
6. **Error handling**: Remove invalid tokens on provider errors.
7. **Token security**: Protect stored tokens; redact in logs.
8. **Targeting**: If `p` tag is present and not this service's pubkey, ignore.

### Client

1. Encrypt with NIP-44 to service pubkey.
2. Follow service's documentation for required payload fields.
3. Stable app id per application.
4. Register when the push session becomes ready, republish when the provider token rotates, and deregister on logout.
5. Verify service identity via discovery.

## Security

- **Token privacy**: Publishing {pubkey ↔ token} enables correlation; NIP-44 mitigates.
- **Replay**: Control events older than the seven-day replay horizon are ignored, and repeat processing of the same event ID is suppressed for `processed_event_ttl_secs`. Vanish requests are the exception: they are exempt from the horizon, fetched over a longer window, and their event ID is claimed only once the purge completes, so an incomplete purge is always retried by the next replay.
- **Rotation**: Refresh/rotate tokens to limit exposure.
- **Isolation**: `app` tag prevents cross-app misuse.

## Examples

Examples use `nip44_encrypt(...)` as pseudocode; actual content MUST be the ciphertext string.

### Register (JS sketch)

```javascript
const tokenPayload = { token: fcmToken };

const event = {
  kind: 3079,
  pubkey: myPub,
  created_at: Math.floor(Date.now() / 1000),
  tags: [
    ["p", pushServicePubkey],
    ["app", "my-nostr-app"],
    ["expiration", String(Math.floor(Date.now() / 1000) + 7776000)]
  ],
  content: await nip44.encrypt(
    pushServicePubkey,
    myPriv,
    JSON.stringify(tokenPayload)
  )
};
await relay.publish(await signEvent(event, myPriv));
```

### Start and end a Live Activity (JS sketch)

```javascript
const now = Math.floor(Date.now() / 1000);
const liveActivity = {
  activityPushToken: activityTokenHex,        // lowercase hex from ActivityKit
  postCoordinate: `34236:${myPub}:${dTag}`,   // the author must be the signer
  postEventIds: [postEventId],
  postedAt: now,
  windowEndsAt: now + 3600,                    // at most one hour after postedAt
  showFirstRunNote: false,
  state: "active"
};

const event = {
  kind: 3079,
  pubkey: myPub,
  created_at: now,
  tags: [
    ["p", pushServicePubkey],
    ["app", "my-nostr-app"]
  ],
  content: await nip44.encrypt(
    pushServicePubkey,
    myPriv,
    JSON.stringify({ token: fcmToken, notificationsAuthorized: true, liveActivity })
  )
};
await relay.publish(await signEvent(event, myPriv));

// To end it, publish another 3079 with the same activityPushToken and
// state: "ended". A 3080 does not end a Live Activity.
```

### Update preferences

```javascript
const prefsPayload = { kinds: [1, 7, 16] }; // comments/mentions, likes, reposts

const event = {
  kind: 3083,
  pubkey: myPub,
  created_at: Math.floor(Date.now() / 1000),
  tags: [
    ["p", pushServicePubkey],
    ["app", "my-nostr-app"]
  ],
  content: await nip44.encrypt(
    pushServicePubkey,
    myPriv,
    JSON.stringify(prefsPayload)
  )
};
await relay.publish(await signEvent(event, myPriv));
```

### Service Discovery

Services can advertise their availability through various means. See [NIP-89](https://github.com/nostr-protocol/nips/blob/master/89.md) for application handler discovery patterns.
