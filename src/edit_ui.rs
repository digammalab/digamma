use crate::{
    AppWindow, SelectionRect, document_session::DocumentSession, document_worker::WorkerRequest,
    edit_state::AfterEdit, format::DocumentFormat, tab_manager::TabManager,
    worker_documents::SaveMode,
};
use slint::{ComponentHandle, Model};
use std::{cell::RefCell, rc::Rc, sync::mpsc};

fn run_model(edit: &crate::edit_state::State, scale: f32) -> Option<(Vec<crate::PdfInk>, f32)> {
    let entry = edit.selected.as_ref()?;
    let o = &entry.object;
    let layout = edit.original_layout()?;
    if let Some(proof) = &edit.proof_layout {
        let [dx, dy] = edit.offset()?;
        let mut depth = 0f32;
        let mut model = vec![];
        if proof.layout.runs.len() > 4096 {
            return None;
        }
        for r in &proof.layout.runs {
            let text = edit.replacement.get(r.range.clone())?;
            let y = (o.matrix[5] + dy - r.origin[1]) * scale;
            let source = layout.runs.iter().find(|old| old.index == r.index);
            let positions = if !r.stops.is_empty() {
                Some(&r.stops)
            } else {
                source.map(|s| &s.stops)
            };
            let width = r.bounds[2] - r.bounds[0];
            let unit = width / text.chars().count().max(1) as f32;
            let mut stops = Vec::with_capacity(text.len() + 1);
            let mut advance = 0.;
            for (i, c) in text.chars().enumerate() {
                stops.extend(std::iter::repeat_n(advance * scale, c.len_utf8()));
                advance += positions
                    .and_then(|p| p.get(i..i + 2))
                    .map_or(unit, |p| p[1] - p[0]);
            }
            stops.push(advance * scale);
            depth = depth.max(y + r.size * scale * 1.18);
            model.push(crate::PdfInk {
                x: (r.bounds[0] - o.bounds[0] - dx) * scale,
                y,
                w: width * scale,
                em: r.size * scale,
                start: r.range.start as i32,
                end: r.range.end as i32,
                stops: slint::ModelRc::new(slint::VecModel::from(stops)),
                ..Default::default()
            });
        }
        return Some((model, depth));
    }
    if edit.block_width.is_some() {
        return None;
    }
    if layout.runs.len() > 512 || edit.replacement.is_empty() {
        return None;
    }
    let ranges = layout.ranges(&o.text, &edit.replacement)?;
    let mut model = vec![];
    let mut depth = 0f32;
    for (r, range) in layout.runs.iter().zip(ranges) {
        let text = edit.replacement.get(range.clone())?;
        let original = &o.text[r.range.clone()];
        let em = edit
            .points()
            .filter(|n| (n - o.size).abs() > 0.001)
            .unwrap_or(r.size);
        let rgb = edit
            .rgb()
            .filter(|_| edit.color_changed())
            .unwrap_or([r.fill[0], r.fill[1], r.fill[2]]);
        let changed = text != original || edit.color_changed() || em != r.size;
        let width = r.bounds[2] - r.bounds[0];
        let count = original.chars().count().max(1);
        let y = (o.matrix[5] - r.origin[1]) * scale;
        let mut stops = Vec::with_capacity(text.len() + 1);
        let advance = width / count as f32;
        let mut x = 0.;
        let left = text
            .chars()
            .zip(original.chars())
            .take_while(|(a, b)| a == b)
            .count();
        let right = text.chars().count().saturating_sub(left).min(count - left);
        let right = text
            .chars()
            .rev()
            .take(right)
            .zip(original.chars().rev())
            .take_while(|(a, b)| a == b)
            .count();
        let length = text.chars().count();
        for (i, c) in text.chars().enumerate() {
            let index = if i < left {
                Some(i)
            } else if i >= length - right {
                Some(count - (length - i))
            } else {
                None
            };
            stops.extend(std::iter::repeat_n(x * scale, c.len_utf8()));
            x += index
                .and_then(|j| r.stops.get(j..j + 2))
                .map_or(advance, |p| p[1] - p[0]);
        }
        stops.push(x * scale);
        if em != r.size {
            for pos in &mut stops {
                *pos *= em / r.size;
            }
        }
        depth = depth.max(y + r.size * scale * 1.18);
        let face = paperflow_edit::paragraph::preferred_font(&r.font, &edit.fonts)
            .and_then(|i| edit.fonts[i].token.display_face())
            .unwrap_or(("Arial", 400, false));
        model.push(crate::PdfInk {
            x: (r.bounds[0] - o.bounds[0]) * scale,
            y,
            w: width * scale,
            em: em * scale,
            top: (r.origin[1] - r.bounds[3]) * scale,
            bottom: (r.origin[1] - r.bounds[1]) * scale,
            start: range.start as i32,
            end: range.end as i32,
            changed,
            value: text.into(),
            stops: slint::ModelRc::new(slint::VecModel::from(stops)),
            family: face.0.into(),
            weight: i32::from(face.1),
            italic: face.2,
            ink: slint::Color::from_rgb_u8(rgb[0], rgb[1], rgb[2]),
        });
    }
    Some((model, depth))
}

fn pick(ui: &AppWindow, x: f32, y: f32) -> i32 {
    let text = ui.get_edit_replacement();
    let mut best = (f32::INFINITY, 0);
    for r in ui.get_block_runs().iter() {
        let dy = (y - r.y + 0.33 * r.em).abs();
        for (j, d) in r.stops.iter().enumerate() {
            let at = r.start + j as i32;
            if !text.as_str().is_char_boundary(at as usize) {
                continue;
            }
            let distance = (x - r.x - d).abs()
                + if dy < 0.51 * r.em {
                    dy * 0.1
                } else {
                    dy * 100.
                };
            if distance < best.0 {
                best = (distance, at)
            }
        }
    }
    best.1
}

// Tab paths are resolved on open/adoption. Keep the rendering tick free of
// filesystem calls. The worker validates the path, vault and bytes on save.
fn library_pdf_root(s: &DocumentSession) -> Option<std::path::PathBuf> {
    if s.format != Some(DocumentFormat::Pdf) || s.pending_library_copy.is_some() {
        return None;
    }
    crate::library::vault_root().filter(|root| !crate::library::hidden(root, &s.resolved_path))
}

pub fn show(ui: &AppWindow, session: &DocumentSession) {
    let edit = &session.editor;
    ui.set_edit_open(edit.mode);
    ui.set_edit_tool(edit.tool);
    let mut screen = SelectionRect::default();
    let mut obstacle = SelectionRect::default();
    if edit.mode
        && edit.tool != 0
        && let Some(entry) = &edit.selected
        && let Some(size) = edit.size
        && let Some(p) = session
            .layout
            .pages
            .get(edit.page.saturating_sub(1) as usize)
    {
        let o = &entry.object;
        let [l, _, r, t] = o.bounds;
        let scale = p.width / size.width.max(1.);
        let [dx, dy] = edit.offset().unwrap_or_default();
        let width = edit
            .block_width
            .unwrap_or((r - l + o.size * 0.3).max(o.size * 5.));
        let em = edit.points().unwrap_or(o.size);
        let origin = l + dx;
        let baseline = if edit.tool == 2 {
            t - 0.84 * em
        } else {
            o.matrix[5]
        } + dy;
        let leading = if edit.tool == 2 {
            1.16
        } else {
            (o.matrix[3] / o.size).clamp(1.02, 1.6)
        };
        let line_height = leading * em * scale;
        if let Some(conflict) = edit.conflict
            && edit.issue.is_some()
        {
            let [x0, y0, x1, y1] = conflict.area.map(|v| v as f32);
            let scale_y = p.height / size.height.max(1.);
            obstacle = SelectionRect {
                x: (x0 - origin) * scale,
                y: (baseline - y1) * scale_y,
                width: ((x1 - x0) * scale).max(3.),
                height: ((y1 - y0) * scale_y).max(2.),
            };
        }
        screen = SelectionRect {
            x: (session.layout.width.max(ui.get_viewer_width()) - p.width) * 0.5 + origin * scale,
            y: p.y + (size.height - baseline) * p.height / size.height.max(1.),
            width: width.min(size.width - origin).max(0.5 * em) * scale,
            height: line_height,
        };
        let face = edit
            .format_font
            .as_ref()
            .or_else(|| {
                paperflow_edit::paragraph::preferred_font(&o.font, &edit.fonts)
                    .map(|i| &edit.fonts[i].token)
            })
            .and_then(|token| token.display_face())
            .unwrap_or(("Arial", 400, false));
        ui.set_block_family(face.0.into());
        ui.set_block_weight(i32::from(face.1));
        ui.set_block_italic(face.2);
        let (cx, cy) = edit.caret_point.unwrap_or_default();
        ui.set_block_hit_x((cx * size.width - origin) * scale);
        ui.set_block_hit_y((cy * size.height - size.height + baseline) * scale);
        ui.set_block_bytes(edit.replacement.len() as i32);
        ui.set_block_scale(scale);
        ui.set_block_size(em);
    }
    // Keep run widgets and selection alive across viewport timer ticks.
    let key = edit
        .selected
        .as_ref()
        .filter(|_| {
            screen.width > 0.
                && edit.background.is_some()
                && edit.original_layout().is_some()
                && (edit.offset() == Some([0.; 2]) || edit.proof.is_some())
        })
        .map(|s| {
            format!(
                "{:?}/{}/{:?}/{:?}/{:?}/{:?}/{}/{}",
                s.token,
                ui.get_block_scale(),
                edit.points(),
                edit.rgb(),
                edit.block_width,
                edit.offset(),
                edit.proof_layout.is_some(),
                edit.replacement
            )
        })
        .unwrap_or_default();
    if ui.get_block_key().as_str() != key {
        let (runs, depth) = if key.is_empty() {
            Default::default()
        } else {
            run_model(edit, ui.get_block_scale()).unwrap_or_default()
        };
        let review = edit
            .selected
            .as_ref()
            .zip(edit.original_layout())
            .filter(|_| !key.is_empty())
            .map(|(entry, layout)| layout.review_offsets(&entry.object.text, &edit.replacement))
            .unwrap_or_default();
        ui.set_block_breaks(slint::ModelRc::new(slint::VecModel::from(review)));
        ui.set_block_key(key.into());
        ui.set_block_depth(depth);
        ui.set_block_runs(slint::ModelRc::new(slint::VecModel::from(runs)));
    }
    ui.set_block_proof(edit.proof.is_some() && ui.get_block_runs().row_count() > 0);
    ui.set_block_screen(screen);
    ui.set_block_obstacle(obstacle);
    ui.set_block_lift(
        edit.conflict
            .filter(|_| edit.issue.is_some() && edit.tool == 1)
            .map_or(0, |c| c.lift),
    );
    ui.set_block_widen(
        edit.conflict
            .filter(|_| edit.issue.is_some() && edit.tool == 1)
            .map_or(0, |c| c.widen),
    );
    let mut hint = Vec::new();
    if let Some(proof) = &edit.proof_layout {
        if proof.substitutes > 0 {
            hint.push(format!("Подстановка · {}", proof.substitutes));
        }
        if proof.compact_spaces {
            hint.push("Пробелы плотнее".into());
        }
        if proof.tighter_by > 0. {
            let scope = if proof.variable_spacing { "до " } else { "" };
            hint.push(format!("Интервал {scope}−{:.1} пт", proof.tighter_by).replace('.', ","));
        }
    }
    ui.set_block_unmapped_links(
        edit.proof_layout
            .as_ref()
            .map_or(0, |p| p.unmapped_links as i32),
    );
    ui.set_block_hint(hint.join("   ").into());
    ui.set_edit_busy(edit.busy());
    ui.set_edit_dirty(edit.dirty);
    let library_pdf = library_pdf_root(session).is_some();
    let ready = session.pending_library_copy.is_none();
    let save = ready && (edit.can_save() || edit.can_finish_block());
    ui.set_edit_library_pdf(library_pdf);
    ui.set_edit_can_save(save);
    ui.set_edit_can_copy(save || (library_pdf && edit.can_export()));
    ui.set_edit_changed(edit.changed_draft());
    ui.set_edit_has_object(edit.mode && edit.selected.is_some());
    ui.set_edit_text_available(edit.can_edit_text());
    ui.set_edit_mode_available(edit.mode_available());
    ui.set_edit_assessment(edit.assessment().into());
    ui.set_edit_has_issue(edit.issue.is_some());
    ui.set_edit_notification(!edit.notice.is_empty() || edit.history.truncated);
    ui.set_edit_can_undo(edit.can_history(paperflow_edit::session::Direction::Undo));
    ui.set_edit_can_redo(edit.can_history(paperflow_edit::session::Direction::Redo));
    ui.set_edit_undo_steps(edit.history.undo as i32);
    ui.set_edit_redo_steps(edit.history.redo as i32);
    ui.set_edit_can_preview(edit.can_preview_text());
    ui.set_edit_can_apply(edit.can_commit());
    ui.set_edit_has_candidate(edit.candidate.is_some());
    ui.set_edit_removing_annotation(edit.removing_annotation);
    ui.set_edit_replacement(
        edit.queued_text
            .as_deref()
            .unwrap_or(&edit.replacement)
            .into(),
    );
    let original = edit
        .selected
        .as_ref()
        .map(|s| {
            if edit.tool == 0 {
                format!("Исходный: {}", s.object.font)
            } else if edit.tool == 1 {
                if edit.source_layout().is_some_and(|l| l.mixed()) {
                    "Шрифты PDF".to_owned()
                } else {
                    format!(
                        "{} · PDF",
                        s.object.font.rsplit('+').next().unwrap_or(&s.object.font)
                    )
                }
            } else {
                paperflow_edit::paragraph::preferred_font(&s.object.font, &edit.fonts)
                    .map(|i| {
                        let f = &edit.fonts[i];
                        let name = f
                            .token
                            .display_face()
                            .map(|(family, _, _)| family)
                            .unwrap_or(&f.name);
                        format!("{name} · Авто")
                    })
                    .unwrap_or_else(|| "Выберите шрифт".into())
            }
        })
        .unwrap_or_else(|| "Выберите объект".into());
    // show() also runs on the viewport timer. Replacing an equal model there
    // recreates popup rows between mouse press/release and loses the selection.
    let current = ui.get_edit_fonts();
    let same = current.row_count() == edit.fonts.len() + 1
        && current
            .row_data(0)
            .is_some_and(|s| s.as_str() == original.as_str())
        && edit.fonts.iter().enumerate().all(|(i, f)| {
            current
                .row_data(i + 1)
                .is_some_and(|s| s.as_str() == f.name.as_str())
        });
    if !same {
        let fonts = std::iter::once(original)
            .chain(edit.fonts.iter().map(|f| f.name.clone()))
            .map(slint::SharedString::from)
            .collect::<Vec<_>>();
        ui.set_edit_fonts(slint::ModelRc::new(slint::VecModel::from(fonts)));
    }
    ui.set_edit_font_index(edit.font_index());
    ui.set_edit_offset_x(edit.format_x.as_deref().unwrap_or("0").into());
    ui.set_edit_offset_y(edit.format_y.as_deref().unwrap_or("0").into());
    ui.set_edit_font_size(
        edit.format_size
            .clone()
            .or_else(|| edit.selected.as_ref().map(|s| s.object.size.to_string()))
            .unwrap_or_default()
            .into(),
    );
    ui.set_edit_color_text(
        edit.format_color
            .clone()
            .or_else(|| edit.original_rgb().map(crate::edit_state::hex_color))
            .unwrap_or_default()
            .into(),
    );
    ui.set_edit_color_index(edit.color_index());
    let [red, green, blue] = edit
        .rgb()
        .or_else(|| edit.original_rgb())
        .unwrap_or([128; 3]);
    ui.set_edit_color_sample(slint::Color::from_rgb_u8(red, green, blue));
    let status: slint::SharedString = if edit.notice.is_empty() {
        if session.format == Some(DocumentFormat::Djvu) {
            "DjVu · только чтение"
        } else {
            "Просмотр · для замены текста выберите «Правка PDF»"
        }
    } else {
        &edit.notice
    }
    .into();
    ui.set_edit_status(if edit.history.truncated {
        format!("{status} Старые шаги истории удалены по лимиту памяти или количества.").into()
    } else {
        status
    });
    let rect = edit.selected.as_ref().and_then(|e| {
        let mut object = e.object.clone();
        if edit.image.is_some()
            && let Some([x, y]) = edit.offset()
        {
            object.bounds[0] += x;
            object.bounds[2] += x;
            object.bounds[1] += y;
            object.bounds[3] += y;
        }
        edit.size
            .and_then(|size| crate::edit_state::object_rect(&object, size))
    });
    ui.set_edit_object_page(if edit.mode {
        (edit.page) as i32 - 1
    } else {
        -1
    });
    ui.set_edit_object_rect(
        rect.map(|r| SelectionRect {
            x: r.x,
            y: r.y,
            width: r.width,
            height: r.height,
        })
        .unwrap_or_default(),
    );
    let candidate = edit.image.as_ref().filter(|_| edit.candidate.is_some());
    let layer = if edit.tool == 1 && edit.selected.is_some() {
        edit.background.as_ref()
    } else {
        None
    };
    ui.set_edit_preview_visible(candidate.is_some());
    ui.set_edit_background_visible(edit.mode && layer.is_some());
    ui.set_edit_preview_page((edit.page) as i32 - 1);
    ui.set_block_clean(layer.cloned().unwrap_or_default());
    ui.set_edit_preview_bitmap(
        candidate
            .or(edit.proof.as_ref())
            .cloned()
            .unwrap_or_default(),
    );
}

pub fn install(
    window: &AppWindow,
    state: &Rc<RefCell<TabManager>>,
    tx: &mpsc::Sender<WorkerRequest>,
) {
    {
        let weak = window.as_weak();
        let st = Rc::clone(state);
        let tx = tx.clone();
        let picker = window.as_weak();
        window.on_block_pick(move |x, y| picker.upgrade().map_or(0, |ui| pick(&ui, x, y)));
        window.on_edit_tool_select(move |tool| {
            if let Some(ui) = weak.upgrade()
                && let Some(s) = st.borrow_mut().active_mut()
            {
                s.editor.switch_tool(tool, &mut s.version.guard, &tx);
                show(&ui, s);
            }
        });
    }
    {
        let weak = window.as_weak();
        let st = Rc::clone(state);
        let tx = tx.clone();
        window.on_edit_block_drag(move |x, y, w| {
            if let Some(ui) = weak.upgrade()
                && let Some(s) = st.borrow_mut().active_mut()
            {
                let scale = ui.get_block_scale().max(0.01);
                s.editor
                    .drag_block(x / scale, y / scale, w / scale, &mut s.version.guard, &tx);
                show(&ui, s);
            }
        });
    }
    {
        let weak = window.as_weak();
        let st = Rc::clone(state);
        let tx = tx.clone();
        window.on_edit_position(move |axis, input| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            if let Some(s) = st.borrow_mut().active_mut() {
                s.editor
                    .change_position(axis, input.to_string(), &mut s.version.guard, &tx);
                show(&ui, s);
            }
        });
    }
    {
        let weak = window.as_weak();
        let st = Rc::clone(state);
        let tx = tx.clone();
        window.on_edit_color(move |input| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            if let Some(s) = st.borrow_mut().active_mut() {
                s.editor
                    .change_color(Some(input.to_string()), &mut s.version.guard, &tx);
                show(&ui, s);
            }
        });
    }
    {
        let weak = window.as_weak();
        let st = Rc::clone(state);
        let tx = tx.clone();
        window.on_edit_color_preset(move |index| {
            let input = match index {
                0 => None,
                1..=7 => Some(crate::edit_state::hex_color(
                    crate::edit_state::COLOR_PRESETS[(index - 1) as usize],
                )),
                _ => return,
            };
            let Some(ui) = weak.upgrade() else {
                return;
            };
            if let Some(s) = st.borrow_mut().active_mut() {
                s.editor.change_color(input, &mut s.version.guard, &tx);
                show(&ui, s);
            }
        });
    }
    {
        let weak = window.as_weak();
        let st = Rc::clone(state);
        let tx = tx.clone();
        window.on_edit_font(move |index| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            if let Some(s) = st.borrow_mut().active_mut() {
                s.editor
                    .change_format(Some(index), None, &mut s.version.guard, &tx);
                show(&ui, s);
            }
        });
    }
    {
        let weak = window.as_weak();
        let st = Rc::clone(state);
        let tx = tx.clone();
        window.on_edit_size(move |size| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            if let Some(s) = st.borrow_mut().active_mut() {
                s.editor
                    .change_format(None, Some(size.to_string()), &mut s.version.guard, &tx);
                show(&ui, s);
            }
        });
    }
    {
        let weak = window.as_weak();
        let st = Rc::clone(state);
        let tx = tx.clone();
        window.on_edit_save_library(move || {
            let Some(ui) = weak.upgrade() else { return };
            let mut tabs = st.borrow_mut();
            let Some(s) = tabs.active_mut() else { return };
            let Some(key) = s.key() else { return };
            let Some(root) = library_pdf_root(s) else {
                // A stale click must never fall back to writing an external file.
                show(&ui, s);
                return;
            };
            if s.editor.can_finish_block() {
                s.editor
                    .finish_then(key, AfterEdit::Save(SaveMode::Library, root), &tx);
            } else {
                s.editor.save(key, SaveMode::Library, root, &tx);
            }
            show(&ui, s);
        });
    }
    {
        let weak = window.as_weak();
        let st = Rc::clone(state);
        let tx = tx.clone();
        window.on_edit_save(move || {
            let Some((generation, key, path, mode)) = st.borrow().active().and_then(|s| {
                let key = s.key()?;
                let mode = if library_pdf_root(s).is_some() { SaveMode::Detached } else { SaveMode::Copy };
                (s.pending_library_copy.is_none() && (s.editor.can_save() || s.editor.can_finish_block()
                    || (mode == SaveMode::Detached && s.editor.can_export())))
                    .then(|| (s.generation, key, s.path.clone(), mode))
            })
            else {
                return;
            };
            let name = format!(
                "{} — копия.pdf",
                path.file_stem().unwrap_or_default().to_string_lossy()
            );
            let output = rfd::FileDialog::new()
                .set_title("Сохранить копию PDF — прежний текст и удалённые комментарии могут остаться в файле")
                .add_filter("PDF", &["pdf"])
                .set_directory(path.parent().unwrap_or_else(|| std::path::Path::new(".")))
                .set_file_name(name)
                .save_file();
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let mut tabs = st.borrow_mut();
            if let Some(s) = tabs.session_mut(generation)
                && s.key() == Some(key)
                && let Some(output) = output
            {
                if s.editor.can_finish_block() {
                    s.editor.finish_then(key, AfterEdit::Save(mode, output), &tx);
                } else {
                    s.editor.save(key, mode, output, &tx);
                }
            }
            if let Some(active) = tabs.active() {
                show(&ui, active);
            }
            ui.invoke_focus_document();
        });
    }
    {
        let weak = window.as_weak();
        let st = Rc::clone(state);
        let tx = tx.clone();
        window.on_edit_history(move |redo| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            if let Some(s) = st.borrow_mut().active_mut()
                && let Some(key) = s.key()
            {
                let direction = if redo {
                    paperflow_edit::session::Direction::Redo
                } else {
                    paperflow_edit::session::Direction::Undo
                };
                s.editor.history(key, direction, &mut s.version.guard, &tx);
                show(&ui, s);
            }
            ui.invoke_focus_document();
        });
    }
    {
        let weak = window.as_weak();
        let st = Rc::clone(state);
        let tx = tx.clone();
        window.on_edit_mode(move |enabled| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let mut tabs = st.borrow_mut();
            let Some(session) = tabs.active_mut() else {
                return;
            };
            let Some(key) = session.key() else {
                return;
            };
            if enabled && session.format == Some(DocumentFormat::Pdf) {
                session.selection.suspend();
                session.selection.selected = None;
                crate::paint_selection(&ui, session);
                session.search.visible = false;
                crate::show_search(&ui, &session.search);
                if !session.editor.mode {
                    session
                        .editor
                        .switch_tool(1, &mut session.version.guard, &tx);
                }
                session.editor.enable(key, &tx);
            } else if session.editor.tool != 0 && session.editor.changed_draft() {
                session.editor.finish_then(key, AfterEdit::Read, &tx);
            } else {
                session.editor.cancel(true, &mut session.version.guard, &tx);
            }
            show(&ui, session);
            ui.invoke_focus_document();
        });
    }
    {
        let weak = window.as_weak();
        let st = Rc::clone(state);
        let tx = tx.clone();
        window.on_edit_change(move |text| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            if let Some(session) = st.borrow_mut().active_mut() {
                session
                    .editor
                    .change_text(text.to_string(), &mut session.version.guard, &tx);
                show(&ui, session);
            }
        });
    }
    {
        let weak = window.as_weak();
        let st = Rc::clone(state);
        let tx = tx.clone();
        window.on_edit_preview(move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            if let Some(s) = st.borrow_mut().active_mut()
                && let Some(key) = s.key()
            {
                if s.editor.tool != 0 && !s.editor.changed_draft() {
                    s.editor.cancel(false, &mut s.version.guard, &tx);
                    ui.invoke_focus_document();
                } else {
                    s.editor.finish_text(key, &tx);
                }
                show(&ui, s);
            }
        });
    }
    {
        let weak = window.as_weak();
        let st = Rc::clone(state);
        let tx = tx.clone();
        window.on_edit_apply(move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            if let Some(s) = st.borrow_mut().active_mut()
                && let Some(key) = s.key()
            {
                s.editor.commit(key, &tx);
                show(&ui, s);
            }
            // Mouse activation does not necessarily move Slint focus away from
            // the text field. After acceptance Ctrl+Z must reach document history.
            ui.invoke_focus_document();
        });
    }
    {
        let weak = window.as_weak();
        let st = Rc::clone(state);
        let tx = tx.clone();
        window.on_edit_copy_diagnostics({
            let weak = window.as_weak();
            let st = Rc::clone(state);
            move || {
                let Some(ui) = weak.upgrade() else {
                    return;
                };
                let Some(report) = st
                    .borrow_mut()
                    .active_mut()
                    .and_then(|s| s.editor.diagnostics())
                else {
                    return;
                };
                let copied =
                    arboard::Clipboard::new().and_then(|mut clipboard| clipboard.set_text(report));
                ui.set_edit_status(match copied {
                    Ok(()) => "Диагностика скопирована в буфер обмена.".into(),
                    Err(_) => "Не удалось открыть буфер обмена.".into(),
                });
            }
        });
        window.on_edit_cancel(move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            if let Some(s) = st.borrow_mut().active_mut() {
                s.editor.cancel(false, &mut s.version.guard, &tx);
                show(&ui, s);
            }
            ui.invoke_focus_document();
        });
    }
    {
        let weak = window.as_weak();
        let st = Rc::clone(state);
        let tx = tx.clone();
        window.on_edit_escape(move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            if let Some(s) = st.borrow_mut().active_mut() {
                let leave_mode = s.editor.selected.is_none();
                s.editor.cancel(leave_mode, &mut s.version.guard, &tx);
                show(&ui, s);
            }
            ui.invoke_focus_document();
        });
    }
}
