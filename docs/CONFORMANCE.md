# Vitna Browser Conformance and Verification Report

This document records the exact, honest verification status of `vitna-browser`. Unmeasured items stay explicitly marked as pending rather than estimated.

## Architecture & Security Checklist

| Capability | Status | Implementation |
| --- | --- | --- |
| Pure-Rust TLS (`rustls` + `RustCrypto` + `webpki-roots`) | Verified (CI) | `crates/vb-net/src/lib.rs` |
| Single-resolve SSRF DNS pinning (RFC1918, loopback, 169.254.169.254, CGNAT, ULA, IPv4-mapped IPv6, NAT64) | Verified (CI) | `crates/vb-net/src/lib.rs` |
| HTTP CONNECT proxy tunnel support (`--proxy-server`) | Implemented | `crates/vb-net/src/lib.rs` |
| Request, byte, response size, redirect, and timeout hard caps | Verified (CI) | `crates/vb-net/src/lib.rs` |
| WHATWG HTML5 arena DOM (`html5ever`, u32 indices) | Verified (CI) | `crates/vb-dom/src/lib.rs` |
| CSS selector engine + cascade (`#id`, `.class`, `[attr]`, combinators, `:first-child`, `:last-child`, `:nth-child`, `:not`, `:empty`) | Verified (CI) | `crates/vb-css/src/lib.rs` |
| Sandboxed ES2024 JS (`boa_engine`) with loop/recursion/stack limits | Verified (CI) | `crates/vb-js/src/lib.rs` |
| Lazy Flexbox/Block/Grid layout (`taffy`) | Verified (CI) | `crates/vb-layout/src/lib.rs` |
| PNG, JPEG, and PDF 1.4 output (`tiny-skia` + `png` + `jpeg-encoder`) | Verified (CI) | `crates/vb-paint/src/lib.rs` |
| Challenge detection (`cloudflare`, `aws_waf`, `datadome`, `perimeterx`) & SHA-256 receipts | Verified (CI) | `crates/vb-extract/src/lib.rs` |
| HTTP API (`/v1/render`, `/v1/html`, `/v1/markdown`, `/v1/text`, `/v1/extract`, `/v1/screenshot`, `/healthz`) | Verified (CI) | `apps/vitna-browser/src/http_server.rs` |
| CDP WebSocket (`/json/version`, `/json/list`, `ws://.../devtools/browser`, `ws://.../devtools/page/1`) | Verified (CI) | `apps/vitna-browser/src/cdp.rs`, `apps/vitna-browser/src/http_server.rs` |
| CDP `--remote-debugging-pipe` (NUL-delimited JSON-RPC) | Implemented | `apps/vitna-browser/src/cdp.rs` |
| MCP server (stdio + `POST /mcp` Streamable HTTP) | Verified (CI) | `apps/vitna-browser/src/mcp.rs` |
| OS memory containment (Windows Job Objects; Linux container/cgroup) | Implemented | `apps/vitna-browser/src/sandbox.rs` |

## Verified Linux CI Measurements (GitHub Actions)

- **CI Run**: [51896649654](https://github.com/convexityos/vitna-browser/actions/runs/51896649654) (`2026-12-26`, commit `e16cc10`, status: **PASS**)
- **Runner**: GitHub Actions `ubuntu-26.04` (`x86_64-unknown-linux-gnu`), `rustc 1.101.0 (4fe83d837 2026-12-22)`, LLVM `23.1.8`
- **Build profile**: `[profile.release]` (`opt-level = "z"`, `lto = true`, `codegen-units = 1`, `panic = "abort"`, `strip = true`)
- **Workspace test suite (`cargo test --workspace`)**: **11 passed, 0 failed, 0 ignored** (unit tests across `vb-css`, `vb-dom`, `vb-extract`, `vb-js`, `vb-net`, `vb-paint` plus 3 end-to-end loopback HTTP/SPA/SSRF/challenge/CDP/MCP integration tests in `apps/vitna-browser/tests/integration.rs`).

| Metric | Measured Result | Target / Bound |
| --- | ---: | --- |
| Single stripped release binary (`target/release/vitna-browser`) | **7.22 MiB** (`7,573,352` bytes) | `< 30 MiB` (pass) |
| Daemon peak RSS across 85 live SPA requests (`/proc/<pid>/status` `VmHWM`) | **39.84 MiB** | `< 40 MiB` (pass) |
| `POST /v1/render` (25x JS `setTimeout` + `fetch('/api/item')` SPA) | **6.73 ms** p50 / **9.72 ms** p95 | `< 50 ms` p50 (pass) |
| `POST /v1/markdown` (25x JS+fetch SPA -> Markdown + SHA-256) | **6.95 ms** p50 / **10.83 ms** p95 | `< 50 ms` p50 (pass) |
| `POST /v1/extract` (25x JS+fetch SPA -> CSS selectors) | **6.72 ms** p50 / **9.08 ms** p95 | `< 50 ms` p50 (pass) |
| `POST /v1/screenshot` (10x 800x600 layout + tiny-skia PNG) | **16.97 ms** p50 / **19.52 ms** p95 | `< 50 ms` p50 (pass) |

## Remaining Live External Gates

- **Playwright `chromium.connectOverCDP` external client suite**: Pending dedicated Node + Playwright CI job (internal CDP dispatcher + session lifecycle test passes in `tests/integration.rs`, and `vitna-web` validates the NUL-delimited `--remote-debugging-pipe` profile in `tests/unblocker-tiered-browser.test.mjs`).
- **Live Windows native binary execution**: On Windows 11 hosts with Smart App Control enabled, unsigned locally built `.exe` binaries are blocked by OS policy (`os error 4551`); release distribution on Windows requires Authenticode signing.
