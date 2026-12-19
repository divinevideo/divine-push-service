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

/// How long the deletion lookup may hold up a push before it is sent anyway.
pub const DELETION_LOOKUP_TIMEOUT: Duration = Duration::from_secs(3);

/// The content a like, repost or comment notification is about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContentTarget {
    /// The event id the interaction names.
    pub id: EventId,
    /// The addressable coordinate (`kind:pubkey:d`) the interaction names, if any.
    pub address: Option<String>,
    /// Whoever published the target, and so the only account whose deletion counts.
    pub owner: PublicKey,
}

/// The target of a like (kind 7), repost (kind 16) or comment (kind 1111).
///
/// Likes and reposts name their target with `e`, `a` and `p`; the last of each
/// wins, as NIP-25 asks of reactions. A comment's target is its NIP-22 root
/// (`E`, `A`, `P`), so a reply to a comment under a deleted video counts too.
/// Returns `None` for other kinds, or when the event names no target or owner.
pub fn content_target(event: &Event) -> Option<ContentTarget> {
    let uppercase = match event.kind.as_u16() {
        7 | 16 => false,
        1111 => true,
        _ => return None,
    };
    let last = |letter: Alphabet| {
        let kind = TagKind::single_letter(letter, uppercase);
        event
            .tags
            .iter()
            .filter(|tag| tag.kind() == kind)
            .filter_map(|tag| tag.content())
            .last()
    };
    Some(ContentTarget {
        id: EventId::from_hex(last(Alphabet::E)?).ok()?,
        address: last(Alphabet::A).map(str::to_owned),
        owner: PublicKey::from_hex(last(Alphabet::P)?).ok()?,
    })
}

/// Whether one of `deletions` is the owner's NIP-09 deletion of `target`.
///
/// A deletion counts only when the owner signed it (NIP-09: a deletion by
/// anyone else is ignored) and it names the target's id or its address.
pub fn is_deleted_by_owner(target: &ContentTarget, deletions: &[Event]) -> bool {
    let id = target.id.to_hex();
    deletions.iter().any(|deletion| {
        deletion.kind == Kind::EventDeletion
            && deletion.pubkey == target.owner
            && deletion.tags.iter().any(|tag| {
                let value = tag.content();
                (tag.kind() == TagKind::e() && value == Some(id.as_str()))
                    || (tag.kind() == TagKind::single_letter(Alphabet::A, false)
                        && target.address.is_some()
                        && value == target.address.as_deref())
            })
    })
}

/// Whether the content `event` interacts with was deleted by its owner.
///
/// Fails open: a lookup that errors or times out answers `false`, so a relay
/// outage delays a push by at most [`DELETION_LOOKUP_TIMEOUT`] and never
/// silences it.
pub async fn content_was_deleted(client: &Client, event: &Event, timeout: Duration) -> bool {
    let Some(target) = content_target(event) else {
        return false;
    };
    let by_owner = Filter::new().kind(Kind::EventDeletion).author(target.owner);
    let by_id = client.fetch_events(by_owner.clone().event(target.id), timeout);
    let deletions = match &target.address {
        Some(address) => {
            let by_address = client.fetch_events(
                by_owner.custom_tag(SingleLetterTag::lowercase(Alphabet::A), address),
                timeout,
            );
            let (by_id, by_address) = tokio::join!(by_id, by_address);
            by_id.and_then(|id_hits| {
                by_address.map(|address_hits| {
                    id_hits
                        .into_iter()
                        .chain(address_hits)
                        .collect::<Vec<Event>>()
                })
            })
        }
        None => by_id
            .await
            .map(|hits| hits.into_iter().collect::<Vec<Event>>()),
    };
    match deletions {
        Ok(deletions) => is_deleted_by_owner(&target, &deletions),
        Err(e) => {
            warn!(
                event_id = %event.id,
                target_id = %target.id,
                error = %e,
                "Deletion lookup failed; sending the push anyway"
            );
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr_relay_builder::prelude::{
        LocalRelay, MemoryDatabase, MemoryDatabaseOptions, RelayBuilder,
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

    /// A top-level comment shaped like divine-mobile's NIP-22 comment.
    fn comment(author: &Keys, owner: &Keys, target: &Event, d: &str) -> Event {
        let id = target.id.to_hex();
        let owner_hex = owner.public_key().to_hex();
        let addr = address(owner, d);
        EventBuilder::new(Kind::Custom(1111), "nice")
            .tag(tag(&["E", &id, "", &owner_hex]))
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
                    id: target.id,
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

            assert_eq!(found.id, target.id);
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

            assert_eq!(found.id, target.id);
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

            assert_eq!(found.id, target.id);
            assert_eq!(found.owner, owner.public_key());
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
                id: target.id,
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

    mod content_was_deleted {
        use super::*;

        async fn client_with(events: &[Event]) -> (LocalRelay, Client) {
            let database = MemoryDatabase::with_opts(MemoryDatabaseOptions {
                events: true,
                max_events: None,
            });
            for event in events {
                database.save_event(event).await.expect("seed relay event");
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

        #[tokio::test]
        async fn a_like_on_a_video_its_owner_deleted_is_deleted() {
            let (owner, liker) = (Keys::generate(), Keys::generate());
            let target = video(&owner, "clip");
            let addr = address(&owner, "clip");
            let (_relay, client) =
                client_with(&[target.clone(), deletion(&owner, &target, Some(&addr))]).await;

            let deleted = content_was_deleted(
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
            let (_relay, client) = client_with(&[
                target.clone(),
                address_only_deletion(&owner, &address(&owner, "clip")),
            ])
            .await;

            let deleted = content_was_deleted(
                &client,
                &comment(&commenter, &owner, &target, "clip"),
                DELETION_LOOKUP_TIMEOUT,
            )
            .await;

            assert!(deleted);
        }

        #[tokio::test]
        async fn a_like_on_a_live_video_is_not_deleted() {
            let (owner, liker, stranger) = (Keys::generate(), Keys::generate(), Keys::generate());
            let target = video(&owner, "clip");
            // A stranger's deletion naming the video is stored too: it must not count.
            let (_relay, client) = client_with(&[
                target.clone(),
                deletion(&stranger, &target, Some(&address(&owner, "clip"))),
            ])
            .await;

            let deleted = content_was_deleted(
                &client,
                &like(&liker, &owner, &target, "clip"),
                DELETION_LOOKUP_TIMEOUT,
            )
            .await;

            assert!(!deleted);
        }

        #[tokio::test]
        async fn a_lookup_with_no_reachable_relay_fails_open() {
            let (owner, liker) = (Keys::generate(), Keys::generate());
            let target = video(&owner, "clip");
            let client = Client::default();

            let deleted = content_was_deleted(
                &client,
                &like(&liker, &owner, &target, "clip"),
                Duration::from_millis(200),
            )
            .await;

            assert!(!deleted);
        }
    }
}
