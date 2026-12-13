//! What a person's public mute list does to the pushes they receive, driven
//! through the real event loop with the shipped settings.

use super::*;
use crate::coalesce::{self, FlushOutcome, GroupClaim};
use crate::fcm_sender::{FcmClient, MockFcmSender};
use crate::services::mention_parser::MentionParserService;
use nostr_relay_builder::prelude::{
    Backend, BoxedFuture, DatabaseError, DatabaseEventStatus, Events, IntoNostrDatabase,
    LocalRelay, MemoryDatabase, MemoryDatabaseOptions, NostrDatabase, RelayBuilder,
    SaveEventStatus,
};
use std::collections::{BTreeSet, HashMap};
use tokio::sync::MutexGuard;

fn tag(parts: &[&str]) -> Tag {
    Tag::parse(parts.iter().copied()).unwrap()
}

fn sign(keys: &Keys, kind: u16, content: &str, tags: Vec<Tag>) -> Event {
    EventBuilder::new(Kind::from(kind), content)
        .tags(tags)
        .sign_with_keys(keys)
        .unwrap()
}

/// `owner`'s mute list naming `people`, published `age` seconds ago.
fn mute_list(owner: &Keys, people: &[&Keys], age: u64) -> Event {
    EventBuilder::new(Kind::from(10000), "")
        .tags(
            people
                .iter()
                .map(|person| Tag::public_key(person.public_key())),
        )
        .custom_created_at(Timestamp::now() - age)
        .sign_with_keys(owner)
        .unwrap()
}

struct Rig {
    state: Arc<AppState>,
    fcm: MockFcmSender,
    me: Keys,
    muted: Keys,
    friend: Keys,
    _queues: (MutexGuard<'static, ()>, MutexGuard<'static, ()>),
}

impl Rig {
    async fn new() -> Self {
        let queues = (
            redis_store::FANOUT_TEST_LOCK.lock().await,
            coalesce::test_lock().lock().await,
        );
        let url =
            std::env::var("REDIS_URL").unwrap_or_else(|_| "redis://localhost:6379".to_string());
        let pool = redis_store::create_pool(&url, 5)
            .await
            .expect("Redis is required for mute list tests");
        let mut settings = crate::config::Settings::new().unwrap();
        settings.service.allowed_pubkeys.clear();
        settings.service.account_purge_max_per_hour = 100_000;
        let fcm = MockFcmSender::new();
        let fcm_client = FcmClient::new_with_impl(Box::new(fcm.clone()));
        fcm_client.contact_readiness().complete(0);
        // No relays, so no lookup can leave the test.
        let offline = Arc::new(Client::default());
        let rig = Self {
            state: Arc::new(AppState {
                settings,
                redis_pool: pool.clone(),
                fcm_client: Arc::new(fcm_client),
                service_keys: None,
                crypto_service: None,
                nostr_client: offline.clone(),
                profile_client: offline.clone(),
                mention_parser_service: Some(Arc::new(MentionParserService::new(
                    pool, offline, 300,
                ))),
            }),
            fcm,
            me: Keys::generate(),
            muted: Keys::generate(),
            friend: Keys::generate(),
            _queues: queues,
        };
        rig.register(&rig.me).await;
        rig.choose(preferences::DeliveryMode::Summarized).await;
        for (keys, name) in [(&rig.muted, "Muted"), (&rig.friend, "Friend")] {
            let hex = keys.public_key().to_hex();
            let profile = serde_json::json!({"pubkey": hex, "name": name, "display_name": null});
            rig.redis::<()>(&["SET", &format!("profile_cache:{hex}"), &profile.to_string()])
                .await;
        }
        rig
    }

    async fn choose(&self, delivery_mode: preferences::DeliveryMode) {
        preferences::set_user_preferences(
            &self.state.redis_pool,
            &self.me.public_key().to_hex(),
            &UserPreferences {
                delivery_mode,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    }

    /// A device whose local time is around noon, so quiet hours never apply.
    async fn register(&self, owner: &Keys) {
        let minute = (chrono::Utc::now().timestamp().rem_euclid(86_400) / 60) as i32;
        redis_store::add_or_update_token_with_timezone(
            &self.state.redis_pool,
            &owner.public_key(),
            &format!("mute-list-device-{}", owner.public_key().to_hex()),
            Some(720 - minute),
        )
        .await
        .unwrap();
    }

    async fn redis<T: redis::FromRedisValue>(&self, command: &[&str]) -> T {
        let mut conn = self.state.redis_pool.get().await.unwrap();
        let mut cmd = redis::cmd(command[0]);
        for arg in &command[1..] {
            cmd.arg(*arg);
        }
        cmd.query_async(&mut *conn).await.unwrap()
    }

    /// Handle `events` in order, as the relay would deliver them.
    async fn receive(&self, events: Vec<Event>) {
        self.receive_as(EventContext::Live, events).await;
    }

    async fn receive_as(&self, context: EventContext, events: Vec<Event>) {
        let (tx, rx) = tokio::sync::mpsc::channel(events.len().max(1));
        for event in events {
            tx.send((Box::new(event), context)).await.unwrap();
        }
        drop(tx);
        run(self.state.clone(), rx, CancellationToken::new())
            .await
            .unwrap();
    }

    /// Run the queued new-post pages that this rig's people are part of.
    async fn run_queued_pages(&self) {
        while let Some(job) = redis_store::claim_fanout_job(&self.state.redis_pool, 60)
            .await
            .unwrap()
        {
            process_fanout_job(&self.state, &job, CancellationToken::new())
                .await
                .unwrap();
        }
    }

    /// The owner's one buffered like and repost group, if any.
    async fn digest_group(&self) -> Option<String> {
        let groups: Vec<String> = self
            .redis(&[
                "KEYS",
                &format!(
                    "{}*:{}:*",
                    coalesce::GROUP_PREFIX,
                    self.me.public_key().to_hex()
                ),
            ])
            .await;
        assert!(groups.len() <= 1, "more than one group: {groups:?}");
        groups
            .into_iter()
            .next()
            .map(|key| key[coalesce::GROUP_PREFIX.len()..].to_string())
    }

    /// Flush this account's buffered likes and reposts now.
    async fn flush_digest(&self) -> Result<FlushOutcome> {
        let group_id = self.digest_group().await.expect("a buffered digest");
        let key = format!("{}{group_id}", coalesce::GROUP_PREFIX);
        self.redis::<()>(&["HSET", &key, "lease", "test-lease"])
            .await;
        let claim = GroupClaim {
            group_id,
            token: "test-lease".to_string(),
            claimed_at: Timestamp::now().as_secs(),
        };
        coalesce::flush_group(&self.state, &claim, &CancellationToken::new()).await
    }

    /// `(type, body)` of every push sent so far, in order.
    fn pushes(&self) -> Vec<(String, String)> {
        self.fcm
            .get_sent_messages()
            .into_iter()
            .map(|(_, payload)| {
                let data = payload.data.unwrap();
                (data["type"].clone(), data["body"].clone())
            })
            .collect()
    }

    /// Whether a push carrying this comment's text went out.
    fn pushed(&self, comment: &Event) -> bool {
        self.pushes()
            .iter()
            .any(|(_, body)| body.contains(&comment.content))
    }

    /// Point this rig's listener at a new local relay holding `events`.
    async fn serve(&mut self, events: &[Event]) -> LocalRelay {
        self.serve_from(stored(events).await).await
    }

    async fn serve_from(&mut self, database: impl IntoNostrDatabase) -> LocalRelay {
        let relay = LocalRelay::new(RelayBuilder::default().database(database));
        relay.run().await.unwrap();

        let service = Keys::generate();
        let state = Arc::get_mut(&mut self.state).unwrap();
        state.settings.nostr.relay_url = relay.url().await.to_string();
        state.settings.service.private_key_hex = Some(service.secret_key().to_secret_hex());
        state.service_keys = Some(service);
        state.nostr_client = Arc::new(Client::default());
        relay
    }

    /// Run the listener until it has loaded everything it needs from history,
    /// with nothing reading its queue, and return what it queued.
    async fn load_history(&self, captured: &Captured, room: usize) -> Vec<Event> {
        let token = CancellationToken::new();
        let (tx, mut rx) = tokio::sync::mpsc::channel(room);
        let listener = {
            let (state, token) = (self.state.clone(), token.clone());
            tokio::spawn(async move {
                crate::nostr_listener::NostrListener::new(state)
                    .run(tx, token)
                    .await
            })
        };
        for _ in 0..200 {
            if captured
                .text()
                .contains("Finished processing historical vanish requests")
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        token.cancel();
        listener.await.unwrap().unwrap();

        let mut queued = Vec::new();
        while let Ok((event, context)) = rx.try_recv() {
            if matches!(context, EventContext::Historical) {
                queued.push(*event);
            }
        }
        queued
    }

    /// Every way `from` can act on the owner, with the push type it causes.
    fn actions(&self, from: &Keys) -> Vec<(&'static str, &'static str, Vec<Event>)> {
        let me = self.me.public_key().to_hex();
        let them = from.public_key().to_hex();
        let someone = Keys::generate().public_key().to_hex();
        let series = format!("30005:{them}:show");
        let d = format!("video-{}", rand_hex());
        let post = format!("e{}", &rand_hex()[1..]);
        let bell = |by: Tag| sign(&self.me, 30000, "", vec![Tag::identifier("notify"), by]);
        vec![
            (
                "comment",
                "comment",
                vec![sign(
                    from,
                    1111,
                    "hi",
                    vec![tag(&["p", &me]), tag(&["P", &me])],
                )],
            ),
            (
                "reply",
                "comment",
                vec![sign(
                    from,
                    1111,
                    "hi",
                    vec![tag(&["p", &me]), tag(&["P", &someone])],
                )],
            ),
            (
                "mention in a video",
                "mention",
                vec![sign(
                    from,
                    34236,
                    "hi",
                    vec![tag(&["p", &me]), tag(&["d", &d])],
                )],
            ),
            (
                "mention in an article",
                "mention",
                vec![sign(
                    from,
                    30023,
                    "hi",
                    vec![tag(&["p", &me]), tag(&["d", &d])],
                )],
            ),
            (
                "new post from a creator bell",
                "newPost",
                vec![
                    bell(Tag::public_key(from.public_key())),
                    sign(from, 34236, "new", vec![tag(&["d", &d])]),
                ],
            ),
            (
                "new post from a series bell",
                "newPost",
                vec![
                    bell(tag(&["a", &series])),
                    sign(
                        from,
                        34236,
                        "new",
                        vec![
                            tag(&["d", &d]),
                            tag(&["a", &series, "", series::SERIES_TAG_MARKER]),
                        ],
                    ),
                ],
            ),
            (
                "like",
                "activityDigest",
                vec![sign(
                    from,
                    7,
                    "+",
                    vec![tag(&["p", &me]), tag(&["e", &post])],
                )],
            ),
            (
                "repost",
                "activityDigest",
                vec![sign(
                    from,
                    16,
                    "",
                    vec![tag(&["p", &me]), tag(&["e", &post])],
                )],
            ),
        ]
    }

    fn comment(&self, from: &Keys) -> Event {
        let me = self.me.public_key().to_hex();
        sign(
            from,
            1111,
            &rand_hex(),
            vec![tag(&["p", &me]), tag(&["P", &me])],
        )
    }

    fn reaction(&self, from: &Keys, kind: u16) -> Event {
        let me = self.me.public_key().to_hex();
        sign(
            from,
            kind,
            "+",
            vec![tag(&["p", &me]), tag(&["e", &rand_hex()])],
        )
    }

    /// Whether a comment from `from` reaches the owner right now. Clears the
    /// pacing state first, so only the list can stop it.
    async fn comment_arrives(&self, from: &Keys) -> bool {
        let me = self.me.public_key().to_hex();
        self.redis::<()>(&[
            "DEL",
            &format!("delivery_budget:{me}"),
            &format!("delivery_generations:{me}"),
        ])
        .await;
        let before = self.pushes().len();
        self.receive(vec![self.comment(from)]).await;
        self.pushes().len() > before
    }

    /// Every key naming the owner, with its type.
    async fn owner_keys(&self) -> BTreeSet<String> {
        self.redis::<Vec<String>>(&["KEYS", &format!("*{}*", self.me.public_key().to_hex())])
            .await
            .into_iter()
            .collect()
    }
}

async fn stored(events: &[Event]) -> MemoryDatabase {
    let database = MemoryDatabase::with_opts(MemoryDatabaseOptions {
        events: true,
        max_events: None,
    });
    for event in events {
        database.save_event(event).await.unwrap();
    }
    database
}

fn rand_hex() -> String {
    Keys::generate().public_key().to_hex()
}

#[tokio::test]
async fn nothing_a_muted_person_does_sends_a_push() {
    let count = Rig::new().await.actions(&Keys::generate()).len();
    for index in 0..count {
        let rig = Rig::new().await;
        let (label, _, events) = rig.actions(&rig.muted).swap_remove(index);
        rig.receive(vec![mute_list(&rig.me, &[&rig.muted], 60)])
            .await;
        rig.receive(events).await;
        rig.run_queued_pages().await;

        assert!(rig.pushes().is_empty(), "{label}: {:?}", rig.pushes());
        assert_eq!(rig.digest_group().await, None, "{label} was counted");
    }
}

/// The allowed path: an unrelated list changes nothing about what arrives.
#[tokio::test]
async fn everyone_else_still_reaches_someone_with_or_without_a_list() {
    let count = Rig::new().await.actions(&Keys::generate()).len();
    for index in 0..count {
        for with_list in [false, true] {
            let rig = Rig::new().await;
            let (label, expected, events) = rig.actions(&rig.friend).swap_remove(index);
            if with_list {
                rig.receive(vec![mute_list(&rig.me, &[&rig.muted], 60)])
                    .await;
            }
            rig.receive(events).await;
            rig.run_queued_pages().await;
            if expected == "activityDigest" {
                assert!(matches!(
                    rig.flush_digest().await.unwrap(),
                    FlushOutcome::Sent { .. }
                ));
            }

            let types: Vec<_> = rig.pushes().into_iter().map(|(kind, _)| kind).collect();
            assert_eq!(types, [expected], "{label}, with_list={with_list}");
        }
    }
}

/// The recipient's pacing is untouched, so the next push from a friend is not
/// the one that gets dropped.
#[tokio::test]
async fn a_skipped_event_leaves_the_allowance_for_someone_else() {
    let rig = Rig::new().await;
    rig.receive(vec![
        mute_list(&rig.me, &[&rig.muted], 60),
        sign(
            &rig.me,
            30000,
            "",
            vec![
                Tag::identifier("notify"),
                Tag::public_key(rig.muted.public_key()),
            ],
        ),
    ])
    .await;
    let before = rig.owner_keys().await;

    for (_, _, events) in rig.actions(&rig.muted) {
        // Leave the bells set above alone: only deliver what `muted` signed.
        rig.receive(
            events
                .into_iter()
                .filter(|event| event.pubkey == rig.muted.public_key())
                .collect(),
        )
        .await;
        rig.run_queued_pages().await;
    }

    // The visit markers are written for every registered recipient before any
    // check and spend nothing. No claim, rate marker, budget or digest may
    // appear.
    let left_behind: Vec<_> = rig
        .owner_keys()
        .await
        .difference(&before)
        .filter(|key| {
            !key.starts_with("notification_work_generation:")
                && !key.starts_with("notification_activity:")
        })
        .cloned()
        .collect();
    assert!(left_behind.is_empty(), "{left_behind:?}");

    rig.receive(vec![rig.comment(&rig.friend)]).await;
    assert_eq!(rig.pushes().len(), 1);
    assert!(rig.pushes()[0].1.contains("Friend"), "{:?}", rig.pushes());
}

#[tokio::test]
async fn a_mute_made_after_a_like_leaves_the_like_out_of_the_digest() {
    let rig = Rig::new().await;
    rig.receive(vec![
        rig.reaction(&rig.muted, 7),
        rig.reaction(&rig.muted, 7),
        rig.reaction(&rig.friend, 7),
        rig.reaction(&rig.muted, 16),
        mute_list(&rig.me, &[&rig.muted], 0),
    ])
    .await;

    assert!(matches!(
        rig.flush_digest().await.unwrap(),
        FlushOutcome::Sent { .. }
    ));
    let pushes = rig.pushes();
    assert_eq!(pushes.len(), 1);
    assert!(
        pushes[0].1.contains("1 like") && !pushes[0].1.contains("repost"),
        "only the friend's like is counted: {pushes:?}"
    );
}

#[tokio::test]
async fn a_digest_with_only_muted_people_is_dropped_without_spending_anything() {
    let rig = Rig::new().await;
    rig.receive(vec![
        rig.reaction(&rig.muted, 7),
        rig.reaction(&rig.muted, 16),
        mute_list(&rig.me, &[&rig.muted], 0),
    ])
    .await;

    assert!(matches!(
        rig.flush_digest().await.unwrap(),
        FlushOutcome::Suppressed {
            reason: "muted_people"
        }
    ));
    assert!(rig.pushes().is_empty());
    assert_eq!(rig.digest_group().await, None, "the group is finished");
    rig.receive(vec![rig.comment(&rig.friend)]).await;
    assert_eq!(rig.pushes().len(), 1, "the allowance is still there");
}

/// Groups buffered before this version did not record who acted. They still go
/// out, counting everyone.
#[tokio::test]
async fn a_digest_buffered_by_an_older_version_still_goes_out() {
    let rig = Rig::new().await;
    rig.receive(vec![rig.reaction(&rig.friend, 7)]).await;
    let key = format!(
        "{}{}",
        coalesce::GROUP_PREFIX,
        rig.digest_group().await.unwrap()
    );
    let fields: Vec<String> = rig.redis(&["HKEYS", &key]).await;
    let action = fields.iter().find(|f| f.starts_with("action:")).unwrap();
    rig.redis::<()>(&["HSET", &key, action, "1"]).await;
    rig.receive(vec![mute_list(&rig.me, &[&rig.muted], 0)])
        .await;

    rig.flush_digest().await.unwrap();
    assert!(rig.pushes()[0].1.contains("1 like"), "{:?}", rig.pushes());
}

/// With an immediate budget configured, likes are summarized per post instead,
/// and the summary names whoever came first.
#[tokio::test]
async fn a_per_post_summary_never_names_a_muted_person() {
    for mute_the_first in [true, false] {
        let mut rig = Rig::new().await;
        let state = Arc::get_mut(&mut rig.state).unwrap();
        state.settings.service.coalesce_immediate_limit = 1;
        // Everything is over the daily cap, so even the first like is buffered.
        state.settings.service.recipient_daily_cap = 0;
        let me = rig.me.public_key().to_hex();
        let post = rand_hex();
        let like = |from: &Keys| sign(from, 7, "+", vec![tag(&["p", &me]), tag(&["e", &post])]);
        let other = Keys::generate();
        let muted = if mute_the_first { &rig.muted } else { &other };
        rig.receive(vec![
            like(&rig.muted),
            like(&rig.friend),
            mute_list(&rig.me, &[muted], 0),
        ])
        .await;
        Arc::get_mut(&mut rig.state)
            .unwrap()
            .settings
            .service
            .recipient_daily_cap = 10;

        let outcome = rig.flush_digest().await.unwrap();
        if mute_the_first {
            assert!(matches!(
                outcome,
                FlushOutcome::Suppressed {
                    reason: "muted_people"
                }
            ));
            assert!(rig.pushes().is_empty());
        } else {
            assert!(rig.pushes()[0].1.contains("Muted"), "{:?}", rig.pushes());
        }
    }
}

#[tokio::test]
async fn a_mute_made_while_a_new_post_is_queued_is_respected() {
    let rig = Rig::new().await;
    let other = Keys::generate();
    rig.register(&other).await;
    let bell = |by: &Keys| {
        sign(
            by,
            30000,
            "",
            vec![
                Tag::identifier("notify"),
                Tag::public_key(rig.muted.public_key()),
            ],
        )
    };
    rig.receive(vec![
        bell(&rig.me),
        bell(&other),
        sign(&rig.muted, 34236, "new", vec![tag(&["d", &rand_hex()])]),
        mute_list(&rig.me, &[&rig.muted], 0),
    ])
    .await;
    assert!(rig.pushes().is_empty(), "still queued");

    rig.run_queued_pages().await;

    let devices: Vec<_> = rig
        .fcm
        .get_sent_messages()
        .into_iter()
        .map(|(device, _)| device)
        .collect();
    assert_eq!(
        devices,
        [format!("mute-list-device-{}", other.public_key().to_hex())],
        "only the person who did not mute the creator hears about the post"
    );
}

#[tokio::test]
async fn a_newer_list_replaces_the_old_one_and_an_empty_one_clears_it() {
    let rig = Rig::new().await;
    let third = Keys::generate();

    rig.receive(vec![mute_list(&rig.me, &[&rig.muted, &third], 60)])
        .await;
    assert!(!rig.comment_arrives(&rig.muted).await);
    assert!(!rig.comment_arrives(&third).await);

    rig.receive(vec![mute_list(&rig.me, &[&third], 50)]).await;
    assert!(rig.comment_arrives(&rig.muted).await, "unmuted");
    assert!(!rig.comment_arrives(&third).await, "still muted");

    rig.receive(vec![mute_list(&rig.me, &[], 40)]).await;
    assert!(rig.comment_arrives(&third).await, "an empty list clears it");
}

#[tokio::test]
async fn an_older_or_replayed_list_never_wins() {
    let rig = Rig::new().await;
    let first = mute_list(&rig.me, &[&rig.muted], 60);
    let cleared = mute_list(&rig.me, &[], 50);

    rig.receive(vec![first.clone(), cleared.clone()]).await;
    rig.receive(vec![first.clone()]).await;
    rig.receive_as(EventContext::Historical, vec![first]).await;
    assert!(rig.comment_arrives(&rig.muted).await, "the unmute stands");

    rig.receive(vec![mute_list(&rig.me, &[&rig.muted], 40), cleared])
        .await;
    assert!(!rig.comment_arrives(&rig.muted).await, "the mute stands");
}

/// Startup replays the current list, which repairs one that Redis lost even
/// when its ordering stamp survived.
#[tokio::test]
async fn replaying_the_current_list_restores_a_lost_one() {
    let rig = Rig::new().await;
    let list = mute_list(&rig.me, &[&rig.muted], 60);
    rig.receive(vec![list.clone()]).await;
    let key = format!("mute_list:{}", rig.me.public_key().to_hex());
    assert_eq!(rig.redis::<u8>(&["DEL", &key]).await, 1);

    rig.receive(vec![list]).await;
    assert!(!rig.comment_arrives(&rig.muted).await);
}

/// NIP-01: "In case of replaceable events with the same timestamp, the event
/// with the lowest id (first in lexical order) should be retained".
#[tokio::test]
async fn lists_from_the_same_second_resolve_to_the_lowest_id() {
    for lowest_first in [true, false] {
        for lowest_mutes in [true, false] {
            let rig = Rig::new().await;
            let at = Timestamp::now() - 60;
            let list = |people: &[&Keys]| {
                EventBuilder::new(Kind::from(10000), "")
                    .tags(people.iter().map(|p| Tag::public_key(p.public_key())))
                    .tag(tag(&["t", &rand_hex()]))
                    .custom_created_at(at)
                    .sign_with_keys(&rig.me)
                    .unwrap()
            };
            let (low, high) = loop {
                let (muting, clearing) = (list(&[&rig.muted]), list(&[]));
                if (muting.id < clearing.id) == lowest_mutes {
                    break if lowest_mutes {
                        (muting, clearing)
                    } else {
                        (clearing, muting)
                    };
                }
            };
            rig.receive(if lowest_first {
                vec![low, high]
            } else {
                vec![high, low]
            })
            .await;

            assert_eq!(
                rig.comment_arrives(&rig.muted).await,
                !lowest_mutes,
                "lowest_first={lowest_first} lowest_mutes={lowest_mutes}"
            );
        }
    }
}

#[tokio::test]
async fn only_the_recipients_own_list_counts() {
    let rig = Rig::new().await;
    // Someone else's list, tagged at the owner, and the muted person's own.
    let mut tags = vec![tag(&["p", &rig.friend.public_key().to_hex()])];
    tags.push(tag(&["p", &rig.me.public_key().to_hex()]));
    rig.receive(vec![
        sign(&Keys::generate(), 10000, "", tags),
        mute_list(&rig.muted, &[&rig.me, &rig.friend], 0),
    ])
    .await;

    assert!(rig.comment_arrives(&rig.friend).await);
    assert!(rig.comment_arrives(&rig.muted).await);
}

/// An old list is still the current one, and startup replays it from history.
#[tokio::test]
async fn a_list_from_last_year_is_loaded_from_history() {
    let rig = Rig::new().await;
    rig.receive_as(
        EventContext::Historical,
        vec![mute_list(&rig.me, &[&rig.muted], 365 * 24 * 60 * 60)],
    )
    .await;
    assert!(!rig.comment_arrives(&rig.muted).await);
}

/// The list does not depend on a device being registered first.
#[tokio::test]
async fn someone_who_registers_after_muting_is_covered() {
    let rig = Rig::new().await;
    let late = Keys::generate();
    rig.receive(vec![mute_list(&late, &[&rig.muted], 60)]).await;
    rig.register(&late).await;
    let hex = late.public_key().to_hex();
    let comment = |from: &Keys| sign(from, 1111, "hi", vec![tag(&["p", &hex]), tag(&["P", &hex])]);

    rig.receive(vec![comment(&rig.muted)]).await;
    assert!(rig.pushes().is_empty());
    rig.receive(vec![comment(&rig.friend)]).await;
    assert_eq!(rig.pushes().len(), 1);
}

/// Notices from Divine are not one person acting on another: no list can stop
/// them, not even one that names the account that signs them.
#[tokio::test]
async fn moderation_notices_and_report_outcomes_ignore_the_list() {
    let rig = Rig::new().await;
    let service = Keys::generate();
    let hex = rig.me.public_key().to_hex();
    rig.redis::<()>(&[
        "SET",
        &format!("user_preferences:{hex}"),
        r#"{"kinds":[1059]}"#,
    ])
    .await;
    let device = format!("mute-list-device-{hex}");
    rig.redis::<()>(&["HSET", "token_dm_routing_owners", &device, &hex])
        .await;
    rig.receive(vec![mute_list(&rig.me, &[&service, &rig.me], 60)])
        .await;

    for kind in [
        DirectMessageKind::ModerationNotice,
        DirectMessageKind::ReportOutcome,
        DirectMessageKind::CreatorRecap,
    ] {
        let notice = sign(&service, 1059, &rand_hex(), vec![]);
        let before = rig.pushes().len();
        send_direct_message_notification(
            &rig.state,
            notice.id,
            &rig.me.public_key(),
            kind,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(rig.pushes().len(), before + 1);
    }
}

/// An unreadable list holds the push back, like an unreadable preference,
/// and takes nothing that would stop a later attempt.
#[tokio::test]
async fn an_unreadable_list_sends_nothing_and_stays_retryable() {
    let rig = Rig::new().await;
    let key = format!("mute_list:{}", rig.me.public_key().to_hex());
    rig.receive(vec![rig.reaction(&rig.friend, 7)]).await;
    rig.redis::<()>(&["SET", &key, "not a set"]).await;

    let comment = rig.comment(&rig.friend);
    rig.receive(vec![comment.clone()]).await;
    assert!(rig.pushes().is_empty());
    assert!(rig.flush_digest().await.is_err(), "the digest is retried");

    rig.redis::<()>(&["DEL", &key]).await;
    rig.receive(vec![comment]).await;
    assert_eq!(rig.pushes().len(), 1, "nothing was claimed or spent");
}

/// A queued new post waits out an unreadable list instead of being lost.
#[tokio::test]
async fn a_queued_new_post_is_retried_after_an_unreadable_list() {
    let rig = Rig::new().await;
    let key = format!("mute_list:{}", rig.me.public_key().to_hex());
    rig.redis::<()>(&["SET", &key, "not a set"]).await;
    let (_, _, events) = rig.actions(&rig.friend).swap_remove(4);
    rig.receive(events).await;
    rig.run_queued_pages().await;
    assert!(rig.pushes().is_empty());

    rig.redis::<()>(&["DEL", &key]).await;
    let queue = "new_post_fanout_jobs";
    for job in rig
        .redis::<Vec<String>>(&["ZRANGE", queue, "0", "-1"])
        .await
    {
        rig.redis::<()>(&["ZADD", queue, "0", &job]).await;
    }
    rig.run_queued_pages().await;
    assert_eq!(rig.pushes().len(), 1);
    assert_eq!(rig.pushes()[0].0, "newPost");
}

#[tokio::test]
async fn a_huge_list_keeps_its_newest_entries() {
    let rig = Rig::new().await;
    // NIP-51 appends new entries at the end, so the end is the newest.
    let mut tags: Vec<_> = (0..2_500).map(|_| tag(&["p", &rand_hex()])).collect();
    let oldest = mute_list::actor_hash(tags[0].content().unwrap());
    let newest = mute_list::actor_hash(&rig.muted.public_key().to_hex());
    tags.push(tag(&["p", "not a pubkey"]));
    tags.push(tag(&["p", &rig.muted.public_key().to_hex()]));
    rig.receive(vec![sign(&rig.me, 10000, "", tags)]).await;

    let key = format!("mute_list:{}", rig.me.public_key().to_hex());
    assert_eq!(rig.redis::<usize>(&["SCARD", &key]).await, 2_000);
    assert!(!rig.redis::<bool>(&["SISMEMBER", &key, &oldest]).await);
    assert!(rig.redis::<bool>(&["SISMEMBER", &key, &newest]).await);
    assert!(!rig.comment_arrives(&rig.muted).await);
}

#[tokio::test]
async fn deleting_an_account_removes_its_list_and_keeps_a_newer_one() {
    let _gate = redis_store::PURGE_GATE_TEST_LOCK.lock().await;
    let rig = Rig::new().await;
    let me = rig.me.public_key();
    let keys = [
        format!("mute_list:{}", me.to_hex()),
        format!("mute_list_ts:{}", me.to_hex()),
    ];
    let vanish = |age: u64| {
        EventBuilder::new(Kind::from(62), "")
            .tag(tag(&["relay", "ALL_RELAYS"]))
            .custom_created_at(Timestamp::now() - age)
            .sign_with_keys(&rig.me)
            .unwrap()
    };
    let old = mute_list(&rig.me, &[&rig.muted], 600);

    rig.receive(vec![old.clone()]).await;
    assert_eq!(rig.redis::<u8>(&["EXISTS", &keys[0], &keys[1]]).await, 2);
    rig.receive(vec![vanish(300)]).await;
    assert_eq!(rig.redis::<u8>(&["EXISTS", &keys[0], &keys[1]]).await, 0);

    // A relay replaying the deleted account's history cannot bring it back.
    rig.receive_as(EventContext::Historical, vec![old]).await;
    assert_eq!(rig.redis::<u8>(&["EXISTS", &keys[0], &keys[1]]).await, 0);

    // Nor can a list from the very second of the deletion.
    let deleted_at: u64 = rig
        .redis(&["GET", &redis_store::account_purge_tombstone_key(&me)])
        .await;
    let same_second = EventBuilder::new(Kind::from(10000), "")
        .tag(Tag::public_key(rig.muted.public_key()))
        .custom_created_at(Timestamp::from(deleted_at))
        .sign_with_keys(&rig.me)
        .unwrap();
    rig.receive(vec![same_second]).await;
    assert_eq!(rig.redis::<u8>(&["EXISTS", &keys[0], &keys[1]]).await, 0);

    // A list published after the deletion is the account in use again, and a
    // deletion that arrives late leaves it alone.
    for key in [
        redis_store::account_purge_tombstone_key(&me),
        redis_store::account_purge_vanish_at_key(&me),
    ] {
        rig.redis::<()>(&["DEL", &key]).await;
    }
    rig.receive(vec![mute_list(&rig.me, &[&rig.muted], 100), vanish(200)])
        .await;
    assert_eq!(rig.redis::<u8>(&["EXISTS", &keys[0], &keys[1]]).await, 2);
}

#[derive(Clone, Default)]
struct Captured(Arc<std::sync::Mutex<Vec<u8>>>);

impl Captured {
    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }

    /// Record everything logged on this thread, at every level. The caller
    /// keeps a second dispatcher alive so that parallel tests cannot switch
    /// callsites off.
    fn capture(&self) -> tracing::subscriber::DefaultGuard {
        let writer = self.clone();
        tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_max_level(tracing::Level::TRACE)
                .with_ansi(false)
                .with_writer(move || writer.clone())
                .finish(),
        )
    }

    /// The lines this service wrote, as opposed to its relay client.
    fn service_lines(&self) -> Vec<String> {
        self.text()
            .lines()
            .filter(|line| line.contains(" divine_push_service::"))
            .map(str::to_string)
            .collect()
    }
}

impl std::io::Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The list is public on the relay, but who it silences is not something this
/// service repeats: no log line may pair the two people or name a listed one.
#[test]
fn logs_and_metrics_do_not_say_who_muted_whom() {
    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let metrics_handle = recorder.handle();
    let captured = Captured::default();
    let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    let _logs = captured.capture();
    let _metrics = metrics::set_default_local_recorder(&recorder);

    let (me, muted, skipped) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let rig = Rig::new().await;
            let mut skipped = HashMap::new();
            rig.receive(vec![rig.reaction(&rig.muted, 7)]).await;
            rig.receive(vec![
                mute_list(&rig.me, &[&rig.muted], 60),
                mute_list(&rig.me, &[&rig.muted], 90),
            ])
            .await;
            captured.0.lock().unwrap().clear();
            for (label, _, events) in rig.actions(&rig.muted) {
                for event in events {
                    if event.pubkey == rig.muted.public_key() {
                        skipped.insert(event.id.to_hex(), label);
                        rig.receive(vec![event]).await;
                    }
                }
            }
            rig.run_queued_pages().await;
            rig.flush_digest().await.unwrap();
            // An update and a write that fails.
            rig.receive(vec![mute_list(&rig.me, &[&rig.muted, &rig.friend], 30)])
                .await;
            let key = format!("mute_list:{}", rig.me.public_key().to_hex());
            rig.redis::<()>(&["SET", &key, "not a set"]).await;
            rig.receive(vec![mute_list(&rig.me, &[&rig.muted], 20)])
                .await;
            (rig.me.public_key(), rig.muted.public_key(), skipped)
        });

    let logs = captured.text();
    assert!(
        logs.contains("Event handler received event"),
        "capture works"
    );
    let rendered = metrics_handle.render();
    assert!(
        rendered.contains(r#"outcome="muted""#),
        "skips are counted without naming anyone: {rendered}"
    );
    let names = |text: &str, key: &PublicKey| {
        text.contains(&key.to_hex()) || text.contains(&key.to_bech32().unwrap())
    };
    assert!(!names(&rendered, &me) && !names(&rendered, &muted));
    for line in logs.lines() {
        assert!(!(names(line, &me) && names(line, &muted)), "{line}");
        // An event id leads to its author, so a line that says a push was
        // muted must carry neither the event nor the person.
        if line.to_lowercase().contains("mute") {
            assert!(!names(line, &muted), "{line}");
            assert!(
                !skipped.keys().any(|event_id| line.contains(event_id)),
                "{line}"
            );
        }
    }
}

/// A digest's group id names its owner, and other lines tie each event to that
/// group. So the worker never says that a group was dropped over a mute.
#[tokio::test]
async fn the_digest_worker_does_not_log_that_a_digest_was_muted() {
    let captured = Captured::default();
    let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    let _logs = captured.capture();
    let rig = Rig::new().await;
    let run_worker = async || {
        let group_id = rig.digest_group().await.expect("a buffered digest");
        captured.0.lock().unwrap().clear();
        let key = format!("{}{group_id}", coalesce::GROUP_PREFIX);
        rig.redis::<()>(&["HSET", &key, "due", "0"]).await;
        rig.redis::<()>(&["ZADD", coalesce::DUE_KEY, "0", &group_id])
            .await;
        let token = CancellationToken::new();
        let worker = tokio::spawn(coalesce::run_coalesce_flush(
            rig.state.clone(),
            token.clone(),
        ));
        for _ in 0..100 {
            if rig.digest_group().await.is_none() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        token.cancel();
        worker.await.unwrap().unwrap();
        assert_eq!(rig.digest_group().await, None, "the group is finished");
        captured
            .text()
            .lines()
            .filter(|line| line.contains(&group_id))
            .map(str::to_string)
            .collect::<Vec<_>>()
    };

    rig.receive(vec![rig.reaction(&rig.friend, 7)]).await;
    let lines = run_worker().await;
    assert!(
        lines.iter().any(|line| line.contains("flush finished")),
        "an ordinary digest is logged: {lines:?}"
    );

    rig.receive(vec![
        rig.reaction(&rig.muted, 7),
        mute_list(&rig.me, &[&rig.muted], 0),
    ])
    .await;
    let lines = run_worker().await;
    assert!(lines.is_empty(), "{lines:?}");
}

/// Startup stores mute lists itself instead of queueing them. One that cannot
/// be stored costs nobody else theirs, and bell lists still go through the
/// queue.
#[tokio::test]
async fn startup_stores_mute_lists_without_queueing_them() {
    let captured = Captured::default();
    let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    let _logs = captured.capture();
    let mut rig = Rig::new().await;
    let quiet = Keys::generate();

    let owners: Vec<Keys> = (0..130).map(|_| Keys::generate()).collect();
    let mut stored: Vec<Event> = owners
        .iter()
        .zip(100..)
        .map(|(owner, age)| mute_list(owner, &[&quiet], age))
        .collect();
    // The first list the walk meets is the one that cannot be stored.
    let broken = format!("mute_list:{}", owners[0].public_key().to_hex());
    rig.redis::<()>(&["SET", &broken, "not a set"]).await;
    let broken_list = stored[0].id.to_hex();
    let bells: Vec<Event> = (0..3)
        .map(|_| {
            sign(
                &Keys::generate(),
                30000,
                "",
                vec![Tag::identifier("notify"), tag(&["p", &rand_hex()])],
            )
        })
        .collect();
    stored.extend(bells.clone());
    let relay = rig.serve(&stored).await;

    // The queue only has room for the bell lists.
    let queued = rig.load_history(&captured, bells.len()).await;
    relay.shutdown();
    let queued: BTreeSet<_> = queued.iter().map(|event| event.id).collect();
    assert_eq!(queued, bells.iter().map(|bell| bell.id).collect());

    let person = quiet.public_key();
    for owner in &owners[1..] {
        assert!(
            mute_list::is_muted(&rig.state.redis_pool, &owner.public_key(), &person)
                .await
                .unwrap()
        );
    }

    let logs = captured.service_lines();
    let about_the_broken_one: Vec<_> = logs
        .iter()
        .filter(|line| line.contains(&broken_list))
        .collect();
    assert!(
        matches!(about_the_broken_one[..], [line] if line.contains("ERROR")),
        "{about_the_broken_one:?}"
    );
    assert!(
        logs.iter()
            .any(|line| line.contains("list=\"mute\" count=100")),
        "mute lists are fetched at most 100 at a time"
    );
    for line in &logs {
        assert!(!line.contains(&person.to_hex()), "{line}");
    }
}

/// What startup loads from history: a mute list naming `quiet`, a bell list and
/// an account deletion, each from someone new.
fn history(quiet: &Keys, at: Timestamp) -> [Event; 3] {
    [
        (10000, vec![Tag::public_key(quiet.public_key())]),
        (
            30000,
            vec![Tag::identifier("notify"), tag(&["p", &rand_hex()])],
        ),
        (62, vec![tag(&["relay", "ALL_RELAYS"])]),
    ]
    .map(|(kind, tags)| {
        EventBuilder::new(Kind::from(kind), "")
            .tags(tags)
            .custom_created_at(at)
            .sign_with_keys(&Keys::generate())
            .unwrap()
    })
}

/// Many events can share one second. Loading history carries on to the older
/// ones, for everything loaded at startup, and says which second it may not
/// have read in full.
#[tokio::test]
async fn loading_history_continues_past_a_busy_second() {
    const PAGE: usize = 3;
    for shared in [PAGE, PAGE + 2] {
        let captured = Captured::default();
        let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
        let _logs = captured.capture();
        let mut rig = Rig::new().await;
        let service = &mut Arc::get_mut(&mut rig.state).unwrap().settings.service;
        service.notify_list_history_limit = PAGE;
        service.account_deletion_history_limit = PAGE;

        let quiet = Keys::generate();
        let busy = Timestamp::now() - 2 * 60 * 60;
        let newer: Vec<Event> = (1..=2).flat_map(|s| history(&quiet, busy + s)).collect();
        let inside: Vec<Event> = (0..shared).flat_map(|_| history(&quiet, busy)).collect();
        let older: Vec<Event> = (1..=7).flat_map(|s| history(&quiet, busy - s)).collect();
        let everything = [newer.clone(), inside.clone(), older.clone()].concat();
        let relay = rig.serve(&everything).await;
        let queued = rig.load_history(&captured, everything.len()).await;
        relay.shutdown();

        // Only what shares the busy second may be missed, and only when it
        // holds more than one page.
        let mut expected = [newer, older].concat();
        if shared == PAGE {
            expected.extend(inside);
        }
        let mut missing = Vec::new();
        for event in expected {
            let loaded = if event.kind.as_u16() == 10000 {
                let (pool, person) = (&rig.state.redis_pool, quiet.public_key());
                mute_list::is_muted(pool, &event.pubkey, &person)
                    .await
                    .unwrap()
            } else {
                queued.contains(&event)
            };
            if !loaded {
                missing.push((event.kind.as_u16(), event.created_at.as_secs()));
            }
        }
        assert!(
            missing.is_empty(),
            "{shared} in {busy}, missing {missing:?}"
        );

        let warnings: Vec<String> = captured
            .service_lines()
            .into_iter()
            .filter(|line| line.contains("WARN") && line.contains(&busy.as_secs().to_string()))
            .collect();
        for walk in ["list=\"mute\"", "list=\"notify\"", "vanish"] {
            assert!(
                warnings.iter().any(|line| line.contains(walk)),
                "{shared} in one second, no {walk} warning in {warnings:?}"
            );
        }
    }
}

/// A relay store that answers every query as if it had no `until`.
#[derive(Debug)]
struct IgnoresUntil {
    stored: MemoryDatabase,
    stepped_queries: Arc<std::sync::Mutex<Vec<Filter>>>,
}

impl NostrDatabase for IgnoresUntil {
    fn backend(&self) -> Backend {
        self.stored.backend()
    }

    fn save_event<'a>(
        &'a self,
        event: &'a Event,
    ) -> BoxedFuture<'a, Result<SaveEventStatus, DatabaseError>> {
        self.stored.save_event(event)
    }

    fn check_id<'a>(
        &'a self,
        event_id: &'a EventId,
    ) -> BoxedFuture<'a, Result<DatabaseEventStatus, DatabaseError>> {
        self.stored.check_id(event_id)
    }

    fn event_by_id<'a>(
        &'a self,
        event_id: &'a EventId,
    ) -> BoxedFuture<'a, Result<Option<Event>, DatabaseError>> {
        self.stored.event_by_id(event_id)
    }

    fn count(&self, filter: Filter) -> BoxedFuture<'_, Result<usize, DatabaseError>> {
        self.stored.count(filter)
    }

    fn query(&self, mut filter: Filter) -> BoxedFuture<'_, Result<Events, DatabaseError>> {
        if filter.until.is_some() {
            self.stepped_queries.lock().unwrap().push(filter.clone());
            filter.until = None;
        }
        self.stored.query(filter)
    }

    fn delete(&self, filter: Filter) -> BoxedFuture<'_, Result<(), DatabaseError>> {
        self.stored.delete(filter)
    }

    fn wipe(&self) -> BoxedFuture<'_, Result<(), DatabaseError>> {
        self.stored.wipe()
    }
}

/// A relay that keeps sending the same events however far back it is asked to
/// go does not keep the service loading.
#[tokio::test]
async fn loading_history_ends_when_the_relay_never_goes_back() {
    let captured = Captured::default();
    let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    let _logs = captured.capture();
    let mut rig = Rig::new().await;
    let at = Timestamp::now() - 2 * 60 * 60;
    let events: Vec<Event> = (0..3)
        .flat_map(|_| history(&Keys::generate(), at))
        .collect();
    let stepped_queries = Arc::default();
    let relay = rig
        .serve_from(IgnoresUntil {
            stored: stored(&events).await,
            stepped_queries: Arc::clone(&stepped_queries),
        })
        .await;
    let queued = rig.load_history(&captured, events.len()).await;
    relay.shutdown();

    // Nothing is queued twice: three bell lists and three deletions.
    assert_eq!(queued.len(), 6);
    let stepped_queries = stepped_queries.lock().unwrap();
    for kind in [10000, 30000, 62].map(Kind::from) {
        let asked = stepped_queries
            .iter()
            .filter(|filter| filter.kinds.as_ref().is_some_and(|k| k.contains(&kind)))
            .count();
        assert_eq!(asked, 2, "{kind}: once at the second and once below it");
    }
}

/// Startup and live delivery against a real relay, with logging at its most
/// verbose: the lists arrive, take effect, and leave no trace of who is on
/// them in what this service writes.
#[tokio::test]
async fn lists_load_from_a_relay_at_startup_and_live_without_being_logged() {
    let captured = Captured::default();
    let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    let _logs = captured.capture();

    let mut rig = Rig::new().await;
    // Two people who do nothing themselves, so any mention of them in the logs
    // can only have come from a list.
    let (quiet, quieter) = (Keys::generate(), Keys::generate());
    let year = 365 * 24 * 60 * 60;
    // More lists than one page holds, the owner's being the oldest.
    let mut lists: Vec<Event> = (1..=4)
        .map(|age| mute_list(&Keys::generate(), &[&quiet], year - age * 60))
        .collect();
    lists.push(mute_list(&rig.me, &[&rig.muted, &quiet], year));
    let relay = rig.serve(&lists).await;
    let url = relay.url().await;

    let state = Arc::get_mut(&mut rig.state).unwrap();
    state.settings.service.notify_list_history_limit = 2;
    // Pacing is covered above; here every allowed comment should arrive.
    state.settings.service.delivery.min_interval_secs = 0;
    state.settings.service.delivery.absence_cap = 100;

    let token = CancellationToken::new();
    let (tx, rx) = tokio::sync::mpsc::channel(64);
    let listener = {
        let (state, token) = (rig.state.clone(), token.clone());
        tokio::spawn(async move {
            crate::nostr_listener::NostrListener::new(state)
                .run(tx, token)
                .await
        })
    };
    let handler = tokio::spawn(run(rig.state.clone(), rx, token.clone()));
    let phone = Client::default();
    phone.add_relay(&url).await.unwrap();
    phone.connect().await;
    phone.wait_for_connection(Duration::from_secs(5)).await;

    // Send a comment and wait until it arrives. Events sent before it on the
    // same live subscription have been handled by then.
    let arrives = async |from: &Keys| {
        let comment = rig.comment(from);
        phone.send_event(&comment).await.unwrap();
        for _ in 0..100 {
            if rig.pushed(&comment) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("the comment did not arrive");
    };
    arrives(&rig.friend).await;

    // The startup load.
    let skipped = rig.comment(&rig.muted);
    phone.send_event(&skipped).await.unwrap();
    arrives(&rig.friend).await;
    assert!(!rig.pushed(&skipped), "muted before the service started");

    // A live update: the first person is unmuted and the friend muted.
    let update = mute_list(&rig.me, &[&rig.friend, &quiet, &quieter], 0);
    phone.send_event(&update).await.unwrap();
    let skipped = rig.comment(&rig.friend);
    phone.send_event(&skipped).await.unwrap();
    arrives(&rig.muted).await;
    assert!(!rig.pushed(&skipped), "muted while the service runs");

    token.cancel();
    listener.await.unwrap().unwrap();
    handler.await.unwrap().unwrap();
    relay.shutdown();

    let logs = captured.service_lines();
    assert!(!logs.is_empty(), "capture works");
    for line in logs {
        for person in [&quiet, &quieter] {
            assert!(!line.contains(&person.public_key().to_hex()), "{line}");
        }
    }
}

#[tokio::test]
async fn instant_delivery_sends_nothing_a_muted_person_does() {
    let rig = Rig::new().await;
    rig.choose(preferences::DeliveryMode::Instant).await;
    rig.receive(vec![mute_list(&rig.me, &[&rig.muted], 60)])
        .await;
    for (action, _, events) in rig.actions(&rig.muted) {
        rig.receive(events).await;
        rig.run_queued_pages().await;
        assert_eq!(rig.pushes(), vec![], "{action}");
    }
    for kind in [7, 16] {
        let before = rig.pushes().len();
        rig.receive(vec![rig.reaction(&rig.friend, kind)]).await;
        let pushes = rig.pushes();
        assert_eq!(pushes.len(), before + 1, "kind {kind}: {pushes:?}");
    }
}

#[tokio::test]
async fn instant_delivery_keeps_the_hourly_cap_for_everyone_else() {
    let rig = Rig::new().await;
    rig.choose(preferences::DeliveryMode::Instant).await;
    rig.receive(vec![mute_list(&rig.me, &[&rig.muted], 60)])
        .await;
    for _ in 0..8 {
        rig.receive(vec![
            rig.reaction(&rig.muted, 7),
            rig.reaction(&rig.muted, 16),
            rig.comment(&rig.muted),
        ])
        .await;
    }
    assert_eq!(rig.pushes(), vec![]);
    let comments: Vec<Event> = (0..6).map(|_| rig.comment(&rig.friend)).collect();
    rig.receive(comments.clone()).await;

    assert_eq!(rig.pushes().len(), 5, "five an hour, all from the friend");
}
