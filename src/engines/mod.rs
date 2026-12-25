//! Search engine abstraction, built-in engines and the engine registry.

mod arxiv;
mod duckduckgo;
mod github;
mod hackernews;
mod lobsters;
mod mojeek;
mod npm;
mod reddit;
mod stackoverflow;
mod wikipedia;

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use reqwest::{Client, RequestBuilder};
use scraper::{ElementRef, Html, Node};

use crate::config::Config;

pub use crate::models::{Category, SearchResult};
pub use arxiv::{arxiv_api_url, parse_arxiv_xml, ArxivEngine};
pub use duckduckgo::{parse_duckduckgo_html, DuckDuckGoEngine};
pub use github::{parse_github_json, GitHubEngine};
pub use hackernews::{parse_hackernews_json, HackerNewsEngine};
pub use lobsters::{parse_lobsters_html, LobstersEngine};
pub use mojeek::{parse_mojeek_html, MojeekEngine};
pub use npm::{parse_npm_json, NpmEngine};
pub use reddit::{parse_reddit_json, RedditEngine};
pub use stackoverflow::{parse_stackoverflow_json, StackOverflowEngine};
pub use wikipedia::{parse_wikipedia_json, WikipediaEngine};

/// Limits and budget passed to every engine invocation.
#[derive(Debug, Clone)]
pub struct EngineOptions {
    /// Per-engine timeout. Engines apply it to HTTP requests, while the
    /// orchestrator additionally enforces it around the whole `search` future.
    pub timeout: Duration,
    /// Maximum number of results an engine should return.
    pub max_results: usize,
}

impl EngineOptions {
    pub fn new(timeout: Duration, max_results: usize) -> Self {
        Self {
            timeout,
            max_results,
        }
    }
}

/// A source of search results.
#[async_trait]
pub trait SearchEngine: Send + Sync {
    fn name(&self) -> &'static str;
    fn bang(&self) -> &'static str;
    fn category(&self) -> Category;
    async fn search(&self, query: &str, opts: &EngineOptions) -> anyhow::Result<Vec<SearchResult>>;
}

/// Holds the enabled engines for the lifetime of the server.
#[derive(Clone)]
pub struct EngineRegistry {
    engines: Vec<Arc<dyn SearchEngine>>,
}

impl EngineRegistry {
    /// Creates a registry from an explicit list of engines.
    pub fn new(engines: Vec<Arc<dyn SearchEngine>>) -> Self {
        Self { engines }
    }

    /// Builds the enabled built-in engines from configuration.
    pub fn from_config(config: &Config) -> Result<Self> {
        config.validate()?;
        let client = build_http_client(config)?;
        let mut seen = HashSet::new();
        let mut engines: Vec<Arc<dyn SearchEngine>> = Vec::new();

        for name in &config.engines {
            if !seen.insert(name.as_str()) {
                continue;
            }
            let engine: Arc<dyn SearchEngine> = match name.as_str() {
                "wikipedia" => Arc::new(WikipediaEngine::new(client.clone())),
                "duckduckgo" => Arc::new(DuckDuckGoEngine::new(client.clone())),
                "mojeek" => Arc::new(MojeekEngine::new(client.clone())),
                "hackernews" => Arc::new(HackerNewsEngine::new(client.clone())),
                "stackoverflow" => Arc::new(StackOverflowEngine::new(client.clone())),
                "reddit" => Arc::new(RedditEngine::new(client.clone())),
                "github" => Arc::new(GitHubEngine::new(client.clone())),
                "npm" => Arc::new(NpmEngine::new(client.clone())),
                "arxiv" => Arc::new(ArxivEngine::new(client.clone())),
                "lobsters" => Arc::new(LobstersEngine::new(client.clone())),
                other => bail!("unknown engine '{other}'"),
            };
            engines.push(engine);
        }

        Ok(Self { engines })
    }

    /// Enabled engines in configured order.
    pub fn engines(&self) -> &[Arc<dyn SearchEngine>] {
        &self.engines
    }

    /// Consumes the registry and returns the engine list.
    pub fn into_engines(self) -> Vec<Arc<dyn SearchEngine>> {
        self.engines
    }

    /// Engine names in configured order.
    pub fn names(&self) -> Vec<&'static str> {
        self.engines.iter().map(|engine| engine.name()).collect()
    }

    /// Finds an enabled engine by bang, case-insensitively.
    pub fn find_by_bang(&self, bang: &str) -> Option<Arc<dyn SearchEngine>> {
        self.engines
            .iter()
            .find(|engine| engine.bang().eq_ignore_ascii_case(bang))
            .cloned()
    }

    /// Finds an enabled engine by name, case-insensitively.
    pub fn find_by_name(&self, name: &str) -> Option<Arc<dyn SearchEngine>> {
        self.engines
            .iter()
            .find(|engine| engine.name().eq_ignore_ascii_case(name))
            .cloned()
    }
}

fn build_http_client(config: &Config) -> Result<Client> {
    let mut builder = Client::builder()
        .user_agent(config.user_agent.clone())
        .connect_timeout(Duration::from_millis(config.timeout_ms))
        .redirect(reqwest::redirect::Policy::limited(5));

    if let Some(proxy) = config.proxy.as_deref() {
        let proxy =
            reqwest::Proxy::all(proxy).with_context(|| format!("invalid proxy URL '{proxy}'"))?;
        builder = builder.proxy(proxy);
    }

    builder.build().context("failed to build HTTP client")
}

const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

/// Read only successful responses. Count actual bytes after decompression:
/// Content-Length may be absent or may refer to compressed data.
pub(crate) async fn send_request(request: RequestBuilder, opts: &EngineOptions) -> Result<Vec<u8>> {
    let mut response = request
        .timeout(opts.timeout)
        .send()
        .await
        .context("request failed")?;
    let status = response.status();
    if !status.is_success() {
        bail!("server returned HTTP {status}");
    }
    if response
        .content_length()
        .is_some_and(|len| len > MAX_RESPONSE_BYTES as u64)
    {
        bail!("response exceeds size limit of {MAX_RESPONSE_BYTES} bytes");
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .context("failed to read response body")?
    {
        if chunk.len() > MAX_RESPONSE_BYTES - body.len() {
            bail!("response exceeds size limit of {MAX_RESPONSE_BYTES} bytes");
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

static PARSER_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);

async fn parse_response(
    body: Vec<u8>,
    max_results: usize,
    parse: impl FnOnce(&str) -> Result<Vec<SearchResult>> + Send + 'static,
) -> Result<Vec<SearchResult>> {
    // A running blocking job cannot be cancelled. Keep its permit in the job
    // even if the engine timeout drops the future waiting for its result.
    let permit = PARSER_SLOTS.acquire().await?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let results = parse(&String::from_utf8_lossy(&body))?;
        Ok(results.into_iter().take(max_results).collect())
    })
    .await
    .context("response parser task failed")?
}

/// Collapses all runs of whitespace into single spaces and trims the result.
pub(crate) fn normalize_text(input: &str) -> String {
    input.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Converts an HTML fragment to plain text.
///
/// Inline markup stays glued to neighbouring text (`<b>foo</b>.` becomes
/// `foo.`), while block boundaries and `<br>` introduce spaces. Entities are
/// decoded by the HTML parser and whitespace is normalized.
pub(crate) fn html_to_text(input: &str) -> String {
    let fragment = Html::parse_fragment(input);
    let mut out = String::new();
    collect_element_text(fragment.root_element(), &mut out);
    normalize_text(&out)
}

fn collect_element_text(element: ElementRef<'_>, out: &mut String) {
    for child in element.children() {
        match child.value() {
            Node::Text(text) => out.push_str(text),
            Node::Element(_) => {
                if let Some(child_element) = ElementRef::wrap(child) {
                    let block = is_block_element(child_element.value().name());
                    if block && needs_space(out) {
                        out.push(' ');
                    }
                    collect_element_text(child_element, out);
                    if block && needs_space(out) {
                        out.push(' ');
                    }
                }
            }
            _ => {}
        }
    }
}

fn needs_space(out: &str) -> bool {
    !out.is_empty() && !out.chars().last().is_some_and(char::is_whitespace)
}

fn is_block_element(name: &str) -> bool {
    matches!(
        name,
        "address"
            | "article"
            | "aside"
            | "blockquote"
            | "br"
            | "dd"
            | "div"
            | "dl"
            | "dt"
            | "figcaption"
            | "figure"
            | "footer"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "header"
            | "hr"
            | "li"
            | "main"
            | "nav"
            | "ol"
            | "p"
            | "pre"
            | "section"
            | "table"
            | "td"
            | "th"
            | "tr"
            | "ul"
    )
}

/// Builds a normalized [`SearchResult`], rejecting empty titles and non-HTTP
/// URLs.
pub(crate) fn build_result(
    engine: &str,
    category: Category,
    title: &str,
    url: &str,
    snippet: &str,
) -> Option<SearchResult> {
    let url = url.trim();
    if !crate::models::is_http_url(url) {
        return None;
    }
    let title = normalize_text(title);
    if title.is_empty() {
        return None;
    }
    Some(SearchResult {
        title,
        url: url.to_string(),
        snippet: normalize_text(snippet),
        engine: engine.to_string(),
        category,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn html_to_text_keeps_inline_text_together_and_decodes_entities() {
        let text = html_to_text(
            "<p>Hello <b>world</b>, it&#39;s <code>Rust</code> &amp; friends.</p><p>Next<br>line</p>",
        );
        assert_eq!(text, "Hello world, it's Rust & friends. Next line");
    }

    #[test]
    fn html_to_text_collapses_whitespace() {
        assert_eq!(html_to_text("  a \n\t b&nbsp;&nbsp;c  "), "a b c");
        assert_eq!(html_to_text(""), "");
    }

    #[test]
    fn build_result_rejects_bad_inputs() {
        assert!(build_result(
            "x",
            Category::General,
            " ",
            "https://example.com",
            "snippet"
        )
        .is_none());
        assert!(build_result(
            "x",
            Category::General,
            "Title",
            "javascript:alert(1)",
            "snippet"
        )
        .is_none());
        let result = build_result(
            "x",
            Category::It,
            "  A   title ",
            " https://example.com/a ",
            " a \n snippet ",
        )
        .unwrap();
        assert_eq!(result.title, "A title");
        assert_eq!(result.url, "https://example.com/a");
        assert_eq!(result.snippet, "a snippet");
        assert_eq!(result.engine, "x");
        assert_eq!(result.category, Category::It);
    }

    #[test]
    fn registry_from_default_config_builds_ten_engines() {
        let registry = EngineRegistry::from_config(&Config::default()).unwrap();
        assert_eq!(
            registry.names(),
            [
                "wikipedia",
                "duckduckgo",
                "mojeek",
                "hackernews",
                "stackoverflow",
                "reddit",
                "github",
                "npm",
                "arxiv",
                "lobsters"
            ]
        );
        assert_eq!(registry.engines().len(), 10);

        let bangs: Vec<&str> = registry
            .engines()
            .iter()
            .map(|engine| engine.bang())
            .collect();
        assert_eq!(
            bangs,
            ["w", "ddg", "mjk", "hn", "so", "r", "gh", "npm", "arxiv", "lobsters"]
        );

        assert_eq!(registry.find_by_bang("W").unwrap().name(), "wikipedia");
        assert_eq!(registry.find_by_bang("ddg").unwrap().name(), "duckduckgo");
        assert_eq!(registry.find_by_bang("mjk").unwrap().name(), "mojeek");
        assert_eq!(registry.find_by_bang("hn").unwrap().name(), "hackernews");
        assert_eq!(registry.find_by_bang("so").unwrap().name(), "stackoverflow");
        assert_eq!(registry.find_by_bang("r").unwrap().name(), "reddit");
        assert_eq!(registry.find_by_bang("gh").unwrap().name(), "github");
        assert_eq!(registry.find_by_bang("npm").unwrap().name(), "npm");
        assert_eq!(registry.find_by_bang("arxiv").unwrap().name(), "arxiv");
        assert_eq!(
            registry.find_by_bang("LOBSTERS").unwrap().name(),
            "lobsters"
        );
        assert_eq!(
            registry.find_by_bang("R").unwrap().category(),
            Category::News
        );
        assert_eq!(
            registry.find_by_bang("GH").unwrap().category(),
            Category::It
        );
        assert_eq!(
            registry.find_by_bang("NPM").unwrap().category(),
            Category::It
        );
        assert_eq!(
            registry.find_by_bang("ARXIV").unwrap().category(),
            Category::It
        );
        assert_eq!(
            registry.find_by_bang("Lobsters").unwrap().category(),
            Category::News
        );
        assert!(registry.find_by_bang("nope").is_none());
        assert_eq!(registry.find_by_name("Mojeek").unwrap().bang(), "mjk");
        assert_eq!(registry.find_by_name("Reddit").unwrap().bang(), "r");
        assert_eq!(registry.find_by_name("GitHub").unwrap().bang(), "gh");
        assert_eq!(registry.find_by_name("npm").unwrap().bang(), "npm");
        assert_eq!(registry.find_by_name("arXiv").unwrap().bang(), "arxiv");
        assert_eq!(
            registry.find_by_name("Lobsters").unwrap().bang(),
            "lobsters"
        );
    }

    #[test]
    fn registry_deduplicates_configured_engines() {
        let config = Config {
            engines: vec!["wikipedia".into(), "wikipedia".into(), "mojeek".into()],
            ..Config::default()
        };
        let registry = EngineRegistry::from_config(&config).unwrap();
        assert_eq!(registry.names(), ["wikipedia", "mojeek"]);
    }

    #[tokio::test]
    async fn slow_parser_cannot_hold_up_another_engines_results() {
        use crate::{models::CategoryFilter, search::execute_search};
        struct FixtureEngine(&'static str);
        #[async_trait]
        impl SearchEngine for FixtureEngine {
            fn name(&self) -> &'static str {
                self.0
            }
            fn bang(&self) -> &'static str {
                self.0
            }
            fn category(&self) -> Category {
                Category::General
            }
            async fn search(&self, _: &str, opts: &EngineOptions) -> Result<Vec<SearchResult>> {
                let slow = self.0 == "slow";
                let body = br#"<a class="title" href="https://example.org/a">Page</a>"#;
                parse_response(body.to_vec(), opts.max_results, move |html| {
                    if slow {
                        std::thread::sleep(Duration::from_millis(700));
                    }
                    parse_mojeek_html(html)
                })
                .await
            }
        }
        let engines: Vec<Arc<dyn SearchEngine>> = vec![
            Arc::new(FixtureEngine("slow")),
            Arc::new(FixtureEngine("fast")),
        ];
        let opts = EngineOptions::new(Duration::from_millis(200), 10);
        let start = std::time::Instant::now();
        let outcome = execute_search("fixture", CategoryFilter::All, &engines, &opts).await;
        assert!(
            start.elapsed() < Duration::from_millis(550),
            "slow parser blocked the response"
        );
        assert_eq!(outcome.response.warnings, ["slow: timed out after 200 ms"]);
        assert_eq!(outcome.response.results.len(), 1);
        assert_eq!(outcome.response.results[0].engines, ["fast"]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    async fn concurrent_parser_jobs_share_a_limit_across_searches() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let mut jobs = tokio::task::JoinSet::new();
        for _ in 0..8 {
            let active = active.clone();
            let peak = peak.clone();
            jobs.spawn(parse_response(Vec::new(), 10, move |_| {
                let count = active.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(count, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(25));
                active.fetch_sub(1, Ordering::SeqCst);
                Ok(Vec::new())
            }));
        }
        while let Some(job) = jobs.join_next().await {
            job.unwrap().unwrap();
        }
        assert!(
            peak.load(Ordering::SeqCst) <= 4,
            "too many concurrent parsers: {peak:?}"
        );
    }

    #[tokio::test]
    async fn send_request_rejects_oversize_content_length_and_chunked_streams() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            for encoding in ["Content-Length: 4194305", "Transfer-Encoding: chunked"] {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = [0; 1024];
                let _ = stream.read(&mut request);
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\n{encoding}\r\nConnection: close\r\n\r\n"
                )
                .unwrap();
                if encoding.starts_with("Transfer") {
                    let chunk = format!("10000\r\n{}\r\n", "x".repeat(65536));
                    // No terminating chunk: enforce the limit before EOF.
                    for _ in 0..65 {
                        if stream.write_all(chunk.as_bytes()).is_err() {
                            break;
                        }
                    }
                }
            }
        });
        let client = Client::builder().no_proxy().build().unwrap();
        let opts = EngineOptions::new(Duration::from_secs(5), 10);
        for _ in 0..2 {
            let error = send_request(client.get(&url), &opts).await.unwrap_err();
            assert!(error.to_string().contains("size limit"), "{error:#}");
        }
        server.join().unwrap();
    }

    #[tokio::test]
    async fn send_request_turns_http_error_statuses_into_errors() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            for status in ["503 Service Unavailable", "429 Too Many Requests"] {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = [0u8; 1024];
                let _ = stream.read(&mut request);
                let response =
                    format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                stream.write_all(response.as_bytes()).unwrap();
            }
        });

        let client = Client::builder()
            .user_agent("MetaHarborTest/1.0")
            .no_proxy()
            .build()
            .unwrap();
        let opts = EngineOptions::new(Duration::from_secs(5), 10);
        let url = format!("http://{addr}/");
        for expected in ["503", "429"] {
            let error = send_request(client.get(&url), &opts).await.unwrap_err();
            assert!(
                error.to_string().contains(expected),
                "unexpected error: {error}"
            );
        }
        server.join().unwrap();
    }
}
