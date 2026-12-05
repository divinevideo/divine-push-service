//! Series ("episode") subscriptions.
//!
//! A Divine series is a NIP-51 kind 30005 list owned by its creator. A video
//! that is an episode of one names it with a marked `a` tag:
//! `["a", "30005:<creator pubkey hex>:<series d-tag>", "", "series"]`.
//!
//! Viewers subscribe to a series with an `a` tag holding the same coordinate in
//! their public notify list (kind 30000, `d=notify`), next to the `p` tags of
//! the creators they have belled. NIP-51 defines kind 30000 follow sets with
//! `p` tags only, so this is a Divine extension: other clients ignore the
//! unknown tags.
//!
//! The coordinate grammar is deliberately the one divine-mobile accepts
//! (`^30005:[0-9a-f]{64}:.+$`), so the service and the app agree on which
//! strings name a series and both use the exact string as its identity.

use nostr_sdk::prelude::*;
use tracing::warn;

/// NIP-51 kind of a series list.
pub const KIND_SERIES_LIST: u16 = 30005;

/// Marker in the fourth position of a video's `a` tag that names the series the
/// video is an episode of. Other `a` tags on a video are not series claims.
pub const SERIES_TAG_MARKER: &str = "series";

/// Canonical coordinate of a series list, `30005:<creator hex>:<d-tag>`.
///
/// Only the canonical spelling parses: lowercase hex and a non-empty d-tag. The
/// string is used verbatim as a Redis key suffix, so two spellings of one
/// series would otherwise index as two series.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SeriesCoordinate {
    coordinate: String,
    creator: PublicKey,
}

impl SeriesCoordinate {
    /// Parse a canonical series coordinate, or `None` for anything else,
    /// including coordinates of other kinds.
    pub fn parse(value: &str) -> Option<Self> {
        let rest = value.strip_prefix("30005:")?;
        let (creator_hex, d_tag) = rest.split_once(':')?;
        if creator_hex.len() != 64
            || !creator_hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            || d_tag.is_empty()
        {
            return None;
        }
        let creator = PublicKey::from_hex(creator_hex).ok()?;
        Some(Self {
            coordinate: value.to_string(),
            creator,
        })
    }

    /// The coordinate string, exactly as it appears in the tags.
    pub fn as_str(&self) -> &str {
        &self.coordinate
    }

    /// The pubkey that owns the series list.
    pub fn creator(&self) -> &PublicKey {
        &self.creator
    }
}

impl std::fmt::Display for SeriesCoordinate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.coordinate)
    }
}

/// The series a video says it is an episode of, if the claim can be honoured.
///
/// Anyone can put any coordinate on their own video, so the claim counts only
/// when the series belongs to the video's author: otherwise a stranger could
/// push their videos to another creator's series subscribers. Like the app, the
/// first marked tag that passes wins; a video is an episode of one series.
pub fn episode_series(event: &Event) -> Option<SeriesCoordinate> {
    event
        .tags
        .iter()
        .filter(|tag| tag.kind() == TagKind::a())
        .filter(|tag| tag.as_slice().get(3).map(String::as_str) == Some(SERIES_TAG_MARKER))
        .filter_map(|tag| tag.content().and_then(SeriesCoordinate::parse))
        .find(|series| series.creator() == &event.pubkey)
}

/// Extract the subscribed series from a notify list, deduplicated.
///
/// Mirrors `collect_notify_creators` for `p` tags: `a` tags that are not
/// canonical kind 30005 coordinates are ignored, as are the subscriber's own
/// series (a creator is never notified about their own videos), and the result
/// is bounded at `max_series` in the client's tag order so the atomic Redis
/// diff stays bounded.
pub fn collect_notify_series(event: &Event, max_series: usize) -> Vec<SeriesCoordinate> {
    let mut series: Vec<SeriesCoordinate> = Vec::new();

    for tag in event.tags.iter().filter(|t| t.kind() == TagKind::a()) {
        let Some(coordinate) = tag.content().and_then(SeriesCoordinate::parse) else {
            continue;
        };
        if coordinate.creator() == &event.pubkey {
            continue;
        }
        if series.contains(&coordinate) {
            continue;
        }
        if series.len() == max_series {
            warn!(
                event_id = %event.id,
                pubkey = %event.pubkey,
                max_series,
                "Notify list exceeds the series cap; ignoring the remainder"
            );
            break;
        }
        series.push(coordinate);
    }

    series
}

#[cfg(test)]
mod tests {
    use super::*;

    fn coordinate(creator: &PublicKey, d_tag: &str) -> String {
        format!("30005:{}:{}", creator.to_hex(), d_tag)
    }

    fn series_tag(value: &str) -> Tag {
        Tag::parse(["a", value, "", SERIES_TAG_MARKER]).unwrap()
    }

    fn plain_a_tag(value: &str) -> Tag {
        Tag::parse(["a", value]).unwrap()
    }

    fn video(author: &Keys, tags: Vec<Tag>) -> Event {
        EventBuilder::new(Kind::from(34236), "video")
            .tag(Tag::identifier("vid"))
            .tags(tags)
            .sign_with_keys(author)
            .unwrap()
    }

    fn notify_list(author: &Keys, tags: Vec<Tag>) -> Event {
        EventBuilder::new(Kind::from(30000), "")
            .tag(Tag::identifier("notify"))
            .tags(tags)
            .sign_with_keys(author)
            .unwrap()
    }

    #[test]
    fn parse_accepts_only_canonical_series_coordinates() {
        let creator = Keys::generate().public_key();
        let canonical = coordinate(&creator, "my-show");
        let parsed = SeriesCoordinate::parse(&canonical).expect("canonical coordinate");
        assert_eq!(parsed.as_str(), canonical);
        assert_eq!(parsed.creator(), &creator);

        // A d-tag may itself contain colons; only the first two split.
        let with_colon = coordinate(&creator, "season:1");
        assert!(SeriesCoordinate::parse(&with_colon).is_some());

        for rejected in [
            format!("30000:{}:my-show", creator.to_hex()),
            format!("34236:{}:my-show", creator.to_hex()),
            format!("30005:{}:my-show", creator.to_hex().to_uppercase()),
            format!("30005:{}:", creator.to_hex()),
            format!("30005:{}", creator.to_hex()),
            format!("30005:{}:my-show", &creator.to_hex()[..63]),
            "30005:not-a-pubkey:my-show".to_string(),
            String::new(),
        ] {
            assert!(
                SeriesCoordinate::parse(&rejected).is_none(),
                "{rejected:?} must not parse as a series"
            );
        }
    }

    #[test]
    fn episode_series_honours_the_authors_own_marked_series() {
        let author = Keys::generate();
        let own = coordinate(&author.public_key(), "show");
        let event = video(&author, vec![series_tag(&own)]);

        assert_eq!(
            episode_series(&event).map(|s| s.as_str().to_string()),
            Some(own)
        );
    }

    #[test]
    fn episode_series_ignores_a_series_owned_by_someone_else() {
        let author = Keys::generate();
        let stranger = Keys::generate().public_key();
        let event = video(&author, vec![series_tag(&coordinate(&stranger, "show"))]);

        assert_eq!(
            episode_series(&event),
            None,
            "a video cannot claim another creator's series"
        );
    }

    #[test]
    fn episode_series_skips_a_foreign_claim_and_keeps_the_authors_own() {
        let author = Keys::generate();
        let stranger = Keys::generate().public_key();
        let own = coordinate(&author.public_key(), "show");
        let event = video(
            &author,
            vec![
                series_tag(&coordinate(&stranger, "theirs")),
                series_tag(&own),
            ],
        );

        assert_eq!(
            episode_series(&event).map(|s| s.as_str().to_string()),
            Some(own)
        );
    }

    #[test]
    fn episode_series_requires_the_series_marker() {
        let author = Keys::generate();
        let own = coordinate(&author.public_key(), "show");
        let event = video(&author, vec![plain_a_tag(&own)]);

        assert_eq!(
            episode_series(&event),
            None,
            "an unmarked a tag is a reference, not an episode claim"
        );
    }

    #[test]
    fn collect_notify_series_reads_series_a_tags_in_order() {
        let subscriber = Keys::generate();
        let first = coordinate(&Keys::generate().public_key(), "one");
        let second = coordinate(&Keys::generate().public_key(), "two");
        let event = notify_list(&subscriber, vec![plain_a_tag(&first), plain_a_tag(&second)]);

        let collected: Vec<String> = collect_notify_series(&event, 1000)
            .into_iter()
            .map(|s| s.as_str().to_string())
            .collect();
        assert_eq!(collected, vec![first, second]);
    }

    #[test]
    fn collect_notify_series_ignores_other_kinds_self_and_duplicates() {
        let subscriber = Keys::generate();
        let creator = Keys::generate().public_key();
        let wanted = coordinate(&creator, "show");
        let event = notify_list(
            &subscriber,
            vec![
                plain_a_tag(&format!("30023:{}:article", creator.to_hex())),
                plain_a_tag(&format!("34236:{}:video", creator.to_hex())),
                plain_a_tag(&coordinate(&subscriber.public_key(), "mine")),
                plain_a_tag(&wanted),
                plain_a_tag(&wanted),
                plain_a_tag("garbage"),
            ],
        );

        let collected: Vec<String> = collect_notify_series(&event, 1000)
            .into_iter()
            .map(|s| s.as_str().to_string())
            .collect();
        assert_eq!(collected, vec![wanted]);
    }

    #[test]
    fn collect_notify_series_truncates_at_the_cap() {
        let subscriber = Keys::generate();
        let tags: Vec<Tag> = (0..5)
            .map(|i| {
                plain_a_tag(&coordinate(
                    &Keys::generate().public_key(),
                    &format!("s{i}"),
                ))
            })
            .collect();
        let event = notify_list(&subscriber, tags);

        assert_eq!(collect_notify_series(&event, 3).len(), 3);
    }

    #[test]
    fn collect_notify_series_reads_nothing_from_a_creator_only_list() {
        let subscriber = Keys::generate();
        let event = notify_list(
            &subscriber,
            vec![Tag::public_key(Keys::generate().public_key())],
        );

        assert!(collect_notify_series(&event, 1000).is_empty());
    }
}
