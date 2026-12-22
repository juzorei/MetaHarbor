//! arXiv engine backed by the public Atom API.

use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use reqwest::Client;
use roxmltree::{Document, Node};
use url::Url;

use crate::engines::{build_result, normalize_text, send_request, EngineOptions, SearchEngine};
use crate::models::{Category, SearchResult};

const ENGINE_NAME: &str = "arxiv";
const API_URL: &str = "https://export.arxiv.org/api/query";
const ATOM_ACCEPT: &str = "application/atom+xml, application/xml;q=0.9, */*;q=0.8";

/// arXiv paper search engine (`!arxiv`, category `it`).
pub struct ArxivEngine {
    client: Client,
}

impl ArxivEngine {
    pub fn new(client: Client) -> Self {
        Self { client }
    }
}

#[async_trait]
impl SearchEngine for ArxivEngine {
    fn name(&self) -> &'static str {
        ENGINE_NAME
    }

    fn bang(&self) -> &'static str {
        "arxiv"
    }

    fn category(&self) -> Category {
        Category::It
    }

    async fn search(&self, query: &str, opts: &EngineOptions) -> anyhow::Result<Vec<SearchResult>> {
        // arXiv accepts up to 2000 results per request; keep the shared
        // max_results bound so responses stay small.
        let max_results = opts.max_results.clamp(1, 100);
        let url = arxiv_api_url(query, max_results);
        // arXiv answers HTTP 429 (rate limit) and 503 (overloaded) during busy
        // periods. `send_request` turns every non-2xx status into an engine
        // error, which the orchestrator reports as a warning instead of
        // failing the whole search.
        let response = send_request(
            self.client
                .get(url)
                .header(reqwest::header::ACCEPT, ATOM_ACCEPT),
            opts,
        )
        .await?;

        let body = response
            .text()
            .await
            .context("failed to read response body")?;
        let results = parse_arxiv_xml(&body)?;
        Ok(results.into_iter().take(opts.max_results).collect())
    }
}

/// Builds an arXiv API query URL with the query URL-encoded.
pub fn arxiv_api_url(query: &str, max_results: usize) -> String {
    let mut url = Url::parse(API_URL).expect("static arXiv API URL must be valid");
    url.query_pairs_mut()
        .append_pair("search_query", &format!("all:{query}"))
        .append_pair("start", "0")
        .append_pair("max_results", &max_results.to_string())
        .append_pair("sortBy", "relevance");
    url.to_string()
}

/// Parses an arXiv Atom feed response.
///
/// Each `entry` contributes its `title`, `id` (used as the result URL),
/// `summary` (collapsed to a single-line snippet) and `published` date. The
/// date is used as a fallback snippet when the summary is empty. Entries with
/// a missing title or non-HTTP id are skipped.
pub fn parse_arxiv_xml(body: &str) -> Result<Vec<SearchResult>> {
    let document = Document::parse(body).context("invalid arXiv XML response")?;
    let feed = document.root_element();
    if feed.tag_name().name() != "feed" {
        bail!("invalid arXiv XML response: expected an Atom feed");
    }

    let entries = feed
        .children()
        .filter(|node| node.is_element() && node.tag_name().name() == "entry");
    let mut results = Vec::new();
    for entry in entries {
        let title = child_text(entry, "title");
        let id = child_text(entry, "id");
        let summary = child_text(entry, "summary");
        let published = child_text(entry, "published");

        // arXiv reports malformed queries as an Atom entry pointing at
        // /api/errors instead of returning a non-2xx status.
        if id.contains("/api/errors") {
            if summary.is_empty() {
                bail!("arXiv API error");
            }
            bail!("arXiv API error: {summary}");
        }

        let snippet = if summary.is_empty() {
            published
        } else {
            summary
        };
        if let Some(result) = build_result(ENGINE_NAME, Category::It, &title, &id, &snippet) {
            results.push(result);
        }
    }
    Ok(results)
}

fn child_text(entry: Node<'_, '_>, name: &str) -> String {
    entry
        .children()
        .find(|node| node.is_element() && node.tag_name().name() == name)
        .map(node_text)
        .unwrap_or_default()
}

fn node_text(node: Node<'_, '_>) -> String {
    let mut text = String::new();
    for descendant in node.descendants() {
        if descendant.is_text() {
            if let Some(fragment) = descendant.text() {
                text.push_str(fragment);
            }
        }
    }
    normalize_text(&text)
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
    <feed xmlns="http://www.w3.org/2005/Atom" xmlns:arxiv="http://arxiv.org/schemas/atom">
      <id>https://arxiv.org/api/query</id>
      <title>arXiv Query: search_query=all:rust</title>
      <entry>
        <id>http://arxiv.org/abs/2602.07455v1</id>
        <published>2026-02-10T18:00:00Z</published>
        <title>RustCompCert: A Verified and Verifying
          Compiler for Rust</title>
        <summary>  We present a verified compiler for Rust &amp; its
          unsafe subset. Results are   reproducible.  </summary>
        <author><name>A. Researcher</name></author>
      </entry>
      <entry>
        <id>https://arxiv.org/abs/2603.00001v2</id>
        <published>2026-03-01T00:00:00Z</published>
        <title>Formal Methods for &lt;Systems&gt; Languages</title>
        <summary>   </summary>
        <author><name>B. Researcher</name></author>
      </entry>
      <entry>
        <id>javascript:alert(1)</id>
        <published>2026-03-02T00:00:00Z</published>
        <title>Entry with a non-HTTP id is skipped</title>
        <summary>Should never be returned.</summary>
      </entry>
    </feed>"#;

    #[test]
    fn parses_entries_with_collapsed_title_and_summary() {
        let results = parse_arxiv_xml(FIXTURE).unwrap();
        assert_eq!(results.len(), 2);

        let first = &results[0];
        assert_eq!(
            first.title,
            "RustCompCert: A Verified and Verifying Compiler for Rust"
        );
        assert_eq!(first.url, "http://arxiv.org/abs/2602.07455v1");
        assert_eq!(
            first.snippet,
            "We present a verified compiler for Rust & its unsafe subset. Results are reproducible."
        );
        assert_eq!(first.engine, "arxiv");
        assert_eq!(first.category, Category::It);
    }

    #[test]
    fn uses_published_as_snippet_fallback_and_decodes_entities() {
        let results = parse_arxiv_xml(FIXTURE).unwrap();
        let second = &results[1];
        assert_eq!(second.title, "Formal Methods for <Systems> Languages");
        assert_eq!(second.url, "https://arxiv.org/abs/2603.00001v2");
        assert_eq!(second.snippet, "2026-03-01T00:00:00Z");
    }

    #[test]
    fn empty_feed_is_fine() {
        let body = r#"<?xml version="1.0"?><feed xmlns="http://www.w3.org/2005/Atom"></feed>"#;
        assert!(parse_arxiv_xml(body).unwrap().is_empty());
    }

    #[test]
    fn api_error_entry_is_reported() {
        let body = r#"<?xml version="1.0"?>
        <feed xmlns="http://www.w3.org/2005/Atom">
          <entry>
            <id>http://arxiv.org/api/errors#incorrect_id_format_for_foo</id>
            <title>Error</title>
            <summary>incorrect id format for foo</summary>
          </entry>
        </feed>"#;
        let error = parse_arxiv_xml(body).unwrap_err();
        assert!(error.to_string().contains("incorrect id format for foo"));
    }

    #[test]
    fn malformed_or_non_feed_xml_is_an_error() {
        assert!(parse_arxiv_xml("<html><body>503</body></html>").is_err());
        assert!(parse_arxiv_xml("<feed").is_err());
        assert!(parse_arxiv_xml(r#"<notfeed></notfeed>"#).is_err());
    }

    #[test]
    fn api_url_encodes_query_and_sets_parameters() {
        let url = arxiv_api_url("rust async & co", 10);
        assert!(url.starts_with("https://export.arxiv.org/api/query?"));
        assert!(url.contains("search_query=all%3Arust+async+%26+co"));

        let parsed = Url::parse(&url).unwrap();
        let params: std::collections::HashMap<_, _> = parsed.query_pairs().into_owned().collect();
        assert_eq!(params["search_query"], "all:rust async & co");
        assert_eq!(params["start"], "0");
        assert_eq!(params["max_results"], "10");
        assert_eq!(params["sortBy"], "relevance");
    }
}
