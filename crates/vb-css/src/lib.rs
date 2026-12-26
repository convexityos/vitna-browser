//! CSS parser, selector matcher, cascade, and lazy computed styles over `vb-dom`.

use std::collections::HashMap;
use vb_dom::{Document, ElementData, NodeId, NodeKind};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Color {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Color {
    pub const TRANSPARENT: Color = Color { r: 0, g: 0, b: 0, a: 0 };
    pub const BLACK: Color = Color { r: 17, g: 24, b: 39, a: 255 };
    pub const WHITE: Color = Color { r: 255, g: 255, b: 255, a: 255 };
    pub const LINK_BLUE: Color = Color { r: 29, g: 78, b: 216, a: 255 };
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Display {
    Block,
    Inline,
    InlineBlock,
    Flex,
    Grid,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlexDirection {
    Row,
    Column,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Dimension {
    Auto,
    Px(f32),
    Percent(f32),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Edges {
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
    pub left: f32,
}

impl Edges {
    pub const ZERO: Edges = Edges { top: 0.0, right: 0.0, bottom: 0.0, left: 0.0 };
    pub fn all(v: f32) -> Self {
        Self { top: v, right: v, bottom: v, left: v }
    }
}

#[derive(Debug, Clone)]
pub struct ComputedStyle {
    pub display: Display,
    pub visible: bool,
    pub flex_direction: FlexDirection,
    pub width: Dimension,
    pub height: Dimension,
    pub min_width: Dimension,
    pub min_height: Dimension,
    pub margin: Edges,
    pub padding: Edges,
    pub border_width: f32,
    pub border_color: Color,
    pub border_radius: f32,
    pub gap: f32,
    pub color: Color,
    pub background_color: Color,
    pub font_size: f32,
    pub font_bold: bool,
    pub line_height: f32,
    pub opacity: f32,
}

impl Default for ComputedStyle {
    fn default() -> Self {
        Self {
            display: Display::Inline,
            visible: true,
            flex_direction: FlexDirection::Row,
            width: Dimension::Auto,
            height: Dimension::Auto,
            min_width: Dimension::Auto,
            min_height: Dimension::Auto,
            margin: Edges::ZERO,
            padding: Edges::ZERO,
            border_width: 0.0,
            border_color: Color::TRANSPARENT,
            border_radius: 0.0,
            gap: 0.0,
            color: Color::BLACK,
            background_color: Color::TRANSPARENT,
            font_size: 16.0,
            font_bold: false,
            line_height: 1.4,
            opacity: 1.0,
        }
    }
}

#[derive(Debug, Clone)]
pub struct CssRule {
    pub selector_text: String,
    pub declarations: Vec<(String, String)>,
    pub order: usize,
}

#[derive(Debug, Clone, Default)]
pub struct Stylesheet {
    pub rules: Vec<CssRule>,
}

impl Stylesheet {
    pub fn parse(css: &str) -> Self {
        let stripped = strip_comments(css);
        let mut rules = Vec::new();
        let mut order = 0usize;
        parse_blocks(&stripped, &mut rules, &mut order);
        Self { rules }
    }
}

fn strip_comments(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
        } else {
            let ch = input[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn parse_blocks(input: &str, rules: &mut Vec<CssRule>, order: &mut usize) {
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let start = i;
        while i < bytes.len() && bytes[i] != b'{' && bytes[i] != b';' {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        if bytes[i] == b';' {
            i += 1;
            continue;
        }
        let prelude = input[start..i].trim();
        i += 1; // skip '{'
        let body_start = i;
        let mut depth = 1usize;
        while i < bytes.len() && depth > 0 {
            if bytes[i] == b'{' {
                depth += 1;
            } else if bytes[i] == b'}' {
                depth -= 1;
            }
            i += 1;
        }
        let body_end = if depth == 0 { i - 1 } else { i };
        let body = &input[body_start..body_end];
        if prelude.starts_with('@') {
            let lower = prelude.to_ascii_lowercase();
            if lower.starts_with("@media") && !lower.contains("print") {
                parse_blocks(body, rules, order);
            }
            continue;
        }
        let declarations = parse_declarations(body);
        if !declarations.is_empty() {
            for part in prelude.split(',') {
                let sel = part.trim();
                if !sel.is_empty() {
                    *order += 1;
                    rules.push(CssRule {
                        selector_text: sel.to_string(),
                        declarations: declarations.clone(),
                        order: *order,
                    });
                }
            }
        }
    }
}

pub fn parse_declarations(input: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for item in input.split(';') {
        let item = item.trim();
        if let Some((prop, val)) = item.split_once(':') {
            let prop = prop.trim().to_ascii_lowercase();
            let val = val.trim().trim_end_matches("!important").trim().to_string();
            if !prop.is_empty() && !val.is_empty() {
                out.push((prop, val));
            }
        }
    }
    out
}

/// Validates and executes a CSS selector list against `doc` starting from `scope`.
pub fn query_selector_all(doc: &Document, scope: NodeId, selector: &str) -> Result<Vec<NodeId>, String> {
    let parsed = parse_selector_list(selector)?;
    let mut out = Vec::new();
    for nid in doc.descendants(scope) {
        if matches!(&doc.nodes[nid as usize].kind, NodeKind::Element(_)) {
            if parsed.iter().any(|complex| matches_complex(doc, nid, complex)) {
                out.push(nid);
            }
        }
    }
    Ok(out)
}

pub fn query_selector(doc: &Document, scope: NodeId, selector: &str) -> Result<Option<NodeId>, String> {
    let parsed = parse_selector_list(selector)?;
    for nid in doc.descendants(scope) {
        if matches!(&doc.nodes[nid as usize].kind, NodeKind::Element(_)) {
            if parsed.iter().any(|complex| matches_complex(doc, nid, complex)) {
                return Ok(Some(nid));
            }
        }
    }
    Ok(None)
}

pub fn element_matches(doc: &Document, node_id: NodeId, selector: &str) -> Result<bool, String> {
    let parsed = parse_selector_list(selector)?;
    Ok(parsed.iter().any(|complex| matches_complex(doc, node_id, complex)))
}

#[derive(Debug, Clone)]
enum Combinator {
    Descendant,
    Child,
    AdjacentSibling,
    GeneralSibling,
}

#[derive(Debug, Clone)]
enum AttrOp {
    Exists,
    Exact(String),
    Prefix(String),
    Suffix(String),
    Contains(String),
    Word(String),
}

#[derive(Debug, Clone)]
enum Pseudo {
    FirstChild,
    LastChild,
    NthChild(usize),
    Empty,
    Not(Box<CompoundSelector>),
}

#[derive(Debug, Clone, Default)]
struct CompoundSelector {
    tag: Option<String>,
    id: Option<String>,
    classes: Vec<String>,
    attrs: Vec<(String, AttrOp)>,
    pseudos: Vec<Pseudo>,
}

#[derive(Debug, Clone)]
struct ComplexSelector {
    head: CompoundSelector,
    /// Pairs of (combinator leading into next compound, compound) from left to right.
    steps: Vec<(Combinator, CompoundSelector)>,
}

fn parse_selector_list(raw: &str) -> Result<Vec<ComplexSelector>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("empty selector".into());
    }
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut paren = 0i32;
    let mut bracket = 0i32;
    let mut quote: Option<char> = None;
    for (idx, ch) in trimmed.char_indices() {
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            }
            continue;
        }
        match ch {
            '"' | '\'' => quote = Some(ch),
            '(' => paren += 1,
            ')' => paren -= 1,
            '[' => bracket += 1,
            ']' => bracket -= 1,
            ',' if paren == 0 && bracket == 0 => {
                parts.push(&trimmed[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }
    if paren != 0 || bracket != 0 || quote.is_some() {
        return Err("unbalanced selector delimiters".into());
    }
    parts.push(&trimmed[start..]);

    let mut list = Vec::new();
    for part in parts {
        let p = part.trim();
        if p.is_empty() {
            return Err("empty selector in list".into());
        }
        list.push(parse_complex(p)?);
    }
    Ok(list)
}

fn parse_complex(input: &str) -> Result<ComplexSelector, String> {
    let mut tokens: Vec<String> = Vec::new();
    let mut comb: Vec<Combinator> = Vec::new();
    let mut cur = String::new();
    let mut paren = 0i32;
    let mut bracket = 0i32;
    let mut quote: Option<char> = None;
    let mut pending_ws = false;

    for ch in input.chars() {
        if let Some(q) = quote {
            cur.push(ch);
            if ch == q {
                quote = None;
            }
            continue;
        }
        match ch {
            '"' | '\'' => {
                if pending_ws && !cur.is_empty() {
                    tokens.push(std::mem::take(&mut cur));
                    comb.push(Combinator::Descendant);
                }
                pending_ws = false;
                quote = Some(ch);
                cur.push(ch);
            }
            '(' => {
                paren += 1;
                cur.push(ch);
            }
            ')' => {
                paren -= 1;
                cur.push(ch);
            }
            '[' => {
                if pending_ws && !cur.is_empty() {
                    tokens.push(std::mem::take(&mut cur));
                    comb.push(Combinator::Descendant);
                }
                pending_ws = false;
                bracket += 1;
                cur.push(ch);
            }
            ']' => {
                bracket -= 1;
                cur.push(ch);
            }
            '>' | '+' | '~' if paren == 0 && bracket == 0 => {
                pending_ws = false;
                if !cur.is_empty() {
                    tokens.push(std::mem::take(&mut cur));
                }
                if tokens.len() <= comb.len() {
                    return Err("unexpected combinator".into());
                }
                comb.push(match ch {
                    '>' => Combinator::Child,
                    '+' => Combinator::AdjacentSibling,
                    _ => Combinator::GeneralSibling,
                });
            }
            c if c.is_ascii_whitespace() && paren == 0 && bracket == 0 => {
                if !cur.is_empty() {
                    pending_ws = true;
                }
            }
            _ => {
                if pending_ws && !cur.is_empty() {
                    tokens.push(std::mem::take(&mut cur));
                    comb.push(Combinator::Descendant);
                }
                pending_ws = false;
                cur.push(ch);
            }
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    if tokens.is_empty() || tokens.len() != comb.len() + 1 {
        return Err(format!("invalid selector '{input}'"));
    }
    let head = parse_compound(&tokens[0])?;
    let mut steps = Vec::with_capacity(comb.len());
    for (c, tok) in comb.into_iter().zip(tokens.into_iter().skip(1)) {
        steps.push((c, parse_compound(&tok)?));
    }
    Ok(ComplexSelector { head, steps })
}

fn parse_compound(input: &str) -> Result<CompoundSelector, String> {
    let mut sel = CompoundSelector::default();
    let bytes = input.as_bytes();
    let mut i = 0usize;
    let mut matched_any = false;
    while i < bytes.len() {
        match bytes[i] {
            b'*' => {
                matched_any = true;
                i += 1;
            }
            b'#' => {
                i += 1;
                let start = i;
                while i < bytes.len() && is_ident_char(bytes[i]) {
                    i += 1;
                }
                if i == start {
                    return Err("empty #id selector".into());
                }
                sel.id = Some(input[start..i].to_string());
                matched_any = true;
            }
            b'.' => {
                i += 1;
                let start = i;
                while i < bytes.len() && is_ident_char(bytes[i]) {
                    i += 1;
                }
                if i == start {
                    return Err("empty .class selector".into());
                }
                sel.classes.push(input[start..i].to_string());
                matched_any = true;
            }
            b'[' => {
                i += 1;
                let start = i;
                let mut quote: Option<u8> = None;
                while i < bytes.len() {
                    if let Some(q) = quote {
                        if bytes[i] == q {
                            quote = None;
                        }
                    } else if bytes[i] == b'"' || bytes[i] == b'\'' {
                        quote = Some(bytes[i]);
                    } else if bytes[i] == b']' {
                        break;
                    }
                    i += 1;
                }
                if i >= bytes.len() || bytes[i] != b']' {
                    return Err("unclosed attribute selector".into());
                }
                let inner = input[start..i].trim();
                i += 1;
                sel.attrs.push(parse_attr_selector(inner)?);
                matched_any = true;
            }
            b':' => {
                i += 1;
                if i < bytes.len() && bytes[i] == b':' {
                    // Pseudo-element like ::before - skip name cleanly
                    i += 1;
                    while i < bytes.len() && is_ident_char(bytes[i]) {
                        i += 1;
                    }
                    matched_any = true;
                    continue;
                }
                let start = i;
                while i < bytes.len() && is_ident_char(bytes[i]) {
                    i += 1;
                }
                let name = input[start..i].to_ascii_lowercase();
                let arg = if i < bytes.len() && bytes[i] == b'(' {
                    i += 1;
                    let astart = i;
                    let mut depth = 1;
                    while i < bytes.len() && depth > 0 {
                        if bytes[i] == b'(' {
                            depth += 1;
                        } else if bytes[i] == b')' {
                            depth -= 1;
                        }
                        i += 1;
                    }
                    Some(input[astart..i - 1].trim().to_string())
                } else {
                    None
                };
                match name.as_str() {
                    "first-child" => sel.pseudos.push(Pseudo::FirstChild),
                    "last-child" => sel.pseudos.push(Pseudo::LastChild),
                    "empty" => sel.pseudos.push(Pseudo::Empty),
                    "nth-child" => {
                        let n = arg
                            .as_deref()
                            .and_then(|s| s.parse::<usize>().ok())
                            .ok_or_else(|| "invalid :nth-child argument".to_string())?;
                        sel.pseudos.push(Pseudo::NthChild(n));
                    }
                    "not" => {
                        let inner = arg.ok_or_else(|| ":not requires argument".to_string())?;
                        sel.pseudos.push(Pseudo::Not(Box::new(parse_compound(&inner)?)));
                    }
                    _ => {
                        // Benign dynamic pseudo-classes (:hover, :focus, :visible, :root)
                    }
                }
                matched_any = true;
            }
            c if is_ident_char(c) => {
                let start = i;
                while i < bytes.len() && is_ident_char(bytes[i]) {
                    i += 1;
                }
                sel.tag = Some(input[start..i].to_ascii_lowercase());
                matched_any = true;
            }
            _ => return Err(format!("unexpected character in selector '{input}'")),
        }
    }
    if !matched_any {
        return Err(format!("empty compound selector '{input}'"));
    }
    Ok(sel)
}

fn is_ident_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'-' || b == b'_'
}

fn parse_attr_selector(inner: &str) -> Result<(String, AttrOp), String> {
    for (op_str, kind) in [("^=", 1), ("$=", 2), ("*=", 3), ("~=", 4), ("=", 0)] {
        if let Some((k, v)) = inner.split_once(op_str) {
            let key = k.trim().to_ascii_lowercase();
            if key.is_empty() {
                return Err("empty attribute name".into());
            }
            let val = v.trim().trim_matches('"').trim_matches('\'').to_string();
            let op = match kind {
                1 => AttrOp::Prefix(val),
                2 => AttrOp::Suffix(val),
                3 => AttrOp::Contains(val),
                4 => AttrOp::Word(val),
                _ => AttrOp::Exact(val),
            };
            return Ok((key, op));
        }
    }
    let key = inner.trim().to_ascii_lowercase();
    if key.is_empty() {
        return Err("empty attribute name".into());
    }
    Ok((key, AttrOp::Exists))
}

fn matches_complex(doc: &Document, node_id: NodeId, complex: &ComplexSelector) -> bool {
    let mut chain: Vec<&CompoundSelector> = Vec::with_capacity(complex.steps.len() + 1);
    chain.push(&complex.head);
    for (_, c) in &complex.steps {
        chain.push(c);
    }
    matches_chain_rev(doc, node_id, &chain, &complex.steps, chain.len() - 1)
}

fn matches_chain_rev(
    doc: &Document,
    node_id: NodeId,
    chain: &[&CompoundSelector],
    steps: &[(Combinator, CompoundSelector)],
    idx: usize,
) -> bool {
    if !matches_compound(doc, node_id, chain[idx]) {
        return false;
    }
    if idx == 0 {
        return true;
    }
    let combinator = &steps[idx - 1].0;
    match combinator {
        Combinator::Child => {
            if let Some(pid) = doc.nodes[node_id as usize].parent {
                if matches!(doc.nodes[pid as usize].kind, NodeKind::Element(_)) {
                    return matches_chain_rev(doc, pid, chain, steps, idx - 1);
                }
            }
            false
        }
        Combinator::Descendant => {
            let mut cur = doc.nodes[node_id as usize].parent;
            while let Some(pid) = cur {
                if matches!(doc.nodes[pid as usize].kind, NodeKind::Element(_))
                    && matches_chain_rev(doc, pid, chain, steps, idx - 1)
                {
                    return true;
                }
                cur = doc.nodes[pid as usize].parent;
            }
            false
        }
        Combinator::AdjacentSibling => {
            if let Some(prev) = previous_element_sibling(doc, node_id) {
                return matches_chain_rev(doc, prev, chain, steps, idx - 1);
            }
            false
        }
        Combinator::GeneralSibling => {
            let mut cur = previous_element_sibling(doc, node_id);
            while let Some(prev) = cur {
                if matches_chain_rev(doc, prev, chain, steps, idx - 1) {
                    return true;
                }
                cur = previous_element_sibling(doc, prev);
            }
            false
        }
    }
}

fn previous_element_sibling(doc: &Document, node_id: NodeId) -> Option<NodeId> {
    let pid = doc.nodes[node_id as usize].parent?;
    let siblings = &doc.nodes[pid as usize].children;
    let pos = siblings.iter().position(|&c| c == node_id)?;
    for &cand in siblings[..pos].iter().rev() {
        if matches!(doc.nodes[cand as usize].kind, NodeKind::Element(_)) {
            return Some(cand);
        }
    }
    None
}

fn element_sibling_index(doc: &Document, node_id: NodeId) -> (usize, usize) {
    let Some(pid) = doc.nodes[node_id as usize].parent else {
        return (1, 1);
    };
    let mut index = 0usize;
    let mut total = 0usize;
    for &cid in &doc.nodes[pid as usize].children {
        if matches!(doc.nodes[cid as usize].kind, NodeKind::Element(_)) {
            total += 1;
            if cid == node_id {
                index = total;
            }
        }
    }
    (index, total)
}

fn matches_compound(doc: &Document, node_id: NodeId, sel: &CompoundSelector) -> bool {
    let NodeKind::Element(el) = &doc.nodes[node_id as usize].kind else {
        return false;
    };
    if let Some(tag) = &sel.tag {
        if !el.tag.eq_ignore_ascii_case(tag) {
            return false;
        }
    }
    if let Some(id) = &sel.id {
        if el.id() != Some(id.as_str()) {
            return false;
        }
    }
    for cls in &sel.classes {
        if !el.has_class(cls) {
            return false;
        }
    }
    for (attr, op) in &sel.attrs {
        let val = el.get_attr(attr);
        let ok = match (val, op) {
            (Some(_), AttrOp::Exists) => true,
            (Some(v), AttrOp::Exact(t)) => v == t,
            (Some(v), AttrOp::Prefix(t)) => !t.is_empty() && v.starts_with(t.as_str()),
            (Some(v), AttrOp::Suffix(t)) => !t.is_empty() && v.ends_with(t.as_str()),
            (Some(v), AttrOp::Contains(t)) => !t.is_empty() && v.contains(t.as_str()),
            (Some(v), AttrOp::Word(t)) => v.split_ascii_whitespace().any(|w| w == t),
            _ => false,
        };
        if !ok {
            return false;
        }
    }
    for pseudo in &sel.pseudos {
        match pseudo {
            Pseudo::FirstChild => {
                if element_sibling_index(doc, node_id).0 != 1 {
                    return false;
                }
            }
            Pseudo::LastChild => {
                let (idx, total) = element_sibling_index(doc, node_id);
                if idx == 0 || idx != total {
                    return false;
                }
            }
            Pseudo::NthChild(n) => {
                if element_sibling_index(doc, node_id).0 != *n {
                    return false;
                }
            }
            Pseudo::Empty => {
                if !doc.nodes[node_id as usize].children.is_empty() {
                    return false;
                }
            }
            Pseudo::Not(inner) => {
                if matches_compound(doc, node_id, inner) {
                    return false;
                }
            }
        }
    }
    true
}

fn specificity(complex: &ComplexSelector) -> (usize, usize, usize) {
    let mut a = 0;
    let mut b = 0;
    let mut c = 0;
    let mut tally = |comp: &CompoundSelector| {
        if comp.id.is_some() {
            a += 1;
        }
        b += comp.classes.len() + comp.attrs.len() + comp.pseudos.len();
        if comp.tag.is_some() {
            c += 1;
        }
    };
    tally(&complex.head);
    for (_, comp) in &complex.steps {
        tally(comp);
    }
    (a, b, c)
}

/// Computes lazy resolved styles for every element in `doc`.
pub fn compute_styles(doc: &Document, stylesheets: &[Stylesheet]) -> HashMap<NodeId, ComputedStyle> {
    let mut parsed_rules: Vec<(ComplexSelector, (usize, usize, usize), usize, &[(String, String)])> = Vec::new();
    for sheet in stylesheets {
        for rule in &sheet.rules {
            if let Ok(complex) = parse_complex(&rule.selector_text) {
                let spec = specificity(&complex);
                parsed_rules.push((complex, spec, rule.order, &rule.declarations));
            }
        }
    }

    let mut styles: HashMap<NodeId, ComputedStyle> = HashMap::new();
    let root_style = ComputedStyle {
        display: Display::Block,
        background_color: Color::WHITE,
        ..ComputedStyle::default()
    };
    styles.insert(doc.root, root_style.clone());
    compute_node(doc, doc.root, &root_style, &parsed_rules, &mut styles);
    styles
}

fn compute_node(
    doc: &Document,
    id: NodeId,
    parent_style: &ComputedStyle,
    rules: &[(ComplexSelector, (usize, usize, usize), usize, &[(String, String)])],
    out: &mut HashMap<NodeId, ComputedStyle>,
) {
    let children = doc.nodes[id as usize].children.clone();
    for child in children {
        let style = match &doc.nodes[child as usize].kind {
            NodeKind::Element(el) => {
                let mut st = default_ua_style(el, parent_style);
                let mut matched: Vec<((usize, usize, usize), usize, &[(String, String)])> = Vec::new();
                for (complex, spec, order, decls) in rules {
                    if matches_complex(doc, child, complex) {
                        matched.push((*spec, *order, *decls));
                    }
                }
                matched.sort_by_key(|(spec, order, _)| (*spec, *order));
                for (_, _, decls) in matched {
                    apply_declarations(&mut st, decls);
                }
                if let Some(inline) = el.get_attr("style") {
                    let decls = parse_declarations(inline);
                    apply_declarations(&mut st, &decls);
                }
                if el.get_attr("hidden").is_some() {
                    st.display = Display::None;
                }
                st
            }
            _ => parent_style.clone(),
        };
        out.insert(child, style.clone());
        compute_node(doc, child, &style, rules, out);
    }
}

fn default_ua_style(el: &ElementData, parent: &ComputedStyle) -> ComputedStyle {
    let mut st = ComputedStyle {
        color: parent.color,
        font_size: parent.font_size,
        font_bold: parent.font_bold,
        line_height: parent.line_height,
        visible: parent.visible,
        ..ComputedStyle::default()
    };
    match el.tag.as_str() {
        "head" | "script" | "style" | "meta" | "link" | "title" | "template" | "noscript" => {
            st.display = Display::None;
        }
        "html" | "body" => {
            st.display = Display::Block;
            if el.tag == "body" {
                st.margin = Edges::all(8.0);
                st.background_color = Color::WHITE;
            }
        }
        "main" | "section" | "article" | "header" | "footer" | "nav" | "aside" | "div"
        | "form" | "blockquote" | "pre" | "figure" | "figcaption" | "table" | "thead" | "tbody" | "tr" => {
            st.display = Display::Block;
        }
        "p" => {
            st.display = Display::Block;
            st.margin = Edges { top: 8.0, right: 0.0, bottom: 8.0, left: 0.0 };
        }
        "ul" | "ol" => {
            st.display = Display::Block;
            st.margin = Edges { top: 8.0, right: 0.0, bottom: 8.0, left: 0.0 };
            st.padding = Edges { top: 0.0, right: 0.0, bottom: 0.0, left: 24.0 };
        }
        "li" => {
            st.display = Display::Block;
            st.margin = Edges { top: 2.0, right: 0.0, bottom: 2.0, left: 0.0 };
        }
        "h1" => {
            st.display = Display::Block;
            st.font_size = 32.0;
            st.font_bold = true;
            st.margin = Edges { top: 12.0, right: 0.0, bottom: 12.0, left: 0.0 };
        }
        "h2" => {
            st.display = Display::Block;
            st.font_size = 24.0;
            st.font_bold = true;
            st.margin = Edges { top: 10.0, right: 0.0, bottom: 10.0, left: 0.0 };
        }
        "h3" => {
            st.display = Display::Block;
            st.font_size = 20.0;
            st.font_bold = true;
            st.margin = Edges { top: 8.0, right: 0.0, bottom: 8.0, left: 0.0 };
        }
        "h4" | "h5" | "h6" => {
            st.display = Display::Block;
            st.font_size = 16.0;
            st.font_bold = true;
            st.margin = Edges { top: 6.0, right: 0.0, bottom: 6.0, left: 0.0 };
        }
        "a" => {
            st.color = Color::LINK_BLUE;
        }
        "strong" | "b" | "th" => {
            st.font_bold = true;
        }
        "hr" => {
            st.display = Display::Block;
            st.height = Dimension::Px(1.0);
            st.background_color = Color { r: 203, g: 213, b: 225, a: 255 };
            st.margin = Edges { top: 8.0, right: 0.0, bottom: 8.0, left: 0.0 };
        }
        _ => {}
    }
    st
}

fn apply_declarations(st: &mut ComputedStyle, decls: &[(String, String)]) {
    for (prop, val) in decls {
        let lower = val.to_ascii_lowercase();
        match prop.as_str() {
            "display" => {
                st.display = match lower.as_str() {
                    "none" => Display::None,
                    "block" => Display::Block,
                    "inline" => Display::Inline,
                    "inline-block" => Display::InlineBlock,
                    "flex" | "inline-flex" => Display::Flex,
                    "grid" | "inline-grid" => Display::Grid,
                    _ => st.display,
                };
            }
            "visibility" => {
                st.visible = lower != "hidden" && lower != "collapse";
            }
            "flex-direction" => {
                st.flex_direction = if lower.starts_with("column") {
                    FlexDirection::Column
                } else {
                    FlexDirection::Row
                };
            }
            "width" => st.width = parse_dim(&lower),
            "height" => st.height = parse_dim(&lower),
            "min-width" => st.min_width = parse_dim(&lower),
            "min-height" => st.min_height = parse_dim(&lower),
            "margin" => st.margin = parse_edges(&lower),
            "margin-top" => st.margin.top = parse_px(&lower).unwrap_or(st.margin.top),
            "margin-right" => st.margin.right = parse_px(&lower).unwrap_or(st.margin.right),
            "margin-bottom" => st.margin.bottom = parse_px(&lower).unwrap_or(st.margin.bottom),
            "margin-left" => st.margin.left = parse_px(&lower).unwrap_or(st.margin.left),
            "padding" => st.padding = parse_edges(&lower),
            "padding-top" => st.padding.top = parse_px(&lower).unwrap_or(st.padding.top),
            "padding-right" => st.padding.right = parse_px(&lower).unwrap_or(st.padding.right),
            "padding-bottom" => st.padding.bottom = parse_px(&lower).unwrap_or(st.padding.bottom),
            "padding-left" => st.padding.left = parse_px(&lower).unwrap_or(st.padding.left),
            "gap" => st.gap = parse_px(&lower).unwrap_or(st.gap),
            "border-radius" => st.border_radius = parse_px(&lower).unwrap_or(st.border_radius),
            "border" => {
                for tok in lower.split_ascii_whitespace() {
                    if let Some(px) = parse_px(tok) {
                        st.border_width = px;
                    } else if let Some(c) = parse_color(tok) {
                        st.border_color = c;
                    }
                }
            }
            "color" => {
                if let Some(c) = parse_color(&lower) {
                    st.color = c;
                }
            }
            "background" | "background-color" => {
                for tok in lower.split_ascii_whitespace() {
                    if let Some(c) = parse_color(tok) {
                        st.background_color = c;
                        break;
                    }
                }
            }
            "font-size" => {
                if let Some(px) = parse_px(&lower) {
                    st.font_size = px.clamp(6.0, 96.0);
                }
            }
            "font-weight" => {
                st.font_bold = lower == "bold" || lower.parse::<u32>().map(|w| w >= 600).unwrap_or(false);
            }
            "opacity" => {
                if let Ok(v) = lower.parse::<f32>() {
                    st.opacity = v.clamp(0.0, 1.0);
                }
            }
            _ => {}
        }
    }
}

fn parse_px(val: &str) -> Option<f32> {
    let v = val.trim();
    if v == "0" {
        return Some(0.0);
    }
    if let Some(s) = v.strip_suffix("px") {
        return s.trim().parse::<f32>().ok();
    }
    if let Some(s) = v.strip_suffix("rem").or_else(|| v.strip_suffix("em")) {
        return s.trim().parse::<f32>().ok().map(|n| n * 16.0);
    }
    None
}

fn parse_dim(val: &str) -> Dimension {
    let v = val.trim();
    if v == "auto" {
        return Dimension::Auto;
    }
    if let Some(p) = v.strip_suffix('%').and_then(|s| s.trim().parse::<f32>().ok()) {
        return Dimension::Percent(p);
    }
    if let Some(px) = parse_px(v) {
        return Dimension::Px(px);
    }
    Dimension::Auto
}

fn parse_edges(val: &str) -> Edges {
    let nums: Vec<f32> = val
        .split_ascii_whitespace()
        .filter_map(parse_px)
        .collect();
    match nums.as_slice() {
        [a] => Edges::all(*a),
        [v, h] => Edges { top: *v, right: *h, bottom: *v, left: *h },
        [t, h, b] => Edges { top: *t, right: *h, bottom: *b, left: *h },
        [t, r, b, l, ..] => Edges { top: *t, right: *r, bottom: *b, left: *l },
        _ => Edges::ZERO,
    }
}

pub fn parse_color(val: &str) -> Option<Color> {
    let v = val.trim();
    if let Some(hex) = v.strip_prefix('#') {
        let bytes = hex.as_bytes();
        return match bytes.len() {
            3 => Some(Color {
                r: u8::from_str_radix(&hex[0..1], 16).ok()? * 17,
                g: u8::from_str_radix(&hex[1..2], 16).ok()? * 17,
                b: u8::from_str_radix(&hex[2..3], 16).ok()? * 17,
                a: 255,
            }),
            6 => Some(Color {
                r: u8::from_str_radix(&hex[0..2], 16).ok()?,
                g: u8::from_str_radix(&hex[2..4], 16).ok()?,
                b: u8::from_str_radix(&hex[4..6], 16).ok()?,
                a: 255,
            }),
            8 => Some(Color {
                r: u8::from_str_radix(&hex[0..2], 16).ok()?,
                g: u8::from_str_radix(&hex[2..4], 16).ok()?,
                b: u8::from_str_radix(&hex[4..6], 16).ok()?,
                a: u8::from_str_radix(&hex[6..8], 16).ok()?,
            }),
            _ => None,
        };
    }
    if let Some(inner) = v.strip_prefix("rgb(").or_else(|| v.strip_prefix("rgba(")).and_then(|s| s.strip_suffix(')')) {
        let parts: Vec<&str> = inner.split(',').map(|p| p.trim()).collect();
        if parts.len() >= 3 {
            let r = parts[0].parse::<u8>().ok()?;
            let g = parts[1].parse::<u8>().ok()?;
            let b = parts[2].parse::<u8>().ok()?;
            let a = if parts.len() >= 4 {
                (parts[3].parse::<f32>().ok()?.clamp(0.0, 1.0) * 255.0) as u8
            } else {
                255
            };
            return Some(Color { r, g, b, a });
        }
    }
    match v {
        "white" => Some(Color::WHITE),
        "black" => Some(Color { r: 0, g: 0, b: 0, a: 255 }),
        "red" => Some(Color { r: 220, g: 38, b: 38, a: 255 }),
        "green" => Some(Color { r: 22, g: 163, b: 74, a: 255 }),
        "blue" => Some(Color { r: 37, g: 99, b: 235, a: 255 }),
        "gray" | "grey" => Some(Color { r: 107, g: 114, b: 128, a: 255 }),
        "transparent" => Some(Color::TRANSPARENT),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selector_queries_support_ids_classes_attrs_and_combinators() {
        let doc = Document::parse_html(
            r#"<html><body><main id="app"><ul class="items"><li data-sku="a">One</li><li data-sku="b" class="featured">Two</li></ul></main></body></html>"#,
            "https://example.com/",
        );
        let featured = query_selector(&doc, doc.root, "#app > ul.items li.featured[data-sku=\"b\"]").unwrap();
        assert!(featured.is_some());
        assert_eq!(doc.text_content(featured.unwrap()), "Two");
        let second = query_selector(&doc, doc.root, "li:nth-child(2)").unwrap();
        assert_eq!(second, featured);
        assert!(query_selector(&doc, doc.root, "div[unclosed").is_err());
    }
}
