//! npm registry engine backed by the public search API.

use anyhow::{Context, Result};
use async_trait::async_trait;
use reqwest::Client;
use serde::Deserialize;

use crate::engines::{build_result, normalize_text, send_request, EngineOptions, SearchEngine};
use crate::models::{is_http_url, Category, SearchResult};

const ENGINE_NAME: &str = "npm";
const API_URL: &str = "https://registry.npmjs.org/-/v1/search";

#[derive(Debug, Deserialize)]
struct NpmResponse {
    #[serde(default)]
    objects: Vec<NpmObject>,
}

#[derive(Debug, Deserialize)]
struct NpmObject {
    #[serde(default)]
    package: Option<NpmPackage>,
}

#[derive(Debug, Deserialize)]
struct NpmPackage {
    #[serde(default)]
    name: String,
    #[serde(default)]
    version: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    links: Option<NpmLinks>,
}

#[derive(Debug, Deserialize)]
struct NpmLinks {
    #[serde(default)]
    npm: Option<String>,
    #[serde(default)]
    homepage: Option<String>,
}

/// npm package search engine (`!npm`, category `it`).
pub struct NpmEngine {
    client: Client,
}

impl NpmEngine {
    pub fn new(client: Client) -> Self {
        Self { client }
    }
}

#[async_trait]
impl SearchEngine for NpmEngine {
    fn name(&self) -> &'static str {
        ENGINE_NAME
    }

    fn bang(&self) -> &'static str {
        "npm"
    }

    fn category(&self) -> Category {
        Category::It
    }

    async fn search(&self, query: &str, opts: &EngineOptions) -> anyhow::Result<Vec<SearchResult>> {
        // The npm search endpoint accepts at most 250 results per request.
        let size = opts.max_results.clamp(1, 250).to_string();
        let response = send_request(
            self.client
                .get(API_URL)
                .query(&[("text", query), ("size", size.as_str())])
                .header(reqwest::header::ACCEPT, "application/json"),
            opts,
        )
        .await?;

        let body = response
            .text()
            .await
            .context("failed to read response body")?;
        let results = parse_npm_json(&body)?;
        Ok(results.into_iter().take(opts.max_results).collect())
    }
}

/// Parses an npm registry `/-/v1/search` JSON response.
///
/// Package links prefer `links.npm` with `links.homepage` as a fallback. The
/// snippet combines the description with the latest version when available.
pub fn parse_npm_json(body: &str) -> Result<Vec<SearchResult>> {
    let parsed: NpmResponse =
        serde_json::from_str(body).context("invalid npm registry JSON response")?;

    let mut results = Vec::with_capacity(parsed.objects.len());
    for object in parsed.objects {
        let Some(package) = object.package else {
            continue;
        };
        let links = package.links.as_ref();
        let url = [
            links.and_then(|links| links.npm.as_deref()),
            links.and_then(|links| links.homepage.as_deref()),
        ]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|candidate| is_http_url(candidate))
        .map(str::to_string)
        .unwrap_or_default();

        let description = package
            .description
            .as_deref()
            .map(normalize_text)
            .unwrap_or_default();
        let version = package
            .version
            .as_deref()
            .map(str::trim)
            .filter(|version| !version.is_empty())
            .map(|version| format!("v{version}"));
        let snippet = match (description.is_empty(), version) {
            (false, Some(version)) => format!("{description} · {version}"),
            (false, None) => description,
            (true, Some(version)) => version,
            (true, None) => String::new(),
        };

        if let Some(result) = build_result(ENGINE_NAME, Category::It, &package.name, &url, &snippet)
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
        "objects": [
            {
                "package": {
                    "name": "react",
                    "version": "19.0.0",
                    "description": "React is a JavaScript library for building user interfaces.",
                    "links": {
                        "npm": "https://www.npmjs.com/package/react",
                        "homepage": "https://react.dev"
                    }
                },
                "score": { "final": 0.99 }
            },
            {
                "package": {
                    "name": "homepage-only",
                    "version": "1.2.3",
                    "description": null,
                    "links": {
                        "homepage": "https://example.org/homepage-only"
                    }
                }
            },
            {
                "package": {
                    "name": "no-links",
                    "version": "0.1.0",
                    "description": "Skipped because there is no usable URL",
                    "links": {}
                }
            },
            {
                "package": {
                    "name": "no-version",
                    "description": "Package without a version",
                    "links": {
                        "npm": "https://www.npmjs.com/package/no-version"
                    }
                }
            }
        ],
        "total": 4
    }"#;

    #[test]
    fn parses_packages_and_builds_snippets() {
        let results = parse_npm_json(FIXTURE).unwrap();
        assert_eq!(results.len(), 3);

        let first = &results[0];
        assert_eq!(first.title, "react");
        assert_eq!(first.url, "https://www.npmjs.com/package/react");
        assert_eq!(
            first.snippet,
            "React is a JavaScript library for building user interfaces. · v19.0.0"
        );
        assert_eq!(first.engine, "npm");
        assert_eq!(first.category, Category::It);
    }

    #[test]
    fn falls_back_to_homepage_and_omits_missing_fields() {
        let results = parse_npm_json(FIXTURE).unwrap();
        assert_eq!(results[1].title, "homepage-only");
        assert_eq!(results[1].url, "https://example.org/homepage-only");
        assert_eq!(results[1].snippet, "v1.2.3");

        assert_eq!(results[2].title, "no-version");
        assert_eq!(results[2].snippet, "Package without a version");
    }

    #[test]
    fn empty_objects_array_is_fine() {
        assert!(parse_npm_json(r#"{"objects":[],"total":0}"#)
            .unwrap()
            .is_empty());
        assert!(parse_npm_json(r#"{"total":0}"#).unwrap().is_empty());
    }

    #[test]
    fn rejects_invalid_or_missing_links() {
        let body = r#"{"objects":[{"package":{"name":"bad","version":"1.0.0","links":{"npm":"javascript:alert(1)","homepage":"not a url"}}}]}"#;
        assert!(parse_npm_json(body).unwrap().is_empty());
    }

    #[test]
    fn malformed_json_is_an_error() {
        assert!(parse_npm_json("<html>").is_err());
        assert!(parse_npm_json("not json").is_err());
    }
}
