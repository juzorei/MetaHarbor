//! HTTP layer: HTML UI, JSON API, health check and OpenSearch descriptor.

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use maud::{html, Html as MaudHtml, DOCTYPE};
use serde::{Deserialize, Serialize};
use tower_http::cors::{Any, CorsLayer};
use tower_http::trace::TraceLayer;
use url::{form_urlencoded, Url};

use crate::config::Config;
use crate::engines::{EngineOptions, EngineRegistry, SearchEngine};
use crate::models::{is_http_url, Category, CategoryFilter, RankedResult};
use crate::search::{execute_search, parse_bang, SearchOutcome};

const SITE_NAME: &str = "MetaHarbor";
const FAVICON: &str = "data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 40 40'%3E%3Crect width='40' height='40' rx='10' fill='%230b5d5a'/%3E%3Cpath d='M9 27V14l7 8 6-11 8 16' fill='none' stroke='%23fbf7ee' stroke-width='3' stroke-linecap='round' stroke-linejoin='round'/%3E%3C/svg%3E";

/// Shared application state.
#[derive(Clone)]
pub struct AppState {
    config: Arc<Config>,
    engines: Arc<Vec<Arc<dyn SearchEngine>>>,
}

impl AppState {
    /// Builds state from a configuration and an explicit engine list.
    pub fn new(config: Config, engines: Vec<Arc<dyn SearchEngine>>) -> Self {
        Self {
            config: Arc::new(config),
            engines: Arc::new(engines),
        }
    }

    /// Builds state and the enabled built-in engines from configuration.
    pub fn from_config(config: Config) -> anyhow::Result<Self> {
        let registry = EngineRegistry::from_config(&config)?;
        Ok(Self::new(config, registry.into_engines()))
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    pub fn engines(&self) -> &[Arc<dyn SearchEngine>] {
        &self.engines
    }

    fn engine_options(&self) -> EngineOptions {
        EngineOptions::new(
            Duration::from_millis(self.config.timeout_ms),
            self.config.max_results,
        )
    }
}

/// Builds the Axum router with tracing and permissive CORS for the read-only
/// API.
pub fn build_router(state: AppState) -> Router {
    let cors = CorsLayer::new()
        .allow_origin(Any)
        .allow_methods(Any)
        .allow_headers(Any);

    Router::new()
        .route("/", get(index))
        .route("/search", get(search))
        .route("/api/search", get(api_search))
        .route("/health", get(health))
        .route("/opensearch.xml", get(opensearch))
        .layer(TraceLayer::new_for_http())
        .layer(cors)
        .with_state(state)
}

#[derive(Debug, Default, Deserialize)]
struct SearchParams {
    q: Option<String>,
    category: Option<String>,
    format: Option<String>,
}

#[derive(Debug, Serialize)]
struct HealthResponse {
    status: &'static str,
    engines: Vec<&'static str>,
}

#[derive(Debug, Serialize)]
struct ErrorResponse {
    error: String,
}

async fn index(State(state): State<AppState>, Query(params): Query<SearchParams>) -> Response {
    let (raw_query, category) = html_params(params);
    render_or_search(&state, raw_query, category).await
}

async fn search(State(state): State<AppState>, Query(params): Query<SearchParams>) -> Response {
    let wants_json = params
        .format
        .as_deref()
        .is_some_and(|format| format.trim().eq_ignore_ascii_case("json"));
    if wants_json {
        return json_search_response(&state, params).await;
    }

    let (raw_query, category) = html_params(params);
    render_or_search(&state, raw_query, category).await
}

async fn api_search(State(state): State<AppState>, Query(params): Query<SearchParams>) -> Response {
    json_search_response(&state, params).await
}

async fn health(State(state): State<AppState>) -> Json<HealthResponse> {
    Json(HealthResponse {
        status: "ok",
        engines: state.engines().iter().map(|engine| engine.name()).collect(),
    })
}

async fn opensearch(headers: HeaderMap) -> Response {
    let host = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .map(sanitize_host)
        .filter(|host| !host.is_empty())
        .unwrap_or_else(|| "localhost:8080".to_string());
    let scheme = headers
        .get("x-forwarded-proto")
        .and_then(|value| value.to_str().ok())
        .map(|value| value.trim().to_ascii_lowercase())
        .filter(|value| value == "https")
        .unwrap_or_else(|| "http".to_string());
    let base = format!("{scheme}://{host}");

    let body = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<OpenSearchDescription xmlns="http://a9.com/-/spec/opensearch/1.1/">
  <ShortName>{SITE_NAME}</ShortName>
  <Description>Private self-hosted metasearch</Description>
  <InputEncoding>UTF-8</InputEncoding>
  <OutputEncoding>UTF-8</OutputEncoding>
  <Url type="text/html" method="get" template="{base}/?q={{searchTerms}}"/>
</OpenSearchDescription>
"#
    );

    (
        [(
            header::CONTENT_TYPE,
            "application/opensearchdescription+xml; charset=utf-8",
        )],
        body,
    )
        .into_response()
}

async fn json_search_response(state: &AppState, params: SearchParams) -> Response {
    let raw_query = params.q.unwrap_or_default().trim().to_string();
    if let Err(message) = validate_query(&raw_query, state.engines()) {
        return json_error(StatusCode::BAD_REQUEST, &message);
    }
    let category = match parse_category_param(params.category.as_deref()) {
        Ok(category) => category,
        Err(message) => return json_error(StatusCode::BAD_REQUEST, &message),
    };

    let outcome = execute_search(
        &raw_query,
        category,
        state.engines(),
        &state.engine_options(),
    )
    .await;
    (StatusCode::OK, Json(outcome.response)).into_response()
}

async fn render_or_search(
    state: &AppState,
    raw_query: String,
    category: CategoryFilter,
) -> Response {
    let engines = engine_views(state.engines());
    if raw_query.is_empty() {
        return html_response(render_home("", category, &engines, None));
    }
    if effective_query(&raw_query, state.engines()).is_empty() {
        return html_response(render_home(
            &raw_query,
            category,
            &engines,
            Some("Add a search query after the bang command."),
        ));
    }

    let started = Instant::now();
    let outcome = execute_search(
        &raw_query,
        category,
        state.engines(),
        &state.engine_options(),
    )
    .await;
    let elapsed_ms = started.elapsed().as_millis();
    html_response(render_results(&outcome, &raw_query, elapsed_ms))
}

fn html_response(markup: MaudHtml) -> Response {
    Html(markup.into_string()).into_response()
}

fn json_error(status: StatusCode, message: &str) -> Response {
    (
        status,
        Json(ErrorResponse {
            error: message.to_string(),
        }),
    )
        .into_response()
}

fn html_params(params: SearchParams) -> (String, CategoryFilter) {
    let raw_query = params.q.unwrap_or_default().trim().to_string();
    let category = parse_category_param(params.category.as_deref()).unwrap_or(CategoryFilter::All);
    (raw_query, category)
}

fn parse_category_param(raw: Option<&str>) -> Result<CategoryFilter, String> {
    match raw.map(str::trim).filter(|value| !value.is_empty()) {
        None => Ok(CategoryFilter::All),
        Some(value) => value.parse::<CategoryFilter>(),
    }
}

/// Returns the query that will actually be sent to engines, mirroring the
/// bang resolution in [`execute_search`].
fn effective_query(raw_query: &str, engines: &[Arc<dyn SearchEngine>]) -> String {
    let parsed = parse_bang(raw_query);
    match parsed.bang.as_deref() {
        Some(bang)
            if engines
                .iter()
                .any(|engine| engine.bang().eq_ignore_ascii_case(bang)) =>
        {
            parsed.query
        }
        _ => parsed.raw,
    }
}

fn validate_query(raw_query: &str, engines: &[Arc<dyn SearchEngine>]) -> Result<(), String> {
    if raw_query.is_empty() {
        return Err("missing query parameter 'q'".to_string());
    }
    if effective_query(raw_query, engines).is_empty() {
        return Err("empty query after bang; add search terms".to_string());
    }
    Ok(())
}

fn sanitize_host(raw: &str) -> String {
    let host = raw.trim();
    if host.is_empty()
        || host.len() > 255
        || !host
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | ':' | '-' | '[' | ']'))
    {
        return String::new();
    }
    host.to_string()
}

// ---------------------------------------------------------------------------
// HTML views
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
struct EngineView {
    name: &'static str,
    bang: &'static str,
    category: Category,
}

fn engine_views(engines: &[Arc<dyn SearchEngine>]) -> Vec<EngineView> {
    engines
        .iter()
        .map(|engine| EngineView {
            name: engine.name(),
            bang: engine.bang(),
            category: engine.category(),
        })
        .collect()
}

fn page_head(title: &str) -> MaudHtml {
    html! {
        head {
            meta charset="utf-8";
            meta name="viewport" content="width=device-width, initial-scale=1";
            meta name="description" content="MetaHarbor — quiet private metasearch on your server";
            meta name="referrer" content="no-referrer";
            meta name="color-scheme" content="light";
            title { (title) }
            link rel="icon" href=(FAVICON);
            link rel="search" type="application/opensearchdescription+xml" title=(SITE_NAME) href="/opensearch.xml";
            style { (CSS_HTML) }
        }
    }
}

fn search_icon() -> MaudHtml {
    html! {
        svg class="search-icon" viewBox="0 0 24 24" width="20" height="20" aria-hidden="true" focusable="false" {
            circle cx="11" cy="11" r="7" fill="none" stroke="currentColor" stroke-width="2";
            path d="M20 20l-4.2-4.2" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round";
        }
    }
}

fn logo_mark() -> MaudHtml {
    html! {
        svg class="brand-mark" viewBox="0 0 40 40" width="36" height="36" aria-hidden="true" focusable="false" {
            rect x="1.5" y="1.5" width="37" height="37" rx="11" fill="none" stroke="currentColor" stroke-width="2";
            path d="M10 25V15l7 7 6-10 7 13" fill="none" stroke="currentColor" stroke-width="2.4" stroke-linecap="round" stroke-linejoin="round";
            path d="M8 31c4-2.4 8-2.4 12 0s8 2.4 12 0" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round";
        }
    }
}

fn brand() -> MaudHtml {
    html! {
        a class="brand" href="/" aria-label="MetaHarbor — home" {
            (logo_mark())
            span class="brand-name" { (SITE_NAME) }
            span class="brand-tag" { "private metasearch" }
        }
    }
}

fn search_form(raw_query: &str, category: CategoryFilter, compact: bool) -> MaudHtml {
    html! {
        form class=(if compact { "search-form compact" } else { "search-form" })
            action="/" method="get" role="search" {
            @if category != CategoryFilter::All {
                input type="hidden" name="category" value=(category.as_str());
            }
            label class="sr-only" for="q" { "Search query" }
            div class="search-box" {
                (search_icon())
                @if compact {
                    input id="q" name="q" type="search" value=(raw_query)
                        placeholder="Search MetaHarbor…" autocomplete="off" autocapitalize="off"
                        spellcheck="false" required;
                } @else {
                    input id="q" name="q" type="search" value=(raw_query)
                        placeholder="For example: rust async or !w Baikal" autocomplete="off"
                        autocapitalize="off" spellcheck="false" required autofocus;
                }
                button class="search-btn" type="submit" {
                    span class="search-btn-label" { "Search" }
                    span class="search-btn-arrow" aria-hidden="true" { "→" }
                }
            }
        }
    }
}

fn category_href(raw_query: &str, category: CategoryFilter) -> String {
    let mut serializer = form_urlencoded::Serializer::new(String::new());
    let raw_query = raw_query.trim();
    if !raw_query.is_empty() {
        serializer.append_pair("q", raw_query);
    }
    if category != CategoryFilter::All {
        serializer.append_pair("category", category.as_str());
    }
    let query = serializer.finish();
    if query.is_empty() {
        "/".to_string()
    } else {
        format!("/?{query}")
    }
}

fn category_tabs(raw_query: &str, active: CategoryFilter) -> MaudHtml {
    html! {
        nav class="tabs" aria-label="Search category" {
            @for category in CategoryFilter::ALL {
                @if category == active {
                    a class="tab is-active" href=(category_href(raw_query, category)) aria-current="page" {
                        (category.label_ru())
                    }
                } @else {
                    a class="tab" href=(category_href(raw_query, category)) {
                        (category.label_ru())
                    }
                }
            }
        }
    }
}

fn footer() -> MaudHtml {
    html! {
        footer class="site-footer" {
            p {
                strong { (SITE_NAME) }
                " sets no cookies, keeps no accounts, and loads no external scripts."
            }
            p class="footer-links" {
                a href="/health" { "health" }
                " · "
                a href="/opensearch.xml" { "OpenSearch" }
                " · "
                code { "/search?q=…&format=json" }
            }
        }
    }
}

fn plural_results(count: usize) -> &'static str {
    if count == 1 {
        "result"
    } else {
        "results"
    }
}

fn render_home(
    raw_query: &str,
    category: CategoryFilter,
    engines: &[EngineView],
    notice: Option<&str>,
) -> MaudHtml {
    html! {
        (DOCTYPE)
        html lang="en" {
            (page_head("MetaHarbor — a quiet harbor for your queries"))
            body class="page page-home" {
                div class="backdrop" aria-hidden="true" {}
                header class="topbar" {
                    (brand())
                    nav class="topnav" aria-label="Service" {
                        a href="/health" { "Status" }
                        a href="/opensearch.xml" { "OpenSearch" }
                    }
                }
                main class="home-main" {
                    section class="hero" {
                        p class="eyebrow" {
                            span class="pulse" aria-hidden="true" {}
                            "self-hosted · no tracking · no cookies"
                        }
                        h1 {
                            "A quiet harbor for "
                            span class="accent" { "your queries." }
                        }
                        p class="lede" {
                            "MetaHarbor queries several search engines at once, removes duplicates, and returns only results — without profiles, ad trackers, or cloud accounts."
                        }
                        (search_form(raw_query, category, false))
                        @if let Some(message) = notice {
                            p class="notice" role="status" { (message) }
                        }
                        (category_tabs(raw_query, category))
                        @if !engines.is_empty() {
                            div class="engine-strip" aria-label="Enabled engines" {
                                @for engine in engines {
                                    span class="engine-pill" title=(format!("{} · {}", engine.name, engine.category.label_ru())) {
                                        span class="engine-dot" aria-hidden="true" {}
                                        code { "!" (engine.bang) }
                                        " "
                                        (engine.name)
                                    }
                                }
                            }
                        }
                        @if !engines.is_empty() {
                            details class="bang-help" {
                                summary { "How bang commands work" }
                                p {
                                    "Start a query with a command — MetaHarbor sends it only to the selected engine. For example, "
                                    code { "!w Baikal" }
                                    " or "
                                    code { "!so rust lifetimes" }
                                    ". An unknown command does not break search: the query goes to all enabled engines."
                                }
                                ul class="bang-list" {
                                    @for engine in engines {
                                        li {
                                            code { "!" (engine.bang) }
                                            span { (engine.name) }
                                            em { (engine.category.label_ru()) }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    section class="principles" aria-label="How MetaHarbor works" {
                        article class="principle" {
                            span class="principle-num" { "01" }
                            h2 { "Fan-out queries" }
                            p {
                                "Enabled engines are queried in parallel and independently. A slow or failed source becomes a warning instead of an empty page."
                            }
                        }
                        article class="principle" {
                            span class="principle-num" { "02" }
                            h2 { "One result instead of duplicates" }
                            p {
                                "Links are stripped of utm tags and sorted by canonical form. Matches from different engines collapse into a single card."
                            }
                        }
                        article class="principle" {
                            span class="principle-num" { "03" }
                            h2 { "No traces" }
                            p {
                                "No accounts, no cookies, no external fonts or scripts. Queries go directly to engines — or through your own proxy."
                            }
                        }
                    }
                }
                (footer())
            }
        }
    }
}

fn render_results(outcome: &SearchOutcome, raw_query: &str, elapsed_ms: u128) -> MaudHtml {
    let response = &outcome.response;
    let page_title = format!("{} — {SITE_NAME}", response.query);
    let results_count = response.results.len();
    let count_label = plural_results(results_count);
    let elapsed_text = format!("{elapsed_ms} ms");

    html! {
        (DOCTYPE)
        html lang="en" {
            (page_head(&page_title))
            body class="page page-results" {
                div class="backdrop" aria-hidden="true" {}
                header class="topbar topbar-results" {
                    (brand())
                    (search_form(raw_query, response.category, true))
                    nav class="topnav" aria-label="Service" {
                        a href="/health" { "Status" }
                    }
                }
                main class="results-main" {
                    div class="results-head" {
                        (category_tabs(raw_query, response.category))
                        div class="result-meta" {
                            p class="summary" {
                                "Results for "
                                strong { "“" (response.query) "”" }
                            }
                            p class="timing" { (results_count) " " (count_label) " · " (elapsed_text) }
                        }
                    }
                    @if let Some(bang) = &outcome.active_bang {
                        p class="bang-note" {
                            "Bang "
                            code { (bang) }
                            " — query was run only on the selected engine."
                        }
                    }
                    @if !outcome.queried_engines.is_empty() {
                        div class="status-row" aria-label="Queried engines" {
                            span class="status-label" { "Queried" }
                            @for name in &outcome.queried_engines {
                                span class="status-chip" {
                                    span class="engine-dot" aria-hidden="true" {}
                                    (name)
                                }
                            }
                        }
                    }
                    @if !response.warnings.is_empty() {
                        aside class="warnings" role="alert" aria-label="Warnings" {
                            h2 { "Some sources did not respond" }
                            ul {
                                @for warning in &response.warnings {
                                    li { (warning) }
                                }
                            }
                        }
                    }
                    @if response.results.is_empty() {
                        section class="empty-state" {
                            p class="empty-kicker" { "Empty" }
                            h2 { "Nothing found" }
                            p {
                                "Try rephrasing your query, clearing the category filter, or checking the warnings above."
                            }
                            @if response.category != CategoryFilter::All {
                                p {
                                    a class="text-link" href=(category_href(raw_query, CategoryFilter::All)) {
                                        "Search all categories"
                                    }
                                }
                            }
                        }
                    } @else {
                        ol class="results" {
                            @for (index, result) in response.results.iter().enumerate() {
                                (result_item(index, result))
                            }
                        }
                    }
                }
                (footer())
            }
        }
    }
}

fn result_item(index: usize, result: &RankedResult) -> MaudHtml {
    let number = index + 1;
    let rank = format!("{number:02}");
    let score = result.score;
    let score_text = format!("{score:.2}");

    html! {
        li class="result-card" {
            div class="result-rank" aria-hidden="true" { (rank) }
            article class="result-body" {
                div class="result-topline" {
                    h2 class="result-title" {
                        a href=(safe_href(&result.url)) target="_blank" rel="noopener noreferrer" {
                            (result.title)
                        }
                    }
                    span class="result-score" title="Score: number of sources and position in results" {
                        (score_text)
                    }
                }
                p class="result-url" { (display_url(&result.url)) }
                @if !result.snippet.is_empty() {
                    p class="result-snippet" { (result.snippet) }
                }
                div class="result-engines" aria-label="Sources" {
                    @for engine in &result.engines {
                        span class="engine-badge" { (engine) }
                    }
                }
            }
        }
    }
}

fn safe_href(url: &str) -> &str {
    if is_http_url(url) {
        url
    } else {
        "#"
    }
}

fn display_url(url: &str) -> String {
    match Url::parse(url) {
        Ok(parsed) => {
            let mut display = parsed
                .host_str()
                .unwrap_or_default()
                .trim_start_matches("www.")
                .to_string();
            if let Some(port) = parsed.port() {
                display.push(':');
                display.push_str(&port.to_string());
            }
            let path = parsed.path();
            if !path.is_empty() && path != "/" {
                display.push_str(path);
            }
            if let Some(query) = parsed.query() {
                display.push('?');
                display.push_str(query);
            }
            display
        }
        Err(_) => url.to_string(),
    }
}

const CSS_HTML: MaudHtml = MaudHtml::from_already_escaped_const(CSS);

const CSS: &str = r#"
:root {
  --paper: #f4f0e6;
  --paper-strong: #fbf9f3;
  --ink: #102a2e;
  --ink-soft: #334e53;
  --muted: #687b7b;
  --line: rgba(16, 42, 46, 0.14);
  --sea: #0b6b63;
  --sea-deep: #084d49;
  --coral: #cf5a36;
  --amber: #e0a43a;
  --white: #fffdf8;
  --shadow: 0 22px 55px -28px rgba(16, 42, 46, 0.32);
  --radius: 18px;
  --font-display: "Iowan Old Style", "Palatino Linotype", Palatino, "Book Antiqua", Georgia, serif;
  --font-body: ui-sans-serif, system-ui, -apple-system, "Segoe UI", Roboto, "Helvetica Neue", Arial, sans-serif;
  --font-mono: ui-monospace, SFMono-Regular, Menlo, Consolas, "Liberation Mono", monospace;
}
*, *::before, *::after { box-sizing: border-box; }
html { min-width: 320px; }
body { margin: 0; }
.page {
  position: relative;
  display: flex;
  flex-direction: column;
  min-height: 100vh;
  overflow-x: clip;
  background: #f3eee4;
  color: var(--ink);
  font-family: var(--font-body);
  line-height: 1.5;
  -webkit-font-smoothing: antialiased;
}
.backdrop {
  position: fixed;
  inset: 0;
  z-index: 0;
  overflow: hidden;
  pointer-events: none;
  background:
    radial-gradient(880px 520px at 88% -12%, rgba(11, 107, 99, 0.18), transparent 66%),
    radial-gradient(760px 480px at 4% 108%, rgba(207, 90, 54, 0.11), transparent 68%),
    linear-gradient(180deg, #f8f4eb 0%, #eee8db 100%);
}
.backdrop::before {
  content: "";
  position: absolute;
  top: 24%;
  right: -190px;
  width: 560px;
  height: 560px;
  border: 1px solid rgba(11, 107, 99, 0.14);
  border-radius: 50%;
  box-shadow: 0 0 0 42px rgba(11, 107, 99, 0.035), 0 0 0 104px rgba(11, 107, 99, 0.028), 0 0 0 186px rgba(11, 107, 99, 0.02);
}
.backdrop::after {
  content: "";
  position: absolute;
  inset: 0;
  opacity: 0.32;
  background-image: radial-gradient(rgba(16, 42, 46, 0.22) 0.8px, transparent 0.8px);
  background-size: 24px 24px;
  -webkit-mask-image: linear-gradient(to bottom, rgba(0, 0, 0, 0.55), transparent 58%);
  mask-image: linear-gradient(to bottom, rgba(0, 0, 0, 0.55), transparent 58%);
}
.page > :not(.backdrop) { position: relative; z-index: 1; }
.sr-only {
  position: absolute;
  width: 1px;
  height: 1px;
  padding: 0;
  margin: -1px;
  overflow: hidden;
  clip: rect(0, 0, 0, 0);
  white-space: nowrap;
  border: 0;
}
a:focus-visible, button:focus-visible, summary:focus-visible {
  outline: 3px solid rgba(207, 90, 54, 0.55);
  outline-offset: 3px;
}
.search-box input:focus-visible { outline: none; }
::selection { background: rgba(224, 164, 58, 0.38); }

.topbar {
  display: flex;
  align-items: center;
  gap: 24px;
  width: 100%;
  max-width: 1120px;
  margin: 0 auto;
  padding: 22px 28px;
}
.brand {
  display: inline-flex;
  align-items: center;
  flex-shrink: 0;
  gap: 11px;
  color: var(--ink);
  text-decoration: none;
  border-radius: 10px;
}
.brand-mark { flex-shrink: 0; color: var(--sea); }
.brand-name {
  font-family: var(--font-display);
  font-size: 1.5rem;
  font-weight: 700;
  line-height: 1;
  letter-spacing: -0.025em;
}
.brand-tag {
  padding-left: 12px;
  border-left: 1px solid var(--line);
  color: var(--muted);
  font-size: 0.66rem;
  font-weight: 600;
  line-height: 1.35;
  letter-spacing: 0.16em;
  text-transform: uppercase;
}
.topnav {
  display: flex;
  align-items: center;
  gap: 20px;
  margin-left: auto;
  font-size: 0.86rem;
  font-weight: 600;
}
.topnav a {
  padding: 4px 0;
  border-bottom: 1px solid transparent;
  color: var(--ink-soft);
  text-decoration: none;
  transition: color 0.15s ease, border-color 0.15s ease;
}
.topnav a:hover { color: var(--ink); border-color: var(--coral); }
.topbar-results { padding-bottom: 16px; }
.topbar-results .brand-tag { display: none; }
.topbar-results .search-form { flex: 1 1 420px; max-width: 640px; margin: 0 auto; }
.topbar-results .topnav { margin-left: 0; }

.home-main {
  flex: 1;
  width: 100%;
  max-width: 1060px;
  margin: 0 auto;
  padding: clamp(40px, 8vh, 96px) 28px 72px;
}
.hero { max-width: 820px; margin: 0 auto; text-align: center; }
.eyebrow {
  display: inline-flex;
  align-items: center;
  gap: 9px;
  margin: 0 0 26px;
  padding: 7px 14px;
  border: 1px solid var(--line);
  border-radius: 999px;
  background: rgba(255, 253, 248, 0.62);
  color: var(--ink-soft);
  font-family: var(--font-mono);
  font-size: 0.72rem;
  letter-spacing: 0.06em;
  text-transform: uppercase;
}
.pulse {
  width: 7px;
  height: 7px;
  border-radius: 50%;
  background: var(--sea);
  box-shadow: 0 0 0 4px rgba(11, 107, 99, 0.14);
}
.hero h1 {
  margin: 0 0 22px;
  color: var(--ink);
  font-family: var(--font-display);
  font-size: clamp(2.65rem, 7vw, 5.1rem);
  font-weight: 600;
  line-height: 0.98;
  letter-spacing: -0.04em;
  text-wrap: balance;
}
.hero h1 .accent { color: var(--sea); font-style: italic; }
.lede {
  max-width: 630px;
  margin: 0 auto 34px;
  color: var(--ink-soft);
  font-size: clamp(1rem, 1.5vw, 1.1rem);
  line-height: 1.68;
  text-wrap: pretty;
}

.search-form { width: 100%; }
.hero .search-form { max-width: 760px; margin: 0 auto 18px; }
.search-box {
  display: flex;
  align-items: center;
  gap: 8px;
  padding: 8px 8px 8px 18px;
  border: 1px solid rgba(16, 42, 46, 0.19);
  border-radius: var(--radius);
  background: var(--white);
  box-shadow: var(--shadow);
  transition: border-color 0.18s ease, box-shadow 0.18s ease;
}
.search-box:focus-within {
  border-color: var(--sea);
  box-shadow: 0 0 0 4px rgba(11, 107, 99, 0.13), var(--shadow);
}
.search-icon { flex-shrink: 0; color: var(--muted); }
.search-box input {
  flex: 1 1 auto;
  width: 100%;
  min-width: 0;
  padding: 12px 4px;
  border: 0;
  outline: 0;
  background: transparent;
  color: var(--ink);
  font: inherit;
  font-size: 1.04rem;
  line-height: 1.4;
}
.search-box input::placeholder { color: #859391; opacity: 1; }
.search-btn {
  display: inline-flex;
  align-items: center;
  flex-shrink: 0;
  gap: 8px;
  padding: 14px 20px;
  border: 0;
  border-radius: 12px;
  background: var(--ink);
  color: var(--paper-strong);
  font: inherit;
  font-size: 0.94rem;
  font-weight: 650;
  line-height: 1;
  white-space: nowrap;
  cursor: pointer;
  transition: background 0.16s ease, transform 0.16s ease;
}
.search-btn:hover { background: var(--sea-deep); }
.search-btn:active { transform: translateY(1px); }
.search-btn-arrow { color: var(--amber); font-size: 1.1em; line-height: 1; }
.search-form.compact .search-box {
  gap: 6px;
  padding: 5px 6px 5px 14px;
  border-radius: 14px;
  box-shadow: 0 12px 28px -22px rgba(16, 42, 46, 0.45);
}
.search-form.compact .search-box input { padding: 9px 2px; font-size: 0.95rem; }
.search-form.compact .search-btn { padding: 10px 15px; border-radius: 10px; font-size: 0.86rem; }
.search-form.compact .search-btn-arrow { display: none; }

.notice {
  max-width: 760px;
  margin: -4px auto 16px;
  padding: 10px 14px;
  border: 1px solid rgba(207, 90, 54, 0.3);
  border-radius: 10px;
  background: rgba(207, 90, 54, 0.08);
  color: #8a3a20;
  font-size: 0.88rem;
  text-align: left;
}

.tabs {
  display: inline-flex;
  flex-wrap: wrap;
  justify-content: center;
  gap: 4px;
  margin: 0;
  padding: 4px;
  border: 1px solid var(--line);
  border-radius: 999px;
  background: rgba(255, 253, 248, 0.55);
}
.tab {
  padding: 7px 15px;
  border-radius: 999px;
  color: var(--ink-soft);
  font-size: 0.85rem;
  font-weight: 650;
  line-height: 1.35;
  text-decoration: none;
  transition: color 0.15s ease, background 0.15s ease;
}
.tab:hover { color: var(--ink); background: rgba(11, 107, 99, 0.08); }
.tab.is-active {
  color: var(--white);
  background: var(--sea);
  box-shadow: 0 7px 16px -10px rgba(8, 77, 73, 0.85);
}

.engine-strip {
  display: flex;
  flex-wrap: wrap;
  justify-content: center;
  gap: 8px;
  margin: 22px auto 0;
}
.engine-pill {
  display: inline-flex;
  align-items: center;
  gap: 7px;
  padding: 7px 11px;
  border: 1px solid var(--line);
  border-radius: 9px;
  background: rgba(255, 253, 248, 0.5);
  color: var(--ink-soft);
  font-size: 0.8rem;
}
.engine-dot { flex-shrink: 0; width: 6px; height: 6px; border-radius: 50%; background: var(--coral); }
.engine-pill code, .bang-list code, .bang-note code, .site-footer code {
  color: var(--sea-deep);
  font-family: var(--font-mono);
  font-size: 0.9em;
}

.bang-help {
  max-width: 640px;
  margin: 26px auto 0;
  padding: 0 18px;
  border: 1px solid var(--line);
  border-radius: 14px;
  background: rgba(255, 253, 248, 0.48);
  text-align: left;
}
.bang-help summary {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
  padding: 14px 0;
  color: var(--ink-soft);
  font-weight: 650;
  cursor: pointer;
  list-style: none;
}
.bang-help summary::-webkit-details-marker { display: none; }
.bang-help summary::after { content: "+"; color: var(--sea); font-size: 1.25rem; line-height: 1; }
.bang-help[open] summary::after { content: "−"; }
.bang-help p { margin: 0 0 14px; color: var(--ink-soft); font-size: 0.9rem; line-height: 1.6; }
.bang-list {
  display: grid;
  grid-template-columns: repeat(auto-fit, minmax(180px, 1fr));
  gap: 8px 18px;
  margin: 0;
  padding: 12px 0 16px;
  border-top: 1px dashed var(--line);
  list-style: none;
}
.bang-list li { display: flex; align-items: baseline; gap: 8px; color: var(--ink-soft); font-size: 0.85rem; }
.bang-list li span { color: var(--muted); font-family: var(--font-mono); font-size: 0.8rem; }
.bang-list li em {
  margin-left: auto;
  color: var(--muted);
  font-size: 0.7rem;
  font-style: normal;
  letter-spacing: 0.06em;
  text-transform: uppercase;
}

.principles {
  display: grid;
  grid-template-columns: repeat(3, minmax(0, 1fr));
  gap: 16px;
  margin-top: clamp(48px, 8vh, 90px);
}
.principle {
  padding: 22px 22px 24px;
  border: 1px solid var(--line);
  border-radius: 16px;
  background: rgba(255, 253, 248, 0.45);
}
.principle-num {
  display: block;
  margin-bottom: 18px;
  color: var(--coral);
  font-family: var(--font-mono);
  font-size: 0.74rem;
  letter-spacing: 0.08em;
}
.principle h2 {
  margin: 0 0 8px;
  color: var(--ink);
  font-family: var(--font-display);
  font-size: 1.22rem;
  font-weight: 600;
  line-height: 1.25;
  letter-spacing: -0.01em;
}
.principle p { margin: 0; color: var(--ink-soft); font-size: 0.9rem; line-height: 1.62; }

.results-main {
  flex: 1;
  width: 100%;
  max-width: 940px;
  margin: 0 auto;
  padding: 6px 28px 72px;
}
.results-head {
  display: flex;
  flex-direction: column;
  align-items: flex-start;
  gap: 16px;
  margin-bottom: 20px;
}
.results-head .tabs { justify-content: flex-start; }
.result-meta {
  display: flex;
  flex-wrap: wrap;
  align-items: baseline;
  justify-content: space-between;
  gap: 6px 20px;
  width: 100%;
}
.summary { margin: 0; color: var(--ink-soft); font-size: 0.96rem; }
.summary strong { color: var(--ink); font-weight: 650; overflow-wrap: anywhere; }
.timing { margin: 0; color: var(--muted); font-family: var(--font-mono); font-size: 0.75rem; white-space: nowrap; }
.bang-note {
  margin: 0 0 16px;
  padding: 11px 14px;
  border-left: 3px solid var(--sea);
  border-radius: 0 10px 10px 0;
  background: rgba(11, 107, 99, 0.07);
  color: var(--ink-soft);
  font-size: 0.88rem;
}
.status-row { display: flex; flex-wrap: wrap; align-items: center; gap: 8px; margin: 0 0 20px; }
.status-label {
  margin-right: 2px;
  color: var(--muted);
  font-size: 0.74rem;
  letter-spacing: 0.08em;
  text-transform: uppercase;
}
.status-chip {
  display: inline-flex;
  align-items: center;
  gap: 6px;
  padding: 5px 9px;
  border: 1px solid var(--line);
  border-radius: 7px;
  background: rgba(255, 253, 248, 0.55);
  color: var(--ink-soft);
  font-family: var(--font-mono);
  font-size: 0.74rem;
}
.warnings {
  margin: 0 0 22px;
  padding: 16px 18px;
  border: 1px solid rgba(207, 90, 54, 0.35);
  border-radius: 14px;
  background: rgba(207, 90, 54, 0.07);
}
.warnings h2 {
  margin: 0 0 8px;
  color: #963b20;
  font-family: var(--font-body);
  font-size: 0.82rem;
  font-weight: 700;
  letter-spacing: 0.08em;
  text-transform: uppercase;
}
.warnings ul { margin: 0; padding-left: 18px; color: #6f3422; font-size: 0.88rem; line-height: 1.55; }
.results { display: flex; flex-direction: column; gap: 12px; margin: 0; padding: 0; list-style: none; }
.result-card {
  display: grid;
  grid-template-columns: 44px minmax(0, 1fr);
  gap: 14px;
  padding: 22px 24px 20px 18px;
  border: 1px solid var(--line);
  border-radius: 16px;
  background: rgba(255, 253, 248, 0.72);
  box-shadow: 0 14px 34px -30px rgba(16, 42, 46, 0.45);
  transition: border-color 0.16s ease, background 0.16s ease, transform 0.16s ease;
}
.result-card:hover {
  border-color: rgba(11, 107, 99, 0.35);
  background: var(--paper-strong);
  transform: translateY(-1px);
}
.result-rank { padding-top: 5px; color: var(--coral); font-family: var(--font-mono); font-size: 0.78rem; }
.result-body { min-width: 0; }
.result-topline { display: flex; align-items: flex-start; justify-content: space-between; gap: 16px; }
.result-title {
  margin: 0;
  font-family: var(--font-display);
  font-size: clamp(1.18rem, 2.2vw, 1.42rem);
  font-weight: 600;
  line-height: 1.24;
  letter-spacing: -0.012em;
  overflow-wrap: anywhere;
}
.result-title a { color: var(--ink); text-decoration: none; }
.result-title a:hover {
  color: var(--sea-deep);
  text-decoration: underline;
  text-decoration-thickness: 1px;
  text-underline-offset: 4px;
}
.result-score {
  flex-shrink: 0;
  padding: 4px 8px;
  border-radius: 7px;
  background: rgba(11, 107, 99, 0.08);
  color: var(--sea-deep);
  font-family: var(--font-mono);
  font-size: 0.74rem;
}
.result-url { margin: 6px 0 0; color: var(--sea); font-size: 0.82rem; line-height: 1.4; overflow-wrap: anywhere; }
.result-snippet { margin: 10px 0 0; color: var(--ink-soft); font-size: 0.95rem; line-height: 1.62; overflow-wrap: anywhere; }
.result-engines { display: flex; flex-wrap: wrap; gap: 6px; margin-top: 14px; }
.engine-badge {
  padding: 3px 8px;
  border: 1px solid var(--line);
  border-radius: 6px;
  background: rgba(244, 240, 230, 0.7);
  color: var(--ink-soft);
  font-family: var(--font-mono);
  font-size: 0.7rem;
}
.empty-state {
  padding: 44px 28px;
  border: 1px dashed rgba(16, 42, 46, 0.25);
  border-radius: 18px;
  background: rgba(255, 253, 248, 0.5);
  text-align: center;
}
.empty-kicker {
  margin: 0 0 8px;
  color: var(--coral);
  font-family: var(--font-mono);
  font-size: 0.75rem;
  letter-spacing: 0.14em;
  text-transform: uppercase;
}
.empty-state h2 {
  margin: 0 0 10px;
  color: var(--ink);
  font-family: var(--font-display);
  font-size: 1.8rem;
  font-weight: 600;
}
.empty-state p { max-width: 480px; margin: 0 auto; color: var(--ink-soft); line-height: 1.6; }
.empty-state p + p { margin-top: 12px; }
.text-link { color: var(--sea-deep); font-weight: 600; text-underline-offset: 3px; }

.site-footer {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  justify-content: space-between;
  gap: 10px 24px;
  width: 100%;
  max-width: 1060px;
  margin: 0 auto;
  padding: 24px 28px 34px;
  border-top: 1px solid var(--line);
  color: var(--muted);
  font-size: 0.8rem;
}
.site-footer p { margin: 0; line-height: 1.55; }
.site-footer strong { color: var(--ink-soft); }
.footer-links { font-family: var(--font-mono); font-size: 0.74rem; }
.footer-links a { color: var(--ink-soft); text-decoration: none; border-bottom: 1px solid var(--line); }
.footer-links a:hover { color: var(--sea-deep); border-color: var(--sea); }

@media (max-width: 880px) {
  .topbar-results { flex-wrap: wrap; gap: 12px 16px; padding-bottom: 14px; }
  .topbar-results .search-form { order: 3; flex: 1 1 100%; max-width: none; margin: 0; }
  .topbar-results .topnav { margin-left: auto; }
}
@media (max-width: 760px) {
  .principles { grid-template-columns: 1fr; }
}
@media (max-width: 680px) {
  .topbar { gap: 14px; padding: 16px; }
  .brand-tag { display: none; }
  .brand-name { font-size: 1.34rem; }
  .brand-mark { width: 32px; height: 32px; }
  .topnav { gap: 14px; font-size: 0.8rem; }
  .home-main { padding: 30px 16px 50px; }
  .eyebrow { margin-bottom: 20px; padding: 6px 11px; font-size: 0.64rem; letter-spacing: 0.045em; }
  .hero h1 { font-size: clamp(2.25rem, 12vw, 3.35rem); }
  .lede { margin-bottom: 26px; }
  .search-box { gap: 6px; padding: 6px 6px 6px 14px; border-radius: 15px; }
  .search-box input { padding: 11px 2px; font-size: 0.97rem; }
  .search-btn { padding: 12px 14px; border-radius: 11px; font-size: 0.88rem; }
  .search-btn-arrow { display: none; }
  .tabs { width: 100%; border-radius: 15px; }
  .tab { flex: 1 1 auto; padding: 8px 10px; text-align: center; }
  .engine-strip { gap: 6px; margin-top: 18px; }
  .engine-pill { padding: 6px 9px; font-size: 0.74rem; }
  .bang-help { margin-top: 22px; padding: 0 14px; }
  .principles { gap: 10px; margin-top: 42px; }
  .principle { padding: 18px 18px 20px; }
  .results-main { padding: 4px 16px 48px; }
  .result-card { grid-template-columns: 1fr; gap: 4px; padding: 18px 16px 16px; }
  .result-rank { padding-top: 0; }
  .result-topline { gap: 10px; }
  .result-snippet { font-size: 0.92rem; }
  .site-footer { padding: 20px 16px 28px; }
}
@media (prefers-reduced-motion: reduce) {
  *, *::before, *::after { transition-duration: 0.01ms !important; animation-duration: 0.01ms !important; }
}
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn category_href_encodes_query_and_omits_default_category() {
        assert_eq!(category_href("", CategoryFilter::All), "/");
        assert_eq!(
            category_href("rust async", CategoryFilter::It),
            "/?q=rust+async&category=it"
        );
        assert_eq!(category_href("  ", CategoryFilter::News), "/?category=news");
        assert_eq!(
            category_href("!w Байкал", CategoryFilter::All),
            "/?q=%21w+%D0%91%D0%B0%D0%B9%D0%BA%D0%B0%D0%BB"
        );
    }

    #[test]
    fn english_plural_for_results() {
        assert_eq!(plural_results(0), "results");
        assert_eq!(plural_results(1), "result");
        assert_eq!(plural_results(2), "results");
        assert_eq!(plural_results(5), "results");
        assert_eq!(plural_results(11), "results");
        assert_eq!(plural_results(21), "results");
        assert_eq!(plural_results(24), "results");
        assert_eq!(plural_results(100), "results");
        assert_eq!(plural_results(111), "results");
    }

    #[test]
    fn display_url_is_compact() {
        assert_eq!(
            display_url("https://www.example.com/path/page?q=rust"),
            "example.com/path/page?q=rust"
        );
        assert_eq!(display_url("https://example.com/"), "example.com");
        assert_eq!(
            display_url("http://localhost:8080/path?q=1"),
            "localhost:8080/path?q=1"
        );
        assert_eq!(display_url("not a url"), "not a url");
    }

    #[test]
    fn host_sanitizer_rejects_markup() {
        assert_eq!(
            sanitize_host("search.example.test:8080"),
            "search.example.test:8080"
        );
        assert_eq!(sanitize_host("[::1]:8080"), "[::1]:8080");
        assert_eq!(sanitize_host("evil.test\"><script>"), "");
        assert_eq!(sanitize_host("  "), "");
    }

    #[test]
    fn parse_category_param_defaults_to_all_and_rejects_garbage() {
        assert_eq!(parse_category_param(None), Ok(CategoryFilter::All));
        assert_eq!(parse_category_param(Some("  ")), Ok(CategoryFilter::All));
        assert_eq!(parse_category_param(Some("IT")), Ok(CategoryFilter::It));
        assert!(parse_category_param(Some("sport")).is_err());
    }
}
