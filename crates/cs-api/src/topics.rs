//! Topic types and endpoints (`/v1/topics/*`).
use reqwest::Method;
use serde::Deserialize;

use crate::client::Client;
use crate::endpoint::EndpointKey;
use crate::error::Result;
use crate::types::{null_as_default, Entry};

const DEFAULT_PAGE_LIMIT: u32 = 20;
const MAX_PAGE_LIMIT: u32 = 50;

/// A topic record returned by `GET /v1/topics`. The list is sorted by post
/// count (most popular first).
///
/// The spec doesn't document the object's field names. The topic identifier
/// (used verbatim as `:slug` in `/v1/topics/:slug/posts`, where the spec says
/// `:slug` is the lowercase topic name) is accepted under several aliases —
/// `name`/`topic`/`tag` — because live responses use `name`, not `slug`. The
/// count is likewise tolerant and defaults to 0 if absent.
#[derive(Debug, Clone, Deserialize)]
#[serde(from = "TopicWire")]
pub struct Topic {
    pub slug: String,
    pub post_count: u32,
}

/// Every spelling a topic's two fields have been seen in, each its own
/// field. As serde aliases they were one field, and a record carrying two of
/// them (`name` and `slug` both) was a "duplicate field" error that sank the
/// whole list. The first non-empty spelling wins.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TopicWire {
    #[serde(default, deserialize_with = "null_as_default")]
    slug: String,
    #[serde(default, deserialize_with = "null_as_default")]
    name: String,
    #[serde(default, deserialize_with = "null_as_default")]
    topic: String,
    #[serde(default, deserialize_with = "null_as_default")]
    tag: String,
    #[serde(default, deserialize_with = "null_as_default")]
    post_count: Option<u32>,
    #[serde(default, deserialize_with = "null_as_default")]
    count: Option<u32>,
    #[serde(default, deserialize_with = "null_as_default")]
    entry_count: Option<u32>,
    #[serde(default, deserialize_with = "null_as_default")]
    entries_count: Option<u32>,
    #[serde(default, deserialize_with = "null_as_default")]
    posts_count: Option<u32>,
    #[serde(default, deserialize_with = "null_as_default")]
    posts: Option<u32>,
}

impl From<TopicWire> for Topic {
    fn from(w: TopicWire) -> Self {
        let slug = [w.slug, w.name, w.topic, w.tag]
            .into_iter()
            .find(|s| !s.is_empty())
            .unwrap_or_default();
        let post_count = [
            w.post_count,
            w.count,
            w.entry_count,
            w.entries_count,
            w.posts_count,
            w.posts,
        ]
        .into_iter()
        .flatten()
        .next()
        .unwrap_or_default();
        Self { slug, post_count }
    }
}

impl Client {
    /// `GET /v1/topics` — topics sorted by post count (most popular first).
    ///
    /// Despite the spec wording ("all topics"), the live endpoint is
    /// cursor-paginated like the other lists (≈20 per page), so this returns the
    /// page plus the next cursor. `Page<T>` tolerates a missing/null cursor, so
    /// a non-paginated server still decodes (with `None`).
    pub async fn list_topics(
        &self,
        cursor: Option<&str>,
        limit: Option<u32>,
    ) -> Result<(Vec<Topic>, Option<String>)> {
        let limit = limit.unwrap_or(DEFAULT_PAGE_LIMIT).clamp(1, MAX_PAGE_LIMIT);
        let mut query: Vec<(&str, String)> = vec![("limit", limit.to_string())];
        if let Some(c) = cursor {
            query.push(("cursor", c.to_string()));
        }
        self.request_page(EndpointKey::TopicsList, Method::GET, "/v1/topics", &query)
            .await
    }

    /// `GET /v1/topics/:slug/posts` — entries tagged with this topic, newest first.
    pub async fn list_topic_posts(
        &self,
        slug: &str,
        cursor: Option<&str>,
        limit: Option<u32>,
    ) -> Result<(Vec<Entry>, Option<String>)> {
        let limit = limit.unwrap_or(DEFAULT_PAGE_LIMIT).clamp(1, MAX_PAGE_LIMIT);
        let mut query: Vec<(&str, String)> = vec![("limit", limit.to_string())];
        if let Some(c) = cursor {
            query.push(("cursor", c.to_string()));
        }
        let path = format!("/v1/topics/{}/posts", crate::client::seg(slug)?);
        self.request_page(EndpointKey::TopicsListPosts, Method::GET, &path, &query)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_topic_with_both_spellings_of_a_field_still_decodes() {
        // An alias and its original are one field to serde, so both present
        // used to be a "duplicate field" error that sank the whole list.
        let t: Topic =
            serde_json::from_str(r#"{"name":"music","slug":"music","count":3,"postCount":3}"#)
                .unwrap();
        assert_eq!(t.slug, "music");
        assert_eq!(t.post_count, 3);
        let t: Topic =
            serde_json::from_str(r#"{"slug":null,"name":"linux","postCount":null}"#).unwrap();
        assert_eq!(t.slug, "linux");
        assert_eq!(t.post_count, 0);
    }

    #[test]
    fn topic_decodes_with_post_count() {
        let raw = r#"{"slug":"music","postCount":42}"#;
        let t: Topic = serde_json::from_str(raw).unwrap();
        assert_eq!(t.slug, "music");
        assert_eq!(t.post_count, 42);
    }

    #[test]
    fn topic_tolerates_missing_post_count() {
        let raw = r#"{"slug":"linux"}"#;
        let t: Topic = serde_json::from_str(raw).unwrap();
        assert_eq!(t.post_count, 0);
    }

    #[test]
    fn topic_decodes_name_alias_with_entry_count() {
        // The live server names the identifier `name` (not `slug`) — the shape
        // that produced "missing field `slug`" during smoke testing.
        let raw = r#"{"name":"music","entryCount":42}"#;
        let t: Topic = serde_json::from_str(raw).unwrap();
        assert_eq!(t.slug, "music");
        assert_eq!(t.post_count, 42);
    }
}
