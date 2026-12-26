# Vitna Browser Conformance and Verification Report

This document records the exact, honest verification status of `vitna-browser`. Unmeasured metrics stay explicitly marked as pending rather than estimated.

## Architecture & Security Checklist

| Capability | Status | Implementation |
| --- | --- | --- |
| Pure-Rust TLS (`rustls` + `RustCrypto` + `webpki-roots`) | Implemented | `crates/vb-net/src/lib.rs` |
| Single-resolve SSRF DNS pinning (RFC1918, loopback, 169.254.169.254, CGNAT, ULA, IPv4-mapped IPv6, NAT64) | Implemented | `crates/vb-net/src/lib.rs` |
| HTTP CONNECT proxy tunnel support (`--proxy-server`) | Implemented | `crates/vb-net/src/lib.rs` |
| Request, byte, response size, redirect, and timeout hard caps | Implemented | `crates/vb-net/src/lib.rs` |
| WHATWG HTML5 arena DOM (`html5ever`, u32 indices) | Implemented | `crates/vb-dom/src/lib.rs` |
| CSS selector engine + cascade (`#id`, `.class`, `[attr]`, combinators, `:first-child`, `:last-child`, `:nth-child`, `:not`, `:empty`) | Implemented | `crates/vb-css/src/lib.rs` |
| Sandboxed ES2024 JS (`boa_engine`) with loop/recursion/stack limits | Implemented | `crates/vb-js/src/lib.rs` |
| Lazy Flexbox/Block/Grid layout (`taffy`) | Implemented | `crates/vb-layout/src/lib.rs` |
| PNG, JPEG, and PDF 1.4 output (`tiny-skia` + `png` + `jpeg-encoder`) | Implemented | `crates/vb-paint/src/lib.rs` |
| Challenge detection (`cloudflare`, `aws_waf`, `datadome`, `perimeterx`) & SHA-256 receipts | Implemented | `crates/vb-extract/src/lib.rs` |
| HTTP API (`/v1/render`, `/v1/html`, `/v1/markdown`, `/v1/text`, `/v1/extract`, `/v1/screenshot`, `/healthz`) | Implemented | `apps/vitna-browser/src/http_server.rs` |
| CDP WebSocket (`/json/version`, `/json/list`, `ws://.../devtools/browser`, `ws://.../devtools/page/1`) | Implemented | `apps/vitna-browser/src/cdp.rs`, `apps/vitna-browser/src/http_server.rs` |
| CDP `--remote-debugging-pipe` (NUL-delimited JSON-RPC) | Implemented | `apps/vitna-browser/src/cdp.rs` |
| MCP server (stdio + `POST /mcp` Streamable HTTP) | Implemented | `apps/vitna-browser/src/mcp.rs` |
| OS memory containment (Windows Job Objects; Linux container/cgroup) | Implemented | `apps/vitna-browser/src/sandbox.rs` |

## Verification Environment & Remaining Live Gate

- **Dependency resolution (`Cargo.lock`)**: Verified (325 crates resolved and downloaded cleanly against `rustc 1.101.0` / `cargo 1.101.0`).
- **Source API audit**: Audited all 9 workspace crates against the exact downloaded Cargo registry crate sources (`boa_engine 0.20.0`, `html5ever 0.29.1`, `markup5ever 0.14.1`, `taffy 0.7.7`, `tiny-skia 0.11.4`, `rustls 0.23.49`, `rustls-rustcrypto 0.0.2-alpha`, `tungstenite 0.24.0`, `hyper 1.13.1`, `png 0.17.16`, `jpeg-encoder 0.6.1`).
- **Live Rust execution on this Windows 11 workstation**: **Blocked by host OS policy** (`os error 4551: An Application Control policy has blocked this file`). Windows Smart App Control blocks executing any locally compiled unsigned `.exe` binary (including Cargo's `build_script_build.exe` for `icu_properties_data` and even a standalone 1-line `fn main() {}` executable), and Docker Desktop's Linux VM service (`com.docker.service`) is stopped on this host.
- **Exact remaining live verification command** (run on Linux, macOS, Docker, or GitHub Actions via `.github/workflows/ci.yml`):

```bash
cargo test --workspace
cargo build --release --bin vitna-browser
ls -lh target/release/vitna-browser
```

- **Pending live measurements** (to be populated directly from CI / Linux release run):
  - Release binary size (target: < 30 MB)
  - Fixture render p50 latency vs local Chromium baseline (local Chromium baseline measured on this workstation: `reader` p50 1579 ms, `extract-selectors` p50 610.75 ms, `screenshot-png` p50 568.14 ms, `unblocker` p50 516.71 ms)
  - Peak RSS under `vitna-web` fixture workload (target: < 40 MB)
  - Playwright `chromium.connectOverCDP` live suite pass count
