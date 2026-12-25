//! Query parsing, parallel engine fan-out, URL normalization, deduplication
//! and ranking.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use futures::stream::{FuturesUnordered, StreamExt};
use serde::Serialize;
use url::Url;

use crate::engines::{EngineOptions, SearchEngine};
use crate::models::{is_http_url, Category, CategoryFilter, RankedResult, SearchResult};

/// Base contribution of one unique engine that returned a URL.
pub const ENGINE_BASE_SCORE: f64 = 10.0;
/// Position contribution: `POSITION_SCORE / (position + 1)` for zero-based
/// `position` within that engine's result list.
pub const POSITION_SCORE: f64 = 1.0;
const SCORE_SCALE: f64 = 10_000.0;

const TRACKING_PARAMS: [&str; 30] = [
    "fbclid",
    "gclid",
    "gclsrc",
    "dclid",
    "gbraid",
    "wbraid",
    "msclkid",
    "yclid",
    "twclid",
    "ttclid",
    "mc_cid",
    "mc_eid",
    "igshid",
    "mkt_tok",
    "_hsenc",
    "_hsmi",
    "hsctatracking",
    "vero_conv",
    "vero_id",
    "wickedid",
    "oly_anon_id",
    "oly_enc_id",
    "rb_clickid",
    "s_cid",
    "ref_src",
    "ref_url",
    "spm",
    "scm",
    "gad_source",
    "srsltid",
];

/// Result of parsing a possible bang prefix from a raw query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedBang {
    /// Bang without the leading `!`, lowercased. `None` when the first token
    /// is not a bang.
    pub bang: Option<String>,
    /// The query with the leading bang token removed (whitespace-normalized).
    pub query: String,
    /// The whole whitespace-normalized input, including the bang token.
    pub raw: String,
}

/// Parses a leading `!bang` token.
///
/// Only the beginning of the query is treated as a bang. The function is
/// purely syntactic: whether the bang names an enabled engine is decided by
/// [`execute_search`].
pub fn parse_bang(input: &str) -> ParsedBang {
    let raw = normalize_space(input);
    let (first, rest) = match raw.find(char::is_whitespace) {
        Some(index) => (&raw[..index], raw[index..].trim()),
        None => (raw.as_str(), ""),
    };

    if let Some(bang) = first.strip_prefix('!').filter(|bang| !bang.is_empty()) {
        ParsedBang {
            bang: Some(bang.to_ascii_lowercase()),
            query: rest.to_string(),
            raw,
        }
    } else {
        ParsedBang {
            bang: None,
            query: raw.clone(),
            raw,
        }
    }
}

/// JSON response body for a search request.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SearchResponse {
    pub query: String,
    pub category: CategoryFilter,
    pub results: Vec<RankedResult>,
    pub warnings: Vec<String>,
}

/// Internal result of a search: the public JSON response plus UI metadata.
#[derive(Debug, Clone)]
pub struct SearchOutcome {
    pub response: SearchResponse,
    /// Engines that were actually queried after bang and category selection.
    pub queried_engines: Vec<String>,
    /// Resolved bang (for example `!w`) when it selected an engine that ran.
    pub active_bang: Option<String>,
}

/// Runs a search across the selected engines.
///
/// - A known leading bang selects exactly that engine and is stripped from the
///   query.
/// - An unknown bang leaves the full original query intact, searches every
///   enabled engine and adds a warning.
/// - `category` filters the selected engines (including a bang-selected one).
/// - Engines run concurrently; each is wrapped in a timeout. Failures and
///   timeouts become warnings and never discard results from other engines.
pub async fn execute_search(
    raw_query: &str,
    category: CategoryFilter,
    engines: &[Arc<dyn SearchEngine>],
    opts: &EngineOptions,
) -> SearchOutcome {
    let parsed = parse_bang(raw_query);
    let mut warnings: Vec<String> = Vec::new();
    let mut search_query = parsed.query.clone();
    let mut selected: Vec<Arc<dyn SearchEngine>> = Vec::new();
    let mut resolved_bang: Option<String> = None;

    match parsed.bang.as_deref() {
        Some(bang) => {
            if let Some(engine) = engines
                .iter()
                .find(|engine| engine.bang().eq_ignore_ascii_case(bang))
            {
                resolved_bang = Some(format!("!{}", engine.bang()));
                selected.push(Arc::clone(engine));
            } else {
                warnings.push(format!(
                    "Unknown bang '!{bang}'; searched all enabled engines"
                ));
                search_query = parsed.raw.clone();
                selected.extend(engines.iter().cloned());
            }
        }
        None => selected.extend(engines.iter().cloned()),
    }

    let selected_before_category = selected.len();
    selected.retain(|engine| category.matches(engine.category()));
    if selected.is_empty() && selected_before_category > 0 {
        warnings.push(format!(
            "No enabled engine matches category '{}' for this search",
            category.as_str()
        ));
    }

    let active_bang = if selected.is_empty() {
        None
    } else {
        resolved_bang
    };
    let queried_engines: Vec<String> = selected
        .iter()
        .map(|engine| engine.name().to_string())
        .collect();

    // Use the same start time for every engine, including time spent waiting
    // for a parser slot. Dropping a timed-out search cancels pending I/O.
    let deadline = tokio::time::Instant::now() + opts.timeout;
    let mut pending = FuturesUnordered::new();
    for engine in selected {
        let query = search_query.as_str();
        pending.push(async move {
            let name = engine.name();
            let outcome = tokio::time::timeout_at(deadline, engine.search(query, opts)).await;
            (name, outcome)
        });
    }

    let mut collected: Vec<(&'static str, Vec<SearchResult>)> = Vec::new();
    while let Some((name, outcome)) = pending.next().await {
        match outcome {
            Ok(Ok(results)) => collected.push((name, results)),
            Ok(Err(error)) => warnings.push(format!("{name}: {error:#}")),
            Err(_) => warnings.push(format!(
                "{name}: timed out after {} ms",
                opts.timeout.as_millis()
            )),
        }
    }

    drop(pending);

    // Sorting makes the response deterministic regardless of completion order.
    warnings.sort();
    warnings.dedup();
    collected.sort_by(|left, right| left.0.cmp(right.0));

    let results = aggregate_results(collected, opts.max_results);

    SearchOutcome {
        response: SearchResponse {
            query: search_query,
            category,
            results,
            warnings,
        },
        queried_engines,
        active_bang,
    }
}

/// Merges, deduplicates and ranks engine result lists.
///
/// Scoring is intentionally simple and explainable:
///
/// - every unique engine that returned a URL contributes [`ENGINE_BASE_SCORE`]
///   (10 points);
/// - its zero-based position `p` in that engine's result list adds
///   `POSITION_SCORE / (p + 1)` (1, 1/2, 1/3, ... points);
/// - the sum is rounded to four decimal places.
///
/// Results are ordered by score descending, then by their best (lowest)
/// position ascending, then by URL ascending, and finally truncated to
/// `max_results`. The title, snippet and category come from the best-position
/// occurrence; ties at the same position prefer the longer non-empty snippet.
fn aggregate_results(
    collected: Vec<(&'static str, Vec<SearchResult>)>,
    max_results: usize,
) -> Vec<RankedResult> {
    struct Aggregate {
        title: String,
        url: String,
        snippet: String,
        category: Category,
        engines: BTreeSet<String>,
        score: f64,
        best_position: usize,
    }

    let mut by_url: BTreeMap<String, Aggregate> = BTreeMap::new();

    for (engine_name, results) in collected {
        for (position, result) in results.into_iter().take(max_results).enumerate() {
            if !is_http_url(&result.url) {
                continue;
            }
            let title = normalize_space(&result.title);
            if title.is_empty() {
                continue;
            }
            let snippet = normalize_space(&result.snippet);
            let category = result.category;
            let url = normalize_url(&result.url);

            match by_url.get_mut(&url) {
                Some(entry) => {
                    if !entry.engines.insert(engine_name.to_string()) {
                        // The same engine returned this URL twice; it must not
                        // inflate the consensus score.
                        continue;
                    }
                    entry.score += occurrence_score(position);

                    let longer_snippet = snippet.chars().count() > entry.snippet.chars().count();
                    let is_better = position < entry.best_position
                        || (position == entry.best_position && longer_snippet);
                    if is_better {
                        if position < entry.best_position {
                            entry.best_position = position;
                        }
                        entry.title = title;
                        if !snippet.is_empty() {
                            entry.snippet = snippet;
                        }
                        entry.category = category;
                    }
                }
                None => {
                    let mut engines = BTreeSet::new();
                    engines.insert(engine_name.to_string());
                    by_url.insert(
                        url.clone(),
                        Aggregate {
                            title,
                            url,
                            snippet,
                            category,
                            engines,
                            score: occurrence_score(position),
                            best_position: position,
                        },
                    );
                }
            }
        }
    }

    let mut aggregates: Vec<Aggregate> = by_url.into_values().collect();
    for aggregate in &mut aggregates {
        aggregate.score = round_score(aggregate.score);
    }
    aggregates.sort_by(|left, right| {
        right
            .score
            .total_cmp(&left.score)
            .then_with(|| left.best_position.cmp(&right.best_position))
            .then_with(|| left.url.cmp(&right.url))
    });

    aggregates
        .into_iter()
        .take(max_results)
        .map(|aggregate| RankedResult {
            title: aggregate.title,
            url: aggregate.url,
            snippet: aggregate.snippet,
            engines: aggregate.engines.into_iter().collect(),
            score: aggregate.score,
            category: aggregate.category,
        })
        .collect()
}

fn occurrence_score(position: usize) -> f64 {
    ENGINE_BASE_SCORE + POSITION_SCORE / (position as f64 + 1.0)
}

fn round_score(score: f64) -> f64 {
    (score * SCORE_SCALE).round() / SCORE_SCALE
}

/// Canonicalizes a URL for deduplication and display.
///
/// Removes the fragment, strips tracking parameters (`utm_*` and common click
/// IDs), sorts remaining query parameters by key (preserving relative order of
/// repeated keys), removes default ports and trailing slashes on non-root
/// paths. Invalid or non-HTTP inputs are returned trimmed and otherwise
/// unchanged.
pub fn normalize_url(raw: &str) -> String {
    let trimmed = raw.trim();
    let Ok(mut url) = Url::parse(trimmed) else {
        return trimmed.to_string();
    };
    if !matches!(url.scheme(), "http" | "https") {
        return trimmed.to_string();
    }

    url.set_fragment(None);

    if matches!(
        (url.scheme(), url.port()),
        ("http", Some(80)) | ("https", Some(443))
    ) {
        let _ = url.set_port(None);
    }

    if let Some(query) = url.query() {
        // Decode only the sort/filter key. Re-encoding query_pairs() would
        // replace non-UTF-8 bytes and change flags and escaped separators.
        let mut pairs: Vec<_> = query
            .split('&')
            .filter(|pair| !pair.is_empty())
            .filter_map(|pair| {
                let key = pair.split_once('=').map_or(pair, |(key, _)| key);
                let key: Vec<u8> =
                    percent_encoding::percent_decode_str(&key.replace('+', " ")).collect();
                (!is_tracking_param(&key)).then_some((key, pair))
            })
            .collect();
        pairs.sort_by(|left, right| left.0.cmp(&right.0));
        let query = pairs
            .into_iter()
            .map(|(_, pair)| pair)
            .collect::<Vec<_>>()
            .join("&");
        url.set_query((!query.is_empty()).then_some(&query));
    }

    while url.path().len() > 1 && url.path().ends_with('/') {
        let Ok(mut segments) = url.path_segments_mut() else {
            break;
        };
        segments.pop_if_empty();
    }

    url.to_string()
}

fn is_tracking_param(key: &[u8]) -> bool {
    let key = key.to_ascii_lowercase();
    key.starts_with(b"utm_") || TRACKING_PARAMS.iter().any(|param| key == param.as_bytes())
}

fn normalize_space(input: &str) -> String {
    input.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    use async_trait::async_trait;

    struct FakeEngine {
        name: &'static str,
        bang: &'static str,
        category: Category,
        results: Vec<SearchResult>,
        fail_with: Option<&'static str>,
        delay: Option<Duration>,
        expect_query: Option<&'static str>,
    }

    impl FakeEngine {
        fn new(
            name: &'static str,
            bang: &'static str,
            category: Category,
            results: Vec<SearchResult>,
        ) -> Self {
            Self {
                name,
                bang,
                category,
                results,
                fail_with: None,
                delay: None,
                expect_query: None,
            }
        }

        fn failing(mut self, message: &'static str) -> Self {
            self.fail_with = Some(message);
            self
        }

        fn delayed(mut self, delay: Duration) -> Self {
            self.delay = Some(delay);
            self
        }

        fn expecting(mut self, query: &'static str) -> Self {
            self.expect_query = Some(query);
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
            if let Some(message) = self.fail_with {
                anyhow::bail!("{message}");
            }
            if let Some(expected) = self.expect_query {
                if query != expected {
                    anyhow::bail!("unexpected query: {query}");
                }
            }
            Ok(self.results.clone())
        }
    }

    fn item(
        engine: &str,
        title: &str,
        url: &str,
        snippet: &str,
        category: Category,
    ) -> SearchResult {
        SearchResult {
            title: title.to_string(),
            url: url.to_string(),
            snippet: snippet.to_string(),
            engine: engine.to_string(),
            category,
        }
    }

    fn opts(timeout_ms: u64, max_results: usize) -> EngineOptions {
        EngineOptions::new(Duration::from_millis(timeout_ms), max_results)
    }

    #[test]
    fn parses_leading_bang_only() {
        assert_eq!(
            parse_bang("!w rust"),
            ParsedBang {
                bang: Some("w".to_string()),
                query: "rust".to_string(),
                raw: "!w rust".to_string(),
            }
        );
        assert_eq!(
            parse_bang("  !DDG   rust   async "),
            ParsedBang {
                bang: Some("ddg".to_string()),
                query: "rust async".to_string(),
                raw: "!DDG rust async".to_string(),
            }
        );
        assert_eq!(
            parse_bang("!unknown test"),
            ParsedBang {
                bang: Some("unknown".to_string()),
                query: "test".to_string(),
                raw: "!unknown test".to_string(),
            }
        );
        assert_eq!(
            parse_bang("!w"),
            ParsedBang {
                bang: Some("w".to_string()),
                query: String::new(),
                raw: "!w".to_string(),
            }
        );
        assert_eq!(
            parse_bang("rust !w"),
            ParsedBang {
                bang: None,
                query: "rust !w".to_string(),
                raw: "rust !w".to_string(),
            }
        );
        assert_eq!(
            parse_bang("!"),
            ParsedBang {
                bang: None,
                query: "!".to_string(),
                raw: "!".to_string(),
            }
        );
    }

    #[test]
    fn normalizes_urls_for_deduplication() {
        assert_eq!(
            normalize_url("HTTPS://Example.COM:443/path/?utm_source=x&b=2&a=1&FBCLID=z#section"),
            "https://example.com/path?a=1&b=2"
        );
        assert_eq!(
            normalize_url("https://example.com/?utm_medium=email"),
            "https://example.com/"
        );
        assert_eq!(
            normalize_url("https://example.com/a?b=2&b=1&utm_campaign=c"),
            "https://example.com/a?b=2&b=1"
        );
        assert_eq!(
            normalize_url("http://example.com:80/x#frag"),
            "http://example.com/x"
        );
        assert_eq!(
            normalize_url("https://example.com//"),
            "https://example.com/"
        );
        assert_eq!(
            normalize_url("https://example.com/a?gclid=1&srsltid=2"),
            "https://example.com/a"
        );
        assert_eq!(normalize_url("not a url"), "not a url");
        assert_eq!(normalize_url("javascript:alert(1)"), "javascript:alert(1)");
    }

    #[test]
    fn sorting_query_keys_preserves_encoded_bytes_and_duplicate_order() {
        let a = normalize_url(
            "https://example.com/?z=%C0&%75tm_source=x&a=x%20y&z=%C1&%61=+&flag&%FF=%26%3D#top",
        );
        assert_eq!(
            a,
            "https://example.com/?a=x%20y&%61=+&flag&z=%C0&z=%C1&%FF=%26%3D"
        );
        assert_ne!(
            normalize_url("https://example.com/?q=%C0"),
            normalize_url("https://example.com/?q=%C1")
        );
        assert_ne!(
            normalize_url("https://example.com/?%C0=q"),
            normalize_url("https://example.com/?%C1=q")
        );
    }

    #[test]
    fn ranking_prefers_consensus_and_uses_position_as_tiebreak() {
        let collected = vec![
            (
                "alpha",
                vec![
                    item(
                        "alpha",
                        "Shared alpha",
                        "https://example.com/shared/?utm_source=alpha&b=2&a=1#top",
                        "alpha snippet",
                        Category::General,
                    ),
                    item(
                        "alpha",
                        "Alpha only",
                        "https://alpha.example/only",
                        "alpha only snippet",
                        Category::General,
                    ),
                ],
            ),
            (
                "beta",
                vec![
                    item(
                        "beta",
                        "Shared beta",
                        "https://example.com/shared?a=1&b=2",
                        "beta snippet that is longer",
                        Category::General,
                    ),
                    item(
                        "beta",
                        "Beta filler",
                        "https://beta.example/filler",
                        "filler",
                        Category::General,
                    ),
                    item(
                        "beta",
                        "Beta only",
                        "https://beta.example/only",
                        "beta only snippet",
                        Category::General,
                    ),
                ],
            ),
            (
                "gamma",
                vec![
                    item(
                        "gamma",
                        "Gamma top",
                        "https://gamma.example/top",
                        "gamma top snippet",
                        Category::News,
                    ),
                    item(
                        "gamma",
                        "Gamma second",
                        "https://gamma.example/second",
                        "gamma second snippet",
                        Category::News,
                    ),
                ],
            ),
        ];

        let results = aggregate_results(collected, 10);
        assert_eq!(results.len(), 6);

        let shared = &results[0];
        assert_eq!(shared.title, "Shared beta");
        assert_eq!(shared.url, "https://example.com/shared?a=1&b=2");
        assert_eq!(shared.snippet, "beta snippet that is longer");
        assert_eq!(shared.engines, ["alpha", "beta"]);
        assert_eq!(shared.score, 22.0);
        assert_eq!(shared.category, Category::General);

        let urls: Vec<&str> = results.iter().map(|result| result.url.as_str()).collect();
        assert_eq!(
            urls,
            [
                "https://example.com/shared?a=1&b=2",
                "https://gamma.example/top",
                "https://alpha.example/only",
                "https://beta.example/filler",
                "https://gamma.example/second",
                "https://beta.example/only",
            ]
        );

        assert_eq!(results[1].score, 11.0); // gamma top, position 0
        assert_eq!(results[2].score, 10.5); // alpha only, position 1
        assert_eq!(results[3].score, 10.5); // beta filler, position 1
        assert_eq!(results[4].score, 10.5); // gamma second, position 1
        assert_eq!(results[5].score, 10.3333); // beta only, position 2

        let limited = aggregate_results(
            vec![(
                "alpha",
                vec![
                    item("alpha", "A", "https://a.example/1", "a", Category::General),
                    item("alpha", "B", "https://a.example/2", "b", Category::General),
                ],
            )],
            1,
        );
        assert_eq!(limited.len(), 1);
        assert_eq!(limited[0].url, "https://a.example/1");
    }

    #[test]
    fn earlier_position_wins_over_longer_snippet_from_later_position() {
        let collected = vec![
            (
                "alpha",
                vec![item(
                    "alpha",
                    "Shared short",
                    "https://example.com/shared",
                    "short",
                    Category::General,
                )],
            ),
            (
                "beta",
                vec![
                    item(
                        "beta",
                        "Filler",
                        "https://beta.example/filler",
                        "filler",
                        Category::General,
                    ),
                    item(
                        "beta",
                        "Shared long",
                        "https://example.com/shared",
                        "a much longer snippet from the second engine",
                        Category::General,
                    ),
                ],
            ),
        ];
        let results = aggregate_results(collected, 10);
        let shared = results
            .iter()
            .find(|result| result.url == "https://example.com/shared")
            .unwrap();
        assert_eq!(shared.title, "Shared short");
        assert_eq!(shared.snippet, "short");
        assert_eq!(shared.engines, ["alpha", "beta"]);
        assert_eq!(shared.score, 21.5);
    }

    #[test]
    fn duplicate_from_same_engine_counts_once() {
        let collected = vec![(
            "alpha",
            vec![
                item(
                    "alpha",
                    "First",
                    "https://example.com/page?utm_source=a",
                    "first snippet",
                    Category::General,
                ),
                item(
                    "alpha",
                    "Second",
                    "https://example.com/page/",
                    "second snippet",
                    Category::General,
                ),
            ],
        )];
        let results = aggregate_results(collected, 10);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].engines, ["alpha"]);
        assert_eq!(results[0].score, 11.0);
        assert_eq!(results[0].snippet, "first snippet");
    }

    #[test]
    fn aggregation_skips_unsafe_urls_and_empty_titles() {
        let collected = vec![(
            "alpha",
            vec![
                item(
                    "alpha",
                    "Script link",
                    "javascript:alert(1)",
                    "bad",
                    Category::General,
                ),
                item(
                    "alpha",
                    " ",
                    "https://example.com/empty-title",
                    "empty title",
                    Category::General,
                ),
                item(
                    "alpha",
                    "Valid",
                    "https://example.com/valid",
                    "ok",
                    Category::General,
                ),
            ],
        )];
        let results = aggregate_results(collected, 10);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].url, "https://example.com/valid");
        assert_eq!(results[0].score, 10.3333); // valid was at position 2
    }

    #[tokio::test]
    async fn known_bang_selects_only_that_engine_and_strips_the_bang() {
        let wikipedia = Arc::new(
            FakeEngine::new(
                "wikipedia",
                "w",
                Category::General,
                vec![item(
                    "wikipedia",
                    "Rust",
                    "https://en.wikipedia.org/wiki/Rust",
                    "wiki",
                    Category::General,
                )],
            )
            .expecting("test"),
        );
        let duckduckgo = Arc::new(FakeEngine::new(
            "duckduckgo",
            "ddg",
            Category::General,
            vec![item(
                "duckduckgo",
                "Rust DDG",
                "https://example.com/rust",
                "ddg",
                Category::General,
            )],
        ));
        let engines: Vec<Arc<dyn SearchEngine>> = vec![wikipedia, duckduckgo];

        let outcome =
            execute_search("!w test", CategoryFilter::All, &engines, &opts(1_000, 10)).await;

        assert_eq!(outcome.response.query, "test");
        assert_eq!(outcome.active_bang.as_deref(), Some("!w"));
        assert_eq!(outcome.queried_engines, ["wikipedia"]);
        assert!(outcome.response.warnings.is_empty());
        assert_eq!(outcome.response.results.len(), 1);
        assert_eq!(outcome.response.results[0].engines, ["wikipedia"]);
    }

    #[tokio::test]
    async fn unknown_bang_keeps_full_query_and_queries_all_engines() {
        let wikipedia = Arc::new(
            FakeEngine::new(
                "wikipedia",
                "w",
                Category::General,
                vec![item(
                    "wikipedia",
                    "Wiki result",
                    "https://en.wikipedia.org/wiki/Test",
                    "wiki",
                    Category::General,
                )],
            )
            .expecting("!unknown test"),
        );
        let duckduckgo = Arc::new(
            FakeEngine::new(
                "duckduckgo",
                "ddg",
                Category::General,
                vec![item(
                    "duckduckgo",
                    "DDG result",
                    "https://example.com/test",
                    "ddg",
                    Category::General,
                )],
            )
            .expecting("!unknown test"),
        );
        let engines: Vec<Arc<dyn SearchEngine>> = vec![wikipedia, duckduckgo];

        let outcome = execute_search(
            "  !unknown   test ",
            CategoryFilter::All,
            &engines,
            &opts(1_000, 10),
        )
        .await;

        assert_eq!(outcome.response.query, "!unknown test");
        assert_eq!(outcome.active_bang, None);
        assert_eq!(outcome.queried_engines, ["wikipedia", "duckduckgo"]);
        assert_eq!(
            outcome.response.warnings,
            ["Unknown bang '!unknown'; searched all enabled engines"]
        );
        assert_eq!(outcome.response.results.len(), 2);
    }

    #[tokio::test]
    async fn category_filter_restricts_engines_and_bang_is_not_an_exception() {
        let general = Arc::new(FakeEngine::new(
            "general",
            "g",
            Category::General,
            vec![item(
                "general",
                "General result",
                "https://general.example/",
                "g",
                Category::General,
            )],
        ));
        let it = Arc::new(FakeEngine::new(
            "it",
            "i",
            Category::It,
            vec![item(
                "it",
                "IT result",
                "https://it.example/",
                "i",
                Category::It,
            )],
        ));
        let news = Arc::new(FakeEngine::new(
            "news",
            "n",
            Category::News,
            vec![item(
                "news",
                "News result",
                "https://news.example/",
                "n",
                Category::News,
            )],
        ));
        let engines: Vec<Arc<dyn SearchEngine>> = vec![general, it, news];

        let only_it = execute_search("rust", CategoryFilter::It, &engines, &opts(1_000, 10)).await;
        assert_eq!(only_it.queried_engines, ["it"]);
        assert_eq!(only_it.response.results.len(), 1);
        assert_eq!(only_it.response.results[0].engines, ["it"]);
        assert_eq!(only_it.response.category, CategoryFilter::It);
        assert!(only_it.response.warnings.is_empty());

        let bang_excluded =
            execute_search("!g rust", CategoryFilter::It, &engines, &opts(1_000, 10)).await;
        assert!(bang_excluded.queried_engines.is_empty());
        assert!(bang_excluded.response.results.is_empty());
        assert_eq!(bang_excluded.active_bang, None);
        assert_eq!(
            bang_excluded.response.warnings,
            ["No enabled engine matches category 'it' for this search"]
        );
    }

    #[tokio::test]
    async fn engine_failure_becomes_warning_and_other_results_survive() {
        let good = Arc::new(FakeEngine::new(
            "alpha",
            "a",
            Category::General,
            vec![item(
                "alpha",
                "Good result",
                "https://good.example/",
                "good",
                Category::General,
            )],
        ));
        let bad = Arc::new(
            FakeEngine::new("beta", "b", Category::General, Vec::new())
                .failing("upstream exploded"),
        );
        let engines: Vec<Arc<dyn SearchEngine>> = vec![good, bad];

        let outcome = execute_search("rust", CategoryFilter::All, &engines, &opts(1_000, 10)).await;
        assert_eq!(outcome.response.results.len(), 1);
        assert_eq!(outcome.response.results[0].title, "Good result");
        assert_eq!(outcome.response.warnings, ["beta: upstream exploded"]);
        assert_eq!(outcome.queried_engines, ["alpha", "beta"]);
    }

    #[tokio::test]
    async fn slow_engine_times_out_without_blocking_fast_engine() {
        let fast = Arc::new(FakeEngine::new(
            "alpha",
            "a",
            Category::General,
            vec![item(
                "alpha",
                "Fast result",
                "https://fast.example/",
                "fast",
                Category::General,
            )],
        ));
        let slow = Arc::new(
            FakeEngine::new("beta", "b", Category::General, Vec::new())
                .delayed(Duration::from_millis(400)),
        );
        let engines: Vec<Arc<dyn SearchEngine>> = vec![fast, slow];

        let started = std::time::Instant::now();
        let outcome = execute_search("rust", CategoryFilter::All, &engines, &opts(25, 10)).await;
        let elapsed = started.elapsed();

        assert_eq!(outcome.response.results.len(), 1);
        assert_eq!(outcome.response.results[0].title, "Fast result");
        assert_eq!(outcome.response.warnings, ["beta: timed out after 25 ms"]);
        assert!(
            elapsed < Duration::from_millis(300),
            "timed-out engine must not block the response, took {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn empty_engine_list_returns_empty_outcome() {
        let outcome = execute_search("rust", CategoryFilter::All, &[], &opts(100, 10)).await;
        assert_eq!(outcome.response.query, "rust");
        assert!(outcome.response.results.is_empty());
        assert!(outcome.response.warnings.is_empty());
        assert!(outcome.queried_engines.is_empty());
        assert_eq!(outcome.active_bang, None);
    }
}
