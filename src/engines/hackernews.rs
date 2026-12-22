//! Hacker News engine backed by the public Algolia search API.

use anyhow::{Context, Result};
use async_trait::async_trait;
use chrono::DateTime;
use reqwest::Client;
use serde::Deserialize;

use crate::engines::{
    build_result, html_to_text, normalize_text, send_request, EngineOptions, SearchEngine,
};
use crate::models::{is_http_url, Category, SearchResult};

const ENGINE_NAME: &str = "hackernews";
const API_URL: &str = "https://hn.algolia.com/api/v1/search";
const ITEM_BASE: &str = "https://news.ycombinator.com/item?id=";

#[derive(Debug, Deserialize)]
struct HackerNewsResponse {
    hits: Vec<HackerNewsHit>,
}

#[derive(Debug, Deserialize)]
struct HackerNewsHit {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    story_title: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    story_url: Option<String>,
    #[serde(default, rename = "objectID")]
    object_id: Option<String>,
    #[serde(default)]
    story_text: Option<String>,
    #[serde(default)]
    comment_text: Option<String>,
    #[serde(default)]
    author: Option<String>,
    #[serde(default)]
    points: Option<i64>,
    #[serde(default)]
    num_comments: Option<i64>,
    #[serde(default)]
    created_at: Option<String>,
}

/// Hacker News search engine (`!hn`, category `news`).
pub struct HackerNewsEngine {
    client: Client,
}

impl HackerNewsEngine {
    pub fn new(client: Client) -> Self {
        Self { client }
    }
}

#[async_trait]
impl SearchEngine for HackerNewsEngine {
    fn name(&self) -> &'static str {
        ENGINE_NAME
    }

    fn bang(&self) -> &'static str {
        "hn"
    }

    fn category(&self) -> Category {
        Category::News
    }

    async fn search(&self, query: &str, opts: &EngineOptions) -> anyhow::Result<Vec<SearchResult>> {
        let limit = opts.max_results.clamp(1, 1_000).to_string();
        let response = send_request(
            self.client
                .get(API_URL)
                .query(&[
                    ("query", query),
                    ("tags", "story"),
                    ("hitsPerPage", limit.as_str()),
                ])
                .header(reqwest::header::ACCEPT, "application/json"),
            opts,
        )
        .await?;

        let body = response
            .text()
            .await
            .context("failed to read response body")?;
        let results = parse_hackernews_json(&body)?;
        Ok(results.into_iter().take(opts.max_results).collect())
    }
}

/// Parses an Algolia HN search response (`tags=story`).
///
/// Stories without an external URL link to their HN discussion page. The
/// snippet uses the story text when available, otherwise a compact metadata
/// line (points, comments, author, date).
pub fn parse_hackernews_json(body: &str) -> Result<Vec<SearchResult>> {
    let parsed: HackerNewsResponse =
        serde_json::from_str(body).context("invalid Hacker News JSON response")?;

    let mut results = Vec::with_capacity(parsed.hits.len());
    for hit in parsed.hits {
        let Some(title_raw) =
            non_empty(hit.title.as_deref()).or_else(|| non_empty(hit.story_title.as_deref()))
        else {
            continue;
        };
        let title = html_to_text(title_raw);

        let discussion_url = hit
            .object_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(|id| format!("{ITEM_BASE}{id}"));

        let url = [hit.url.as_deref(), hit.story_url.as_deref()]
            .into_iter()
            .flatten()
            .map(str::trim)
            .find(|candidate| is_http_url(candidate))
            .map(str::to_string)
            .or(discussion_url)
            .unwrap_or_default();

        let text = non_empty(hit.story_text.as_deref())
            .or_else(|| non_empty(hit.comment_text.as_deref()))
            .map(html_to_text)
            .unwrap_or_default();
        let snippet = if text.is_empty() {
            metadata_snippet(&hit)
        } else {
            text
        };

        if let Some(result) = build_result(ENGINE_NAME, Category::News, &title, &url, &snippet) {
            results.push(result);
        }
    }
    Ok(results)
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

fn metadata_snippet(hit: &HackerNewsHit) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(points) = hit.points {
        let noun = if points == 1 { "point" } else { "points" };
        parts.push(format!("{points} {noun}"));
    }
    if let Some(comments) = hit.num_comments {
        let noun = if comments == 1 { "comment" } else { "comments" };
        parts.push(format!("{comments} {noun}"));
    }
    if let Some(author) = non_empty(hit.author.as_deref()) {
        parts.push(format!("by {}", normalize_text(author)));
    }
    if let Some(date) = hit.created_at.as_deref().and_then(format_created_at) {
        parts.push(date);
    }
    parts.join(" · ")
}

fn format_created_at(raw: &str) -> Option<String> {
    DateTime::parse_from_rfc3339(raw.trim())
        .ok()
        .map(|date| date.format("%Y-%m-%d").to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = r#"{
        "hits": [
            {
                "objectID": "101",
                "title": "Rust &amp; WebAssembly in 2026",
                "url": "https://example.org/rust-wasm",
                "author": "alice",
                "points": 321,
                "num_comments": 42,
                "created_at": "2026-05-01T12:34:56.000Z",
                "story_text": null
            },
            {
                "objectID": "102",
                "title": null,
                "story_title": "Ask HN: What are you building?",
                "url": null,
                "story_text": "<p>Share your <b>weekend</b> projects.</p><p>Thanks!</p>",
                "author": "bob",
                "points": 5,
                "num_comments": 1,
                "created_at": "2026-04-20T08:00:00.000Z"
            },
            {
                "objectID": "103",
                "title": "Show HN: No URL and no metadata",
                "url": null
            }
        ]
    }"#;

    #[test]
    fn parses_story_with_url_and_metadata_fallback() {
        let results = parse_hackernews_json(FIXTURE).unwrap();
        assert_eq!(results.len(), 3);

        let first = &results[0];
        assert_eq!(first.title, "Rust & WebAssembly in 2026");
        assert_eq!(first.url, "https://example.org/rust-wasm");
        assert_eq!(
            first.snippet,
            "321 points · 42 comments · by alice · 2026-05-01"
        );
        assert_eq!(first.engine, "hackernews");
        assert_eq!(first.category, Category::News);
    }

    #[test]
    fn falls_back_to_discussion_url_and_story_text() {
        let results = parse_hackernews_json(FIXTURE).unwrap();
        let second = &results[1];
        assert_eq!(second.title, "Ask HN: What are you building?");
        assert_eq!(second.url, "https://news.ycombinator.com/item?id=102");
        assert_eq!(second.snippet, "Share your weekend projects. Thanks!");
    }

    #[test]
    fn story_without_url_or_metadata_still_links_to_discussion() {
        let results = parse_hackernews_json(FIXTURE).unwrap();
        let third = &results[2];
        assert_eq!(third.url, "https://news.ycombinator.com/item?id=103");
        assert_eq!(third.snippet, "");
    }

    #[test]
    fn empty_hits_array_is_fine() {
        assert!(parse_hackernews_json(r#"{"hits":[]}"#).unwrap().is_empty());
    }

    #[test]
    fn invalid_external_url_falls_back_to_discussion_link() {
        let body = r#"{"hits":[{"objectID":"9","title":"Odd URL","url":"javascript:alert(1)"}]}"#;
        let results = parse_hackernews_json(body).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].url, "https://news.ycombinator.com/item?id=9");
    }

    #[test]
    fn malformed_or_error_response_fails() {
        assert!(parse_hackernews_json(r#"{"message":"invalid","status":400}"#).is_err());
        assert!(parse_hackernews_json("oops").is_err());
    }
}
