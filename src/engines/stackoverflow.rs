//! Stack Overflow engine using the StackExchange API v2.3.

use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use reqwest::Client;
use serde::Deserialize;

use crate::engines::{build_result, html_to_text, send_request, EngineOptions, SearchEngine};
use crate::models::{Category, SearchResult};

const ENGINE_NAME: &str = "stackoverflow";
const API_URL: &str = "https://api.stackexchange.com/2.3/search/advanced";

#[derive(Debug, Deserialize)]
struct StackExchangeResponse {
    #[serde(default)]
    items: Vec<StackExchangeItem>,
    #[serde(default)]
    error_message: Option<String>,
}

#[derive(Debug, Deserialize)]
struct StackExchangeItem {
    #[serde(default)]
    title: String,
    #[serde(default)]
    link: String,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    excerpt: Option<String>,
}

/// Stack Overflow search engine (`!so`, category `it`).
pub struct StackOverflowEngine {
    client: Client,
}

impl StackOverflowEngine {
    pub fn new(client: Client) -> Self {
        Self { client }
    }
}

#[async_trait]
impl SearchEngine for StackOverflowEngine {
    fn name(&self) -> &'static str {
        ENGINE_NAME
    }

    fn bang(&self) -> &'static str {
        "so"
    }

    fn category(&self) -> Category {
        Category::It
    }

    async fn search(&self, query: &str, opts: &EngineOptions) -> anyhow::Result<Vec<SearchResult>> {
        // The StackExchange API allows at most 100 items per page.
        let page_size = opts.max_results.clamp(1, 100).to_string();
        let response = send_request(
            self.client
                .get(API_URL)
                .query(&[
                    ("order", "desc"),
                    ("sort", "relevance"),
                    ("q", query),
                    ("site", "stackoverflow"),
                    // `filter=default` omits `body` on /search/advanced, which
                    // would leave every snippet empty. `withbody` includes the
                    // question HTML that the parser cleans into a snippet.
                    ("filter", "withbody"),
                    ("pagesize", page_size.as_str()),
                ])
                .header(reqwest::header::ACCEPT, "application/json"),
            opts,
        )
        .await?;

        // The API answers with gzip; reqwest's `gzip` feature transparently
        // decodes it before `text()` is called.
        let body = response
            .text()
            .await
            .context("failed to read response body")?;
        let results = parse_stackoverflow_json(&body)?;
        Ok(results.into_iter().take(opts.max_results).collect())
    }
}

/// Parses a StackExchange `/search/advanced` JSON response.
///
/// `body` is optional in the response, so the parser falls back to `excerpt`
/// and then to an empty snippet. HTML in `title` and `body` is removed.
pub fn parse_stackoverflow_json(body: &str) -> Result<Vec<SearchResult>> {
    let parsed: StackExchangeResponse =
        serde_json::from_str(body).context("invalid StackExchange JSON response")?;

    if let Some(message) = parsed
        .error_message
        .as_deref()
        .map(str::trim)
        .filter(|message| !message.is_empty())
    {
        bail!("StackExchange API error: {message}");
    }

    let mut results = Vec::with_capacity(parsed.items.len());
    for item in parsed.items {
        let title = html_to_text(&item.title);
        let body_text = item.body.as_deref().map(html_to_text).unwrap_or_default();
        let snippet = if body_text.is_empty() {
            item.excerpt
                .as_deref()
                .map(html_to_text)
                .unwrap_or_default()
        } else {
            body_text
        };

        if let Some(result) = build_result(ENGINE_NAME, Category::It, &title, &item.link, &snippet)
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
        "items": [
            {
                "tags": ["rust", "async"],
                "owner": { "display_name": "ferris" },
                "title": "How do I use &quot;async&quot; with <code>tokio</code>?",
                "link": "https://stackoverflow.com/questions/70000001/how-do-i-use-async",
                "body": "<p>I want to run two futures <strong>concurrently</strong> &amp; wait for both.</p><pre><code>join!(a, b);</code></pre><p>What is the idiomatic way?</p>"
            },
            {
                "title": "Question with excerpt only",
                "link": "https://stackoverflow.com/questions/70000002/excerpt-only",
                "excerpt": "An <b>excerpt</b> &amp; nothing else."
            },
            {
                "title": "<b>No body</b> at all",
                "link": "https://stackoverflow.com/questions/70000003/no-body"
            }
        ],
        "has_more": false,
        "quota_remaining": 299
    }"#;

    #[test]
    fn parses_items_and_cleans_html_snippets() {
        let results = parse_stackoverflow_json(FIXTURE).unwrap();
        assert_eq!(results.len(), 3);

        let first = &results[0];
        assert_eq!(first.title, "How do I use \"async\" with tokio?");
        assert_eq!(
            first.url,
            "https://stackoverflow.com/questions/70000001/how-do-i-use-async"
        );
        assert_eq!(
            first.snippet,
            "I want to run two futures concurrently & wait for both. join!(a, b); What is the idiomatic way?"
        );
        assert_eq!(first.engine, "stackoverflow");
        assert_eq!(first.category, Category::It);
    }

    #[test]
    fn falls_back_to_excerpt_then_empty_snippet() {
        let results = parse_stackoverflow_json(FIXTURE).unwrap();
        assert_eq!(results[1].snippet, "An excerpt & nothing else.");
        assert_eq!(results[2].title, "No body at all");
        assert_eq!(results[2].snippet, "");
    }

    #[test]
    fn empty_items_array_is_fine() {
        assert!(parse_stackoverflow_json(r#"{"items":[]}"#)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn error_message_is_reported() {
        let body = r#"{"error_id":502,"error_message":"Violation of backoff parameter","error_name":"throttle_violation"}"#;
        let error = parse_stackoverflow_json(body).unwrap_err();
        assert!(error.to_string().contains("Violation of backoff parameter"));
    }

    #[test]
    fn malformed_json_is_an_error() {
        assert!(parse_stackoverflow_json("<html>").is_err());
    }
}
