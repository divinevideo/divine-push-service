//! Skips like, repost and comment pushes about content its owner deleted.
//!
//! A video stays reachable after its owner deletes it: a viewer may still have
//! it on screen, and a relay that never received the deletion keeps serving
//! it. A reaction to it would still tell the owner "someone liked your video"
//! about a video they deleted (divine-mobile#6210). Before notifying, the
//! handler asks the relay for the owner's NIP-09 deletion of the target.

use std::time::Duration;

use nostr_sdk::prelude::*;
use tracing::warn;

/// How long each relay read of the deletion lookup may wait. A lookup that
/// also needs the revision read can take twice as long.
pub const DELETION_LOOKUP_TIMEOUT: Duration = Duration::from_secs(3);

/// The content a like, repost or comment notification is about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContentTarget {
    /// The event id the interaction names, when available.
    pub id: Option<EventId>,
    /// The addressable coordinate (`kind:pubkey:d`) the interaction names, if any.
    pub address: Option<String>,
    /// Whoever published the target, and so the only account whose deletion counts.
    pub owner: PublicKey,
}

/// The target of a like (kind 7), repost (kind 16) or comment (kind 1111).
///
/// Likes and reposts name their target with `e`, `a` and `p`, and the last of
/// each is read. NIP-25 asks that of a reaction's `e` and `p`; reading the
/// last `a`, and reposts, the same way follows from it. A comment's target is its NIP-22 root
/// (`E`, `A`, `P`), so a reply to a comment under a deleted video counts too.
/// NIP-22 also allows an address-only root. For a top-level comment whose
/// parent names that same address, its lowercase `e` identifies the revision.
/// Returns `None` for other kinds, or when the event names no target or owner.
pub fn content_target(event: &Event) -> Option<ContentTarget> {
    let uppercase = match event.kind.as_u16() {
        7 | 16 => false,
        1111 => true,
        _ => return None,
    };
    let last = |letter: Alphabet, uppercase: bool| {
        let kind = TagKind::single_letter(letter, uppercase);
        event
            .tags
            .iter()
            .filter(|tag| tag.kind() == kind)
            .filter_map(|tag| tag.content())
            .last()
    };
    let owner = PublicKey::from_hex(last(Alphabet::P, uppercase)?).ok()?;
    let address = last(Alphabet::A, uppercase).filter(|address| {
        Coordinate::from_kpi_format(address).is_ok_and(|coordinate| coordinate.public_key == owner)
    });
    let id = last(Alphabet::E, uppercase)
        .or_else(|| {
            // The parent id is the root revision only when both addresses
            // agree. For a nested reply it identifies a different event.
            if uppercase && address.is_some() && last(Alphabet::A, false) == address {
                last(Alphabet::E, false)
            } else {
                None
            }
        })
        .and_then(|id| EventId::from_hex(id).ok());
    if id.is_none() && address.is_none() {
        return None;
    }
    Some(ContentTarget {
        id,
        address: address.map(str::to_owned),
        owner,
    })
}

/// Whether one of `deletions` is the owner's NIP-09 deletion of `target`.
///
/// A deletion counts only when the owner signed it (NIP-09: a deletion by
/// anyone else is ignored) and it names the target's id or its address.
pub fn is_deleted_by_owner(target: &ContentTarget, deletions: &[Event]) -> bool {
    deletions
        .iter()
        .any(|deletion| is_owners_deletion_of(target, deletion))
}

/// Whether `deletion` is the owner's verified deletion naming `target`'s id or address.
fn is_owners_deletion_of(target: &ContentTarget, deletion: &Event) -> bool {
    let id = target.id.map(|id| id.to_hex());
    deletion.kind == Kind::EventDeletion
        && deletion.pubkey == target.owner
        && deletion.tags.iter().any(|tag| {
            let value = tag.content();
            (tag.kind() == TagKind::e() && id.is_some() && value == id.as_deref())
                || (tag.kind() == TagKind::single_letter(Alphabet::A, false)
                    && target.address.is_some()
                    && value == target.address.as_deref())
        })
        // The SDK can skip verification for previously seen event ids.
        // Verify the actual returned deletion before suppressing a push.
        && deletion.verify().is_ok()
}

/// Whether an address deletion covers the revision the revision read returned:
/// the one the interaction names, or, when it names none, the newest at the
/// address.
///
/// NIP-09 limits an `a` deletion to the revisions published up to its
/// `created_at`. Divine derives a video's `d` tag from its file, so posting
/// the same file again after deleting it reuses the address: that later
/// revision is live, and interactions with it must still notify the owner,
/// while a late interaction with the deleted revision must not. No revision
/// at all lets the deletion stand: for the newest-revision read it means
/// nothing at the address outlived the deletion; for a read by id it means the
/// relay does not serve that revision, because the deletion hides it, it was
/// replaced (on a relay that drops replaced revisions), or it is not stored yet.
fn covers_revision(deletion: &Event, revisions: &[Event]) -> bool {
    revisions
        .iter()
        .all(|revision| revision.created_at <= deletion.created_at)
}

/// The kind and `d` identifier an address names. Unlike
/// `Coordinate::from_kpi_format`, keeps an identifier that contains `:`.
fn kind_and_identifier(address: &str) -> Option<(Kind, &str)> {
    let mut parts = address.splitn(3, ':');
    let kind = parts.next()?.parse::<u16>().ok().map(Kind::from)?;
    parts.next()?;
    Some((kind, parts.next()?))
}

/// Whether the content `event` interacts with was deleted by its owner,
/// asking only `relay` through `client`.
///
/// `client` must not be the one the live listener reads notifications from.
/// The SDK announces an event id only the first time a client sees it, so a
/// video revision fetched here on that client would never reach the listener,
/// and its own new-post and mention pushes would be lost.
///
/// Fails open when no lookup confirms a deletion. A failed lookup cannot
/// discard a deletion already found by another lookup.
pub async fn content_was_deleted(
    client: &Client,
    relay: &str,
    event: &Event,
    timeout: Duration,
) -> bool {
    let Some(target) = content_target(event) else {
        return false;
    };
    // One matching deletion is sufficient. Limit each query to a single hit.
    let by_owner = Filter::new()
        .kind(Kind::EventDeletion)
        .author(target.owner)
        .limit(1);
    let by_id = target.id.map(|id| by_owner.clone().event(id));
    let by_address = target
        .address
        .as_ref()
        .map(|address| by_owner.custom_tag(SingleLetterTag::lowercase(Alphabet::A), address));
    // The revision an address deletion is compared with: the one the
    // interaction names, read by id, or with no id the newest at the address.
    let revision = target.address.as_deref().and_then(kind_and_identifier);
    let revision_read = revision.map(|(kind, identifier)| match target.id {
        Some(id) => Filter::new().id(id).limit(1),
        None => Filter::new()
            .kind(kind)
            .author(target.owner)
            .identifier(identifier)
            .limit(1),
    });

    let fetch = async |filter: Option<Filter>| match client
        .fetch_events_from([relay], filter?, timeout)
        .await
    {
        Ok(events) => Some(events.to_vec()),
        Err(e) => {
            warn!(event_id = %event.id, error = %e, "Deletion lookup failed");
            None
        }
    };
    // Divine's relay answers one connection's requests in order, so every
    // read costs its full turn. The revision matters only once the `#a` read
    // has found the owner's deletion and the `#e` read has not settled it,
    // which most targets, being live, never reach. Ask for it only then.
    let (by_id, by_address) = tokio::join!(fetch(by_id), fetch(by_address));
    let needs_revision = !by_id
        .as_deref()
        .is_some_and(|deletions| deleted_by_id(&target, deletions))
        && by_address
            .as_deref()
            .is_some_and(|deletions| is_deleted_by_owner(&target, deletions));
    let revisions = if needs_revision {
        fetch(revision_read).await
    } else {
        None
    };
    deleted_given(&target, by_id, by_address, revisions)
}

/// Whether the `#e` read returned the owner's deletion naming the target's id.
/// One that names just the address, which a relay should not return there,
/// still has to pass the revision check.
fn deleted_by_id(target: &ContentTarget, deletions: &[Event]) -> bool {
    let id_only = ContentTarget {
        address: None,
        ..target.clone()
    };
    is_deleted_by_owner(&id_only, deletions)
}

/// Decides from what the reads returned; `None` is a read that was not made
/// or failed.
fn deleted_given(
    target: &ContentTarget,
    by_id: Option<Vec<Event>>,
    by_address: Option<Vec<Event>>,
    revisions: Option<Vec<Event>>,
) -> bool {
    if by_id.is_some_and(|deletions| deleted_by_id(target, &deletions)) {
        return true;
    }
    // A deletion found by address stands unless the revision read shows the
    // revision the interaction names, or with no id the newest at the address,
    // was published after it. A failed read shows nothing, the same as one the
    // relay left unanswered, which the relay client already reports as empty.
    let revision = target.address.as_deref().and_then(kind_and_identifier);
    let (Some(deletions), Some((kind, identifier))) = (by_address, revision) else {
        return false;
    };
    let revisions: Vec<Event> = revisions
        .unwrap_or_default()
        .into_iter()
        .filter(|revision| {
            target.id.is_none_or(|id| revision.id == id)
                && revision.pubkey == target.owner
                && revision.kind == kind
                && revision.tags.identifier() == Some(identifier)
        })
        .collect();
    deletions.iter().any(|deletion| {
        is_owners_deletion_of(target, deletion) && covers_revision(deletion, &revisions)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr_relay_builder::prelude::{
        LocalRelay, MemoryDatabase, MemoryDatabaseOptions, PolicyResult, QueryPolicy, RelayBuilder,
    };

    const VIDEO_KIND: u16 = 34236;

    fn video(owner: &Keys, d: &str) -> Event {
        EventBuilder::new(Kind::Custom(VIDEO_KIND), "")
            .tag(Tag::identifier(d))
            .sign_with_keys(owner)
            .unwrap()
    }

    fn address(owner: &Keys, d: &str) -> String {
        format!("{VIDEO_KIND}:{}:{d}", owner.public_key().to_hex())
    }

    fn tag(parts: &[&str]) -> Tag {
        Tag::parse(parts.iter().copied()).unwrap()
    }

    /// A like shaped like divine-mobile's: `e`, `a`, `p`, `k`.
    fn like(liker: &Keys, owner: &Keys, target: &Event, d: &str) -> Event {
        EventBuilder::new(Kind::Reaction, "+")
            .tag(tag(&["e", &target.id.to_hex()]))
            .tag(tag(&["a", &address(owner, d)]))
            .tag(tag(&["p", &owner.public_key().to_hex()]))
            .tag(tag(&["k", "34236"]))
            .sign_with_keys(liker)
            .unwrap()
    }

    /// A NIP-22 top-level comment on an addressable event. The root is an
    /// address, while the parent also names the revision by event id.
    fn comment(author: &Keys, owner: &Keys, target: &Event, d: &str) -> Event {
        let id = target.id.to_hex();
        let owner_hex = owner.public_key().to_hex();
        let addr = address(owner, d);
        EventBuilder::new(Kind::Custom(1111), "nice")
            .tag(tag(&["A", &addr, ""]))
            .tag(tag(&["K", "34236"]))
            .tag(tag(&["P", &owner_hex]))
            .tag(tag(&["e", &id, "", &owner_hex]))
            .tag(tag(&["a", &addr, ""]))
            .tag(tag(&["k", "34236"]))
            .tag(tag(&["p", &owner_hex]))
            .sign_with_keys(author)
            .unwrap()
    }

    /// A deletion shaped like divine-mobile's `_createDeleteEvent`: `e`, `a`, `k`.
    fn deletion(signer: &Keys, target: &Event, addr: Option<&str>) -> Event {
        let mut builder =
            EventBuilder::new(Kind::EventDeletion, "").tag(tag(&["e", &target.id.to_hex()]));
        if let Some(addr) = addr {
            builder = builder.tag(tag(&["a", addr]));
        }
        builder
            .tag(tag(&["k", "34236"]))
            .sign_with_keys(signer)
            .unwrap()
    }

    fn address_only_deletion(signer: &Keys, addr: &str) -> Event {
        EventBuilder::new(Kind::EventDeletion, "")
            .tag(tag(&["a", addr]))
            .tag(tag(&["k", "34236"]))
            .sign_with_keys(signer)
            .unwrap()
    }

    mod content_target {
        use super::*;

        #[test]
        fn reads_a_likes_target_and_owner() {
            let (owner, liker) = (Keys::generate(), Keys::generate());
            let target = video(&owner, "clip");

            let found = content_target(&like(&liker, &owner, &target, "clip"));

            assert_eq!(
                found,
                Some(ContentTarget {
                    id: Some(target.id),
                    address: Some(address(&owner, "clip")),
                    owner: owner.public_key(),
                })
            );
        }

        #[test]
        fn reads_the_last_e_and_p_of_a_reaction() {
            let (owner, liker, earlier) = (Keys::generate(), Keys::generate(), Keys::generate());
            let thread_root = video(&earlier, "root");
            let target = video(&owner, "clip");
            // NIP-25: the last `e` and `p` name the reacted event and its author.
            let reaction = EventBuilder::new(Kind::Reaction, "+")
                .tag(tag(&["e", &thread_root.id.to_hex()]))
                .tag(tag(&["p", &earlier.public_key().to_hex()]))
                .tag(tag(&["e", &target.id.to_hex()]))
                .tag(tag(&["p", &owner.public_key().to_hex()]))
                .sign_with_keys(&liker)
                .unwrap();

            let found = content_target(&reaction).expect("a reaction has a target");

            assert_eq!(found.id, Some(target.id));
            assert_eq!(found.owner, owner.public_key());
        }

        #[test]
        fn reads_a_reposts_target_and_owner() {
            let (owner, reposter) = (Keys::generate(), Keys::generate());
            let target = video(&owner, "clip");
            let repost = EventBuilder::new(Kind::GenericRepost, "")
                .tag(tag(&["e", &target.id.to_hex()]))
                .tag(tag(&["p", &owner.public_key().to_hex()]))
                .tag(tag(&["k", "34236"]))
                .sign_with_keys(&reposter)
                .unwrap();

            let found = content_target(&repost).expect("a repost has a target");

            assert_eq!(found.id, Some(target.id));
            assert_eq!(found.owner, owner.public_key());
            assert_eq!(found.address, None);
        }

        #[test]
        fn reads_a_comments_root_not_its_parent() {
            let (owner, commenter, replier) =
                (Keys::generate(), Keys::generate(), Keys::generate());
            let target = video(&owner, "clip");
            let parent = comment(&commenter, &owner, &target, "clip");
            let commenter_hex = commenter.public_key().to_hex();
            let reply = EventBuilder::new(Kind::Custom(1111), "reply")
                .tag(tag(&[
                    "E",
                    &target.id.to_hex(),
                    "",
                    &owner.public_key().to_hex(),
                ]))
                .tag(tag(&["K", "34236"]))
                .tag(tag(&["P", &owner.public_key().to_hex()]))
                .tag(tag(&["e", &parent.id.to_hex(), "", &commenter_hex]))
                .tag(tag(&["k", "1111"]))
                .tag(tag(&["p", &commenter_hex]))
                .sign_with_keys(&replier)
                .unwrap();

            let found = content_target(&reply).expect("a reply has a root");

            assert_eq!(found.id, Some(target.id));
            assert_eq!(found.owner, owner.public_key());
        }

        #[test]
        fn reads_the_revision_of_a_top_level_addressable_comment() {
            let (owner, commenter) = (Keys::generate(), Keys::generate());
            let target = video(&owner, "clip");

            let found = content_target(&comment(&commenter, &owner, &target, "clip")).unwrap();

            assert_eq!(found.id, Some(target.id));
            assert_eq!(found.address, Some(address(&owner, "clip")));
            assert_eq!(found.owner, owner.public_key());
        }

        #[test]
        fn ignores_an_address_owned_by_another_author() {
            let (owner, liker, other) = (Keys::generate(), Keys::generate(), Keys::generate());
            let target = video(&owner, "clip");
            let reaction = EventBuilder::new(Kind::Reaction, "+")
                .tag(tag(&["e", &target.id.to_hex()]))
                .tag(tag(&["a", &address(&other, "clip")]))
                .tag(tag(&["p", &owner.public_key().to_hex()]))
                .sign_with_keys(&liker)
                .unwrap();

            let found = content_target(&reaction).unwrap();

            assert_eq!(found.id, Some(target.id));
            assert_eq!(found.address, None);
        }

        #[test]
        fn ignores_kinds_that_are_not_interactions() {
            let note = EventBuilder::text_note("hi")
                .sign_with_keys(&Keys::generate())
                .unwrap();

            assert_eq!(content_target(&note), None);
        }

        #[test]
        fn ignores_a_like_naming_no_owner() {
            let target = video(&Keys::generate(), "clip");
            let ownerless = EventBuilder::new(Kind::Reaction, "+")
                .tag(tag(&["e", &target.id.to_hex()]))
                .sign_with_keys(&Keys::generate())
                .unwrap();

            assert_eq!(content_target(&ownerless), None);
        }
    }

    mod is_deleted_by_owner {
        use super::*;

        fn target_of(owner: &Keys, target: &Event, d: &str) -> ContentTarget {
            ContentTarget {
                id: Some(target.id),
                address: Some(address(owner, d)),
                owner: owner.public_key(),
            }
        }

        #[test]
        fn matches_the_owners_deletion_by_event_id() {
            let owner = Keys::generate();
            let target = video(&owner, "clip");

            assert!(is_deleted_by_owner(
                &target_of(&owner, &target, "clip"),
                &[deletion(&owner, &target, None)]
            ));
        }

        #[test]
        fn matches_the_owners_deletion_by_address() {
            let owner = Keys::generate();
            let target = video(&owner, "clip");

            assert!(is_deleted_by_owner(
                &target_of(&owner, &target, "clip"),
                &[address_only_deletion(&owner, &address(&owner, "clip"))]
            ));
        }

        #[test]
        fn ignores_a_deletion_signed_by_someone_else() {
            let (owner, stranger) = (Keys::generate(), Keys::generate());
            let target = video(&owner, "clip");

            assert!(!is_deleted_by_owner(
                &target_of(&owner, &target, "clip"),
                &[deletion(&stranger, &target, Some(&address(&owner, "clip")))]
            ));
        }

        #[test]
        fn ignores_a_deletion_with_an_invalid_id_or_signature() {
            let (owner, stranger) = (Keys::generate(), Keys::generate());
            let target = video(&owner, "clip");
            let valid = deletion(&owner, &target, None);
            let mut invalid_id = valid.clone();
            invalid_id.content = "changed".to_string();
            let mut invalid_signature = valid;
            invalid_signature.sig = deletion(&stranger, &target, None).sig;

            let target = target_of(&owner, &target, "clip");
            assert!(!is_deleted_by_owner(&target, &[invalid_id]));
            assert!(!is_deleted_by_owner(&target, &[invalid_signature]));
        }

        #[test]
        fn ignores_the_owners_deletion_of_other_content() {
            let owner = Keys::generate();
            let target = video(&owner, "clip");
            let other = video(&owner, "other");

            assert!(!is_deleted_by_owner(
                &target_of(&owner, &target, "clip"),
                &[deletion(&owner, &other, Some(&address(&owner, "other")))]
            ));
        }

        #[test]
        fn ignores_events_that_are_not_deletions() {
            let owner = Keys::generate();
            let target = video(&owner, "clip");
            let note = EventBuilder::text_note("deleting soon")
                .tag(tag(&["e", &target.id.to_hex()]))
                .sign_with_keys(&owner)
                .unwrap();

            assert!(!is_deleted_by_owner(
                &target_of(&owner, &target, "clip"),
                &[note]
            ));
        }
    }

    mod covers_revision {
        use super::*;

        fn at(owner: &Keys, created_at: u64) -> Event {
            EventBuilder::new(Kind::Custom(VIDEO_KIND), "")
                .tag(Tag::identifier("clip"))
                .custom_created_at(Timestamp::from(created_at))
                .sign_with_keys(owner)
                .unwrap()
        }

        fn deletion_at(owner: &Keys, created_at: u64) -> Event {
            EventBuilder::new(Kind::EventDeletion, "")
                .tag(tag(&["a", &address(owner, "clip")]))
                .custom_created_at(Timestamp::from(created_at))
                .sign_with_keys(owner)
                .unwrap()
        }

        #[test]
        fn covers_a_revision_published_before_or_with_the_deletion() {
            let owner = Keys::generate();
            let deletion = deletion_at(&owner, 1_000);

            assert!(covers_revision(&deletion, &[at(&owner, 999)]));
            assert!(covers_revision(&deletion, &[at(&owner, 1_000)]));
        }

        #[test]
        fn does_not_cover_a_revision_published_after_the_deletion() {
            let owner = Keys::generate();

            assert!(!covers_revision(
                &deletion_at(&owner, 1_000),
                &[at(&owner, 1_001)]
            ));
        }

        #[test]
        fn covers_an_address_with_no_revision_left() {
            let owner = Keys::generate();

            assert!(covers_revision(&deletion_at(&owner, 1_000), &[]));
        }

        /// The `#e` read should only return deletions naming the id, but the
        /// relay client does not check results against the filter. An
        /// address-only deletion arriving there must not skip the revision check.
        #[test]
        fn an_address_deletion_from_the_id_read_still_needs_the_revision_check() {
            let owner = Keys::generate();
            let republished = at(&owner, 1_001);
            let target = ContentTarget {
                id: Some(republished.id),
                address: Some(address(&owner, "clip")),
                owner: owner.public_key(),
            };

            assert!(!deleted_given(
                &target,
                Some(vec![deletion_at(&owner, 1_000)]),
                None,
                Some(vec![republished]),
            ));
        }

        /// A revision read that fails shows no newer revision, like one the
        /// relay leaves unanswered, so a deletion found by address stands.
        #[test]
        fn a_failed_revision_read_keeps_an_address_deletion_standing() {
            let owner = Keys::generate();
            let revision = at(&owner, 900);
            let target = ContentTarget {
                id: Some(revision.id),
                address: Some(address(&owner, "clip")),
                owner: owner.public_key(),
            };

            assert!(deleted_given(
                &target,
                None,
                Some(vec![deletion_at(&owner, 1_000)]),
                None,
            ));
        }

        /// When the interaction names a revision, only that revision can lift
        /// an address deletion. A newer one returned in its place, which the
        /// relay client would not reject, must not.
        #[test]
        fn only_the_named_revision_can_lift_an_address_deletion() {
            let owner = Keys::generate();
            let deleted = at(&owner, 900);
            let target = ContentTarget {
                id: Some(deleted.id),
                address: Some(address(&owner, "clip")),
                owner: owner.public_key(),
            };

            assert!(deleted_given(
                &target,
                None,
                Some(vec![deletion_at(&owner, 1_000)]),
                Some(vec![at(&owner, 1_001)]),
            ));
        }

        #[test]
        fn reads_an_identifier_that_contains_a_colon() {
            let owner = Keys::generate().public_key().to_hex();

            assert_eq!(
                kind_and_identifier(&format!("34236:{owner}:a:b")),
                Some((Kind::Custom(VIDEO_KIND), "a:b"))
            );
            assert_eq!(kind_and_identifier("not-an-address"), None);
        }
    }

    mod content_was_deleted {
        use super::*;

        async fn client_with(events: &[Event]) -> (LocalRelay, Client) {
            let database = MemoryDatabase::with_opts(MemoryDatabaseOptions {
                events: true,
                max_events: None,
            });
            for event in events {
                assert!(
                    database
                        .save_event(event)
                        .await
                        .expect("seed relay event")
                        .is_success(),
                    "test event was rejected by the relay database"
                );
            }
            let relay = LocalRelay::new(RelayBuilder::default().database(database));
            relay.run().await.expect("mock relay starts");
            let client = Client::default();
            client
                .add_relay(relay.url().await)
                .await
                .expect("add mock relay");
            client.connect().await;
            client.wait_for_connection(Duration::from_secs(10)).await;
            (relay, client)
        }

        /// The lookup, asking `relay` through `client`.
        async fn lookup(
            relay: &LocalRelay,
            client: &Client,
            event: &Event,
            timeout: Duration,
        ) -> bool {
            let url = relay.url().await;
            content_was_deleted(client, url.as_str(), event, timeout).await
        }

        #[tokio::test]
        async fn a_like_on_a_video_its_owner_deleted_is_deleted() {
            let (owner, liker) = (Keys::generate(), Keys::generate());
            let target = video(&owner, "clip");
            let addr = address(&owner, "clip");
            let (relay, client) =
                client_with(&[target.clone(), deletion(&owner, &target, Some(&addr))]).await;

            let deleted = lookup(
                &relay,
                &client,
                &like(&liker, &owner, &target, "clip"),
                DELETION_LOOKUP_TIMEOUT,
            )
            .await;

            assert!(deleted);
        }

        #[tokio::test]
        async fn a_comment_on_a_video_deleted_by_address_only_is_deleted() {
            let (owner, commenter) = (Keys::generate(), Keys::generate());
            let target = video(&owner, "clip");
            let (relay, client) = client_with(&[
                target.clone(),
                address_only_deletion(&owner, &address(&owner, "clip")),
            ])
            .await;

            let deleted = lookup(
                &relay,
                &client,
                &comment(&commenter, &owner, &target, "clip"),
                DELETION_LOOKUP_TIMEOUT,
            )
            .await;

            assert!(deleted);
        }

        #[tokio::test]
        async fn a_reply_with_an_address_only_root_detects_a_deletion() {
            let (owner, commenter, replier) =
                (Keys::generate(), Keys::generate(), Keys::generate());
            let target = video(&owner, "clip");
            let addr = address(&owner, "clip");
            let parent = comment(&commenter, &owner, &target, "clip");
            let reply = EventBuilder::new(Kind::Custom(1111), "reply")
                .tag(tag(&["A", &addr]))
                .tag(tag(&["K", "34236"]))
                .tag(tag(&["P", &owner.public_key().to_hex()]))
                .tag(tag(&["e", &parent.id.to_hex()]))
                .tag(tag(&["k", "1111"]))
                .tag(tag(&["p", &commenter.public_key().to_hex()]))
                .sign_with_keys(&replier)
                .unwrap();

            let root = content_target(&reply).unwrap();
            assert_eq!(root.id, None, "the parent's id is not the root id");
            assert_eq!(root.address.as_deref(), Some(addr.as_str()));

            let (relay, client) =
                client_with(&[target, address_only_deletion(&owner, &addr)]).await;
            assert!(lookup(&relay, &client, &reply, DELETION_LOOKUP_TIMEOUT).await);
        }

        #[tokio::test]
        async fn a_top_level_addressable_comment_detects_a_deletion_by_revision_id() {
            let (owner, commenter) = (Keys::generate(), Keys::generate());
            let target = video(&owner, "clip");
            let interaction = comment(&commenter, &owner, &target, "clip");
            let (relay, client) =
                client_with(&[target.clone(), deletion(&owner, &target, None)]).await;

            assert!(lookup(&relay, &client, &interaction, DELETION_LOOKUP_TIMEOUT).await);
        }

        /// The owner deletes a video, then posts the same file again. Divine
        /// derives the `d` tag from the file, so the new video has the same
        /// address as the deleted one, and the old deletion's `a` tag names it.
        /// NIP-09 limits an address deletion to revisions published up to its
        /// `created_at`, so the new video is live.
        async fn republished_at_a_deleted_address(owner: &Keys) -> (Event, LocalRelay, Client) {
            let now = Timestamp::now().as_secs();
            let at = |secs: u64| Timestamp::from(secs);
            let first = EventBuilder::new(Kind::Custom(VIDEO_KIND), "")
                .tag(Tag::identifier("clip"))
                .custom_created_at(at(now - 20))
                .sign_with_keys(owner)
                .unwrap();
            let deleted = EventBuilder::new(Kind::EventDeletion, "")
                .tag(tag(&["e", &first.id.to_hex()]))
                .tag(tag(&["a", &address(owner, "clip")]))
                .tag(tag(&["k", "34236"]))
                .custom_created_at(at(now - 10))
                .sign_with_keys(owner)
                .unwrap();
            let republished = EventBuilder::new(Kind::Custom(VIDEO_KIND), "")
                .tag(Tag::identifier("clip"))
                .custom_created_at(at(now))
                .sign_with_keys(owner)
                .unwrap();
            let (relay, client) = client_with(&[first, deleted, republished.clone()]).await;
            (republished, relay, client)
        }

        #[tokio::test]
        async fn a_like_on_a_video_republished_at_a_deleted_address_is_not_deleted() {
            let (owner, liker) = (Keys::generate(), Keys::generate());
            let (republished, relay, client) = republished_at_a_deleted_address(&owner).await;

            let deleted = lookup(
                &relay,
                &client,
                &like(&liker, &owner, &republished, "clip"),
                DELETION_LOOKUP_TIMEOUT,
            )
            .await;

            assert!(!deleted);
        }

        #[tokio::test]
        async fn a_reply_under_a_video_republished_at_a_deleted_address_is_not_deleted() {
            let (owner, commenter, replier) =
                (Keys::generate(), Keys::generate(), Keys::generate());
            let (republished, relay, client) = republished_at_a_deleted_address(&owner).await;
            let parent = comment(&commenter, &owner, &republished, "clip");
            // An address-only root: the lookup has no event id to go on.
            let reply = EventBuilder::new(Kind::Custom(1111), "reply")
                .tag(tag(&["A", &address(&owner, "clip")]))
                .tag(tag(&["K", "34236"]))
                .tag(tag(&["P", &owner.public_key().to_hex()]))
                .tag(tag(&["e", &parent.id.to_hex()]))
                .tag(tag(&["k", "1111"]))
                .tag(tag(&["p", &commenter.public_key().to_hex()]))
                .sign_with_keys(&replier)
                .unwrap();

            assert!(!lookup(&relay, &client, &reply, DELETION_LOOKUP_TIMEOUT).await);
        }

        /// An address-only deletion covers the revisions published up to it,
        /// whatever came later. When an interaction names the revision it is
        /// about, that revision decides, not the newest one at the address: a
        /// late like on the deleted revision stays deleted after a re-post,
        /// and a like on the re-post does not.
        #[tokio::test]
        async fn likes_on_the_old_and_new_revision_after_an_address_only_deletion() {
            let (owner, liker) = (Keys::generate(), Keys::generate());
            let now = Timestamp::now().as_secs();
            let at = |secs: u64| Timestamp::from(secs);
            let first = EventBuilder::new(Kind::Custom(VIDEO_KIND), "")
                .tag(Tag::identifier("clip"))
                .custom_created_at(at(now - 20))
                .sign_with_keys(&owner)
                .unwrap();
            let deletion = EventBuilder::new(Kind::EventDeletion, "")
                .tag(tag(&["a", &address(&owner, "clip")]))
                .tag(tag(&["k", "34236"]))
                .custom_created_at(at(now - 10))
                .sign_with_keys(&owner)
                .unwrap();
            let reposted = EventBuilder::new(Kind::Custom(VIDEO_KIND), "")
                .tag(Tag::identifier("clip"))
                .custom_created_at(at(now))
                .sign_with_keys(&owner)
                .unwrap();
            let (relay, client) = client_with(&[first.clone(), deletion, reposted.clone()]).await;

            let on_old = like(&liker, &owner, &first, "clip");
            let on_new = like(&liker, &owner, &reposted, "clip");

            assert!(
                lookup(&relay, &client, &on_old, DELETION_LOOKUP_TIMEOUT).await,
                "the like names the revision the deletion covers"
            );
            assert!(
                !lookup(&relay, &client, &on_new, DELETION_LOOKUP_TIMEOUT).await,
                "the like names the revision posted after the deletion"
            );
        }

        #[tokio::test]
        async fn a_like_on_a_live_video_is_not_deleted() {
            let (owner, liker, stranger) = (Keys::generate(), Keys::generate(), Keys::generate());
            let target = video(&owner, "clip");
            // A stranger's deletion naming the video is on the relay. The
            // in-memory relay accepts it only before it holds the video, so
            // it is seeded first. The lookup asks for the owner's deletions,
            // so the relay never returns it; the local owner check is covered
            // by `ignores_a_deletion_signed_by_someone_else`.
            let (relay, client) =
                client_with(&[deletion(&stranger, &target, None), target.clone()]).await;

            let deleted = lookup(
                &relay,
                &client,
                &like(&liker, &owner, &target, "clip"),
                DELETION_LOOKUP_TIMEOUT,
            )
            .await;

            assert!(!deleted);
        }

        #[tokio::test]
        async fn a_lookup_with_no_relay_configured_fails_open() {
            let (owner, liker) = (Keys::generate(), Keys::generate());
            let target = video(&owner, "clip");
            let client = Client::default();

            let deleted = content_was_deleted(
                &client,
                "ws://127.0.0.1:9",
                &like(&liker, &owner, &target, "clip"),
                Duration::from_millis(200),
            )
            .await;

            assert!(!deleted);
        }

        /// Counts the queries the relay receives.
        #[derive(Debug)]
        struct CountQueries(std::sync::Arc<std::sync::atomic::AtomicUsize>);

        impl QueryPolicy for CountQueries {
            fn admit_query<'a>(
                &'a self,
                _: &'a Filter,
                _: &'a std::net::SocketAddr,
            ) -> std::pin::Pin<Box<dyn std::future::Future<Output = PolicyResult> + Send + 'a>>
            {
                Box::pin(async move {
                    self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    PolicyResult::Accept
                })
            }
        }

        /// How many queries a lookup for `interaction` sends to a relay holding `events`.
        async fn queries_for(events: &[Event], interaction: &Event) -> (bool, usize) {
            let database = MemoryDatabase::with_opts(MemoryDatabaseOptions {
                events: true,
                max_events: None,
            });
            for event in events {
                assert!(database.save_event(event).await.unwrap().is_success());
            }
            let queries = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let relay = LocalRelay::new(
                RelayBuilder::default()
                    .database(database)
                    .query_policy(CountQueries(queries.clone())),
            );
            relay.run().await.expect("mock relay starts");
            let client = Client::default();
            client
                .add_relay(relay.url().await)
                .await
                .expect("add mock relay");
            client.connect().await;
            client.wait_for_connection(Duration::from_secs(10)).await;
            let deleted = lookup(&relay, &client, interaction, DELETION_LOOKUP_TIMEOUT).await;
            (deleted, queries.load(std::sync::atomic::Ordering::Relaxed))
        }

        /// Divine's relay answers one connection's requests in order, so a
        /// read whose answer cannot matter still costs its turn. A live
        /// video's like needs only the two deletion reads.
        #[tokio::test]
        async fn a_live_addressable_target_skips_the_revision_read() {
            let (owner, liker) = (Keys::generate(), Keys::generate());
            let target = video(&owner, "clip");

            let (deleted, queries) = queries_for(
                std::slice::from_ref(&target),
                &like(&liker, &owner, &target, "clip"),
            )
            .await;

            assert!(!deleted);
            assert_eq!(queries, 2, "`#e` and `#a`, and no revision read");
        }

        #[tokio::test]
        async fn a_deletion_found_by_address_reads_the_revision() {
            let (owner, commenter) = (Keys::generate(), Keys::generate());
            let target = video(&owner, "clip");
            // An address-only deletion: the `#e` read cannot settle it.
            let deletion = address_only_deletion(&owner, &address(&owner, "clip"));

            let (deleted, queries) = queries_for(
                &[target.clone(), deletion],
                &comment(&commenter, &owner, &target, "clip"),
            )
            .await;

            assert!(deleted);
            assert_eq!(queries, 3, "`#e`, `#a`, then the revision read");
        }

        /// Records the filters the relay receives.
        #[derive(Debug)]
        struct RecordQueries(std::sync::Arc<std::sync::Mutex<Vec<Filter>>>);

        impl QueryPolicy for RecordQueries {
            fn admit_query<'a>(
                &'a self,
                filter: &'a Filter,
                _: &'a std::net::SocketAddr,
            ) -> std::pin::Pin<Box<dyn std::future::Future<Output = PolicyResult> + Send + 'a>>
            {
                Box::pin(async move {
                    self.0.lock().unwrap().push(filter.clone());
                    PolicyResult::Accept
                })
            }
        }

        /// The revision read for an interaction that names a revision asks
        /// for that revision by id. The newest one at the address would decide
        /// wrongly whenever the named revision is not the newest, and the test
        /// relay drops replaced revisions, so the read itself is checked.
        #[tokio::test]
        async fn the_revision_read_asks_for_the_named_revision_by_id() {
            let (owner, liker) = (Keys::generate(), Keys::generate());
            let target = video(&owner, "clip");
            let deletion = address_only_deletion(&owner, &address(&owner, "clip"));
            let database = MemoryDatabase::with_opts(MemoryDatabaseOptions {
                events: true,
                max_events: None,
            });
            for event in [&target, &deletion] {
                assert!(database.save_event(event).await.unwrap().is_success());
            }
            let filters = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let relay = LocalRelay::new(
                RelayBuilder::default()
                    .database(database)
                    .query_policy(RecordQueries(filters.clone())),
            );
            relay.run().await.expect("mock relay starts");
            let client = Client::default();
            client
                .add_relay(relay.url().await)
                .await
                .expect("add mock relay");
            client.connect().await;
            client.wait_for_connection(Duration::from_secs(10)).await;

            lookup(
                &relay,
                &client,
                &like(&liker, &owner, &target, "clip"),
                DELETION_LOOKUP_TIMEOUT,
            )
            .await;

            let filters = filters.lock().unwrap();
            let revision_read = filters
                .iter()
                .find(|filter| {
                    filter
                        .kinds
                        .as_ref()
                        .is_none_or(|kinds| !kinds.contains(&Kind::EventDeletion))
                })
                .expect("an address deletion makes the lookup read the revision");
            assert_eq!(
                revision_read
                    .ids
                    .as_ref()
                    .map(|ids| ids.iter().copied().collect::<Vec<_>>()),
                Some(vec![target.id]),
                "the named revision, by id: {revision_read:?}"
            );
        }

        /// Holds every query far past any lookup timeout.
        #[derive(Debug)]
        struct StallQueries;

        impl QueryPolicy for StallQueries {
            fn admit_query<'a>(
                &'a self,
                _: &'a Filter,
                _: &'a std::net::SocketAddr,
            ) -> std::pin::Pin<Box<dyn std::future::Future<Output = PolicyResult> + Send + 'a>>
            {
                Box::pin(async {
                    tokio::time::sleep(Duration::from_secs(60)).await;
                    PolicyResult::Accept
                })
            }
        }

        /// A relay that holds the owner's deletion but does not answer in time.
        /// The lookup gives up at its timeout and lets the push through.
        #[tokio::test]
        async fn a_lookup_the_relay_does_not_answer_in_time_fails_open_at_the_timeout() {
            let (owner, liker) = (Keys::generate(), Keys::generate());
            let target = video(&owner, "clip");
            let addr = address(&owner, "clip");
            let database = MemoryDatabase::with_opts(MemoryDatabaseOptions {
                events: true,
                max_events: None,
            });
            for event in [target.clone(), deletion(&owner, &target, Some(&addr))] {
                assert!(database.save_event(&event).await.unwrap().is_success());
            }
            let relay = LocalRelay::new(
                RelayBuilder::default()
                    .database(database)
                    .query_policy(StallQueries),
            );
            relay.run().await.expect("mock relay starts");
            let client = Client::default();
            client
                .add_relay(relay.url().await)
                .await
                .expect("add mock relay");
            client.connect().await;
            client.wait_for_connection(Duration::from_secs(10)).await;

            let timeout = Duration::from_millis(300);
            let started = std::time::Instant::now();
            let deleted = tokio::time::timeout(
                Duration::from_secs(5),
                lookup(
                    &relay,
                    &client,
                    &like(&liker, &owner, &target, "clip"),
                    timeout,
                ),
            )
            .await
            .expect("the lookup gives up at its own timeout");

            assert!(!deleted);
            assert!(
                started.elapsed() >= timeout,
                "the lookup waited for the relay until the timeout: {:?}",
                started.elapsed()
            );
        }
    }
}
