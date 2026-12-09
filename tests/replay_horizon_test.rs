use divine_push_service::event_handler;
use nostr_sdk::prelude::*;
use std::time::Duration;

/// The relay URL the handler is configured with in these tests; a vanish is
/// honored only when a `relay` tag names it or the global `ALL_RELAYS`.
const CONFIGURED_RELAY_URL: &str = "wss://relay.example";

#[test]
fn test_replay_horizon_ignores_old_events() {
    // Create an event that's 8 days old (beyond 7-day horizon)
    let old_timestamp = Timestamp::now() - Duration::from_secs(8 * 24 * 60 * 60);

    let event = EventBuilder::new(Kind::TextNote, "Old message")
        .custom_created_at(old_timestamp)
        .sign_with_keys(&Keys::generate())
        .unwrap();

    // The event should be rejected due to age
    assert!(event_handler::is_event_too_old(&event));
}

#[test]
fn test_replay_horizon_accepts_recent_events() {
    // Create an event that's 1 day old (within 7-day horizon)
    let recent_timestamp = Timestamp::now() - Duration::from_secs(24 * 60 * 60);

    let event = EventBuilder::new(Kind::TextNote, "Recent message")
        .custom_created_at(recent_timestamp)
        .sign_with_keys(&Keys::generate())
        .unwrap();

    // The event should be accepted
    assert!(!event_handler::is_event_too_old(&event));
}

#[test]
fn test_replay_horizon_edge_case() {
    // Straddle the boundary rather than sitting on it. This test and
    // `is_event_too_old` each call `Timestamp::now()`, and the horizon only
    // moves forward between the two, so an event built at *exactly* 7 days
    // flips to "too old" whenever a second ticks over in between. A minute of
    // slack on each side pins the same cutoff without the coin flip.
    const HORIZON_SECS: u64 = 7 * 24 * 60 * 60;
    const SLACK_SECS: u64 = 60;

    let build = |age_secs: u64| {
        EventBuilder::new(Kind::TextNote, "Boundary message")
            .custom_created_at(Timestamp::now() - Duration::from_secs(age_secs))
            .sign_with_keys(&Keys::generate())
            .unwrap()
    };

    // 7 days is the cutoff, not 6.
    assert!(!event_handler::is_event_too_old(&build(
        HORIZON_SECS - SLACK_SECS
    )));
    // And it is a cutoff, not a floor.
    assert!(event_handler::is_event_too_old(&build(
        HORIZON_SECS + SLACK_SECS
    )));
}

#[test]
fn test_replay_horizon_future_events() {
    // Create an event with a future timestamp (shouldn't happen but let's handle it)
    let future_timestamp = Timestamp::now() + Duration::from_secs(60 * 60); // 1 hour in future

    let event = EventBuilder::new(Kind::TextNote, "Future message")
        .custom_created_at(future_timestamp)
        .sign_with_keys(&Keys::generate())
        .unwrap();

    // Future events should be accepted (they're not old)
    assert!(!event_handler::is_event_too_old(&event));
}

/// Build a kind-30000 list event with the given `d` tag, aged by `age`.
fn aged_list_event(d_tag: &str, age: Duration) -> Event {
    EventBuilder::new(Kind::from(30000u16), "")
        .tag(Tag::identifier(d_tag))
        .tag(Tag::public_key(Keys::generate().public_key()))
        .custom_created_at(Timestamp::now() - age)
        .sign_with_keys(&Keys::generate())
        .unwrap()
}

#[test]
fn test_notify_list_survives_the_replay_horizon() {
    // The whole feature rests on this. A bell list is replaceable state, not a
    // timely trigger: one published 90 days ago and never touched since is
    // still the user's current subscription set. If the horizon aged it out,
    // every user who set their bells more than a week ago would silently get
    // nothing, with no error anywhere.
    let list = aged_list_event("notify", Duration::from_secs(90 * 24 * 60 * 60));

    assert!(
        event_handler::is_event_too_old(&list),
        "the event really is beyond the horizon"
    );
    assert!(
        !event_handler::is_beyond_replay_horizon(&list, CONFIGURED_RELAY_URL),
        "but the handler loop must not drop it"
    );
}

#[test]
fn test_recent_notify_list_is_kept() {
    let list = aged_list_event("notify", Duration::from_secs(60 * 60));

    assert!(!event_handler::is_beyond_replay_horizon(
        &list,
        CONFIGURED_RELAY_URL
    ));
}

#[test]
fn test_old_content_events_are_still_dropped() {
    let old_video = EventBuilder::new(Kind::from(34236u16), "video")
        .tag(Tag::identifier("vid-1"))
        .custom_created_at(Timestamp::now() - Duration::from_secs(8 * 24 * 60 * 60))
        .sign_with_keys(&Keys::generate())
        .unwrap();

    assert!(event_handler::is_beyond_replay_horizon(
        &old_video,
        CONFIGURED_RELAY_URL
    ));
}

#[test]
fn test_exemption_does_not_cover_other_kind_30000_lists() {
    // The relay filter narrows to `#d=notify`, but a buggy or hostile relay can
    // send any kind 30000. An unrelated people list is not subscription state
    // this service owns, so it gets no exemption from the horizon.
    let other = aged_list_event("mute", Duration::from_secs(90 * 24 * 60 * 60));

    assert!(event_handler::is_beyond_replay_horizon(
        &other,
        CONFIGURED_RELAY_URL
    ));
}

/// Build a kind-62 vanish request aged by `age`, whose `relay` tag — when
/// present — carries the value a client would send: the configured relay's
/// URL, another relay's URL, or the global `ALL_RELAYS` marker.
fn aged_vanish_event(age: Duration, relay: Option<&str>) -> Event {
    let mut builder = EventBuilder::new(Kind::from(62u16), "account deleted");
    if let Some(relay) = relay {
        builder = builder.tag(Tag::parse(["relay", relay]).expect("relay tag should parse"));
    }
    builder
        .custom_created_at(Timestamp::now() - age)
        .sign_with_keys(&Keys::generate())
        .unwrap()
}

#[test]
fn test_vanish_request_survives_the_replay_horizon() {
    // A deletion signal never goes stale: the account is gone whatever the
    // event's age, the purge is idempotent, and the listener fetches kind 62
    // over a longer window than the control kinds. Aging a vanish out would
    // permanently strand whatever the service still holds for the signer —
    // the deletion this whole feature exists to honor.
    let vanish = aged_vanish_event(
        Duration::from_secs(20 * 24 * 60 * 60),
        Some(CONFIGURED_RELAY_URL),
    );

    assert!(
        event_handler::is_event_too_old(&vanish),
        "the event really is beyond the horizon"
    );
    assert!(
        !event_handler::is_beyond_replay_horizon(&vanish, CONFIGURED_RELAY_URL),
        "but the handler loop must not drop it"
    );
}

#[test]
fn test_the_global_all_relays_vanish_survives_the_replay_horizon() {
    // The NIP's global form: `ALL_RELAYS` addresses every relay, so an old
    // one must survive the horizon exactly like a request naming this
    // service's own URL.
    let vanish = aged_vanish_event(Duration::from_secs(20 * 24 * 60 * 60), Some("ALL_RELAYS"));

    assert!(!event_handler::is_beyond_replay_horizon(
        &vanish,
        CONFIGURED_RELAY_URL
    ));
}

#[test]
fn test_recent_vanish_request_is_kept() {
    let vanish = aged_vanish_event(Duration::from_secs(60 * 60), Some(CONFIGURED_RELAY_URL));

    assert!(!event_handler::is_beyond_replay_horizon(
        &vanish,
        CONFIGURED_RELAY_URL
    ));
}

#[test]
fn test_exemption_does_not_cover_kind_62_without_a_relay_tag() {
    // The exemption covers exactly the events it exists for: NIP-62 requires
    // at least one `relay` tag, so a kind 62 without one is not a vanish
    // request and stays subject to the horizon.
    let not_a_vanish = aged_vanish_event(Duration::from_secs(20 * 24 * 60 * 60), None);

    assert!(event_handler::is_beyond_replay_horizon(
        &not_a_vanish,
        CONFIGURED_RELAY_URL
    ));
}

#[test]
fn test_exemption_does_not_cover_a_vanish_addressed_to_another_relay() {
    // NIP-62 scopes a vanish to the relays it tags. One addressed only to
    // some other relay is not this service's to honor, so it gets no
    // exemption: an old copy relayed here ages out like any other event,
    // and the handler ignores a fresh one when it is routed.
    let foreign_vanish = aged_vanish_event(
        Duration::from_secs(20 * 24 * 60 * 60),
        Some("wss://elsewhere.example"),
    );

    assert!(event_handler::is_beyond_replay_horizon(
        &foreign_vanish,
        CONFIGURED_RELAY_URL
    ));
}
