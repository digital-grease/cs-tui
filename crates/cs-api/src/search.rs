//! Full-text search (`GET /v1/search`, API v0.9.8).
//!
//! `type=all` returns a grouped preview (up to 8 hits per group, no pagination);
//! a specific `type` returns a paginated list whose `cursor` is the next page
//! number. Every hit carries a `type` discriminator (`user`/`post`/`reply`).
use reqwest::Method;
use serde::Deserialize;

use crate::client::Client;
use crate::endpoint::EndpointKey;
use crate::error::{ApiError, Result};
use crate::types::null_as_default;

const MAX_QUERY_LEN: usize = 512;

/// Which corpus to search.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchType {
    Posts,
    Replies,
    Users,
}

impl SearchType {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Posts => "posts",
            Self::Replies => "replies",
            Self::Users => "users",
        }
    }
}

/// A user search hit.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(from = "UserHitWire")]
pub struct UserHit {
    pub user_id: String,
    pub username: String,
    pub display_name: Option<String>,
    pub profile_picture_url: Option<String>,
    pub supporter_icon: Option<String>,
}

// The hit types are read through wire structs so that the documented id
// (`userId`, `postId`, `replyId`) and the bare `id` some responses carry are
// two fields, not a serde alias: as an alias, a hit carrying both was a
// "duplicate field" error that failed the whole search. Every field also
// tolerates `null`, so one odd value costs that value, not the results.

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UserHitWire {
    #[serde(default, deserialize_with = "null_as_default")]
    user_id: String,
    #[serde(default, deserialize_with = "null_as_default")]
    id: String,
    #[serde(default, deserialize_with = "null_as_default")]
    username: String,
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default)]
    profile_picture_url: Option<String>,
    #[serde(default)]
    supporter_icon: Option<String>,
}

impl From<UserHitWire> for UserHit {
    fn from(w: UserHitWire) -> Self {
        Self {
            user_id: first_non_empty(w.user_id, w.id),
            username: w.username,
            display_name: w.display_name,
            profile_picture_url: w.profile_picture_url,
            supporter_icon: w.supporter_icon,
        }
    }
}

fn first_non_empty(documented: String, fallback: String) -> String {
    if documented.is_empty() {
        fallback
    } else {
        documented
    }
}

/// A post (entry) search hit.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(from = "PostHitWire")]
pub struct PostHit {
    pub post_id: String,
    pub author_id: String,
    pub author_username: String,
    pub content: String,
    pub title: Option<String>,
    pub slug: Option<String>,
    pub topics: Vec<String>,
    /// The entry's content warning (v0.9.0 § Create Entry). § Search does not
    /// list it among a post hit's fields; it is read when the server sends it
    /// so a warned post is never previewed unmasked in the results.
    pub content_warning: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PostHitWire {
    #[serde(default, deserialize_with = "null_as_default")]
    post_id: String,
    #[serde(default, deserialize_with = "null_as_default")]
    id: String,
    #[serde(default, deserialize_with = "null_as_default")]
    author_id: String,
    #[serde(default, deserialize_with = "null_as_default")]
    author_username: String,
    #[serde(default, deserialize_with = "null_as_default")]
    content: String,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    slug: Option<String>,
    #[serde(default, deserialize_with = "null_as_default")]
    topics: Vec<String>,
    #[serde(default)]
    content_warning: Option<String>,
}

impl From<PostHitWire> for PostHit {
    fn from(w: PostHitWire) -> Self {
        Self {
            post_id: first_non_empty(w.post_id, w.id),
            author_id: w.author_id,
            author_username: w.author_username,
            content: w.content,
            title: w.title,
            slug: w.slug,
            topics: w.topics,
            content_warning: w.content_warning,
        }
    }
}

impl PostHit {
    /// The hit's content warning, trimmed, or `None` when it has none. Same
    /// rule as [`Entry::cw`](crate::Entry::cw).
    #[must_use]
    pub fn cw(&self) -> Option<&str> {
        self.content_warning
            .as_deref()
            .map(str::trim)
            .filter(|cw| !cw.is_empty())
    }
}

/// A reply search hit.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(from = "ReplyHitWire")]
pub struct ReplyHit {
    pub reply_id: String,
    pub post_id: String,
    pub content: String,
    pub parent_post_author: Option<String>,
    pub parent_post_content: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReplyHitWire {
    #[serde(default, deserialize_with = "null_as_default")]
    reply_id: String,
    #[serde(default, deserialize_with = "null_as_default")]
    id: String,
    #[serde(default, deserialize_with = "null_as_default")]
    post_id: String,
    #[serde(default, deserialize_with = "null_as_default")]
    content: String,
    #[serde(default)]
    parent_post_author: Option<String>,
    #[serde(default)]
    parent_post_content: Option<String>,
}

impl From<ReplyHitWire> for ReplyHit {
    fn from(w: ReplyHitWire) -> Self {
        Self {
            reply_id: first_non_empty(w.reply_id, w.id),
            post_id: w.post_id,
            content: w.content,
            parent_post_author: w.parent_post_author,
            parent_post_content: w.parent_post_content,
        }
    }
}

/// A single search result, discriminated by the `type` field. Unknown types
/// (from a future API) decode to [`SearchHit::Unknown`] rather than erroring.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum SearchHit {
    User(UserHit),
    Post(PostHit),
    Reply(ReplyHit),
    #[serde(other)]
    Unknown,
}

/// Grouped preview returned by `type=all`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchPreview {
    #[serde(default, deserialize_with = "crate::types::readable_group")]
    pub users: Vec<UserHit>,
    #[serde(default, deserialize_with = "crate::types::readable_group")]
    pub posts: Vec<PostHit>,
    #[serde(default, deserialize_with = "crate::types::readable_group")]
    pub replies: Vec<ReplyHit>,
}

impl SearchPreview {
    /// Whether every group is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.users.is_empty() && self.posts.is_empty() && self.replies.is_empty()
    }
}

impl Client {
    /// `GET /v1/search?type=all` — the grouped preview across users, posts, and
    /// replies (up to 8 each, no pagination).
    pub async fn search_all(&self, query: &str) -> Result<SearchPreview> {
        validate_query(query)?;
        let params = [("q", query.to_string()), ("type", "all".to_string())];
        self.request(
            EndpointKey::Search,
            Method::GET,
            "/v1/search",
            &params,
            None::<&()>,
        )
        .await
    }

    /// `GET /v1/search?type=<posts|replies|users>` — a paginated list of hits.
    /// Returns the hits and the next `page` cursor (`None` on the last page).
    pub async fn search_typed(
        &self,
        query: &str,
        kind: SearchType,
        page: u32,
    ) -> Result<(Vec<SearchHit>, Option<String>)> {
        validate_query(query)?;
        let params = [
            ("q", query.to_string()),
            ("type", kind.as_str().to_string()),
            ("page", page.to_string()),
        ];
        self.request_page(EndpointKey::Search, Method::GET, "/v1/search", &params)
            .await
    }
}

fn validate_query(query: &str) -> Result<()> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Err(ApiError::Config("search query cannot be empty".into()));
    }
    if crate::types::text_len(query) > MAX_QUERY_LEN {
        return Err(ApiError::Config(format!(
            "search query exceeds {MAX_QUERY_LEN} characters"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hit_with_both_id_spellings_or_nulls_still_decodes() {
        let hit: SearchHit = serde_json::from_str(
            r#"{"type":"post","postId":"p1","id":"p1","authorUsername":null,"topics":null,"content":null}"#,
        )
        .unwrap();
        let SearchHit::Post(p) = hit else {
            panic!("post")
        };
        assert_eq!(p.post_id, "p1");
        assert!(p.topics.is_empty());

        let hit: SearchHit =
            serde_json::from_str(r#"{"type":"user","userId":"u1","id":"u1","username":null}"#)
                .unwrap();
        assert!(matches!(hit, SearchHit::User(u) if u.user_id == "u1"));

        let hit: SearchHit = serde_json::from_str(
            r#"{"type":"reply","replyId":"r1","id":"r1","postId":null,"content":null}"#,
        )
        .unwrap();
        assert!(matches!(hit, SearchHit::Reply(r) if r.reply_id == "r1"));

        // The documented spelling alone, and the legacy one alone, both work.
        let hit: SearchHit = serde_json::from_str(r#"{"type":"post","id":"p2"}"#).unwrap();
        assert!(matches!(hit, SearchHit::Post(p) if p.post_id == "p2"));
    }

    #[test]
    fn preview_decodes_grouped_shape() {
        let preview: SearchPreview = serde_json::from_str(
            r#"{
                "users":[{"type":"user","userId":"u1","username":"neo"}],
                "posts":[{"type":"post","postId":"p1","authorUsername":"neo","content":"hi","title":"T"}],
                "replies":[{"type":"reply","replyId":"r1","postId":"p1","content":"re"}]
            }"#,
        )
        .unwrap();
        assert_eq!(preview.users[0].username, "neo");
        assert_eq!(preview.posts[0].post_id, "p1");
        assert_eq!(preview.replies[0].reply_id, "r1");
        assert!(!preview.is_empty());
    }

    #[test]
    fn hit_enum_dispatches_on_type() {
        let post: SearchHit =
            serde_json::from_str(r#"{"type":"post","postId":"p1","content":"x"}"#).unwrap();
        assert!(matches!(post, SearchHit::Post(h) if h.post_id == "p1"));

        let user: SearchHit = serde_json::from_str(r#"{"type":"user","username":"neo"}"#).unwrap();
        assert!(matches!(user, SearchHit::User(h) if h.username == "neo"));
    }

    #[test]
    fn unknown_hit_type_falls_through() {
        let hit: SearchHit = serde_json::from_str(r#"{"type":"guild","name":"x"}"#).unwrap();
        assert_eq!(hit, SearchHit::Unknown);
    }

    #[test]
    fn validate_query_bounds() {
        assert!(matches!(validate_query("  "), Err(ApiError::Config(_))));
        let long = "x".repeat(MAX_QUERY_LEN + 1);
        assert!(matches!(validate_query(&long), Err(ApiError::Config(_))));
        assert!(validate_query("neon").is_ok());
    }
}
