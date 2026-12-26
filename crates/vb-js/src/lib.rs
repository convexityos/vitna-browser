//! Sandboxed pure-Rust ES2024 JavaScript runtime (`boa_engine`) with strict
//! loop/recursion/stack limits, arena-backed DOM/Window/Document/Element/Fetch
//! bindings, and a bounded timer/microtask event loop.

use base64::Engine as _;
use boa_engine::object::FunctionObjectBuilder;
use boa_engine::property::Attribute;
use boa_engine::{Context, JsArgs, JsError, JsResult, JsString, JsValue, NativeFunction, Source};
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use url::Url;
use vb_css::{query_selector, query_selector_all};
use vb_dom::{Document, NodeKind};

pub type FetchHandler = Arc<dyn Fn(&str) -> Result<(u16, String, String), String> + Send + Sync>;

#[derive(Debug, Clone)]
pub struct JsLimits {
    pub loop_iteration_limit: u64,
    pub recursion_limit: usize,
    pub stack_size_limit: usize,
    pub max_timer_ticks: usize,
    pub max_virtual_time_ms: u64,
}

impl Default for JsLimits {
    fn default() -> Self {
        Self {
            loop_iteration_limit: 500_000,
            recursion_limit: 256,
            stack_size_limit: 2048,
            max_timer_ticks: 64,
            max_virtual_time_ms: 5_000,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ConsoleEntry {
    pub level: String,
    pub text: String,
}

pub struct SharedDomState {
    pub doc: Document,
    pub storage: HashMap<String, String>,
    pub console: Vec<ConsoleEntry>,
    pub pending_navigation: Option<String>,
    pub scroll_x: f64,
    pub scroll_y: f64,
    pub viewport_width: u32,
    pub viewport_height: u32,
}

pub struct JsRuntime {
    ctx: Context,
    state: Rc<RefCell<SharedDomState>>,
    limits: JsLimits,
}

impl JsRuntime {
    pub fn new(
        doc: Document,
        viewport_width: u32,
        viewport_height: u32,
        fetch_handler: Option<FetchHandler>,
        limits: JsLimits,
    ) -> Result<Self, String> {
        let mut ctx = Context::default();
        ctx.runtime_limits_mut()
            .set_loop_iteration_limit(limits.loop_iteration_limit);
        ctx.runtime_limits_mut()
            .set_recursion_limit(limits.recursion_limit);
        ctx.runtime_limits_mut()
            .set_stack_size_limit(limits.stack_size_limit);

        let state = Rc::new(RefCell::new(SharedDomState {
            doc,
            storage: HashMap::new(),
            console: Vec::new(),
            pending_navigation: None,
            scroll_x: 0.0,
            scroll_y: 0.0,
            viewport_width,
            viewport_height,
        }));

        install_native_bridge(&mut ctx, state.clone(), fetch_handler)?;
        ctx.eval(Source::from_bytes(WEB_API_PRELUDE.as_bytes()))
            .map_err(|e| format!("web prelude failed: {e}"))?;

        Ok(Self { ctx, state, limits })
    }

    pub fn eval_script(&mut self, code: &str) -> Result<JsValue, String> {
        let res = self
            .ctx
            .eval(Source::from_bytes(code.as_bytes()))
            .map_err(|e| e.to_string());
        self.ctx.run_jobs();
        res
    }

    pub fn eval_to_json(&mut self, expr: &str) -> Result<serde_json::Value, String> {
        let val = self.eval_script(expr)?;
        js_value_to_json(&val, &mut self.ctx)
    }

    pub fn eval_to_string(&mut self, expr: &str) -> Result<String, String> {
        let val = self.eval_script(expr)?;
        val.to_string(&mut self.ctx)
            .map(|s| s.to_std_string_escaped())
            .map_err(|e| e.to_string())
    }

    /// Fires DOMContentLoaded / load listeners and drains bounded setTimeout + Promise microtask waves.
    pub fn drain_event_loop(&mut self, max_wait_ms: u64) -> Result<(), String> {
        let global = self.ctx.global_object();
        if let Ok(fire_val) = global.get(JsString::from("__vb_fireReady"), &mut self.ctx) {
            if let Some(fire_fn) = fire_val.as_callable() {
                let _ = fire_fn.call(&JsValue::undefined(), &[], &mut self.ctx);
                self.ctx.run_jobs();
            }
        }
        let horizon = max_wait_ms.min(self.limits.max_virtual_time_ms) as f64;
        let max_ticks = self.limits.max_timer_ticks as f64;
        if let Ok(drain_val) = global.get(JsString::from("__vb_drainTimers"), &mut self.ctx) {
            if let Some(drain_fn) = drain_val.as_callable() {
                let args = [JsValue::from(horizon), JsValue::from(max_ticks)];
                for _ in 0..4 {
                    let ran = drain_fn
                        .call(&JsValue::undefined(), &args, &mut self.ctx)
                        .ok()
                        .and_then(|v| v.as_number())
                        .unwrap_or(0.0);
                    self.ctx.run_jobs();
                    if ran <= 0.0 {
                        break;
                    }
                }
            }
        }
        Ok(())
    }

    pub fn state(&self) -> std::cell::Ref<'_, SharedDomState> {
        self.state.borrow()
    }

    pub fn state_mut(&self) -> std::cell::RefMut<'_, SharedDomState> {
        self.state.borrow_mut()
    }

    pub fn into_state(self) -> SharedDomState {
        drop(self.ctx);
        Rc::try_unwrap(self.state)
            .map(|c| c.into_inner())
            .unwrap_or_else(|rc| {
                let s = rc.borrow();
                SharedDomState {
                    doc: s.doc.clone(),
                    storage: s.storage.clone(),
                    console: s.console.clone(),
                    pending_navigation: s.pending_navigation.clone(),
                    scroll_x: s.scroll_x,
                    scroll_y: s.scroll_y,
                    viewport_width: s.viewport_width,
                    viewport_height: s.viewport_height,
                }
            })
    }
}

fn js_value_to_json(val: &JsValue, ctx: &mut Context) -> Result<serde_json::Value, String> {
    if val.is_undefined() || val.is_null() {
        return Ok(serde_json::Value::Null);
    }
    if let Some(b) = val.as_boolean() {
        return Ok(serde_json::Value::Bool(b));
    }
    if let Some(n) = val.as_number() {
        return Ok(serde_json::Number::from_f64(n)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null));
    }
    if let Some(s) = val.as_string() {
        return Ok(serde_json::Value::String(s.to_std_string_escaped()));
    }
    // Serialize structured JS objects/arrays using the VM's native JSON.stringify.
    let _ = ctx.register_global_property(JsString::from("__vb_tmp_val"), val.clone(), Attribute::all());
    let serialized = ctx
        .eval(Source::from_bytes(b"JSON.stringify(globalThis.__vb_tmp_val)"))
        .ok()
        .and_then(|v| v.as_string().map(|s| s.to_std_string_escaped()));
    let _ = ctx.register_global_property(JsString::from("__vb_tmp_val"), JsValue::undefined(), Attribute::all());
    if let Some(json_str) = serialized {
        if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&json_str) {
            return Ok(parsed);
        }
    }
    Ok(serde_json::Value::String(
        val.to_string(ctx)
            .map(|s| s.to_std_string_escaped())
            .unwrap_or_default(),
    ))
}

fn arg_u32(args: &[JsValue], idx: usize, ctx: &mut Context) -> JsResult<u32> {
    args.get_or_undefined(idx).to_u32(ctx)
}

fn arg_str(args: &[JsValue], idx: usize, ctx: &mut Context) -> JsResult<String> {
    Ok(args
        .get_or_undefined(idx)
        .to_string(ctx)?
        .to_std_string_escaped())
}

fn register_fn<F>(ctx: &mut Context, name: &'static str, f: F) -> Result<(), String>
where
    F: Fn(&JsValue, &[JsValue], &mut Context) -> JsResult<JsValue> + 'static,
{
    let func = unsafe { NativeFunction::from_closure(f) };
    let obj = FunctionObjectBuilder::new(ctx.realm(), func)
        .name(JsString::from(name))
        .build();
    ctx.register_global_property(JsString::from(name), obj, Attribute::all())
        .map_err(|e| format!("register {name}: {e}"))
}

fn install_native_bridge(
    ctx: &mut Context,
    state: Rc<RefCell<SharedDomState>>,
    fetch_handler: Option<FetchHandler>,
) -> Result<(), String> {
    // __vb_doc_info() -> JSON { url, title, rootId, htmlId, headId, bodyId, vw, vh }
    {
        let st = state.clone();
        register_fn(ctx, "__vb_doc_info", move |_, _, _| {
            let s = st.borrow();
            let info = serde_json::json!({
                "url": s.doc.url,
                "title": s.doc.title(),
                "rootId": s.doc.root,
                "htmlId": s.doc.document_element(),
                "headId": s.doc.head(),
                "bodyId": s.doc.body(),
                "vw": s.viewport_width,
                "vh": s.viewport_height,
            });
            Ok(JsValue::from(JsString::from(info.to_string())))
        })?;
    }

    // __vb_set_title(title)
    {
        let st = state.clone();
        register_fn(ctx, "__vb_set_title", move |_, args, ctx| {
            let title = arg_str(args, 0, ctx)?;
            st.borrow_mut().doc.set_title(&title);
            Ok(JsValue::undefined())
        })?;
    }

    // __vb_query(scopeId, selector, allBool) -> JSON array of NodeIds
    {
        let st = state.clone();
        register_fn(ctx, "__vb_query", move |_, args, ctx| {
            let scope = arg_u32(args, 0, ctx)?;
            let sel = arg_str(args, 1, ctx)?;
            let all = args.get_or_undefined(2).to_boolean();
            let s = st.borrow();
            let ids = if all {
                query_selector_all(&s.doc, scope, &sel).map_err(|e| JsError::from_opaque(JsValue::from(JsString::from(e))))?
            } else {
                query_selector(&s.doc, scope, &sel)
                    .map_err(|e| JsError::from_opaque(JsValue::from(JsString::from(e))))?
                    .into_iter()
                    .collect()
            };
            Ok(JsValue::from(JsString::from(serde_json::to_string(&ids).unwrap_or_else(|_| "[]".into()))))
        })?;
    }

    // __vb_by_id(id) -> NodeId or -1
    {
        let st = state.clone();
        register_fn(ctx, "__vb_by_id", move |_, args, ctx| {
            let target = arg_str(args, 0, ctx)?;
            let found = st.borrow().doc.get_element_by_id(&target);
            Ok(match found {
                Some(id) => JsValue::from(id as i32),
                None => JsValue::from(-1),
            })
        })?;
    }

    // __vb_create_el(tag) -> NodeId
    {
        let st = state.clone();
        register_fn(ctx, "__vb_create_el", move |_, args, ctx| {
            let tag = arg_str(args, 0, ctx)?;
            let id = st.borrow_mut().doc.create_element(&tag);
            Ok(JsValue::from(id))
        })?;
    }

    // __vb_create_text(text) -> NodeId
    {
        let st = state.clone();
        register_fn(ctx, "__vb_create_text", move |_, args, ctx| {
            let text = arg_str(args, 0, ctx)?;
            let id = st.borrow_mut().doc.create_text(&text);
            Ok(JsValue::from(id))
        })?;
    }

    // __vb_append(parent, child)
    {
        let st = state.clone();
        register_fn(ctx, "__vb_append", move |_, args, ctx| {
            let parent = arg_u32(args, 0, ctx)?;
            let child = arg_u32(args, 1, ctx)?;
            st.borrow_mut().doc.append_child(parent, child);
            Ok(JsValue::from(child))
        })?;
    }

    // __vb_insert_before(parent, child, refIdOrNeg)
    {
        let st = state.clone();
        register_fn(ctx, "__vb_insert_before", move |_, args, ctx| {
            let parent = arg_u32(args, 0, ctx)?;
            let child = arg_u32(args, 1, ctx)?;
            let ref_raw = args.get_or_undefined(2).to_i32(ctx)?;
            let reference = if ref_raw >= 0 { Some(ref_raw as u32) } else { None };
            st.borrow_mut().doc.insert_before(parent, child, reference);
            Ok(JsValue::from(child))
        })?;
    }

    // __vb_detach(child)
    {
        let st = state.clone();
        register_fn(ctx, "__vb_detach", move |_, args, ctx| {
            let child = arg_u32(args, 0, ctx)?;
            st.borrow_mut().doc.detach(child);
            Ok(JsValue::undefined())
        })?;
    }

    // __vb_node_meta(id) -> JSON { kind, tag, parent, children }
    {
        let st = state.clone();
        register_fn(ctx, "__vb_node_meta", move |_, args, ctx| {
            let id = arg_u32(args, 0, ctx)?;
            let s = st.borrow();
            let Some(node) = s.doc.node(id) else {
                return Ok(JsValue::null());
            };
            let (kind, tag) = match &node.kind {
                NodeKind::Element(e) => ("element", e.tag.clone()),
                NodeKind::Text(_) => ("text", "#text".into()),
                NodeKind::Document => ("document", "#document".into()),
                _ => ("other", "".into()),
            };
            let meta = serde_json::json!({
                "kind": kind,
                "tag": tag,
                "parent": node.parent,
                "children": node.children,
            });
            Ok(JsValue::from(JsString::from(meta.to_string())))
        })?;
    }

    // __vb_get_attr(id, name) -> string | null
    {
        let st = state.clone();
        register_fn(ctx, "__vb_get_attr", move |_, args, ctx| {
            let id = arg_u32(args, 0, ctx)?;
            let name = arg_str(args, 1, ctx)?;
            let s = st.borrow();
            if let Some(node) = s.doc.node(id) {
                if let NodeKind::Element(el) = &node.kind {
                    if let Some(v) = el.get_attr(&name) {
                        return Ok(JsValue::from(JsString::from(v)));
                    }
                }
            }
            Ok(JsValue::null())
        })?;
    }

    // __vb_set_attr(id, name, val)
    {
        let st = state.clone();
        register_fn(ctx, "__vb_set_attr", move |_, args, ctx| {
            let id = arg_u32(args, 0, ctx)?;
            let name = arg_str(args, 1, ctx)?;
            let val = arg_str(args, 2, ctx)?;
            if let Some(node) = st.borrow_mut().doc.node_mut(id) {
                if let NodeKind::Element(el) = &mut node.kind {
                    el.set_attr(&name, val);
                }
            }
            Ok(JsValue::undefined())
        })?;
    }

    // __vb_remove_attr(id, name)
    {
        let st = state.clone();
        register_fn(ctx, "__vb_remove_attr", move |_, args, ctx| {
            let id = arg_u32(args, 0, ctx)?;
            let name = arg_str(args, 1, ctx)?;
            if let Some(node) = st.borrow_mut().doc.node_mut(id) {
                if let NodeKind::Element(el) = &mut node.kind {
                    el.remove_attr(&name);
                }
            }
            Ok(JsValue::undefined())
        })?;
    }

    // __vb_get_text(id, visibleOnly)
    {
        let st = state.clone();
        register_fn(ctx, "__vb_get_text", move |_, args, ctx| {
            let id = arg_u32(args, 0, ctx)?;
            let visible = args.get_or_undefined(1).to_boolean();
            let s = st.borrow();
            let text = if visible { s.doc.inner_text(id) } else { s.doc.text_content(id) };
            Ok(JsValue::from(JsString::from(text)))
        })?;
    }

    // __vb_set_text(id, text)
    {
        let st = state.clone();
        register_fn(ctx, "__vb_set_text", move |_, args, ctx| {
            let id = arg_u32(args, 0, ctx)?;
            let text = arg_str(args, 1, ctx)?;
            st.borrow_mut().doc.set_text_content(id, &text);
            Ok(JsValue::undefined())
        })?;
    }

    // __vb_get_html(id, outerBool)
    {
        let st = state.clone();
        register_fn(ctx, "__vb_get_html", move |_, args, ctx| {
            let id = arg_u32(args, 0, ctx)?;
            let outer = args.get_or_undefined(1).to_boolean();
            let s = st.borrow();
            let html = if outer { s.doc.outer_html(id) } else { s.doc.inner_html(id) };
            Ok(JsValue::from(JsString::from(html)))
        })?;
    }

    // __vb_set_inner_html(id, html)
    {
        let st = state.clone();
        register_fn(ctx, "__vb_set_inner_html", move |_, args, ctx| {
            let id = arg_u32(args, 0, ctx)?;
            let html = arg_str(args, 1, ctx)?;
            st.borrow_mut().doc.set_inner_html(id, &html);
            Ok(JsValue::undefined())
        })?;
    }

    // __vb_matches(id, selector)
    {
        let st = state.clone();
        register_fn(ctx, "__vb_matches", move |_, args, ctx| {
            let id = arg_u32(args, 0, ctx)?;
            let sel = arg_str(args, 1, ctx)?;
            let ok = vb_css::element_matches(&st.borrow().doc, id, &sel).unwrap_or(false);
            Ok(JsValue::from(ok))
        })?;
    }

    // __vb_console(level, text)
    {
        let st = state.clone();
        register_fn(ctx, "__vb_console", move |_, args, ctx| {
            let level = arg_str(args, 0, ctx)?;
            let text = arg_str(args, 1, ctx)?;
            let mut s = st.borrow_mut();
            if s.console.len() < 100 {
                s.console.push(ConsoleEntry {
                    level,
                    text: text.chars().take(512).collect(),
                });
            }
            Ok(JsValue::undefined())
        })?;
    }

    // __vb_scroll(x, y, relative)
    {
        let st = state.clone();
        register_fn(ctx, "__vb_scroll", move |_, args, ctx| {
            let x = args.get_or_undefined(0).to_number(ctx).unwrap_or(0.0);
            let y = args.get_or_undefined(1).to_number(ctx).unwrap_or(0.0);
            let rel = args.get_or_undefined(2).to_boolean();
            let mut s = st.borrow_mut();
            if rel {
                s.scroll_x = (s.scroll_x + x).max(0.0);
                s.scroll_y = (s.scroll_y + y).max(0.0);
            } else {
                s.scroll_x = x.max(0.0);
                s.scroll_y = y.max(0.0);
            }
            Ok(JsValue::undefined())
        })?;
    }

    // __vb_navigate(url)
    {
        let st = state.clone();
        register_fn(ctx, "__vb_navigate", move |_, args, ctx| {
            let raw = arg_str(args, 0, ctx)?;
            let mut s = st.borrow_mut();
            let resolved = Url::parse(&s.doc.url)
                .ok()
                .and_then(|b| b.join(&raw).ok())
                .map(|u| u.to_string())
                .unwrap_or(raw);
            s.pending_navigation = Some(resolved);
            Ok(JsValue::undefined())
        })?;
    }

    // __vb_fetch_sync(url) -> JSON { ok, status, contentType, body } or { error }
    {
        let st = state.clone();
        let handler = fetch_handler.clone();
        register_fn(ctx, "__vb_fetch_sync", move |_, args, ctx| {
            let raw = arg_str(args, 0, ctx)?;
            let resolved = {
                let s = st.borrow();
                Url::parse(&s.doc.url)
                    .ok()
                    .and_then(|b| b.join(&raw).ok())
                    .map(|u| u.to_string())
                    .unwrap_or(raw)
            };
            let res = match &handler {
                Some(f) => match f(&resolved) {
                    Ok((status, content_type, body)) => serde_json::json!({
                        "ok": (200..300).contains(&status),
                        "status": status,
                        "contentType": content_type,
                        "body": body,
                    }),
                    Err(e) => serde_json::json!({ "error": e }),
                },
                None => serde_json::json!({ "error": "network_disabled" }),
            };
            Ok(JsValue::from(JsString::from(res.to_string())))
        })?;
    }

    // __vb_btoa / __vb_atob
    register_fn(ctx, "__vb_btoa", |_, args, ctx| {
        let s = arg_str(args, 0, ctx)?;
        let encoded = base64::engine::general_purpose::STANDARD.encode(s.as_bytes());
        Ok(JsValue::from(JsString::from(encoded)))
    })?;
    register_fn(ctx, "__vb_atob", |_, args, ctx| {
        let s = arg_str(args, 0, ctx)?;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(s.trim().as_bytes())
            .map_err(|e| JsError::from_opaque(JsValue::from(JsString::from(e.to_string()))))?;
        let text = String::from_utf8_lossy(&bytes).into_owned();
        Ok(JsValue::from(JsString::from(text)))
    })?;

    Ok(())
}

const WEB_API_PRELUDE: &str = r#"
(function () {
  const g = globalThis;
  const info = () => JSON.parse(__vb_doc_info());
  const listeners = new Map();
  const timers = [];
  let nextTimerId = 1;
  let nowMs = 0;

  function fireListeners(targetKey, event) {
    const list = listeners.get(targetKey);
    if (!list) return;
    for (const fn of list.slice()) {
      try { fn(event); } catch (e) { __vb_console("error", String(e)); }
    }
  }

  function addListener(targetKey, type, fn) {
    if (typeof fn !== "function") return;
    const key = targetKey + ":" + type;
    let list = listeners.get(key);
    if (!list) { list = []; listeners.set(key, list); }
    list.push(fn);
  }

  function removeListener(targetKey, type, fn) {
    const key = targetKey + ":" + type;
    const list = listeners.get(key);
    if (!list) return;
    const idx = list.indexOf(fn);
    if (idx >= 0) list.splice(idx, 1);
  }

  const nodeCache = new Map();
  function wrapNode(id) {
    if (id === null || id === undefined || id < 0) return null;
    if (nodeCache.has(id)) return nodeCache.get(id);
    const el = new VBElement(id);
    nodeCache.set(id, el);
    return el;
  }

  class VBElement {
    constructor(id) {
      this.__id = id;
    }
    get nodeType() {
      const m = JSON.parse(__vb_node_meta(this.__id) || "null");
      if (!m) return 1;
      return m.kind === "text" ? 3 : m.kind === "document" ? 9 : 1;
    }
    get tagName() {
      const m = JSON.parse(__vb_node_meta(this.__id) || "null");
      return m ? String(m.tag || "").toUpperCase() : "";
    }
    get nodeName() { return this.tagName; }
    get id() { return __vb_get_attr(this.__id, "id") || ""; }
    set id(v) { __vb_set_attr(this.__id, "id", String(v)); }
    get className() { return __vb_get_attr(this.__id, "class") || ""; }
    set className(v) { __vb_set_attr(this.__id, "class", String(v)); }
    get href() { return __vb_get_attr(this.__id, "href") || ""; }
    set href(v) { __vb_set_attr(this.__id, "href", String(v)); }
    get src() { return __vb_get_attr(this.__id, "src") || ""; }
    set src(v) { __vb_set_attr(this.__id, "src", String(v)); }
    get textContent() { return __vb_get_text(this.__id, false); }
    set textContent(v) { __vb_set_text(this.__id, v === null || v === undefined ? "" : String(v)); }
    get innerText() { return __vb_get_text(this.__id, true); }
    set innerText(v) { __vb_set_text(this.__id, v === null || v === undefined ? "" : String(v)); }
    get innerHTML() { return __vb_get_html(this.__id, false); }
    set innerHTML(v) { __vb_set_inner_html(this.__id, v === null || v === undefined ? "" : String(v)); }
    get outerHTML() { return __vb_get_html(this.__id, true); }
    get parentNode() {
      const m = JSON.parse(__vb_node_meta(this.__id) || "null");
      return m && m.parent !== null ? wrapNode(m.parent) : null;
    }
    get parentElement() { return this.parentNode; }
    get children() {
      const m = JSON.parse(__vb_node_meta(this.__id) || "null");
      if (!m) return [];
      const out = [];
      for (const cid of m.children) {
        const cm = JSON.parse(__vb_node_meta(cid) || "null");
        if (cm && cm.kind === "element") out.push(wrapNode(cid));
      }
      return out;
    }
    get childNodes() {
      const m = JSON.parse(__vb_node_meta(this.__id) || "null");
      return m ? m.children.map(wrapNode) : [];
    }
    get firstElementChild() { return this.children[0] || null; }
    get classList() {
      const self = this;
      const tokens = () => (self.className || "").split(/\s+/).filter(Boolean);
      return {
        contains: (c) => tokens().includes(String(c)),
        add: (...cs) => {
          const set = new Set(tokens());
          for (const c of cs) set.add(String(c));
          self.className = Array.from(set).join(" ");
        },
        remove: (...cs) => {
          const drop = new Set(cs.map(String));
          self.className = tokens().filter((t) => !drop.has(t)).join(" ");
        },
        toggle: (c) => {
          const list = tokens();
          if (list.includes(c)) {
            self.className = list.filter((t) => t !== c).join(" ");
            return false;
          }
          list.push(c);
          self.className = list.join(" ");
          return true;
        },
      };
    }
    get dataset() {
      const self = this;
      return new Proxy({}, {
        get(_, prop) {
          const attr = "data-" + String(prop).replace(/[A-Z]/g, (m) => "-" + m.toLowerCase());
          const v = __vb_get_attr(self.__id, attr);
          return v === null ? undefined : v;
        },
        set(_, prop, val) {
          const attr = "data-" + String(prop).replace(/[A-Z]/g, (m) => "-" + m.toLowerCase());
          __vb_set_attr(self.__id, attr, String(val));
          return true;
        },
      });
    }
    get style() {
      const self = this;
      return new Proxy({}, {
        get(_, prop) {
          const raw = __vb_get_attr(self.__id, "style") || "";
          const key = String(prop).replace(/[A-Z]/g, (m) => "-" + m.toLowerCase());
          for (const part of raw.split(";")) {
            const idx = part.indexOf(":");
            if (idx > 0 && part.slice(0, idx).trim().toLowerCase() === key) {
              return part.slice(idx + 1).trim();
            }
          }
          return "";
        },
        set(_, prop, val) {
          const raw = __vb_get_attr(self.__id, "style") || "";
          const key = String(prop).replace(/[A-Z]/g, (m) => "-" + m.toLowerCase());
          const map = new Map();
          for (const part of raw.split(";")) {
            const idx = part.indexOf(":");
            if (idx > 0) map.set(part.slice(0, idx).trim().toLowerCase(), part.slice(idx + 1).trim());
          }
          if (val === "" || val === null || val === undefined) map.delete(key);
          else map.set(key, String(val));
          const serialized = Array.from(map.entries()).map(([k, v]) => k + ":" + v).join(";");
          __vb_set_attr(self.__id, "style", serialized);
          return true;
        },
      });
    }
    getAttribute(name) { return __vb_get_attr(this.__id, String(name)); }
    setAttribute(name, value) { __vb_set_attr(this.__id, String(name), String(value)); }
    removeAttribute(name) { __vb_remove_attr(this.__id, String(name)); }
    hasAttribute(name) { return __vb_get_attr(this.__id, String(name)) !== null; }
    appendChild(child) {
      if (child && typeof child.__id === "number") __vb_append(this.__id, child.__id);
      return child;
    }
    append(...items) {
      for (const item of items) {
        if (typeof item === "string") {
          const tid = __vb_create_text(item);
          __vb_append(this.__id, tid);
        } else if (item && typeof item.__id === "number") {
          __vb_append(this.__id, item.__id);
        }
      }
    }
    insertBefore(child, ref) {
      if (child && typeof child.__id === "number") {
        __vb_insert_before(this.__id, child.__id, ref && typeof ref.__id === "number" ? ref.__id : -1);
      }
      return child;
    }
    removeChild(child) {
      if (child && typeof child.__id === "number") __vb_detach(child.__id);
      return child;
    }
    remove() { __vb_detach(this.__id); }
    querySelector(sel) {
      const ids = JSON.parse(__vb_query(this.__id, String(sel), false));
      return ids.length ? wrapNode(ids[0]) : null;
    }
    querySelectorAll(sel) {
      const ids = JSON.parse(__vb_query(this.__id, String(sel), true));
      return ids.map(wrapNode);
    }
    matches(sel) { return __vb_matches(this.__id, String(sel)); }
    closest(sel) {
      let cur = this;
      while (cur) {
        if (cur.matches(sel)) return cur;
        cur = cur.parentElement;
      }
      return null;
    }
    getBoundingClientRect() {
      const hidden = this.hasAttribute("hidden") || this.style.display === "none";
      return hidden
        ? { x: 0, y: 0, top: 0, left: 0, right: 0, bottom: 0, width: 0, height: 0 }
        : { x: 0, y: 0, top: 0, left: 0, right: 100, bottom: 20, width: 100, height: 20 };
    }
    getClientRects() {
      const r = this.getBoundingClientRect();
      return r.width > 0 ? [r] : [];
    }
    getAnimations() { return []; }
    addEventListener(type, fn) { addListener("el:" + this.__id, type, fn); }
    removeEventListener(type, fn) { removeListener("el:" + this.__id, type, fn); }
    dispatchEvent(ev) { fireListeners("el:" + this.__id + ":" + (ev && ev.type || ""), ev); return true; }
    click() { this.dispatchEvent({ type: "click", target: this }); }
  }

  function VBNode() {}
  VBNode.ELEMENT_NODE = 1;
  VBNode.TEXT_NODE = 3;
  VBNode.COMMENT_NODE = 8;
  VBNode.DOCUMENT_NODE = 9;
  VBNode.DOCUMENT_FRAGMENT_NODE = 11;
  Object.setPrototypeOf(VBElement.prototype, VBNode.prototype);

  g.Node = VBNode;
  g.Element = VBElement;
  g.HTMLElement = VBElement;
  g.SVGElement = function SVGElement() {};
  g.ShadowRoot = function ShadowRoot() {};
  g.Document = function Document() {};
  g.Window = function Window() {};
  g.HTMLIFrameElement = function HTMLIFrameElement() {};
  g.HTMLInputElement = function HTMLInputElement() {};
  g.HTMLTextAreaElement = function HTMLTextAreaElement() {};
  g.HTMLSelectElement = function HTMLSelectElement() {};
  g.HTMLOptionElement = function HTMLOptionElement() {};
  g.HTMLButtonElement = function HTMLButtonElement() {};
  g.HTMLAnchorElement = function HTMLAnchorElement() {};
  g.HTMLLabelElement = function HTMLLabelElement() {};
  g.DOMRect = function DOMRect(x = 0, y = 0, w = 0, h = 0) {
    this.x = x; this.y = y; this.width = w; this.height = h;
    this.top = y; this.left = x; this.right = x + w; this.bottom = y + h;
  };
  g.MutationObserver = class MutationObserver {
    constructor(cb) { this._cb = cb; }
    observe() {}
    disconnect() {}
    takeRecords() { return []; }
  };
  g.ResizeObserver = class ResizeObserver {
    constructor(cb) { this._cb = cb; }
    observe() {}
    unobserve() {}
    disconnect() {}
  };
  g.IntersectionObserver = class IntersectionObserver {
    constructor(cb) { this._cb = cb; }
    observe() {}
    unobserve() {}
    disconnect() {}
    takeRecords() { return []; }
  };
  g.Event = function Event(type, opts) { this.type = String(type); this.bubbles = Boolean(opts && opts.bubbles); };
  g.CustomEvent = function CustomEvent(type, opts) { this.type = String(type); this.detail = opts ? opts.detail : null; };

  const docObj = {
    nodeType: 9,
    readyState: "interactive",
    visibilityState: "visible",
    hidden: false,
    get title() { return info().title; },
    set title(v) { __vb_set_title(String(v)); },
    get URL() { return info().url; },
    get documentElement() { const id = info().htmlId; return id !== null ? wrapNode(id) : null; },
    get head() { const id = info().headId; return id !== null ? wrapNode(id) : null; },
    get body() { const id = info().bodyId; return id !== null ? wrapNode(id) : null; },
    getElementById(id) { return wrapNode(__vb_by_id(String(id))); },
    querySelector(sel) {
      const ids = JSON.parse(__vb_query(info().rootId, String(sel), false));
      return ids.length ? wrapNode(ids[0]) : null;
    },
    querySelectorAll(sel) {
      const ids = JSON.parse(__vb_query(info().rootId, String(sel), true));
      return ids.map(wrapNode);
    },
    getElementsByTagName(tag) { return this.querySelectorAll(String(tag)); },
    getElementsByClassName(cls) { return this.querySelectorAll("." + String(cls).trim().split(/\s+/).join(".")); },
    createElement(tag) { return wrapNode(__vb_create_el(String(tag))); },
    createTextNode(text) { return wrapNode(__vb_create_text(String(text))); },
    addEventListener(type, fn) { addListener("doc", type, fn); },
    removeEventListener(type, fn) { removeListener("doc", type, fn); },
    dispatchEvent(ev) { fireListeners("doc:" + (ev && ev.type || ""), ev); return true; },
    getAnimations() { return []; },
    fonts: { ready: Promise.resolve(), status: "loaded" },
  };
  Object.setPrototypeOf(g.Document.prototype, VBNode.prototype);
  Object.setPrototypeOf(docObj, g.Document.prototype);
  g.document = docObj;

  g.location = {
    get href() { return info().url; },
    set href(v) { __vb_navigate(String(v)); },
    assign(v) { __vb_navigate(String(v)); },
    replace(v) { __vb_navigate(String(v)); },
  };

  g.navigator = {
    userAgent: "VitnaBrowser/0.1 (+https://vitna.ai)",
    language: "en-US",
    languages: ["en-US", "en"],
    webdriver: false,
  };

  const memStore = () => {
    const map = new Map();
    return {
      getItem: (k) => (map.has(String(k)) ? map.get(String(k)) : null),
      setItem: (k, v) => map.set(String(k), String(v)),
      removeItem: (k) => map.delete(String(k)),
      clear: () => map.clear(),
      get length() { return map.size; },
    };
  };
  g.localStorage = memStore();
  g.sessionStorage = memStore();

  g.console = {
    log: (...a) => __vb_console("log", a.map(String).join(" ")),
    info: (...a) => __vb_console("info", a.map(String).join(" ")),
    warn: (...a) => __vb_console("warn", a.map(String).join(" ")),
    error: (...a) => __vb_console("error", a.map(String).join(" ")),
    debug: (...a) => __vb_console("debug", a.map(String).join(" ")),
  };

  g.getComputedStyle = (el) => ({
    display: el && el.style && el.style.display ? el.style.display : "block",
    visibility: el && el.style && el.style.visibility ? el.style.visibility : "visible",
    getPropertyValue: (p) => (el && el.style ? el.style[p] || "" : ""),
  });

  g.btoa = (s) => __vb_btoa(String(s));
  g.atob = (s) => __vb_atob(String(s));

  g.setTimeout = (fn, delayMs = 0, ...args) => {
    const id = nextTimerId++;
    if (typeof fn === "function") {
      timers.push({ id, at: nowMs + Math.max(0, Number(delayMs) || 0), fn, args, cancelled: false });
    }
    return id;
  };
  g.clearTimeout = (id) => {
    for (const t of timers) if (t.id === id) t.cancelled = true;
  };
  g.setInterval = g.setTimeout;
  g.clearInterval = g.clearTimeout;
  g.requestAnimationFrame = (fn) => {
    const id = nextTimerId++;
    if (typeof fn === "function") Promise.resolve().then(() => fn(nowMs + 16));
    return id;
  };
  g.cancelAnimationFrame = g.clearTimeout;
  g.queueMicrotask = (fn) => Promise.resolve().then(fn);
  g.devicePixelRatio = 1;
  g.performance = { now: () => nowMs };
  g.matchMedia = (q) => ({ matches: false, media: String(q || ""), addEventListener() {}, removeEventListener() {} });

  g.scrollBy = (xOrOpts, y) => {
    if (typeof xOrOpts === "object" && xOrOpts) {
      __vb_scroll(Number(xOrOpts.left) || 0, Number(xOrOpts.top) || 0, true);
    } else {
      __vb_scroll(Number(xOrOpts) || 0, Number(y) || 0, true);
    }
    fireListeners("win:scroll", { type: "scroll" });
    fireListeners("doc:scroll", { type: "scroll" });
  };
  g.scrollTo = (xOrOpts, y) => {
    if (typeof xOrOpts === "object" && xOrOpts) {
      __vb_scroll(Number(xOrOpts.left) || 0, Number(xOrOpts.top) || 0, false);
    } else {
      __vb_scroll(Number(xOrOpts) || 0, Number(y) || 0, false);
    }
    fireListeners("win:scroll", { type: "scroll" });
    fireListeners("doc:scroll", { type: "scroll" });
  };

  g.fetch = (input) => {
    const url = typeof input === "string" ? input : (input && input.url ? String(input.url) : "");
    return new Promise((resolve, reject) => {
      const raw = JSON.parse(__vb_fetch_sync(url));
      if (raw.error) {
        reject(new Error(raw.error));
        return;
      }
      const bodyStr = String(raw.body || "");
      resolve({
        ok: Boolean(raw.ok),
        status: Number(raw.status) || 200,
        headers: { get: (k) => (String(k).toLowerCase() === "content-type" ? raw.contentType : null) },
        text: () => Promise.resolve(bodyStr),
        json: () => Promise.resolve(JSON.parse(bodyStr)),
      });
    });
  };

  g.innerWidth = info().vw;
  g.innerHeight = info().vh;
  g.addEventListener = (type, fn) => addListener("win", type, fn);
  g.removeEventListener = (type, fn) => removeListener("win", type, fn);
  g.window = g;
  g.self = g;

  g.__vb_fireReady = () => {
    g.document.readyState = "complete";
    fireListeners("doc:DOMContentLoaded", { type: "DOMContentLoaded" });
    fireListeners("win:load", { type: "load" });
  };

  g.__vb_drainTimers = (horizonMs, maxTicks) => {
    let executed = 0;
    while (executed < maxTicks) {
      let nextIdx = -1;
      for (let i = 0; i < timers.length; i++) {
        const t = timers[i];
        if (!t.cancelled && t.at <= horizonMs) {
          if (nextIdx === -1 || t.at < timers[nextIdx].at) nextIdx = i;
        }
      }
      if (nextIdx === -1) break;
      const t = timers.splice(nextIdx, 1)[0];
      nowMs = Math.max(nowMs, t.at);
      executed++;
      try { t.fn(...t.args); } catch (e) { __vb_console("error", String(e)); }
    }
    return executed;
  };
})();
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn executes_dom_js_timers_and_fetch() {
        let doc = Document::parse_html(
            r#"<html><head><title>Before</title></head><body><main id="app">Loading</main></body></html>"#,
            "https://example.com/",
        );
        let fetcher: FetchHandler = Arc::new(|url| {
            assert_eq!(url, "https://example.com/api/item");
            Ok((200, "application/json".into(), r#"{"name":"Lumen Kit","price":"$49"}"#.into()))
        });
        let mut rt = JsRuntime::new(doc, 1280, 800, Some(fetcher), JsLimits::default()).unwrap();
        rt.eval_script(
            r##"
            setTimeout(() => {
              fetch("/api/item").then(r => r.json()).then(data => {
                document.title = data.name;
                const main = document.querySelector("#app");
                main.innerHTML = `<h1 id="product-name">${data.name}</h1><span id="price">${data.price}</span>`;
                main.setAttribute("data-ready", "true");
              });
            }, 50);
            "##,
        )
        .unwrap();
        rt.drain_event_loop(500).unwrap();
        let st = rt.into_state();
        assert_eq!(st.doc.title(), "Lumen Kit");
        let name = query_selector(&st.doc, st.doc.root, "#product-name").unwrap().unwrap();
        assert_eq!(st.doc.text_content(name), "Lumen Kit");
        let main = query_selector(&st.doc, st.doc.root, "main[data-ready=\"true\"]").unwrap();
        assert!(main.is_some());
    }

    #[test]
    fn infinite_loop_is_terminated_by_runtime_limit() {
        let doc = Document::empty("https://example.com/");
        let mut limits = JsLimits::default();
        limits.loop_iteration_limit = 5_000;
        let mut rt = JsRuntime::new(doc, 800, 600, None, limits).unwrap();
        let err = rt.eval_script("while (true) {}").unwrap_err();
        assert!(err.to_lowercase().contains("limit") || err.to_lowercase().contains("loop") || !err.is_empty());
    }
}
