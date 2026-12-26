//! Local, bounded previews. Keep the Markdown source as the only editable data.
use crate::{SciencePart, SciencePreview};

use slint::{Image, ModelRc, Rgba8Pixel, SharedPixelBuffer, VecModel};
use std::cell::RefCell;
use std::collections::VecDeque;
use tiny_skia::Pixmap;

mod flow;
mod plot;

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
        preview(kind, body, (size * dpi / 16.).clamp(0.25, 4.)),
        available,
        align,
        size,
        family,
        caret,
        body,
    )
}

pub(super) use flow::hit;

struct Entry {
    kind: String,
    body: String,
    resolution: f32,
    preview: SciencePreview,
    pixels: usize,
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
    if kind.is_empty() {
        return SciencePreview::default();
    }
    if body.len() > 8192 {
        return SciencePreview {
            error: "Слишком длинный блок для просмотра".into(),
            ..Default::default()
        };
    }
    CACHE.with_borrow_mut(|cache| {
        if let Some(i) = cache
            .iter()
            .position(|v| v.kind == kind && v.body == body && v.resolution == resolution)
        {
            let item = cache.remove(i).unwrap();
            let result = item.preview.clone();
            cache.push_back(item);
            return result;
        }
        let mut pixels = 0;
        let result = match std::panic::catch_unwind(|| render(kind, body, resolution)) {
            Ok(Ok(parts)) => {
                pixels = parts
                    .iter()
                    .map(|p| p.picture.size().width as usize * p.picture.size().height as usize)
                    .sum();
                SciencePreview {
                    parts: ModelRc::new(VecModel::from(parts)),
                    ..Default::default()
                }
            }
            error => SciencePreview {
                error: match error {
                    Ok(Err(msg)) => msg.chars().take(180).collect::<String>().into(),
                    _ => "Не удалось отобразить блок".into(),
                },
                ..Default::default()
            },
        };
        cache.push_back(Entry {
            kind: kind.into(),
            body: body.into(),
            resolution,
            preview: result.clone(),
            pixels,
        });
        while cache.len() > 96 || cache.iter().map(|e| e.pixels).sum::<usize>() > 8_000_000 {
            cache.pop_front();
        }
        result
    })
}

fn picture(map: Pixmap) -> SciencePart {
    let mut buffer = SharedPixelBuffer::<Rgba8Pixel>::new(map.width(), map.height());
    buffer.make_mut_bytes().copy_from_slice(map.data());
    SciencePart {
        picture: Image::from_rgba8_premultiplied(buffer),
        ..Default::default()
    }
}

fn render(kind: &str, body: &str, resolution: f32) -> Result<Vec<SciencePart>, String> {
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

fn math(src: &str, inline: bool, resolution: f32) -> Result<SciencePart, String> {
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
        SciencePart {
            picture: Image::from_rgba8_premultiplied(buffer),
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
