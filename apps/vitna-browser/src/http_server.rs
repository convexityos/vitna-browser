//! Worker-pooled HTTP API + RFC 6455 CDP WebSocket server + Streamable HTTP MCP endpoint.

use crate::cdp::CdpDispatcher;
use crate::mcp::McpServer;
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use http::{header, Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde_json::{json, Value};
use sha2::Digest;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::net::TcpListener;
use tokio::sync::{Mutex, Semaphore};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::WebSocketStream;
use vb_engine::{render_url_with_options, CaptureRequest, RenderRequest};
use vb_net::NetPolicy;

const MAX_BODY_BYTES: usize = 131_072;

#[derive(Clone)]
pub struct ServerState {
    pub policy: NetPolicy,
    pub token: Option<String>,
    pub semaphore: Arc<Semaphore>,
    pub max_concurrent: usize,
    pub bind_addr: SocketAddr,
    pub mcp: Arc<Mutex<McpServer>>,
}

pub async fn run_server(
    bind: &str,
    policy: NetPolicy,
    token: Option<String>,
    max_concurrent: usize,
) -> Result<(), String> {
    let listener = TcpListener::bind(bind)
        .await
        .map_err(|e| format!("failed to bind {bind}: {e}"))?;
    let local_addr = listener.local_addr().map_err(|e| e.to_string())?;
    let mcp = Arc::new(Mutex::new(McpServer::new(policy.clone())?));
    let state = Arc::new(ServerState {
        policy,
        token,
        semaphore: Arc::new(Semaphore::new(max_concurrent.max(1))),
        max_concurrent: max_concurrent.max(1),
        bind_addr: local_addr,
        mcp,
    });

    eprintln!(
        "vitna-browser: listening on http://{local_addr} (CDP ws://{local_addr}/devtools/page/1, concurrency={})",
        state.max_concurrent
    );

    loop {
        let (stream, _) = listener.accept().await.map_err(|e| e.to_string())?;
        let _ = stream.set_nodelay(true);
        let st = state.clone();
        tokio::spawn(async move {
            let io = TokioIo::new(stream);
            let service = service_fn(move |req| {
                let s = st.clone();
                async move { Ok::<_, hyper::Error>(handle_http(req, s).await) }
            });
            let _ = hyper::server::conn::http1::Builder::new()
                .serve_connection(io, service)
                .with_upgrades()
                .await;
        });
    }
}

fn json_resp(status: StatusCode, body: Value) -> Response<Full<Bytes>> {
    let data = serde_json::to_vec(&body).unwrap_or_default();
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-store")
        .header("x-content-type-options", "nosniff")
        .body(Full::new(Bytes::from(data)))
        .unwrap()
}

fn authorized(req: &Request<Incoming>, expected: &Option<String>) -> bool {
    let Some(secret) = expected else {
        return true;
    };
    let Some(raw) = req.headers().get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let Some(token) = raw.strip_prefix("Bearer ") else {
        return false;
    };
    // Constant-time digest comparison
    let a = sha2::Sha256::digest(token.as_bytes());
    let b = sha2::Sha256::digest(secret.as_bytes());
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

async fn read_json_body(req: Request<Incoming>) -> Result<Value, StatusCode> {
    let body = req.into_body().collect().await.map_err(|_| StatusCode::BAD_REQUEST)?.to_bytes();
    if body.len() > MAX_BODY_BYTES {
        return Err(StatusCode::PAYLOAD_TOO_LARGE);
    }
    serde_json::from_slice(&body).map_err(|_| StatusCode::BAD_REQUEST)
}

async fn handle_http(req: Request<Incoming>, state: Arc<ServerState>) -> Response<Full<Bytes>> {
    let raw_path = req.uri().path();
    let path = if raw_path.len() > 1 {
        raw_path.trim_end_matches('/').to_string()
    } else {
        raw_path.to_string()
    };
    let method = req.method().clone();

    // RFC 6455 WebSocket upgrade for CDP (/devtools/browser or /devtools/page/*)
    if method == Method::GET
        && (path == "/devtools/browser" || path.starts_with("/devtools/page/") || path == "/")
        && req
            .headers()
            .get(header::UPGRADE)
            .and_then(|v| v.to_str().ok())
            .map(|v| v.eq_ignore_ascii_case("websocket"))
            .unwrap_or(false)
    {
        if !authorized(&req, &state.token) {
            return json_resp(StatusCode::UNAUTHORIZED, json!({ "error": { "code": "unauthorized" } }));
        }
        return upgrade_cdp_websocket(req, state.policy.clone());
    }

    if method == Method::GET && (path == "/healthz" || path == "/health") {
        return json_resp(
            StatusCode::OK,
            json!({
                "ok": true,
                "engine": "vitna-browser",
                "version": env!("CARGO_PKG_VERSION"),
                "inHouse": true,
                "capacity": state.max_concurrent,
                "available": state.semaphore.available_permits()
            }),
        );
    }

    // CDP discovery endpoints for Playwright connectOverCDP / Puppeteer browserURL
    if method == Method::GET && path == "/json/version" {
        let addr = state.bind_addr;
        return json_resp(
            StatusCode::OK,
            json!({
                "Browser": "VitnaBrowser/0.1",
                "Protocol-Version": "1.3",
                "User-Agent": "VitnaBrowser/0.1 (+https://vitna.ai)",
                "V8-Version": "boa-es2024",
                "webSocketDebuggerUrl": format!("ws://{addr}/devtools/browser")
            }),
        );
    }

    if method == Method::GET && (path == "/json/list" || path == "/json") {
        let addr = state.bind_addr;
        return json_resp(
            StatusCode::OK,
            json!([{
                "id": "vitna-page-1",
                "type": "page",
                "title": "about:blank",
                "url": "about:blank",
                "webSocketDebuggerUrl": format!("ws://{addr}/devtools/page/1")
            }]),
        );
    }

    if !authorized(&req, &state.token) {
        return json_resp(StatusCode::UNAUTHORIZED, json!({ "error": { "code": "unauthorized" } }));
    }

    if method == Method::POST && path == "/mcp" {
        let body = match read_json_body(req).await {
            Ok(v) => v,
            Err(code) => return json_resp(code, json!({ "error": { "code": "invalid_request" } })),
        };
        let mut mcp = state.mcp.lock().await;
        return match mcp.handle_rpc(body).await {
            Some(reply) => json_resp(StatusCode::OK, reply),
            None => Response::builder().status(StatusCode::ACCEPTED).body(Full::new(Bytes::new())).unwrap(),
        };
    }

    if method != Method::POST {
        return json_resp(StatusCode::METHOD_NOT_ALLOWED, json!({ "error": { "code": "method_not_allowed" } }));
    }

    let body = match read_json_body(req).await {
        Ok(v) => v,
        Err(StatusCode::PAYLOAD_TOO_LARGE) => {
            return json_resp(StatusCode::PAYLOAD_TOO_LARGE, json!({ "error": { "code": "request_body_too_large" } }));
        }
        Err(_) => {
            return json_resp(StatusCode::BAD_REQUEST, json!({ "error": { "code": "invalid_browser_options" } }));
        }
    };

    // Accept either `{ input: { url, ... } }` (vitna-web worker envelope) or direct `{ url, ... }`.
    let input_val = body.get("input").cloned().unwrap_or(body);
    let mut render_req: RenderRequest = match serde_json::from_value(input_val) {
        Ok(r) => r,
        Err(_) => return json_resp(StatusCode::BAD_REQUEST, json!({ "error": { "code": "invalid_browser_options" } })),
    };

    if path == "/v1/screenshot" && render_req.capture.is_none() {
        render_req.capture = Some(CaptureRequest {
            kind: "screenshot".into(),
            format: Some("png".into()),
            full_page: Some(false),
            width: render_req.viewport.as_ref().map(|v| v.width),
            height: render_req.viewport.as_ref().map(|v| v.height),
        });
    }

    let Ok(_permit) = state.semaphore.clone().try_acquire_owned() else {
        return json_resp(StatusCode::TOO_MANY_REQUESTS, json!({ "error": { "code": "browser_worker_busy" } }));
    };

    let need_markdown = path == "/v1/markdown";
    match render_url_with_options(&render_req, state.policy.clone(), need_markdown).await {
        Ok(receipt) => match path.as_str() {
            "/v1/render" => json_resp(StatusCode::OK, json!({ "snapshot": receipt.snapshot })),
            "/v1/html" => json_resp(
                StatusCode::OK,
                json!({
                    "url": receipt.snapshot.final_url,
                    "title": receipt.snapshot.title,
                    "html": receipt.snapshot.html,
                    "domSha256": receipt.dom_sha256,
                    "durationMs": receipt.duration_ms
                }),
            ),
            "/v1/markdown" => json_resp(
                StatusCode::OK,
                json!({
                    "url": receipt.snapshot.final_url,
                    "title": receipt.snapshot.title,
                    "markdown": receipt.markdown,
                    "links": receipt.snapshot.links,
                    "domSha256": receipt.dom_sha256,
                    "durationMs": receipt.duration_ms
                }),
            ),
            "/v1/text" => json_resp(
                StatusCode::OK,
                json!({
                    "url": receipt.snapshot.final_url,
                    "title": receipt.snapshot.title,
                    "text": receipt.snapshot.text,
                    "domSha256": receipt.dom_sha256,
                    "durationMs": receipt.duration_ms
                }),
            ),
            "/v1/extract" => json_resp(
                StatusCode::OK,
                json!({
                    "url": receipt.snapshot.final_url,
                    "data": receipt.extracted,
                    "domSha256": receipt.dom_sha256,
                    "durationMs": receipt.duration_ms
                }),
            ),
            "/v1/screenshot" => json_resp(
                StatusCode::OK,
                json!({
                    "url": receipt.snapshot.final_url,
                    "title": receipt.snapshot.title,
                    "artifact": receipt.snapshot.artifact,
                    "artifactSha256": receipt.artifact_sha256,
                    "durationMs": receipt.duration_ms
                }),
            ),
            _ => json_resp(StatusCode::NOT_FOUND, json!({ "error": { "code": "not_found" } })),
        },
        Err(err) => {
            let http_status = match err.code() {
                "destination_blocked" | "invalid_browser_options" | "invalid_selector" => StatusCode::BAD_REQUEST,
                "target_challenge" | "target_blocked" => StatusCode::FORBIDDEN,
                "target_timeout" => StatusCode::GATEWAY_TIMEOUT,
                _ => StatusCode::BAD_GATEWAY,
            };
            json_resp(
                http_status,
                json!({
                    "error": {
                        "code": err.code(),
                        "statusCode": err.status_code()
                    }
                }),
            )
        }
    }
}

fn upgrade_cdp_websocket(req: Request<Incoming>, policy: NetPolicy) -> Response<Full<Bytes>> {
    let Some(ws_key) = req.headers().get("sec-websocket-key").and_then(|v| v.to_str().ok()).map(|s| s.to_string()) else {
        return json_resp(StatusCode::BAD_REQUEST, json!({ "error": { "code": "missing_ws_key" } }));
    };
    let accept = compute_ws_accept(&ws_key);

    tokio::spawn(async move {
        if let Ok(upgraded) = hyper::upgrade::on(req).await {
            let io = TokioIo::new(upgraded);
            let mut ws = WebSocketStream::from_raw_socket(
                io,
                tokio_tungstenite::tungstenite::protocol::Role::Server,
                None,
            )
            .await;
            let Ok(mut dispatcher) = CdpDispatcher::new(policy) else {
                return;
            };
            while let Some(Ok(frame)) = ws.next().await {
                match frame {
                    Message::Text(text) => {
                        if let Ok(msg) = serde_json::from_str::<Value>(&text) {
                            let replies = dispatcher.handle_command(msg).await;
                            for reply in replies {
                                let payload = serde_json::to_string(&reply).unwrap_or_default();
                                if ws.send(Message::Text(payload)).await.is_err() {
                                    return;
                                }
                            }
                        }
                    }
                    Message::Ping(p) => {
                        let _ = ws.send(Message::Pong(p)).await;
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }
        }
    });

    Response::builder()
        .status(StatusCode::SWITCHING_PROTOCOLS)
        .header(header::UPGRADE, "websocket")
        .header(header::CONNECTION, "Upgrade")
        .header("sec-websocket-accept", accept)
        .body(Full::new(Bytes::new()))
        .unwrap()
}

/// Pure-Rust SHA-1 RFC 6455 Sec-WebSocket-Accept computation (zero extra crate needed).
fn compute_ws_accept(key: &str) -> String {
    use base64::Engine as _;
    let mut input = key.trim().as_bytes().to_vec();
    input.extend_from_slice(b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
    let hash = sha1_bytes(&input);
    base64::engine::general_purpose::STANDARD.encode(hash)
}

fn sha1_bytes(msg: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];
    let bit_len = (msg.len() as u64) * 8;
    let mut data = msg.to_vec();
    data.push(0x80);
    while (data.len() % 64) != 56 {
        data.push(0);
    }
    data.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in data.chunks_exact(64) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes(chunk[i * 4..i * 4 + 4].try_into().unwrap());
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A827999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDCu32),
                _ => (b ^ c ^ d, 0xCA62C1D6u32),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }
    let mut out = [0u8; 20];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}
