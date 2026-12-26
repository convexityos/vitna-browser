//! Native Markdown, readable text, CSS selector, metadata, challenge detection,
//! and SHA-256 receipt extraction directly over `vb-dom`.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use url::Url;
use vb_css::query_selector_all;
use vb_dom::{Document, NodeId, NodeKind};

const OMIT_TAGS: &[&str] = &[
    "script", "style", "template", "noscript", "nav", "aside", "svg", "iframe",
    "head", "meta", "link", "base", "canvas", "object", "embed",
];

pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ChallengeReport {
    pub detected: bool,
    pub cleared: bool,
    #[serde(rename = "waitedMs")]
    pub waited_ms: u64,
    #[serde(rename = "verificationRequests")]
    pub verification_requests: usize,
    pub interactions: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vendor: Option<String>,
}

fn contains_ascii_ci(haystack: &str, needle_lower: &str) -> bool {
    let n = needle_lower.as_bytes();
    if n.is_empty() {
        return true;
    }
    let h = haystack.as_bytes();
    if h.len() < n.len() {
        return false;
    }
    h.windows(n.len())
        .any(|w| w.iter().zip(n.iter()).all(|(&a, &b)| a.to_ascii_lowercase() == b))
}

/// Detects Cloudflare, AWS WAF, Akamai, PerimeterX, DataDome, and Vercel bot challenges.
pub fn detect_challenge(
    status: u16,
    headers: &HashMap<String, String>,
    title: &str,
    html: &str,
    text: &str,
) -> Option<&'static str> {
    if let Some(cf) = headers.get("cf-mitigated") {
        if contains_ascii_ci(cf, "challenge") {
            return Some("cloudflare");
        }
    }
    if headers.contains_key("x-amzn-waf-action") {
        return Some("aws_waf");
    }
    if headers.contains_key("x-datadome") {
        return Some("datadome");
    }
    if contains_ascii_ci(title, "just a moment")
        || contains_ascii_ci(html, "cdn-cgi/challenge-platform")
        || contains_ascii_ci(html, "cf-turnstile")
        || (text.len() < 800 && contains_ascii_ci(text, "checking your browser"))
        || (text.len() < 800 && contains_ascii_ci(text, "performing security verification"))
    {
        return Some("cloudflare");
    }
    if contains_ascii_ci(html, "_pxappid") || contains_ascii_ci(html, "perimeterx") {
        return Some("perimeterx");
    }
    if contains_ascii_ci(html, "captcha-delivery.com") {
        return Some("datadome");
    }
    if status == 403 && (contains_ascii_ci(html, "awswafintegration") || contains_ascii_ci(title, "human verification")) {
        return Some("aws_waf");
    }
    None
}

fn is_excluded(doc: &Document, id: NodeId) -> bool {
    let NodeKind::Element(el) = &doc.nodes[id as usize].kind else {
        return false;
    };
    if OMIT_TAGS.contains(&el.tag.as_str()) {
        return true;
    }
    if el.get_attr("hidden").is_some() || el.get_attr("aria-hidden") == Some("true") {
        return true;
    }
    if let Some(role) = el.get_attr("role") {
        if matches!(role, "navigation" | "banner" | "contentinfo") {
            return true;
        }
    }
    if let Some(style) = el.get_attr("style") {
        let compact: String = style
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect::<String>()
            .to_ascii_lowercase();
        if compact.contains("display:none") || compact.contains("visibility:hidden") {
            return true;
        }
    }
    false
}

fn focus_node(doc: &Document) -> NodeId {
    for tag in ["main", "article"] {
        if let Some(nid) = doc.find_first_tag(doc.root, tag) {
            if !is_excluded(doc, nid) {
                return nid;
            }
        }
    }
    doc.body().unwrap_or(doc.root)
}

pub fn extract_readable_text(doc: &Document) -> String {
    let focus = focus_node(doc);
    let mut buf = String::new();
    collect_readable_text(doc, focus, &mut buf);
    let cleaned = buf
        .lines()
        .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    if cleaned.is_empty() {
        return doc.inner_text(doc.body().unwrap_or(doc.root));
    }
    cleaned
}

fn collect_readable_text(doc: &Document, id: NodeId, out: &mut String) {
    if is_excluded(doc, id) {
        return;
    }
    let node = &doc.nodes[id as usize];
    match &node.kind {
        NodeKind::Text(s) => {
            if !s.trim().is_empty() {
                out.push_str(s);
                out.push(' ');
            }
        }
        NodeKind::Element(el) => {
            let block = matches!(
                el.tag.as_str(),
                "p" | "div" | "section" | "article" | "main" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6"
                    | "li" | "tr" | "br" | "blockquote" | "pre"
            );
            if block && !out.ends_with('\n') && !out.is_empty() {
                out.push('\n');
            }
            for &c in &node.children {
                collect_readable_text(doc, c, out);
            }
            if block && !out.ends_with('\n') {
                out.push('\n');
            }
        }
        NodeKind::Document => {
            for &c in &node.children {
                collect_readable_text(doc, c, out);
            }
        }
        _ => {}
    }
}

pub fn extract_markdown(doc: &Document, base_url: &str) -> String {
    let focus = focus_node(doc);
    let base = Url::parse(base_url).ok();
    let mut raw = String::new();
    render_md(doc, focus, base.as_ref(), &mut raw);
    normalize_markdown(&raw)
}

fn render_md(doc: &Document, id: NodeId, base: Option<&Url>, out: &mut String) {
    if is_excluded(doc, id) {
        return;
    }
    let node = &doc.nodes[id as usize];
    match &node.kind {
        NodeKind::Text(t) => {
            let collapsed = t.split_whitespace().collect::<Vec<_>>().join(" ");
            if !collapsed.is_empty() {
                if !out.is_empty() && !out.ends_with([' ', '\n', '(', '[', '*']) {
                    out.push(' ');
                }
                out.push_str(&collapsed);
            }
        }
        NodeKind::Element(el) => match el.tag.as_str() {
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                let level = el.tag[1..].parse::<usize>().unwrap_or(1);
                let mut inner = String::new();
                for &c in &node.children {
                    render_md(doc, c, base, &mut inner);
                }
                let text = inner.trim();
                if !text.is_empty() {
                    out.push_str("\n\n");
                    out.push_str(&"#".repeat(level));
                    out.push(' ');
                    out.push_str(text);
                    out.push_str("\n\n");
                }
            }
            "a" => {
                let mut inner = String::new();
                for &c in &node.children {
                    render_md(doc, c, base, &mut inner);
                }
                let label = inner.trim();
                if let Some(href) = el.get_attr("href").and_then(|h| resolve_link(h, base)) {
                    if !label.is_empty() {
                        if !out.is_empty() && !out.ends_with([' ', '\n']) {
                            out.push(' ');
                        }
                        out.push_str(&format!("[{label}]({href})"));
                    }
                } else if !label.is_empty() {
                    out.push_str(label);
                }
            }
            "strong" | "b" => {
                let mut inner = String::new();
                for &c in &node.children {
                    render_md(doc, c, base, &mut inner);
                }
                let text = inner.trim();
                if !text.is_empty() {
                    out.push_str(&format!(" **{text}** "));
                }
            }
            "em" | "i" => {
                let mut inner = String::new();
                for &c in &node.children {
                    render_md(doc, c, base, &mut inner);
                }
                let text = inner.trim();
                if !text.is_empty() {
                    out.push_str(&format!(" *{text}* "));
                }
            }
            "pre" => {
                let code = doc.text_content(id);
                out.push_str("\n\n```\n");
                out.push_str(code.trim_matches('\n'));
                out.push_str("\n```\n\n");
            }
            "code" => {
                let code = doc.text_content(id).replace('\n', " ");
                out.push_str(&format!(" `{code}` "));
            }
            "li" => {
                let mut inner = String::new();
                for &c in &node.children {
                    render_md(doc, c, base, &mut inner);
                }
                let text = inner.trim();
                if !text.is_empty() {
                    out.push_str("\n- ");
                    out.push_str(text);
                }
            }
            "br" => out.push('\n'),
            "hr" => out.push_str("\n\n---\n\n"),
            "p" | "div" | "section" | "article" | "main" | "blockquote" | "ul" | "ol" | "table" | "tr" => {
                out.push_str("\n\n");
                for &c in &node.children {
                    render_md(doc, c, base, out);
                }
                out.push_str("\n\n");
            }
            _ => {
                for &c in &node.children {
                    render_md(doc, c, base, out);
                }
            }
        },
        NodeKind::Document => {
            for &c in &node.children {
                render_md(doc, c, base, out);
            }
        }
        _ => {}
    }
}

fn resolve_link(href: &str, base: Option<&Url>) -> Option<String> {
    let trimmed = href.trim();
    if trimmed.is_empty() {
        return None;
    }
    let resolved = match base {
        Some(b) => b.join(trimmed).ok()?,
        None => Url::parse(trimmed).ok()?,
    };
    if matches!(resolved.scheme(), "http" | "https" | "mailto") {
        Some(resolved.to_string())
    } else {
        None
    }
}

fn normalize_markdown(raw: &str) -> String {
    let mut lines = Vec::new();
    let mut blank_run = 0usize;
    for line in raw.lines() {
        let t = line.trim();
        if t.is_empty() {
            blank_run += 1;
            if blank_run <= 1 && !lines.is_empty() {
                lines.push(String::new());
            }
        } else {
            blank_run = 0;
            lines.push(t.to_string());
        }
    }
    while lines.last().map(|l| l.is_empty()).unwrap_or(false) {
        lines.pop();
    }
    lines.join("\n")
}

pub fn extract_selectors(
    doc: &Document,
    selectors: &HashMap<String, String>,
) -> Result<HashMap<String, Option<String>>, String> {
    let mut out = HashMap::new();
    for (field, sel) in selectors {
        let matches = query_selector_all(doc, doc.root, sel)?;
        let val = matches.first().map(|&nid| {
            doc.text_content(nid)
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        });
        out.insert(field.clone(), val);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_markdown_and_detects_challenges() {
        let doc = Document::parse_html(
            "<html><head><title>Kit</title></head><body><nav>Menu</nav><main><h1>Lumen Field Kit</h1><p>Compact tool <a href=\"/buy\">Order</a></p></main></body></html>",
            "https://example.com/",
        );
        let md = extract_markdown(&doc, "https://example.com/");
        assert!(md.contains("# Lumen Field Kit"));
        assert!(md.contains("[Order](https://example.com/buy)"));
        assert!(!md.contains("Menu"));

        let mut h = HashMap::new();
        h.insert("cf-mitigated".into(), "challenge".into());
        assert_eq!(detect_challenge(403, &h, "Just a moment...", "", ""), Some("cloudflare"));
        assert_eq!(detect_challenge(200, &HashMap::new(), "Docs", "<main>Hello</main>", "Hello"), None);
    }
}
