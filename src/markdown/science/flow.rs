//! Inline math shares a line with Markdown spans. Cache the original spans and
//! images independently of the viewport, then wrap without re-running TeX.
use super::{Part, Rendered, SciencePart, SciencePreview, math};
use parley::{FontContext, FontStyle, FontWeight, Layout, LayoutContext, StyleProperty};
use pulldown_cmark::{Event, Options, Parser, Tag};
use slint::{Model, ModelRc, VecModel};
use std::cell::RefCell;
use unicode_segmentation::UnicodeSegmentation;

pub(super) fn spans(body: &str, resolution: f32, links: bool) -> Rendered {
    let mut icon = false;
    let mut parts = Vec::new();
    let mut current = Part::default();
    let mut stack = Vec::new();
    let mut count = 0;
    let mut width = 0;
    let options = Options::ENABLE_MATH | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_WIKILINKS;
    for (event, span) in Parser::new_ext(body, options).into_offset_iter() {
        match event {
            Event::Start(tag) => {
                stack.push(current.clone());
                match tag {
                    Tag::Strong | Tag::Heading { .. } => current.strong = true,
                    Tag::Emphasis => current.italic = true,
                    Tag::Strikethrough => current.strike = true,
                    Tag::List(Some(_)) if links && parts.is_empty() => {
                        let prefix = body.trim_start();
                        if let Some(i) = prefix.find([' ', '\t']) {
                            let n = body.len() - prefix[i..].trim_start().len();
                            parts.push(Part {
                                text: body[..n].into(),
                                end: n as i32,
                                ..Default::default()
                            });
                        }
                    }
                    Tag::Link { dest_url, .. } => {
                        current.url = dest_url.as_ref().into();
                        current.file = super::super::links::file_link(&dest_url);
                        current.strong |= current.file;
                        icon = current.file;
                    }
                    _ => {}
                }
            }
            Event::End(t) => {
                if t == pulldown_cmark::TagEnd::Link {
                    icon = false;
                }
                current = stack.pop().unwrap_or_default();
            }
            Event::InlineMath(ref formula) | Event::DisplayMath(ref formula) => {
                count += 1;
                if count > 16 {
                    return Err("Слишком много формул в строке".into());
                }
                let mut part = math(formula, matches!(event, Event::InlineMath(_)), resolution)?;
                let picture = part.picture.as_ref().ok_or("Нет изображения формулы")?;
                width += (picture.width() as f32 / part.density).ceil() as u32;
                if width > 1800 {
                    return Err("Разделите формулы на несколько строк".into());
                }
                part.start = span.start as i32;
                part.end = span.end as i32;
                part.url = current.url.clone();
                parts.push(part);
            }
            Event::Text(ref value) | Event::Code(ref value) | Event::InlineHtml(ref value)
                if !value.is_empty() =>
            {
                let mut part = current.clone();
                part.file_icon = std::mem::take(&mut icon);
                part.text = value.as_ref().into();
                part.start = span.start as i32 + i32::from(matches!(event, Event::Code(_)));
                part.end = span.end as i32;
                part.mono = matches!(event, Event::Code(_));
                parts.push(part);
            }
            _ => {}
        }
        if parts.len() > 512 {
            return Err("Слишком много фрагментов в строке".into());
        }
    }
    if count == 0 && !links {
        return Err("Проверьте границы формулы".into());
    }
    Ok(parts)
}

thread_local! {
    static FONTS: RefCell<FontContext> = RefCell::new(FontContext::new());
}

fn shape(
    ctx: &mut LayoutContext<()>,
    part: &SciencePart,
    text: &str,
    size: f32,
    family: &str,
) -> Layout<()> {
    FONTS.with_borrow_mut(|fonts| {
        let mut b = ctx.ranged_builder(fonts, text, 1., false);
        b.push_default(StyleProperty::FontSize(size));
        b.push_default(StyleProperty::FontFamily(
            if part.mono { "Consolas" } else { family }.into(),
        ));
        if part.strong {
            b.push_default(StyleProperty::FontWeight(FontWeight::BOLD));
        }
        if part.italic {
            b.push_default(StyleProperty::FontStyle(FontStyle::Italic));
        }
        let mut l: Layout<()> = b.build(text);
        l.break_all_lines(None);
        l
    })
}

pub(in crate::markdown) fn hit(part: &SciencePart, size: f32, family: &str, x: f32) -> i32 {
    if part.text.is_empty() {
        return part.end - if part.display { 2 } else { 1 };
    }
    let layout = shape(&mut LayoutContext::new(), part, &part.text, size, family);
    let at = parley::editing::Cursor::from_point(&layout, x, 1.).index();
    (part.start + at as i32).min(part.end)
}

struct Lines<'a> {
    size: f32,
    family: &'a str,
    limit: f32,
    align: i32,
    items: Vec<SciencePart>,
    first: usize,
    x: f32,
    y: f32,
}

impl Lines<'_> {
    fn finish(&mut self) {
        if self.first == self.items.len() {
            return;
        }
        let line = &mut self.items[self.first..];
        let above = line.iter().map(|p| p.baseline).fold(0., f32::max);
        let below = line.iter().map(|p| p.h - p.baseline).fold(0., f32::max);
        let slack = (self.limit - self.x).max(0.);
        let offset = match if line[0].display { 1 } else { self.align } {
            1 => slack / 2.,
            2 => slack,
            _ => 0.,
        };
        for p in line {
            p.left += offset;
            p.top = (self.y + above - p.baseline).round();
        }
        self.y += (above + below).ceil() + 3.;
        self.first = self.items.len();
        self.x = 0.;
    }

    fn push(&mut self, mut part: SciencePart, w: f32, h: f32) {
        if self.x + w > self.limit {
            self.finish()
        }
        part.left = self.x;
        part.w = w.min(self.limit);
        part.h = h;
        self.x += part.w;
        self.items.push(part);
    }

    fn text(&mut self, ctx: &mut LayoutContext<()>, part: &SciencePart) {
        let mut pending = String::new();
        let mut start = part.start;
        let size = self.size;
        let h = (size * 1.4).ceil();
        let mut piece = |value: &str| {
            let at = start;
            start += value.len() as i32;
            SciencePart {
                text: value.into(),
                file_icon: part.file_icon && at == part.start,
                start: at,
                end: start.min(part.end),
                baseline: h / 2. + size * 0.35,
                ..part.clone()
            }
        };
        let icon_width = if part.file_icon { size * 1.2 } else { 0. };
        let mut width = icon_width;
        let mut word = |row: &mut Self, s: &str, w: f32| {
            if row.x + width + w > row.limit {
                if !pending.is_empty() {
                    row.push(piece(&pending), width, h);
                    pending.clear();
                    width = 0.;
                }
                row.finish();
            }
            pending.push_str(s);
            width += w;
        };
        for s in part.text.split_inclusive(char::is_whitespace) {
            let w = shape(ctx, part, s, size, self.family).full_width();
            if w + icon_width <= self.limit {
                word(self, s, w)
            } else {
                for c in s.graphemes(true) {
                    word(self, c, shape(ctx, part, c, size, self.family).full_width())
                }
            }
        }
        if !pending.is_empty() {
            self.push(piece(&pending), width, h);
        }
    }
}

pub(super) fn arrange(
    source: SciencePreview,
    available: f32,
    align: i32,
    size: f32,
    family: &str,
    caret: i32,
    body: &str,
) -> SciencePreview {
    if source.parts.row_count() == 0 {
        return source;
    }
    let size = size.max(1.);
    let mut lines = Lines {
        size,
        family,
        limit: available.max(1.),
        align,
        items: vec![],
        first: 0,
        x: 0.,
        y: 0.,
    };
    let mut ctx = LayoutContext::new();
    for mut part in source.parts.iter() {
        let display = part.display;
        if display {
            lines.finish();
        }
        // Only the formula containing the insertion point reveals its delimiters.
        if part.density > 0. && caret > part.start && caret < part.end {
            part.text = body[part.start as usize..part.end as usize].into();
            part.mono = true;
        }
        if part.text.is_empty() {
            let image = part.picture.size();
            let scale = if part.density > 0. {
                size / 16. / part.density
            } else {
                0.5
            };
            let scale = scale.min(lines.limit / image.width.max(1) as f32);
            part.baseline *= scale * part.density;
            lines.push(
                part,
                image.width as f32 * scale,
                image.height as f32 * scale,
            );
        } else {
            lines.text(&mut ctx, &part);
        }
        if display {
            lines.finish();
        }
    }
    lines.finish();
    let mut result = SciencePreview {
        height: (lines.y - 3.).max(0.),
        ..Default::default()
    };
    if caret >= 0 && !lines.items.is_empty() {
        let p = lines
            .items
            .iter()
            .rev()
            .find(|p| p.start <= caret)
            .unwrap_or(&lines.items[0]);
        let dx = if caret >= p.end {
            p.w
        } else if caret <= p.start || p.text.is_empty() {
            0.
        } else {
            let n = p
                .text
                .floor_char_boundary(((caret - p.start) as usize).min(p.text.len()));
            shape(&mut ctx, p, &p.text[..n], size, family).full_width()
        };
        result.cursor_x = (p.left + dx).round().min(lines.limit - 1.);
        result.cursor_y = (p.top + p.baseline - size).round().max(0.);
    }
    result.parts = ModelRc::new(VecModel::from(lines.items));
    result
}
