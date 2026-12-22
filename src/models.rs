//! Shared data types used by engines, search aggregation and the web layer.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use url::Url;

/// Category of a single search result (and of the engine that produced it).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Category {
    General,
    It,
    News,
}

impl Category {
    /// Human-readable label used by the HTML UI.
    pub const fn label_ru(self) -> &'static str {
        match self {
            Self::General => "General",
            Self::It => "IT",
            Self::News => "News",
        }
    }
}

impl fmt::Display for Category {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::General => "general",
            Self::It => "it",
            Self::News => "news",
        })
    }
}

impl FromStr for Category {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim().to_ascii_lowercase().as_str() {
            "general" => Ok(Self::General),
            "it" => Ok(Self::It),
            "news" => Ok(Self::News),
            other => Err(format!(
                "invalid category '{other}'; expected one of: general, it, news"
            )),
        }
    }
}

/// Category selection accepted by the HTTP API and the HTML filter.
///
/// `All` is the default. `general`, `it` and `news` restrict the search to
/// engines that belong to the corresponding category.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CategoryFilter {
    #[default]
    All,
    General,
    It,
    News,
}

impl CategoryFilter {
    /// Every filter value in display order.
    pub const ALL: [Self; 4] = [Self::All, Self::General, Self::It, Self::News];

    /// Value used in query strings and JSON.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::General => "general",
            Self::It => "it",
            Self::News => "news",
        }
    }

    /// Human-readable label used by the HTML UI.
    pub const fn label_ru(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::General => "General",
            Self::It => "IT",
            Self::News => "News",
        }
    }

    /// Whether an engine/result in `category` passes this filter.
    pub const fn matches(self, category: Category) -> bool {
        match self {
            Self::All => true,
            Self::General => matches!(category, Category::General),
            Self::It => matches!(category, Category::It),
            Self::News => matches!(category, Category::News),
        }
    }
}

impl fmt::Display for CategoryFilter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for CategoryFilter {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim().to_ascii_lowercase().as_str() {
            "all" => Ok(Self::All),
            "general" => Ok(Self::General),
            "it" => Ok(Self::It),
            "news" => Ok(Self::News),
            other => Err(format!(
                "invalid category '{other}'; expected one of: all, general, it, news"
            )),
        }
    }
}

/// A single result as returned by one search engine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchResult {
    pub title: String,
    pub url: String,
    pub snippet: String,
    pub engine: String,
    pub category: Category,
}

/// A deduplicated result after merging and ranking.
///
/// `engines` is the sorted, unique list of engines that returned this URL.
/// The JSON representation contains exactly `title`, `url`, `snippet`,
/// `engines` and `score`; `category` is internal and skipped during
/// serialization.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RankedResult {
    pub title: String,
    pub url: String,
    pub snippet: String,
    pub engines: Vec<String>,
    pub score: f64,
    #[serde(skip)]
    pub category: Category,
}

/// Returns `true` for absolute `http://` and `https://` URLs with a host.
///
/// Used as a safety check before accepting result URLs from an engine and
/// before placing a URL into an `href` attribute.
pub fn is_http_url(raw: &str) -> bool {
    Url::parse(raw.trim())
        .map(|url| matches!(url.scheme(), "http" | "https") && url.host_str().is_some())
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn category_filter_parses_and_matches() {
        assert_eq!("all".parse::<CategoryFilter>(), Ok(CategoryFilter::All));
        assert_eq!(" IT ".parse::<CategoryFilter>(), Ok(CategoryFilter::It));
        assert_eq!("news".parse::<CategoryFilter>(), Ok(CategoryFilter::News));
        assert!("unknown".parse::<CategoryFilter>().is_err());

        assert!(CategoryFilter::All.matches(Category::News));
        assert!(CategoryFilter::It.matches(Category::It));
        assert!(!CategoryFilter::It.matches(Category::General));
        assert!(CategoryFilter::General.matches(Category::General));
        assert!(!CategoryFilter::News.matches(Category::It));
    }

    #[test]
    fn category_filter_serializes_as_lowercase() {
        assert_eq!(
            serde_json::to_string(&CategoryFilter::All).unwrap(),
            "\"all\""
        );
        assert_eq!(
            serde_json::to_string(&CategoryFilter::News).unwrap(),
            "\"news\""
        );
    }

    #[test]
    fn http_url_check_rejects_other_schemes() {
        assert!(is_http_url("https://example.com/path"));
        assert!(is_http_url("http://example.com"));
        assert!(!is_http_url("javascript:alert(1)"));
        assert!(!is_http_url("ftp://example.com/file"));
        assert!(!is_http_url("not a url"));
        assert!(!is_http_url("https://"));
    }
}
