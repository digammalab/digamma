//! Local, bounded previews. Keep the Markdown source as the only editable data.
use crate::{SciencePart, SciencePreview};

use slint::{Image, ModelRc, Rgba8Pixel, SharedPixelBuffer, SharedString, VecModel};
use std::cell::RefCell;
use std::collections::VecDeque;
use tiny_skia::Pixmap;

mod background;
mod flow;
mod plot;

pub(super) use background::enable_background;

pub(super) fn arrange(
    (kind, body): (&str, &str),
    available: f32,
    align: i32,
    size: f32,
    family: &str,
    caret: i32,
    dpi: f32,
) -> SciencePreview {
    flow::arrange(
        lookup(kind, body, (size * dpi / 16.).clamp(0.25, 4.), true),
        available,
        align,
        size,
        family,
        caret,
        body,
    )
}

pub(super) use flow::hit;

const PIXEL_LIMIT: usize = 8_000_000;

#[derive(Clone, PartialEq)]
struct Key {
    kind: String,
    body: String,
    resolution: f32,
}

struct Entry {
    key: Key,
    preview: SciencePreview,
    pixels: usize,
}

// Workers return plain spans and premultiplied pixels. Only the Slint thread
// constructs Images and models or measures text against the active viewport.
#[derive(Default, Clone)]
struct Part {
    picture: Option<SharedPixelBuffer<Rgba8Pixel>>,
    text: SharedString,
    url: SharedString,
    file: bool,
    file_icon: bool,
    strong: bool,
    italic: bool,
    strike: bool,
    mono: bool,
    display: bool,
    start: i32,
    end: i32,
    baseline: f32,
    density: f32,
}

impl From<Part> for SciencePart {
    fn from(p: Part) -> Self {
        Self {
            picture: p
                .picture
                .map(Image::from_rgba8_premultiplied)
                .unwrap_or_default(),
            text: p.text,
            url: p.url,
            file: p.file,
            file_icon: p.file_icon,
            strong: p.strong,
            italic: p.italic,
            strike: p.strike,
            mono: p.mono,
            display: p.display,
            start: p.start,
            end: p.end,
            baseline: p.baseline,
            density: p.density,
            ..Default::default()
        }
    }
}

thread_local! {
    static CACHE: RefCell<VecDeque<Entry>> = const { RefCell::new(VecDeque::new()) };
    static SVG: resvg::usvg::Options<'static> = {
        let mut opts = resvg::usvg::Options::default();
        opts.image_href_resolver.resolve_string = Box::new(|_,_| None);
        opts.image_href_resolver.resolve_data = Box::new(|_,_,_| None);
        opts.font_family = "Segoe UI".into();
        // Avoid scanning every installed font on the first diagram.
        #[cfg(windows)]
        if let Some(win) = std::env::var_os("WINDIR") {
            let fonts=std::path::PathBuf::from(win).join("Fonts");
            for name in ["segoeui.ttf","segoeuib.ttf","seguisym.ttf","arial.ttf","arialbd.ttf","consola.ttf"] {
                let _ = opts.fontdb_mut().load_font_file(fonts.join(name));
            }
        }
        if opts.fontdb_mut().faces().next().is_none(){
            opts.fontdb_mut().load_system_fonts();
        }
        opts.fontdb_mut().set_sans_serif_family("Segoe UI");
        opts
    };
}

pub(super) fn preview(kind: &str, body: &str, resolution: f32) -> SciencePreview {
    // Export and TeX validation need a final answer even on a cache miss.
    lookup(kind, body, resolution, false)
}

fn problem(message: &str) -> SciencePreview {
    SciencePreview {
        error: message.into(),
        ..Default::default()
    }
}

fn lookup(kind: &str, body: &str, resolution: f32, deferred: bool) -> SciencePreview {
    if kind.is_empty() {
        return SciencePreview::default();
    }
    if body.len() > 8192 {
        return problem("Слишком длинный блок для просмотра");
    }
    let resolution = if resolution.is_finite() {
        resolution
    } else {
        1.
    };
    if let Some(found) = CACHE.with_borrow_mut(|cache| {
        let i = cache.iter().position(|v| {
            v.key.kind == kind && v.key.body == body && v.key.resolution == resolution
        })?;
        let item = cache.remove(i)?;
        let result = item.preview.clone();
        cache.push_back(item);
        Some(result)
    }) {
        return found;
    }
    let key = Key {
        kind: kind.into(),
        body: body.into(),
        resolution,
    };
    if deferred && let Some(in_progress) = background::request(&key) {
        return in_progress;
    }
    let output = prepare(&key);
    remember(key, output)
}

type Rendered = Result<Vec<Part>, String>;

fn prepare(key: &Key) -> Rendered {
    std::panic::catch_unwind(|| render(&key.kind, &key.body, key.resolution))
        .unwrap_or_else(|_| Err("Не удалось отобразить блок".into()))
}

fn pixels(parts: &[Part]) -> usize {
    parts
        .iter()
        .filter_map(|p| p.picture.as_ref())
        .map(|p| p.width() as usize * p.height() as usize)
        .sum()
}

fn remember(key: Key, output: Rendered) -> SciencePreview {
    let mut cost = 0;
    let result = match output {
        Ok(parts) => {
            cost = pixels(&parts);
            let parts: Vec<_> = parts.into_iter().map(SciencePart::from).collect();
            SciencePreview {
                parts: ModelRc::new(VecModel::from(parts)),
                ..Default::default()
            }
        }
        Err(msg) => problem(&msg.chars().take(180).collect::<String>()),
    };
    CACHE.with_borrow_mut(|cache| {
        // A synchronous validator can have filled the same entry in the meantime.
        cache.retain(|entry| entry.key != key);
        cache.push_back(Entry {
            key,
            preview: result.clone(),
            pixels: cost,
        });
        while cache.len() > 96 || cache.iter().map(|e| e.pixels).sum::<usize>() > PIXEL_LIMIT {
            cache.pop_front();
        }
        result
    })
}

fn picture(map: Pixmap) -> Part {
    let mut buffer = SharedPixelBuffer::<Rgba8Pixel>::new(map.width(), map.height());
    buffer.make_mut_bytes().copy_from_slice(map.data());
    Part {
        picture: Some(buffer),
        ..Default::default()
    }
}

fn render(kind: &str, body: &str, resolution: f32) -> Rendered {
    let src = body.trim();
    if src.is_empty() {
        return Err("Пустой блок".into());
    }
    let map = match kind {
        "inline" | "links" => return flow::spans(body, resolution, kind == "links"),
        "plot" => svg(&plot::build(src)?)?,
        "mermaid" => {
            if src.lines().count() > 100 || src.matches(['>', ';']).count() > 160 {
                return Err("Разделите диаграмму на несколько блоков".into());
            }
            let markup = mermaid_rs_renderer::render(src).map_err(|e| format!("Mermaid · {e}"))?;
            svg(&markup)?
        }
        _ => return Ok(vec![math(src, false, resolution)?]),
    };
    Ok(vec![picture(map)])
}

fn math(src: &str, inline: bool, resolution: f32) -> Result<Part, String> {
    use ratex_layout::{LayoutOptions, layout, to_display_list, validate_layout};
    use ratex_types::math_style::MathStyle;
    if src.len() > 2048 || src.matches(['{', '\\', '^', '_']).count() > 192 {
        return Err("Слишком сложная формула".into());
    }
    let ast = ratex_parser::parser::parse(src).map_err(|e| format!("LaTeX · {e}"))?;
    let style = if inline {
        MathStyle::Text
    } else {
        MathStyle::Display
    };
    let frame = layout(&ast, &LayoutOptions::default().with_style(style));
    validate_layout(&frame)?;
    let list = to_display_list(&frame);
    if list.width > 160. || list.height + list.depth > 48. {
        return Err("Формула выходит за пределы области просмотра".into());
    }
    let font_size = if inline { 17. } else { 24. };
    let padding = if inline { 2. } else { 7. };
    // Preserve the TeX baseline. Keep extra samples for zoom and high-DPI displays.
    let density = if list.width * (list.height + list.depth) < 400. {
        3.
    } else {
        2.
    };
    let png = ratex_render::render_to_png(
        &list,
        &ratex_render::RenderOptions {
            font_size,
            padding,
            device_pixel_ratio: density,
            background_color: ratex_types::color::Color::new(0., 0., 0., 0.),
            ..Default::default()
        },
    )?;
    let map = Pixmap::decode_png(&png).map_err(|e| e.to_string())?;
    // Resample premultiplied glyphs once per physical size, before Slint can
    // discard thin strokes when it fits the oversampled texture to the line.
    let target = resolution.min(density);
    let mut part = if target < density {
        let w = (map.width() as f32 * target / density).round().max(1.) as u32;
        let h = (map.height() as f32 * target / density).round().max(1.) as u32;
        let pixels = image::RgbaImage::from_raw(map.width(), map.height(), map.take())
            .ok_or("Недопустимый размер формулы")?;
        let filtered =
            image::imageops::resize(&pixels, w, h, image::imageops::FilterType::Lanczos3);
        let mut buffer = SharedPixelBuffer::<Rgba8Pixel>::new(w, h);
        buffer.make_mut_bytes().copy_from_slice(filtered.as_raw());
        Part {
            picture: Some(buffer),
            ..Default::default()
        }
    } else {
        picture(map)
    };
    part.density = target;
    part.baseline = padding + list.height as f32 * font_size;
    part.display = !inline;
    Ok(part)
}

fn svg(src: &str) -> Result<Pixmap, String> {
    let tree = SVG
        .with(|opts| resvg::usvg::Tree::from_str(src, opts))
        .map_err(|e| format!("SVG · {e}"))?;
    let (w, h) = (tree.size().width(), tree.size().height());
    let scale = 2f32.min(2600. / w).min(2000. / h);
    let mut map = Pixmap::new((w * scale).ceil() as u32, (h * scale).ceil() as u32)
        .ok_or("Недопустимый размер графика")?;
    map.fill(tiny_skia::Color::WHITE);
    resvg::render(
        &tree,
        tiny_skia::Transform::from_scale(scale, scale),
        &mut map.as_mut(),
    );
    Ok(map)
}
