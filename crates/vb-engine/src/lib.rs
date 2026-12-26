//! End-to-end Vitna Browser page execution engine.
//! Orchestrates SSRF-pinned HTTP/TLS fetch (`vb-net`), HTML5 arena DOM (`vb-dom`),
//! CSS cascade (`vb-css`), sandboxed JS execution (`vb-js`), lazy Taffy layout (`vb-layout`),
//! tiny-skia PNG/JPEG/PDF rasterization (`vb-paint`), and Markdown/receipt extraction (`vb-extract`).

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;
use thiserror::Error;
use url::Url;
use vb_css::{compute_styles, query_selector, Stylesheet};
use vb_dom::{Document, StylesheetSpec};
use vb_extract::{detect_challenge, extract_markdown, extract_readable_text, extract_selectors, sha256_hex, ChallengeReport};
use vb_js::{FetchHandler, JsLimits, JsRuntime};
use vb_layout::compute_layout;
use vb_net::{GuardedNetClient, NetError, NetPolicy, NetworkReceipt};
use vb_paint::{render_image, render_pdf, ImageFormat};

#[derive(Debug, Error)]
pub enum EngineError {
    #[error("{0}")]
    Net(#[from] NetError),
    #[error("target_challenge")]
    Challenge { status_code: u16, vendor: String },
    #[error("target_blocked")]
    Blocked { status_code: u16 },
    #[error("target_http_error")]
    HttpError { status_code: u16 },
    #[error("target_content_type")]
    ContentType { status_code: u16 },
    #[error("target_invalid_json")]
    InvalidJson { status_code: u16 },
    #[error("target_incomplete")]
    Incomplete { status_code: u16 },
    #[error("selector_timeout")]
    SelectorTimeout,
    #[error("invalid_selector: {0}")]
    InvalidSelector(String),
    #[error("artifact_too_large")]
    ArtifactTooLarge,
    #[error("invalid_browser_options: {0}")]
    InvalidOptions(String),
}

impl EngineError {
    pub fn code(&self) -> &'static str {
        match self {
            EngineError::Net(n) => n.code(),
            EngineError::Challenge { .. } => "target_challenge",
            EngineError::Blocked { .. } => "target_blocked",
            EngineError::HttpError { .. } => "target_http_error",
            EngineError::ContentType { .. } => "target_content_type",
            EngineError::InvalidJson { .. } => "target_invalid_json",
            EngineError::Incomplete { .. } => "target_incomplete",
            EngineError::SelectorTimeout => "selector_timeout",
            EngineError::InvalidSelector(_) => "invalid_selector",
            EngineError::ArtifactTooLarge => "artifact_too_large",
            EngineError::InvalidOptions(_) => "invalid_browser_options",
        }
    }

    pub fn status_code(&self) -> Option<u16> {
        match self {
            EngineError::Challenge { status_code, .. }
            | EngineError::Blocked { status_code }
            | EngineError::HttpError { status_code }
            | EngineError::ContentType { status_code }
            | EngineError::InvalidJson { status_code }
            | EngineError::Incomplete { status_code } => Some(*status_code),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct CaptureRequest {
    #[serde(rename = "type")]
    pub kind: String, // "screenshot" | "pdf"
    pub format: Option<String>, // "png" | "jpeg"
    #[serde(rename = "fullPage")]
    pub full_page: Option<bool>,
    pub width: Option<u32>,
    pub height: Option<u32>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Viewport {
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ActionSpec {
    #[serde(rename = "type")]
    pub kind: String, // "scroll" | "wait"
    pub x: Option<i32>,
    pub y: Option<i32>,
    pub milliseconds: Option<u64>,
    pub selector: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RenderRequest {
    pub url: String,
    #[serde(default = "default_true")]
    pub render: bool,
    #[serde(rename = "waitFor")]
    pub wait_for: Option<String>,
    #[serde(rename = "timeoutMs")]
    pub timeout_ms: Option<u64>,
    pub viewport: Option<Viewport>,
    pub headers: Option<HashMap<String, String>>,
    pub actions: Option<Vec<ActionSpec>>,
    pub capture: Option<CaptureRequest>,
    pub selectors: Option<HashMap<String, String>>,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArtifactOutput {
    #[serde(rename = "contentType")]
    pub content_type: String,
    pub base64: String,
    pub bytes: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RenderSnapshot {
    pub url: String,
    #[serde(rename = "finalUrl")]
    pub final_url: String,
    #[serde(rename = "statusCode")]
    pub status_code: u16,
    #[serde(rename = "contentType")]
    pub content_type: String,
    pub title: String,
    pub html: String,
    pub text: String,
    pub links: Vec<String>,
    pub rendered: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artifact: Option<ArtifactOutput>,
    pub network: NetworkReceipt,
    pub challenge: ChallengeReport,
    pub route: String,
    pub browser: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ExtendedReceipt {
    pub snapshot: RenderSnapshot,
    pub markdown: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extracted: Option<HashMap<String, Option<String>>>,
    #[serde(rename = "domSha256")]
    pub dom_sha256: String,
    #[serde(rename = "artifactSha256", skip_serializing_if = "Option::is_none")]
    pub artifact_sha256: Option<String>,
    #[serde(rename = "durationMs")]
    pub duration_ms: u64,
}

pub async fn render_url(req: &RenderRequest, policy: NetPolicy) -> Result<ExtendedReceipt, EngineError> {
    render_url_with_options(req, policy, true).await
}

pub async fn render_url_with_options(
    req: &RenderRequest,
    mut policy: NetPolicy,
    include_markdown: bool,
) -> Result<ExtendedReceipt, EngineError> {
    let started = Instant::now();
    if let Some(t) = req.timeout_ms {
        policy.timeout_ms = t.clamp(100, 60_000);
    }
    if let Some(hdrs) = &req.headers {
        for (k, v) in hdrs {
            let kl = k.to_ascii_lowercase();
            if matches!(kl.as_str(), "accept-language" | "dnt") {
                policy.extra_headers.insert(kl, v.clone());
            }
        }
    }

    let vw = req.capture.as_ref().and_then(|c| c.width).or_else(|| req.viewport.as_ref().map(|v| v.width)).unwrap_or(1440).clamp(320, 4096);
    let vh = req.capture.as_ref().and_then(|c| c.height).or_else(|| req.viewport.as_ref().map(|v| v.height)).unwrap_or(960).clamp(240, 4096);

    let net = Arc::new(GuardedNetClient::new(policy)?);
    let resp = net.get(&req.url, None).await?;
    render_from_http_response(req, resp, net, vw, vh, started, include_markdown).await
}

async fn render_from_http_response(
    req: &RenderRequest,
    resp: vb_net::HttpResponse,
    net: Arc<GuardedNetClient>,
    vw: u32,
    vh: u32,
    started: Instant,
    include_markdown: bool,
) -> Result<ExtendedReceipt, EngineError> {
    let status = resp.status;
    let ctype_lower = resp.content_type.to_ascii_lowercase();

    // JSON feed fast path (matches Vitna Unblocker JSON contract)
    if ctype_lower.starts_with("application/json") || ctype_lower.contains("+json") {
        if req.capture.is_some() || req.wait_for.is_some() {
            return Err(EngineError::ContentType { status_code: status });
        }
        let text = String::from_utf8(resp.body)
            .map_err(|_| EngineError::InvalidJson { status_code: status })?;
        let data: serde_json::Value = serde_json::from_str(&text)
            .map_err(|_| EngineError::InvalidJson { status_code: status })?;
        if status == 403 || status == 429 {
            return Err(EngineError::Blocked { status_code: status });
        }
        if !(200..300).contains(&status) {
            return Err(EngineError::HttpError { status_code: status });
        }
        let dom_sha256 = sha256_hex(text.as_bytes());
        let snapshot = RenderSnapshot {
            url: resp.url.to_string(),
            final_url: resp.final_url.to_string(),
            status_code: status,
            content_type: resp.content_type,
            title: resp.final_url.path().to_string(),
            html: String::new(),
            text: text.clone(),
            links: Vec::new(),
            rendered: req.render,
            data: Some(data),
            artifact: None,
            network: net.receipt(),
            challenge: ChallengeReport::default(),
            route: "direct".into(),
            browser: "vitna-browser".into(),
        };
        return Ok(ExtendedReceipt {
            snapshot,
            markdown: text,
            extracted: None,
            dom_sha256,
            artifact_sha256: None,
            duration_ms: started.elapsed().as_millis() as u64,
        });
    }

    if !ctype_lower.starts_with("text/html")
        && !ctype_lower.starts_with("application/xhtml+xml")
        && !ctype_lower.starts_with("text/plain")
    {
        return Err(EngineError::ContentType { status_code: status });
    }

    let raw_html = String::from_utf8_lossy(&resp.body).into_owned();
    let mut final_url = resp.final_url.to_string();
    let headers_for_parse = resp.headers.clone();
    let final_url_for_parse = final_url.clone();
    let collect_scripts_flag = req.render;
    let (mut doc, scripts) = tokio::task::spawn_blocking(move || -> Result<(Document, Vec<vb_dom::ScriptSpec>), EngineError> {
        let doc = Document::parse_html(&raw_html, &final_url_for_parse);
        let initial_title = doc.title();
        let initial_text = extract_readable_text(&doc);
        if let Some(vendor) = detect_challenge(status, &headers_for_parse, &initial_title, &raw_html, &initial_text) {
            return Err(EngineError::Challenge {
                status_code: status,
                vendor: vendor.to_string(),
            });
        }
        if status == 403 || status == 429 {
            return Err(EngineError::Blocked { status_code: status });
        }
        if !(200..300).contains(&status) {
            return Err(EngineError::HttpError { status_code: status });
        }
        let scripts = if collect_scripts_flag {
            doc.collect_scripts()
        } else {
            Vec::new()
        };
        Ok((doc, scripts))
    })
    .await
    .map_err(|_| EngineError::Incomplete { status_code: status })??;

    // Execute JavaScript if render: true and page has scripts or actions
    if req.render {
        let mut fetched_scripts: Vec<String> = Vec::new();
        let base_url = Url::parse(&final_url).ok();
        for s in scripts {
            if let Some(inline) = s.inline {
                if !inline.trim().is_empty() {
                    fetched_scripts.push(inline);
                }
            } else if let Some(src) = s.src {
                let resolved = base_url
                    .as_ref()
                    .and_then(|b| b.join(&src).ok())
                    .map(|u| u.to_string())
                    .unwrap_or(src);
                if let Ok(sr) = net.get(&resolved, Some(3_000)).await {
                    if (200..300).contains(&sr.status) {
                        fetched_scripts.push(String::from_utf8_lossy(&sr.body).into_owned());
                    }
                }
            }
        }

        let js_actions = req.actions.clone().unwrap_or_default();
        if !fetched_scripts.is_empty() || !js_actions.is_empty() {
            let handle = tokio::runtime::Handle::current();
            let net_for_js = net.clone();
            let fetcher: FetchHandler = Arc::new(move |target_url: &str| {
                let client = net_for_js.clone();
                let u = target_url.to_string();
                let result = handle.block_on(async move { client.get(&u, Some(3_000)).await });
                match result {
                    Ok(r) => Ok((r.status, r.content_type, String::from_utf8_lossy(&r.body).into_owned())),
                    Err(e) => Err(e.code().to_string()),
                }
            });

            let limits = JsLimits::default();
            let js_result = tokio::task::spawn_blocking(move || -> Result<(Document, Option<String>), EngineError> {
                let mut rt = JsRuntime::new(doc, vw, vh, Some(fetcher), limits)
                    .map_err(|e| EngineError::InvalidOptions(e))?;
                for code in &fetched_scripts {
                    let _ = rt.eval_script(code);
                }
                let _ = rt.drain_event_loop(2_000);
                for action in &js_actions {
                    match action.kind.as_str() {
                        "scroll" => {
                            let x = action.x.unwrap_or(0);
                            let y = action.y.unwrap_or(0);
                            let _ = rt.eval_script(&format!("window.scrollBy({x}, {y});"));
                            let _ = rt.drain_event_loop(500);
                        }
                        "wait" => {
                            if let Some(ms) = action.milliseconds {
                                let _ = rt.drain_event_loop(ms.min(2_000));
                            }
                        }
                        _ => {}
                    }
                }
                let st = rt.into_state();
                Ok((st.doc, st.pending_navigation))
            })
            .await
            .map_err(|_| EngineError::Incomplete { status_code: status })??;

            doc = js_result.0;
            if let Some(nav_url) = js_result.1 {
                if nav_url != final_url {
                    let next_resp = net.get(&nav_url, None).await?;
                    return Box::pin(render_from_http_response(
                        req,
                        next_resp,
                        net,
                        vw,
                        vh,
                        started,
                        include_markdown,
                    ))
                    .await;
                }
            }
            final_url = doc.url.clone();
        }
    }

    // Pre-fetch external stylesheets asynchronously if capture requested
    let mut raw_sheets: Vec<String> = Vec::new();
    if req.capture.is_some() {
        let base_url = Url::parse(&final_url).ok();
        for spec in doc.collect_stylesheets() {
            match spec {
                StylesheetSpec::Inline(css) => raw_sheets.push(css),
                StylesheetSpec::External(href) => {
                    let resolved = base_url
                        .as_ref()
                        .and_then(|b| b.join(&href).ok())
                        .map(|u| u.to_string())
                        .unwrap_or(href);
                    if let Ok(cr) = net.get(&resolved, Some(2_000)).await {
                        if (200..300).contains(&cr.status) {
                            raw_sheets.push(String::from_utf8_lossy(&cr.body).into_owned());
                        }
                    }
                }
            }
        }
    }

    let wait_for = req.wait_for.clone();
    let capture = req.capture.clone();
    let selectors = req.selectors.clone();
    let render_flag = req.render;
    let resp_url = resp.url.to_string();
    let resp_content_type = resp.content_type;
    let resp_headers = resp.headers;
    let net_receipt = net.receipt();

    tokio::task::spawn_blocking(move || -> Result<ExtendedReceipt, EngineError> {
        // Validate waitFor selector if supplied
        if let Some(sel) = &wait_for {
            let matched = query_selector(&doc, doc.root, sel)
                .map_err(EngineError::InvalidSelector)?;
            if matched.is_none() {
                return Err(EngineError::SelectorTimeout);
            }
        }

        let html = doc.serialize_document();
        let title = doc.title();
        let text = extract_readable_text(&doc);
        let links = doc.extract_links(&final_url);

        // Re-check post-JS challenge or empty loading shell
        if let Some(vendor) = detect_challenge(status, &resp_headers, &title, &html, &text) {
            return Err(EngineError::Challenge {
                status_code: status,
                vendor: vendor.to_string(),
            });
        }
        if wait_for.is_none() && is_loading_placeholder(&text) {
            return Err(EngineError::Incomplete { status_code: status });
        }

        // Lazy CSS + Layout + Paint ONLY when screenshot/PDF requested
        let mut artifact: Option<ArtifactOutput> = None;
        let mut artifact_sha256: Option<String> = None;
        if let Some(cap) = &capture {
            let sheets: Vec<Stylesheet> = raw_sheets.iter().map(|css| Stylesheet::parse(css)).collect();
            let styles = compute_styles(&doc, &sheets);
            let layout = compute_layout(&doc, &styles, vw, vh);
            let (bytes, ctype) = if cap.kind == "pdf" {
                (render_pdf(&doc, &styles, &layout, vw, vh), "application/pdf".to_string())
            } else {
                let fmt = match cap.format.as_deref() {
                    Some("jpeg") => (ImageFormat::Jpeg, "image/jpeg"),
                    _ => (ImageFormat::Png, "image/png"),
                };
                let full = cap.full_page.unwrap_or(false);
                let data = render_image(&doc, &styles, &layout, vw, vh, full, fmt.0)
                    .map_err(|_| EngineError::ArtifactTooLarge)?;
                (data, fmt.1.to_string())
            };
            if bytes.len() > 10 * 1024 * 1024 {
                return Err(EngineError::ArtifactTooLarge);
            }
            artifact_sha256 = Some(sha256_hex(&bytes));
            artifact = Some(ArtifactOutput {
                content_type: ctype,
                base64: base64::engine::general_purpose::STANDARD.encode(&bytes),
                bytes: bytes.len(),
            });
        }

        let extracted = match &selectors {
            Some(map) => Some(extract_selectors(&doc, map).map_err(EngineError::InvalidSelector)?),
            None => None,
        };

        let markdown = if include_markdown {
            extract_markdown(&doc, &final_url)
        } else {
            String::new()
        };
        let dom_sha256 = sha256_hex(html.as_bytes());

        let snapshot = RenderSnapshot {
            url: resp_url,
            final_url,
            status_code: status,
            content_type: resp_content_type,
            title,
            html,
            text,
            links,
            rendered: render_flag,
            data: None,
            artifact,
            network: net_receipt,
            challenge: ChallengeReport::default(),
            route: "direct".into(),
            browser: "vitna-browser".into(),
        };

        Ok(ExtendedReceipt {
            snapshot,
            markdown,
            extracted,
            dom_sha256,
            artifact_sha256,
            duration_ms: started.elapsed().as_millis() as u64,
        })
    })
    .await
    .map_err(|_| EngineError::Incomplete { status_code: status })?
}

fn is_loading_placeholder(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    lower.len() < 60
        && matches!(
            lower.trim_end_matches(['.', '!', '…', ' ']),
            "loading" | "please wait" | "waiting" | "initializing" | "preparing"
        )
}

enum SessionCmd {
    LoadDocument {
        doc: Document,
        status: u16,
        final_url: String,
        scripts: Vec<String>,
        stylesheets: Vec<Stylesheet>,
        fetcher: Option<FetchHandler>,
        reply: tokio::sync::oneshot::Sender<Result<(), String>>,
    },
    SetViewport {
        width: u32,
        height: u32,
        reply: tokio::sync::oneshot::Sender<()>,
    },
    EvalJson {
        expr: String,
        reply: tokio::sync::oneshot::Sender<Result<serde_json::Value, String>>,
    },
    EvalString {
        expr: String,
        reply: tokio::sync::oneshot::Sender<Result<String, String>>,
    },
    CaptureScreenshot {
        format: ImageFormat,
        full_page: bool,
        reply: tokio::sync::oneshot::Sender<Result<Vec<u8>, String>>,
    },
    CapturePdf {
        width: u32,
        height: u32,
        reply: tokio::sync::oneshot::Sender<Vec<u8>>,
    },
    SnapshotMeta {
        reply: tokio::sync::oneshot::Sender<PageMeta>,
    },
}

#[derive(Debug, Clone)]
pub struct PageMeta {
    pub url: String,
    pub title: String,
    pub html: String,
    pub text: String,
    pub markdown: String,
    pub status: u16,
}

/// Thread-safe (`Send`) stateful page session backed by a dedicated single-thread
/// JS runtime actor so CDP WebSocket (`tokio::spawn`) and MCP sessions preserve
/// live JS heap state across commands and drop cleanly when closed.
pub struct PageSession {
    policy: NetPolicy,
    tx: std::sync::mpsc::Sender<SessionCmd>,
    last_url: String,
    last_title: String,
    last_status: u16,
}

impl PageSession {
    pub fn new(policy: NetPolicy) -> Result<Self, String> {
        let (tx, rx) = std::sync::mpsc::channel::<SessionCmd>();
        let (init_tx, init_rx) = std::sync::mpsc::channel::<Result<(), String>>();

        std::thread::Builder::new()
            .name("vb-page-session".into())
            .spawn(move || {
                let mut viewport_width: u32 = 1440;
                let mut viewport_height: u32 = 960;
                let mut last_status: u16 = 200;
                let mut last_url = "about:blank".to_string();
                let mut stylesheets: Vec<Stylesheet> = Vec::new();
                let mut runtime = match JsRuntime::new(
                    Document::empty("about:blank"),
                    viewport_width,
                    viewport_height,
                    None,
                    JsLimits::default(),
                ) {
                    Ok(rt) => {
                        let _ = init_tx.send(Ok(()));
                        rt
                    }
                    Err(e) => {
                        let _ = init_tx.send(Err(e));
                        return;
                    }
                };

                while let Ok(cmd) = rx.recv() {
                    match cmd {
                        SessionCmd::LoadDocument {
                            doc,
                            status,
                            final_url,
                            scripts,
                            stylesheets: sheets,
                            fetcher,
                            reply,
                        } => {
                            match JsRuntime::new(doc, viewport_width, viewport_height, fetcher, JsLimits::default()) {
                                Ok(mut rt) => {
                                    for code in &scripts {
                                        let _ = rt.eval_script(code);
                                    }
                                    let _ = rt.drain_event_loop(2_000);
                                    runtime = rt;
                                    stylesheets = sheets;
                                    last_status = status;
                                    last_url = final_url;
                                    let _ = reply.send(Ok(()));
                                }
                                Err(e) => {
                                    let _ = reply.send(Err(e));
                                }
                            }
                        }
                        SessionCmd::SetViewport { width, height, reply } => {
                            viewport_width = width.clamp(1, 4096);
                            viewport_height = height.clamp(1, 4096);
                            let mut st = runtime.state_mut();
                            st.viewport_width = viewport_width;
                            st.viewport_height = viewport_height;
                            let _ = reply.send(());
                        }
                        SessionCmd::EvalJson { expr, reply } => {
                            let _ = reply.send(runtime.eval_to_json(&expr));
                        }
                        SessionCmd::EvalString { expr, reply } => {
                            let _ = reply.send(runtime.eval_to_string(&expr));
                        }
                        SessionCmd::CaptureScreenshot { format, full_page, reply } => {
                            let st = runtime.state();
                            let styles = compute_styles(&st.doc, &stylesheets);
                            let layout = compute_layout(&st.doc, &styles, viewport_width, viewport_height);
                            let res = render_image(
                                &st.doc,
                                &styles,
                                &layout,
                                viewport_width,
                                viewport_height,
                                full_page,
                                format,
                            );
                            let _ = reply.send(res);
                        }
                        SessionCmd::CapturePdf { width, height, reply } => {
                            let st = runtime.state();
                            let styles = compute_styles(&st.doc, &stylesheets);
                            let layout = compute_layout(&st.doc, &styles, width, height);
                            let _ = reply.send(render_pdf(&st.doc, &styles, &layout, width, height));
                        }
                        SessionCmd::SnapshotMeta { reply } => {
                            let st = runtime.state();
                            let meta = PageMeta {
                                url: last_url.clone(),
                                title: st.doc.title(),
                                html: st.doc.serialize_document(),
                                text: extract_readable_text(&st.doc),
                                markdown: extract_markdown(&st.doc, &last_url),
                                status: last_status,
                            };
                            let _ = reply.send(meta);
                        }
                    }
                }
            })
            .map_err(|e| format!("failed to spawn page session thread: {e}"))?;

        init_rx
            .recv()
            .map_err(|_| "page session thread exited during init".to_string())??;

        Ok(Self {
            policy,
            tx,
            last_url: "about:blank".into(),
            last_title: String::new(),
            last_status: 200,
        })
    }

    pub async fn set_viewport(&mut self, width: u32, height: u32) {
        let (reply, rx) = tokio::sync::oneshot::channel();
        let _ = self.tx.send(SessionCmd::SetViewport { width, height, reply });
        let _ = rx.await;
    }

    pub async fn navigate(&mut self, url: &str) -> Result<(u16, String), EngineError> {
        if url == "about:blank" {
            let doc = Document::empty("about:blank");
            self.load_document(doc, 200, "about:blank".into(), None).await?;
            return Ok((200, self.last_url.clone()));
        }

        if let Some(rest) = url.strip_prefix("data:text/html,") {
            let decoded = urlencoding_decode(rest);
            let doc = Document::parse_html(&decoded, url);
            self.load_document(doc, 200, url.to_string(), None).await?;
            return Ok((200, self.last_url.clone()));
        }

        let net = Arc::new(GuardedNetClient::new(self.policy.clone())?);
        let resp = net.get(url, None).await?;
        let status = resp.status;
        let final_url = resp.final_url.to_string();
        let html = String::from_utf8_lossy(&resp.body).into_owned();
        let doc = Document::parse_html(&html, &final_url);
        self.load_document(doc, status, final_url, Some(net)).await?;
        Ok((status, self.last_url.clone()))
    }

    async fn load_document(
        &mut self,
        doc: Document,
        status: u16,
        final_url: String,
        net: Option<Arc<GuardedNetClient>>,
    ) -> Result<(), EngineError> {
        let scripts = doc.collect_scripts();
        let mut fetched_scripts = Vec::new();
        let mut sheets = Vec::new();
        let base_url = Url::parse(&final_url).ok();

        for spec in doc.collect_stylesheets() {
            match spec {
                StylesheetSpec::Inline(css) => sheets.push(Stylesheet::parse(&css)),
                StylesheetSpec::External(href) => {
                    if let Some(client) = &net {
                        let resolved = base_url
                            .as_ref()
                            .and_then(|b| b.join(&href).ok())
                            .map(|u| u.to_string())
                            .unwrap_or(href);
                        if let Ok(cr) = client.get(&resolved, Some(2_000)).await {
                            if (200..300).contains(&cr.status) {
                                sheets.push(Stylesheet::parse(&String::from_utf8_lossy(&cr.body)));
                            }
                        }
                    }
                }
            }
        }

        for s in scripts {
            if let Some(inline) = s.inline {
                if !inline.trim().is_empty() {
                    fetched_scripts.push(inline);
                }
            } else if let (Some(src), Some(client)) = (s.src, &net) {
                let resolved = base_url
                    .as_ref()
                    .and_then(|b| b.join(&src).ok())
                    .map(|u| u.to_string())
                    .unwrap_or(src);
                if let Ok(sr) = client.get(&resolved, Some(3_000)).await {
                    if (200..300).contains(&sr.status) {
                        fetched_scripts.push(String::from_utf8_lossy(&sr.body).into_owned());
                    }
                }
            }
        }

        let handle = tokio::runtime::Handle::current();
        let fetcher: Option<FetchHandler> = net.map(|client| {
            Arc::new(move |target_url: &str| {
                let c = client.clone();
                let u = target_url.to_string();
                let result = handle.block_on(async move { c.get(&u, Some(3_000)).await });
                match result {
                    Ok(r) => Ok((r.status, r.content_type, String::from_utf8_lossy(&r.body).into_owned())),
                    Err(e) => Err(e.code().to_string()),
                }
            }) as FetchHandler
        });

        let (reply, rx) = tokio::sync::oneshot::channel();
        self.tx
            .send(SessionCmd::LoadDocument {
                doc,
                status,
                final_url: final_url.clone(),
                scripts: fetched_scripts,
                stylesheets: sheets,
                fetcher,
                reply,
            })
            .map_err(|_| EngineError::InvalidOptions("page session closed".into()))?;
        rx.await
            .map_err(|_| EngineError::InvalidOptions("page session closed".into()))?
            .map_err(EngineError::InvalidOptions)?;

        self.last_status = status;
        self.last_url = final_url;
        if let Ok(meta) = self.meta().await {
            self.last_title = meta.title;
        }
        Ok(())
    }

    pub async fn evaluate_json(&mut self, expr: &str) -> Result<serde_json::Value, String> {
        let (reply, rx) = tokio::sync::oneshot::channel();
        self.tx
            .send(SessionCmd::EvalJson { expr: expr.to_string(), reply })
            .map_err(|_| "page session closed".to_string())?;
        rx.await.map_err(|_| "page session closed".to_string())?
    }

    pub async fn evaluate_string(&mut self, expr: &str) -> Result<String, String> {
        let (reply, rx) = tokio::sync::oneshot::channel();
        self.tx
            .send(SessionCmd::EvalString { expr: expr.to_string(), reply })
            .map_err(|_| "page session closed".to_string())?;
        rx.await.map_err(|_| "page session closed".to_string())?
    }

    pub async fn capture_screenshot(&self, format: ImageFormat, full_page: bool) -> Result<Vec<u8>, String> {
        let (reply, rx) = tokio::sync::oneshot::channel();
        self.tx
            .send(SessionCmd::CaptureScreenshot { format, full_page, reply })
            .map_err(|_| "page session closed".to_string())?;
        rx.await.map_err(|_| "page session closed".to_string())?
    }

    pub async fn capture_pdf(&self, width: u32, height: u32) -> Result<Vec<u8>, String> {
        let (reply, rx) = tokio::sync::oneshot::channel();
        self.tx
            .send(SessionCmd::CapturePdf { width, height, reply })
            .map_err(|_| "page session closed".to_string())?;
        rx.await.map_err(|_| "page session closed".to_string())
    }

    pub async fn meta(&self) -> Result<PageMeta, String> {
        let (reply, rx) = tokio::sync::oneshot::channel();
        self.tx
            .send(SessionCmd::SnapshotMeta { reply })
            .map_err(|_| "page session closed".to_string())?;
        rx.await.map_err(|_| "page session closed".to_string())
    }

    pub fn title(&self) -> &str {
        &self.last_title
    }

    pub fn url(&self) -> &str {
        &self.last_url
    }

    pub fn status(&self) -> u16 {
        self.last_status
    }
}

fn urlencoding_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex_str) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex_str, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}
