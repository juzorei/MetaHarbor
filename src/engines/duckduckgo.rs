//! DuckDuckGo HTML engine (no JavaScript endpoint).

use std::collections::HashSet;

use anyhow::{bail, Result};
use async_trait::async_trait;
use reqwest::Client;
use scraper::{ElementRef, Html, Selector};
use url::Url;

use crate::engines::{
    build_result, html_to_text, parse_response, send_request, EngineOptions, SearchEngine,
};
use crate::models::{is_http_url, Category, SearchResult};

const ENGINE_NAME: &str = "duckduckgo";
const ENDPOINT: &str = "https://html.duckduckgo.com/html/";

/// DuckDuckGo HTML search engine (`!ddg`, category `general`).
pub struct DuckDuckGoEngine {
    client: Client,
}

impl DuckDuckGoEngine {
    pub fn new(client: Client) -> Self {
        Self { client }
    }
}

#[async_trait]
impl SearchEngine for DuckDuckGoEngine {
    fn name(&self) -> &'static str {
        ENGINE_NAME
    }

    fn bang(&self) -> &'static str {
        "ddg"
    }

    fn category(&self) -> Category {
        Category::General
    }

    async fn search(&self, query: &str, opts: &EngineOptions) -> anyhow::Result<Vec<SearchResult>> {
        let body = send_request(
            self.client.get(ENDPOINT).query(&[("q", query)]).header(
                reqwest::header::ACCEPT,
                "text/html,application/xhtml+xml;q=0.9,*/*;q=0.8",
            ),
            opts,
        )
        .await?;

        parse_response(body, opts.max_results, parse_duckduckgo_html).await
    }
}

/// Parses the DuckDuckGo HTML results page.
///
/// The primary pass walks `div.result` blocks and reads `a.result__a` plus
/// `.result__snippet`. If the block markup changes, a fallback scans
/// `a.result__a` globally and finally any non-snippet link containing an
/// `uddg=` redirect. Redirect links (`//duckduckgo.com/l/?uddg=...`) are
/// unwrapped. Sponsored blocks are skipped. A bot challenge page with no
/// results becomes an error instead of silently returning zero hits.
pub fn parse_duckduckgo_html(html: &str) -> Result<Vec<SearchResult>> {
    let document = Html::parse_document(html);
    let block_selector = css("div.result");
    let title_selector = css("a.result__a");
    let redirect_selector = css("a[href*=\"uddg=\"]");
    let snippet_selector = css(".result__snippet");

    let has_title_anchor = document.select(&title_selector).next().is_some();
    let has_redirect_anchor = document
        .select(&redirect_selector)
        .any(|anchor| !is_snippet_link(anchor));
    if !has_title_anchor && !has_redirect_anchor && is_challenge_page(html, &document) {
        bail!("DuckDuckGo returned a bot challenge (CAPTCHA)");
    }

    let mut results = Vec::new();
    let mut seen_urls = HashSet::new();

    // Primary pass: stable result blocks.
    for block in document.select(&block_selector) {
        if is_ad_block(block) {
            continue;
        }
        let anchor = block.select(&title_selector).next().or_else(|| {
            block
                .select(&redirect_selector)
                .find(|anchor| !is_snippet_link(*anchor))
        });
        let Some(anchor) = anchor else {
            continue;
        };
        let snippet = block
            .select(&snippet_selector)
            .next()
            .map(|element| html_to_text(&element.inner_html()))
            .unwrap_or_default();
        if let Some(result) = result_from_anchor(anchor, snippet) {
            if seen_urls.insert(result.url.clone()) {
                results.push(result);
            }
        }
    }

    // Fallback pass for changed block markup.
    if results.is_empty() {
        let mut anchors: Vec<ElementRef<'_>> = document
            .select(&title_selector)
            .filter(|anchor| !is_inside_ad(*anchor))
            .collect();
        if anchors.is_empty() {
            anchors = document
                .select(&redirect_selector)
                .filter(|anchor| !is_snippet_link(*anchor) && !is_inside_ad(*anchor))
                .collect();
        }
        let snippets: Vec<String> = document
            .select(&snippet_selector)
            .map(|element| html_to_text(&element.inner_html()))
            .collect();

        for (index, anchor) in anchors.into_iter().enumerate() {
            let snippet = nearest_result_container(anchor)
                .and_then(|container| container.select(&snippet_selector).next())
                .map(|element| html_to_text(&element.inner_html()))
                .or_else(|| snippets.get(index).cloned())
                .unwrap_or_default();
            if let Some(result) = result_from_anchor(anchor, snippet) {
                if seen_urls.insert(result.url.clone()) {
                    results.push(result);
                }
            }
        }
    }

    Ok(results)
}

fn css(selector: &str) -> Selector {
    Selector::parse(selector).expect("static CSS selector must be valid")
}

fn result_from_anchor(anchor: ElementRef<'_>, snippet: String) -> Option<SearchResult> {
    let href = anchor.value().attr("href")?;
    let url = extract_ddg_url(href)?;
    let title = html_to_text(&anchor.inner_html());
    build_result(ENGINE_NAME, Category::General, &title, &url, &snippet)
}

fn nearest_result_container(anchor: ElementRef<'_>) -> Option<ElementRef<'_>> {
    anchor
        .ancestors()
        .filter_map(ElementRef::wrap)
        .find(|element| has_class(*element, "result") && !is_ad_block(*element))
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
            class == "result--ad"
                || class.starts_with("result--ad--")
                || class == "result--sponsored"
                || class == "badge--ad"
        })
    })
}

fn is_inside_ad(anchor: ElementRef<'_>) -> bool {
    is_ad_block(anchor)
        || anchor
            .ancestors()
            .filter_map(ElementRef::wrap)
            .any(is_ad_block)
}

fn is_snippet_link(anchor: ElementRef<'_>) -> bool {
    has_class(anchor, "result__snippet")
        || anchor
            .ancestors()
            .filter_map(ElementRef::wrap)
            .any(|element| has_class(element, "result__snippet"))
}

fn is_challenge_page(html: &str, document: &Html) -> bool {
    let challenge_selector = css(
        "form#challenge-form, #challenge-form, .anomaly-modal, .anomaly-modal__title, .anomaly",
    );
    document.select(&challenge_selector).next().is_some()
        || html
            .to_ascii_lowercase()
            .contains("unfortunately, bots use duckduckgo too")
}

/// Extracts the destination URL from a DuckDuckGo result link.
///
/// Handles root-relative `/l/?uddg=...`, protocol-relative and absolute redirects, and
/// direct external links. Internal DuckDuckGo links (including ads served via
/// `y.js`) return `None`.
fn extract_ddg_url(href: &str) -> Option<String> {
    let href = href.trim();
    if href.is_empty() {
        return None;
    }
    let parsed = Url::parse(ENDPOINT).ok()?.join(href).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    if !is_duckduckgo_host(parsed.host_str()) {
        return Some(parsed.to_string());
    }
    if !matches!(parsed.path(), "/l/" | "/l") {
        return None;
    }
    let (_, value) = parsed.query_pairs().find(|(key, _)| key == "uddg")?;
    let target = value.trim();
    is_http_url(target).then(|| target.to_string())
}

fn is_duckduckgo_host(host: Option<&str>) -> bool {
    host.is_some_and(|host| {
        let host = host.to_ascii_lowercase();
        host == "duckduckgo.com" || host.ends_with(".duckduckgo.com")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = r#"
    <html><body>
      <div class="results">
        <div class="result results_links results_links_deep web-result">
          <div class="links_main links_deep result__body">
            <h2 class="result__title">
              <a rel="nofollow" class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.com%2Frust%3Fa%3D1%26utm_source%3Dddg&amp;rut=abc">Rust <b>async</b> guide</a>
            </h2>
            <a class="result__snippet" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.com%2Frust">
              Learn <b>async</b> Rust &amp; tokio.
            </a>
            <span class="result__url">example.com/rust</span>
          </div>
        </div>
        <div class="result result--ad result--ad--small">
          <h2 class="result__title">
            <a class="result__a" href="https://duckduckgo.com/y.js?ad_domain=shop.example">Sponsored result</a>
          </h2>
          <a class="result__snippet">Buy something.</a>
        </div>
        <div class="result results_links web-result">
          <h2 class="result__title">
            <a rel="nofollow" class="result__a" href="https://docs.rs/tokio/latest/tokio/">Tokio documentation</a>
          </h2>
          <div class="result__snippet">Async runtime for Rust.</div>
        </div>
      </div>
    </body></html>
    "#;

    #[test]
    fn parses_blocks_unwraps_redirects_and_skips_ads() {
        let results = parse_duckduckgo_html(FIXTURE).unwrap();
        assert_eq!(results.len(), 2);

        assert_eq!(results[0].title, "Rust async guide");
        assert_eq!(
            results[0].url,
            "https://example.com/rust?a=1&utm_source=ddg"
        );
        assert_eq!(results[0].snippet, "Learn async Rust & tokio.");
        assert_eq!(results[0].engine, "duckduckgo");
        assert_eq!(results[0].category, Category::General);

        assert_eq!(results[1].title, "Tokio documentation");
        assert_eq!(results[1].url, "https://docs.rs/tokio/latest/tokio/");
        assert_eq!(results[1].snippet, "Async runtime for Rust.");
    }

    #[test]
    fn fallback_scan_handles_missing_result_blocks() {
        let html = r#"
        <html><body>
          <section>
            <h2><a class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.org%2Fa">First result</a></h2>
            <a class="result__snippet" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.org%2Fa">First snippet.</a>
          </section>
          <section>
            <h2><a class="result__a" href="https://example.org/b">Second result</a></h2>
            <div class="result__snippet">Second snippet.</div>
          </section>
        </body></html>
        "#;
        let results = parse_duckduckgo_html(html).unwrap();
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].url, "https://example.org/a");
        assert_eq!(results[0].snippet, "First snippet.");
        assert_eq!(results[1].url, "https://example.org/b");
        assert_eq!(results[1].snippet, "Second snippet.");
    }

    #[test]
    fn no_results_page_is_an_empty_list() {
        let html = "<html><body><div class=\"no-results\">No results found.</div></body></html>";
        assert!(parse_duckduckgo_html(html).unwrap().is_empty());
    }

    #[test]
    fn bot_challenge_page_is_reported_as_error() {
        let html = r#"
        <html><body>
          <div class="anomaly-modal__title">Unfortunately, bots use DuckDuckGo too.</div>
          <form id="challenge-form"></form>
        </body></html>
        "#;
        let error = parse_duckduckgo_html(html).unwrap_err();
        assert!(error.to_string().contains("bot challenge"));
    }

    #[test]
    fn unwraps_root_relative_redirects_only_on_duckduckgo() {
        let html = r#"<a class="result__a" href="/l/?uddg=https%3A%2F%2Fexample.org%2Fa%3Fq%3D%25C0&amp;rut=x">A</a>"#;
        let results = parse_duckduckgo_html(html).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].url, "https://example.org/a?q=%C0");
        assert_eq!(
            extract_ddg_url("https://duckduckgo.com/y.js?uddg=https%3A%2F%2Fad.example"),
            None
        );
        assert_eq!(
            extract_ddg_url("/settings?uddg=https%3A%2F%2Fad.example"),
            None
        );
        assert_eq!(extract_ddg_url("/l/?uddg=javascript%3Aalert(1)"), None);
    }

    #[test]
    fn keeps_external_urls_with_an_uddg_parameter() {
        for url in [
            "https://other.example/l/?uddg=https%3A%2F%2Fexample.org",
            "https://duckduckgo.com.example/?uddg=local",
        ] {
            assert_eq!(extract_ddg_url(url).as_deref(), Some(url));
        }
    }

    #[test]
    fn extracts_urls_from_redirects_and_direct_links() {
        assert_eq!(
            extract_ddg_url("//duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.com%2Fa%3Fx%3D1&rut=z")
                .as_deref(),
            Some("https://example.com/a?x=1")
        );
        assert_eq!(
            extract_ddg_url("https://html.duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.com%2Fb")
                .as_deref(),
            Some("https://example.com/b")
        );
        assert_eq!(
            extract_ddg_url("https://example.com/direct").as_deref(),
            Some("https://example.com/direct")
        );
        assert_eq!(extract_ddg_url("https://duckduckgo.com/y.js?ad=1"), None);
        assert_eq!(
            extract_ddg_url("//duckduckgo.com/l/?uddg=javascript%3Aalert(1)"),
            None
        );
        assert_eq!(extract_ddg_url(""), None);
    }
}
