//! Chrome DevTools Protocol (CDP) session dispatcher supporting both:
//! - WebSocket transport (`vitna-browser serve --cdp`, Playwright `connectOverCDP`, `vitna-code` `cdp.rs`)
//! - NUL-delimited pipe transport (`--remote-debugging-pipe` over fds 3 & 4 for `vitna-web` `/v1/browser`)

use base64::Engine as _;
use serde_json::{json, Value};
use std::collections::HashMap;
use vb_engine::PageSession;
use vb_net::NetPolicy;
use vb_paint::ImageFormat;

pub struct CdpDispatcher {
    policy: NetPolicy,
    targets: HashMap<String, PageSession>,
    sessions: HashMap<String, String>, // sessionId -> targetId
    active_target: String,
    next_id: u64,
    next_context_id: u64,
    next_object_id: u64,
    isolated_worlds: Vec<String>,
    browser_auto_attach: bool,
    page_events_enabled: bool,
    network_events_enabled: bool,
    runtime_events_enabled: bool,
}

impl CdpDispatcher {
    pub fn new(policy: NetPolicy) -> Result<Self, String> {
        let mut targets = HashMap::new();
        let default_target = "vitna-page-1".to_string();
        targets.insert(default_target.clone(), PageSession::new(policy.clone())?);
        Ok(Self {
            policy,
            targets,
            sessions: HashMap::new(),
            active_target: default_target,
            next_id: 2,
            next_context_id: 1,
            next_object_id: 1,
            isolated_worlds: Vec::new(),
            browser_auto_attach: false,
            page_events_enabled: false,
            network_events_enabled: false,
            runtime_events_enabled: false,
        })
    }

    fn resolve_target(&self, session_id: Option<&str>) -> String {
        if let Some(sid) = session_id {
            if let Some(tid) = self.sessions.get(sid) {
                return tid.clone();
            }
        }
        self.active_target.clone()
    }

    /// Handles one parsed CDP JSON-RPC command and returns a list of outgoing
    /// CDP JSON frames (events + final command response) in protocol order.
    pub async fn handle_command(&mut self, msg: Value) -> Vec<Value> {
        let id = msg.get("id").and_then(|v| v.as_u64());
        let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
        let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));
        let session_id = msg.get("sessionId").and_then(|v| v.as_str()).map(|s| s.to_string());
        if std::env::var_os("VITNA_CDP_TRACE").is_some() {
            eprintln!("vitna-browser cdp <- id={id:?} sid={session_id:?} method={method}");
        }

        let mut out: Vec<Value> = Vec::new();
        let mut post_events: Vec<Value> = Vec::new();
        let target_id = self.resolve_target(session_id.as_deref());

        let result: Result<Value, (i64, String)> = match method {
            "Browser.getVersion" => Ok(json!({
                "protocolVersion": "1.3",
                "product": "VitnaBrowser/0.1",
                "revision": "vitna-0.1.0",
                "userAgent": "VitnaBrowser/0.1 (+https://vitna.ai)",
                "jsVersion": "boa-es2024"
            })),
            "Browser.close" => Ok(json!({})),
            "Browser.setDownloadBehavior" | "Page.setDownloadBehavior" | "Browser.grantPermissions"
            | "Browser.resetPermissions" | "Browser.setPermission" => Ok(json!({})),
            "Target.getTargets" => {
                let infos: Vec<Value> = self
                    .targets
                    .iter()
                    .map(|(tid, page)| {
                        json!({
                            "targetId": tid,
                            "type": "page",
                            "title": page.title(),
                            "url": page.url(),
                            "attached": self.sessions.values().any(|v| v == tid),
                            "canAccessOpener": false,
                            "browserContextId": "default"
                        })
                    })
                    .collect();
                Ok(json!({ "targetInfos": infos }))
            }
            "Target.getTargetInfo" => {
                let tid = params
                    .get("targetId")
                    .and_then(|v| v.as_str())
                    .unwrap_or(&target_id)
                    .to_string();
                if let Some(page) = self.targets.get(&tid) {
                    Ok(json!({
                        "targetInfo": {
                            "targetId": tid,
                            "type": "page",
                            "title": page.title(),
                            "url": page.url(),
                            "attached": true,
                            "canAccessOpener": false,
                            "browserContextId": "default"
                        }
                    }))
                } else {
                    Err((-32000, "Target not found".into()))
                }
            }
            "Target.getBrowserContexts" => Ok(json!({ "browserContextIds": [] })),
            "Target.createBrowserContext" => {
                let cid = format!("ctx-{}", self.next_id);
                self.next_id += 1;
                Ok(json!({ "browserContextId": cid }))
            }
            "Target.disposeBrowserContext" => Ok(json!({})),
            "Target.setDiscoverTargets" => Ok(json!({})),
            "Target.setAutoAttach" => {
                let flatten = params.get("flatten").and_then(|v| v.as_bool()).unwrap_or(true);
                let auto_attach = params.get("autoAttach").and_then(|v| v.as_bool()).unwrap_or(true);
                if session_id.is_none() {
                    self.browser_auto_attach = auto_attach;
                }
                if flatten && auto_attach && session_id.is_none() {
                    let existing_targets: Vec<String> = self.targets.keys().cloned().collect();
                    for tid in existing_targets {
                        if self.sessions.values().any(|v| v == &tid) {
                            continue;
                        }
                        let sid = format!("session-{}", self.next_id);
                        self.next_id += 1;
                        self.sessions.insert(sid.clone(), tid.clone());
                        if let Some(page) = self.targets.get(&tid) {
                            out.push(json!({
                                "method": "Target.attachedToTarget",
                                "params": {
                                    "sessionId": sid,
                                    "targetInfo": {
                                        "targetId": tid,
                                        "type": "page",
                                        "title": page.title(),
                                        "url": page.url(),
                                        "attached": true,
                                        "canAccessOpener": false,
                                        "browserContextId": "default"
                                    },
                                    "waitingForDebugger": false
                                }
                            }));
                        }
                    }
                }
                Ok(json!({}))
            }
            "Target.createTarget" => {
                let url = params.get("url").and_then(|v| v.as_str()).unwrap_or("about:blank");
                let tid = format!("vitna-page-{}", self.next_id);
                self.next_id += 1;
                match PageSession::new(self.policy.clone()) {
                    Ok(mut page) => {
                        if url != "about:blank" && !url.is_empty() {
                            let _ = page.navigate(url).await;
                        }
                        let title = page.title().to_string();
                        let current_url = page.url().to_string();
                        self.targets.insert(tid.clone(), page);
                        self.active_target = tid.clone();
                        if self.browser_auto_attach {
                            let sid = format!("session-{}", self.next_id);
                            self.next_id += 1;
                            self.sessions.insert(sid.clone(), tid.clone());
                            out.push(json!({
                                "method": "Target.attachedToTarget",
                                "params": {
                                    "sessionId": sid,
                                    "targetInfo": {
                                        "targetId": tid,
                                        "type": "page",
                                        "title": title,
                                        "url": current_url,
                                        "attached": true,
                                        "canAccessOpener": false,
                                        "browserContextId": params.get("browserContextId").and_then(|v| v.as_str()).unwrap_or("default")
                                    },
                                    "waitingForDebugger": false
                                }
                            }));
                        }
                        Ok(json!({ "targetId": tid }))
                    }
                    Err(e) => Err((-32000, e)),
                }
            }
            "Target.attachToTarget" => {
                let tid = params
                    .get("targetId")
                    .and_then(|v| v.as_str())
                    .unwrap_or(&self.active_target)
                    .to_string();
                if !self.targets.contains_key(&tid) {
                    Err((-32000, "Target not found".into()))
                } else {
                    let sid = format!("session-{}", self.next_id);
                    self.next_id += 1;
                    self.sessions.insert(sid.clone(), tid.clone());
                    Ok(json!({ "sessionId": sid }))
                }
            }
            "Target.detachFromTarget" => {
                if let Some(sid) = params.get("sessionId").and_then(|v| v.as_str()) {
                    self.sessions.remove(sid);
                }
                Ok(json!({}))
            }
            "Target.closeTarget" => {
                if let Some(tid) = params.get("targetId").and_then(|v| v.as_str()) {
                    if self.targets.len() > 1 {
                        self.targets.remove(tid);
                    }
                }
                Ok(json!({ "success": true }))
            }
            "Target.activateTarget" => {
                if let Some(tid) = params.get("targetId").and_then(|v| v.as_str()) {
                    if self.targets.contains_key(tid) {
                        self.active_target = tid.to_string();
                    }
                }
                Ok(json!({}))
            }
            "Page.enable" => {
                self.page_events_enabled = true;
                Ok(json!({}))
            }
            "Network.enable" => {
                self.network_events_enabled = true;
                Ok(json!({}))
            }
            "Runtime.enable" => {
                self.runtime_events_enabled = true;
                let ctx_id = self.next_context_id;
                self.next_context_id += 1;
                let url = self
                    .targets
                    .get(&target_id)
                    .map(|p| p.url().to_string())
                    .unwrap_or_else(|| "about:blank".to_string());
                out.push(wrap_event(
                    "Runtime.executionContextCreated",
                    json!({
                        "context": {
                            "id": ctx_id,
                            "origin": url,
                            "name": "",
                            "uniqueId": format!("ctx-{ctx_id}"),
                            "auxData": {
                                "isDefault": true,
                                "type": "default",
                                "frameId": target_id
                            }
                        }
                    }),
                    session_id.as_deref(),
                ));
                Ok(json!({}))
            }
            "Page.createIsolatedWorld" => {
                let frame_id = params
                    .get("frameId")
                    .and_then(|v| v.as_str())
                    .unwrap_or(&target_id)
                    .to_string();
                let world_name = params
                    .get("worldName")
                    .and_then(|v| v.as_str())
                    .unwrap_or("isolated")
                    .to_string();
                if !world_name.is_empty() && !self.isolated_worlds.iter().any(|w| w == &world_name) {
                    self.isolated_worlds.push(world_name.clone());
                }
                let ctx_id = self.next_context_id;
                self.next_context_id += 1;
                let url = self
                    .targets
                    .get(&target_id)
                    .map(|p| p.url().to_string())
                    .unwrap_or_else(|| "about:blank".to_string());
                out.push(wrap_event(
                    "Runtime.executionContextCreated",
                    json!({
                        "context": {
                            "id": ctx_id,
                            "origin": url,
                            "name": world_name,
                            "uniqueId": format!("ctx-{ctx_id}"),
                            "auxData": {
                                "isDefault": false,
                                "type": "isolated",
                                "frameId": frame_id
                            }
                        }
                    }),
                    session_id.as_deref(),
                ));
                Ok(json!({ "executionContextId": ctx_id }))
            }
            "Page.addScriptToEvaluateOnNewDocument" => {
                if let Some(world_name) = params.get("worldName").and_then(|v| v.as_str()) {
                    if !world_name.is_empty() && !self.isolated_worlds.iter().any(|w| w == world_name) {
                        self.isolated_worlds.push(world_name.to_string());
                    }
                }
                let sid = format!("script-{}", self.next_id);
                self.next_id += 1;
                Ok(json!({ "identifier": sid }))
            }
            "Page.getLayoutMetrics" => {
                let (w, h) = (1440.0, 960.0);
                Ok(json!({
                    "layoutViewport": { "pageX": 0, "pageY": 0, "clientWidth": w, "clientHeight": h },
                    "visualViewport": { "offsetX": 0, "offsetY": 0, "pageX": 0, "pageY": 0, "clientWidth": w, "clientHeight": h, "scale": 1, "zoom": 1 },
                    "contentSize": { "x": 0, "y": 0, "width": w, "height": h },
                    "cssLayoutViewport": { "pageX": 0, "pageY": 0, "clientWidth": w, "clientHeight": h },
                    "cssVisualViewport": { "offsetX": 0, "offsetY": 0, "pageX": 0, "pageY": 0, "clientWidth": w, "clientHeight": h, "scale": 1, "zoom": 1 },
                    "cssContentSize": { "x": 0, "y": 0, "width": w, "height": h }
                }))
            }
            "Browser.getWindowForTarget" => Ok(json!({
                "windowId": 1,
                "bounds": { "left": 0, "top": 0, "width": 1440, "height": 960, "windowState": "normal" }
            })),
            "DOM.enable" | "Security.enable" | "Log.enable" | "CSS.enable"
            | "Page.setLifecycleEventsEnabled" | "Page.setBypassCSP"
            | "Page.setInterceptFileChooserDialog" | "Page.bringToFront" | "Page.setAdBlockingEnabled"
            | "Page.setFontSizes" | "Page.setFontFamilies" | "Page.removeScriptToEvaluateOnNewDocument"
            | "Network.setExtraHTTPHeaders" | "Network.setUserAgentOverride" | "Network.setCacheDisabled"
            | "Network.setBypassServiceWorker" | "Emulation.setUserAgentOverride"
            | "Emulation.setLocaleOverride" | "Emulation.setTimezoneOverride"
            | "Emulation.setFocusEmulationEnabled" | "Emulation.setEmulatedMedia"
            | "Emulation.setScriptExecutionDisabled" | "Emulation.setTouchEmulationEnabled"
            | "Emulation.setDefaultBackgroundColorOverride" | "Emulation.setScrollbarsHidden"
            | "Emulation.setIdleOverride" | "Emulation.clearIdleOverride" | "Security.setIgnoreCertificateErrors"
            | "Fetch.enable" | "Fetch.disable" | "Audits.enable" | "Inspector.enable"
            | "Overlay.enable" | "Overlay.setInspectMode" | "Debugger.enable"
            | "Runtime.addBinding" | "Runtime.removeBinding" | "Target.exposeDevToolsProtocol"
            | "Runtime.runIfWaitingForDebugger" | "Runtime.releaseObject" | "Runtime.discardConsoleEntries"
            | "DOM.describeNode" | "Page.setWebLifecycleState" | "Page.setRPHRegistrationMode"
            | "Page.resetNavigationHistory" => Ok(json!({})),
            "Page.getNavigationHistory" => {
                let (url, title) = self
                    .targets
                    .get(&target_id)
                    .map(|p| (p.url().to_string(), p.title().to_string()))
                    .unwrap_or_else(|| ("about:blank".into(), String::new()));
                Ok(json!({
                    "currentIndex": 0,
                    "entries": [{
                        "id": 1,
                        "url": url,
                        "userTypedURL": url,
                        "title": title,
                        "transitionType": "typed"
                    }]
                }))
            }
            "Page.getFrameTree" => {
                let page = self.targets.get(&target_id);
                let url = page.map(|p| p.url()).unwrap_or("about:blank");
                Ok(json!({
                    "frameTree": {
                        "frame": {
                            "id": target_id,
                            "loaderId": "loader-1",
                            "url": url,
                            "securityOrigin": url,
                            "mimeType": "text/html"
                        },
                        "childFrames": []
                    }
                }))
            }
            "Page.navigate" => {
                let url = params.get("url").and_then(|v| v.as_str()).unwrap_or("about:blank");
                if let Some(page) = self.targets.get_mut(&target_id) {
                    match page.navigate(url).await {
                        Ok((status, final_url)) => {
                            let req_id = format!("req-{}", self.next_id);
                            self.next_id += 1;
                            let loader_id = format!("loader-{}", self.next_id);
                            self.next_id += 1;
                            let origin = url::Url::parse(&final_url)
                                .map(|u| u.origin().ascii_serialization())
                                .unwrap_or_else(|_| final_url.clone());

                            if self.page_events_enabled {
                                post_events.push(wrap_event(
                                    "Page.frameStartedLoading",
                                    json!({ "frameId": target_id }),
                                    session_id.as_deref(),
                                ));
                                post_events.push(wrap_event(
                                    "Page.lifecycleEvent",
                                    json!({ "frameId": target_id, "loaderId": loader_id, "name": "init", "timestamp": 0.0 }),
                                    session_id.as_deref(),
                                ));
                            }
                            post_events.push(wrap_event(
                                "Network.requestWillBeSent",
                                json!({
                                    "requestId": req_id,
                                    "loaderId": loader_id,
                                    "documentURL": final_url,
                                    "request": {
                                        "url": final_url,
                                        "method": "GET",
                                        "headers": {},
                                        "initialPriority": "VeryHigh",
                                        "referrerPolicy": "strict-origin-when-cross-origin"
                                    },
                                    "timestamp": 0.0,
                                    "wallTime": 0.0,
                                    "initiator": { "type": "other" },
                                    "type": "Document",
                                    "frameId": target_id
                                }),
                                session_id.as_deref(),
                            ));
                            post_events.push(wrap_event(
                                "Network.responseReceived",
                                json!({
                                    "requestId": req_id,
                                    "loaderId": loader_id,
                                    "timestamp": 0.0,
                                    "type": "Document",
                                    "frameId": target_id,
                                    "response": {
                                        "url": final_url,
                                        "status": status,
                                        "statusText": if (200..300).contains(&status) { "OK" } else { "Error" },
                                        "mimeType": "text/html",
                                        "headers": { "content-type": "text/html; charset=utf-8" }
                                    }
                                }),
                                session_id.as_deref(),
                            ));
                            post_events.push(wrap_event(
                                "Network.loadingFinished",
                                json!({
                                    "requestId": req_id,
                                    "timestamp": 0.0,
                                    "encodedDataLength": 512
                                }),
                                session_id.as_deref(),
                            ));
                            if self.page_events_enabled {
                                post_events.push(wrap_event(
                                    "Page.frameNavigated",
                                    json!({
                                        "frame": {
                                            "id": target_id,
                                            "loaderId": loader_id,
                                            "url": final_url,
                                            "domainAndRegistry": "",
                                            "securityOrigin": origin,
                                            "mimeType": "text/html",
                                            "secureContextType": "Secure",
                                            "crossOriginIsolatedContextType": "NotIsolated",
                                            "gatedAPIFeatures": []
                                        }
                                    }),
                                    session_id.as_deref(),
                                ));
                                if self.runtime_events_enabled {
                                    let ctx_id = self.next_context_id;
                                    self.next_context_id += 1;
                                    post_events.push(wrap_event(
                                        "Runtime.executionContextsCleared",
                                        json!({}),
                                        session_id.as_deref(),
                                    ));
                                    post_events.push(wrap_event(
                                        "Runtime.executionContextCreated",
                                        json!({
                                            "context": {
                                                "id": ctx_id,
                                                "origin": origin,
                                                "name": "",
                                                "uniqueId": format!("ctx-{ctx_id}"),
                                                "auxData": {
                                                    "isDefault": true,
                                                    "type": "default",
                                                    "frameId": target_id
                                                }
                                            }
                                        }),
                                        session_id.as_deref(),
                                    ));
                                    for world_name in self.isolated_worlds.clone() {
                                        let iso_id = self.next_context_id;
                                        self.next_context_id += 1;
                                        post_events.push(wrap_event(
                                            "Runtime.executionContextCreated",
                                            json!({
                                                "context": {
                                                    "id": iso_id,
                                                    "origin": origin,
                                                    "name": world_name,
                                                    "uniqueId": format!("ctx-{iso_id}"),
                                                    "auxData": {
                                                        "isDefault": false,
                                                        "type": "isolated",
                                                        "frameId": target_id
                                                    }
                                                }
                                            }),
                                            session_id.as_deref(),
                                        ));
                                    }
                                }
                                post_events.push(wrap_event(
                                    "Page.lifecycleEvent",
                                    json!({ "frameId": target_id, "loaderId": loader_id, "name": "commit", "timestamp": 0.0 }),
                                    session_id.as_deref(),
                                ));
                                post_events.push(wrap_event(
                                    "Page.domContentEventFired",
                                    json!({ "timestamp": 0.0 }),
                                    session_id.as_deref(),
                                ));
                                post_events.push(wrap_event(
                                    "Page.lifecycleEvent",
                                    json!({ "frameId": target_id, "loaderId": loader_id, "name": "DOMContentLoaded", "timestamp": 0.0 }),
                                    session_id.as_deref(),
                                ));
                                post_events.push(wrap_event(
                                    "Page.loadEventFired",
                                    json!({ "timestamp": 0.0 }),
                                    session_id.as_deref(),
                                ));
                                post_events.push(wrap_event(
                                    "Page.lifecycleEvent",
                                    json!({ "frameId": target_id, "loaderId": loader_id, "name": "load", "timestamp": 0.0 }),
                                    session_id.as_deref(),
                                ));
                                post_events.push(wrap_event(
                                    "Page.lifecycleEvent",
                                    json!({ "frameId": target_id, "loaderId": loader_id, "name": "networkIdle", "timestamp": 0.0 }),
                                    session_id.as_deref(),
                                ));
                                post_events.push(wrap_event(
                                    "Page.frameStoppedLoading",
                                    json!({ "frameId": target_id }),
                                    session_id.as_deref(),
                                ));
                            }
                            Ok(json!({ "frameId": target_id, "loaderId": loader_id }))
                        }
                        Err(e) => Ok(json!({ "frameId": target_id, "errorText": e.code() })),
                    }
                } else {
                    Err((-32000, "Target not found".into()))
                }
            }
            "Runtime.callFunctionOn" => {
                let func_decl = params
                    .get("functionDeclaration")
                    .and_then(|v| v.as_str())
                    .unwrap_or("function() { return null; }");
                let return_by_value = params
                    .get("returnByValue")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let await_promise = params
                    .get("awaitPromise")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let this_expr = match params.get("objectId").and_then(|v| v.as_str()) {
                    Some(oid) => format!(
                        "(globalThis.__vb_handles && globalThis.__vb_handles[{}])",
                        serde_json::to_string(oid).unwrap_or_else(|_| "\"\"".into())
                    ),
                    None => "globalThis".to_string(),
                };
                let arg_list: Vec<String> = params
                    .get("arguments")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .map(|a| {
                                if let Some(oid) = a.get("objectId").and_then(|v| v.as_str()) {
                                    format!(
                                        "(globalThis.__vb_handles && globalThis.__vb_handles[{}])",
                                        serde_json::to_string(oid).unwrap_or_else(|_| "\"\"".into())
                                    )
                                } else if let Some(val) = a.get("value") {
                                    serde_json::to_string(val).unwrap_or_else(|_| "undefined".into())
                                } else if let Some(unser) = a.get("unserializableValue").and_then(|v| v.as_str()) {
                                    unser.to_string()
                                } else {
                                    "undefined".to_string()
                                }
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let obj_id = format!("vb-obj-{}", self.next_object_id);
                self.next_object_id += 1;
                let call_expr = format!(
                    "({func_decl}).call({this_expr}{comma}{args})",
                    comma = if arg_list.is_empty() { "" } else { "," },
                    args = arg_list.join(","),
                );
                if let Some(page) = self.targets.get_mut(&target_id) {
                    eval_cdp_expr(page, &call_expr, false, return_by_value, await_promise, &obj_id).await
                } else {
                    Err((-32000, "Target not found".into()))
                }
            }
            "Runtime.evaluate" => {
                let expr = params.get("expression").and_then(|v| v.as_str()).unwrap_or("");
                let return_by_value = params
                    .get("returnByValue")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let await_promise = params
                    .get("awaitPromise")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let obj_id = format!("vb-obj-{}", self.next_object_id);
                self.next_object_id += 1;
                if let Some(page) = self.targets.get_mut(&target_id) {
                    eval_cdp_expr(page, expr, true, return_by_value, await_promise, &obj_id).await
                } else {
                    Err((-32000, "Target not found".into()))
                }
            }
            "Page.captureScreenshot" => {
                let fmt = match params.get("format").and_then(|v| v.as_str()) {
                    Some("jpeg") => ImageFormat::Jpeg,
                    _ => ImageFormat::Png,
                };
                let full_page = params
                    .get("captureBeyondViewport")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                if let Some(page) = self.targets.get(&target_id) {
                    match page.capture_screenshot(fmt, full_page).await {
                        Ok(bytes) => {
                            let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
                            Ok(json!({ "data": b64 }))
                        }
                        Err(e) => Err((-32000, e)),
                    }
                } else {
                    Err((-32000, "Target not found".into()))
                }
            }
            "Page.printToPDF" => {
                let w = params
                    .get("paperWidth")
                    .and_then(|v| v.as_f64())
                    .map(|inches| (inches * 96.0) as u32)
                    .unwrap_or(800);
                let h = params
                    .get("paperHeight")
                    .and_then(|v| v.as_f64())
                    .map(|inches| (inches * 96.0) as u32)
                    .unwrap_or(1100);
                if let Some(page) = self.targets.get(&target_id) {
                    match page.capture_pdf(w.clamp(100, 4096), h.clamp(100, 4096)).await {
                        Ok(bytes) => {
                            let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
                            Ok(json!({ "data": b64 }))
                        }
                        Err(e) => Err((-32000, e)),
                    }
                } else {
                    Err((-32000, "Target not found".into()))
                }
            }
            "Emulation.setDeviceMetricsOverride" => {
                let w = params.get("width").and_then(|v| v.as_u64()).unwrap_or(1440) as u32;
                let h = params.get("height").and_then(|v| v.as_u64()).unwrap_or(960) as u32;
                if let Some(page) = self.targets.get_mut(&target_id) {
                    page.set_viewport(w, h).await;
                }
                Ok(json!({}))
            }
            "DOM.getDocument" => Ok(json!({
                "root": { "nodeId": 1, "backendNodeId": 1, "nodeType": 9, "nodeName": "#document" }
            })),
            "DOM.getOuterHTML" => {
                let html = match self.targets.get(&target_id) {
                    Some(p) => p.meta().await.map(|m| m.html).unwrap_or_default(),
                    None => String::new(),
                };
                Ok(json!({ "outerHTML": html }))
            }
            "Network.getCookies" => Ok(json!({ "cookies": [] })),
            "Network.clearBrowserCookies" | "Input.dispatchMouseEvent" | "Input.dispatchKeyEvent" | "Input.insertText" => {
                Ok(json!({}))
            }
            _ => {
                eprintln!("vitna-browser cdp: unimplemented method {method}");
                Err((-32601, format!("Method '{method}' not implemented")))
            }
        };

        if let Some(cmd_id) = id {
            let mut resp = match result {
                Ok(res) => json!({ "id": cmd_id, "result": res }),
                Err((code, message)) => json!({ "id": cmd_id, "error": { "code": code, "message": message } }),
            };
            if let Some(sid) = session_id {
                resp["sessionId"] = Value::String(sid);
            }
            out.push(resp);
        }
        out.extend(post_events);

        if std::env::var_os("VITNA_CDP_TRACE").is_some() {
            for ev in &out {
                let s = ev.to_string();
                let preview: String = s.chars().take(160).collect();
                eprintln!("vitna-browser cdp -> {preview}");
            }
        }

        out
    }
}

async fn eval_cdp_expr(
    page: &mut PageSession,
    expr: &str,
    use_indirect_eval: bool,
    return_by_value: bool,
    await_promise: bool,
    obj_id: &str,
) -> Result<Value, (i64, String)> {
    let rbv = if return_by_value { "true" } else { "false" };
    let awp = if await_promise { "true" } else { "false" };
    let oid = serde_json::to_string(obj_id).unwrap_or_else(|_| "\"vb-obj\"".into());
    let eval_code = if use_indirect_eval {
        let expr_json = serde_json::to_string(expr).unwrap_or_else(|_| "\"\"".into());
        format!("(0,eval)({expr_json})")
    } else {
        expr.to_string()
    };

    let format_fn = format!(
        "function __vb_fmt(v){{if(v===undefined)return{{type:\"undefined\"}};if(v===null)return{{type:\"object\",subtype:\"null\",value:null}};var t=typeof v;if(t===\"boolean\"||t===\"number\"||t===\"string\")return{{type:t,value:v}};if({rbv})return{{type:t,value:v}};globalThis.__vb_handles[{oid}]=v;return{{type:t,objectId:{oid},className:(v&&v.constructor&&v.constructor.name)||\"Object\",description:String(v)}};}}"
    );

    let wrapped = format!(
        "(function(){{globalThis.__vb_handles=globalThis.__vb_handles||Object.create(null);{format_fn}var __r={eval_code};if({awp}&&__r&&typeof __r.then===\"function\"){{globalThis.__vb_async={{done:false,val:undefined,err:null}};__r.then(function(v){{globalThis.__vb_async.done=true;globalThis.__vb_async.val=v;}},function(e){{globalThis.__vb_async.done=true;globalThis.__vb_async.err=String((e&&e.message)||e);}});return{{__vb_pending:true}};}}return __vb_fmt(__r);}})()"
    );

    match page.evaluate_json(&wrapped).await {
        Ok(val) => {
            if val.get("__vb_pending").and_then(|v| v.as_bool()) == Some(true) {
                let poll_script = format!(
                    "(function(){{globalThis.__vb_handles=globalThis.__vb_handles||Object.create(null);{format_fn}var s=globalThis.__vb_async;if(!s||!s.done)return{{__vb_pending:true}};if(s.err!==null)return{{__vb_err:s.err}};return __vb_fmt(s.val);}})()"
                );
                for _ in 0..4 {
                    match page.evaluate_json(&poll_script).await {
                        Ok(settled) => {
                            if settled.get("__vb_pending").and_then(|v| v.as_bool()) == Some(true) {
                                continue;
                            }
                            if let Some(err) = settled.get("__vb_err").and_then(|v| v.as_str()) {
                                return Ok(json!({
                                    "result": { "type": "object", "subtype": "error", "description": err },
                                    "exceptionDetails": {
                                        "exceptionId": 1,
                                        "text": err,
                                        "lineNumber": 0,
                                        "columnNumber": 0
                                    }
                                }));
                            }
                            return Ok(json!({ "result": settled }));
                        }
                        Err(err) => {
                            return Ok(json!({
                                "result": { "type": "object", "subtype": "error", "description": err },
                                "exceptionDetails": {
                                    "exceptionId": 1,
                                    "text": err,
                                    "lineNumber": 0,
                                    "columnNumber": 0
                                }
                            }));
                        }
                    }
                }
                Ok(json!({ "result": { "type": "undefined" } }))
            } else {
                Ok(json!({ "result": val }))
            }
        }
        Err(err) => Ok(json!({
            "result": { "type": "object", "subtype": "error", "description": err },
            "exceptionDetails": {
                "exceptionId": 1,
                "text": err,
                "lineNumber": 0,
                "columnNumber": 0
            }
        })),
    }
}

fn wrap_event(method: &str, params: Value, session_id: Option<&str>) -> Value {
    let mut ev = json!({ "method": method, "params": params });
    if let Some(sid) = session_id {
        ev["sessionId"] = Value::String(sid.to_string());
    }
    ev
}

/// Runs NUL-delimited CDP over stdin/stdout (or pipe descriptors on Unix/Windows)
/// for `--remote-debugging-pipe` integration with `vitna-web` `/v1/browser`.
pub async fn run_cdp_pipe(policy: NetPolicy) -> Result<(), String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let mut dispatcher = CdpDispatcher::new(policy)?;
    let mut stdin = tokio::io::stdin();
    let mut stdout = tokio::io::stdout();
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];

    loop {
        let n = stdin.read(&mut chunk).await.map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        while let Some(pos) = buf.iter().position(|&b| b == 0) {
            let frame: Vec<u8> = buf.drain(..=pos).collect();
            let slice = &frame[..frame.len() - 1];
            if slice.is_empty() {
                continue;
            }
            if let Ok(msg) = serde_json::from_slice::<Value>(slice) {
                let responses = dispatcher.handle_command(msg).await;
                for resp in responses {
                    let text = serde_json::to_string(&resp).unwrap_or_default();
                    stdout.write_all(text.as_bytes()).await.map_err(|e| e.to_string())?;
                    stdout.write_all(&[0u8]).await.map_err(|e| e.to_string())?;
                }
                stdout.flush().await.map_err(|e| e.to_string())?;
            }
        }
    }
    Ok(())
}
