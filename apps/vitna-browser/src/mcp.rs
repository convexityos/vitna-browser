//! Model Context Protocol (MCP 2024-11-05) server for AI coding agents
//! (Vitna Code, Claude Code, Codex, Cursor) over stdio or Streamable HTTP.

use base64::Engine as _;
use serde_json::{json, Value};
use std::collections::HashMap;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use vb_engine::{render_url, PageSession, RenderRequest};
use vb_extract::sha256_hex;
use vb_net::NetPolicy;
use vb_paint::ImageFormat;

pub struct McpServer {
    policy: NetPolicy,
    session: PageSession,
}

impl McpServer {
    pub fn new(policy: NetPolicy) -> Result<Self, String> {
        let session = PageSession::new(policy.clone())?;
        Ok(Self { policy, session })
    }

    pub async fn handle_rpc(&mut self, msg: Value) -> Option<Value> {
        let id = msg.get("id").cloned();
        let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
        let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

        // Notifications carry no id and expect no response.
        let id = id?;

        let response = match method {
            "initialize" => json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": "2024-11-05",
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": "vitna-browser", "version": "0.1.0" }
                }
            }),
            "ping" => json!({ "jsonrpc": "2.0", "id": id, "result": {} }),
            "tools/list" => json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "tools": [
                        {
                            "name": "browser_navigate",
                            "description": "Navigate to a URL, execute JavaScript, and return page metadata and SHA-256 DOM digest.",
                            "inputSchema": {
                                "type": "object",
                                "properties": { "url": { "type": "string" } },
                                "required": ["url"]
                            }
                        },
                        {
                            "name": "browser_markdown",
                            "description": "Read a URL (or the current page) as clean LLM-ready Markdown with SHA-256 digest.",
                            "inputSchema": {
                                "type": "object",
                                "properties": { "url": { "type": "string" } }
                            }
                        },
                        {
                            "name": "browser_extract",
                            "description": "Extract structured text fields from a URL using CSS selectors.",
                            "inputSchema": {
                                "type": "object",
                                "properties": {
                                    "url": { "type": "string" },
                                    "selectors": { "type": "object", "additionalProperties": { "type": "string" } }
                                },
                                "required": ["url", "selectors"]
                            }
                        },
                        {
                            "name": "browser_screenshot",
                            "description": "Capture a PNG screenshot of the current page or a URL.",
                            "inputSchema": {
                                "type": "object",
                                "properties": {
                                    "url": { "type": "string" },
                                    "width": { "type": "integer" },
                                    "height": { "type": "integer" },
                                    "fullPage": { "type": "boolean" }
                                }
                            }
                        },
                        {
                            "name": "browser_evaluate",
                            "description": "Evaluate a JavaScript expression in the current page session.",
                            "inputSchema": {
                                "type": "object",
                                "properties": { "expression": { "type": "string" } },
                                "required": ["expression"]
                            }
                        }
                    ]
                }
            }),
            "tools/call" => {
                let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
                let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
                match self.call_tool(name, args).await {
                    Ok(content) => json!({ "jsonrpc": "2.0", "id": id, "result": { "content": content } }),
                    Err(err) => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "isError": true,
                            "content": [{ "type": "text", "text": err }]
                        }
                    }),
                }
            }
            _ => json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32601, "message": format!("Method '{method}' not found") }
            }),
        };

        Some(response)
    }

    async fn call_tool(&mut self, name: &str, args: Value) -> Result<Vec<Value>, String> {
        match name {
            "browser_navigate" => {
                let url = args.get("url").and_then(|v| v.as_str()).ok_or("missing url")?;
                let (status, final_url) = self.session.navigate(url).await.map_err(|e| e.to_string())?;
                let meta = self.session.meta().await?;
                let payload = json!({
                    "url": final_url,
                    "statusCode": status,
                    "title": meta.title,
                    "domSha256": sha256_hex(meta.html.as_bytes()),
                    "textLength": meta.text.len()
                });
                Ok(vec![json!({ "type": "text", "text": payload.to_string() })])
            }
            "browser_markdown" => {
                if let Some(url) = args.get("url").and_then(|v| v.as_str()) {
                    let req = RenderRequest {
                        url: url.to_string(),
                        render: true,
                        wait_for: None,
                        timeout_ms: Some(15_000),
                        viewport: None,
                        headers: None,
                        actions: None,
                        capture: None,
                        selectors: None,
                    };
                    let res = render_url(&req, self.policy.clone()).await.map_err(|e| e.to_string())?;
                    Ok(vec![json!({ "type": "text", "text": res.markdown })])
                } else {
                    let meta = self.session.meta().await?;
                    Ok(vec![json!({ "type": "text", "text": meta.markdown })])
                }
            }
            "browser_extract" => {
                let url = args.get("url").and_then(|v| v.as_str()).ok_or("missing url")?;
                let sel_obj = args.get("selectors").and_then(|v| v.as_object()).ok_or("missing selectors")?;
                let mut selectors = HashMap::new();
                for (k, v) in sel_obj {
                    if let Some(s) = v.as_str() {
                        selectors.insert(k.clone(), s.to_string());
                    }
                }
                let req = RenderRequest {
                    url: url.to_string(),
                    render: true,
                    wait_for: None,
                    timeout_ms: Some(15_000),
                    viewport: None,
                    headers: None,
                    actions: None,
                    capture: None,
                    selectors: Some(selectors),
                };
                let res = render_url(&req, self.policy.clone()).await.map_err(|e| e.to_string())?;
                Ok(vec![json!({ "type": "text", "text": serde_json::to_string(&res.extracted).unwrap_or_default() })])
            }
            "browser_screenshot" => {
                if let Some(w) = args.get("width").and_then(|v| v.as_u64()) {
                    let h = args.get("height").and_then(|v| v.as_u64()).unwrap_or(960);
                    self.session.set_viewport(w as u32, h as u32).await;
                }
                if let Some(url) = args.get("url").and_then(|v| v.as_str()) {
                    self.session.navigate(url).await.map_err(|e| e.to_string())?;
                }
                let full_page = args.get("fullPage").and_then(|v| v.as_bool()).unwrap_or(false);
                let png = self.session.capture_screenshot(ImageFormat::Png, full_page).await?;
                let b64 = base64::engine::general_purpose::STANDARD.encode(&png);
                Ok(vec![
                    json!({ "type": "image", "data": b64, "mimeType": "image/png" }),
                    json!({ "type": "text", "text": json!({ "bytes": png.len(), "artifactSha256": sha256_hex(&png) }).to_string() }),
                ])
            }
            "browser_evaluate" => {
                let expr = args.get("expression").and_then(|v| v.as_str()).ok_or("missing expression")?;
                let val = self.session.evaluate_json(expr).await?;
                Ok(vec![json!({ "type": "text", "text": val.to_string() })])
            }
            _ => Err(format!("unknown tool '{name}'")),
        }
    }
}

pub async fn run_mcp_stdio(policy: NetPolicy) -> Result<(), String> {
    let mut server = McpServer::new(policy)?;
    let stdin = BufReader::new(tokio::io::stdin());
    let mut lines = stdin.lines();
    let mut stdout = tokio::io::stdout();

    while let Some(line) = lines.next_line().await.map_err(|e| e.to_string())? {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(msg) = serde_json::from_str::<Value>(trimmed) {
            if let Some(resp) = server.handle_rpc(msg).await {
                let text = serde_json::to_string(&resp).unwrap_or_default();
                stdout.write_all(text.as_bytes()).await.map_err(|e| e.to_string())?;
                stdout.write_all(b"\n").await.map_err(|e| e.to_string())?;
                stdout.flush().await.map_err(|e| e.to_string())?;
            }
        }
    }
    Ok(())
}
