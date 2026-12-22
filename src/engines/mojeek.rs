//! Mojeek HTML engine.

use std::collections::HashSet;

use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use reqwest::Client;
use scraper::{ElementRef, Html, Selector};
use url::Url;

use crate::engines::{build_result, html_to_text, send_request, EngineOptions, SearchEngine};
use crate::models::{Category, SearchResult};

const ENGINE_NAME: &str = "mojeek";
const ENDPOINT: &str = "https://www.mojeek.com/search";

/// Result block selectors in priority order. Mojeek has used several layouts
/// over time; the parser tries each until one yields results.
const BLOCK_SELECTORS: [&str; 7] = [
    "ul.results-standard > li",
    "ol.results-standard > li",
    "ul.results-standard li.r",
    "li.result",
    "div.result",
    "article.result",
    ".results .result",
];

const TITLE_SELECTOR: &str = "a.title, h2 a, h3 a";
const SNIPPET_SELECTOR: &str = ".s, .snippet, .desc, p";

/// Mojeek search engine (`!mjk`, category `general`).
pub struct MojeekEngine {
    client: Client,
}

impl MojeekEngine {
    pub fn new(client: Client) -> Self {
        Self { client }
    }
}

#[async_trait]
impl SearchEngine for MojeekEngine {
    fn name(&self) -> &'static str {
        ENGINE_NAME
    }

    fn bang(&self) -> &'static str {
        "mjk"
    }

    fn category(&self) -> Category {
        Category::General
    }

    async fn search(&self, query: &str, opts: &EngineOptions) -> anyhow::Result<Vec<SearchResult>> {
        let response = send_request(
            self.client.get(ENDPOINT).query(&[("q", query)]).header(
                reqwest::header::ACCEPT,
                "text/html,application/xhtml+xml;q=0.9,*/*;q=0.8",
            ),
            opts,
        )
        .await?;

        let body = response
            .text()
            .await
            .context("failed to read response body")?;
        let results = parse_mojeek_html(&body)?;
        Ok(results.into_iter().take(opts.max_results).collect())
    }
}

/// Parses a Mojeek search results page.
///
/// The parser understands the `ul.results-standard > li` layout (titles in
/// `a.title` or `h2 a`, snippets in `p.s` / `.s`) and several fallback block
/// selectors. Links to Mojeek itself are discarded. A CAPTCHA page without
/// results becomes an error instead of silently returning zero hits.
pub fn parse_mojeek_html(html: &str) -> Result<Vec<SearchResult>> {
    let document = Html::parse_document(html);
    let title_selector = css(TITLE_SELECTOR);
    let snippet_selector = css(SNIPPET_SELECTOR);

    let mut results = Vec::new();
    let mut seen_urls = HashSet::new();

    for block_css in BLOCK_SELECTORS {
        let block_selector = css(block_css);
        for block in document.select(&block_selector) {
            if is_ad_block(block) {
                continue;
            }
            let Some(anchor) = block.select(&title_selector).next() else {
                continue;
            };
            let Some(result) = parse_block(anchor, Some(block), &snippet_selector) else {
                continue;
            };
            if seen_urls.insert(result.url.clone()) {
                results.push(result);
            }
        }
        if !results.is_empty() {
            return Ok(results);
        }
    }

    // Fallback for layouts where result blocks are not recognised but title
    // anchors still carry the `title` class.
    let title_anchor_selector = css("a.title");
    let anchors: Vec<ElementRef<'_>> = document.select(&title_anchor_selector).collect();
    let snippets: Vec<String> = document
        .select(&snippet_selector)
        .map(|element| html_to_text(&element.inner_html()))
        .collect();
    for (index, anchor) in anchors.into_iter().enumerate() {
        let container = nearest_container(anchor);
        let snippet = container
            .and_then(|element| element.select(&snippet_selector).next())
            .map(|element| html_to_text(&element.inner_html()))
            .or_else(|| snippets.get(index).cloned())
            .unwrap_or_default();
        let Some(href) = anchor.value().attr("href") else {
            continue;
        };
        let Some(url) = resolve_mojeek_url(href) else {
            continue;
        };
        let title = html_to_text(&anchor.inner_html());
        if let Some(result) = build_result(ENGINE_NAME, Category::General, &title, &url, &snippet) {
            if seen_urls.insert(result.url.clone()) {
                results.push(result);
            }
        }
    }

    if results.is_empty() && is_challenge_page(html, &document) {
        bail!("Mojeek returned a bot challenge (CAPTCHA)");
    }

    Ok(results)
}

fn is_challenge_page(html: &str, document: &Html) -> bool {
    let title_selector = css("title");
    let captcha_title = document
        .select(&title_selector)
        .next()
        .is_some_and(|title| {
            title
                .text()
                .collect::<String>()
                .trim()
                .eq_ignore_ascii_case("captcha")
        });
    if captcha_title {
        return true;
    }
    let marker_selector = css(
        ".captcha-wrap, #captcha, .g-recaptcha, .h-captcha, .cf-challenge, form[action*=\"captcha\"]",
    );
    document.select(&marker_selector).next().is_some()
        || html
            .to_ascii_lowercase()
            .contains("javascript is required to complete this challenge")
}

fn css(selector: &str) -> Selector {
    Selector::parse(selector).expect("static CSS selector must be valid")
}

fn parse_block(
    anchor: ElementRef<'_>,
    container: Option<ElementRef<'_>>,
    snippet_selector: &Selector,
) -> Option<SearchResult> {
    let href = anchor.value().attr("href")?;
    let url = resolve_mojeek_url(href)?;
    let title = html_to_text(&anchor.inner_html());
    let snippet = container
        .and_then(|element| element.select(snippet_selector).next())
        .map(|element| html_to_text(&element.inner_html()))
        .unwrap_or_default();
    build_result(ENGINE_NAME, Category::General, &title, &url, &snippet)
}

fn nearest_container(anchor: ElementRef<'_>) -> Option<ElementRef<'_>> {
    anchor
        .ancestors()
        .filter_map(ElementRef::wrap)
        .find(|element| {
            matches!(element.value().name(), "li" | "article")
                || has_class(*element, "result")
                || has_class(*element, "r")
        })
}

fn has_class(element: ElementRef<'_>, class: &str) -> bool {
    element
        .value()
        .attr("class")
        .is_some_and(|classes| classes.split_whitespace().any(|token| token == class))
}

fn is_ad_block(element: ElementRef<'_>) -> bool {
    element.value().attr("class").is_some_and(|classes| {
        classes.split_whitespace().any(|class| {
            matches!(
                class,
                "ad" | "ads" | "advert" | "sponsored" | "promoted" | "result--ad"
            ) || class.starts_with("result--ad--")
        })
    })
}

/// Resolves an outbound Mojeek link and discards Mojeek's own URLs.
fn resolve_mojeek_url(href: &str) -> Option<String> {
    let href = href.trim();
    if href.is_empty() {
        return None;
    }
    let candidate = if href.starts_with("//") {
        format!("https:{href}")
    } else {
        href.to_string()
    };
    let parsed = Url::parse(&candidate).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    let host = parsed.host_str()?.to_ascii_lowercase();
    if host == "mojeek.com" || host.ends_with(".mojeek.com") {
        return None;
    }
    Some(parsed.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = r#"
    <html><body>
      <form class="search-form"><input name="q" value="rust"></form>
      <ul class="results-standard">
        <li class="r">
          <h2><a class="title" href="https://www.rust-lang.org/" target="_blank" rel="noopener">Rust Programming Language</a></h2>
          <p class="s">A language empowering everyone to build reliable &amp; efficient software.</p>
          <ul class="info"><li><a class="ob" href="https://www.rust-lang.org/">www.rust-lang.org</a></li></ul>
        </li>
        <li class="r">
          <h2><a class="title" href="https://doc.rust-lang.org/book/">The Rust Book</a></h2>
          <p class="s">Learn <b>Rust</b> from scratch.</p>
        </li>
        <li class="ad">
          <h2><a class="title" href="https://ads.example.com/rust">Sponsored Rust course</a></h2>
          <p class="s">Buy now.</p>
        </li>
        <li class="r">
          <h2><a class="title" href="https://www.mojeek.com/about">About Mojeek</a></h2>
          <p class="s">Internal link that must be skipped.</p>
        </li>
      </ul>
    </body></html>
    "#;

    #[test]
    fn parses_results_and_skips_ads_and_internal_links() {
        let results = parse_mojeek_html(FIXTURE).unwrap();
        assert_eq!(results.len(), 2);

        assert_eq!(results[0].title, "Rust Programming Language");
        assert_eq!(results[0].url, "https://www.rust-lang.org/");
        assert_eq!(
            results[0].snippet,
            "A language empowering everyone to build reliable & efficient software."
        );
        assert_eq!(results[0].engine, "mojeek");
        assert_eq!(results[0].category, Category::General);

        assert_eq!(results[1].title, "The Rust Book");
        assert_eq!(results[1].url, "https://doc.rust-lang.org/book/");
        assert_eq!(results[1].snippet, "Learn Rust from scratch.");
    }

    #[test]
    fn supports_alternative_h2_anchor_layout() {
        let html = r#"
        <html><body>
          <ol class="results-standard">
            <li>
              <h2><a href="https://example.org/one">First &amp; best</a></h2>
              <div class="desc">First <em>snippet</em>.</div>
            </li>
            <li>
              <h3><a href="//example.org/two">Second</a></h3>
              <p>Second snippet.</p>
            </li>
          </ol>
        </body></html>
        "#;
        let results = parse_mojeek_html(html).unwrap();
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].title, "First & best");
        assert_eq!(results[0].url, "https://example.org/one");
        assert_eq!(results[0].snippet, "First snippet.");
        assert_eq!(results[1].url, "https://example.org/two");
        assert_eq!(results[1].snippet, "Second snippet.");
    }

    #[test]
    fn fallback_finds_classed_title_anchors_without_result_blocks() {
        let html = r#"
        <html><body>
          <div class="web-results">
            <div class="web-result">
              <h2><a class="title" href="https://example.net/page">Example page</a></h2>
              <p class="s">Snippet for the page.</p>
            </div>
          </div>
        </body></html>
        "#;
        let results = parse_mojeek_html(html).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].title, "Example page");
        assert_eq!(results[0].url, "https://example.net/page");
        assert_eq!(results[0].snippet, "Snippet for the page.");
    }

    #[test]
    fn no_results_is_an_empty_list() {
        let html =
            "<html><body><ul class=\"results-standard\"></ul><p>No results.</p></body></html>";
        assert!(parse_mojeek_html(html).unwrap().is_empty());
    }

    #[test]
    fn captcha_page_is_reported_as_error() {
        let html = r#"
        <html>
          <head><title>Captcha</title></head>
          <body>
            <div class="captcha-wrap">
              <p>JavaScript is required to complete this challenge. Please enable it and reload the page.</p>
            </div>
          </body>
        </html>
        "#;
        let error = parse_mojeek_html(html).unwrap_err();
        assert!(error.to_string().contains("bot challenge"));
    }

    #[test]
    fn resolves_only_external_http_urls() {
        assert_eq!(
            resolve_mojeek_url("https://example.com/a").as_deref(),
            Some("https://example.com/a")
        );
        assert_eq!(
            resolve_mojeek_url("//example.com/b").as_deref(),
            Some("https://example.com/b")
        );
        assert_eq!(
            resolve_mojeek_url("https://www.mojeek.com/search?q=x"),
            None
        );
        assert_eq!(resolve_mojeek_url("/settings"), None);
        assert_eq!(resolve_mojeek_url("javascript:alert(1)"), None);
    }
}
