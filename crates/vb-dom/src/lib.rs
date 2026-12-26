//! Flat arena-indexed WHATWG HTML5 DOM built on `html5ever`.
//! Every node is referenced by a compact `NodeId(u32)` index into `Document::nodes`,
//! avoiding reference cycles and ensuring instant arena drop when a page closes.

use html5ever::tendril::{StrTendril, TendrilSink};
use html5ever::tree_builder::{ElementFlags, NodeOrText, QuirksMode, TreeSink};
use html5ever::{parse_document, parse_fragment, Attribute, LocalName, QualName};
use markup5ever::{namespace_url, ns};
use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::HashMap;
use url::Url;

pub type NodeId = u32;

#[derive(Debug, Clone)]
pub enum NodeKind {
    Document,
    Doctype { name: String },
    Element(ElementData),
    Text(String),
    Comment(String),
}

#[derive(Debug, Clone)]
pub struct ElementData {
    pub tag: String,
    pub attrs: Vec<(String, String)>,
}

impl ElementData {
    pub fn get_attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn set_attr(&mut self, name: &str, value: String) {
        let lower = name.to_ascii_lowercase();
        if let Some((_, existing)) = self.attrs.iter_mut().find(|(k, _)| k == &lower) {
            *existing = value;
        } else {
            self.attrs.push((lower, value));
        }
    }

    pub fn remove_attr(&mut self, name: &str) {
        let lower = name.to_ascii_lowercase();
        self.attrs.retain(|(k, _)| k != &lower);
    }

    pub fn has_class(&self, cls: &str) -> bool {
        self.get_attr("class")
            .map(|c| c.split_ascii_whitespace().any(|tok| tok == cls))
            .unwrap_or(false)
    }

    pub fn id(&self) -> Option<&str> {
        self.get_attr("id")
    }
}

#[derive(Debug, Clone)]
pub struct Node {
    pub id: NodeId,
    pub parent: Option<NodeId>,
    pub children: Vec<NodeId>,
    pub kind: NodeKind,
}

#[derive(Debug, Clone)]
pub struct Document {
    pub nodes: Vec<Node>,
    pub root: NodeId,
    pub url: String,
    pub quirks_mode: QuirksMode,
}

impl Document {
    pub fn parse_html(html: &str, url: &str) -> Self {
        let sink = ArenaSink::new(url.to_string());
        let doc = parse_document(sink, Default::default())
            .from_utf8()
            .read_from(&mut html.as_bytes())
            .expect("in-memory html5ever parse");
        doc
    }

    pub fn empty(url: &str) -> Self {
        Self::parse_html("<!doctype html><html><head></head><body></body></html>", url)
    }

    pub fn node(&self, id: NodeId) -> Option<&Node> {
        self.nodes.get(id as usize)
    }

    pub fn node_mut(&mut self, id: NodeId) -> Option<&mut Node> {
        self.nodes.get_mut(id as usize)
    }

    pub fn alloc_node(&mut self, kind: NodeKind) -> NodeId {
        let id = self.nodes.len() as NodeId;
        self.nodes.push(Node {
            id,
            parent: None,
            children: Vec::new(),
            kind,
        });
        id
    }

    pub fn create_element(&mut self, tag: &str) -> NodeId {
        self.alloc_node(NodeKind::Element(ElementData {
            tag: tag.to_ascii_lowercase(),
            attrs: Vec::new(),
        }))
    }

    pub fn create_text(&mut self, text: &str) -> NodeId {
        self.alloc_node(NodeKind::Text(text.to_string()))
    }

    pub fn append_child(&mut self, parent: NodeId, child: NodeId) {
        self.detach(child);
        if let Some(p) = self.nodes.get_mut(parent as usize) {
            p.children.push(child);
        }
        if let Some(c) = self.nodes.get_mut(child as usize) {
            c.parent = Some(parent);
        }
    }

    pub fn insert_before(&mut self, parent: NodeId, new_child: NodeId, reference: Option<NodeId>) {
        self.detach(new_child);
        if let Some(p) = self.nodes.get_mut(parent as usize) {
            if let Some(ref_id) = reference {
                if let Some(pos) = p.children.iter().position(|&c| c == ref_id) {
                    p.children.insert(pos, new_child);
                } else {
                    p.children.push(new_child);
                }
            } else {
                p.children.push(new_child);
            }
        }
        if let Some(c) = self.nodes.get_mut(new_child as usize) {
            c.parent = Some(parent);
        }
    }

    pub fn detach(&mut self, child: NodeId) {
        let old_parent = self.nodes.get(child as usize).and_then(|n| n.parent);
        if let Some(pid) = old_parent {
            if let Some(p) = self.nodes.get_mut(pid as usize) {
                p.children.retain(|&c| c != child);
            }
        }
        if let Some(c) = self.nodes.get_mut(child as usize) {
            c.parent = None;
        }
    }

    pub fn remove_children(&mut self, parent: NodeId) {
        let children = self
            .nodes
            .get_mut(parent as usize)
            .map(|n| std::mem::take(&mut n.children))
            .unwrap_or_default();
        for cid in children {
            if let Some(c) = self.nodes.get_mut(cid as usize) {
                c.parent = None;
            }
        }
    }

    pub fn set_text_content(&mut self, node_id: NodeId, text: &str) {
        match self.nodes.get(node_id as usize).map(|n| &n.kind) {
            Some(NodeKind::Text(_)) => {
                if let Some(Node {
                    kind: NodeKind::Text(ref mut s),
                    ..
                }) = self.nodes.get_mut(node_id as usize)
                {
                    *s = text.to_string();
                }
            }
            Some(NodeKind::Element(_)) | Some(NodeKind::Document) => {
                self.remove_children(node_id);
                if !text.is_empty() {
                    let tid = self.create_text(text);
                    self.append_child(node_id, tid);
                }
            }
            _ => {}
        }
    }

    pub fn set_inner_html(&mut self, parent: NodeId, html: &str) {
        let context_tag = match self.nodes.get(parent as usize).map(|n| &n.kind) {
            Some(NodeKind::Element(e)) => e.tag.clone(),
            _ => "div".to_string(),
        };
        self.remove_children(parent);
        if html.is_empty() {
            return;
        }
        let sink = ArenaSink::new(self.url.clone());
        let ctx_name = QualName::new(None, ns!(html), LocalName::from(context_tag.as_str()));
        let frag = parse_fragment(sink, Default::default(), ctx_name, Vec::new())
            .from_utf8()
            .read_from(&mut html.as_bytes())
            .expect("in-memory html5ever fragment parse");

        // Fragment root usually contains a synthetic <html> wrapper; transplant its children.
        let roots = frag.root_fragment_children();
        for fid in roots {
            let cloned = self.import_subtree(&frag, fid);
            self.append_child(parent, cloned);
        }
    }

    fn root_fragment_children(&self) -> Vec<NodeId> {
        let top = &self.nodes[self.root as usize].children;
        if top.len() == 1 {
            if let NodeKind::Element(el) = &self.nodes[top[0] as usize].kind {
                if el.tag == "html" {
                    return self.nodes[top[0] as usize].children.clone();
                }
            }
        }
        top.clone()
    }

    fn import_subtree(&mut self, other: &Document, other_id: NodeId) -> NodeId {
        let kind = other.nodes[other_id as usize].kind.clone();
        let new_id = self.alloc_node(kind);
        let children = other.nodes[other_id as usize].children.clone();
        for child in children {
            let imported = self.import_subtree(other, child);
            self.append_child(new_id, imported);
        }
        new_id
    }

    pub fn document_element(&self) -> Option<NodeId> {
        self.find_first_tag(self.root, "html")
    }

    pub fn head(&self) -> Option<NodeId> {
        self.find_first_tag(self.root, "head")
    }

    pub fn body(&self) -> Option<NodeId> {
        self.find_first_tag(self.root, "body")
    }

    pub fn find_first_tag(&self, start: NodeId, tag: &str) -> Option<NodeId> {
        let node = self.node(start)?;
        if let NodeKind::Element(el) = &node.kind {
            if el.tag.eq_ignore_ascii_case(tag) {
                return Some(start);
            }
        }
        for &child in &node.children {
            if let Some(found) = self.find_first_tag(child, tag) {
                return Some(found);
            }
        }
        None
    }

    pub fn title(&self) -> String {
        if let Some(tid) = self.find_first_tag(self.root, "title") {
            return self.text_content(tid).split_whitespace().collect::<Vec<_>>().join(" ");
        }
        String::new()
    }

    pub fn set_title(&mut self, title: &str) {
        if let Some(tid) = self.find_first_tag(self.root, "title") {
            self.set_text_content(tid, title);
            return;
        }
        let head = match self.head() {
            Some(h) => h,
            None => {
                let h = self.create_element("head");
                if let Some(html) = self.document_element() {
                    self.append_child(html, h);
                } else {
                    self.append_child(self.root, h);
                }
                h
            }
        };
        let t = self.create_element("title");
        self.set_text_content(t, title);
        self.append_child(head, t);
    }

    pub fn get_element_by_id(&self, target_id: &str) -> Option<NodeId> {
        self.descendants(self.root).into_iter().find(|&nid| {
            matches!(&self.nodes[nid as usize].kind, NodeKind::Element(el) if el.id() == Some(target_id))
        })
    }

    pub fn descendants(&self, start: NodeId) -> Vec<NodeId> {
        let mut out = Vec::new();
        self.collect_descendants(start, &mut out);
        out
    }

    fn collect_descendants(&self, id: NodeId, out: &mut Vec<NodeId>) {
        if let Some(node) = self.nodes.get(id as usize) {
            for &child in &node.children {
                out.push(child);
                self.collect_descendants(child, out);
            }
        }
    }

    pub fn text_content(&self, id: NodeId) -> String {
        let mut out = String::new();
        self.collect_text(id, &mut out, false);
        out
    }

    pub fn inner_text(&self, id: NodeId) -> String {
        let mut out = String::new();
        self.collect_text(id, &mut out, true);
        let lines: Vec<String> = out
            .lines()
            .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
            .filter(|l| !l.is_empty())
            .collect();
        lines.join("\n")
    }

    fn collect_text(&self, id: NodeId, out: &mut String, visible_only: bool) {
        let Some(node) = self.nodes.get(id as usize) else {
            return;
        };
        match &node.kind {
            NodeKind::Text(s) => out.push_str(s),
            NodeKind::Element(el) => {
                if visible_only {
                    if matches!(
                        el.tag.as_str(),
                        "script" | "style" | "template" | "noscript" | "head" | "meta" | "link" | "svg"
                    ) {
                        return;
                    }
                    if el.get_attr("hidden").is_some()
                        || el.get_attr("aria-hidden") == Some("true")
                    {
                        return;
                    }
                    if let Some(style) = el.get_attr("style") {
                        let compact: String = style
                            .chars()
                            .filter(|c| !c.is_whitespace())
                            .collect::<String>()
                            .to_ascii_lowercase();
                        if compact.contains("display:none") || compact.contains("visibility:hidden") {
                            return;
                        }
                    }
                }
                let is_block = matches!(
                    el.tag.as_str(),
                    "p" | "div" | "section" | "article" | "main" | "header" | "footer"
                        | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "li" | "tr" | "br" | "blockquote" | "pre"
                );
                if visible_only && is_block && !out.ends_with('\n') && !out.is_empty() {
                    out.push('\n');
                }
                for &child in &node.children {
                    self.collect_text(child, out, visible_only);
                }
                if visible_only && is_block && !out.ends_with('\n') {
                    out.push('\n');
                }
            }
            NodeKind::Document => {
                for &child in &node.children {
                    self.collect_text(child, out, visible_only);
                }
            }
            _ => {}
        }
    }

    pub fn outer_html(&self, id: NodeId) -> String {
        let mut out = String::new();
        self.serialize_node(id, &mut out);
        out
    }

    pub fn inner_html(&self, id: NodeId) -> String {
        let mut out = String::new();
        if let Some(node) = self.nodes.get(id as usize) {
            for &child in &node.children {
                self.serialize_node(child, &mut out);
            }
        }
        out
    }

    pub fn serialize_document(&self) -> String {
        let mut out = String::new();
        if let Some(root) = self.nodes.get(self.root as usize) {
            for &child in &root.children {
                self.serialize_node(child, &mut out);
            }
        }
        out
    }

    fn serialize_node(&self, id: NodeId, out: &mut String) {
        let Some(node) = self.nodes.get(id as usize) else {
            return;
        };
        match &node.kind {
            NodeKind::Document => {
                for &child in &node.children {
                    self.serialize_node(child, out);
                }
            }
            NodeKind::Doctype { name } => {
                out.push_str("<!DOCTYPE ");
                out.push_str(name);
                out.push('>');
            }
            NodeKind::Comment(text) => {
                out.push_str("<!--");
                out.push_str(text);
                out.push_str("-->");
            }
            NodeKind::Text(text) => {
                let raw_parent = node
                    .parent
                    .and_then(|pid| self.nodes.get(pid as usize))
                    .map(|p| matches!(&p.kind, NodeKind::Element(e) if matches!(e.tag.as_str(), "script" | "style")))
                    .unwrap_or(false);
                if raw_parent {
                    out.push_str(text);
                } else {
                    escape_html_text(text, out);
                }
            }
            NodeKind::Element(el) => {
                out.push('<');
                out.push_str(&el.tag);
                for (k, v) in &el.attrs {
                    out.push(' ');
                    out.push_str(k);
                    out.push_str("=\"");
                    escape_html_attr(v, out);
                    out.push('"');
                }
                out.push('>');
                if !is_void_element(&el.tag) {
                    for &child in &node.children {
                        self.serialize_node(child, out);
                    }
                    out.push_str("</");
                    out.push_str(&el.tag);
                    out.push('>');
                }
            }
        }
    }

    pub fn collect_scripts(&self) -> Vec<ScriptSpec> {
        let mut out = Vec::new();
        for nid in self.descendants(self.root) {
            if let NodeKind::Element(el) = &self.nodes[nid as usize].kind {
                if el.tag == "script" {
                    let stype = el.get_attr("type").unwrap_or("").trim().to_ascii_lowercase();
                    if !stype.is_empty()
                        && !matches!(
                            stype.as_str(),
                            "text/javascript" | "application/javascript" | "module" | "application/ecmascript" | "text/ecmascript"
                        )
                    {
                        continue;
                    }
                    let src = el.get_attr("src").map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
                    let inline = if src.is_none() {
                        Some(self.text_content(nid))
                    } else {
                        None
                    };
                    out.push(ScriptSpec {
                        node_id: nid,
                        src,
                        inline,
                        is_module: stype == "module",
                    });
                }
            }
        }
        out
    }

    pub fn collect_stylesheets(&self) -> Vec<StylesheetSpec> {
        let mut out = Vec::new();
        for nid in self.descendants(self.root) {
            if let NodeKind::Element(el) = &self.nodes[nid as usize].kind {
                if el.tag == "style" {
                    out.push(StylesheetSpec::Inline(self.text_content(nid)));
                } else if el.tag == "link" {
                    let rel = el.get_attr("rel").unwrap_or("").to_ascii_lowercase();
                    if rel.split_ascii_whitespace().any(|r| r == "stylesheet") {
                        if let Some(href) = el.get_attr("href").filter(|s| !s.trim().is_empty()) {
                            out.push(StylesheetSpec::External(href.trim().to_string()));
                        }
                    }
                }
            }
        }
        out
    }

    pub fn extract_links(&self, base_url: &str) -> Vec<String> {
        let base = Url::parse(base_url).ok();
        let mut seen = HashMap::new();
        let mut out = Vec::new();
        for nid in self.descendants(self.root) {
            if let NodeKind::Element(el) = &self.nodes[nid as usize].kind {
                if el.tag == "a" {
                    if let Some(href) = el.get_attr("href").map(|s| s.trim()).filter(|s| !s.is_empty()) {
                        let resolved = match &base {
                            Some(b) => b.join(href).ok(),
                            None => Url::parse(href).ok(),
                        };
                        if let Some(mut u) = resolved {
                            if matches!(u.scheme(), "http" | "https") {
                                u.set_fragment(None);
                                let s = u.to_string();
                                if seen.insert(s.clone(), ()).is_none() {
                                    out.push(s);
                                    if out.len() >= 500 {
                                        break;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        out
    }
}

#[derive(Debug, Clone)]
pub struct ScriptSpec {
    pub node_id: NodeId,
    pub src: Option<String>,
    pub inline: Option<String>,
    pub is_module: bool,
}

#[derive(Debug, Clone)]
pub enum StylesheetSpec {
    Inline(String),
    External(String),
}

fn is_void_element(tag: &str) -> bool {
    matches!(
        tag,
        "area" | "base" | "br" | "col" | "embed" | "hr" | "img" | "input"
            | "link" | "meta" | "param" | "source" | "track" | "wbr"
    )
}

fn escape_html_text(input: &str, out: &mut String) {
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
}

fn escape_html_attr(input: &str, out: &mut String) {
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '"' => out.push_str("&quot;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
}

struct ArenaSink {
    doc: RefCell<Document>,
    names: RefCell<Vec<QualName>>,
}

impl ArenaSink {
    fn new(url: String) -> Self {
        let root_node = Node {
            id: 0,
            parent: None,
            children: Vec::new(),
            kind: NodeKind::Document,
        };
        let dummy_name = QualName::new(None, ns!(html), LocalName::from("#document"));
        Self {
            doc: RefCell::new(Document {
                nodes: vec![root_node],
                root: 0,
                url,
                quirks_mode: QuirksMode::NoQuirks,
            }),
            names: RefCell::new(vec![dummy_name]),
        }
    }
}

#[derive(Debug)]
struct ElemNameRef<'a>(std::cell::Ref<'a, QualName>);

impl<'a> html5ever::interface::ElemName for ElemNameRef<'a> {
    fn ns(&self) -> &markup5ever::Namespace {
        &self.0.ns
    }

    fn local_name(&self) -> &LocalName {
        &self.0.local
    }
}

impl TreeSink for ArenaSink {
    type Handle = NodeId;
    type Output = Document;
    type ElemName<'a> = ElemNameRef<'a> where Self: 'a;

    fn finish(self) -> Document {
        self.doc.into_inner()
    }

    fn parse_error(&self, _msg: Cow<'static, str>) {}

    fn get_document(&self) -> NodeId {
        0
    }

    fn elem_name<'a>(&'a self, target: &'a NodeId) -> Self::ElemName<'a> {
        let idx = *target as usize;
        ElemNameRef(std::cell::Ref::map(self.names.borrow(), |v| &v[idx]))
    }

    fn create_element(&self, name: QualName, attrs: Vec<Attribute>, _flags: ElementFlags) -> NodeId {
        let mut doc = self.doc.borrow_mut();
        let attr_list = attrs
            .into_iter()
            .map(|a| (a.name.local.to_string().to_ascii_lowercase(), a.value.to_string()))
            .collect();
        let id = doc.alloc_node(NodeKind::Element(ElementData {
            tag: name.local.to_string().to_ascii_lowercase(),
            attrs: attr_list,
        }));
        self.names.borrow_mut().push(name);
        id
    }

    fn create_comment(&self, text: StrTendril) -> NodeId {
        let id = self.doc.borrow_mut().alloc_node(NodeKind::Comment(text.to_string()));
        self.names
            .borrow_mut()
            .push(QualName::new(None, ns!(html), LocalName::from("#comment")));
        id
    }

    fn create_pi(&self, _target: StrTendril, data: StrTendril) -> NodeId {
        self.create_comment(data)
    }

    fn append(&self, parent: &NodeId, child: NodeOrText<NodeId>) {
        let mut doc = self.doc.borrow_mut();
        match child {
            NodeOrText::AppendNode(id) => doc.append_child(*parent, id),
            NodeOrText::AppendText(text) => {
                if let Some(&last) = doc.nodes[*parent as usize].children.last() {
                    if let NodeKind::Text(ref mut existing) = doc.nodes[last as usize].kind {
                        existing.push_str(&text);
                        return;
                    }
                }
                let tid = doc.create_text(&text);
                self.names
                    .borrow_mut()
                    .push(QualName::new(None, ns!(html), LocalName::from("#text")));
                doc.append_child(*parent, tid);
            }
        }
    }

    fn append_based_on_parent_node(
        &self,
        element: &NodeId,
        prev_element: &NodeId,
        child: NodeOrText<NodeId>,
    ) {
        let has_parent = self.doc.borrow().nodes[*element as usize].parent.is_some();
        if has_parent {
            self.append_before_sibling(element, child);
        } else {
            self.append(prev_element, child);
        }
    }

    fn append_doctype_to_document(
        &self,
        name: StrTendril,
        _public_id: StrTendril,
        _system_id: StrTendril,
    ) {
        let mut doc = self.doc.borrow_mut();
        let id = doc.alloc_node(NodeKind::Doctype {
            name: name.to_string(),
        });
        self.names
            .borrow_mut()
            .push(QualName::new(None, ns!(html), LocalName::from("#doctype")));
        doc.append_child(0, id);
    }

    fn get_template_contents(&self, target: &NodeId) -> NodeId {
        *target
    }

    fn same_node(&self, x: &NodeId, y: &NodeId) -> bool {
        x == y
    }

    fn set_quirks_mode(&self, mode: QuirksMode) {
        self.doc.borrow_mut().quirks_mode = mode;
    }

    fn append_before_sibling(&self, sibling: &NodeId, new_node: NodeOrText<NodeId>) {
        let mut doc = self.doc.borrow_mut();
        let Some(parent) = doc.nodes[*sibling as usize].parent else {
            return;
        };
        let cid = match new_node {
            NodeOrText::AppendNode(id) => id,
            NodeOrText::AppendText(text) => {
                let tid = doc.create_text(&text);
                self.names
                    .borrow_mut()
                    .push(QualName::new(None, ns!(html), LocalName::from("#text")));
                tid
            }
        };
        doc.insert_before(parent, cid, Some(*sibling));
    }

    fn add_attrs_if_missing(&self, target: &NodeId, attrs: Vec<Attribute>) {
        let mut doc = self.doc.borrow_mut();
        if let NodeKind::Element(ref mut el) = doc.nodes[*target as usize].kind {
            for attr in attrs {
                let k = attr.name.local.to_string().to_ascii_lowercase();
                if el.get_attr(&k).is_none() {
                    el.set_attr(&k, attr.value.to_string());
                }
            }
        }
    }

    fn remove_from_parent(&self, target: &NodeId) {
        self.doc.borrow_mut().detach(*target);
    }

    fn reparent_children(&self, node: &NodeId, new_parent: &NodeId) {
        let mut doc = self.doc.borrow_mut();
        let children = std::mem::take(&mut doc.nodes[*node as usize].children);
        for cid in children {
            if let Some(c) = doc.nodes.get_mut(cid as usize) {
                c.parent = None;
            }
            doc.append_child(*new_parent, cid);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_mutates_and_serializes_html5_arena() {
        let mut doc = Document::parse_html(
            r#"<!doctype html><html><head><title>Demo</title></head><body><div id="app"><a href="/docs">Docs</a></div></body></html>"#,
            "https://example.com/",
        );
        assert_eq!(doc.title(), "Demo");
        let app = doc.get_element_by_id("app").unwrap();
        doc.set_inner_html(app, "<h1>Updated</h1><p>Content</p>");
        assert!(doc.inner_text(app).contains("Updated"));
        assert!(doc.outer_html(app).contains("<h1>Updated</h1>"));
    }
}
