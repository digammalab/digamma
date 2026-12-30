//! Pointer gestures are bound to one page and one document revision.
use super::*;
use paperflow_edit::annotation::{Kind, Stamp, Style};

fn load_stamp(path: &std::path::Path) -> Result<image::RgbaImage, &'static str> {
    use crate::local_image::{bytes, decode};
    let data = bytes(path).map_err(|_| "Откройте локальный файл до 32 МиБ.")?;
    if !matches!(
        image::guess_format(&data),
        Ok(image::ImageFormat::Png | image::ImageFormat::Jpeg)
    ) {
        return Err("Для подписи нужен PNG или JPEG.");
    }
    let (mut pic, _) =
        decode(&data).map_err(|_| "Проверьте изображение. Максимум 24 мегапикселя.")?;
    if pic.width().max(pic.height()) > 2048 {
        pic = pic.resize(2048, 2048, image::imageops::FilterType::Lanczos3);
    }
    let rgba = pic.into_rgba8();
    if rgba.pixels().all(|p| p[3] == 0) {
        return Err("Подпись полностью прозрачна.");
    }
    Ok(rgba)
}

fn stamp_error(ui: &AppWindow, reason: &str) {
    ui.set_active_tool(0);
    rfd::MessageDialog::new()
        .set_title("Digamma · Подпись")
        .set_description(reason)
        .show();
}

fn choose_stamp(ui: &AppWindow) {
    let Some(path) = rfd::FileDialog::new()
        .set_title("Выберите изображение подписи")
        .add_filter("PNG, JPEG", &["png", "jpg", "jpeg"])
        .pick_file()
    else {
        return;
    };
    ui.set_stamp_image(Default::default());
    let request = ui.get_stamp_request().wrapping_add(1);
    ui.set_stamp_request(request);
    ui.set_active_tool(12);
    ui.invoke_focus_document();
    let weak = ui.as_weak();
    if std::thread::Builder::new()
        .name("signature-image".into())
        .spawn(move || {
            let result = std::panic::catch_unwind(|| load_stamp(&path))
                .unwrap_or(Err("Не удалось прочитать изображение."));
            let _ =
                weak.upgrade_in_event_loop(move |ui| {
                    if ui.get_stamp_request() != request || ui.get_active_tool() != 12 {
                        return;
                    }
                    match result {
                        Ok(rgba) => ui.set_stamp_image(slint::Image::from_rgba8(
                            slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(
                                rgba.as_raw(),
                                rgba.width(),
                                rgba.height(),
                            ),
                        )),
                        Err(e) => stamp_error(&ui, e),
                    }
                });
        })
        .is_err()
    {
        stamp_error(ui, "Не удалось начать загрузку подписи.");
    }
}

// Work in display units, then normalize once. The preview and PDF use the same bounds.
fn placement(start: (f32, f32), end: (f32, f32), w: f32, h: f32, ratio: f32) -> Rect {
    let dx = (end.0 - start.0) * w;
    let dy = (end.1 - start.1) * h;
    let click = dx.abs().max(dy.abs()) < 4.;
    let width = if click {
        (w * 0.25).min(h * 0.22 * ratio)
    } else if dy.abs() < 4. {
        dx.abs()
    } else if dx.abs() < 4. {
        dy.abs() * ratio
    } else {
        dx.abs().min(dy.abs() * ratio)
    }
    .min(w)
    .min(h * ratio);
    let height = (width / ratio / h).min(1.);
    let width = (width / w).min(1.);
    let offset = |d: f32| {
        if click {
            0.5
        } else if d < 0. {
            1.
        } else {
            0.
        }
    };
    Rect {
        x: (start.0 - width * offset(dx)).clamp(0., 1. - width),
        y: (start.1 - height * offset(dy)).clamp(0., 1. - height),
        width,
        height,
    }
}

pub(super) struct Gesture {
    start: Point,
    tool: i32,
    points: Vec<(f32, f32)>,
}
fn kind(tool: i32) -> Kind {
    match tool {
        3 => Kind::Underline,
        4 => Kind::StrikeOut,
        5 | 11 => Kind::Ink,
        6 => Kind::Line,
        7 => Kind::Square,
        8 => Kind::Circle,
        _ => Kind::Standard,
    }
}

fn overlay(ui: &AppWindow, g: &Gesture, width: f32, height: f32, origin: (f32, f32), rgb: [u8; 3]) {
    use tiny_skia::{LineCap, LineJoin, Paint, PathBuilder, Pixmap, Rect, Stroke, Transform};
    let (w, h) = (ui.get_viewer_width(), ui.get_viewer_height());
    let scale = (1600. / w.max(h)).min(1.);
    let Some(mut map) = Pixmap::new((w * scale).ceil() as u32, (h * scale).ceil() as u32) else {
        return;
    };
    let screen = |(x, y): (f32, f32)| (origin.0 + x * width, origin.1 + y * height);
    let mut path = PathBuilder::new();
    let (x, y) = screen(g.start.xy);
    if (7..=8).contains(&g.tool) {
        let (x1, y1) = screen(*g.points.last().unwrap());
        if let Some(rect) = Rect::from_ltrb(x.min(x1), y.min(y1), x.max(x1), y.max(y1)) {
            if g.tool == 7 {
                path.push_rect(rect);
            } else {
                path.push_oval(rect);
            }
        }
    } else {
        path.move_to(x, y);
        for &p in g.points.iter().skip(1) {
            let (x, y) = screen(p);
            path.line_to(x, y);
        }
    }
    let Some(path) = path.finish() else { return };
    let mut paint = Paint::default();
    paint.set_color_rgba8(rgb[0], rgb[1], rgb[2], 255);
    let stroke = Stroke {
        width: (ui.get_pen_width() as f32 * width / g.start.size.width).max(1.),
        line_cap: LineCap::Round,
        line_join: LineJoin::Round,
        ..Default::default()
    };
    map.stroke_path(
        &path,
        &paint,
        &stroke,
        Transform::from_scale(scale, scale),
        None,
    );
    ui.set_drawing_overlay(slint::Image::from_rgba8_premultiplied(
        slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(
            map.data(),
            map.width(),
            map.height(),
        ),
    ));
    ui.set_drawing_now(true);
}
pub(super) fn clear(ui: &AppWindow, s: &mut DocumentSession) {
    s.context.gesture = None;
    ui.set_drawing_now(false);
    ui.set_drawing_overlay(slint::Image::default());
}
fn compose(
    s: &mut DocumentSession,
    ui: &AppWindow,
    at: Point,
    style: Style,
    rects: Vec<Rect>,
    tx: &mpsc::Sender<WorkerRequest>,
) {
    s.context.author.clone_from(&s.context.new_author);
    s.context.recall_color();
    let mark = Mark {
        style,
        reply_to: None,
        page: (at.page + 1) as u32,
        rects,
        point: at.xy,
        author: s.context.author.clone(),
        contents: String::new(),
        rgb: if ui.get_active_tool() == 11 {
            [19, 47, 105]
        } else {
            effective(&s.context)
        },
    };
    s.context.problem.clear();
    s.context.keep_color = false;
    s.context.editing = None;
    if mark.style.kind.drawing() || !mark.rects.is_empty() {
        queue_mark(s, ui, at, mark, tx);
        if ui.get_active_tool() < 5 {
            ui.set_active_tool(0);
        }
        ui.invoke_focus_document();
        return;
    }
    s.editor.begin_annotation(at.key, &mut s.version.guard, tx);
    s.context.compose = Some((at.key, mark, at.size));
    ui.set_active_tool(0);
    show(ui, s);
    crate::edit_ui::show(ui, s);
    ui.invoke_focus_note();
}

fn queue_mark(
    s: &mut DocumentSession,
    ui: &AppWindow,
    at: Point,
    mark: Mark,
    tx: &mpsc::Sender<WorkerRequest>,
) {
    s.editor.begin_annotation(at.key, &mut s.version.guard, tx);
    s.context.quick = Some((at.key, mark, at.size));
    s.selection.clear();
    crate::paint_selection(ui, s);
    show(ui, s);
    crate::edit_ui::show(ui, s);
}

fn selection_point(s: &DocumentSession) -> Option<Point> {
    let page = s.selection.selected.as_ref()?.start.page;
    let row = s.pages.row_data(page)?;
    Some(Point {
        key: s.key()?,
        page,
        xy: (0., 0.),
        size: PageSize {
            width: row.width_pt,
            height: row.height_pt,
        },
    })
}

/// Keep DjVu marks in the local profile and PDF marks in the normal edit queue.
/// Neither path changes the user's pen or author.
pub(crate) fn highlight_quote(
    s: &mut DocumentSession,
    ui: &AppWindow,
    author: String,
    tx: &mpsc::Sender<WorkerRequest>,
) -> Result<(), &'static str> {
    let local = s.format == Some(DocumentFormat::Djvu);
    if local {
        if s.context.compose.is_some()
            || s.context.local.edit.is_some()
            || s.context.local.delete.is_some()
        {
            return Err("Завершите работу с текущей пометкой DjVu");
        }
        djvu_notes::poll(ui, s);
    } else if !may_write(s) {
        return Err("Сейчас нельзя добавить пометку в PDF");
    }
    let at = selection_point(s).ok_or("Страница книги недоступна")?;
    let mark = Mark {
        style: Default::default(),
        reply_to: None,
        page: (at.page + 1) as u32,
        rects: markup(s, &at)?,
        point: at.xy,
        author,
        contents: String::new(),
        rgb: COLORS[2],
    };
    if local {
        s.context.local.save(&s.resolved_path, s.count, &mark)?;
        s.context.local.show(ui);
        s.selection.clear();
        crate::paint_selection(ui, s);
    } else {
        ui.set_active_tool(0);
        queue_mark(s, ui, at, mark, tx);
    }
    Ok(())
}

pub(crate) fn selected(s: &mut DocumentSession, ui: &AppWindow, tx: &mpsc::Sender<WorkerRequest>) {
    let tool = ui.get_active_tool();
    if !(2..=4).contains(&tool) || !may_write(s) {
        return;
    }
    let Some(at) = selection_point(s) else { return };
    match markup(s, &at) {
        Ok(rects) if !rects.is_empty() => compose(
            s,
            ui,
            at,
            Style {
                kind: kind(tool),
                ..Default::default()
            },
            rects,
            tx,
        ),
        Err(e) => {
            s.selection.message = e.into();
            crate::paint_selection(ui, s);
        }
        _ => {}
    }
}

pub(crate) fn pointer(
    s: &mut DocumentSession,
    ui: &AppWindow,
    phase: i32,
    xy: (f32, f32),
    tx: &mpsc::Sender<WorkerRequest>,
) -> bool {
    let tool = ui.get_active_tool();
    if tool == 0 || (2..=4).contains(&tool) {
        return false;
    }
    if tool == 12 && ui.get_stamp_image().size().width == 0 {
        return true;
    }
    if !may_write(s) || phase == 3 {
        clear(ui, s);
        return true;
    }
    if phase != 0 && s.context.gesture.is_none() {
        return true;
    }
    let Some((page, x, y, w, h)) = crate::pointer_on_page(s, ui, xy, false) else {
        if phase != 1 {
            clear(ui, s);
        }
        return true;
    };
    let Some(key) = s.key() else { return true };
    if phase == 0 {
        clear(ui, s);
        let Some(row) = s.pages.row_data(page) else {
            return true;
        };
        let size = PageSize {
            width: row.width_pt,
            height: row.height_pt,
        };
        let at = Point {
            key,
            page,
            size,
            xy: (x, y),
        };
        if tool == 1 {
            compose(s, ui, at, Style::default(), vec![], tx);
        } else if tool == 9 {
            s.editor.begin_annotation(key, &mut s.version.guard, tx);
            let (reply_tx, reply) = mpsc::channel();
            let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let command = EditCommand::AnnotationAt {
                key,
                page: (page + 1) as u32,
                point: [x, y],
                tolerance: (4. * size.width / w).clamp(0.5, 10.),
                cancel: cancel.clone(),
            };
            if tx
                .send(WorkerRequest::Edit {
                    command,
                    reply: reply_tx,
                })
                .is_ok()
            {
                s.context.loading = Some(Loading {
                    picked: true,
                    removing: true,
                    key,
                    selection: (page, 0),
                    size,
                    author: String::new(),
                    contents: String::new(),
                    reply,
                    cancel,
                });
            }
            crate::edit_ui::show(ui, s);
        } else {
            s.context.gesture = Some(Gesture {
                start: at,
                points: vec![(x, y)],
                tool,
            });
        }
    } else if let Some(mut g) = s.context.gesture.take() {
        if g.tool != tool || g.start.key != key || g.start.page != page {
            clear(ui, s);
            return true;
        }
        if tool == 12 {
            let image = ui.get_stamp_image();
            let size = image.size();
            let bounds = placement(
                g.start.xy,
                (x, y),
                w,
                h,
                size.width as f32 / size.height as f32,
            );
            if phase == 1 {
                ui.set_stamp_x(xy.0 + (bounds.x - x) * w);
                ui.set_stamp_y(xy.1 + (bounds.y - y) * h);
                ui.set_stamp_w(bounds.width * w);
                ui.set_stamp_h(bounds.height * h);
                ui.set_drawing_now(true);
                s.context.gesture = Some(g);
            } else {
                clear(ui, s);
                if let Some(pixels) = image.to_rgba8() {
                    let stamp = Stamp {
                        bounds,
                        width: size.width,
                        height: size.height,
                        rgba: pixels.as_bytes().into(),
                    };
                    ui.set_active_tool(0);
                    ui.set_stamp_image(Default::default());
                    compose(
                        s,
                        ui,
                        g.start,
                        Style {
                            kind: Kind::Stamp,
                            stamp: Some(stamp),
                            ..Default::default()
                        },
                        vec![],
                        tx,
                    );
                }
            }
            return true;
        }
        if !matches!(tool, 5 | 11) {
            g.points.truncate(1);
        }
        let &(a, b) = g.points.last().unwrap();
        if ((a - x) * w).hypot((b - y) * h) >= 0.5 && g.points.len() < 4096 {
            g.points.push((x, y));
        }
        if phase == 1 {
            overlay(
                ui,
                &g,
                w,
                h,
                (xy.0 - x * w, xy.1 - y * h),
                if tool == 11 {
                    [19, 47, 105]
                } else {
                    effective(&s.context)
                },
            );
            s.context.gesture = Some(g);
        } else {
            clear(ui, s);
            let dx = (g.start.xy.0 - x).abs() * w;
            let dy = (g.start.xy.1 - y).abs() * h;
            if g.points.len() > 1
                && (matches!(tool, 5 | 11) || (tool == 6 && dx.max(dy) > 2.) || dx.min(dy) > 2.)
            {
                compose(
                    s,
                    ui,
                    g.start,
                    Style {
                        kind: kind(tool),
                        points: g.points,
                        width: ui.get_pen_width() as f32,
                        stamp: None,
                    },
                    vec![],
                    tx,
                );
            }
        }
    }
    true
}

pub(super) fn install(
    window: &AppWindow,
    tabs: &Rc<RefCell<TabManager>>,
    tx: &mpsc::Sender<WorkerRequest>,
) {
    let weak = window.as_weak();
    let state = tabs.clone();
    window.on_pen_pick(move |index| {
        let Some(ui) = weak.upgrade() else { return };
        if let Some(s) = state.borrow_mut().active_mut()
            && (0..6).contains(&index)
        {
            s.context.color = index as usize;
            s.context.by_author = false;
            show(&ui, s);
        }
    });
    let weak = window.as_weak();
    let state = tabs.clone();
    let tx = tx.clone();
    window.on_tool_select(move |tool| {
        let Some(ui) = weak.upgrade() else { return };
        let mut tabs = state.borrow_mut();
        let Some(s) = tabs.active_mut() else { return };
        clear(&ui, s);
        ui.set_active_tool(0);
        if !may_write(s) {
            return;
        }
        if s.editor.mode && tool < 5 {
            s.editor.cancel(true, &mut s.version.guard, &tx);
            crate::edit_ui::show(&ui, s);
        }
        if tool == 12 {
            s.selection.clear();
            crate::paint_selection(&ui, s);
            drop(tabs);
            choose_stamp(&ui);
            return;
        }
        ui.set_active_tool(tool);
        ui.invoke_focus_document();
        if !(2..=4).contains(&tool) {
            s.selection.clear();
            crate::paint_selection(&ui, s);
        }
        selected(s, &ui, &tx);
    });
}
