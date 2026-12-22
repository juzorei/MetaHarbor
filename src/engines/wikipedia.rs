//! Wikipedia engine using the public MediaWiki search API.

use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use reqwest::Client;
use serde::Deserialize;
use url::Url;

use crate::engines::{build_result, html_to_text, send_request, EngineOptions, SearchEngine};
use crate::models::{Category, SearchResult};

const ENGINE_NAME: &str = "wikipedia";
const API_URL: &str = "https://en.wikipedia.org/w/api.php";
const ARTICLE_BASE: &str = "https://en.wikipedia.org";

#[derive(Debug, Deserialize)]
struct WikipediaResponse {
    #[serde(default)]
    query: Option<WikipediaQuery>,
    #[serde(default)]
    error: Option<WikipediaError>,
}

#[derive(Debug, Deserialize)]
struct WikipediaQuery {
    #[serde(default)]
    search: Vec<WikipediaHit>,
}

#[derive(Debug, Deserialize)]
struct WikipediaHit {
    title: String,
    #[serde(default)]
    snippet: String,
}

#[derive(Debug, Deserialize)]
struct WikipediaError {
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    info: Option<String>,
}

/// Wikipedia search engine (`!w`, category `general`).
pub struct WikipediaEngine {
    client: Client,
}

impl WikipediaEngine {
    pub fn new(client: Client) -> Self {
        Self { client }
    }
}

#[async_trait]
impl SearchEngine for WikipediaEngine {
    fn name(&self) -> &'static str {
        ENGINE_NAME
    }

    fn bang(&self) -> &'static str {
        "w"
    }

    fn category(&self) -> Category {
        Category::General
    }

    async fn search(&self, query: &str, opts: &EngineOptions) -> anyhow::Result<Vec<SearchResult>> {
        // Anonymous MediaWiki search allows at most 50 hits per request.
        let limit = opts.max_results.clamp(1, 50).to_string();
        let response = send_request(
            self.client
                .get(API_URL)
                .query(&[
                    ("action", "query"),
                    ("list", "search"),
                    ("srsearch", query),
                    ("format", "json"),
                    ("utf8", "1"),
                    ("srlimit", limit.as_str()),
                ])
                .header(reqwest::header::ACCEPT, "application/json"),
            opts,
        )
        .await?;

        let body = response
            .text()
            .await
            .context("failed to read response body")?;
        let results = parse_wikipedia_json(&body)?;
        Ok(results.into_iter().take(opts.max_results).collect())
    }
}

/// Parses a MediaWiki `list=search` JSON response.
///
/// Search snippets contain highlighted HTML (`<span class="searchmatch">`),
/// so they are converted to plain text.
pub fn parse_wikipedia_json(body: &str) -> Result<Vec<SearchResult>> {
    let parsed: WikipediaResponse =
        serde_json::from_str(body).context("invalid Wikipedia JSON response")?;

    if let Some(error) = parsed.error {
        let info = error
            .info
            .filter(|value| !value.trim().is_empty())
            .or(error.code)
            .unwrap_or_else(|| "unknown error".to_string());
        bail!("Wikipedia API error: {info}");
    }

    let hits = parsed.query.map(|query| query.search).unwrap_or_default();
    let mut results = Vec::with_capacity(hits.len());
    for hit in hits {
        let title = html_to_text(&hit.title);
        let Some(url) = article_url(&title) else {
            continue;
        };
        let snippet = html_to_text(&hit.snippet);
        if let Some(result) = build_result(ENGINE_NAME, Category::General, &title, &url, &snippet) {
            results.push(result);
        }
    }
    Ok(results)
}

fn article_url(title: &str) -> Option<String> {
    if title.trim().is_empty() {
        return None;
    }
    let mut url = Url::parse(ARTICLE_BASE).ok()?;
    let title_with_underscores = title.trim().replace(' ', "_");
    url.path_segments_mut()
        .ok()?
        .push("wiki")
        .push(&title_with_underscores);
    Some(url.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = r#"{
        "batchcomplete": "",
        "query": {
            "searchinfo": { "totalhits": 2 },
            "search": [
                {
                    "ns": 0,
                    "title": "Rust (programming language)",
                    "pageid": 133923,
                    "snippet": "<span class=\"searchmatch\">Rust</span> is a general-purpose programming language &amp; ecosystem."
                },
                {
                    "ns": 0,
                    "title": "Rust",
                    "snippet": "Rust is the oxidation of iron &amp; other metals."
                }
            ]
        }
    }"#;

    #[test]
    fn parses_search_results_and_strips_highlight_markup() {
        let results = parse_wikipedia_json(FIXTURE).unwrap();
        assert_eq!(results.len(), 2);

        assert_eq!(results[0].title, "Rust (programming language)");
        assert_eq!(
            results[0].url,
            "https://en.wikipedia.org/wiki/Rust_(programming_language)"
        );
        assert_eq!(
            results[0].snippet,
            "Rust is a general-purpose programming language & ecosystem."
        );
        assert_eq!(results[0].engine, "wikipedia");
        assert_eq!(results[0].category, Category::General);

        assert_eq!(results[1].title, "Rust");
        assert_eq!(results[1].url, "https://en.wikipedia.org/wiki/Rust");
        assert_eq!(
            results[1].snippet,
            "Rust is the oxidation of iron & other metals."
        );
    }

    #[test]
    fn builds_encoded_article_urls() {
        assert_eq!(
            article_url("C++ & Rust").as_deref(),
            Some("https://en.wikipedia.org/wiki/C++_&_Rust")
        );
        assert_eq!(
            article_url("What? #1").as_deref(),
            Some("https://en.wikipedia.org/wiki/What%3F_%231")
        );
        assert_eq!(
            article_url("Санкт-Петербург").as_deref(),
            Some("https://en.wikipedia.org/wiki/%D0%A1%D0%B0%D0%BD%D0%BA%D1%82-%D0%9F%D0%B5%D1%82%D0%B5%D1%80%D0%B1%D1%83%D1%80%D0%B3")
        );
        assert_eq!(article_url("  "), None);
    }

    #[test]
    fn empty_search_array_is_fine() {
        let body = r#"{"batchcomplete":"","query":{"search":[]}}"#;
        assert!(parse_wikipedia_json(body).unwrap().is_empty());
    }

    #[test]
    fn missing_query_is_treated_as_empty() {
        assert!(parse_wikipedia_json(r#"{"batchcomplete":""}"#)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn api_error_is_reported() {
        let body = r#"{"error":{"code":"badvalue","info":"Unrecognized value for parameter"}}"#;
        let error = parse_wikipedia_json(body).unwrap_err();
        assert!(error.to_string().contains("Unrecognized value"));
    }

    #[test]
    fn malformed_json_is_an_error() {
        assert!(parse_wikipedia_json("not json").is_err());
    }
}
