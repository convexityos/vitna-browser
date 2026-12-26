# Vitna Browser

A fast, security-hardened, zero-Chromium headless browser written in pure Rust.

Designed as the lightweight Tier-1 web execution engine for AI agents, structured extraction, Markdown reading, deterministic screenshots, and sandboxed local verification, with first-class CLI, HTTP API, Chrome DevTools Protocol (CDP), and Model Context Protocol (MCP) interfaces.

## Why Vitna Browser

Headless Chromium ships 300+ MB of binaries, spawns multi-process trees, and consumes 200-500 MB of RSS per warm instance. For ordinary HTML/JS pages, documentation, SPA shells, JSON APIs, and local dev-server verification, Vitna Browser provides a single compact pure-Rust binary:

- **Zero Chromium, zero C/C++ build dependencies**: 100% pure Rust workspace (`html5ever` + `boa_engine` + `taffy` + `tiny-skia` + `rustls`/`RustCrypto`).
- **Audited TLS & fail-closed SSRF guard**: Uses `rustls` + `rustls-rustcrypto` + `webpki-roots` (never custom TLS), single-resolve DNS pinning, and blocks RFC1918, link-local / cloud metadata (`169.254.169.254`), CGNAT, ULA, IPv4-mapped IPv6, NAT64, credentialed URLs, and loopback by default (`--allow-loopback` for dev servers).
- **Bounded JS execution**: ES2024 runtime (`boa_engine`) with strict loop-iteration, recursion, and stack limits so hostile infinite loops terminate deterministically.
- **Lazy layout & paint**: Layout (`taffy`) and rasterization (`tiny-skia` -> PNG, JPEG, PDF 1.4) only run when a screenshot or PDF is requested; text/Markdown/DOM extraction skips layout entirely.
- **Four native interfaces**:
  1. **CLI**: `html`, `markdown`, `text`, `links`, `extract`, `screenshot`, `pdf`
  2. **HTTP API**: `POST /v1/render`, `/v1/html`, `/v1/markdown`, `/v1/text`, `/v1/extract`, `/v1/screenshot`, `GET /healthz` (with optional Bearer token auth and semaphore concurrency limits)
  3. **CDP**: WebSocket (`ws://127.0.0.1:9222/devtools/browser`, `/devtools/page/1`, `/json/version`, `/json/list`) and `--remote-debugging-pipe` (NUL-delimited JSON-RPC)
  4. **MCP**: `vitna-browser mcp` (stdio) and `POST /mcp` (Streamable HTTP) exposing `browser_navigate`, `browser_markdown`, `browser_extract`, `browser_screenshot`, and `browser_evaluate`

## Measured Performance (Ubuntu 26.04 CI Release Build)

Verified directly in GitHub Actions CI ([run 51909178223](https://github.com/convexityos/vitna-browser/actions/runs/51909178223), commit `a02102f`, `rustc 1.101.0`, `ubuntu-26.04 x86_64`, `cargo test --workspace` 11/11 passing + live Playwright `chromium.connectOverCDP` passing; see [docs/CONFORMANCE.md](docs/CONFORMANCE.md)):

| Metric | Measured Result |
| --- | ---: |
| Single stripped release binary (`target/release/vitna-browser`) | **7.29 MiB** (`7,644,032` bytes) |
| Peak RSS across 85 live SPA render/extract/PNG requests (`VmHWM`) | **41.45 MiB** (`39.84 MiB` on `e16cc10`) |
| JS + `fetch()` SPA full render (`POST /v1/render`, 25x) | **4.65 ms** p50 / **7.24 ms** p95 |
| JS + `fetch()` SPA Markdown (`POST /v1/markdown`, 25x) | **4.70 ms** p50 / **6.26 ms** p95 |
| JS + `fetch()` SPA selector extraction (`POST /v1/extract`, 25x) | **4.73 ms** p50 / **6.72 ms** p95 |
| 800x600 layout + software PNG screenshot (`POST /v1/screenshot`, 10x) | **10.53 ms** p50 / **13.43 ms** p95 |
| Live Playwright `chromium.connectOverCDP` (`goto` + `title` + `evaluate` + `screenshot`) | **PASS** (173 ms total, `37,903` PNG bytes) |

## Scope and Non-Goals

Vitna Browser is **not** a stealth or anti-bot evasion engine. It identifies itself honestly (`VitnaBrowser/0.1`), detects WAF/bot challenges (Cloudflare, AWS WAF, DataDome, PerimeterX) and returns `target_challenge` cleanly so callers can escalate to a full Tier-2 browser (Chromium / Camoufox / CloakBrowser) when needed.

## Workspace Architecture

| Crate | Purpose |
| --- | --- |
| `crates/vb-net` | SSRF DNS-pinned HTTP/HTTPS client (`rustls` + `RustCrypto`), HTTP CONNECT proxy support, request/byte/redirect/timeout caps |
| `crates/vb-dom` | Arena-indexed WHATWG HTML5 DOM (`html5ever`) with fragment parsing, mutation, and serialization |
| `crates/vb-css` | CSS parser, selector matcher (`#id`, `.class`, `[attr]`, combinators, `:nth-child`, `:not`), specificity cascade |
| `crates/vb-js` | Sandboxed ES2024 runtime (`boa_engine`) with Web/DOM/Fetch/Timer/Storage bindings and `RuntimeLimits` |
| `crates/vb-layout` | Lazy Flexbox/Block/Grid layout engine (`taffy`) |
| `crates/vb-paint` | Pure-Rust 2D software rasterizer (`tiny-skia` -> PNG/JPEG) and PDF 1.4 emitter |
| `crates/vb-extract` | Native Markdown, readable text, CSS selector, challenge detection, and SHA-256 receipt extraction |
| `crates/vb-engine` | Page execution pipeline (`render_url`) and thread-safe actor-backed `PageSession` |
| `apps/vitna-browser` | Single binary exposing CLI, HTTP server, CDP WebSocket + pipe, MCP server, and OS memory containment |

## Quickstart

```bash
# Build and test (Linux / macOS / Windows without Application Control blocking local unsigned builds)
cargo test --workspace
cargo build --release --bin vitna-browser

# Render a JS page to Markdown
vitna-browser markdown https://example.com

# Capture a PNG screenshot with SHA-256 digest
vitna-browser screenshot https://example.com -o page.png

# Start the HTTP + CDP + Streamable HTTP MCP server
vitna-browser serve --bind 127.0.0.1:9222 --cdp --allow-loopback

# Run as an MCP server over stdio
vitna-browser mcp --allow-loopback
```

Or via Docker:

```bash
docker build -t vitna-browser .
docker run --rm -p 9222:9222 vitna-browser
```

## License

Licensed under the Apache License, Version 2.0. See [LICENSE](LICENSE).
