//! Pure-Rust 2D software rasterizer (tiny-skia) and compact PDF 1.4 emitter.
//! Renders boxes, borders, backgrounds, and crisp vector/bitmap text into
//! valid PNG, JPEG, and PDF artifacts with zero system/Chromium dependencies.

use jpeg_encoder::{ColorType, Encoder as JpegEncoder};
use std::collections::HashMap;
use tiny_skia::{Color as SkiaColor, Paint, PathBuilder, Pixmap, Rect, Stroke, Transform};
use vb_css::{Color, ComputedStyle, Display};
use vb_dom::{Document, NodeId, NodeKind};
use vb_layout::{LayoutRect, LayoutTree};

pub const MAX_RASTER_DIM: u32 = 16_384;
pub const MAX_RASTER_PIXELS: u64 = 32 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageFormat {
    Png,
    Jpeg,
}

pub fn render_image(
    doc: &Document,
    styles: &HashMap<NodeId, ComputedStyle>,
    layout: &LayoutTree,
    width: u32,
    height: u32,
    full_page: bool,
    format: ImageFormat,
) -> Result<Vec<u8>, String> {
    let target_w = width.clamp(1, MAX_RASTER_DIM);
    let target_h = if full_page {
        (layout.content_height.ceil() as u32).max(height).min(MAX_RASTER_DIM)
    } else {
        height.clamp(1, MAX_RASTER_DIM)
    };
    if (target_w as u64) * (target_h as u64) > MAX_RASTER_PIXELS {
        return Err("artifact_too_large".into());
    }

    let mut pixmap = Pixmap::new(target_w, target_h).ok_or_else(|| "artifact_too_large".to_string())?;
    let bg = doc
        .body()
        .and_then(|b| styles.get(&b))
        .filter(|s| s.background_color.a > 0)
        .map(|s| s.background_color)
        .unwrap_or(Color::WHITE);
    pixmap.fill(SkiaColor::from_rgba8(bg.r, bg.g, bg.b, 255));

    let root = doc.body().or_else(|| doc.document_element()).unwrap_or(doc.root);
    paint_node(doc, styles, layout, root, &mut pixmap);

    match format {
        ImageFormat::Png => encode_png(&pixmap),
        ImageFormat::Jpeg => encode_jpeg(&pixmap, 85),
    }
}

fn paint_node(
    doc: &Document,
    styles: &HashMap<NodeId, ComputedStyle>,
    layout: &LayoutTree,
    id: NodeId,
    pixmap: &mut Pixmap,
) {
    let style = styles.get(&id).cloned().unwrap_or_default();
    if style.display == Display::None || !style.visible || style.opacity <= 0.01 {
        return;
    }

    if let Some(&rect) = layout.rects.get(&id) {
        match &doc.nodes[id as usize].kind {
            NodeKind::Element(_) => {
                if style.background_color.a > 0 && rect.width > 0.0 && rect.height > 0.0 {
                    fill_rect(pixmap, rect, style.background_color, style.opacity);
                }
                if style.border_width > 0.0 && style.border_color.a > 0 && rect.width > 0.0 && rect.height > 0.0 {
                    stroke_rect(pixmap, rect, style.border_color, style.border_width);
                }
            }
            NodeKind::Text(raw) => {
                let text = raw.split_whitespace().collect::<Vec<_>>().join(" ");
                if !text.is_empty() {
                    draw_text_block(pixmap, &text, rect, &style);
                }
            }
            _ => {}
        }
    }

    for &child in &doc.nodes[id as usize].children {
        paint_node(doc, styles, layout, child, pixmap);
    }
}

fn fill_rect(pixmap: &mut Pixmap, r: LayoutRect, color: Color, opacity: f32) {
    let Some(sk_rect) = Rect::from_xywh(r.x, r.y, r.width, r.height) else {
        return;
    };
    let mut paint = Paint::default();
    let alpha = ((color.a as f32) * opacity).clamp(0.0, 255.0) as u8;
    paint.set_color_rgba8(color.r, color.g, color.b, alpha);
    pixmap.fill_rect(sk_rect, &paint, Transform::identity(), None);
}

fn stroke_rect(pixmap: &mut Pixmap, r: LayoutRect, color: Color, width: f32) {
    let Some(sk_rect) = Rect::from_xywh(r.x, r.y, r.width, r.height) else {
        return;
    };
    let mut pb = PathBuilder::new();
    pb.push_rect(sk_rect);
    let Some(path) = pb.finish() else { return; };
    let mut paint = Paint::default();
    paint.set_color_rgba8(color.r, color.g, color.b, color.a);
    let mut stroke = Stroke::default();
    stroke.width = width;
    pixmap.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
}

fn draw_text_block(pixmap: &mut Pixmap, text: &str, rect: LayoutRect, style: &ComputedStyle) {
    let scale = (style.font_size / 8.0).clamp(1.0, 6.0);
    let cell_w = (5.0 * scale).max(4.0);
    let line_h = (style.font_size * style.line_height).max(10.0);
    let max_cols = ((rect.width.max(cell_w)) / cell_w).floor().max(1.0) as usize;
    let mut paint = Paint::default();
    let alpha = ((style.color.a as f32) * style.opacity).clamp(0.0, 255.0) as u8;
    paint.set_color_rgba8(style.color.r, style.color.g, style.color.b, alpha);

    let mut col = 0usize;
    let mut row = 0usize;
    for ch in text.chars() {
        if col >= max_cols {
            col = 0;
            row += 1;
        }
        let x0 = rect.x + (col as f32) * cell_w;
        let y0 = rect.y + (row as f32) * line_h + 2.0;
        if y0 > pixmap.height() as f32 {
            break;
        }
        draw_glyph_5x7(pixmap, ch, x0, y0, scale * 0.75, style.font_bold, &paint);
        col += 1;
    }
}

/// Compact built-in 5x7 ASCII glyph bitmaps for deterministic zero-dependency text rendering.
fn draw_glyph_5x7(pixmap: &mut Pixmap, ch: char, x0: f32, y0: f32, px: f32, bold: bool, paint: &Paint) {
    if ch == ' ' {
        return;
    }
    let rows = glyph_bits(ch);
    let stroke_w = if bold { px * 1.25 } else { px };
    for (r, &bits) in rows.iter().enumerate() {
        for c in 0..5 {
            if (bits >> (4 - c)) & 1 == 1 {
                if let Some(rect) = Rect::from_xywh(
                    x0 + (c as f32) * px,
                    y0 + (r as f32) * px,
                    stroke_w.max(1.0),
                    px.max(1.0),
                ) {
                    pixmap.fill_rect(rect, paint, Transform::identity(), None);
                }
            }
        }
    }
}

fn glyph_bits(ch: char) -> [u8; 7] {
    match ch.to_ascii_uppercase() {
        'A' => [0b01110, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001],
        'B' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10001, 0b10001, 0b11110],
        'C' => [0b01110, 0b10001, 0b10000, 0b10000, 0b10000, 0b10001, 0b01110],
        'D' => [0b11100, 0b10010, 0b10001, 0b10001, 0b10001, 0b10010, 0b11100],
        'E' => [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b11111],
        'F' => [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b10000],
        'G' => [0b01110, 0b10001, 0b10000, 0b10111, 0b10001, 0b10001, 0b01110],
        'H' => [0b10001, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001],
        'I' => [0b01110, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
        'J' => [0b00111, 0b00010, 0b00010, 0b00010, 0b10010, 0b10010, 0b01100],
        'K' => [0b10001, 0b10010, 0b10100, 0b11000, 0b10100, 0b10010, 0b10001],
        'L' => [0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b11111],
        'M' => [0b10001, 0b11011, 0b10101, 0b10101, 0b10001, 0b10001, 0b10001],
        'N' => [0b10001, 0b11001, 0b10101, 0b10011, 0b10001, 0b10001, 0b10001],
        'O' | '0' => [0b01110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110],
        'P' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10000, 0b10000, 0b10000],
        'Q' => [0b01110, 0b10001, 0b10001, 0b10001, 0b10101, 0b10010, 0b01101],
        'R' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10100, 0b10010, 0b10001],
        'S' => [0b01111, 0b10000, 0b10000, 0b01110, 0b00001, 0b00001, 0b11110],
        'T' => [0b11111, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100],
        'U' => [0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110],
        'V' => [0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01010, 0b00100],
        'W' => [0b10001, 0b10001, 0b10001, 0b10101, 0b10101, 0b11011, 0b10001],
        'X' => [0b10001, 0b10001, 0b01010, 0b00100, 0b01010, 0b10001, 0b10001],
        'Y' => [0b10001, 0b10001, 0b01010, 0b00100, 0b00100, 0b00100, 0b00100],
        'Z' => [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b10000, 0b11111],
        '1' => [0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
        '2' => [0b01110, 0b10001, 0b00001, 0b00110, 0b01000, 0b10000, 0b11111],
        '3' => [0b11110, 0b00001, 0b00001, 0b01110, 0b00001, 0b00001, 0b11110],
        '4' => [0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010],
        '5' => [0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110],
        '6' => [0b01110, 0b10000, 0b11110, 0b10001, 0b10001, 0b10001, 0b01110],
        '7' => [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000],
        '8' => [0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110],
        '9' => [0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00001, 0b01110],
        '.' => [0, 0, 0, 0, 0, 0b01100, 0b01100],
        ',' => [0, 0, 0, 0, 0b00100, 0b00100, 0b01000],
        ':' => [0, 0b00100, 0b00100, 0, 0b00100, 0b00100, 0],
        '-' => [0, 0, 0, 0b11111, 0, 0, 0],
        '$' => [0b00100, 0b01111, 0b10100, 0b01110, 0b00101, 0b11110, 0b00100],
        '/' => [0b00001, 0b00010, 0b00100, 0b00100, 0b01000, 0b10000, 0],
        _ => [0b01110, 0b10001, 0b00010, 0b00100, 0b00100, 0, 0b00100],
    }
}

fn encode_png(pixmap: &Pixmap) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, pixmap.width(), pixmap.height());
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().map_err(|e| format!("png header error: {e}"))?;
    // Unpremultiply alpha from tiny-skia premultiplied RGBA.
    let mut rgba = Vec::with_capacity(pixmap.data().len());
    for px in pixmap.pixels() {
        let c = px.demultiply();
        rgba.push(c.red());
        rgba.push(c.green());
        rgba.push(c.blue());
        rgba.push(c.alpha());
    }
    writer.write_image_data(&rgba).map_err(|e| format!("png write error: {e}"))?;
    drop(writer);
    Ok(out)
}

fn encode_jpeg(pixmap: &Pixmap, quality: u8) -> Result<Vec<u8>, String> {
    let mut rgb = Vec::with_capacity((pixmap.width() * pixmap.height() * 3) as usize);
    for px in pixmap.pixels() {
        let c = px.demultiply();
        rgb.push(c.red());
        rgb.push(c.green());
        rgb.push(c.blue());
    }
    let mut out = Vec::new();
    let encoder = JpegEncoder::new(&mut out, quality);
    encoder
        .encode(&rgb, pixmap.width() as u16, pixmap.height() as u16, ColorType::Rgb)
        .map_err(|e| format!("jpeg encode error: {e}"))?;
    Ok(out)
}

/// Emits a standards-compliant PDF 1.4 document with Helvetica text and layout geometry.
pub fn render_pdf(
    doc: &Document,
    styles: &HashMap<NodeId, ComputedStyle>,
    layout: &LayoutTree,
    width_px: u32,
    height_px: u32,
) -> Vec<u8> {
    let pt_w = (width_px as f32) * 0.75;
    let pt_h = (height_px as f32) * 0.75;
    let mut stream = String::new();
    stream.push_str("1 1 1 rg 0 0 ");
    stream.push_str(&format!("{pt_w:.1} {pt_h:.1} re f\n"));

    let root = doc.body().or_else(|| doc.document_element()).unwrap_or(doc.root);
    write_pdf_node(doc, styles, layout, root, pt_h, &mut stream);

    let mut pdf = Vec::new();
    let mut offsets = Vec::new();
    pdf.extend_from_slice(b"%PDF-1.4\n%\xE2\xE3\xCF\xD3\n");

    let objects: Vec<String> = vec![
        "1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n".to_string(),
        "2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n".to_string(),
        format!(
            "3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {pt_w:.1} {pt_h:.1}] /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>\nendobj\n"
        ),
        "4 0 obj\n<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>\nendobj\n".to_string(),
        format!(
            "5 0 obj\n<< /Length {} >>\nstream\n{}endstream\nendobj\n",
            stream.len(),
            stream
        ),
    ];

    for obj in &objects {
        offsets.push(pdf.len());
        pdf.extend_from_slice(obj.as_bytes());
    }
    let xref_pos = pdf.len();
    pdf.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes());
    for off in offsets {
        pdf.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
    }
    pdf.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_pos}\n%%EOF\n",
            objects.len() + 1
        )
        .as_bytes(),
    );
    pdf
}

fn write_pdf_node(
    doc: &Document,
    styles: &HashMap<NodeId, ComputedStyle>,
    layout: &LayoutTree,
    id: NodeId,
    page_h: f32,
    out: &mut String,
) {
    let style = styles.get(&id).cloned().unwrap_or_default();
    if style.display == Display::None || !style.visible {
        return;
    }
    if let Some(rect) = layout.rects.get(&id) {
        if let NodeKind::Text(raw) = &doc.nodes[id as usize].kind {
            let text = raw.split_whitespace().collect::<Vec<_>>().join(" ");
            if !text.is_empty() {
                let x = rect.x * 0.75;
                let fs = (style.font_size * 0.75).clamp(6.0, 48.0);
                let y = (page_h - rect.y * 0.75 - fs).max(8.0);
                let r = style.color.r as f32 / 255.0;
                let g = style.color.g as f32 / 255.0;
                let b = style.color.b as f32 / 255.0;
                let escaped = escape_pdf_string(&text);
                out.push_str(&format!(
                    "{r:.3} {g:.3} {b:.3} rg BT /F1 {fs:.1} Tf {x:.1} {y:.1} Td ({escaped}) Tj ET\n"
                ));
            }
        }
    }
    for &c in &doc.nodes[id as usize].children {
        write_pdf_node(doc, styles, layout, c, page_h, out);
    }
}

fn escape_pdf_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '(' => out.push_str("\\("),
            ')' => out.push_str("\\)"),
            c if c.is_ascii() && !c.is_ascii_control() => out.push(c),
            _ => out.push(' '),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use vb_css::{compute_styles, Stylesheet};
    use vb_layout::compute_layout;

    #[test]
    fn renders_valid_png_jpeg_and_pdf() {
        let doc = Document::parse_html(
            "<html><body style=\"background:#ffffff\"><h1>Lumen Kit</h1><p>Price $49</p></body></html>",
            "https://example.com/",
        );
        let styles = compute_styles(&doc, &[Stylesheet::default()]);
        let layout = compute_layout(&doc, &styles, 800, 600);

        let png = render_image(&doc, &styles, &layout, 800, 600, false, ImageFormat::Png).unwrap();
        assert_eq!(&png[..8], &[137, 80, 78, 71, 13, 10, 26, 10]);
        assert_eq!(u32::from_be_bytes(png[16..20].try_into().unwrap()), 800);
        assert_eq!(u32::from_be_bytes(png[20..24].try_into().unwrap()), 600);

        let jpg = render_image(&doc, &styles, &layout, 800, 600, false, ImageFormat::Jpeg).unwrap();
        assert_eq!(&jpg[..3], &[255, 216, 255]);

        let pdf = render_pdf(&doc, &styles, &layout, 800, 1100);
        assert!(pdf.starts_with(b"%PDF-1.4"));
        assert!(pdf.ends_with(b"%%EOF\n"));
    }
}
