//! HTTP integration tests using fake engines. No real network access.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::Router;
use metaharbor::config::Config;
use metaharbor::engines::{EngineOptions, SearchEngine};
use metaharbor::models::{Category, SearchResult};
use metaharbor::web::{build_router, AppState};
use serde_json::{json, Value};
use tower::ServiceExt;

struct FakeEngine {
    name: &'static str,
    bang: &'static str,
    category: Category,
    results: Vec<SearchResult>,
    error: Option<&'static str>,
    delay: Option<Duration>,
    expected_query: Option<&'static str>,
}

impl FakeEngine {
    fn new(name: &'static str, bang: &'static str, category: Category) -> Self {
        Self {
            name,
            bang,
            category,
            results: Vec::new(),
            error: None,
            delay: None,
            expected_query: None,
        }
    }

    fn results(mut self, results: Vec<SearchResult>) -> Self {
        self.results = results;
        self
    }

    fn error(mut self, message: &'static str) -> Self {
        self.error = Some(message);
        self
    }

    fn delay(mut self, delay: Duration) -> Self {
        self.delay = Some(delay);
        self
    }

    fn expecting(mut self, query: &'static str) -> Self {
        self.expected_query = Some(query);
        self
    }
}

#[async_trait]
impl SearchEngine for FakeEngine {
    fn name(&self) -> &'static str {
        self.name
    }

    fn bang(&self) -> &'static str {
        self.bang
    }

    fn category(&self) -> Category {
        self.category
    }

    async fn search(
        &self,
        query: &str,
        _opts: &EngineOptions,
    ) -> anyhow::Result<Vec<SearchResult>> {
        if let Some(delay) = self.delay {
            tokio::time::sleep(delay).await;
        }
        if let Some(message) = self.error {
            anyhow::bail!("{message}");
        }
        if let Some(expected) = self.expected_query {
            if query != expected {
                anyhow::bail!("unexpected query: {query}");
            }
        }
        Ok(self.results.clone())
    }
}

fn engine(engine: FakeEngine) -> Arc<dyn SearchEngine> {
    Arc::new(engine)
}

fn item(engine: &str, title: &str, url: &str, snippet: &str, category: Category) -> SearchResult {
    SearchResult {
        title: title.to_string(),
        url: url.to_string(),
        snippet: snippet.to_string(),
        engine: engine.to_string(),
        category,
    }
}

fn app_with(config: Config, engines: Vec<Arc<dyn SearchEngine>>) -> Router {
    build_router(AppState::new(config, engines))
}

async fn read_response(response: axum::response::Response) -> (StatusCode, HeaderMap, String) {
    let status = response.status();
    let headers = response.headers().clone();
    let body = axum::body::to_bytes(response.into_body(), 2 * 1024 * 1024)
        .await
        .unwrap();
    (status, headers, String::from_utf8(body.to_vec()).unwrap())
}

async fn send(app: &Router, uri: &str) -> (StatusCode, HeaderMap, String) {
    let request = Request::builder().uri(uri).body(Body::empty()).unwrap();
    read_response(app.clone().oneshot(request).await.unwrap()).await
}

fn header_value(headers: &HeaderMap, name: header::HeaderName) -> Option<&str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

// ---------------------------------------------------------------------------
// /health
// ---------------------------------------------------------------------------

#[tokio::test]
async fn health_reports_ok_and_enabled_engines() {
    let app = app_with(
        Config::default(),
        vec![
            engine(FakeEngine::new("alpha", "a", Category::General)),
            engine(FakeEngine::new("beta", "b", Category::It)),
        ],
    );

    let (status, headers, body) = send(&app, "/health").await;
    assert_eq!(status, StatusCode::OK);
    assert!(header_value(&headers, header::CONTENT_TYPE)
        .unwrap()
        .starts_with("application/json"));
    let json: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(json, json!({"status": "ok", "engines": ["alpha", "beta"]}));
}

#[tokio::test]
async fn default_config_exposes_all_ten_engines_through_health_and_ui() {
    let app = build_router(AppState::from_config(Config::default()).unwrap());

    let (status, _, body) = send(&app, "/health").await;
    assert_eq!(status, StatusCode::OK);
    let json: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        json,
        json!({
            "status": "ok",
            "engines": [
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
        })
    );

    let (status, _, html) = send(&app, "/").await;
    assert_eq!(status, StatusCode::OK);
    for needle in [
        "!r",
        "reddit",
        "!gh",
        "github",
        "!npm",
        "npm",
        "!arxiv",
        "arxiv",
        "!lobsters",
        "lobsters",
    ] {
        assert!(html.contains(needle), "missing '{needle}' in home page");
    }
}

// ---------------------------------------------------------------------------
// JSON search, aliases, CORS
// ---------------------------------------------------------------------------

fn dedupe_app() -> Router {
    let alpha = FakeEngine::new("alpha", "a", Category::General).results(vec![
        item(
            "alpha",
            "Rust alpha",
            "https://example.com/rust/?utm_source=alpha&b=2&a=1#top",
            "short",
            Category::General,
        ),
        item(
            "alpha",
            "Alpha solo",
            "https://alpha.example/solo",
            "solo snippet",
            Category::General,
        ),
    ]);
    let beta = FakeEngine::new("beta", "b", Category::General).results(vec![
        item(
            "beta",
            "Rust beta",
            "https://example.com/rust?a=1&b=2",
            "beta has the longer snippet",
            Category::General,
        ),
        item(
            "beta",
            "Beta solo",
            "https://beta.example/solo",
            "beta solo snippet",
            Category::General,
        ),
    ]);
    app_with(Config::default(), vec![engine(alpha), engine(beta)])
}

#[tokio::test]
async fn json_search_dedupes_ranks_and_normalizes_urls() {
    let app = dedupe_app();
    let (status, headers, body) = send(&app, "/search?q=rust&format=json").await;

    assert_eq!(status, StatusCode::OK);
    assert!(header_value(&headers, header::CONTENT_TYPE)
        .unwrap()
        .starts_with("application/json"));
    assert_eq!(
        header_value(&headers, header::ACCESS_CONTROL_ALLOW_ORIGIN),
        Some("*")
    );

    let json: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(json["query"], "rust");
    assert_eq!(json["category"], "all");
    assert_eq!(json["warnings"], json!([]));
    assert_eq!(json.as_object().unwrap().len(), 4);

    let results = json["results"].as_array().unwrap();
    assert_eq!(results.len(), 3);
    assert_eq!(
        results[0],
        json!({
            "title": "Rust beta",
            "url": "https://example.com/rust?a=1&b=2",
            "snippet": "beta has the longer snippet",
            "engines": ["alpha", "beta"],
            "score": 22.0
        })
    );
    assert_eq!(
        results[0]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect::<Vec<_>>(),
        ["engines", "score", "snippet", "title", "url"]
    );
    assert_eq!(results[1]["url"], "https://alpha.example/solo");
    assert_eq!(results[1]["engines"], json!(["alpha"]));
    assert_eq!(results[1]["score"], 10.5);
    assert_eq!(results[2]["url"], "https://beta.example/solo");
    assert_eq!(results[2]["engines"], json!(["beta"]));
    assert_eq!(results[2]["score"], 10.5);
}

#[tokio::test]
async fn api_search_alias_returns_json_without_format_parameter() {
    let app = dedupe_app();
    let (status, headers, body) = send(&app, "/api/search?q=rust").await;
    assert_eq!(status, StatusCode::OK);
    assert!(header_value(&headers, header::CONTENT_TYPE)
        .unwrap()
        .starts_with("application/json"));
    let alias_json: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(alias_json["query"], "rust");
    assert_eq!(alias_json["results"].as_array().unwrap().len(), 3);

    let (_, _, format_body) = send(&app, "/search?q=rust&format=json").await;
    let format_json: Value = serde_json::from_str(&format_body).unwrap();
    assert_eq!(alias_json, format_json);

    let (status, _, _) = send(&app, "/api/search?q=rust&format=json").await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn format_parameter_is_case_insensitive() {
    let app = dedupe_app();
    let (status, headers, body) = send(&app, "/search?q=rust&format=JSON").await;
    assert_eq!(status, StatusCode::OK);
    assert!(header_value(&headers, header::CONTENT_TYPE)
        .unwrap()
        .starts_with("application/json"));
    let json: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(json["query"], "rust");
}

// ---------------------------------------------------------------------------
// HTML routes
// ---------------------------------------------------------------------------

fn html_app() -> Router {
    let alpha = FakeEngine::new("alpha", "a", Category::General).results(vec![item(
        "alpha",
        "Rust and Cargo",
        "https://example.com/rust",
        "A safe systems language.",
        Category::General,
    )]);
    let beta = FakeEngine::new("beta", "b", Category::It).results(vec![item(
        "beta",
        "Beta guide",
        "https://beta.example/guide",
        "Second source.",
        Category::It,
    )]);
    app_with(Config::default(), vec![engine(alpha), engine(beta)])
}

#[tokio::test]
async fn index_renders_home_page_with_form_bangs_and_engines() {
    let app = html_app();
    let (status, headers, body) = send(&app, "/").await;

    assert_eq!(status, StatusCode::OK);
    assert!(header_value(&headers, header::CONTENT_TYPE)
        .unwrap()
        .starts_with("text/html"));
    assert!(body.contains("<!DOCTYPE html>"));
    assert!(body.contains("<html lang=\"en\">"));
    assert!(body.contains("<title>MetaHarbor"));
    assert!(body.contains("action=\"/\""));
    assert!(body.contains("name=\"q\""));
    assert!(body.contains("role=\"search\""));
    assert!(body.contains("How bang commands work"));
    assert!(body.contains("<code>!a</code>"));
    assert!(body.contains("alpha"));
    assert!(body.contains("<style>"));
    assert!(!body.contains("<script"));
    assert!(!body.contains("<link rel=\"stylesheet\""));
    assert!(!body.contains("cdn."));
}

#[tokio::test]
async fn index_renders_results_for_query_and_shows_engines() {
    let app = html_app();
    let (status, headers, body) = send(&app, "/?q=rust").await;

    assert_eq!(status, StatusCode::OK);
    assert!(header_value(&headers, header::CONTENT_TYPE)
        .unwrap()
        .starts_with("text/html"));
    assert!(body.contains("Rust and Cargo"));
    assert!(body.contains("Beta guide"));
    assert!(body.contains("href=\"https://example.com/rust\""));
    assert!(body.contains("rel=\"noopener noreferrer\""));
    assert!(body.contains("2 results"));
    assert!(body.contains("Queried"));
    assert!(body.contains("class=\"result-card\""));
    assert!(body.contains("class=\"engine-badge\">alpha</span>"));
    assert!(!body.contains("<script"));
}

#[tokio::test]
async fn search_route_without_format_renders_html() {
    let app = html_app();
    let (status, headers, body) = send(&app, "/search?q=rust").await;
    assert_eq!(status, StatusCode::OK);
    assert!(header_value(&headers, header::CONTENT_TYPE)
        .unwrap()
        .starts_with("text/html"));
    assert!(body.contains("Rust and Cargo"));
    assert!(body.contains("action=\"/\""));
}

#[tokio::test]
async fn html_escapes_untrusted_query_results_and_warnings() {
    let alpha = FakeEngine::new("alpha", "a", Category::General).results(vec![item(
        "alpha",
        "<script>alert(\"title\")</script>",
        "https://example.com/unsafe",
        "<img src=x onerror=alert(1)>",
        Category::General,
    )]);
    let failing = FakeEngine::new("beta", "b", Category::General).error("<b>upstream</b> failed");
    let app = app_with(Config::default(), vec![engine(alpha), engine(failing)]);

    let (status, _, body) = send(&app, "/?q=%3Cb%3Erust%3C%2Fb%3E").await;
    assert_eq!(status, StatusCode::OK);
    assert!(!body.contains("<script>alert"));
    assert!(!body.contains("<img src=x"));
    assert!(!body.contains("<b>upstream</b>"));
    assert!(body.contains("&lt;script&gt;"));
    assert!(body.contains("&lt;img src=x onerror=alert(1)&gt;"));
    assert!(body.contains("&lt;b&gt;rust&lt;/b&gt;"));
    assert!(body.contains("beta: &lt;b&gt;upstream&lt;/b&gt; failed"));
    assert!(body.contains("Some sources did not respond"));
}

// ---------------------------------------------------------------------------
// Empty queries and bangs
// ---------------------------------------------------------------------------

#[tokio::test]
async fn empty_query_is_rejected_by_json_api_and_renders_form_in_html() {
    let app = html_app();

    for uri in [
        "/search?format=json",
        "/search?format=json&q=",
        "/search?format=json&q=%20%20%20",
        "/api/search",
        "/api/search?q=",
    ] {
        let (status, _, body) = send(&app, uri).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "uri: {uri}");
        let json: Value = serde_json::from_str(&body).unwrap();
        assert!(
            json["error"].as_str().unwrap().contains("query"),
            "uri: {uri}, body: {body}"
        );
    }

    for uri in ["/", "/?q=", "/?q=%20%20", "/search", "/search?q="] {
        let (status, _, body) = send(&app, uri).await;
        assert_eq!(status, StatusCode::OK, "uri: {uri}");
        assert!(body.contains("action=\"/\""));
        assert!(!body.contains("class=\"result-card\""));
    }
}

#[tokio::test]
async fn bang_without_search_terms_is_handled_as_empty_query() {
    let app = html_app();

    let (status, _, body) = send(&app, "/search?q=!a&format=json").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let json: Value = serde_json::from_str(&body).unwrap();
    assert!(json["error"].as_str().unwrap().contains("bang"));

    let (status, _, body) = send(&app, "/?q=!a").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Add a search query after the bang command."));
    assert!(body.contains("value=\"!a\""));
    assert!(!body.contains("class=\"result-card\""));
}

#[tokio::test]
async fn known_bang_queries_only_selected_engine() {
    let alpha = FakeEngine::new("alpha", "a", Category::General)
        .results(vec![item(
            "alpha",
            "Alpha bang result",
            "https://alpha.example/bang",
            "alpha snippet",
            Category::General,
        )])
        .expecting("rust");
    let beta = FakeEngine::new("beta", "b", Category::It).results(vec![item(
        "beta",
        "Beta should not appear",
        "https://beta.example/bang",
        "beta snippet",
        Category::It,
    )]);
    let app = app_with(Config::default(), vec![engine(alpha), engine(beta)]);

    let (status, _, body) = send(&app, "/search?q=!a+rust&format=json").await;
    assert_eq!(status, StatusCode::OK);
    let json: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(json["query"], "rust");
    assert_eq!(json["warnings"], json!([]));
    let results = json["results"].as_array().unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0]["title"], "Alpha bang result");
    assert_eq!(results[0]["engines"], json!(["alpha"]));

    let (status, _, html) = send(&app, "/?q=!a+rust").await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("Alpha bang result"));
    assert!(!html.contains("Beta should not appear"));
    assert!(html.contains("query was run only on the selected engine"));
    assert!(html.contains("<code>!a</code>"));
}

#[tokio::test]
async fn unknown_bang_searches_all_engines_with_warning() {
    let alpha = FakeEngine::new("alpha", "a", Category::General)
        .results(vec![item(
            "alpha",
            "Alpha result",
            "https://alpha.example/x",
            "alpha snippet",
            Category::General,
        )])
        .expecting("!nope rust");
    let beta = FakeEngine::new("beta", "b", Category::It)
        .results(vec![item(
            "beta",
            "Beta result",
            "https://beta.example/x",
            "beta snippet",
            Category::It,
        )])
        .expecting("!nope rust");
    let app = app_with(Config::default(), vec![engine(alpha), engine(beta)]);

    let (status, _, body) = send(&app, "/search?q=!nope+rust&format=json").await;
    assert_eq!(status, StatusCode::OK);
    let json: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(json["query"], "!nope rust");
    assert_eq!(
        json["warnings"],
        json!(["Unknown bang '!nope'; searched all enabled engines"])
    );
    let results = json["results"].as_array().unwrap();
    assert_eq!(results.len(), 2);
    assert!(results
        .iter()
        .any(|result| result["engines"] == json!(["alpha"])));
    assert!(results
        .iter()
        .any(|result| result["engines"] == json!(["beta"])));

    let (status, _, html) = send(&app, "/?q=!nope+rust").await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("Alpha result"));
    assert!(html.contains("Beta result"));
    assert!(html.contains("Unknown bang &#39;!nope&#39;") || html.contains("Unknown bang '!nope'"));
}

#[tokio::test]
async fn new_json_engine_bangs_and_categories_work_through_api() {
    let reddit = FakeEngine::new("reddit", "r", Category::News)
        .results(vec![item(
            "reddit",
            "Reddit rust hit",
            "https://www.reddit.com/r/rust/comments/abc/rust/",
            "r/rust",
            Category::News,
        )])
        .expecting("rust");
    let github = FakeEngine::new("github", "gh", Category::It)
        .results(vec![item(
            "github",
            "rust-lang/rust",
            "https://github.com/rust-lang/rust",
            "Rust repository · 100 stars",
            Category::It,
        )])
        .expecting("rust");
    let npm = FakeEngine::new("npm", "npm", Category::It)
        .results(vec![item(
            "npm",
            "rust-wasm",
            "https://www.npmjs.com/package/rust-wasm",
            "WASM bindings · v1.0.0",
            Category::It,
        )])
        .expecting("rust");
    let app = app_with(
        Config::default(),
        vec![engine(reddit), engine(github), engine(npm)],
    );

    for (uri, expected_title, engine_name) in [
        ("/api/search?q=!r+rust", "Reddit rust hit", "reddit"),
        ("/api/search?q=!gh+rust", "rust-lang/rust", "github"),
        ("/api/search?q=!npm+rust", "rust-wasm", "npm"),
    ] {
        let (status, _, body) = send(&app, uri).await;
        assert_eq!(status, StatusCode::OK, "uri: {uri}");
        let json: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(json["query"], "rust", "uri: {uri}");
        assert_eq!(json["warnings"], json!([]), "uri: {uri}");
        let results = json["results"].as_array().unwrap();
        assert_eq!(results.len(), 1, "uri: {uri}");
        assert_eq!(results[0]["title"], expected_title, "uri: {uri}");
        assert_eq!(results[0]["engines"], json!([engine_name]), "uri: {uri}");
    }

    let (status, _, body) = send(&app, "/api/search?q=rust&category=news").await;
    assert_eq!(status, StatusCode::OK);
    let news: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(news["results"].as_array().unwrap().len(), 1);
    assert_eq!(news["results"][0]["engines"], json!(["reddit"]));

    let (status, _, body) = send(&app, "/api/search?q=rust&category=it").await;
    assert_eq!(status, StatusCode::OK);
    let it: Value = serde_json::from_str(&body).unwrap();
    let it_results = it["results"].as_array().unwrap();
    assert_eq!(it_results.len(), 2);
    assert!(it_results
        .iter()
        .any(|result| result["engines"] == json!(["github"])));
    assert!(it_results
        .iter()
        .any(|result| result["engines"] == json!(["npm"])));

    let (status, _, body) = send(&app, "/api/search?q=!r+rust&category=it").await;
    assert_eq!(status, StatusCode::OK);
    let excluded: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(excluded["results"], json!([]));
    assert_eq!(
        excluded["warnings"],
        json!(["No enabled engine matches category 'it' for this search"])
    );
}

#[tokio::test]
async fn arxiv_and_lobsters_bangs_and_categories_work_through_api() {
    let arxiv = FakeEngine::new("arxiv", "arxiv", Category::It)
        .results(vec![item(
            "arxiv",
            "Attention Is All You Need",
            "https://arxiv.org/abs/1706.03762",
            "Transformer paper.",
            Category::It,
        )])
        .expecting("rust");
    let lobsters = FakeEngine::new("lobsters", "lobsters", Category::News)
        .results(vec![item(
            "lobsters",
            "Rust & Linux kernel support",
            "https://lore.kernel.org/lkml/rust-kernel/",
            "linux, rust · 49 points · 13 comments",
            Category::News,
        )])
        .expecting("rust");
    let app = app_with(Config::default(), vec![engine(arxiv), engine(lobsters)]);

    for (uri, expected_title, engine_name) in [
        (
            "/api/search?q=!arxiv+rust",
            "Attention Is All You Need",
            "arxiv",
        ),
        (
            "/api/search?q=!lobsters+rust",
            "Rust & Linux kernel support",
            "lobsters",
        ),
    ] {
        let (status, _, body) = send(&app, uri).await;
        assert_eq!(status, StatusCode::OK, "uri: {uri}");
        let json: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(json["query"], "rust", "uri: {uri}");
        assert_eq!(json["warnings"], json!([]), "uri: {uri}");
        let results = json["results"].as_array().unwrap();
        assert_eq!(results.len(), 1, "uri: {uri}");
        assert_eq!(results[0]["title"], expected_title, "uri: {uri}");
        assert_eq!(results[0]["engines"], json!([engine_name]), "uri: {uri}");
    }

    let (status, _, body) = send(&app, "/api/search?q=rust&category=it").await;
    assert_eq!(status, StatusCode::OK);
    let it: Value = serde_json::from_str(&body).unwrap();
    let it_results = it["results"].as_array().unwrap();
    assert_eq!(it_results.len(), 1);
    assert_eq!(it_results[0]["engines"], json!(["arxiv"]));

    let (status, _, body) = send(&app, "/api/search?q=rust&category=news").await;
    assert_eq!(status, StatusCode::OK);
    let news: Value = serde_json::from_str(&body).unwrap();
    let news_results = news["results"].as_array().unwrap();
    assert_eq!(news_results.len(), 1);
    assert_eq!(news_results[0]["engines"], json!(["lobsters"]));

    let (status, _, body) = send(&app, "/api/search?q=!lobsters+rust&category=it").await;
    assert_eq!(status, StatusCode::OK);
    let excluded: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(excluded["results"], json!([]));
    assert_eq!(
        excluded["warnings"],
        json!(["No enabled engine matches category 'it' for this search"])
    );
}

// ---------------------------------------------------------------------------
// Categories
// ---------------------------------------------------------------------------

fn category_app() -> Router {
    let general = FakeEngine::new("gen", "g", Category::General).results(vec![item(
        "gen",
        "General hit",
        "https://general.example/",
        "general",
        Category::General,
    )]);
    let it = FakeEngine::new("it", "i", Category::It).results(vec![item(
        "it",
        "IT hit",
        "https://it.example/",
        "it",
        Category::It,
    )]);
    let news = FakeEngine::new("news", "n", Category::News).results(vec![item(
        "news",
        "News hit",
        "https://news.example/",
        "news",
        Category::News,
    )]);
    app_with(
        Config::default(),
        vec![engine(general), engine(it), engine(news)],
    )
}

#[tokio::test]
async fn category_filter_limits_engines_and_is_echoed_in_json() {
    let app = category_app();

    for (category, expected_title, unexpected) in [
        ("general", "General hit", ["IT hit", "News hit"]),
        ("it", "IT hit", ["General hit", "News hit"]),
        ("news", "News hit", ["General hit", "IT hit"]),
    ] {
        let uri = format!("/search?q=test&format=json&category={category}");
        let (status, _, body) = send(&app, &uri).await;
        assert_eq!(status, StatusCode::OK, "uri: {uri}");
        let json: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(json["category"], category);
        assert_eq!(json["warnings"], json!([]));
        let results = json["results"].as_array().unwrap();
        assert_eq!(results.len(), 1, "uri: {uri}");
        assert_eq!(results[0]["title"], expected_title);
        for title in unexpected {
            assert!(!body.contains(title), "unexpected '{title}' in {body}");
        }
    }

    let (status, _, body) = send(&app, "/search?q=test&format=json&category=all").await;
    assert_eq!(status, StatusCode::OK);
    let json: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(json["category"], "all");
    assert_eq!(json["results"].as_array().unwrap().len(), 3);
}

#[tokio::test]
async fn invalid_category_is_a_json_error_but_falls_back_for_html() {
    let app = category_app();

    let (status, _, body) = send(&app, "/search?q=test&format=json&category=sport").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let json: Value = serde_json::from_str(&body).unwrap();
    assert!(json["error"].as_str().unwrap().contains("invalid category"));
    assert!(!body.contains("General hit"));

    let (status, _, body) = send(&app, "/?q=test&category=it").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("IT hit"));
    assert!(!body.contains("General hit"));
    assert!(!body.contains("News hit"));
    assert!(body.contains("aria-current=\"page\">IT</a>"));

    let (status, _, body) = send(&app, "/?q=test&category=sport").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("General hit"));
    assert!(body.contains("IT hit"));
    assert!(body.contains("News hit"));
}

#[tokio::test]
async fn bang_respects_category_filter() {
    let app = html_app();
    // `!a` selects alpha (general); asking for the IT category leaves no engine.
    let (status, _, body) = send(&app, "/search?q=!a+rust&format=json&category=it").await;
    assert_eq!(status, StatusCode::OK);
    let json: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(json["results"], json!([]));
    assert_eq!(
        json["warnings"],
        json!(["No enabled engine matches category 'it' for this search"])
    );
}

// ---------------------------------------------------------------------------
// Partial failures and limits
// ---------------------------------------------------------------------------

#[tokio::test]
async fn failed_and_slow_engines_become_warnings_without_failing_request() {
    let config = Config {
        timeout_ms: 30,
        max_results: 10,
        ..Config::default()
    };
    let good = FakeEngine::new("alpha", "a", Category::General).results(vec![item(
        "alpha",
        "Good hit",
        "https://good.example/",
        "survives",
        Category::General,
    )]);
    let bad = FakeEngine::new("beta", "b", Category::General).error("upstream exploded");
    let slow = FakeEngine::new("gamma", "c", Category::General).delay(Duration::from_millis(300));
    let app = app_with(config, vec![engine(good), engine(bad), engine(slow)]);

    let (status, _, body) = send(&app, "/search?q=rust&format=json").await;
    assert_eq!(status, StatusCode::OK);
    let json: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        json["warnings"],
        json!(["beta: upstream exploded", "gamma: timed out after 30 ms"])
    );
    let results = json["results"].as_array().unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0]["title"], "Good hit");

    let (status, _, html) = send(&app, "/?q=rust").await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("Good hit"));
    assert!(html.contains("beta: upstream exploded"));
    assert!(html.contains("gamma: timed out after 30 ms"));
    assert!(html.contains("Some sources did not respond"));
}

#[tokio::test]
async fn all_engines_failing_returns_empty_success_with_warnings() {
    let first = FakeEngine::new("alpha", "a", Category::General).error("down");
    let second = FakeEngine::new("beta", "b", Category::General).error("also down");
    let app = app_with(Config::default(), vec![engine(first), engine(second)]);

    let (status, _, body) = send(&app, "/search?q=rust&format=json").await;
    assert_eq!(status, StatusCode::OK);
    let json: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(json["results"], json!([]));
    assert_eq!(json["warnings"], json!(["alpha: down", "beta: also down"]));

    let (status, _, html) = send(&app, "/?q=rust").await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("Nothing found"));
    assert!(html.contains("alpha: down"));
}

#[tokio::test]
async fn max_results_limits_json_and_html_output() {
    let results: Vec<SearchResult> = (0..5)
        .map(|index| {
            item(
                "alpha",
                &format!("Result {index}"),
                &format!("https://example.com/{index}"),
                "snippet",
                Category::General,
            )
        })
        .collect();
    let config = Config {
        max_results: 2,
        ..Config::default()
    };
    let app = app_with(
        config,
        vec![engine(
            FakeEngine::new("alpha", "a", Category::General).results(results),
        )],
    );

    let (status, _, body) = send(&app, "/search?q=test&format=json").await;
    assert_eq!(status, StatusCode::OK);
    let json: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(json["results"].as_array().unwrap().len(), 2);
    assert_eq!(json["results"][0]["title"], "Result 0");
    assert_eq!(json["results"][1]["title"], "Result 1");

    let (status, _, html) = send(&app, "/?q=test").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(html.matches("class=\"result-card\"").count(), 2);
    assert!(html.contains("2 results"));
    assert!(!html.contains("Result 2"));
}

// ---------------------------------------------------------------------------
// OpenSearch
// ---------------------------------------------------------------------------

#[tokio::test]
async fn opensearch_descriptor_uses_request_host_and_forwarded_proto() {
    let app = html_app();
    let request = Request::builder()
        .uri("/opensearch.xml")
        .header(header::HOST, "search.example.test:8443")
        .header("x-forwarded-proto", "https")
        .body(Body::empty())
        .unwrap();
    let (status, headers, body) = read_response(app.oneshot(request).await.unwrap()).await;

    assert_eq!(status, StatusCode::OK);
    assert!(header_value(&headers, header::CONTENT_TYPE)
        .unwrap()
        .starts_with("application/opensearchdescription+xml"));
    assert!(body.contains("<ShortName>MetaHarbor</ShortName>"));
    assert!(body.contains("template=\"https://search.example.test:8443/?q={searchTerms}\""));
    assert!(body.contains("http://a9.com/-/spec/opensearch/1.1/"));
}

#[tokio::test]
async fn opensearch_descriptor_falls_back_for_missing_or_bad_host() {
    let app = html_app();
    let request = Request::builder()
        .uri("/opensearch.xml")
        .header(header::HOST, "bad host\"><x>")
        .body(Body::empty())
        .unwrap();
    let (status, _, body) = read_response(app.oneshot(request).await.unwrap()).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("template=\"http://localhost:8080/?q={searchTerms}\""));
    assert!(!body.contains("<x>"));
}
