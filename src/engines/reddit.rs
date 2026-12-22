//! Reddit engine backed by the public JSON search endpoint.

use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use reqwest::Client;
use serde::Deserialize;

use crate::engines::{build_result, normalize_text, send_request, EngineOptions, SearchEngine};
use crate::models::{is_http_url, Category, SearchResult};

const ENGINE_NAME: &str = "reddit";
const API_URL: &str = "https://www.reddit.com/search.json";
const POST_BASE: &str = "https://www.reddit.com";

#[derive(Debug, Deserialize)]
struct RedditResponse {
    #[serde(default)]
    data: Option<RedditData>,
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    error: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct RedditData {
    #[serde(default)]
    children: Vec<RedditChild>,
}

#[derive(Debug, Deserialize)]
struct RedditChild {
    #[serde(default)]
    data: Option<RedditPost>,
}

#[derive(Debug, Deserialize)]
struct RedditPost {
    #[serde(default)]
    title: String,
    #[serde(default)]
    permalink: Option<String>,
    #[serde(default)]
    selftext: Option<String>,
    #[serde(default)]
    subreddit: Option<String>,
}

/// Reddit search engine (`!r`, category `news`).
pub struct RedditEngine {
    client: Client,
}

impl RedditEngine {
    pub fn new(client: Client) -> Self {
        Self { client }
    }
}

#[async_trait]
impl SearchEngine for RedditEngine {
    fn name(&self) -> &'static str {
        ENGINE_NAME
    }

    fn bang(&self) -> &'static str {
        "r"
    }

    fn category(&self) -> Category {
        Category::News
    }

    async fn search(&self, query: &str, opts: &EngineOptions) -> anyhow::Result<Vec<SearchResult>> {
        // Reddit accepts at most 100 listings per request.
        let limit = opts.max_results.clamp(1, 100).to_string();
        // The shared HTTP client always sends the configured User-Agent, which
        // Reddit requires; requests without one are rejected with HTTP 403/429.
        let response = send_request(
            self.client
                .get(API_URL)
                .query(&[
                    ("q", query),
                    ("limit", limit.as_str()),
                    ("sort", "relevance"),
                ])
                .header(reqwest::header::ACCEPT, "application/json"),
            opts,
        )
        .await?;

        let body = response
            .text()
            .await
            .context("failed to read response body")?;
        let results = parse_reddit_json(&body)?;
        Ok(results.into_iter().take(opts.max_results).collect())
    }
}

/// Parses a Reddit `/search.json` listing response.
///
/// Post links are built from `permalink` on `https://www.reddit.com`. The
/// snippet uses `selftext` when present, otherwise the subreddit name.
pub fn parse_reddit_json(body: &str) -> Result<Vec<SearchResult>> {
    let parsed: RedditResponse =
        serde_json::from_str(body).context("invalid Reddit JSON response")?;

    if let Some(message) = parsed
        .message
        .as_deref()
        .map(str::trim)
        .filter(|message| !message.is_empty())
    {
        bail!("Reddit API error: {message}");
    }
    if let Some(error) = parsed.error.filter(|error| !error.is_null()) {
        bail!("Reddit API error: {error}");
    }

    let children = parsed.data.map(|data| data.children).unwrap_or_default();
    let mut results = Vec::with_capacity(children.len());
    for child in children {
        let Some(post) = child.data else {
            continue;
        };
        let Some(permalink) = post
            .permalink
            .as_deref()
            .map(str::trim)
            .filter(|permalink| !permalink.is_empty())
        else {
            continue;
        };

        let url = if is_http_url(permalink) {
            permalink.to_string()
        } else if let Some(path) = permalink.strip_prefix('/') {
            format!("{POST_BASE}/{path}")
        } else {
            continue;
        };

        let selftext = post
            .selftext
            .as_deref()
            .map(normalize_text)
            .unwrap_or_default();
        let snippet = if selftext.is_empty() {
            post.subreddit
                .as_deref()
                .map(str::trim)
                .filter(|subreddit| !subreddit.is_empty())
                .map(|subreddit| format!("r/{}", subreddit.trim_start_matches("r/")))
                .unwrap_or_default()
        } else {
            selftext
        };

        if let Some(result) = build_result(ENGINE_NAME, Category::News, &post.title, &url, &snippet)
        {
            results.push(result);
        }
    }
    Ok(results)
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = r#"{
        "kind": "Listing",
        "data": {
            "after": "t3_abc123",
            "children": [
                {
                    "kind": "t3",
                    "data": {
                        "title": "Rust 2026 release notes",
                        "permalink": "/r/rust/comments/abc123/rust_2026_release_notes/",
                        "selftext": "Highlights of the release   and migration notes.",
                        "subreddit": "rust"
                    }
                },
                {
                    "kind": "t3",
                    "data": {
                        "title": "Link post without selftext",
                        "permalink": "/r/programming/comments/def456/link_post/",
                        "selftext": "",
                        "subreddit": "programming"
                    }
                },
                {
                    "kind": "t3",
                    "data": {
                        "title": "Post with absolute permalink",
                        "permalink": "https://www.reddit.com/r/rust/comments/ghi789/absolute/",
                        "selftext": "   ",
                        "subreddit": "rust"
                    }
                },
                {
                    "kind": "t3",
                    "data": {
                        "title": "Missing permalink",
                        "selftext": "Skipped",
                        "subreddit": "rust"
                    }
                }
            ]
        }
    }"#;

    #[test]
    fn parses_posts_builds_urls_and_uses_selftext_for_snippet() {
        let results = parse_reddit_json(FIXTURE).unwrap();
        assert_eq!(results.len(), 3);

        let first = &results[0];
        assert_eq!(first.title, "Rust 2026 release notes");
        assert_eq!(
            first.url,
            "https://www.reddit.com/r/rust/comments/abc123/rust_2026_release_notes/"
        );
        assert_eq!(
            first.snippet,
            "Highlights of the release and migration notes."
        );
        assert_eq!(first.engine, "reddit");
        assert_eq!(first.category, Category::News);
    }

    #[test]
    fn falls_back_to_subreddit_snippet_and_accepts_absolute_permalink() {
        let results = parse_reddit_json(FIXTURE).unwrap();
        assert_eq!(results[1].snippet, "r/programming");
        assert_eq!(
            results[1].url,
            "https://www.reddit.com/r/programming/comments/def456/link_post/"
        );

        assert_eq!(results[2].snippet, "r/rust");
        assert_eq!(
            results[2].url,
            "https://www.reddit.com/r/rust/comments/ghi789/absolute/"
        );
    }

    #[test]
    fn empty_children_array_is_fine() {
        assert!(
            parse_reddit_json(r#"{"kind":"Listing","data":{"children":[]}}"#)
                .unwrap()
                .is_empty()
        );
        assert!(parse_reddit_json(r#"{"data":{}}"#).unwrap().is_empty());
    }

    #[test]
    fn skipped_post_without_permalink() {
        let body = r#"{"data":{"children":[{"data":{"title":"No link","selftext":"x"}}]}}"#;
        assert!(parse_reddit_json(body).unwrap().is_empty());
    }

    #[test]
    fn error_message_is_reported() {
        let body = r#"{"message":"Forbidden","error":403}"#;
        let error = parse_reddit_json(body).unwrap_err();
        assert!(error.to_string().contains("Forbidden"));
    }

    #[test]
    fn malformed_json_is_an_error() {
        assert!(parse_reddit_json("<html>blocked</html>").is_err());
        assert!(parse_reddit_json("oops").is_err());
    }
}
