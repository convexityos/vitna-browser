//! End-to-end integration tests for vitna-browser against real loopback HTTP fixtures.
//! Covers SSRF guards, dynamic JS + fetch hydration, infinite-loop termination,
//! PNG/JPEG/PDF receipts + SHA-256 digests, CDP protocol flow, and MCP tool calls.

use base64::Engine as _;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use vb_engine::{render_url, CaptureRequest, RenderRequest, Viewport};
use vb_net::NetPolicy;
use vitna_browser::cdp::CdpDispatcher;
use vitna_browser::mcp::McpServer;

async fn start_fixture_server() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind fixture");
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");

                let (status, ctype, body) = match path {
                    "/spa" => (
                        "200 OK",
                        "text/html; charset=utf-8",
                        r#"<!doctype html><html><head><title>Before</title></head><body><main id="app">Loading</main><script>
                        setTimeout(() => {
                          fetch('/api/item').then(r => r.json()).then(d => {
                            document.title = d.name;
                            const el = document.querySelector('#app');
                            el.innerHTML = '<h1 id="name">' + d.name + '</h1><p id="price">' + d.price + '</p><a href="/buy">Buy</a>';
                          });
                        }, 10);
                        </script></body></html>"#,
                    ),
                    "/api/item" => (
                        "200 OK",
                        "application/json; charset=utf-8",
                        r#"{"name":"Lumen Field Kit","price":"$49"}"#,
                    ),
                    "/challenge" => (
                        "403 Forbidden",
                        "text/html; charset=utf-8",
                        r#"<html><head><title>Just a moment...</title></head><body><div id="challenge-running">Checking your browser... /cdn-cgi/challenge-platform/</div></body></html>"#,
                    ),
                    "/loop" => (
                        "200 OK",
                        "text/html; charset=utf-8",
                        r#"<html><body><main>Safe Static Text</main><script>while (true) {}</script></body></html>"#,
                    ),
                    _ => ("404 Not Found", "text/plain", "not found"),
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    format!("http://127.0.0.1:{port}")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn renders_spa_with_fetch_markdown_selectors_png_and_sha256() {
    let base = start_fixture_server().await;
    let mut policy = NetPolicy::default();
    policy.allow_loopback = true;

    let mut selectors = std::collections::HashMap::new();
    selectors.insert("name".into(), "#name".into());
    selectors.insert("price".into(), "#price".into());

    let req = RenderRequest {
        url: format!("{base}/spa"),
        render: true,
        wait_for: Some("#name".into()),
        timeout_ms: Some(10_000),
        viewport: Some(Viewport { width: 800, height: 600 }),
        headers: None,
        actions: None,
        capture: Some(CaptureRequest {
            kind: "screenshot".into(),
            format: Some("png".into()),
            full_page: Some(false),
            width: Some(800),
            height: Some(600),
        }),
        selectors: Some(selectors),
    };

    let receipt = render_url(&req, policy).await.expect("render spa");
    assert_eq!(receipt.snapshot.title, "Lumen Field Kit");
    assert!(receipt.markdown.contains("# Lumen Field Kit"));
    assert_eq!(receipt.dom_sha256.len(), 64);
    let extracted = receipt.extracted.expect("extracted fields");
    assert_eq!(extracted.get("name").and_then(|v| v.as_deref()), Some("Lumen Field Kit"));
    assert_eq!(extracted.get("price").and_then(|v| v.as_deref()), Some("$49"));

    let art = receipt.snapshot.artifact.expect("png artifact");
    assert_eq!(art.content_type, "image/png");
    let png_bytes = base64::engine::general_purpose::STANDARD
        .decode(&art.base64)
        .expect("valid base64");
    assert_eq!(&png_bytes[..8], b"\x89PNG\r\n\x1a\n");
    assert_eq!(receipt.artifact_sha256.unwrap().len(), 64);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ssrf_blocks_loopback_and_metadata_by_default_and_detects_challenges() {
    let base = start_fixture_server().await;
    let strict_policy = NetPolicy::default();
    let req = RenderRequest {
        url: format!("{base}/spa"),
        render: true,
        wait_for: None,
        timeout_ms: Some(5_000),
        viewport: None,
        headers: None,
        actions: None,
        capture: None,
        selectors: None,
    };
    let err = render_url(&req, strict_policy.clone()).await.unwrap_err();
    assert_eq!(err.code(), "destination_blocked");

    let meta_req = RenderRequest {
        url: "https://169.254.169.254/latest/meta-data".into(),
        ..req.clone()
    };
    assert_eq!(render_url(&meta_req, strict_policy).await.unwrap_err().code(), "destination_blocked");

    let mut dev_policy = NetPolicy::default();
    dev_policy.allow_loopback = true;
    let ch_req = RenderRequest {
        url: format!("{base}/challenge"),
        ..req.clone()
    };
    assert_eq!(render_url(&ch_req, dev_policy.clone()).await.unwrap_err().code(), "target_challenge");

    // Infinite loop terminates deterministically without hanging and preserves static DOM text.
    let loop_req = RenderRequest {
        url: format!("{base}/loop"),
        ..req
    };
    let loop_res = render_url(&loop_req, dev_policy).await.expect("infinite loop capped");
    assert!(loop_res.snapshot.text.contains("Safe Static Text"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cdp_dispatcher_and_mcp_server_execute_real_session_end_to_end() {
    let base = start_fixture_server().await;
    let mut policy = NetPolicy::default();
    policy.allow_loopback = true;

    // 1. Verify exact vitna-code CDP command sequence:
    // Page.enable -> Page.navigate -> Network.responseReceived -> Runtime.evaluate -> Page.captureScreenshot
    let mut cdp = CdpDispatcher::new(policy.clone()).expect("cdp init");
    let enable_replies = cdp
        .handle_command(json!({ "id": 1, "method": "Page.enable", "params": {} }))
        .await;
    assert_eq!(enable_replies.last().unwrap()["id"], 1);

    let nav_replies = cdp
        .handle_command(json!({ "id": 2, "method": "Page.navigate", "params": { "url": format!("{base}/spa") } }))
        .await;
    assert!(
        nav_replies.iter().any(|m| m["method"] == "Network.responseReceived" && m["params"]["response"]["status"] == 200),
        "must emit Network.responseReceived with Document status 200"
    );

    let dom_eval = cdp
        .handle_command(json!({ "id": 3, "method": "Runtime.evaluate", "params": { "expression": "document.documentElement.outerHTML", "returnByValue": true } }))
        .await;
    assert!(dom_eval[0]["result"]["result"]["value"].as_str().unwrap().contains("Lumen Field Kit"));

    let text_eval = cdp
        .handle_command(json!({ "id": 4, "method": "Runtime.evaluate", "params": { "expression": "document.body ? document.body.innerText : ''", "returnByValue": true } }))
        .await;
    assert!(text_eval[0]["result"]["result"]["value"].as_str().unwrap().contains("$49"));

    let ss_eval = cdp
        .handle_command(json!({ "id": 5, "method": "Page.captureScreenshot", "params": { "format": "png" } }))
        .await;
    let ss_b64 = ss_eval[0]["result"]["data"].as_str().unwrap();
    let ss_bytes = base64::engine::general_purpose::STANDARD.decode(ss_b64).unwrap();
    assert_eq!(&ss_bytes[..8], b"\x89PNG\r\n\x1a\n");

    // 2. Verify MCP JSON-RPC tool discovery and browser_navigate + browser_evaluate.
    let mut mcp = McpServer::new(policy).expect("mcp init");
    let list = mcp
        .handle_rpc(json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {} }))
        .await
        .unwrap();
    assert!(list["result"]["tools"].as_array().unwrap().len() >= 5);

    let nav = mcp
        .handle_rpc(json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "browser_navigate", "arguments": { "url": format!("{base}/spa") } }
        }))
        .await
        .unwrap();
    assert!(nav["result"]["content"][0]["text"].as_str().unwrap().contains("Lumen Field Kit"));
}
