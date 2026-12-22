//! GitHub repositories engine backed by the public REST search API.

use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use reqwest::Client;
use serde::Deserialize;

use crate::engines::{build_result, normalize_text, send_request, EngineOptions, SearchEngine};
use crate::models::{Category, SearchResult};

const ENGINE_NAME: &str = "github";
const API_URL: &str = "https://api.github.com/search/repositories";
const ACCEPT_HEADER: &str = "application/vnd.github+json";

#[derive(Debug, Deserialize)]
struct GitHubResponse {
    #[serde(default)]
    items: Vec<GitHubRepository>,
    #[serde(default)]
    message: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GitHubRepository {
    #[serde(default)]
    full_name: String,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    stargazers_count: Option<u64>,
}

/// GitHub repositories search engine (`!gh`, category `it`).
pub struct GitHubEngine {
    client: Client,
}

impl GitHubEngine {
    pub fn new(client: Client) -> Self {
        Self { client }
    }
}

#[async_trait]
impl SearchEngine for GitHubEngine {
    fn name(&self) -> &'static str {
        ENGINE_NAME
    }

    fn bang(&self) -> &'static str {
        "gh"
    }

    fn category(&self) -> Category {
        Category::It
    }

    async fn search(&self, query: &str, opts: &EngineOptions) -> anyhow::Result<Vec<SearchResult>> {
        // The GitHub search API accepts at most 100 items per page.
        let per_page = opts.max_results.clamp(1, 100).to_string();
        // The shared HTTP client sends the configured User-Agent. Without a
        // token GitHub allows 10 searches per minute and answers HTTP 403/429
        // once the limit is reached; those become engine errors here.
        let response = send_request(
            self.client
                .get(API_URL)
                .query(&[("q", query), ("per_page", per_page.as_str())])
                .header(reqwest::header::ACCEPT, ACCEPT_HEADER),
            opts,
        )
        .await?;

        let body = response
            .text()
            .await
            .context("failed to read response body")?;
        let results = parse_github_json(&body)?;
        Ok(results.into_iter().take(opts.max_results).collect())
    }
}

/// Parses a GitHub repository search JSON response.
///
/// The snippet combines the repository description with its star count when
/// both are available.
pub fn parse_github_json(body: &str) -> Result<Vec<SearchResult>> {
    let parsed: GitHubResponse =
        serde_json::from_str(body).context("invalid GitHub JSON response")?;

    if let Some(message) = parsed
        .message
        .as_deref()
        .map(str::trim)
        .filter(|message| !message.is_empty())
    {
        bail!("GitHub API error: {message}");
    }

    let mut results = Vec::with_capacity(parsed.items.len());
    for repository in parsed.items {
        let description = repository
            .description
            .as_deref()
            .map(normalize_text)
            .unwrap_or_default();
        let stars = repository
            .stargazers_count
            .map(|count| format!("{count} {}", if count == 1 { "star" } else { "stars" }));
        let snippet = match (description.is_empty(), stars) {
            (false, Some(stars)) => format!("{description} · {stars}"),
            (false, None) => description,
            (true, Some(stars)) => stars,
            (true, None) => String::new(),
        };

        if let Some(result) = build_result(
            ENGINE_NAME,
            Category::It,
            &repository.full_name,
            &repository.html_url,
            &snippet,
        ) {
            results.push(result);
        }
    }
    Ok(results)
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = r#"{
        "total_count": 3,
        "incomplete_results": false,
        "items": [
            {
                "full_name": "rust-lang/rust",
                "html_url": "https://github.com/rust-lang/rust",
                "description": "Empowering everyone to build reliable   and efficient software.",
                "stargazers_count": 100000
            },
            {
                "full_name": "owner/single-star",
                "html_url": "https://github.com/owner/single-star",
                "description": null,
                "stargazers_count": 1
            },
            {
                "full_name": "owner/no-description",
                "html_url": "https://github.com/owner/no-description",
                "description": "   ",
                "stargazers_count": 0
            },
            {
                "full_name": "owner/no-url",
                "html_url": "",
                "description": "Invalid entry",
                "stargazers_count": 5
            }
        ]
    }"#;

    #[test]
    fn parses_repositories_with_description_and_stars_snippet() {
        let results = parse_github_json(FIXTURE).unwrap();
        assert_eq!(results.len(), 3);

        let first = &results[0];
        assert_eq!(first.title, "rust-lang/rust");
        assert_eq!(first.url, "https://github.com/rust-lang/rust");
        assert_eq!(
            first.snippet,
            "Empowering everyone to build reliable and efficient software. · 100000 stars"
        );
        assert_eq!(first.engine, "github");
        assert_eq!(first.category, Category::It);
    }

    #[test]
    fn handles_singular_stars_and_missing_description() {
        let results = parse_github_json(FIXTURE).unwrap();
        assert_eq!(results[1].title, "owner/single-star");
        assert_eq!(results[1].snippet, "1 star");
        assert_eq!(results[2].title, "owner/no-description");
        assert_eq!(results[2].snippet, "0 stars");
    }

    #[test]
    fn empty_items_array_is_fine() {
        assert!(parse_github_json(r#"{"total_count":0,"items":[]}"#)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn missing_stars_omits_star_suffix() {
        let body = r#"{"items":[{"full_name":"a/b","html_url":"https://github.com/a/b","description":"Tiny repo"}]}"#;
        let results = parse_github_json(body).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].snippet, "Tiny repo");
    }

    #[test]
    fn error_message_is_reported() {
        let body = r#"{"message":"API rate limit exceeded","documentation_url":"https://docs.github.com/rest"}"#;
        let error = parse_github_json(body).unwrap_err();
        assert!(error.to_string().contains("API rate limit exceeded"));
    }

    #[test]
    fn malformed_json_is_an_error() {
        assert!(parse_github_json("<html>").is_err());
        assert!(parse_github_json("not json").is_err());
    }
}
