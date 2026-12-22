//! Lobsters engine backed by the public HTML search page.

use anyhow::{Context, Result};
use async_trait::async_trait;
use reqwest::Client;
use scraper::{ElementRef, Html, Selector};

use crate::engines::{
    build_result, html_to_text, normalize_text, send_request, EngineOptions, SearchEngine,
};
use crate::models::{is_http_url, Category, SearchResult};

const ENGINE_NAME: &str = "lobsters";
const SEARCH_URL: &str = "https://lobste.rs/search";
const SITE_BASE: &str = "https://lobste.rs";
const HTML_ACCEPT: &str = "text/html,application/xhtml+xml;q=0.9,*/*;q=0.8";

/// Lobsters search engine (`!lobsters`, category `news`).
pub struct LobstersEngine {
    client: Client,
}

impl LobstersEngine {
    pub fn new(client: Client) -> Self {
        Self { client }
    }
}

#[async_trait]
impl SearchEngine for LobstersEngine {
    fn name(&self) -> &'static str {
        ENGINE_NAME
    }

    fn bang(&self) -> &'static str {
        "lobsters"
    }

    fn category(&self) -> Category {
        Category::News
    }

    async fn search(&self, query: &str, opts: &EngineOptions) -> anyhow::Result<Vec<SearchResult>> {
        // Lobsters has no JSON search endpoint: `/search.json` answers HTTP
        // 404 and the JSON feeds (`/hottest.json`, `/newest.json`, ...) are
        // not searches. The public `/search` page is HTML, so it is parsed
        // here. All query parameters are URL-encoded by `reqwest`.
        let response = send_request(
            self.client
                .get(SEARCH_URL)
                .query(&[
                    ("q", query),
                    ("what", "stories"),
                    ("order", "relevance"),
                    ("page", "1"),
                ])
                .header(reqwest::header::ACCEPT, HTML_ACCEPT),
            opts,
        )
        .await?;

        let body = response
            .text()
            .await
            .context("failed to read response body")?;
        let results = parse_lobsters_html(&body)?;
        Ok(results.into_iter().take(opts.max_results).collect())
    }
}

/// Parses a Lobsters `/search` HTML page (`what=stories`).
///
/// Each `li.story` block provides the title link (`a.u-url`), tags, score and
/// comment count. Self posts link to `/s/...` and are resolved against
/// `https://lobste.rs`. The snippet combines tags, score and comments because
/// the search page does not include story descriptions.
pub fn parse_lobsters_html(html: &str) -> Result<Vec<SearchResult>> {
    let document = Html::parse_document(html);
    let story_selector = css("li.story");
    let title_selector = css("h2 a.u-url");
    let tags_selector = css("ul.tags a.tag");
    let score_selector = css(".voters a.upvoter");
    let comments_count_selector = css(".mobile_comments span");
    let comments_label_selector = css(".comments_label a");

    let mut results = Vec::new();
    for story in document.select(&story_selector) {
        let Some(anchor) = story.select(&title_selector).next() else {
            continue;
        };
        let Some(href) = anchor.value().attr("href") else {
            continue;
        };
        let Some(url) = resolve_story_url(href) else {
            continue;
        };
        let title = html_to_text(&anchor.inner_html());

        let tags: Vec<String> = story
            .select(&tags_selector)
            .map(|tag| html_to_text(&tag.inner_html()))
            .filter(|tag| !tag.is_empty())
            .collect();
        let score = story.select(&score_selector).next().and_then(|element| {
            normalize_text(&element.text().collect::<String>())
                .parse::<i64>()
                .ok()
        });
        let comments = comment_count(story, &comments_count_selector, &comments_label_selector);
        let snippet = story_snippet(&tags, score, comments);

        if let Some(result) = build_result(ENGINE_NAME, Category::News, &title, &url, &snippet) {
            results.push(result);
        }
    }
    Ok(results)
}

fn css(selector: &str) -> Selector {
    Selector::parse(selector).expect("static CSS selector must be valid")
}

fn resolve_story_url(href: &str) -> Option<String> {
    let href = href.trim();
    if href.is_empty() {
        return None;
    }
    let candidate = if let Some(rest) = href.strip_prefix("//") {
        format!("https://{rest}")
    } else if href.starts_with('/') {
        format!("{SITE_BASE}{href}")
    } else {
        href.to_string()
    };
    is_http_url(&candidate).then_some(candidate)
}

fn comment_count(
    story: ElementRef<'_>,
    count_selector: &Selector,
    label_selector: &Selector,
) -> Option<u32> {
    if let Some(element) = story.select(count_selector).next() {
        let text = normalize_text(&element.text().collect::<String>());
        if let Ok(count) = text.parse::<u32>() {
            return Some(count);
        }
    }
    let label = story.select(label_selector).next()?;
    let text = normalize_text(&html_to_text(&label.inner_html()));
    if text.eq_ignore_ascii_case("no comments") {
        return Some(0);
    }
    text.split_whitespace().next()?.parse::<u32>().ok()
}

fn story_snippet(tags: &[String], score: Option<i64>, comments: Option<u32>) -> String {
    let mut parts: Vec<String> = Vec::new();
    if !tags.is_empty() {
        parts.push(tags.join(", "));
    }
    if let Some(score) = score {
        let noun = if matches!(score, 1 | -1) {
            "point"
        } else {
            "points"
        };
        parts.push(format!("{score} {noun}"));
    }
    if let Some(comments) = comments {
        let noun = if comments == 1 { "comment" } else { "comments" };
        parts.push(format!("{comments} {noun}"));
    }
    parts.join(" · ")
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = r#"
    <html><body>
      <ol class="stories list">
        <li id="story_f41jg3" data-shortid="f41jg3" class="story">
          <div class="story_liner h-entry">
            <div class="voters"><a class="upvoter" href="/login">49</a></div>
            <div class="details">
              <h2 class="link h-cite u-repost-of">
                <a class="u-url" href="https://lore.kernel.org/lkml/rust-kernel/" rel="ugc noreferrer">Rust &amp; Linux kernel support</a>
              </h2>
              <ul class="tags" aria-label="Tags">
                <li><a class="tag tag_linux" href="/t/linux">linux</a></li>
                <li><a class="tag tag_rust" href="/t/rust">rust</a></li>
              </ul>
              <a class="domain" href="/domains/lore.kernel.org">lore.kernel.org</a>
              <div class="byline">
                <span class="comments_label">
                  <a href="/s/f41jg3/rust_support_for_linux_kernel">13 comments</a>
                </span>
              </div>
            </div>
          </div>
          <a href="/s/f41jg3/rust_support_for_linux_kernel" class="mobile_comments"><span>13</span></a>
        </li>
        <li id="story_jyl8yr" data-shortid="jyl8yr" class="story">
          <div class="story_liner h-entry">
            <div class="voters"><a class="upvoter" href="/login">1</a></div>
            <div class="details">
              <h2 class="link h-cite">
                <a class="u-url" href="/s/jyl8yr/what_you_should_ask_potential_employer">What should you ask a potential employer?</a>
              </h2>
              <ul class="tags" aria-label="Tags">
                <li><a class="tag tag_ask" href="/t/ask">ask</a></li>
                <li><a class="tag tag_practices" href="/t/practices">practices</a></li>
              </ul>
              <div class="byline">
                <span class="comments_label"><a href="/s/jyl8yr/what_you_should_ask_potential_employer">1 comment</a></span>
              </div>
            </div>
          </div>
          <a href="/s/jyl8yr/what_you_should_ask_potential_employer" class="mobile_comments"><span>1</span></a>
        </li>
        <li id="story_notags" data-shortid="notags" class="story">
          <div class="story_liner h-entry">
            <div class="voters"><a class="upvoter" href="/login">-2</a></div>
            <div class="details">
              <h2 class="link h-cite">
                <a class="u-url" href="https://example.org/no-tags">Story without tags or comments</a>
              </h2>
              <div class="byline">
                <span class="comments_label"><a href="/s/notags/story">no comments</a></span>
              </div>
            </div>
          </div>
        </li>
        <li id="story_badhref" data-shortid="badhref" class="story">
          <h2 class="link"><a class="u-url" href="javascript:alert(1)">Invalid link</a></h2>
        </li>
        <li id="story_nohref" data-shortid="nohref" class="story">
          <h2 class="link"><a class="u-url">Link without href</a></h2>
        </li>
      </ol>
    </body></html>
    "#;

    #[test]
    fn parses_stories_with_tags_score_and_comments() {
        let results = parse_lobsters_html(FIXTURE).unwrap();
        assert_eq!(results.len(), 3);

        let first = &results[0];
        assert_eq!(first.title, "Rust & Linux kernel support");
        assert_eq!(first.url, "https://lore.kernel.org/lkml/rust-kernel/");
        assert_eq!(first.snippet, "linux, rust · 49 points · 13 comments");
        assert_eq!(first.engine, "lobsters");
        assert_eq!(first.category, Category::News);
    }

    #[test]
    fn resolves_relative_self_post_urls_and_uses_singular_metadata() {
        let results = parse_lobsters_html(FIXTURE).unwrap();
        let second = &results[1];
        assert_eq!(second.title, "What should you ask a potential employer?");
        assert_eq!(
            second.url,
            "https://lobste.rs/s/jyl8yr/what_you_should_ask_potential_employer"
        );
        assert_eq!(second.snippet, "ask, practices · 1 point · 1 comment");
    }

    #[test]
    fn omits_missing_tags_and_parses_no_comments() {
        let results = parse_lobsters_html(FIXTURE).unwrap();
        let third = &results[2];
        assert_eq!(third.title, "Story without tags or comments");
        assert_eq!(third.url, "https://example.org/no-tags");
        assert_eq!(third.snippet, "-2 points · 0 comments");
    }

    #[test]
    fn empty_or_unrecognized_html_is_empty() {
        let html = r#"<html><body><ol class="stories list"></ol></body></html>"#;
        assert!(parse_lobsters_html(html).unwrap().is_empty());
        assert!(parse_lobsters_html("not html at all").unwrap().is_empty());
        assert!(parse_lobsters_html("").unwrap().is_empty());
    }

    #[test]
    fn resolves_only_absolute_http_urls() {
        assert_eq!(
            resolve_story_url("https://example.com/a").as_deref(),
            Some("https://example.com/a")
        );
        assert_eq!(
            resolve_story_url("/s/abc/title").as_deref(),
            Some("https://lobste.rs/s/abc/title")
        );
        assert_eq!(
            resolve_story_url("//example.com/b").as_deref(),
            Some("https://example.com/b")
        );
        assert_eq!(resolve_story_url("javascript:alert(1)"), None);
        assert_eq!(resolve_story_url("ftp://example.com/file"), None);
        assert_eq!(resolve_story_url("  "), None);
    }
}
