//! One odd value costs its field, and one odd record costs itself: neither may
//! cost the reader the page it arrived on.
use serde::de::DeserializeOwned;
use serde_json::{json, Value};

use crate::envelope::Page;

fn sweep<T: DeserializeOwned>(name: &str, sample: Value, bad: &mut Vec<String>) {
    if let Err(e) = serde_json::from_value::<T>(sample.clone()) {
        bad.push(format!("{name}: SAMPLE ITSELF: {e}"));
        return;
    }
    for key in sample.as_object().unwrap().keys() {
        let mut v = sample.clone();
        v[key] = Value::Null;
        if serde_json::from_str::<T>(&v.to_string()).is_err() {
            bad.push(format!("{name}.{key} = null"));
        }
        if key.ends_with("At") {
            for odd in [
                json!(""),
                json!("soon"),
                json!({"_seconds": 1, "_nanoseconds": 0}),
            ] {
                v[key] = odd.clone();
                if serde_json::from_str::<T>(&v.to_string()).is_err() {
                    bad.push(format!("{name}.{key} = {odd}"));
                }
            }
        }
    }
}

#[test]
fn a_null_or_an_odd_timestamp_costs_only_its_field() {
    let mut bad = Vec::new();
    let t = "2026-03-27T10:12:01.516Z";
    let entry = json!({"postId":"p","authorId":"a","authorUsername":"u","content":"c","title":"t","slug":"s","topics":["x"],"repliesCount":1,"bookmarksCount":1,"isPublic":true,"isNSFW":false,"contentWarning":"w","attachments":[],"repliesDisabled":false,"guildId":"g","guildSlug":"gs","isGuildThread":false,"createdAt":t,"editedAt":t,"deleted":false});
    let reply = json!({"replyId":"r","postId":"p","authorId":"a","authorUsername":"u","content":"c","parentReplyId":"q","attachments":[],"createdAt":t,"editedAt":t,"deleted":false});
    sweep::<crate::Entry>("Entry", entry.clone(), &mut bad);
    sweep::<crate::Reply>("Reply", reply.clone(), &mut bad);
    sweep::<crate::User>(
        "User",
        json!({"id":"u","username":"n","displayName":"d","bio":"b","followersCount":1,"followingCount":1,"postsCount":1,"isSupporter":true,"isFollowing":false,"followId":"f","guildId":"g","createdAt":t}),
        &mut bad,
    );
    sweep::<crate::UserGuild>(
        "UserGuild",
        json!({"guildId":"g","slug":"s","name":"n","icon":"i","profilePictureUrl":"p","role":"member","joinedAt":t}),
        &mut bad,
    );
    sweep::<crate::PokeResponse>(
        "PokeResponse",
        json!({"userId":"u","username":"n","poked":true}),
        &mut bad,
    );
    sweep::<crate::Bookmark>(
        "Bookmark",
        json!({"bookmarkId":"b","type":"post","postId":"p","post":entry,"createdAt":t}),
        &mut bad,
    );
    sweep::<crate::Bookmark>(
        "Bookmark(reply)",
        json!({"bookmarkId":"b","type":"reply","replyId":"p","reply":reply,"createdAt":t}),
        &mut bad,
    );
    sweep::<crate::Follow>(
        "Follow",
        json!({"followId":"b","followerId":"a","followedId":"p","followerUsername":"x","followedUsername":"y","createdAt":t}),
        &mut bad,
    );
    sweep::<crate::Note>(
        "Note",
        json!({"noteId":"n","authorId":"a","content":"c","topics":["x"],"revisionNumber":1,"deleted":false,"createdAt":t}),
        &mut bad,
    );
    sweep::<crate::NoteRevision>(
        "NoteRevision",
        json!({"content":"c","topics":["x"],"revisionNumber":1,"createdAt":t}),
        &mut bad,
    );
    sweep::<crate::Notification>(
        "Notification",
        json!({"id":"n","type":"reply","read":false,"createdAt":t,"actorId":"a","actorUsername":"u","targetId":"t","targetType":"post","reason":"r","metadata":{}}),
        &mut bad,
    );
    sweep::<crate::UnreadCount>("UnreadCount", json!({"count":1,"exact":true}), &mut bad);
    sweep::<crate::Guild>(
        "Guild",
        json!({"id":"g","name":"n","slug":"s","founderId":"f","founderUsername":"u","icon":"i","memberCount":1,"apprenticeCount":1,"createdAt":t,"isMember":true,"role":"member"}),
        &mut bad,
    );
    sweep::<crate::GuildMembership>(
        "GuildMembership",
        json!({"membershipId":"m","guildId":"g","guildSlug":"s","userId":"u","username":"n","role":"member","joinedAt":t,"displayName":"d","profilePictureUrl":"p"}),
        &mut bad,
    );
    sweep::<crate::Watch>(
        "Watch",
        json!({"id":"w","postId":"p","createdAt":t}),
        &mut bad,
    );
    sweep::<crate::Program>(
        "Program",
        json!({"id":"p","name":"n","ownerUsername":"o","description":"d","runtime":"web","release":1,"publishedAt":1,"isPublished":true,"takenDown":false,"hash":"h"}),
        &mut bad,
    );
    sweep::<crate::ProgramSource>(
        "ProgramSource",
        json!({"id":"p","name":"n","ownerUsername":"o","description":"d","runtime":"web","release":1,"encoding":"utf8","source":"s"}),
        &mut bad,
    );
    sweep::<crate::Settings>(
        "Settings",
        json!({"notifications":{"bookmark":true},"filterNSFW":true,"followedTopics":["x"],"mutedTopics":["x"],"mutedUsersByRoom":{},"iconTheme":"x"}),
        &mut bad,
    );
    sweep::<crate::Attendee>(
        "Attendee",
        json!({"userId":"u","username":"n","createdAt":t}),
        &mut bad,
    );
    // A record with no kind is not a record: the page drops it instead.
    bad.retain(|b| {
        !matches!(
            b.as_str(),
            "Notification.type = null" | "Bookmark.type = null" | "Bookmark(reply).type = null"
        )
    });
    assert!(bad.is_empty(), "{} fragile:\n{}", bad.len(), bad.join("\n"));
}

#[test]
fn an_unreadable_record_is_left_out_and_the_rest_of_the_page_kept() {
    let page: Page<crate::Bookmark> = serde_json::from_str(
        r#"{"data":[{"bookmarkId":"b1","type":"post"},{"bookmarkId":"b2","type":"thread"},7,
            {"bookmarkId":"b3","type":"reply"}],"cursor":"c"}"#,
    )
    .unwrap();
    let ids: Vec<_> = page.data.iter().map(|b| b.bookmark_id.as_str()).collect();
    assert_eq!(ids, ["b1", "b3"]);
    assert_eq!(page.cursor.next().as_deref(), Some("c"));
}

#[test]
fn a_page_with_nothing_readable_is_still_an_error() {
    // The shape changed; an empty list would hide that.
    assert!(
        serde_json::from_str::<Page<crate::Bookmark>>(r#"{"data":[{"a":1},{"a":2}]}"#).is_err()
    );
    assert!(
        serde_json::from_str::<Page<crate::Bookmark>>(r#"{"data":[]}"#)
            .unwrap()
            .data
            .is_empty()
    );
}

#[test]
fn one_bad_group_member_does_not_fail_a_search() {
    let p: crate::SearchPreview =
        serde_json::from_str(r#"{"users":[{"userId":"u"},5],"posts":null}"#).unwrap();
    assert_eq!(p.users.len(), 1);
    assert!(p.posts.is_empty() && p.replies.is_empty());
}

#[test]
fn a_null_exact_flag_reads_as_exact() {
    let c: crate::UnreadCount = serde_json::from_str(r#"{"count":3,"exact":null}"#).unwrap();
    assert!(
        c.exact,
        "otherwise a small inbox could be badged as a lower bound"
    );
}
