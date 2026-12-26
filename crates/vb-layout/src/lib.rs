//! Lazy Taffy-based Flexbox/Block/Grid layout engine over `vb-dom` and `vb-css`.
//! Only executed when a screenshot, PDF, or geometry query (`getBoundingClientRect`) is requested.

use std::collections::HashMap;
use taffy::prelude::*;
use vb_css::{ComputedStyle, Dimension as CssDim, Display as CssDisplay, FlexDirection as CssFlexDir};
use vb_dom::{Document, NodeId, NodeKind};

#[derive(Debug, Clone, Copy, Default)]
pub struct LayoutRect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

#[derive(Debug, Clone)]
pub struct LayoutTree {
    pub viewport_width: f32,
    pub viewport_height: f32,
    pub content_width: f32,
    pub content_height: f32,
    pub rects: HashMap<NodeId, LayoutRect>,
}

pub fn compute_layout(
    doc: &Document,
    styles: &HashMap<NodeId, ComputedStyle>,
    viewport_width: u32,
    viewport_height: u32,
) -> LayoutTree {
    let vw = viewport_width.max(1) as f32;
    let vh = viewport_height.max(1) as f32;
    let mut taffy: TaffyTree<NodeId> = TaffyTree::new();
    let mut dom_to_taffy: HashMap<NodeId, taffy::NodeId> = HashMap::new();

    let start_node = doc.body().or_else(|| doc.document_element()).unwrap_or(doc.root);
    let root_taffy = build_taffy_node(doc, styles, start_node, vw, &mut taffy, &mut dom_to_taffy);

    if let Some(root_tid) = root_taffy {
        let _ = taffy.compute_layout(
            root_tid,
            Size {
                width: AvailableSpace::Definite(vw),
                height: AvailableSpace::MaxContent,
            },
        );
    }

    let mut rects = HashMap::new();
    let mut max_w = vw;
    let mut max_h = vh;

    if let Some(root_tid) = root_taffy {
        collect_rects(&taffy, root_tid, 0.0, 0.0, &mut rects, &mut max_w, &mut max_h);
    }

    LayoutTree {
        viewport_width: vw,
        viewport_height: vh,
        content_width: max_w.ceil(),
        content_height: max_h.ceil(),
        rects,
    }
}

fn build_taffy_node(
    doc: &Document,
    styles: &HashMap<NodeId, ComputedStyle>,
    dom_id: NodeId,
    available_w: f32,
    taffy: &mut TaffyTree<NodeId>,
    map: &mut HashMap<NodeId, taffy::NodeId>,
) -> Option<taffy::NodeId> {
    let style = styles.get(&dom_id).cloned().unwrap_or_default();
    if style.display == CssDisplay::None {
        return None;
    }

    let node = &doc.nodes[dom_id as usize];
    match &node.kind {
        NodeKind::Text(raw) => {
            let trimmed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
            if trimmed.is_empty() {
                return None;
            }
            let char_w = (style.font_size * 0.56).max(4.0);
            let line_h = (style.font_size * style.line_height).max(12.0);
            let max_chars = ((available_w - 16.0).max(char_w) / char_w).floor().max(1.0) as usize;
            let lines = trimmed.chars().count().div_ceil(max_chars).max(1);
            let w = (trimmed.chars().count().min(max_chars) as f32 * char_w).min(available_w);
            let h = lines as f32 * line_h;

            let tstyle = Style {
                size: Size {
                    width: Dimension::Length(w),
                    height: Dimension::Length(h),
                },
                ..Default::default()
            };
            let tid = taffy.new_leaf_with_context(tstyle, dom_id).ok()?;
            map.insert(dom_id, tid);
            Some(tid)
        }
        NodeKind::Element(_) | NodeKind::Document => {
            let mut tstyle = to_taffy_style(&style);
            let child_avail = match style.width {
                CssDim::Px(px) => px.max(32.0),
                CssDim::Percent(pct) => (available_w * pct / 100.0).max(32.0),
                CssDim::Auto => (available_w - style.padding.left - style.padding.right - style.margin.left - style.margin.right).max(32.0),
            };
            let mut child_tids = Vec::new();
            for &cid in &node.children {
                if let Some(ctid) = build_taffy_node(doc, styles, cid, child_avail, taffy, map) {
                    child_tids.push(ctid);
                }
            }
            if matches!(style.display, CssDisplay::Block | CssDisplay::Inline | CssDisplay::InlineBlock) {
                tstyle.display = taffy::Display::Flex;
                tstyle.flex_direction = taffy::FlexDirection::Column;
            }
            let tid = taffy.new_with_children(tstyle, &child_tids).ok()?;
            let _ = taffy.set_node_context(tid, Some(dom_id));
            map.insert(dom_id, tid);
            Some(tid)
        }
        _ => None,
    }
}

fn to_taffy_style(st: &ComputedStyle) -> Style {
    let mut s = Style::default();
    s.display = match st.display {
        CssDisplay::None => taffy::Display::None,
        CssDisplay::Flex => taffy::Display::Flex,
        CssDisplay::Grid => taffy::Display::Grid,
        _ => taffy::Display::Block,
    };
    s.flex_direction = match st.flex_direction {
        CssFlexDir::Row => taffy::FlexDirection::Row,
        CssFlexDir::Column => taffy::FlexDirection::Column,
    };
    s.size = Size {
        width: to_taffy_dim(st.width),
        height: to_taffy_dim(st.height),
    };
    s.min_size = Size {
        width: to_taffy_dim(st.min_width),
        height: to_taffy_dim(st.min_height),
    };
    s.margin = Rect {
        top: LengthPercentageAuto::Length(st.margin.top),
        right: LengthPercentageAuto::Length(st.margin.right),
        bottom: LengthPercentageAuto::Length(st.margin.bottom),
        left: LengthPercentageAuto::Length(st.margin.left),
    };
    s.padding = Rect {
        top: LengthPercentage::Length(st.padding.top),
        right: LengthPercentage::Length(st.padding.right),
        bottom: LengthPercentage::Length(st.padding.bottom),
        left: LengthPercentage::Length(st.padding.left),
    };
    if st.gap > 0.0 {
        s.gap = Size {
            width: LengthPercentage::Length(st.gap),
            height: LengthPercentage::Length(st.gap),
        };
    }
    s
}

fn to_taffy_dim(d: CssDim) -> Dimension {
    match d {
        CssDim::Auto => Dimension::Auto,
        CssDim::Px(v) => Dimension::Length(v),
        CssDim::Percent(p) => Dimension::Percent(p / 100.0),
    }
}

fn collect_rects(
    taffy: &TaffyTree<NodeId>,
    tid: taffy::NodeId,
    ox: f32,
    oy: f32,
    out: &mut HashMap<NodeId, LayoutRect>,
    max_w: &mut f32,
    max_h: &mut f32,
) {
    let Ok(layout) = taffy.layout(tid) else {
        return;
    };
    let x = ox + layout.location.x;
    let y = oy + layout.location.y;
    let w = layout.size.width;
    let h = layout.size.height;
    *max_w = max_w.max(x + w);
    *max_h = max_h.max(y + h);

    if let Some(&dom_id) = taffy.get_node_context(tid) {
        out.insert(dom_id, LayoutRect { x, y, width: w, height: h });
    }
    if let Ok(children) = taffy.children(tid) {
        for c in children {
            collect_rects(taffy, c, x, y, out, max_w, max_h);
        }
    }
}
