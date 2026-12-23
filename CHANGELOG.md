# Changelog

All notable changes to MetaHarbor are documented in this file.
The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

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
