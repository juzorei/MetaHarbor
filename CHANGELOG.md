# Changelog

All notable changes to MetaHarbor are documented in this file.
The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [Unreleased]

### Fixed
- Preserve the original query bytes when sorting URL parameters and removing trackers so distinct non-UTF-8 URLs no longer merge.
- Match Mojeek snippets to their own titles even when several results share a container. Exclude ads and their snippets in both standard and fallback layouts.
- Unwrap relative DuckDuckGo redirects without interpreting `uddg` on external links.
- Limit each built-in engine response to 4 MiB after decompression and run at most four CPU parser jobs at once. Slow parsers no longer block the search deadline or discard timely results from other engines.

## [1.0.0] - 2026-12-23

### Added
- Private self-hosted metasearch in a single Rust binary with ten engines: Wikipedia, DuckDuckGo HTML, Mojeek, Hacker News, Stack Overflow, Reddit, GitHub, npm, arXiv and Lobsters.
- Bang shortcuts (`!w`, `!ddg`, `!mjk`, `!hn`, `!so`, `!r`, `!gh`, `!npm`, `!arxiv`, `!lobsters`) and category selection.
- Parallel engine queries with per-engine timeouts, partial-result warnings and graceful failure handling.
- URL normalization: fragments, `utm_*`, click ids, default ports and trailing slashes stripped; deduplication by canonical URL.
- Ranking by distinct engine count and position with deterministic tie-breaking.
- Server-rendered HTML interface with inline CSS/SVG and no JavaScript, OpenSearch descriptor, health endpoint and JSON API.
- TOML configuration and `METAHARBOR_*` environment variable overrides; optional upstream proxy.
- Unit, engine-parser and HTTP API test suites; CI on Linux and Windows; release workflow with Linux/Windows archives and checksums.

### Changed
- Version 1.0.0.
