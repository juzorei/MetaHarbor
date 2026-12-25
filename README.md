# MetaHarbor

[![CI](https://github.com/juzorei/MetaHarbor/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/juzorei/MetaHarbor/actions/workflows/ci.yml)
[![License: AGPL-3.0-only](https://img.shields.io/badge/license-AGPL--3.0--only-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/rust-stable-orange.svg)](https://www.rust-lang.org/)

Private, self-hosted metasearch in one Rust binary. It queries several search engines in parallel, strips tracking parameters, deduplicates and ranks results, and serves an HTML interface and JSON API.

## Why MetaHarbor

- No accounts, cookies, ads or third-party analytics.
- Server-rendered HTML with inline CSS and inline SVG; no JavaScript in the UI.
- JSON API for scripts and RAG pipelines.
- Engine failures and timeouts become warnings instead of failing the whole search.

## Engines

| Engine | Bang | Category |
| --- | --- | --- |
| Wikipedia | `!w` | general |
| DuckDuckGo HTML | `!ddg` | general |
| Mojeek | `!mjk` | general |
| Hacker News (Algolia) | `!hn` | news |
| Stack Overflow | `!so` | it |
| Reddit | `!r` | news |
| GitHub repositories | `!gh` | it |
| npm registry | `!npm` | it |
| arXiv | `!arxiv` | it |
| Lobsters | `!lobsters` | news |

## Installation

Prebuilt archives are attached to [GitHub Releases](https://github.com/juzorei/MetaHarbor/releases) for Linux (`x86_64-unknown-linux-gnu`, `.tar.gz`) and Windows (`x86_64-pc-windows-msvc`, `.zip`), together with a `metaharbor-vX.Y.Z-SHA256SUMS.txt` checksum file. Extract the archive and place `metaharbor` (or `metaharbor.exe`) on your `PATH`.

To build from source with a stable Rust toolchain:

```bash
git clone https://github.com/juzorei/MetaHarbor.git
cd MetaHarbor
cargo build --release --locked
```

## Quick start

```bash

cp config.example.toml config.toml
./target/release/metaharbor serve --config config.toml
```

Open <http://127.0.0.1:8080>. Configuration can also be supplied through `METAHARBOR_*` environment variables.

## Configuration

| Key | Default | Description |
| --- | --- | --- |
| `listen` | `127.0.0.1:8080` | Bind address |
| `timeout_ms` | `5000` | Per-engine timeout |
| `max_results` | `20` | Maximum results returned |
| `user_agent` | `MetaHarbor/...` | User-Agent sent upstream |
| `engines` | all | Enabled engines |
| `proxy` | unset | Optional HTTP(S) proxy |

## Response limits and timeouts

Each built-in engine accepts up to 4 MiB per response. MetaHarbor checks the size while reading the decompressed body, even without a `Content-Length`. Oversized responses produce a warning rather than partial results from that engine.

Up to four parsers run concurrently across all searches, separately from the async request handler. `timeout_ms` covers the request, waiting for a parser slot and parsing. A timed-out parser that already started can finish in the background and keeps its slot until it exits. Its late output is ignored; results from engines that finished in time are returned with a warning.

## HTTP interface

| Method | Path | Description |
| --- | --- | --- |
| GET | `/` | HTML search page |
| GET | `/search?q=...&format=json` | HTML or JSON results |
| GET | `/api/search?q=...` | JSON results |
| GET | `/health` | Health and enabled engines |
| GET | `/opensearch.xml` | OpenSearch descriptor |

JSON response:

```json
{
  "query": "rust async",
  "category": "all",
  "results": [
    {"title": "...", "url": "...", "snippet": "...", "engines": ["wikipedia"], "score": 11.0}
  ],
  "warnings": []
}
```

## Ranking and URL handling

- Results are normalized: fragments, `utm_*`, click ids, default ports and trailing slashes are removed. Remaining parameters are sorted by decoded key, preserving repeated-key order and the original encoded bytes (`%C0` and `%C1` stay distinct).
- DuckDuckGo redirects are unwrapped only on DuckDuckGo's `/l/` endpoint, including relative links. External URLs retain their own `uddg` parameters.
- Mojeek associates each title with the following snippet in its container, skipping ads. If the next result starts first, the snippet stays empty.
- Results are deduplicated by canonical URL.
- Score combines the number of distinct engines and their positions; ties are resolved by best position and URL.

## Limitations

- Ten built-in engines; no image proxy, limiter, answerers or plugin system.
- Scraping-based engines may break or require CAPTCHA; enable/disable engines in config.
- Reddit, GitHub, npm and arXiv use public APIs without authentication. Lobsters has no JSON search endpoint (`/search.json` answers HTTP 404), so its engine parses the public HTML search page. GitHub allows 10 unauthenticated search requests per minute; Reddit may return HTTP 403 or 429 and arXiv may return HTTP 429 or 503 when rate-limited or overloaded; rate limits and HTTP errors are reported as per-engine warnings instead of failing the whole search.

## Development

```bash
cargo fmt --all -- --check
cargo clippy --all-targets --all-features --locked -- -D warnings
cargo test --all-targets --locked
```

## License

AGPL-3.0-only. See [`LICENSE`](LICENSE).
