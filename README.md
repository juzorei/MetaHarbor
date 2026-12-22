# MetaHarbor

Private, self-hosted metasearch in one Rust binary. It queries several search engines in parallel, strips tracking parameters, deduplicates and ranks results, and serves an HTML interface and JSON API.

## Engines

| Engine | Bang | Category |
| --- | --- | --- |
| Wikipedia | `!w` | general |
| DuckDuckGo HTML | `!ddg` | general |
| Mojeek | `!mjk` | general |
| Hacker News (Algolia) | `!hn` | news |
| Stack Overflow | `!so` | it |

## Build and run

```bash
cargo build --release
cp config.example.toml config.toml
./target/release/metaharbor serve --config config.toml
```

Open http://127.0.0.1:8080. Configuration can also be supplied through `METAHARBOR_*` environment variables.

## HTTP interface

| Method | Path | Description |
| --- | --- | --- |
| GET | `/` | HTML search page |
| GET | `/search?q=...&format=json` | HTML or JSON results |
| GET | `/api/search?q=...` | JSON results |
| GET | `/health` | Health and enabled engines |
| GET | `/opensearch.xml` | OpenSearch descriptor |

JSON response: `{"query", "category", "results": [{"title", "url", "snippet", "engines", "score"}], "warnings"}`.

## Notes

- Server-rendered HTML, inline CSS, no JavaScript or external CDN.
- Engine failures and timeouts are returned in `warnings` without failing the request.
- Public search engines may change markup or require CAPTCHA; engines can be enabled or disabled in config.

## Limitations

- Five built-in engines; no image proxy, limiter, answerers or plugin system.
- Scraping-based engines need occasional maintenance.

## License

AGPL-3.0-only. See `LICENSE`.
