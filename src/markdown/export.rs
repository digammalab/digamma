//! Print a snapshot of the editor buffer. No PDFium handles or Slint models
//! cross the worker boundary. The original note and its dirty state stay intact.
use super::{AppWindow, NoteBlock, NoteCell, TabManager, blocks, folder, media, render, science};
use crate::page_output::{Exporter, persist};
use lopdf::{Dictionary, Document, Object, ObjectId, Stream, dictionary};
use paperflow_edit::{PrintGlyph, embed_print_font};
use slint::{ComponentHandle, Model, Rgba8Pixel, SharedPixelBuffer};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use unicode_segmentation::UnicodeSegmentation;

const A4_W: f32 = 595.28;
const A4_H: f32 = 841.89;
const MARGIN: f32 = 48.;
const WIDTH: f32 = A4_W - 2. * MARGIN;
const HEIGHT: f32 = A4_H - 2. * MARGIN;
const RULE: &str = "0.80 0.86 0.83";
const ACCENT: &str = "0.02 0.37 0.24";
const INK: &str = "0 0 0";

struct Job {
    text: String,
    path: Option<PathBuf>,
    root: Option<PathBuf>,
    family: String,
    size: f32,
    substitutions: Arc<AtomicBool>,
}

pub(super) fn setup(ui: &AppWindow, tabs: &Rc<RefCell<TabManager>>) {
    let weak = ui.as_weak();
    let tabs = tabs.clone();
    let exporter = Exporter::default();
    let current = Arc::new(AtomicU64::new(0));
    ui.on_md_export_pdf(move || {
        let Some(ui) = weak.upgrade() else { return };
        let warning = Arc::new(AtomicBool::new(false));
        let done = warning.clone();
        let name = Arc::new(OnceLock::<String>::new());
        let target = name.clone();
        let id = current.load(Ordering::Relaxed).wrapping_add(1);
        let latest = current.clone();
        let viewer = ui.as_weak();
        let start = exporter.start(
            &ui,
            || {
                // Invalidate the previous timer only after acquiring the exporter.
                current.store(id, Ordering::Relaxed);
                ui.set_md_export_status(Default::default());
                let Some((job, out)) = choose(&ui, &tabs, warning)? else { return Ok(None) };
                let file = out.file_name().unwrap_or_default().to_string_lossy();
                ui.set_md_export_status(format!("Экспорт PDF…  {file}").into());
                let _ = name.set(file.into_owned());
                Ok(Some((job, out)))
            },
            save,
            move |result| {
                let Some(ui) = viewer.upgrade() else { return };
                if latest.load(Ordering::Relaxed) == id {
                    ui.set_md_export_status(Default::default());
                    if result.is_ok() && let Some(file) = target.get() {
                        ui.set_md_export_status(format!("PDF сохранён · {file}").into());
                        slint::Timer::single_shot(std::time::Duration::from_secs(4), move || {
                            if latest.load(Ordering::Relaxed) == id && let Some(ui) = viewer.upgrade() {
                                ui.set_md_export_status(Default::default());
                            }
                        });
                    }
                }
                if let Err(message) = result {
                    super::error(message);
                } else if done.load(Ordering::Relaxed) {
                    rfd::MessageDialog::new()
                        .set_title("Digamma · Экспорт в PDF")
                        .set_level(rfd::MessageLevel::Warning)
                        .set_description("PDF сохранён с заменами. Проверьте недоступные изображения, формулы и символы, для которых не нашлось шрифта.")
                        .show();
                }
            },
        );
        if let Err(message) = start {
            if current.load(Ordering::Relaxed) == id {
                ui.set_md_export_status(Default::default());
            }
            super::error(message);
        }
    });
}

fn choose(
    ui: &AppWindow,
    tabs: &RefCell<TabManager>,
    substitutions: Arc<AtomicBool>,
) -> Result<Option<(Job, PathBuf)>> {
    // Release the tab borrow before opening the native file chooser.
    let (path, text, mut target) = {
        let tabs = tabs.borrow();
        let session = tabs.shown_note().ok_or("Откройте заметку Markdown.")?;
        let note = session
            .markdown
            .as_ref()
            .ok_or("Откройте заметку Markdown.")?;
        (
            note.file.path.clone(),
            note.text.to_string(),
            session.path.clone(),
        )
    };
    target.set_extension("pdf");
    let mut dialog = rfd::FileDialog::new()
        .set_title("Экспорт заметки в PDF")
        .add_filter("PDF", &["pdf"])
        .set_file_name(target.file_name().unwrap_or_default().to_string_lossy());
    if let Some(dir) = path.as_deref().and_then(Path::parent) {
        dialog = dialog.set_directory(folder::display(dir));
    }
    let Some(mut out) = dialog.save_file() else {
        return Ok(None);
    };
    if out.extension().is_none() {
        out.set_extension("pdf");
    }
    if !out
        .extension()
        .is_some_and(|s| s.eq_ignore_ascii_case("pdf"))
    {
        return Err("Выберите имя с расширением .pdf.".into());
    }
    if out.exists() {
        return Err("Файл уже существует. Выберите новое имя.".into());
    }
    Ok(Some((
        Job {
            text,
            root: path.as_deref().and_then(folder::configured),
            path,
            family: ui.get_md_read_font().to_string(),
            size: (ui.get_md_read_size() as f32 * 0.75).clamp(9., 18.),
            substitutions,
        },
        out,
    )))
}

type Result<T> = std::result::Result<T, String>;

fn save(job: Job, out: &Path) -> Result<()> {
    let mut pdf = Pdf::new();
    let mut rows = vec![];
    let mut needed = BTreeMap::<Face, BTreeSet<char>>::new();
    for row in blocks(&job.text) {
        if row.covered
            || row.divider
            || (row.fence && row.science.is_empty())
            || matches!(row.meta, 1 | 3)
        {
            continue;
        }
        let row = pdf.prepare(&job, &row)?;
        for cell in &row.cells {
            for span in &cell.spans {
                if let Span::Text(style, text) = span {
                    needed
                        .entry(style.face)
                        .or_default()
                        .extend(text.chars().filter(|&c| c != '\n'));
                }
            }
        }
        rows.push(row);
    }
    let mut fonts = Fonts::new();
    for (face, mut chars) in needed {
        chars.insert('?');
        let family = if face.mono { "Consolas" } else { &job.family };
        let glyphs = embed_print_font(&mut pdf.doc, family, face.bold, face.italic, &chars)
            .map_err(|e| format!("Не удалось встроить шрифт в PDF. {e}"))?;
        if !glyphs.contains_key(&'?') {
            return Err("Не найден подходящий шрифт для PDF.".into());
        }
        if chars.iter().any(|c| !glyphs.contains_key(c)) {
            job.substitutions.store(true, Ordering::Relaxed);
        }
        for g in glyphs.values() {
            pdf.fonts.set(format!("F{}", g.font.0), g.font);
        }
        fonts.insert(face, glyphs);
    }
    for row in rows {
        pdf.row(&row, &fonts)?;
    }
    let mut doc = pdf.finish()?;
    persist(out, |file| doc.save_to(file).map_err(|e| e.to_string()))
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
struct Face {
    bold: bool,
    italic: bool,
    mono: bool,
}
type Fonts = BTreeMap<Face, BTreeMap<char, PrintGlyph>>;

#[derive(Clone, Copy, Default)]
struct Style {
    face: Face,
    color: Option<[u8; 3]>,
    strike: bool,
}

#[derive(Clone, Copy)]
struct Picture {
    id: u32,
    w: f32,
    h: f32,
    baseline: f32,
    own_line: bool,
}

enum Span {
    Text(Style, String),
    Image(Picture),
}

#[derive(Default)]
struct Cell {
    spans: Vec<Span>,
    align: i32,
}
impl Cell {
    fn text(&mut self, style: Style, value: &str) {
        if !value.is_empty() {
            self.spans.push(Span::Text(
                style,
                value.replace('\t', "    ").replace('\r', ""),
            ));
        }
    }
}

struct Row {
    cells: Vec<Cell>,
    size: f32,
    table: bool,
    header: bool,
    heading: bool,
    rule: bool,
    quote: bool,
    code: bool,
    accent: &'static str,
}

struct Pdf {
    doc: Document,
    fonts: Dictionary,
    images: Dictionary,
    pictures: HashMap<(u32, u32, [u8; 32]), u32>,
    image_budget: usize,
    pages: ObjectId,
    kids: Vec<Object>,
    ops: String,
    y: f32,
}

impl Pdf {
    fn new() -> Self {
        let mut doc = Document::with_version("1.7");
        let pages = doc.new_object_id();
        Self {
            doc,
            pages,
            fonts: dictionary! {},
            images: dictionary! {},
            pictures: HashMap::new(),
            image_budget: paperflow_edit::pdf_buffer_budget().min(128 * 1024 * 1024),
            kids: vec![],
            ops: String::new(),
            y: MARGIN,
        }
    }

    fn image(&mut self, rgba: SharedPixelBuffer<Rgba8Pixel>, scale: f32) -> Result<Picture> {
        let (w, h) = (rgba.width(), rgba.height());
        let key = (w, h, paperflow_edit::digest(rgba.as_bytes()));
        let id = if let Some(id) = self.pictures.get(&key) {
            *id
        } else {
            // Composite transparent TeX and images onto the white print stock.
            let mut rgb = Vec::with_capacity(w as usize * h as usize * 3);
            for &[r, g, b, a] in rgba.as_bytes().as_chunks::<4>().0 {
                for c in [r, g, b] {
                    rgb.push(255 - ((255 - c as u16) * a as u16 / 255) as u8);
                }
            }
            let mut image = Stream::new(
                dictionary! {
                    "Type" => "XObject", "Subtype" => "Image",
                    "Width" => w as i64, "Height" => h as i64,
                    "ColorSpace" => "DeviceRGB", "BitsPerComponent" => 8,
                },
                rgb,
            );
            image.compress().map_err(|e| e.to_string())?;
            self.image_budget = self
                .image_budget
                .checked_sub(image.content.len())
                .ok_or("Слишком много изображений для одного PDF. Разделите заметку.")?;
            let object = self.doc.add_object(image);
            self.images.set(format!("I{}", object.0), object);
            self.pictures.insert(key, object.0);
            object.0
        };
        Ok(Picture {
            id,
            w: w as f32 * scale,
            h: h as f32 * scale,
            baseline: h as f32 * scale,
            own_line: true,
        })
    }

    fn prepare(&mut self, job: &Job, row: &NoteBlock) -> Result<Row> {
        let code = row.code && row.science.is_empty();
        let factor = match row.level {
            1 => 1.8,
            2 => 1.4,
            3 => 1.2,
            4.. => 1.1,
            _ if code || row.meta > 0 => 0.89,
            _ if row.table => 0.94,
            _ => 1.,
        };
        let mut result = Row {
            cells: vec![],
            size: job.size * factor,
            table: row.table,
            header: row.header,
            heading: row.level > 0,
            rule: row.rule,
            quote: row.muted,
            code: code || row.meta > 0,
            accent: match row.tone {
                2 | 3 => "0.07 0.30 0.66",
                6 | 7 => "0.50 0.26 0.02",
                8..=10 => "0.63 0.12 0.10",
                _ => ACCENT,
            },
        };
        if !row.rule {
            for cell in row.cells.iter() {
                result.cells.push(self.cell(job, row, &cell, result.size)?);
            }
        }
        Ok(result)
    }

    fn cell(&mut self, job: &Job, row: &NoteBlock, source: &NoteCell, size: f32) -> Result<Cell> {
        let mut cell = Cell {
            align: source.align,
            spans: vec![],
        };
        let mut style = Style::default();
        style.face.bold = row.header || row.head || row.level > 0;
        if row.task_state != 0 {
            if !row.task_number.is_empty() {
                cell.text(style, &format!("{} ", row.task_number));
            }
            // Searchable markers also work with fonts lacking ballot glyphs.
            cell.text(style, if row.task_state == 2 { "[x] " } else { "[ ] " });
        }
        if source.photos.row_count() > 0 {
            cell.text(style, &source.value);
            for photo in source.photos.iter() {
                let pixels = job
                    .path
                    .as_deref()
                    .and_then(|path| media::resolve_in(path, &photo.src, job.root.as_deref()).ok())
                    .and_then(|path| media::raster(&path).ok());
                if let Some(pixels) = pixels {
                    let scale = if photo.width > 0 {
                        photo.width as f32 / pixels.width() as f32
                    } else {
                        1.
                    };
                    let image = self.image(pixels, 0.75 * scale)?;
                    cell.spans.push(Span::Image(image));
                    cell.text(style, &photo.caption);
                } else {
                    job.substitutions.store(true, Ordering::Relaxed);
                    cell.text(
                        style,
                        if photo.alt.is_empty() {
                            "[Изображение недоступно]"
                        } else {
                            &photo.alt
                        },
                    );
                }
            }
            return Ok(cell);
        }
        if (row.code && row.science.is_empty()) || row.meta > 0 {
            style.face.mono = true;
            let mut cursor = 0;
            if row.code && !row.language.is_empty() {
                // Paper always uses the light syntax palette. Native PDF text
                // retains spaces, punctuation and the uncoloured tail verbatim.
                const COLORS: [u32; 8] = [
                    0x7839ad, 0x196a3d, 0xa7480d, 0x5c697d, 0x175aaa, 0x07696f, 0x924b10, 0xa42d52,
                ];
                for run in super::syntax::runs(&source.value, &row.language, row.lex_state) {
                    cell.text(style, &source.value[cursor..run.start as usize]);
                    let mut token = style;
                    token.color = COLORS.get((-run.shade - 1) as usize).map(|rgb| {
                        let [_, r, g, b] = rgb.to_be_bytes();
                        [r, g, b]
                    });
                    cell.text(token, &run.value);
                    cursor = run.end as usize;
                }
            }
            cell.text(style, &source.value[cursor..]);
            return Ok(cell);
        }
        let (kind, body) = if row.task_state != 0 && !source.formula.is_empty() {
            ("inline", source.formula.to_string())
        } else if !row.science.is_empty() {
            (row.science.as_str(), row.body.to_string())
        } else if !source.formula.is_empty() {
            ("inline", source.formula.to_string())
        } else {
            let raw = if row.task_state != 0 {
                row.raw[row.task_offset as usize..].to_string()
            } else if row.table {
                source.raw.replace("\\|", "|")
            } else {
                render::line_content(row)
            };
            if !raw.contains(['*', '_', '~', '[', '`', '&', '<']) {
                cell.text(style, &raw);
                return Ok(cell);
            }
            ("links", raw)
        };
        let preview = science::preview(kind, &body, 3.);
        if preview.parts.row_count() == 0 {
            if kind != "links" {
                job.substitutions.store(true, Ordering::Relaxed);
            }
            cell.text(
                style,
                if kind == "links" {
                    &source.value
                } else {
                    &body
                },
            );
            return Ok(cell);
        }
        let mut colors = vec![];
        for part in preview.parts.iter() {
            if !part.text.is_empty() {
                if !part.mono {
                    if let Some(hex) = part
                        .text
                        .strip_prefix("<font color=\"#")
                        .and_then(|s| s.strip_suffix("\">"))
                        .filter(|s| s.len() == 6)
                        .and_then(|s| u32::from_str_radix(s, 16).ok())
                    {
                        colors.push([(hex >> 16) as u8, (hex >> 8) as u8, hex as u8]);
                        continue;
                    }
                    if part.text == "</font>" && colors.pop().is_some() {
                        continue;
                    }
                }
                let mut span = style;
                span.face.bold |= part.strong;
                span.face.italic = part.italic;
                span.face.mono = part.mono;
                span.color = colors
                    .last()
                    .copied()
                    .or_else(|| (!part.url.is_empty()).then_some([6, 104, 66]));
                span.strike = part.strike;
                cell.text(span, &part.text);
            } else if let Some(pixels) = part.picture.to_rgba8() {
                let scale = if part.density > 0. {
                    size / 16. / part.density
                } else {
                    0.375
                };
                let mut image = self.image(pixels, scale)?;
                image.own_line = part.display || part.density == 0.;
                if !image.own_line {
                    image.baseline = part.baseline * size / 16.;
                }
                cell.spans.push(Span::Image(image));
            }
        }
        Ok(cell)
    }

    fn page(&mut self) -> Result<()> {
        if self.kids.len() >= 4096 {
            return Err("Для экспорта свыше 4096 страниц разделите заметку.".into());
        }
        let mut stream = Stream::new(dictionary! {}, std::mem::take(&mut self.ops).into_bytes());
        stream.compress().map_err(|e| e.to_string())?;
        let contents = self.doc.add_object(stream);
        let id = self.doc.add_object(dictionary! {
            "Type" => "Page", "Parent" => self.pages, "Contents" => contents,
        });
        self.kids.push(id.into());
        self.y = MARGIN;
        Ok(())
    }

    fn finish(mut self) -> Result<Document> {
        if !self.ops.is_empty() || self.kids.is_empty() {
            self.page()?;
        }
        let resources = self.doc.add_object(dictionary! {
            "Font" => self.fonts, "XObject" => self.images,
        });
        let pages = dictionary! {
            "Type" => "Pages", "Count" => self.kids.len() as i64, "Kids" => self.kids,
            "MediaBox" => vec![0.into(), 0.into(), Object::Real(A4_W), Object::Real(A4_H)],
            "Resources" => resources,
        };
        self.doc
            .objects
            .insert(self.pages, Object::Dictionary(pages));
        let root = self
            .doc
            .add_object(dictionary! { "Type" => "Catalog", "Pages" => self.pages });
        self.doc.trailer.set("Root", root);
        Ok(self.doc)
    }

    fn space(&mut self, height: f32) -> Result<()> {
        if self.y + height > A4_H - MARGIN && self.y > MARGIN {
            if self.ops.is_empty() {
                self.y = MARGIN;
            } else {
                self.page()?;
            }
        }
        Ok(())
    }

    // Work in points from the top left. Only the PDF operators use a bottom-left origin.
    fn rect(&mut self, x: f32, top: f32, w: f32, h: f32, color: &str) {
        let y = A4_H - top - h;
        writeln!(self.ops, "{color} rg {x:.2} {y:.2} {w:.2} {h:.2} re f").unwrap();
    }

    fn row(&mut self, row: &Row, fonts: &Fonts) -> Result<()> {
        if row.rule {
            self.space(14.)?;
            self.rect(MARGIN, self.y + 7., WIDTH, 0.8, RULE);
            self.y += 14.;
            return Ok(());
        }
        if !row.table
            && !row.code
            && !row.quote
            && row.cells.iter().all(|cell| cell.spans.is_empty())
        {
            self.y += row.size * 0.62;
            return Ok(());
        }
        let columns = row.cells.len().max(1);
        let width = WIDTH / columns as f32;
        let inset = if row.table {
            5.
        } else if row.quote || row.code {
            10.
        } else {
            0.
        };
        let available = width - 2. * inset;
        if available < 8. {
            return Err("В таблице слишком много столбцов для листа A4.".into());
        }
        let size = row.size.min(available * 0.75);
        let lines: Vec<_> = row
            .cells
            .iter()
            .map(|cell| wrap(cell, fonts, size, available))
            .collect();
        let count = lines.iter().map(Vec::len).max().unwrap_or(1);
        let heights: Vec<_> = (0..count)
            .map(|i| {
                lines
                    .iter()
                    .filter_map(|cell| cell.get(i))
                    .map(|line| line.height(size))
                    .fold(size * 1.42, f32::max)
            })
            .collect();
        let pad = if row.table {
            4.
        } else if row.heading {
            5.
        } else {
            1.
        };
        let total = heights.iter().sum::<f32>() + pad * 2.;
        if row.heading && self.y > MARGIN {
            self.y += 6.;
        }
        // Keep ordinary rows together and reserve a following line for a heading.
        if total <= HEIGHT {
            self.space(
                total
                    + if row.heading || row.header {
                        size * 2.
                    } else {
                        0.
                    },
            )?;
        }
        for (i, &height) in heights.iter().enumerate() {
            let first = i == 0;
            let last = i + 1 == count;
            let before = if first { pad } else { 0. };
            let h = height + before + if last { pad } else { 0. };
            self.space(h)?;
            if row.table {
                if row.header {
                    self.rect(MARGIN, self.y, WIDTH, h, "0.91 0.96 0.94");
                }
                if first {
                    self.rect(MARGIN, self.y, WIDTH, 0.55, RULE);
                }
                for n in 0..=columns {
                    self.rect(MARGIN + n as f32 * width, self.y, 0.55, h, RULE);
                }
                if last {
                    self.rect(MARGIN, self.y + h, WIDTH, 0.55, RULE);
                }
            } else if row.quote || row.code {
                self.rect(MARGIN, self.y, WIDTH, h, "0.95 0.97 0.96");
                if row.quote {
                    self.rect(MARGIN, self.y, 2.5, h, row.accent);
                }
            }
            for (col, cell) in lines.iter().enumerate() {
                let Some(line) = cell.get(i) else { continue };
                let slack = (available - line.width).max(0.);
                let align = if line.center { 1 } else { row.cells[col].align };
                let dx = match align {
                    1 => slack / 2.,
                    2 => slack,
                    _ => 0.,
                };
                let x = MARGIN + width * col as f32 + inset + dx;
                let top = self.y + before + (height - line.height(size)) / 2.;
                self.draw(line, x, top, size, if row.heading { ACCENT } else { INK });
            }
            self.y += h;
        }
        if row.heading {
            self.rect(MARGIN, self.y - 1., WIDTH, 0.75, RULE);
            self.y += 3.;
        }
        Ok(())
    }

    fn draw(&mut self, line: &Line, mut x: f32, top: f32, size: f32, color: &str) {
        let baseline = top + line.ascent.max(size * 1.08);
        let y = A4_H - baseline;
        for piece in &line.pieces {
            match piece {
                Piece::Text {
                    font,
                    hex,
                    width,
                    color: tint,
                    strike,
                } => {
                    let custom = tint.map(|[r, g, b]| {
                        format!(
                            "{:.3} {:.3} {:.3}",
                            r as f32 / 255.,
                            g as f32 / 255.,
                            b as f32 / 255.
                        )
                    });
                    let ink = custom.as_deref().unwrap_or(color);
                    // Only encoded glyph IDs enter the PDF instruction stream.
                    writeln!(
                        self.ops,
                        "{ink} rg BT /F{font} {size:.2} Tf {x:.2} {y:.2} Td <{hex}> Tj ET"
                    )
                    .unwrap();
                    if *strike {
                        self.rect(x, baseline - size * 0.29, *width, 0.7, ink);
                    }
                    x += width;
                }
                Piece::Image(img) => {
                    let bottom = y + img.baseline - img.h;
                    writeln!(
                        self.ops,
                        "q {:.2} 0 0 {:.2} {x:.2} {bottom:.2} cm /I{} Do Q",
                        img.w, img.h, img.id
                    )
                    .unwrap();
                    x += img.w;
                }
            }
        }
    }
}

enum Piece {
    Text {
        font: u32,
        hex: String,
        width: f32,
        color: Option<[u8; 3]>,
        strike: bool,
    },
    Image(Picture),
}

#[derive(Default)]
struct Line {
    pieces: Vec<Piece>,
    width: f32,
    ascent: f32,
    descent: f32,
    center: bool,
}

impl Line {
    fn height(&self, size: f32) -> f32 {
        self.ascent.max(size * 1.08) + self.descent.max(size * 0.34)
    }

    fn glyph(&mut self, g: PrintGlyph, size: f32, style: Style) {
        let advance = g.advance * size;
        self.width += advance;
        if let Some(Piece::Text {
            font,
            hex,
            width,
            color,
            strike,
        }) = self.pieces.last_mut()
            && *font == g.font.0
            && *color == style.color
            && *strike == style.strike
        {
            write!(hex, "{:04X}", g.id).unwrap();
            *width += advance;
        } else {
            self.pieces.push(Piece::Text {
                font: g.font.0,
                hex: format!("{:04X}", g.id),
                width: advance,
                color: style.color,
                strike: style.strike,
            });
        }
    }
}

fn wrap(cell: &Cell, fonts: &Fonts, size: f32, width: f32) -> Vec<Line> {
    let mut lines = vec![];
    let mut line = Line::default();
    for span in &cell.spans {
        match span {
            Span::Image(pic) => {
                let mut img = *pic;
                let ratio = (width / img.w)
                    .min((HEIGHT - size * 2. - 12.) / img.h)
                    .min(1.);
                img.w *= ratio;
                img.h *= ratio;
                img.baseline *= ratio;
                if line.width > 0. && (img.own_line || line.width + img.w > width) {
                    lines.push(std::mem::take(&mut line));
                }
                line.width += img.w;
                line.ascent = line.ascent.max(img.baseline);
                line.descent = line.descent.max(img.h - img.baseline);
                line.pieces.push(Piece::Image(img));
                if img.own_line {
                    line.center = true;
                    lines.push(std::mem::take(&mut line));
                }
            }
            Span::Text(style, text) => {
                let map = &fonts[&style.face];
                let glyph = |c: char| *map.get(&c).unwrap_or(&map[&'?']);
                let measure = |s: &str| s.chars().map(|c| glyph(c).advance * size).sum::<f32>();
                for word in text.split_inclusive(char::is_whitespace) {
                    let word_width = measure(word.trim_end());
                    if line.width > 0. && line.width + word_width > width {
                        lines.push(std::mem::take(&mut line));
                    }
                    // Ordinary words always travel intact. Fall back to whole
                    // graphemes only for tokens longer than the entire column.
                    for cluster in word.graphemes(true) {
                        if cluster == "\n" {
                            lines.push(std::mem::take(&mut line));
                        } else {
                            if word_width > width
                                && line.width + measure(cluster) > width
                                && line.width > 0.
                            {
                                lines.push(std::mem::take(&mut line));
                            }
                            for c in cluster.chars() {
                                line.glyph(glyph(c), size, *style);
                            }
                        }
                    }
                }
            }
        }
    }
    if !line.pieces.is_empty() || lines.is_empty() {
        lines.push(line);
    }
    lines
}
