//! Popup state, layout and software rendering. Knows nothing about X11.

use std::collections::HashMap;

use cosmic_text::{
    Align, Attrs, Buffer, Color as TextColor, Ellipsize, EllipsizeHeightLimit, FontSystem, Metrics, Shaping,
    SwashCache, Weight, Wrap,
};
use tiny_skia::{
    Color, FillRule, FilterQuality, LineCap, Mask, Paint, PathBuilder, Pixmap, PixmapPaint, Rect, Stroke, Transform,
};

use crate::store::{Item, Preview, fold};

// Logical pixels; multiplied by the display scale.
const WIDTH: f32 = 360.0;
const HEIGHT: f32 = 460.0;
const MARGIN: f32 = 12.0;
const LIST_TOP: f32 = 96.0;
const ROW_GAP: f32 = 6.0;
const ROW_PAD: f32 = 10.0;
const ROW_MIN: f32 = 58.0;
const ICON: f32 = 24.0;
const LINE: f32 = 18.0;
const MAX_LINES: f32 = 3.0;
const IMAGE_MAX: f32 = 110.0;
const RADIUS: f32 = 12.0;

const BG: [u8; 3] = [32, 32, 36];
const CARD: [u8; 3] = [45, 45, 51];
const CARD_ACTIVE: [u8; 3] = [60, 60, 69];
const BORDER: [u8; 3] = [70, 70, 80];
const ACCENT: [u8; 3] = [165, 125, 235];
const TEXT: [u8; 3] = [236, 236, 240];
const MUTED: [u8; 3] = [160, 160, 172];

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Hit {
    Clear,
    Row(usize),
    Pin(usize),
    Delete(usize),
}

pub struct Ui {
    fonts: FontSystem,
    glyphs: SwashCache,
    scale: f32,
    items: Vec<Item>,
    /// Indices into `items` matching the query.
    visible: Vec<usize>,
    rows: HashMap<i64, Row>,
    pub query: String,
    selected: usize,
    scroll: f32,
    hover: Option<Hit>,
}

enum Row {
    Text(Buffer),
    Image(Pixmap, String),
}

#[derive(Clone, Copy)]
struct Area {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}

impl Area {
    fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.x && x < self.x + self.w && y >= self.y && y < self.y + self.h
    }
}

impl Ui {
    pub fn new(scale: f32) -> Self {
        Self {
            fonts: FontSystem::new(),
            glyphs: SwashCache::new(),
            scale,
            items: Vec::new(),
            visible: Vec::new(),
            rows: HashMap::new(),
            query: String::new(),
            selected: 0,
            scroll: 0.0,
            hover: None,
        }
    }

    pub fn size(&self) -> (u16, u16) {
        ((WIDTH * self.scale).round() as u16, (HEIGHT * self.scale).round() as u16)
    }

    /// Starts a fresh popup session.
    pub fn reset(&mut self, items: Vec<Item>) {
        self.query.clear();
        self.selected = 0;
        self.scroll = 0.0;
        self.hover = None;
        self.set_items(items);
    }

    pub fn set_items(&mut self, items: Vec<Item>) {
        self.rows.retain(|id, _| items.iter().any(|i| i.id == *id));
        for item in &items {
            if !self.rows.contains_key(&item.id) {
                let row = self.build_row(item);
                self.rows.insert(item.id, row);
            }
        }
        self.items = items;
        self.filter();
    }

    /// Frees previews while the popup is hidden.
    pub fn release(&mut self) {
        self.items = Vec::new();
        self.visible = Vec::new();
        self.rows = HashMap::new();
    }

    pub fn query_changed(&mut self) {
        self.selected = 0;
        self.scroll = 0.0;
        self.filter();
    }

    fn filter(&mut self) {
        let needle = fold(self.query.trim());
        self.visible = (0..self.items.len())
            .filter(|&i| match &self.items[i].preview {
                _ if needle.is_empty() => true,
                Preview::Text { folded, .. } => folded.contains(&needle),
                Preview::Image { .. } => "hinh anh image".contains(&needle),
            })
            .collect();
        self.selected = self.selected.min(self.visible.len().saturating_sub(1));
        self.hover = None;
        self.clamp_scroll();
    }

    pub fn id_at(&self, row: usize) -> Option<i64> {
        self.visible.get(row).map(|&i| self.items[i].id)
    }

    pub fn selected_id(&self) -> Option<i64> {
        self.id_at(self.selected)
    }

    pub fn move_selection(&mut self, delta: isize) {
        let last = self.visible.len().saturating_sub(1);
        self.selected = self.selected.saturating_add_signed(delta).min(last);
        self.hover = None;
        if self.visible.is_empty() {
            return;
        }
        let row = self.row_area(self.selected);
        let bottom = HEIGHT - MARGIN;
        if row.y < LIST_TOP {
            self.scroll -= LIST_TOP - row.y;
        } else if row.y + row.h > bottom {
            self.scroll += row.y + row.h - bottom;
        }
        self.clamp_scroll();
    }

    pub fn scroll_by(&mut self, delta: f32) {
        self.scroll += delta;
        self.clamp_scroll();
    }

    fn clamp_scroll(&mut self) {
        let content: f32 = (0..self.visible.len()).map(|r| self.row_height(r) + ROW_GAP).sum::<f32>() - ROW_GAP;
        self.scroll = self.scroll.clamp(0.0, (content - (HEIGHT - MARGIN - LIST_TOP)).max(0.0));
    }

    // --- layout ------------------------------------------------------------

    fn row_height(&self, row: usize) -> f32 {
        let inner = match &self.rows[&self.items[self.visible[row]].id] {
            Row::Text(buffer) => (buffer.layout_runs().count() as f32).min(MAX_LINES) * LINE,
            Row::Image(pix, _) => pix.height() as f32 / self.scale + 4.0 + LINE,
        };
        (inner + 2.0 * ROW_PAD).max(ROW_MIN)
    }

    fn row_area(&self, row: usize) -> Area {
        let above: f32 = (0..row).map(|r| self.row_height(r) + ROW_GAP).sum();
        Area { x: MARGIN, y: LIST_TOP - self.scroll + above, w: WIDTH - 2.0 * MARGIN, h: self.row_height(row) }
    }

    fn delete_area(row: Area) -> Area {
        Area { x: row.x + row.w - ICON - 4.0, y: row.y + 4.0, w: ICON, h: ICON }
    }

    fn pin_area(row: Area) -> Area {
        Area { y: row.y + 4.0 + ICON + 2.0, ..Self::delete_area(row) }
    }

    fn clear_area() -> Area {
        Area { x: WIDTH - MARGIN - 86.0, y: 10.0, w: 86.0, h: 28.0 }
    }

    /// Takes physical pixels relative to the popup.
    pub fn hit(&self, x: f32, y: f32) -> Option<Hit> {
        let (x, y) = (x / self.scale, y / self.scale);
        if Self::clear_area().contains(x, y) {
            return Some(Hit::Clear);
        }
        if !(LIST_TOP..HEIGHT - MARGIN).contains(&y) {
            return None;
        }
        (0..self.visible.len()).find_map(|r| {
            let area = self.row_area(r);
            if Self::delete_area(area).contains(x, y) {
                Some(Hit::Delete(r))
            } else if Self::pin_area(area).contains(x, y) {
                Some(Hit::Pin(r))
            } else {
                area.contains(x, y).then_some(Hit::Row(r))
            }
        })
    }

    /// Returns whether a redraw is needed.
    pub fn set_hover(&mut self, hover: Option<Hit>) -> bool {
        if self.hover == hover {
            return false;
        }
        self.hover = hover;
        if let Some(Hit::Row(r) | Hit::Pin(r) | Hit::Delete(r)) = hover {
            self.selected = r;
        }
        true
    }

    // --- drawing -----------------------------------------------------------

    fn text_buffer(&mut self, text: &str, size: f32, bold: bool, width: f32, lines: f32, align: Align) -> Buffer {
        let s = self.scale;
        let mut b = Buffer::new(&mut self.fonts, Metrics::new(size * s, LINE * s));
        b.set_wrap(Wrap::WordOrGlyph);
        b.set_ellipsize(Ellipsize::End(EllipsizeHeightLimit::Height(lines * LINE * s)));
        b.set_size(Some(width * s), Some(lines * LINE * s));
        let attrs = Attrs::new().weight(if bold { Weight::BOLD } else { Weight::NORMAL });
        b.set_text(text, &attrs, Shaping::Advanced, Some(align));
        b.shape_until_scroll(&mut self.fonts, false);
        b
    }

    fn build_row(&mut self, item: &Item) -> Row {
        let width = WIDTH - 2.0 * MARGIN - 2.0 * ROW_PAD - ICON;
        match &item.preview {
            Preview::Text { text, .. } => {
                // Only what fits in three lines matters; do not shape whole documents.
                let short = text
                    .lines()
                    .map(str::trim_end)
                    .filter(|l| !l.trim().is_empty())
                    .take(MAX_LINES as usize)
                    .map(|l| l.chars().take(300).collect::<String>().replace('\t', "    "))
                    .collect::<Vec<_>>()
                    .join("\n");
                Row::Text(self.text_buffer(&short, 13.0, false, width, MAX_LINES, Align::Left))
            }
            Preview::Image { thumb, width: w, height: h } => {
                let label = format!("Hình ảnh · {w}×{h}");
                let full = Pixmap::decode_png(thumb).ok();
                let pix = full.and_then(|full| {
                    let s = self.scale;
                    let k = (width * s / full.width() as f32).min(IMAGE_MAX * s / full.height() as f32).min(s);
                    let mut out = Pixmap::new(
                        ((full.width() as f32 * k) as u32).max(1),
                        ((full.height() as f32 * k) as u32).max(1),
                    )?;
                    let paint = PixmapPaint { quality: FilterQuality::Bicubic, ..Default::default() };
                    out.draw_pixmap(0, 0, full.as_ref(), &paint, Transform::from_scale(k, k), None);
                    Some(out)
                });
                Row::Image(pix.unwrap_or_else(|| Pixmap::new(1, 1).expect("1x1 pixmap")), label)
            }
        }
    }

    pub fn render(&mut self) -> Pixmap {
        let (w, h) = self.size();
        let mut pix = Pixmap::new(w.into(), h.into()).expect("popup size is non-zero");
        let s = self.scale;

        round_rect(&mut pix, s, Area { x: 0.0, y: 0.0, w: WIDTH, h: HEIGHT }, RADIUS, BORDER, None);
        round_rect(&mut pix, s, Area { x: 1.0, y: 1.0, w: WIDTH - 2.0, h: HEIGHT - 2.0 }, RADIUS - 1.0, BG, None);

        self.label(&mut pix, "Clipboard", 15.0, true, TEXT, Area { x: MARGIN + 2.0, y: 15.0, w: 200.0, h: LINE }, Align::Left);
        let clear = Self::clear_area();
        if self.hover == Some(Hit::Clear) {
            round_rect(&mut pix, s, clear, 6.0, CARD_ACTIVE, None);
        }
        self.label(&mut pix, "Xóa tất cả", 12.0, false, MUTED, Area { y: clear.y + 5.0, ..clear }, Align::Center);

        let search = Area { x: MARGIN, y: 48.0, w: WIDTH - 2.0 * MARGIN, h: 36.0 };
        round_rect(&mut pix, s, search, 8.0, CARD, None);
        let (text, color) = if self.query.is_empty() {
            ("Gõ để tìm kiếm…".to_owned(), MUTED)
        } else {
            (format!("{}▏", self.query), TEXT)
        };
        self.label(&mut pix, &text, 13.0, false, color, Area { x: search.x + 12.0, y: search.y + 9.0, w: search.w - 24.0, h: LINE }, Align::Left);

        if self.visible.is_empty() {
            let text = if self.items.is_empty() { "Chưa có gì. Hãy copy thứ gì đó!" } else { "Không tìm thấy kết quả" };
            self.label(&mut pix, text, 13.0, false, MUTED, Area { x: MARGIN, y: 230.0, w: WIDTH - 2.0 * MARGIN, h: LINE }, Align::Center);
            return pix;
        }

        // Rows are clipped to the list viewport.
        let view = Area { x: MARGIN, y: LIST_TOP, w: WIDTH - 2.0 * MARGIN, h: HEIGHT - MARGIN - LIST_TOP };
        let mut mask = Mask::new(w.into(), h.into()).expect("popup size is non-zero");
        if let Some(path) = rect(s, view).map(PathBuilder::from_rect) {
            mask.fill_path(&path, FillRule::Winding, false, Transform::identity());
        }
        for r in 0..self.visible.len() {
            let area = self.row_area(r);
            if area.y + area.h < view.y || area.y > view.y + view.h {
                continue;
            }
            self.draw_row(&mut pix, &mask, view, r, area);
        }
        pix
    }

    fn draw_row(&mut self, pix: &mut Pixmap, mask: &Mask, view: Area, r: usize, area: Area) {
        let s = self.scale;
        let item = &self.items[self.visible[r]];
        let (id, pinned) = (item.id, item.pinned);
        let active = r == self.selected;
        round_rect(pix, s, area, 8.0, if active { CARD_ACTIVE } else { CARD }, Some(mask));

        let (x, y) = (area.x + ROW_PAD, area.y + ROW_PAD);
        let mut caption = None;
        match self.rows.get_mut(&id) {
            Some(Row::Text(buffer)) => {
                draw_text(&mut self.fonts, &mut self.glyphs, buffer, pix, s, x, y, TEXT, view);
            }
            Some(Row::Image(img, label)) => {
                let t = Transform::from_translate((x * s).round(), (y * s).round());
                pix.draw_pixmap(0, 0, img.as_ref(), &PixmapPaint::default(), t, Some(mask));
                caption = Some((label.clone(), y + img.height() as f32 / s + 4.0));
            }
            None => {}
        }
        if let Some((label, y)) = caption {
            let mut b = self.text_buffer(&label, 11.0, false, 200.0, 1.0, Align::Left);
            draw_text(&mut self.fonts, &mut self.glyphs, &mut b, pix, s, x, y, MUTED, view);
        }

        if active {
            let del = Self::delete_area(area);
            let hot = self.hover == Some(Hit::Delete(r));
            if hot {
                round_rect(pix, s, del, 5.0, BORDER, Some(mask));
            }
            draw_cross(pix, s, del, if hot { TEXT } else { MUTED }, mask);
        }
        if active || pinned {
            let pin = Self::pin_area(area);
            let hot = self.hover == Some(Hit::Pin(r));
            if hot {
                round_rect(pix, s, pin, 5.0, BORDER, Some(mask));
            }
            let color = if pinned { ACCENT } else if hot { TEXT } else { MUTED };
            draw_pin(pix, s, pin, color, pinned, mask);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn label(&mut self, pix: &mut Pixmap, text: &str, size: f32, bold: bool, color: [u8; 3], at: Area, align: Align) {
        let mut b = self.text_buffer(text, size, bold, at.w, 1.0, align);
        let all = Area { x: 0.0, y: 0.0, w: WIDTH, h: HEIGHT };
        draw_text(&mut self.fonts, &mut self.glyphs, &mut b, pix, self.scale, at.x, at.y, color, all);
    }
}

fn paint(c: [u8; 3]) -> Paint<'static> {
    let mut p = Paint { anti_alias: true, ..Default::default() };
    p.set_color(Color::from_rgba8(c[0], c[1], c[2], 255));
    p
}

fn rect(s: f32, a: Area) -> Option<Rect> {
    Rect::from_xywh(a.x * s, a.y * s, a.w * s, a.h * s)
}

fn round_rect(pix: &mut Pixmap, s: f32, a: Area, radius: f32, color: [u8; 3], mask: Option<&Mask>) {
    let (l, t, r, b) = (a.x * s, a.y * s, (a.x + a.w) * s, (a.y + a.h) * s);
    let q = radius * s;
    let mut p = PathBuilder::new();
    p.move_to(l + q, t);
    p.line_to(r - q, t);
    p.quad_to(r, t, r, t + q);
    p.line_to(r, b - q);
    p.quad_to(r, b, r - q, b);
    p.line_to(l + q, b);
    p.quad_to(l, b, l, b - q);
    p.line_to(l, t + q);
    p.quad_to(l, t, l + q, t);
    p.close();
    if let Some(path) = p.finish() {
        pix.fill_path(&path, &paint(color), FillRule::Winding, Transform::identity(), mask);
    }
}

fn draw_cross(pix: &mut Pixmap, s: f32, a: Area, color: [u8; 3], mask: &Mask) {
    let (cx, cy, d) = (a.x + a.w / 2.0, a.y + a.h / 2.0, 4.5);
    let mut p = PathBuilder::new();
    p.move_to(cx - d, cy - d);
    p.line_to(cx + d, cy + d);
    p.move_to(cx + d, cy - d);
    p.line_to(cx - d, cy + d);
    stroke(pix, s, p, color, mask);
}

fn draw_pin(pix: &mut Pixmap, s: f32, a: Area, color: [u8; 3], filled: bool, mask: &Mask) {
    let (cx, cy) = (a.x + a.w / 2.0, a.y + a.h / 2.0);
    let mut head = PathBuilder::new();
    head.move_to(cx - 3.0, cy - 6.0);
    head.line_to(cx + 3.0, cy - 6.0);
    head.line_to(cx + 2.5, cy - 1.5);
    head.line_to(cx + 5.0, cy + 1.5);
    head.line_to(cx - 5.0, cy + 1.5);
    head.line_to(cx - 2.5, cy - 1.5);
    head.close();
    if filled && let Some(path) = head.clone().finish() {
        pix.fill_path(&path, &paint(color), FillRule::Winding, Transform::from_scale(s, s), Some(mask));
    }
    head.move_to(cx, cy + 1.5);
    head.line_to(cx, cy + 6.5);
    stroke(pix, s, head, color, mask);
}

fn stroke(pix: &mut Pixmap, s: f32, p: PathBuilder, color: [u8; 3], mask: &Mask) {
    let style = Stroke { width: 1.4, line_cap: LineCap::Round, ..Default::default() };
    if let Some(path) = p.finish() {
        pix.stroke_path(&path, &paint(color), &style, Transform::from_scale(s, s), Some(mask));
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_text(
    fonts: &mut FontSystem,
    glyphs: &mut SwashCache,
    buffer: &mut Buffer,
    pix: &mut Pixmap,
    s: f32,
    x: f32,
    y: f32,
    color: [u8; 3],
    clip: Area,
) {
    let (ox, oy) = ((x * s).round() as i32, (y * s).round() as i32);
    let x_range = (clip.x * s).max(0.0) as i32..(((clip.x + clip.w) * s) as i32).min(pix.width() as i32);
    let y_range = (clip.y * s).max(0.0) as i32..(((clip.y + clip.h) * s) as i32).min(pix.height() as i32);
    let stride = pix.width() as usize * 4;
    let data = pix.data_mut();
    buffer.draw(fonts, glyphs, TextColor::rgb(color[0], color[1], color[2]), |gx, gy, w, h, c| {
        let a = u32::from(c.a());
        if a == 0 {
            return;
        }
        for py in gy + oy..gy + oy + h as i32 {
            for px in gx + ox..gx + ox + w as i32 {
                if !x_range.contains(&px) || !y_range.contains(&py) {
                    continue;
                }
                // Text only ever lands on opaque background, so alpha stays 255.
                let i = py as usize * stride + px as usize * 4;
                for (k, src) in [c.r(), c.g(), c.b()].into_iter().enumerate() {
                    let dst = u32::from(data[i + k]);
                    data[i + k] = ((u32::from(src) * a + dst * (255 - a) + 127) / 255) as u8;
                }
            }
        }
    });
}
